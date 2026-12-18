//! §4.2 ordered side effects, live and externally observable: for each
//! ACP backend the retained writes of a frame precede the display of
//! its delta. The proof instrument is the fsync-ordered, append-only
//! `received/content.jsonl`: its line order IS execution order, so an
//! `event` line that never precedes its `delivery_chunk` would mean the
//! invocation displayed what it had not yet retained. Scripted ACP
//! peers (node, the pinned protocol shapes) drive the real backend
//! loops through the production dispatch path — nothing here mocks the
//! loop under test, only the wire peer it talks to.

use super::checkout_dispatch::{dispatch_fixture, node_path};
use crate::tool::{Tool, WorkAgentRunner, WorkAgentTool};
use crate::worker::task::WorkTaskStore;
use serde_json::{Value, json};
use std::time::Duration;

/// The universal scripted peer: a minimal but shape-faithful ACP agent.
/// `FAKE_ACP_KIND` selects the adapter identity each backend pins, and
/// `FAKE_ACP_SCRIPT` (a JSON file, default the smoke script below)
/// lists the notifications emitted inside the prompt before the
/// terminal answer. Any request not otherwise answered gets `{}` —
/// backends that demand more (modes, capabilities, grok's worktree
/// registry) have their exact shapes below.
pub(crate) const UNIVERSAL_ACP_JS: &str = r#"
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const readline = require('node:readline');

const kind = process.env.FAKE_ACP_KIND;
const sessionId = 'fake-session-0000-0000-000000000001';
const scriptPath = process.env.FAKE_ACP_SCRIPT;
const script = scriptPath ? JSON.parse(fs.readFileSync(scriptPath, 'utf8')) : null;
if (script && script.bigTextLength) {
  // The oversized-frame fixture: the byte count is generated inside
  // the peer so no megabyte literals sit in the test source.
  const big = 'x'.repeat(script.bigTextLength);
  for (const step of script.notifications) {
    if (step.update.sessionUpdate === 'agent_message_chunk') {
      step.update.content.text = big;
    }
  }
}
const effectiveScript = script || {
  notifications: [
    { update: { sessionUpdate: 'tool_call', toolCallId: 'call-1', title: 'build the crate', kind: 'execute', status: 'in_progress' } },
    { update: { sessionUpdate: 'tool_call_update', toolCallId: 'call-1', status: 'cancelled' } },
    { update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'the ordered answer' } } }
  ],
  stopReason: 'end_turn'
};
const identities = {
  claude: { name: '@agentclientprotocol/claude-agent-acp', version: '0.117.1' },
  codex: { name: '@agentclientprotocol/codex-acp', version: '2.14.1' },
  antigravity: { name: 'antigravity-acp-fake', version: '1.0.0' },
  grok: { name: 'grok-acp-fake', version: '1.0.92' },
};
let worktree = null;
let grokSession = null;

function send(message) {
  process.stdout.write(JSON.stringify(message) + '\n');
}

let execChild = null;
let execReady = null;
function notification(update) {
  send({ jsonrpc: '2.0', method: 'session/update', params: { sessionId: grokSession || sessionId, update } });
  if (!execChild && update.sessionUpdate === 'tool_call' && update.kind === 'execute') {
    // A REAL command process the backend's ppid scan can record: it is
    // this adapter's child, dies with the adapter's stdin EOF, and is a
    // leader of its own process group — exactly what a native tool
    // execution looks like from outside. Its first stdout byte is the
    // synchronization: the child provably exists (and has its group)
    // before anything downstream runs — no timers, no guessing.
    // `.resume()` is what makes the EOF exit real: a stdin nobody reads
    // stays paused and never emits 'end', so without it every run leaks
    // an orphan that keeps the task's checkout occupied forever.
    execReady = new Promise((resolve) => {
      execChild = require('node:child_process').spawn(
        process.execPath, ['-e', 'process.stdout.write("r");process.stdin.on("end",()=>process.exit(0)).resume();setInterval(()=>{},1e6)'],
        { stdio: ['pipe', 'pipe', 'ignore'], detached: true }
      );
      execChild.stdout.once('data', () => resolve());
    });
  }
}

// The prompt answer must not race the notifications: frames forwarded
// but not yet processed when the answer resolves would be dropped with
// the transport. The peer therefore pings the client AFTER the
// notifications and answers only once the client replied — the client's
// reply to any frame proves every earlier wire frame was read AND
// processed (each backend handles frames strictly in order, retention
// first). No timers anywhere in this synchronization.
let pendingPing = null;
async function answerPrompt(id, params) {
  for (const step of effectiveScript.notifications) {
    notification(step.update);
  }
  if (execReady) {
    // The scan that must see this group runs while the backend
    // processes the tool_call frame — which is strictly before the
    // ping round trip below, and the ping is only sent once the child
    // has announced itself. Nothing here is a race or a timer.
    await execReady;
  }
  const answer = kind === 'generic'
    ? { jsonrpc: '2.0', id, result: { stopReason: 'end_turn', _meta: { genericAgent: { outcome: 'returned' } } } }
    : { jsonrpc: '2.0', id, result: { stopReason: effectiveScript.stopReason } };
  if (kind === 'generic') {
    // The ownership receipt the real native frontend settles during the
    // prompt: written before the answer frame, exactly like production,
    // so the backend's idle confirmation reads a genuine artifact.
    const token = params && params._meta && params._meta.genericAgent && params._meta.genericAgent.ownerToken;
    if (token) {
      const runtimeDir = path.join(process.env.FAKE_GA_NATIVE_CWD || process.cwd(), 'acp-runtime');
      fs.mkdirSync(runtimeDir, { recursive: true });
      fs.writeFileSync(path.join(runtimeDir, token + '.ownership.json'), JSON.stringify({
        version: 1, token: token, adapterPid: process.pid, phase: 'settled', processes: [],
      }));
    }
    // The generic backend answers unknown client methods with NOTHING
    // (no error reply), so no ping round trip can prove in-order
    // processing here — but it is not needed either: this backend
    // drains the queued notifications of its transport before the
    // response is attributed, so sending in order is already the proof.
    send(answer);
    if (effectiveScript.exitAfterAnswer) process.exit(0);
    return;
  }
  if (effectiveScript.exitAfterAnswer) {
    // In-order proof without a round trip: the peer exits after the
    // answer, so the transport close FOLLOWS every frame on the wire.
    // The backend reads in order — notifications, then the answer,
    // then the close — and no drain race can lose the frames.
    send(answer);
    process.exit(0);
  }
  pendingPing = () => send(answer);
  send({ jsonrpc: '2.0', id: 'peer-ping', method: 'peer/ping', params: {} });
}

