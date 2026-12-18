//! Stage-3 production-path tests (plan stage3-read-parallel §7): real
//! `run_agent` turns, real grouping/admission/persistence, against scripted
//! loopback servers. Fixture tools only stand in for the tool bodies; every
//! concurrency fact is decided by production code. No sleeps, no polling,
//! no mutual waiting: fixture threads wait only on the test's one-way
//! release, the test waits only on facts already emitted before the wait,
//! and every await sits under one 10-second deadline. A panic always
//! releases every parked thread through ReleaseGuard — a leaked parked
//! thread would hang the runtime's teardown (spawn_blocking is awaited).
//!
//! Lives in its own module file so the giant responses_tests.rs — whose
//! helpers it borrows — stays focused on the backend's wire behavior.

use super::responses_tests::{build, completed_answer, compress, sse, terminal_usage_id};
use super::test_server::ScriptedServer;
use crate::agent::{TurnControl, run_agent};
use crate::context::exchange::{Message, MessageContent, Role};
use crate::event::{AgentEvent, AgentEventKind, ToolOutcome};
use crate::host::test_host_fixture;
use crate::model::Model;
use crate::stop_gate::{AbandonRegistry, StopCause, StopGate};
use crate::tool::{ConcurrencyGroup, StopClass, Tool, ToolFuture, ToolParameter};
use serde_json::{Value, json};
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

/// Sends every event kind into a shared vector the test inspects
/// between drives. Events are emitted synchronously inside run_agent's
/// polls, so a fact observed here was already committed before the
/// test ever waits for anything.
struct SharedSink {
    events: Arc<StdMutex<Vec<AgentEventKind>>>,
}

impl crate::event::EventSink for SharedSink {
    fn emit(&mut self, event: AgentEvent) {
        self.events.lock().unwrap().push(event.kind);
    }
    fn is_ui(&self) -> bool {
        false
    }
}

type CancelObservations = Arc<StdMutex<Vec<(String, Arc<AtomicBool>)>>>;

/// Releases every not-yet-released fixture thread when it drops —
/// including the panic path, where the runtime's teardown would
/// otherwise wait on the leaked spawn_blocking thread forever. The
/// fixture side treats a disconnected sender as a release too.
struct ReleaseGuard {
    senders: StdMutex<Vec<(String, mpsc::Sender<()>)>>,
}

impl ReleaseGuard {
    fn new() -> Self {
        Self {
            senders: StdMutex::new(Vec::new()),
        }
    }
    fn release(&self, name: &str) {
        let sender = {
            let mut senders = self.senders.lock().unwrap();
            let position = senders
                .iter()
                .position(|(key, _)| key == name)
                .unwrap_or_else(|| panic!("{name} was already released"));
            senders.remove(position).1
        };
        // A second send is harmless but impossible after removal;
        // a dead receiver is fine (thread already exited).
        let _ = sender.send(());
    }
}

impl Drop for ReleaseGuard {
    fn drop(&mut self) {
        for (_, sender) in self.senders.lock().unwrap().drain(..) {
            let _ = sender.send(());
        }
    }
}

/// An Abandonable read-only fixture that reports its entry one-way,
/// then blocks until the test releases it (or the sender dies), drops
/// the claim, reports its exit and succeeds. `execute` is unreachable:
/// the production dispatch path for an Abandonable tool is
/// execute_cancellable. Both tools of a pair never signal each other.
struct ParkedRead {
    name: String,
    entered: tokio::sync::mpsc::UnboundedSender<String>,
    exited: tokio::sync::mpsc::UnboundedSender<String>,
    release: StdMutex<Option<mpsc::Receiver<()>>>,
    cancel_observed: CancelObservations,
    budget_observed: Arc<StdMutex<Vec<(String, bool)>>>,
}

fn parked_read(
    name: &str,
    guard: &ReleaseGuard,
    entered: &tokio::sync::mpsc::UnboundedSender<String>,
    exited: &tokio::sync::mpsc::UnboundedSender<String>,
    cancel_observed: &CancelObservations,
) -> ParkedRead {
    let (tx, rx) = mpsc::channel::<()>();
    guard.senders.lock().unwrap().push((name.to_owned(), tx));
    ParkedRead {
        name: name.to_owned(),
        entered: entered.clone(),
        exited: exited.clone(),
        release: StdMutex::new(Some(rx)),
        cancel_observed: cancel_observed.clone(),
        budget_observed: Arc::new(StdMutex::new(Vec::new())),
    }
}

impl Tool for ParkedRead {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        "parked read fixture"
    }
    fn parameters(&self) -> Vec<ToolParameter> {
        Vec::new()
    }
    fn stop_class(&self, _tool_call: &crate::context::exchange::ToolCall) -> StopClass {
        StopClass::Abandonable
    }
    fn concurrency_group(&self) -> Option<ConcurrencyGroup> {
        Some(ConcurrencyGroup::ReadOnly)
    }
    fn execute<'a>(&'a self, _arguments: &'a str) -> ToolFuture<'a> {
        unreachable!("the production dispatch path never calls execute on an Abandonable tool")
    }
    fn execute_cancellable<'a>(
        &'a self,
        _tool_call: &'a crate::context::exchange::ToolCall,
        claim: crate::stop_gate::AbandonClaim,
    ) -> ToolFuture<'a> {
        Box::pin(async move {
            let cancel = claim.cancel.clone();
            let name = self.name.clone();
            let entered = self.entered.clone();
            let exited = self.exited.clone();
            let release = self
                .release
                .lock()
                .unwrap()
                .take()
                .expect("a parked fixture runs exactly once");

            self.cancel_observed
                .lock()
                .unwrap()
                .push((name.clone(), cancel.clone()));
            self.budget_observed
                .lock()
                .unwrap()
                .push((name.clone(), claim.shared_budget));
            tokio::task::spawn_blocking(move || {
                let _ = entered.send(name.clone());
                // One-way release only; a disconnected sender is a
                // release too, so a panicking test never strands the
                // thread (ReleaseGuard's drop is the backstop).
                let _ = release.recv();
                let cancelled = cancel.load(Ordering::Acquire);
                drop(claim);
                let _ = exited.send(name.clone());
                Ok::<String, crate::tool::ToolError>(format!("{name} done; cancel={cancelled}"))
            })
            .await
            .map_err(|error| {
                crate::tool::ToolError::Execution(format!("parked read task failed: {error}"))
            })?
        })
    }
}

/// An Abandonable read-only fixture that returns immediately, counting
/// its executions and recording the claim's shared_budget flag.
struct CountingRead {
    name: String,
    executions: AtomicUsize,
    budgets: StdMutex<Vec<bool>>,
}

impl CountingRead {
    fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            executions: AtomicUsize::new(0),
            budgets: StdMutex::new(Vec::new()),
        }
    }
    fn executions(&self) -> usize {
        self.executions.load(Ordering::Acquire)
    }
    fn budgets(&self) -> Vec<bool> {
        self.budgets.lock().unwrap().clone()
    }
}

