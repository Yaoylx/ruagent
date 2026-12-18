//! T5 production-chain tests for the Anthropic backend's bounded retry
//! (plan model-retry-1128 §8-T5): real SSE parsing, real dispatch and the
//! real commit against scripted loopback servers — never a mock. Mirrors
//! `responses_tests.rs` infrastructure, trimmed to the Anthropic wire.

use crate::context::exchange::{Message, MessageContent, Role};
use crate::host::test_host_fixture;
use crate::model::{AnthropicMessagesModel, Model, ModelProgress};
use serde_json::{Value, json};
use std::time::Duration;

use super::test_server::ScriptedServer;

fn sse(events: &[Value]) -> String {
    let mut wire = String::new();
    for event in events {
        wire.push_str(&format!("data: {event}\r\n\r\n"));
    }
    wire
}

fn message_start() -> Value {
    json!({"type":"message_start","message":{"id":"msg-t","type":"message","role":"assistant",
        "content":[],"model":"first","stop_reason":null,"stop_sequence":null,
        "usage":{"input_tokens":11,"output_tokens":1}}})
}

fn completed_text(text: &str) -> Vec<Value> {
    vec![
        message_start(),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}),
        json!({"type":"message_stop"}),
    ]
}

fn truncated_text() -> Vec<Value> {
    // Opens a text block and closes the connection without any stop —
    // EOF before message_stop.
    vec![
        message_start(),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hal"}}),
    ]
}

fn error_event(kind: &str) -> Vec<Value> {
    vec![
        message_start(),
        json!({"type":"error","error":{"type":kind,"message":"boom"}}),
    ]
}

fn user(text: &str) -> Vec<Message> {
    vec![Message {
        role: Role::User,
        content: MessageContent::Text(text.to_owned()),
    }]
}

fn build(fixture: &crate::host::TestFixture, endpoint: &str) -> AnthropicMessagesModel {
    AnthropicMessagesModel::new(
        endpoint.to_owned(),
        "fixture-key".into(),
        "first".into(),
        100_000,
        10_000,
        None,
        Duration::from_secs(30),
        fixture.host.context().clone(),
    )
    .unwrap()
}

fn retry_count(events: &[ModelProgress]) -> usize {
    events
        .iter()
        .filter(|event| matches!(event, ModelProgress::RetryScheduled { .. }))
        .count()
}

async fn dispatch_with(
    model: &mut AnthropicMessagesModel,
) -> (
    Result<crate::model::ModelOutput, crate::model::ModelError>,
    Vec<ModelProgress>,
) {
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
    (result, progress)
}

/// T5a: an `overloaded_error` SSE error event retried; EOF before
/// `message_stop` retried; `invalid_request_error` and corrupted SSE JSON
/// never retried.
#[tokio::test]
async fn t5_overloaded_error_event_retries() {
    let fixture = test_host_fixture();
    let mut server = ScriptedServer::serve(
        "/v1/messages",
        vec![
            sse(&error_event("overloaded_error")),
            sse(&completed_text("recovered")),
        ],
    );
    let mut model = build(&fixture, &server.endpoint());
    model.set_retry_schedule_for_test(vec![5], 10_000);
    let (result, progress) = dispatch_with(&mut model).await;
    server.join();
    assert!(result.is_ok(), "overloaded retries: {:?}", result.err());
    assert_eq!(retry_count(&progress), 1);
    assert_eq!(server.captured().len(), 2);
    assert_eq!(
        server.captured()[0],
        server.captured()[1],
        "byte-identical resend"
    );
}

#[tokio::test]
async fn t5_eof_before_message_stop_retries() {
    let fixture = test_host_fixture();
    let mut server = ScriptedServer::serve(
        "/v1/messages",
        vec![sse(&truncated_text()), sse(&completed_text("recovered"))],
    );
    let mut model = build(&fixture, &server.endpoint());
    model.set_retry_schedule_for_test(vec![5], 10_000);
    let (result, progress) = dispatch_with(&mut model).await;
    server.join();
    assert!(result.is_ok(), "eof retries: {:?}", result.err());
    assert_eq!(retry_count(&progress), 1);
    assert_eq!(server.captured().len(), 2);
}

