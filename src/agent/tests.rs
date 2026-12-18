//! Tests of the agent dispatch layer: the finish event's per-call output
//! preview (live-tool-result-1201) and the completion-order guarantee of
//! a concurrent batch. Success-path integration is covered by the real
//! `run_agent` + real `file_read` test in model/responses_tests.rs (T6).

use super::{execute_tool_group, finish_tool_without_execution};
use crate::context::exchange::ToolCall;
use crate::event::{AgentEvent, AgentEventKind, EventSink, TOOL_RESULT_PREVIEW_CHARS, ToolOutcome};
use crate::stop_gate::{AbandonRegistry, StopGate};
use crate::tool::ToolError;
use crate::tool::{ConcurrencyGroup, Tool, ToolFuture, ToolParameter, ToolRegistry};
use std::sync::{Arc, Mutex};

/// The sink state is shared so the test can read emitted events while
/// the dispatch future is still alive (the manual-poll test inspects
/// them at a point where part of the batch has not finished).
#[derive(Clone, Default)]
struct SharedEvents(Arc<Mutex<Vec<AgentEventKind>>>);

struct SharedSink(SharedEvents);

impl EventSink for SharedSink {
    fn emit(&mut self, event: AgentEvent) {
        self.0.0.lock().expect("events lock").push(event.kind);
    }
}

impl SharedEvents {
    fn finished(&self, call_id: &str) -> Option<AgentEventKind> {
        self.0
            .lock()
            .expect("events lock")
            .iter()
            .find(|event| {
                matches!(event, AgentEventKind::ToolFinished { call_id: id, .. } if id == call_id)
            })
            .cloned()
    }

    fn finish_count(&self) -> usize {
        self.0
            .lock()
            .expect("events lock")
            .iter()
            .filter(|event| matches!(event, AgentEventKind::ToolFinished { .. }))
            .count()
    }
}

fn call(id: &str, name: &str) -> ToolCall {
    ToolCall {
        id: id.to_string(),
        name: name.to_string(),
        arguments: "{}".to_string(),
    }
}

fn registry_with(tools: Vec<Box<dyn Tool>>) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    for tool in tools {
        registry.register(tool);
    }
    registry
}

fn abandon_slot(label: &str) -> Arc<crate::stop_gate::AbandonSlot> {
    AbandonRegistry::global().slot("live-tool-result-1201", label)
}

fn finished_preview(event: &AgentEventKind) -> &crate::event::ToolOutputPreview {
    let AgentEventKind::ToolFinished { output_preview, .. } = event else {
        panic!("not a finish event");
    };
    output_preview
        .as_ref()
        .expect("the finish carries its preview")
}

/// Test tools with the outputs this suite needs. `execute` never
/// requires a tokio runtime, so the manual-poll test can drive the
/// futures with a no-op waker and everything is deterministic.
struct EchoTool {
    name: &'static str,
    output: Result<String, &'static str>,
}

impl Tool for EchoTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "test echo tool"
    }
    fn parameters(&self) -> Vec<ToolParameter> {
        Vec::new()
    }
    fn concurrency_group(&self) -> Option<ConcurrencyGroup> {
        Some(ConcurrencyGroup::Delegation)
    }
    fn execute<'a>(&'a self, _arguments: &'a str) -> ToolFuture<'a> {
        Box::pin(async move {
            match &self.output {
                Ok(text) => Ok(text.clone()),
                Err(message) => Err(ToolError::Execution((*message).to_string())),
            }
        })
    }
}

/// A call that never completes: the deterministic stand-in for a slow
/// batch mate — no sleeps, no yields, no signals.
struct PendingTool;

impl Tool for PendingTool {
    fn name(&self) -> &str {
        "pending_tool"
    }
    fn description(&self) -> &str {
        "never completes"
    }
    fn parameters(&self) -> Vec<ToolParameter> {
        Vec::new()
    }
    fn concurrency_group(&self) -> Option<ConcurrencyGroup> {
        Some(ConcurrencyGroup::Delegation)
    }
    fn execute<'a>(&'a self, _arguments: &'a str) -> ToolFuture<'a> {
        Box::pin(std::future::pending())
    }
}

/// One manual poll of the dispatch future: `execute` of these test
/// tools never needs a runtime, so a no-op waker decides everything.
fn poll_once<F: std::future::Future>(
    future: &mut std::pin::Pin<Box<F>>,
) -> std::task::Poll<F::Output> {
    let waker = std::task::Waker::noop();
    let mut context = std::task::Context::from_waker(waker);
    future.as_mut().poll(&mut context)
}

