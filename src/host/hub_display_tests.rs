//! T2 host-side display tests: the REAL publish chain (`HostSink` →
//! `MessageRouter` → `EventHub` → broadcast, snapshot projection, and
//! the app-server wire conversion), fed with progress sequences — some
//! produced by the production SSE parser of `src/responses/stream.rs`,
//! never fabricated progress values where the parser can produce them.
//! Assertions are synchronous: `progress()` publishes before returning,
//! so the receiver drain is deterministic — no sleeps, no polling.

use super::event::{HostEvent, MessageId};
use super::hub::{EventHub, HostSink, SeenNotices};
use super::worker_events::WorkerEventSource;
use crate::app_server::wire;
use crate::event::{EventSink, JsonlEventSink};
use crate::host::test_host_fixture;
use crate::model::wire::responses::stream::ResponsesStream;
use crate::model::{ModelProgress, ModelTextKind, TextBlockId};
use crate::protocol::SessionEvent;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

fn key(output: u64) -> TextBlockId {
    TextBlockId { output, content: 0 }
}

/// A publish chain harness: real hub, real router, real snapshot.
struct Chain {
    sink: HostSink,
    receiver: tokio::sync::broadcast::Receiver<super::event::SequencedHostEvent>,
    hub: Arc<EventHub>,
}

impl Chain {
    fn new() -> (Self, crate::host::TestFixture) {
        // The fixture supplies a real SharedContext + temp trace file;
        // the hub and sink are the production types, wired by hand.
        let fixture = test_host_fixture();
        let hub = Arc::new(EventHub::new());
        let receiver = hub.sender.subscribe();
        let (_, worker_receiver) = crate::worker::worker_event_channel(8);
        let workers = Arc::new(WorkerEventSource {
            receiver: Mutex::new(worker_receiver),
            runtime: crate::worker::runtime::WorkerRuntime::default(),
            stop: crate::stop_gate::StopGate::new(),
            current_epoch: std::sync::atomic::AtomicU64::new(0),
            cancelled: Mutex::new(Default::default()),
            stop_failures: Mutex::new(Default::default()),
        });
        let trace = JsonlEventSink::with_error_output(
            fixture.paths.root().join("display-test.trace.jsonl"),
            false,
        );
        let sink = HostSink::new(
            hub.clone(),
            workers,
            trace,
            fixture.host.context().clone(),
            SeenNotices::default(),
            "run-display".into(),
        );
        (
            Self {
                sink,
                receiver,
                hub,
            },
            fixture,
        )
    }

    /// Feeds one progress event through the real sink and returns what a
    /// client would accumulate: rendered host events in publish order.
    fn feed(&mut self, progress: ModelProgress) -> Vec<String> {
        self.sink.progress(progress);
        self.drain()
    }

    fn drain(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(sequenced) = self.receiver.try_recv() {
            out.push(render(&sequenced.event));
        }
        out
    }

    fn feed_all(&mut self, events: Vec<ModelProgress>) -> Vec<String> {
        let mut out = Vec::new();
        for progress in events {
            out.extend(self.feed(progress));
        }
        out
    }
}

fn render(event: &HostEvent) -> String {
    match event {
        HostEvent::Progress {
            message_id,
            progress,
        } => {
            let id = message_id
                .as_ref()
                .map(MessageId::to_string)
                .unwrap_or_else(|| "-".into());
            match progress {
                ModelProgress::TextDelta { kind, delta, .. } => {
                    format!("delta {id} {kind:?} {delta}")
                }
                ModelProgress::MessageCompleted { kind, text, .. } => {
                    format!("completed {id} {kind:?} {text}")
                }
                other => format!("progress - {other:?}").chars().take(60).collect(),
            }
        }
        other => format!("host {other:?}").chars().take(60).collect(),
    }
}

fn started() -> ModelProgress {
    ModelProgress::ResponseStarted { step: 1 }
}

fn delta(kind: ModelTextKind, text: &str, output: Option<u64>) -> ModelProgress {
    ModelProgress::TextDelta {
        kind,
        delta: text.to_owned(),
        block: output.map(key),
    }
}