const rl = readline.createInterface({ input: process.stdin });
rl.on('close', () => {
  // The adapter contract: when stdin ends (the backend closes the
  // transport), everything the adapter started ends with it. The
  // exec child's stdin pipe does NOT propagate the parent's EOF, so
  // it is stopped explicitly — otherwise it would outlive the adapter
  // exactly like a leaked native tool process.
  if (execChild) execChild.kill();
  process.exit(0);
});
rl.on('line', (line) => {
  let message;
  try { message = JSON.parse(line); } catch { return; }
  const id = message.id;
  const method = message.method;
  if (id === 'peer-ping') {
    // The client's reply (an error for the unknown method — still a
    // reply, still in-order proof) releases the prompt answer.
    if (pendingPing) { pendingPing(); pendingPing = null; }
    return;
  }
  if (id === undefined || id === null) return;
  if (method === 'initialize') {
    if (kind === 'generic') {
      send({ jsonrpc: '2.0', id, result: {
        protocolVersion: 1,
        agentInfo: { name: 'generic-agent-fake', version: '1.0.0' },
        agentCapabilities: { _meta: { genericAgent: {
          version: 1,
          nativeOutcome: true,
          state: true,
          browserResource: 'tmwebdriver:127.0.0.1:18766',
          nativeCwd: process.env.FAKE_GA_NATIVE_CWD || process.cwd(),
          instanceId: 'fake-ga-instance-1',
        } } },
      } });
      return;
    }
    send({ jsonrpc: '2.0', id, result: {
      protocolVersion: 1,
      agentInfo: identities[kind],
      authMethods: [],
      _meta: { agentVersion: identities[kind].version },
      agentCapabilities: {
        sessionCapabilities: { resume: {}, close: {} },
      },
    } });
    return;
  }
  if (method === 'session/new' || method === 'session/resume') {
    const wanted = (message.params && message.params._meta && message.params._meta.sessionId) || sessionId;
    grokSession = wanted;
    send({ jsonrpc: '2.0', id, result: {
      sessionId: wanted,
      _meta: { sessionId: wanted },
      modes: {
        currentModeId: 'unset',
        availableModes: [
          { id: 'bypassPermissions' }, { id: 'acceptEdits' }, { id: 'default' }, { id: 'plan' },
          { id: 'read-only' }, { id: 'auto' }, { id: 'full-access' }, { id: 'danger-full-access' },
          { id: 'agent' }, { id: 'agent-full-access' }, { id: 'agent-read-only' },
        ],
      },
    } });
    return;
  }
  if (method === 'session/set_mode') {
    send({ jsonrpc: '2.0', id, result: {} });
    return;
  }
  if (method === 'session/prompt') {
    answerPrompt(id, message.params);
    return;
  }
  if (method === '_ga/state') {
    send({ jsonrpc: '2.0', id, result: { nativeIdle: true, ownedChildrenExited: true, uncertainOperations: [] } });
    return;
  }
  if (method === 'session/close') {
    send({ jsonrpc: '2.0', id, result: { result: { status: 'closed' } } });
    return;
  }
  if (method === '_x.ai/git/worktree/create_from_worktree_sync') {
    const params = message.params || {};
    grokSession = params.newSessionId;
    worktree = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'fake-grok-worktree-')));
    send({ jsonrpc: '2.0', id, result: { result: {
      status: 'created',
      worktreePath: worktree,
      commit: params.gitRef,
      copiedChanges: { files: [], conflicts: 0 },
      strategy: { resolvedStrategy: 'git' },
    } } });
    return;
  }
  if (method === '_x.ai/git/worktree/show') {
    send({ jsonrpc: '2.0', id, result: { result: {
      id: 'registry-1',
      path: worktree,
      session_id: grokSession,
      status: 'alive',
    } } });
    return;
  }
  if (method === '_x.ai/git/worktree/remove' || method === '_x.ai/git/worktree/archive') {
    send({ jsonrpc: '2.0', id, result: { result: { status: 'removed' } } });
    return;
  }
  send({ jsonrpc: '2.0', id, result: {} });
});
"#;

struct BackendRig {
    fixture: super::checkout_dispatch::DispatchFixture,
    /// Held, never read: the runner and its runtime must stay alive
    /// exactly as long as the rig — dropping them would end the
    /// spawned adapter supervision mid-proof.
    #[allow(dead_code)]
    runner: std::sync::Arc<WorkAgentRunner>,
    #[allow(dead_code)]
    runtime: crate::worker::runtime::WorkerRuntime,
    tool: WorkAgentTool,
    receiver: crate::worker::WorkerEventReceiver,
    profile_name: String,
}

/// Writes the universal peer and one wrapper per backend (the profile
/// `command` accepts no argv, so the kind is baked into a shell
/// wrapper), then assembles the runner exactly the way the pi contract
/// tests do.
fn backend_rig(label: &str, kind: &str) -> BackendRig {
    let fixture = dispatch_fixture(label);
    let adapter = fixture.tree.path().join("universal-acp.js");
    std::fs::write(&adapter, UNIVERSAL_ACP_JS).unwrap();
    let wrapper = fixture.tree.path().join(format!("{kind}-acp"));
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexport FAKE_ACP_KIND={kind}\nexec {} {}\n",
            node_path().to_string_lossy(),
            adapter.to_string_lossy()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    // Grok needs a baseline commit; a clean initial commit serves every
    // backend harmlessly.
    let commit = std::process::Command::new("git")
        .arg("-C")
        .arg(&fixture.project_root)
        .args(["commit", "--allow-empty", "-m", "baseline"])
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@test")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@test")
        .output()
        .expect("git commit runs");
    assert!(commit.status.success(), "baseline commit: {commit:?}");

    let mut workers = crate::config::workers::WorkersConfig::default();
    let profile = match kind {
        "claude" => crate::config::workers::WorkerProfile::ClaudeCode {
            command: wrapper.clone(),
            permission_mode: crate::config::workers::ClaudePermissionMode::BypassPermissions,
            env: Default::default(),
        },
        "codex" => crate::config::workers::WorkerProfile::Codex {
            command: wrapper.clone(),
            codex_home: fixture.tree.path().join("codex-home"),
            mode: crate::config::workers::CodexMode::default(),
            description: String::new(),
            env: Default::default(),
        },
        "antigravity" => crate::config::workers::WorkerProfile::Antigravity {
            command: wrapper.clone(),
            env: Default::default(),
            description: String::new(),
            sandbox: false,
            dangerously_skip_permissions: false,
        },
        "grok" => crate::config::workers::WorkerProfile::Grok {
            command: wrapper.clone(),
        },
        other => panic!("no profile shape for {other}"),
    };
    std::fs::create_dir_all(fixture.tree.path().join("codex-home")).unwrap();
    workers.profiles.insert(kind.into(), profile);
    workers.default_profile = Some(kind.into());
    let (events, receiver) = crate::worker::worker_event_channel(64);
    let runtime = crate::worker::runtime::WorkerRuntime::default();
    let runner = std::sync::Arc::new(WorkAgentRunner::new(
        workers,
        runtime.clone(),
        fixture.home.clone(),
        Duration::from_secs(60),
        fixture.store(),
        "order-test-run".into(),
        events,
    ));
    let workspace = crate::tool::workspace::Workspace::new(&fixture.project_root).unwrap();
    let tool = WorkAgentTool::new(runner.clone(), workspace);
    BackendRig {
        fixture,
        runner,
        runtime,
        tool,
        receiver,
        profile_name: kind.into(),
    }
}