#[tokio::test]
async fn t5_invalid_request_error_never_retries() {
    let fixture = test_host_fixture();
    let mut server = ScriptedServer::serve(
        "/v1/messages",
        vec![sse(&error_event("invalid_request_error"))],
    );
    let mut model = build(&fixture, &server.endpoint());
    model.set_retry_schedule_for_test(vec![5], 10_000);
    let (result, progress) = dispatch_with(&mut model).await;
    server.join();
    assert!(result.is_err());
    assert_eq!(
        retry_count(&progress),
        0,
        "permanent stream errors never retry"
    );
    assert_eq!(server.captured().len(), 1);
}

#[tokio::test]
async fn t5_corrupted_sse_json_never_retries() {
    let fixture = test_host_fixture();
    // A syntactically broken event payload: a protocol violation, not a
    // transient failure — one connection, no retry.
    let mut server =
        ScriptedServer::serve("/v1/messages", vec![String::from("data: {broken\r\n\r\n")]);
    let mut model = build(&fixture, &server.endpoint());
    model.set_retry_schedule_for_test(vec![5], 10_000);
    let (result, progress) = dispatch_with(&mut model).await;
    server.join();
    assert!(result.is_err());
    assert_eq!(retry_count(&progress), 0, "protocol violations never retry");
    assert_eq!(server.captured().len(), 1);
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

/// Explicit structured permanence dominates the status: a 429 with a
/// billing error type, a 429 with `insufficient_quota` in `error.code`,
/// a 503 with `authentication_error`, and a 503 billing error never
/// retry — none of them burns the budget on a request that cannot
/// succeed.
#[tokio::test]
async fn anthropic_permanent_http_types_never_retry() {
    for (label, status, body) in [
        (
            "429 billing_error type",
            "429 Too Many Requests",
            "{\"type\":\"error\",\"error\":{\"type\":\"billing_error\",\"message\":\"balance\"}}",
        ),
        (
            "429 insufficient_quota code",
            "429 Too Many Requests",
            "{\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"code\":\"insufficient_quota\",\"message\":\"quota\"}}",
        ),
        (
            "503 authentication_error",
            "503 Service Unavailable",
            "{\"type\":\"error\",\"error\":{\"type\":\"authentication_error\",\"message\":\"key\"}}",
        ),
        (
            "503 invalid_request_error",
            "503 Service Unavailable",
            "{\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"param\"}}",
        ),
    ] {
        let fixture = test_host_fixture();
        let mut server =
            ScriptedServer::serve("/v1/messages", vec![http_error(status, body, None)]);
        let mut model = build(&fixture, &server.endpoint());
        model.set_retry_schedule_for_test(vec![5], 10_000);
        let (result, progress) = dispatch_with(&mut model).await;
        server.join();
        assert!(result.is_err(), "{label}");
        assert_eq!(retry_count(&progress), 0, "{label} must not retry");
        assert_eq!(server.captured().len(), 1, "{label}");
        assert_eq!(server.extra_connections(), 0, "{label}");
    }
}

/// The plain transient shapes still retry: a bare 429 rate limit with
/// the Retry-After hint, and a 529 overload.
#[tokio::test]
async fn anthropic_transient_http_statuses_retry() {
    for (label, status, body, hint) in [
        (
            "429 rate_limit_error",
            "429 Too Many Requests",
            "{\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"slow down\"}}",
            Some("1"),
        ),
        (
            "529 overloaded_error",
            "529 Overloaded",
            "{\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"busy\"}}",
            None,
        ),
    ] {
        let fixture = test_host_fixture();
        let mut server = ScriptedServer::serve(
            "/v1/messages",
            vec![
                http_error(status, body, hint),
                sse(&completed_text("recovered")),
            ],
        );
        let mut model = build(&fixture, &server.endpoint());
        model.set_retry_schedule_for_test(vec![5], 10_000);
        let (result, progress) = dispatch_with(&mut model).await;
        server.join();
        assert!(result.is_ok(), "{label}: {:?}", result.err());
        assert_eq!(retry_count(&progress), 1, "{label}");
        assert_eq!(server.captured().len(), 2, "{label}");
    }
}

/// The reviewer's exact case: a rate_limit_error envelope whose nested
/// `error.code` is insufficient_quota — permanence dominates the
/// error_kind retry table, so zero retries.
#[tokio::test]
async fn rate_limit_envelope_with_quota_code_never_retries() {
    let fixture = test_host_fixture();
    let event = json!({"type":"error","error":{"type":"rate_limit_error","code":"insufficient_quota","message":"quota"}});
    let mut server = ScriptedServer::serve("/v1/messages", vec![sse(&[event])]);
    let mut model = build(&fixture, &server.endpoint());
    model.set_retry_schedule_for_test(vec![5], 10_000);
    let (result, progress) = dispatch_with(&mut model).await;
    server.join();
    assert!(result.is_err());
    assert_eq!(
        retry_count(&progress),
        0,
        "quota inside a retryable envelope never retries"
    );
    assert_eq!(server.captured().len(), 1);
}

/// An overloaded_error envelope with an authentication_error type nested:
/// permanence dominates — no retry.
#[tokio::test]
async fn overloaded_envelope_with_auth_type_never_retries() {
    let fixture = test_host_fixture();
    let event = json!({"type":"error","error":{"type":"overloaded_error","code":"authentication_error","message":"key"}});
    let mut server = ScriptedServer::serve("/v1/messages", vec![sse(&[event])]);
    let mut model = build(&fixture, &server.endpoint());
    model.set_retry_schedule_for_test(vec![5], 10_000);
    let (result, progress) = dispatch_with(&mut model).await;
    server.join();
    assert!(result.is_err());
    assert_eq!(retry_count(&progress), 0);
    assert_eq!(server.captured().len(), 1);
}

#[tokio::test]
async fn runtime_names_the_workspace_root() {
    let fixture = test_host_fixture();
    let mut server = ScriptedServer::serve("/v1/messages", vec![sse(&completed_text("ok"))]);
    let mut model = build(&fixture, server.endpoint());
    let (result, _) = dispatch_with(&mut model).await;
    assert!(result.is_ok());
    let body = String::from_utf8(server.captured().remove(0)).unwrap();
    let expected = format!("Workspace: {}", fixture.host.project().root.display());
    assert!(
        body.contains(&expected),
        "runtime tail must name the workspace root: {body}"
    );
}

// ── Switch-back regression: real loopback capture of the first and
// second requests after returning to Anthropic (review P2). The send
// path must strip the pre-switch thinking from the wire without
// rewriting the persisted history; the prediction must strip it in the
// ordinary AND in the waiting-for-tools state. If the send-side strip
// ever loses its `foreign_cutoff` (src/model/anthropic.rs), the stale
// blocks reappear in the captured bytes and in the prediction wire and
// every byte-exact assertion below fails.

/// A completed Anthropic assistant turn in one SSE script: thinking
/// (with signature), a file_read tool_use, stop_reason tool_use.
fn completed_thinking_tool_use(thinking: &str, signature: &str, call_id: &str) -> Vec<Value> {
    vec![
        message_start(),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":thinking}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":signature}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":call_id,"name":"file_read","input":{}}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"a.txt\"}"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}),
        json!({"type":"message_stop"}),
    ]
}

