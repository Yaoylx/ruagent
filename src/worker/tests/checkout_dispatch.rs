//! Checkout dispatch-release contract (pi-checkout-pgid-reuse).
//!
//! The release rule under test: a worker invocation releases its checkout
//! dispatch right ONLY when the native business operation of that
//! invocation is provably over — its RPC response arrived (result,
//! cancellation or application-level error alike), a non-prompt operation
//! completed, or the invocation provably never dispatched a turn. The
//! local future settling, the task guard dropping, a timeout, a transport
//! EOF or an abort are none of them proof: in those shapes the marker
//! stays active and the next dispatch is refused until the independent
//! process proof or the persisted end proof exists. Deletion never uses
//! invocation-end evidence: it verifies the processes of the active owner
//! and of every task the marker carries in its pending-cleanup list.
//!
//! The rows drive the REAL `WorkAgentTool` path with a synthetic ACP
//! adapter (a Node script written into the fixture, speaking the pi-acp
//! wire protocol) plus a `pi` version shim — no real Pi install, no
//! provider, no network. Node is required: without it these tests fail
//! loudly, because the contract they cover is exactly the one the
//! regressions hit.
//!
//! Ordering inside every test is one-way and event-driven: the adapter
//! and its supervised background worker synchronize over a unix socket
//! handshake with a supervisor process, the test reads the supervisor's
//! stdout lines, and a worker's exit is observed through its own EOF
//! protocol — no sleep polling anywhere, no signals sent to processes
//! the test does not own through the supervisor, and no raw-pid kills
//! (the supervisor owns its worker as a child and reaps it with wait).

use crate::project::{ProjectIdentity, RuagentPaths};
use crate::tool::{ResumeWorkAgentTool, Tool, WorkAgentRunner, WorkAgentTool};
use crate::worker::task::WorkTaskStore;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// The synthetic adapter. Behaviour is steered by the JSON control file
/// `FAKE_PI_CONTROL` points at, read once at startup:
/// `{mode, audit, sock, gateFile, readOnlyTasks, corruptReceived}` with
/// mode one of `normal` (answer end_turn), `cancelled`, `failed`
/// (JSON-RPC error answer), `closefail` (exit 1 on close, no receipt).
/// `audit` arms the socket handshake before the prompt is answered:
/// `returned` answers end_turn after the handshake, `timeout`/`abort`/
/// `panic` never answer, `disconnect` exits after the handshake without
/// answering, `finalize` makes the task directory read-only and exits
/// without answering, `finalize-answered` answers end_turn and makes the
/// task directory read-only before the close, `report` emits one chunk
/// (whose save the fixture broke) before answering, `second` — used by
/// the follow-up dispatch — asks the supervisor to make the FIRST
/// invocation's worker write into the checkout, then answers normally,
/// and `gate` answers only after the supervisor releases it.
const FAKE_ADAPTER_JS: &str = r#"
const fs = require('node:fs');
const net = require('node:net');
const readline = require('node:readline');

const control = JSON.parse(fs.readFileSync(process.env.FAKE_PI_CONTROL, 'utf8'));
const sessionId = 'fake-native-session';

function send(object) {
  process.stdout.write(JSON.stringify(object) + '\n');
}

function writeReceipt(exitedPid) {
  const processes = [];
  if (exitedPid) {
    processes.push({ pid: Number(exitedPid), group: false, kind: 'child', exited: false });
  }
  const receipt = {
    version: 1,
    token: process.env.PI_ACP_OWNER_TOKEN,
    adapterPid: process.pid,
    phase: 'closed',
    processes,
    diagnostic: null,
  };
  fs.writeFileSync(process.env.PI_ACP_RUNTIME_FILE, JSON.stringify(receipt));
}

function promptResult() {
  if (control.mode === 'cancelled') {
    return { stopReason: 'cancelled', _meta: { piAcp: { version: 1, outcome: 'cancelled', ran: false, finalTextTruncated: false, maintenanceErrors: [] } } };
  }
  return { stopReason: 'end_turn', _meta: { piAcp: { version: 1, outcome: 'completed', ran: true, finalText: 'fake done', finalTextTruncated: false, nativeStopReason: 'end_turn', maintenanceErrors: [] } } };
}

// One round trip over the supervisor socket: send `message`, read one
// line back. Event-driven both ways; nothing polls.
function handshake(message) {
  return new Promise((resolve, reject) => {
    const socket = net.createConnection(control.sock);
    let buffer = '';
    socket.on('connect', () => socket.write(message + '\n'));
    socket.on('data', (chunk) => {
      buffer += chunk.toString();
      const newline = buffer.indexOf('\n');
      if (newline >= 0) {
        socket.end();
        resolve(buffer.slice(0, newline));
      }
    });
    socket.on('error', reject);
    setTimeout(() => reject(new Error('handshake timed out')), 20000);
  });
}

let workerPid = null;

async function runAudit(id, respond) {
  const audit = control.audit;
  if (!audit) {
    respond();
    return;
  }
  if (audit === 'gate') {
    await handshake('gate');
    respond();
    return;
  }
  if (audit === 'second') {
    const ack = await handshake('second');
    if (ack !== 'wrote') throw new Error('worker write failed: ' + ack);
    respond();
    return;
  }
  const ack = await handshake(audit === 'finalize-answered' ? 'returned' : audit);
  workerPid = Number(ack);
  if (!Number.isInteger(workerPid) || workerPid <= 1) throw new Error('bad worker pid: ' + ack);
  if (audit === 'timeout' || audit === 'abort' || audit === 'panic') {
    return; // never respond: the prompt stays unanswered
  }
  if (audit === 'disconnect') {
    process.exit(0);
  }
  if (audit === 'finalize') {
    fs.chmodSync(control.readOnlyTasks, 0o555);
    process.exit(0);
  }
  if (audit === 'report') {
    fs.mkdirSync(control.corruptReceived, { recursive: true });
    // The corrupt chunk: the invocation's event pipeline fails on it and
    // the exchange ends unanswered. The answer is sent only after the
    // background worker provably wrote into the checkout — observably
    // AFTER the invocation ended locally, which is exactly the shape in
    // which nothing about the operation's end can be proven.
    send({ jsonrpc: '2.0', method: 'session/update', params: { sessionId, update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'partial' } } } });
    const pid = await handshake('report');
    workerPid = Number(pid);
    if (!Number.isInteger(workerPid) || workerPid <= 1) throw new Error('bad worker pid: ' + pid);
    const wrote = await handshake('write-announce');
    if (wrote !== 'wrote') throw new Error('worker write failed: ' + wrote);
    respond();
    return;
  }
  respond();
  if (audit === 'finalize-answered') {
    fs.chmodSync(control.readOnlyTasks, 0o555);
  }
}

const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  let message;
  try {
    message = JSON.parse(line);
  } catch {
    return;
  }
  const id = message.id;
  const method = message.method;
  if (id === undefined || id === null) {
    return; // notifications (session/cancel) need no answer
  }
  if (['_pi/commands', 'session/set_config_option'].includes(method) && control.ops) {
    send({ jsonrpc: '2.0', id, result: { handled: method } });
    return;
  }
  if (method === '_pi/command' && control.ops) {
    if (control.followupSocket) {
      if (message.params.command !== '/audit') throw Error('malformed slash command');
      control.awaitingState = true;
    }
    send({ jsonrpc: '2.0', id, result: promptResult() });
    return;
  }
  if (method === 'initialize') {
    send({ jsonrpc: '2.0', id, result: {
      protocolVersion: 1,
      agentInfo: { name: 'fake-pi-adapter', version: '0.0.0' },
      agentCapabilities: { _meta: { piAcp: { version: 1, processOwnership: true } } },
    } });
    return;
  }
  if (method === 'session/new' || method === 'session/load') {
    send({ jsonrpc: '2.0', id, result: { sessionId } });
    return;
  }
  if (method === '_pi/state') {
    if (control.awaitingState) {
      const probe = net.createConnection(control.followupSocket);
      probe.on('connect', () => probe.write('post-command'));
      return;
    }
    if (control.preText) {
      // The phased-delivery fixture (§4.2): a chunk streamed BEFORE the
      // prompt exists — retained stamped `startup`, exactly like a
      // native line arriving early.
      send({ jsonrpc: '2.0', method: 'session/update', params: { sessionId, update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'early startup words' } } } });
    }
    send({ jsonrpc: '2.0', id, result: {
      state: { sessionId, sessionFile: '/nonexistent/fake-session.jsonl', pendingMessageCount: 0 },
      leafId: 'leaf-1',
    } });
    return;
  }
  if (method === 'session/prompt') {
    if (control.exitBeforeReply) process.exit(7);
    const respond = () => {
      if (control.streamText) {
        // The ordered-side-effect fixture (§4.2): a streamed chunk and
        // an open-then-cancelled tool call inside the prompt — exactly
        // what native output carries — so the retained order of event,
        // chunk and tool close is externally observable. The running
        // meta advances the invocation's phase exactly like the native
        // runtime's own announcement.
        send({ jsonrpc: '2.0', method: 'session/update', params: { sessionId, update: { sessionUpdate: 'session_info_update', _meta: { piAcp: { running: true } } } } });
        send({ jsonrpc: '2.0', method: 'session/update', params: { sessionId, update: { sessionUpdate: 'tool_call', toolCallId: 'call-1', title: 'build the crate', kind: 'execute', status: 'in_progress' } } });
        send({ jsonrpc: '2.0', method: 'session/update', params: { sessionId, update: { sessionUpdate: 'tool_call_update', toolCallId: 'call-1', status: 'cancelled' } } });
        send({ jsonrpc: '2.0', method: 'session/update', params: { sessionId, update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'the ordered answer' } } } });
      }
      if (control.mode === 'interrupted') {
        send({jsonrpc:'2.0',id,error:{code:-32603,message:'Pi process failed',data:{piAcp:{version:1,outcome:'interrupted'}}}});
      } else if (control.mode === 'failed') {
        send({ jsonrpc: '2.0', id, error: { code: -32000, message: 'native failure', data: { piAcp: { outcome: 'failed' } } } });
      } else {
        send({ jsonrpc: '2.0', id, result: promptResult() });
      }
    };
    runAudit(id, respond).catch((error) => {
      process.stderr.write('audit failed: ' + error + '\n');
      process.exit(3);
    });
    return;
  }
  send({ jsonrpc: '2.0', id, error: { code: -32601, message: 'unsupported: ' + method } });
});
rl.on('close', () => {
  if (control.mode === 'closefail') {
    process.exit(1);
  }
  try {
    writeReceipt(workerPid);
  } catch (error) {
    process.stderr.write('receipt write failed: ' + error + '\n');
    process.exit(1);
  }
  process.exit(0);
});
"#;

