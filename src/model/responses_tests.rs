//! T2 production-chain tests for the Responses backend: real SSE parsing
//! in `read_stream`, real `dispatch` (incl. the output commit into a real
//! session's context.json) and the display-only final block record. The
//! endpoint is a loopback server scripted with SSE bytes — never a mock
//! model: parsing, identity tracking, commit and progress emission all
//! run the production code. The session fixture is the production
//! `open_session_runtime` path (a private 0700 HOME).

use crate::context::exchange::{Message, MessageContent, Role};
use crate::host::test_host_fixture;
use crate::model::{Model, ModelProgress, ModelTextKind, ResponsesModel, TextBlockId};
use serde_json::{Value, json};
use std::time::Duration;

use super::test_server::ScriptedServer;

pub(super) fn sse(events: &[Value]) -> String {
    let mut wire = String::new();
    for event in events {
        wire.push_str(&format!(
            "event: {}\r\ndata: {}\r\n\r\n",
            event["type"].as_str().unwrap(),
            event
        ));
    }
    wire
}

fn message_item(index: u64, phase: &str) -> Value {
    json!({"type":"response.output_item.added","output_index":index,
        "item":{"type":"message","phase":phase,"content":[{"type":"output_text","text":""}]}})
}

fn text_delta(index: u64, delta: &str) -> Value {
    json!({"type":"response.output_text.delta","output_index":index,"content_index":0,"delta":delta})
}

fn output_message(text: &str, phase: &str) -> Value {
    json!({"type":"message","role":"assistant","status":"completed","phase":phase,
        "content":[{"type":"output_text","text":text}]})
}

pub(super) fn terminal(status: &str, output: Vec<Value>) -> Value {
    terminal_usage(status, output, 11)
}

fn terminal_usage(status: &str, output: Vec<Value>, input_tokens: u64) -> Value {
    terminal_usage_id(status, output, input_tokens, "resp-t")
}

/// The terminal event carries the SAME response id as `response.created` —
/// the stream integrity check rejects a changed id as a protocol violation.
pub(super) fn terminal_usage_id(
    status: &str,
    output: Vec<Value>,
    input_tokens: u64,
    id: &str,
) -> Value {
    json!({"type":format!("response.{status}"),"response":{
        "id":id,"status":status,"output":output,
        "usage":{"input_tokens":input_tokens,"output_tokens":5,"total_tokens":input_tokens+5}}})
}

pub(super) fn user(text: &str) -> Vec<Message> {
    vec![Message {
        role: Role::User,
        content: MessageContent::Text(text.to_owned()),
    }]
}

fn progress_blocks(
    events: &[ModelProgress],
) -> Vec<(&Vec<(TextBlockId, ModelTextKind, String)>, Option<u64>)> {
    events
        .iter()
        .filter_map(|event| match event {
            ModelProgress::ResponseBlocks {
                blocks,
                source_message_id,
            } => Some((blocks, *source_message_id)),
            _ => None,
        })
        .collect()
}

fn keyed_deltas(events: &[ModelProgress]) -> Vec<(u64, ModelTextKind, &str)> {
    events
        .iter()
        .filter_map(|event| match event {
            ModelProgress::TextDelta { kind, delta, block } => {
                block.map(|key| (key.output, *kind, delta.as_str()))
            }
            _ => None,
        })
        .collect()
}

pub(super) fn build(fixture: &crate::host::TestFixture, endpoint: &str) -> ResponsesModel {
    ResponsesModel::new(
        endpoint.to_owned(),
        "fixture-key".into(),
        "first".into(),
        100_000,
        10_000,
        Duration::from_secs(30),
        fixture.host.context().clone(),
    )
    .unwrap()
}