/// All assistant-side thinking/redacted_thinking blocks of one wire
/// `messages` array: `(type, signature-or-data)` pairs.
fn wire_thinking_blocks(messages: &[Value]) -> Vec<(String, String)> {
    messages
        .iter()
        .filter(|entry| entry["role"] == "assistant")
        .flat_map(|entry| entry["content"].as_array().into_iter().flatten())
        .filter(|block| block["type"] == "thinking" || block["type"] == "redacted_thinking")
        .map(|block| {
            (
                block["type"].as_str().unwrap_or("?").to_owned(),
                block["signature"]
                    .as_str()
                    .or_else(|| block["data"].as_str())
                    .unwrap_or("")
                    .to_owned(),
            )
        })
        .collect()
}

/// The prediction wire assembled by the production forecast for the
/// current state, plus the production prediction status: `ensure_context_prediction`
/// runs the real assembly path (same strip inputs as the send);
/// `test_prediction_wire` is its test-only readout, including the waiting
/// state where no preview manifest exists. The status distinguishes a
/// fresh ordinary forecast (`ready`) from a waiting-for-tools one —
/// both strip identically, so thinking-only assertions cannot tell them
/// apart.
fn prediction_wire_and_status(context: &crate::context::SharedContext) -> (Value, String) {
    let mut runtime = context.lock().unwrap();
    runtime.ensure_context_prediction().unwrap();
    let wire = runtime
        .test_prediction_wire()
        .map(|(wire, _)| wire.clone())
        .expect("an anthropic prediction always assembles a wire");
    let status = runtime.context_status().prediction_status;
    (wire, status)
}