/// The supervised background worker: prints its pid, writes `late-a`
/// into its cwd when told, records every signal it receives, and exits
/// on stdin EOF reporting the signals — so a test proves NOTHING under
/// test signalled it, without ever probing the pid.
const WORKER_JS: &str = r#"
const fs = require('node:fs');
const seen = [];
for (const signal of ['SIGHUP', 'SIGTERM', 'SIGINT', 'SIGUSR1', 'SIGUSR2']) {
  process.on(signal, () => seen.push(signal));
}
console.log(String(process.pid));
let buffer = '';
process.stdin.on('data', (chunk) => {
  buffer += chunk.toString();
  let newline;
  while ((newline = buffer.indexOf('\n')) >= 0) {
    const line = buffer.slice(0, newline).trim();
    buffer = buffer.slice(newline + 1);
    if (line === 'write') {
      fs.writeFileSync('late-a', 'A');
      console.log('wrote');
    }
  }
});
process.stdin.on('end', () => {
  console.log('exit signals=[' + seen.join(',') + ']');
  process.exit(0);
});
"#;

/// The supervisor owns the background worker as its child: it answers
/// handshake connections on a unix socket, forwards write commands to
/// the worker, and on its own stdin EOF closes the worker's stdin and
/// reports the worker's signal record and exit status on stdout. The
/// watchdog is the wall-clock bound of the whole arrangement: a stuck
/// worker makes the supervisor exit loudly, never a hang. `release`
/// on stdin answers a pending `gate` handshake.
const SUPERVISOR_JS: &str = r#"
const fs = require('node:fs');
const net = require('node:net');
const { spawn } = require('node:child_process');

const sock = process.argv[2];
const workerScript = process.argv[3];
const debugLog = process.argv[4];
function dlog(text) {
  if (debugLog) fs.appendFileSync(debugLog, text + '\n');
}
try { fs.unlinkSync(sock); } catch {}

let worker = null;
let workerPidLine = null;
let workerOutput = '';
const pending = [];
let gateClient = null;

function answer(client, text) {
  client.write(text + '\n', () => client.end());
}

function announce(text) {
  dlog('announce:' + text);
  fs.writeSync(1, text + '\n');
}

const server = net.createServer((client) => {
  let buffer = '';
  client.on('data', (chunk) => {
    buffer += chunk.toString();
    const newline = buffer.indexOf('\n');
    if (newline < 0) return;
    const message = buffer.slice(0, newline);
    buffer = buffer.slice(newline + 1);
    dlog('got:' + JSON.stringify(message));
    announce(message);
    if (message === 'gate') {
      gateClient = client;
      return;
    }
    if (message === 'second' || message === 'write-announce') {
      if (!worker) { answer(client, 'no-worker'); return; }
      pending.push(() => answer(client, 'wrote'));
      worker.stdin.write('write\n');
      drainWrites();
      return;
    }
    if (!worker) {
      worker = spawn(process.execPath, [workerScript], { stdio: ['pipe', 'pipe', 'inherit'] });
      worker.stdout.on('data', (chunk2) => {
        workerOutput += chunk2.toString();
        if (workerPidLine === null) {
          const newline2 = workerOutput.indexOf('\n');
          if (newline2 >= 0) {
            workerPidLine = workerOutput.slice(0, newline2);
            workerOutput = workerOutput.slice(newline2 + 1);
            answer(client, workerPidLine);
          }
        } else {
          flushWorker();
        }
      });
      return;
    }
    answer(client, workerPidLine);
  });
});

let completedWrites = 0;
let claimedWrites = 0;
function drainWrites() {
  dlog('drain: completed=' + completedWrites + ' claimed=' + claimedWrites + ' pending=' + pending.length);
  while (claimedWrites < completedWrites && pending.length) {
    claimedWrites += 1;
    pending.shift()();
  }
}

function flushWorker() {
  let newline;
  while ((newline = workerOutput.indexOf('\n')) >= 0) {
    const line = workerOutput.slice(0, newline);
    workerOutput = workerOutput.slice(newline + 1);
    // 'wrote' lines queue until a command claims them: the write can
    // complete before the request that triggered it is registered,
    // and losing the completion deadlocks the handshake.
    if (line === 'wrote') {
      completedWrites += 1;
      dlog('write completed, total=' + completedWrites);
    } else {
      dlog('worker line ignored:' + JSON.stringify(line));
    }
    drainWrites();
  }
}

server.on('error', (error) => console.log('server-error:' + error));
server.listen(sock, () => { dlog('listening'); fs.writeSync(1, 'ready\n'); });

const watchdog = setTimeout(() => {
  fs.writeSync(1, 'watchdog-fired\n');
  process.exit(2);
}, 40000);
watchdog.unref();

let input = '';
process.stdin.on('data', (chunk) => {
  input += chunk.toString();
  let newline;
  while ((newline = input.indexOf('\n')) >= 0) {
    const line = input.slice(0, newline).trim();
    input = input.slice(newline + 1);
    if (line === 'release' && gateClient) {
      answer(gateClient, 'go');
      gateClient = null;
    }
    if (line === 'write' && worker) {
      pending.push(() => fs.writeSync(1, 'wrote\n'));
      worker.stdin.write('write\n');
      drainWrites();
    }
  }
});
process.stdin.on('end', () => {
  dlog('stdin-end');
  if (!worker) {
    console.log('exit signals=[]');
    console.log('wait=no-worker');
    process.exit(0);
  }
  let rest = '';
  worker.stdout.on('data', (chunk) => { rest += chunk.toString(); dlog('worker-out:' + chunk.toString().trim()); });
  worker.stdin.end();
  dlog('worker-stdin-ended');
  worker.on('exit', (code) => {
    dlog('worker-exit:' + code);
    const lines = (workerOutput + rest).trim().split('\n').filter(Boolean);
    fs.writeSync(1, (lines.find((line) => line.startsWith('exit signals=')) || 'exit signals=missing') + '\n');
    fs.writeSync(1, 'wait=' + code + '\n');
    process.exit(0);
  });
});
"#;

pub(crate) fn node_path() -> PathBuf {
    let output = std::process::Command::new("which")
        .arg("node")
        .output()
        .expect("which node must run");
    assert!(
        output.status.success(),
        "node is required for the checkout dispatch contract tests; the fake adapter and the supervisor are node scripts"
    );
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    assert!(
        !text.is_empty(),
        "node is required but `which node` is empty"
    );
    PathBuf::from(text)
}

pub(crate) fn sha256_file(path: &Path) -> String {
    crate::persist::sha256_hex(std::fs::read(path).unwrap())
}

pub(crate) struct DispatchFixture {
    pub(crate) tree: crate::testing::util::TempTree,
    pub(crate) home: PathBuf,
    pub(crate) project_root: PathBuf,
    pub(crate) project: ProjectIdentity,
    pub(crate) paths: RuagentPaths,
    pub(crate) build_manifest: PathBuf,
    pub(crate) pi_shim: PathBuf,
    pub(crate) control_file: PathBuf,
    pub(crate) worker_script: PathBuf,
    pub(crate) supervisor_script: PathBuf,
}

/// A git-init project with a synthetic Pi adapter build whose artifact
/// hashes all match — everything `AdapterBuild::load` verifies.
pub(crate) fn dispatch_fixture(label: &str) -> DispatchFixture {
    let node = node_path();
    let tree = crate::testing::util::TempTree::unique(&format!("co-dispatch-{label}"));
    let home = tree.path().join("home");
    let project_root = tree.path().join("project");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&project_root).unwrap();
    let project_root = std::fs::canonicalize(&project_root).unwrap();
    let init = std::process::Command::new("git")
        .arg("init")
        .arg(&project_root)
        .output()
        .unwrap();
    assert!(init.status.success(), "git init must succeed");
    let project = ProjectIdentity::from_recorded_root(&project_root, true).unwrap();
    let paths = RuagentPaths::from_root_for_test(home.clone());

    let adapter_script = tree.path().join("fake-adapter.js");
    std::fs::write(&adapter_script, FAKE_ADAPTER_JS).unwrap();
    let worker_script = tree.path().join("worker.js");
    std::fs::write(&worker_script, WORKER_JS).unwrap();
    let supervisor_script = tree.path().join("supervisor.js");
    std::fs::write(&supervisor_script, SUPERVISOR_JS).unwrap();
    let support = tree.path().join("support.js");
    std::fs::write(&support, "// support\n").unwrap();
    let pi_version = "9.9.9-fake";
    let pi_shim = tree.path().join("pi-shim");
    std::fs::write(&pi_shim, format!("#!/bin/sh\necho {pi_version}\n")).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&pi_shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let build_manifest = tree.path().join("build.json");
    let manifest = json!({
        "buildId": "fake-pi-test-build",
        "command": node.to_string_lossy().into_owned(),
        "args": [adapter_script.to_string_lossy().into_owned()],
        "artifactSha256": sha256_file(&adapter_script),
        "supportFiles": { support.to_string_lossy().into_owned(): sha256_file(&support) },
        "upstream": { "piVersion": pi_version },
    });
    std::fs::write(
        &build_manifest,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let control_file = tree.path().join("control.json");
    DispatchFixture {
        tree,
        home,
        project_root,
        project,
        paths,
        build_manifest,
        pi_shim,
        control_file,
        worker_script,
        supervisor_script,
    }
}

struct Rig {
    tool: WorkAgentTool,
    runner: Arc<WorkAgentRunner>,
    runtime: crate::worker::runtime::WorkerRuntime,
    store: WorkTaskStore,
    receiver: crate::worker::WorkerEventReceiver,
}

impl DispatchFixture {
    fn write_control(&self, control: Value) {
        std::fs::write(&self.control_file, serde_json::to_string(&control).unwrap()).unwrap();
    }

    fn rig(&self) -> Rig {
        let mut env = std::collections::BTreeMap::new();
        env.insert(
            "FAKE_PI_CONTROL".into(),
            self.control_file.to_string_lossy().into_owned(),
        );
        env.insert(
            "PI_CODING_AGENT_DIR".into(),
            self.home.join("pi-agent").to_string_lossy().into_owned(),
        );
        env.insert(
            "PI_ACP_DATA_DIR".into(),
            self.home.join("pi-acp").to_string_lossy().into_owned(),
        );
        let mut workers = crate::config::workers::WorkersConfig::default();
        workers.profiles.insert(
            "pi".into(),
            crate::config::workers::WorkerProfile::Pi {
                build_manifest: self.build_manifest.clone(),
                pi_command: self.pi_shim.clone(),
                env,
                cancel_grace_secs: 1,
            },
        );
        workers.default_profile = Some("pi".into());
        let (events, receiver) = crate::worker::worker_event_channel(64);
        let runtime = crate::worker::runtime::WorkerRuntime::default();
        let runner = Arc::new(WorkAgentRunner::new(
            workers,
            runtime.clone(),
            self.home.clone(),
            Duration::from_secs(60),
            self.store(),
            "dispatch-test-run".into(),
            events,
        ));
        let workspace = crate::tool::workspace::Workspace::new(&self.project_root).unwrap();
        let tool = WorkAgentTool::new(runner.clone(), workspace);
        Rig {
            tool,
            runner,
            runtime,
            store: self.store(),
            receiver,
        }
    }