fn completed(kind: ModelTextKind, text: &str) -> ModelProgress {
    ModelProgress::MessageCompleted {
        kind,
        text: text.to_owned(),
        source_message_id: None,
    }
}

/// Production-parse integration: real SSE bytes through the real stream
/// parser produce the progress sequence this test feeds into the real
/// sink — no fabricated deltas.
fn parse_sse(events: &[Value]) -> Vec<ModelProgress> {
    let mut wire_bytes = String::new();
    for event in events {
        wire_bytes.push_str(&format!(
            "event: {}\r\ndata: {}\r\n\r\n",
            event["type"].as_str().unwrap(),
            event
        ));
    }
    let mut stream = ResponsesStream::default();
    let mut progress = Vec::new();
    stream
        .push(wire_bytes.as_bytes(), &mut |event| progress.push(event))
        .unwrap();
    progress
}

/// T2 (a8) dispatch→publish chain with REAL parsing: the parser-produced
/// deltas plus the record the dispatch layer emits for the terminal
/// output must yield one completed row per output item — the no-delta
/// item included — and nothing else. Uses the same multi-item shape as
/// the production dispatch test.
#[tokio::test]
async fn a8_multi_item_record_through_publish_chain() {
    let (mut chain, _fixture) = Chain::new();
    let parsed = parse_sse(&[
        json!({"type":"response.created","response":{"id":"resp-1","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"message","phase":"commentary","content":[{"type":"output_text","text":""}]}}),
        json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"先读"}),
        json!({"type":"response.output_item.added","output_index":1,
            "item":{"type":"message","phase":"commentary","content":[{"type":"output_text","text":""}]}}),
        json!({"type":"response.output_text.delta","output_index":1,"content_index":0,"delta":"再委"}),
        json!({"type":"response.output_item.added","output_index":2,
            "item":{"type":"message","phase":"commentary","content":[{"type":"output_text","text":""}]}}),
    ]);
    // The parsed deltas must carry real output indexes already here.
    let keyed: Vec<u64> = parsed
        .iter()
        .filter_map(|event| match event {
            ModelProgress::TextDelta { block, .. } => block.map(|key| key.output),
            _ => None,
        })
        .collect();
    assert_eq!(keyed, vec![0, 1]);

    chain.hub.publish(HostEvent::TurnStarted {
        turn_id: 0,
        text: "t".into(),
        started_at_ms: 0,
        before_message_id: None,
        origin: crate::host::TurnOrigin::UserInput,
    });
    let mut lines = chain.feed(started());
    lines.extend(chain.feed_all(parsed));
    // What `dispatch` emits after the commit for the terminal output.
    lines.extend(chain.feed(ModelProgress::ResponseBlocks {
        blocks: vec![
            (key(0), ModelTextKind::Commentary, "先读配置文件。".into()),
            (
                key(1),
                ModelTextKind::Commentary,
                "再委派给 worker 排查。".into(),
            ),
            (key(2), ModelTextKind::Commentary, "完成后汇总。".into()),
        ],
        source_message_id: None,
    }));
    // A ToolCalls response emits no aggregate completion; nothing may
    // follow the record.
    let meaningful: Vec<String> = lines
        .iter()
        .filter(|line| line.starts_with("delta") || line.starts_with("completed"))
        .cloned()
        .collect();
    let id = |n: usize| format!("run-display:0:1:{n}");
    assert_eq!(
        meaningful,
        vec![
            format!("delta {} Commentary 先读", id(0)),
            format!("delta {} Commentary 再委", id(1)),
            format!("completed {} Commentary 先读配置文件。", id(0)),
            format!("completed {} Commentary 再委派给 worker 排查。", id(1)),
            format!("delta {} Commentary 完成后汇总。", id(2)),
            format!("completed {} Commentary 完成后汇总。", id(2)),
        ]
    );
    assert_snapshot_completed(&chain, 3);
}

fn assert_snapshot_completed(chain: &Chain, count: usize) {
    let subscription = chain.hub.attach();
    let partial = &subscription
        .snapshot
        .active_turn
        .as_ref()
        .expect("snapshot has no active turn — publish a turn start in the test")
        .partial;
    assert_eq!(
        partial.iter().filter(|row| row.completed).count(),
        count,
        "snapshot rows: {partial:?}"
    );
}

/// T2 (a4)+(a5): the agent's maintenance suppression — applied with the
/// REAL predicate of `src/agent.rs` — removes every streamed fragment and
/// the record of a maintenance step. After the commit the agent shows
/// exactly one notice + exactly one body completion; in the non-
/// maintenance case the same sequence completes the streamed row in
/// place, with no duplicate body line.
#[tokio::test]
async fn a4_maintenance_suppression_then_notice_and_body() {
    use crate::agent::display_suppressed;

    // The predicate must cover the record (T2.1 test).
    for variant in [
        delta(ModelTextKind::Answer, "x", Some(0)),
        completed(ModelTextKind::Answer, "x"),
        ModelProgress::ResponseBlocks {
            blocks: vec![],
            source_message_id: None,
        },
    ] {
        assert!(
            display_suppressed(true, &variant),
            "{variant:?} not suppressed"
        );
        assert!(!display_suppressed(false, &variant));
    }
    for visible in [
        started(),
        ModelProgress::Notice { text: "n".into() },
        ModelProgress::ToolCall {
            name: "t".into(),
            call_id: "c".into(),
        },
        ModelProgress::ResponseCompleted,
    ] {
        assert!(
            !display_suppressed(true, &visible),
            "{visible:?} wrongly suppressed"
        );
    }

    // Compose exactly what the agent emits in the maintenance case: the
    // suppression predicate gates every model event, then the commit
    // decision emits notice + body.
    let model_events = vec![
        delta(ModelTextKind::Commentary, "正", Some(0)),
        ModelProgress::ResponseBlocks {
            blocks: vec![(key(0), ModelTextKind::Commentary, "正文。".into())],
            source_message_id: None,
        },
        completed(ModelTextKind::Commentary, "正文。"),
    ];
    let forwarded: Vec<ModelProgress> = model_events
        .into_iter()
        .filter(|event| !display_suppressed(true, event))
        .collect();
    assert!(
        forwarded.is_empty(),
        "maintenance leaked model display events"
    );

    let (mut chain, _fixture) = Chain::new();
    chain.hub.publish(HostEvent::TurnStarted {
        turn_id: 0,
        text: "t".into(),
        started_at_ms: 0,
        before_message_id: None,
        origin: crate::host::TurnOrigin::UserInput,
    });
    chain.feed(started());
    let mut lines = chain.feed_all(forwarded);
    // The agent's post-commit display: one notice, one body completion.
    lines.extend(chain.feed(ModelProgress::Notice {
        text: "上下文检查点已提交，任务继续".into(),
    }));
    lines.extend(chain.feed(completed(ModelTextKind::Commentary, "正文。")));
    let body_rows: Vec<&String> = lines.iter().filter(|line| line.contains("正文")).collect();
    assert_eq!(
        body_rows.len(),
        1,
        "exactly one body row during maintenance: {lines:?}"
    );
    assert!(
        body_rows[0].starts_with("completed") && body_rows[0].ends_with("Commentary 正文。"),
        "the body is the completion: {lines:?}"
    );
    assert!(
        lines.iter().all(|line| !line.starts_with("delta")),
        "no streamed row may exist during maintenance: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("检查点已提交")),
        "exactly one notice line: {lines:?}"
    );
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.contains("检查点已提交"))
            .count(),
        1
    );
}