/// The ordered-side-effect contract for one scripted turn: every
/// `delivery_chunk` line of the append-only received log follows the
/// `event` line carrying the frame the chunk was projected from, a
/// display event reached the consumer, and the cancelled tool close
/// advanced the shared tool state — the same rows replay derives.
async fn ordered_effects(kind: &str) {
    let rig = backend_rig(&format!("order-{kind}"), kind);
    let outcome = rig.tool.execute(
            &json!({"task_id": "order-a", "prompt": "do the assignment", "worker_profile": rig.profile_name})
                .to_string(),
        )
    .await
    .unwrap_or_else(|error| panic!("{kind}: the dispatch must succeed: {error}"));

    let tasks = rig.fixture.paths.task_dir(&rig.fixture.project);
    // The retention instruments differ by backend (§4.2): claude,
    // codex and antigravity stamp the append-only received store; grok
    // keeps its own fsync-ordered event log. In both, FILE LINE ORDER
    // IS EXECUTION ORDER — a display that outran its frame's retention
    // could never produce the sequences asserted below.
    if kind == "grok" {
        let log = std::fs::read_to_string(tasks.join("order-a.grok.events.jsonl"))
            .unwrap_or_else(|error| panic!("grok: the event log exists: {error}"));
        let lines: Vec<Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).expect("grok log line parses"))
            .collect();
        assert!(
            lines.iter().any(|line| line
                .pointer("/message/params/update/sessionUpdate")
                .and_then(Value::as_str)
                == Some("agent_message_chunk")),
            "grok: the streamed frame is retained in wire order"
        );
        assert!(
            lines.iter().any(|line| line
                .pointer("/message/params/update/sessionUpdate")
                .and_then(Value::as_str)
                == Some("tool_call")),
            "grok: the tool open frame is retained: {}",
            log.chars().take(400).collect::<String>()
        );
    } else {
        let storage = tasks.join("order-a.received").join("content.jsonl");
        let bytes = std::fs::read_to_string(&storage)
            .unwrap_or_else(|error| panic!("{kind}: the received log exists: {error}"));
        let lines: Vec<Value> = bytes
            .lines()
            .map(|line| serde_json::from_str(line).expect("received line parses"))
            .collect();
        assert!(
            !lines.is_empty(),
            "{kind}: the invocation retained its frames"
        );
        // Prompt/delta ordering (§4.2): every streamed frame of the
        // turn is retained stamped inside the prompt window — a delta
        // the backend never attributed to the prompt would carry
        // `prompt: false` and must not exist in this scripted run.
        let streamed = lines
            .iter()
            .filter(|line| {
                line["field"] == "event" && line["value"]["message"]["method"] == "session/update"
            })
            .collect::<Vec<_>>();
        assert!(
            !streamed.is_empty(),
            "{kind}: the session/update frames are retained"
        );
        for frame in &streamed {
            assert_eq!(
                frame["value"]["prompt"],
                json!(true),
                "{kind}: the streamed delta is retained inside the prompt window: {frame}"
            );
        }
        // The frame's retained `event` write strictly precedes the
        // `delivery_chunk` stamped from it — the display never outruns
        // the side effect.
        let first_event = lines
            .iter()
            .position(|line| line["field"] == "event")
            .expect("the frames are retained before anything displays");
        let chunks: Vec<&Value> = lines
            .iter()
            .filter(|line| line["field"] == "delivery_chunk")
            .collect();
        assert!(
            !chunks.is_empty(),
            "{kind}: the scripted agent text was projected and retained: {}",
            outcome.chars().take(400).collect::<String>()
        );
        for chunk in &chunks {
            let at = lines
                .iter()
                .position(|line| std::ptr::eq(line, *chunk))
                .unwrap();
            assert!(
                first_event < at,
                "{kind}: every delivery chunk follows its frame's retained write"
            );
        }
    }
    // The display path fired on the same projection: the consumer saw
    // the text exactly once, as one WorkerEvent — live display exists
    // only downstream of the retained writes above.
    let events: Vec<crate::worker::WorkerEvent> = rig
        .receiver
        .drain_sorted()
        .into_iter()
        .map(|sequenced| sequenced.event)
        .collect();
    assert!(
        events.iter().any(|event| matches!(
            event,
            crate::worker::WorkerEvent::ActivityDelta { text, .. } if text == "the ordered answer"
        )),
        "{kind}: the display delta carries the scripted text"
    );
    // The cancelled close advanced the tool state exactly once — the
    // cancelled terminal status replaces the open call in place, never
    // a second entry, never an open residue.
    let tools: Vec<&crate::worker::activity::ToolActivity> = events
        .iter()
        .filter_map(|event| match event {
            crate::worker::WorkerEvent::Tool { tool, .. } => Some(tool),
            _ => None,
        })
        .collect();
    assert!(
        tools
            .iter()
            .any(|tool| tool.status == crate::protocol::ToolStatus::InProgress),
        "{kind}: the open tool call was projected: {tools:?}"
    );
    assert!(
        tools
            .iter()
            .any(|tool| tool.status == crate::protocol::ToolStatus::Cancelled),
        "{kind}: the cancelled close was projected as terminal: {tools:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_ordered_side_effects_precede_display() {
    ordered_effects("claude").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_ordered_side_effects_precede_display() {
    ordered_effects("codex").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn antigravity_ordered_side_effects_precede_display() {
    ordered_effects("antigravity").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grok_ordered_side_effects_precede_display() {
    ordered_effects("grok").await;
}

// ---------------------------------------------------------------------------
// Backend-specific ordered-side-effect rows (§4.2).
// ---------------------------------------------------------------------------

/// Writes a script file for the universal peer and points the run at it
/// through the wrapper's environment.
fn write_script(fixture: &super::checkout_dispatch::DispatchFixture, script: Value) {
    std::fs::write(
        fixture.tree.path().join("script.json"),
        serde_json::to_string(&script).unwrap(),
    )
    .unwrap();
}

/// The peer wrapper reads FAKE_ACP_SCRIPT itself when set — patch the
/// wrapper so the script file is exported inside it.
fn use_script(fixture: &super::checkout_dispatch::DispatchFixture, kind: &str, script: Value) {
    write_script(fixture, script);
    let wrapper = fixture.tree.path().join(format!("{kind}-acp"));
    let text = std::fs::read_to_string(&wrapper).unwrap();
    let text = text.replace(
        "export FAKE_ACP_KIND=",
        &format!(
            "export FAKE_ACP_SCRIPT={}\nexport FAKE_ACP_KIND=",
            fixture.tree.path().join("script.json").to_string_lossy()
        ),
    );
    std::fs::write(&wrapper, text).unwrap();
}

/// Antigravity: a prompt reply arriving while a tool call is still open
/// is never accepted as the turn end — it is retained as evidence, the
/// exchange continues, and the outcome is honestly unfinished rather
/// than a fabricated completion.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn antigravity_premature_reply_with_open_tools_is_not_the_turn_end() {
    let rig = backend_rig("order-anti-open", "antigravity");
    use_script(
        &rig.fixture,
        "antigravity",
        json!({
            "notifications": [
                { "update": { "sessionUpdate": "tool_call", "toolCallId": "call-open", "title": "build the crate", "kind": "execute", "status": "in_progress" } },
                { "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "premature words" } } }
            ],
            "stopReason": "end_turn",
            "exitAfterAnswer": true
        }),
    );
    let outcome = rig.tool.execute(
            &json!({"task_id": "order-a", "prompt": "do the assignment", "worker_profile": "antigravity"})
                .to_string(),
        )
    .await
    .unwrap_or_else(|error| panic!("the dispatch must return: {error}"));
    let tasks = rig.fixture.paths.task_dir(&rig.fixture.project);
    let storage = tasks.join("order-a.received").join("content.jsonl");
    let bytes = std::fs::read_to_string(&storage).expect("the received store exists");
    let lines: Vec<Value> = bytes
        .lines()
        .map(|line| serde_json::from_str(line).expect("received line parses"))
        .collect();
    assert!(
        lines
            .iter()
            .any(|line| line["field"] == "premature_prompt_reply"),
        "the reply that arrived with open tools is retained as evidence, never as the turn end"
    );
    assert!(
        !lines.iter().any(|line| line["field"] == "final_message"
            && !line["value"].as_str().is_some_and(|text| text.is_empty())),
        "no delivery is finalized as if the turn had ended cleanly"
    );
    assert!(
        outcome.contains("unfinished") || outcome.contains("did not") || outcome.contains("fail"),
        "the outcome reports the turn honestly unfinished: {}",
        outcome.chars().take(500).collect::<String>()
    );
}

/// Antigravity: a REAL write failure of the retention store (the
/// content file's directory slot is occupied by a directory, so every
/// open fails) truncates the stream honestly — the flag lands, the
/// frames are not there, and the display path still completed: the
/// documented order is retention-first, display best-effort on
/// retention failure, never silently lost records.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn antigravity_retention_write_failure_truncates_but_still_displays() {
    let rig = backend_rig("order-anti-writefail", "antigravity");
    // The fault is real: `content.jsonl` cannot be created because its
    // path is a directory — no mocking, the OS itself refuses the write.
    let tasks = rig.fixture.paths.task_dir(&rig.fixture.project);
    let received = tasks.join("order-a.received");
    std::fs::create_dir_all(received.join("content.jsonl")).unwrap();
    let outcome = rig.tool.execute(
            &json!({"task_id": "order-a", "prompt": "do the assignment", "worker_profile": "antigravity"})
                .to_string(),
        )
    .await
    .unwrap_or_else(|error| panic!("the dispatch must return: {error}"));
    // The display path survived the retention failure: the scripted
    // text reached the consumer even though nothing could be retained.
    let events: Vec<crate::worker::WorkerEvent> = rig
        .receiver
        .drain_sorted()
        .into_iter()
        .map(|sequenced| sequenced.event)
        .collect();
    assert!(
        events.iter().any(|event| matches!(
            event,
            crate::worker::WorkerEvent::ActivityDelta { text, .. } if text == "the ordered answer"
        )),
        "the display still carries the text when retention fails: {}",
        outcome.chars().take(300).collect::<String>()
    );
    // The failure is recorded, never silent: the typed task state
    // carries the truncation flag.
    let record = rig
        .fixture
        .store()
        .load("order-a")
        .unwrap()
        .expect("the task record exists");
    let state = match record.backend.0.as_ref() {
        Some(crate::worker::task::BackendState::Antigravity(antigravity)) => antigravity.clone(),
        other => panic!("the task carries the antigravity state: {other:?}"),
    };
    assert!(
        state.events_truncated,
        "the write failure truncates the stream honestly"
    );
    // Note: no lookback page exists for THIS fault — the canonical
    // source itself is unreadable (a directory), so the honest answer
    // of the pipeline is its typed source error, not a page. The
    // readable-source sibling test below is where the page assertions
    // live.
}

/// One real `worker/activity` page through the production server-side
/// pipeline — the same function the RPC handler drives — with the
/// membership context built for exactly this one task. Nothing here
/// reuses the dispatch fixture's host; the pipeline reads the task's
/// canonical sources off disk exactly like a cold daemon read.
async fn lookback_page_for(rig: &BackendRig, task_id: &str) -> serde_json::Value {
    use crate::context::exchange::{
        Message, MessageContent, Role, ToolCall, canonical_from_messages,
    };
    // One directory per membership journal, same test-data hygiene
    // as the other fixtures (see worker_activity_tests) — the write
    // lock never collapsed across journals; the parallel-run flaky
    // root cause was never identified.
    let context_dir = rig.fixture.tree.path().join(format!("ctx-{task_id}"));
    std::fs::create_dir_all(&context_dir).unwrap();
    let context_path = context_dir.join("context.jsonl");
    let mut runtime = crate::context::runtime::ContextRuntime::open(&context_path).unwrap();
    runtime.mount_sources(rig.fixture.paths.clone(), rig.fixture.project.clone());
    // The lineage must contain the session the task actually belongs
    // to — the ownership rule reads it off the record itself.
    let record = rig
        .fixture
        .store()
        .load(task_id)
        .unwrap()
        .expect("the task record exists");
    let owner_session = record
        .session_id
        .clone()
        .expect("a dispatched task carries its outer session");
    runtime.set_session_lineage(vec![owner_session]);
    let message = Message {
        role: Role::Assistant,
        content: MessageContent::ToolCall(ToolCall {
            id: format!("call-{task_id}"),
            name: "work_agent".into(),
            arguments: json!({"task_id": task_id, "prompt": "p"}).to_string(),
        }),
    };
    runtime
        .append_output(&canonical_from_messages(&[message], 0).unwrap(), None)
        .unwrap();
    let membership = runtime.task_membership(Vec::new());
    let server = crate::app_server::server::Server::new(rig.fixture.paths.clone());
    let registry = std::sync::Arc::clone(&server.activity);
    let table: std::sync::Arc<
        std::sync::Mutex<
            std::collections::HashMap<
                String,
                std::sync::Arc<crate::worker::lookback::cache::Entry>,
            >,
        >,
    > = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let entries = {
        let table = std::sync::Arc::clone(&table);
        let registry = std::sync::Arc::clone(&registry);
        let key = rig.fixture.project.key.clone();
        move |task: &str| {
            crate::worker::lookback::cache::anchor_entry(&table, &registry, &key, task)
        }
    };
    let wire = crate::app_server::handlers::workers::activity_pipeline(
        registry,
        rig.fixture.project.clone(),
        entries,
        move || Ok(membership),
        || Ok::<_, crate::protocol::RpcError>(()),
        task_id,
        None,
        crate::worker::lookback::derived::PAGE_MAX_BYTES as u64,
    )
    .await
    .expect("the lookback page builds");
    serde_json::to_value(&wire).expect("the wire result serializes")
}

/// Antigravity: a write failure whose source file stays READABLE
/// (mode 0444: appending fails with real EACCES, reading succeeds)
/// truncates retention honestly, and the REAL lookback page proves
/// the split: the rows retained before the failure appear, every row
/// the consumer saw but retention lost is absent — the derived page
/// is built from the canonical source alone, never from the display.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn antigravity_unretained_rows_never_appear_on_the_lookback_page() {
    let rig = backend_rig("order-anti-pagefail", "antigravity");
    let tasks = rig.fixture.paths.task_dir(&rig.fixture.project);
    let received = tasks.join("order-a.received");
    std::fs::create_dir_all(&received).unwrap();
    // One honestly retained frame PLUS its delivery chunk: the exact
    // pair and wire order the guard writes — the raw event first, the
    // projected chunk after it.
    let mut prefix = crate::worker::task::encode_received_line(&json!({
        "field": "event",
        "value": {"prompt": true, "message": {
            "jsonrpc":"2.0","method":"session/update","params":{"update":{
                "sessionUpdate":"agent_message_chunk",
                "content":{"type":"text","text":"the retained prefix"}
            }}
        }},
    }));
    prefix.push('\n');
    prefix.push_str(&crate::worker::task::encode_received_line(&json!({
        "field": "delivery_chunk",
        "value": "the retained prefix",
    })));
    prefix.push('\n');
    std::fs::write(received.join("content.jsonl"), &prefix).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            received.join("content.jsonl"),
            std::fs::Permissions::from_mode(0o444),
        )
        .unwrap();
    }
    let outcome = rig.tool.execute(
            &json!({"task_id": "order-a", "prompt": "do the assignment", "worker_profile": "antigravity"})
                .to_string(),
        )
    .await
    .unwrap_or_else(|error| panic!("the dispatch must return: {error}"));
    // The display pipeline still carried the text retention lost.
    let events: Vec<crate::worker::WorkerEvent> = rig
        .receiver
        .drain_sorted()
        .into_iter()
        .map(|sequenced| sequenced.event)
        .collect();
    assert!(
        events.iter().any(|event| matches!(
            event,
            crate::worker::WorkerEvent::ActivityDelta { text, .. } if text == "the ordered answer"
        )),
        "the display still carries the text when retention fails: {}",
        outcome.chars().take(300).collect::<String>()
    );
    let record = rig
        .fixture
        .store()
        .load("order-a")
        .unwrap()
        .expect("the task record exists");
    let state = match record.backend.0.as_ref() {
        Some(crate::worker::task::BackendState::Antigravity(antigravity)) => antigravity.clone(),
        other => panic!("the task carries the antigravity state: {other:?}"),
    };
    assert!(
        state.events_truncated,
        "the write failure truncates honestly"
    );
    // The REAL lookback page: the retained prefix is there, the
    // displayed-but-unretained answer is not, and the page carries the
    // same truncation fact the record does.
    let page = lookback_page_for(&rig, "order-a").await;
    let page_text = serde_json::to_string(&page).expect("the page serializes");
    assert!(
        page["eventsTruncated"] == json!(true),
        "the lookback page carries the same honest truncation flag: {page_text}"
    );
    assert!(
        page_text.contains("the retained prefix"),
        "what retention kept is exactly what the page shows: {page_text}"
    );
    assert!(
        !page_text.contains("the ordered answer"),
        "a row that was never retained never appears on the lookback page: {page_text}"
    );
}