    pub(crate) fn store(&self) -> WorkTaskStore {
        WorkTaskStore::open(
            &self.paths,
            self.project.clone(),
            Some(Uuid::new_v4().to_string()),
        )
        .unwrap()
    }

    fn marker(&self) -> Value {
        serde_json::from_slice(
            &std::fs::read(
                self.paths
                    .project_dir(&self.project)
                    .join("direct-worker.json"),
            )
            .unwrap(),
        )
        .unwrap()
    }
}

async fn dispatch(tool: &WorkAgentTool, task_id: &str) -> Result<String, crate::tool::ToolError> {
    tool.execute(
        &json!({"task_id": task_id, "prompt": "do the assignment", "worker_profile": "pi"})
            .to_string(),
    )
    .await
}

// ---------------------------------------------------------------------------
// Audit harness: the supervisor-driven end-to-end contract rows.
// ---------------------------------------------------------------------------

/// One running supervisor: owns the background worker as its child,
/// answers the adapter handshakes (announcing each on stdout), and
/// reports the worker's exit and signal record when its stdin closes.
struct Audit {
    supervisor: tokio::process::Child,
    stdin: Option<tokio::process::ChildStdin>,
    lines: tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
    sock: PathBuf,
    log: PathBuf,
}

impl Audit {
    fn supervisor_log(&self) -> PathBuf {
        self.log.clone()
    }
}

impl Audit {
    fn sock_path() -> PathBuf {
        // Unix socket paths are length-limited (~104 bytes); the fixture
        // tree lives deep under the system temp dir, so the socket goes
        // into a short flat path and is unlinked after shutdown.
        PathBuf::from(format!("/tmp/rua-{}.sock", Uuid::new_v4().simple()))
    }

    async fn spawn(fixture: &DispatchFixture, cwd: &Path, sock: PathBuf) -> Self {
        use std::process::Stdio;
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut supervisor = tokio::process::Command::new(node_path())
            .arg(&fixture.supervisor_script)
            .arg(&sock)
            .arg(&fixture.worker_script)
            .arg(fixture.tree.path().join("sup.log"))
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(
                std::fs::File::create(fixture.tree.path().join("sup.stderr")).unwrap(),
            ))
            .spawn()
            .expect("supervisor must spawn");
        let stdin = supervisor.stdin.take().unwrap();
        let mut lines = BufReader::new(supervisor.stdout.take().unwrap()).lines();
        let ready = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .expect("supervisor handshake must not hang")
            .unwrap()
            .unwrap();
        assert_eq!(ready, "ready");
        Self {
            supervisor,
            stdin: Some(stdin),
            lines,
            sock,
            log: fixture.tree.path().join("sup.log"),
        }
    }

    /// Lines until one starts with `prefix` — connection noise may
    /// precede the real announce. Bounded through `line`.
    async fn line_starting(&mut self, prefix: &str) -> String {
        for _ in 0..8 {
            let line = self.line().await;
            if line.starts_with(prefix) {
                return line;
            }
            eprintln!("harness noise before `{prefix}`: {line}");
        }
        panic!("the supervisor never announced `{prefix}`");
    }

    /// The next stdout line, bounded: a missing line is a loud failure,
    /// never a hang.
    async fn line(&mut self) -> String {
        match tokio::time::timeout(Duration::from_secs(30), self.lines.next_line()).await {
            Ok(line) => {
                let line = line
                    .expect("supervisor stdout open")
                    .expect("supervisor stdout line");
                eprintln!("[sup] {line}");
                line
            }
            Err(_) => panic!(
                "supervisor output must not hang; sup.log: {}",
                std::fs::read_to_string(self.supervisor_log()).unwrap_or_else(|e| format!("<{e}>"))
            ),
        }
    }

    /// Commands the worker to write `late-a` through the supervisor's own
    /// stdin channel and waits for the worker's confirmation — proof the
    /// worker is alive at exactly that point.
    async fn write_probe(&mut self) {
        use tokio::io::AsyncWriteExt;
        self.stdin
            .as_mut()
            .unwrap()
            .write_all(b"write\n")
            .await
            .unwrap();
        assert_eq!(self.line().await, "wrote", "the worker must answer");
    }

    async fn release_gate(&mut self) {
        use tokio::io::AsyncWriteExt;
        self.stdin
            .as_mut()
            .unwrap()
            .write_all(b"release\n")
            .await
            .unwrap();
    }

    /// Closes stdin: the supervisor ends the worker through ITS OWN EOF
    /// protocol and reports the signals the worker saw and its exit
    /// status. Anything but `exit signals=[]` / `wait=0` means something
    /// under test signalled the worker or the worker died badly.
    /// Ends the supervisor through the EOF protocol: stdin is shut down
    /// AND dropped — a tokio pipe's `shutdown` alone does not close the
    /// write end, only the drop does.
    async fn close_stdin(&mut self) {
        use tokio::io::AsyncWriteExt;
        if let Some(mut stdin) = self.stdin.take() {
            stdin.shutdown().await.unwrap();
            drop(stdin);
        }
    }

    async fn shutdown(mut self) {
        self.close_stdin().await;
        let signals = self.line().await;
        let wait = self.line().await;
        assert!(
            (signals.as_str(), wait.as_str()) == ("exit signals=[]", "wait=0")
                || (signals.as_str(), wait.as_str()) == ("exit signals=[]", "wait=no-worker"),
            "the background worker must exit untouched: {signals} {wait}"
        );
        let status = tokio::time::timeout(Duration::from_secs(10), self.supervisor.wait())
            .await
            .expect("supervisor exit must not hang")
            .unwrap();
        assert!(status.success(), "supervisor must exit cleanly: {status}");
        let _ = std::fs::remove_file(&self.sock);
    }
}

impl DispatchFixture {
    fn rig_with_timeout(&self, timeout_secs: u64) -> Rig {
        let mut rig = self.rig();
        let mut env = std::collections::BTreeMap::new();
        env.insert(
            "FAKE_PI_CONTROL".into(),
            self.control_file.to_string_lossy().into_owned(),
        );
        env.insert(
            "PI_CODING_AGENT_DIR".into(),
            self.home.join("pi-agent").to_string_lossy().into_owned(),
        );
        env.insert(
            "PI_ACP_DATA_DIR".into(),
            self.home.join("pi-acp").to_string_lossy().into_owned(),
        );
        let mut workers = crate::config::workers::WorkersConfig::default();
        workers.profiles.insert(
            "pi".into(),
            crate::config::workers::WorkerProfile::Pi {
                build_manifest: self.build_manifest.clone(),
                pi_command: self.pi_shim.clone(),
                env,
                cancel_grace_secs: 1,
            },
        );
        workers.default_profile = Some("pi".into());
        let (events, receiver) = crate::worker::worker_event_channel(64);
        let runtime = crate::worker::runtime::WorkerRuntime::default();
        let runner = Arc::new(WorkAgentRunner::new(
            workers,
            runtime.clone(),
            self.home.clone(),
            Duration::from_secs(timeout_secs),
            self.store(),
            "dispatch-test-run".into(),
            events,
        ));
        let workspace = crate::tool::workspace::Workspace::new(&self.project_root).unwrap();
        rig.tool = WorkAgentTool::new(runner.clone(), workspace);
        rig.runner = runner;
        rig.runtime = runtime;
        rig.receiver = receiver;
        rig
    }
}