/// (a5): the same sequence outside maintenance — the streamed row is
/// completed in place by the record; neither the record nor the manual
/// completion duplicates it.
#[tokio::test]
async fn a5_non_maintenance_completes_in_place_no_duplicate() {
    let (mut chain, _fixture) = Chain::new();
    chain.hub.publish(HostEvent::TurnStarted {
        turn_id: 0,
        text: "t".into(),
        started_at_ms: 0,
        before_message_id: None,
        origin: crate::host::TurnOrigin::UserInput,
    });
    let mut lines = chain.feed(started());
    lines.extend(chain.feed(delta(ModelTextKind::Commentary, "正", Some(0))));
    lines.extend(chain.feed(ModelProgress::ResponseBlocks {
        blocks: vec![(key(0), ModelTextKind::Commentary, "正文。".into())],
        source_message_id: None,
    }));
    lines.extend(chain.feed(completed(ModelTextKind::Commentary, "正文。")));
    let meaningful: Vec<String> = lines
        .iter()
        .filter(|line| line.starts_with("delta") || line.starts_with("completed"))
        .cloned()
        .collect();
    assert_eq!(
        meaningful,
        vec![
            "delta run-display:0:1:0 Commentary 正".to_owned(),
            "completed run-display:0:1:0 Commentary 正文。".to_owned(),
        ]
    );
}