impl Tool for CountingRead {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        "counting read fixture"
    }
    fn parameters(&self) -> Vec<ToolParameter> {
        Vec::new()
    }
    fn stop_class(&self, _tool_call: &crate::context::exchange::ToolCall) -> StopClass {
        StopClass::Abandonable
    }
    fn concurrency_group(&self) -> Option<ConcurrencyGroup> {
        Some(ConcurrencyGroup::ReadOnly)
    }
    fn execute<'a>(&'a self, _arguments: &'a str) -> ToolFuture<'a> {
        unreachable!("the production dispatch path never calls execute on an Abandonable tool")
    }
    fn execute_cancellable<'a>(
        &'a self,
        _tool_call: &'a crate::context::exchange::ToolCall,
        claim: crate::stop_gate::AbandonClaim,
    ) -> ToolFuture<'a> {
        Box::pin(async move {
            let budget = claim.shared_budget;
            tokio::task::spawn_blocking(move || {
                let _claim = claim;
                Ok::<String, crate::tool::ToolError>(String::new())
            })
            .await
            .map_err(|error| {
                crate::tool::ToolError::Execution(format!("counting read task failed: {error}"))
            })??;
            self.executions.fetch_add(1, Ordering::AcqRel);
            self.budgets.lock().unwrap().push(budget);
            Ok(format!("{} counted", self.name))
        })
    }
}

/// An Atomic fixture (group None): returns instantly. It is the write
/// boundary of the grouping contract.
struct WriteMarker {
    executions: AtomicUsize,
}

impl Tool for WriteMarker {
    fn name(&self) -> &str {
        "write_marker"
    }
    fn description(&self) -> &str {
        "write fixture"
    }
    fn parameters(&self) -> Vec<ToolParameter> {
        Vec::new()
    }
    fn execute<'a>(&'a self, _arguments: &'a str) -> ToolFuture<'a> {
        Box::pin(async move {
            self.executions.fetch_add(1, Ordering::AcqRel);
            Ok("written".to_owned())
        })
    }
}

/// Polls `run` until the predicate observes the fact, inside one hard
/// deadline. Errors carry WHICH fact was missing: a finished run means
/// the turn ended before the fact, a timeout means the fact never
/// happened in time. One-directional by construction — the predicate
/// reads facts already emitted, it never unblocks the run.
async fn drive_until<F, P>(
    run: std::pin::Pin<&mut F>,
    deadline: tokio::time::Instant,
    missing: &str,
    predicate: P,
) -> Result<(), String>
where
    F: std::future::Future,
    P: Fn() -> bool,
{
    let mut run = run;
    let missing = missing.to_owned();
    let missing_in_poll = missing.clone();
    tokio::time::timeout_at(
        deadline,
        futures_util::future::poll_fn(move |cx| {
            if predicate() {
                return std::task::Poll::Ready(Ok(()));
            }
            if run.as_mut().poll(cx).is_ready() {
                return std::task::Poll::Ready(Err(format!(
                    "run_agent finished before this fact was observed: {missing_in_poll}"
                )));
            }
            if predicate() {
                return std::task::Poll::Ready(Ok(()));
            }
            std::task::Poll::Pending
        }),
    )
    .await
    .unwrap_or_else(|_| Err(format!("deadline elapsed without this fact: {missing}")))
}

fn tool_call_sse(calls: &[(&str, &str, &str)], input_tokens: u64) -> String {
    let mut events =
        vec![json!({"type":"response.created","response":{"id":"resp-t","status":"in_progress"}})];
    for (index, (call_id, name, arguments)) in calls.iter().enumerate() {
        events.push(json!({"type":"response.output_item.added","output_index":index,
            "item":{"type":"function_call","id":format!("fc-{call_id}"),"call_id":call_id,"name":name,"arguments":""}}));
        events.push(json!({"type":"response.function_call_arguments.delta","output_index":index,"item_id":format!("fc-{call_id}"),"delta":arguments}));
    }
    events.push(terminal_usage_id(
        "completed",
        calls
            .iter()
            .map(|(call_id, name, arguments)| {
                json!({"type":"function_call","status":"completed","call_id":call_id,"name":name,"arguments":arguments})
            })
            .collect(),
        input_tokens,
        "resp-t",
    ));
    sse(&events)
}

fn started(events: &[AgentEventKind], call_id: &str) -> Option<usize> {
    events.iter().position(
        |event| matches!(event, AgentEventKind::ToolStarted { call_id: id, .. } if id == call_id),
    )
}

fn finished(events: &[AgentEventKind], call_id: &str) -> Option<usize> {
    events.iter().position(
        |event| matches!(event, AgentEventKind::ToolFinished { call_id: id, .. } if id == call_id),
    )
}

fn finished_succeeded(events: &[AgentEventKind], call_id: &str) -> bool {
    events.iter().any(|event| {
        matches!(event, AgentEventKind::ToolFinished { call_id: id, outcome, .. }
            if id == call_id && matches!(outcome, ToolOutcome::Succeeded))
    })
}

/// P1/P2 shared scripted turn: every read-only `search_context` call
/// of `calls` in ONE response, then the final answer — built, run and
/// asserted by production code under the caller's deadline. Panics
/// unless the turn completes cleanly with exactly the two scripted
/// requests on the wire.
async fn run_paged_turn(
    env: &crate::tool::context_query_tests::Env,
    calls: &[(String, String)],
    label: &str,
    prompt: &str,
    deadline: tokio::time::Instant,
) {
    let scripted: Vec<(&str, &str, &str)> = calls
        .iter()
        .map(|(call_id, args)| (call_id.as_str(), "search_context", args.as_str()))
        .collect();
    let mut server = ScriptedServer::serve(
        "/v1/responses",
        vec![
            tool_call_sse(&scripted, 200),
            sse(&completed_answer("paged")),
        ],
    );
    let mut model = build(&env.fixture, server.endpoint());
    compress(&mut model, &[5], 10_000);
    let mut tools = crate::tool::ToolRegistry::new();
    tools.register(Box::new(crate::tool::ContextQueryTool::new(
        "search_context",
        env.fixture.host.context().clone(),
        env.service.clone(),
    )));
    let mut sink = SharedSink {
        events: Arc::new(StdMutex::new(Vec::new())),
    };
    let gate = StopGate::new();
    let slot = AbandonRegistry::global().slot(
        &env.fixture.host.project().key,
        &format!("{label}-{}", uuid::Uuid::new_v4()),
    );
    let mut history = Vec::new();
    let outcome = tokio::time::timeout_at(
        deadline,
        run_agent(
            &mut model,
            &tools,
            &mut sink,
            &format!("run-{label}"),
            Message {
                role: Role::User,
                content: MessageContent::Text(prompt.into()),
            },
            &mut history,
            TurnControl {
                turn_id: 1,
                max_steps: 4,
                stop: &gate,
                abandon: &slot,
                input_origin: crate::context::Origin::UserInput,
            },
        ),
    )
    .await
    .expect("the turn ends within the deadline");
    assert!(outcome.is_ok(), "the turn completes: {outcome:?}");
    let observed = server.join();
    assert_eq!(observed.captured.len(), 2, "tool step plus final answer");
}