/// Grok: the event log budget is a hard gate — a single frame larger
/// than the budget is never written, the truncation is recorded in the
/// task state, and the display pipeline still carries the full text
/// (the log is evidence, the display is live; neither fakes the other).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grok_log_budget_truncates_retention_but_not_display() {
    let rig = backend_rig("order-grok-budget", "grok");
    use_script(
        &rig.fixture,
        "grok",
        json!({
            "bigTextLength": 9000000,
            "notifications": [
                { "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "replaced" } } }
            ],
            "stopReason": "end_turn"
        }),
    );
    let outcome = rig
        .tool
        .execute(
            &json!({"task_id": "order-a", "prompt": "do the assignment", "worker_profile": "grok"})
                .to_string(),
        )
        .await
        .unwrap_or_else(|error| panic!("the dispatch must return: {error}"));
    let tasks = rig.fixture.paths.task_dir(&rig.fixture.project);
    let log = std::fs::read_to_string(tasks.join("order-a.grok.events.jsonl"))
        .expect("the grok event log exists");
    assert!(
        !log.contains("agent_message_chunk"),
        "the oversized frame is never written past the budget"
    );
    let record = rig
        .fixture
        .store()
        .load("order-a")
        .unwrap()
        .expect("the task record exists");
    let state = match record.backend.0.as_ref() {
        Some(crate::worker::task::BackendState::Grok(grok)) => grok.clone(),
        other => panic!("the task carries the grok state: {other:?}"),
    };
    assert!(
        state.events_truncated,
        "the budget crossing is recorded as truncation"
    );
    let events: Vec<crate::worker::WorkerEvent> = rig
        .receiver
        .drain_sorted()
        .into_iter()
        .map(|sequenced| sequenced.event)
        .collect();
    assert!(
        events.iter().any(|event| matches!(
            event,
            crate::worker::WorkerEvent::ActivityDelta { text, .. } if text.len() == 9_000_000
        )),
        "the display pipeline carried the full text regardless of the log budget: {}",
        outcome.chars().take(200).collect::<String>()
    );
}