/// T2 (a6): the pending-intents notice is an independent line — the final
/// answer completion keeps the identity of its streamed block (same id),
/// the notice never merges into it.
#[tokio::test]
async fn a6_notice_independent_of_answer_identity() {
    let (mut chain, _fixture) = Chain::new();
    chain.hub.publish(HostEvent::TurnStarted {
        turn_id: 0,
        text: "t".into(),
        started_at_ms: 0,
        before_message_id: None,
        origin: crate::host::TurnOrigin::UserInput,
    });
    let mut lines = chain.feed(started());
    lines.extend(chain.feed(delta(ModelTextKind::Answer, "答", Some(0))));
    lines.extend(chain.feed(ModelProgress::Notice {
        text: "仍待处理（未自动履行，不增加模型步骤）：[]".into(),
    }));
    lines.extend(chain.feed(ModelProgress::ResponseBlocks {
        blocks: vec![(key(0), ModelTextKind::Answer, "答案。".into())],
        source_message_id: None,
    }));
    lines.extend(chain.feed(completed(ModelTextKind::Answer, "答案。")));
    let id0 = "run-display:0:1:0";
    assert!(
        lines
            .iter()
            .any(|line| line == &format!("delta {id0} Answer 答")),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line == &format!("completed {id0} Answer 答案。")),
        "the completion must reuse the streamed id: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("仍待处理")),
        "notice missing: {lines:?}"
    );
    // The notice never carries the answer's message id.
    let notice_line = lines.iter().find(|line| line.contains("仍待处理")).unwrap();
    assert!(
        !notice_line.contains(id0),
        "notice merged into the answer row"
    );
}

/// T2 (a9) without block identity: fragments never complete, the
/// authoritative text lands on its own row — zero body loss.
#[tokio::test]
async fn a9_unkeyed_fragments_stay_unconfirmed() {
    let (mut chain, _fixture) = Chain::new();
    chain.hub.publish(HostEvent::TurnStarted {
        turn_id: 0,
        text: "t".into(),
        started_at_ms: 0,
        before_message_id: None,
        origin: crate::host::TurnOrigin::UserInput,
    });
    let mut lines = chain.feed(started());
    lines.extend(chain.feed(delta(ModelTextKind::Answer, "A", None)));
    lines.extend(chain.feed(delta(ModelTextKind::Commentary, "x", None)));
    lines.extend(chain.feed(delta(ModelTextKind::Answer, "B", None)));
    lines.extend(chain.feed(completed(ModelTextKind::Answer, "AB")));
    let completion = lines
        .iter()
        .find(|line| line.starts_with("completed"))
        .unwrap();
    assert!(
        completion.contains("Answer AB"),
        "authoritative completion missing: {lines:?}"
    );
    // The completion must be its OWN row, not either fragment's id.
    assert!(completion.contains("run-display:0:1:3"), "{completion}");
    // Snapshot: the fragments are rows 0/1/2 and stay incomplete.
    let subscription = chain.hub.attach();
    let partial = &subscription.snapshot.active_turn.as_ref().unwrap().partial;
    assert_eq!(partial.len(), 4);
    assert!(!partial[0].completed && !partial[1].completed && !partial[2].completed);
    assert!(partial[3].completed);
}