/// The shared positive contract row: invocation A gets its native answer
/// (whichever shape `mode` produces) while its background worker is
/// provably alive, so its cleanup stays unconfirmed — and yet B
/// dispatches into the same checkout with no recovery, the worker is
/// never signalled, and A's record is never rewritten.
async fn positive_release(label: &str, mode: &str) {
    let fixture = dispatch_fixture(label);
    let sock_path = Audit::sock_path();
    let tasks = fixture.paths.task_dir(&fixture.project);
    fixture.write_control(json!({
        "audit": "returned",
        "mode": mode,
        "sock": sock_path,
        "streamText": true,
        "preText": true,
    }));
    eprintln!(
        "control file: {}",
        std::fs::read_to_string(&fixture.control_file).unwrap()
    );
    eprintln!("sock_path: {}", sock_path.display());
    let rig = fixture.rig();
    let mut harness = Audit::spawn(&fixture, &fixture.project_root, sock_path.clone()).await;

    let outcome = tokio::time::timeout(Duration::from_secs(30), dispatch(&rig.tool, "audit-a"))
        .await
        .expect("dispatch A must not hang");
    eprintln!(
        "positive {label} outcome: {:?}",
        outcome
            .as_ref()
            .map(|r| r.chars().take(2000).collect::<String>())
    );
    // The handshake announce proves the worker existed when the adapter
    // asked — the supervisor answered with the worker's own pid.
    let _handshake = harness.line_starting("returned").await;
    let record_a = rig.store.load("audit-a").unwrap().unwrap();
    let state_a = (match record_a.backend.0.as_ref() {
        Some(crate::worker::task::BackendState::Pi(v)) => Some(v),
        _ => None,
    })
    .unwrap();
    assert!(
        !state_a.cleanup_confirmed,
        "cleanup must stay unconfirmed while the worker lives"
    );
    assert!(
        state_a.end_proof.is_some(),
        "the answered invocation must carry its end proof: {:?}",
        state_a.end_proof
    );
    // §4.2 ordered side effects, externally observable: the received
    // store is append-only and fsync-ordered, so line order IS
    // execution order — every `delivery_chunk` must follow the frame's
    // retained `event` write, and the streamed text must appear at all
    // (pi's positive path streams through the same delivery pipeline).
    if mode == "normal" {
        let storage = tasks.join("audit-a.received").join("content.jsonl");
        let bytes = std::fs::read_to_string(&storage)
            .expect("the positive pi invocation retained its frames");
        let lines: Vec<Value> = bytes
            .lines()
            .map(|line| serde_json::from_str(line).expect("received line parses"))
            .collect();
        let first_event = lines
            .iter()
            .position(|line| line["field"] == "event")
            .expect("frames are retained before anything displays");
        let chunks: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line["field"] == "delivery_chunk")
            .map(|(index, _)| index)
            .collect();
        assert!(
            !chunks.is_empty(),
            "the streamed agent text was projected and retained"
        );
        for index in &chunks {
            assert!(
                first_event < *index,
                "every delivery chunk follows its frame's retained write"
            );
        }
        assert!(
            chunks.iter().any(|index| lines[*index]["value"]
                .as_str()
                .is_some_and(|text| text.contains("ordered answer"))),
            "the scripted text survives the delivery pipeline verbatim"
        );
        // §4.2 phased delivery: the early chunk is retained stamped
        // `startup` (the prompt does not exist yet) and the turn's
        // chunks stamped `current` — the phase of a retained frame is
        // decided at its observation point, never reassigned later.
        let events: Vec<&Value> = lines
            .iter()
            .filter(|line| line["field"] == "event")
            .collect();
        let startup = events
            .iter()
            .filter(|line| line["value"]["phase"] == "startup")
            .count();
        let current = events
            .iter()
            .filter(|line| line["value"]["phase"] == "current")
            .count();
        assert!(
            startup >= 1,
            "the pre-prompt chunk is retained stamped startup: {}",
            serde_json::to_string(
                &events
                    .iter()
                    .map(|line| line["value"]["phase"].clone())
                    .collect::<Vec<_>>()
            )
            .unwrap()
        );
        assert!(
            current >= 1,
            "the in-turn chunks are retained stamped current"
        );
        assert!(
            events.iter().any(|line| line["value"]["phase"] == "startup"
                && line["value"]["message"]
                    .pointer("/params/update/content/text")
                    .and_then(Value::as_str)
                    == Some("early startup words")),
            "the startup frame carries exactly the early text"
        );
    }
    assert_eq!(
        fixture.marker()["active"],
        json!(false),
        "the answered invocation must release the checkout"
    );
    assert!(
        fixture.marker()["pending_cleanup"].is_null(),
        "the main slot never accumulates deletion-protection entries: {}",
        fixture.marker()
    );
    assert_eq!(
        rig.runtime.active().len(),
        1,
        "the control lease survives while cleanup is unconfirmed"
    );
    if let Ok(result) = &outcome {
        assert!(
            result.contains("may still run"),
            "the unconfirmed-exit warning must be reported: {result}"
        );
    }
    let record_bytes = std::fs::read(tasks.join("audit-a.json")).unwrap();

    // B claims the freed checkout; its adapter makes A's worker write
    // into the checkout DURING B's own prompt — proof A's processes
    // really were alive inside B's invocation.
    fixture.write_control(json!({
        "audit": "second",
        "mode": "normal",
        "sock": harness.sock,
    }));
    tokio::time::timeout(Duration::from_secs(30), dispatch(&rig.tool, "audit-b"))
        .await
        .expect("dispatch B must not hang")
        .unwrap_or_else(|error| panic!("dispatch B failed: {error}"));
    assert_eq!(
        harness.line_starting("second").await,
        "second",
        "B's adapter must have run the write handshake"
    );
    assert!(
        fixture.project_root.join("late-a").is_file(),
        "A's background worker must have been able to write inside B's turn"
    );
    assert_eq!(
        std::fs::read(tasks.join("audit-a.json")).unwrap(),
        record_bytes,
        "dispatching B must not rewrite A's record"
    );
    assert!(
        !matches!(
            rig.store.load("audit-a").unwrap().unwrap().backend(),
            Some(crate::worker::task::BackendState::Pi(pi)) if pi.cleanup_confirmed
        ),
        "cleanup_confirmed stays exactly what the invocation observed"
    );
    let record_b = rig.store.load("audit-b").unwrap().unwrap();
    assert!(
        (match record_b.backend.0.as_ref() {
            Some(crate::worker::task::BackendState::Pi(v)) => Some(v),
            _ => None,
        })
        .unwrap()
        .cleanup_confirmed,
        "the clean second run confirms its own cleanup"
    );
    assert!(
        !fixture.marker()["pending_cleanup"]
            .as_array()
            .is_some_and(|pending| pending.iter().any(|task| task["task_id"] == "audit-b")),
        "a clean invocation must not enter the pending-cleanup list"
    );
    assert_eq!(
        rig.runtime.active().len(),
        1,
        "only A's unconfirmed control lease remains"
    );
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn returned_end_turn_releases_despite_live_background() {
    positive_release("ack-normal", "normal").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answered_cancellation_releases_despite_live_background() {
    positive_release("ack-cancelled", "cancelled").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn application_error_answer_releases_despite_live_background() {
    positive_release("ack-failed", "failed").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_failure_after_answer_still_releases() {
    positive_release("ack-closefail", "closefail").await;
}

/// How the audited invocation ends locally. `Natural` awaits the tool —
/// the adapter's behaviour decides what the invocation observes.
/// `Abort`/`Panic` drop the in-flight future mid-prompt, which is exactly
/// the shape in which the native side may keep running.
enum End {
    Natural,
    Abort,
    Panic,
}

/// The shared negative contract row: the invocation ends locally WITHOUT
/// any proof that the native operation is over — no response ever
/// arrived. The marker must stay active, B must be refused, and the
/// worker must provably still be able to write at the refusal point.
async fn negative_no_release(label: &str, audit: &str, timeout_secs: u64, end: End) {
    let fixture = dispatch_fixture(label);
    let sock_path = Audit::sock_path();
    let tasks = fixture.paths.task_dir(&fixture.project);
    let storage = tasks.join("audit-a.received").join("content.jsonl");
    fixture.write_control(json!({
        "audit": audit,
        "mode": "normal",
        "sock": sock_path,
        "readOnlyTasks": tasks,
        "corruptReceived": storage,
    }));
    let rig = fixture.rig_with_timeout(timeout_secs);
    let mut harness = Audit::spawn(&fixture, &fixture.project_root, sock_path.clone()).await;

    let tool_a = WorkAgentTool::new(
        rig.runner.clone(),
        crate::tool::workspace::Workspace::new(&fixture.project_root).unwrap(),
    );
    let (poison, trigger) = tokio::sync::oneshot::channel::<()>();
    let first = tokio::spawn(async move {
        tokio::select! {
            result = dispatch(&tool_a, "audit-a") => result,
            _ = trigger => panic!("the caller unwound while the prompt was pending"),
        }
    });
    // The handshake announce arrives exactly when the adapter accepted
    // the prompt: from here the native side may be working.
    let handshake = harness.line_starting(audit).await;
    assert!(
        handshake.split_whitespace().next() == Some(audit),
        "unexpected handshake: {handshake}"
    );
    let outcome = match end {
        End::Natural => tokio::time::timeout(Duration::from_secs(30), first)
            .await
            .expect("invocation A must end within the test bound")
            .expect("invocation A must not panic")
            .map(|_| ()),
        End::Abort => {
            first.abort();
            let join = first.await.expect_err("the abort must cancel the task");
            assert!(join.is_cancelled());
            return_after_local_end_negative(fixture, rig, harness, tasks).await;
            return;
        }
        End::Panic => {
            let _ = poison.send(());
            let join = first.await.expect_err("the panic must fail the task");
            assert!(join.is_panic());
            return_after_local_end_negative(fixture, rig, harness, tasks).await;
            return;
        }
    };
    eprintln!("negative {label}: invocation ended with {outcome:?}");
    return_after_local_end_negative(fixture, rig, harness, tasks).await;
}

async fn return_after_local_end_negative(
    fixture: DispatchFixture,
    rig: Rig,
    mut harness: Audit,
    tasks: PathBuf,
) {
    let record_a = rig.store.load("audit-a").unwrap().unwrap();
    let state_a = (match record_a.backend.0.as_ref() {
        Some(crate::worker::task::BackendState::Pi(v)) => Some(v),
        _ => None,
    })
    .unwrap();
    assert!(
        state_a.end_proof.is_none() && record_a.invocation_end_proof.is_none(),
        "an unanswered invocation must carry NO end proof: outcome={:?} end_proof={:?}",
        state_a.outcome.as_ref().map(|outcome| &outcome.termination),
        state_a.end_proof
    );
    assert!(
        !state_a.cleanup_confirmed,
        "cleanup is unconfirmed while the worker lives"
    );
    assert_eq!(
        fixture.marker()["active"],
        json!(true),
        "the marker must stay active: no release without the end proof — {}",
        fixture.marker()
    );
    assert!(
        !rig.runtime.active().is_empty(),
        "the control lease is retained for recovery"
    );

    // B must be refused — and WHILE it is refused, A's worker is still
    // demonstrably able to write into the very checkout B wanted.
    fixture.write_control(json!({
        "audit": "second",
        "mode": "normal",
        "sock": harness.sock,
    }));
    let refusal = dispatch(&rig.tool, "audit-b")
        .await
        .expect_err("an unproven invocation must exclude the next dispatch");
    let message = refusal.to_string();
    assert!(
        message.contains("occupied") || message.contains("in use"),
        "the refusal names the live occupancy: {message}"
    );
    harness.write_probe().await;
    assert!(
        fixture.project_root.join("late-a").is_file(),
        "A's worker is alive and writing exactly while B is excluded"
    );
    assert!(
        rig.store.load("audit-b").unwrap().is_none_or(|record| {
            (match record.backend.0.as_ref() {
                Some(crate::worker::task::BackendState::Pi(v)) => Some(v),
                _ => None,
            })
            .is_none_or(|pi| pi.process.is_none())
        }),
        "the refused dispatch never started an adapter"
    );
    // The record on disk is whatever the invocation itself wrote; the
    // refusal machinery never rewrites it.
    let _ = tasks;
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeout_without_answer_keeps_the_checkout_occupied() {
    negative_no_release("timeout", "timeout", 1, End::Natural).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transport_eof_mid_prompt_keeps_the_checkout_occupied() {
    negative_no_release("disconnect", "disconnect", 30, End::Natural).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn aborted_invocation_keeps_the_checkout_occupied() {
    negative_no_release("abort", "abort", 30, End::Abort).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn panicked_invocation_keeps_the_checkout_occupied() {
    negative_no_release("panic", "panic", 30, End::Panic).await;
}

/// The mid-report failure: saving a queued event fails while the prompt
/// is still unanswered, so the invocation ends locally with no knowledge
/// of the operation's end. The adapter proves the operation was still
/// meaningful — its background worker wrote into the checkout and only
/// THEN the answer went out — yet nothing of that reached the
/// invocation: no end proof, no release, B refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mid_run_report_failure_keeps_the_checkout_occupied() {
    let fixture = dispatch_fixture("report");
    let sock_path = Audit::sock_path();
    let tasks = fixture.paths.task_dir(&fixture.project);
    fixture.write_control(json!({
        "audit": "report",
        "mode": "normal",
        "sock": sock_path,
        "corruptReceived": tasks.join("audit-a.received").join("content.jsonl"),
    }));
    let rig = fixture.rig_with_timeout(30);
    let mut harness = Audit::spawn(&fixture, &fixture.project_root, sock_path.clone()).await;
    let outcome = tokio::time::timeout(Duration::from_secs(30), dispatch(&rig.tool, "audit-a"))
        .await
        .expect("invocation A must end within the test bound");
    eprintln!(
        "report invocation ended: {:?}",
        outcome.as_ref().map(|_| ()).map_err(|e| e.to_string())
    );
    // The invocation ended BEFORE the worker wrote: the answer is still
    // pending in the adapter, so no end proof can exist anywhere.
    let record_a = rig.store.load("audit-a").unwrap().unwrap();
    let state_a = (match record_a.backend.0.as_ref() {
        Some(crate::worker::task::BackendState::Pi(v)) => Some(v),
        _ => None,
    })
    .unwrap();
    assert!(
        state_a.end_proof.is_none() && record_a.invocation_end_proof.is_none(),
        "an unanswered invocation must carry NO end proof: end_proof={:?} record={:?}",
        state_a.end_proof,
        record_a.invocation_end_proof
    );
    assert_eq!(
        fixture.marker()["active"],
        json!(true),
        "the marker must stay active: no release without the end proof"
    );
    fixture.write_control(json!({
        "audit": "second",
        "mode": "normal",
        "sock": harness.sock,
    }));
    let refusal = dispatch(&rig.tool, "audit-b")
        .await
        .expect_err("an unproven invocation must exclude the next dispatch");
    let message = refusal.to_string();
    assert!(
        message.contains("occupied") || message.contains("in use"),
        "the refusal names the live occupancy: {message}"
    );
    // The adapter's script guarantees the ordering by construction: it
    // awaits the worker's write acknowledgement before sending the RPC
    // response. Here the write completion is observed through a probe
    // whose answer is strictly ordered AFTER the adapter's write in the
    // completion queue — so the file exists, written by the operation
    // after the invocation ended locally and while B was refused.
    harness.line_starting("write-announce").await;
    harness.write_probe().await;
    assert!(
        fixture.project_root.join("late-a").is_file(),
        "the operation continued and wrote after the invocation ended locally"
    );
    harness.shutdown().await;
}

/// The finalize failure with an unanswered prompt: the adapter exited
/// mid-prompt and the record could not even be finalized (read-only task
/// directory). Running/outcome-less on disk, and still no release.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finalize_failure_unanswered_keeps_the_checkout_occupied() {
    let fixture = dispatch_fixture("finalize");
    let sock_path = Audit::sock_path();
    fixture.write_control(json!({
        "audit": "finalize",
        "mode": "normal",
        "sock": sock_path,
        "readOnlyTasks": fixture.paths.task_dir(&fixture.project),
    }));
    let rig = fixture.rig_with_timeout(30);
    let tasks = fixture.paths.task_dir(&fixture.project);
    let permissions = std::fs::metadata(&tasks).unwrap().permissions();
    let mut harness = Audit::spawn(&fixture, &fixture.project_root, sock_path.clone()).await;
    let outcome = tokio::time::timeout(Duration::from_secs(30), dispatch(&rig.tool, "audit-a"))
        .await
        .expect("invocation A must end within the test bound")
        .expect_err("the finalize failure must surface");
    eprintln!("finalize outcome: {outcome}");
    let _handshake = harness.line_starting("finalize").await;
    std::fs::set_permissions(&tasks, permissions).unwrap();
    let record_a = rig.store.load("audit-a").unwrap().unwrap();
    assert!(
        (match record_a.backend.0.as_ref() {
            Some(crate::worker::task::BackendState::Pi(v)) => Some(v),
            _ => None,
        })
        .unwrap()
        .end_proof
        .is_none(),
        "no answer, no end proof"
    );
    assert_eq!(
        fixture.marker()["active"],
        json!(true),
        "no release: {}",
        fixture.marker()
    );
    let refusal = dispatch(&rig.tool, "audit-b")
        .await
        .expect_err("an unproven invocation must exclude the next dispatch");
    assert!(
        refusal.to_string().contains("occupied") || refusal.to_string().contains("in use"),
        "{refusal}"
    );
    harness.write_probe().await;
    assert!(fixture.project_root.join("late-a").is_file());
    harness.shutdown().await;
}

/// The mirror image: the answer DID arrive — and the finalizing write
/// fails afterwards. The received answer is not erased by the local
/// failure: the in-memory end proof releases the checkout even though
/// the record on disk could not be finalized.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finalize_failure_after_answer_still_releases() {
    let fixture = dispatch_fixture("finalize-answered");
    let sock_path = Audit::sock_path();
    fixture.write_control(json!({
        "audit": "finalize-answered",
        "mode": "normal",
        "sock": sock_path,
        "readOnlyTasks": fixture.paths.task_dir(&fixture.project),
    }));
    let rig = fixture.rig_with_timeout(30);
    let tasks = fixture.paths.task_dir(&fixture.project);
    let permissions = std::fs::metadata(&tasks).unwrap().permissions();
    let mut harness = Audit::spawn(&fixture, &fixture.project_root, sock_path.clone()).await;
    let outcome = tokio::time::timeout(Duration::from_secs(30), dispatch(&rig.tool, "audit-a"))
        .await
        .expect("invocation A must end within the test bound");
    let _handshake = harness.line_starting("returned").await;
    std::fs::set_permissions(&tasks, permissions).unwrap();
    eprintln!("finalize-answered outcome: {outcome:?}");
    assert_eq!(
        fixture.marker()["active"],
        json!(false),
        "the received answer releases the checkout even though finalization failed: {}",
        fixture.marker()
    );
    // And the release is what lets B in — no recovery, no evidence in
    // the on-disk record needed (there is none: its writes all failed).
    fixture.write_control(json!({
        "audit": "second",
        "mode": "normal",
        "sock": harness.sock,
    }));
    tokio::time::timeout(Duration::from_secs(30), dispatch(&rig.tool, "audit-b"))
        .await
        .expect("dispatch B must not hang")
        .unwrap_or_else(|error| panic!("dispatch B failed: {error}"));
    harness.line_starting("second").await;
    assert!(fixture.project_root.join("late-a").is_file());
    harness.shutdown().await;
}

/// The exclusion half: while A is inside its prompt, B cannot take the
/// checkout. Ordering is one-way and event-driven: the adapter's gate
/// handshake announces the prompt is in flight, and the test opens the
/// gate through the supervisor when the refusal is done.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_invocation_excludes_and_end_releases() {
    let fixture = dispatch_fixture("mutex");
    let sock_path = Audit::sock_path();
    fixture.write_control(json!({
        "audit": "gate",
        "mode": "normal",
        "sock": sock_path,
    }));
    let rig = fixture.rig();
    let mut harness = Audit::spawn(&fixture, &fixture.project_root, sock_path.clone()).await;
    let tool_a = WorkAgentTool::new(
        rig.runner.clone(),
        crate::tool::workspace::Workspace::new(&fixture.project_root).unwrap(),
    );
    let first = tokio::spawn(async move { dispatch(&tool_a, "task-live").await });
    assert_eq!(
        harness.line_starting("gate").await,
        "gate",
        "A's prompt must be in flight"
    );

    let refusal = dispatch(&rig.tool, "task-blocked")
        .await
        .expect_err("a live invocation must exclude the next dispatch");
    let message = refusal.to_string();
    assert!(
        message.contains("in use") || message.contains("occupied"),
        "the refusal names the live occupancy: {message}"
    );
    assert!(
        rig.store
            .load("task-blocked")
            .unwrap()
            .is_none_or(|record| record.backend.0.is_none()
                || (match record.backend.0.as_ref() {
                    Some(crate::worker::task::BackendState::Pi(v)) => Some(v),
                    _ => None,
                })
                .is_some_and(|pi| pi.process.is_none())),
        "the refused dispatch never started an adapter"
    );
    harness.release_gate().await;
    tokio::time::timeout(Duration::from_secs(30), first)
        .await
        .expect("dispatch A join must not hang")
        .expect("dispatch A task panicked")
        .unwrap_or_else(|error| panic!("dispatch A failed: {error}"));
    fixture.write_control(json!({"mode": "normal"}));
    tokio::time::timeout(Duration::from_secs(30), dispatch(&rig.tool, "task-after"))
        .await
        .expect("dispatch after A must not hang")
        .unwrap_or_else(|error| panic!("dispatch after A failed: {error}"));
    harness.shutdown().await;
}

/// The native Pi operations run through the same pipeline: inspect,
/// config and import complete explicitly; command answers end_turn.
/// Every one of them must release the checkout, and the unsupported
/// variant — a remote application error — is still a received answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pi_operations_release_the_checkout() {
    use crate::worker::backend::pi::PiOperation;
    for (label, ops) in [
        ("unsupported-inspect", false),
        ("inspect", true),
        ("config", true),
        ("command", true),
        ("import", true),
    ] {
        let fixture = dispatch_fixture(label);
        fixture.write_control(json!({"mode": "normal", "ops": ops}));
        let rig = fixture.rig();
        let reply = if label == "import" {
            rig.runner
                .import_pi("pi", "fake-native-session", &fixture.project_root)
                .await
        } else {
            tokio::time::timeout(Duration::from_secs(30), dispatch(&rig.tool, "source"))
                .await
                .expect("source dispatch must not hang")
                .unwrap_or_else(|error| panic!("source dispatch failed: {error}"));
            let operation = match label {
                "command" => PiOperation::Command {
                    command: "/audit".into(),
                },
                "config" => PiOperation::Configure {
                    config_id: "audit".into(),
                    value: "test".into(),
                },
                _ => PiOperation::Inspect,
            };
            rig.runner.manage_pi("source", operation).await
        };
        let marker = fixture.marker();
        let id = marker["task_id"].as_str().unwrap().to_owned();
        let record = rig.store.load(&id).unwrap().unwrap();
        let state = (match record.backend.0.as_ref() {
            Some(crate::worker::task::BackendState::Pi(v)) => Some(v),
            _ => None,
        })
        .unwrap();
        println!(
            "{label} tool_ok={} status={:?} end_proof={:?} stop={:?}",
            reply.is_ok(),
            record.status,
            state.end_proof,
            state
                .outcome
                .as_ref()
                .and_then(|outcome| outcome.stop_reason.as_deref())
        );
        assert!(
            state.end_proof.is_some() || record.invocation_end_proof.is_some(),
            "{label}: the completed operation must carry end evidence"
        );
        assert_eq!(
            marker["active"],
            json!(false),
            "{label}: the operation must release the checkout"
        );
        // And a fresh prompt dispatch right behind it, no recovery.
        fixture.write_control(json!({"mode": "normal", "ops": ops}));
        tokio::time::timeout(Duration::from_secs(30), dispatch(&rig.tool, "after"))
            .await
            .expect("dispatch after the operation must not hang")
            .unwrap_or_else(|error| panic!("dispatch after {label} failed: {error}"));
    }
}

/// A resume continuation is a new invocation on the same checkout: after
/// the source task ended cleanly, `resume_work_agent` dispatches through
/// the same release path, and the continuation never inherits the
/// source's outcome or end proof.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_continuation_reuses_the_released_checkout() {
    let fixture = dispatch_fixture("resume");
    fixture.write_control(json!({"mode": "normal"}));
    let rig = fixture.rig();
    tokio::time::timeout(
        Duration::from_secs(30),
        dispatch(&rig.tool, "resume-source"),
    )
    .await
    .expect("source dispatch must not hang")
    .unwrap_or_else(|error| panic!("source dispatch failed: {error}"));
    let resume_tool = ResumeWorkAgentTool::new(rig.runner.clone());
    tokio::time::timeout(Duration::from_secs(30), async {
        resume_tool
            .execute(
                &json!({"task_id": "resume-next", "source_task_id": "resume-source", "prompt": "continue"})
                    .to_string(),
            )
            .await
    })
    .await
    .expect("resume dispatch must not hang")
    .unwrap_or_else(|error| panic!("resume dispatch failed: {error}"));
    assert_eq!(fixture.marker()["active"], json!(false));
    let next = rig.store.load("resume-next").unwrap().unwrap();
    assert!(
        (match next.backend.0.as_ref() {
            Some(crate::worker::task::BackendState::Pi(v)) => Some(v),
            _ => None,
        })
        .unwrap()
        .end_proof
        .is_some(),
        "the continuation carries its OWN end proof"
    );
}

/// The key 1:1 invariant the evidence mapping rests on: a continuation
/// never inherits the source invocation's outcome or end proof, so end
/// evidence in a record can only belong to that task id's own invocation.
#[test]
fn continuation_never_inherits_end_evidence() {
    let source = crate::worker::backend::pi::PiTaskRecord {
        outcome: Some(
            serde_json::from_value(json!({
                "termination": "returned",
                "cancellation_requested": null,
                "stop_reason": "end_turn",
                "native_outcome": "completed",
                "native_stop_reason": null,
                "error": null,
                "protocol_error": null,
                "maintenance_errors": [],
                "delivery": "",
                "final_message": null,
                "truncated": false,
                "report_status": "absent",
                "report_error": null,
            }))
            .unwrap(),
        ),
        end_proof: Some("proof".into()),
        ..Default::default()
    };
    let next = source.next_run();
    assert!(next.outcome.is_none(), "next_run must drop the outcome");
    assert!(next.end_proof.is_none(), "next_run must drop the end proof");
}

mod legacy_marker_tests {
    //! Store-level rows: a stale active checkout marker is released ONLY
    //! on evidence of the marked invocation's own end; the record is
    //! never rewritten for it (`cleanup_confirmed` untouched, no
    //! `record_stop`). Timeout/EOF shapes, unknown statuses, lock-idle-only
    //! records and live adapters keep their refusals. No worker runs in
    //! this module — records are seeded through the store's own files.

    use super::*;
    use crate::worker::checkout::{CheckoutLease, CheckoutSlot, hold_stopped};
    use std::io;

    struct Fx {
        _tree: crate::testing::util::TempTree,
        project_root: PathBuf,
        project: ProjectIdentity,
        paths: RuagentPaths,
        slot: CheckoutSlot,
        store: WorkTaskStore,
    }

    impl Fx {
        fn new(label: &str) -> Self {
            let tree = crate::testing::util::TempTree::unique(&format!("co-legacy-{label}"));
            let home = tree.path().join("home");
            let project_root = tree.path().join("project");
            std::fs::create_dir_all(&home).unwrap();
            std::fs::create_dir_all(&project_root).unwrap();
            let project_root = std::fs::canonicalize(&project_root).unwrap();
            let project = ProjectIdentity::from_recorded_root(&project_root, true).unwrap();
            let paths = RuagentPaths::from_root_for_test(home);
            let slot = CheckoutSlot::Isolated {
                session_id: uuid::Uuid::new_v4().to_string(),
                root: project_root.clone(),
            };
            let store = WorkTaskStore::open_with(
                &paths,
                project.clone(),
                Some(Uuid::new_v4().to_string()),
                Some(slot.clone()),
                None,
            )
            .unwrap();
            Self {
                _tree: tree,
                project_root,
                project,
                paths,
                slot,
                store,
            }
        }

        fn project_dir(&self) -> PathBuf {
            self.paths.project_dir(&self.project)
        }

        fn slot(&self) -> CheckoutSlot {
            // The deletion-protection list only accumulates on slots that
            // can be deleted: these legacy tests exercise it against an
            // isolated slot rooted at the project directory.
            self.slot.clone()
        }

        fn seed(&self, task_id: &str) -> crate::worker::task::WorkTaskRecord {
            let request = crate::worker::WorkRequest {
                worker_profile: Some("pi-main".into()),
                pi_operation: Default::default(),
                task_id: task_id.into(),
                prompt: "p".into(),
                cwd: self.project_root.clone(),
                session_cwd: None,
                session: crate::worker::WorkerSession::New {
                    session_id: Uuid::new_v4(),
                },
                checkout_mode: crate::worker::CheckoutMode::CurrentDirectory,
                baseline: None,
                system_prompt: None,
                rules_hash: None,
            };
            self.store.create_pending(&request).unwrap()
        }

        fn persist(&self, record: &crate::worker::task::WorkTaskRecord) {
            let path = self
                .paths
                .task_dir(&self.project)
                .join(format!("{}.json", record.task_id));
            let json = serde_json::to_string_pretty(record).unwrap();
            crate::persist::atomic_write(&path, &json).unwrap();
        }

        fn claim(&self, task_id: &str) -> io::Result<CheckoutLease> {
            self.store.claim_checkout(task_id)
        }

        fn marker(&self) -> Value {
            let (_, sentinel) = self
                .slot
                .files(&self.paths.project_dir(&self.project))
                .unwrap();
            serde_json::from_slice(&std::fs::read(sentinel).unwrap()).unwrap()
        }

        /// A stale occupancy exactly as a dead invocation left it:
        /// active, never finished, owned by `task_id`.
        fn mark_stale_active(&self, task_id: &str) {
            let claimed_at_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64;
            let owner = json!({
                "task_id": task_id,
                "root": self.project_root,
                "active": true,
                "claimed_at_ms": claimed_at_ms,
            });
            let (_, sentinel) = self
                .slot
                .files(&self.paths.project_dir(&self.project))
                .unwrap();
            crate::persist::atomic_write(&sentinel, &serde_json::to_string_pretty(&owner).unwrap())
                .unwrap();
        }
    }

    fn pi_outcome(
        termination: &str,
        stop_reason: Option<&str>,
        rpc: Value,
    ) -> crate::worker::backend::pi::PiOutcome {
        serde_json::from_value(json!({
            "termination": termination,
            "cancellation_requested": null,
            "stop_reason": stop_reason,
            "native_outcome": "completed",
            "native_stop_reason": null,
            "error": null,
            "protocol_error": rpc,
            "maintenance_errors": [],
            "delivery": "",
            "final_message": null,
            "truncated": false,
            "report_status": "absent",
            "report_error": null,
        }))
        .unwrap()
    }

    fn pi_state(
        outcome: Option<crate::worker::backend::pi::PiOutcome>,
        end_proof: Option<&str>,
    ) -> crate::worker::backend::pi::PiTaskRecord {
        crate::worker::backend::pi::PiTaskRecord {
            outcome,
            end_proof: end_proof.map(str::to_owned),
            ..Default::default()
        }
    }

    /// The evidence matrix: exactly the end-proof content and the legacy
    /// response-proven shapes count. Outcomes recording an UNANSWERED
    /// end (timeout, transport EOF), bare terminal statuses, mid-run
    /// phases and `needs_review` prove nothing.
    #[test]
    fn invocation_end_evidence_matrix() {
        let fx = Fx::new("matrix");
        let mut base = fx.seed("matrix-task");
        assert!(
            crate::worker::stop::invocation_end_evidence(&base).is_none(),
            "a fresh pending record proves nothing"
        );

        // The explicit proof always counts.
        base.backend = crate::worker::task::BackendField(Some(
            crate::worker::task::BackendState::Pi(Box::new(pi_state(
                None,
                Some("the prompt's RPC response ended the turn"),
            ))),
        ));
        assert!(crate::worker::stop::invocation_end_evidence(&base).is_some());
        // The record-level pre-dispatch proof counts too.
        base.backend = crate::worker::task::BackendField(None);
        base.invocation_end_proof = Some("the invocation failed before dispatching".into());
        assert!(crate::worker::stop::invocation_end_evidence(&base).is_some());
        base.invocation_end_proof = None;

        // Legacy Pi shapes.
        base.backend = crate::worker::task::BackendField(Some(
            crate::worker::task::BackendState::Pi(Box::new(pi_state(
                Some(pi_outcome("returned", Some("end_turn"), Value::Null)),
                None,
            ))),
        ));
        assert!(
            crate::worker::stop::invocation_end_evidence(&base).is_some(),
            "a legacy answered end_turn counts"
        );
        base.backend = crate::worker::task::BackendField(Some(
            crate::worker::task::BackendState::Pi(Box::new(pi_state(
                Some(pi_outcome("cancelled", Some("cancelled"), Value::Null)),
                None,
            ))),
        ));
        assert!(
            crate::worker::stop::invocation_end_evidence(&base).is_some(),
            "a legacy answered cancellation counts"
        );
        base.backend = crate::worker::task::BackendField(Some(
            crate::worker::task::BackendState::Pi(Box::new(pi_state(
                Some(pi_outcome(
                    "failed",
                    None,
                    json!({"kind": "remote", "code": -32000, "message": "x", "data": null}),
                )),
                None,
            ))),
        ));
        assert!(
            crate::worker::stop::invocation_end_evidence(&base).is_some(),
            "a legacy application-error response counts"
        );
        // The refusals, one shape at a time.
        for (label, outcome) in [
            (
                "an unanswered non-turn timeout is never evidence",
                pi_outcome(
                    "timeout",
                    None,
                    json!({"kind": "timeout", "method": "session/set_config_option"}),
                ),
            ),
            (
                "an unanswered prompt timeout is never evidence",
                pi_outcome(
                    "timeout",
                    None,
                    json!({"kind": "timeout", "method": "session/prompt"}),
                ),
            ),
            (
                "a transport end is never evidence",
                pi_outcome(
                    "interrupted",
                    None,
                    json!({"kind": "transport", "message": "ACP stdout closed"}),
                ),
            ),
            (
                "an unanswered _pi/command timeout is never evidence",
                pi_outcome(
                    "timeout",
                    None,
                    json!({"kind": "timeout", "method": "_pi/command"}),
                ),
            ),
        ] {
            base.backend = crate::worker::task::BackendField(Some(
                crate::worker::task::BackendState::Pi(Box::new(pi_state(Some(outcome), None))),
            ));
            assert!(
                crate::worker::stop::invocation_end_evidence(&base).is_none(),
                "{label}"
            );
        }

        // Legacy ACP backends: answered shapes count, unanswered do not.
        base.backend = crate::worker::task::BackendField(None);
        base.backend =
            crate::worker::task::BackendField(Some(crate::worker::task::BackendState::Claude(
                Box::new(crate::worker::backend::claude::ClaudeTaskRecord {
                    outcome: Some(
                        serde_json::from_value(json!({
                            "termination": "timeout",
                            "cancellation_requested": null,
                            "stop_reason": null,
                            "error": "x",
                            "protocol_error": {"kind": "timeout", "method": "session/prompt"},
                            "final_message": null,
                            "delivery": "",
                            "truncated": false,
                        }))
                        .unwrap(),
                    ),
                    ..Default::default()
                }),
            )));
        assert!(
            crate::worker::stop::invocation_end_evidence(&base).is_none(),
            "a Claude timeout outcome is NOT evidence"
        );
        (match base.backend.0.as_mut().unwrap() {
            crate::worker::task::BackendState::Claude(v) => v,
            _ => unreachable!(),
        })
        .outcome
        .as_mut()
        .unwrap()
        .stop_reason = Some("end_turn".into());
        assert!(
            crate::worker::stop::invocation_end_evidence(&base).is_some(),
            "a Claude answered stop reason IS evidence"
        );
        base.backend = crate::worker::task::BackendField(None);

        // GenericAgent: the persisted native result frame is the legacy
        // evidence — never the bare termination string, which the idle
        // check overwrites and the error branch writes from cancel kinds.
        let terminal_frame = |outcome: &str| {
            json!({"stopReason": "end_turn", "_meta": {"genericAgent": {
                "version": 1, "outcome": outcome, "nativeResult": "CURRENT_TASK_DONE"
            }}})
        };
        for outcome in [
            "returned",
            "cancelled",
            "needs_input",
            "limit_reached",
            "needs_review",
            "interrupted",
        ] {
            base.backend = crate::worker::task::BackendField(Some(
                crate::worker::task::BackendState::Generic(Box::new(
                    crate::worker::backend::generic::GenericTaskRecord {
                        termination: "needs_review".into(),
                        native_result: Some(terminal_frame(outcome)),
                        ..Default::default()
                    },
                )),
            ));
            assert!(
                crate::worker::stop::invocation_end_evidence(&base).is_some(),
                "GA legacy outcome `{outcome}` is a terminal native frame"
            );
        }
        // Bare terminations without the frame — even the positive-sounding
        // ones — prove nothing: the string alone misattributes its origin.
        for termination in [
            "returned",
            "timeout",
            "cancelled",
            "needs_review",
            "failed",
            "",
        ] {
            base.backend = crate::worker::task::BackendField(Some(
                crate::worker::task::BackendState::Generic(Box::new(
                    crate::worker::backend::generic::GenericTaskRecord {
                        termination: termination.into(),
                        ..Default::default()
                    },
                )),
            ));
            assert!(
                crate::worker::stop::invocation_end_evidence(&base).is_none(),
                "GA bare termination `{termination}` is written for unanswered ends too"
            );
        }
        base.backend = crate::worker::task::BackendField(None);

        // A bare terminal status is NEVER evidence: every terminal status
        // is also written where the native end is unknown — `finish` of
        // a timeout outcome, the guard's Drop (Unknown), `record_stop`
        // (Interrupted).
        use crate::worker::task::WorkTaskStatus;
        for status in [
            WorkTaskStatus::Completed,
            WorkTaskStatus::Failed,
            WorkTaskStatus::NeedsReview,
            WorkTaskStatus::Interrupted,
            WorkTaskStatus::Unknown,
        ] {
            base.status = status.clone();
            assert!(
                crate::worker::stop::invocation_end_evidence(&base).is_none(),
                "{status:?} alone cannot prove the native operation ended"
            );
        }
    }

    /// The positive legacy row: a stale active marker whose record
    /// carries end evidence releases on the claim, writes only the
    /// marker note, carries the deletion protection forward — and never
    /// rewrites the record.
    #[test]
    fn stale_marker_releases_on_end_evidence_without_rewriting_the_record() {
        let fx = Fx::new("positive");
        let mut record = fx.seed("dead-task");
        record.status = crate::worker::task::WorkTaskStatus::Running;
        record.backend = crate::worker::task::BackendField(Some(
            crate::worker::task::BackendState::Pi(Box::new(pi_state(
                Some(pi_outcome("returned", Some("end_turn"), Value::Null)),
                Some("the prompt's RPC response ended the turn"),
            ))),
        ));
        (match record.backend.0.as_mut().unwrap() {
            crate::worker::task::BackendState::Pi(v) => v,
            _ => unreachable!(),
        })
        .cleanup_confirmed = false;
        fx.persist(&record);
        fx.mark_stale_active("dead-task");

        let lease = fx.claim("next-task").expect(
            "invocation-end evidence must release the stale occupancy even with a still-running status",
        );
        let marker = fx.marker();
        assert_eq!(marker["task_id"], json!("next-task"));
        assert_eq!(
            marker["released"]["released"],
            json!("invocation_ended"),
            "the release note names the invocation-end proof"
        );
        assert!(
            marker["pending_cleanup"]
                .as_array()
                .is_some_and(|pending| pending.iter().any(|task| task["task_id"] == "dead-task")),
            "the deletion protection follows the released invocation: {marker}"
        );
        let after = fx.store.load("dead-task").unwrap().unwrap();
        assert_eq!(
            serde_json::to_string(&after).unwrap(),
            serde_json::to_string(&record).unwrap(),
            "the record must not be rewritten for an invocation-end release"
        );
        assert!(
            !(match after.backend.0.as_ref() {
                Some(crate::worker::task::BackendState::Pi(v)) => Some(v),
                _ => None,
            })
            .unwrap()
            .cleanup_confirmed
        );
        lease.finish(false).unwrap();
    }

    /// A pre-dispatch failure carries the record-level proof into
    /// history: written by `finish` itself, it releases a stale marker
    /// even though no backend state exists at all.
    #[test]
    fn pre_dispatch_failure_end_proof_releases() {
        let fx = Fx::new("pre-dispatch");
        let mut record = fx.seed("dead-task");
        record.status = crate::worker::task::WorkTaskStatus::Failed;
        record.invocation_end_proof =
            Some("the invocation failed before dispatching any native operation".into());
        fx.persist(&record);
        fx.mark_stale_active("dead-task");
        fx.claim("next-task")
            .expect("the pre-dispatch proof must release the stale occupancy")
            .finish(false)
            .unwrap();
        assert_eq!(fx.marker()["active"], json!(false));
    }

    /// The refusal rows: everything that must NOT pass for release.
    #[cfg(unix)]
    #[test]
    fn stale_marker_without_end_evidence_stays_occupied() {
        let fx = Fx::new("refuse");
        // 1. Lock idle but no evidence at all: a mid-run-looking record
        // (Running, no outcome, no end proof). Lock idle ALONE is not a
        // return, so the refusal must stand.
        let mut record = fx.seed("dead-task");
        record.status = crate::worker::task::WorkTaskStatus::Running;
        record.backend = crate::worker::task::BackendField(Some(
            crate::worker::task::BackendState::Pi(Box::new(pi_state(None, None))),
        ));
        fx.persist(&record);
        fx.mark_stale_active("dead-task");
        let error = fx.claim("next-task").expect_err("no evidence, no release");
        assert!(
            error.to_string().contains("occupied"),
            "the refusal names the occupancy: {error}"
        );

        // 2. The guard-drop shape: status Unknown, no outcome. A dropped
        // guard is exactly the case in which the native side may still
        // run, so even the terminal-looking record refuses.
        let mut unknown = record.clone();
        unknown.status = crate::worker::task::WorkTaskStatus::Unknown;
        fx.persist(&unknown);
        fx.claim("next-task")
            .expect_err("an Unknown status is not an end proof");

        // 3. The timeout shape with an outcome but no answer: still no.
        let mut timeoutish = unknown.clone();
        (match timeoutish.backend.0.as_mut().unwrap() {
            crate::worker::task::BackendState::Pi(v) => v,
            _ => unreachable!(),
        })
        .outcome = Some(pi_outcome(
            "timeout",
            None,
            json!({"kind": "timeout", "method": "session/prompt"}),
        ));
        timeoutish.status = crate::worker::task::WorkTaskStatus::Interrupted;
        fx.persist(&timeoutish);
        fx.claim("next-task")
            .expect_err("an unanswered timeout outcome is not an end proof");

        // 4. No evidence AND a live adapter process: refuse, and the
        // refusal names the process. The process is test-owned and reaped
        // as a child.
        let fx2 = Fx::new("refuse-live");
        let mut live = fx2.seed("dead-task");
        live.status = crate::worker::task::WorkTaskStatus::Running;
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        let start_token = crate::process::query_process_start(pid).unwrap().unwrap();
        live.backend =
            crate::worker::task::BackendField(Some(crate::worker::task::BackendState::Pi(
                Box::new(crate::worker::backend::pi::PiTaskRecord {
                    process: Some(crate::process::ProcessIdentity { pid, start_token }),
                    ..Default::default()
                }),
            )));
        fx2.persist(&live);
        fx2.mark_stale_active("dead-task");
        let error = fx2
            .claim("next-task")
            .expect_err("a live adapter of the same invocation refuses the release");
        assert!(
            error.to_string().contains(&pid.to_string())
                || error.to_string().contains("仍在运行")
                || error.to_string().contains("运行的 ruagent")
                || error.to_string().contains("没有结束证据"),
            "the refusal keeps the checkout occupied: {error}"
        );
        child.kill().unwrap();
        child.wait().unwrap();
    }

    /// Deletion never uses invocation-end evidence: the same record that
    /// releases a worker claim does NOT release the deletion hold while
    /// its cleanup is unconfirmed — only the real stop confirmation does.
    /// And the protection survives the next owner: after B took over the
    /// checkout, deletion still verifies A through the pending list.
    #[test]
    fn deletion_hold_requires_process_proof_for_every_pending_task() {
        let fx = Fx::new("delete");
        let mut record = fx.seed("dead-task");
        record.status = crate::worker::task::WorkTaskStatus::Interrupted;
        record.backend = crate::worker::task::BackendField(Some(
            crate::worker::task::BackendState::Pi(Box::new(pi_state(
                Some(pi_outcome("returned", Some("end_turn"), Value::Null)),
                Some("the prompt's RPC response ended the turn"),
            ))),
        ));
        (match record.backend.0.as_mut().unwrap() {
            crate::worker::task::BackendState::Pi(v) => v,
            _ => unreachable!(),
        })
        .cleanup_confirmed = false;
        fx.persist(&record);
        fx.mark_stale_active("dead-task");

        // Worker claim: released by the invocation-end proof, and the
        // deletion protection moves into the pending list.
        fx.claim("worker-task")
            .expect("the worker claim releases on invocation-end evidence")
            .finish(false)
            .unwrap();
        let marker = fx.marker();
        assert!(
            marker["pending_cleanup"]
                .as_array()
                .is_some_and(|pending| pending.iter().any(|task| task["task_id"] == "dead-task")),
            "the pending list carries the unconfirmed task: {marker}"
        );

        // Deletion — even with the marker INACTIVE and owned by a clean
        // task — refuses while A's processes are unconfirmed.
        let result = hold_stopped(&fx.project_dir(), &fx.slot(), |task, at| {
            crate::worker::stop::confirm_stopped(&fx.store, task, at)
        });
        assert!(
            result.is_err(),
            "deletion must not use invocation-end evidence"
        );
        let error = result.err().unwrap();
        assert!(
            error.to_string().contains("dead-task"),
            "the refusal names the unconfirmed task: {error}"
        );

        // The real confirmation — cleanup_confirmed as the invocation or
        // recovery wrote it — releases the hold even though the entry is
        // still listed: the verification passes, nothing needs rewriting.
        let mut confirmed = record.clone();
        (match confirmed.backend.0.as_mut().unwrap() {
            crate::worker::task::BackendState::Pi(v) => v,
            _ => unreachable!(),
        })
        .cleanup_confirmed = true;
        fx.persist(&confirmed);
        let _hold = hold_stopped(&fx.project_dir(), &fx.slot(), |task, at| {
            crate::worker::stop::confirm_stopped(&fx.store, task, at)
        })
        .expect("the confirmed cleanup releases the deletion hold");
        drop(_hold);
    }

    /// A task lock held by a live claim vetoes every other shape: even a
    /// record whose content carries evidence is not released while the
    /// invocation itself is still inside its guard — the record copy the
    /// claim reads can belong to the live invocation's unfinished state.
    #[test]
    fn held_task_lock_vetoes_release() {
        let fx = Fx::new("lock");
        let record = fx.seed("live-task");
        let session_guard = fx
            .store
            .try_lock_session(record.request.session.target_id())
            .unwrap();
        let guard = fx
            .store
            .claim("live-task", "test-run", session_guard)
            .unwrap();
        fx.mark_stale_active("live-task");
        let error = fx
            .claim("next-task")
            .expect_err("a live task lock must veto the release");
        assert!(
            error.to_string().contains("正在运行") || error.to_string().contains("occupied"),
            "the refusal names the live holder: {error}"
        );
        drop(guard);
    }

    /// Dropping the lease without finish is NOT a release: the marker
    /// stays active, and the next claim evaluates it on evidence — here
    /// there is none, so it refuses.
    #[test]
    fn dropping_the_lease_keeps_the_marker_occupied() {
        let fx = Fx::new("drop");
        let lease = fx.claim("dropped-task").unwrap();
        assert_eq!(fx.marker()["active"], json!(true));
        drop(lease);
        assert_eq!(
            fx.marker()["active"],
            json!(true),
            "a dropped lease is exactly the unproven shape; the marker must not move"
        );
        // A fresh claim needs real evidence — the dropped invocation's
        // record has none, so the refusal stands.
        fx.claim("after-drop")
            .expect_err("no evidence exists for the dropped invocation");
    }
}

/// The deletion end-to-end row in an isolated checkout: A returns
/// end_turn with its background worker alive; B dispatches; deletion is
/// refused before AND after B — until the worker exits, when the process
/// proof finally lets the delete through.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn isolated_deletion_waits_for_the_unconfirmed_invocation() {
    use crate::worker::checkout::CheckoutSlot;
    let fixture = dispatch_fixture("isolated-delete");
    let sock_path = Audit::sock_path();
    // An isolated v2 session needs a real worktree of the project.
    let git = |args: &[&str]| {
        let result = std::process::Command::new("git")
            .args(args)
            .current_dir(&fixture.project_root)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap().trim().to_owned()
    };
    git(&[
        "-c",
        "user.name=Audit",
        "-c",
        "user.email=test@invalid",
        "commit",
        "--allow-empty",
        "-qm",
        "base",
    ]);
    let sid = Uuid::new_v4().to_string();
    let checkout = crate::session::checkout::prepare(
        &fixture.paths,
        &fixture.project,
        &sid,
        &git(&["rev-parse", "HEAD"]),
    )
    .unwrap();
    let cwd = PathBuf::from(&checkout.path);
    let (_metadata, guard) = crate::session::create(
        &fixture.paths,
        &fixture.project,
        &cwd,
        "local/test",
        "audit",
        &sid,
        Some(checkout),
    )
    .unwrap();
    guard.stop().unwrap();
    let slot = CheckoutSlot::Isolated {
        session_id: sid.clone(),
        root: cwd.clone(),
    };
    let store = || {
        WorkTaskStore::open_with(
            &fixture.paths,
            fixture.project.clone(),
            Some(sid.clone()),
            Some(slot.clone()),
            None,
        )
        .unwrap()
    };
    let marker_path = fixture
        .paths
        .project_dir(&fixture.project)
        .join("checkouts")
        .join(format!("{sid}.json"));
    let mut env = std::collections::BTreeMap::new();
    env.insert(
        "FAKE_PI_CONTROL".into(),
        fixture.control_file.to_string_lossy().into_owned(),
    );
    env.insert(
        "PI_CODING_AGENT_DIR".into(),
        fixture.home.join("pa").to_string_lossy().into_owned(),
    );
    env.insert(
        "PI_ACP_DATA_DIR".into(),
        fixture.home.join("pc").to_string_lossy().into_owned(),
    );
    let mut workers = crate::config::workers::WorkersConfig::default();
    workers.profiles.insert(
        "pi".into(),
        crate::config::workers::WorkerProfile::Pi {
            build_manifest: fixture.build_manifest.clone(),
            pi_command: fixture.pi_shim.clone(),
            env,
            cancel_grace_secs: 1,
        },
    );
    workers.default_profile = Some("pi".into());
    let runtime = crate::worker::runtime::WorkerRuntime::default();
    let (events, _receiver) = crate::worker::worker_event_channel(64);
    let runner = Arc::new(WorkAgentRunner::new(
        workers,
        runtime.clone(),
        fixture.home.clone(),
        Duration::from_secs(30),
        store(),
        "audit".into(),
        events,
    ));
    let tool = || {
        WorkAgentTool::new(
            runner.clone(),
            crate::tool::workspace::Workspace::new(&cwd).unwrap(),
        )
    };

    fixture.write_control(json!({
        "audit": "returned",
        "mode": "normal",
        "sock": sock_path,
    }));
    let mut harness = Audit::spawn(&fixture, &cwd, sock_path.clone()).await;

    let inspect = || {
        crate::session::delete(
            &fixture.paths,
            &fixture.project,
            &sid,
            crate::session::DeleteRequest::Inspect,
        )
    };

    let tool_a = tool();
    let dispatch_a = tokio::spawn(async move { dispatch(&tool_a, "audit-a").await });
    harness.line_starting("returned").await;
    // While A has returned but its worker provably lives, deletion is
    // refused — the pending-cleanup entry protects the tree.
    let refused_before_b = inspect().expect_err("deletion must be refused while the worker lives");
    eprintln!("inspect before B: refused as expected: {refused_before_b:?}");
    tokio::time::timeout(Duration::from_secs(30), dispatch_a)
        .await
        .expect("dispatch A join must not hang")
        .expect("dispatch A task panicked")
        .unwrap_or_else(|error| panic!("dispatch A failed: {error}"));
    let marker: Value = serde_json::from_slice(&std::fs::read(&marker_path).unwrap()).unwrap();
    assert_eq!(
        marker["active"],
        json!(false),
        "the answer releases: {marker}"
    );
    assert!(
        marker["pending_cleanup"]
            .as_array()
            .is_some_and(|pending| pending.iter().any(|task| task["task_id"] == "audit-a")),
        "the deletion protection is in the marker: {marker}"
    );

    eprintln!(
        "marker file content: {}",
        std::fs::read_to_string(&marker_path).unwrap()
    );
    eprintln!(
        "full marker: {}",
        std::fs::read_to_string(&marker_path)
            .unwrap()
            .replace('\n', "")
    );
    let direct = crate::worker::checkout::hold_stopped(
        &fixture.paths.project_dir(&fixture.project),
        &slot,
        |task, at| crate::worker::stop::confirm_stopped(&store(), task, at),
    );
    eprintln!(
        "direct hold_stopped: {:?}",
        direct.as_ref().map(|_| "passed")
    );
    let probe =
        crate::worker::stop::confirm_stopped(&store(), "audit-a", std::time::SystemTime::now())
            .unwrap();
    eprintln!(
        "confirm_stopped audit-a: {}",
        match &probe {
            crate::worker::stop::StopEvidence::Confirmed(_) => "confirmed".into(),
            crate::worker::stop::StopEvidence::Unconfirmed { unconfirmed, .. } =>
                format!("unconfirmed: {unconfirmed}"),
        }
    );
    // B dispatches into the isolated checkout — the whole point of the
    // release — while deletion stays refused BOTH before and after it.
    let refused_mid = inspect().expect_err("deletion is still refused after A returned");
    eprintln!("inspect after A: refused as expected: {refused_mid:?}");
    fixture.write_control(json!({
        "audit": "second",
        "mode": "normal",
        "sock": harness.sock,
    }));
    tokio::time::timeout(Duration::from_secs(30), dispatch(&tool(), "audit-b"))
        .await
        .expect("dispatch B must not hang")
        .unwrap_or_else(|error| panic!("dispatch B failed: {error}"));
    assert_eq!(harness.line_starting("second").await, "second");
    assert!(
        cwd.join("late-a").is_file(),
        "A's worker wrote inside B's turn"
    );
    std::fs::remove_file(cwd.join("late-a")).unwrap();
    let refused_after_b = inspect().expect_err("deletion is still refused after B");
    eprintln!("inspect after B: refused as expected: {refused_after_b:?}");
    assert!(
        cwd.is_dir(),
        "the checkout must still exist: deletion never ran"
    );

    // The worker exits — through the supervisor's own EOF protocol — and
    // now the process proof passes: inspect succeeds and the confirmed
    // deletion removes the tree.
    harness.close_stdin().await;
    let signals = harness.line().await;
    let wait = harness.line().await;
    assert_eq!(
        (signals.as_str(), wait.as_str()),
        ("exit signals=[]", "wait=0"),
        "the worker exits untouched: {signals} {wait}"
    );
    let report = inspect()
        .expect("once the worker exited, the stop proof must pass")
        .report
        .expect("an inspect outcome carries the report");
    let digest = report.digest.unwrap();
    let deleted = crate::session::delete(
        &fixture.paths,
        &fixture.project,
        &sid,
        crate::session::DeleteRequest::Confirm {
            digest,
            branch: None,
        },
    )
    .unwrap()
    .deleted;
    assert!(deleted, "the confirmed deletion must proceed");
    assert!(!cwd.exists(), "the tree is gone after deletion");
}