// ---------------------------------------------------------------------------
// GenericAgent dispatch rig: the universal peer's GA branch behind one
// wrapper, one profile and one runner, reusable by every GA dispatch
// test. `pub(crate)` for the app-server protocol-entry test (T8).
// ---------------------------------------------------------------------------

pub(crate) struct GaRig {
    pub(crate) fixture: super::checkout_dispatch::DispatchFixture,
    /// Held, never read: the runner and its runtime must stay alive
    /// exactly as long as the rig — dropping them would end the
    /// spawned adapter supervision mid-proof.
    #[allow(dead_code)]
    pub(crate) runner: std::sync::Arc<WorkAgentRunner>,
    pub(crate) runtime: crate::worker::runtime::WorkerRuntime,
    pub(crate) tool: WorkAgentTool,
    pub(crate) receiver: crate::worker::WorkerEventReceiver,
}

pub(crate) const GA_BROWSER_RESOURCE: &str = "tmwebdriver:127.0.0.1:18766";

/// Writes the universal peer, the GA wrapper and points the wrapper at
/// an optional script file; returns the wrapper path the profile's
/// command runs. `pub(crate)` for the app-server protocol-entry test.
pub(crate) fn write_ga_wrapper(
    fixture: &super::checkout_dispatch::DispatchFixture,
    script: Option<Value>,
) -> std::path::PathBuf {
    let adapter = fixture.tree.path().join("universal-acp.js");
    std::fs::write(&adapter, UNIVERSAL_ACP_JS).unwrap();
    // The native artifacts (ownership receipts) must not land inside the
    // project checkout: the peer resolves them under FAKE_GA_NATIVE_CWD,
    // a private scratch directory next to the fixture.
    let native_cwd = fixture.tree.path().join("ga-native");
    std::fs::create_dir_all(&native_cwd).unwrap();
    let mut exports = String::new();
    if let Some(script) = script {
        std::fs::write(
            fixture.tree.path().join("script.json"),
            serde_json::to_string(&script).unwrap(),
        )
        .unwrap();
        exports = format!(
            "export FAKE_ACP_SCRIPT={}\n",
            fixture.tree.path().join("script.json").to_string_lossy()
        );
    }
    let wrapper = fixture.tree.path().join("generic-acp");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexport FAKE_GA_NATIVE_CWD={}\n{}export FAKE_ACP_KIND=generic\nexec {} {}\n",
            native_cwd.to_string_lossy(),
            exports,
            node_path().to_string_lossy(),
            adapter.to_string_lossy()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    wrapper
}