/// T2 (a10): a failed/incomplete response — fragments never complete, no
/// record, no completion. After the turn they are the unconfirmed rows
/// the projection carries (history convergence is the client's tail
/// rule, not the host's).
#[tokio::test]
async fn a10_incomplete_stream_never_completes() {
    let (mut chain, _fixture) = Chain::new();
    chain.hub.publish(HostEvent::TurnStarted {
        turn_id: 0,
        text: "t".into(),
        started_at_ms: 0,
        before_message_id: None,
        origin: crate::host::TurnOrigin::UserInput,
    });
    let parsed = parse_sse(&[
        json!({"type":"response.created","response":{"id":"resp-x","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"message","phase":"final_answer","content":[{"type":"output_text","text":""}]}}),
        json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"unfinished"}),
    ]);
    chain.hub.publish(HostEvent::TurnStarted {
        turn_id: 0,
        text: "t".into(),
        started_at_ms: 0,
        before_message_id: None,
        origin: crate::host::TurnOrigin::UserInput,
    });
    let mut lines = chain.feed(started());
    lines.extend(chain.feed_all(parsed));
    lines.extend(chain.feed(ModelProgress::ResponseFailed {
        message: "incomplete: max_output_tokens".into(),
    }));
    assert!(
        lines.iter().all(|line| !line.starts_with("completed")),
        "incomplete stream completed a row: {lines:?}"
    );
    let subscription = chain.hub.attach();
    let partial = &subscription.snapshot.active_turn.as_ref().unwrap().partial;
    assert_eq!(partial.len(), 1);
    assert_eq!(partial[0].text, "unfinished");
    assert!(!partial[0].completed, "fragment wrongly completed");
}

/// Wire conversion compatibility: delta and completion of one logical
/// message map to the same protocol message id, notices become ordinary
/// commentary completions, and the display-only variants never reach the
/// wire at all.
#[tokio::test]
async fn wire_events_carry_stable_ids_and_no_record_variants() {
    let (mut chain, _fixture) = Chain::new();
    chain.hub.publish(HostEvent::TurnStarted {
        turn_id: 0,
        text: "t".into(),
        started_at_ms: 0,
        before_message_id: None,
        origin: crate::host::TurnOrigin::UserInput,
    });
    // Feed through the sink WITHOUT draining, then collect everything a
    // client would have received — the wire conversion input.
    chain.sink.progress(started());
    chain
        .sink
        .progress(delta(ModelTextKind::Answer, "a", Some(0)));
    chain.sink.progress(ModelProgress::Notice {
        text: "hint".into(),
    });
    chain.sink.progress(ModelProgress::ResponseBlocks {
        blocks: vec![(key(0), ModelTextKind::Answer, "answer".into())],
        source_message_id: None,
    });
    let mut events = Vec::new();
    while let Ok(sequenced) = chain.receiver.try_recv() {
        events.push(sequenced.event.clone());
    }
    let wire_events: Vec<SessionEvent> = events
        .iter()
        .filter_map(|event| wire::session_event("run-display", event.as_ref()))
        .collect();
    let ids: Vec<crate::protocol::ids::MessageRef> = wire_events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::MessageDelta { message_id, .. }
            | SessionEvent::MessageCompleted { message_id, .. } => Some(message_id.clone()),
            _ => None,
        })
        .collect();
    // delta(0) + notice(completed commentary, own id) + record-completed(0):
    // the answer delta and completion share one id; the notice's differs.
    assert_eq!(ids.len(), 3, "{wire_events:?}");
    assert_eq!(ids[0], ids[2], "answer delta/completion id mismatch");
    assert_ne!(ids[1], ids[0], "notice must not share the answer id");
    // The projection upsert: completion must not reorder rows. Feed a
    // second keyed delta AFTER the first completed, then complete it.
    let _ = chain.feed(delta(ModelTextKind::Commentary, "c", Some(1)));
    let _ = chain.feed(completed(ModelTextKind::Commentary, "cc"));
    let subscription = chain.hub.attach();
    let partial = &subscription.snapshot.active_turn.as_ref().unwrap().partial;
    let positions: Vec<usize> = partial.iter().map(|row| row.message_id.index).collect();
    let mut sorted = positions.clone();
    sorted.sort_unstable();
    assert_eq!(positions, sorted, "completions reordered rows: {partial:?}");
}