/// The `next_cursor` of a successful persisted query result, with the
/// shared is_error/parse assertions both pagination tests need.
fn persisted_cursor(env: &crate::tool::context_query_tests::Env, call_id: &str) -> Value {
    let (content, is_error) = persisted_result(&env.fixture, call_id);
    assert!(!is_error, "{call_id} succeeded: {content}");
    let result: Value =
        serde_json::from_str(content.as_str().expect("the query result is a JSON string"))
            .expect("the query result parses");
    let cursor = result["next_cursor"].clone();
    assert!(cursor.is_string(), "{call_id} returned a cursor");
    cursor
}

fn persisted_result(
    fixture: &crate::host::TestFixture,
    call_id: &str,
) -> (serde_json::Value, bool) {
    let state = fixture.host.context().lock().unwrap().snapshot_state();
    state
        .messages()
        .iter()
        .flat_map(|message| message.blocks.iter())
        .find_map(|block| match block {
            crate::context::CanonicalBlock::ToolResult {
                call_id: id,
                content,
                is_error,
            } if id == call_id => Some((content.clone(), is_error.unwrap_or(false))),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{call_id} is persisted"))
}

fn persisted_call_order(fixture: &crate::host::TestFixture) -> Vec<String> {
    let state = fixture.host.context().lock().unwrap().snapshot_state();
    state
        .messages()
        .iter()
        .flat_map(|message| message.blocks.iter())
        .filter_map(|block| match block {
            crate::context::CanonicalBlock::ToolResult { call_id, .. } => Some(call_id.clone()),
            _ => None,
        })
        .collect()
}

/// E1: two consecutive reads form one group and really overlap — the
/// fast real file_read finishes while the parked read is still
/// blocked, and the write after them does not start until the whole
/// group is done. Results persist in call order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_reads_overlap_and_writes_stay_a_boundary() {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let guard = ReleaseGuard::new();
    let (entered_tx, _entered_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let (exited_tx, _exited_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let cancels = Arc::new(StdMutex::new(Vec::new()));
    let park = parked_read("park_a", &guard, &entered_tx, &exited_tx, &cancels);
    let write = WriteMarker {
        executions: AtomicUsize::new(0),
    };
    let fixture = test_host_fixture();
    std::fs::write(
        fixture.host.project().root.join("probe.txt"),
        "probe-content",
    )
    .unwrap();
    std::fs::write(
        fixture.host.project().root.join("probe2.txt"),
        "second-content",
    )
    .unwrap();
    let mut tools = crate::tool::ToolRegistry::new();
    tools.register(Box::new(crate::tool::read_file_for_test(
        fixture.host.project().root.clone(),
    )));
    tools.register(Box::new(park));
    tools.register(Box::new(write));
    let mut server = ScriptedServer::serve(
        "/v1/responses",
        vec![
            tool_call_sse(
                &[
                    ("call-1", "park_a", "{}"),
                    ("call-2", "file_read", "{\"path\":\"probe.txt\"}"),
                    ("call-3", "write_marker", "{}"),
                    ("call-4", "file_read", "{\"path\":\"probe2.txt\"}"),
                ],
                200,
            ),
            sse(&completed_answer("done")),
        ],
    );
    let mut model = build(&fixture, server.endpoint());
    compress(&mut model, &[5], 10_000);
    let mut sink = SharedSink {
        events: Arc::new(StdMutex::new(Vec::new())),
    };
    let gate = StopGate::new();
    let abandon = AbandonRegistry::global().slot(
        &fixture.host.project().key,
        &format!("stage3-e1-{}", uuid::Uuid::new_v4()),
    );
    let mut history = Vec::new();
    let events_handle = sink.events.clone();
    let mut run = Box::pin(run_agent(
        &mut model,
        &tools,
        &mut sink,
        "run-stage3-e1",
        Message {
            role: Role::User,
            content: MessageContent::Text("parallel probe".into()),
        },
        &mut history,
        TurnControl {
            turn_id: 1,
            max_steps: 8,
            stop: &gate,
            abandon: &abandon,
            input_origin: crate::context::Origin::UserInput,
        },
    ));
    // Drive until the real read of the FIRST group has finished.
    // At that moment the parked read must still be unfinished —
    // proving overlap — and the write must not have started, proving
    // the group boundary. A serial implementation can never produce
    // this fact: call-2 only runs after call-1 finishes, so the drive
    // times out instead of passing falsely.
    drive_until(
        run.as_mut(),
        deadline,
        "ToolFinished(call-2, Succeeded) while call-1 is unfinished",
        || {
            let events = events_handle.lock().unwrap();
            finished_succeeded(&events, "call-2")
        },
    )
    .await
    .unwrap_or_else(|message| panic!("{message}"));
    {
        let events = events_handle.lock().unwrap().clone();
        assert!(
            finished(&events, "call-1").is_none(),
            "the parked read is still unfinished when call-2 completes — overlap proven"
        );
        assert!(
            started(&events, "call-3").is_none(),
            "the write has not started: it waits for the whole read group"
        );
    }
    guard.release("park_a");
    let outcome = tokio::time::timeout_at(deadline, run.as_mut())
        .await
        .expect("the turn ends within the deadline");
    assert!(outcome.is_ok(), "the turn completes: {outcome:?}");
    drop(run);
    let observed = server.join();
    assert_eq!(observed.captured.len(), 2, "two steps, two requests");
    // Persistence is in call order, whatever the completion order was.
    assert_eq!(
        persisted_call_order(&fixture),
        vec!["call-1", "call-2", "call-3", "call-4"],
        "results persist in call order"
    );
    let (_, error1) = persisted_result(&fixture, "call-1");
    assert!(!error1, "the released parked read succeeds");
    let (content2, _) = persisted_result(&fixture, "call-2");
    assert!(
        content2
            .as_str()
            .is_some_and(|text| text.contains("probe-content")),
        "the real read result carries the file: {content2}"
    );
    let (content4, _) = persisted_result(&fixture, "call-4");
    assert!(
        content4
            .as_str()
            .is_some_and(|text| text.contains("second-content")),
        "the second group's read carries its file: {content4}"
    );
    // The second request's wire carries all four outputs in order.
    // The continuation request is parsed as JSON and ONLY the
    // function_call_output items are judged: the function_call items
    // of the first turn carry the same call_ids, so a string search
    // for the first occurrence would trivially pass even if the
    // output order were wrong.
    let continuation: Value = serde_json::from_slice(&observed.captured[1]).unwrap();
    let outputs: Vec<&Value> = continuation["input"]
        .as_array()
        .expect("the continuation request carries an input array")
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .collect();
    assert_eq!(
        outputs.len(),
        4,
        "the wire carries the four outputs in submission order"
    );
    assert_eq!(
        outputs
            .iter()
            .map(|item| item["call_id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["call-1", "call-2", "call-3", "call-4"],
        "the outputs are ordered by call, not by completion"
    );
    // ...and each output carries ITS OWN call's body: the first
    // group's reads returned their file contents and the write its
    // marker, in the input order of the original calls.
    let bodies: Vec<&str> = outputs
        .iter()
        .map(|item| item["output"].as_str().unwrap())
        .collect();
    assert!(
        bodies[0].contains("park_a done"),
        "call-1's output is the parked read's completion: {}",
        bodies[0]
    );
    assert!(
        bodies[1].contains("probe-content"),
        "call-2's output is the file read: {}",
        bodies[1]
    );
    assert!(
        bodies[2].contains("written"),
        "call-3's output: {}",
        bodies[2]
    );
    assert!(
        bodies[3].contains("second-content"),
        "call-4's output is the second read: {}",
        bodies[3]
    );
    // The write started only after BOTH first-group reads finished,
    // and the second group's read only after the write finished.
    let events = events_handle.lock().unwrap().clone();
    let started3 = started(&events, "call-3").unwrap();
    assert!(finished(&events, "call-1").unwrap() < started3);
    assert!(finished(&events, "call-2").unwrap() < started3);
    let started4 = started(&events, "call-4").unwrap();
    assert!(finished(&events, "call-3").unwrap() < started4);
}

/// E2: the group of five reads splits [4] [1]; a stop inside the
/// first chunk abandons the four running reads and the next chunk
/// never starts — zero executions of the fifth, exactly four
/// dispatches, every cancel flag set. After the threads exit one by
/// one, the slot admits again only when the LAST one is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_inside_first_chunk_never_starts_the_next_chunk() {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let guard = ReleaseGuard::new();
    let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let (exited_tx, mut exited_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let cancels = Arc::new(StdMutex::new(Vec::new()));
    let mut parks = Vec::new();
    for name in ["park_a", "park_b", "park_c", "park_d"] {
        parks.push(parked_read(name, &guard, &entered_tx, &exited_tx, &cancels));
    }
    let counting = Arc::new(CountingRead::new("count_e"));
    let fixture = test_host_fixture();
    let mut tools = crate::tool::ToolRegistry::new();
    for park in parks {
        tools.register(Box::new(park));
    }
    tools.register(Box::new(Arc::clone(&counting)));
    let mut server = ScriptedServer::serve(
        "/v1/responses",
        vec![tool_call_sse(
            &[
                ("call-1", "park_a", "{}"),
                ("call-2", "park_b", "{}"),
                ("call-3", "park_c", "{}"),
                ("call-4", "park_d", "{}"),
                ("call-5", "count_e", "{}"),
            ],
            200,
        )],
    );
    let mut model = build(&fixture, server.endpoint());
    compress(&mut model, &[5], 10_000);
    let mut sink = SharedSink {
        events: Arc::new(StdMutex::new(Vec::new())),
    };
    let gate = StopGate::new();
    let slot = AbandonRegistry::global().slot(
        &fixture.host.project().key,
        &format!("stage3-e2-{}", uuid::Uuid::new_v4()),
    );
    let mut history = Vec::new();
    let mut run = Box::pin(run_agent(
        &mut model,
        &tools,
        &mut sink,
        "run-stage3-e2",
        Message {
            role: Role::User,
            content: MessageContent::Text("stop probe".into()),
        },
        &mut history,
        TurnControl {
            turn_id: 1,
            max_steps: 8,
            stop: &gate,
            abandon: &slot,
            input_origin: crate::context::Origin::UserInput,
        },
    ));
    // Drive until all four first-chunk threads have ENTERED their
    // blocking closures — the thread-level fact itself, never the
    // admission-time ToolStarted events. The drive drains the entered
    // channel with poll_recv: a thread's send is what wakes the
    // drive, so nothing polls anywhere. Once a thread entered, it is
    // committed to the park until the test's one-way release.
    let mut entries: Vec<String> = Vec::new();
    tokio::time::timeout_at(
        deadline,
        futures_util::future::poll_fn(|cx| {
            while entries.len() < 4 {
                match entered_rx.poll_recv(cx) {
                    std::task::Poll::Ready(Some(name)) => entries.push(name),
                    std::task::Poll::Ready(None) => {
                        return std::task::Poll::Ready(Err(
                            "the entered channel closed before four threads entered".to_owned(),
                        ));
                    }
                    std::task::Poll::Pending => break,
                }
            }
            if entries.len() >= 4 {
                return std::task::Poll::Ready(Ok::<(), String>(()));
            }
            if run.as_mut().poll(cx).is_ready() {
                return std::task::Poll::Ready(Err(format!(
                    "run_agent finished with only {} entered facts",
                    entries.len()
                )));
            }
            // Drain once more: entries may have arrived during run's
            // own poll — the threads start inside it. The channel's
            // waker registration from the first poll_recv covers any
            // further sends, so Pending here is wake-driven.
            while let std::task::Poll::Ready(Some(name)) = entered_rx.poll_recv(cx) {
                entries.push(name);
            }
            if entries.len() >= 4 {
                std::task::Poll::Ready(Ok(()))
            } else {
                std::task::Poll::Pending
            }
        }),
    )
    .await
    .unwrap_or_else(|_| panic!("deadline: missing entered facts of the first chunk"))
    .unwrap_or_else(|message| panic!("{message}"));
    assert_eq!(
        entries.len(),
        4,
        "exactly the four first-chunk threads entered"
    );
    for name in &entries {
        assert!(
            ["park_a", "park_b", "park_c", "park_d"].contains(&name.as_str()),
            "a first-chunk thread entered: {name}"
        );
    }
    // Four threads are blocked in their closures NOW; the stop
    // abandons all of them and the second chunk never dispatches.
    gate.request_stop(StopCause::ManualStop);
    let outcome = tokio::time::timeout_at(deadline, run.as_mut())
        .await
        .expect("the stopped turn ends within the deadline");
    assert!(
        matches!(outcome, Err(crate::agent::AgentError::StoppedByUser)),
        "the turn ends stopped: {outcome:?}"
    );
    assert_eq!(counting.executions(), 0, "the second chunk never executed");
    assert_eq!(
        gate.dispatches_begun(),
        4,
        "exactly the first chunk was admitted"
    );
    {
        let observed = cancels.lock().unwrap();
        assert_eq!(observed.len(), 4, "all four parked threads entered");
        assert!(
            observed
                .iter()
                .all(|(_, cancel)| cancel.load(Ordering::Acquire)),
            "every cancel flag was set by the abandon"
        );
    }
    let (content, _) = persisted_result(&fixture, "call-1");
    assert!(
        content.to_string().contains("abandoned_running"),
        "call-1 persisted as abandoned_running: {content}"
    );
    for call_id in ["call-2", "call-3", "call-4"] {
        let (content, _) = persisted_result(&fixture, call_id);
        assert!(
            content.to_string().contains("abandoned_running"),
            "{call_id} persisted as abandoned_running: {content}"
        );
    }
    let (content, is_error) = persisted_result(&fixture, "call-5");
    assert!(
        content.to_string().contains("not_started"),
        "call-5 persisted as not_started: {content}"
    );
    assert!(is_error);
    // Releasing the threads one by one: the slot stays closed for a
    // NEW batch until the very last exit is observed.
    for name in ["park_a", "park_b", "park_c"] {
        guard.release(name);
        let exited = tokio::time::timeout_at(deadline, exited_rx.recv())
            .await
            .unwrap_or_else(|_| panic!("deadline: missing exited({name})"))
            .expect("the exited channel stays open");
        assert!(
            ["park_a", "park_b", "park_c", "park_d"].contains(&exited.as_str()),
            "a parked thread exited: {exited}"
        );
        assert!(
            slot.begin(slot.open_batch()).is_err(),
            "with {name} gone but later threads alive the slot still refuses"
        );
    }
    guard.release("park_d");
    tokio::time::timeout_at(deadline, exited_rx.recv())
        .await
        .unwrap_or_else(|_| panic!("deadline: missing exited(park_d)"))
        .expect("the exited channel stays open");
    assert!(
        slot.begin(slot.open_batch()).is_ok(),
        "once every claim of the stopped batch is done the slot admits"
    );
    let observed = server.join();
    assert_eq!(
        observed.captured.len(),
        1,
        "the server saw exactly the one scripted request — the stopped turn sent nothing more"
    );
    assert_eq!(observed.extra_connections, 0);
}

/// The registry stores `Arc<CountingRead>` directly: `Tool` is a
/// crate-local trait, so the Arc implementation can forward every
/// method by hand — the test keeps its own Arc over the same
/// counters without any adapter type.
impl Tool for Arc<CountingRead> {
    fn name(&self) -> &str {
        (**self).name()
    }
    fn description(&self) -> &str {
        (**self).description()
    }
    fn parameters(&self) -> Vec<ToolParameter> {
        (**self).parameters()
    }
    fn stop_class(&self, tool_call: &crate::context::exchange::ToolCall) -> StopClass {
        (**self).stop_class(tool_call)
    }
    fn concurrency_group(&self) -> Option<ConcurrencyGroup> {
        (**self).concurrency_group()
    }
    fn execute<'a>(&'a self, arguments: &'a str) -> ToolFuture<'a> {
        (**self).execute(arguments)
    }
    fn execute_cancellable<'a>(
        &'a self,
        tool_call: &'a crate::context::exchange::ToolCall,
        claim: crate::stop_gate::AbandonClaim,
    ) -> ToolFuture<'a> {
        (**self).execute_cancellable(tool_call, claim)
    }
}

/// E3: one abandoned read of the OLD batch blocks the next turn's
/// reads — across the registry re-open that re-hosting performs —
/// until its thread really exits; the following turn then runs both
/// reads of its small batch, with the shared-budget flag set.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn abandoned_read_blocks_the_next_small_batch_across_reopen() {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let guard = ReleaseGuard::new();
    let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let (exited_tx, mut exited_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let cancels = Arc::new(StdMutex::new(Vec::new()));
    let fixture = test_host_fixture();
    std::fs::write(
        fixture.host.project().root.join("probe.txt"),
        "probe-content",
    )
    .unwrap();
    let session_key = format!("stage3-e3-{}", uuid::Uuid::new_v4());
    let slot1 = AbandonRegistry::global().slot(&fixture.host.project().key, &session_key);
    // Round 1: one parked read, stopped while running.
    {
        let park = parked_read("park_a", &guard, &entered_tx, &exited_tx, &cancels);
        let mut tools = crate::tool::ToolRegistry::new();
        tools.register(Box::new(park));
        let mut server = ScriptedServer::serve(
            "/v1/responses",
            vec![
                tool_call_sse(&[("call-1", "park_a", "{}")], 200),
                // Round 2: a small batch that must be refused whole,
                // then its final answer.
                tool_call_sse(
                    &[
                        ("call-2", "file_read", "{\"path\":\"probe.txt\"}"),
                        ("call-3", "count_b", "{}"),
                    ],
                    200,
                ),
                sse(&completed_answer("round two done")),
                // Round 3: the same batch after the old thread exited.
                tool_call_sse(
                    &[
                        ("call-4", "file_read", "{\"path\":\"probe.txt\"}"),
                        ("call-5", "count_b", "{}"),
                    ],
                    200,
                ),
                sse(&completed_answer("round three done")),
            ],
        );
        let counting = Arc::new(CountingRead::new("count_b"));
        tools.register(Box::new(crate::tool::read_file_for_test(
            fixture.host.project().root.clone(),
        )));
        tools.register(Box::new(Arc::clone(&counting)));
        let mut model = build(&fixture, server.endpoint());
        compress(&mut model, &[5], 10_000);
        let mut sink = SharedSink {
            events: Arc::new(StdMutex::new(Vec::new())),
        };
        let gate = StopGate::new();
        let mut history = Vec::new();
        let events_handle = sink.events.clone();
        let mut run = Box::pin(run_agent(
            &mut model,
            &tools,
            &mut sink,
            "run-stage3-e3-1",
            Message {
                role: Role::User,
                content: MessageContent::Text("round one".into()),
            },
            &mut history,
            TurnControl {
                turn_id: 1,
                max_steps: 2,
                stop: &gate,
                abandon: &slot1,
                input_origin: crate::context::Origin::UserInput,
            },
        ));
        drive_until(run.as_mut(), deadline, "ToolStarted(call-1)", || {
            started(&events_handle.lock().unwrap(), "call-1").is_some()
        })
        .await
        .unwrap_or_else(|message| panic!("{message}"));
        tokio::time::timeout_at(deadline, entered_rx.recv())
            .await
            .unwrap_or_else(|_| panic!("deadline: missing entered(park_a)"))
            .expect("the entered channel stays open");
        gate.request_stop(StopCause::ManualStop);
        let outcome = tokio::time::timeout_at(deadline, run.as_mut())
            .await
            .expect("round one ends within the deadline");
        assert!(
            matches!(outcome, Err(crate::agent::AgentError::StoppedByUser)),
            "round one ends stopped: {outcome:?}"
        );
        drop(run);
        let (content, _) = persisted_result(&fixture, "call-1");
        assert!(
            content.to_string().contains("abandoned_running"),
            "call-1 abandoned: {content}"
        );
        // The re-open: the registry returns the SAME slot (production
        // bootstrap does exactly this lookup), with a fresh gate.
        let slot2 = AbandonRegistry::global().slot(&fixture.host.project().key, &session_key);
        assert!(
            Arc::ptr_eq(&slot1, &slot2),
            "re-hosting reuses the same abandon slot"
        );
        let gate2 = StopGate::new();
        // Round 2: the batch is refused while the old thread lives.
        let mut history2 = Vec::new();
        let outcome2 = tokio::time::timeout_at(
            deadline,
            run_agent(
                &mut model,
                &tools,
                &mut sink,
                "run-stage3-e3-2",
                Message {
                    role: Role::User,
                    content: MessageContent::Text("round two".into()),
                },
                &mut history2,
                TurnControl {
                    turn_id: 2,
                    max_steps: 4,
                    stop: &gate2,
                    abandon: &slot2,
                    input_origin: crate::context::Origin::UserInput,
                },
            ),
        )
        .await
        .expect("round two ends within the deadline");
        assert!(outcome2.is_ok(), "round two completes: {outcome2:?}");
        for call_id in ["call-2", "call-3"] {
            let (content, _) = persisted_result(&fixture, call_id);
            assert!(
                content.to_string().contains("abandoned_still_running"),
                "{call_id} refused as abandoned_still_running: {content}"
            );
        }
        assert_eq!(
            counting.executions(),
            0,
            "the counting read of the refused batch never ran"
        );
        let (content2, _) = persisted_result(&fixture, "call-2");
        assert!(
            !content2.to_string().contains("probe-content"),
            "the refused file_read never read the probe"
        );
        // Now the old thread exits — the ONLY remaining claim of its
        // batch — and round three's batch is admitted.
        guard.release("park_a");
        tokio::time::timeout_at(deadline, exited_rx.recv())
            .await
            .unwrap_or_else(|_| panic!("deadline: missing exited(park_a)"))
            .expect("the exited channel stays open");
        let gate3 = StopGate::new();
        let mut history3 = Vec::new();
        let outcome3 = tokio::time::timeout_at(
            deadline,
            run_agent(
                &mut model,
                &tools,
                &mut sink,
                "run-stage3-e3-3",
                Message {
                    role: Role::User,
                    content: MessageContent::Text("round three".into()),
                },
                &mut history3,
                TurnControl {
                    turn_id: 3,
                    max_steps: 4,
                    stop: &gate3,
                    abandon: &slot2,
                    input_origin: crate::context::Origin::UserInput,
                },
            ),
        )
        .await
        .expect("round three ends within the deadline");
        assert!(outcome3.is_ok(), "round three completes: {outcome3:?}");
        let (content4, error4) = persisted_result(&fixture, "call-4");
        assert!(!error4, "call-4 succeeds: {content4}");
        assert!(
            content4.to_string().contains("probe-content"),
            "the admitted file_read returns the probe content"
        );
        assert_eq!(
            counting.executions(),
            1,
            "the counting read of round three ran exactly once"
        );
        assert_eq!(
            counting.budgets(),
            vec![true],
            "two admitted reads of one batch share the budget"
        );
        let observed = server.join();
        assert_eq!(
            observed.captured.len(),
            5,
            "round one used one request, rounds two and three two each"
        );
    }
}

/// B2: the shared-budget flag follows the ADMITTED reads — a lone
/// read is unshared, two reads of one batch are shared, and a
/// restricted screen that denies the other read before admission
/// leaves the survivor unshared.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_budget_follows_admitted_reads() {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    // Lone single-call group: unshared.
    let fixture = test_host_fixture();
    let counting = Arc::new(CountingRead::new("count_a"));
    let counting_b = Arc::new(CountingRead::new("count_b"));
    let mut tools = crate::tool::ToolRegistry::new();
    tools.register(Box::new(Arc::clone(&counting)));
    tools.register(Box::new(Arc::clone(&counting_b)));
    let mut server = ScriptedServer::serve(
        "/v1/responses",
        vec![
            tool_call_sse(&[("call-1", "count_a", "{}")], 200),
            sse(&completed_answer("one")),
            tool_call_sse(
                &[("call-2", "count_a", "{}"), ("call-3", "count_b", "{}")],
                200,
            ),
            sse(&completed_answer("two")),
        ],
    );
    let mut model = build(&fixture, server.endpoint());
    compress(&mut model, &[5], 10_000);
    let mut sink = SharedSink {
        events: Arc::new(StdMutex::new(Vec::new())),
    };
    let gate = StopGate::new();
    let slot = AbandonRegistry::global().slot(
        &fixture.host.project().key,
        &format!("stage3-b2-{}", uuid::Uuid::new_v4()),
    );
    let mut history = Vec::new();
    for (turn_id, text) in [(1u64, "lone probe"), (2, "paired probe")] {
        let outcome = tokio::time::timeout_at(
            deadline,
            run_agent(
                &mut model,
                &tools,
                &mut sink,
                "run-stage3-b2",
                Message {
                    role: Role::User,
                    content: MessageContent::Text(text.into()),
                },
                &mut history,
                TurnControl {
                    turn_id,
                    max_steps: 4,
                    stop: &gate,
                    abandon: &slot,
                    input_origin: crate::context::Origin::UserInput,
                },
            ),
        )
        .await
        .expect("the turn ends within the deadline");
        assert!(outcome.is_ok(), "turn {turn_id} completes: {outcome:?}");
    }
    assert_eq!(
        counting.budgets(),
        vec![false, true],
        "the lone read is unshared, the paired one shared"
    );
    assert_eq!(counting_b.budgets(), vec![true]);
    let observed = server.join();
    assert_eq!(observed.captured.len(), 4, "two steps per scripted pair");

    // Restricted: [context_outline, file_read] — file_read is denied
    // by the maintenance screen BEFORE admission, so the outline
    // fixture runs alone in its group and budgets unshared. The
    // FillerTool under the file_read name is ALSO read-only: were it
    // grouped separately, the group would be [outline] anyway and the
    // test could pass without the screen ever being exercised.
    let fixture = test_host_fixture();
    let outline = Arc::new(CountingRead::new("context_outline"));
    struct FillerTool(String);
    impl Tool for FillerTool {
        fn name(&self) -> &str {
            "file_read"
        }
        fn description(&self) -> &str {
            &self.0
        }
        fn parameters(&self) -> Vec<ToolParameter> {
            Vec::new()
        }
        fn stop_class(&self, _tool_call: &crate::context::exchange::ToolCall) -> StopClass {
            StopClass::Abandonable
        }
        fn concurrency_group(&self) -> Option<ConcurrencyGroup> {
            Some(ConcurrencyGroup::ReadOnly)
        }
        fn execute<'a>(&'a self, _arguments: &'a str) -> ToolFuture<'a> {
            unreachable!("the restricted turn never executes file_read")
        }
    }
    let mut tools = crate::tool::ToolRegistry::new();
    tools.register(Box::new(crate::tool::CompressContextTool::new(
        fixture.host.context().clone(),
    )));
    tools.register(Box::new(Arc::clone(&outline)));
    tools.register(Box::new(FillerTool("y".repeat(300_000))));
    let restricted_call = sse(&[
        json!({"type":"response.created","response":{"id":"resp-rs","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"function_call","id":"fc-o","call_id":"outline-1","name":"context_outline","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc-o","delta":"{}"}),
        json!({"type":"response.output_item.added","output_index":1,
            "item":{"type":"function_call","id":"fc-r","call_id":"read-1","name":"file_read","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","output_index":1,"item_id":"fc-r","delta":"{\"path\":\"probe.txt\"}"}),
        terminal_usage_id(
            "completed",
            vec![
                json!({"type":"function_call","status":"completed","call_id":"outline-1","name":"context_outline","arguments":"{}"}),
                json!({"type":"function_call","status":"completed","call_id":"read-1","name":"file_read","arguments":"{\"path\":\"probe.txt\"}"}),
            ],
            30,
            "resp-rs",
        ),
    ]);
    let mut server = ScriptedServer::serve("/v1/responses", vec![restricted_call]);
    let mut model = build(&fixture, server.endpoint());
    model.context().lock().unwrap().configure_model(
        "fixture".into(),
        crate::context::request_budget::BudgetConfig {
            context_window: 410000,
            max_input_tokens: 400000,
            max_output_tokens: 10000,
        },
        false,
        None,
    );
    model.set_retry_schedule_for_test(vec![1], 10_000);
    let mut sink = SharedSink {
        events: Arc::new(StdMutex::new(Vec::new())),
    };
    let gate = StopGate::new();
    let slot = AbandonRegistry::global().slot(
        &fixture.host.project().key,
        &format!("stage3-b2rs-{}", uuid::Uuid::new_v4()),
    );
    let mut history = Vec::new();
    let outcome = tokio::time::timeout_at(
        deadline,
        run_agent(
            &mut model,
            &tools,
            &mut sink,
            "run-stage3-b2rs",
            Message {
                role: Role::User,
                content: MessageContent::Text("x".repeat(700_000)),
            },
            &mut history,
            TurnControl {
                turn_id: 1,
                max_steps: 1,
                stop: &gate,
                abandon: &slot,
                input_origin: crate::context::Origin::UserInput,
            },
        ),
    )
    .await
    .expect("the restricted turn ends within the deadline");
    let _ = outcome;
    let observed = server.join();
    assert_eq!(observed.captured.len(), 1, "exactly one restricted request");
    assert_eq!(
        outline.budgets(),
        vec![false],
        "the survivor of a screened group budgets unshared"
    );
    let (content, is_error) = persisted_result(&fixture, "read-1");
    assert!(is_error, "the screened file_read is denied: {content}");
    assert!(
        content.to_string().contains("ScopeDenied") || content.to_string().contains("denied"),
        "the denial is persisted as a denial: {content}"
    );
}
/// P1: every cursor a 4-read group returns is still continuable when
/// the group ends — the group cap keeps it inside the 8-entry FIFO.
/// Prefill: eight serial first queries fill the cache; the turn adds
/// exactly four inserts, evicting the prefill's four oldest.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cursors_of_one_read_group_all_continue() {
    use crate::tool::context_query_tests::{
        create_task, make_env, paged_args, save_received, search, search_err,
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let env = make_env();
    for id in ["ok-a", "ok-b", "ok-c", "ok-d"] {
        create_task(&env.store, id);
        save_received(&env.store, id, Some(""), &[]);
    }
    // Prefill: eight distinct first queries, direct execution. Each
    // prefill read sits under the same deadline as everything else — a
    // pending cache operation can never stall the test past it.
    let mut prefill_cursors = Vec::new();
    for prefill_index in 0..8usize {
        let page = tokio::time::timeout_at(
            deadline,
            search(&env, paged_args(prefill_index, Value::Null)),
        )
        .await
        .unwrap_or_else(|_| panic!("prefill query {prefill_index} ends within the deadline"))
        .unwrap_or_else(|error| panic!("prefill query {prefill_index} succeeds: {error}"));
        let cursor = page["next_cursor"].clone();
        assert!(
            cursor.is_string(),
            "prefill query {prefill_index} paginates"
        );
        prefill_cursors.push(cursor);
    }
    assert_eq!(env.service.cached_pages(), 8, "the cache is full");
    // The turn: four distinct first queries in ONE response — one
    // read group of exactly four.
    let calls: Vec<(String, String)> = (8..12)
        .map(|index| {
            (
                format!("call-{}", index - 7),
                paged_args(index, Value::Null).to_string(),
            )
        })
        .collect();
    run_paged_turn(&env, &calls, "stage3-p1", "page the tasks", deadline).await;
    // The group's four cursors all continue: their pages survived.
    // Every continuation read is a production cache lookup driven
    // under the same deadline — a stuck cache can never hang the run.
    for (position, (call_id, _)) in calls.iter().enumerate() {
        let cursor = persisted_cursor(&env, call_id);
        let continued =
            tokio::time::timeout_at(deadline, search(&env, paged_args(8 + position, cursor)))
                .await
                .expect("the continuation read ends within the deadline")
                .unwrap_or_else(|error| panic!("{call_id}'s cursor continues: {error}"));
        assert!(
            continued["items"]
                .as_array()
                .is_some_and(|items| !items.is_empty()),
            "{call_id}'s second page has items: {}",
            serde_json::to_string(&continued)
                .unwrap_or_default()
                .chars()
                .take(300)
                .collect::<String>()
        );
    }
    // The prefill's four oldest entries were evicted by the group's
    // inserts; the newer four survive. Continuations under the deadline.
    for (index, cursor) in prefill_cursors.iter().enumerate().take(4) {
        let error = tokio::time::timeout_at(
            deadline,
            search_err(&env, paged_args(index, cursor.clone())),
        )
        .await
        .expect("the eviction probe ends within the deadline");
        assert!(
            error.contains("CursorExpired"),
            "prefill {index} is evicted: {error}"
        );
    }
    for (index, cursor) in prefill_cursors.iter().enumerate().take(8).skip(4) {
        tokio::time::timeout_at(deadline, search(&env, paged_args(index, cursor.clone())))
            .await
            .expect("the survival probe ends within the deadline")
            .unwrap_or_else(|error| panic!("prefill {index} survives: {error}"));
    }
}

/// P2: nine first queries in one response — grouped [4] [4] [1] —
/// keep the EXISTING FIFO contract: exactly the first-published page
/// of the earliest group is evicted; every later cursor continues.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nine_paged_queries_keep_the_existing_fifo_contract() {
    use crate::tool::context_query_tests::{
        create_task, make_env, paged_args, save_received, search,
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let env = make_env();
    for id in ["ok-a", "ok-b", "ok-c", "ok-d"] {
        create_task(&env.store, id);
        save_received(&env.store, id, Some(""), &[]);
    }
    let calls: Vec<(String, String)> = (0..9)
        .map(|index| {
            (
                format!("call-{}", index + 1),
                paged_args(index, Value::Null).to_string(),
            )
        })
        .collect();
    run_paged_turn(&env, &calls, "stage3-p2", "page everything", deadline).await;
    // Exactly 8 of the 9 pages are cached; the evicted one is the
    // FIRST-PUBLISHED insert, which must come from the first chunk
    // (call-1..4) — group boundaries serialize the chunks, so every
    // insert of chunks two and three is strictly younger.
    assert_eq!(env.service.cached_pages(), 8, "the cache stays at capacity");
    let mut expired_in_first_chunk = 0;
    let mut expired_elsewhere = 0;
    for (position, (call_id, _)) in calls.iter().enumerate() {
        let cursor = persisted_cursor(&env, call_id);
        match tokio::time::timeout_at(deadline, search(&env, paged_args(position, cursor)))
            .await
            .expect("the continuation probe ends within the deadline")
        {
            Ok(_) => {}
            Err(error) => {
                assert!(
                    error.to_string().contains("CursorExpired"),
                    "{call_id}: eviction is the only accepted failure: {error}"
                );
                if position < 4 {
                    expired_in_first_chunk += 1;
                } else {
                    expired_elsewhere += 1;
                }
            }
        }
    }
    assert_eq!(
        (expired_in_first_chunk, expired_elsewhere),
        (1, 0),
        "exactly one cursor of the FIRST chunk is evicted — the FIFO contract is unchanged"
    );
}

/// A UI-marked sink: approval requests resolve non-interactively to a
/// denial — deterministic, no stdin, no waiting. This is what makes
/// the mid-group denial test possible at all.
struct UiSink {
    events: Arc<StdMutex<Vec<AgentEventKind>>>,
}

impl crate::event::EventSink for UiSink {
    fn emit(&mut self, event: AgentEvent) {
        self.events.lock().unwrap().push(event.kind);
    }
    fn is_ui(&self) -> bool {
        true
    }
}

/// A read-grouped fixture whose permission requires approval: in a UI
/// turn the admission can never prompt, so it is denied deterministically.
struct ApprovalRead {
    executions: AtomicUsize,
}

impl Tool for ApprovalRead {
    fn name(&self) -> &str {
        "approval_read"
    }
    fn description(&self) -> &str {
        "approval-needing read fixture"
    }
    fn parameters(&self) -> Vec<ToolParameter> {
        Vec::new()
    }
    fn permission(&self) -> crate::tool::ToolPermission {
        crate::tool::ToolPermission::RequiresApproval
    }
    fn stop_class(&self, _tool_call: &crate::context::exchange::ToolCall) -> StopClass {
        StopClass::Abandonable
    }
    fn concurrency_group(&self) -> Option<ConcurrencyGroup> {
        Some(ConcurrencyGroup::ReadOnly)
    }
    fn execute<'a>(&'a self, _arguments: &'a str) -> ToolFuture<'a> {
        unreachable!("the production dispatch path never calls execute on an Abandonable tool")
    }
    fn execute_cancellable<'a>(
        &'a self,
        _tool_call: &'a crate::context::exchange::ToolCall,
        claim: crate::stop_gate::AbandonClaim,
    ) -> ToolFuture<'a> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let _claim = claim;
                Ok::<String, crate::tool::ToolError>(String::new())
            })
            .await
            .map_err(|error| {
                crate::tool::ToolError::Execution(format!("approval read task failed: {error}"))
            })??;
            self.executions.fetch_add(1, Ordering::AcqRel);
            Ok("approval read ran".to_owned())
        })
    }
}