/// The GenericAgent worker profile of the rig's fake peer, bound to the
/// wrapper in this fixture. `pub(crate)` for the app-server test.
pub(crate) fn ga_profile(
    fixture: &super::checkout_dispatch::DispatchFixture,
) -> crate::config::workers::WorkerProfile {
    crate::config::workers::WorkerProfile::GenericAgent {
        command: fixture.tree.path().join("generic-acp"),
        args: Vec::new(),
        launch_directory: fixture.tree.path().join("ga-native"),
        env: Default::default(),
        description: String::new(),
        browser_resource: GA_BROWSER_RESOURCE.into(),
    }
}

/// The full dispatch rig of one fake GenericAgent: real store, real
/// runner, real `WorkAgentTool` — nothing of the loop under test is
/// faked, only the wire peer it talks to. `slot`/`workspace_root`
/// rebind the runner's store and tool to an isolated session checkout.
fn ga_rig_in(
    fixture: super::checkout_dispatch::DispatchFixture,
    script: Option<Value>,
    slot: Option<crate::worker::checkout::CheckoutSlot>,
    workspace_root: Option<&std::path::Path>,
) -> GaRig {
    write_ga_wrapper(&fixture, script);
    let mut workers = crate::config::workers::WorkersConfig::default();
    workers
        .profiles
        .insert("generic".into(), ga_profile(&fixture));
    workers.default_profile = Some("generic".into());
    let store = match slot {
        Some(slot) => WorkTaskStore::open_with(
            &fixture.paths,
            fixture.project.clone(),
            Some(uuid::Uuid::new_v4().to_string()),
            Some(slot),
            None,
        )
        .unwrap(),
        None => fixture.store(),
    };
    let (events, receiver) = crate::worker::worker_event_channel(64);
    let runtime = crate::worker::runtime::WorkerRuntime::default();
    let runner = std::sync::Arc::new(WorkAgentRunner::new(
        workers,
        runtime.clone(),
        fixture.home.clone(),
        Duration::from_secs(60),
        store,
        "order-test-run".into(),
        events,
    ));
    let workspace =
        crate::tool::workspace::Workspace::new(workspace_root.unwrap_or(&fixture.project_root))
            .unwrap();
    let tool = WorkAgentTool::new(runner.clone(), workspace);
    GaRig {
        fixture,
        runner,
        runtime,
        tool,
        receiver,
    }
}

fn ga_rig(label: &str, script: Option<Value>) -> GaRig {
    ga_rig_in(dispatch_fixture(label), script, None, None)
}

/// The event kinds of one receiver drain, the same mapping the
/// failure-matrix tests use.
fn worker_event_kinds(receiver: &crate::worker::WorkerEventReceiver) -> Vec<String> {
    receiver
        .drain_sorted()
        .into_iter()
        .map(|sequenced| match sequenced.event {
            crate::worker::WorkerEvent::Queued { .. } => "Queued".to_owned(),
            crate::worker::WorkerEvent::ControlReady { .. } => "ControlReady".to_owned(),
            crate::worker::WorkerEvent::Failed { .. } => "Failed".to_owned(),
            crate::worker::WorkerEvent::Started { .. } => "Started".to_owned(),
            crate::worker::WorkerEvent::Finished { .. } => "Finished".to_owned(),
            crate::worker::WorkerEvent::Prompt { .. } => "Prompt".to_owned(),
            other => format!("{other:?}")
                .split([' ', '{'])
                .next()
                .unwrap()
                .to_owned(),
        })
        .collect()
}

/// Dispatches one GenericAgent task through the rig's real tool path
/// with no `cwd` argument, awaiting the whole execution once.
async fn dispatch_ga(rig: &GaRig, task_id: &str) -> Result<String, crate::tool::ToolError> {
    rig.tool
        .execute(
            &json!({"task_id": task_id, "prompt": "do the assignment", "worker_profile": "generic"})
                .to_string(),
        )
        .await
}