#[test]
fn finish_preview_is_emitted_while_the_batch_mate_still_runs() {
    // The fast call is ready on the first poll; the pending call never
    // is. One manual poll of the production dispatch future must already
    // contain the fast call's OWN finish with its output preview — if
    // the implementation regressed to collecting the whole batch before
    // emitting anything, this poll shows zero finish events instead.
    let registry = registry_with(vec![
        Box::new(EchoTool {
            name: "fast_tool",
            output: Ok("fast-output".to_string()),
        }),
        Box::new(PendingTool),
    ]);
    // Deliberately ordered fast-AFTER-pending: even in batch order the
    // fast result must not wait for the earlier-pending call.
    let calls = [call("c-slow", "pending_tool"), call("c-fast", "fast_tool")];
    let refs: Vec<&ToolCall> = calls.iter().collect();
    let events = SharedEvents::default();
    let mut sink = SharedSink(events.clone());
    let gate = StopGate::new();
    let abandon = abandon_slot("manual-poll");
    let mut group = Box::pin(execute_tool_group(
        &registry, &mut sink, "run-poll", 1, 1, &refs, &gate, &abandon,
    ));
    let poll = poll_once(&mut group);
    assert!(
        matches!(poll, std::task::Poll::Pending),
        "the batch is not done — the pending call still runs"
    );
    let fast = events
        .finished("c-fast")
        .expect("the fast call's finish is already emitted mid-batch");
    assert_eq!(finished_preview(&fast).text, "fast-output");
    assert_eq!(
        events.finish_count(),
        1,
        "exactly the fast finish — nothing waits for or fabricates the pending call's"
    );
    // The future drops here with the pending call never completing:
    // no teardown races, nothing to wait for.
    drop(group);
}

#[test]
fn finish_events_carry_each_calls_own_output_preview() {
    let long = "x".repeat(TOOL_RESULT_PREVIEW_CHARS + 25);
    let registry = registry_with(vec![
        Box::new(EchoTool {
            name: "echo_empty",
            output: Ok(String::new()),
        }),
        Box::new(EchoTool {
            name: "echo_fail",
            output: Err("boom happened"),
        }),
        Box::new(EchoTool {
            name: "echo_long",
            output: Ok(long.clone()),
        }),
    ]);
    let calls = [
        call("c-empty", "echo_empty"),
        call("c-fail", "echo_fail"),
        call("c-long", "echo_long"),
        call("c-unknown", "no_such_tool"),
    ];
    let refs: Vec<&ToolCall> = calls.iter().collect();
    let events = SharedEvents::default();
    let mut sink = SharedSink(events.clone());
    let gate = StopGate::new();
    let abandon = abandon_slot("previews");
    let mut group = Box::pin(execute_tool_group(
        &registry,
        &mut sink,
        "run-previews",
        1,
        1,
        &refs,
        &gate,
        &abandon,
    ));
    // Drive the production future by hand until it completes — every
    // tool here is immediately ready, so a bounded number of polls
    // suffices and nothing ever waits on anything external.
    for _ in 0..16 {
        if poll_once(&mut group).is_ready() {
            break;
        }
    }

    // A genuinely empty output is present-and-empty, never absent.
    let empty = events.finished("c-empty").expect("empty finished");
    let preview = finished_preview(&empty);
    assert_eq!(preview.text, "");
    assert!(!preview.truncated);

    // A failed call's live display is the error itself.
    let failed = events.finished("c-fail").expect("fail finished");
    let AgentEventKind::ToolFinished { outcome, .. } = &failed else {
        panic!("not a finish event");
    };
    assert!(matches!(outcome, ToolOutcome::ExecutionFailed));
    assert_eq!(finished_preview(&failed).text, "error: boom happened");

    // The long output is cut at the shared cap with the ellipsis, the
    // exact history display shape.
    let long_event = events.finished("c-long").expect("long finished");
    let preview = finished_preview(&long_event);
    assert!(preview.truncated);
    assert_eq!(preview.text.chars().count(), TOOL_RESULT_PREVIEW_CHARS + 1);
    assert!(preview.text.ends_with('…'));
    assert!(
        long.starts_with(&preview.text[..preview.text.len() - '…'.len_utf8()]),
        "the preview minus its ellipsis is a strict prefix"
    );

    // The unknown tool fails in dispatch and still carries its error preview.
    let unknown = events.finished("c-unknown").expect("unknown finished");
    let AgentEventKind::ToolFinished { outcome, .. } = &unknown else {
        panic!("not a finish event");
    };
    assert!(matches!(outcome, ToolOutcome::UnknownTool));
    assert_eq!(finished_preview(&unknown).text, "error: unknown tool");
}

#[test]
fn finish_without_execution_carries_the_error_preview() {
    let events = SharedEvents::default();
    let mut sink = SharedSink(events.clone());
    let tool_call = call("c-denied", "file_edit");
    finish_tool_without_execution(&mut sink, "run-denied", 1, 1, &tool_call, ToolError::Denied)
        .expect_err("a call that never ran errors");
    let finished = events.finished("c-denied").expect("denied finished");
    let AgentEventKind::ToolFinished { outcome, .. } = &finished else {
        panic!("not a finish event");
    };
    assert!(matches!(outcome, ToolOutcome::Denied));
    assert_eq!(
        finished_preview(&finished).text,
        "error: tool call denied by user"
    );
}
