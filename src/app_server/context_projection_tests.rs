//! In-process RPC coverage of `context/projection` and
//! `context/projectionItems`: the real `Server`/`Connection`/`serve_conn`
//! wire of this build (same argument as context_pressure_tests — only an
//! in-process server is guaranteed to BE this build). The session's
//! context is written through the production `ContextRuntime`, the
//! compression committed by the real `compress_ranges`, and the answers
//! asserted at the JSON level: kind tags, camelCase fields, explicit
//! nulls, stale revisions, parameter errors and the remote whitelist.
//! One test, one fixture, one ordered request sequence — nothing waits
//! on anything.

use super::connection::{self, Transport};
use crate::context::transaction::{RangeSpec, receipt_value};
use crate::context::{
    CanonicalBlock, ContextMessage, ContextRole, MessageId, Origin, runtime::ContextRuntime,
};
use crate::protocol;
use serde_json::{Value, json};
use std::time::Duration;

struct Rpc {
    frames: Option<tokio::sync::mpsc::Sender<super::stdio::Frame>>,
    outbound: tokio::sync::mpsc::Receiver<Vec<u8>>,
    serving: Option<tokio::task::JoinHandle<Vec<String>>>,
    seq: u64,
    notifications: Vec<Value>,
}

const REQUEST_DEADLINE: Duration = Duration::from_secs(20);
const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(10);

impl Rpc {
    async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.seq += 1;
        let id = self.seq;
        let line =
            serde_json::to_vec(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
                .map_err(|e| e.to_string())?;
        let deadline = tokio::time::Instant::now() + REQUEST_DEADLINE;
        tokio::time::timeout_at(
            deadline,
            self.frames
                .as_ref()
                .ok_or("app-server connection closed")?
                .send(super::stdio::Frame::Line(line)),
        )
        .await
        .map_err(|_| format!("RPC timeout sending: {method}"))?
        .map_err(|_| "app-server connection closed".to_owned())?;
        loop {
            let line = tokio::time::timeout_at(deadline, self.outbound.recv())
                .await
                .map_err(|_| format!("RPC timeout: {method}"))?
                .ok_or("unexpected EOF")?;
            let value: Value = serde_json::from_slice(&line).map_err(|e| e.to_string())?;
            if value.get("method").is_some() {
                self.notifications.push(value);
                continue;
            }
            if value["id"] == id {
                if let Some(error) = value.get("error") {
                    return Err(format!("{method}: {error}"));
                }
                return value
                    .get("result")
                    .cloned()
                    .ok_or_else(|| "missing result".into());
            }
        }
    }