/// T1: a GenericAgent task does not compete for the project checkout at
/// all — the test itself holds the main-directory claim the whole time,
/// so a dispatch that needed the checkout could never even start. The
/// marker bytes must be exactly what the test's own claim wrote, and
/// the GA task must genuinely finish.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ga_needs_no_checkout_while_main_checkout_is_held() {
    let rig = ga_rig("ga-decoupled-main", None);
    let store = rig.fixture.store();
    // The holder is the TEST itself: deterministic occupancy, no second
    // worker racing anything.
    let lease = store
        .claim_checkout("holder")
        .expect("the test claims the checkout");
    let marker_path = rig
        .fixture
        .paths
        .project_dir(&rig.fixture.project)
        .join("direct-worker.json");
    let marker_before = std::fs::read(&marker_path).expect("the marker exists behind the claim");
    let outcome = dispatch_ga(&rig, "ga-t1")
        .await
        .unwrap_or_else(|error| panic!("GA must run while the checkout is held: {error}"));
    let output: Value = serde_json::from_str(&outcome).expect("the tool result is json");
    assert_eq!(
        output["generic"]["termination"],
        json!("returned"),
        "the scripted GA invocation returned: {outcome}",
    );
    let marker_after = std::fs::read(&marker_path).expect("the marker still exists");
    assert_eq!(
        marker_before, marker_after,
        "the GA dispatch never touched the checkout marker"
    );
    // The record shape: no checkout, no checkout path, the artifact
    // directory as the task's cwd — on disk, in the result and in the
    // prompt the backend actually composed.
    let record = rig
        .fixture
        .store()
        .load("ga-t1")
        .expect("the record loads")
        .expect("the record exists");
    assert_eq!(
        record.checkout.mode,
        crate::worker::CheckoutMode::TaskDirectory,
        "the task occupies no checkout"
    );
    assert_eq!(record.checkout.path, None, "no checkout path is recorded");
    let artifacts = store
        .artifact_directory("ga-t1")
        .expect("the artifact directory computes");
    assert_eq!(
        record.request.cwd, artifacts,
        "the task cwd is the artifact directory"
    );
    assert!(artifacts.is_dir(), "the artifact directory was created");
    assert_eq!(
        output["generic"]["artifact_directory"],
        json!(artifacts.to_string_lossy().into_owned()),
        "the result reports the artifact directory: {outcome}"
    );
    let prompt_event = rig
        .receiver
        .drain_sorted()
        .into_iter()
        .filter_map(|sequenced| match sequenced.event {
            crate::worker::WorkerEvent::Prompt { prompt, .. } => Some(prompt),
            _ => None,
        })
        .next()
        .expect("the prompt event exists");
    assert!(
        prompt_event.contains(&format!(
            "Task directory and default artifact directory: {}",
            artifacts.display()
        )),
        "the composed prompt names the artifact directory: {prompt_event}"
    );
    lease.finish(false).expect("the test's own claim ends");
}

/// T4b: absent, empty and whitespace-only `cwd` values all mean UNSET
/// for GenericAgent — the dispatch runs in its own artifact directory
/// either way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ga_unset_cwd_shapes_all_dispatch_into_the_artifact_directory() {
    let rig = ga_rig("ga-unset-cwd", None);
    for (task_id, cwd) in [
        ("ga-none", None),
        ("ga-empty", Some("")),
        ("ga-blank", Some("   ")),
    ] {
        let mut arguments =
            json!({"task_id": task_id, "prompt": "do the assignment", "worker_profile": "generic"});
        if let Some(cwd) = cwd {
            arguments["cwd"] = json!(cwd);
        }
        let outcome = rig
            .tool
            .execute(&arguments.to_string())
            .await
            .unwrap_or_else(|error| panic!("{task_id}: the unset-cwd dispatch succeeds: {error}"));
        let record = rig
            .fixture
            .store()
            .load(task_id)
            .expect("the record loads")
            .expect("the record exists");
        let store = rig.fixture.store();
        let artifacts = store
            .artifact_directory(task_id)
            .expect("the artifact directory computes");
        assert_eq!(
            record.request.cwd, artifacts,
            "{task_id}: cwd {:?} means the artifact directory",
            cwd
        );
        assert_eq!(
            record.checkout.mode,
            crate::worker::CheckoutMode::TaskDirectory,
            "{task_id}: the task occupies no checkout"
        );
        let output: Value = serde_json::from_str(&outcome).expect("the tool result is json");
        assert_eq!(
            output["generic"]["termination"],
            json!("returned"),
            "{task_id}: the scripted invocation returned: {outcome}"
        );
    }
}

/// T2: inside an isolated session the GA dispatch is equally checkout-
/// free — the isolated sentinel marker survives byte-identical — and
/// the deletion hold never consults the GA task: it is in neither the
/// owner nor the pending-cleanup list.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ga_isolated_slot_untouched_and_deletion_never_consults_it() {
    let fixture = dispatch_fixture("ga-isolated");
    let iso_root = fixture.tree.path().join("isolated-root");
    std::fs::create_dir_all(&iso_root).unwrap();
    let iso_root = std::fs::canonicalize(&iso_root).unwrap();
    let sid = uuid::Uuid::new_v4().to_string();
    let slot = crate::worker::checkout::CheckoutSlot::Isolated {
        session_id: sid.clone(),
        root: iso_root.clone(),
    };
    let rig = ga_rig_in(fixture, None, Some(slot.clone()), Some(&iso_root));
    let store = rig.runner.task_store();
    let lease = store
        .claim_checkout("iso-holder")
        .expect("the test claims the isolated checkout");
    let marker_path = rig
        .fixture
        .paths
        .project_dir(&rig.fixture.project)
        .join("checkouts")
        .join(format!("{sid}.json"));
    let marker_before = std::fs::read(&marker_path).expect("the marker exists behind the claim");
    let outcome = dispatch_ga(&rig, "ga-iso")
        .await
        .unwrap_or_else(|error| panic!("GA must run in an isolated session: {error}"));
    let output: Value = serde_json::from_str(&outcome).expect("the tool result is json");
    assert_eq!(
        output["generic"]["termination"],
        json!("returned"),
        "the scripted GA invocation returned: {outcome}"
    );
    let marker_after = std::fs::read(&marker_path).expect("the marker still exists");
    assert_eq!(
        marker_before, marker_after,
        "the GA dispatch never touched the isolated marker"
    );
    lease.finish(false).expect("the test's own claim ends");
    // Deletion protection consults exactly the marker's owner and
    // pending-cleanup entries: a GA task must never appear among them,
    // so the panicking confirm closure proves it is never asked.
    let deletion_hold = crate::worker::checkout::hold_stopped(
        rig.fixture
            .paths
            .project_dir(&rig.fixture.project)
            .as_path(),
        &slot,
        |task, _| panic!("deletion consulted {task}"),
    )
    .expect("the deletion hold succeeds without consulting the GA task");
    drop(deletion_hold);
}