/// iphone-active-history-overlap-1127 wire shape: a completion stamped by
/// the producer's post-commit source serializes `sourceMessageId` into
/// the `message/completed` JSON and the snapshot's partial; `turn/started`
/// serializes `beforeMessageId` and the snapshot active turn carries it.
#[tokio::test]
async fn wire_and_snapshot_carry_source_and_before_message_ids() {
    let (mut chain, _fixture) = Chain::new();
    chain.hub.publish(HostEvent::TurnStarted {
        turn_id: 0,
        text: "t".into(),
        started_at_ms: 0,
        before_message_id: Some(41),
        origin: crate::host::TurnOrigin::UserInput,
    });
    chain.sink.progress(started());
    chain
        .sink
        .progress(delta(ModelTextKind::Answer, "流", Some(0)));
    chain.sink.progress(ModelProgress::ResponseBlocks {
        blocks: vec![(key(0), ModelTextKind::Answer, "完整回答".into())],
        source_message_id: Some(43),
    });
    let mut events = Vec::new();
    while let Ok(sequenced) = chain.receiver.try_recv() {
        events.push(sequenced.event.clone());
    }
    let wire_events: Vec<SessionEvent> = events
        .iter()
        .filter_map(|event| wire::session_event("run-display", event.as_ref()))
        .collect();
    // turn/started carries the boundary: serialized JSON, the exact
    // bytes a client decodes.
    let started_json = wire_events
        .iter()
        .find_map(|event| match event {
            SessionEvent::TurnStarted {
                before_message_id, ..
            } => Some((serde_json::to_value(event).unwrap(), *before_message_id)),
            _ => None,
        })
        .expect("turn/started missing");
    assert_eq!(started_json.1, Some(41));
    assert_eq!(started_json.0["payload"]["beforeMessageId"], json!(41));
    // The record-expanded completion carries the REAL persisted id in
    // the serialized payload — not the display composite id.
    let completed_json = wire_events
        .iter()
        .find_map(|event| match event {
            SessionEvent::MessageCompleted {
                source_message_id, ..
            } if source_message_id.is_some() => {
                Some((serde_json::to_value(event).unwrap(), *source_message_id))
            }
            _ => None,
        })
        .expect("no sourced completion");
    assert_eq!(completed_json.1, Some(43));
    assert_eq!(completed_json.0["payload"]["sourceMessageId"], json!(43));
    // The durable completion has a seq; the source rides the durable copy.
    let durable: Vec<&super::event::SequencedHostEvent> = Vec::new();
    let _ = durable;
    // Snapshot projection: a mid-turn attach sees the SAME source in the
    // partial and the SAME boundary on the active turn.
    let subscription = chain.hub.attach();
    let active = subscription
        .snapshot
        .active_turn
        .as_ref()
        .expect("active turn missing");
    assert_eq!(active.before_message_id, Some(41));
    let partial = active
        .partial
        .iter()
        .find(|row| row.completed)
        .expect("no completed partial");
    assert_eq!(partial.source_message_id, Some(43));
    // Older kernels: absent source must serialize as absent, never as 0.
    let (mut chain2, _fixture2) = Chain::new();
    chain2.hub.publish(HostEvent::TurnStarted {
        turn_id: 0,
        text: "t".into(),
        started_at_ms: 0,
        before_message_id: None,
        origin: crate::host::TurnOrigin::UserInput,
    });
    chain2.sink.progress(started());
    chain2
        .sink
        .progress(delta(ModelTextKind::Answer, "x", Some(0)));
    chain2.sink.progress(ModelProgress::ResponseBlocks {
        blocks: vec![(key(0), ModelTextKind::Answer, "y".into())],
        source_message_id: None,
    });
    let mut events2 = Vec::new();
    while let Ok(sequenced) = chain2.receiver.try_recv() {
        events2.push(sequenced.event.clone());
    }
    let completions: Vec<Value> = events2
        .iter()
        .filter_map(|event| wire::session_event("run-display", event.as_ref()))
        .filter_map(|event| match event {
            SessionEvent::MessageCompleted { .. } => Some(serde_json::to_value(&event).unwrap()),
            _ => None,
        })
        .collect();
    assert!(!completions.is_empty());
    for json in completions {
        assert!(
            json["payload"].get("sourceMessageId").is_none(),
            "absent source serialized: {json}"
        );
    }
}