impl Tool for Arc<ApprovalRead> {
    fn name(&self) -> &str {
        (**self).name()
    }
    fn description(&self) -> &str {
        (**self).description()
    }
    fn parameters(&self) -> Vec<ToolParameter> {
        (**self).parameters()
    }
    fn permission(&self) -> crate::tool::ToolPermission {
        (**self).permission()
    }
    fn stop_class(&self, tool_call: &crate::context::exchange::ToolCall) -> StopClass {
        (**self).stop_class(tool_call)
    }
    fn concurrency_group(&self) -> Option<ConcurrencyGroup> {
        (**self).concurrency_group()
    }
    fn execute<'a>(&'a self, arguments: &'a str) -> ToolFuture<'a> {
        (**self).execute(arguments)
    }
    fn execute_cancellable<'a>(
        &'a self,
        tool_call: &'a crate::context::exchange::ToolCall,
        claim: crate::stop_gate::AbandonClaim,
    ) -> ToolFuture<'a> {
        (**self).execute_cancellable(tool_call, claim)
    }
}

/// M4 §5.2 acceptance: a group whose MIDDLE call is denied — the two
/// surviving calls execute (the denial does not split or shrink the
/// group), the denial occupies its original position, and the
/// persisted write-back order is exactly the call order. The scripted
/// server answers every request, so awaiting the turn task directly
/// IS the completion signal — no fixed timeout exists anywhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn denied_middle_call_keeps_result_order() {
    let env = crate::tool::context_query_tests::make_env();
    let search_args = crate::tool::context_query_tests::paged_args(0, Value::Null).to_string();
    let calls: Vec<(&str, &str, &str)> = vec![
        ("call-first", "search_context", search_args.as_str()),
        ("call-denied", "approval_read", "{}"),
        ("call-third", "search_context", search_args.as_str()),
    ];
    let mut server = ScriptedServer::serve(
        "/v1/responses",
        vec![tool_call_sse(&calls, 200), sse(&completed_answer("done"))],
    );
    let mut model = build(&env.fixture, server.endpoint());
    compress(&mut model, &[5], 10_000);
    let approval_read = Arc::new(ApprovalRead {
        executions: AtomicUsize::new(0),
    });
    let mut tools = crate::tool::ToolRegistry::new();
    tools.register(Box::new(crate::tool::ContextQueryTool::new(
        "search_context",
        env.fixture.host.context().clone(),
        env.service.clone(),
    )));
    tools.register(Box::new(Arc::clone(&approval_read)));
    let events = Arc::new(StdMutex::new(Vec::new()));
    let mut sink = UiSink {
        events: Arc::clone(&events),
    };
    let gate = StopGate::new();
    let slot = AbandonRegistry::global().slot(
        &env.fixture.host.project().key,
        &format!("denied-middle-{}", uuid::Uuid::new_v4()),
    );
    let mut history = Vec::new();
    let outcome = run_agent(
        &mut model,
        &tools,
        &mut sink,
        "run-denied-middle",
        Message {
            role: Role::User,
            content: MessageContent::Text("go".into()),
        },
        &mut history,
        TurnControl {
            turn_id: 1,
            max_steps: 4,
            stop: &gate,
            abandon: &slot,
            input_origin: crate::context::Origin::UserInput,
        },
    )
    .await;
    assert!(outcome.is_ok(), "the turn completes: {outcome:?}");
    let observed = server.join();
    assert_eq!(observed.captured.len(), 2, "tool step plus final answer");

    // The write-back order IS the call order, denial included.
    assert_eq!(
        persisted_call_order(&env.fixture),
        vec!["call-first", "call-denied", "call-third"],
        "the refusal occupies its original position"
    );
    // The middle result is an error; its neighbours succeeded.
    let (_, denied_error) = persisted_result(&env.fixture, "call-denied");
    assert!(denied_error, "the denied call persisted as an error");
    let (_, first_error) = persisted_result(&env.fixture, "call-first");
    let (_, third_error) = persisted_result(&env.fixture, "call-third");
    assert!(
        !first_error && !third_error,
        "the surviving calls executed and succeeded"
    );
    // The denied tool's body never ran.
    assert_eq!(
        approval_read.executions.load(Ordering::Acquire),
        0,
        "a denied call is never executed"
    );
}
