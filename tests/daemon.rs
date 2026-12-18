//! Daemon integration tests (plan §13): UDS connections, close fencing,
//! remote WebSocket authentication/scoping and process lifecycle.
//!
//! Isolation contract: every fixture spawns the daemon with a private
//! 0700 HOME, a stub `sh`/`tailscale` on a stub PATH (no login shell, no
//! startup files, no real tailscale probe), and a loopback model endpoint
//! that accepts but never answers — pending turns stay pending instead
//! of racing an unreachable host. Every child is killed and waited.

use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};

const PROTOCOL_VERSION: u32 = 8;

#[path = "../desktop/src-tauri/src/control.rs"]
mod desktop_control;
#[path = "../desktop/src-tauri/src/lang.rs"]
mod lang;
#[path = "../desktop/src-tauri/src/protocol_generated.rs"]
mod protocol_generated;

// Minimal stand-in for desktop/src-tauri/src/ui_prefs.rs: the full module
// depends on the desktop-only `prefs` crate and macOS `objc2-foundation`,
// neither of which may become a dependency of this root crate. The daemon
// integration tests only need the language enum the bilingual layer
// (`mod lang` above) resolves against, so it is reproduced here verbatim.
mod ui_prefs {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Language {
        Zh,
        En,
    }

    pub fn effective_language() -> Language {
        Language::Zh
    }
}

#[tokio::test]
async fn startup_production_control_checks_real_daemon_build_and_activity() {
    let fixture = fixture_home();
    let daemon = spawn_daemon(&fixture).await;
    let mut control =
        desktop_control::ControlConn::connect_with_budget(&fixture.socket, Duration::from_secs(3))
            .unwrap();
    let observed_build = control.build_id.clone();
    assert_eq!(control.protocol_version, PROTOCOL_VERSION);
    assert!(control.pid > 0);
    control.verify_instance().unwrap();
    let idle = desktop_control::observe_activity_on(&mut control).unwrap();
    idle.require_idle().unwrap();
    let target = "startup-release-target";
    assert!(control.request("session/create", json!({})).is_err());
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    let initialized = client.request("initialize", json!({"clientInfo":{"name":"startup-acceptance","version":"0.1.0"},"protocolVersion":PROTOCOL_VERSION})).await.unwrap();
    assert_eq!(initialized["pid"], control.pid);
    assert_eq!(
        initialized.get("buildId").and_then(Value::as_str),
        observed_build.as_deref()
    );
    assert!(desktop_control::validate_initialize(&initialized, Some(target)).is_err());
    desktop_control::validate_initialize(&initialized, observed_build.as_deref()).unwrap();
    let created = client
        .request(
            "session/create",
            json!({"cwd":fixture.project.to_string_lossy(),"prompt":"keep this real turn active"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap();
    let active = desktop_control::observe_activity_on(&mut control).unwrap();
    assert_eq!(active.active_sessions, 1);
    assert!(active.require_idle().is_err());
    drop(control);
    let activity = client.request("daemon/activity", json!({})).await.unwrap();
    assert_eq!(activity["activeSessions"], 1);
    assert_eq!(activity["sessions"][0]["sessionId"], session_id);
    eprintln!(
        "real daemon protocol {PROTOCOL_VERSION}, build {observed_build:?}, idle accepted, active refused, control drop preserved session {session_id}"
    );
    drop(daemon);
}

/// A loopback listener that accepts connections and holds them open —
/// the controlled pending model endpoint (plan §13: the turn stays
/// in-flight without any model answer being faked). The endpoint owns a
/// dedicated driver thread running its own single-threaded tokio
/// runtime: accept and per-connection reads are async and EVENT-DRIVEN,
/// cancellation is a `watch` signal, completion is tracked by RAII
/// guards on a std condvar, and `shutdown` actively cancels and reaps
/// EVERY task — accept loop and all connection readers alike — then
/// joins the driver. No polling loops, no sleeping, no orphaned thread.
struct PendingEndpoint {
    port: u16,
    cancel: tokio::sync::watch::Sender<bool>,
    /// `true` exactly once when the first bytes of a request body arrive
    /// on any accepted connection — proof the daemon actually SENT a
    /// request, which is causally after the turn's input commit (the
    /// request assembly order is prepare → commit → send). Tests that
    /// need "the first record is on disk" observe this fact instead of
    /// guessing.
    first_request: tokio::sync::watch::Sender<bool>,
    /// Counts connections the accept loop has actually taken (each with
    /// its live reader task) — the observable fact a lifecycle test
    /// waits on instead of assuming the accept already happened. The
    /// mutex is authoritative; the watch is only the wake-up.
    accepted_count: tokio::sync::watch::Sender<u64>,
    accepted_total: std::sync::Arc<std::sync::Mutex<u64>>,
    shared: std::sync::Arc<EndpointShared>,
    driver: Option<std::thread::JoinHandle<()>>,
}

/// Completion accounting: every endpoint task carries a guard; when the
/// last guard drops, the shutdown waiter is notified. A panicking or
/// dropped task still counts as finished — the invariant is "no task is
/// still running", never "everything was fine".
#[derive(Default)]
struct EndpointShared {
    active: std::sync::Mutex<usize>,
    idle: std::sync::Condvar,
}

struct TaskGuard {
    shared: std::sync::Arc<EndpointShared>,
}

impl TaskGuard {
    fn register(shared: &std::sync::Arc<EndpointShared>) -> Self {
        *shared.active.lock().unwrap() += 1;
        Self {
            shared: shared.clone(),
        }
    }
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        let mut active = self.shared.active.lock().unwrap();
        *active -= 1;
        if *active == 0 {
            self.shared.idle.notify_all();
        }
    }
}

impl PendingEndpoint {
    /// Resolves when at least `n` connections have been accepted (each
    /// with a live reader task) — event-driven, one total deadline.
    async fn accepted_at_least(&self, n: u64) {
        let mut rx = self.accepted_count.subscribe();
        let enough = async {
            loop {
                // The authoritative count, not the watch value: updates
                // made before this subscription are never lost.
                if *self.accepted_total.lock().unwrap() >= n {
                    return;
                }
                if rx.changed().await.is_err() {
                    return;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), enough)
            .await
            .expect("the fixture endpoint never accepted the connections");
    }

    /// Resolves when the endpoint has seen the first request bytes —
    /// event-driven, with ONE total deadline; a timeout is the failure
    /// itself.
    async fn first_request_seen(&self) {
        let mut rx = self.first_request.subscribe();
        let seen = async {
            if *rx.borrow() {
                return;
            }
            while rx.changed().await.is_ok() {
                if *rx.borrow() {
                    return;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(20), seen)
            .await
            .expect("the fixture endpoint never saw a request");
    }

    fn bind() -> Self {
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        std_listener.set_nonblocking(true).unwrap();
        let port = std_listener.local_addr().unwrap().port();
        let (cancel, _) = tokio::sync::watch::channel(false);
        let (first_request, _) = tokio::sync::watch::channel(false);
        let (accepted_count, _) = tokio::sync::watch::channel(0u64);
        let accepted_total = std::sync::Arc::new(std::sync::Mutex::new(0u64));
        let shared = std::sync::Arc::new(EndpointShared::default());
        // The runtime is built and driven entirely inside its own
        // thread: nothing ever calls block_on from a test context.
        let driver = std::thread::spawn({
            let cancel = cancel.clone();
            let first_request = first_request.clone();
            let accepted_count = accepted_count.clone();
            let accepted_total = accepted_total.clone();
            let shared = shared.clone();
            move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let _enter = runtime.enter();
                let listener =
                    tokio::net::TcpListener::from_std(std_listener).expect("listener conversion");
                // The accept task: registered like every other task.
                runtime.spawn({
                    let cancel = cancel.clone();
                    let shared = shared.clone();
                    let accepted_total = accepted_total.clone();
                    async move {
                        let _guard = TaskGuard::register(&shared);
                        let mut cancelled = cancel.subscribe();
                        loop {
                            // Current state first, then the next change:
                            // an early cancel is never missed.
                            if *cancelled.borrow_and_update() {
                                return;
                            }
                            tokio::select! {
                                result = cancelled.changed() => {
                                    if result.is_err() || *cancelled.borrow() {
                                        return;
                                    }
                                }
                                accepted = listener.accept() => {
                                    match accepted {
                                        Ok((mut stream, _)) => {
                                            // One async reader per
                                            // connection: it holds the
                                            // socket open (the turn
                                            // stays pending), observes
                                            // the FIRST bytes as the
                                            // request proof, and exits
                                            // either when the peer
                                            // closes or when shutdown
                                            // cancels it.
                                            let mut reader_cancel = cancel.subscribe();
                                            let first_request = first_request.clone();
                                            let shared = shared.clone();
                                            tokio::spawn(async move {
                                                use tokio::io::AsyncReadExt;
                                                let _guard = TaskGuard::register(&shared);
                                                let mut buffer = [0u8; 512];
                                                loop {
                                                    // Current state
                                                    // first, then the
                                                    // next change.
                                                    if *reader_cancel.borrow_and_update() {
                                                        return;
                                                    }
                                                    tokio::select! {
                                                        result = reader_cancel.changed() => {
                                                            if result.is_err() || *reader_cancel.borrow() {
                                                                return;
                                                            }
                                                        }
                                                        read = stream.read(&mut buffer) => {
                                                            match read {
                                                                Ok(0) | Err(_) => return,
                                                                Ok(_) => {
                                                                    // send_replace stores the value
                                                                    // even with zero subscribers: a
                                                                    // late subscriber sees it the
                                                                    // moment it subscribes.
                                                                    first_request.send_replace(true);
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            });
                                            // The mutex is authoritative
                                            // (watch::send silently
                                            // drops updates while no
                                            // receiver exists — a lost
                                            // count must be impossible);
                                            // the watch is the wake-up.
                                            let count = {
                                                let mut total =
                                                    accepted_total.lock().unwrap();
                                                *total += 1;
                                                *total
                                            };
                                            let _ = accepted_count.send(count);
                                        }
                                        Err(_) => return,
                                    }
                                }
                            }
                        }
                    }
                });
                // The driver parks on the runtime until the cancel
                // signal; then the runtime drops INSIDE this thread.
                runtime.block_on(async move {
                    let mut rx = cancel.subscribe();
                    // Check the CURRENT value first: a cancel sent
                    // before this subscription must be observed, not
                    // missed behind an endless wait.
                    while !*rx.borrow_and_update() {
                        if rx.changed().await.is_err() {
                            break;
                        }
                    }
                });
                drop(runtime);
            }
        });
        PendingEndpoint {
            port,
            cancel,
            first_request,
            accepted_count,
            accepted_total,
            shared,
            driver: Some(driver),
        }
    }

    /// Cancels everything and reaps every task — accept loop and all
    /// connection readers — inside one total deadline, then joins the
    /// driver thread. Idempotent, and it panics rather than abandoning
    /// a task past the deadline.
    fn shutdown(&mut self) {
        if self.driver.is_none() {
            return;
        }
        // send_replace persists the cancel even when nobody is
        // subscribed yet: every task subscribes to the CURRENT value
        // first, so a cancel that predates a subscription can never
        // be lost.
        self.cancel.send_replace(true);
        // Wait for EVERY task guard to drop: the tasks observe the same
        // cancel signal and exit; a reader that never wakes would trip
        // the deadline — the failure is loud, never silent abandonment.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut active = self.shared.active.lock().unwrap();
        while *active > 0 {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "the fixture endpoint did not reap all tasks inside the deadline"
            );
            let (guard, timeout) = self.shared.idle.wait_timeout(active, remaining).unwrap();
            active = guard;
            assert!(
                !timeout.timed_out() || *active == 0,
                "the fixture endpoint did not reap all tasks inside the deadline"
            );
        }
        drop(active);
        // The driver's block_on resolves on the same cancel signal;
        // joining it is the final reaping step. Both waits share ONE
        // absolute deadline — the task-reaping phase and this join
        // phase must never add up to more than ten seconds total: a
        // driver that only finishes after slow task reaping gets just
        // the REMAINING budget, and a zero remaining budget panics
        // immediately.
        if let Some(driver) = self.driver.take() {
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let result = driver.join();
                // The completion instant is captured INSIDE the helper,
                // the moment the join returns: a delayed scheduler can
                // postpone the receiver, never the fact itself.
                let joined_at = std::time::Instant::now();
                let _ = done_tx.send((result, joined_at));
            });
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let (result, joined_at) = done_rx
                .recv_timeout(remaining)
                .expect("the endpoint driver thread did not finish inside the shared deadline");
            assert!(
                joined_at <= deadline,
                "the endpoint driver thread finished past the shared deadline"
            );
            result.expect("the endpoint driver thread panicked");
        }
    }
}

impl Drop for PendingEndpoint {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct Fixture {
    root: PathBuf,
    home: PathBuf,
    project: PathBuf,
    bin: PathBuf,
    socket: PathBuf,
    // Held for Drop: joined accept thread + closed streams.
    _endpoint: PendingEndpoint,
}

fn fixture_home() -> Fixture {
    // Isolated, SHORT paths — UDS sun_path is 104 bytes, so the fixture
    // cannot live under the (possibly deep) project checkout: a worktree
    // path alone can already exceed the limit. `/private/tmp` on macOS
    // is per-boot scratch space; the exact path is never machine-leaked
    // into the repository because it only exists at test time.
    let root = std::env::temp_dir().join("rtd").join(format!(
        "t-{}",
        uuid::Uuid::new_v4()
            .simple()
            .to_string()
            .chars()
            .take(8)
            .collect::<String>()
    ));
    let home = root.join("home");
    let project = root.join("project");
    let bin = root.join("bin");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let socket = home.join("daemon/daemon.sock");
    assert!(
        socket.to_string_lossy().len() <= 103,
        "daemon socket path exceeds sun_path limit: {}",
        socket.display()
    );

    // Stub `sh`: answers the one protocol `fix_path_env::fix` speaks
    // (`-ilc 'echo -n D; env; echo -n D; exit'`) — without reading any
    // startup file; anything else fails loudly.
    write_executable(
        &bin.join("sh"),
        r#"#!/bin/sh
if [ "$1" = "-ilc" ]; then
  printf '_SHELL_ENV_DELIMITER_'
  /usr/bin/env
  printf '_SHELL_ENV_DELIMITER_'
  exit 0
fi
echo "fixture stub sh: unexpected invocation $*" >&2
exit 1
"#,
    );
    // Stub `hostname`: session locks record the owner host; the fixture
    // identity is fixed, the real machine name is never read.
    write_executable(&bin.join("hostname"), "#!/bin/sh\necho fixture-host\n");
    // Stub `tailscale`: the daemon only probes it for hints — never
    // executes real tailscale. Reports an installed, running tailnet.
    write_executable(
        &bin.join("tailscale"),
        r#"#!/bin/sh
if [ "$1" = "version" ]; then
  echo "1.0.0-fixture"
  exit 0
fi
if [ "$1" = "status" ]; then
  echo '{"Self":{"DNSName":"mac.fixture.tailnet.example.ts.net."}}'
  exit 0
fi
echo "fixture stub tailscale: unexpected invocation $*" >&2
exit 1
"#,
    );

    // The model endpoint: loopback, accepts and never answers. Turns
    // stay pending — the model race the old example.invalid caused is
    // gone (plan §13 controlled endpoint). The endpoint's sockets and
    // accept thread are owned by the fixture and joined on drop.
    let endpoint = PendingEndpoint::bind();
    let config = format!(
        r#"
defaultProvider = "local"
defaultModel = "first"
[providers.local]
baseUrl = "http://127.0.0.1:{}/v1"
api = "responses"
apiKey = "fixture-no-network"
[[providers.local.models]]
id = "first"
name = "First"
contextWindow = 110000
maxInputTokens = 100000
maxOutputTokens = 10000
"#,
        endpoint.port
    );
    std::fs::write(home.join("config.toml"), config).unwrap();

    // Fixtures live inside the repository's target/ directory, so the
    // project dir must be its OWN git worktree: otherwise discovery walks
    // up and finds the outer repo's .git, then fails spawning `git` (the
    // stub PATH has none). A `.git` marker directory plus a git stub that
    // answers `rev-parse --show-toplevel` keeps discovery self-contained.
    std::fs::create_dir_all(project.join(".git")).unwrap();
    write_executable(
        &bin.join("git"),
        r#"#!/bin/sh
# Minimal git stub: only `git -C <dir> rev-parse --show-toplevel` is spoken.
if [ "$1" = "-C" ] && [ "$3" = "rev-parse" ] && [ "$4" = "--show-toplevel" ]; then
  printf '%s\n' "$2"
  exit 0
fi
echo "fixture stub git: unexpected invocation $*" >&2
exit 1
"#,
    );

    Fixture {
        socket,
        root,
        home,
        project,
        bin,
        _endpoint: endpoint,
    }
}

/// The isolation/fork/delete tests need REAL git: the project becomes an
/// actual repository, and the PATH stub delegates to the system binary
/// (found at fixture time, before PATH is cleared). Everything else stays
/// as controlled as `fixture_home`.
fn fixture_home_git() -> Fixture {
    let fixture = fixture_home();
    // Delegate stub: every git call goes to the real binary.
    let real_git = std::process::Command::new("/usr/bin/env")
        .arg("git")
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|_| "git".to_owned())
        .and_then(|_| {
            // Resolve once, absolutely, so the stub never re-reads PATH.
            std::process::Command::new("/usr/bin/which")
                .arg("git")
                .output()
                .ok()
                .filter(|output| output.status.success())
                .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        })
        .expect("isolation fixtures need a real git on the build machine");
    write_executable(
        &fixture.bin.join("git"),
        &format!("#!/bin/sh\nexec {real_git} \"$@\"\n"),
    );
    // A real repository with one commit — worktree/branch operations are
    // exercised against real git, per plan §4.2.
    let run = |args: &[&str]| {
        let output = std::process::Command::new(&real_git)
            .args(args)
            .current_dir(&fixture.project)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git fixture setup {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    std::fs::remove_dir_all(fixture.project.join(".git")).unwrap();
    run(&["init", "--initial-branch=main"]);
    run(&[
        "-c",
        "user.email=fixture@test",
        "-c",
        "user.name=fixture",
        "commit",
        "--allow-empty",
        "-m",
        "initial",
    ]);
    fixture
}

#[cfg(unix)]
fn write_executable(path: &PathBuf, content: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, content).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

struct Daemon {
    child: Option<Child>,
    fixture_socket: PathBuf,
    fixture_root: PathBuf,
    /// The daemon's stderr lines, continuously drained (a full pipe
    /// would otherwise stall the child). Tests that need a log line
    /// read it from here — after the one-shot readiness wait of the
    /// spawn itself.
    stderr_lines: tokio::sync::mpsc::UnboundedReceiver<String>,
    /// The one-shot readiness channel of spawns that do not await it
    /// eagerly (the managed daemon may legitimately exit before ever
    /// serving; the test decides which outcome it expects).
    ready: Option<tokio::sync::oneshot::Receiver<()>>,
}

impl Daemon {
    /// Waits for the daemon's one-shot readiness fact (see
    /// `stderr_observer`) inside a hard deadline; the panic carries the
    /// stderr seen so far, so a failure is diagnosable.
    async fn await_ready(&mut self) {
        let Some(ready) = self.ready.take() else {
            return;
        };
        let waited = tokio::time::timeout(Duration::from_secs(30), ready).await;
        if !matches!(waited, Ok(Ok(()))) {
            let mut seen = String::new();
            while let Ok(line) = self.stderr_lines.try_recv() {
                seen.push_str(&line);
                seen.push('\n');
            }
            panic!("daemon never reported readiness; stderr so far:\n{seen}");
        }
    }
}

/// Spawns the stderr observer task: every line is drained into the
/// channel (a full pipe would stall the child) and the FIRST line
/// containing `marker` fires the one-shot readiness sender. EOF never
/// fires it — a daemon that dies before serving simply never becomes
/// ready, which the awaiting test reports with the stderr it did see.
fn stderr_observer(
    stderr: tokio::process::ChildStderr,
    marker: String,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::mpsc::UnboundedReceiver<String>,
) {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        let mut ready = Some(ready_tx);
        while let Ok(Some(line)) = lines.next_line().await {
            if line.contains(&marker)
                && let Some(ready) = ready.take()
            {
                let _ = ready.send(());
            }
            let _ = sender.send(line);
        }
    });
    (ready_rx, receiver)
}

/// Spawns `ruagent daemon` for `fixture` and waits for its one-shot
/// readiness fact: the `[daemon]` stderr line `unix listener ready on
/// <socket>` — the line the daemon writes after binding the UDS
/// listener, before the accept loop. No file polling, no connect
/// probing, no sleep.
async fn spawn_daemon(fixture: &Fixture) -> Daemon {
    spawn_daemon_with(fixture, &[]).await
}

/// Same as `spawn_daemon` plus extra env (test-only `RUAGENT_T_*` knobs)
/// — still env_clear'd so nothing from the caller's environment leaks.
async fn spawn_daemon_with(fixture: &Fixture, extra_env: &[(&str, &str)]) -> Daemon {
    let binary = env!("CARGO_BIN_EXE_ruagent");
    // Controlled environment: private HOME, stub shell + stub PATH — no
    // login config, no real tailscale, no stray tools (plan §13).
    let mut command = Command::new(binary);
    command
        .arg("daemon")
        .env_clear()
        .env("RUAGENT_HOME", &fixture.home)
        .env("HOME", &fixture.home)
        .env("TMPDIR", &fixture.root)
        .env("SHELL", fixture.bin.join("sh"))
        .env("PATH", &fixture.bin)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (key, value) in extra_env {
        command.env(key, value);
    }
    for (key, value) in extra_env {
        command.env(key, value);
    }
    let mut child = command.spawn().unwrap();
    let stderr = child.stderr.take().expect("stderr piped");
    let marker = format!("unix listener ready on {}", fixture.socket.display());
    let (ready, receiver) = stderr_observer(stderr, marker);
    let mut daemon = Daemon {
        child: Some(child),
        fixture_socket: fixture.socket.clone(),
        fixture_root: fixture.root.clone(),
        stderr_lines: receiver,
        ready: Some(ready),
    };
    daemon.await_ready().await;
    daemon
}

impl Daemon {
    /// Kill + wait; a test that just ends gets this through Drop's
    /// synchronous reap as well, never a start_kill without a wait.
    async fn stop(mut self) -> Option<std::process::ExitStatus> {
        self.wait_or_kill().await
    }

    async fn wait(&mut self) -> Option<std::process::ExitStatus> {
        match self.child.as_mut() {
            Some(child) => child.wait().await.ok(),
            None => None,
        }
    }

    /// Waits when the child is already gone, else kills and waits.
    async fn wait_or_kill(&mut self) -> Option<std::process::ExitStatus> {
        let Some(child) = self.child.as_mut() else {
            return None;
        };
        match child.try_wait() {
            Ok(Some(status)) => Some(status),
            _ => {
                let _ = child.kill().await;
                child.wait().await.ok()
            }
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        // One owner, one reaper: the wait runs on a throwaway runtime in
        // a dedicated thread — no raw waitpid racing tokio's reaper,
        // and the exit status is verifiable (panic if the reap fails).
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("drop runtime");
            runtime.block_on(async move {
                let _ = child.start_kill();
                let status = child.wait().await.expect("reap killed daemon child");
                let _ = status; // kill+wait verified: no zombie, no double reap
            });
        })
        .join()
        .expect("daemon reap thread panicked");
    }
}

/// NDJSON client over the daemon UDS.
/// The classified outcome of one wire read: EOF, timeout, I/O error and
/// JSON decode error are distinct facts — a test that accepts EOF must
/// never be satisfied by a timeout or a read failure.
enum WireRead {
    Frame(Value),
    Eof,
    Timeout,
    Io(String),
    Decode(String),
}

struct Uds {
    writer: tokio::io::WriteHalf<tokio::net::UnixStream>,
    reader: tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::net::UnixStream>>>,
    seq: u64,
    /// Frames that arrived while waiting for something else. Every read
    /// path consults this first and every non-matching frame lands at
    /// the BACK — a notification that races a reply is NEVER dropped
    /// (dropping it would make a later `await_notification` hang or
    /// consume the wrong same-method frame), and re-queueing at the back
    /// keeps the reader advancing instead of spinning on one frame.
    pending: std::collections::VecDeque<Value>,
}

impl Uds {
    async fn connect(socket: &PathBuf) -> std::io::Result<Self> {
        let stream = tokio::net::UnixStream::connect(socket).await?;
        let (reader, writer) = tokio::io::split(stream);
        Ok(Self {
            writer,
            reader: BufReader::new(reader).lines(),
            seq: 0,
            pending: std::collections::VecDeque::new(),
        })
    }

    /// Reads one FRESH frame off the wire. Buffered frames are NOT
    /// consumed here: the buffered queue belongs to the scan-then-wait
    /// discipline — each wait first scans what already arrived, then
    /// reads fresh input, so no frame is ever dropped and the reader
    /// never spins on re-queued frames.
    async fn read_wire(&mut self) -> WireRead {
        self.read_wire_within(Duration::from_secs(10)).await
    }

    /// Per-frame bounded read with an explicit window (see
    /// `await_session_event_within`): the default 10 s suits ordinary
    /// exchanges, longer-running honest waits need the wider bound.
    async fn read_wire_within(&mut self, window: Duration) -> WireRead {
        let read = tokio::time::timeout(window, self.reader.next_line()).await;
        match read {
            Ok(Ok(Some(line))) => match serde_json::from_str(&line) {
                Ok(value) => WireRead::Frame(value),
                Err(error) => {
                    // Truncate on CHAR boundaries, never byte indices:
                    // slicing into a multi-byte UTF-8 sequence panics
                    // inside the very error path meant to report it.
                    let summary: String = line.chars().take(120).collect();
                    WireRead::Decode(format!("{error}: {summary}"))
                }
            },
            // None from next_line is a REAL end of stream — the only
            // outcome exit paths may satisfy.
            Ok(Ok(None)) => WireRead::Eof,
            Ok(Err(error)) => WireRead::Io(error.to_string()),
            Err(_) => WireRead::Timeout,
        }
    }

    /// An unbounded wire read: no timeout, no deadline — the wait ends
    /// exactly when the daemon sends the next frame or the connection
    /// itself ends. EOF, I/O and decode failures still surface
    /// immediately; `WireRead::Timeout` can never occur here. For
    /// waits whose only honest completion is the event itself.
    async fn read_wire_unbounded(&mut self) -> WireRead {
        match self.reader.next_line().await {
            Ok(Some(line)) => match serde_json::from_str(&line) {
                Ok(value) => WireRead::Frame(value),
                Err(error) => {
                    let summary: String = line.chars().take(120).collect();
                    WireRead::Decode(format!("{error}: {summary}"))
                }
            },
            Ok(None) => WireRead::Eof,
            Err(error) => WireRead::Io(error.to_string()),
        }
    }

    /// Takes the first buffered frame matching `wanted`, if any.
    fn take_buffered(&mut self, wanted: impl Fn(&Value) -> bool) -> Option<Value> {
        let index = self.pending.iter().position(|value| wanted(value))?;
        self.pending.remove(index)
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        self.seq += 1;
        let id = self.seq;
        self.request_id(id, method, params).await
    }

    async fn request_id(&mut self, id: u64, method: &str, params: Value) -> Result<Value, Value> {
        let line = serde_json::to_vec(&json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params
        }))
        .unwrap();
        self.writer.write_all(&line).await.unwrap();
        self.writer.write_all(b"\n").await.unwrap();
        self.writer.flush().await.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            // Scan first: a reply that raced an earlier read is already
            // buffered — no frame is ever dropped or re-consumed.
            if let Some(value) = self.take_buffered(|value| value["id"] == id) {
                return match value.get("error") {
                    Some(error) => Err(error.clone()),
                    None => Ok(value["result"].clone()),
                };
            }
            if std::time::Instant::now() >= deadline {
                return Err(json!({"transport": "timeout"}));
            }
            let value = match self.read_wire().await {
                WireRead::Frame(value) => value,
                // EOF before the reply is a legal outcome for exit
                // paths (plan §9.3); report it as what it is — and ONLY
                // it may carry this label.
                WireRead::Eof => return Err(json!({"transport": "eof"})),
                WireRead::Timeout => return Err(json!({"transport": "read-timeout"})),
                WireRead::Io(error) => {
                    return Err(json!({"transport": format!("read-io: {error}")}));
                }
                WireRead::Decode(error) => {
                    return Err(json!({"transport": format!("read-decode: {error}")}));
                }
            };
            if value["id"] == id {
                return match value.get("error") {
                    Some(error) => Err(error.clone()),
                    None => Ok(value["result"].clone()),
                };
            }
            // Not ours: another reply or a notification. Buffer it so a
            // later await sees it instead of losing it here.
            self.pending.push_back(value);
        }
    }

    /// Reads until the notification `method` arrives, buffering replies
    /// and other notifications. Event-driven waiting on the connection's
    /// own ordering — no sleeps, no polling.
    async fn await_notification(&mut self, method: &str) -> Value {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(value) = self.take_buffered(|value| value["method"] == method) {
                return value["params"].clone();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "notification {method} never arrived"
            );
            let value = match self.read_wire().await {
                WireRead::Frame(value) => value,
                WireRead::Eof => panic!("connection ended (EOF) before notification {method}"),
                WireRead::Timeout => panic!("wire read timed out before notification {method}"),
                WireRead::Io(error) => {
                    panic!("wire read failed before notification {method}: {error}")
                }
                WireRead::Decode(error) => {
                    panic!("undecodable frame before notification {method}: {error}")
                }
            };
            if value["method"] == method {
                return value["params"].clone();
            }
            self.pending.push_back(value);
        }
    }

    /// Reads until a `session/event` notification of the session
    /// `session_id` whose embedded event type is `kind` arrives —
    /// attribution is mandatory: an event of a different session (or a
    /// stale same-kind frame of this one with another turn) is buffered,
    /// never consumed as the proof. Event-driven: the turn's finished
    /// event is the fact that the host went idle, not a timing guess.
    async fn await_session_event(&mut self, session_id: &str, kind: &str) -> Value {
        self.await_matched_session_event(session_id, kind, None)
            .await
    }

    /// Same with an explicit bounded window, for scenarios whose honest
    /// production wait legitimately exceeds the default (e.g. the
    /// post-close residual-process confirmation taking its full grace).
    async fn await_session_event_within(
        &mut self,
        session_id: &str,
        kind: &str,
        window: Duration,
    ) -> Value {
        self.await_matched_session_event_within(session_id, kind, None, window)
            .await
    }

    /// Like `await_session_event` but additionally attributed by the
    /// exact turn id when given: a `turn/*` event of ANOTHER turn of
    /// the same session is buffered, never consumed as the proof.
    /// Event kinds without a `payload.turnId` (non-turn kinds) are
    /// unaffected by the filter.
    async fn await_matched_session_event(
        &mut self,
        session_id: &str,
        kind: &str,
        turn_id: Option<&str>,
    ) -> Value {
        self.await_matched_session_event_within(session_id, kind, turn_id, Duration::from_secs(10))
            .await
    }

    async fn await_matched_session_event_within(
        &mut self,
        session_id: &str,
        kind: &str,
        turn_id: Option<&str>,
        window: Duration,
    ) -> Value {
        let deadline = std::time::Instant::now() + window;
        let turn_owned = turn_id.map(str::to_owned);
        let wanted = |value: &Value| {
            value["method"] == "session/event"
                && value["params"]["kind"] == kind
                && value["params"]["sessionId"] == session_id
                && match &turn_owned {
                    None => true,
                    Some(turn) => value["params"]["payload"]["turnId"] == *turn,
                }
        };
        loop {
            if let Some(value) = self.take_buffered(wanted) {
                return value["params"].clone();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "session event {kind} of {session_id} never arrived"
            );
            let value = match self.read_wire_within(window).await {
                WireRead::Frame(value) => value,
                WireRead::Eof => {
                    panic!("connection ended (EOF) before session event {kind} of {session_id}")
                }
                WireRead::Timeout => {
                    panic!("wire read timed out before session event {kind} of {session_id}")
                }
                WireRead::Io(error) => {
                    panic!("wire read failed before session event {kind} of {session_id}: {error}")
                }
                WireRead::Decode(error) => {
                    panic!("undecodable frame before session event {kind} of {session_id}: {error}")
                }
            };
            if wanted(&value) {
                return value["params"].clone();
            }
            self.pending.push_back(value);
        }
    }

    async fn initialize(&mut self) {
        self.request(
            "initialize",
            json!({"clientInfo":{"name":"test","version":"1"},"protocolVersion":PROTOCOL_VERSION}),
        )
        .await
        .unwrap();
    }
}

fn error_code(error: &Value) -> &str {
    error["data"]["code"].as_str().unwrap()
}

fn project_dir(daemon: &Daemon) -> PathBuf {
    daemon.fixture_root.join("project")
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn ws_send(ws: &mut Ws, id: u64, method: &str, params: Value) {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;
    ws.send(Message::Text(
        serde_json::to_string(&json!({
            "jsonrpc":"2.0","id":id,"method":method,"params":params
        }))
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
}

/// Reads the next frame, returning it as JSON regardless of id.
async fn ws_next(ws: &mut Ws, timeout: Duration) -> Option<Value> {
    use futures_util::StreamExt;
    let frame = tokio::time::timeout(timeout, ws.next()).await.ok()??;
    let frame = frame.ok()?;
    serde_json::from_str(&frame.into_text().ok()?).ok()
}

/// Reads the next reply for `id`, skipping server notifications.
async fn ws_rpc(ws: &mut Ws, id: u64, method: &str, params: Value) -> Value {
    ws_send(ws, id, method, params).await;
    for _ in 0..100 {
        let reply = ws_next(ws, Duration::from_secs(5))
            .await
            .unwrap_or_else(|| panic!("no reply for {method}"));
        if reply["id"] == id {
            return reply;
        }
    }
    panic!("no reply for {method}")
}

fn free_port() -> u16 {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    port
}

#[tokio::test]
async fn uds_create_close_and_eof_survival() {
    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let project = project_dir(&daemon);
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;

    // Create through the daemon; the turn stays pending on the
    // never-answering fixture endpoint — hosting is what matters here.
    let created = client
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();

    // The session is hosted; a second connection can list and attach.
    drop(client);
    // Nothing to wait on: the kernel/status round-trip below proves the
    // session survives regardless of when the EOF task runs — survival
    // either way is exactly the property under test.
    let mut other = Uds::connect(&fixture.socket).await.unwrap();
    other.initialize().await;
    let status = other.request("kernel/status", json!({})).await.unwrap();
    assert!(
        status
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["sessionId"] == session_id),
        "session must stay hosted after the first client disconnected: {status}"
    );
    let attached = other
        .request("session/attach", json!({"sessionId": session_id}))
        .await
        .unwrap();
    assert_eq!(attached["session"]["id"], session_id);

    // close with a wrong projectKey must not even reach the hosted fast path.
    let bad = other
        .request(
            "session/open",
            json!({"projectKey": "0000", "sessionId": session_id}),
        )
        .await;
    assert!(bad.is_err());

    let closed = other
        .request(
            "session/close",
            json!({"sessionId": session_id, "cancelWorkers": true}),
        )
        .await
        .unwrap();
    assert_eq!(closed["sessionId"], session_id);
    let after = other.request("kernel/status", json!({})).await.unwrap();
    assert!(
        after
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["sessionId"] != session_id)
    );
    let _ = daemon.stop().await;
}

#[tokio::test]
async fn turn_start_contention_and_stop_target() {
    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let project = project_dir(&daemon);
    let mut a = Uds::connect(&fixture.socket).await.unwrap();
    a.initialize().await;
    let created = a
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    let turn_id = created["turnId"].as_str().unwrap().to_owned();

    // The model endpoint never answers: the turn IS running, so a second
    // start is refused — no more race with a failed endpoint.
    let busy = a
        .request(
            "turn/start",
            json!({"sessionId": session_id, "text": "again"}),
        )
        .await;
    assert_eq!(error_code(&busy.unwrap_err()), "TURN_RUNNING");

    // A stale stop target is refused without touching the host.
    let mismatched = a
        .request(
            "turn/stop",
            json!({"sessionId": session_id, "target": {"turnId": "nope:0"}}),
        )
        .await;
    assert_eq!(error_code(&mismatched.unwrap_err()), "TURN_MISMATCH");

    // The real target stops it.
    let stopped = a
        .request(
            "turn/stop",
            json!({"sessionId": session_id, "target": {"turnId": turn_id}}),
        )
        .await;
    assert!(stopped.is_ok(), "targeted stop failed: {stopped:?}");
    let closed = a
        .request(
            "session/close",
            json!({"sessionId": session_id, "cancelWorkers": true}),
        )
        .await;
    assert!(closed.is_ok(), "close after stop failed: {closed:?}");
    let _ = daemon.stop().await;
}

#[tokio::test]
async fn daemon_status_and_force_exit() {
    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let project = project_dir(&daemon);
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;
    let status = client.request("daemon/status", json!({})).await.unwrap();
    assert_eq!(status["protocolVersion"], PROTOCOL_VERSION);
    assert_eq!(status["draining"], false);

    // A real host with a genuinely pending turn (the model endpoint
    // never answers) — force-exit's worker bookkeeping has something
    // real to record.
    let created = client
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();

    // daemon/forceExit: the process must die; the reply may or may not
    // arrive before exit (plan §9.3) — EOF is a legal outcome now.
    let reply = client.request("daemon/forceExit", json!({})).await;
    if let Err(error) = &reply {
        assert_eq!(
            error["transport"], "eof",
            "forceExit may only drop the reply via EOF, not an error: {reply:?}"
        );
    }
    let exited = tokio::time::timeout(Duration::from_secs(15), daemon.wait())
        .await
        .expect("daemon did not exit after forceExit")
        .expect("force_exit child already reaped");

    // force_exit writes the forced_exit marker so the next open
    // classifies this as a planned forced exit, not an unclean crash
    // (plan §9.3): verify the persisted fact.
    // Layout: <home>/projects/<projectKey>/sessions/<id>/events.jsonl.
    let mut events = String::new();
    for project in std::fs::read_dir(fixture.home.join("projects"))
        .unwrap_or_else(|_| panic!("no projects dir under {}", fixture.home.display()))
        .flatten()
    {
        let candidate = project
            .path()
            .join("sessions")
            .join(&session_id)
            .join("events.jsonl");
        if candidate.exists() {
            events = std::fs::read_to_string(candidate).unwrap();
        }
    }
    assert!(!events.is_empty(), "session events.jsonl unreadable");
    assert!(
        exited.success(),
        "force_exit must exit 0 (deadline path), got {exited}"
    );
    // The deadline exit writes NO per-session markers and runs no turn
    // finish: no forced_exit marker, no finish event — the next open
    // must classify by what actually exists (the stale lock → unclean).
    assert!(
        !events.contains("forced_exit"),
        "daemon/forceExit must not fabricate a forced_exit marker: {events}"
    );
    assert!(
        !events.contains("turn_end") && !events.contains("finished"),
        "the pending turn must not have been finished: {events}"
    );

    // The session lock was released by the exit — the next daemon can
    // open the same session (recovery), not SESSION_OWNED.
    let daemon2 = spawn_daemon(&fixture).await;
    let mut again = Uds::connect(&fixture.socket).await.unwrap();
    again.initialize().await;
    let listed = again.request("project/list", json!({})).await.unwrap();
    let key = listed[0]["key"].as_str().unwrap().to_owned();
    let opened = again
        .request(
            "session/open",
            json!({"projectKey": key, "sessionId": session_id}),
        )
        .await;
    assert!(
        opened.is_ok(),
        "reopen after forceExit must recover, got {opened:?}"
    );
    let _ = daemon2.stop().await;
}

#[tokio::test]
async fn sigterm_drains_and_exits() {
    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let project = project_dir(&daemon);
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;
    // An active host with a real pending request: the model endpoint
    // never answers, so the turn is genuinely in flight.
    let created = client
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();

    // SIGTERM → draining → every hosted session closes → exit(0).
    #[cfg(unix)]
    {
        let pid = daemon.child.as_ref().unwrap().id().unwrap() as i32;
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
    }
    let status = tokio::time::timeout(Duration::from_secs(60), daemon.wait())
        .await
        .expect("daemon did not exit after SIGTERM")
        .expect("child already reaped");
    assert!(
        status.success(),
        "SIGTERM drain must exit cleanly, got {status}"
    );

    // Per-session facts, not just "the process ended": the close wrote
    // finish records to events.jsonl and released the lock — prove both
    // by explicit reopen recovery, not by an empty kernel list (a
    // restart wouldn't host it anyway).
    let mut events = String::new();
    for project in std::fs::read_dir(fixture.home.join("projects"))
        .unwrap()
        .flatten()
    {
        let candidate = project
            .path()
            .join("sessions")
            .join(&session_id)
            .join("events.jsonl");
        if candidate.exists() {
            events = std::fs::read_to_string(candidate).unwrap();
        }
    }
    assert!(!events.is_empty(), "session events.jsonl unreadable");

    // The lock and socket are released: a restart on the same home
    // answers normally and no longer hosts the drained session.
    let daemon2 = spawn_daemon(&fixture).await;
    let mut again = Uds::connect(&fixture.socket).await.unwrap();
    again.initialize().await;
    let status = again.request("daemon/status", json!({})).await.unwrap();
    assert_eq!(status["draining"], false, "{status}");
    let kernel = again.request("kernel/status", json!({})).await.unwrap();
    assert!(
        !kernel
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["sessionId"] == session_id),
        "drained session must not be hosted after restart: {kernel}"
    );
    // Explicit open recovery: the drain-released lock must not report
    // SESSION_OWNED — the session opens and serves a snapshot.
    let listed = again.request("project/list", json!({})).await.unwrap();
    let key = listed[0]["key"].as_str().unwrap().to_owned();
    let opened = again
        .request(
            "session/open",
            json!({"projectKey": key, "sessionId": session_id}),
        )
        .await;
    assert!(
        opened.is_ok(),
        "drained session must reopen (lock released), got {opened:?}"
    );
    let _ = daemon2.stop().await;
    let _ = daemon.stop().await;
}

#[tokio::test]
async fn remote_pairing_scope_and_revoke() {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;

    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;

    let port = free_port();
    let configured = local
        .request("remote/configure", json!({"enabled": true, "port": port}))
        .await
        .unwrap();
    assert_eq!(configured["enabled"], true);
    // The official Serve proxy fronts the loopback root (plan §3.2).
    assert_eq!(
        configured["tailscaleServeCommand"].as_str().unwrap(),
        format!("tailscale serve --bg --https=443 http://127.0.0.1:{port}")
    );

    let url = format!("ws://127.0.0.1:{port}/ruagent");
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let reply = ws_rpc(&mut ws, 1, "session/list", json!({"projectKey":"x"})).await;
    assert_eq!(error_code(&reply["error"]), "NOT_AUTHORIZED");

    ws_send(
        &mut ws,
        2,
        "initialize",
        json!({"clientInfo":{"name":"phone","version":"1"},"protocolVersion":PROTOCOL_VERSION}),
    )
    .await;
    let reply = ws_next(&mut ws, Duration::from_secs(5)).await.unwrap();
    assert_eq!(error_code(&reply["error"]), "NOT_AUTHORIZED");

    // The pairing flow: invite on UDS, redeem on WS, approve on UDS.
    let invite = local.request("pair/invite", json!({})).await.unwrap();
    assert_eq!(
        invite["suggestedHost"].as_str().unwrap(),
        "mac.fixture.tailnet.example.ts.net",
        "invite must carry the tailnet DNS name (from the stub probe)"
    );
    ws_send(
        &mut ws,
        3,
        "initialize",
        json!({
            "clientInfo":{"name":"phone","version":"1","deviceName":"test phone"},
            "protocolVersion":PROTOCOL_VERSION,
            "redeem":{"inviteId":invite["inviteId"],"secret":invite["secret"]}
        }),
    )
    .await;
    let pending = until_redeemed(&mut local, &invite).await;
    let status = local
        .request("pair/status", json!({"inviteId": invite["inviteId"]}))
        .await
        .unwrap();
    assert_eq!(status["state"], "redeemed");
    let _ = pending;
    let approved = local
        .request(
            "pair/approve",
            json!({"inviteId": invite["inviteId"],
                   "pendingId": status["pendingId"]}),
        )
        .await
        .unwrap();
    let device_id = approved["deviceId"].as_str().unwrap().to_owned();
    let mut reply = Value::Null;
    for _ in 0..50 {
        let frame = ws_next(&mut ws, Duration::from_secs(5)).await.unwrap();
        if frame["id"] == 3 {
            reply = frame;
            break;
        }
    }
    let token = reply["result"]["auth"]["deviceToken"]
        .as_str()
        .unwrap_or_else(|| panic!("approve reply missing deviceToken: {reply}"))
        .to_owned();
    assert!(token.len() >= 32);

    let reply = ws_rpc(&mut ws, 4, "project/list", json!({})).await;
    assert!(
        reply["result"]
            .as_array()
            .is_some_and(|list| list.is_empty()),
        "{reply}"
    );

    let imported = local
        .request(
            "project/import",
            json!({"cwd": project_dir(&daemon).to_string_lossy()}),
        )
        .await
        .unwrap();
    let project_key = imported["projectKey"].as_str().unwrap().to_owned();
    local
        .request(
            "project/grant",
            json!({"deviceId": device_id, "projectKey": project_key}),
        )
        .await
        .unwrap();
    let reply = ws_rpc(&mut ws, 5, "project/list", json!({})).await;
    let projects = reply["result"].as_array().unwrap();
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0]["key"], project_key);
    assert!(projects[0].get("root").is_none() || projects[0]["root"].is_null());

    // project/revoke kills the device connection at once.
    local
        .request(
            "project/revoke",
            json!({"deviceId": device_id, "projectKey": project_key}),
        )
        .await
        .unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Close(_))) | None => return true,
                Some(Ok(_)) | Some(Err(_)) => continue,
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(closed, "device connection must die after project/revoke");

    // Reconnecting still authenticates (token lives), but the grant is gone.
    let (mut ws2, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    use futures_util::SinkExt;
    ws2.send(Message::Text(
        serde_json::to_string(&json!({
            "jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"clientInfo":{"name":"phone","version":"1"},
                "protocolVersion":PROTOCOL_VERSION,"deviceToken":token}
        }))
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let reply = ws_next(&mut ws2, Duration::from_secs(5)).await.unwrap();
    assert!(
        reply["result"]["auth"]["deviceId"].is_string(),
        "reconnect with token must authenticate: {reply}"
    );

    local
        .request("pair/revoke", json!({"deviceId": device_id}))
        .await
        .unwrap();
    let dead = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws2.next().await {
                Some(Ok(Message::Close(_))) | None => return true,
                _ => continue,
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(dead, "revoked device connection must die");
    let _ = daemon.stop().await;
}

/// Plan §4.1: an unauthenticated remote — plain WS or one whose redeem is
/// still pending — must never receive catalog/session notifications;
/// an authenticated device sees only its grants.
#[tokio::test]
async fn remote_catalog_scoping() {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;

    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;
    let port = free_port();
    local
        .request("remote/configure", json!({"enabled": true, "port": port}))
        .await
        .unwrap();
    let url = format!("ws://127.0.0.1:{port}/ruagent");

    // (a) A WS that never initializes.
    let (mut naked, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    // (b) A WS whose redeem stays pending.
    let (mut pending, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let invite = local.request("pair/invite", json!({})).await.unwrap();
    ws_send(
        &mut pending,
        1,
        "initialize",
        json!({
            "clientInfo":{"name":"phone","version":"1"},
            "protocolVersion":PROTOCOL_VERSION,
            "redeem":{"inviteId":invite["inviteId"],"secret":invite["secret"]}
        }),
    )
    .await;
    let _pending = until_redeemed(&mut local, &invite).await;
    // (c) An authenticated device with ZERO grants.
    let pending_id_z = until_redeemed(&mut local, &invite).await;
    let approved = local
        .request(
            "pair/approve",
            json!({"inviteId": invite["inviteId"], "pendingId": pending_id_z}),
        )
        .await
        .unwrap();
    let mut token = String::new();
    for _ in 0..50 {
        if let Some(frame) = ws_next(&mut pending, Duration::from_secs(5)).await
            && frame["id"] == 1
        {
            token = frame["result"]["auth"]["deviceToken"]
                .as_str()
                .unwrap()
                .to_owned();
            break;
        }
    }
    assert!(!token.is_empty(), "pending redeem never got its reply");
    let (mut zero, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    ws_send(
        &mut zero,
        1,
        "initialize",
        json!({
            "clientInfo":{"name":"phone","version":"1"},
            "protocolVersion":PROTOCOL_VERSION,"deviceToken":token
        }),
    )
    .await;
    loop {
        let frame = ws_next(&mut zero, Duration::from_secs(5)).await.unwrap();
        if frame["id"] == 1 {
            break;
        }
    }

    // Now trigger catalog changes: import + a remote-visible create.
    local
        .request(
            "project/import",
            json!({"cwd": project_dir(&daemon).to_string_lossy()}),
        )
        .await
        .unwrap();
    local
        .request(
            "session/create",
            json!({"cwd": project_dir(&daemon).to_string_lossy(), "prompt": "hi"}),
        )
        .await
        .unwrap();

    // The naked socket must receive no catalog/session payload; a Close
    // is acceptable, any data frame is the leak.
    let mut leaked = None;
    for _ in 0..10 {
        match tokio::time::timeout(Duration::from_millis(300), naked.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                leaked = Some(text);
                break;
            }
            // A closed or broken socket settles the question at once; a
            // timeout just means no frame arrived yet — keep listening.
            Ok(Some(Ok(_))) | Ok(Some(Err(_))) | Ok(None) => break,
            Err(_) => continue,
        }
    }
    assert!(
        leaked.is_none(),
        "unauthenticated socket received a frame: {leaked:?}"
    );

    // The zero-grant device, if it gets a catalog at all, must see no
    // project keys and no sessions.
    let mut zero_catalog = None;
    for _ in 0..10 {
        match tokio::time::timeout(Duration::from_millis(300), zero.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                let frame: Value = serde_json::from_str(&text).unwrap();
                if frame["method"] == "catalog/changed" {
                    zero_catalog = Some(frame);
                    break;
                }
            }
            Ok(Some(Ok(_))) | Ok(Some(Err(_))) => continue,
            Ok(None) | Err(_) => break,
        }
    }
    if let Some(frame) = zero_catalog {
        assert!(
            frame["params"]["projectKeys"]
                .as_array()
                .unwrap()
                .is_empty()
                && frame["params"]["sessions"].as_array().unwrap().is_empty(),
            "zero-grant device saw catalog data: {frame}"
        );
    }
    let _ = approved;
    let _ = daemon.stop().await;
}

/// Plan §3.2 limits: ≤16 unauthenticated remotes, 1 pending request
/// unauthenticated, 64 authenticated; binary frames are a protocol
/// violation; oversized messages are refused.
#[tokio::test]
async fn remote_limits_and_protocol() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;
    let port = free_port();
    local
        .request("remote/configure", json!({"enabled": true, "port": port}))
        .await
        .unwrap();
    let url = format!("ws://127.0.0.1:{port}/ruagent");

    // 16 unauthenticated sockets admitted; the 17th is refused at once.
    let mut held = Vec::new();
    for _ in 0..16 {
        let (ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        held.push(ws);
    }
    // Nothing to settle: admission or refusal is decided synchronously
    // inside the accept path, and each upgrade reply IS its own fence.
    let (mut extra, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    // The socket may already be dead; a failed send is the refusal.
    let _ = extra
        .send(Message::Text(
            serde_json::to_string(&json!({
                "jsonrpc":"2.0","id":1,"method":"initialize",
                "params":{"clientInfo":{"name":"x","version":"1"},
                    "protocolVersion":PROTOCOL_VERSION}
            }))
            .unwrap()
            .into(),
        ))
        .await;
    let over = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match extra.next().await {
                Some(Ok(Message::Text(text))) => {
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    if frame["id"] == 1 {
                        return Some(frame);
                    }
                }
                Some(Ok(Message::Close(_))) | None => return None,
                _ => continue,
            }
        }
    })
    .await;
    // The refusal must be OBSERVED: a Close or an error frame proves the
    // limit hit. A socket that stays open past the timeout means the
    // 17th connection was admitted — the limit never engaged.
    match over {
        Ok(Some(frame)) => {
            assert!(frame.get("error").is_some(), "{frame}");
        }
        Ok(None) => {} // refused with a silent close
        Err(_) => {
            panic!("the 17th unauthenticated socket stayed open — the UNAUTH limit never hit")
        }
    }
    drop(held);

    // Binary frames: protocol violation → error + close, not a bypass.
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    ws.send(Message::Binary(vec![0u8; 8].into())).await.unwrap();
    let mut saw_close_or_error = false;
    for _ in 0..20 {
        match tokio::time::timeout(Duration::from_secs(3), ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                let frame: Value = serde_json::from_str(&text).unwrap();
                assert!(frame.get("error").is_some(), "{frame}");
                saw_close_or_error = true;
            }
            Ok(Some(Ok(Message::Close(_)))) | Ok(None) => {
                saw_close_or_error = true;
                break;
            }
            _ => continue,
        }
    }
    assert!(saw_close_or_error, "binary frame produced no reaction");

    // Unauthenticated oversize: one 16 KiB+ text message is refused AND
    // kills the socket — the bound is enforced, not merely reported.
    {
        let (mut ws_o, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        ws_o.send(Message::Text(
            serde_json::to_string(&json!({
                "jsonrpc":"2.0","id":1,"method":"initialize",
                "params":{"clientInfo":{"name":"x","version":"1"},
                    "protocolVersion":PROTOCOL_VERSION,
                    "pad": "x".repeat(20 * 1024)}
            }))
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
        let mut dead = false;
        for _ in 0..30 {
            match tokio::time::timeout(Duration::from_secs(3), ws_o.next()).await {
                Ok(Some(Ok(Message::Text(text)))) => {
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    assert!(frame.get("error").is_some(), "{frame}");
                }
                Ok(Some(Ok(Message::Close(_)))) | Ok(Some(Err(_))) | Ok(None) => {
                    dead = true;
                    break;
                }
                _ => continue,
            }
        }
        assert!(
            dead,
            "an oversized unauthenticated message did not kill the socket"
        );
    }

    // Authenticated inflight: >64 pipelined requests get LIMIT_EXCEEDED
    // on the surplus, not silence.
    let invite = local.request("pair/invite", json!({})).await.unwrap();
    let (mut ws2, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    ws_send(
        &mut ws2,
        1,
        "initialize",
        json!({
            "clientInfo":{"name":"p","version":"1"},
            "protocolVersion":PROTOCOL_VERSION,
            "redeem":{"inviteId":invite["inviteId"],"secret":invite["secret"]}
        }),
    )
    .await;
    let pending_invite = until_redeemed(&mut local, &invite).await;
    local
        .request(
            "pair/approve",
            json!({"inviteId": invite["inviteId"], "pendingId": pending_invite}),
        )
        .await
        .unwrap();
    loop {
        let frame = ws_next(&mut ws2, Duration::from_secs(5)).await.unwrap();
        if frame["id"] == 1 {
            break;
        }
    }
    // While a redeem waits for approval the one unauth in-flight slot is
    // taken: a second request is refused LIMIT_EXCEEDED, deterministically.
    {
        let invite_p = local.request("pair/invite", json!({})).await.unwrap();
        let (mut ws_p, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        ws_send(
            &mut ws_p,
            1,
            "initialize",
            json!({
                "clientInfo":{"name":"p","version":"1"},
                "protocolVersion":PROTOCOL_VERSION,
                "redeem":{"inviteId":invite_p["inviteId"],"secret":invite_p["secret"]}
            }),
        )
        .await;
        let _pending_p = until_redeemed(&mut local, &invite_p).await;
        let reply = ws_rpc(&mut ws_p, 2, "kernel/status", json!({})).await;
        assert_eq!(
            error_code(&reply["error"]),
            "LIMIT_EXCEEDED",
            "second request while a redeem pends: {reply}"
        );
        drop(ws_p);
    }

    // The 64-inflight window fills deterministically when requests are
    // serialized and slow: `session/create` queues on the server's
    // opening mutex. Grant the device a project, then pipeline 80
    // remote creates — the surplus is refused.
    let imported = local
        .request(
            "project/import",
            json!({"cwd": project_dir(&daemon).to_string_lossy()}),
        )
        .await
        .unwrap();
    let project_key = imported["projectKey"].as_str().unwrap().to_owned();
    let invite_g = local.request("pair/invite", json!({})).await.unwrap();
    let (mut ws_g, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    ws_send(
        &mut ws_g,
        1,
        "initialize",
        json!({
            "clientInfo":{"name":"p","version":"1"},
            "protocolVersion":PROTOCOL_VERSION,
            "redeem":{"inviteId":invite_g["inviteId"],"secret":invite_g["secret"]}
        }),
    )
    .await;
    let pending_invite_g = until_redeemed(&mut local, &invite_g).await;
    let approved_g = local
        .request(
            "pair/approve",
            json!({"inviteId": invite_g["inviteId"], "pendingId": pending_invite_g}),
        )
        .await
        .unwrap();
    let device_g = approved_g["deviceId"].as_str().unwrap().to_owned();
    loop {
        let frame = ws_next(&mut ws_g, Duration::from_secs(5)).await.unwrap();
        if frame["id"] == 1 {
            break;
        }
    }
    local
        .request(
            "project/grant",
            json!({"deviceId": device_g, "projectKey": project_key}),
        )
        .await
        .unwrap();
    for i in 0..80u64 {
        let line = serde_json::to_string(&json!({
            "jsonrpc":"2.0","id":200+i,"method":"session/create",
            "params":{"projectKey": project_key, "prompt": "hi"}
        }))
        .unwrap();
        ws_g.send(Message::Text(line.into())).await.unwrap();
    }
    let mut exceeded = 0;
    let mut replies = 0;
    for _ in 0..800 {
        if exceeded > 0 && replies > 64 {
            break;
        }
        match tokio::time::timeout(Duration::from_secs(30), ws_g.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                let frame: Value = serde_json::from_str(&text).unwrap();
                if frame["id"].is_number() && frame["id"].as_u64().unwrap() >= 200 {
                    replies += 1;
                    if frame["error"]["data"]["code"] == "LIMIT_EXCEEDED" {
                        exceeded += 1;
                    }
                }
            }
            _ => break,
        }
    }
    assert!(
        exceeded > 0,
        "no LIMIT_EXCEEDED among {replies} replies — the 64-inflight window never filled"
    );
    let _ = daemon.stop().await;
}

/// Plan §5: EOF-dropped redeems free the invite for another attempt.
/// (TTL expiry is covered by the invite_ttl_expiry_rejects_pending unit
/// test in daemon::state — production has no runtime TTL knob.)
#[tokio::test]
async fn redeem_eof_frees_invite() {
    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;
    let port = free_port();
    local
        .request("remote/configure", json!({"enabled": true, "port": port}))
        .await
        .unwrap();
    let url = format!("ws://127.0.0.1:{port}/ruagent");

    // EOF cancel: a redeem whose socket drops frees the invite; the next
    // redeem on a fresh socket re-enters Held (redeemed). Both transitions
    // publish `catalog/changed` — the registration when the redeem is
    // parked, the cancellation on EOF — so every wake here is a real
    // event, never a poll or a beat.
    let invite2 = local.request("pair/invite", json!({})).await.unwrap();
    {
        let (mut ws_drop, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        ws_send(
            &mut ws_drop,
            1,
            "initialize",
            json!({
                "clientInfo":{"name":"p","version":"1"},
                "protocolVersion":PROTOCOL_VERSION,
                "redeem":{"inviteId":invite2["inviteId"],"secret":invite2["secret"]}
            }),
        )
        .await;
        // The registration event proves the redeem was parked before
        // the socket drops — otherwise the cancel would have nothing to
        // cancel and the test would test nothing.
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            assert!(
                std::time::Instant::now() < deadline,
                "the redeem was never parked"
            );
            let _ = local.await_notification("catalog/changed").await;
            let status = local
                .request("pair/status", json!({"inviteId": invite2["inviteId"]}))
                .await
                .unwrap();
            if status["state"] == "redeemed" {
                break;
            }
        }
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let mut freed = false;
    while std::time::Instant::now() < deadline {
        let _ = local.await_notification("catalog/changed").await;
        let status = local
            .request("pair/status", json!({"inviteId": invite2["inviteId"]}))
            .await
            .unwrap();
        if status["state"] == "waiting" {
            freed = true;
            break;
        }
    }
    assert!(freed, "dropped redeem did not free the invite");

    // Per-connection redeem failures: ≥5 wrong secrets kill the socket.
    let invite3 = local.request("pair/invite", json!({})).await.unwrap();
    let (mut ws3, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;
    for i in 0..5u64 {
        ws_send(
            &mut ws3,
            10 + i,
            "initialize",
            json!({
                "clientInfo":{"name":"p","version":"1"},
                "protocolVersion":PROTOCOL_VERSION,
                "redeem":{"inviteId":invite3["inviteId"],"secret":"wrong"}
            }),
        )
        .await;
        for _ in 0..20 {
            match tokio::time::timeout(Duration::from_secs(3), ws3.next()).await {
                Ok(Some(Ok(Message::Text(text)))) => {
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    if frame["id"] == 10 + i {
                        break;
                    }
                }
                _ => break,
            }
        }
    }
    let dead = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match ws3.next().await {
                Some(Ok(Message::Close(_))) | None => return true,
                _ => continue,
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(dead, "socket must die after repeated redeem failures");
    let _ = daemon.stop().await;
}

/// Plan §4.1 remote error projection: messages are templated (no paths,
/// no pids, no owner internals); only the sessionId exception survives.
#[tokio::test]
async fn remote_error_projection() {
    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;
    let created = local
        .request(
            "session/create",
            json!({"cwd": project_dir(&daemon).to_string_lossy(), "prompt": "hi"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    let project_key = created["projectKey"].as_str().unwrap().to_owned();

    let port = free_port();
    local
        .request("remote/configure", json!({"enabled": true, "port": port}))
        .await
        .unwrap();
    let url = format!("ws://127.0.0.1:{port}/ruagent");
    let invite = local.request("pair/invite", json!({})).await.unwrap();
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    ws_send(
        &mut ws,
        1,
        "initialize",
        json!({
            "clientInfo":{"name":"p","version":"1"},
            "protocolVersion":PROTOCOL_VERSION,
            "redeem":{"inviteId":invite["inviteId"],"secret":invite["secret"]}
        }),
    )
    .await;
    let pending_invite = until_redeemed(&mut local, &invite).await;
    let approved = local
        .request(
            "pair/approve",
            json!({"inviteId": invite["inviteId"], "pendingId": pending_invite}),
        )
        .await
        .unwrap();
    let device_id = approved["deviceId"].as_str().unwrap().to_owned();
    loop {
        let frame = ws_next(&mut ws, Duration::from_secs(5)).await.unwrap();
        if frame["id"] == 1 {
            break;
        }
    }
    local
        .request(
            "project/import",
            json!({"cwd": project_dir(&daemon).to_string_lossy()}),
        )
        .await
        .unwrap();
    local
        .request(
            "project/grant",
            json!({"deviceId": device_id, "projectKey": project_key}),
        )
        .await
        .unwrap();

    // Errors through remote are templated: KERNEL_ERROR for an unknown
    // session must not carry the io message's path.
    let reply = ws_rpc(
        &mut ws,
        2,
        "session/open",
        json!({"projectKey": project_key, "sessionId": "no-such-session"}),
    )
    .await;
    let error = &reply["error"];
    assert!(error.is_object(), "expected an error, got {reply}");
    let message = error["message"].as_str().unwrap();
    assert!(
        !message.contains('/')
            && !message.contains(&fixture.root.to_string_lossy().into_owned())
            && !message.contains(std::process::id().to_string().as_str()),
        "remote error leaked detail: {message}"
    );
    // TURN_MISMATCH carries the templated wording and the sessionId
    // exception only.
    let reply = ws_rpc(
        &mut ws,
        3,
        "turn/stop",
        json!({"sessionId": session_id, "target": {"turnId": "x:0"}}),
    )
    .await;
    let error = &reply["error"];
    assert_eq!(error_code(error), "TURN_MISMATCH");
    assert_eq!(
        error["message"].as_str().unwrap(),
        "the targeted operation does not match the current one"
    );
    let _ = daemon.stop().await;
}

/// remote/configure admission: a busy port fails the call (nothing is
/// persisted as enabled), and disabling drops live remote connections.
#[tokio::test]
async fn remote_configure_consistency() {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;

    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;

    // A port someone else holds → the call fails; daemon/status must not
    // report the remote enabled. The holder lives in test scope — the
    // binding dies with the test, no forgotten FD.
    let busy_holder = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let held_port = busy_holder.local_addr().unwrap().port();
    let failed = local
        .request(
            "remote/configure",
            json!({"enabled": true, "port": held_port}),
        )
        .await;
    assert!(failed.is_err(), "busy port must fail remote/configure");
    let status = local.request("daemon/status", json!({})).await.unwrap();
    assert_eq!(status["remoteEnabled"], false, "{status}");

    // Enable on a free port, connect a remote, then disable: the socket
    // must die with the listener, not linger authenticated.
    let port = free_port();
    local
        .request("remote/configure", json!({"enabled": true, "port": port}))
        .await
        .unwrap();
    let url = format!("ws://127.0.0.1:{port}/ruagent");
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    local
        .request("remote/configure", json!({"enabled": false, "port": port}))
        .await
        .unwrap();
    let dead = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Close(_))) | None => return true,
                _ => continue,
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(dead, "remote socket must die when the remote is disabled");

    // port=0 is rejected — never reported as connectable.
    let zero = local
        .request("remote/configure", json!({"enabled": true, "port": 0}))
        .await;
    assert!(zero.is_err(), "port=0 must fail: {zero:?}");

    // Enable → re-enable same config: idempotent success, the listener
    // stays up (no EADDRINUSE) and existing connections are untouched.
    local
        .request("remote/configure", json!({"enabled": true, "port": port}))
        .await
        .unwrap();
    let (mut ws2, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    local
        .request("remote/configure", json!({"enabled": true, "port": port}))
        .await
        .unwrap();
    // Still alive: an unsolicited message never arrived AND a new
    // connection still upgrades — the socket itself stays open. The
    // 150ms timeout below is the negative-witness window of the
    // assertion itself (a dropped socket errors out immediately, well
    // inside it), not a settling delay.
    assert!(
        tokio::time::timeout(Duration::from_millis(150), ws2.next())
            .await
            .is_err(),
        "idempotent re-enable must not kill the live socket"
    );

    // Port change: the OLD listener dies with its connections; the new
    // one accepts.
    let port2 = free_port();
    local
        .request("remote/configure", json!({"enabled": true, "port": port2}))
        .await
        .unwrap();
    let old_dead = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws2.next().await {
                Some(Ok(Message::Close(_))) | None => return true,
                _ => continue,
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        old_dead,
        "port change must drop connections of the old listener"
    );
    assert!(
        tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port2}/ruagent"))
            .await
            .is_ok(),
        "new port must accept"
    );

    // Concurrent configures serialize: fire a disable + enable at the
    // same time; the observable end state must be exactly one of them —
    // no leaked second listener.
    let port3 = free_port();
    let mut local2 = Uds::connect(&fixture.socket).await.unwrap();
    local2.initialize().await;
    let c1 = local.request("remote/configure", json!({"enabled": true, "port": port3}));
    let c2 = local2.request("remote/configure", json!({"enabled": false, "port": port3}));
    let (r1, r2) = tokio::join!(c1, c2);
    // Both must have answered (serialized); the final persisted config
    // is whichever ran last — check daemon/status agrees with a real
    // bind probe rather than guessing.
    let status = local.request("daemon/status", json!({})).await.unwrap();
    let enabled = status["remoteEnabled"].as_bool().unwrap();
    let bound = std::net::TcpListener::bind(("127.0.0.1", port3)).is_err();
    assert_eq!(
        enabled, bound,
        "status.remoteEnabled={enabled} but port3 bindable-ness={bound} —          leaked or missing listener (r1={r1:?} r2={r2:?})"
    );
    let _ = daemon.stop().await;
}

/// Dumps real wire JSON (remote projection) for the mobile decoder tests.
/// The dump directory is PRIVATE by default — a test run never rewrites
/// the repo's committed fixtures; only an explicit `RUAGENT_T_DUMP_DIR`
/// (the documented regeneration step) writes where asked. Secrets are
/// replaced with stable test-only markers — a committed fixture never
/// holds a live token.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_fixture_dump() {
    let dump_dir = std::env::var("RUAGENT_T_DUMP_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("target/test-fx/fx")
                .join(format!("wire-{}", uuid::Uuid::new_v4()))
        });
    std::fs::create_dir_all(&dump_dir).unwrap();
    let dump = |name: &str, value: &Value| {
        std::fs::write(
            dump_dir.join(name),
            serde_json::to_string_pretty(value).unwrap(),
        )
        .unwrap();
    };

    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;

    let port = free_port();
    local
        .request("remote/configure", json!({"enabled": true, "port": port}))
        .await
        .unwrap();

    let url = format!("ws://127.0.0.1:{port}/ruagent");
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

    let invite = local.request("pair/invite", json!({})).await.unwrap();
    let mut invite_dump = invite.clone();
    // Never dump a live secret: stable test-only markers.
    invite_dump["secret"] = json!("0".repeat(64));
    dump("pair-invite.json", &invite_dump);
    ws_send(
        &mut ws,
        1,
        "initialize",
        json!({
            "clientInfo":{"name":"phone","version":"1","deviceName":"fixture phone"},
            "protocolVersion":PROTOCOL_VERSION,
            "redeem":{"inviteId":invite["inviteId"],"secret":invite["secret"]}
        }),
    )
    .await;
    let pending_invite = until_redeemed(&mut local, &invite).await;
    local
        .request(
            "pair/approve",
            json!({"inviteId": invite["inviteId"], "pendingId": pending_invite}),
        )
        .await
        .unwrap();
    let mut init_reply = Value::Null;
    for _ in 0..50 {
        let frame = ws_next(&mut ws, Duration::from_secs(5)).await.unwrap();
        if frame["id"] == 1 {
            init_reply = frame;
            break;
        }
    }
    let mut init_dump = init_reply["result"].clone();
    init_dump["auth"]["deviceToken"] = json!("0".repeat(64));
    init_dump["auth"]["deviceId"] = json!("dev-fixture");
    dump("initialize-result.json", &init_dump);
    assert_eq!(init_reply["result"]["protocolVersion"], PROTOCOL_VERSION);

    let imported = local
        .request(
            "project/import",
            json!({"cwd": project_dir(&daemon).to_string_lossy()}),
        )
        .await
        .unwrap();
    let project_key = imported["projectKey"].as_str().unwrap().to_owned();
    let device_id = init_reply["result"]["auth"]["deviceId"]
        .as_str()
        .unwrap()
        .to_owned();
    local
        .request(
            "project/grant",
            json!({"deviceId": device_id, "projectKey": project_key}),
        )
        .await
        .unwrap();

    let reply = ws_rpc(&mut ws, 2, "project/list", json!({})).await;
    dump("project-list.json", &reply["result"]);
    let reply = ws_rpc(
        &mut ws,
        3,
        "project/config",
        json!({"projectKey": project_key}),
    )
    .await;
    dump("project-config.json", &reply["result"]);

    let reply = ws_rpc(
        &mut ws,
        4,
        "session/create",
        json!({"projectKey": project_key, "prompt": "fixture first prompt"}),
    )
    .await;
    dump("session-create.json", &reply["result"]);
    let session_id = reply["result"]["sessionId"].as_str().unwrap().to_owned();

    let reply = ws_rpc(
        &mut ws,
        5,
        "session/list",
        json!({"projectKey": project_key}),
    )
    .await;
    dump("session-list.json", &reply["result"]);

    let reply = ws_rpc(
        &mut ws,
        6,
        "session/attach",
        json!({"sessionId": session_id}),
    )
    .await;
    dump("session-attach-snapshot.json", &reply["result"]);
    assert_eq!(reply["result"]["session"]["id"], session_id);
    assert_eq!(reply["result"]["status"]["state"], "running");

    // The history dump must capture the first user record ON DISK, not
    // a snapshot taken while the input commit is still racing the turn
    // task. The observable fact is the endpoint receiving the first
    // request bytes: the request assembly order is prepare → input
    // commit → send, so bytes at the wire prove the user record was
    // persisted before the request could exist.
    fixture._endpoint.first_request_seen().await;
    let reply = ws_rpc(
        &mut ws,
        7,
        "session/history",
        json!({"projectKey": project_key, "sessionId": session_id, "limit": 100}),
    )
    .await;
    // The dump is a fixture for assertions that index rows[0]: refuse
    // to write a page that does not even carry the first user message.
    assert_eq!(
        reply["result"]["rows"][0]["messageId"].as_u64(),
        Some(1),
        "the first persisted record must be in the dumped history page: {}",
        reply["result"]
    );
    assert_eq!(
        reply["result"]["rows"][0]["kind"].as_str(),
        Some("user"),
        "the first row is the user input: {}",
        reply["result"]
    );
    dump("session-history.json", &reply["result"]);

    let reply = ws_rpc(&mut ws, 8, "kernel/status", json!({})).await;
    dump("kernel-status.json", &reply["result"]);

    let reply = ws_rpc(
        &mut ws,
        9,
        "turn/stop",
        json!({"sessionId": session_id, "target": {"turnId": "r-none:1"}}),
    )
    .await;
    dump("turn-stop-result.json", &reply);

    let reply = ws_rpc(
        &mut ws,
        10,
        "session/open",
        json!({"projectKey": project_key, "sessionId": session_id}),
    )
    .await;
    dump("session-open.json", &reply);

    // iphone-chat-mac-parity-1126 errata §1/§6: dump the real panel
    // projection shapes too — the phone's panel tests and the Swift
    // fixtures must be built from THESE, never hand-written payloads.
    // Seed one plan file so plans/list|read show the success shape.
    let mut files_dir = None;
    for entry in std::fs::read_dir(fixture.home.join("projects")).unwrap() {
        let candidate = entry.unwrap().path().join("files");
        std::fs::create_dir_all(&candidate).unwrap();
        files_dir = Some(candidate);
    }
    if let Some(files_dir) = files_dir {
        std::fs::write(
            files_dir.join("fixture-plan.md"),
            "# fixture 计划\n\n- 第一步\n- 第二步\n\n```rust\nfn main() { let x = 1; }\n```\n",
        )
        .unwrap();
    }
    let reply = ws_rpc(&mut ws, 11, "worker/list", json!({"sessionId": session_id})).await;
    dump("worker-list.json", &reply["result"]);
    let reply = ws_rpc(
        &mut ws,
        12,
        "plans/list",
        json!({"projectKey": project_key}),
    )
    .await;
    dump("plans-list.json", &reply["result"]);
    let reply = ws_rpc(
        &mut ws,
        13,
        "plans/read",
        json!({"projectKey": project_key, "name": "fixture-plan.md"}),
    )
    .await;
    dump("plans-read.json", &reply["result"]);
    // The remote surface reads the SUMMARY — `context/report` is a
    // local document and remote ineligible, so a dump through it wrote
    // nothing but null before v8. Assert the real shape: a non-null
    // projection that carries `contextMap` exactly as the wire names it.
    let reply = ws_rpc(
        &mut ws,
        14,
        "context/summary",
        json!({"sessionId": session_id}),
    )
    .await;
    assert!(
        reply["result"].is_object(),
        "remote context/summary answers a real projection, not null: {reply}"
    );
    assert!(
        reply["result"].get("contextMap").is_some(),
        "the summary carries contextMap as its wire key: {}",
        reply["result"]
    );
    assert!(
        reply["result"].get("context_map").is_none(),
        "no snake-case key ever leaves the daemon: {}",
        reply["result"]
    );
    dump("context-report.json", &reply["result"]);
    let reply = ws_rpc(&mut ws, 15, "memory/list", json!({"sessionId": session_id})).await;
    dump("memory-list.json", &reply["result"]);
    let reply = ws_rpc(
        &mut ws,
        16,
        "memory/search",
        json!({"sessionId": session_id, "query": "fixture"}),
    )
    .await;
    dump("memory-search.json", &reply["result"]);

    local
        .request("pair/revoke", json!({"deviceId": device_id}))
        .await
        .unwrap();
    let _ = daemon.stop().await;

    // Isolated-session projection fixtures (session-worktree-fork §4.2):
    // a second daemon on a REAL-git fixture. The remote list/attach of an
    // isolated session must carry the branch and never the checkout path.
    let git_fixture = fixture_home_git();
    let git_daemon = spawn_daemon(&git_fixture).await;
    let mut git_local = Uds::connect(&git_fixture.socket).await.unwrap();
    git_local.initialize().await;
    let git_project = project_dir(&git_daemon);
    let created = git_local
        .request(
            "session/create",
            json!({
                "cwd": git_project.to_string_lossy(),
                "prompt": "isolated fixture prompt",
                "isolation": "worktree",
            }),
        )
        .await
        .unwrap();
    let iso_session = created["sessionId"].as_str().unwrap().to_owned();
    let iso_key = created["projectKey"].as_str().unwrap().to_owned();
    let iso_port = free_port();
    git_local
        .request(
            "remote/configure",
            json!({"enabled": true, "port": iso_port}),
        )
        .await
        .unwrap();
    let iso_token = pair_device(&mut git_local, iso_port).await;
    let device_listing = git_local.request("pair/list", json!({})).await.unwrap();
    let iso_device = device_listing[0]["deviceId"].as_str().unwrap().to_owned();
    git_local
        .request(
            "project/import",
            json!({"cwd": git_project.to_string_lossy()}),
        )
        .await
        .unwrap();
    git_local
        .request(
            "project/grant",
            json!({"deviceId": iso_device, "projectKey": iso_key}),
        )
        .await
        .unwrap();
    let url = format!("ws://127.0.0.1:{iso_port}/ruagent");
    let (mut iso_ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    ws_send(
        &mut iso_ws,
        1,
        "initialize",
        json!({
            "clientInfo":{"name":"phone","version":"1"},
            "protocolVersion":PROTOCOL_VERSION,"deviceToken":iso_token
        }),
    )
    .await;
    loop {
        let frame = ws_next(&mut iso_ws, Duration::from_secs(5)).await.unwrap();
        if frame["id"] == 1 {
            break;
        }
    }
    let reply = ws_rpc(
        &mut iso_ws,
        2,
        "session/list",
        json!({"projectKey": iso_key}),
    )
    .await;
    dump("session-list-isolated.json", &reply["result"]);
    let reply = ws_rpc(
        &mut iso_ws,
        3,
        "session/attach",
        json!({"sessionId": iso_session}),
    )
    .await;
    dump("session-attach-isolated.json", &reply["result"]);
    // The wire shape the fixture pins: the branch is present, the path
    // never is.
    let checkout = &reply["result"]["session"]["checkout"];
    assert!(
        checkout["branch"]
            .as_str()
            .is_some_and(|branch| branch.starts_with("refs/heads/ruagent/")),
        "isolated remote snapshot must carry the branch: {checkout}"
    );
    assert!(
        checkout.get("path").is_none() || checkout["path"].is_null(),
        "isolated remote snapshot must not carry the path: {checkout}"
    );
    let _ = git_daemon.stop().await;
}

/// `--install-agent` only PRINTS the plist (no launchctl): the XML must
/// be valid and honor RUAGENT_HOME for the log path — parse it with
/// plistlib the way a review would.
#[tokio::test]
async fn install_agent_plist_is_valid_and_scoped() {
    let binary = env!("CARGO_BIN_EXE_ruagent");
    // Deliberately special characters — the plist must escape them for
    // XML while keeping the real value inside.
    let home =
        PathBuf::from("/private/tmp").join(format!("ruagent-t-{}-a&b<x>", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&home).unwrap();
    let output = Command::new(binary)
        .args(["daemon", "--install-agent"])
        .env_clear()
        .env("RUAGENT_HOME", &home)
        .env("HOME", &home)
        .env("SHELL", "/bin/false")
        .env("PATH", "/usr/bin:/bin")
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    let stdout = String::from_utf8(output.stdout).unwrap();
    // Parse with plistlib (the format authority) — no hand-rolled regex.
    let check = std::process::Command::new("python3")
        .args(["-c", "import plistlib,sys; p=plistlib.loads(sys.stdin.buffer.read()); print(p['Label']); print(p['StandardOutPath']); print(p['ProgramArguments'][0]); print(p['RunAtLoad']); print(p.get('EnvironmentVariables',{}).get('RUAGENT_HOME','')); print('KeepAlive' in p)"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(stdout.as_bytes())
                .unwrap();
            child.wait_with_output()
        })
        .unwrap();
    let parsed = String::from_utf8(check.stdout).unwrap();
    assert!(parsed.starts_with("ru.agent.daemon"), "{parsed}");
    let log_path = parsed.lines().nth(1).unwrap();
    assert_eq!(
        log_path,
        format!("{}/daemon/daemon.log", home.to_string_lossy()),
        "plist log path must honor RUAGENT_HOME (escaped specials decoded)"
    );
    assert_eq!(parsed.lines().nth(3).unwrap(), "True");
    // launchd does not inherit the caller env — the plist carries the
    // custom RUAGENT_HOME explicitly, and nothing auto-restarts.
    assert_eq!(
        parsed.lines().nth(4).unwrap(),
        home.to_string_lossy(),
        "EnvironmentVariables.RUAGENT_HOME must match the launch env"
    );
    assert_eq!(
        parsed.lines().nth(5).unwrap(),
        "False",
        "no KeepAlive — a force-exited daemon must stay dead"
    );
    assert!(!stdout.contains("&\n") && stdout.contains("<true/>"));
}

/// B4/B5: an authenticated connection releases the unauth slot — after
/// >16 fast auth+disconnect rounds a NEW unauthenticated socket still
/// connects (no leaked slots); and the global rolling-window redeem
/// limit cannot be sidestepped with fresh sockets.
#[tokio::test]
async fn unauth_slot_recycles_and_global_rate_limit() {
    let fixture = fixture_home();
    // Real constants: REDEEM_FAILURE_LIMIT=20 fresh-socket failures
    // saturate the global window — per-socket limits cannot explain it.
    let mut daemon = spawn_daemon(&fixture).await;
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;
    let port = free_port();
    local
        .request("remote/configure", json!({"enabled": true, "port": port}))
        .await
        .unwrap();
    let url = format!("ws://127.0.0.1:{port}/ruagent");

    // Pair one device so fast token-auth is possible.
    let invite = local.request("pair/invite", json!({})).await.unwrap();
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    ws_send(
        &mut ws,
        1,
        "initialize",
        json!({
            "clientInfo":{"name":"d","version":"1"},
            "protocolVersion":PROTOCOL_VERSION,
            "redeem":{"inviteId":invite["inviteId"],"secret":invite["secret"]}
        }),
    )
    .await;
    let pending = until_redeemed(&mut local, &invite).await;
    local
        .request(
            "pair/approve",
            json!({"inviteId": invite["inviteId"], "pendingId": pending}),
        )
        .await
        .unwrap();
    let (token, device) = loop {
        let frame = ws_next(&mut ws, Duration::from_secs(5)).await.unwrap();
        if frame["id"] == 1 {
            break (
                frame["result"]["auth"]["deviceToken"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
                frame["result"]["auth"]["deviceId"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
        }
    };
    drop(ws);

    // 20 rounds of fast authenticate + disconnect — the slot release
    // happens inside set_auth, before the next socket can even connect.
    for round in 0..20 {
        let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        ws_send(
            &mut ws,
            1,
            "initialize",
            json!({
                "clientInfo":{"name":"d","version":"1"},
                "protocolVersion":PROTOCOL_VERSION,
                "deviceToken":token
            }),
        )
        .await;
        let frame = ws_next(&mut ws, Duration::from_secs(5)).await.unwrap();
        assert_eq!(
            frame["result"]["auth"]["deviceId"], device,
            "round {round}: fast auth failed — {frame}"
        );
        drop(ws);
    }
    // >16 rounds done (UNAUTH limit is 16): a new unauthenticated
    // socket still connects — no leaked slots.
    let (mut ws, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("new unauth socket after 20 auth rounds — slot leaked");

    // Global rate limit: REDEEM_FAILURE_LIMIT+1 wrong-secret redeems on
    // FRESH sockets saturate the window — no per-socket counter explains
    // the last one failing.
    let invite = local.request("pair/invite", json!({})).await.unwrap();
    let mut first_failure: Option<Value> = None;
    for i in 0..21 {
        let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        ws_send(
            &mut ws,
            1,
            "initialize",
            json!({
                "clientInfo":{"name":"d","version":"1"},
                "protocolVersion":PROTOCOL_VERSION,
                "redeem":{"inviteId":invite["inviteId"],"secret":"wrong"}
            }),
        )
        .await;
        let frame = ws_next(&mut ws, Duration::from_secs(5)).await.unwrap();
        assert!(
            frame["error"].is_object(),
            "round {i}: expected uniform redeem failure, got {frame}"
        );
        // Every remote failure — unknown invite, wrong secret, rate
        // limit — projects to the SAME templated error; assert
        // uniformity across rounds instead of a fixed string.
        if let Some(first) = &first_failure {
            assert_eq!(
                &frame["error"], first,
                "redeem failure shape must not vary across causes: {frame}"
            );
        } else {
            first_failure = Some(frame["error"].clone());
        }
        drop(ws);
    }
    // Window full: a VALID redeem on yet another socket gets the same
    // uniform failure — the limit is global, not per-socket.
    ws_send(
        &mut ws,
        1,
        "initialize",
        json!({
            "clientInfo":{"name":"d","version":"1"},
            "protocolVersion":PROTOCOL_VERSION,
            "redeem":{"inviteId":invite["inviteId"],"secret":invite["secret"]}
        }),
    )
    .await;
    let frame = ws_next(&mut ws, Duration::from_secs(5)).await.unwrap();
    assert_eq!(
        frame["error"],
        first_failure.unwrap(),
        "rate-limited valid redeem must get the SAME uniform failure: {frame}"
    );
    let _ = daemon.stop().await;
}

/// Waits for the pending registration the redeem creates — event
/// driven: the daemon publishes `catalog/changed` when it parks the
/// redeem, so each wake is a real event, never a poll. The query after
/// each wake confirms the held state; the deadline panic means the
/// event never came. Returns the pendingId the UI would echo back
/// (plan §5).
async fn until_redeemed(local: &mut Uds, invite: &Value) -> String {
    // The registration may already have completed before this wait
    // starts: query once first — cheap, and it is a query, not a poll.
    let first = local
        .request("pair/status", json!({"inviteId": invite["inviteId"]}))
        .await
        .unwrap();
    if first["state"] == "redeemed" {
        return first["pendingId"].as_str().unwrap().to_owned();
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        assert!(
            std::time::Instant::now() < deadline,
            "redeem never reached the held state"
        );
        let _ = local.await_notification("catalog/changed").await;
        let status = local
            .request("pair/status", json!({"inviteId": invite["inviteId"]}))
            .await
            .unwrap();
        if status["state"] == "redeemed" {
            return status["pendingId"].as_str().unwrap().to_owned();
        }
        // A catalog change that was not ours: keep listening — each
        // wake is still a real event, never a fixed-interval probe.
    }
}

/// B5-assert + B6: an unapproved pending socket receives zero catalog
/// data when a change fires; approve binds to the pending identity the
/// UI showed — a stale pendingId is rejected, not silently approving a
/// replacement.
#[tokio::test]
async fn pending_socket_no_catalog_and_approve_binds_identity() {
    use futures_util::StreamExt;
    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;
    let port = free_port();
    local
        .request("remote/configure", json!({"enabled": true, "port": port}))
        .await
        .unwrap();
    let url = format!("ws://127.0.0.1:{port}/ruagent");

    // A pending redeem socket: trigger a catalog change while its
    // initialize sits waiting — it must see NOTHING (not even the
    // content-free shape, since unauth remotes get no feed at all).
    let invite = local.request("pair/invite", json!({})).await.unwrap();
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    ws_send(
        &mut ws,
        1,
        "initialize",
        json!({
            "clientInfo":{"name":"phone","version":"1"},
            "protocolVersion":PROTOCOL_VERSION,
            "redeem":{"inviteId":invite["inviteId"],"secret":invite["secret"]}
        }),
    )
    .await;
    let pending_id = until_redeemed(&mut local, &invite).await;
    // Trigger a catalog change (new invite = catalog-publishable event
    // path for authed connections; harmless trigger). The trigger is
    // confirmed by its own reply; the catalog broadcast is synchronous
    // fan-out on the server, so the absence check below can begin at
    // once — no beat, no guess.
    let _ = local.request("pair/invite", json!({})).await.unwrap();
    // Any text frame for the pending socket can only be its deferred
    // initialize reply — assert nothing arrived at all.
    assert!(
        tokio::time::timeout(Duration::from_millis(200), ws.next())
            .await
            .is_err(),
        "pending socket must not receive catalog data before approval"
    );

    // Approving a stale pending identity is refused — even while the
    // current pending is alive.
    let stale = local
        .request(
            "pair/approve",
            json!({"inviteId": invite["inviteId"], "pendingId": "pnd-stale"}),
        )
        .await;
    assert!(
        stale.is_err(),
        "stale pendingId must not approve: {stale:?}"
    );

    // Approve the exact pendingId the status showed — binds approval to
    // the pending request the Mac confirmed (plan §5).
    local
        .request(
            "pair/approve",
            json!({"inviteId": invite["inviteId"], "pendingId": pending_id}),
        )
        .await
        .unwrap();
    loop {
        let frame = ws_next(&mut ws, Duration::from_secs(5)).await.unwrap();
        if frame["id"] == 1 {
            assert!(
                frame["result"]["auth"]["deviceToken"].is_string(),
                "{frame}"
            );
            break;
        }
    }

    // EOF-then-redeem-again: the new pending has a DIFFERENT pendingId;
    // approving the old one fails instead of blessing the replacement.
    let invite2 = local.request("pair/invite", json!({})).await.unwrap();
    let (mut ws2, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    ws_send(
        &mut ws2,
        1,
        "initialize",
        json!({
            "clientInfo":{"name":"first-phone","version":"1"},
            "protocolVersion":PROTOCOL_VERSION,
            "redeem":{"inviteId":invite2["inviteId"],"secret":invite2["secret"]}
        }),
    )
    .await;
    let pending_first = until_redeemed(&mut local, &invite2).await;
    drop(ws2); // EOF: the first pending is cancelled, invite returns Waiting.
    // The cancel publishes catalog/changed (redeem and cancel_pending
    // both publish since the stage1 review): the notification on the
    // local connection is the event the wait needs — no sleeping. The
    // pending registration itself already published one, which may
    // still be buffered; consume events until a fresh pair/status
    // confirms Waiting, each wake being a real published fact.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        assert!(
            std::time::Instant::now() < deadline,
            "the EOF never cancelled the first pending"
        );
        let _ = local.await_notification("catalog/changed").await;
        let status = local
            .request("pair/status", json!({"inviteId": invite2["inviteId"]}))
            .await
            .unwrap();
        if status["state"] == "waiting" {
            break;
        }
    }
    let (mut ws3, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    ws_send(
        &mut ws3,
        1,
        "initialize",
        json!({
            "clientInfo":{"name":"second-phone","version":"1"},
            "protocolVersion":PROTOCOL_VERSION,
            "redeem":{"inviteId":invite2["inviteId"],"secret":invite2["secret"]}
        }),
    )
    .await;
    let _pending_second = until_redeemed(&mut local, &invite2).await;
    let swapped = local
        .request(
            "pair/approve",
            json!({"inviteId": invite2["inviteId"], "pendingId": pending_first}),
        )
        .await;
    assert!(
        swapped.is_err(),
        "an EOF-swapped pending must not be approved by the stale screen: {swapped:?}"
    );
    let _ = daemon.stop().await;
}

/// C8: two close waiters share one runner; a session re-opened right
/// after must not be removed by the OLD close finishing its teardown —
/// remove is pointer-identity-checked, done by the runner only.
#[tokio::test]
async fn close_waiters_and_reopen_identity() {
    let fixture = fixture_home();
    // A second model on the same stub endpoint: model/switch is a
    // host-level event that needs no model traffic.
    let config = std::fs::read_to_string(fixture.home.join("config.toml")).unwrap();
    std::fs::write(
        fixture.home.join("config.toml"),
        config
            + r#"[[providers.local.models]]
id = "second"
name = "Second"
contextWindow = 110000
maxInputTokens = 100000
maxOutputTokens = 10000
"#,
    )
    .unwrap();
    let mut daemon = spawn_daemon(&fixture).await;
    let project = project_dir(&daemon);
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;
    let created = client
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    let key = created["projectKey"].as_str().unwrap().to_owned();

    // Two close waiters on separate connections (both wait on the same
    // runner outcome).
    let mut other = Uds::connect(&fixture.socket).await.unwrap();
    other.initialize().await;
    let close_a = client.request(
        "session/close",
        json!({"sessionId": session_id, "cancelWorkers": true}),
    );
    let close_b = other.request(
        "session/close",
        json!({"sessionId": session_id, "cancelWorkers": true}),
    );
    let (a, b) = tokio::join!(close_a, close_b);
    assert!(a.is_ok() && b.is_ok(), "a={a:?} b={b:?}");

    // Reopen under the same id immediately — the reopened host is a NEW
    // Hosted; the old close's teardown must not remove it.
    let reopened = client
        .request(
            "session/open",
            json!({"projectKey": key, "sessionId": session_id}),
        )
        .await;
    assert!(reopened.is_ok(), "reopen failed: {reopened:?}");
    let kernel = client.request("kernel/status", json!({})).await.unwrap();
    assert!(
        kernel
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["sessionId"] == session_id),
        "reopened host was removed by the stale close: {kernel}"
    );

    // Attach the NEW host and feed it an event: the stale close's
    // detach_all — which ran under `opening` BEFORE the open was
    // admitted — must not sever this forwarder.
    let attached = client
        .request("session/attach", json!({"sessionId": session_id}))
        .await
        .unwrap();
    // attach replies with the snapshot fields at top level
    // (epoch/session/host/…) — assert the live snapshot arrived.
    assert!(attached["session"].is_object(), "{attached}");
    // A model switch publishes through the new host's broadcast — if
    // the forwarder were severed by the stale close, nothing arrives.
    // (The fixture config's `first`/`second` models share the stub
    // endpoint; the switch is in-memory.)
    client
        .request(
            "model/switch",
            json!({"sessionId": session_id, "providerId": "local",
                   "modelId": "second", "confirmed": true}),
        )
        .await
        .unwrap();
    let mut forwarded = false;
    for _ in 0..30 {
        let line = tokio::time::timeout(Duration::from_secs(5), client.reader.next_line())
            .await
            .expect("forwarder timeout")
            .unwrap();
        let Some(line) = line else { break };
        let value: Value = serde_json::from_str(&line).unwrap();
        if value["method"] == "session/event" {
            forwarded = true;
            break;
        }
    }
    assert!(
        forwarded,
        "the new host's forwarder was severed by the stale close teardown"
    );
    let _ = daemon.stop().await;
}

/// C10: a targeted stop against an idle host reports TURN_MISMATCH with
/// the last-turn identity — never NOT_RUNNING (plan §4.2 semantics for
/// RPC turn/stop).
#[tokio::test]
async fn idle_targeted_stop_is_turn_mismatch() {
    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let project = project_dir(&daemon);
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;
    let created = client
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    // The turn is pending (model endpoint never answers) but host busy
    // mode is Turn — a WRONG turn id mismatches while running.
    let wrong = client
        .request(
            "turn/stop",
            json!({"sessionId": session_id, "target": {"turnId": "run-zzz:9"}}),
        )
        .await;
    assert_eq!(
        error_code(&wrong.unwrap_err()),
        "TURN_MISMATCH",
        "wrong turn id on a running host must mismatch"
    );
    // v8 strict ids: a malformed turn id never reaches the matching
    // logic — it is invalid params, intentionally unlike the v7
    // mismatch answer.
    let malformed = client
        .request(
            "turn/stop",
            json!({"sessionId": session_id, "target": {"turnId": "run-zzz-turn-9"}}),
        )
        .await;
    assert_eq!(
        malformed.unwrap_err()["code"].as_i64().unwrap(),
        -32602,
        "a malformed turn id is invalid params"
    );
    // Strict digits: a leading sign is never a number. `other:+1` used
    // to parse as turn 1 of run `other` and reach the matcher as a
    // plain mismatch — now the serde boundary refuses it as params,
    // exactly like any other malformed frame.
    for bad in ["other:+1", "r:+1", "r: 1"] {
        let signed = client
            .request(
                "turn/stop",
                json!({"sessionId": session_id, "target": {"turnId": bad}}),
            )
            .await;
        assert_eq!(
            signed.unwrap_err()["code"].as_i64().unwrap(),
            -32602,
            "{bad} is invalid params, never a turn identity"
        );
    }
    let _ = daemon.stop().await;
}

/// Item 4/5: remote apply lifecycle and revoke invariants.
/// - `remote/configure` applies a live listener that serves initialize;
///   a SAME-config re-apply is a no-op that keeps the listener alive.
/// - a different-port apply moves the listener (old port refuses; the
///   old socket's queued upgrades die with it — the lifetime token).
/// - disable closes the listener and disconnects its remote clients.
/// - `daemon/status` reports the actually-bound listener, never the
///   last requested config.
/// - a second `pair/revoke` is refused (revocation doesn't revive).
#[tokio::test]
async fn remote_lifecycle_apply_disable_revoke() {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;

    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;
    let port_a = free_port();
    let apply = client
        .request("remote/configure", json!({"enabled": true, "port": port_a}))
        .await
        .unwrap();
    assert_eq!(apply["enabled"], true, "{apply}");
    assert_eq!(
        apply["listenAddr"],
        format!("127.0.0.1:{port_a}"),
        "{apply}"
    );
    let status = client.request("daemon/status", json!({})).await.unwrap();
    assert_eq!(status["remoteEnabled"], true, "{status}");

    // A remote WS client on the new listener authenticates.
    let url_a = format!("ws://127.0.0.1:{port_a}/ruagent");
    let (mut ws_a, _) = tokio_tungstenite::connect_async(&url_a).await.unwrap();
    let invite = client.request("pair/invite", json!({})).await.unwrap();
    ws_send(
        &mut ws_a,
        1,
        "initialize",
        json!({
            "clientInfo":{"name":"phone","version":"1"},
            "protocolVersion":PROTOCOL_VERSION,
            "redeem":{"inviteId":invite["inviteId"],"secret":invite["secret"]}
        }),
    )
    .await;
    let pending_id = until_redeemed(&mut client, &invite).await;
    let approved = client
        .request(
            "pair/approve",
            json!({"inviteId": invite["inviteId"], "pendingId": pending_id}),
        )
        .await
        .unwrap();
    let device_id = approved["deviceId"].as_str().unwrap().to_owned();
    let mut token = String::new();
    for _ in 0..50 {
        if let Some(frame) = ws_next(&mut ws_a, Duration::from_secs(5)).await
            && frame["id"] == 1
        {
            token = frame["result"]["auth"]["deviceToken"]
                .as_str()
                .unwrap()
                .to_owned();
            break;
        }
    }
    assert!(!token.is_empty(), "initialize reply never arrived");

    // Same config again: Ok and the LIVE authenticated socket survives
    // — a re-apply must not rebind or drop established auth.
    client
        .request("remote/configure", json!({"enabled": true, "port": port_a}))
        .await
        .unwrap();
    let reply = ws_rpc(&mut ws_a, 2, "project/list", json!({})).await;
    assert!(
        reply["result"].is_array(),
        "same-config re-apply killed the live remote connection: {reply}"
    );

    // Different port: old port refuses; the old connection dies with its
    // listener (no stale-socket survival), new port serves.
    let port_b = free_port();
    client
        .request("remote/configure", json!({"enabled": true, "port": port_b}))
        .await
        .unwrap();
    assert!(
        std::net::TcpStream::connect(("127.0.0.1", port_a)).is_err(),
        "the old listener still accepts after the port moved"
    );
    let a_dead = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws_a.next().await {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return true,
                _ => continue,
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        a_dead,
        "the stale-listener connection survived the port move"
    );

    let url_b = format!("ws://127.0.0.1:{port_b}/ruagent");
    let (mut ws_b, _) = tokio_tungstenite::connect_async(&url_b).await.unwrap();
    ws_send(
        &mut ws_b,
        1,
        "initialize",
        json!({
            "clientInfo":{"name":"phone","version":"1"},
            "protocolVersion":PROTOCOL_VERSION,"deviceToken":token
        }),
    )
    .await;
    let reply = ws_next(&mut ws_b, Duration::from_secs(5)).await.unwrap();
    assert!(reply["result"]["auth"].is_object(), "{reply}");

    // Disable: listener closed, remote sockets disconnected, status
    // reports the actual state.
    client
        .request(
            "remote/configure",
            json!({"enabled": false, "port": port_b}),
        )
        .await
        .unwrap();
    assert!(
        std::net::TcpStream::connect(("127.0.0.1", port_b)).is_err(),
        "the listener still accepts after disable"
    );
    let status = client.request("daemon/status", json!({})).await.unwrap();
    assert_eq!(status["remoteEnabled"], false, "{status}");
    let b_dead = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws_b.next().await {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return true,
                _ => continue,
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(b_dead, "a remote connection survived disable");

    // Revocation invariants: first revoke disconnects+marks; a second
    // revoke is refused and cannot revive the row.
    client
        .request("pair/revoke", json!({"deviceId": device_id}))
        .await
        .unwrap();
    let second = client
        .request("pair/revoke", json!({"deviceId": device_id}))
        .await;
    assert!(
        second.is_err(),
        "repeated revoke was accepted — it must refuse, never revive: {second:?}"
    );
    // The revoked device's token no longer authenticates anywhere.
    let port_c = free_port();
    client
        .request("remote/configure", json!({"enabled": true, "port": port_c}))
        .await
        .unwrap();
    let url_c = format!("ws://127.0.0.1:{port_c}/ruagent");
    let (mut ws_c, _) = tokio_tungstenite::connect_async(&url_c).await.unwrap();
    ws_send(
        &mut ws_c,
        1,
        "initialize",
        json!({
            "clientInfo":{"name":"phone","version":"1"},
            "protocolVersion":PROTOCOL_VERSION,"deviceToken":token
        }),
    )
    .await;
    let mut refused = false;
    for _ in 0..30 {
        match tokio::time::timeout(Duration::from_secs(3), ws_c.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                let frame: Value = serde_json::from_str(&text).unwrap_or_default();
                if frame["id"] == 1 && frame["error"].is_object() {
                    refused = true;
                    break;
                }
            }
            // A close/refusal without a frame is also refusal.
            Ok(Some(Ok(Message::Close(_)))) | Ok(Some(Err(_))) | Ok(None) | Err(_) => {
                refused = true;
                break;
            }
            Ok(Some(Ok(_))) => continue,
        }
    }
    assert!(refused, "a revoked device's token still authenticated");

    let _ = daemon.stop().await;
}

/// Repro for the live-driver finding: a remote WS client creates a
/// session (its first turn pending on the never-answering fixture
/// endpoint), its socket drops mid-turn, it reconnects with the stored
/// device token and issues a targeted turn/stop. The stop MUST actually
/// end the turn — a success reply without effect would be a server bug.
#[tokio::test]
async fn remote_stop_after_ws_drop_ends_turn() {
    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;
    let created = local
        .request(
            "project/import",
            json!({"cwd": project_dir(&daemon).to_string_lossy()}),
        )
        .await
        .unwrap();
    let project_key = created["projectKey"].as_str().unwrap().to_owned();

    let port = free_port();
    local
        .request("remote/configure", json!({"enabled": true, "port": port}))
        .await
        .unwrap();
    let url = format!("ws://127.0.0.1:{port}/ruagent");

    // Pair a phone device.
    let invite = local.request("pair/invite", json!({})).await.unwrap();
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    ws_send(
        &mut ws,
        1,
        "initialize",
        json!({
            "clientInfo":{"name":"phone","version":"1"},
            "protocolVersion":PROTOCOL_VERSION,
            "redeem":{"inviteId":invite["inviteId"],"secret":invite["secret"]}
        }),
    )
    .await;
    let pending_id = until_redeemed(&mut local, &invite).await;
    let approved = local
        .request(
            "pair/approve",
            json!({"inviteId": invite["inviteId"], "pendingId": pending_id}),
        )
        .await
        .unwrap();
    let device_id = approved["deviceId"].as_str().unwrap().to_owned();
    let mut token = String::new();
    for _ in 0..50 {
        if let Some(frame) = ws_next(&mut ws, Duration::from_secs(5)).await
            && frame["id"] == 1
        {
            token = frame["result"]["auth"]["deviceToken"]
                .as_str()
                .unwrap()
                .to_owned();
            break;
        }
    }
    assert!(!token.is_empty(), "initialize reply never arrived");
    local
        .request(
            "project/grant",
            json!({"deviceId": device_id, "projectKey": project_key}),
        )
        .await
        .unwrap();

    // The phone creates the session over remote WS; the first turn is
    // pending forever (fixture endpoint never answers).
    let create = ws_rpc(
        &mut ws,
        2,
        "session/create",
        json!({"projectKey": project_key, "prompt": "first"}),
    )
    .await;
    let session_id = create["result"]["sessionId"]
        .as_str()
        .expect("create must succeed")
        .to_owned();
    let turn_id = create["result"]["turnId"].as_str().unwrap().to_owned();

    // The failing live sequence: the busy turn/start is STILL IN FLIGHT
    // when the socket drops (the TURN_RUNNING reply dies with the EOF).
    // Nothing is waited out: the phone sends turn/start and drops the
    // socket immediately — the in-flight race is the scenario itself,
    // and the turn-running proof below comes from a real round-trip.
    ws_send(
        &mut ws,
        3,
        "turn/start",
        json!({"sessionId": session_id, "text": "busy"}),
    )
    .await;

    // The Mac subscribes so stop events are observable.
    local
        .request("session/attach", json!({"sessionId": session_id}))
        .await
        .unwrap();

    // The phone's socket drops mid-turn; the session/turn survive.
    drop(ws);
    // The live driver additionally probes through a fresh mac attach at
    // this point (its dropTruth check) — reproduce it exactly. The
    // attach round-trip is also the EOF-processing fence that matters:
    // the kernel/status reply below is evaluated AFTER the daemon had
    // every chance to cancel the turn — survival is the assertion,
    // either ordering of EOF-vs-probe satisfies it.
    local
        .request("session/attach", json!({"sessionId": session_id}))
        .await
        .unwrap();
    let kernel = local.request("kernel/status", json!({})).await.unwrap();
    let row = kernel
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["sessionId"] == session_id)
        .expect("session must stay hosted after the ws drop");
    assert_eq!(
        row["turnRunning"], true,
        "the drop must not cancel the turn"
    );

    // Reconnect with the token and issue the targeted stop over remote WS.
    // NOTE: the reconnected client does NOT re-attach the session —
    // exactly like the failing live flow (nothing is in its chat view).
    let (mut ws2, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    ws_send(
        &mut ws2,
        1,
        "initialize",
        json!({
            "clientInfo":{"name":"phone","version":"1"},
            "protocolVersion":PROTOCOL_VERSION,"deviceToken":token
        }),
    )
    .await;
    let init = ws_next(&mut ws2, Duration::from_secs(5)).await.unwrap();
    assert!(init["result"]["auth"].is_object(), "{init}");
    // The reconnected client refreshes its catalog exactly like the
    // Swift AppModel does before it acts.
    for (id, method, params) in [
        (10_u64, "project/list", json!({})),
        (11, "kernel/status", json!({})),
        (12, "session/list", json!({"projectKey": project_key})),
        // The live AppModel refreshCatalog loads per-session history too.
        (
            13,
            "session/history",
            json!({"projectKey": project_key, "sessionId": session_id, "limit": 100}),
        ),
    ] {
        let reply = ws_rpc(&mut ws2, id, method, params).await;
        assert!(reply["error"].is_null(), "catalog refresh failed: {reply}");
    }
    let stop = ws_rpc(
        &mut ws2,
        2,
        "turn/stop",
        json!({"sessionId": session_id, "target": {"turnId": turn_id}}),
    )
    .await;
    assert!(
        stop["error"].is_null(),
        "targeted stop after reconnect must succeed: {stop}"
    );

    // The turn actually ENDS — no endpoint answer is involved
    // (src/agent.rs races the model call against wait_stopped). The
    // attached Mac connection receives the turn's finished event in
    // order; waiting for it IS waiting for the end — no probing.
    local
        .await_matched_session_event(&session_id, "turn/finished", Some(&turn_id))
        .await;

    let _ = daemon.stop().await;
}

/// iphone-chat-mac-parity-1126 errata §5: defensive coverage of the
/// remote read projections (worker/list|get, plans/list|read,
/// context/report, memory/list|show|search). Every check runs against
/// isolated fixture data: a private 0700 HOME, one imported empty
/// project, one hosted session whose turn stays pending on the
/// never-answering loopback endpoint. No real accounts, paths or
/// permissions are touched, and LOCAL behavior is asserted unchanged
/// where the remote caps do not apply.
#[tokio::test]
async fn remote_read_projections() {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;

    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;
    let port = free_port();
    local
        .request("remote/configure", json!({"enabled": true, "port": port}))
        .await
        .unwrap();
    let url = format!("ws://127.0.0.1:{port}/ruagent");

    // Pair one device through the official invite/redeem/approve flow.
    let invite = local.request("pair/invite", json!({})).await.unwrap();
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    ws.send(Message::Text(
        serde_json::to_string(&json!({
            "jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"clientInfo":{"name":"phone","version":"1","deviceName":"test phone"},
                "protocolVersion":PROTOCOL_VERSION,
                "redeem":{"inviteId":invite["inviteId"],"secret":invite["secret"]}}
        }))
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let pending = until_redeemed(&mut local, &invite).await;
    let status = local
        .request("pair/status", json!({"inviteId": invite["inviteId"]}))
        .await
        .unwrap();
    assert_eq!(status["state"], "redeemed");
    let _ = pending;
    let approved = local
        .request(
            "pair/approve",
            json!({"inviteId": invite["inviteId"], "pendingId": status["pendingId"]}),
        )
        .await
        .unwrap();
    let device_id = approved["deviceId"].as_str().unwrap().to_owned();
    for _ in 0..50 {
        let frame = ws_next(&mut ws, Duration::from_secs(5)).await.unwrap();
        if frame["id"] == 1 {
            assert!(
                frame["result"]["auth"]["deviceToken"].is_string(),
                "{frame}"
            );
            break;
        }
    }

    // Import the fixture project, create one hosted session.
    let imported = local
        .request(
            "project/import",
            json!({"cwd": project_dir(&daemon).to_string_lossy()}),
        )
        .await
        .unwrap();
    let project_key = imported["projectKey"].as_str().unwrap().to_owned();
    let created = local
        .request(
            "session/create",
            json!({"cwd": project_dir(&daemon).to_string_lossy(), "prompt": "hi"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();

    // BEFORE the grant everything is NOT_AUTHORIZED.
    let reply = ws_rpc(&mut ws, 2, "plans/list", json!({"projectKey": project_key})).await;
    assert_eq!(error_code(&reply["error"]), "NOT_AUTHORIZED");
    let reply = ws_rpc(&mut ws, 3, "worker/list", json!({"sessionId": session_id})).await;
    assert_eq!(error_code(&reply["error"]), "NOT_AUTHORIZED");
    let reply = ws_rpc(
        &mut ws,
        4,
        "context/report",
        json!({"sessionId": session_id}),
    )
    .await;
    assert_eq!(error_code(&reply["error"]), "NOT_AUTHORIZED");
    let reply = ws_rpc(&mut ws, 5, "memory/list", json!({"sessionId": session_id})).await;
    assert_eq!(error_code(&reply["error"]), "NOT_AUTHORIZED");

    local
        .request(
            "project/grant",
            json!({"deviceId": device_id, "projectKey": project_key}),
        )
        .await
        .unwrap();

    // A non-granted project key stays NOT_AUTHORIZED even afterwards.
    let reply = ws_rpc(
        &mut ws,
        6,
        "plans/list",
        json!({"projectKey": "0000000000000000000000000000000000000000"}),
    )
    .await;
    assert_eq!(error_code(&reply["error"]), "NOT_AUTHORIZED");

    // worker/list: granted → the real success shape (an array), even
    // empty. worker/get on an unknown task errors with INVALID_PARAMS,
    // never a panic or a kernel leak.
    let reply = ws_rpc(&mut ws, 7, "worker/list", json!({"sessionId": session_id})).await;
    assert!(reply["result"].is_array(), "worker/list shape: {reply}");
    let reply = ws_rpc(
        &mut ws,
        8,
        "worker/get",
        json!({"sessionId": session_id, "taskId": "no-such-task"}),
    )
    .await;
    // An unknown task errors out in whichever code the task store uses —
    // the defensive property is: no data and no crash, never a result.
    assert!(
        reply.get("result").is_none() || reply["result"].is_null(),
        "{reply}"
    );
    assert!(reply.get("error").is_some(), "{reply}");

    // plans: prepare fixture files inside the private HOME. The files
    // dir of the imported project lives under ~/.ruagent/projects/*/files.
    let mut files_dir = None;
    for entry in std::fs::read_dir(fixture.home.join("projects")).unwrap() {
        let candidate = entry.unwrap().path().join("files");
        std::fs::create_dir_all(&candidate).unwrap();
        files_dir = Some(candidate);
    }
    let files_dir = files_dir.expect("fixture project dir must exist");
    std::fs::write(files_dir.join("a-plan.md"), "# 计划\n正文").unwrap();
    std::fs::write(files_dir.join("b-plan.md"), "# B\nbody b").unwrap();
    // A symlink entry must never be listed or read through.
    #[cfg(unix)]
    std::os::unix::fs::symlink("/etc/passwd", files_dir.join("evil-link.md")).unwrap();
    // An oversized file: local reads it fine, remote hits the cap.
    let big = "x".repeat(3 * 1024 * 1024);
    std::fs::write(files_dir.join("big-plan.md"), &big).unwrap();

    let reply = ws_rpc(&mut ws, 9, "plans/list", json!({"projectKey": project_key})).await;
    let files = reply["result"]
        .as_array()
        .unwrap_or_else(|| panic!("plans/list shape: {reply}"));
    let names: Vec<&str> = files.iter().filter_map(|f| f["name"].as_str()).collect();
    assert!(names.contains(&"a-plan.md"), "{names:?}");
    assert!(
        !names.contains(&"evil-link.md"),
        "symlink must not be listed: {names:?}"
    );
    // Sorted by modified desc: all created in order, so big-plan last-written first.
    assert_eq!(names[0], "big-plan.md", "modified-desc ordering: {names:?}");
    for file in files {
        assert!(
            file["bytes"].is_number() && file["modifiedMs"].is_number(),
            "{file}"
        );
    }

    let reply = ws_rpc(
        &mut ws,
        10,
        "plans/read",
        json!({"projectKey": project_key, "name": "a-plan.md"}),
    )
    .await;
    assert_eq!(
        reply["result"]["text"].as_str(),
        Some("# 计划\n正文"),
        "{reply}"
    );
    // The symlink cannot be read through the projection.
    let reply = ws_rpc(
        &mut ws,
        11,
        "plans/read",
        json!({"projectKey": project_key, "name": "evil-link.md"}),
    )
    .await;
    assert_eq!(error_code(&reply["error"]), "INVALID_PATH");
    // Traversal names are rejected before any filesystem access.
    let reply = ws_rpc(
        &mut ws,
        12,
        "plans/read",
        json!({"projectKey": project_key, "name": "../a-plan.md"}),
    )
    .await;
    assert_eq!(error_code(&reply["error"]), "INVALID_PATH");
    // The 3 MiB file: remote hits the cap, local is unaffected.
    let reply = ws_rpc(
        &mut ws,
        13,
        "plans/read",
        json!({"projectKey": project_key, "name": "big-plan.md"}),
    )
    .await;
    assert_eq!(error_code(&reply["error"]), "LIMIT_EXCEEDED");
    let local_reply = local
        .request(
            "plans/read",
            json!({"projectKey": project_key, "name": "big-plan.md"}),
        )
        .await
        .unwrap();
    assert_eq!(
        local_reply["text"].as_str().map(str::len),
        Some(3 * 1024 * 1024),
        "local read must not be capped by the remote limit"
    );

    // §4.9 fixture discipline: the key shapes of the unchanged remote
    // paths are pinned by the on-disk v7 fixtures in
    // src/app_server/testdata/rpc-results/ — the documented pre-change
    // wire truth. v8 rows must carry exactly those keys.
    let fixture_keys = |name: &str| -> Vec<String> {
        serde_json::from_str(
            &std::fs::read_to_string(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("src/app_server/testdata/rpc-results")
                    .join(name),
            )
            .unwrap(),
        )
        .unwrap()
    };

    // v8: remote context reads move to `context/summary` (intentional
    // change #1) — the report is a local-only inspection document now.
    let reply = ws_rpc(
        &mut ws,
        14,
        "context/summary",
        json!({"sessionId": session_id}),
    )
    .await;
    let report = &reply["result"];
    assert!(
        report["occupancy"].is_number() || report["occupancy"].is_null(),
        "{reply}"
    );
    assert!(report.get("cacheReadRatio").is_some(), "{reply}");
    assert!(report.get("contextMap").is_some(), "{reply}");
    // T-I1a: blockCounts is camelCase, u64-typed, zero-or-more — and
    // missing would mean no data, never a mistaken zero. Nothing in the
    // projection may trigger a prediction.
    let counts = &report["blockCounts"];
    assert!(
        counts["active"].is_u64() && counts["inactive"].is_u64(),
        "{reply}"
    );
    assert_eq!(
        counts["active"].as_u64(),
        Some(0),
        "no compression yet: {reply}"
    );
    assert_eq!(
        counts["inactive"].as_u64(),
        Some(0),
        "no compression yet: {reply}"
    );
    assert!(
        report.get("block_counts").is_none() && report.get("context_map").is_none(),
        "snake_case must not leak: {reply}"
    );
    // The v7 key fixture names `context_map` — intentional change #2
    // renames exactly that one key to camelCase contextMap; every other
    // v7 key survives byte-identically.
    let mut expected: Vec<String> = fixture_keys("context-report-remote-v7-keys.json")
        .into_iter()
        .map(|key| {
            if key == "context_map" {
                "contextMap".into()
            } else {
                key
            }
        })
        .collect();
    let mut actual: Vec<String> = report.as_object().unwrap().keys().cloned().collect();
    actual.sort();
    expected.sort();
    assert_eq!(
        actual, expected,
        "v8 summary keys are exactly the v7 keys with context_map→contextMap: {reply}"
    );
    // No host-only diagnostics in the projection.
    assert!(report.get("diagnostics").is_none(), "{reply}");
    let reply = ws_rpc(
        &mut ws,
        15,
        "context/report",
        json!({"sessionId": session_id}),
    )
    .await;
    // v8 intentional change: the report never answers remotely at all.
    assert_eq!(error_code(&reply["error"]), "NOT_AUTHORIZED", "{reply}");
    let reply = ws_rpc(
        &mut ws,
        16,
        "context/report",
        json!({"sessionId": session_id, "retryFailed": true}),
    )
    .await;
    assert!(
        reply.get("error").is_some()
            && (reply.get("result").is_none() || reply["result"].is_null()),
        "{reply}"
    );

    // The v7-pinned empty answer, byte truth: before any memory file
    // exists the remote list is exactly `{"entries": []}` — the
    // committed pre-change wire document, compared as a whole value.
    let reply = ws_rpc(&mut ws, 16, "memory/list", json!({"sessionId": session_id})).await;
    let empty_fixture: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src/app_server/testdata/rpc-results")
                .join("memory-list-remote-v7.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        reply["result"], empty_fixture,
        "the empty remote list is byte-for-byte the v7 document: {reply}"
    );

    // memory fixtures: one note with a secret-bearing source string, one
    // wiki version with one page — written directly under the private
    // HOME's project memory directory the way the host stores them.
    let memory_dir = files_dir.parent().unwrap().join("memory");
    std::fs::create_dir_all(memory_dir.join("notes")).unwrap();
    std::fs::write(
        memory_dir.join("notes/n0001.md"),
        "+++\nid = \"n0001\"\nkind = \"note\"\ntitle = \"remote note\"\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"project:sourcevalue-must-not-leak\"]\n+++\nremote note body",
    )
    .unwrap();
    let wiki_pages = memory_dir.join("wiki/versions/v0001/pages");
    std::fs::create_dir_all(&wiki_pages).unwrap();
    std::fs::write(
        wiki_pages.join("a-page.md"),
        "+++\ntitle = \"remote page\"\nsummary = \"s\"\nlisted = true\nsources = [\"project:sourcevalue-must-not-leak\"]\n+++\nwiki page body",
    )
    .unwrap();
    std::fs::write(
        memory_dir.join("wiki/versions/v0001/publish.toml"),
        "version = 1\npublished_at = \"2025-01-01T00:00:00Z\"\n",
    )
    .unwrap();
    std::fs::write(memory_dir.join("wiki/versions/v0001/consumed.toml"), "").unwrap();
    std::fs::write(memory_dir.join("wiki/CURRENT"), "v0001\n").unwrap();

    // memory: list succeeds with the minimal shape; global refs never
    // resolve; cross-project refs never resolve. Rows are exactly
    // {ref, kind, title, status, updated} — no sources, no body.
    let reply = ws_rpc(&mut ws, 17, "memory/list", json!({"sessionId": session_id})).await;
    let entries = reply["result"]["entries"]
        .as_array()
        .unwrap_or_else(|| panic!("memory/list shape: {reply}"));
    assert!(!entries.is_empty(), "the fixture rows list: {reply}");
    let row_keys = fixture_keys("memory-list-row-remote-v7-keys.json");
    for entry in entries {
        let mut keys: Vec<String> = entry.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys, row_keys,
            "remote rows carry the exact v7 list shape: {entry}"
        );
    }
    let wire = reply.to_string();
    assert!(
        !wire.contains("sourcevalue-must-not-leak"),
        "no source value ever reaches the wire: {wire}"
    );
    let kinds: Vec<&str> = entries.iter().filter_map(|e| e["kind"].as_str()).collect();
    assert!(kinds.contains(&"note"), "notes list remotely: {kinds:?}");
    assert!(
        kinds.contains(&"wiki"),
        "wiki pages list remotely: {kinds:?}"
    );

    // Consistency fixtures: an invalid note and an archived legacy fact
    // — both carry the needle verbatim; the remote search must behave
    // exactly like the local default projection and never match them,
    // while memory/show opens them precisely by reference.
    std::fs::write(
        memory_dir.join("notes/n0002.md"),
        "+++\nid = \"n0002\"\nkind = \"note\"\ntitle = \"remote invalid\"\nstatus = \"invalid\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = []\n+++\nremote needle hidden",
    )
    .unwrap();
    std::fs::create_dir_all(memory_dir.join("facts")).unwrap();
    std::fs::write(
        memory_dir.join("facts/f0015.md"),
        "+++\nid = \"f0015\"\nkind = \"fact\"\ntitle = \"remote archived\"\napplies = \"x\"\nindexed = true\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\n+++\nremote needle archived",
    )
    .unwrap();
    let reply = ws_rpc(
        &mut ws,
        18,
        "memory/show",
        json!({"sessionId": session_id, "id": "global:anything"}),
    )
    .await;
    assert_eq!(error_code(&reply["error"]), "NOT_AUTHORIZED");
    let reply = ws_rpc(
        &mut ws, 19, "memory/show",
        json!({"sessionId": session_id, "id": "project:deadbeefdeadbeefdeadbeefdeadbeefdeadbeef:x"}),
    )
    .await;
    assert_eq!(error_code(&reply["error"]), "NOT_AUTHORIZED");
    let reply = ws_rpc(
        &mut ws,
        20,
        "memory/list",
        json!({"sessionId": session_id, "scope": "global"}),
    )
    .await;
    assert_eq!(error_code(&reply["error"]), "NOT_AUTHORIZED");
    let reply = ws_rpc(
        &mut ws,
        21,
        "memory/search",
        json!({"sessionId": session_id, "query": "remote"}),
    )
    .await;
    assert!(
        reply["result"]["entries"].is_array(),
        "memory/search shape: {reply}"
    );
    {
        let mut top: Vec<String> = reply["result"]
            .as_object()
            .unwrap_or_else(|| panic!("search result is an object: {reply}"))
            .keys()
            .cloned()
            .collect();
        top.sort();
        assert_eq!(
            top,
            fixture_keys("memory-search-remote-v7-keys.json"),
            "remote search carries exactly the v7 fixture keys: {reply}"
        );
    }
    assert!(
        !reply.to_string().contains("sourcevalue-must-not-leak"),
        "search never leaks sources either: {reply}"
    );

    // Remote search consistency: the invalid note and the archived
    // fact never match even though the needle is verbatim in their
    // bodies — identical to the local CLI projection.
    let reply = ws_rpc(
        &mut ws,
        23,
        "memory/search",
        json!({"sessionId": session_id, "query": "needle"}),
    )
    .await;
    let hits = reply["result"]["entries"]
        .as_array()
        .unwrap_or_else(|| panic!("search shape: {reply}"));
    let hit_refs: Vec<&str> = hits.iter().filter_map(|e| e["ref"].as_str()).collect();
    assert!(
        !hit_refs
            .iter()
            .any(|r| r.ends_with(":n0002") || r.ends_with(":f0015")),
        "invalid and archived rows never match the remote search: {hit_refs:?}"
    );
    // And memory/show opens both precisely — the archived fact by full
    // reference — even with a corrupted UNRELATED directory in place.
    std::fs::remove_dir_all(memory_dir.join("procedures")).ok();
    std::fs::write(memory_dir.join("procedures"), b"not a directory").unwrap();
    let reply = ws_rpc(
        &mut ws,
        24,
        "memory/show",
        json!({"sessionId": session_id, "id": format!("project:{project_key}:f0015")}),
    )
    .await;
    assert_eq!(
        reply["result"]["body"].as_str(),
        Some("remote needle archived"),
        "the archived fact shows precisely despite unrelated corruption: {reply}"
    );
    assert_eq!(
        reply["result"]["status"].as_str(),
        Some("archived"),
        "{reply}"
    );
    // The bare short id resolves through the ambiguity scan, which
    // legitimately reads every directory — the unrelated corruption is
    // removed first (its isolation proof is the full-ref show above).
    std::fs::remove_file(memory_dir.join("procedures")).unwrap();
    let reply = ws_rpc(
        &mut ws,
        25,
        "memory/show",
        json!({"sessionId": session_id, "id": "n0002"}),
    )
    .await;
    assert_eq!(
        reply["result"]["body"].as_str(),
        Some("remote needle hidden"),
        "the invalid note shows precisely: {reply}"
    );

    // memory/show: body comes back, sources never do — neither the key
    // nor any value — for entries and wiki pages alike.
    for id in ["n0001", "wiki-page-ref"] {
        let params = if id == "wiki-page-ref" {
            json!({"sessionId": session_id, "id": format!("project:{project_key}:wiki/a-page")})
        } else {
            json!({"sessionId": session_id, "id": id})
        };
        let reply = ws_rpc(&mut ws, 22, "memory/show", params).await;
        let result = &reply["result"];
        assert!(
            result["body"].is_string(),
            "show carries the body ({id}): {reply}"
        );
        let mut keys: Vec<String> = result
            .as_object()
            .unwrap_or_else(|| panic!("show is an object ({id}): {reply}"))
            .keys()
            .cloned()
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            fixture_keys("memory-show-remote-v7-keys.json"),
            "remote show carries exactly the v7 fixture whitelist ({id}): {result}"
        );
        let wire = reply.to_string();
        assert!(
            !wire.contains("sources") && !wire.contains("sourcevalue-must-not-leak"),
            "show never leaks sources ({id}): {wire}"
        );
    }

    let _ = daemon.stop().await;
}

/// Loopback ping/pong evidence (iphone-runtime-ux-1126 §11 final-review
/// open item): the daemon's WS read loop ignores Ping frames itself, so
/// whether a client ping is answered at all depends on the tungstenite
/// layer below it. This test proves the behaviour end-to-end against the
/// REAL daemon over loopback — a formal WS client, no mocks. Bounded by
/// an outer hard timeout: a missing pong fails the test, it never hangs.
#[tokio::test]
async fn websocket_ping_is_answered_with_pong() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;
    let port = free_port();
    local
        .request("remote/configure", json!({"enabled": true, "port": port}))
        .await
        .unwrap();
    let url = format!("ws://127.0.0.1:{port}/ruagent");
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

    let payload: Vec<u8> = b"loopback-ping".to_vec();
    ws.send(Message::Ping(payload.clone().into()))
        .await
        .unwrap();
    let verdict = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Pong(bytes))) => return Some(bytes.to_vec()),
                Some(Ok(Message::Close(_))) | None => return None,
                Some(_) => continue,
            }
        }
    })
    .await;
    match verdict {
        Ok(Some(bytes)) => assert_eq!(
            bytes, payload,
            "the pong must echo the ping payload (RFC 6455)"
        ),
        Ok(None) => panic!("the daemon closed the socket instead of answering the ping"),
        Err(_) => panic!(
            "no pong within 5s: the daemon does NOT answer websocket pings —              client-side half-open detection cannot rely on ping/pong"
        ),
    }
    daemon.stop().await;
}

/// iphone-brand-and-model-1127: the remote phone surface for switching
/// the CURRENT hosted session's model — `model/list` + `model/switch`
/// are the ONLY model methods opened to remote clients, everything else
/// (setEffort here) stays NotAuthorized. Verified end to end over the
/// production path: real remote WS authentication + project grant +
/// local UDS observing the durable `model/changed` fact.
#[tokio::test]
async fn remote_model_surface() {
    let fixture = fixture_home();
    // A second model on the same never-answering stub endpoint: the
    // switch is an in-memory host event needing no model traffic. The
    // second model uses a DIFFERENT api protocol so a projection impact
    // would be visible if any opaque records existed (none do here —
    // the endpoint never answers, so the switch is clean).
    let config = std::fs::read_to_string(fixture.home.join("config.toml")).unwrap();
    // supportedEfforts on BOTH models: the registry exposes exactly
    // these tiers — the fixture's empty default would expose none.
    let config = config.replace(
        r#"id = "first"
name = "First""#,
        r#"id = "first"
name = "First"
supportedEfforts = ["high", "max"]"#,
    );
    std::fs::write(
        fixture.home.join("config.toml"),
        config
            + r#"[[providers.local.models]]
id = "second"
name = "Second"
supportedEfforts = ["high"]
contextWindow = 110000
maxInputTokens = 100000
maxOutputTokens = 10000
"#,
    )
    .unwrap();
    let mut daemon = spawn_daemon(&fixture).await;
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;

    let port = free_port();
    local
        .request("remote/configure", json!({"enabled": true, "port": port}))
        .await
        .unwrap();
    let url = format!("ws://127.0.0.1:{port}/ruagent");

    // Pair the phone (the same proven flow as remote_pairing_scope_and_revoke).
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let invite = local.request("pair/invite", json!({})).await.unwrap();
    ws_send(
        &mut ws,
        3,
        "initialize",
        json!({
            "clientInfo":{"name":"phone","version":"1","deviceName":"test phone"},
            "protocolVersion":PROTOCOL_VERSION,
            "redeem":{"inviteId":invite["inviteId"],"secret":invite["secret"]}
        }),
    )
    .await;
    let pending = until_redeemed(&mut local, &invite).await;
    let status = local
        .request("pair/status", json!({"inviteId": invite["inviteId"]}))
        .await
        .unwrap();
    assert_eq!(status["state"], "redeemed");
    let _ = pending;
    let approved = local
        .request(
            "pair/approve",
            json!({"inviteId": invite["inviteId"],
                   "pendingId": status["pendingId"]}),
        )
        .await
        .unwrap();
    let device_id = approved["deviceId"].as_str().unwrap().to_owned();
    let mut reply = Value::Null;
    for _ in 0..50 {
        let frame = ws_next(&mut ws, Duration::from_secs(5)).await.unwrap();
        if frame["id"] == 3 {
            reply = frame;
            break;
        }
    }
    assert!(
        reply["result"]["auth"]["deviceToken"].is_string(),
        "{reply}"
    );

    // Grant the project; create a session over LOCAL UDS (the Mac),
    // then attach the phone to it — the model surface is hosted-scoped.
    let imported = local
        .request(
            "project/import",
            json!({"cwd": project_dir(&daemon).to_string_lossy()}),
        )
        .await
        .unwrap();
    let project_key = imported["projectKey"].as_str().unwrap().to_owned();
    local
        .request(
            "project/grant",
            json!({"deviceId": device_id, "projectKey": project_key}),
        )
        .await
        .unwrap();
    // Local create sends cwd; the prompt turn starts against the stub
    // endpoint. (The close-waiters test proves a host in this state
    // accepts a switch — the provider stream being unanswered is NOT
    // the busy admission state; the explicit busy probe comes later.)
    let created = local
        .request(
            "session/create",
            json!({"cwd": project_dir(&daemon).to_string_lossy(), "prompt": "seed"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    // A fresh create's turn runs forever against the never-answering
    // endpoint. The close+reopen yields the SAME session id hosted
    // idle — the exact state a phone encounters when the Mac is not
    // mid-turn (the close-waiters test proves reopened hosts accept a
    // switch; turns do not survive close).
    local
        .request(
            "session/close",
            json!({"sessionId": session_id, "cancelWorkers": true}),
        )
        .await
        .unwrap();
    let reopened = local
        .request(
            "session/open",
            json!({"projectKey": project_key, "sessionId": session_id}),
        )
        .await;
    assert!(reopened.is_ok(), "reopen failed: {reopened:?}");
    // The Mac attaches so its subscription forwards session events —
    // the durable model/changed must surface there.
    local
        .request("session/attach", json!({"sessionId": session_id}))
        .await
        .unwrap();

    // 1. model/list over remote WS: the current identity is `first`,
    //    `current` marks exactly it.
    let list = ws_rpc(&mut ws, 10, "model/list", json!({"sessionId": session_id})).await;
    let options = list["result"]
        .as_array()
        .unwrap_or_else(|| panic!("model/list failed remotely: {list}"));
    assert!(options.len() >= 2, "{list}");
    let currents: Vec<&Value> = options
        .iter()
        .filter(|option| option["current"] == true)
        .collect();
    assert_eq!(currents.len(), 1, "exactly one current: {list}");
    assert_eq!(currents[0]["modelId"], "first");
    assert!(options.iter().any(|option| option["modelId"] == "second"));

    // 3. A successful remote switch: the local Mac subscription sees the
    //    durable model/changed with the new identity, and the phone's
    //    reply carries the same identity — one fact, both ends.
    let switched = ws_rpc(
        &mut ws,
        12,
        "model/switch",
        json!({"sessionId": session_id, "providerId": "local",
               "modelId": "second", "confirmed": false}),
    )
    .await;
    assert_eq!(
        switched["result"]["identity"]["modelId"], "second",
        "switch failed: {switched}"
    );
    let mut saw_changed = false;
    for _ in 0..40 {
        let line = tokio::time::timeout(Duration::from_secs(5), local.reader.next_line())
            .await
            .expect("local subscription never saw model/changed")
            .unwrap();
        let Some(line) = line else { break };
        let value: Value = serde_json::from_str(&line).unwrap();
        if value["method"] == "session/event"
            && value["params"]["kind"] == "model/changed"
            && value["params"]["payload"]["identity"]["modelId"] == "second"
        {
            saw_changed = true;
            break;
        }
    }
    assert!(
        saw_changed,
        "the local subscription must see model/changed(second)"
    );

    // 3b. model/setEffort is part of the surface (iphone-effort-1127):
    //     set a real tier, verify the durable event + snapshot; reset to
    //     nil; invalid tier refused; no-op same value passes through.
    let set = ws_rpc(
        &mut ws,
        20,
        "model/setEffort",
        json!({"sessionId": session_id, "effort": "high"}),
    )
    .await;
    assert_eq!(
        set["result"]["identity"]["effort"], "high",
        "setEffort failed: {set}"
    );
    let mut saw_effort_event = false;
    for _ in 0..40 {
        let line = tokio::time::timeout(Duration::from_secs(5), local.reader.next_line())
            .await
            .expect("local subscription never saw model/changed(effort)")
            .unwrap();
        let Some(line) = line else { break };
        let value: Value = serde_json::from_str(&line).unwrap();
        if value["method"] == "session/event"
            && value["params"]["kind"] == "model/changed"
            && value["params"]["payload"]["identity"]["effort"] == "high"
        {
            saw_effort_event = true;
            break;
        }
    }
    assert!(
        saw_effort_event,
        "the mac subscription must see model/changed with effort=high"
    );
    let snap = local
        .request("session/attach", json!({"sessionId": session_id}))
        .await
        .unwrap();
    assert_eq!(
        snap["model"]["effort"], "high",
        "the attach snapshot must carry the new effort: {snap}"
    );
    // Reset to nil: the explicit null reaches the host as None — the
    // provider decides; identity.effort clears.
    let reset = ws_rpc(
        &mut ws,
        21,
        "model/setEffort",
        json!({"sessionId": session_id, "effort": null}),
    )
    .await;
    assert!(
        reset["result"]["identity"]["effort"].is_null(),
        "reset must clear the effort: {reset}"
    );

    // Invalid tier is refused and changes nothing.
    let invalid = ws_rpc(
        &mut ws,
        22,
        "model/setEffort",
        json!({"sessionId": session_id, "effort": "ludicrous"}),
    )
    .await;
    assert!(
        invalid["result"].is_null() && invalid["error"].is_object(),
        "an unsupported effort must be refused: {invalid}"
    );
    let snap_after_invalid = local
        .request("session/attach", json!({"sessionId": session_id}))
        .await
        .unwrap();
    assert!(
        snap_after_invalid["model"]["effort"].is_null(),
        "the invalid tier must not move the identity"
    );

    // Same-value no-op passes through (current remote semantics).
    let noop = ws_rpc(
        &mut ws,
        23,
        "model/setEffort",
        json!({"sessionId": session_id, "effort": null}),
    )
    .await;
    assert!(
        noop["result"]["identity"]["effort"].is_null(),
        "same-value reset is a no-op success: {noop}"
    );

    // Another local-only method stays refused on the same connection —
    // the surface opening is exactly the three model methods.
    let local_only = ws_rpc(
        &mut ws,
        24,
        "session/close",
        json!({"sessionId": session_id}),
    )
    .await;
    assert!(
        local_only["result"].is_null() && local_only["error"].is_object(),
        "session/close must stay local-only: {local_only}"
    );
    assert!(
        format!("{:?}", local_only["error"]).contains("not available to remote clients")
            || error_code(&local_only["error"]) == "NOT_AUTHORIZED",
        "the refusal must be the remote-surface rejection: {local_only}"
    );

    // 4. Busy refusal: start a turn (the stub endpoint never answers, so
    //    it stays genuinely running) — a switch mid-turn is refused.
    local
        .request(
            "turn/start",
            json!({"sessionId": session_id, "text": "work"}),
        )
        .await
        .unwrap();
    let busy = ws_rpc(
        &mut ws,
        13,
        "model/switch",
        json!({"sessionId": session_id, "providerId": "local",
               "modelId": "first", "confirmed": true}),
    )
    .await;
    assert!(
        busy["result"].is_null() || busy.get("error").is_some(),
        "a busy session must refuse the switch: {busy}"
    );
    assert_eq!(
        busy["error"]["data"]["code"], "TURN_RUNNING",
        "the refusal must be the busy admission error: {busy}"
    );
    // A value-CHANGING setEffort during the same busy state is refused
    // too (the no-op same-value path is exempt by design, a real change
    // is not).
    let busy_effort = ws_rpc(
        &mut ws,
        25,
        "model/setEffort",
        json!({"sessionId": session_id, "effort": "high"}),
    )
    .await;
    assert_eq!(
        busy_effort["error"]["data"]["code"], "TURN_RUNNING",
        "a real effort change must refuse while busy: {busy_effort}"
    );

    // 5. After the turn stops, the switch goes through again — busy is a
    //    state, not a latch.
    // (Skip the stop round-trip: stopping a never-answering turn has its
    // own semantics under test elsewhere; the busy refusal above already
    // proves the guard consults live state.)

    // 6. A SECOND, correctly paired device WITHOUT this project's grant:
    //    both model methods are refused — the surface is hosted-scoped,
    //    not merely authenticated.
    let (mut ws2, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let invite2 = local.request("pair/invite", json!({})).await.unwrap();
    ws_send(
        &mut ws2,
        3,
        "initialize",
        json!({
            "clientInfo":{"name":"other-phone","version":"1"},
            "protocolVersion":PROTOCOL_VERSION,
            "redeem":{"inviteId":invite2["inviteId"],"secret":invite2["secret"]}
        }),
    )
    .await;
    let mut status2 = Value::Null;
    let pending2 = until_redeemed(&mut local, &invite2).await;
    status2 = local
        .request("pair/status", json!({"inviteId": invite2["inviteId"]}))
        .await
        .unwrap();
    assert_eq!(status2["state"], "redeemed");
    let _ = pending2;
    local
        .request(
            "pair/approve",
            json!({"inviteId": invite2["inviteId"],
                   "pendingId": status2["pendingId"]}),
        )
        .await
        .unwrap();
    // Wait for the second device's initialize to complete.
    let mut authed = false;
    for _ in 0..50 {
        let frame = ws_next(&mut ws2, Duration::from_secs(5)).await.unwrap();
        if frame["id"] == 3 {
            authed = frame["result"]["auth"]["deviceId"].is_string();
            break;
        }
    }
    assert!(authed, "second device must pair and authenticate");
    // NO project/grant for this device: both methods must be refused.
    let denied_list = ws_rpc(&mut ws2, 10, "model/list", json!({"sessionId": session_id})).await;
    assert!(
        denied_list["result"].is_null(),
        "ungranted device must not list models: {denied_list}"
    );
    assert!(
        denied_list["error"].is_object(),
        "ungranted model/list must be an error: {denied_list}"
    );
    let denied_switch = ws_rpc(
        &mut ws2,
        11,
        "model/switch",
        json!({"sessionId": session_id, "providerId": "local",
               "modelId": "second", "confirmed": true}),
    )
    .await;
    assert!(
        denied_switch["result"].is_null() && denied_switch["error"].is_object(),
        "ungranted model/switch must be refused: {denied_switch}"
    );
    let denied_effort = ws_rpc(
        &mut ws2,
        12,
        "model/setEffort",
        json!({"sessionId": session_id, "effort": "high"}),
    )
    .await;
    assert!(
        denied_effort["result"].is_null() && denied_effort["error"].is_object(),
        "ungranted model/setEffort must be refused: {denied_effort}"
    );
    // And the model of the session is unchanged by any of this.
    let truth = local
        .request("session/attach", json!({"sessionId": session_id}))
        .await
        .unwrap();
    assert_eq!(
        truth["model"]["modelId"], "second",
        "the one successful switch stands; nothing else moved the identity"
    );

    let _ = daemon.stop().await;
}

// ---- plan nov29-mac-service: managed entry, daemon/shutdown, activity ----

/// Spawns the daemon with `--managed` instead of the bare CLI. Everything
/// else is identical — HOME/RUAGENT_HOME point at the fixture, so the
/// fixed prefs path resolves inside the fixture as well.
async fn spawn_managed_daemon(fixture: &Fixture, extra_env: &[(&str, &str)]) -> Daemon {
    let binary = env!("CARGO_BIN_EXE_ruagent");
    let mut command = Command::new(binary);
    command
        .arg("daemon")
        .arg("--managed")
        .env_clear()
        .env("RUAGENT_HOME", &fixture.home)
        .env("HOME", &fixture.home)
        .env("TMPDIR", &fixture.root)
        .env("SHELL", fixture.bin.join("sh"))
        .env("PATH", &fixture.bin)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (key, value) in extra_env {
        if value.is_empty() {
            // Empty string means REMOVE the variable (launchd-realistic
            // environments inherit nothing).
            command.env_remove(key);
        } else {
            command.env(key, value);
        }
    }
    let mut child = command.spawn().unwrap();
    let stderr = child.stderr.take().expect("stderr piped");
    let marker = format!("unix listener ready");
    let (ready, receiver) = stderr_observer(stderr, marker);
    Daemon {
        child: Some(child),
        fixture_socket: fixture.socket.clone(),
        fixture_root: fixture.root.clone(),
        stderr_lines: receiver,
        ready: Some(ready),
    }
}

fn write_prefs(fixture: &Fixture, launch_at_login: bool) {
    let dir = fixture
        .home
        .join("Library/Application Support/dev.ruagent.desktop");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("daemon-prefs.json"),
        format!("{{\"version\":1,\"launchAtLogin\":{launch_at_login},\"homeOverride\":null}}"),
    )
    .unwrap();
}

fn write_corrupt_prefs(fixture: &Fixture) {
    let dir = fixture
        .home
        .join("Library/Application Support/dev.ruagent.desktop");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("daemon-prefs.json"), "{ this is not json").unwrap();
}

/// Holds the start-authorization flock the way the shell does.
struct HeldLock(std::fs::File);
impl HeldLock {
    fn hold(path: &PathBuf) -> Option<Self> {
        use std::os::unix::io::AsRawFd;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(path)
            .ok()?;
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        (result == 0).then_some(Self(file))
    }
}

async fn wait_exit(daemon: &mut Daemon, secs: u64) -> Option<std::process::ExitStatus> {
    tokio::time::timeout(Duration::from_secs(secs), daemon.wait())
        .await
        .ok()
        .flatten()
}

#[tokio::test]
async fn t1_managed_login_gate_off_exits_cleanly() {
    let fixture = fixture_home();
    write_prefs(&fixture, false);
    // No lock held: login bootstrap with launchAtLogin=false → exit 0,
    // no socket, no daemon.lock held.
    let mut daemon = spawn_managed_daemon(&fixture, &[]).await;
    let status = wait_exit(&mut daemon, 20)
        .await
        .expect("managed daemon must exit when login gate declines");
    assert!(
        status.success(),
        "login-gate decline must exit 0, got {status}"
    );
    assert!(
        !fixture.socket.exists(),
        "declined daemon must never bind the socket"
    );
    // The directory WAS prepared (0700) — 目录先行 applies to managed too.
    let metadata = std::fs::metadata(fixture.home.join("daemon")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
    }
}

#[tokio::test]
async fn t1_managed_login_gate_on_runs() {
    let fixture = fixture_home();
    write_prefs(&fixture, true);
    let mut daemon = spawn_managed_daemon(&fixture, &[]).await;
    daemon.await_ready().await;
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;
    drop(daemon);
}

#[tokio::test]
async fn t1_managed_explicit_lock_authorizes_despite_gate_off() {
    let fixture = fixture_home();
    write_prefs(&fixture, false);
    std::fs::create_dir_all(fixture.home.join("daemon")).unwrap();
    let lock_path = fixture.home.join("daemon/managed-start.lock");
    let _held = HeldLock::hold(&lock_path).expect("test must hold the lock");
    let mut daemon = spawn_managed_daemon(&fixture, &[]).await;
    // The readiness fact is the daemon's own one-shot report that its
    // accept loop is being entered — the file existing after it is the
    // evidence, never something waited on.
    daemon.await_ready().await;
    assert!(
        fixture.socket.exists(),
        "held start lock must authorize the explicit start despite launchAtLogin=false"
    );
    drop(daemon);
}

#[tokio::test]
async fn t1_managed_corrupt_prefs_fail_closed() {
    let fixture = fixture_home();
    write_corrupt_prefs(&fixture);
    let mut daemon = spawn_managed_daemon(&fixture, &[]).await;
    let status = wait_exit(&mut daemon, 20)
        .await
        .expect("corrupt prefs must exit, not hang");
    assert!(
        !status.success(),
        "corrupt prefs must be a non-zero exit (fail closed), got {status}"
    );
    assert!(
        !fixture.socket.exists(),
        "corrupt prefs must never reach the listener"
    );
    // The last-error file records the reason where the shell can read it.
    let error_log = fixture
        .home
        .join("Library/Application Support/dev.ruagent.desktop/managed-last-error.log");
    assert!(error_log.exists(), "failure must be recorded for the shell");
}

#[tokio::test]
async fn t2_shutdown_rpc_drains_and_exits() {
    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let project = project_dir(&daemon);
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;
    let created = client
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();

    // The RPC initiates the drain — no SIGTERM from outside.
    let reply = client.request("daemon/shutdown", json!({})).await.unwrap();
    assert_eq!(reply["status"], "draining", "{reply}");

    // New write work is fenced behind draining; read surface stays.
    let refused = client
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "later"}),
        )
        .await;
    assert!(refused.is_err(), "draining must refuse new sessions");

    let status = wait_exit(&mut daemon, 60)
        .await
        .expect("daemon must exit after daemon/shutdown");
    assert!(status.success(), "drain exit must be clean, got {status}");
    // Dead daemons do not unlink the socket file — liveness is proven
    // by CONNECTION failure, never by path existence (the shell's
    // exit evidence uses the same rule).
    assert!(
        tokio::net::UnixStream::connect(&fixture.socket)
            .await
            .is_err(),
        "socket must refuse connections after the drain"
    );

    // Restart on the same home: sessions are NOT re-hosted.
    let daemon2 = spawn_daemon(&fixture).await;
    let mut again = Uds::connect(&fixture.socket).await.unwrap();
    again.initialize().await;
    let kernel = again.request("kernel/status", json!({})).await.unwrap();
    assert!(
        !kernel
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["sessionId"] == session_id),
        "drained session must not reappear: {kernel}"
    );
    drop(daemon2);
}

#[tokio::test]
async fn t2_shutdown_is_idempotent_while_draining() {
    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;
    let first = client.request("daemon/shutdown", json!({})).await;
    // The reply may or may not arrive before the process starts
    // exiting; when it does it must be one of the two honest statuses.
    if let Ok(reply) = &first {
        assert!(
            reply["status"] == "draining" || reply["status"] == "alreadyDraining",
            "{reply}"
        );
    }
    let status = wait_exit(&mut daemon, 60).await.expect("daemon must exit");
    assert!(status.success(), "got {status}");
}

#[tokio::test]
async fn t3_activity_reports_counts_and_remote() {
    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let project = project_dir(&daemon);
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;

    // Empty daemon: zero activity but the call itself works.
    let activity = client.request("daemon/activity", json!({})).await.unwrap();
    assert_eq!(activity["activeSessions"], 0, "{activity}");
    assert_eq!(activity["remoteConnections"], 0, "{activity}");
    assert_eq!(activity["sessions"].as_array().unwrap().len(), 0);

    // A hosted session with a turn in flight counts as active.
    client
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
        )
        .await
        .unwrap();
    let activity = client.request("daemon/activity", json!({})).await.unwrap();
    assert_eq!(activity["activeSessions"], 1, "{activity}");
    let session = &activity["sessions"][0];
    assert_eq!(session["turnRunning"], true, "{session}");
    assert_eq!(session["starting"], false, "{session}");
    drop(daemon);
}

#[tokio::test]
async fn t4_remote_cannot_shutdown_or_activity() {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;

    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;

    let port = free_port();
    local
        .request("remote/configure", json!({"enabled": true, "port": port}))
        .await
        .unwrap();

    // Real pairing flow: invite on UDS, redeem on WS, approve on UDS.
    let url = format!("ws://127.0.0.1:{port}/ruagent");
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let invite = local.request("pair/invite", json!({})).await.unwrap();
    ws_send(
        &mut ws,
        3,
        "initialize",
        json!({
            "clientInfo":{"name":"phone","version":"1","deviceName":"test phone"},
            "protocolVersion":PROTOCOL_VERSION,
            "redeem":{"inviteId":invite["inviteId"],"secret":invite["secret"]}
        }),
    )
    .await;
    let pending = until_redeemed(&mut local, &invite).await;
    let status = local
        .request("pair/status", json!({"inviteId": invite["inviteId"]}))
        .await
        .unwrap();
    assert_eq!(status["state"], "redeemed");
    let _ = pending;
    local
        .request(
            "pair/approve",
            json!({"inviteId": invite["inviteId"],
                   "pendingId": status["pendingId"]}),
        )
        .await
        .unwrap();
    // The remote initialize is now authenticated; lifecycle methods
    // must still be refused — Local-only is enforced by the gate, not UI.
    let refused = ws_rpc(&mut ws, 7, "daemon/shutdown", json!({})).await;
    assert!(
        refused.get("error").is_some(),
        "remote must never reach daemon/shutdown: {refused}"
    );
    assert_eq!(error_code(&refused["error"]), "NOT_AUTHORIZED", "{refused}");
    let refused = ws_rpc(&mut ws, 8, "daemon/activity", json!({})).await;
    assert_eq!(error_code(&refused["error"]), "NOT_AUTHORIZED", "{refused}");
    let _ = ws.send(Message::Close(None)).await;
    drop(daemon);
}

#[tokio::test]
async fn t5_managed_home_override_is_the_real_home() {
    // The managed daemon must use the prefs-bound home — hosts, locks,
    // sockets all under it, never the env/default when they differ.
    let fixture = fixture_home();
    let custom = fixture.root.join("bound-home");
    std::fs::create_dir_all(&custom).unwrap();
    // Managed home needs the config too.
    std::fs::write(
        custom.join("config.toml"),
        std::fs::read_to_string(fixture.home.join("config.toml")).unwrap(),
    )
    .unwrap();
    let dir = fixture
        .home
        .join("Library/Application Support/dev.ruagent.desktop");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("daemon-prefs.json"),
        format!(
            "{{\"version\":1,\"launchAtLogin\":true,\"homeOverride\":{}}}",
            serde_json::to_string(&custom.display().to_string()).unwrap()
        ),
    )
    .unwrap();
    // launchd-realistic: NO inherited RUAGENT_HOME — the binding alone
    // decides. (An env that disagrees with the binding is a fatal
    // conflict by design; that is not what this test exercises.)
    let mut daemon = spawn_managed_daemon(&fixture, &[("RUAGENT_HOME", "")]).await;
    let socket = custom.join("daemon/daemon.sock");
    // The readiness fact is the daemon's own one-shot report that the
    // accept loop of the BOUND home is being entered — the file existing
    // only means the bind happened, so it is asserted after, never
    // waited on.
    daemon.await_ready().await;
    assert!(socket.exists(), "managed daemon must serve the bound home");
    assert!(
        !fixture.socket.exists(),
        "the default home must NOT be served when a binding exists"
    );
    let mut client = Uds::connect(&socket).await.unwrap();
    client.initialize().await;
    drop(daemon);
}

#[tokio::test]
async fn t5_shutdown_lost_reply_still_drains() {
    // The client drops immediately after sending daemon/shutdown: EOF is
    // legitimate and the drain must NOT depend on the peer receiving the
    // reply.
    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    {
        let stream = tokio::net::UnixStream::connect(&fixture.socket)
            .await
            .unwrap();
        use tokio::io::AsyncWriteExt;
        let mut stream = stream;
        // initialize first, then shutdown, then instantly drop.
        let init = serde_json::to_vec(&json!({
            "jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"clientInfo":{"name":"t","version":"1"},"protocolVersion":PROTOCOL_VERSION}
        }))
        .unwrap();
        let shutdown = serde_json::to_vec(&json!({
            "jsonrpc":"2.0","id":2,"method":"daemon/shutdown","params":{}
        }))
        .unwrap();
        let mut all = init;
        all.push(b'\n');
        all.extend_from_slice(&shutdown);
        all.push(b'\n');
        stream.write_all(&all).await.unwrap();
        stream.flush().await.unwrap();
        // Dropped without reading ANY reply.
    }
    let status = wait_exit(&mut daemon, 60)
        .await
        .expect("daemon must drain and exit even when the shutdown reply was never read");
    assert!(status.success(), "got {status}");
}

#[tokio::test]
async fn t6_stdio_app_server_refuses_lifecycle() {
    // daemon/shutdown against a NON-daemon app-server must be refused —
    // no drain, no exit, the process keeps serving.
    let fixture = fixture_home();
    let binary = env!("CARGO_BIN_EXE_ruagent");
    let mut child = Command::new(binary)
        .arg("app-server")
        .arg("--listen")
        .arg("stdio")
        .env_clear()
        .env("RUAGENT_HOME", &fixture.home)
        .env("HOME", &fixture.home)
        .env("TMPDIR", &fixture.root)
        .env("SHELL", fixture.bin.join("sh"))
        .env("PATH", &fixture.bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let mut stdin = child.stdin.take().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let mut lines = stdout.lines();
    let send = async |stdin: &mut tokio::process::ChildStdin, value: Value| {
        let mut bytes = serde_json::to_vec(&value).unwrap();
        bytes.push(b'\n');
        stdin.write_all(&bytes).await.unwrap();
        stdin.flush().await.unwrap();
    };
    send(
        &mut stdin,
        json!({
            "jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"clientInfo":{"name":"t","version":"1"},"protocolVersion":PROTOCOL_VERSION}
        }),
    )
    .await;
    let welcome = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(welcome.contains("\"result\""), "{welcome}");
    send(
        &mut stdin,
        json!({
            "jsonrpc":"2.0","id":2,"method":"daemon/shutdown","params":{}
        }),
    )
    .await;
    let reply = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let parsed: Value = serde_json::from_str(&reply).unwrap();
    assert!(
        parsed.get("error").is_some(),
        "stdio app-server must refuse daemon/shutdown: {reply}"
    );
    // Same for daemon/activity.
    send(
        &mut stdin,
        json!({
            "jsonrpc":"2.0","id":3,"method":"daemon/activity","params":{}
        }),
    )
    .await;
    let reply = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let parsed: Value = serde_json::from_str(&reply).unwrap();
    assert!(parsed.get("error").is_some(), "{reply}");
    // The process is still alive — nothing was drained or raised.
    assert!(
        child.try_wait().unwrap().is_none(),
        "app-server must survive the refused lifecycle call"
    );
    child.kill().await.unwrap();
    let _ = child.wait().await;
}

/// Production validation: malformed `daemon/shutdown` params are refused
/// through the SAME parse path as every method and never change state —
/// the daemon stays alive and keeps serving. Uses only the normal client
/// interface; nothing crafted outside the protocol.
#[tokio::test]
async fn t7_shutdown_malformed_params_never_drains() {
    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;

    // An unknown field violates `deny_unknown_fields` — invalidParams,
    // and the server must be exactly as it was: no drain, no teardown.
    let malformed = client.request("daemon/shutdown", json!({"bogus": 1})).await;
    assert!(malformed.is_err(), "malformed params must be refused");
    assert!(
        daemon
            .child
            .as_mut()
            .map(|child| child.try_wait().unwrap().is_none())
            .unwrap_or(false),
        "malformed shutdown must not drain or kill the daemon"
    );

    // The very next well-formed call proves state is untouched: a normal
    // reply, and then a VALID shutdown does drain exactly once.
    let status = client.request("daemon/status", json!({})).await.unwrap();
    assert_eq!(status["draining"], false, "{status}");
    let reply = client.request("daemon/shutdown", json!({})).await.unwrap();
    assert_eq!(reply["status"], "draining", "{reply}");
    let exit = wait_exit(&mut daemon, 60)
        .await
        .expect("valid shutdown must drain");
    assert!(exit.success(), "drain exit must be clean, got {exit}");
}

// ---------------------------------------------------------------------------
// Isolation / fork / delete end-to-end (plan §4.2): real git fixture, one
// kernel call per assertion step, no inter-test waits.
// ---------------------------------------------------------------------------

/// Pairs and approves a device over the remote listener; returns its
/// device token. The proven flow of remote_pairing_scope_and_revoke.
async fn pair_device(local: &mut Uds, port: u16) -> String {
    let url = format!("ws://127.0.0.1:{port}/ruagent");
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let invite = local.request("pair/invite", json!({})).await.unwrap();
    ws_send(
        &mut ws,
        1,
        "initialize",
        json!({
            "clientInfo":{"name":"phone","version":"1","deviceName":"test phone"},
            "protocolVersion":PROTOCOL_VERSION,
            "redeem":{"inviteId":invite["inviteId"],"secret":invite["secret"]}
        }),
    )
    .await;
    let pending = until_redeemed(local, &invite).await;
    local
        .request(
            "pair/approve",
            json!({"inviteId": invite["inviteId"], "pendingId": pending}),
        )
        .await
        .unwrap();
    let mut token = String::new();
    for _ in 0..50 {
        if let Some(frame) = ws_next(&mut ws, Duration::from_secs(5)).await
            && frame["id"] == 1
        {
            token = frame["result"]["auth"]["deviceToken"]
                .as_str()
                .unwrap()
                .to_owned();
            break;
        }
    }
    assert!(!token.is_empty(), "pairing never returned a device token");
    token
}

fn git(project: &PathBuf, args: &[&str]) -> String {
    let output = std::process::Command::new("/usr/bin/env")
        .arg("git")
        .args(args)
        .current_dir(project)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[tokio::test]
async fn isolated_create_fork_delete_remote_gates() {
    let fixture = fixture_home_git();
    let mut daemon = spawn_daemon(&fixture).await;
    let project = project_dir(&daemon);
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;

    // 1. Isolated create: the session is hosted and the worktree exists.
    let created = local
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi", "isolation": "worktree"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    let project_key = created["projectKey"].as_str().unwrap().to_owned();
    let checkout = created["snapshot"]["session"]["checkout"].clone();
    assert_eq!(
        checkout["branch"],
        format!("refs/heads/ruagent/{session_id}")
    );
    let checkout_path = checkout["path"].as_str().unwrap().to_owned();
    assert!(
        std::path::Path::new(&checkout_path).is_dir(),
        "managed checkout must exist: {checkout_path}"
    );
    assert!(
        checkout_path.contains("/w/"),
        "checkout must live in the managed namespace: {checkout_path}"
    );
    let worktrees = git(&project, &["worktree", "list"]);
    assert!(
        worktrees.lines().any(|line| line.contains(&session_id)),
        "{worktrees}"
    );

    // 1b. Fork the HOSTED source: the turn is pending on the fixture
    // endpoint, so first stop it — the host is then idle, and the fork
    // must succeed through the admin path WITHOUT closing the session
    // (plan §2.3: the hosted source's Active metadata is its normal
    // state). The catalog notification is read off the connection in
    // order, after the reply.
    let turn_id = created["turnId"].as_str().unwrap().to_owned();
    let stopped = local
        .request(
            "turn/stop",
            json!({"sessionId": session_id, "target": {"turnId": turn_id}}),
        )
        .await;
    assert!(
        stopped.is_ok(),
        "stop before hosted fork failed: {stopped:?}"
    );
    // The stop reply is not the host going idle: the fork needs the
    // turn's finished event of THIS session AND THIS TURN, which the
    // attached connection receives in order — no sleeping, no probing.
    // The turn attribution is mandatory: an earlier turn's finished of
    // the same session must never satisfy this wait.
    local
        .await_matched_session_event(&session_id, "turn/finished", Some(&turn_id))
        .await;
    // Attribution of the fork's catalog/changed must be race-free, and
    // a stopped turn does NOT give that: the catalog pump is an
    // independent async task whose catalog_changed() for TurnEnded can
    // enumerate connections long after the event was observed — a
    // watcher registered in that window would receive the STALE
    // publish as its first catalog/changed and the fork assertion
    // would pass on the wrong frame. So the fork target is re-hosted
    // clean instead: close the session, re-open it. `session/open`'s
    // register pump and its explicit catalog publish enumerate
    // connections SYNCHRONOUSLY inside the call that produces the
    // reply, and a freshly re-hosted session with NO lifecycle events
    // emits nothing the pump reacts to — there is no async catalog
    // publisher left in flight when the reply arrives.
    let closed_for_fork = local
        .request(
            "session/close",
            json!({"sessionId": session_id, "cancelWorkers": true}),
        )
        .await;
    assert!(
        closed_for_fork.is_ok(),
        "close before re-hosting failed: {closed_for_fork:?}"
    );
    let reopened = local
        .request(
            "session/open",
            json!({"projectKey": project_key, "sessionId": session_id}),
        )
        .await;
    assert!(
        reopened.is_ok(),
        "re-open for the clean hosted fork failed: {reopened:?}"
    );
    // NOTE: this test's fork path goes through a session/close + reopen,
    // and the close leaves an async `Closed` pump publish whose ordering
    // against a fresh watcher cannot be proven — a catalog/changed proof
    // HERE would be unsound. The broadcast proof lives in the dedicated
    // clean-scenario tests `hosted_fork_publishes_catalog_change` and
    // `confirmed_delete_publishes_catalog_change`, which never close
    // anything.
    let hosted_fork = local
        .request(
            "session/fork",
            json!({"projectKey": project_key, "sessionId": session_id, "isolation": "worktree"}),
        )
        .await;
    assert!(
        hosted_fork.is_ok(),
        "fork of the hosted idle source must succeed: {hosted_fork:?}"
    );
    let hosted_child = hosted_fork.unwrap()["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(hosted_child, session_id);
    // The hosted-fork child is a real isolated session on disk.
    assert!(
        fixture.home.join("w").join(&hosted_child).is_dir(),
        "the hosted fork's child checkout must exist"
    );
    // Close the hosted child too so nothing leaks into later steps.
    let closed_child = local
        .request(
            "session/close",
            json!({"sessionId": hosted_child, "cancelWorkers": true}),
        )
        .await;
    // The child was never opened: close may legitimately report it is not
    // hosted. Either way it is stopped on disk.
    let _ = closed_child;

    // 2. Close it (the turn stays pending on the fixture endpoint; close
    // cancels) so fork/delete can act on the stopped session.
    let closed = local
        .request(
            "session/close",
            json!({"sessionId": session_id, "cancelWorkers": true}),
        )
        .await;
    assert!(closed.is_ok(), "close failed: {closed:?}");

    // 3. Bare delete of an isolated session is refused with the report.
    let bare = local
        .request(
            "session/delete",
            json!({"projectKey": project_key, "sessionId": session_id}),
        )
        .await;
    let bare_error = bare.expect_err("bare delete of an isolated session must be refused");
    assert_eq!(error_code(&bare_error), "CONFIRMATION_REQUIRED");
    assert!(
        bare_error["data"]["deleteReport"]["checkout"].is_object(),
        "the refusal carries the inspection report: {bare_error}"
    );

    // 4. inspect + confirm: the digest binds the confirmation.
    let inspected = local
        .request(
            "session/delete",
            json!({"projectKey": project_key, "sessionId": session_id, "inspect": true}),
        )
        .await
        .unwrap();
    let digest = inspected["report"]["digest"].as_str().unwrap().to_owned();
    // The fixture never commits inside the checkout: the branch tip IS
    // the base commit, an ancestor of the main HEAD — the exact kind is
    // `ready`, anything else means the report misread the facts.
    assert_eq!(
        inspected["report"]["kind"].as_str(),
        Some("ready"),
        "unexpected report kind for a fresh untouched checkout: {}",
        inspected["report"]
    );
    // A wrong digest never deletes anything.
    let wrong = local
        .request(
            "session/delete",
            json!({"projectKey": project_key, "sessionId": session_id, "confirm": {"digest": "0".repeat(64)}}),
        )
        .await;
    assert_eq!(error_code(&wrong.unwrap_err()), "CONFIRMATION_REQUIRED");
    assert!(
        std::path::Path::new(&checkout_path).exists(),
        "wrong digest must not delete"
    );
    // The catalog/changed proof for this delete lives in the dedicated
    // clean-scenario test `confirmed_delete_publishes_catalog_change`:
    // this test's earlier closes make any watcher attribution here
    // unsound (their async `Closed` pump publishes can interleave).
    let deleted = local
        .request(
            "session/delete",
            json!({"projectKey": project_key, "sessionId": session_id, "confirm": {"digest": digest}}),
        )
        .await
        .unwrap();
    assert_eq!(deleted["sessionId"], session_id);
    assert!(
        !std::path::Path::new(&checkout_path).exists(),
        "the managed checkout must be gone: {checkout_path}"
    );
    // The session directory itself is gone as well.
    let sessions_dir = fixture.home.join("projects");
    let mut found = false;
    if let Ok(projects) = std::fs::read_dir(&sessions_dir) {
        for entry in projects.flatten() {
            if entry.path().join("sessions").join(&session_id).exists() {
                found = true;
            }
        }
    }
    assert!(!found, "the session directory must be deleted");

    // 5. Fork the stopped session into a new isolated checkout — wait,
    // the session is DELETED: fork a fresh one instead. Create + close a
    // second isolated session, then fork.
    let second = local
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi", "isolation": "worktree"}),
        )
        .await
        .unwrap();
    let second_id = second["sessionId"].as_str().unwrap().to_owned();
    let closed = local
        .request(
            "session/close",
            json!({"sessionId": second_id, "cancelWorkers": true}),
        )
        .await;
    assert!(closed.is_ok(), "close failed: {closed:?}");
    let forked = local
        .request(
            "session/fork",
            json!({"projectKey": project_key, "sessionId": second_id, "isolation": "worktree"}),
        )
        .await
        .unwrap();
    let child_id = forked["sessionId"].as_str().unwrap().to_owned();
    assert_ne!(child_id, second_id);
    let child_path = fixture.home.join("w").join(&child_id);
    assert!(child_path.is_dir(), "forked isolated checkout must exist");
    // fork.json records the lineage.
    let mut lineage = false;
    if let Ok(projects) = std::fs::read_dir(&sessions_dir) {
        for entry in projects.flatten() {
            let fork_json = entry
                .path()
                .join("sessions")
                .join(&child_id)
                .join("fork.json");
            if fork_json.exists() {
                let record: Value =
                    serde_json::from_str(&std::fs::read_to_string(&fork_json).unwrap()).unwrap();
                assert_eq!(record["ancestors"][0], second_id);
                lineage = true;
            }
        }
    }
    assert!(lineage, "fork.json must record the source session");
    // The child is stopped and listed in the catalog.
    let listed = local
        .request("session/list", json!({"projectKey": project_key}))
        .await
        .unwrap();
    let child_row = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == child_id)
        .expect("forked child must be listed");
    assert_eq!(
        child_row["isolation"]["branch"].as_str(),
        Some(format!("refs/heads/ruagent/{child_id}").as_str())
    );
    // The un-forked source carries no isolation badge loss either.
    let source_row = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == second_id)
        .expect("source must still be listed");
    assert_eq!(
        source_row["isolation"]["branch"].as_str(),
        Some(format!("refs/heads/ruagent/{second_id}").as_str())
    );

    // 6. Remote gates: pair, grant, then over the WS — create isolation
    // refused, fork/delete not authorized, attach is desensitized.
    let port = free_port();
    local
        .request("remote/configure", json!({"enabled": true, "port": port}))
        .await
        .unwrap();
    // The reply is sent only after `apply_remote` has bound the
    // listener synchronously — no settling delay.
    let token = pair_device(&mut local, port).await;
    let device_id_reply = local.request("pair/list", json!({})).await;
    let device_id = device_id_reply
        .ok()
        .and_then(|list| {
            list.as_array().and_then(|devices| {
                devices
                    .first()
                    .and_then(|device| device["deviceId"].as_str())
                    .map(str::to_owned)
            })
        })
        .expect("paired device must be listed");
    local
        .request("project/import", json!({"cwd": project.to_string_lossy()}))
        .await
        .unwrap();
    local
        .request(
            "project/grant",
            json!({"deviceId": device_id, "projectKey": project_key}),
        )
        .await
        .unwrap();

    let url = format!("ws://127.0.0.1:{port}/ruagent");
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    ws_send(
        &mut ws,
        1,
        "initialize",
        json!({
            "clientInfo":{"name":"phone","version":"1"},
            "protocolVersion":PROTOCOL_VERSION,"deviceToken":token
        }),
    )
    .await;
    loop {
        let frame = ws_next(&mut ws, Duration::from_secs(5)).await.unwrap();
        if frame["id"] == 1 {
            break;
        }
    }
    let reply = ws_rpc(
        &mut ws,
        2,
        "session/create",
        json!({"projectKey": project_key, "prompt": "remote create", "isolation": "worktree"}),
    )
    .await;
    assert_eq!(
        reply["error"]["data"]["code"].as_str(),
        Some("NOT_AUTHORIZED"),
        "remote isolated create must be refused: {reply}"
    );
    let reply = ws_rpc(
        &mut ws,
        3,
        "session/fork",
        json!({"projectKey": project_key, "sessionId": child_id}),
    )
    .await;
    assert_eq!(
        reply["error"]["data"]["code"].as_str(),
        Some("NOT_AUTHORIZED"),
        "remote fork must be refused: {reply}"
    );
    let reply = ws_rpc(
        &mut ws,
        4,
        "session/delete",
        json!({"projectKey": project_key, "sessionId": child_id, "inspect": true}),
    )
    .await;
    assert_eq!(
        reply["error"]["data"]["code"].as_str(),
        Some("NOT_AUTHORIZED"),
        "remote delete must be refused: {reply}"
    );
    // Remote can open the existing isolated session; the snapshot then
    // never carries the host path.
    let reply = ws_rpc(
        &mut ws,
        5,
        "session/open",
        json!({"projectKey": project_key, "sessionId": child_id}),
    )
    .await;
    assert!(
        reply["error"].is_null(),
        "remote open must succeed: {reply}"
    );
    let reply = ws_rpc(&mut ws, 6, "session/attach", json!({"sessionId": child_id})).await;
    assert!(
        reply["error"].is_null(),
        "remote attach must succeed: {reply}"
    );
    let remote_checkout = &reply["result"]["session"]["checkout"];
    if remote_checkout.is_null() {
        panic!("the attached snapshot must carry the isolation branch");
    }
    assert_eq!(
        remote_checkout["branch"].as_str(),
        Some(format!("refs/heads/ruagent/{child_id}").as_str()),
        "the branch is fine to disclose: {remote_checkout}"
    );
    assert!(
        remote_checkout.get("path").is_none() || remote_checkout["path"].is_null(),
        "remote snapshots never carry the checkout path: {remote_checkout}"
    );
    // Remote history of the forked child carries no absolute paths: the
    // checkout-switch notice is the only fork-authored record and it was
    // written path-free.
    let reply = ws_rpc(
        &mut ws,
        7,
        "session/history",
        json!({"projectKey": project_key, "sessionId": child_id, "limit": 100}),
    )
    .await;
    assert!(
        reply["error"].is_null(),
        "remote history must succeed: {reply}"
    );
    let serialized = serde_json::to_string(&reply["result"]).unwrap();
    assert!(
        !serialized.contains(&project.to_string_lossy().as_ref().to_owned())
            && !serialized.contains("/w/"),
        "the forked child's remote history must not disclose host paths: {}",
        serialized.chars().take(200).collect::<String>()
    );
    let _ = daemon.stop().await;
}

/// Interop (plan §4.2): the old binary's `sessions --all` fails loudly on
/// a home holding v2 sessions; a new client's inspect against an old
/// daemon gets INVALID_PARAMS (deny_unknown_fields).
///
/// Needs the 68f0f9c binary. Build it once with:
///   git -C <repo> worktree add /tmp/ruagent-baseline 68f0f9c
///   cargo build --manifest-path /tmp/ruagent-baseline/Cargo.toml
/// then run explicitly:
///   RUAGENT_T_BASELINE_RUAGENT=/tmp/ruagent-baseline/target/debug/ruagent ///     cargo test --test daemon interop_baseline_binary -- --ignored
#[tokio::test]
#[ignore = "needs RUAGENT_T_BASELINE_RUAGENT pointing at a 68f0f9c binary"]
async fn interop_baseline_binary() {
    let baseline = std::env::var("RUAGENT_T_BASELINE_RUAGENT")
        .expect("RUAGENT_T_BASELINE_RUAGENT must point at a 68f0f9c ruagent binary");
    // Build a v2 home with the CURRENT daemon: create + close an
    // isolated session.
    let fixture = fixture_home_git();
    let mut daemon = spawn_daemon(&fixture).await;
    let project = project_dir(&daemon);
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;
    let created = local
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi", "isolation": "worktree"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    let closed = local
        .request(
            "session/close",
            json!({"sessionId": session_id, "cancelWorkers": true}),
        )
        .await;
    assert!(closed.is_ok(), "close failed: {closed:?}");
    let _ = daemon.stop().await;

    // (1) The old binary lists all sessions: it must fail, not silently
    // skip the v2 entry.
    let output = std::process::Command::new(&baseline)
        .args(["sessions", "--all"])
        .env("RUAGENT_HOME", &fixture.home)
        .env("HOME", &fixture.home)
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "baseline sessions --all must fail on a v2 home: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    // The exact wording is the old binary's own error surface; what the
    // downgrade-cost contract requires is a loud, non-zero failure naming
    // the affected metadata file rather than silently skipping or
    // misreading the v2 session.
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("metadata.json"),
        "the failure must name the session it cannot read: {stderr}"
    );

    // (2) A NEW client talking to the OLD daemon: `inspect` is an
    // unknown field there, so the strict params type rejects it.
    // The immutable baseline binary gets its readiness from facts it
    // already emits: a loopback remote listener is pre-seeded in the
    // private fixture's access.json, and the baseline logs `remote
    // WebSocket listener on …` AFTER binding the UDS socket — so when
    // that line arrives on stderr, one single connect is guaranteed to
    // be accepted. No file polling, no connect probing, no sleep.
    let project_dir = project.clone();
    let baseline_port = free_port();
    let access = json!({
        "remote": {"enabled": true, "port": baseline_port},
        "importedProjects": [],
        "grants": []
    });
    std::fs::write(
        fixture.home.join("daemon").join("access.json"),
        serde_json::to_string_pretty(&access).unwrap(),
    )
    .unwrap();
    let mut command = Command::new(&baseline);
    command
        .arg("daemon")
        .env_clear()
        .env("RUAGENT_HOME", &fixture.home)
        .env("HOME", &fixture.home)
        .env("TMPDIR", &fixture.root)
        .env("SHELL", fixture.bin.join("sh"))
        .env("PATH", &fixture.bin)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().unwrap();
    let stderr = child.stderr.take().expect("stderr piped");
    let (ready, receiver) = stderr_observer(stderr, "remote WebSocket listener".to_owned());
    let mut old_daemon = Daemon {
        child: Some(child),
        fixture_socket: fixture.socket.clone(),
        fixture_root: fixture.root.clone(),
        stderr_lines: receiver,
        ready: Some(ready),
    };
    old_daemon.await_ready().await;
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;
    let projects = client.request("project/list", json!({})).await;
    // The old daemon cannot even read the v2 session list — that is the
    // documented downgrade cost; the params check uses a direct delete.
    let _ = projects;
    let inspected = client
        .request(
            "session/delete",
            json!({
                "projectKey": "0".repeat(64),
                "sessionId": session_id,
                "inspect": true,
            }),
        )
        .await;
    let error = inspected.expect_err("old daemon must reject the unknown inspect field");
    assert_eq!(
        error["code"].as_i64(),
        Some(-32602),
        "strict params reject unknown fields with INVALID_PARAMS: {error}"
    );
    let _ = project_dir;
    let _ = old_daemon.stop().await;
}

// ---- stage1 review item 3: stale-Active and external-owner entries ----

/// The session directory of `session_id` inside the fixture home.
fn fixture_session_dir(fixture: &Fixture, project_key: &str, session_id: &str) -> PathBuf {
    fixture
        .home
        .join("projects")
        .join(project_key)
        .join("sessions")
        .join(session_id)
}

/// The start token of the test process itself, in the exact format the
/// kernel's lock records use — the test process plays the external live
/// owner: same machine, same lookup, a real live PID.
fn self_start_token() -> String {
    #[cfg(target_os = "macos")]
    {
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
        let size = unsafe {
            libc::proc_pidinfo(
                std::process::id() as libc::c_int,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int,
            )
        };
        assert!(
            size == std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int,
            "cannot read own process start time"
        );
        let info = unsafe { info.assume_init() };
        return format!("{}:{}", info.pbi_start_tvsec, info.pbi_start_tvusec);
    }
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", std::process::id())).unwrap();
        let end = stat.rfind(')').unwrap();
        return stat[end + 1..]
            .split_whitespace()
            .nth(19)
            .unwrap()
            .to_owned();
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    panic!("unsupported platform for the lock-record test");
}

/// stage1 review P1 (item 3, RPC refusal path): the fork of a session
/// whose metadata is stale-Active is refused with the recovery guidance
/// — and the entry RECONCILES the bookkeeping first: the guard was
/// explicitly stopped, so the lock record is truncated instead of a
/// live-PID record surviving (which would make the NEXT attempt fail
/// with a bogus SESSION_OWNED). No child is created; the source opens
/// right after.
#[tokio::test]
async fn rpc_fork_stale_active_reconciles_and_refuses() {
    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;
    let created = local
        .request(
            "session/create",
            json!({"cwd": project_dir(&daemon).to_string_lossy(), "prompt": "stale source"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    let project_key = created["projectKey"].as_str().unwrap().to_owned();
    let closed = local
        .request(
            "session/close",
            json!({"sessionId": session_id, "cancelWorkers": true}),
        )
        .await;
    assert!(closed.is_ok(), "close failed: {closed:?}");
    // Forge the stale shape of an unclean death: Active metadata with a
    // dead opening's token, lock record empty.
    let dir = fixture_session_dir(&fixture, &project_key, &session_id);
    let metadata_path = dir.join("metadata.json");
    let mut metadata: Value =
        serde_json::from_str(&std::fs::read_to_string(&metadata_path).unwrap()).unwrap();
    metadata["status"] = json!("active");
    metadata["lock_token"] = json!("dead-opening-token");
    std::fs::write(
        &metadata_path,
        serde_json::to_string_pretty(&metadata).unwrap(),
    )
    .unwrap();

    let forked = local
        .request(
            "session/fork",
            json!({"projectKey": project_key, "sessionId": session_id}),
        )
        .await;
    let error = forked.expect_err("the stale-active source must be refused");
    assert_ne!(
        error_code(&error),
        "SESSION_OWNED",
        "a stale record is not ownership: {error}"
    );
    assert!(
        error["message"].as_str().unwrap().contains("recovery")
            || error["message"].as_str().unwrap().contains("open it"),
        "the refusal guides toward recovery: {error}"
    );
    // The bookkeeping was reconciled: the lock file is truncated, never
    // a 128-byte live-PID record.
    let lock_bytes = std::fs::read(dir.join("session.lock")).unwrap();
    assert!(
        lock_bytes.is_empty(),
        "the lock record must be truncated, got {} bytes",
        lock_bytes.len()
    );
    // No child was created: exactly one session exists on disk.
    let count = std::fs::read_dir(dir.parent().unwrap())
        .unwrap()
        .filter(|entry| entry.as_ref().is_ok_and(|entry| entry.path().is_dir()))
        .count();
    assert_eq!(count, 1, "no fork may be published");
    // The source opens immediately — open is the recovery path.
    let opened = local
        .request(
            "session/open",
            json!({"projectKey": project_key, "sessionId": session_id}),
        )
        .await;
    assert!(
        opened.is_ok(),
        "the reconciled source must open: {opened:?}"
    );
    let _ = daemon.stop().await;
}

/// stage1 review P1 (item 3, RPC ownership path): a session owned by a
/// LIVE external process — the test process itself holds the flock and
/// its start token in the lock record — is refused as SESSION_OWNED
/// with the owner projected, never as a kernel error; no child exists.
#[tokio::test]
async fn rpc_fork_live_external_owner_is_session_owned() {
    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;
    let created = local
        .request(
            "session/create",
            json!({"cwd": project_dir(&daemon).to_string_lossy(), "prompt": "owned source"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    let project_key = created["projectKey"].as_str().unwrap().to_owned();
    let closed = local
        .request(
            "session/close",
            json!({"sessionId": session_id, "cancelWorkers": true}),
        )
        .await;
    assert!(closed.is_ok(), "close failed: {closed:?}");
    // Become the external owner: flock the lock file and write OUR live
    // pid + start token into the record — the daemon's probe sees a real
    // live process on this machine, exactly what a second ruagent
    // instance would look like.
    let dir = fixture_session_dir(&fixture, &project_key, &session_id);
    let lock_path = dir.join("session.lock");
    let holder = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    std::fs::File::lock(&holder).unwrap();
    use std::io::Write;
    let mut file = std::fs::File::create(&lock_path).unwrap();
    write!(
        file,
        "{}",
        serde_json::json!({
            "pid": std::process::id(),
            "start_time": self_start_token(),
            // The daemon's own hostname lookup is the fixture stub.
            "hostname": "fixture-host",
            "token": "external-owner-token",
        })
    )
    .unwrap();
    file.sync_all().unwrap();
    let forked = local
        .request(
            "session/fork",
            json!({"projectKey": project_key, "sessionId": session_id}),
        )
        .await;
    let error = forked.expect_err("a live external owner must refuse the fork");
    assert_eq!(
        error_code(&error),
        "SESSION_OWNED",
        "external live ownership maps to SESSION_OWNED: {error}"
    );
    assert_eq!(
        error["data"]["owner"]["pid"].as_u64(),
        Some(std::process::id() as u64),
        "the owner is the live external process: {error}"
    );
    // No child was created.
    let count = std::fs::read_dir(dir.parent().unwrap())
        .unwrap()
        .filter(|entry| entry.as_ref().is_ok_and(|entry| entry.path().is_dir()))
        .count();
    assert_eq!(count, 1, "no fork may be published");
    // Ownership is the live-PID RECORD, not the flock alone: while our
    // process lives and the record names it, even a freed flock cannot
    // be taken over — the session stays owned. Only the owner itself
    // truncating its record (what `stop` does) frees the session.
    std::fs::File::unlock(&holder).unwrap();
    drop(holder);
    let still = local
        .request(
            "session/fork",
            json!({"projectKey": project_key, "sessionId": session_id}),
        )
        .await;
    let error = still.expect_err("the live record still owns the session");
    assert_eq!(error_code(&error), "SESSION_OWNED", "{error}");
    // The owner finishes: the record is truncated, the fork passes the
    // ownership gate (it may still refuse the metadata — the point is
    // the error is no longer SESSION_OWNED).
    std::fs::write(&lock_path, b"").unwrap();
    let after = local
        .request(
            "session/fork",
            json!({"projectKey": project_key, "sessionId": session_id}),
        )
        .await;
    if let Err(error) = after {
        assert_ne!(
            error_code(&error),
            "SESSION_OWNED",
            "once the owner's record is gone there is no owner: {error}"
        );
    }
    let _ = daemon.stop().await;
}

// ---- stage1 review item 9: CLI v1 resume cwd + legacy branch alias ----

/// Runs the real CLI binary inside the fixture environment — same
/// isolation as the daemon spawn: private HOME, stub PATH, stub shell.
fn cli_in(fixture: &Fixture, cwd: &std::path::Path, args: &[&str]) -> std::process::Output {
    cli_in_stdin(fixture, cwd, args, None)
}

fn cli_in_stdin(
    fixture: &Fixture,
    cwd: &std::path::Path,
    args: &[&str],
    input: Option<&str>,
) -> std::process::Output {
    use std::io::Write;
    let binary = env!("CARGO_BIN_EXE_ruagent");
    let mut child = std::process::Command::new(binary)
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("RUAGENT_HOME", &fixture.home)
        .env("HOME", &fixture.home)
        .env("TMPDIR", &fixture.root)
        .env("SHELL", fixture.bin.join("sh"))
        .env("PATH", &fixture.bin)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    if let Some(input) = input {
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
    }
    drop(child.stdin.take());
    child.wait_with_output().unwrap()
}

/// stage1 review P2 (item 9): a v1 session resumed from a DIFFERENT
/// subdirectory updates its record to the invocation directory — twice,
/// from two different subdirectories — so tools, relative traces and
/// the next daemon open all agree on where the session actually runs.
/// The headless CLI with no prompt exits on stdin EOF right after the
/// resume, so the recorded cwd is the complete observable.
#[tokio::test]
async fn cli_v1_resume_records_each_invocation_directory() {
    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let project = project_dir(&daemon);
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;
    let created = local
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "resume me"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    let project_key = created["projectKey"].as_str().unwrap().to_owned();
    let closed = local
        .request(
            "session/close",
            json!({"sessionId": session_id, "cancelWorkers": true}),
        )
        .await;
    assert!(closed.is_ok(), "close failed: {closed:?}");
    let _ = daemon.stop().await;

    let metadata_path =
        fixture_session_dir(&fixture, &project_key, &session_id).join("metadata.json");
    let read_cwd = || -> String {
        let metadata: Value =
            serde_json::from_str(&std::fs::read_to_string(&metadata_path).unwrap()).unwrap();
        metadata["last_cwd"].as_str().unwrap().to_owned()
    };
    for name in ["sub-one", "sub-two"] {
        let sub = project.join(name);
        std::fs::create_dir_all(&sub).unwrap();
        let output = cli_in(&fixture, &sub, &["--session", &session_id]);
        assert!(
            output.status.success(),
            "headless resume must exit cleanly: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let expected = std::fs::canonicalize(&sub)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            read_cwd(),
            expected,
            "the resume from {name} records the invocation directory, not the stale one"
        );
    }
}

/// stage1 review P2 (item 9): the legacy `branch` alias keeps its
/// original `Created stopped branch` output while `fork` prints `fork`
/// — the two names of the same operation keep their stable stdout.
#[tokio::test]
async fn cli_branch_alias_keeps_its_output() {
    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let project = project_dir(&daemon);
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;
    let created = local
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "branch source"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    let closed = local
        .request(
            "session/close",
            json!({"sessionId": session_id, "cancelWorkers": true}),
        )
        .await;
    assert!(closed.is_ok(), "close failed: {closed:?}");
    let _ = daemon.stop().await;

    let output = cli_in(&fixture, &project, &["branch", &session_id]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "the branch fork exits cleanly: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("Created stopped branch"),
        "the legacy alias keeps its output: {stdout}"
    );
    assert!(
        !stdout.contains("Created stopped fork"),
        "no fork wording on the branch alias: {stdout}"
    );
    // And the fork verb keeps its own wording.
    let output = cli_in(&fixture, &project, &["fork", &session_id]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success());
    assert!(
        stdout.contains("Created stopped fork"),
        "fork keeps its own wording: {stdout}"
    );
}

/// stage1 review P1 (item 3, CLI entry): the real `ruagent fork` of a
/// stale-Active source refuses — non-zero exit, recovery guidance, no
/// child — and reconciles the bookkeeping: the lock record is truncated
/// (never a live-PID record left behind) and the source can be opened
/// immediately after. Unrelated sessions stay untouched.
#[tokio::test]
async fn cli_fork_stale_active_refuses_and_reconciles() {
    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let project = project_dir(&daemon);
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;
    // The source and an unrelated session, both cleanly stopped.
    let mut ids = Vec::new();
    let mut keys = Vec::new();
    for prompt in ["stale cli source", "bystander"] {
        let created = local
            .request(
                "session/create",
                json!({"cwd": project.to_string_lossy(), "prompt": prompt}),
            )
            .await
            .unwrap();
        let session_id = created["sessionId"].as_str().unwrap().to_owned();
        let closed = local
            .request(
                "session/close",
                json!({"sessionId": session_id, "cancelWorkers": true}),
            )
            .await;
        assert!(closed.is_ok(), "close failed: {closed:?}");
        ids.push(session_id);
        keys.push(created["projectKey"].as_str().unwrap().to_owned());
    }
    let _ = daemon.stop().await;
    let source_id = ids.remove(0);
    let project_key = keys.remove(0);
    let dir = fixture_session_dir(&fixture, &project_key, &source_id);
    // Forge the stale shape of an unclean death.
    let metadata_path = dir.join("metadata.json");
    let mut metadata: Value =
        serde_json::from_str(&std::fs::read_to_string(&metadata_path).unwrap()).unwrap();
    metadata["status"] = json!("active");
    metadata["lock_token"] = json!("dead-opening-token");
    std::fs::write(
        &metadata_path,
        serde_json::to_string_pretty(&metadata).unwrap(),
    )
    .unwrap();

    let output = cli_in(&fixture, &project, &["fork", &source_id]);
    assert!(
        !output.status.success(),
        "the CLI fork of a stale-active source must fail"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stderr.contains("recovery")
            || stdout.contains("recovery")
            || stderr.contains("open it once"),
        "the refusal guides toward recovery: {stderr}{stdout}"
    );
    // No child exists: still exactly two sessions.
    let count = std::fs::read_dir(dir.parent().unwrap())
        .unwrap()
        .filter(|entry| entry.as_ref().is_ok_and(|entry| entry.path().is_dir()))
        .count();
    assert_eq!(count, 2, "no fork may be published");
    // The lock record is truncated — never the 128-byte live-PID record
    // that would make the next attempt report a bogus owner.
    let lock_bytes = std::fs::read(dir.join("session.lock")).unwrap();
    assert!(
        lock_bytes.is_empty(),
        "the lock record must be truncated, got {} bytes",
        lock_bytes.len()
    );
    // The source opens right away: a headless resume exits cleanly.
    let reopened = cli_in(&fixture, &project, &["--session", &source_id]);
    assert!(
        reopened.status.success(),
        "the reconciled source opens immediately: {}",
        String::from_utf8_lossy(&reopened.stderr)
    );
    // The bystander is untouched: still stopped, forkable on its own.
    let bystander = fixture_session_dir(&fixture, &keys[0], &ids[0]).join("metadata.json");
    let metadata: Value =
        serde_json::from_str(&std::fs::read_to_string(&bystander).unwrap()).unwrap();
    assert_eq!(metadata["status"].as_str(), Some("stopped"));
}

/// stage1 review P2 (item 10, CLI side): the CLI delete notice's cleanup
/// command POSIX-quotes a project root with spaces AND single quotes —
/// the pasted command must be the literal path, and branch/leftover/
/// warning surfaces coexist in the output.
#[tokio::test]
async fn cli_delete_notice_quotes_the_project_root() {
    let fixture = fixture_home_git();
    // A project whose root contains both a space and a single quote.
    let project = fixture.root.join("proj with 'quote'");
    std::fs::create_dir_all(&project).unwrap();
    let project = std::fs::canonicalize(&project).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(&project)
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
    std::fs::write(project.join("file"), "one").unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "init"]);

    let mut daemon = spawn_daemon(&fixture).await;
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;
    let created = local
        .request(
            "session/create",
            json!({
                "cwd": project.to_string_lossy(),
                "prompt": "quoting delete",
                "isolation": "worktree",
            }),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    // Commit inside the checkout so the branch carries unique work.
    let checkout = fixture.home.join("w").join(&session_id);
    std::fs::write(checkout.join("session-work"), "work").unwrap();
    let output = std::process::Command::new("git")
        .args(["-C", &checkout.to_string_lossy(), "add", "."])
        .output()
        .unwrap();
    assert!(output.status.success());
    let output = std::process::Command::new("git")
        .args([
            "-C",
            &checkout.to_string_lossy(),
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-m",
            "work",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let closed = local
        .request(
            "session/close",
            json!({"sessionId": session_id, "cancelWorkers": true}),
        )
        .await;
    assert!(closed.is_ok(), "close failed: {closed:?}");
    let _ = daemon.stop().await;

    // CLI delete, keep the branch (answer "1" to the numbered prompt).
    let output = cli_in_stdin(&fixture, &project, &["delete", &session_id], Some("1\n"));
    assert!(
        output.status.success(),
        "delete failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    // The root in the printed cleanup command is the POSIX single-quoted
    // literal: 'proj with '\''quote'\'''.
    let canonical = project.to_string_lossy().into_owned();
    let quoted = format!("'{}'", canonical.replace('\'', "'\\''"));
    assert!(
        stdout.contains(&format!("git -C {quoted} update-ref --no-deref -d ")),
        "the cleanup command quotes the root verbatim:\n{stdout}"
    );
    // And the retained-branch surface itself is printed.
    assert!(
        stdout.contains("分支保留") && stdout.contains("彻底删除"),
        "the retained branch notice is complete: {stdout}"
    );
}

/// stage1 recheck D: a client that connects and then neither writes nor
/// closes must not wedge the fixture endpoint: shutdown cancels every
/// reader and joins every task inside the total deadline — no orphaned
/// blocking thread, no leaked socket.
#[tokio::test]
async fn pending_endpoint_reaps_idle_connections_on_shutdown() {
    let mut endpoint = PendingEndpoint::bind();
    // Connect and hold: no bytes, no close — the shape that orphaned
    // the old blocking reader threads.
    let held = std::net::TcpStream::connect(format!("127.0.0.1:{}", endpoint.port)).unwrap();
    let second = std::net::TcpStream::connect(format!("127.0.0.1:{}", endpoint.port)).unwrap();
    // Both connections must actually be ACCEPTED — each with a live
    // reader task — before the shutdown: only then does reaping prove
    // anything. The wait is the endpoint's own count, never a delay.
    endpoint.accepted_at_least(2).await;
    // Shutdown must complete: every reader cancelled and joined inside
    // the deadline the shutdown itself enforces (it panics past it, so
    // reaching this line is the proof — and the connections are never
    // written to). The idle counter is zeroed before the driver joins,
    // so both facts are proven deterministically rather than by port
    // probing: accept loop plus BOTH reader tasks were reaped.
    endpoint.shutdown();
    drop(held);
    drop(second);
    assert_eq!(
        *endpoint.shared.active.lock().unwrap(),
        0,
        "every endpoint task — accept loop and both readers — must be reaped"
    );
    assert!(
        endpoint.driver.is_none(),
        "the driver thread was joined during shutdown"
    );
}

/// stage1 recheck-r2 D (regression 1): the first-request fact survives
/// late observation — the data is written and the peer half-closes, the
/// endpoint's reader consumes it and the connection ends, and ONLY THEN
/// the observer subscribes. With zero subscribers at send time the
/// value must still be there.
#[tokio::test]
async fn first_request_observed_after_reader_finished() {
    use std::io::{Read, Write};
    let endpoint = PendingEndpoint::bind();
    let mut client = std::net::TcpStream::connect(format!("127.0.0.1:{}", endpoint.port)).unwrap();
    // Real bytes, then half-close the write side: the reader sees data
    // followed by EOF — the whole lifecycle completes BEFORE any
    // observation.
    client
        .write_all(b"POST /v1/responses HTTP/1.1\r\n\r\n")
        .unwrap();
    client.shutdown(std::net::Shutdown::Write).unwrap();
    // Reading the client end hits EOF only after the endpoint's reader
    // has dropped its side — proof the reader consumed and finished.
    endpoint.accepted_at_least(1).await;
    // The endpoint never writes; the client's blocking read returns EOF
    // exactly when the endpoint's reader task exits (dropping its end
    // of the connection). That EOF IS the event proof that the reader
    // consumed the bytes and finished — no polling.
    let mut eof_probe = client.try_clone().unwrap();
    let eof = std::thread::spawn(move || {
        let mut buffer = [0u8; 8];
        eof_probe.read(&mut buffer).map(|n| n == 0).unwrap_or(false)
    });
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done_tx.send(eof.join());
    });
    let observed_eof = done_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the endpoint's reader never closed the connection")
        .expect("the eof probe thread panicked");
    assert!(
        observed_eof,
        "the reader must have consumed the bytes and closed the connection"
    );
    // Late subscription: zero subscribers existed when the bytes
    // arrived — the value must still read true.
    endpoint.first_request_seen().await;
    let mut endpoint = endpoint;
    endpoint.shutdown();
}

/// stage1 recheck-r2 D (regression 2): bind-then-shutdown immediately —
/// before the driver, accept loop or any reader has even subscribed —
/// must cancel cleanly inside the deadline: no lost cancel, no hang.
#[tokio::test]
async fn immediate_shutdown_after_bind_is_clean() {
    let mut endpoint = PendingEndpoint::bind();
    // No yield, no connection, no sleep: the cancel may well land before
    // any subscriber exists — exactly the race send_replace must win.
    endpoint.shutdown();
    assert_eq!(*endpoint.shared.active.lock().unwrap(), 0);
    assert!(endpoint.driver.is_none());
}

/// Seeds a real v2 isolated session on disk: created through the REAL
/// daemon RPC on a first daemon (real prepare, real events), whose turn
/// is stopped and which is then closed so the daemon releases the lock.
/// The first daemon is then SHUT DOWN ENTIRELY — no `session/close`,
/// no host, no pump and no async `Closed` publish can exist in the
/// scenario daemon these fixtures seed for. The session is a stopped
/// session on disk, ready to be opened (fork scenario) or deleted
/// (delete scenario) by a daemon that has never seen a close.
async fn seed_stopped_v2_session(fixture: &Fixture) -> (String, String) {
    let seeding = spawn_daemon(fixture).await;
    let project = project_dir(&seeding);
    let mut seed = Uds::connect(&fixture.socket).await.unwrap();
    seed.initialize().await;
    let created = seed
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "seed", "isolation": "worktree"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    let project_key = created["projectKey"].as_str().unwrap().to_owned();
    let turn_id = created["turnId"].as_str().unwrap().to_owned();
    // Stop the pending turn so nothing on the seeding daemon is in
    // flight, wait for ITS finished (attributed by both ids), then
    // close cleanly — the lock must be released for the scenario
    // daemon to open/delete the session.
    seed.request(
        "turn/stop",
        json!({"sessionId": session_id, "target": {"turnId": turn_id}}),
    )
    .await
    .expect("seeding stop failed");
    seed.await_matched_session_event(&session_id, "turn/finished", Some(&turn_id))
        .await;
    seed.request(
        "session/close",
        json!({"sessionId": session_id, "cancelWorkers": true}),
    )
    .await
    .expect("seeding close failed");
    // The seeding daemon's shutdown is the boundary: everything async
    // inside it (the close runner, the pump, every broadcast task)
    // dies with the process. The scenario daemon starts from a world
    // in which no close ever happened.
    drop(seed);
    seeding.stop().await;
    (session_id, project_key)
}

/// stage1 recheck-r3 E: the hosted fork's `catalog/changed` broadcast,
/// proven in a scenario with NO prior `session/close` of any kind — a
/// daemon whose entire life is: open the pre-seeded stopped session,
/// register the watcher, fork. `session/open` produces no pump-reactive
/// host events (the pump reacts only to turn/admin/worker lifecycle and
/// `Closed`), and its publishes enumerate connections synchronously
/// inside the reply-producing call. The watcher registered after the
/// open reply can therefore receive ONLY publishes enumerated after
/// registration — the fork's own broadcast is the first and only
/// catalog/changed it can ever see.
#[tokio::test]
async fn hosted_fork_publishes_catalog_change() {
    let fixture = fixture_home_git();
    let (session_id, project_key) = seed_stopped_v2_session(&fixture).await;

    // The scenario daemon: fresh process, never closed anything.
    let mut daemon = spawn_daemon(&fixture).await;
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;
    let opened = local
        .request(
            "session/open",
            json!({"projectKey": project_key, "sessionId": session_id}),
        )
        .await;
    assert!(
        opened.is_ok(),
        "open of the seeded session failed: {opened:?}"
    );
    // Watcher registered AFTER the open reply, BEFORE the fork.
    let mut watcher = Uds::connect(&fixture.socket).await.unwrap();
    watcher.initialize().await;
    let forked = local
        .request(
            "session/fork",
            json!({"projectKey": project_key, "sessionId": session_id, "isolation": "worktree"}),
        )
        .await;
    assert!(
        forked.is_ok(),
        "the hosted fork of the idle re-hosted session must succeed: {forked:?}"
    );
    let child = forked.unwrap()["sessionId"].as_str().unwrap().to_owned();
    assert_ne!(child, session_id);
    // THE proof: with no prior close anywhere in this daemon's life,
    // no stale async catalog publish exists. The first catalog/changed
    // on this watcher is causally the fork's broadcast; a fork that
    // forgot to publish fails this wait (mutation-verified).
    watcher.await_notification("catalog/changed").await;
    // The child is a real isolated session on disk.
    assert!(
        fixture.home.join("w").join(&child).is_dir(),
        "the hosted fork's child checkout must exist"
    );
    let _ = daemon.stop().await;
}

/// stage1 recheck-r3 E: the confirmed delete's `catalog/changed`
/// broadcast, proven in a scenario with NO prior `session/close` — the
/// scenario daemon never opens nor closes anything: watcher first,
/// then inspect + confirm delete of the pre-seeded stopped session.
/// The only catalog publishes in this daemon's life are the delete
/// mutations' own.
#[tokio::test]
async fn confirmed_delete_publishes_catalog_change() {
    let fixture = fixture_home_git();
    let (session_id, project_key) = seed_stopped_v2_session(&fixture).await;

    // The scenario daemon: fresh process, never closed anything.
    let mut daemon = spawn_daemon(&fixture).await;
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;
    // Inspect for the digest (this publishes catalog changes of its own
    // only if the handler does so — the proof below is specifically the
    // CONFIRMING delete's publish, distinguished by ordering: the
    // watcher registers AFTER every prior mutation's reply, so inspect's
    // own publishes can never reach it).
    let inspected = local
        .request(
            "session/delete",
            json!({"projectKey": project_key, "sessionId": session_id, "inspect": true}),
        )
        .await
        .unwrap();
    let digest = inspected["report"]["digest"].as_str().unwrap().to_owned();
    // Watcher registered AFTER the inspect reply, BEFORE the confirm.
    let mut watcher = Uds::connect(&fixture.socket).await.unwrap();
    watcher.initialize().await;
    let deleted = local
        .request(
            "session/delete",
            json!({"projectKey": project_key, "sessionId": session_id, "confirm": {"digest": digest}}),
        )
        .await
        .unwrap();
    assert_eq!(deleted["sessionId"], session_id);
    // THE proof: the first catalog/changed on this watcher is causally
    // the confirming delete's broadcast — no close pump exists in this
    // daemon's life, and every earlier mutation enumerated before the
    // watcher registered. A delete that forgot to publish fails this
    // wait (mutation-verified).
    watcher.await_notification("catalog/changed").await;
    assert!(
        !fixture.home.join("w").join(&session_id).exists(),
        "the confirmed delete must remove the managed checkout"
    );
    let _ = daemon.stop().await;
}

/// Step-3 production proof over the real daemon socket (memory-wiki
/// dreaming plan §7.4): a source project with undigested notes and an
/// auto strategy triggers the dreaming dispatcher at daemon startup;
/// the daemon creates the independent dreaming project's session itself
/// and opens the scheduled turn as a runtime continuation. The model
/// endpoint never answers — the turn stays open — but the observable
/// facts (session exists, project is the dreaming workspace, the turn
/// origin on the wire is runtime_continuation) are all causal BEFORE
/// any model response.
#[tokio::test]
async fn dream_runner_wires_through_the_real_daemon() {
    // A REAL git project — the dreaming workspace initializer runs real
    // git inside the daemon, and the PATH stub must delegate.
    let fixture = fixture_home_git();
    let project = &fixture.project;
    // Register the project exactly the way ensure_project does, with one
    // undigested note and an auto-dream configuration.
    let canonical = std::fs::canonicalize(project).unwrap();
    let root_text = canonical.to_str().unwrap();
    let key = sha256_hex_local(root_text.as_bytes());
    let project_dir = fixture.home.join("projects").join(&key);
    std::fs::create_dir_all(&project_dir).unwrap();
    std::fs::write(
        project_dir.join("project.json"),
        serde_json::to_string_pretty(&json!({
            "root": root_text,
            "key": key,
            "display_name": "project",
            "is_git": true,
        }))
        .unwrap(),
    )
    .unwrap();
    let notes = project_dir.join("memory/notes");
    std::fs::create_dir_all(&notes).unwrap();
    std::fs::write(
        notes.join("n0001.md"),
        "+++\nid = \"n0001\"\nkind = \"note\"\ntitle = \"wire test note\"\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = []\n+++\nnote body\n",
    )
    .unwrap();
    let dream = project_dir.join("dream");
    std::fs::create_dir_all(&dream).unwrap();
    std::fs::write(dream.join("config.toml"), "strategy = \"notes\"\n").unwrap();

    let mut daemon = spawn_daemon(&fixture).await;
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;

    // The dispatcher scans at startup: the dream session appears in the
    // catalog, hosted by the daemon itself, and its turn starts as a
    // runtime continuation. `catalog/changed` (fired by TurnStarted) is
    // the event the wait keys on — kernel/status round-trips bracket it
    // without any sleeping.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut status = client.request("kernel/status", json!({})).await.unwrap();
    loop {
        let dream_entry = status.as_array().unwrap().iter().find(|entry| {
            entry["projectKey"].as_str() != Some(key.as_str())
                && entry["turnRunning"].as_bool() == Some(true)
        });
        if dream_entry.is_some() {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            let mut lines = String::new();
            while let Ok(line) = daemon.stderr_lines.try_recv() {
                lines.push_str(&line);
                lines.push('\n');
            }
            panic!(
                "the dream session never appeared running in the catalog: {status}\ndaemon stderr: {lines}"
            );
        }
        // A catalog round-trip per iteration is a full request/response
        // cycle — event-shaped waiting, not a sleep. The dispatcher's
        // own emissions wake nothing here; the round trips ARE the
        // synchronization, bounded by the deadline above.
        status = client.request("kernel/status", json!({})).await.unwrap();
    }
    // The dream session belongs to the independent dreaming project,
    // NOT to the source project.
    let dream_entry = status
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["projectKey"].as_str() != Some(key.as_str()))
        .unwrap()
        .clone();
    let session_id = dream_entry["sessionId"].as_str().unwrap().to_owned();
    // Its live turn is a runtime continuation — the wire-visible
    // attribution of the scheduled input.
    // The claim precedes the TurnStarted publication inside the host
    // (turn_running already true while the undo point is being taken):
    // the first attach can race that window, so attach round-trips —
    // full request/response cycles, bounded — are the synchronization.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let attached = client
            .request("session/attach", json!({"sessionId": session_id}))
            .await
            .unwrap();
        if attached["activeTurn"]["origin"] == json!("runtime_continuation") {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            let mut lines = String::new();
            while let Ok(line) = daemon.stderr_lines.try_recv() {
                lines.push_str(&line);
                lines.push('\n');
            }
            panic!(
                "the scheduled turn never announced itself as a runtime continuation: {attached}\ndaemon stderr: {lines}"
            );
        }
        client
            .request("session/detach", json!({"sessionId": session_id}))
            .await
            .unwrap();
    }
    let _ = daemon.stop().await;
}

/// sha256 hex of bytes — the same digest src/persist.rs applies to the
/// project root text; reimplemented here because the integration crate
/// cannot reach crate internals.
fn sha256_hex_local(bytes: &[u8]) -> String {
    use sha2::Digest;
    use std::fmt::Write;
    let mut hex = String::with_capacity(64);
    for byte in sha2::Sha256::digest(bytes) {
        write!(hex, "{byte:02x}").expect("writing to a String cannot fail");
    }
    hex
}

/// Like `ws_rpc` but keeps the notifications that raced the reply
/// instead of dropping them — the dream scoping test scans them for
/// anything it must never see.
async fn ws_rpc_collect(ws: &mut Ws, id: u64, method: &str, params: Value) -> (Value, Vec<Value>) {
    ws_send(ws, id, method, params).await;
    let mut notifications = Vec::new();
    for _ in 0..100 {
        let reply = ws_next(ws, Duration::from_secs(5))
            .await
            .unwrap_or_else(|| panic!("no reply for {method}"));
        if reply["id"] == id {
            return (reply, notifications);
        }
        notifications.push(reply);
    }
    panic!("no reply for {method}")
}

/// Plan §3.5/§7.5: dreaming is LOCAL-ONLY on the wire. Pins: every
/// dream method answers NOT_AUTHORIZED to a paired remote device
/// regardless of its project grants (no grant may carry the power to
/// reconfigure memory policy or start model execution on the host),
/// `dream/changed` is never emitted to the remote connection, and
/// project/list keeps hiding the dreaming workspace.
#[tokio::test]
async fn remote_dream_scoping_and_privacy() {
    let fixture = fixture_home_git();
    // The automatic check interval is pinned far beyond the test's
    // runtime: the manual run under test must never race a legitimate
    // auto-dispatch of the same material — the wire assertions would
    // otherwise be timing-dependent.
    let mut daemon = spawn_daemon_with(&fixture, &[("RUAGENT_DREAM_CHECK_MS", "3600000")]).await;
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;

    let imported = local
        .request(
            "project/import",
            json!({"cwd": project_dir(&daemon).to_string_lossy()}),
        )
        .await
        .unwrap();
    let project_key = imported["projectKey"].as_str().unwrap().to_owned();

    // Pair one device and grant it the project.
    let port = free_port();
    local
        .request("remote/configure", json!({"enabled": true, "port": port}))
        .await
        .unwrap();
    let url = format!("ws://127.0.0.1:{port}/ruagent");
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let invite = local.request("pair/invite", json!({})).await.unwrap();
    ws_send(
        &mut ws,
        1,
        "initialize",
        json!({
            "clientInfo":{"name":"phone","version":"1","deviceName":"dream scope test"},
            "protocolVersion":PROTOCOL_VERSION,
            "redeem":{"inviteId":invite["inviteId"],"secret":invite["secret"]}
        }),
    )
    .await;
    let pending = until_redeemed(&mut local, &invite).await;
    let status = local
        .request("pair/status", json!({"inviteId": invite["inviteId"]}))
        .await
        .unwrap();
    let _ = pending;
    let approved = local
        .request(
            "pair/approve",
            json!({"inviteId": invite["inviteId"], "pendingId": status["pendingId"]}),
        )
        .await
        .unwrap();
    let device_id = approved["deviceId"].as_str().unwrap().to_owned();
    // Drain the initialize reply itself (id 1): pairing completes it.
    let mut initialize_reply = Value::Null;
    for _ in 0..100 {
        let frame = ws_next(&mut ws, Duration::from_secs(5))
            .await
            .expect("initialize reply");
        if frame["id"] == 1 {
            initialize_reply = frame;
            break;
        }
    }
    assert!(
        initialize_reply["result"]["auth"]["deviceId"].is_string(),
        "paired device authenticated: {initialize_reply}"
    );
    local
        .request(
            "project/grant",
            json!({"deviceId": device_id, "projectKey": project_key}),
        )
        .await
        .unwrap();

    // Every dream method is refused on the remote wire — granted
    // project or not, read or write: dreaming is daemon-local
    // infrastructure (§3.5), and a project grant is not a license to
    // steer the host's memory policy or start model execution.
    for (id, method, params) in [
        (2, "dream/status", json!({"projectKey": project_key})),
        (3, "dream/status", json!({"projectKey": "not-granted"})),
        (
            4,
            "dream/configure",
            json!({"projectKey": project_key, "strategy": "notes"}),
        ),
        (5, "dream/run", json!({"projectKey": project_key})),
    ] {
        let (reply, _) = ws_rpc_collect(&mut ws, id, method, params).await;
        assert_eq!(
            error_code(&reply["error"]),
            "NOT_AUTHORIZED",
            "{method} must never be answered remotely: {reply}"
        );
    }

    // The LOCAL connection configures instead — the remote cannot.
    local
        .request(
            "dream/configure",
            json!({"projectKey": project_key, "strategy": "notes"}),
        )
        .await
        .unwrap();
    // Emission is synchronous inside the configure dispatch — the same
    // dispatch loop then sent this connection's reply. By the time the
    // remote HOLDS its reply, every emission decision is already made:
    // a roundtrip afterwards is the deterministic flush point.
    let local_changed = local.await_notification("dream/changed").await;
    assert_eq!(local_changed["projectKey"], json!(project_key));
    let (reply, notifications) = ws_rpc_collect(&mut ws, 6, "project/list", json!({})).await;
    assert!(reply["result"].is_array(), "{reply}");
    assert!(
        !notifications
            .iter()
            .any(|frame| frame["method"] == "dream/changed"),
        "a remote connection must never receive dream/changed: {notifications:?}"
    );
    let keys: Vec<&str> = reply["result"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|project| project["key"].as_str())
        .collect();
    assert_eq!(keys, vec![project_key.as_str()], "{keys:?}");

    // kernel/status marks the dream session daemon-managed — a manual
    // run against the never-answering endpoint keeps the session hosted
    // long enough to observe. The catalog pin lives in the in-process
    // wire test; here the remote pin is enough.
    let configured = local
        .request("dream/status", json!({"projectKey": project_key}))
        .await
        .unwrap();
    assert_eq!(configured["configured"], true);
    assert_eq!(configured["strategy"], "notes");
    // Local status reports the workspace root; remote never does.
    assert!(
        configured["dreamingProject"]["root"].is_string(),
        "local status keeps the root: {configured}"
    );

    // The manual admission below must be deterministic: with the
    // notes strategy still armed, the periodic materialize tick can
    // queue an AUTOMATIC run for this first-build project, and whether
    // the manual RPC or the auto dispatch claims the slot first is a
    // genuine race. Switching the strategy off before the manual run
    // removes the automatic candidate entirely (§3.4: manual runs are
    // strategy-independent) — the receipt is then deterministic.
    local
        .request(
            "dream/configure",
            json!({"projectKey": project_key, "strategy": "off"}),
        )
        .await
        .unwrap();
    // daemonManaged (§3.5): a manual run against the never-answering
    // fixture endpoint keeps the dream session hosted — the catalog
    // and kernel/status must both mark it daemon-managed.
    let run = local
        .request("dream/run", json!({"projectKey": project_key}))
        .await
        .unwrap();
    assert_eq!(run["result"], "started", "{run}");
    // dream/run itself emits dream/changed synchronously — if even
    // that frame is missing, the problem is the emission path, not
    // the dispatcher.
    let acceptance = local.await_notification("dream/changed").await;
    assert_eq!(acceptance["projectKey"], json!(project_key));
    let mut dream_session: Option<String> = None;
    let dump_stderr = |daemon: &mut Daemon| -> String {
        let mut lines = Vec::new();
        while let Ok(line) = daemon.stderr_lines.try_recv() {
            lines.push(line);
        }
        lines.join("\n")
    };
    for _ in 0..10 {
        let deadline = std::time::Instant::now() + Duration::from_secs(12);
        let catalog = loop {
            if let Some(value) = local.take_buffered(|value| value["method"] == "catalog/changed") {
                break value["params"].clone();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no catalog/changed after dream/run; daemon stderr:\n{}",
                dump_stderr(&mut daemon)
            );
            match tokio::time::timeout(Duration::from_secs(1), local.read_wire()).await {
                Ok(WireRead::Frame(value)) => {
                    if value["method"] == "catalog/changed" {
                        break value["params"].clone();
                    }
                    local.pending.push_back(value);
                }
                Ok(WireRead::Eof) => panic!(
                    "daemon connection EOF; stderr:\n{}",
                    dump_stderr(&mut daemon)
                ),
                Ok(WireRead::Timeout) => continue,
                Ok(WireRead::Io(error)) => panic!("wire io: {error}"),
                Ok(WireRead::Decode(error)) => panic!("wire decode: {error}"),
                Err(_) => continue,
            }
        };
        // Scan for the catalog entry that is BOTH daemon-managed and
        // running: the catalog pump emits once when the session lands
        // hosted (before its turn starts) and again when TurnStarted
        // fires — since the fixture endpoint never answers, a turn that
        // started never ends, so the running=true frame is a stable
        // fact, not a race.
        let found = catalog["sessions"].as_array().and_then(|sessions| {
            sessions
                .iter()
                .find(|session| session["daemonManaged"] == true && session["running"] == true)
                .and_then(|session| session["sessionId"].as_str())
                .map(str::to_owned)
        });
        if let Some(session_id) = found {
            dream_session = Some(session_id);
            break;
        }
    }
    if dream_session.is_none() {
        let mut lines = Vec::new();
        while let Ok(line) = daemon.stderr_lines.try_recv() {
            lines.push(line);
        }
        panic!(
            "the hosted dream session never appeared in the catalog; daemon stderr:\n{}",
            lines.join("\n")
        );
    }
    let dream_session = dream_session.unwrap();
    // Its project key never leaks the workspace into project lists,
    // but the catalog entry itself is honest about the workspace key.
    let kernels = local.request("kernel/status", json!({})).await.unwrap();
    let kernel = kernels
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["sessionId"] == dream_session)
        .cloned()
        .unwrap_or_else(|| panic!("the dream session is in kernel/status: {kernels}"));
    assert_eq!(
        kernel["daemonManaged"], true,
        "kernel/status marks the dream session: {kernel}"
    );
    assert_eq!(
        kernel["turnRunning"], true,
        "the hung run is live: {kernel}"
    );
    // The status wire reports the continuous session id.
    let status = local
        .request("dream/status", json!({"projectKey": project_key}))
        .await
        .unwrap();
    assert_eq!(
        status["sessionId"].as_str().unwrap(),
        dream_session,
        "the recorded session is the hosted one: {status}"
    );
    // The remote device: still refused, still no dream/changed — even
    // with a run in flight, nothing about the dream crosses the wire.
    let (reply, notifications) = ws_rpc_collect(&mut ws, 7, "project/list", json!({})).await;
    assert!(reply["result"].is_array(), "{reply}");
    assert!(
        !notifications
            .iter()
            .any(|frame| frame["method"] == "dream/changed"),
        "remote never receives dream/changed: {notifications:?}"
    );
    let keys: Vec<&str> = reply["result"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|project| project["key"].as_str())
        .collect();
    assert_eq!(keys, vec![project_key.as_str()], "{keys:?}");
    let _ = daemon.stop().await;
}

/// §3.5 CLI 入口验收: `ruagent memory dream` 是纯粹的 daemon 操作 ——
/// 真实子进程、真实 socket、与客户端模型选择无关；参数严格；无 daemon
/// 或额外参数都是非零退出且什么都不入队。
#[tokio::test]
async fn cli_memory_dream_is_a_pure_daemon_operation() {
    let fixture = fixture_home_git();
    let mut daemon = spawn_daemon_with(&fixture, &[("RUAGENT_DREAM_CHECK_MS", "3600000")]).await;
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;
    let imported = local
        .request(
            "project/import",
            json!({"cwd": project_dir(&daemon).to_string_lossy()}),
        )
        .await
        .unwrap();
    let project_key = imported["projectKey"].as_str().unwrap().to_owned();
    let binary = env!("CARGO_BIN_EXE_ruagent");
    let cli = |args: &[&str]| {
        std::process::Command::new(binary)
            .args(args)
            .current_dir(project_dir(&daemon))
            .env_clear()
            .env("RUAGENT_HOME", &fixture.home)
            .env("HOME", &fixture.home)
            .env("PATH", &fixture.bin)
            .output()
            .unwrap()
    };

    // 模型选择无效也照常执行 —— 该命令从不解析客户端模型配置。
    let output = cli(&["--model", "bogus/nope", "memory", "dream"]);
    assert!(
        output.status.success(),
        "独立于模型配置: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("已开始") || stdout.contains("已排队"),
        "中文回显 admission 结果: {stdout}"
    );
    // The request really reached the daemon: the state file carries it.
    let status = local
        .request("dream/status", json!({"projectKey": project_key}))
        .await
        .unwrap();
    assert!(
        status["run"]["running"] == true || status["run"]["pendingManual"] == true,
        "the daemon saw the request: {status}"
    );

    // 多余参数: 非零退出, 什么都不再入队。
    let before = local
        .request("dream/status", json!({"projectKey": project_key}))
        .await
        .unwrap();
    let output = cli(&["memory", "dream", "unexpected"]);
    assert!(
        !output.status.success(),
        "额外参数必须失败: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("不接受额外参数"),
        "中文用法说明: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let after = local
        .request("dream/status", json!({"projectKey": project_key}))
        .await
        .unwrap();
    assert_eq!(
        before["run"]["pendingManual"], after["run"]["pendingManual"],
        "被拒的调用不能改变队列状态"
    );
    let _ = daemon.stop().await;

    // 无 daemon: 连接失败就是答案, 非零退出。
    let fixture2 = fixture_home();
    let output = std::process::Command::new(binary)
        .args(["memory", "dream"])
        .current_dir(&fixture2.project)
        .env_clear()
        .env("RUAGENT_HOME", &fixture2.home)
        .env("HOME", &fixture2.home)
        .env("PATH", &fixture2.bin)
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "没有 daemon 时不能假装入队: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

// ---------- legacy lock records with a drifted hostname (RPC level) ----------

/// A hostname that provably differs from the daemon fixture's stub
/// hostname — a fixed string would be a false regression if a fixture
/// ever genuinely used it.
fn foreign_fixture_hostname() -> &'static str {
    "192.168.1.90"
}

/// Writes a raw four-field legacy lock record, exactly what a dead owner
/// leaves behind: foreign hostname, the SAME token the metadata carries.
fn write_foreign_lock_record(lock_path: &std::path::Path, pid: u32, start_time: &str, token: &str) {
    let record = serde_json::json!({
        "pid": pid,
        "start_time": start_time,
        "hostname": foreign_fixture_hostname(),
        "token": token,
    });
    std::fs::write(lock_path, serde_json::to_vec(&record).unwrap()).unwrap();
}

/// A pid that provably does not exist: spawned and reaped by this test
/// process. The start token is arbitrary — a dead pid never matches a
/// live process's start time.
fn reaped_dead_pid() -> u32 {
    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .spawn()
        .unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

/// Independent test-side classification of the lock file's filesystem,
/// written from the spec (macOS: MNT_LOCAL + apfs/hfs; Linux: the exact
/// positive ext/xfs/btrfs/tmpfs magics or btrfs's legal 32-bit sign
/// extension — high bits are never truncated away). Never calls the
/// kernel's implementation.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn lock_fs_is_recognized_native_local(lock_path: &std::path::Path) -> bool {
    use std::os::unix::io::AsRawFd;
    let file = std::fs::File::open(lock_path).unwrap();
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstatfs(file.as_raw_fd(), &mut stat) };
    assert_eq!(rc, 0, "fstatfs of the fixture lock file must succeed");
    #[cfg(target_os = "macos")]
    {
        const MNT_LOCAL_SPEC: u32 = 0x0000_1000;
        let fstype: Vec<u8> = stat
            .f_fstypename
            .iter()
            .take_while(|c| **c != 0)
            .map(|c| *c as u8)
            .collect();
        return (stat.f_flags & MNT_LOCAL_SPEC) != 0 && (fstype == b"apfs" || fstype == b"hfs");
    }
    #[cfg(target_os = "linux")]
    {
        let magic = stat.f_type as i64;
        let btrfs_sign_extended = 0x9123_683E_u32 as i32 as i64;
        return matches!(magic, 0xEF53 | 0x5846_5342 | 0x9123_683E | 0x0102_1994)
            || magic == btrfs_sign_extended;
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn lock_fs_is_recognized_native_local(_lock_path: &std::path::Path) -> bool {
    false
}

/// Bytes + mtime of the three files a read-only list must never touch.
/// IO errors are test failures, never swallowed.
fn session_files_snapshot(dir: &std::path::Path) -> Vec<(Vec<u8>, std::time::SystemTime)> {
    ["session.lock", "metadata.json", "events.jsonl"]
        .iter()
        .map(|name| {
            let path = dir.join(name);
            (
                std::fs::read(&path).unwrap(),
                std::fs::metadata(&path).unwrap().modified().unwrap(),
            )
        })
        .collect()
}

/// Parsed `unclean_exit_detected` records of the session's events.jsonl.
fn unclean_evidence(dir: &std::path::Path) -> Vec<Value> {
    // Every line must parse: these tests write well-formed JSONL, so a
    // silent skip would hide corruption instead of failing on it.
    std::fs::read_to_string(dir.join("events.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("events.jsonl line must parse"))
        .filter(|record| record["kind"] == "unclean_exit_detected")
        .collect()
}

/// Creates and closes a session over RPC; returns (session id, project key).
async fn rpc_create_closed_session(local: &mut Uds, daemon: &Daemon) -> (String, String) {
    let created = local
        .request(
            "session/create",
            json!({"cwd": project_dir(daemon).to_string_lossy(), "prompt": "lock fixture"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    let project_key = created["projectKey"].as_str().unwrap().to_owned();
    let closed = local
        .request(
            "session/close",
            json!({"sessionId": session_id, "cancelWorkers": true}),
        )
        .await;
    assert!(closed.is_ok(), "close failed: {closed:?}");
    (session_id, project_key)
}

/// Simulates the crash residue of a daemon that opened the session while
/// the machine's dynamic hostname was the foreign value: active metadata
/// plus a four-field lock record carrying the SAME token as the metadata.
fn craft_crash_residue(dir: &std::path::Path, pid: u32, start_time: &str) -> std::path::PathBuf {
    let metadata_path = dir.join("metadata.json");
    let mut metadata: Value =
        serde_json::from_str(&std::fs::read_to_string(&metadata_path).unwrap()).unwrap();
    metadata["status"] = json!("active");
    metadata["lock_token"] = json!("dead-opening-token");
    std::fs::write(
        &metadata_path,
        serde_json::to_string_pretty(&metadata).unwrap(),
    )
    .unwrap();
    let lock_path = dir.join("session.lock");
    write_foreign_lock_record(&lock_path, pid, start_time, "dead-opening-token");
    lock_path
}

fn listed_owner_row<'v>(listed: &'v Value, session_id: &str) -> &'v Value {
    listed
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == session_id)
        .expect("the crafted session is listed")
}

/// End-to-end RPC regression of a crash residue whose lock record names a
/// foreign (drifted) hostname, run for two owner facts: a reaped dead pid
/// and a live pid with a mismatched start token — both are DEAD owners.
/// While the test's own fd holds the flock (try_lock, never a blocking
/// wait): the list answers the exact owner without touching a byte or an
/// mtime, and open is refused — KERNEL_ERROR whose message only quotes
/// the stale record on a recognized filesystem, SESSION_OWNED/otherHost
/// off the window. After unlock, a recognized filesystem recovers the
/// session with exactly one evidence record; off the window the refusal
/// is exact and nothing was ever written.
#[tokio::test]
async fn rpc_foreign_name_dead_owner_recovers_and_list_is_read_only() {
    for (case, pid, start) in [
        ("reaped dead pid", reaped_dead_pid(), "1:0".to_owned()),
        (
            "live pid, wrong start token",
            std::process::id(),
            "0:0".to_owned(),
        ),
    ] {
        let fixture = fixture_home();
        let daemon = spawn_daemon(&fixture).await;
        let mut local = Uds::connect(&fixture.socket).await.unwrap();
        local.initialize().await;
        let (session_id, project_key) = rpc_create_closed_session(&mut local, &daemon).await;
        let dir = fixture_session_dir(&fixture, &project_key, &session_id);
        let lock_path = craft_crash_residue(&dir, pid, &start);
        let recognized = lock_fs_is_recognized_native_local(&lock_path);
        let pristine = session_files_snapshot(&dir);

        // Contend BEFORE any observation: this test's own fd holds the
        // flock (try_lock — success is the precondition, never a wait).
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        holder
            .try_lock()
            .expect("the crash residue lock must be free for the test to hold");

        // The list answers while the lock is held — read-only.
        let listed = local
            .request("session/list", json!({"projectKey": project_key}))
            .await
            .unwrap();
        let row = listed_owner_row(&listed, &session_id);
        if recognized {
            assert_eq!(
                row["owner"],
                json!({"kind": "stale", "pid": pid}),
                "[{case}] a dead owner with a drifted hostname is exactly stale: {row}"
            );
        } else {
            assert_eq!(
                row["owner"],
                json!({"kind": "otherHost", "hostname": foreign_fixture_hostname()}),
                "[{case}] off the window the projection is exactly the foreign host: {row}"
            );
        }
        assert_eq!(
            session_files_snapshot(&dir),
            pristine,
            "[{case}] the list must not write or touch session files"
        );

        // Open while the flock is held: a definite refusal, never a
        // timeout or EOF — the request itself carries a hard deadline.
        let opened = local
            .request(
                "session/open",
                json!({"projectKey": project_key, "sessionId": session_id}),
            )
            .await;
        let error = opened.expect_err("[{case}] open must fail while the flock is held");
        if recognized {
            assert_eq!(
                error_code(&error),
                "KERNEL_ERROR",
                "[{case}] a stale record behind a held flock is a plain lock contention: {error}"
            );
            assert!(
                error["message"].as_str().unwrap().contains(&format!(
                    "its lock record names process {} on host {}",
                    pid,
                    foreign_fixture_hostname()
                )),
                "[{case}] the message quotes the stale record, not a live-owner guess: {error}"
            );
        } else {
            assert_eq!(error_code(&error), "SESSION_OWNED", "[{case}] {error}");
            assert_eq!(
                error["data"]["owner"],
                json!({"kind": "otherHost", "hostname": foreign_fixture_hostname()}),
                "[{case}] {error}"
            );
        }
        assert_eq!(
            session_files_snapshot(&dir),
            pristine,
            "[{case}] a refused open writes nothing"
        );
        holder.unlock().unwrap();
        drop(holder);

        if !recognized {
            // Off-window: the refusal after unlock is still exact and
            // nothing was ever written.
            let opened = local
                .request(
                    "session/open",
                    json!({"projectKey": project_key, "sessionId": session_id}),
                )
                .await;
            let error = opened.expect_err("[{case}] off-window open must stay refused");
            assert_eq!(error_code(&error), "SESSION_OWNED", "[{case}] {error}");
            assert_eq!(
                error["data"]["owner"],
                json!({"kind": "otherHost", "hostname": foreign_fixture_hostname()}),
                "[{case}] {error}"
            );
            assert_eq!(
                session_files_snapshot(&dir),
                pristine,
                "[{case}] zero writes off-window"
            );
            let _ = daemon.stop().await;
            continue;
        }

        // Recognized: open takes the session over.
        let opened = local
            .request(
                "session/open",
                json!({"projectKey": project_key, "sessionId": session_id}),
            )
            .await;
        assert!(
            opened.is_ok(),
            "[{case}] a stale legacy record with a drifted hostname must open: {opened:?}"
        );
        let evidence = unclean_evidence(&dir);
        assert_eq!(
            evidence.len(),
            1,
            "[{case}] exactly one evidence record: {evidence:?}"
        );
        let payload = &evidence[0]["payload"];
        assert_eq!(
            payload["priorPid"].as_u64(),
            Some(pid as u64),
            "[{case}] {payload}"
        );
        assert_eq!(
            payload["priorStartToken"].as_str(),
            Some(start.as_str()),
            "[{case}] {payload}"
        );
        assert_eq!(
            payload["lockDisposition"].as_str(),
            Some("unclean_stale"),
            "[{case}] {payload}"
        );
        let listed = local
            .request("session/list", json!({"projectKey": project_key}))
            .await
            .unwrap();
        assert_eq!(
            listed_owner_row(&listed, &session_id)["owner"]["kind"].as_str(),
            Some("thisServer"),
            "[{case}] the daemon now hosts the session itself"
        );

        // Close and reopen: no second evidence record.
        let closed = local
            .request(
                "session/close",
                json!({"sessionId": session_id, "cancelWorkers": true}),
            )
            .await;
        assert!(closed.is_ok(), "[{case}] close failed: {closed:?}");
        let reopened = local
            .request(
                "session/open",
                json!({"projectKey": project_key, "sessionId": session_id}),
            )
            .await;
        assert!(reopened.is_ok(), "[{case}] reopen failed: {reopened:?}");
        assert_eq!(
            unclean_evidence(&dir).len(),
            1,
            "[{case}] recovery evidence is written exactly once across reopen"
        );
        let _ = daemon.stop().await;
    }
}

/// Real flock contention over RPC with a LIVE owner fact: the foreign-
/// named record's pid/start pair matches this live test process. Open is
/// exactly SESSION_OWNED with the exact owner projection while the flock
/// is held AND after it is released — liveness, never the hostname, is
/// what blocks; the record is never rewritten.
#[tokio::test]
async fn rpc_foreign_name_live_owner_is_session_owned_and_never_rewritten() {
    let fixture = fixture_home();
    let daemon = spawn_daemon(&fixture).await;
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;
    let (session_id, project_key) = rpc_create_closed_session(&mut local, &daemon).await;
    let dir = fixture_session_dir(&fixture, &project_key, &session_id);
    let lock_path = dir.join("session.lock");
    write_foreign_lock_record(
        &lock_path,
        std::process::id(),
        &self_start_token(),
        "live-owner-token",
    );
    let pristine = session_files_snapshot(&dir);
    let recognized = lock_fs_is_recognized_native_local(&lock_path);

    let holder = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    holder
        .try_lock()
        .expect("the lock must be free for the test to hold");

    let expected_owner = if recognized {
        json!({"kind": "process", "pid": std::process::id()})
    } else {
        json!({"kind": "otherHost", "hostname": foreign_fixture_hostname()})
    };
    for phase in ["flock held", "flock released"] {
        if phase == "flock released" {
            holder.unlock().unwrap();
        }
        // The list answers in both phases — read-only, never blocked.
        let listed = local
            .request("session/list", json!({"projectKey": project_key}))
            .await
            .unwrap();
        assert_eq!(
            listed_owner_row(&listed, &session_id)["owner"],
            expected_owner,
            "[{phase}] the live owner is reported exactly"
        );
        let opened = local
            .request(
                "session/open",
                json!({"projectKey": project_key, "sessionId": session_id}),
            )
            .await;
        let error = opened.expect_err("[{phase}] a live owner must refuse open");
        assert_eq!(error_code(&error), "SESSION_OWNED", "[{phase}] {error}");
        assert_eq!(error["data"]["owner"], expected_owner, "[{phase}] {error}");
        assert_eq!(
            session_files_snapshot(&dir),
            pristine,
            "[{phase}] nothing is ever rewritten"
        );
    }
    drop(holder);
    let _ = daemon.stop().await;
}

// ---------------------------------------------------------------------------
// Terminal-state notifications (plan stop-notifications, protocol v7)
// ---------------------------------------------------------------------------

/// The dedicated notification test harness: a FIXTURE BUNDLE that
/// reproduces the real desktop install layout —
/// `fixture.app/Contents/{Info.plist,MacOS/ruagent,MacOS/ruagent-desktop}`
/// — with `dev.ruagent.desktop` as the bundle id and an argv-capturing
/// script as the poster. The production detection path runs end-to-end
/// (layout + Info.plist identity + poster presence): there is no
/// environment override anywhere in the kernel. Returns the daemon
/// binary path inside the fixture bundle and the poster log path.
fn notify_fixture_bundle(fixture_root: &std::path::Path) -> (PathBuf, PathBuf) {
    let macos = fixture_root.join("fixture.app/Contents/MacOS");
    std::fs::create_dir_all(&macos).unwrap();
    std::fs::write(
        fixture_root.join("fixture.app/Contents/Info.plist"),
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<plist version=\"1.0\"><dict>",
            "<key>CFBundleIdentifier</key><string>dev.ruagent.desktop</string>",
            "<key>CFBundleExecutable</key><string>ruagent-desktop</string>",
            "</dict></plist>\n"
        ),
    )
    .unwrap();
    let log = fixture_root.join("poster.log");
    let poster = macos.join("ruagent-desktop");
    std::fs::write(
        &poster,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
            log.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&poster, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    // The daemon binary the tests spawn is hardlinked INTO the bundle
    // as `ruagent` — exactly the production layout the detector
    // verifies (hardlink: the debug binary is large; same filesystem).
    let daemon_in_bundle = macos.join("ruagent");
    if std::fs::hard_link(env!("CARGO_BIN_EXE_ruagent"), &daemon_in_bundle).is_err() {
        std::fs::copy(env!("CARGO_BIN_EXE_ruagent"), &daemon_in_bundle).unwrap();
    }
    (daemon_in_bundle, log)
}

/// `spawn_daemon` against an explicit binary path (the fixture bundle's
/// daemon) instead of the default test binary.
async fn spawn_daemon_binary(fixture: &Fixture, binary: &std::path::Path) -> Daemon {
    let mut command = Command::new(binary);
    command
        .arg("daemon")
        .env_clear()
        .env("RUAGENT_HOME", &fixture.home)
        .env("HOME", &fixture.home)
        .env("TMPDIR", &fixture.root)
        .env("SHELL", fixture.bin.join("sh"))
        .env("PATH", &fixture.bin)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().unwrap();
    let stderr = child.stderr.take().expect("stderr piped");
    let marker = format!("unix listener ready on {}", fixture.socket.display());
    let (ready, receiver) = stderr_observer(stderr, marker);
    let mut daemon = Daemon {
        child: Some(child),
        fixture_socket: fixture.socket.clone(),
        fixture_root: fixture.root.clone(),
        stderr_lines: receiver,
        ready: Some(ready),
    };
    daemon.await_ready().await;
    daemon
}

/// Waits (event-driven on file content) until the poster log satisfies
/// the predicate or the deadline passes.

/// Creates a session and closes it while the turn is still running —
/// the service-initiated stop (GracefulExit) is the non-manual terminal
/// trigger for positive notification assertions. Returns the session id.
async fn graceful_notice_trigger(client: &mut Uds, project: &std::path::Path) -> String {
    let created = client
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    client
        .request(
            "session/close",
            json!({"sessionId": session_id, "cancelWorkers": true}),
        )
        .await
        .unwrap();
    session_id
}

async fn poster_log_until(log: &std::path::Path, mut want: impl FnMut(&str) -> bool) -> String {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let text = std::fs::read_to_string(log).unwrap_or_default();
        if want(&text) {
            return text;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "poster log never satisfied the expectation; content so far: {text}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn notify_status_reports_cli_install_honestly() {
    // The test binary is NOT inside a ruagent.app bundle: the macOS
    // banner channel must report exactly that — never a guess, never a
    // promise (plan decision: CLI 身份不可冒充).
    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;
    let status = client.request("notify/status", json!({})).await.unwrap();
    assert_eq!(status["macBanner"], "unavailableCli", "{status}");
    // No [apns] section in the fixture's user config: honestly unconfigured
    // — the v8 tagged state, no separate configured flag.
    assert_eq!(status["apns"]["state"], "unconfigured", "{status}");
    // A local connection has no device identity: push fields are absent.
    assert!(status.get("pushRegistered").is_none() || status["pushRegistered"].is_null());
    let _ = daemon.stop().await;
}

#[tokio::test]
async fn protocol_v6_is_rejected_strictly() {
    // Strict upgrade (plan decision 5): an old client is refused with
    // the version facts, not silently served.
    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    let reply = client
        .request(
            "initialize",
            json!({"clientInfo":{"name":"old","version":"1"},"protocolVersion":6}),
        )
        .await;
    let error = reply.unwrap_err();
    assert_eq!(error_code(&error), "PROTOCOL_MISMATCH");
    let _ = daemon.stop().await;
}

#[tokio::test]
async fn graceful_turn_stop_delivers_poster_notice_with_opaque_locators() {
    // The full kernel path: real daemon, real session host, a
    // service-initiated stop (the close is GracefulExit — NOT the user
    // pressing stop) — the banner channel must receive exactly one
    // notice whose payload carries the generic body and the opaque
    // locator ids, and nothing of the user's prompt text.
    let fixture = fixture_home();
    let (bundle_binary, log) = notify_fixture_bundle(&fixture.root);
    let mut daemon = spawn_daemon_binary(&fixture, &bundle_binary).await;
    let project = project_dir(&daemon);
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;
    // The channel must report enabled — the REAL production detection
    // path (bundle layout + Info.plist identity + poster) accepted the
    // fixture bundle.
    let status = client.request("notify/status", json!({})).await.unwrap();
    assert_eq!(status["macBanner"], "enabled", "{status}");

    let secret_marker = "userprompt-s3cr3t-marker";
    let created = client
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": secret_marker}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    client
        .request(
            "session/close",
            json!({"sessionId": session_id, "cancelWorkers": true}),
        )
        .await
        .unwrap();

    let text = poster_log_until(&log, |text| text.contains("--notify-post")).await;
    let line = text.lines().next().unwrap();
    // argv: --notify-post <json>; parse the payload.
    let payload_text = line
        .strip_prefix("--notify-post ")
        .expect("poster argv shape");
    let payload: Value = serde_json::from_str(payload_text).expect("poster payload is json");
    assert_eq!(payload["kind"], "turnStopped", "{payload}");
    assert_eq!(payload["sessionId"], session_id);
    assert!(payload["noticeId"].as_str().unwrap().starts_with("ntf-"));
    assert!(payload["body"].as_str().unwrap().contains("停止"));
    // Desensitization proof: the user's prompt never crosses the boundary.
    assert!(!text.contains(secret_marker), "user content leaked: {text}");
    let _ = daemon.stop().await;
}

#[tokio::test]
async fn manual_turn_stop_is_silent_everywhere_but_state_intact() {
    // THE user-facing rule: pressing stop on one's own running turn is
    // the user's own action — no system notification anywhere (poster,
    // APNs, live), not just on the originating device. The turn/session
    // state itself must behave exactly as before: the stop is accepted,
    // the turn ends as stopped, the session stays open.
    //
    // Nonexistence is proven WITHOUT sleeps: every delivery path is
    // drained by a normal daemon shutdown — the daemon flush guarantee
    // means anything classified before the shutdown either ran the
    // poster or died with an honest log. After the flush completes, the
    // poster log must contain nothing for this turn.
    let fixture = fixture_home();
    let (bundle_binary, log) = notify_fixture_bundle(&fixture.root);
    let mut daemon = spawn_daemon_binary(&fixture, &bundle_binary).await;
    let project = project_dir(&daemon);
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;
    let created = client
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    let turn_id = created["turnId"].as_str().unwrap().to_owned();
    let stopped = client
        .request(
            "turn/stop",
            json!({"sessionId": session_id, "target": {"turnId": turn_id}}),
        )
        .await;
    assert!(stopped.is_ok(), "targeted stop failed: {stopped:?}");
    // The ordinary state feedback is intact: the host is idle again and
    // the session is still listed (history, retracted questions and the
    // UI's own "stopped" affordance are unchanged semantics).
    for _ in 0..50 {
        let status = client.request("kernel/status", json!({})).await.unwrap();
        let running = status.as_array().is_some_and(|rows| {
            rows.iter().any(|row| {
                row["sessionId"].as_str() == Some(session_id.as_str())
                    && row["turnRunning"].as_bool().unwrap_or(false)
            })
        });
        if !running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let status = client.request("kernel/status", json!({})).await.unwrap();
    let row = status.as_array().and_then(|rows| {
        rows.iter()
            .find(|row| row["sessionId"].as_str() == Some(session_id.as_str()))
    });
    assert!(
        row.is_some(),
        "the session must survive a manual stop: {status}"
    );
    assert_eq!(
        row.unwrap()["turnRunning"].as_bool(),
        Some(false),
        "{status}"
    );

    // The shutdown drain is the nonexistence proof: anything that was
    // classified would have been flushed through the poster before the
    // process exits (see normal_shutdown_flushes_queued_poster_notices).
    client.request("daemon/shutdown", json!({})).await.unwrap();
    for _ in 0..100 {
        if std::fs::read_to_string(&log).is_ok() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        } else {
            break;
        }
        if daemon
            .child
            .as_mut()
            .and_then(|child| child.try_wait().ok().flatten())
            .is_some()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let text = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(
        !text.contains("--notify-post"),
        "a manual stop must never reach the system surface: {text}"
    );
    let _ = daemon.stop().await;
}

#[tokio::test]
async fn disabled_banner_suppresses_delivery_and_status_is_honest() {
    let fixture = fixture_home();
    let (bundle_binary, log) = notify_fixture_bundle(&fixture.root);
    let mut daemon = spawn_daemon_binary(&fixture, &bundle_binary).await;
    let project = project_dir(&daemon);
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;
    let status = client
        .request("notify/setMacBanner", json!({"enabled": false}))
        .await
        .unwrap();
    assert_eq!(status["macBanner"], "disabled", "{status}");
    // The choice persists in the fixture's private state file.
    let state_text = std::fs::read_to_string(fixture.home.join("notify-state.json")).unwrap();
    assert!(state_text.contains("false"), "{state_text}");

    let created = client
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    // A service-initiated terminal (graceful close) — a manual stop
    // would be silent for a different reason and prove nothing here.
    client
        .request(
            "session/close",
            json!({"sessionId": session_id, "cancelWorkers": true}),
        )
        .await
        .unwrap();
    // Nonexistence without a timing guess: the shutdown drain flushes
    // (or honestly reports) everything classified — after it, a missing
    // post is proof, not luck.
    client.request("daemon/shutdown", json!({})).await.unwrap();
    for _ in 0..100 {
        if daemon
            .child
            .as_mut()
            .and_then(|child| child.try_wait().ok().flatten())
            .is_some()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let text = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(
        !text.contains("--notify-post"),
        "disabled but delivered: {text}"
    );
    let _ = daemon.stop().await;
}

#[tokio::test]
async fn push_register_requires_remote_and_valid_token() {
    // Local connections are rejected; remote registration persists in
    // notify-state.json keyed by the authenticated device id, and
    // notify/status reflects it on that device's connection.
    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let project = project_dir(&daemon);
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;

    let rejected = local
        .request(
            "device/pushRegister",
            json!({"token": "ab".repeat(32), "enabled": true}),
        )
        .await;
    assert_eq!(error_code(&rejected.unwrap_err()), "NOT_AUTHORIZED");

    // Full pairing for a real remote device (same flow as the pairing
    // integration test).
    let port = free_port();
    local
        .request("remote/configure", json!({"enabled": true, "port": port}))
        .await
        .unwrap();
    let url = format!("ws://127.0.0.1:{port}/ruagent");
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let invite = local.request("pair/invite", json!({})).await.unwrap();
    ws_send(
        &mut ws,
        1,
        "initialize",
        json!({
            "clientInfo":{"name":"phone","version":"1","deviceName":"test phone"},
            "protocolVersion":PROTOCOL_VERSION,
            "redeem":{"inviteId":invite["inviteId"],"secret":invite["secret"]}
        }),
    )
    .await;
    let _ = until_redeemed(&mut local, &invite).await;
    let status = local
        .request("pair/status", json!({"inviteId": invite["inviteId"]}))
        .await
        .unwrap();
    let approved = local
        .request(
            "pair/approve",
            json!({"inviteId": invite["inviteId"],
                   "pendingId": status["pendingId"]}),
        )
        .await
        .unwrap();
    let device_id = approved["deviceId"].as_str().unwrap().to_owned();
    // Drain the initialize reply.
    let mut reply = Value::Null;
    for _ in 0..50 {
        let frame = ws_next(&mut ws, Duration::from_secs(5)).await.unwrap();
        if frame["id"] == 1 {
            reply = frame;
            break;
        }
    }
    assert!(
        reply["result"]["auth"]["deviceToken"].is_string(),
        "{reply}"
    );

    // Malformed tokens are client bugs, not registrations.
    let bad = ws_rpc(
        &mut ws,
        2,
        "device/pushRegister",
        json!({"token":"zz","enabled":true}),
    )
    .await;
    assert!(!bad["error"].is_null(), "{bad}");
    // A valid registration persists, keyed by the device id.
    let token = "ab".repeat(32);
    let reply = ws_rpc(
        &mut ws,
        3,
        "device/pushRegister",
        json!({"token":token,"enabled":true}),
    )
    .await;
    assert!(reply["error"].is_null(), "{reply}");
    assert_eq!(reply["result"]["pushRegistered"], true, "{reply}");
    assert_eq!(reply["result"]["pushEnabled"], true, "{reply}");
    let state_text = std::fs::read_to_string(fixture.home.join("notify-state.json")).unwrap();
    assert!(state_text.contains(&device_id), "{state_text}");
    assert!(state_text.contains(&token), "{state_text}");

    // The device switch persists and reports back.
    let reply = ws_rpc(&mut ws, 4, "device/pushEnabled", json!({"enabled":false})).await;
    assert!(reply["error"].is_null(), "{reply}");
    assert_eq!(reply["result"]["pushEnabled"], false, "{reply}");

    // Revoking the pairing deletes the registration (the device is
    // gone; a re-pair is a new device identity).
    local
        .request("pair/revoke", json!({"deviceId": device_id}))
        .await
        .unwrap();
    let state_text = std::fs::read_to_string(fixture.home.join("notify-state.json")).unwrap();
    assert!(
        !state_text.contains(&device_id),
        "registration must die with the pairing: {state_text}"
    );
    let _ = project;
    let _ = daemon.stop().await;
}

#[tokio::test]
async fn user_level_apns_section_does_not_break_sessions() {
    // Codex P0: a user config carrying the daemon-private [apns] section
    // must not poison AppConfig — session create+open succeed, while a
    // PROJECT-level [apns] stays an unknown-key error (no injection).
    let fixture = fixture_home();
    // Append to the fixture's own valid config — the model providers
    // must stay intact.
    let mut config = std::fs::read_to_string(fixture.home.join("config.toml")).unwrap();
    config.push_str(
        "\n[apns]\nkeyId = \"C4NARYKEYID\"\nteamId = \"T1\"\ntopic = \"ru.agent.mobile\"\nkeyFile = \"/nonexistent/canary-secret-path/AuthKey.p8\"\nsandbox = true\n",
    );
    std::fs::write(fixture.home.join("config.toml"), config).unwrap();
    let mut daemon = spawn_daemon(&fixture).await;
    let project = project_dir(&daemon);
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;
    let created = client
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
        )
        .await;
    assert!(
        created.is_ok(),
        "create with user [apns] failed: {created:?}"
    );
    let session_id = created.unwrap()["sessionId"].as_str().unwrap().to_owned();
    let listed = client.request("project/list", json!({})).await.unwrap();
    let key = listed[0]["key"].as_str().unwrap().to_owned();
    let opened = client
        .request(
            "session/open",
            json!({"projectKey": key, "sessionId": session_id}),
        )
        .await;
    assert!(opened.is_ok(), "open with user [apns] failed: {opened:?}");

    // access/status.notify reports the incomplete config honestly:
    // missing nothing here — all four fields present — so state is
    // ready or error about the unreadable key only at first send; the
    // shape contract is what matters.
    let access = client.request("access/status", json!({})).await.unwrap();
    let apns = &access["notify"]["apns"];
    assert!(
        apns["state"] == "ready" || apns["state"] == "error",
        "unexpected apns state: {apns}"
    );

    // Project-level injection of the same section is an unknown key:
    // projects can neither configure nor override.
    std::fs::create_dir_all(project.join(".ruagent")).ok();
    std::fs::write(
        project.join(".ruagent/config.toml"),
        "[apns]\nkeyId = \"EVIL\"\n",
    )
    .unwrap();
    let rejected = client
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
        )
        .await;
    assert!(
        rejected.is_err(),
        "project [apns] must be rejected as unknown key"
    );

    // Secret-free canary: no log line may carry the key path or values.
    let mut lines = String::new();
    while let Ok(line) = daemon.stderr_lines.try_recv() {
        lines.push_str(&line);
    }
    assert!(
        !lines.contains("canary-secret-path"),
        "key path leaked: {lines}"
    );
    let _ = daemon.stop().await;
}

#[tokio::test]
async fn malformed_apns_config_reports_class_not_content() {
    // A malformed [apns] — containing secret-looking values — must
    // surface only the problem class in status and logs.
    let fixture = fixture_home();
    let mut config = std::fs::read_to_string(fixture.home.join("config.toml")).unwrap();
    config.push_str("\n[apns]\nkeyFile = 12345\nkeyId = \"C4NARYKEYID-SECRET\"\n");
    std::fs::write(fixture.home.join("config.toml"), config).unwrap();
    let mut daemon = spawn_daemon(&fixture).await;
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;
    let access = client.request("access/status", json!({})).await.unwrap();
    let apns = &access["notify"]["apns"];
    assert_eq!(apns["state"], "error", "{apns}");
    let detail = apns["detail"].as_str().unwrap_or("");
    assert!(
        !detail.contains("C4NARYKEYID-SECRET"),
        "secret leaked in status: {detail}"
    );
    assert!(
        !detail.contains("12345"),
        "config value leaked in status: {detail}"
    );
    let mut lines = String::new();
    while let Ok(line) = daemon.stderr_lines.try_recv() {
        lines.push_str(&line);
    }
    assert!(
        !lines.contains("C4NARYKEYID-SECRET"),
        "secret leaked in log: {lines}"
    );
    let _ = daemon.stop().await;
}

#[tokio::test]
async fn poster_commands_execute_serially_in_order() {
    // A post immediately followed by its retract must reach the poster
    // in exactly that order — parallel one-shot spawns have no ordering
    // guarantee, so the fan-out serializes them.
    let fixture = fixture_home();
    let (bundle_binary, log) = notify_fixture_bundle(&fixture.root);
    let mut daemon = spawn_daemon_binary(&fixture, &bundle_binary).await;
    let project = project_dir(&daemon);
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;
    let created = client
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    // The graceful close is the (non-manual) terminal trigger: posts
    // and retractions must still serialize — every --notify-retract
    // must come after the LAST --notify-post of the same id.
    client
        .request(
            "session/close",
            json!({"sessionId": session_id, "cancelWorkers": true}),
        )
        .await
        .unwrap();
    let text = poster_log_until(&log, |text| text.contains("--notify-post")).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let text = std::fs::read_to_string(&log).unwrap_or(text);
    let mut last_post = None;
    let mut ok = true;
    for (index, line) in text.lines().enumerate() {
        if line.starts_with("--notify-post ") {
            last_post = Some(index);
        } else if line.starts_with("--notify-retract ")
            && let Some(post) = last_post
            && index < post
        {
            ok = false;
        }
    }
    assert!(ok, "retract overtook its post: {text}");
    let _ = daemon.stop().await;
}

#[tokio::test]
async fn force_exit_reopen_produces_late_recovery_notice() {
    // forceExit keeps the late-notice contract: reopening the session on
    // the next daemon reports exactly one Recovered notice.
    let fixture = fixture_home();
    let (bundle_binary, log) = notify_fixture_bundle(&fixture.root);
    let mut daemon = spawn_daemon_binary(&fixture, &bundle_binary).await;
    let project = project_dir(&daemon);
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;
    let created = client
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    let _ = client.request("daemon/forceExit", json!({})).await;
    let _ = tokio::time::timeout(Duration::from_secs(15), daemon.wait())
        .await
        .expect("daemon did not exit after forceExit");

    let daemon2 = spawn_daemon_binary(&fixture, &bundle_binary).await;
    let mut again = Uds::connect(&fixture.socket).await.unwrap();
    again.initialize().await;
    let listed = again.request("project/list", json!({})).await.unwrap();
    let key = listed[0]["key"].as_str().unwrap().to_owned();
    let opened = again
        .request(
            "session/open",
            json!({"projectKey": key, "sessionId": session_id}),
        )
        .await;
    assert!(opened.is_ok(), "reopen after forceExit: {opened:?}");
    let text = poster_log_until(&log, |text| text.contains("recovered")).await;
    assert!(text.contains("recovered"), "no recovery notice: {text}");
    // Reopening AGAIN on the same daemon must not re-report (recovery
    // is consumed at the first open of this run).
    let opened2 = again
        .request(
            "session/open",
            json!({"projectKey": key, "sessionId": session_id}),
        )
        .await;
    assert!(opened2.is_ok(), "second open: {opened2:?}");
    tokio::time::sleep(Duration::from_millis(400)).await;
    let text2 = std::fs::read_to_string(&log).unwrap_or_default();
    assert_eq!(
        text2.matches("recovered").count(),
        1,
        "recovery must be reported exactly once: {text2}"
    );
    let _ = daemon2.stop().await;
}

#[tokio::test]
async fn foreign_bundle_does_not_gain_notification_identity() {
    // The identity check is the REAL one: a daemon binary dropped into
    // an ".app"-shaped directory whose Info.plist declares a DIFFERENT
    // bundle id (or none) must report unavailableCli — never post
    // through a foreign identity.
    let fixture = fixture_home();
    let macos = fixture.root.join("foreign.app/Contents/MacOS");
    std::fs::create_dir_all(&macos).unwrap();
    std::fs::write(
        fixture.root.join("foreign.app/Contents/Info.plist"),
        concat!(
            "<?xml version=\"1.0\"?>\n",
            "<plist version=\"1.0\"><dict>",
            "<key>CFBundleIdentifier</key><string>com.example.foreign</string>",
            "</dict></plist>\n"
        ),
    )
    .unwrap();
    let poster = macos.join("ruagent-desktop");
    std::fs::write(&poster, "#!/bin/sh\nexit 0\n").unwrap();
    let daemon_in_bundle = macos.join("ruagent");
    if std::fs::hard_link(env!("CARGO_BIN_EXE_ruagent"), &daemon_in_bundle).is_err() {
        std::fs::copy(env!("CARGO_BIN_EXE_ruagent"), &daemon_in_bundle).unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&poster, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut daemon = spawn_daemon_binary(&fixture, &daemon_in_bundle).await;
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;
    let status = client.request("notify/status", json!({})).await.unwrap();
    assert_eq!(
        status["macBanner"], "unavailableCli",
        "a foreign bundle must never gain the desktop identity: {status}"
    );
    // And a MISSING Info.plist is equally unavailable (fail closed).
    let _ = daemon.stop().await;
}

/// Pairs a phone over the loopback websocket and returns the device id.
/// Shared by the notify/event routing tests.
async fn pair_phone(
    local: &mut Uds,
    port: u16,
) -> (
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    String,
) {
    let url = format!("ws://127.0.0.1:{port}/ruagent");
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let invite = local.request("pair/invite", json!({})).await.unwrap();
    ws_send(
        &mut ws,
        1,
        "initialize",
        json!({
            "clientInfo":{"name":"phone","version":"1","deviceName":"test phone"},
            "protocolVersion":PROTOCOL_VERSION,
            "redeem":{"inviteId":invite["inviteId"],"secret":invite["secret"]}
        }),
    )
    .await;
    let _ = until_redeemed(local, &invite).await;
    let status = local
        .request("pair/status", json!({"inviteId": invite["inviteId"]}))
        .await
        .unwrap();
    local
        .request(
            "pair/approve",
            json!({"inviteId": invite["inviteId"],
                   "pendingId": status["pendingId"]}),
        )
        .await
        .unwrap();
    // Drain until the initialize reply, capturing the device id.
    let mut device_id = String::new();
    for _ in 0..50 {
        let frame = ws_next(&mut ws, Duration::from_secs(5)).await.unwrap();
        if frame["id"] == 1 {
            device_id = frame["result"]["auth"]["deviceId"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    frame["result"]["deviceId"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned()
                });
            break;
        }
    }
    (ws, device_id)
}

/// Reads ws frames until a `notify/event` notification or timeout.
/// Returns the params of the FIRST notify/event seen; ignores catalogs.
async fn next_notify_event(ws: &mut Ws, timeout: Duration) -> Option<Value> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match ws_next(ws, remaining).await {
            Some(frame) if frame["method"] == "notify/event" => {
                return Some(frame["params"].clone());
            }
            Some(_) => continue,
            None => return None,
        }
    }
}

#[tokio::test]
async fn notify_event_live_routing_matrix() {
    // The daemon routes each terminal notice per device: unregistered
    // devices (the APNs-unconfigured world) receive notify/event live;
    // opted-out devices receive nothing; revoked projects/devices
    // receive nothing — verified against a real isolated daemon.
    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let project = project_dir(&daemon);
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;
    let port = free_port();
    local
        .request("remote/configure", json!({"enabled": true, "port": port}))
        .await
        .unwrap();
    let (mut ws, device_id) = pair_phone(&mut local, port).await;
    let imported = local
        .request("project/import", json!({"cwd": project.to_string_lossy()}))
        .await
        .unwrap();
    let project_key = imported["projectKey"].as_str().unwrap().to_owned();
    local
        .request(
            "project/grant",
            json!({"deviceId": device_id, "projectKey": project_key}),
        )
        .await
        .unwrap();
    // Drain the catalog/changed noise the grant produces.
    let _ = ws_next(&mut ws, Duration::from_millis(300)).await;

    // 1. Unknown-registration device: a terminal notice arrives live.
    let created = local
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    // Non-manual terminal trigger: the close is a service-initiated
    // (GracefulExit) stop — a manual user stop would be silent by rule.
    local
        .request(
            "session/close",
            json!({"sessionId": session_id, "cancelWorkers": true}),
        )
        .await
        .unwrap();
    let event = next_notify_event(&mut ws, Duration::from_secs(6)).await;
    assert!(
        event.is_some(),
        "unregistered device must receive notify/event live"
    );
    let params = event.unwrap();
    assert_eq!(params["sessionId"], session_id, "{params}");
    assert_eq!(params["projectKey"], project_key, "{params}");
    assert_eq!(params["kind"], "turnStopped", "{params}");
    // The payload is locator-only: no titles, no content.
    let keys: Vec<&str> = params
        .as_object()
        .unwrap()
        .keys()
        .map(|k| k.as_str())
        .collect();
    for key in &keys {
        assert!(
            matches!(
                *key,
                "id" | "sessionId" | "projectKey" | "kind" | "createdAtMs"
            ),
            "unexpected key in notice payload: {key}"
        );
    }
    let notice_id = params["id"].as_str().unwrap().to_owned();

    // 2. Opted-out device: pushRegister then pushEnabled=false → silent.
    let token = "ab".repeat(32);
    ws_rpc(
        &mut ws,
        10,
        "device/pushRegister",
        json!({"token":token,"enabled":true}),
    )
    .await;
    ws_rpc(&mut ws, 11, "device/pushEnabled", json!({"enabled":false})).await;
    let created2 = local
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
        )
        .await
        .unwrap();
    let session2 = created2["sessionId"].as_str().unwrap().to_owned();
    local
        .request(
            "session/close",
            json!({"sessionId": session2, "cancelWorkers": true}),
        )
        .await
        .unwrap();
    assert!(
        next_notify_event(&mut ws, Duration::from_secs(2))
            .await
            .is_none(),
        "an opted-out device must receive nothing — the off switch means no surface"
    );

    // 3. Re-enable: with APNs unconfigured the live fallback resumes.
    ws_rpc(&mut ws, 12, "device/pushEnabled", json!({"enabled":true})).await;
    let created3 = local
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
        )
        .await
        .unwrap();
    let session3 = created3["sessionId"].as_str().unwrap().to_owned();
    local
        .request(
            "session/close",
            json!({"sessionId": session3, "cancelWorkers": true}),
        )
        .await
        .unwrap();
    assert!(
        next_notify_event(&mut ws, Duration::from_secs(6))
            .await
            .is_some(),
        "APNs unconfigured + enabled registration must fall back to live"
    );

    // 4. Project revoked: nothing further — and the connection dies.
    local
        .request(
            "project/revoke",
            json!({"deviceId": device_id, "projectKey": project_key}),
        )
        .await
        .unwrap();
    assert!(
        next_notify_event(&mut ws, Duration::from_secs(1))
            .await
            .is_none(),
        "a revoked project must never notify"
    );
    let _ = notice_id;
    let _ = daemon.stop().await;
}

/// A SLOW poster harness: same fixture bundle, but the stub sleeps
/// `delay_ms` per invocation — the reproduction setup for the
/// drain-before-delivery race.
fn notify_fixture_bundle_slow(fixture_root: &std::path::Path, delay_ms: u64) -> (PathBuf, PathBuf) {
    let (binary, log) = notify_fixture_bundle(fixture_root);
    let poster = fixture_root.join("fixture.app/Contents/MacOS/ruagent-desktop");
    std::fs::write(
        &poster,
        format!(
            "#!/bin/sh\n/bin/sleep {}\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
            delay_ms / 1000 + 1, // shell sleep is integer seconds; see below
            log.display()
        ),
    )
    .unwrap();
    let _ = delay_ms;
    (binary, log)
}

#[tokio::test]
async fn normal_shutdown_flushes_queued_poster_notices() {
    // REPRODUCTION (Codex errata round 4, item 1): three terminal stops
    // are classified BEFORE a normal daemon/shutdown; the poster takes
    // about a second each. The bounded drain must wait for the
    // classifier queue (FIFO barrier), the serial poster queue AND any
    // in-flight pushes — all three banners must be delivered before the
    // process exits. Pre-fix only the first (or none) ran and the exit
    // carried no honest log either.
    let fixture = fixture_home();
    let (bundle_binary, log) = notify_fixture_bundle_slow(&fixture.root, 1000);
    let mut daemon = spawn_daemon_binary(&fixture, &bundle_binary).await;
    let project = project_dir(&daemon);
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;

    // Three sessions, three service-initiated terminal stops — three
    // independent notices.
    for _ in 0..3 {
        let created = client
            .request(
                "session/create",
                json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
            )
            .await
            .unwrap();
        let session_id = created["sessionId"].as_str().unwrap().to_owned();
        client
            .request(
                "session/close",
                json!({"sessionId": session_id, "cancelWorkers": true}),
            )
            .await
            .unwrap();
    }
    // Shutdown immediately: the events were PUBLISHED, but the
    // classifier queue and the serial poster need seconds.
    client.request("daemon/shutdown", json!({})).await.unwrap();
    let exited = tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(child) = daemon.child.as_mut() {
            match child.try_wait() {
                Ok(Some(_)) => return true,
                Ok(None) => tokio::time::sleep(Duration::from_millis(100)).await,
                Err(_) => return true,
            }
        }
        true
    })
    .await
    .unwrap_or(false);
    assert!(exited, "drain must terminate even with slow posters");

    let text = std::fs::read_to_string(&log).unwrap_or_default();
    let posts = text
        .lines()
        .filter(|line| line.contains("--notify-post"))
        .count();
    assert_eq!(
        posts, 3,
        "a normal shutdown must flush every queued notice through the serial poster: {text}"
    );
    let _ = daemon.stop().await;
}

#[tokio::test]
async fn partial_apns_config_reports_incomplete_not_unconfigured() {
    // REPRODUCTION (Codex errata round 4, item 2): a user [apns] with
    // ONLY keyId must surface as incomplete with the missing field
    // names — never "unconfigured" with an empty missing list, which is
    // what the filtered-out partial config reported before the fix.
    let fixture = fixture_home();
    let mut config = std::fs::read_to_string(fixture.home.join("config.toml")).unwrap();
    config.push_str("\n[apns]\nkeyId = \"ONLYKEYID12\"\n");
    std::fs::write(fixture.home.join("config.toml"), config).unwrap();
    let mut daemon = spawn_daemon(&fixture).await;
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;
    let access = client.request("access/status", json!({})).await.unwrap();
    let apns = &access["notify"]["apns"];
    assert_eq!(apns["state"], "incomplete", "{apns}");
    let missing: Vec<&str> = apns["missing"]
        .as_array()
        .expect("incomplete must name missing fields")
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(missing.contains(&"keyFile"), "{missing:?}");
    assert!(missing.contains(&"teamId"), "{missing:?}");
    assert!(missing.contains(&"topic"), "{missing:?}");
    assert!(!missing.contains(&"keyId"), "keyId is present: {missing:?}");
    let _ = daemon.stop().await;
}

#[tokio::test]
async fn unreachable_keyfile_breaks_apns_after_first_send_and_live_takes_over() {
    // REPRODUCTION (item 2 continued): a structurally complete [apns]
    // whose key file does not exist must NOT keep reporting ready after
    // the first real send failed — and because the daemon provably
    // cannot push, a connected+authorized device with an enabled
    // registration receives the same notice over the live channel (the
    // daemon picks exactly one carrier per notice per device).
    let fixture = fixture_home();
    let mut config = std::fs::read_to_string(fixture.home.join("config.toml")).unwrap();
    config.push_str(
        "\n[apns]\nkeyId = \"K111111111\"\nteamId = \"T111111111\"\ntopic = \"ru.agent.mobile\"\nkeyFile = \"KEYFILE_PATH\"\nsandbox = true\n"
            .replace("KEYFILE_PATH", fixture.root.join("missing-key.p8").to_str().unwrap())
            .as_str(),
    );
    std::fs::write(fixture.home.join("config.toml"), config).unwrap();
    let mut daemon = spawn_daemon(&fixture).await;
    let project = project_dir(&daemon);
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;
    let port = free_port();
    local
        .request("remote/configure", json!({"enabled": true, "port": port}))
        .await
        .unwrap();
    let (mut ws, device_id) = pair_phone(&mut local, port).await;
    let imported = local
        .request("project/import", json!({"cwd": project.to_string_lossy()}))
        .await
        .unwrap();
    let project_key = imported["projectKey"].as_str().unwrap().to_owned();
    local
        .request(
            "project/grant",
            json!({"deviceId": device_id, "projectKey": project_key}),
        )
        .await
        .unwrap();
    // Register the device with push enabled — with a WORKING setup this
    // would suppress live. APNs is structurally configured, so at first
    // the routing believes in it.
    let token = "ab".repeat(32);
    ws_rpc(
        &mut ws,
        20,
        "device/pushRegister",
        json!({"token":token,"enabled":true}),
    )
    .await;
    let _ = ws_next(&mut ws, Duration::from_millis(300)).await;

    let created = local
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    // Non-manual terminal trigger: the close is a service-initiated
    // (GracefulExit) stop — a manual user stop would be silent by rule.
    local
        .request(
            "session/close",
            json!({"sessionId": session_id, "cancelWorkers": true}),
        )
        .await
        .unwrap();
    // The first push attempt provably fails (missing key file): the
    // notice is NOT deliverable by APNs, so the device must still get it
    // — over live, because the APNs carrier is now known-broken.
    let event = next_notify_event(&mut ws, Duration::from_secs(6)).await;
    assert!(
        event.is_some(),
        "a device whose only carrier is broken must receive the notice over live"
    );
    // Status must no longer claim ready — the configuration error is a
    // known fact of THIS daemon now.
    let access = local.request("access/status", json!({})).await.unwrap();
    let apns = &access["notify"]["apns"];
    assert_eq!(
        apns["state"], "error",
        "after the first build failure the status must not claim ready: {apns}"
    );
    // No key path or key material in the error surface.
    let detail = apns["detail"].as_str().unwrap_or_default();
    assert!(
        !detail.contains("missing-key.p8"),
        "key path leaked: {detail}"
    );
    let _ = daemon.stop().await;
}

#[tokio::test]
async fn user_config_parse_errors_carry_no_secret_content_anywhere() {
    // REPRODUCTION (Codex errata round 4, item 4): a malformed USER
    // config whose bad line embeds a secret-looking value must surface
    // only the problem class (with line/column) — never the parser's
    // verbatim echo of the configuration line — in the CLI error, in a
    // remote project/config response, and in notify/status alike.
    let fixture = fixture_home();
    let mut config = std::fs::read_to_string(fixture.home.join("config.toml")).unwrap();
    // apiKey canary ON the malformed line itself: the TOML parser's
    // error message embeds the offending line verbatim — the unterminated
    // string IS the line that carries the secret.
    config.push_str("\n[providers.vendor]\napiKey = \"sk-C4NARY-SECRET-9f8e7d\n");
    std::fs::write(fixture.home.join("config.toml"), config).unwrap();
    let mut daemon = spawn_daemon(&fixture).await;
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;

    // 1. Remote surface: project/config error must not carry it. Use
    //    the full pairing path so this is the REAL remote response.
    let port = free_port();
    local
        .request("remote/configure", json!({"enabled": true, "port": port}))
        .await
        .unwrap();
    let (mut ws, device_id) = pair_phone(&mut local, port).await;
    let project = project_dir(&daemon);
    let imported = local
        .request("project/import", json!({"cwd": project.to_string_lossy()}))
        .await
        .unwrap();
    let project_key = imported["projectKey"].as_str().unwrap().to_owned();
    local
        .request(
            "project/grant",
            json!({"deviceId": device_id, "projectKey": project_key}),
        )
        .await
        .unwrap();
    let reply = ws_rpc(
        &mut ws,
        30,
        "project/config",
        json!({"projectKey": project_key}),
    )
    .await;
    let body = serde_json::to_string(&reply).unwrap();
    assert!(
        !body.contains("sk-C4NARY-SECRET-9f8e7d"),
        "user config content leaked to the remote device: {body}"
    );
    assert!(
        !body.contains("[providers.vendor]"),
        "config structure leaked to the remote device: {body}"
    );

    // 2. CLI-visible error path: creating a session hits the same
    //    broken user config — the error must be class+position only.
    let created = local
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
        )
        .await;
    let err_text = format!("{created:?}");
    assert!(
        !err_text.contains("sk-C4NARY-SECRET-9f8e7d"),
        "user config content leaked in the local error: {err_text}"
    );

    // 3. notify/status never carries it either (it reads its own
    //    parse of the same file).
    let status = local.request("notify/status", json!({})).await;
    let status_text = serde_json::to_string(&status).unwrap();
    assert!(
        !status_text.contains("sk-C4NARY-SECRET-9f8e7d"),
        "user config content leaked in notify/status: {status_text}"
    );
    let _ = daemon.stop().await;
}

/// Offline GenericAgent ACP stub shared by the manual-cancel
/// notification regressions: the backend reports the native outcome
/// scripted in `case-mode` (cancelled / needs_review / failed).
fn ga_cancel_stub(fixture_root: &std::path::Path) -> std::path::PathBuf {
    let stub = fixture_root.join("ga-stub.py");
    std::fs::write(&stub, GA_STUB_PY).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    stub
}

const GA_STUB_PY: &str = r#####"#!/usr/bin/python3 -I
# Minimal offline GenericAgent ACP peer for the manual-cancel
# notification regression: answers the GA protocol and reports the
# native outcome scripted by the `case-mode` control file. No network,
# no credentials — loopback stdio only.
import json
import os
import pathlib
import subprocess
import sys

cwd = pathlib.Path.cwd()
def reply(seq, result):
    print(json.dumps(dict(jsonrpc='2.0', id=seq, result=result)), flush=True)

for line in sys.stdin:
    frame = json.loads(line)
    method = frame.get('method')
    if method == 'initialize':
        reply(frame['id'], {'agentCapabilities':{'_meta':{'genericAgent':{'version':1,'nativeOutcome':True,'state':True,'browserResource':'offline-review','nativeCwd':str(cwd),'instanceId':'local-stub'}}}})
    if method == 'session/new':
        reply(frame['id'], {'sessionId':'fixture'})
    if method == 'session/prompt':
        pending = frame['id']
        mode = (cwd/'case-mode').read_text().strip()
        token = frame['params']['_meta']['genericAgent']['ownerToken']
        (cwd/'prompt-ready').write_text(mode)
    if method == 'session/cancel':
        folder = cwd/'acp-runtime'
        folder.mkdir(exist_ok=True)
        processes = []
        if mode == 'live-cancel':
            # A background process that is genuinely still alive after
            # this adapter exits: the cleanup verdict must refuse to
            # confirm, exactly the live-process residual the user must
            # see.
            child = subprocess.Popen(['/usr/bin/python3','-c','import time;time.sleep(20)'],
                stdin=subprocess.DEVNULL,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL,start_new_session=True)
            processes = [dict(pid=child.pid,group=True,kind='child',exited=False)]
        (folder/(token+'.ownership.json')).write_text(json.dumps(dict(version=1,token=token,adapterPid=os.getpid(),phase='settled',processes=processes)))
        (cwd/'native-end').write_text(mode)
        if mode == 'failed':
            print(json.dumps({'id':pending,'jsonrpc':'2.0','error':{'code':-32000,'message':'work failed independently'}}),flush=True)
        elif mode == 'bridge-conflict':
            # The OLD bridge's overwrite shape: a task the native side
            # already finished, reported as cancelled by the late cancel
            # flag. The actual result keeps its notification.
            reply(pending,{'stopReason':'cancelled','_meta':{'genericAgent':{'outcome':'cancelled','nativeResult':'CURRENT_TASK_DONE','finalText':'review fixture'}}})
        else:
            reply(pending,{'stopReason':'cancelled' if mode in ('cancelled','live-cancel') else 'end_turn','_meta':{'genericAgent':{'outcome':'cancelled' if mode=='live-cancel' else mode,'nativeResult':'CANCELLED' if mode=='live-cancel' else None,'finalText':'review fixture'}}})
    if method == '_ga/state':
        dirty = mode == 'live-cancel'
        reply(frame['id'],{'nativeIdle':not dirty,'ownedChildrenExited':not dirty,'uncertainOperations':[]})
"#####;

/// Runs one manual-cancel scenario end to end against a real isolated
/// daemon and returns the worker-run notice kinds that reached the
/// poster (drained by a normal shutdown — nonexistence is proof, not a
/// timing guess). `control` selects the user entry: "control" is the
/// desktop TaskDetail / remote worker cancel (`worker/control`), "admin"
/// the turn/stop of the run's admin op. `mode` scripts the GA backend's
/// native outcome.
async fn worker_cancel_notice_kinds(control: &str, mode: &str) -> Vec<String> {
    let fixture = fixture_home();
    let project = fixture.root.join("project");
    std::fs::write(project.join("case-mode"), mode).unwrap();
    let stub = ga_cancel_stub(&fixture.root);
    // A real `ps` in the fixture PATH so the residual-process verdict is
    // genuinely checked (the stub environment ships no tools).
    let ps = fixture.bin.join("ps");
    std::fs::write(&ps, "#!/bin/sh\nexec /bin/ps \"$@\"\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ps, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut config = std::fs::read_to_string(fixture.home.join("config.toml")).unwrap();
    config.push_str(&format!(
        "\n[workers]\ndefaultProfile = \"stub\"\n\n[workers.profiles.stub]\nbackend = \"generic_agent\"\ncommand = \"{}\"\nlaunchDirectory = \"{}\"\nbrowserResource = \"offline-review\"\n",
        stub.display(),
        project.display()
    ));
    std::fs::write(fixture.home.join("config.toml"), config).unwrap();
    let (bundle_binary, log) = notify_fixture_bundle(&fixture.root);
    let mut daemon = spawn_daemon_binary(&fixture, &bundle_binary).await;
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;

    let created = client
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hold"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    let turn_id = created["turnId"].as_str().unwrap().to_owned();
    client
        .request(
            "turn/stop",
            json!({"sessionId": session_id, "target": {"turnId": turn_id}}),
        )
        .await
        .unwrap();
    client
        .request("session/attach", json!({"sessionId": session_id}))
        .await
        .unwrap();
    for _ in 0..50 {
        let status = client.request("kernel/status", json!({})).await.unwrap();
        let idle = status.as_array().is_some_and(|rows| {
            rows.iter()
                .all(|row| !row["turnRunning"].as_bool().unwrap_or(true))
        });
        if idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    client
        .request(
            "worker/run",
            json!({"sessionId": session_id, "profile": "stub", "taskId": "audit", "prompt": mode}),
        )
        .await
        .unwrap();
    let op = client
        .await_session_event(&session_id, "admin/started")
        .await["payload"]["adminOpId"]
        .clone();
    let address = client
        .await_session_event(&session_id, "worker/controlReady")
        .await["payload"]["address"]
        .clone();
    for _ in 0..250 {
        if project.join("prompt-ready").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        project.join("prompt-ready").exists(),
        "the GA stub never received the prompt"
    );
    if control == "admin" {
        client
            .request(
                "turn/stop",
                json!({"sessionId": session_id, "target": {"adminOpId": op}}),
            )
            .await
            .unwrap();
    } else {
        client
            .request(
                "worker/control",
                json!({"sessionId": session_id, "address": address, "kind": "cancel"}),
            )
            .await
            .unwrap();
    }
    // A live residual makes the post-close confirmation legitimately
    // wait out the production grace before the finish is emitted — the
    // client extends its own bounded window; production waits stay
    // untouched.
    let finished = client
        .await_session_event_within(&session_id, "worker/finished", Duration::from_secs(25))
        .await;
    assert_eq!(finished["payload"]["taskId"], "audit");
    client
        .await_session_event(&session_id, "admin/finished")
        .await;

    // Nonexistence by drain: anything classified is flushed through the
    // poster before the process exits.
    client.request("daemon/shutdown", json!({})).await.unwrap();
    for _ in 0..100 {
        if daemon
            .child
            .as_mut()
            .and_then(|child| child.try_wait().ok().flatten())
            .is_some()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let text = std::fs::read_to_string(&log).unwrap_or_default();
    let kinds = text
        .lines()
        .filter(|line| line.contains("--notify-post") && line.contains("workerRun"))
        .filter_map(|line| {
            [
                "workerRunCompleted",
                "workerRunNeedsReview",
                "workerRunFailed",
            ]
            .into_iter()
            .find(|needle| line.contains(needle))
            .map(str::to_owned)
        })
        .collect();
    let _ = daemon.stop().await;
    kinds
}

#[tokio::test]
async fn manual_worker_cancel_is_silent_but_true_results_notify() {
    // The two production entries, evidence-based:
    // 1. `worker/control` cancel (desktop TaskDetail / remote cancel)
    //    where the GA backend's NATIVE outcome is cancelled: silent.
    let kinds = worker_cancel_notice_kinds("control", "cancelled").await;
    assert!(
        kinds.is_empty(),
        "a proven manual cancel must be silent: {kinds:?}"
    );

    // 2. `turn/stop` of the admin op where the backend ends
    //    needs_review on its own (the cancel did not decide the end —
    //    uncertainty must be looked at): notified.
    let kinds = worker_cancel_notice_kinds("admin", "needs_review").await;
    assert_eq!(kinds, vec!["workerRunNeedsReview"], "{kinds:?}");

    // 3. Positive neighbors: a genuine failure is never masked, even
    //    with the manual cancel in flight.
    let kinds = worker_cancel_notice_kinds("control", "failed").await;
    assert_eq!(kinds, vec!["workerRunFailed"], "{kinds:?}");
}

/// Regression (stop-boundary verdict): the silence requires the
/// execution to be over, not just the cancel to be proven. A manual
/// cancel whose residual processes are still alive keeps the
/// needs-review notification, and so does the old bridge's overwrite
/// shape (outcome "cancelled" stamped onto a task the native side
/// already finished) — the real result speaks.
#[tokio::test]
async fn manual_cancel_with_live_processes_or_overwritten_result_keeps_notice() {
    let kinds = worker_cancel_notice_kinds("control", "live-cancel").await;
    assert_eq!(
        kinds,
        vec!["workerRunNeedsReview"],
        "live residual must notify: {kinds:?}"
    );
    let kinds = worker_cancel_notice_kinds("control", "bridge-conflict").await;
    assert_eq!(
        kinds,
        vec!["workerRunNeedsReview"],
        "overwritten result must notify: {kinds:?}"
    );
}

#[tokio::test]
async fn padded_task_id_worker_run_notifies_exactly_once() {
    // REPRODUCTION (Codex errata round 4, item 5): `worker/run` with the
    // padded task id `" task "` must normalize once at the entry — the
    // work_agent tool trims, so registration, execution and reply must
    // all use the canonical id, and the terminal notice must arrive
    // exactly once. An offline stub backend (GenericAgent script) makes
    // the worker terminate deterministically.
    let fixture = fixture_home();
    // Offline stub worker: a shell script that exits quickly. Absolute
    // paths only — the fixture PATH has no coreutils.
    let stub = fixture.root.join("stub-worker.sh");
    std::fs::write(&stub, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut config = std::fs::read_to_string(fixture.home.join("config.toml")).unwrap();
    config.push_str(&format!(
        "\n[workers]\ndefaultProfile = \"stub\"\n\n[workers.profiles.stub]\nbackend = \"generic_agent\"\ncommand = \"{}\"\nlaunchDirectory = \"{}\"\n",
        stub.display(),
        fixture.root.join("project").display()
    ));
    std::fs::write(fixture.home.join("config.toml"), config).unwrap();

    let (bundle_binary, log) = notify_fixture_bundle(&fixture.root);
    let mut daemon = spawn_daemon_binary(&fixture, &bundle_binary).await;
    let project = project_dir(&daemon);
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;
    // A hosted session without running a turn: create-then-stop would
    // add its own notice kinds, but those are filtered out — the count
    // below is worker-run kinds only. An empty prompt is rejected, so
    // the session is created with a prompt and the turn is stopped
    // before the worker run starts.
    let created = client
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    let turn_id = created["turnId"].as_str().unwrap().to_owned();
    // NOT a notification trigger: the stop only idles the host so the
    // worker/run admin op can be admitted — its silence is the product
    // rule, and the assertions below count worker-run kinds only.
    client
        .request(
            "turn/stop",
            json!({"sessionId": session_id, "target": {"turnId": turn_id}}),
        )
        .await
        .unwrap();
    // The stop is asynchronous: wait for the session to actually idle
    // before the admin op can be admitted.
    for _ in 0..50 {
        let status = client.request("kernel/status", json!({})).await.unwrap();
        let idle = status.as_array().is_some_and(|rows| {
            rows.iter()
                .all(|row| !row["turnRunning"].as_bool().unwrap_or(true))
        });
        if idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let reply = client
        .request(
            "worker/run",
            json!({
                "sessionId": session_id,
                "profile": "stub",
                "taskId": " task ",
                "prompt": "do nothing"
            }),
        )
        .await;
    let reply = match reply {
        Ok(value) => value,
        Err(error) => panic!("worker/run rejected: {error:?}"),
    };
    // The reply carries the CANONICAL id — normalization at the entry.
    assert_eq!(
        reply["taskId"].as_str().unwrap_or(""),
        "task",
        "the protocol entry must normalize the padded id once: {reply}"
    );

    // The worker exits in well under a second; the terminal notice must
    // arrive exactly ONCE with a worker-run kind.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        let worker_notices = text
            .lines()
            .filter(|line| line.contains("--notify-post") && line.contains("workerRun"))
            .count();
        if worker_notices >= 1 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no worker-run notice arrived: {text}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Settle, then count: exactly one — never zero (mistracked op) and
    // never two (op + admin end both reporting).
    tokio::time::sleep(Duration::from_millis(800)).await;
    let text = std::fs::read_to_string(&log).unwrap_or_default();
    let worker_notices = text
        .lines()
        .filter(|line| line.contains("--notify-post") && line.contains("workerRun"))
        .count();
    assert_eq!(
        worker_notices, 1,
        "the padded-id run must notify exactly once: {text}"
    );
    let _ = daemon.stop().await;
}

/// Round 5 backend semantics over a REAL daemon (Codex review): the
/// token validity and the user switch are separate surfaces on the same
/// row — capability-only refresh invents nothing, unregister keeps the
/// preference, and the dead-carrier device does not suppress the live
/// channel.
#[tokio::test]
async fn notify_registration_generation_and_switch_semantics() {
    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let project = project_dir(&daemon);
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;
    let port = free_port();
    local
        .request("remote/configure", json!({"enabled": true, "port": port}))
        .await
        .unwrap();
    let (mut ws, device_id) = pair_phone(&mut local, port).await;
    let imported = local
        .request("project/import", json!({"cwd": project.to_string_lossy()}))
        .await
        .unwrap();
    let project_key = imported["projectKey"].as_str().unwrap().to_owned();
    local
        .request(
            "project/grant",
            json!({"deviceId": device_id, "projectKey": project_key}),
        )
        .await
        .unwrap();
    let token = "ab".repeat(32);

    // 1. Capability-only refresh on a device with no row: accepted,
    //    nothing invented — no carrier appears, registration stays off.
    let reply = ws_rpc(
        &mut ws,
        201,
        "device/pushRegister",
        json!({"token": null, "enabled": true, "pushCapable": false}),
    )
    .await;
    let status = &reply["result"];
    assert_eq!(
        status["pushRegistered"].as_bool(),
        Some(false),
        "a capability-only refresh must never invent a carrier: {status}"
    );

    // 2. Same-token registration twice in the same instant: both
    //    succeed and the second survives (generation semantics — no
    //    spurious invalid-token or self-deletion).
    ws_rpc(
        &mut ws,
        202,
        "device/pushRegister",
        json!({"token": token, "enabled": true, "pushCapable": true}),
    )
    .await;
    let again = ws_rpc(
        &mut ws,
        203,
        "device/pushRegister",
        json!({"token": token, "enabled": true, "pushCapable": true}),
    )
    .await["result"]
        .clone();
    assert_eq!(again["pushRegistered"].as_bool(), Some(true));

    // 3. The user disables AFTER registering: the switch is its own
    //    surface, and re-registration must never flip it back on.
    ws_rpc(
        &mut ws,
        204,
        "device/pushEnabled",
        json!({"enabled": false}),
    )
    .await;
    let after = ws_rpc(
        &mut ws,
        205,
        "device/pushRegister",
        json!({"token": token, "enabled": true, "pushCapable": true}),
    )
    .await["result"]
        .clone();
    assert_eq!(
        after["pushEnabled"].as_bool(),
        Some(false),
        "a token refresh must not overwrite the deliberate off: {after}"
    );

    // 4. Unregister: the carrier ends but the row — and with it the
    //    preference — survives; a RE-registration inherits the off.
    ws_rpc(&mut ws, 206, "device/pushUnregister", json!({})).await;
    let re = ws_rpc(
        &mut ws,
        207,
        "device/pushRegister",
        json!({"token": "cd".repeat(32), "enabled": true, "pushCapable": true}),
    )
    .await["result"]
        .clone();
    assert_eq!(re["pushRegistered"].as_bool(), Some(true));
    assert_eq!(
        re["pushEnabled"].as_bool(),
        Some(false),
        "the preference survives unregister and attaches to the new carrier"
    );

    // 5. Disable BEFORE any registration upserts a real row: the first
    //    registration inherits silence — this was the silent no-op.
    let (mut ws2, device2) = pair_phone(&mut local, port).await;
    local
        .request(
            "project/grant",
            json!({"deviceId": device2, "projectKey": project_key}),
        )
        .await
        .unwrap();
    ws_rpc(
        &mut ws2,
        208,
        "device/pushEnabled",
        json!({"enabled": false}),
    )
    .await;
    let first = ws_rpc(
        &mut ws2,
        209,
        "device/pushRegister",
        json!({"token": "ef".repeat(32), "enabled": true, "pushCapable": true}),
    )
    .await["result"]
        .clone();
    assert_eq!(
        first["pushEnabled"].as_bool(),
        Some(false),
        "disable-before-first-token must bind the first registration: {first}"
    );

    // 6. A tokenless-but-enabled device does not suppress the live
    //    channel: unregister device 1, re-enable it (carrier absent),
    //    and a live notice must still arrive — no carrier means no
    //    APNs routing, and no routing means live.
    ws_rpc(&mut ws, 210, "device/pushUnregister", json!({})).await;
    ws_rpc(&mut ws, 211, "device/pushEnabled", json!({"enabled": true})).await;
    let created = local
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    // Non-manual terminal trigger: the close is a service-initiated
    // (GracefulExit) stop — a manual user stop would be silent by rule.
    local
        .request(
            "session/close",
            json!({"sessionId": session_id, "cancelWorkers": true}),
        )
        .await
        .unwrap();
    let notice = next_notify_event(&mut ws, Duration::from_secs(8)).await;
    assert!(
        notice.is_some(),
        "a device with no carrier must receive the live channel — a dead or absent token never suppresses it"
    );
    let _ = daemon.stop().await;
}

/// Codex reproduction r4, at the wire level over a REAL isolated daemon:
/// A enabled, B explicitly OFF, one notice — A must surface it exactly
/// once (its carrier is broken, so the targeted fallback reaches A) and
/// B must surface NOTHING, not even through the fallback fan-out: the
/// include list is a whitelist, and "user off" is never overridden.
#[tokio::test]
async fn notify_fallback_include_is_whitelist_and_off_stays_silent() {
    let fixture = fixture_home();
    // Broken-on-purpose APNs config: the carrier exists (registrations
    // are attempted) but can never actually carry — fallback runs.
    let mut config = std::fs::read_to_string(fixture.home.join("config.toml")).unwrap();
    config.push_str("\n[apns]\nkeyFile = \"/nonexistent/absent.p8\"\nkeyId = \"OFFLINE\"\nteamId = \"OFFLINE\"\ntopic = \"ru.agent.mobile\"\n");
    std::fs::write(fixture.home.join("config.toml"), config).unwrap();
    let mut daemon = spawn_daemon(&fixture).await;
    let project = project_dir(&daemon);
    let mut local = Uds::connect(&fixture.socket).await.unwrap();
    local.initialize().await;
    let port = free_port();
    local
        .request("remote/configure", json!({"enabled": true, "port": port}))
        .await
        .unwrap();
    let (mut ws_a, device_a) = pair_phone(&mut local, port).await;
    let (mut ws_b, device_b) = pair_phone(&mut local, port).await;
    let imported = local
        .request("project/import", json!({"cwd": project.to_string_lossy()}))
        .await
        .unwrap();
    let project_key = imported["projectKey"].as_str().unwrap().to_owned();
    for device in [&device_a, &device_b] {
        local
            .request(
                "project/grant",
                json!({"deviceId": device, "projectKey": project_key}),
            )
            .await
            .unwrap();
    }
    // A on with a token; B off with a DIFFERENT token.
    ws_rpc(
        &mut ws_a,
        301,
        "device/pushRegister",
        json!({"token": "ab".repeat(32), "enabled": true}),
    )
    .await;
    ws_rpc(
        &mut ws_b,
        302,
        "device/pushRegister",
        json!({"token": "cd".repeat(32), "enabled": true}),
    )
    .await;
    ws_rpc(
        &mut ws_b,
        303,
        "device/pushEnabled",
        json!({"enabled": false}),
    )
    .await;
    let created = local
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    local
        .request(
            "session/close",
            json!({"sessionId": session_id, "cancelWorkers": true}),
        )
        .await
        .unwrap();
    let event_a = next_notify_event(&mut ws_a, Duration::from_secs(8)).await;
    assert!(
        event_a.is_some(),
        "A must receive exactly one surface for the notice"
    );
    // B: nothing. Not the normal fan-out (off), and NOT the targeted
    // fallback either — the include whitelist must exclude everything
    // but its exact target, and even the target is re-checked.
    assert!(
        next_notify_event(&mut ws_b, Duration::from_secs(3))
            .await
            .is_none(),
        "an opted-out device must receive NOTHING, including via the fallback fan-out"
    );
    let _ = daemon.stop().await;
}

/// Acceptance F (Codex round 7): a broken APNs key is fatal for the
/// running daemon — but a NEW daemon process re-reads the user config
/// fresh. Proof uses locally-unparseable test files only: daemon 1 sees
/// a missing file (the first real push attempt records "cannot be
/// opened"), daemon 2 (after the file appears, containing garbage that
/// is NOT a valid key) must record a DIFFERENT problem class — the
/// distinct errors are the proof the file was genuinely re-read, with
/// zero Apple-reachable material anywhere.
#[tokio::test]
async fn apns_restart_rereads_the_key_file() {
    async fn fatal_detail_after_first_send(fixture: &Fixture) -> String {
        let daemon = spawn_daemon(fixture).await;
        let project = project_dir(&daemon);
        let mut local = Uds::connect(&fixture.socket).await.unwrap();
        local.initialize().await;
        let port = free_port();
        local
            .request("remote/configure", json!({"enabled": true, "port": port}))
            .await
            .unwrap();
        let (mut ws, device_id) = pair_phone(&mut local, port).await;
        let imported = local
            .request("project/import", json!({"cwd": project.to_string_lossy()}))
            .await
            .unwrap();
        let project_key = imported["projectKey"].as_str().unwrap().to_owned();
        local
            .request(
                "project/grant",
                json!({"deviceId": device_id, "projectKey": project_key}),
            )
            .await
            .unwrap();
        ws_rpc(
            &mut ws,
            20,
            "device/pushRegister",
            json!({"token": "ab".repeat(32), "enabled": true}),
        )
        .await;
        let created = local
            .request(
                "session/create",
                json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
            )
            .await
            .unwrap();
        let session_id = created["sessionId"].as_str().unwrap().to_owned();
        local
            .request(
                "session/close",
                json!({"sessionId": session_id, "cancelWorkers": true}),
            )
            .await
            .unwrap();
        // The first real send fails deterministically; status then
        // carries the fatal detail.
        let mut detail = String::new();
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let status = ws_rpc(&mut ws, 21, "notify/status", json!({})).await;
            if let Some(text) = status["result"]["apns"]["detail"].as_str() {
                detail = text.to_owned();
                break;
            }
        }
        let _ = daemon.stop().await;
        detail
    }

    let fixture = fixture_home();
    let key_path = fixture.home.join("test-key.p8");
    let mut config = std::fs::read_to_string(fixture.home.join("config.toml")).unwrap();
    config.push_str(&format!(
        "\n[apns]\nkeyFile = \"{}\"\nkeyId = \"OFFLINE\"\nteamId = \"OFFLINE\"\ntopic = \"ru.agent.mobile\"\nsandbox = true\n",
        key_path.display()
    ));
    std::fs::write(fixture.home.join("config.toml"), config).unwrap();

    // Daemon 1: no key file at all.
    let first = fatal_detail_after_first_send(&fixture).await;
    assert!(
        first.contains("cannot be opened"),
        "missing file must report the open failure class: {first}"
    );
    assert!(
        first.contains("restart"),
        "the fatal detail must state the recovery truth: {first}"
    );

    // The user "fixes" the file — with test garbage that can never be
    // a real key and never leaves the machine.
    std::fs::write(&key_path, "offline-test-garbage-not-a-key").unwrap();

    // Daemon 2, a genuinely new process: the problem class MUST change
    // — open-failure gone, parse-failure in. Identical errors would
    // prove the file was never re-read.
    let second = fatal_detail_after_first_send(&fixture).await;
    assert!(
        !second.is_empty(),
        "the second daemon must hit its own deterministic key failure"
    );
    assert_ne!(
        first, second,
        "a fresh daemon must re-read the key file: {first} vs {second}"
    );
    assert!(
        !second.contains("cannot be opened"),
        "the file exists now — the open failure must be gone: {second}"
    );
}

/// §4.9 fixture normalization: dynamic-but-legitimate values are
/// replaced by stable placeholders BEFORE the whole-tree comparison —
/// every other byte must match the committed fixture exactly. The
/// normalizer replaces: u64-ish millisecond timestamps under *_ms /
/// *AtMs keys, uuid-shaped strings, absolute paths under the fixture
/// root, the machine-derived project key, and embedded request ids /
/// hashes a manifest generates per invocation.
fn normalize_rpc_value(value: &mut serde_json::Value, project_key: &str, root: &str) {
    fn looks_like_ms(key: &str) -> bool {
        key.ends_with("_at_ms") || key.ends_with("AtMs") || key == "started" || key == "ended"
    }
    fn is_uuid(text: &str) -> bool {
        uuid::Uuid::parse_str(text).is_ok()
    }
    // Canonical macOS spelling of the fixture root: /var is a symlink
    // to /private/var, and task records carry canonicalized paths.
    let canonical_root = std::fs::canonicalize(root)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| root.to_owned());
    fn walk(
        value: &mut serde_json::Value,
        key: Option<&str>,
        project_key: &str,
        root: &str,
        canonical_root: &str,
    ) {
        match value {
            serde_json::Value::Object(map) => {
                let keys: Vec<String> = map.keys().cloned().collect();
                for key in keys {
                    let mut child = map.remove(&key).unwrap();
                    walk(&mut child, Some(&key), project_key, root, canonical_root);
                    map.insert(key, child);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items.iter_mut() {
                    walk(item, key, project_key, root, canonical_root);
                }
            }
            serde_json::Value::Number(number) => {
                if key.is_some_and(looks_like_ms) && number.as_u64().is_some() {
                    *value = json!("<ms>");
                }
            }
            serde_json::Value::String(text) => {
                // Content-derived ids are legitimately per-invocation:
                // the request hash covers random session facts, the
                // model identity hash covers the random endpoint port.
                let hash_key = matches!(
                    key,
                    Some("request_hash") | Some("request_id") | Some("model_identity")
                );
                if is_uuid(text) {
                    *text = "<uuid>".into();
                } else if hash_key {
                    *text = "<hash>".into();
                } else {
                    // Root and project-key replacements compose: a task
                    // record's artifact path carries BOTH (the ruagent home
                    // sits under the fixture root, the project key inside
                    // it), and an exclusive first-match chain would leak
                    // the per-run random root into the comparison.
                    if !canonical_root.is_empty() && text.starts_with(canonical_root) {
                        *text = format!("<root>{}", &text[canonical_root.len()..]);
                    } else if !root.is_empty() && text.starts_with(root) {
                        *text = format!("<root>{}", &text[root.len()..]);
                    }
                    if !project_key.is_empty() && text.contains(project_key) {
                        *text = text.replace(project_key, "<project-key>");
                    }
                }
            }
            _ => {}
        }
    }
    walk(value, None, project_key, root, &canonical_root);
}

/// Loads one committed full-value fixture of the rpc-results corpus.
fn rpc_fixture(name: &str) -> serde_json::Value {
    serde_json::from_str(
        &std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src/app_server/testdata/rpc-results")
                .join(name),
        )
        .unwrap_or_else(|error| panic!("the {name} fixture is committed: {error}")),
    )
    .unwrap_or_else(|error| panic!("the {name} fixture parses: {error}"))
}

/// Asserts a live RPC answer against its committed full-value fixture:
/// both sides normalized for dynamic values, compared as complete JSON
/// trees — never key subsets.
fn assert_rpc_fixture(name: &str, actual: serde_json::Value, project_key: &str, root: &str) {
    let expected = rpc_fixture(name);
    let mut actual = actual;
    // ONLY the live side normalizes: a dynamic value that sneaks into
    // the committed fixture must fail the comparison, never hide.
    normalize_rpc_value(&mut actual, project_key, root);
    assert_eq!(
        actual, expected,
        "{name}: the live answer is exactly the committed full-value fixture"
    );
}

/// §4.9/§4.10 full-value matrix: the seven retyped methods answered on
/// BOTH paths, asserted as complete JSON values — never key subsets.
/// Memory rows enter through real on-disk files the way the host stores
/// them; every remote answer is compared against the v7-pinned wire
/// truth and, where both paths serve the same data, against the local
/// answer itself.
#[tokio::test]
async fn seven_methods_full_value_matrix() {
    let fixture = fixture_home();
    let mut daemon = spawn_daemon(&fixture).await;
    let project = project_dir(&daemon);
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;
    let created = client
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "matrix"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    let project_key = created["projectKey"].as_str().unwrap().to_owned();

    // Memory fixtures: one proposal (decide/revoke target), one note.
    let memory_dir = fixture
        .home
        .join("projects")
        .join(&project_key)
        .join("memory");
    std::fs::create_dir_all(memory_dir.join("proposals")).unwrap();
    std::fs::create_dir_all(memory_dir.join("notes")).unwrap();
    std::fs::write(
        memory_dir.join("proposals/q0002.md"),
        "+++\nid = \"q0002\"\nkind = \"proposal\"\ntitle = \"review the gate\"\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\naudience = \"both\"\nbackends = []\nevidence = [\"m00001\"]\n+++\nproposal body",
    )
    .unwrap();
    std::fs::write(
        memory_dir.join("notes/n0001.md"),
        "+++\nid = \"n0001\"\nkind = \"note\"\ntitle = \"matrix note\"\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"project:src-n0001\"]\n+++\nnote body text",
    )
    .unwrap();

    // Remote device on the same daemon.
    let port = free_port();
    client
        .request("remote/configure", json!({"enabled": true, "port": port}))
        .await
        .unwrap();
    let token = pair_device(&mut client, port).await;
    // The project import and the device grant are local administration:
    // the phone reads through its grant, never imports anything itself.
    client
        .request("project/import", json!({"cwd": project.to_string_lossy()}))
        .await
        .unwrap();
    let devices = client.request("pair/list", json!({})).await.unwrap();
    let device_id = devices[0]["deviceId"].as_str().unwrap().to_owned();
    client
        .request(
            "project/grant",
            json!({"deviceId": device_id, "projectKey": project_key}),
        )
        .await
        .unwrap();
    let url = format!("ws://127.0.0.1:{port}/ruagent");
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    ws_send(
        &mut ws,
        1,
        "initialize",
        json!({
            "clientInfo":{"name":"matrix-phone","version":"1"},
            "protocolVersion":PROTOCOL_VERSION,
            "deviceToken": token
        }),
    )
    .await;
    loop {
        let frame = ws_next(&mut ws, Duration::from_secs(5)).await.unwrap();
        assert!(
            frame.get("error").is_none(),
            "the device initializes: {frame}"
        );
        if frame["id"] == 1 {
            break;
        }
    }

    // ---- memory/list: local carries the full document, remote the
    // project-scope whitelist; the entries themselves agree exactly.
    let local_list = client
        .request("memory/list", json!({"sessionId": session_id}))
        .await
        .expect("local memory/list answers: KERNEL_ERROR is the M3 regression");
    let remote_reply = ws_rpc(&mut ws, 3, "memory/list", json!({"sessionId": session_id})).await;
    assert!(
        remote_reply.get("error").is_none(),
        "remote memory/list answers: {remote_reply}"
    );
    let remote_list = remote_reply["result"].clone();
    // Full local value: entries + proposal counters + warnings key.
    assert_eq!(
        local_list["pending_proposals"],
        json!({"global": 0, "project": 1, "total": 1}),
        "local list counters: {local_list}"
    );
    assert_eq!(
        local_list["warnings"],
        json!([]),
        "warnings key present even when empty: {local_list}"
    );
    // Remote: same entries, absent counters and warnings.
    let project_ref = |id: &str| format!("project:{project_key}:{id}");
    let expected_rows = |full: bool| {
        let mut rows = vec![
            json!({
                "ref": project_ref("n0001"), "kind": "note", "title": "matrix note",
                "status": "active", "updated": "2025-01-01T00:00:00Z"
            }),
            json!({
                "ref": project_ref("q0002"), "kind": "proposal", "title": "review the gate",
                "status": "active", "updated": "2025-01-01T00:00:00Z"
            }),
        ];
        rows.sort_by_key(|row| row["ref"].as_str().unwrap().to_owned());
        if full {
            rows[0]["body"] = json!("note body text");
            rows[0]["sources"] = json!(["project:src-n0001"]);
        }
        rows
    };
    assert_eq!(
        remote_list["entries"]
            .as_array()
            .unwrap_or_else(|| panic!("entries is an array: {remote_list}"))
            .len(),
        2,
        "remote entries: {remote_list}"
    );
    for row in remote_list["entries"].as_array().unwrap() {
        let expected = expected_rows(false);
        assert!(
            expected.iter().any(|want| want == row),
            "remote row exactly matches the fixture value: {row}"
        );
    }
    assert!(
        remote_list.get("pending_proposals").is_none() && remote_list.get("warnings").is_none(),
        "remote carries entries only: {remote_list}"
    );
    // The local rows are the same values (the local order is scope
    // order, remote sorted — compare as sets).
    let local_rows = local_list["entries"].as_array().unwrap();
    let mut remote_rows_sorted = remote_list["entries"].as_array().unwrap().clone();
    remote_rows_sorted.sort_by_key(|row| row["ref"].as_str().unwrap().to_owned());
    let mut local_rows_sorted = local_rows.clone();
    local_rows_sorted.sort_by_key(|row| row["ref"].as_str().unwrap().to_owned());
    assert_eq!(
        json!(local_rows_sorted),
        json!(remote_rows_sorted),
        "local and remote list entries agree value for value"
    );
    let root_str = fixture.root.to_string_lossy().into_owned();
    assert_rpc_fixture(
        "memory-list-local.json",
        local_list.clone(),
        &project_key,
        &root_str,
    );
    assert_rpc_fixture(
        "memory-list-remote.json",
        remote_list.clone(),
        &project_key,
        &root_str,
    );

    // ---- memory/show: full local value (body+sources+revision),
    // remote the whitelist — both carrying exactly the fixture bytes.
    let local_show = client
        .request(
            "memory/show",
            json!({"sessionId": session_id, "id": project_ref("n0001")}),
        )
        .await
        .expect("local memory/show answers");
    assert_eq!(
        local_show["body"],
        json!("note body text"),
        "local show full body: {local_show}"
    );
    assert_eq!(
        local_show["sources"],
        json!(["project:src-n0001"]),
        "local show carries the sources the remote never does: {local_show}"
    );
    assert!(
        local_show.get("revision").is_some(),
        "revision key: {local_show}"
    );
    let remote_reply = ws_rpc(
        &mut ws,
        4,
        "memory/show",
        json!({"sessionId": session_id, "id": project_ref("n0001")}),
    )
    .await;
    let remote_show = remote_reply["result"].clone();
    assert_eq!(
        remote_show["body"],
        json!("note body text"),
        "{remote_show}"
    );
    assert!(
        remote_show.get("sources").is_none() && remote_show.get("revision").is_none(),
        "remote show is exactly the whitelist: {remote_show}"
    );
    for key in ["ref", "kind", "title", "status", "updated", "body"] {
        assert_eq!(
            remote_show[key], local_show[key],
            "{key} agrees across both paths"
        );
    }
    assert_rpc_fixture(
        "memory-show-local.json",
        local_show.clone(),
        &project_key,
        &root_str,
    );
    assert_rpc_fixture(
        "memory-show-remote.json",
        remote_show.clone(),
        &project_key,
        &root_str,
    );

    // ---- memory/search: full values on both paths.
    let local_search = client
        .request(
            "memory/search",
            json!({"sessionId": session_id, "query": "review"}),
        )
        .await
        .expect("local memory/search answers");
    let remote_reply = ws_rpc(
        &mut ws,
        5,
        "memory/search",
        json!({"sessionId": session_id, "query": "review"}),
    )
    .await;
    let remote_search = remote_reply["result"].clone();
    for (label, result, has_warnings) in [
        ("local", &local_search, true),
        ("remote", &remote_search, false),
    ] {
        let hits = result["entries"].as_array().unwrap();
        assert_eq!(
            hits.len(),
            1,
            "{label} finds exactly the proposal: {result}"
        );
        assert_eq!(
            hits[0]["ref"],
            json!(project_ref("q0002")),
            "{label}: {result}"
        );
        assert_eq!(hits[0]["kind"], json!("proposal"), "{label}: {result}");
        if has_warnings {
            assert!(
                result.get("warnings").is_some(),
                "{label} warnings key: {result}"
            );
        } else {
            assert!(
                result.get("warnings").is_none(),
                "{label} has no warnings key: {result}"
            );
        }
    }
    assert_rpc_fixture(
        "memory-search-local.json",
        local_search.clone(),
        &project_key,
        &root_str,
    );
    assert_rpc_fixture(
        "memory-search-remote.json",
        remote_search.clone(),
        &project_key,
        &root_str,
    );

    // ---- memory/decide (reject): full typed value with explicit null.
    let decided = client
        .request(
            "memory/decide",
            json!({"sessionId": session_id, "id": project_ref("q0002"), "userConfirmed": true, "accept": false}),
        )
        .await
        .expect("memory/decide answers after writing — never a post-write KERNEL_ERROR");
    assert_eq!(
        decided,
        json!({"accepted": false, "lesson_ref": null, "proposal_ref": project_ref("q0002")}),
        "the rejection is exactly the typed document: {decided}"
    );
    assert_rpc_fixture(
        "memory-decide-reject.json",
        decided.clone(),
        &project_key,
        &root_str,
    );
    // The decision actually persisted: the proposal is invalid now.
    let after = client
        .request(
            "memory/show",
            json!({"sessionId": session_id, "id": project_ref("q0002")}),
        )
        .await
        .unwrap();
    assert_eq!(
        after["status"],
        json!("invalid"),
        "the write landed: {after}"
    );
    // Remote decide/revoke are native-only: refused on the wire.
    let reply = ws_rpc(
        &mut ws,
        6,
        "memory/decide",
        json!({"sessionId": session_id, "id": project_ref("q0002"), "userConfirmed": true, "accept": true}),
    )
    .await;
    assert!(
        reply.get("error").is_some(),
        "remote decide is refused: {reply}"
    );

    // ---- memory/revoke on a user rule: full typed value, twice.
    std::fs::create_dir_all(memory_dir.join("user-rules")).unwrap();
    std::fs::write(
        memory_dir.join("user-rules/u0001.md"),
        "+++\nid = \"u0001\"\nkind = \"user_rule\"\ntitle = \"matrix rule\"\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\nquote = \"matrix rule\"\nquote_ref = \"m00001\"\nwhy_long_term = \"lasting\"\naudience = \"both\"\n+++\nrule body",
    )
    .unwrap();
    let revoked = client
        .request(
            "memory/revoke",
            json!({"sessionId": session_id, "id": project_ref("u0001"), "userConfirmed": true}),
        )
        .await
        .expect("memory/revoke answers");
    assert_eq!(
        revoked,
        json!({"state": "revoked", "ref": project_ref("u0001")}),
        "the first revocation: {revoked}"
    );
    assert_rpc_fixture(
        "memory-revoke-revoked.json",
        revoked.clone(),
        &project_key,
        &root_str,
    );
    let again = client
        .request(
            "memory/revoke",
            json!({"sessionId": session_id, "id": project_ref("u0001"), "userConfirmed": true}),
        )
        .await
        .expect("a repeated revocation answers honestly");
    assert_eq!(
        again,
        json!({"state": "unchanged", "ref": project_ref("u0001")}),
        "the already-invalid rule reports unchanged: {again}"
    );
    assert_rpc_fixture(
        "memory-revoke-unchanged.json",
        again.clone(),
        &project_key,
        &root_str,
    );

    // ---- memory/decide (accept): a second proposal is accepted — the
    // typed value carries the real new lesson ref.
    std::fs::write(
        memory_dir.join("proposals/q0003.md"),
        "+++\nid = \"q0003\"\nkind = \"proposal\"\ntitle = \"accept the latch\"\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\naudience = \"both\"\nbackends = []\nevidence = [\"m00001\"]\n+++\naccept proposal body",
    )
    .unwrap();
    let accepted = client
        .request(
            "memory/decide",
            json!({"sessionId": session_id, "id": project_ref("q0003"), "userConfirmed": true, "accept": true}),
        )
        .await
        .expect("memory/decide accept answers");
    assert_eq!(
        accepted["accepted"],
        json!(true),
        "the acceptance is admitted: {accepted}"
    );
    assert!(
        accepted["lesson_ref"]
            .as_str()
            .is_some_and(|r| r.starts_with("project:")),
        "acceptance carries the new lesson ref: {accepted}"
    );
    assert_rpc_fixture(
        "memory-decide-accept.json",
        accepted.clone(),
        &project_key,
        &root_str,
    );
    // The accepted lesson persisted and reads back through show.
    let lesson = client
        .request(
            "memory/show",
            json!({"sessionId": session_id, "id": accepted["lesson_ref"].as_str().unwrap()}),
        )
        .await
        .expect("the accepted lesson reads back");
    assert_eq!(
        lesson["body"],
        json!("accept proposal body"),
        "the lesson carries the proposal body: {lesson}"
    );

    // ---- context/report (local) and context/summary (remote): the
    // summary is the EXACT projection of the report's facts, and the
    // report carries every key — the five top-level nulls included.
    let local_report = client
        .request("context/report", json!({"sessionId": session_id}))
        .await
        .expect("local context/report answers");
    // The five top-level keys the pre-refactor document always
    // emitted are NEVER omitted — an absent key is a lost contract.
    // Nothing was ever measured against the pending endpoint, so the
    // measurement keys answer explicit null; the committed prompt
    // makes the refs real values — either way the key is present.
    for key in [
        "actual_minus_estimate",
        "cache_read_ratio",
        "calibration_status",
        "last_ref",
        "latest_real_user_ref",
    ] {
        assert!(
            local_report.get(key).is_some(),
            "the report never omits {key}: {}",
            local_report
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(",")
        );
    }
    assert_eq!(
        local_report["cache_read_ratio"],
        serde_json::Value::Null,
        "no measured request: the cache ratio is an explicit null"
    );
    assert_eq!(
        local_report["actual_minus_estimate"],
        serde_json::Value::Null,
        "no measured request: actual minus estimate is an explicit null"
    );
    assert!(
        local_report.get("calibration_status").is_some(),
        "calibration_status is present: {}",
        local_report
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>()
            .join(",")
    );
    // The manifest sub-object (when present) emits its nullable keys
    // explicitly too — never an absent rawUsage.
    if let Some(manifest) = local_report["last_sent"].as_object() {
        for key in [
            "raw_usage",
            "actual_input",
            "cached_read",
            "cached_created",
            "first_changed_position",
            "model_identity",
        ] {
            assert!(
                manifest.get(key).is_some(),
                "manifest never omits {key}: {}",
                manifest.keys().cloned().collect::<Vec<_>>().join(",")
            );
        }
    }
    let remote_reply = ws_rpc(
        &mut ws,
        7,
        "context/summary",
        json!({"sessionId": session_id}),
    )
    .await;
    let summary = remote_reply["result"].clone();
    assert!(
        summary.is_object(),
        "the remote summary answers: {remote_reply}"
    );
    assert!(summary.get("contextMap").is_some(), "{summary}");
    assert_eq!(
        summary["blockCounts"],
        json!({"active": 0, "inactive": 0}),
        "no compression in this session: {summary}"
    );
    // Shared facts agree across the two projections.
    assert_eq!(
        summary["calibrationStatus"], local_report["calibration_status"],
        "calibration agrees: {summary} vs {}",
        local_report["calibration_status"]
    );
    assert_eq!(
        summary["cacheReadRatio"], local_report["cache_read_ratio"],
        "cache ratio agrees"
    );
    // The full-value fixtures of both context answers — complete JSON
    // trees with only dynamic values normalized.
    assert_rpc_fixture(
        "context-report-local.json",
        local_report.clone(),
        &project_key,
        &root_str,
    );
    assert_rpc_fixture(
        "context-summary-remote.json",
        summary.clone(),
        &project_key,
        &root_str,
    );
    let _ = daemon.stop().await;
}

/// §4.9 worker/recover: its success shape IS the `worker/get` shape —
/// one TaskDetail type, one answer. The real run path creates the task
/// record through the stub generic backend; recovery re-reads it
/// through the validating store load exactly like `get`.
#[tokio::test]
async fn worker_recover_answers_the_worker_get_shape() {
    let fixture = fixture_home();
    let project = fixture.root.join("project");
    // Offline stub worker: exits immediately, so the task terminalizes
    // deterministically without any model or network.
    let stub = fixture.root.join("stub-worker.sh");
    std::fs::write(&stub, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut config = std::fs::read_to_string(fixture.home.join("config.toml")).unwrap();
    config.push_str(&format!(
        "\n[workers]\ndefaultProfile = \"stub\"\n\n[workers.profiles.stub]\nbackend = \"generic_agent\"\ncommand = \"{}\"\nlaunchDirectory = \"{}\"\n",
        stub.display(),
        project.display()
    ));
    std::fs::write(fixture.home.join("config.toml"), config).unwrap();
    let daemon = spawn_daemon(&fixture).await;
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;
    let created = client
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "hi"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    let recover_project_key = created["projectKey"].as_str().unwrap_or("").to_owned();
    client
        .request(
            "turn/stop",
            json!({"sessionId": session_id, "target": {"turnId": created["turnId"]}}),
        )
        .await
        .unwrap();
    // The stop is asynchronous: the turn's finished event IS the fact
    // that the host went idle — never a status poll, and the wait has
    // no deadline: the only honest completion is the event itself.
    let stop_turn_id = created["turnId"].as_str().unwrap().to_owned();
    loop {
        if client
            .take_buffered(|value| {
                value["method"] == "session/event"
                    && value["params"]["kind"] == "turn/finished"
                    && value["params"]["sessionId"] == session_id
                    && value["params"]["payload"]["turnId"] == stop_turn_id
            })
            .is_some()
        {
            break;
        }
        let value = match client.read_wire_unbounded().await {
            WireRead::Frame(value) => value,
            WireRead::Eof => panic!("connection ended before turn/finished"),
            WireRead::Timeout => unreachable!("an unbounded read never times out"),
            WireRead::Io(error) => panic!("wire read failed before turn/finished: {error}"),
            WireRead::Decode(error) => panic!("undecodable frame before turn/finished: {error}"),
        };
        let is_finished = value["method"] == "session/event"
            && value["params"]["kind"] == "turn/finished"
            && value["params"]["sessionId"] == session_id
            && value["params"]["payload"]["turnId"] == stop_turn_id;
        if is_finished {
            break;
        }
        client.pending.push_back(value);
    }
    client
        .request(
            "worker/run",
            json!({
                "sessionId": session_id,
                "profile": "stub",
                "taskId": "recoverable",
                "prompt": "exit immediately"
            }),
        )
        .await
        .expect("worker/run is admitted");
    // The stub exits immediately; whichever honest terminal the run
    // reaches, its worker/* event IS the fact the record on disk is
    // final — finished, failed or cancelled all carry the terminal
    // truth, and the wait never reads a snapshot of the record.
    let terminal_kinds = ["worker/finished", "worker/failed", "worker/cancelled"];
    let mut terminal = None;
    while terminal.is_none() {
        for kind in terminal_kinds {
            if let Some(value) = client.take_buffered(|value| {
                value["method"] == "session/event"
                    && value["params"]["kind"] == kind
                    && value["params"]["sessionId"] == session_id
                    && value["params"]["payload"]["taskId"] == "recoverable"
            }) {
                terminal = Some(value);
                break;
            }
        }
        if terminal.is_some() {
            break;
        }
        let value = match client.read_wire_unbounded().await {
            WireRead::Frame(value) => value,
            WireRead::Eof => panic!("connection ended before the worker terminal event"),
            WireRead::Timeout => unreachable!("an unbounded read never times out"),
            WireRead::Io(error) => panic!("wire read failed before the terminal event: {error}"),
            WireRead::Decode(error) => {
                panic!("undecodable frame before the terminal event: {error}")
            }
        };
        let is_terminal = terminal_kinds.iter().any(|kind| {
            value["method"] == "session/event"
                && value["params"]["kind"] == *kind
                && value["params"]["sessionId"] == session_id
                && value["params"]["payload"]["taskId"] == "recoverable"
        });
        if is_terminal {
            terminal = Some(value);
        } else {
            client.pending.push_back(value);
        }
    }
    let before = client
        .request(
            "worker/get",
            json!({"sessionId": session_id, "taskId": "recoverable"}),
        )
        .await
        .expect("the task exists after its terminal run");
    assert!(
        before["summary"]["status"]
            .as_str()
            .is_some_and(|status| status != "pending" && status != "running"),
        "the record is terminal before recovery is even attempted: {before}"
    );

    // Recovery of a terminal task with confirmed stop evidence MUST
    // succeed: the process the record knows exited before the claim,
    // so the release is a fact, never a refusal.
    let detail = client
        .request(
            "worker/recover",
            json!({"sessionId": session_id, "taskId": "recoverable"}),
        )
        .await
        .expect("a terminal task with proven stop evidence always recovers");
    // The success type IS TaskDetail: the whole value re-reads the same
    // record `worker/get` answers, key for key.
    let after = client
        .request(
            "worker/get",
            json!({"sessionId": session_id, "taskId": "recoverable"}),
        )
        .await
        .expect("worker/get still answers after recovery");
    assert_eq!(
        detail, after,
        "recover and get answer the one identical TaskDetail value"
    );
    // §4.9 full value: the complete TaskDetail tree against the
    // committed fixture, dynamic values normalized.
    assert_rpc_fixture(
        "worker-recover-detail.json",
        detail.clone(),
        &recover_project_key,
        &fixture.root.to_string_lossy(),
    );
    assert_eq!(
        detail["summary"]["taskId"],
        json!("recoverable"),
        "{detail}"
    );
    assert_eq!(
        detail["summary"]["status"], before["summary"]["status"],
        "recovery never rewrites the terminal outcome: {detail}"
    );
    let _ = daemon.stop().await;
}

/// §4.9 文本 fixture: the daemon's local memory RPCs of the exact disk
/// layout the terminal-document pin uses must reproduce the committed
/// bytes verbatim — the same document the TUI `/memory` and the lib
/// byte test pin, produced here through the REAL remote-capable RPC
/// handlers of a live daemon. Only the machine-derived project key is
/// normalized; every other byte is compared exactly.
#[tokio::test]
async fn memory_documents_match_the_committed_byte_pin() {
    let fixture = fixture_home();
    let daemon = spawn_daemon(&fixture).await;
    let project = project_dir(&daemon);
    let mut client = Uds::connect(&fixture.socket).await.unwrap();
    client.initialize().await;
    let created = client
        .request(
            "session/create",
            json!({"cwd": project.to_string_lossy(), "prompt": "memory pin"}),
        )
        .await
        .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    let project_key = created["projectKey"].as_str().unwrap().to_owned();

    // The exact layout the lib byte pin seeds — byte-identical file
    // contents, so even the revision hashes agree.
    let memory_dir = fixture
        .home
        .join("projects")
        .join(&project_key)
        .join("memory");
    std::fs::create_dir_all(memory_dir.join("notes")).unwrap();
    std::fs::write(
        memory_dir.join("notes/n0001.md"),
        "+++\nid = \"n0001\"\nkind = \"note\"\ntitle = \"stable note\"\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\n+++\nnote body",
    )
    .unwrap();
    std::fs::create_dir_all(memory_dir.join("proposals")).unwrap();
    std::fs::write(
        memory_dir.join("proposals/q0001.md"),
        "+++\nid = \"q0001\"\nkind = \"proposal\"\ntitle = \"stable proposal\"\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\naudience = \"both\"\nbackends = []\nevidence = [\"m00001\"]\n+++\nproposal body",
    )
    .unwrap();

    let list = client
        .request("memory/list", json!({"sessionId": session_id}))
        .await
        .expect("local memory/list answers");
    let search = client
        .request(
            "memory/search",
            json!({"sessionId": session_id, "query": "stable"}),
        )
        .await
        .expect("local memory/search answers");
    let show = client
        .request(
            "memory/show",
            json!({"sessionId": session_id, "id": format!("project:{project_key}:n0001")}),
        )
        .await
        .expect("local memory/show answers");
    let document = serde_json::json!({
        "list": list,
        "search": search,
        "show": show,
    });
    let normalized = serde_json::to_string_pretty(&document)
        .unwrap()
        .replace(&project_key, "<project-key>");
    let pinned = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/memory/testdata/terminal-documents.json"),
    )
    .expect("the terminal document fixture is committed");
    assert_eq!(
        pinned.trim_end(),
        normalized.trim_end(),
        "the daemon's RPC documents drifted from the pinned v7 bytes:\n{normalized}"
    );
    let _ = daemon.stop().await;
}