fn predicted_thinking_blocks(wire: &Value) -> Vec<(String, String)> {
    wire["messages"]
        .as_array()
        .map(|messages| wire_thinking_blocks(messages))
        .unwrap_or_default()
}

#[tokio::test]
async fn switch_back_strips_foreign_thinking_on_wire_but_keeps_history() {
    for mode in [
        crate::config::ThinkingMode::Enabled,
        crate::config::ThinkingMode::Adaptive,
    ] {
        let fixture = test_host_fixture();
        // First dispatch: thinking + tool_use (unpaired at capture time).
        // Second dispatch: a plain final answer.
        let mut server = ScriptedServer::serve(
            "/v1/messages",
            vec![
                sse(&completed_thinking_tool_use(
                    "new plan", "sig-new", "call-1",
                )),
                sse(&completed_text("second reply")),
            ],
        );
        let shared = fixture.host.context().clone();
        let mut model = AnthropicMessagesModel::new(
            server.endpoint().into(),
            "fixture-key".into(),
            "first".into(),
            100_000,
            10_000,
            Some(4000),
            Duration::from_secs(30),
            shared.clone(),
        )
        .unwrap();
        model.set_options(None, Some(mode));

        // Pre-switch history, assembled through the production parsers:
        // user, an Anthropic answer carrying BOTH a signed thinking block
        // and a native redacted_thinking block plus visible text; then a
        // user turn answered by the OTHER protocol (openai_responses
        // provenance) — the foreign output line; then the open input of
        // the switched-back conversation.
        let old: crate::model::wire::anthropic::MessagesResponse = serde_json::from_value(json!({
            "id":"old","role":"assistant","stop_reason":"end_turn","content":[
                {"type":"thinking","thinking":"old-thought","signature":"sig-old"},
                {"type":"redacted_thinking","data":"data-old-redacted"},
                {"type":"text","text":"first answer"}]}))
        .unwrap();
        let mut history =
            crate::context::exchange::canonical_from_messages(&user("first question"), 0).unwrap();
        history.extend(old.model_response().unwrap().1);
        history.extend(
            crate::context::exchange::canonical_from_messages(&user("second question"), 0).unwrap(),
        );
        history.extend(
            crate::model::wire::responses::context_messages_from_responses_items(
                0,
                &[json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"foreign answer"}]})],
            )
            .unwrap(),
        );
        shared.lock().unwrap().append_and_persist(&history).unwrap();
        assert!(
            shared.lock().unwrap().foreign_thinking_cutoff().is_some(),
            "{mode:?}: the foreign output sets the line"
        );
        model.preview(&[]).unwrap();

        // ── First real request after the switch. Its body is asserted
        // after BOTH dispatches joined — reading captures mid-script
        // races the service thread's own bookkeeping.
        let (result, _) = dispatch_with(&mut model).await;
        result.unwrap_or_else(|error| panic!("{mode:?}: first dispatch: {error}"));
        // 2: the persisted history was never rewritten — the original
        // signature and redacted data are intact in the context records.
        {
            let runtime = shared.lock().unwrap();
            let state = runtime.snapshot_state();
            let payloads: Vec<&Value> = state
                .messages()
                .iter()
                .flat_map(|record| record.blocks.iter())
                .filter_map(|block| match block {
                    crate::context::CanonicalBlock::Opaque { payload, .. } => Some(payload),
                    _ => None,
                })
                .collect();
            assert!(
                payloads.iter().any(|p| p["signature"] == "sig-old"),
                "{mode:?}: history keeps the original signature"
            );
            assert!(
                payloads.iter().any(|p| p["data"] == "data-old-redacted"),
                "{mode:?}: history keeps the original redacted data"
            );
        }

        // 4a: the WAITING prediction (tool_use response committed, result
        // not yet appended) also strips the old blocks. The prediction
        // runs the real assembly — this is the wire a send would carry.
        let (waiting_wire, waiting_status) = prediction_wire_and_status(&shared);
        assert_eq!(
            waiting_status, "waiting_for_tool_results",
            "{mode:?}: the unpaired tool_use makes the prediction a waiting one"
        );
        // Shape proof this is really the waiting projection: the
        // unpaired tool_use is present WITHOUT its result.
        {
            let blocks: Vec<&Value> = waiting_wire["messages"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|m| m["content"].as_array().into_iter().flatten())
                .collect();
            assert!(
                blocks
                    .iter()
                    .any(|b| b["type"] == "tool_use" && b["id"] == "call-1"),
                "{mode:?}: the waiting prediction carries the unpaired call"
            );
            assert!(
                !blocks.iter().any(|b| b["type"] == "tool_result"),
                "{mode:?}: the waiting prediction carries no result yet"
            );
        }
        let waiting_thinking = predicted_thinking_blocks(&waiting_wire);
        assert!(
            !waiting_thinking
                .iter()
                .any(|(_, id)| id == "sig-old" || id == "data-old-redacted"),
            "{mode:?}: the waiting prediction strips pre-switch thinking: {waiting_thinking:?}"
        );
        // …and the fresh same-turn thinking of the unpaired response is
        // already in it (it is newer than the foreign line).
        assert!(
            waiting_thinking.iter().any(|(_, id)| id == "sig-new"),
            "{mode:?}: the waiting prediction keeps the new same-turn thinking: {waiting_thinking:?}"
        );

        // The agent loop now pairs the call: commit the real tool result
        // through the production input path.
        model
            .append_tool_result(&crate::context::exchange::ToolResult {
                call_id: "call-1".into(),
                output: "file contents".into(),
                is_error: false,
            })
            .unwrap();

        // 4b: with every result back, the ORDINARY prediction strips the
        // same old blocks. The status and the paired result prove this is
        // a freshly computed ordinary forecast, never the stale waiting
        // snapshot — both strip identically, so thinking-only assertions
        // could pass on either.
        let (ordinary_wire, ordinary_status) = prediction_wire_and_status(&shared);
        assert_eq!(
            ordinary_status, "ready",
            "{mode:?}: the paired turn re-forecasts as an ordinary ready prediction"
        );
        assert!(
            ordinary_wire["messages"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|m| m["content"].as_array().into_iter().flatten())
                .any(|b| b["type"] == "tool_result" && b["tool_use_id"] == "call-1"),
            "{mode:?}: the ordinary prediction carries the paired tool_result"
        );
        let ordinary_thinking = predicted_thinking_blocks(&ordinary_wire);
        assert!(
            !ordinary_thinking
                .iter()
                .any(|(_, id)| id == "sig-old" || id == "data-old-redacted"),
            "{mode:?}: the ordinary prediction strips pre-switch thinking: {ordinary_thinking:?}"
        );
        assert!(
            ordinary_thinking.iter().any(|(_, id)| id == "sig-new"),
            "{mode:?}: the ordinary prediction keeps the new thinking: {ordinary_thinking:?}"
        );

        // 3: the NEXT real request — the new turn closed by its paired
        // tool_result — carries the post-switch thinking, the tool_use
        // and its paired result intact.
        let mut progress: Vec<ModelProgress> = Vec::new();
        let prepared = model
            .prepare_response(
                &user("and then"),
                &[],
                &mut |_| {},
                &crate::stop_gate::StopGate::new(),
                crate::context::Origin::UserInput,
            )
            .unwrap_or_else(|error| panic!("{mode:?}: second prepare: {error}"));
        let result = model
            .dispatch(
                prepared,
                &mut |event| progress.push(event),
                &crate::stop_gate::StopGate::new(),
            )
            .await;
        result.unwrap_or_else(|error| panic!("{mode:?}: second dispatch: {error}"));
        // Both sends complete: join once, then read the two bodies in
        // arrival order — no mid-script capture race.
        server.join();
        let captured = server.captured();
        assert_eq!(captured.len(), 2, "{mode:?}: exactly two sends");
        assert_eq!(server.extra_connections(), 0, "{mode:?}: no retry");

        // 1a/1b: the FIRST request — zero pre-switch thinking blocks on
        // the wire in both modes, the stripped record's text intact.
        let first: Value = serde_json::from_slice(&captured[0]).unwrap();
        let first_messages = first["messages"].as_array().unwrap();
        let first_thinking = wire_thinking_blocks(first_messages);
        assert!(
            !first_thinking.iter().any(|(_, id)| id == "sig-old"),
            "{mode:?}: the signed pre-switch thinking must not reach the wire: {first_thinking:?}"
        );
        assert!(
            !first_thinking
                .iter()
                .any(|(_, id)| id == "data-old-redacted"),
            "{mode:?}: the redacted pre-switch thinking must not reach the wire: {first_thinking:?}"
        );
        assert!(
            first_thinking.is_empty(),
            "{mode:?}: nothing else exists before the new answer commits: {first_thinking:?}"
        );
        assert!(
            first_messages
                .iter()
                .flat_map(|m| m["content"].as_array().into_iter().flatten())
                .any(|block| block["text"] == "first answer"),
            "{mode:?}: the stripped record's text stays on the wire"
        );

        // 3: the SECOND request — the post-switch thinking, the tool_use
        // and its paired result intact, still nothing pre-switch.
        let second: Value = serde_json::from_slice(&captured[1]).unwrap();
        let second_messages = second["messages"].as_array().unwrap();
        let second_thinking = wire_thinking_blocks(second_messages);
        assert!(
            !second_thinking
                .iter()
                .any(|(_, id)| id == "sig-old" || id == "data-old-redacted"),
            "{mode:?}: the second request still carries no pre-switch thinking: {second_thinking:?}"
        );
        assert!(
            second_thinking.iter().any(|(_, id)| id == "sig-new"),
            "{mode:?}: the post-switch thinking survives into the next request: {second_thinking:?}"
        );
        let blocks: Vec<&Value> = second_messages
            .iter()
            .flat_map(|m| m["content"].as_array().into_iter().flatten())
            .collect();
        assert!(
            blocks
                .iter()
                .any(|b| b["type"] == "tool_use" && b["id"] == "call-1"),
            "{mode:?}: the tool_use call survives"
        );
        assert!(
            blocks
                .iter()
                .any(|b| b["type"] == "tool_result" && b["tool_use_id"] == "call-1"),
            "{mode:?}: the paired tool_result survives"
        );
    }
}