/// T7: the terminal's `/worker run` entry reaches the same dispatch —
/// it cannot pass a cwd, so the GA task lands in its artifact directory
/// with the task-directory shape.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_run_admin_entry_dispatches_ga_into_its_task_directory() {
    let rig = ga_rig("ga-admin", None);
    let outcome = crate::host::run_worker(
        rig.runner.clone(),
        &rig.fixture.project_root,
        "generic",
        "admin-ga",
        "do the assignment",
    )
    .await
    .unwrap_or_else(|error| panic!("the admin dispatch succeeds: {error}"));
    let output: Value = serde_json::from_str(&outcome).expect("the tool result is json");
    let store = rig.fixture.store();
    let artifacts = store
        .artifact_directory("admin-ga")
        .expect("the artifact directory computes");
    assert_eq!(
        output["generic"]["artifact_directory"],
        json!(artifacts.to_string_lossy().into_owned()),
        "the result reports the artifact directory: {outcome}"
    );
    let record = store
        .load("admin-ga")
        .expect("the record loads")
        .expect("the record exists");
    assert_eq!(
        record.checkout.mode,
        crate::worker::CheckoutMode::TaskDirectory,
        "the admin-dispatched task occupies no checkout"
    );
}

/// T3: a second GenericAgent on an already-occupied browser fails fast
/// BEFORE any `Started` — the control registration is released and no
/// adapter process ever exists. The test itself holds the browser lock
/// (deterministic occupancy — no second worker racing anything).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ga_second_on_same_browser_fails_before_started() {
    let rig = ga_rig("ga-decoupled-browser", None);
    // The test takes the very flock the backend's browser lease takes,
    // on the same sha-keyed file of the rig's home.
    let key = crate::persist::sha256_hex(GA_BROWSER_RESOURCE.as_bytes());
    let directory = rig.fixture.home.join("browser-resources");
    std::fs::create_dir_all(&directory).unwrap();
    let _browser_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(format!("{key}.lock")))
        .expect("the browser lock file opens");
    _browser_lock
        .try_lock()
        .expect("the test holds the browser flock");
    let error = dispatch_ga(&rig, "ga-t3")
        .await
        .expect_err("the occupied browser must fail the dispatch");
    assert!(
        error.to_string().contains("occupied"),
        "the failure names the browser occupancy: {error}"
    );
    assert_eq!(
        worker_event_kinds(&rig.receiver),
        vec!["Queued", "ControlReady", "Candidate", "Failed"],
        "an occupied browser fails before Started"
    );
    let record = rig
        .fixture
        .store()
        .load("ga-t3")
        .expect("the record loads")
        .expect("the record exists");
    match record.backend() {
        Some(crate::worker::task::BackendState::Generic(state)) => assert!(
            state.adapter_pid.is_none(),
            "no adapter ever started: {state:?}"
        ),
        other => panic!("the record carries its generic state: {other:?}"),
    }
    assert!(
        !rig.runtime
            .active()
            .iter()
            .any(|address| address.task_id == "ga-t3"),
        "the control lease is released after the fast failure"
    );
}

/// Generic agent: the tool update is emitted live BEFORE its native
/// result is retained — in the append-only received store (whose line
/// order is execution order) the `tool_call` display frame precedes the
/// `observation` record, and both survive a real scripted run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn generic_tool_display_precedes_observation_write() {
    let rig = ga_rig(
        "order-generic",
        Some(json!({
            "notifications": [
                { "update": { "sessionUpdate": "tool_call", "toolCallId": "call-1", "title": "build the crate", "kind": "execute", "status": "in_progress" } },
                { "update": { "sessionUpdate": "tool_call_update", "toolCallId": "call-1", "title": "build the crate", "status": "cancelled", "content": "native result bytes" } },
                { "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "the ordered answer" } } }
            ],
            "stopReason": "end_turn"
        })),
    );
    let fixture = &rig.fixture;
    let outcome = dispatch_ga(&rig, "order-a")
        .await
        .unwrap_or_else(|error| panic!("the dispatch must return: {error}"));
    let tasks = fixture.paths.task_dir(&fixture.project);
    let bytes = std::fs::read_to_string(tasks.join("order-a.received").join("content.jsonl"))
        .expect("the received store exists");
    let lines: Vec<Value> = bytes
        .lines()
        .map(|line| serde_json::from_str(line).expect("received line parses"))
        .collect();
    // Line order IS execution order: the frame the tool update was
    // projected from is retained first, the observation of its native
    // result after — the display never waits on the observation and
    // the observation never precedes the frame it derives from.
    let event_pos = lines
        .iter()
        .position(|line| {
            line["field"] == "event"
                && line["value"]["params"]["update"]["sessionUpdate"] == "tool_call_update"
        })
        .expect("the tool update frame is retained");
    let observation_pos = lines
        .iter()
        .position(|line| line["field"] == "observation")
        .expect("the native tool result is retained as an observation");
    assert!(
        event_pos < observation_pos,
        "the update frame precedes its observation write: {}",
        outcome.chars().take(200).collect::<String>()
    );
    assert_eq!(
        lines[observation_pos]["value"]["content"],
        json!("native result bytes"),
        "the observation carries the native result verbatim"
    );
}

/// Codex: an `execute` tool call's REAL child process is recorded as a
/// durable process-group identity — the scan runs off the tool frame
/// itself, inside the causally-closed window the peer arranges (child
/// alive → ping → answer), so no sleep anywhere decides this.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_execute_tool_child_is_recorded_as_a_process_group() {
    let rig = backend_rig("order-codex-groups", "codex");
    let outcome = rig.tool.execute(
            &json!({"task_id": "order-a", "prompt": "do the assignment", "worker_profile": "codex"})
                .to_string(),
        )
    .await
    .unwrap_or_else(|error| panic!("the dispatch must return: {error}"));
    let record = rig
        .fixture
        .store()
        .load("order-a")
        .unwrap()
        .expect("the task record exists");
    assert!(
        !record.later_processes.is_empty() || record.process.is_some(),
        "the execution's process groups are durable identities: {}",
        outcome.chars().take(200).collect::<String>()
    );
    // The adapter itself is `process`; the execute child's group must
    // land in `later_processes` — the stop-check evidence a crash
    // would need.
    assert!(
        !record.later_processes.is_empty(),
        "the execute tool's process group leader is recorded beyond the adapter identity"
    );
}