    /// The exact error frame of a failing request — the assertions need
    /// codes and shapes, not rendered strings.
    async fn request_error(&mut self, method: &str, params: Value) -> Value {
        self.seq += 1;
        let id = self.seq;
        let line =
            serde_json::to_vec(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
                .unwrap();
        self.frames
            .as_ref()
            .unwrap()
            .send(super::stdio::Frame::Line(line))
            .await
            .unwrap();
        loop {
            let line = tokio::time::timeout(REQUEST_DEADLINE, self.outbound.recv())
                .await
                .expect("RPC timeout")
                .expect("unexpected EOF");
            let value: Value = serde_json::from_slice(&line).unwrap();
            if value.get("method").is_some() {
                self.notifications.push(value);
                continue;
            }
            if value["id"] == id {
                return value["error"].clone();
            }
        }
    }

    async fn close_process(&mut self) -> Result<(), String> {
        drop(self.frames.take());
        let mut serving = self
            .serving
            .take()
            .ok_or_else(|| "app-server already closed".to_owned())?;
        match tokio::time::timeout(SHUTDOWN_DEADLINE, &mut serving).await {
            Ok(Ok(failures)) if failures.is_empty() => Ok(()),
            Ok(Ok(failures)) => Err(format!("app-server session close failures: {failures:?}")),
            Ok(Err(error)) => Err(format!("app-server task failed: {error}")),
            Err(_) => {
                serving.abort();
                let _ = serving.await;
                Err("app-server did not finish session teardown".into())
            }
        }
    }
}

fn msg(origin: Origin, role: ContextRole, blocks: Vec<CanonicalBlock>) -> ContextMessage {
    ContextMessage {
        origin,
        id: MessageId::new(0),
        role,
        blocks,
        provenance: None,
        raw_payload: None,
        metadata: Default::default(),
    }
}

fn assistant(blocks: Vec<CanonicalBlock>) -> ContextMessage {
    msg(Origin::ModelOutput, ContextRole::Assistant, blocks)
}

fn tool_result(call_id: &str, content: Value) -> ContextMessage {
    msg(
        Origin::ToolOutput,
        ContextRole::Tool,
        vec![CanonicalBlock::ToolResult {
            call_id: call_id.into(),
            content,
            is_error: None,
        }],
    )
}

fn tool_call(name: &str, call_id: &str, input: Value) -> CanonicalBlock {
    CanonicalBlock::ToolUse {
        name: name.into(),
        call_id: call_id.into(),
        input,
    }
}

/// A tool message whose content is more than its results — the legal
/// mixed shape (result plus its own thinking) the lone-result fallback
/// must never discard.
fn mixed_tool_message(blocks: Vec<CanonicalBlock>) -> ContextMessage {
    msg(Origin::ToolOutput, ContextRole::Tool, blocks)
}

fn result_block(call_id: &str, content: Value) -> CanonicalBlock {
    CanonicalBlock::ToolResult {
        call_id: call_id.into(),
        content,
        is_error: None,
    }
}

fn thinking_block(text: &str) -> CanonicalBlock {
    CanonicalBlock::Opaque {
        kind: "thinking".into(),
        payload: json!({"thinking": text}),
    }
}

fn spec(start: &str, end: &str) -> RangeSpec {
    RangeSpec {
        start_ref: start.into(),
        end_ref: end.into(),
        topic: "压缩块".into(),
        state: vec!["事实".into()],
        decisions: vec![],
        constraints: vec![],
        refs: vec![],
    }
}

/// Writes the fixture history through the real runtime: m1 user, m2..m3
/// an exchange compressed by a REAL `compress_ranges` commit (the cc1
/// call at m4, its receipt result at m5), m6 the last user message, then
/// m7..m10 the tool traffic of every constructible lone-result fallback
/// shape. Returns the snapshot taken BEFORE the compress call — the
/// undo-restore test puts it back afterwards.
fn write_history(runtime: &mut ContextRuntime) -> crate::context::ContextState {
    let input = crate::context::exchange::canonical_from_messages(
        &[crate::context::exchange::Message {
            role: crate::context::exchange::Role::User,
            content: crate::context::exchange::MessageContent::Text("整理导出功能".into()),
        }],
        0,
    )
    .unwrap();
    runtime.append_input_and_prepare(&input).unwrap();
    runtime
        .append_output(
            &[assistant(vec![CanonicalBlock::Text {
                text: "先读实现".into(),
            }])],
            None,
        )
        .unwrap();
    runtime
        .append_output(
            &[assistant(vec![CanonicalBlock::Text {
                text: "读完了".into(),
            }])],
            None,
        )
        .unwrap();
    // The snapshot the undo test restores: before the whole compression
    // era, so the post-restore append reuses message id 4 for DIFFERENT
    // content — the exact reuse shape undo produces.
    let before_compress = runtime.snapshot_state();
    // The compress call of the same shape production persists, then the
    // real commit, then its receipt as the tool result.
    runtime
        .append_output(&[assistant(vec![CanonicalBlock::ToolUse {
            name: "compress_context".into(),
            call_id: "cc1".into(),
            input: json!({"ranges":[{"start_ref":"m00002","end_ref":"m00003","topic":"压缩块","state":["事实"]}]}),
        }])], None)
        .unwrap();
    let committed = runtime
        .compress_ranges(&[spec("m00002", "m00003")])
        .unwrap();
    let receipt = serde_json::to_string(&receipt_value(&committed)).unwrap();
    runtime
        .append_output(&[tool_result("cc1", json!(receipt))], None)
        .unwrap();
    let input = crate::context::exchange::canonical_from_messages(
        &[crate::context::exchange::Message {
            role: crate::context::exchange::Role::User,
            content: crate::context::exchange::MessageContent::Text("最后确认".into()),
        }],
        0,
    )
    .unwrap();
    runtime.append_input_and_prepare(&input).unwrap();
    // Tool traffic after the compression era, exercising every
    // lone-result fallback shape through the real wire:
    //   m7  the assistant batch call (read_d answered, read_p never)
    //   m8  a PURE paired result message — the true fallback candidate
    //   m9  a result message that also carries its own thinking
    //   m10 two distinct results inside one message
    // (A result whose call exists nowhere cannot be persisted at all —
    // validate_structure rejects it — so that shape is untestable here.)
    runtime
        .append_output(
            &[assistant(vec![
                tool_call("file_read", "read_d", json!({"path": "a.rs"})),
                tool_call("file_read", "read_p", json!({"path": "b.rs"})),
                tool_call("file_read", "read_a", json!({"path": "c.rs"})),
                tool_call("file_read", "read_x", json!({"path": "d.rs"})),
                tool_call("file_read", "read_y", json!({"path": "e.rs"})),
            ])],
            None,
        )
        .unwrap();
    runtime
        .append_output(&[tool_result("read_d", json!("d data"))], None)
        .unwrap();
    runtime
        .append_output(
            &[mixed_tool_message(vec![
                result_block("read_a", json!("a data")),
                thinking_block("让我先想想结果的含义"),
            ])],
            None,
        )
        .unwrap();
    runtime
        .append_output(
            &[mixed_tool_message(vec![
                result_block("read_x", json!("x data")),
                result_block("read_y", json!("y data")),
            ])],
            None,
        )
        .unwrap();
    before_compress
}

#[tokio::test]
async fn in_process_rpc_projection_items_stale_and_wire_shapes() {
    let fixture = crate::host::test_host_fixture();
    let snapshot;
    {
        let mut runtime = fixture.host.context().lock().unwrap();
        snapshot = write_history(&mut runtime);
    }
    let server = std::sync::Arc::new(super::server::Server::new(fixture.paths.clone()));
    let hosted = server.insert(fixture.host.clone());
    hosted.mark_ready();
    let project_key = fixture.host.project().key.clone();
    let session_id = fixture.host.session_id().to_owned();

    let (frames, serving_frames) = tokio::sync::mpsc::channel(64);
    let (outbound, outbound_rx) = tokio::sync::mpsc::channel(super::stdio::OUTBOUND_CAPACITY);
    let connection = connection::Connection::new(server.clone(), Transport::Stdio, outbound);
    let serving = tokio::spawn(connection::serve_conn(connection, serving_frames));
    let mut rpc = Rpc {
        frames: Some(frames),
        outbound: outbound_rx,
        serving: Some(serving),
        seq: 0,
        notifications: vec![],
    };

    rpc.request("initialize", json!({"clientInfo":{"name":"projection-test","version":"1"},"protocolVersion":protocol::PROTOCOL_VERSION})).await.unwrap();
    rpc.request(
        "session/open",
        json!({"projectKey": project_key, "sessionId": session_id}),
    )
    .await
    .unwrap();
    rpc.request("session/attach", json!({"sessionId": session_id}))
        .await
        .unwrap();

    // The overview: pieces and blocks of the real committed compression.
    let projection = rpc
        .request("context/projection", json!({"sessionId": session_id}))
        .await
        .unwrap();
    // The revision is an opaque token (plan ruling: no fixed form),
    // non-empty and stable for one committed state.
    assert!(!projection["revision"].as_str().unwrap().is_empty());
    assert_eq!(projection["viewRevision"].as_u64(), Some(1));
    assert_eq!(projection["rawMessages"].as_u64(), Some(10));
    // Pieces: m1 uncompressed, m2..m3 compressed by b00001, m4..m6 tail.
    let pieces = projection["pieces"].as_array().unwrap();
    assert_eq!(pieces.len(), 3, "{projection}");
    assert_eq!(pieces[0]["startId"].as_u64(), Some(1));
    assert!(
        pieces[0]["blockId"].is_null(),
        "uncompressed piece carries an explicit null blockId: {}",
        pieces[0]
    );
    assert_eq!(pieces[1]["blockId"].as_str(), Some("b00001"));
    assert_eq!(pieces[1]["hasSummary"], json!(true));
    // New-protocol blocks archive everything: the piece's projection is
    // exactly the summary record — whatever its relative size (a short
    // exchange legitimately compresses to a LONGER summary).
    assert_eq!(
        pieces[1]["projectedTokens"],
        blocks0_summary_tokens(&projection)
    );
    assert!(pieces[1]["rawTokens"].as_u64().unwrap() > 0);
    assert_eq!(pieces[2]["startId"].as_u64(), Some(4));
    let blocks = projection["blocks"].as_array().unwrap();
    assert_eq!(
        blocks.len(),
        1,
        "replaced blocks never list; there is only b00001"
    );
    let commit = &blocks[0]["commit"];
    assert_eq!(commit["callId"].as_str(), Some("cc1"));
    assert_eq!(commit["callMessageId"].as_u64(), Some(4));
    assert_eq!(commit["resultMessageId"].as_u64(), Some(5));
    assert_eq!(commit["batch"].as_array().unwrap().len(), 1);
    assert_eq!(commit["batch"][0]["blockId"].as_str(), Some("b00001"));
    assert_eq!(commit["batch"][0]["active"], json!(true));
    assert_eq!(commit["directReplaced"].as_array().unwrap().len(), 0);
    let revision = projection["revision"].as_str().unwrap().to_owned();

    // A page of the tail piece: the compress call item carries the
    // omitted-input mark and the pairing, the shape is camelCase and the
    // tag is `kind`.
    let page = rpc
        .request(
            "context/projectionItems",
            json!({"sessionId": session_id, "expectedRevision": revision,
                "request": {"kind":"page","scope":{"kind":"piece","startId":4,"endId":10},"cursor":{"kind":"start"},"limit":10}}),
        )
        .await
        .unwrap();
    assert_eq!(page["kind"].as_str(), Some("page"));
    assert_eq!(page["revision"].as_str().unwrap(), revision);
    assert_eq!(page["hasBefore"], json!(false));
    assert_eq!(page["hasAfter"], json!(false));
    let items = page["items"].as_array().unwrap();
    assert_eq!(items.len(), 7);
    let call_item = &items[0];
    assert_eq!(call_item["state"]["kind"].as_str(), Some("visible"));
    assert_eq!(call_item["calls"][0]["callId"].as_str(), Some("cc1"));
    assert_eq!(call_item["calls"][0]["inputOmitted"], json!(true));
    assert_eq!(
        call_item["calls"][0]["result"]["kind"].as_str(),
        Some("returned")
    );
    assert_eq!(
        call_item["calls"][0]["result"]["messageId"].as_u64(),
        Some(5)
    );
    assert!(call_item["calls"][0]["result"]["isError"] == json!(false));
    assert_eq!(call_item["role"].as_str(), Some("assistant"));
    assert_eq!(call_item["origin"].as_str(), Some("model_output"));

    // Message detail: the compress call's rows include the ORIGINAL input
    // (never the placeholder) and the paired result preview.
    let detail = rpc
        .request(
            "context/projectionItems",
            json!({"sessionId": session_id, "expectedRevision": revision,
                "request": {"kind":"message","messageId":4}}),
        )
        .await
        .unwrap();
    assert_eq!(detail["kind"].as_str(), Some("rows"));
    assert!(detail["focusCallId"].is_null(), "explicit null: {detail}");
    let rows = detail["rows"].as_array().unwrap();
    let call_row = rows
        .iter()
        .find(|row| row["kind"].as_str() == Some("toolCall"))
        .expect("the call row");
    // The input is the model's own tool-arguments JSON (snake_case refs,
    // exactly as written) — and crucially NOT the placeholder.
    assert_eq!(
        call_row["input"]["ranges"][0]["start_ref"].as_str(),
        Some("m00002")
    );
    assert!(
        call_row["result"]["preview"]
            .as_str()
            .unwrap()
            .contains("committed")
    );

    // Call detail focuses the exact call inside its message.
    let call_detail = rpc
        .request(
            "context/projectionItems",
            json!({"sessionId": session_id, "expectedRevision": revision,
                "request": {"kind":"call","callId":"cc1"}}),
        )
        .await
        .unwrap();
    assert_eq!(call_detail["kind"].as_str(), Some("rows"));
    assert_eq!(call_detail["messageId"].as_u64(), Some(4));
    assert_eq!(call_detail["focusCallId"].as_str(), Some("cc1"));

    // ---- the lone-result fallback shapes, over the real wire ----

    // The page items of the tool piece: the batch calls pair as indexed,
    // the pending one stays pending.
    let tail = rpc
        .request(
            "context/projectionItems",
            json!({"sessionId": session_id, "expectedRevision": revision,
                "request": {"kind":"page","scope":{"kind":"piece","startId":4,"endId":10},"cursor":{"kind":"start"},"limit":20}}),
        )
        .await
        .unwrap();
    let tail_items = tail["items"].as_array().unwrap();
    let batch = tail_items
        .iter()
        .find(|item| item["messageId"].as_u64() == Some(7))
        .expect("the batch call item");
    assert_eq!(batch["calls"].as_array().unwrap().len(), 5);
    assert_eq!(
        batch["calls"][1]["result"]["kind"].as_str(),
        Some("pending"),
        "read_p never answered: {batch}"
    );
    let pure = tail_items
        .iter()
        .find(|item| item["messageId"].as_u64() == Some(8))
        .expect("the pure result item");
    assert_eq!(pure["results"].as_array().unwrap().len(), 1);
    assert_eq!(pure["results"][0]["callId"].as_str(), Some("read_d"));
    assert_eq!(pure["results"][0]["callMessageId"].as_u64(), Some(7));

    // A pure paired result expands to the CALL's rows, focused on the
    // exact call — the one case the validated hint may answer for.
    let fell_back = rpc
        .request(
            "context/projectionItems",
            json!({"sessionId": session_id, "expectedRevision": revision,
                "request": {"kind":"message","messageId":8,"fallbackCallId":"read_d"}}),
        )
        .await
        .unwrap();
    assert_eq!(fell_back["kind"].as_str(), Some("rows"));
    assert_eq!(fell_back["messageId"].as_u64(), Some(7));
    assert_eq!(fell_back["focusCallId"].as_str(), Some("read_d"));
    let rows = fell_back["rows"].as_array().unwrap();
    let focused = rows
        .iter()
        .find(|row| {
            row["kind"].as_str() == Some("toolCall") && row["callId"].as_str() == Some("read_d")
        })
        .expect("the focused call row is in the answer");
    assert_eq!(focused["input"]["path"].as_str(), Some("a.rs"));
    assert_eq!(focused["result"]["messageId"].as_u64(), Some(8));
    assert!(
        rows.iter()
            .any(|row| row["callId"].as_str() == Some("read_p")),
        "the batch's other calls come along: {rows:?}"
    );

    // Without a hint the pure result reads as its own — empty — rows:
    // the fallback is opt-in, never inferred from the item shape.
    let bare = rpc
        .request(
            "context/projectionItems",
            json!({"sessionId": session_id, "expectedRevision": revision,
                "request": {"kind":"message","messageId":8}}),
        )
        .await
        .unwrap();
    assert_eq!(bare["messageId"].as_u64(), Some(8));
    assert!(bare["focusCallId"].is_null());
    assert_eq!(bare["rows"].as_array().unwrap().len(), 0);

    // A wrong hint is never followed either.
    let wrong_hint = rpc
        .request(
            "context/projectionItems",
            json!({"sessionId": session_id, "expectedRevision": revision,
                "request": {"kind":"message","messageId":8,"fallbackCallId":"read_a"}}),
        )
        .await
        .unwrap();
    assert_eq!(wrong_hint["rows"].as_array().unwrap().len(), 0);
    assert!(wrong_hint["focusCallId"].is_null());

    // The MIXED message keeps its own content: hint or not, the answer
    // is the message's own rows — the thinking survives and no call is
    // focused. This is the audit's regression: content must never be
    // discarded by a shape guess.
    for request in [
        json!({"kind":"message","messageId":9,"fallbackCallId":"read_a"}),
        json!({"kind":"message","messageId":9}),
    ] {
        let mixed = rpc
            .request(
                "context/projectionItems",
                json!({"sessionId": session_id, "expectedRevision": revision, "request": request}),
            )
            .await
            .unwrap();
        assert_eq!(mixed["messageId"].as_u64(), Some(9), "{mixed}");
        assert!(mixed["focusCallId"].is_null(), "never focused: {mixed}");
        let rows = mixed["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "only the Opaque row: {rows:?}");
        assert_eq!(rows[0]["kind"].as_str(), Some("thinking"));
        assert_eq!(rows[0]["text"].as_str(), Some("让我先想想结果的含义"));
    }

    // A two-result message never collapses onto one call either.
    let multi = rpc
        .request(
            "context/projectionItems",
            json!({"sessionId": session_id, "expectedRevision": revision,
                "request": {"kind":"message","messageId":10,"fallbackCallId":"read_x"}}),
        )
        .await
        .unwrap();
    assert_eq!(multi["rows"].as_array().unwrap().len(), 0);
    assert!(multi["focusCallId"].is_null(), "multi-result never jumps");

    // The summary reads through the block id.
    let summary = rpc
        .request(
            "context/projectionItems",
            json!({"sessionId": session_id, "expectedRevision": revision,
                "request": {"kind":"summary","blockId":"b00001"}}),
        )
        .await
        .unwrap();
    assert_eq!(summary["kind"].as_str(), Some("summary"));
    assert_eq!(summary["topic"].as_str(), Some("压缩块"));
    assert_eq!(summary["coveredMessages"].as_u64(), Some(2));
    assert_eq!(summary["active"], json!(true));
    assert!(summary["summary"].as_str().unwrap().contains("事实"));

    // Parameter validation: bad limit, cursor outside the scope, wrong
    // piece bounds — all -32602, never a wrong page.
    for request in [
        json!({"kind":"page","scope":{"kind":"piece","startId":4,"endId":10},"cursor":{"kind":"start"},"limit":0}),
        json!({"kind":"page","scope":{"kind":"piece","startId":4,"endId":10},"cursor":{"kind":"after","id":2},"limit":5}),
        json!({"kind":"page","scope":{"kind":"piece","startId":4,"endId":6},"cursor":{"kind":"start"},"limit":5}),
        json!({"kind":"message","messageId":99}),
        json!({"kind":"call","callId":"nope"}),
        json!({"kind":"summary","blockId":"b00099"}),
    ] {
        let error = rpc
            .request_error(
                "context/projectionItems",
                json!({"sessionId": session_id, "expectedRevision": revision, "request": request}),
            )
            .await;
        assert_eq!(error["code"].as_i64(), Some(-32602), "{error}");
    }

    // A forged revision answers the recognizable stale shape.
    let stale = rpc
        .request(
            "context/projectionItems",
            json!({"sessionId": session_id, "expectedRevision": "f forged revision",
                "request": {"kind":"page","scope":{"kind":"piece","startId":4,"endId":10},"cursor":{"kind":"start"},"limit":10}}),
        )
        .await
        .unwrap();
    assert_eq!(stale["kind"].as_str(), Some("stale"));
    assert_eq!(stale["revision"].as_str().unwrap(), revision);

    // Undo the compression era for real and write a different message at
    // the reused id: the pre-restore revision is stale, the current one
    // serves the new content.
    let pre_restore_revision = revision.clone();
    {
        let mut runtime = fixture.host.context().lock().unwrap();
        runtime.restore_and_persist(&snapshot).unwrap();
        runtime
            .append_output(
                &[assistant(vec![CanonicalBlock::Text {
                    text: "撤销后重写的内容".into(),
                }])],
                None,
            )
            .unwrap();
    }
    let moved = rpc
        .request(
            "context/projectionItems",
            json!({"sessionId": session_id, "expectedRevision": pre_restore_revision,
                "request": {"kind":"summary","blockId":"b00001"}}),
        )
        .await
        .unwrap();
    assert_eq!(moved["kind"].as_str(), Some("stale"), "{moved}");
    let current_revision = moved["revision"].as_str().unwrap().to_owned();
    assert_ne!(current_revision, pre_restore_revision);
    let rewritten = rpc
        .request(
            "context/projectionItems",
            json!({"sessionId": session_id, "expectedRevision": current_revision,
                "request": {"kind":"message","messageId":4}}),
        )
        .await
        .unwrap();
    assert_eq!(rewritten["kind"].as_str(), Some("rows"));
    let text_row = rewritten["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["kind"].as_str() == Some("assistantText"));
    assert_eq!(
        text_row.and_then(|row| row["text"].as_str()),
        Some("撤销后重写的内容"),
        "the reused id now carries the post-undo text: {rewritten}"
    );
    // The block is gone with its era.
    let gone = rpc
        .request_error(
            "context/projectionItems",
            json!({"sessionId": session_id, "expectedRevision": current_revision,
                "request": {"kind":"summary","blockId":"b00001"}}),
        )
        .await;
    assert_eq!(gone["code"].as_i64(), Some(-32602), "{gone}");

    // A session this server does not host is its own error, never stale.
    let unhosted = rpc
        .request_error(
            "context/projection",
            json!({"sessionId": uuid::Uuid::new_v4().to_string()}),
        )
        .await;
    assert_eq!(
        unhosted["data"]["code"].as_str(),
        Some("SESSION_NOT_HOSTED"),
        "{unhosted}"
    );

    // The reads never triggered a prediction and never published:
    // no session/event notification of any kind left the server during
    // the whole projection interaction.
    assert!(
        rpc.notifications.iter().all(|frame| {
            !(frame["method"] == "session/event"
                && frame["params"]["event"]["kind"] == "context/status")
        }),
        "no context/status events: {:?}",
        rpc.notifications
    );
    assert!(
        rpc.notifications.is_empty(),
        "read-only RPCs publish nothing at all: {:?}",
        rpc.notifications
    );

    rpc.close_process().await.unwrap();
}

/// The remote whitelist refuses both methods before any session or file
/// is consulted — the same `gate` every other remote rejection uses.
#[tokio::test]
async fn remote_connections_are_refused_before_dispatch() {
    let fixture = crate::host::test_host_fixture();
    let server = std::sync::Arc::new(super::server::Server::new(fixture.paths.clone()));
    let (outbound, _rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    let remote = connection::Connection::new(server, Transport::Remote, outbound);
    remote.set_auth(connection::Auth::Remote {
        device_id: "device-test".into(),
    });
    for method in ["context/projection", "context/projectionItems"] {
        let (id, error) = validate_remote(&remote, method);
        assert_eq!(
            error
                .as_ref()
                .map(|error| error.data.as_ref().map(|data| data.code)),
            Some(Some(protocol::ErrorCode::NotAuthorized)),
            "{method} must be refused for remote clients: {error:?} (id {id})"
        );
    }
}

/// b00001's summary tokens out of the overview JSON.
fn blocks0_summary_tokens(projection: &Value) -> Value {
    projection["blocks"][0]["summaryTokens"].clone()
}

fn validate_remote(
    connection: &connection::Connection,
    method: &str,
) -> (String, Option<protocol::RpcError>) {
    // `validate_request` is the gate the serve loop and `handle` share;
    // calling it directly is the exact predicate the wire applies.
    let params = json!({"sessionId": "s", "expectedRevision": "x", "request": {"kind":"summary","blockId":"b00001"}});
    match connection.validate_request(method, Some(&params)) {
        Ok(()) => (method.into(), None),
        Err(error) => (method.into(), Some(error)),
    }
}