/// T2 (a8) production chain: real SSE parse → dispatch → commit. Three
/// commentary items, the third without any delta; a function call at the
/// end. The final block record must list every item by its REAL output
/// index with the terminal `response.output` text — never the streamed
/// fragments — and the output must be committed to the real context.json.
#[tokio::test]
async fn multi_item_stream_emits_record_with_real_indexes_and_commits() {
    let fixture = test_host_fixture();
    let events = vec![
        json!({"type":"response.created","response":{"id":"resp-t","status":"in_progress"}}),
        message_item(0, "commentary"),
        text_delta(0, "先读"),
        message_item(1, "commentary"),
        text_delta(1, "再委"),
        message_item(2, "commentary"),
        json!({"type":"response.output_item.added","output_index":3,
            "item":{"type":"function_call","id":"fc-1","call_id":"call-1","name":"work_agent","arguments":""}}),
        terminal(
            "completed",
            vec![
                output_message("先读配置文件。", "commentary"),
                output_message("再委派给 worker 排查。", "commentary"),
                output_message("完成后汇总。", "commentary"),
                json!({"type":"function_call","status":"completed","call_id":"call-1","name":"work_agent","arguments":"{}"}),
            ],
        ),
    ];
    let mut server = ScriptedServer::serve("/v1/responses", vec![sse(&events)]);
    let mut model = build(&fixture, server.endpoint());
    let mut progress: Vec<ModelProgress> = Vec::new();
    let prepared = model
        .prepare_response(
            &user("hi"),
            &[],
            &mut |_| {},
            &crate::stop_gate::StopGate::new(),
            crate::context::Origin::UserInput,
        )
        .unwrap();
    let output = model
        .dispatch(
            prepared,
            &mut |event| progress.push(event),
            &crate::stop_gate::StopGate::new(),
        )
        .await
        .unwrap();
    server.join();

    // Deltas carry the real output_index identity (T2.2).
    assert_eq!(
        keyed_deltas(&progress),
        vec![
            (0, ModelTextKind::Commentary, "先读"),
            (1, ModelTextKind::Commentary, "再委"),
        ]
    );
    let records = progress_blocks(&progress);
    assert_eq!(
        records.len(),
        1,
        "exactly one final block record: {progress:?}"
    );
    let (record, record_source) = records[0];
    assert_eq!(
        record
            .iter()
            .map(|(key, kind, text)| (key.output, key.content, *kind, text.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (0, 0, ModelTextKind::Commentary, "先读配置文件。"),
            (1, 0, ModelTextKind::Commentary, "再委派给 worker 排查。"),
            // The no-delta item appears too, with its final text.
            (2, 0, ModelTextKind::Commentary, "完成后汇总。"),
        ]
    );
    // The record follows the deltas (it is emitted only after the
    // output commit, at the very end of dispatch).
    let last_delta = progress
        .iter()
        .rposition(|event| matches!(event, ModelProgress::TextDelta { .. }))
        .unwrap();
    let record_at = progress
        .iter()
        .position(|event| matches!(event, ModelProgress::ResponseBlocks { .. }))
        .unwrap();
    assert!(record_at > last_delta);
    assert!(
        matches!(
            output.response,
            crate::context::exchange::ModelResponse::ToolCalls(_)
        ),
        "the response ends in a function call"
    );
    // Real commit evidence: the session's context.json now carries the
    // output items (tool use block persisted).
    let state = fixture.host.context().lock().unwrap().snapshot_state();
    let committed = state
        .messages()
        .iter()
        .flat_map(|message| message.blocks.iter())
        .any(|block| matches!(block, crate::context::CanonicalBlock::ToolUse { call_id, .. } if call_id == "call-1"));
    assert!(committed, "output not committed to the real context");
    // Source mapping: the record's source_message_id is the id of the ONE
    // persisted message the whole response committed as — the same rows a
    // `session/history` read projects, so a client can dedupe by id.
    let source = record_source.expect("the committed record must carry its persisted id");
    let record_messages: Vec<u64> = state
        .messages()
        .iter()
        .filter(|message| {
            message
                .blocks
                .iter()
                .any(|block| matches!(block, crate::context::CanonicalBlock::ToolUse { call_id, .. } if call_id == "call-1"))
        })
        .map(|message| message.id.value())
        .collect();
    assert_eq!(
        record_messages.len(),
        1,
        "one response, one persisted record"
    );
    assert_eq!(
        record_messages[0], source,
        "source id is not the committed record"
    );
    // And the record carries every text block of the SAME source: multi-block
    // one-source rows dedupe together, never by text equality.
    assert!(
        record.len() >= 2,
        "expected several text blocks in one record"
    );
    // The session/history projection a client reads surfaces the SAME
    // persisted id as assistant rows — the exact dedupe target.
    let page = crate::host::project_history(&state, None, 100);
    let projected: Vec<u64> = page
        .rows
        .iter()
        .filter_map(|row| match row {
            crate::host::HistoryRow::AssistantText { message_id, .. } => Some(*message_id),
            _ => None,
        })
        .collect();
    assert!(
        projected.contains(&source),
        "history projection must expose the source id {source}: {projected:?}"
    );
}

/// The input boundary contract `beforeMessageId + 1` rests on: whatever
/// the context already holds, the next user input commits as EXACTLY the
/// next message id during preparation — before any network wait, before
/// any step outcome. Verified for a fresh context (id 1) and a non-empty
/// one (high-water + 1), through the real prepare path.
#[tokio::test]
async fn input_commits_at_before_plus_one_during_prepare() {
    let fixture = test_host_fixture();
    let mut server = ScriptedServer::serve(
        "/v1/responses",
        vec![sse(&[
            json!({"type":"response.created","response":{"id":"resp-t","status":"in_progress"}}),
            message_item(0, "final_answer"),
            text_delta(0, "好"),
            terminal("completed", vec![output_message("好的。", "final_answer")]),
        ])],
    );
    let mut model = build(&fixture, server.endpoint());
    // Fresh context: no messages at all, so before = none and the first
    // input must land at id 1 (= 0 + 1, the serialized boundary).
    assert!(
        fixture
            .host
            .context()
            .lock()
            .unwrap()
            .last_message_id()
            .is_none()
    );
    let _prepared = model
        .prepare_response(
            &user("第一句"),
            &[],
            &mut |_| {},
            &crate::stop_gate::StopGate::new(),
            crate::context::Origin::UserInput,
        )
        .unwrap();
    {
        let state = fixture.host.context().lock().unwrap().snapshot_state();
        let messages = state.messages();
        assert_eq!(messages.len(), 1, "input commits during prepare");
        assert_eq!(messages[0].id.value(), 1, "empty context: input is id 1");
        assert_eq!(messages[0].role, crate::context::ContextRole::User);
    }
    // Non-empty: after the dispatch, prepare ANOTHER turn's input — it
    // must land at high-water + 1, never overwriting or skipping.
    let prepared_empty = model
        .prepare_response(
            &[],
            &[],
            &mut |_| {},
            &crate::stop_gate::StopGate::new(),
            crate::context::Origin::UserInput,
        )
        .unwrap();
    let output = model
        .dispatch(
            prepared_empty,
            &mut |_| {},
            &crate::stop_gate::StopGate::new(),
        )
        .await
        .unwrap();
    assert!(
        output.source_message_id.is_some(),
        "committed response carries its source"
    );
    server.join();
    let high = fixture
        .host
        .context()
        .lock()
        .unwrap()
        .last_message_id()
        .expect("messages exist now");
    let _prepared2 = model
        .prepare_response(
            &user("第二句"),
            &[],
            &mut |_| {},
            &crate::stop_gate::StopGate::new(),
            crate::context::Origin::UserInput,
        )
        .unwrap();
    let state = fixture.host.context().lock().unwrap().snapshot_state();
    let last = state.messages().last().unwrap();
    assert_eq!(
        last.id.value(),
        high + 1,
        "non-empty: input is high-water + 1"
    );
    assert_eq!(last.role, crate::context::ContextRole::User);
}

/// T2 (a10): an explicit terminal status other than `completed` — even
/// when every output item is individually completed — must NOT emit the
/// final block record: it is the completion authority, and a truncated
/// response must never look like a finished answer.
#[tokio::test]
async fn incomplete_terminal_emits_no_record() {
    for status in ["incomplete", "cancelled", "failed"] {
        let fixture = test_host_fixture();
        let events = vec![
            json!({"type":"response.created","response":{"id":"resp-t","status":"in_progress"}}),
            message_item(0, "commentary"),
            text_delta(0, "partial"),
            terminal(
                status,
                vec![output_message("partially finished text", "commentary")],
            ),
        ];
        let mut server = ScriptedServer::serve("/v1/responses", vec![sse(&events)]);
        let mut model = build(&fixture, server.endpoint());
        let mut progress: Vec<ModelProgress> = Vec::new();
        let prepared = model
            .prepare_response(
                &user("hi"),
                &[],
                &mut |_| {},
                &crate::stop_gate::StopGate::new(),
                crate::context::Origin::UserInput,
            )
            .unwrap();
        let result = model
            .dispatch(
                prepared,
                &mut |event| progress.push(event),
                &crate::stop_gate::StopGate::new(),
            )
            .await;
        server.join();
        assert!(
            result.is_err(),
            "{status} terminal must not dispatch as success"
        );
        assert!(
            progress_blocks(&progress).is_empty(),
            "{status} terminal emitted a completion record: {progress:?}"
        );
    }
}

/// T2.2: the record is emitted only after the output COMMIT succeeds. A
/// session directory turned read-only after preparation makes the
/// production append fail; the record must not appear even though the
/// terminal status is `completed` and parsing succeeded.
#[tokio::test]
async fn commit_failure_suppresses_the_record() {
    let fixture = test_host_fixture();
    let events = vec![
        json!({"type":"response.created","response":{"id":"resp-t","status":"in_progress"}}),
        message_item(0, "final_answer"),
        text_delta(0, "answer"),
        terminal(
            "completed",
            vec![output_message("the answer", "final_answer")],
        ),
    ];
    // The production commit writes context.json atomically inside the
    // session directory. The hook runs INSIDE the server thread after
    // the request arrived: the input commit and the generation-attempt
    // record already persisted (they must — they precede the request),
    // and only the output append hits the read-only directory.
    let session_dir = fixture
        .paths
        .session_dir(fixture.host.project(), fixture.host.session_id());
    use std::os::unix::fs::PermissionsExt;
    let writable = std::fs::metadata(&session_dir).unwrap().permissions();
    let hook_dir = session_dir.clone();
    let mut server = ScriptedServer::serve_hooked(
        "/v1/responses",
        vec![(
            sse(&events),
            Some(Box::new(move || {
                std::fs::set_permissions(&hook_dir, std::fs::Permissions::from_mode(0o500))
                    .unwrap();
            }) as Box<dyn FnOnce() + Send>),
        )],
    );
    let mut model = build(&fixture, server.endpoint());
    let mut progress: Vec<ModelProgress> = Vec::new();
    let prepared = model
        .prepare_response(
            &user("hi"),
            &[],
            &mut |_| {},
            &crate::stop_gate::StopGate::new(),
            crate::context::Origin::UserInput,
        )
        .unwrap();

    let result = model
        .dispatch(
            prepared,
            &mut |event| progress.push(event),
            &crate::stop_gate::StopGate::new(),
        )
        .await;
    std::fs::set_permissions(&session_dir, writable).unwrap();
    server.join();

    let error = result
        .err()
        .unwrap_or_else(|| panic!("the commit must fail"));
    assert!(
        error.to_string().contains("could not be committed"),
        "the failure must be the output commit, not an earlier write: {error}"
    );
    assert!(
        progress_blocks(&progress).is_empty(),
        "a response whose output never committed emitted a record: {progress:?}"
    );
}

/// T2.4 retry generations: when the HTTP layer retries, each stream is
/// its own response scope. A first stream that dies mid-delta surfaces as
/// an error (never committed); the record of a RETRIED response — here a
/// second scripted connection after a retryable HTTP 503 — is the only
/// one, and its output index identity restarts from the new response.
#[tokio::test]
async fn retry_after_retryable_http_uses_the_second_response_only() {
    let fixture = test_host_fixture();
    let retry_error = "{\"error\":{\"message\":\"busy\"}}";
    let retry_body = format!(
        "HTTP/1.1 503 Service Unavailable\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{retry_error}",
        retry_error.len()
    );
    let events = vec![
        json!({"type":"response.created","response":{"id":"resp-t","status":"in_progress"}}),
        message_item(0, "final_answer"),
        text_delta(0, "done"),
        terminal(
            "completed",
            vec![output_message("final answer", "final_answer")],
        ),
    ];
    let mut server = ScriptedServer::serve("/v1/responses", vec![retry_body, sse(&events)]);
    let mut model = build(&fixture, server.endpoint());
    let mut progress: Vec<ModelProgress> = Vec::new();
    let prepared = model
        .prepare_response(
            &user("hi"),
            &[],
            &mut |_| {},
            &crate::stop_gate::StopGate::new(),
            crate::context::Origin::UserInput,
        )
        .unwrap();
    let output = model
        .dispatch(
            prepared,
            &mut |event| progress.push(event),
            &crate::stop_gate::StopGate::new(),
        )
        .await
        .unwrap();
    server.join();
    assert!(
        matches!(
            output.response,
            crate::context::exchange::ModelResponse::FinalAnswer(_)
        ),
        "retry must surface the second response"
    );
    let started: Vec<&str> = progress
        .iter()
        .filter_map(|event| match event {
            ModelProgress::Started { response_id } => Some(response_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(started, vec!["resp-t"], "exactly one response identity");
    let records = progress_blocks(&progress);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].0.len(), 1);
    assert_eq!(records[0].0[0].2, "final answer");
}

/// The Responses persistence grouping itself: consecutive assistant-turn
/// output items (messages, reasoning, function calls) persist as exactly
/// ONE record — the premise the source high-water mapping stands on.
#[test]
fn responses_output_items_group_into_one_persisted_record() {
    let items = vec![
        json!({"type":"message","role":"assistant","status":"completed","phase":"commentary",
            "content":[{"type":"output_text","text":"先"}]}),
        json!({"type":"reasoning","status":"completed","summary":[]}),
        json!({"type":"message","role":"assistant","status":"completed","phase":"final_answer",
            "content":[{"type":"output_text","text":"后"}]}),
        json!({"type":"function_call","status":"completed","call_id":"c","name":"file_read","arguments":"{}"}),
    ];
    let records = crate::model::wire::responses::context_messages_from_responses_items(0, &items)
        .expect("grouping must succeed");
    assert_eq!(
        records.len(),
        1,
        "assistant-turn items must group: {records:?}"
    );
    assert_eq!(records[0].role, crate::context::ContextRole::Assistant);
}

/// Anthropic `model_response` symmetry: one MessagesResponse persists as
/// exactly one record carrying every text/thinking/tool block — the same
/// premise for the other provider.
#[test]
fn anthropic_response_persists_as_one_record() {
    let response = crate::model::wire::anthropic::MessagesResponse {
        id: "msg-test".into(),
        role: "assistant".into(),
        content: vec![
            crate::model::wire::anthropic::ContentBlock::Thinking {
                thinking: "想一下".into(),
                signature: Some("sig".into()),
            },
            crate::model::wire::anthropic::ContentBlock::Text {
                text: "回答".into(),
            },
            crate::model::wire::anthropic::ContentBlock::ToolUse {
                id: "call-1".into(),
                name: "file_read".into(),
                input: json!({}),
            },
        ],
        stop_reason: Some("tool_use".into()),
        usage: None,
        extra: Default::default(),
    };
    let (_, records) = response.model_response().expect("valid response");
    assert_eq!(
        records.len(),
        1,
        "one anthropic response must persist as one record"
    );
    let kinds = records[0]
        .blocks
        .iter()
        .map(|block| match block {
            crate::context::CanonicalBlock::Text { .. } => "text",
            crate::context::CanonicalBlock::Opaque { .. } => "opaque",
            crate::context::CanonicalBlock::ToolUse { .. } => "tool",
            _ => "other",
        })
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        vec!["opaque", "text", "tool"],
        "blocks must all land in the SAME record"
    );
}

/// Reads `view.usage_records` from the session's persisted context.json —
/// the same bytes the production save wrote.
fn persisted_usage_records(fixture: &crate::host::TestFixture) -> Vec<Value> {
    let session_dir = fixture
        .paths
        .session_dir(fixture.host.project(), fixture.host.session_id());
    let raw = crate::context::ContextState::load(&session_dir.join("context.json"))
        .unwrap()
        .persisted_projection_text()
        .unwrap();
    let parsed: Value = serde_json::from_str(&raw).unwrap();
    parsed["usage_records"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// T1–T11: bounded automatic retry of transient failures (plan
// model-retry-1128 §8). Real dispatch / real agent loop against scripted
// loopback servers; retry schedules compressed through the cfg(test) setter;
// server behavior is pre-programmed — tests never mutually wait.

fn retry_schedules(events: &[ModelProgress]) -> Vec<(u32, u32, u64)> {
    events
        .iter()
        .filter_map(|event| match event {
            ModelProgress::RetryScheduled {
                attempt,
                max_attempts,
                delay_ms,
                ..
            } => Some((*attempt, *max_attempts, *delay_ms)),
            _ => None,
        })
        .collect()
}

fn failed_terminal(code: Option<&str>, usage: bool) -> Vec<Value> {
    let mut response = json!({"id":"resp-t","status":"failed","output":[]});
    if let Some(code) = code {
        response["error"] = json!({"code":code,"message":"boom"});
    }
    if usage {
        response["usage"] = json!({"input_tokens":17,"output_tokens":3,"total_tokens":20});
    }
    vec![
        json!({"type":"response.created","response":{"id":"resp-t","status":"in_progress"}}),
        json!({"type":"response.failed","response":response}),
    ]
}

pub(super) fn completed_answer(text: &str) -> Vec<Value> {
    vec![
        json!({"type":"response.created","response":{"id":"resp-t","status":"in_progress"}}),
        message_item(0, "final_answer"),
        text_delta(0, text),
        terminal("completed", vec![output_message(text, "final_answer")]),
    ]
}

fn http_error(status_line: &str, body: &str, retry_after: Option<&str>) -> String {
    let retry = retry_after
        .map(|value| format!("retry-after: {value}\r\n"))
        .unwrap_or_default();
    format!(
        "HTTP/1.1 {status_line}\r\ncontent-type: application/json\r\n{retry}content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

async fn dispatch_with(
    model: &mut ResponsesModel,
    text: &str,
) -> (
    Result<crate::model::ModelOutput, crate::model::ModelError>,
    Vec<ModelProgress>,
) {
    let mut progress: Vec<ModelProgress> = Vec::new();
    let prepared = model
        .prepare_response(
            &user(text),
            &[],
            &mut |_| {},
            &crate::stop_gate::StopGate::new(),
            crate::context::Origin::UserInput,
        )
        .unwrap();
    let result = model
        .dispatch(
            prepared,
            &mut |event| progress.push(event),
            &crate::stop_gate::StopGate::new(),
        )
        .await;
    (result, progress)
}

pub(super) fn compress(model: &mut ResponsesModel, delays: &[u64], window_ms: u64) {
    model.set_retry_schedule_for_test(delays.to_vec(), window_ms);
}

/// T1: a stream that dies mid-delta is retried; the retried request body
/// is byte-identical and the second response is the only committed one.
#[tokio::test]
async fn t1_stream_eof_retries_with_identical_body() {
    let fixture = test_host_fixture();
    // Attempt 1: created + one delta, then the connection just ends.
    let truncated = sse(&[
        json!({"type":"response.created","response":{"id":"resp-t","status":"in_progress"}}),
        message_item(0, "final_answer"),
        text_delta(0, "half"),
    ]);
    let mut server = ScriptedServer::serve(
        "/v1/responses",
        vec![truncated, sse(&completed_answer("done"))],
    );
    let mut model = build(&fixture, server.endpoint());
    compress(&mut model, &[5], 10_000);
    let (result, progress) = dispatch_with(&mut model, "hi").await;
    server.join();
    assert!(
        matches!(result.unwrap().response, crate::context::exchange::ModelResponse::FinalAnswer(text) if text == "done"),
        "the retried response is the answer"
    );
    assert!(matches!(retry_schedules(&progress).as_slice(), [(2, 8, _)]));
    assert!(
        !progress
            .iter()
            .any(|event| matches!(event, ModelProgress::ResponseFailed { .. })),
        "mid-retry never reports ResponseFailed"
    );
    let bodies = server.captured();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0], bodies[1], "the resent request is byte-identical");
    // Exactly one assistant record committed — the retried one.
    let state = fixture.host.context().lock().unwrap().snapshot_state();
    let assistants = state
        .messages()
        .iter()
        .filter(|message| message.role == crate::context::ContextRole::Assistant)
        .count();
    assert_eq!(assistants, 1);
}

/// T2: response.failed(server_error) retries; unknown/missing codes and
/// response.incomplete never do.
#[tokio::test]
async fn t2_failed_server_error_retries_but_unknown_codes_do_not() {
    // server_error → retried, second attempt completes.
    let fixture = test_host_fixture();
    let mut server = ScriptedServer::serve(
        "/v1/responses",
        vec![
            sse(&failed_terminal(Some("server_error"), true)),
            sse(&completed_answer("recovered")),
        ],
    );
    let mut model = build(&fixture, server.endpoint());
    compress(&mut model, &[5], 10_000);
    let (result, progress) = dispatch_with(&mut model, "hi").await;
    server.join();
    assert!(result.is_ok());
    assert!(matches!(retry_schedules(&progress).as_slice(), [(2, 8, _)]));
    assert_eq!(server.captured().len(), 2);

    // No code at all → terminal after the first attempt.
    for (label, events) in [
        ("no code", failed_terminal(None, false)),
        ("unknown code", failed_terminal(Some("mystery_code"), false)),
    ] {
        let fixture = test_host_fixture();
        let mut server = ScriptedServer::serve("/v1/responses", vec![sse(&events)]);
        let mut model = build(&fixture, server.endpoint());
        compress(&mut model, &[5], 10_000);
        let (result, progress) = dispatch_with(&mut model, "hi").await;
        server.join();
        assert!(result.is_err(), "{label} must fail");
        assert!(
            retry_schedules(&progress).is_empty(),
            "{label} must not retry"
        );
        assert_eq!(
            server.captured().len(),
            1,
            "{label}: exactly one connection"
        );
    }

    // response.incomplete → terminal.
    let fixture = test_host_fixture();
    let mut server = ScriptedServer::serve(
        "/v1/responses",
        vec![sse(&[
            json!({"type":"response.created","response":{"id":"resp-t","status":"in_progress"}}),
            json!({"type":"response.incomplete","response":{"id":"resp-t","status":"incomplete","output":[],"incomplete_details":{"reason":"max_output_tokens"}}}),
        ])],
    );
    let mut model = build(&fixture, server.endpoint());
    compress(&mut model, &[5], 10_000);
    let (result, progress) = dispatch_with(&mut model, "hi").await;
    server.join();
    assert!(result.is_err());
    assert!(retry_schedules(&progress).is_empty());
    assert_eq!(server.captured().len(), 1);
}

/// `response.failed` with `error.code == "upstream_error"` — the production
/// incident of 2026-12-01 ("The service is temporarily unavailable. Please
/// retry later.") — is transient: one retry, byte-identical second request.
#[tokio::test]
async fn failed_upstream_error_retries_with_identical_body() {
    let fixture = test_host_fixture();
    let mut server = ScriptedServer::serve(
        "/v1/responses",
        vec![
            sse(&failed_terminal(Some("upstream_error"), true)),
            sse(&completed_answer("recovered")),
        ],
    );
    let mut model = build(&fixture, server.endpoint());
    compress(&mut model, &[5], 10_000);
    let (result, progress) = dispatch_with(&mut model, "hi").await;
    server.join();
    assert!(result.is_ok(), "upstream_error retries: {:?}", result.err());
    assert!(matches!(retry_schedules(&progress).as_slice(), [(2, 8, _)]));
    let bodies = server.captured();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0], bodies[1], "the resent request is byte-identical");
}

/// An `error` SSE envelope whose root `code` is `upstream_error` retries —
/// the other position the transient whitelist covers.
#[tokio::test]
async fn stream_error_envelope_upstream_error_retries() {
    let fixture = test_host_fixture();
    let envelope = sse(&[
        json!({"type":"error","code":"upstream_error","message":"The service is temporarily unavailable. Please retry later."}),
    ]);
    let mut server = ScriptedServer::serve(
        "/v1/responses",
        vec![envelope, sse(&completed_answer("recovered"))],
    );
    let mut model = build(&fixture, server.endpoint());
    compress(&mut model, &[5], 10_000);
    let (result, progress) = dispatch_with(&mut model, "hi").await;
    server.join();
    assert!(
        result.is_ok(),
        "upstream_error envelope retries: {:?}",
        result.err()
    );
    assert!(matches!(retry_schedules(&progress).as_slice(), [(2, 8, _)]));
    assert_eq!(server.captured().len(), 2);
}

/// Negative control: `upstream_timeout` only LOOKS like `upstream_error` —
/// it is not whitelisted and must stay terminal with one connection.
#[tokio::test]
async fn failed_upstream_timeout_does_not_retry() {
    let fixture = test_host_fixture();
    let mut server = ScriptedServer::serve(
        "/v1/responses",
        vec![sse(&failed_terminal(Some("upstream_timeout"), true))],
    );
    let mut model = build(&fixture, server.endpoint());
    compress(&mut model, &[5], 10_000);
    let (result, progress) = dispatch_with(&mut model, "hi").await;
    server.join();
    assert!(result.is_err(), "upstream_timeout stays terminal");
    assert!(
        retry_schedules(&progress).is_empty(),
        "upstream_timeout must not retry"
    );
    assert_eq!(server.captured().len(), 1);
    assert_eq!(
        server.extra_connections(),
        0,
        "no retry connection beyond the scripted one"
    );
}

/// T3: every attempt failing with a retryable server_error exhausts the
/// budget — 8 attempts, 7 retry announcements, terminal error with the
/// diagnostic intact. Usage persistence follows the overwrite snapshot
/// semantics: the LAST usage record carries the last failure's report.
#[tokio::test]
async fn t3_exhaustion_after_eight_attempts() {
    let fixture = test_host_fixture();
    let bodies: Vec<String> = (0..8)
        .map(|_| sse(&failed_terminal(Some("server_error"), true)))
        .collect();
    let mut server = ScriptedServer::serve("/v1/responses", bodies);
    let mut model = build(&fixture, server.endpoint());
    compress(&mut model, &[1, 1, 1, 1, 1, 1, 1], 10_000);
    let started = std::time::Instant::now();
    let (result, progress) = dispatch_with(&mut model, "hi").await;
    server.join();
    let error = result.err().expect("exhaustion must fail");
    assert!(error.to_string().contains("server_error"), "{error}");
    assert!(
        error.diagnostic().is_some(),
        "the terminal diagnostic survives"
    );
    assert_eq!(retry_schedules(&progress).len(), 7);
    assert_eq!(server.captured().len(), 8);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "compressed schedule: {:?}",
        started.elapsed()
    );
    // Overwrite semantics, read from the PERSISTED context.json: the
    // last usage record carries the reported input of the final failed
    // attempt (17) — never a sum, never eight distinguishable records.
    let last_usage = persisted_usage_records(&fixture)
        .last()
        .cloned()
        .expect("usage observations persist");
    assert_eq!(
        last_usage["normalized_input"].as_u64(),
        Some(17),
        "overwrite snapshot of the last report: {last_usage}"
    );
}

/// T4: permanent errors never retry — quota inside a 429, auth, and
/// content-policy terminal codes.
#[tokio::test]
async fn t4_permanent_errors_never_retry() {
    for (label, body) in [
        (
            "429 insufficient_quota",
            http_error(
                "429 Too Many Requests",
                "{\"error\":{\"code\":\"insufficient_quota\",\"message\":\"quota\"}}",
                None,
            ),
        ),
        (
            "401 auth",
            http_error(
                "401 Unauthorized",
                "{\"error\":{\"code\":\"invalid_api_key\",\"message\":\"no\"}}",
                None,
            ),
        ),
    ] {
        let fixture = test_host_fixture();
        let mut server = ScriptedServer::serve("/v1/responses", vec![body]);
        let mut model = build(&fixture, server.endpoint());
        compress(&mut model, &[5], 10_000);
        let (result, progress) = dispatch_with(&mut model, "hi").await;
        server.join();
        assert!(result.is_err(), "{label}");
        assert!(
            retry_schedules(&progress).is_empty(),
            "{label} must not retry"
        );
        assert_eq!(server.captured().len(), 1, "{label}");
    }
    // Content policy inside response.failed: terminal.
    let fixture = test_host_fixture();
    let mut server = ScriptedServer::serve(
        "/v1/responses",
        vec![sse(&failed_terminal(
            Some("content_policy_violation"),
            false,
        ))],
    );
    let mut model = build(&fixture, server.endpoint());
    compress(&mut model, &[5], 10_000);
    let (result, progress) = dispatch_with(&mut model, "hi").await;
    server.join();
    assert!(result.is_err());
    assert!(retry_schedules(&progress).is_empty());
    assert_eq!(server.captured().len(), 1);
}

/// T8: Retry-After wiring end to end — a seconds header shifts the wait,
/// an HTTP-date parses with second precision, and a hint beyond the
/// remaining window terminates without any early dispatch.
#[tokio::test]
async fn t8_retry_after_seconds_http_date_and_window() {
    // Seconds: Retry-After 1 dominates the compressed ladder; the retry
    // still happens (real ~1s sleep, bounded).
    let fixture = test_host_fixture();
    let mut server = ScriptedServer::serve(
        "/v1/responses",
        vec![
            http_error(
                "503 Service Unavailable",
                "{\"error\":{\"message\":\"busy\"}}",
                Some("1"),
            ),
            sse(&completed_answer("after")),
        ],
    );
    let mut model = build(&fixture, server.endpoint());
    compress(&mut model, &[1], 10_000);
    let started = std::time::Instant::now();
    let (result, progress) = dispatch_with(&mut model, "hi").await;
    server.join();
    assert!(result.is_ok());
    assert_eq!(server.captured().len(), 2);
    let scheduled: Vec<u64> = progress
        .iter()
        .filter_map(|event| match event {
            ModelProgress::RetryScheduled { delay_ms, .. } => Some(*delay_ms),
            _ => None,
        })
        .collect();
    assert_eq!(scheduled.len(), 1);
    assert!(
        scheduled[0] >= 1000,
        "the hint joins max unscaled: {}",
        scheduled[0]
    );
    assert!(started.elapsed() >= Duration::from_millis(900));

    // HTTP-date ~1s in the future: parses with second precision — not a
    // day-scale misparse.
    let fixture = test_host_fixture();
    // Two seconds ahead, not one: HTTP-dates carry whole seconds only,
    // so `now + 1s` can round DOWN to the current second and parse as a
    // zero hint — a date +2s is immune to that boundary either way.
    let date = httpdate::fmt_http_date(std::time::SystemTime::now() + Duration::from_secs(2));
    let mut server = ScriptedServer::serve(
        "/v1/responses",
        vec![
            http_error(
                "503 Service Unavailable",
                "{\"error\":{\"message\":\"busy\"}}",
                Some(&date),
            ),
            sse(&completed_answer("after")),
        ],
    );
    let mut model = build(&fixture, server.endpoint());
    compress(&mut model, &[1], 10_000);
    let (result, progress) = dispatch_with(&mut model, "hi").await;
    server.join();
    assert!(result.is_ok());
    let scheduled: Vec<u64> = progress
        .iter()
        .filter_map(|event| match event {
            ModelProgress::RetryScheduled { delay_ms, .. } => Some(*delay_ms),
            _ => None,
        })
        .collect();
    assert_eq!(scheduled.len(), 1);
    assert!(
        scheduled[0] <= 2100 && scheduled[0] >= 900,
        "http date second precision (~2s with whole-second rounding): {}",
        scheduled[0]
    );

    // Hint beyond the remaining window: terminal, no second connection,
    // no early dispatch.
    let fixture = test_host_fixture();
    let mut server = ScriptedServer::serve(
        "/v1/responses",
        vec![http_error(
            "503 Service Unavailable",
            "{\"error\":{\"message\":\"busy\"}}",
            Some("2"),
        )],
    );
    let mut model = build(&fixture, server.endpoint());
    compress(&mut model, &[1], 1_500);
    let (result, _) = dispatch_with(&mut model, "hi").await;
    server.join();
    assert!(result.is_err(), "over-window hint terminates");
    assert_eq!(server.captured().len(), 1);
}

/// T11: the window gates NEW dispatches only — an attempt accepted before
/// the deadline completes normally even when its stream finishes after
/// the window closed.
#[tokio::test]
async fn t11_inflight_attempt_is_not_cut_by_the_window() {
    let fixture = test_host_fixture();
    // Attempt 1 fails immediately; the compressed ladder redispatches in
    // ~30ms, inside the 200ms window. Attempt 2's server thread then
    // delays 300ms — past the deadline — before streaming the completion.
    let mut server = ScriptedServer::serve_hooked(
        "/v1/responses",
        vec![
            (sse(&failed_terminal(Some("server_error"), false)), None),
            (
                sse(&completed_answer("late")),
                Some(Box::new(move || {
                    std::thread::sleep(Duration::from_millis(300));
                }) as Box<dyn FnOnce() + Send>),
            ),
        ],
    );
    let mut model = build(&fixture, server.endpoint());
    compress(&mut model, &[30], 200);
    let (result, _) = dispatch_with(&mut model, "hi").await;
    server.join();
    assert!(
        result.is_ok(),
        "the in-flight attempt completes past the window: {:?}",
        result.err()
    );
    assert_eq!(server.captured().len(), 2);
}

// --- T6/T7: the real agent loop -------------------------------------------

use crate::agent::{TurnControl, run_agent};
use crate::event::{AgentEvent, AgentEventKind, EventSink};

struct RecordingSink {
    events: Vec<AgentEventKind>,
    progress: Vec<ModelProgress>,
    stop: Option<crate::stop_gate::StopGate>,
}

impl RecordingSink {
    fn new() -> Self {
        Self {
            events: Vec::new(),
            progress: Vec::new(),
            stop: None,
        }
    }
}

impl EventSink for RecordingSink {
    fn emit(&mut self, event: AgentEvent) {
        self.events.push(event.kind);
    }
    fn progress(&mut self, progress: ModelProgress) {
        // T7: the stop is requested synchronously INSIDE the progress
        // callback that reports the retry — no polling, no sleeps, no
        // signals between threads.
        if matches!(progress, ModelProgress::RetryScheduled { .. })
            && let Some(stop) = &self.stop
        {
            stop.request_stop(crate::stop_gate::StopCause::ManualStop);
        }
        self.progress.push(progress);
    }
    fn is_ui(&self) -> bool {
        false
    }
}

fn tool_call_step() -> Vec<Value> {
    vec![
        json!({"type":"response.created","response":{"id":"resp-t","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"function_call","id":"fc-1","call_id":"call-1","name":"file_read","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc-1","delta":"{\"path\":\"probe.txt\"}"}),
        terminal(
            "completed",
            vec![
                json!({"type":"function_call","status":"completed","call_id":"call-1","name":"file_read","arguments":"{\"path\":\"probe.txt\"}"}),
            ],
        ),
    ]
}

/// T6: a REAL `run_agent` turn with a REAL registered `file_read` tool.
/// Step 1's function call executes exactly once; step 2's first attempt
/// dies mid-stream and its retry carries the SAME byte-identical request
/// (including step 1's persisted tool result). No tool is ever replayed.
#[tokio::test]
async fn t6_real_agent_loop_never_replays_tools() {
    let fixture = test_host_fixture();
    std::fs::write(
        fixture.host.project().root.join("probe.txt"),
        "probe-content",
    )
    .unwrap();
    let truncated_step2 = sse(&[
        json!({"type":"response.created","response":{"id":"resp-t","status":"in_progress"}}),
        message_item(0, "final_answer"),
        text_delta(0, "hal"),
    ]);
    let mut server = ScriptedServer::serve(
        "/v1/responses",
        vec![
            sse(&tool_call_step()),
            truncated_step2,
            sse(&completed_answer("read and summarized")),
        ],
    );
    let mut model = build(&fixture, server.endpoint());
    compress(&mut model, &[5], 10_000);
    let mut registry = crate::tool::ToolRegistry::new();
    registry.register(Box::new(crate::tool::read_file_for_test(
        fixture.host.project().root.clone(),
    )));
    let mut sink = RecordingSink::new();
    let mut history = Vec::new();
    let stop = crate::stop_gate::StopGate::new();
    let abandon = crate::stop_gate::AbandonRegistry::global()
        .slot(&fixture.host.project().key, fixture.host.session_id());
    let outcome = run_agent(
        &mut model,
        &registry,
        &mut sink,
        "run-t6",
        user("read probe.txt and summarize").pop().unwrap(),
        &mut history,
        TurnControl {
            turn_id: 1,
            max_steps: 8,
            stop: &stop,
            abandon: &abandon,
            input_origin: crate::context::Origin::UserInput,
        },
    )
    .await;
    server.join();
    assert!(outcome.is_ok(), "the turn completes: {outcome:?}");

    // The tool executed exactly once: one proposed/started/finished
    // triple, all for call-1.
    let starts = sink
        .events
        .iter()
        .filter(|event| matches!(event, AgentEventKind::ToolStarted { tool_name, .. } if tool_name == "file_read"))
        .count();
    let finishes = sink
        .events
        .iter()
        .filter(|event| matches!(event, AgentEventKind::ToolFinished { tool_name, outcome, .. } if tool_name == "file_read" && matches!(outcome, crate::event::ToolOutcome::Succeeded)))
        .count();
    assert_eq!(
        (starts, finishes),
        (1, 1),
        "no replay: exactly one execution"
    );
    // The finish event of the REAL file_read carries the output preview
    // (live-tool-result-1201): the read file's own content, in memory
    // only — present at the moment the call completed, long before the
    // turn's history could be read.
    let finish = sink
        .events
        .iter()
        .find(|event| matches!(event, AgentEventKind::ToolFinished { tool_name, .. } if tool_name == "file_read"))
        .expect("the file_read finish event");
    let AgentEventKind::ToolFinished { output_preview, .. } = finish else {
        panic!("not a finish event");
    };
    let preview = output_preview
        .as_ref()
        .expect("the real tool's finish carries its output preview");
    assert!(
        preview.text.contains("probe-content"),
        "the preview is the read output itself: {}",
        &preview.text[..preview.text.len().min(200)]
    );
    assert!(!preview.truncated);
    // The tool result is persisted in the real context.
    let state = fixture.host.context().lock().unwrap().snapshot_state();
    let persisted_result = state
        .messages()
        .iter()
        .flat_map(|message| message.blocks.iter())
        .any(|block| matches!(block, crate::context::CanonicalBlock::ToolResult { call_id, .. } if call_id == "call-1"));
    assert!(persisted_result, "the tool result is committed");
    // Step 2 was attempted twice with byte-identical requests — and both
    // carry step 1's tool result inside the SAME frozen body.
    let bodies = server.captured();
    assert_eq!(bodies.len(), 3);
    assert_eq!(bodies[1], bodies[2], "step 2 resent byte-identically");
    let step2 = String::from_utf8_lossy(&bodies[1]);
    assert!(
        step2.contains("probe-content"),
        "the resent request carries the tool result: {}",
        &step2[..step2.len().min(400)]
    );
    assert!(
        !step2.contains("probe.txt") || step2.contains("function_call_output"),
        "tool wiring present"
    );
    // Exactly one retry announcement across the turn; the retried answer
    // commits.
    assert_eq!(retry_schedules(&sink.progress).len(), 1);
    assert!(
        matches!(
            sink.events.iter().last(),
            Some(AgentEventKind::TurnFinished { outcome, .. }) if matches!(outcome, crate::event::TurnOutcome::Completed)
        ),
        "turn completed: {:?}",
        sink.events.last()
    );
}

/// T7: a retryable failure whose usage the server reported is persisted
/// BEFORE the backoff; the stop requested synchronously inside the
/// RetryScheduled callback ends the turn immediately — never after the
/// full wait — with zero further connections.
#[tokio::test]
async fn t7_stop_during_backoff_is_immediate_and_usage_is_kept() {
    // Final spec (model-retry-1128 §8-T7): a 503 whose Retry-After hint
    // fits inside the retry window, carrying the provider's REAL complete
    // usage in the error body — persisted before the backoff; the stop
    // lands inside the wait and cancels it immediately.
    let fixture = test_host_fixture();
    let error_body = serde_json::json!({
        "error": {"code": "server_error", "message": "upstream overloaded"},
        "usage": {"input_tokens": 11, "output_tokens": 5, "total_tokens": 16}
    });
    let raw = format!(
        "HTTP/1.1 503 Service Unavailable\r\ncontent-type: application/json\r\nretry-after: 4\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        error_body.to_string().len(),
        error_body
    );
    let mut server = ScriptedServer::serve("/v1/responses", vec![raw]);
    let mut model = build(&fixture, server.endpoint());
    // Ladder step ~4s (the hint), window 5s: the retry IS scheduled (the
    // hint fits the window) — the test never waits for it because the
    // stop lands first.
    compress(&mut model, &[4_000], 5_000);
    let registry = crate::tool::ToolRegistry::new();
    let mut sink = RecordingSink::new();
    let stop = crate::stop_gate::StopGate::new();
    sink.stop = Some(stop.clone());
    let abandon = crate::stop_gate::AbandonRegistry::global()
        .slot(&fixture.host.project().key, fixture.host.session_id());
    let mut history = Vec::new();
    let started = std::time::Instant::now();
    // Hard bound: a stop delayed until the ~4s backoff expired blows
    // through 2s and fails here — the 2s timeout IS the negative
    // assertion against a retry that ignores the stop.
    let outcome = tokio::time::timeout(
        Duration::from_secs(2),
        run_agent(
            &mut model,
            &registry,
            &mut sink,
            "run-t7",
            user("hi").pop().unwrap(),
            &mut history,
            TurnControl {
                turn_id: 1,
                max_steps: 8,
                stop: &stop,
                abandon: &abandon,
                input_origin: crate::context::Origin::UserInput,
            },
        ),
    )
    .await;
    let elapsed = started.elapsed();
    let outcome = outcome.expect("the turn must end within 2s — a stop delayed until the 4s backoff expired would time out here");
    assert!(
        matches!(outcome, Err(crate::agent::AgentError::StoppedByUser)),
        "the turn ends as stopped: {outcome:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "immediate cancellation, not after the backoff: {elapsed:?}"
    );
    // Negative assertions beyond the timeout: exactly one request was
    // ever dispatched, and no unscripted connection arrived at all —
    // an implementation that retries despite the stop would show up in
    // either count.
    let observed = server.join();
    assert_eq!(
        observed.captured.len(),
        1,
        "the retried connection is never dispatched"
    );
    assert_eq!(
        observed.extra_connections, 0,
        "no unscripted connection arrived after the stop"
    );
    assert!(
        matches!(
            sink.events.iter().last(),
            Some(AgentEventKind::TurnFinished { outcome, .. }) if matches!(outcome, crate::event::TurnOutcome::StoppedByUser)
        ),
        "stopped by user: {:?}",
        sink.events.last()
    );
    // The failure was retryable AND carried real usage: it persisted
    // before the backoff, so the stop did not lose it.
    let records = persisted_usage_records(&fixture);
    let last = records.last().expect("usage persisted before the stop");
    assert_eq!(
        last["normalized_input"].as_u64(),
        Some(11),
        "the failed attempt's reported usage survives the stop: {last}"
    );
}

/// The scripted first completion both calibration regression tests share.
fn sample_turn_script(input_tokens: u64) -> String {
    sse(&[
        json!({"type":"response.created","response":{"id":"resp-1","status":"in_progress"}}),
        message_item(0, "commentary"),
        text_delta(0, "收到"),
        terminal_usage_id(
            "completed",
            vec![output_message("收到。", "commentary")],
            input_tokens,
            "resp-1",
        ),
    ])
}

/// The frozen estimate/actual pair of the first send, read back from the
/// persisted context — never from memory or a hand-fed constant.
fn persisted_first_pair(context_json: &Value) -> (u64, u64) {
    let manifest = &context_json["last_sent_request_manifest"];
    (
        manifest["total_estimate"]
            .as_u64()
            .expect("frozen first local estimate"),
        manifest["actual_input"]
            .as_u64()
            .expect("reported first input"),
    )
}

fn tool_names(body: &[u8]) -> Vec<String> {
    let wire: Value = serde_json::from_slice(body).unwrap();
    wire["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .map(|tool| tool["name"].as_str().unwrap_or("").to_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// Budget-path behavior of the single-step compression design: the high
/// zone only reminds and reports — the ordinary request still goes out as
/// long as it fits; only a request that cannot fit is replaced by the
/// restricted compression-only one. Both paths are driven by the real
/// preparation chain against the scripted server; content dominates every
/// request, so the fixture sizes land inside the decision windows.
#[tokio::test]
async fn high_zone_fitting_request_goes_out_ordinarily_with_compression_required() {
    let fixture = test_host_fixture();
    let ok = sse(&[
        json!({"type":"response.created","response":{"id":"resp-h","status":"in_progress"}}),
        message_item(0, "commentary"),
        text_delta(0, "收到"),
        terminal_usage_id(
            "completed",
            vec![output_message("收到。", "commentary")],
            100,
            "resp-h",
        ),
    ]);
    let mut server = ScriptedServer::serve("/v1/responses", vec![ok]);
    let mut model = build(&fixture, server.endpoint());
    // Capacity 200000, calibration disabled: E = local bytes/3, margin
    // 20% of E. Content dominates, so the 900,000-byte input (~305K
    // tokens of a 400K capacity) lands in the high zone yet still fits.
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
    let stop = crate::stop_gate::StopGate::new();
    let mut events: Vec<ModelProgress> = Vec::new();
    let prepared = model
        .prepare_response(
            &user(&"x".repeat(900_000)),
            &[],
            &mut |event| events.push(event),
            &stop,
            crate::context::Origin::UserInput,
        )
        .expect("the high-but-fitting ordinary request is prepared");
    model
        .dispatch(prepared, &mut |_| {}, &stop)
        .await
        .expect("the ordinary request completes");
    let observed = server.join();
    assert_eq!(
        observed.captured.len(),
        1,
        "exactly the ordinary request goes out"
    );
    // The selection fired with a real occupancy above the 90% line…
    let occupancy = events
        .iter()
        .find_map(|event| match event {
            ModelProgress::CompressionRequired { occupancy } => Some(*occupancy),
            _ => None,
        })
        .expect("compression required is reported from the high zone");
    assert!(occupancy > 0.9, "the zone really is high: {occupancy}");
    // …and yet the ordinary request went out: no restricted replacement.
    let manifest = serde_json::from_str::<Value>(
        &crate::context::ContextState::load(
            &fixture
                .paths
                .session_dir(fixture.host.project(), fixture.host.session_id())
                .join("context.json"),
        )
        .unwrap()
        .persisted_projection_text()
        .unwrap(),
    )
    .unwrap();
    assert!(
        !manifest["last_sent_request_manifest"]["maintenance"]
            .as_bool()
            .unwrap(),
        "the sent request is the ordinary one"
    );
}

#[tokio::test]
async fn over_capacity_request_is_replaced_by_restricted_compression_request() {
    let fixture = test_host_fixture();
    let ok = sse(&[
        json!({"type":"response.created","response":{"id":"resp-r","status":"in_progress"}}),
        message_item(0, "commentary"),
        text_delta(0, "压缩完成"),
        terminal_usage_id(
            "completed",
            vec![output_message("压缩完成。", "commentary")],
            42,
            "resp-r",
        ),
    ]);
    let mut server = ScriptedServer::serve("/v1/responses", vec![ok]);
    let mut model = build(&fixture, server.endpoint());
    model.context().lock().unwrap().configure_model(
        "fixture".into(),
        crate::context::request_budget::BudgetConfig {
            context_window: 430000,
            max_input_tokens: 420000,
            max_output_tokens: 10000,
        },
        false,
        None,
    );
    // A huge non-maintenance tool makes the difference between the two
    // assemblies: the ordinary request cannot fit, the restricted one
    // (compress_context + context_outline only) fits again. Content plus
    // the filler dominate every other request part, so the window these
    // sizes must hit is thousands of tokens wide.
    let filler = "y".repeat(60_000);
    let definitions = vec![
        crate::model::wire::tools::ToolDefinition {
            name: "compress_context".into(),
            description: "d".into(),
            parameters: json!({"type":"object","properties":{}}),
        },
        crate::model::wire::tools::ToolDefinition {
            name: "context_outline".into(),
            description: "d".into(),
            parameters: json!({"type":"object","properties":{}}),
        },
        crate::model::wire::tools::ToolDefinition {
            name: "file_read".into(),
            description: filler.clone(),
            parameters: json!({"type":"object","properties":{}}),
        },
    ];
    let stop = crate::stop_gate::StopGate::new();
    let mut events: Vec<ModelProgress> = Vec::new();
    let prepared = model
        .prepare_response(
            &user(&"x".repeat(1_000_000)),
            &definitions,
            &mut |event| events.push(event),
            &stop,
            crate::context::Origin::UserInput,
        )
        .expect("the restricted request is prepared in place of the over-capacity ordinary one");
    model
        .dispatch(prepared, &mut |_| {}, &stop)
        .await
        .expect("the restricted request completes");
    let observed = server.join();
    assert_eq!(
        observed.captured.len(),
        1,
        "exactly the restricted request goes out"
    );
    let manifest = serde_json::from_str::<Value>(
        &crate::context::ContextState::load(
            &fixture
                .paths
                .session_dir(fixture.host.project(), fixture.host.session_id())
                .join("context.json"),
        )
        .unwrap()
        .persisted_projection_text()
        .unwrap(),
    )
    .unwrap();
    let tools = tool_names(&observed.captured[0]);
    assert_eq!(
        tools,
        vec!["compress_context".to_owned(), "context_outline".to_owned()],
        "only the maintenance tools survive: {tools:?}"
    );
    assert!(
        manifest["last_sent_request_manifest"]["maintenance"]
            .as_bool()
            .unwrap(),
        "the sent manifest is the restricted one"
    );
    assert_eq!(
        manifest["last_sent_request_manifest"]["actual_input"].as_u64(),
        Some(42)
    );
    // CompressionRequired was reported as the high zone fired before the
    // replacement decision.
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ModelProgress::CompressionRequired { .. })),
        "the high-zone report fired"
    );
}

/// The calibrated ratio survives a real session reopen. Both the sending
/// and the reopening model are built through the REAL `build_model` with
/// the same configuration — resolved by the production TOML/registry path
/// from a test-owned file whose baseUrl IS the scripted server — so the
/// persisted sample and the reopen share one true configuration identity.
/// Nothing is fed by hand: the ratio comes back from the context file.
#[tokio::test]
async fn calibrated_ratio_survives_real_reopen() {
    let fixture = test_host_fixture();
    let mut server = ScriptedServer::serve("/v1/responses", vec![sample_turn_script(17_000)]);
    // A real configuration whose endpoint matches the server, resolved the
    // production way: TOML file -> ModelRegistry -> ModelConfig. The file
    // lives in the test's own directory, never touching a user config.
    let config_dir =
        std::env::temp_dir().join(format!("ruagent-calib-cfg-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&config_dir).unwrap();
    let base_url = server.endpoint().trim_end_matches("/responses").to_owned();
    std::fs::write(
        config_dir.join("config.toml"),
        format!(
            "defaultProvider = \"local\"\ndefaultModel = \"first\"\n\
             [providers.local]\nbaseUrl = \"{base_url}\"\n\
             api = \"responses\"\napiKey = \"ut-no-network\"\n\
             [[providers.local.models]]\nid = \"first\"\nname = \"First\"\n\
             contextWindow = 110000\nmaxInputTokens = 100000\nmaxOutputTokens = 10000\n"
        ),
    )
    .unwrap();
    let app_config = crate::config::AppConfig::load(
        &config_dir.join("config.toml"),
        &config_dir.join("missing-project-config.toml"),
        &[],
    )
    .unwrap();
    let (model_config, _identity) = app_config.registry.resolve_model("local", "first").unwrap();
    assert_eq!(
        model_config.endpoint,
        server.endpoint(),
        "the config really matches the server"
    );
    let context = fixture.host.context().clone();
    let mut backend = crate::model::build_model(
        model_config.clone(),
        context.clone(),
        std::time::Duration::from_secs(30),
    )
    .unwrap();
    let stop = crate::stop_gate::StopGate::new();
    let prepared = backend
        .prepare_response(
            &user("hi"),
            &[],
            &mut |_| {},
            &stop,
            crate::context::Origin::UserInput,
        )
        .unwrap();
    backend
        .dispatch(prepared, &mut |_| {}, &stop)
        .await
        .expect("the first request completes");
    let observed = server.join();
    assert_eq!(observed.captured.len(), 1);
    // The recorded pair, read back from disk rather than memory.
    let session_dir = fixture
        .paths
        .session_dir(fixture.host.project(), fixture.host.session_id());
    let context_json: Value = serde_json::from_str(
        &crate::context::ContextState::load(&session_dir.join("context.json"))
            .unwrap()
            .persisted_projection_text()
            .unwrap(),
    )
    .unwrap();
    let (first_estimate, first_actual) = persisted_first_pair(&context_json);
    assert_eq!(first_actual, 17_000, "the scripted usage persisted");
    let samples = context_json["budget_state"]["samples"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        samples.len(),
        1,
        "exactly one paired sample persisted: {context_json}"
    );
    assert_eq!(samples[0]["actual"].as_u64(), Some(17_000));
    assert_eq!(samples[0]["local"].as_u64(), Some(first_estimate));
    // The production reopen path: the context file is loaded fresh and the
    // SAME configuration is built through the real build_model again.
    drop(backend);
    let reopened = crate::context::ContextRuntime::open(&session_dir.join("context.json")).unwrap();
    let shared = crate::context::shared_context(reopened);
    let _backend = crate::model::build_model(
        model_config,
        shared.clone(),
        std::time::Duration::from_secs(30),
    )
    .unwrap();
    let runtime = shared.lock().unwrap();
    let status = runtime.context_status();
    assert_eq!(
        status.calibration_status.as_deref(),
        Some("calibrated"),
        "the reopened session is calibrated before any new request"
    );
    let probe = runtime.evaluate_budget(10_000, false).unwrap();
    let expected = (10_000u128 * 17_000u128).div_ceil(u128::from(first_estimate)) as u64;
    assert_eq!(probe.estimate, expected, "the ratio survived the reopen");
    assert_ne!(probe.estimate, 3_500, "and it is not the protocol default");
    drop(runtime);
    drop(_backend);
    let _ = std::fs::remove_dir_all(&config_dir);
}

/// `[DONE]` before any protocol terminal is a truncation like EOF:
/// retryable, and byte-identical on resend.
#[tokio::test]
async fn early_done_marker_retries_as_truncation() {
    let fixture = test_host_fixture();
    let partial =
        sse(&[message_item(0, "final_answer"), text_delta(0, "hel")]) + "data: [DONE]\r\n\r\n";
    let mut server = ScriptedServer::serve(
        "/v1/responses",
        vec![partial, sse(&completed_answer("recovered"))],
    );
    let mut model = build(&fixture, server.endpoint());
    compress(&mut model, &[5], 10_000);
    let (result, progress) = dispatch_with(&mut model, "hi").await;
    server.join();
    assert!(result.is_ok(), "early [DONE] retries: {:?}", result.err());
    assert_eq!(retry_schedules(&progress).len(), 1);
    let bodies = server.captured();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0], bodies[1], "byte-identical resend");
}

/// Invalid SSE JSON is a protocol violation — never retried even though
/// the stream merely stopped making sense.
#[tokio::test]
async fn invalid_sse_json_is_a_terminal_protocol_violation() {
    let fixture = test_host_fixture();
    let garbage = sse(&[message_item(0, "final_answer")]) + "data: {not json\r\n\r\n";
    let mut server = ScriptedServer::serve("/v1/responses", vec![garbage]);
    let mut model = build(&fixture, server.endpoint());
    compress(&mut model, &[5], 10_000);
    let (result, progress) = dispatch_with(&mut model, "hi").await;
    server.join();
    assert!(result.is_err(), "invalid SSE JSON must fail");
    assert!(
        retry_schedules(&progress).is_empty(),
        "protocol violations never retry"
    );
    assert_eq!(server.captured().len(), 1);
    assert_eq!(server.extra_connections(), 0);
}

/// A retry-after hint embedded in the terminal event's headers — nested
/// `error.headers` (lowercase), nested uppercase, and the event ROOT
/// `headers` — drives the backoff either way. The comparison ignores
/// case.
#[tokio::test]
async fn terminal_event_header_hints_drive_the_backoff() {
    for (label, failed) in [
        (
            "nested error.headers lowercase",
            json!({"type":"response.failed","response":{
                "id":"resp-t","status":"failed","output":[],
                "error":{"code":"server_error","message":"x","headers":{"retry-after":"1"}},
                "usage":{"input_tokens":11,"output_tokens":5,"total_tokens":16}}}),
        ),
        (
            "nested error.headers uppercase",
            json!({"type":"response.failed","response":{
                "id":"resp-t","status":"failed","output":[],
                "error":{"code":"server_error","message":"x","headers":{"Retry-After":"1"}},
                "usage":{"input_tokens":11,"output_tokens":5,"total_tokens":16}}}),
        ),
        (
            "event root headers",
            json!({"type":"response.failed","headers":{"retry-after":"1"},"response":{
                "id":"resp-t","status":"failed","output":[],
                "error":{"code":"server_error","message":"x"},
                "usage":{"input_tokens":11,"output_tokens":5,"total_tokens":16}}}),
        ),
    ] {
        let fixture = test_host_fixture();
        // Ladder step 1ms but hint 1000ms: if the hint is honored, the
        // announced delay is at least the hint. The retry itself must
        // still succeed — the second scripted response completes.
        let mut server = ScriptedServer::serve(
            "/v1/responses",
            vec![sse(&[failed]), sse(&completed_answer("recovered"))],
        );
        let mut model = build(&fixture, server.endpoint());
        compress(&mut model, &[1], 10_000);
        let (result, progress) = dispatch_with(&mut model, "hi").await;
        server.join();
        assert!(result.is_ok(), "{label}: {:?}", result.err());
        let announced = retry_schedules(&progress);
        assert_eq!(announced.len(), 1, "{label}");
        assert!(
            announced[0].2 >= 1000,
            "{label}: the hint dominates the 1ms ladder step: {:?}",
            announced[0]
        );
    }
}

/// `response.failed` carrying a permanent quota code in the SSE stream:
/// refused before the retryable server_error family ever applies — no
/// retry at all.
#[tokio::test]
async fn stream_terminal_quota_codes_never_retry() {
    let fixture = test_host_fixture();
    let failed = json!({"type":"response.failed","response":{
        "id":"resp-t","status":"failed","output":[],
        "error":{"code":"insufficient_quota","message":"billing"},
        "usage":{"input_tokens":11,"output_tokens":5,"total_tokens":16}}});
    let mut server = ScriptedServer::serve("/v1/responses", vec![sse(&[failed])]);
    let mut model = build(&fixture, server.endpoint());
    compress(&mut model, &[5], 10_000);
    let (result, progress) = dispatch_with(&mut model, "hi").await;
    server.join();
    assert!(result.is_err());
    assert!(
        retry_schedules(&progress).is_empty(),
        "quota codes never retry"
    );
    assert_eq!(server.captured().len(), 1);
}

/// A retry-after hint LARGER than the remaining window terminates at the
/// decision — no early dispatch, no retry.
#[tokio::test]
async fn hint_beyond_window_never_dispatches_early() {
    let fixture = test_host_fixture();
    let mut server = ScriptedServer::serve(
        "/v1/responses",
        vec![http_error(
            "503 Service Unavailable",
            "{\"error\":{\"code\":\"server_error\",\"message\":\"x\"}}",
            Some("60"),
        )],
    );
    let mut model = build(&fixture, server.endpoint());
    compress(&mut model, &[5], 1_000);
    let (result, progress) = dispatch_with(&mut model, "hi").await;
    server.join();
    assert!(result.is_err());
    assert!(retry_schedules(&progress).is_empty());
    assert_eq!(server.captured().len(), 1);
    assert_eq!(server.extra_connections(), 0);
}

/// Explicitly permanent codes inside an otherwise-retryable status: a
/// 503 whose body says invalid_request_error, invalid_api_key or
/// content_policy_violation is not a transient server error regardless
/// of the status family — never retried.
#[tokio::test]
async fn permanent_codes_inside_retryable_statuses_never_retry() {
    for (label, body) in [
        (
            "503 invalid_request_error",
            "{\"error\":{\"code\":\"invalid_request_error\",\"message\":\"bad param\"}}",
        ),
        (
            "503 invalid_api_key",
            "{\"error\":{\"code\":\"invalid_api_key\",\"message\":\"no key\"}}",
        ),
        (
            "503 content_policy_violation",
            "{\"error\":{\"code\":\"content_policy_violation\",\"message\":\"refused\"}}",
        ),
        (
            "429 invalid_api_key",
            "{\"error\":{\"code\":\"invalid_api_key\",\"message\":\"no key\"}}",
        ),
    ] {
        let fixture = test_host_fixture();
        let mut server = ScriptedServer::serve(
            "/v1/responses",
            vec![http_error("503 Service Unavailable", body, None)],
        );
        let mut model = build(&fixture, server.endpoint());
        compress(&mut model, &[5], 10_000);
        let (result, progress) = dispatch_with(&mut model, "hi").await;
        server.join();
        assert!(result.is_err(), "{label}");
        assert!(
            retry_schedules(&progress).is_empty(),
            "{label} must not retry"
        );
        assert_eq!(server.captured().len(), 1, "{label}");
    }
}

/// An `error` SSE envelope whose nested `error.code` is permanent while
/// the envelope root looks retryable — and vice versa: EITHER position
/// being explicitly permanent refuses. Permanence never loses to a
/// conflicting retryable sibling field.
#[tokio::test]
async fn stream_error_envelope_permanence_in_either_position_never_retries() {
    for (label, envelope) in [
        (
            "permanent nested, retryable root",
            json!({"type":"error","code":"server_error","message":"x",
                   "error":{"code":"insufficient_quota","type":"insufficient_quota","message":"quota"}}),
        ),
        (
            "permanent root, retryable nested",
            json!({"type":"error","code":"invalid_api_key","message":"x",
                   "error":{"code":"server_error","type":"server_error","message":"x"}}),
        ),
    ] {
        let fixture = test_host_fixture();
        let mut server = ScriptedServer::serve("/v1/responses", vec![sse(&[envelope])]);
        let mut model = build(&fixture, server.endpoint());
        compress(&mut model, &[5], 10_000);
        let (result, progress) = dispatch_with(&mut model, "hi").await;
        server.join();
        assert!(result.is_err(), "{label}");
        assert!(
            retry_schedules(&progress).is_empty(),
            "{label} must not retry"
        );
        assert_eq!(server.captured().len(), 1, "{label}");
    }
}

/// An `error` envelope sporting a forged `eof` flag: the flag itself
/// never upgrades anything to a truncation — classification is by the
/// parser-assigned origin, and the envelope is judged purely on its
/// structured code. Proof shape: an UNKNOWN code carrying the forged
/// flag must terminate without any retry (an eof-derived retry would
/// have re-dispatched; a code-derived one is impossible for unknown
/// codes). Separately, the parser's genuine truncation path is covered
/// by `early_done_marker_retries_as_truncation`.
#[tokio::test]
async fn forged_eof_flag_on_error_envelope_never_retries() {
    let fixture = test_host_fixture();
    let forged = json!({"type":"error","code":"unrecognized_failure","message":"x","eof":true});
    let mut server = ScriptedServer::serve("/v1/responses", vec![sse(&[forged])]);
    let mut model = build(&fixture, server.endpoint());
    compress(&mut model, &[5], 10_000);
    let (result, progress) = dispatch_with(&mut model, "hi").await;
    server.join();
    assert!(result.is_err());
    assert!(
        retry_schedules(&progress).is_empty(),
        "the forged eof flag must not create a retry by itself"
    );
    assert_eq!(server.captured().len(), 1);
    assert_eq!(server.extra_connections(), 0);
}

/// A structurally broken terminal — `response.failed` MISSING `output`
/// so `parse_response` itself fails — must NEVER be classified as a
/// retryable server error even though its nested error.code says
/// server_error. The failure is a protocol violation at OUR parse
/// boundary, not a verified SSE error event. Red before the fix: the
/// classifier reads the unverified diagnostic keys and retries.
#[tokio::test]
async fn structurally_broken_terminal_is_never_retried() {
    let fixture = test_host_fixture();
    let broken = sse(&[json!({"type":"response.failed","response":{
        "id":"resp-t","status":"failed",
        "error":{"code":"server_error","message":"x"}
        // no output: serde structurally rejects this object
    }})]);
    let mut server = ScriptedServer::serve("/v1/responses", vec![broken]);
    let mut model = build(&fixture, server.endpoint());
    compress(&mut model, &[5], 10_000);
    let (result, progress) = dispatch_with(&mut model, "hi").await;
    server.join();
    assert!(result.is_err());
    assert!(
        retry_schedules(&progress).is_empty(),
        "a structurally broken terminal is a protocol violation, never a server error"
    );
    assert_eq!(server.captured().len(), 1);
}

/// Hint fallback: nested `error.headers` EXISTS but carries no valid
/// retry-after, while the event ROOT headers carry a valid one. The
/// root hint must still be honored — presence of the nested object is
/// not a veto. Red before the fix: the root headers are ignored
/// whenever `error.headers` exists at all.
#[tokio::test]
async fn root_hint_applies_when_nested_headers_have_no_valid_hint() {
    let fixture = test_host_fixture();
    let failed = json!({"type":"response.failed","headers":{"retry-after":"1"},"response":{
        "id":"resp-t","status":"failed","output":[],
        "error":{"code":"server_error","message":"x","headers":{"x-trace":"abc"}},
        "usage":{"input_tokens":11,"output_tokens":5,"total_tokens":16}}});
    let mut server = ScriptedServer::serve(
        "/v1/responses",
        vec![sse(&[failed]), sse(&completed_answer("recovered"))],
    );
    let mut model = build(&fixture, server.endpoint());
    compress(&mut model, &[1], 10_000);
    let (result, progress) = dispatch_with(&mut model, "hi").await;
    server.join();
    assert!(
        result.is_ok(),
        "retry eventually completes: {:?}",
        result.err()
    );
    let announced = retry_schedules(&progress);
    assert_eq!(announced.len(), 1);
    assert!(
        announced[0].2 >= 1000,
        "the ROOT retry-after dominates the 1ms ladder even though error.headers exists: {:?}",
        announced[0]
    );
}

#[tokio::test]
async fn runtime_names_the_workspace_root() {
    let fixture = test_host_fixture();
    let mut server = ScriptedServer::serve("/v1/responses", vec![sse(&completed_answer("ok"))]);
    let mut model = build(&fixture, server.endpoint());
    let (result, _) = dispatch_with(&mut model, "hi").await;
    assert!(result.is_ok());
    let body = String::from_utf8(server.captured().remove(0)).unwrap();
    let expected = format!("Workspace: {}", fixture.host.project().root.display());
    assert!(
        body.contains(&expected),
        "runtime tail must name the workspace root: {body}"
    );
}

/// Restricted-request end condition of the agent loop: the response to a
/// compression-only request that closes WITHOUT any tool call ends the
/// turn as ContextFailed — the context does not fit and there is nothing
/// left to compress. One scripted restricted response; no waiting.
#[tokio::test]
async fn restricted_reply_without_tool_calls_fails_the_turn() {
    use crate::event::{AgentEventKind, EventSink, TurnOutcome};
    let fixture = test_host_fixture();
    // The restricted reply: commentary text, no function call.
    let restricted_reply = sse(&[
        json!({"type":"response.created","response":{"id":"resp-f","status":"in_progress"}}),
        message_item(0, "commentary"),
        text_delta(0, "没有可压缩的内容"),
        terminal_usage_id(
            "completed",
            vec![output_message("没有可压缩的内容。", "commentary")],
            30,
            "resp-f",
        ),
    ]);
    let mut server = ScriptedServer::serve("/v1/responses", vec![restricted_reply]);
    let model = build(&fixture, server.endpoint());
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
    let filler = "y".repeat(300_000);
    let mut tools = crate::tool::ToolRegistry::new();
    tools.register(Box::new(crate::tool::CompressContextTool::new(
        fixture.host.context().clone(),
    )));
    // A real registry entry whose DESCRIPTION carries the size filler:
    // the definition inflates the ordinary request exactly like a fat
    // MCP tool schema would in production.
    struct FillerTool(String);
    impl crate::tool::Tool for FillerTool {
        fn name(&self) -> &str {
            "file_read"
        }
        fn description(&self) -> &str {
            &self.0
        }
        fn parameters(&self) -> Vec<crate::tool::ToolParameter> {
            Vec::new()
        }
        fn execute<'a>(&'a self, _arguments: &'a str) -> crate::tool::ToolFuture<'a> {
            unreachable!("the restricted turn never executes file_read")
        }
    }
    tools.register(Box::new(FillerTool(filler)));
    struct Sink {
        events: Vec<crate::event::AgentEvent>,
    }
    impl EventSink for Sink {
        fn emit(&mut self, event: crate::event::AgentEvent) {
            self.events.push(event);
        }
        fn is_ui(&self) -> bool {
            false
        }
    }
    let mut sink = Sink { events: Vec::new() };
    let mut history = Vec::new();
    let gate = crate::stop_gate::StopGate::new();
    let abandon = crate::stop_gate::AbandonRegistry::global().slot("fixture", "restricted-reply");
    // The file_read definition carries a filler description big enough to
    // push the ordinary request into the high zone while the restricted
    // request (which drops file_read entirely) fits again — same sizing
    // logic as the manifest-level assembly test above.
    let mut model = model;
    model.set_retry_schedule_for_test(vec![1], 10_000);
    let result = crate::agent::run_agent(
        &mut model,
        &tools,
        &mut sink,
        "run-restricted",
        Message {
            role: Role::User,
            content: MessageContent::Text("x".repeat(700_000)),
        },
        &mut history,
        crate::agent::TurnControl {
            turn_id: 1,
            max_steps: 4,
            stop: &gate,
            abandon: &abandon,
            input_origin: crate::context::Origin::UserInput,
        },
    )
    .await;
    assert!(result.is_err(), "the turn fails: {result:?}");
    let outcome = sink.events.iter().find_map(|event| match &event.kind {
        AgentEventKind::TurnFinished { outcome, .. } => Some(outcome.clone()),
        _ => None,
    });
    assert_eq!(
        outcome.map(|o| format!("{o:?}")),
        Some(format!("{:?}", TurnOutcome::ContextFailed)),
        "the restricted reply without tool calls ends as ContextFailed: {:?}",
        sink.events
            .iter()
            .map(|e| format!("{:?}", e.kind))
            .collect::<Vec<_>>()
    );
    assert!(
        sink.events
            .iter()
            .any(|e| matches!(e.kind, AgentEventKind::BudgetBlocked { .. })),
        "the budget block is reported"
    );
    let observed = server.join();
    assert_eq!(
        observed.captured.len(),
        1,
        "exactly the restricted request went out"
    );
    let names = tool_names(&observed.captured[0]);
    assert!(
        names
            .iter()
            .all(|name| name == "compress_context" || name == "context_outline"),
        "the request is compression-only: {names:?}"
    );
}

/// With the hard cap removed, restricted probing is bounded by the
/// turn's `max_steps` alone: every step sends its restricted request —
/// the fourth one really goes out — and with zero progress the turn
/// ends as StepLimitExceeded, never BudgetBlocked.
#[tokio::test]
async fn restricted_probing_is_bounded_by_max_steps() {
    use crate::event::{AgentEventKind, EventSink, TurnOutcome};
    let fixture = test_host_fixture();
    let bad_call = |n: usize| {
        let args = format!(
            "{{\"ranges\":[{{\"start_ref\":\"m00099\",\"end_ref\":\"m00099\",\"topic\":\"x\",\"state\":[\"y{n}\"]}}]}}"
        );
        sse(&[
            json!({"type":"response.created","response":{"id":format!("resp-p{n}"),"status":"in_progress"}}),
            json!({"type":"response.output_item.added","output_index":0,
                "item":{"type":"function_call","id":format!("fc-p{n}"),"call_id":format!("bad-p{n}"),"name":"compress_context","arguments":""}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":format!("fc-p{n}"),"delta":args}),
            terminal_usage_id(
                "completed",
                vec![
                    json!({"type":"function_call","status":"completed","call_id":format!("bad-p{n}"),"name":"compress_context","arguments":args}),
                ],
                30,
                &format!("resp-p{n}"),
            ),
        ])
    };
    // Four scripted replies for max_steps 4 — with no recovery the loop
    // must consume every single one.
    let mut server = ScriptedServer::serve(
        "/v1/responses",
        vec![bad_call(1), bad_call(2), bad_call(3), bad_call(4)],
    );
    let model = build(&fixture, server.endpoint());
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
    let filler = "y".repeat(300_000);
    let mut tools = crate::tool::ToolRegistry::new();
    tools.register(Box::new(crate::tool::CompressContextTool::new(
        fixture.host.context().clone(),
    )));
    struct FillerTool(String);
    impl crate::tool::Tool for FillerTool {
        fn name(&self) -> &str {
            "file_read"
        }
        fn description(&self) -> &str {
            &self.0
        }
        fn parameters(&self) -> Vec<crate::tool::ToolParameter> {
            Vec::new()
        }
        fn execute<'a>(&'a self, _arguments: &'a str) -> crate::tool::ToolFuture<'a> {
            unreachable!("the restricted turn never executes file_read")
        }
    }
    tools.register(Box::new(FillerTool(filler)));
    struct Sink {
        events: Vec<crate::event::AgentEvent>,
    }
    impl EventSink for Sink {
        fn emit(&mut self, event: crate::event::AgentEvent) {
            self.events.push(event);
        }
        fn is_ui(&self) -> bool {
            false
        }
    }
    let mut sink = Sink { events: Vec::new() };
    let mut history = Vec::new();
    let gate = crate::stop_gate::StopGate::new();
    let abandon = crate::stop_gate::AbandonRegistry::global().slot("fixture", "maxsteps");
    let mut model = model;
    model.set_retry_schedule_for_test(vec![1], 10_000);
    let result = crate::agent::run_agent(
        &mut model,
        &tools,
        &mut sink,
        "run-maxsteps",
        Message {
            role: Role::User,
            content: MessageContent::Text("x".repeat(700_000)),
        },
        &mut history,
        crate::agent::TurnControl {
            turn_id: 1,
            max_steps: 4,
            stop: &gate,
            abandon: &abandon,
            input_origin: crate::context::Origin::UserInput,
        },
    )
    .await;
    // The turn ends ONLY on the step limit — never BudgetBlocked.
    assert!(result.is_err(), "the turn ends: {result:?}");
    let outcome = sink.events.iter().find_map(|event| match &event.kind {
        AgentEventKind::TurnFinished { outcome, .. } => Some(format!("{outcome:?}")),
        _ => None,
    });
    assert_eq!(
        outcome,
        Some(format!("{:?}", TurnOutcome::StepLimitExceeded)),
        "step limit, nothing else: {outcome:?}"
    );
    assert!(
        !sink
            .events
            .iter()
            .any(|event| matches!(event.kind, AgentEventKind::BudgetBlocked { .. })),
        "no BudgetBlocked at any point"
    );
    // Exactly max_steps requests went out — the FOURTH restricted
    // request really was sent, and every one carried only the
    // maintenance surface.
    let observed = server.join();
    assert_eq!(
        observed.captured.len(),
        4,
        "exactly max_steps restricted requests: {}",
        observed.captured.len()
    );
    for (index, captured) in observed.captured.iter().enumerate() {
        let mut names = tool_names(captured);
        names.sort();
        assert_eq!(
            names,
            vec!["compress_context".to_string()],
            "request {} carries only the maintenance surface: {names:?}",
            index + 1
        );
    }
}

/// End-to-end regression of the single-step compression loop through the
/// REAL tool execute path: a scripted model issues a compress_context call
/// with REAL range refs; the production tool execution commits the block
/// into context.json; the NEXT request goes out in the same turn carrying
/// the summary as a user-side record; the compressed originals stay
/// readable by ref through the real query path; and the final answer
/// completes the turn without any extra closing round.
#[tokio::test]
async fn end_to_end_compression_commits_projects_and_reads_back() {
    use crate::event::{AgentEventKind, EventSink, TurnOutcome};
    let fixture = test_host_fixture();
    // The turn: (1) ordinary response — two file_read calls so history has
    // something to compress; (2) ordinary response — a compress_context
    // call with real refs; (3) ordinary final answer. All ordinary: the
    // budget is generous, compression is the model's own choice.
    let file_calls = sse(&[
        json!({"type":"response.created","response":{"id":"resp-e1","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"function_call","id":"fc-e1","call_id":"read-1","name":"file_read","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc-e1","delta":"{\"path\":\"notes.txt\"}"}),
        terminal_usage_id(
            "completed",
            vec![
                json!({"type":"function_call","status":"completed","call_id":"read-1","name":"file_read","arguments":"{\"path\":\"notes.txt\"}"}),
            ],
            200,
            "resp-e1",
        ),
    ]);
    // The compress call arguments need real refs: m00001 is the user
    // input, the file exchange is m00002..m00004 wait — exact refs are
    // verified at runtime by the tool itself; the scripted model uses the
    // canonical m-refs the protocol publishes.
    let compress_call = sse(&[
        json!({"type":"response.created","response":{"id":"resp-e2","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"function_call","id":"fc-e2","call_id":"comp-1","name":"compress_context","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc-e2","delta":"{\"ranges\":[{\"start_ref\":\"m00002\",\"end_ref\":\"m00003\",\"topic\":\"读取笔记\",\"state\":[\"notes.txt 已读，内容已核对\"],\"decisions\":null,\"constraints\":null,\"refs\":[\"m00001\"]}]}"}),
        terminal_usage_id(
            "completed",
            vec![
                json!({"type":"function_call","status":"completed","call_id":"comp-1","name":"compress_context","arguments":"{\"ranges\":[{\"start_ref\":\"m00002\",\"end_ref\":\"m00003\",\"topic\":\"读取笔记\",\"state\":[\"notes.txt 已读，内容已核对\"],\"decisions\":null,\"constraints\":null,\"refs\":[\"m00001\"]}]}"}),
            ],
            200,
            "resp-e2",
        ),
    ]);
    let final_answer = sse(&[
        json!({"type":"response.created","response":{"id":"resp-e3","status":"in_progress"}}),
        message_item(0, "final_answer"),
        text_delta(0, "笔记已经整理完"),
        terminal_usage_id(
            "completed",
            vec![output_message("笔记已经整理完毕。", "final_answer")],
            100,
            "resp-e3",
        ),
    ]);
    let second_answer = sse(&[
        json!({"type":"response.created","response":{"id":"resp-e4","status":"in_progress"}}),
        message_item(0, "final_answer"),
        text_delta(0, "继续完成"),
        terminal_usage_id(
            "completed",
            vec![output_message("继续完成了。", "final_answer")],
            100,
            "resp-e4",
        ),
    ]);
    let mut server = ScriptedServer::serve(
        "/v1/responses",
        vec![file_calls, compress_call, final_answer, second_answer],
    );
    let model = build(&fixture, server.endpoint());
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
    // Real tools: file_read against a real workspace file, compress_context.
    let read_root = std::env::temp_dir().join(format!("ruagent-e2e-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&read_root).unwrap();
    std::fs::write(
        read_root.join("notes.txt"),
        "笔记内容：导出功能已经验证。\n",
    )
    .unwrap();
    let mut tools = crate::tool::ToolRegistry::new();
    tools.register(Box::new(crate::tool::ReadFileTool::new(
        crate::tool::workspace::Workspace::new(&read_root).unwrap(),
    )));
    tools.register(Box::new(crate::tool::CompressContextTool::new(
        fixture.host.context().clone(),
    )));
    struct Sink {
        events: Vec<crate::event::AgentEvent>,
    }
    impl EventSink for Sink {
        fn emit(&mut self, event: crate::event::AgentEvent) {
            self.events.push(event);
        }
        fn is_ui(&self) -> bool {
            false
        }
    }
    let mut sink = Sink { events: Vec::new() };
    let mut history = Vec::new();
    let gate = crate::stop_gate::StopGate::new();
    let abandon = crate::stop_gate::AbandonRegistry::global().slot("fixture", "e2e");
    let mut model = model;
    model.set_retry_schedule_for_test(vec![1], 10_000);
    let result = crate::agent::run_agent(
        &mut model,
        &tools,
        &mut sink,
        "run-e2e",
        Message {
            role: Role::User,
            content: MessageContent::Text("整理一下笔记文件".into()),
        },
        &mut history,
        crate::agent::TurnControl {
            turn_id: 1,
            max_steps: 8,
            stop: &gate,
            abandon: &abandon,
            input_origin: crate::context::Origin::UserInput,
        },
    )
    .await;
    // Second turn after the first closed: the compress call now belongs to
    // a CLOSED turn, so its input must ride the wire as the placeholder.
    let result2 = crate::agent::run_agent(
        &mut model,
        &tools,
        &mut sink,
        "run-e2e-2",
        Message {
            role: Role::User,
            content: MessageContent::Text("继续".into()),
        },
        &mut history,
        crate::agent::TurnControl {
            turn_id: 2,
            max_steps: 4,
            stop: &gate,
            abandon: &abandon,
            input_origin: crate::context::Origin::UserInput,
        },
    )
    .await;
    assert!(result2.is_ok(), "the second turn completes: {result2:?}");
    if result.is_err() {
        let observed = server.join();
        panic!(
            "the turn completes: {result:?}; server captured {} requests, extra {}",
            observed.captured.len(),
            observed.extra_connections
        );
    }
    let outcome = sink.events.iter().find_map(|event| match &event.kind {
        AgentEventKind::TurnFinished { outcome, .. } => Some(format!("{outcome:?}")),
        _ => None,
    });
    assert_eq!(
        outcome,
        Some(format!("{:?}", TurnOutcome::Completed)),
        "the final answer completes the turn in the same step — no closing round"
    );

    // Exactly four requests: read, compress, final answer, second turn.
    let observed = server.join();
    assert_eq!(
        observed.captured.len(),
        4,
        "requests: {}",
        observed.captured.len()
    );

    // The compress commit is real: exactly one active block in context.json.
    let state = model.context().lock().unwrap().snapshot_state();
    let blocks = state.compression_blocks();
    assert_eq!(blocks.len(), 1, "one committed block");
    assert!(blocks[0].active);
    assert!(blocks[0].archives_user_originals, "new blocks archive");
    assert!(
        blocks[0].summary.contains("notes.txt 已读"),
        "the summary carries the model's facts"
    );

    // The THIRD request (after the commit) carries the summary as a
    // user-side record — verify the exact wire of what was sent.
    let third: Value = serde_json::from_slice(&observed.captured[2]).unwrap();
    let wire_text = serde_json::to_string(&third["input"]).unwrap();
    // The summary rides the wire as the exact <history> block for b00001
    // covering m00002..m00003, with the model's facts inside.
    assert!(
        wire_text.contains("<history block_id=b00001 start_ref=m00002 end_ref=m00003>"),
        "the post-compression request carries the exact history block: {}",
        wire_text.chars().take(400).collect::<String>()
    );
    assert!(
        wire_text.contains("读取笔记") && wire_text.contains("notes.txt 已读"),
        "topic and state facts are inside the summary"
    );
    // The compressed ORIGINALS disappeared: the file_read call and its
    // result for the covered exchange no longer appear as their own items.
    assert!(
        !wire_text.contains("notes.txt\"}") && !wire_text.contains("reference table"),
        "covered originals are gone from the wire",
    );
    // More precisely: exactly one function_call item naming file_read is
    // the only possible leftover — assert none exists for the covered call.
    let input_items3 = third["input"].as_array().expect("input is an array");
    let read_call_items = input_items3
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("function_call"))
        .filter(|item| item.get("name").and_then(Value::as_str) == Some("file_read"))
        .count();
    assert_eq!(
        read_call_items, 0,
        "the covered file_read call item is compressed away"
    );

    // Read-back by ref through the real query path: the compressed range's
    // originals are still retrievable.
    let records = state.query_records("", "session").unwrap();
    let covered = records
        .iter()
        .find(|r| r.identity.r#ref == "m00002")
        .expect("m00002 stays queryable");
    assert_eq!(covered.identity.visibility, "covered");
    assert!(covered.identity.covered_by.is_some());

    // The compress input in the THIRD request is the placeholder — the
    // argument details never ride the wire twice. (The committed ranges
    // may echo inside the tool RESULT, which is legitimate output text.)
    let fourth: Value = serde_json::from_slice(&observed.captured[3]).unwrap();
    let input_items = fourth["input"].as_array().expect("input is an array");
    let compress_call_args = input_items
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("function_call"))
        .filter(|item| item.get("name").and_then(Value::as_str) == Some("compress_context"))
        .filter_map(|item| item.get("arguments").and_then(Value::as_str))
        .collect::<Vec<_>>();
    assert!(
        !compress_call_args.is_empty(),
        "the compress call replays in the wire"
    );
    assert!(
        compress_call_args
            .iter()
            .all(|args| args.contains("input_omitted")),
        "every replayed compress input is the placeholder: {compress_call_args:?}"
    );
    let _ = std::fs::remove_dir_all(&read_root);
}

/// Dispatch arbitration, proven end-to-end at the agent level with the
/// exact race interleave made deterministic: the stop lands AFTER the
/// response arrived and AFTER the permission check passed — inside the
/// permission evaluation itself — and BEFORE any execution starts. The
/// tool must never execute; the result is StoppedByUser; the gate's
/// dispatch counter proves no execution began.
#[tokio::test]
async fn stop_inside_permission_phase_prevents_the_tool_from_starting() {
    use crate::event::EventSink;
    let fixture = test_host_fixture();
    let tool_call_sse = sse(&[
        json!({"type":"response.created","response":{"id":"resp-s1","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"function_call","id":"fc-s1","call_id":"call-stop-1","name":"gate_stopper","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc-s1","delta":"{}"}),
        terminal_usage_id(
            "completed",
            vec![
                json!({"type":"function_call","status":"completed","call_id":"call-stop-1","name":"gate_stopper","arguments":"{}"}),
            ],
            50,
            "resp-s1",
        ),
    ]);
    let mut server = ScriptedServer::serve("/v1/responses", vec![tool_call_sse]);
    let model = build(&fixture, server.endpoint());

    // The fixture tool: its permission evaluation accepts the stop — the
    // deterministic stand-in for a user pressing stop in exactly this
    // window. Its execute panics if ever called.
    struct GateStopper {
        gate: crate::stop_gate::StopGate,
    }
    impl crate::tool::Tool for GateStopper {
        fn name(&self) -> &str {
            "gate_stopper"
        }
        fn description(&self) -> &str {
            "fixture"
        }
        fn parameters(&self) -> Vec<crate::tool::ToolParameter> {
            Vec::new()
        }
        fn permission(&self) -> crate::tool::ToolPermission {
            // Stop accepted mid-permission: the interleave under test.
            self.gate
                .request_stop(crate::stop_gate::StopCause::ManualStop);
            crate::tool::ToolPermission::NoNeedApproval
        }
        fn execute<'a>(&'a self, _arguments: &'a str) -> crate::tool::ToolFuture<'a> {
            panic!("a stopped dispatch must never execute");
        }
    }
    let gate = crate::stop_gate::StopGate::new();
    let mut tools = crate::tool::ToolRegistry::new();
    tools.register(Box::new(GateStopper { gate: gate.clone() }));
    struct Sink {
        events: Vec<crate::event::AgentEvent>,
    }
    impl EventSink for Sink {
        fn emit(&mut self, event: crate::event::AgentEvent) {
            self.events.push(event);
        }
        fn is_ui(&self) -> bool {
            false
        }
    }
    let mut sink = Sink { events: Vec::new() };
    let mut history = Vec::new();
    let abandon = crate::stop_gate::AbandonRegistry::global().slot("fixture", "gate-race");
    let mut model = model;
    model.set_retry_schedule_for_test(vec![1], 10_000);
    let result = crate::agent::run_agent(
        &mut model,
        &tools,
        &mut sink,
        "run-gate-race",
        Message {
            role: Role::User,
            content: MessageContent::Text("go".into()),
        },
        &mut history,
        crate::agent::TurnControl {
            turn_id: 1,
            max_steps: 4,
            stop: &gate,
            abandon: &abandon,
            input_origin: crate::context::Origin::UserInput,
        },
    )
    .await;
    // The turn ends as stopped — and the dispatch counter proves the tool
    // execution NEVER began, despite the response proposing it.
    assert_eq!(
        gate.dispatches_begun(),
        0,
        "no tool execution began after the stop was accepted"
    );
    // The turn finishes as stopped.
    let outcome = sink.events.iter().find_map(|event| match &event.kind {
        crate::event::AgentEventKind::TurnFinished { outcome, .. } => Some(format!("{outcome:?}")),
        _ => None,
    });
    assert_eq!(
        outcome,
        Some(format!("{:?}", crate::event::TurnOutcome::StoppedByUser)),
        "the turn ends as stopped: {outcome:?}"
    );
    // The stopped call carries a typed ToolFinished with outcome Stopped,
    // and its committed tool result is a typed error (is_error == true).
    let finished = sink.events.iter().find_map(|event| match &event.kind {
        crate::event::AgentEventKind::ToolFinished { outcome, .. } => Some(format!("{outcome:?}")),
        _ => None,
    });
    assert_eq!(
        finished.as_deref(),
        Some(format!("{:?}", crate::event::ToolOutcome::Stopped).as_str()),
        "the stopped call finishes typed: {finished:?}"
    );
    // The committed tool result record of the stopped call is a typed
    // error — read back from the real persisted context, never memory
    // of the event stream.
    let session_dir = fixture
        .paths
        .session_dir(fixture.host.project(), fixture.host.session_id());
    let context_json: Value = serde_json::from_str(
        &crate::context::ContextState::load(&session_dir.join("context.json"))
            .unwrap()
            .persisted_projection_text()
            .unwrap(),
    )
    .unwrap();
    // The stopped call's result is a typed StoppedByUser error in the
    // persisted content store: never executed, never a success. The store
    // double-encodes the typed error JSON, so compare the unescaped form.
    let unescaped = context_json.to_string().replace("\\\"", "\"");
    assert!(
        unescaped.contains("\"error\":\"StoppedByUser\""),
        "the stopped call carries a typed StoppedByUser error"
    );
    assert!(
        unescaped.contains("\"executed\":false"),
        "the result is typed as never-executed"
    );
    let _ = result;
    let observed = server.join();
    assert_eq!(observed.captured.len(), 1, "exactly one request went out");
    // The refusal is persisted as the call's error result — typed blocks,
    // not a string search.
    let state = model.context().lock().unwrap().snapshot_state();
    let result_block = state
        .messages()
        .iter()
        .flat_map(|message| message.blocks.iter())
        .find_map(|block| match block {
            crate::context::CanonicalBlock::ToolResult {
                call_id,
                content,
                is_error,
            } if call_id == "call-stop-1" => Some((content.clone(), *is_error)),
            _ => None,
        })
        .expect("the refused call's result is persisted");
    assert_eq!(result_block.1, Some(true), "the refusal is an error result");
    let text = serde_json::to_string(&result_block.0).unwrap_or_default();
    assert!(
        text.contains("Stopped") || text.contains("stopped"),
        "the persisted refusal names the stop: {}",
        text.chars().take(160).collect::<String>()
    );
}

/// Restricted recovery: two restricted probe steps followed by a
/// restricted step whose compression actually shrinks the history below
/// the budget — the next request goes out ordinary and the turn
/// completes normally, through the production agent loop and the real
/// compress tool.
#[tokio::test]
async fn restricted_compression_recovers_into_an_ordinary_request() {
    use crate::event::{AgentEventKind, EventSink, TurnOutcome};
    let fixture = test_host_fixture();
    // Inputs: the seeded first user input is huge (compressible history);
    // the turn's own input is small. Both fit through the production
    // input-commit path — the first request is already restricted because
    // the ORDINARY wire cannot fit the huge seeded input.
    let big = "数".repeat(300_000); // 900 KB — ordinary cannot fit, restricted can
    // Restricted step 1-2: probing compress calls with bad ranges.
    // Restricted step 3: a VALID range covering the seeded input alone.
    // NOTE: the bad ranges m00001..m00001 target the seeded input — that
    // IS a legal-looking range, so make the invalid ones target a ref
    // that does not exist.
    let bad_args = |n: usize| {
        format!(
            "{{\"ranges\":[{{\"start_ref\":\"m00099\",\"end_ref\":\"m00099\",\"topic\":\"x\",\"state\":[\"y{nr}\"]}}]}}",
            nr = n
        )
    };
    let bad_call = |n: usize| {
        let args = bad_args(n);
        sse(&[
            json!({"type":"response.created","response":{"id":format!("resp-r{n}"),"status":"in_progress"}}),
            json!({"type":"response.output_item.added","output_index":0,
                "item":{"type":"function_call","id":format!("fc-r{n}"),"call_id":format!("bad-r{n}"),"name":"compress_context","arguments":""}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":format!("fc-r{n}"),"delta":args}),
            terminal_usage_id(
                "completed",
                vec![
                    json!({"type":"function_call","status":"completed","call_id":format!("bad-r{n}"),"name":"compress_context","arguments":args}),
                ],
                30,
                &format!("resp-r{n}"),
            ),
        ])
    };
    let good_args = "{\"ranges\":[{\"start_ref\":\"m00001\",\"end_ref\":\"m00001\",\"topic\":\"初始说明\",\"state\":[\"初始说明已压缩归档\"],\"refs\":[\"m00001\"]}]}";
    let good_call = sse(&[
        json!({"type":"response.created","response":{"id":"resp-r3","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"function_call","id":"fc-r3","call_id":"good-r3","name":"compress_context","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc-r3","delta":good_args}),
        terminal_usage_id(
            "completed",
            vec![
                json!({"type":"function_call","status":"completed","call_id":"good-r3","name":"compress_context","arguments":good_args}),
            ],
            30,
            "resp-r3",
        ),
    ]);
    let final_answer = sse(&[
        json!({"type":"response.created","response":{"id":"resp-r4","status":"in_progress"}}),
        message_item(0, "final_answer"),
        text_delta(0, "恢复完成"),
        terminal_usage_id(
            "completed",
            vec![output_message("恢复完成了。", "final_answer")],
            40,
            "resp-r4",
        ),
    ]);
    let mut server = ScriptedServer::serve(
        "/v1/responses",
        vec![bad_call(1), bad_call(2), good_call, final_answer],
    );
    let model = build(&fixture, server.endpoint());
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
    let mut tools = crate::tool::ToolRegistry::new();
    tools.register(Box::new(crate::tool::CompressContextTool::new(
        fixture.host.context().clone(),
    )));
    // file_read with a fat description: its tokens are in the ORDINARY
    // tool surface but filtered out of the restricted one — that is what
    // makes ordinary overflow while restricted still fits. Its presence
    // in the fourth request's surface is the proof of ordinary recovery.
    struct FillerTool(String);
    impl crate::tool::Tool for FillerTool {
        fn name(&self) -> &str {
            "file_read"
        }
        fn description(&self) -> &str {
            &self.0
        }
        fn parameters(&self) -> Vec<crate::tool::ToolParameter> {
            Vec::new()
        }
        fn execute<'a>(&'a self, _arguments: &'a str) -> crate::tool::ToolFuture<'a> {
            unreachable!("the recovered turn never executes file_read")
        }
    }
    tools.register(Box::new(FillerTool("y".repeat(300_000))));
    struct Sink {
        events: Vec<crate::event::AgentEvent>,
    }
    impl EventSink for Sink {
        fn emit(&mut self, event: crate::event::AgentEvent) {
            self.events.push(event);
        }
        fn is_ui(&self) -> bool {
            false
        }
    }
    let mut sink = Sink { events: Vec::new() };
    // Seed the huge first input through the REAL input-commit path: a
    // prepared request that is never dispatched still committed its input
    // — exactly what a real first request does. m00001 is that user
    // input; the turn's own small input becomes m00002+.
    let mut seeding_model = model;
    seeding_model
        .prepare_response(
            &[Message {
                role: Role::User,
                content: MessageContent::Text(big),
            }],
            &[],
            &mut |_| {},
            &crate::stop_gate::StopGate::new(),
            crate::context::Origin::UserInput,
        )
        .expect("the seeded input commits");
    let model = seeding_model;
    let mut history = Vec::new();
    let gate = crate::stop_gate::StopGate::new();
    let abandon = crate::stop_gate::AbandonRegistry::global().slot("fixture", "recover");
    let mut model = model;
    model.set_retry_schedule_for_test(vec![1], 10_000);
    let result = crate::agent::run_agent(
        &mut model,
        &tools,
        &mut sink,
        "run-recover",
        Message {
            role: Role::User,
            content: MessageContent::Text("继续任务".into()),
        },
        &mut history,
        crate::agent::TurnControl {
            turn_id: 1,
            max_steps: 10,
            stop: &gate,
            abandon: &abandon,
            input_origin: crate::context::Origin::UserInput,
        },
    )
    .await;
    assert!(result.is_ok(), "the recovered turn completes: {result:?}");
    let outcome = sink.events.iter().find_map(|event| match &event.kind {
        AgentEventKind::TurnFinished { outcome, .. } => Some(format!("{outcome:?}")),
        _ => None,
    });
    assert_eq!(outcome, Some(format!("{:?}", TurnOutcome::Completed)));
    assert!(
        !sink
            .events
            .iter()
            .any(|event| matches!(event.kind, AgentEventKind::BudgetBlocked { .. })),
        "no BudgetBlocked on successful recovery"
    );
    let observed = server.join();
    // Exactly four requests: three restricted, one ordinary final answer.
    assert_eq!(
        observed.captured.len(),
        4,
        "requests: {}",
        observed.captured.len()
    );
    // The fourth request is ordinary: it carries the full tool surface is
    // hard to assert cheaply, but a restricted request only ever carries
    // maintenance tools — the final answer request carries input text and
    // completes, and it is NOT maintenance-shaped. The decisive fact: the
    // compress summary is inside it.
    let fourth: Value = serde_json::from_slice(&observed.captured[3]).unwrap();
    let wire_text = serde_json::to_string(&fourth["input"]).unwrap();
    assert!(
        wire_text.contains("初始说明已压缩归档") || wire_text.contains("初始说明"),
        "the fourth request carries the compressed summary — it is the ordinary continuation"
    );
    // Decisive ordinary-proof: a restricted request carries ONLY the
    // maintenance tools; this one carries the full surface — here, since
    // the registry has exactly one non-maintenance tool (none), compare
    // the restricted requests instead: requests 1-3 expose only
    // compress_context, request 4 exposes more than they do or, with a
    // single-tool registry, at minimum carries the same tool with the
    // full request shape. The hard discriminator available regardless:
    // restricted requests replace the tool list, so their tools array
    // length equals the maintenance subset.
    let tool_count = |captured: &[u8]| {
        let wire: Value = serde_json::from_slice(captured).unwrap();
        wire["tools"].as_array().map_or(0, Vec::len)
    };
    let counts: Vec<usize> = observed.captured.iter().map(|c| tool_count(c)).collect();
    assert!(
        counts[3] >= counts[0] && counts[0] == counts[1] && counts[1] == counts[2],
        "restricted requests share the maintenance tool surface: {counts:?}"
    );
    for index in 0..3 {
        let mut names = tool_names(&observed.captured[index]);
        names.sort();
        assert_eq!(
            names,
            vec!["compress_context".to_string()],
            "restricted request {} carries only maintenance tools: {names:?}",
            index + 1
        );
    }
    let mut names4 = tool_names(&observed.captured[3]);
    names4.sort();
    assert!(
        names4.contains(&"file_read".to_string()),
        "the recovered ordinary request carries the full surface: {names4:?}"
    );
    // Decisive proof of WHICH requests were restricted: the restricted
    // request carries the restricted notice in its runtime tail. Requests
    // 1–3 must carry it; request 4 — the recovered ordinary one — must not.
    let carries_notice = |captured: &[u8]| {
        let wire: Value = serde_json::from_slice(captured).unwrap();
        serde_json::to_string(&wire["input"])
            .unwrap()
            .contains("This is a restricted request")
    };
    assert!(
        carries_notice(&observed.captured[0])
            && carries_notice(&observed.captured[1])
            && carries_notice(&observed.captured[2]),
        "the first three requests really went out restricted"
    );
    assert!(
        !carries_notice(&observed.captured[3]),
        "the fourth request is the recovered ORDINARY one — no restricted notice"
    );
    // And the first three were sent while restricted; the runtime's own
    // manifest fact is test-observable through the persisted state.
    let state = model.context().lock().unwrap().snapshot_state();
    assert!(
        state.compression_blocks().iter().any(|block| block.active),
        "the third step's compression really committed"
    );
}

/// Shared scaffolding of the restricted-step outline tests: one scripted
/// turn where the model calls `context_outline` once inside a restricted
/// (compression-only) request shape — real SSE parse, real dispatch, real
/// budget chain. Returns the captured request plus the persisted outline
/// tool result, so each test only asserts its own contract.
struct RestrictedOutlineRun {
    request: Vec<u8>,
    tool_result: (Value, Option<bool>),
    turn_ended: bool,
}

async fn run_restricted_outline_turn(
    resp_id: &str,
    call_id: &str,
    arguments: &str,
) -> RestrictedOutlineRun {
    let fixture = test_host_fixture();
    let outline_call = sse(&[
        json!({"type":"response.created","response":{"id":resp_id,"status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"function_call","id":"fc-o","call_id":call_id,"name":"context_outline","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc-o","delta":arguments}),
        terminal_usage_id(
            "completed",
            vec![
                json!({"type":"function_call","status":"completed","call_id":call_id,"name":"context_outline","arguments":arguments}),
            ],
            30,
            resp_id,
        ),
    ]);
    let mut server = ScriptedServer::serve("/v1/responses", vec![outline_call]);
    let model = build(&fixture, server.endpoint());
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
    let mut tools = crate::tool::ToolRegistry::new();
    tools.register(Box::new(crate::tool::CompressContextTool::new(
        fixture.host.context().clone(),
    )));
    tools.register(Box::new(crate::tool::ContextQueryTool::new(
        "context_outline",
        fixture.host.context().clone(),
        std::sync::Arc::new(crate::context::query_service::QueryService::new(
            fixture.paths.clone(),
            fixture.host.project().clone(),
        )),
    )));
    struct FillerTool(String);
    impl crate::tool::Tool for FillerTool {
        fn name(&self) -> &str {
            "file_read"
        }
        fn description(&self) -> &str {
            &self.0
        }
        fn parameters(&self) -> Vec<crate::tool::ToolParameter> {
            Vec::new()
        }
        fn execute<'a>(&'a self, _arguments: &'a str) -> crate::tool::ToolFuture<'a> {
            unreachable!("the restricted turn never executes file_read")
        }
    }
    tools.register(Box::new(FillerTool("y".repeat(300_000))));
    struct Sink {
        events: Vec<crate::event::AgentEvent>,
    }
    impl crate::event::EventSink for Sink {
        fn emit(&mut self, event: crate::event::AgentEvent) {
            self.events.push(event);
        }
        fn is_ui(&self) -> bool {
            false
        }
    }
    let mut sink = Sink { events: Vec::new() };
    let mut history = Vec::new();
    let gate = crate::stop_gate::StopGate::new();
    // The slot key is unique per outline call: the AbandonRegistry is a
    // process-wide singleton, and the parallel outline tests would
    // otherwise trip each other's "abandoned call still running" guard.
    let abandon = crate::stop_gate::AbandonRegistry::global()
        .slot("fixture", &format!("{call_id}-restricted"));
    let mut model = model;
    model.set_retry_schedule_for_test(vec![1], 10_000);
    let result = crate::agent::run_agent(
        &mut model,
        &tools,
        &mut sink,
        "run-outline-restricted",
        Message {
            role: Role::User,
            content: MessageContent::Text("x".repeat(700_000)),
        },
        &mut history,
        crate::agent::TurnControl {
            turn_id: 1,
            max_steps: 1,
            stop: &gate,
            abandon: &abandon,
            input_origin: crate::context::Origin::UserInput,
        },
    )
    .await;
    let observed = server.join();
    assert_eq!(observed.captured.len(), 1, "exactly one request");
    let state = model.context().lock().unwrap().snapshot_state();
    let tool_result = state
        .messages()
        .iter()
        .flat_map(|message| message.blocks.iter())
        .find_map(|block| match block {
            crate::context::CanonicalBlock::ToolResult {
                call_id: block_call_id,
                content,
                is_error,
            } if block_call_id == call_id => Some((content.clone(), *is_error)),
            _ => None,
        })
        .expect("the outline result is persisted");
    let _ = sink;
    RestrictedOutlineRun {
        request: observed.captured[0].clone(),
        tool_result,
        turn_ended: result.is_err(),
    }
}

/// B1 regression (red-first): inside a restricted step, a context_outline
/// result is budgeted against the RESTRICTED request shape — the same
/// maintenance-only tools, the restricted runtime tail — because the
/// results will ride the next restricted request. Before the fix the
/// outline of a restricted turn errors with BudgetExceeded: the forecast
/// measured the ordinary template that can never fit.
#[tokio::test]
async fn restricted_step_context_outline_is_budgeted_against_the_restricted_request() {
    let run = run_restricted_outline_turn("resp-o1", "outline-1", "{}").await;
    // The one request is the restricted one: only the maintenance tools.
    let mut names = tool_names(&run.request);
    names.sort();
    assert_eq!(
        names,
        vec![
            "compress_context".to_string(),
            "context_outline".to_string()
        ],
        "the request is the restricted one: {names:?}"
    );
    // The outline result is a real success: no error, no BudgetExceeded.
    assert_ne!(
        run.tool_result.1,
        Some(true),
        "the outline succeeds inside the restricted step: {}",
        serde_json::to_string(&run.tool_result.0)
            .unwrap_or_default()
            .chars()
            .take(200)
            .collect::<String>()
    );
    let text = serde_json::to_string(&run.tool_result.0).unwrap_or_default();
    assert!(
        !text.contains("BudgetExceeded"),
        "no budget failure inside the restricted step: {}",
        text.chars().take(200).collect::<String>()
    );
    // With max_steps 1 the turn ends on the step limit.
    assert!(run.turn_ended, "the turn ends on the step limit");
}

/// Restricted step, negative outline permission: a tasks-scope outline
/// without explicit `selector.task_ids` must stay refused inside the
/// restricted request chain — the permission contract does not widen
/// just because the query layer paginates tasks.
#[tokio::test]
async fn restricted_step_context_outline_tasks_without_ids_stays_refused() {
    let run = run_restricted_outline_turn("resp-o2", "outline-t1", "{\"scope\":\"tasks\"}").await;
    // The one request is the restricted one: only the maintenance tools.
    let mut names = tool_names(&run.request);
    names.sort();
    assert_eq!(
        names,
        vec![
            "compress_context".to_string(),
            "context_outline".to_string()
        ],
        "the request is the restricted one: {names:?}"
    );
    // The outline result is a refusal error: no permission widening.
    assert_eq!(
        run.tool_result.1,
        Some(true),
        "a tasks outline without explicit ids stays an error"
    );
    let text = serde_json::to_string(&run.tool_result.0).unwrap_or_default();
    assert!(
        text.contains("selector.task_ids"),
        "the selector.task_ids refusal survives the restricted step: {}",
        text.chars().take(200).collect::<String>()
    );
    assert!(run.turn_ended, "the turn ends on the step limit");
}

/// T-C: the calibrated ordinary preview measures by the SAMPLE ratio —
/// not the 35% protocol default — and a high-zone-but-fitting request
/// still goes out ordinary. End-to-end: real first request pairs the
/// sample; the second preview's estimate is exactly ceil(L2 × A1 / L1).
#[tokio::test]
async fn sample_calibrated_ordinary_preview_measures_by_sample_ratio() {
    let fixture = test_host_fixture();
    // The scripted usage (95000) is far above the local estimate of the
    // tiny first request, so the calibrated ratio is huge and the second
    // preview's zone is high — yet still allowed, proving "high zone only
    // reminds" and sample-ratio measurement in one shot. The first local
    // estimate L1 carries the system prompt, so the usage is tuned to it:
    // the second preview's upper bound is about usage × (1.2·L2/L1 − 0.2)
    // and must land above 90% of the 400000 capacity yet within capacity
    // minus the 8192 tool reserve; 95000 holds for L1 ≈ 24.4k–27.3k
    // (25760 with the current prompt).
    let second_answer = sse(&[
        json!({"type":"response.created","response":{"id":"resp-c2","status":"in_progress"}}),
        message_item(0, "final_answer"),
        text_delta(0, "好"),
        terminal_usage_id(
            "completed",
            vec![output_message("好。", "final_answer")],
            200,
            "resp-c2",
        ),
    ]);
    let mut server = ScriptedServer::serve(
        "/v1/responses",
        vec![sample_turn_script(95_000), second_answer],
    );
    let model = build(&fixture, server.endpoint());
    model.context().lock().unwrap().configure_model(
        "fixture".into(),
        crate::context::request_budget::BudgetConfig {
            context_window: 410000,
            max_input_tokens: 400000,
            max_output_tokens: 10000,
        },
        true,
        None,
    );
    struct FillerTool(String);
    impl crate::tool::Tool for FillerTool {
        fn name(&self) -> &str {
            "file_read"
        }
        fn description(&self) -> &str {
            &self.0
        }
        fn parameters(&self) -> Vec<crate::tool::ToolParameter> {
            Vec::new()
        }
        fn execute<'a>(&'a self, _arguments: &'a str) -> crate::tool::ToolFuture<'a> {
            unreachable!("no tools execute in this test")
        }
    }
    let filler = "y".repeat(60_000);
    let tools = crate::tool::ToolRegistry::new();
    let mut tools = tools;
    tools.register(Box::new(FillerTool(filler)));
    let stop = crate::stop_gate::StopGate::new();
    let mut model = model;
    model.set_retry_schedule_for_test(vec![1], 10_000);
    // First request: pairs the calibration sample (local L1, actual 95000).
    let defs = tools.definitions();
    let prepared = model
        .prepare_response(
            &user("hi"),
            &defs,
            &mut |_| {},
            &stop,
            crate::context::Origin::UserInput,
        )
        .unwrap();
    model
        .dispatch(prepared, &mut |_| {}, &stop)
        .await
        .expect("the first request completes");
    let session_dir = fixture
        .paths
        .session_dir(fixture.host.project(), fixture.host.session_id());
    let context_json: Value = serde_json::from_str(
        &crate::context::ContextState::load(&session_dir.join("context.json"))
            .unwrap()
            .persisted_projection_text()
            .unwrap(),
    )
    .unwrap();
    let (l1, a1) = persisted_first_pair(&context_json);
    assert_eq!(a1, 95_000, "the scripted usage persisted");

    // Second preview: big input, calibrated. CompressionRequired fires
    // with occupancy > 0.9; the request stays ordinary and allowed.
    let big = "x".repeat(190_000);
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let events_writer = events.clone();
    let mut on_progress =
        move |progress: ModelProgress| events_writer.lock().unwrap().push(progress);
    let prepared = model
        .prepare_response(
            &user(&big),
            &defs,
            &mut on_progress,
            &stop,
            crate::context::Origin::UserInput,
        )
        .expect("the high-zone ordinary request is prepared, not blocked");
    drop(on_progress);
    let events = events.lock().unwrap().clone();
    {
        let rt = model.context().lock().unwrap().snapshot_state();
        let _ = rt;
    }
    let occupancy = events
        .iter()
        .find_map(|event| match event {
            ModelProgress::CompressionRequired { occupancy } => Some(*occupancy),
            _ => None,
        })
        .expect("the high zone reports CompressionRequired");
    assert!(occupancy > 0.9, "the zone really is high: {occupancy}");
    // The persisted manifest of the second send is ordinary, allowed, high.
    // Dispatch is not needed for the budget facts — but sending proves the
    // ordinary request really goes out in the high zone: with no scripted
    // second response the send fails AFTER the request was dispatched.
    model
        .dispatch(prepared, &mut |_| {}, &stop)
        .await
        .expect("the high-zone ordinary request goes out and completes");
    let observed = server.join();
    assert_eq!(observed.captured.len(), 2, "both requests went out");
    let second_names = tool_names(&observed.captured[1]);
    assert!(
        second_names.contains(&"file_read".to_string()),
        "the second request is ordinary — the full tool surface: {second_names:?}"
    );
    let context_json: Value = serde_json::from_str(
        &crate::context::ContextState::load(&session_dir.join("context.json"))
            .unwrap()
            .persisted_projection_text()
            .unwrap(),
    )
    .unwrap();
    let manifest = &context_json["last_sent_request_manifest"];
    assert_eq!(
        manifest["budget"]["zone"].as_str(),
        Some("high"),
        "{manifest}"
    );
    assert_eq!(
        manifest["budget"]["allowed"].as_bool(),
        Some(true),
        "{manifest}"
    );
    assert_eq!(manifest["maintenance"].as_bool(), Some(false), "{manifest}");
    // The estimate is exactly the sample-ratio scaling of the local input.
    let l2 = manifest["total_estimate"]
        .as_u64()
        .expect("the frozen local estimate");
    let expected = u64::try_from((u128::from(l2) * u128::from(a1)).div_ceil(u128::from(l1)))
        .expect("the scaled estimate fits");
    assert_eq!(
        manifest["budget"]["estimate"].as_u64(),
        Some(expected),
        "sample-ratio measurement: ceil({l2} × {a1} / {l1}) = {expected}, manifest {manifest}"
    );
    // And it is NOT the 35% protocol default.
    let default = u64::try_from(u128::from(l2) * 35u128.div_ceil(100).max(1)).unwrap_or(0);
    let default35 = (u128::from(l2) * 35).div_ceil(100) as u64;
    let _ = default;
    assert_ne!(
        manifest["budget"]["estimate"].as_u64(),
        Some(default35),
        "not the uncalibrated default"
    );
}
