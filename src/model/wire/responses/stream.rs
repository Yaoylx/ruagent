use super::{ResponsesResponse, parse_response};
use crate::model::ModelError;
use crate::model::{ModelProgress, ModelTextKind};
use serde_json::{Value, json};
use std::collections::HashMap;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::exchange::ModelResponse;

    fn frame(event: &Value) -> String {
        format!(
            "event: {}\r\ndata: {}\r\n\r\n",
            event["type"].as_str().unwrap(),
            event
        )
    }

    fn tool_stream() -> (Vec<u8>, Value) {
        let first_input =
            json!({"path":"src/a.rs","query":"quote \" and \\ and \u{9488}","offset":2});
        let second_input = json!({"paths":["src","tests"],"exact":false,"limit":17});
        let final_response = json!({
            "id":"resp-tools", "status":"completed",
            "output":[
                {"type":"function_call","id":"fc-a","status":"completed","call_id":"call-a","name":"read_file","arguments":first_input.to_string()},
                {"type":"function_call","id":"fc-b","status":"completed","call_id":"call-b","name":"search_files","arguments":second_input.to_string()}
            ],
            "usage":{"input_tokens":41,"output_tokens":23,"total_tokens":64}
        });
        let mut wire = String::from("\u{feff}: keepalive\r\n\r\n");
        for event in [
            json!({"type":"response.created","response":{"id":"resp-tools","status":"in_progress"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc-a","call_id":"call-a","name":"read_file","arguments":""}}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","id":"fc-b","call_id":"call-b","name":"search_files","arguments":""}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc-a","delta":"{\"path\":\"preview"}),
            json!({"type":"response.function_call_arguments.delta","output_index":1,"item_id":"fc-b","delta":"{\"limit\":"}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc-a","delta":".rs\"}"}),
            json!({"type":"response.function_call_arguments.delta","output_index":1,"item_id":"fc-b","delta":"1}"}),
            json!({"type":"response.function_call_arguments.done","output_index":0,"item_id":"fc-a","arguments":"{\"path\":\"preview.rs\"}"}),
            json!({"type":"response.completed","response":final_response.clone()}),
        ] {
            wire.push_str(&frame(&event));
        }
        (wire.into_bytes(), final_response)
    }

    fn decode_chunks(chunks: &[&[u8]]) -> (ResponsesResponse, Vec<ModelProgress>) {
        let mut stream = ResponsesStream::default();
        let mut progress = Vec::new();
        let mut completed = None;
        for (index, chunk) in chunks.iter().enumerate() {
            let response = stream
                .push(chunk, &mut |event| progress.push(event))
                .unwrap();
            if response.is_some() {
                assert!(
                    chunks[index + 1..]
                        .iter()
                        .flat_map(|chunk| chunk.iter())
                        .all(|byte| *byte == b'\n'),
                    "response committed before terminal frame"
                );
                assert!(completed.is_none());
                completed = response;
            }
        }
        (completed.expect("terminal response missing"), progress)
    }

    #[test]
    fn tool_arguments_use_completed_payload_at_every_byte_boundary() {
        let (wire, expected) = tool_stream();
        for split in 0..wire.len() {
            let (response, progress) = decode_chunks(&[&wire[..split], &wire[split..]]);
            assert_eq!(response.raw, expected, "split at {split}");
            let ModelResponse::ToolCalls(calls) = response.model_response().unwrap() else {
                panic!("completed tool stream did not produce tool calls");
            };
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[0].id, "call-a");
            assert_eq!(calls[0].name, "read_file");
            assert_eq!(
                calls[0].arguments,
                expected["output"][0]["arguments"].as_str().unwrap()
            );
            assert_eq!(calls[1].id, "call-b");
            assert_eq!(calls[1].name, "search_files");
            assert_eq!(
                calls[1].arguments,
                expected["output"][1]["arguments"].as_str().unwrap()
            );
            assert_eq!(progress.len(), 3);
            assert!(
                matches!(&progress[0], ModelProgress::Started { response_id } if response_id == "resp-tools")
            );
            assert!(
                matches!(&progress[1], ModelProgress::ToolCall { name, call_id } if name == "read_file" && call_id == "call-a")
            );
            assert!(
                matches!(&progress[2], ModelProgress::ToolCall { name, call_id } if name == "search_files" && call_id == "call-b")
            );
        }
        for chunk_size in [1, 2, 3, 7, 64, wire.len()] {
            let (response, _) = decode_chunks(&wire.chunks(chunk_size).collect::<Vec<_>>());
            assert_eq!(response.raw, expected);
            assert_eq!(response.usage.unwrap().total_tokens, 64);
        }
    }

    #[test]
    fn text_progress_tracks_interleaved_output_indexes_across_utf8_fragments() {
        let mut wire = String::new();
        for event in [
            json!({"type":"response.created","response":{"id":"resp-text"}}),
            json!({"type":"response.output_item.added","output_index":2,"item":{"type":"message","phase":"commentary"}}),
            json!({"type":"response.output_item.added","output_index":5,"item":{"type":"message","phase":"final_answer"}}),
            json!({"type":"response.output_text.delta","output_index":2,"delta":"working \u{4e2d}"}),
            json!({"type":"response.output_text.delta","output_index":5,"delta":"answer \u{6587}"}),
            json!({"type":"response.output_text.delta","output_index":2,"delta":"..."}),
            json!({"type":"response.refusal.delta","output_index":8,"delta":"no"}),
            json!({"type":"response.completed","response":{"id":"resp-text","status":"completed","output":[{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"authoritative answer"}]}]}}),
        ] {
            wire.push_str(&frame(&event));
        }
        let (response, progress) = decode_chunks(&wire.as_bytes().chunks(1).collect::<Vec<_>>());
        assert!(
            matches!(response.model_response().unwrap(), ModelResponse::FinalAnswer(text) if text == "authoritative answer")
        );
        let deltas: Vec<_> = progress
            .iter()
            .filter_map(|event| match event {
                ModelProgress::TextDelta { kind, delta, .. } => Some((*kind, delta.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            deltas,
            vec![
                (ModelTextKind::Commentary, "working \u{4e2d}"),
                (ModelTextKind::Answer, "answer \u{6587}"),
                (ModelTextKind::Commentary, "..."),
                (ModelTextKind::Refusal, "no"),
            ]
        );
    }

    #[test]
    fn decoder_handles_bom_comments_multiline_data_and_all_line_endings() {
        let wire = "\u{feff}: heartbeat\r\nignore: value\r\ndata: {\r\ndata: \"type\":\"example\",\r\ndata: \"text\":\"\u{4e2d}\"}\r\n\r\ndata: second\r\rdata: third\n\n";
        for chunk_size in [1, 2, 7, wire.len()] {
            let mut decoder = SseDecoder::default();
            let mut events = Vec::new();
            for chunk in wire.as_bytes().chunks(chunk_size) {
                events.extend(decoder.push(chunk).unwrap());
            }
            assert_eq!(events.len(), 3);
            assert_eq!(
                serde_json::from_slice::<Value>(&events[0]).unwrap(),
                json!({"type":"example","text":"\u{4e2d}"})
            );
            assert_eq!(events[1], b"second");
            assert_eq!(events[2], b"third");
        }
    }

    #[test]
    fn interrupted_argument_stream_never_returns_executable_tools() {
        let mut stream = ResponsesStream::default();
        let mut progress = Vec::new();
        for event in [
            json!({"type":"response.created","response":{"id":"resp-partial"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","name":"read_file","call_id":"partial","arguments":""}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"path\":"}),
        ] {
            assert!(
                stream
                    .push(frame(&event).as_bytes(), &mut |event| progress.push(event))
                    .unwrap()
                    .is_none()
            );
        }
        let error = stream.interrupted("connection closed");
        let diagnostic = error.diagnostic().unwrap();
        assert_eq!(diagnostic.body["stream_incomplete"], true);
        assert_eq!(diagnostic.body["response_id"], "resp-partial");
        assert_eq!(diagnostic.body["events_received"], 3);
        assert_eq!(
            diagnostic.body["last_event"]["type"],
            "response.function_call_arguments.delta"
        );
        assert!(diagnostic.usage.is_none());
        assert!(error.to_string().contains("No complete response committed"));
        assert!(
            error
                .to_string()
                .contains("may still be running or billable")
        );
        assert_eq!(progress.len(), 2);
        let error = stream.push(b"data: [DONE]\n\n", &mut |_| {}).err().unwrap();
        assert!(
            error
                .to_string()
                .contains("before a terminal response event")
        );
    }

    #[test]
    fn unsuccessful_terminal_envelopes_keep_usage_and_reject_partial_tools() {
        for status in ["failed", "incomplete", "cancelled"] {
            let mut terminal = json!({
                "id":"resp-failed","status":status,
                "output":[{"type":"function_call","call_id":"partial","name":"read_file","arguments":"{}"}],
                "usage":{"input_tokens":11,"output_tokens":3,"total_tokens":14}
            });
            if status == "failed" {
                terminal["error"] = json!({"code":"server_error","message":"failed after output"});
            }
            if status == "incomplete" {
                terminal["incomplete_details"] = json!({"reason":"max_output_tokens"});
            }
            let wire = frame(&json!({"type":format!("response.{status}"),"response":terminal}));
            let (response, _) = decode_chunks(&wire.as_bytes().chunks(1).collect::<Vec<_>>());
            let error = response
                .model_response()
                .err()
                .expect("partial tools accepted");
            let diagnostic = error.diagnostic().unwrap();
            assert_eq!(diagnostic.body, terminal);
            assert_eq!(diagnostic.usage.as_ref().unwrap().total_tokens, Some(14));
        }
    }

    #[test]
    fn stream_rejects_changed_identity_and_mismatched_terminal_status() {
        let mut stream = ResponsesStream::default();
        stream
            .push(
                frame(&json!({"type":"response.created","response":{"id":"resp-one"}})).as_bytes(),
                &mut |_| {},
            )
            .unwrap();
        let error = stream.push(frame(&json!({"type":"response.completed","response":{"id":"resp-two","status":"completed","output":[]}})).as_bytes(), &mut |_| {}).err().unwrap();
        assert!(error.to_string().contains("response ID changed"));
        assert_eq!(error.diagnostic().unwrap().body["response_id"], "resp-one");
        let mut stream = ResponsesStream::default();
        let error = stream.push(frame(&json!({"type":"response.completed","response":{"id":"resp-one","status":"incomplete","output":[]}})).as_bytes(), &mut |_| {}).err().unwrap();
        assert!(
            error
                .to_string()
                .contains("type and response status disagree")
        );
    }

    #[test]
    fn malformed_sse_and_out_of_order_text_are_diagnostic_errors() {
        for (wire, reason) in [
            (b"data: \xff\n\n".as_slice(), "invalid SSE UTF-8"),
            (b"data: {broken}\n\n".as_slice(), "invalid SSE event JSON"),
            (b"data: {}\n\n".as_slice(), "missing string type"),
            (b"data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"early\"}\n\n".as_slice(), "before its message item"),
        ] {
            let mut stream = ResponsesStream::default();
            let error = stream.push(wire, &mut |_| {}).err().unwrap();
            assert!(error.to_string().contains(reason), "{error}");
            assert_eq!(error.diagnostic().unwrap().body["stream_incomplete"], true);
        }
    }
}

const MAX_EVENT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Default)]
struct SseDecoder {
    line: Vec<u8>,
    data: Vec<u8>,
    after_cr: bool,
    started: bool,
}

impl SseDecoder {
    fn push(&mut self, bytes: &[u8]) -> Result<Vec<Vec<u8>>, String> {
        let mut events = Vec::new();
        for &byte in bytes {
            if byte == b'\n' && self.after_cr {
                self.after_cr = false;
                continue;
            }
            self.after_cr = byte == b'\r';
            if byte == b'\r' || byte == b'\n' {
                let line = std::mem::take(&mut self.line);
                let line = std::str::from_utf8(&line)
                    .map_err(|error| format!("invalid SSE UTF-8: {error}"))?;
                let line = if !self.started {
                    line.trim_start_matches('\u{feff}')
                } else {
                    line
                };
                self.started = true;
                if line.is_empty() {
                    if !self.data.is_empty() {
                        self.data.pop();
                        events.push(std::mem::take(&mut self.data));
                    }
                } else if let Some(value) = line.strip_prefix("data:") {
                    let value = value.strip_prefix(' ').unwrap_or(value);
                    self.data.extend_from_slice(value.as_bytes());
                    self.data.push(b'\n');
                } else if line == "data" {
                    self.data.push(b'\n');
                }
            } else {
                self.line.push(byte);
            }
            if self.line.len() + self.data.len() > MAX_EVENT_BYTES {
                return Err(format!("SSE event exceeds {MAX_EVENT_BYTES} bytes"));
            }
        }
        Ok(events)
    }
}

#[derive(Default)]
pub(crate) struct ResponsesStream {
    decoder: SseDecoder,
    response_id: Option<String>,
    last_event: Option<Value>,
    text_kinds: HashMap<u64, ModelTextKind>,
    events_received: u64,
}

impl ResponsesStream {
    pub(crate) fn interrupted(&self, reason: impl AsRef<str>) -> ModelError {
        ModelError::response_with_origin(
            format!(
                "Responses stream interrupted: {}; response_id={:?} events_received={}. No complete response committed. Server execution may still be running or billable; transient interruptions are retried within the bounded retry budget.",
                reason.as_ref(),
                self.response_id,
                self.events_received
            ),
            json!({"stream_incomplete":true, "response_id":self.response_id, "events_received":self.events_received, "last_event":self.last_event}),
            None,
            crate::model::StreamErrorOrigin::ProtocolViolation,
        )
    }

    /// A TRUNCATION: the connection ended (or an early `[DONE]` arrived)
    /// before the protocol terminal. Distinct from `interrupted` — those
    /// are protocol violations observed in received bytes, while a
    /// truncation only means bytes stopped arriving. `"eof": true` is
    /// the structural marker the retry classifier reads.
    pub(crate) fn truncated(&self, reason: impl AsRef<str>) -> ModelError {
        ModelError::response_with_origin(
            format!(
                "Responses stream truncated: {}; response_id={:?} events_received={}. No complete response committed. Server execution may still be running or billable; transient interruptions are retried within the bounded retry budget.",
                reason.as_ref(),
                self.response_id,
                self.events_received
            ),
            json!({"eof":true, "response_id":self.response_id, "events_received":self.events_received, "last_event":self.last_event}),
            None,
            crate::model::StreamErrorOrigin::Truncation,
        )
    }

    pub(crate) fn push(
        &mut self,
        bytes: &[u8],
        on_progress: &mut (dyn FnMut(ModelProgress) + Send),
    ) -> Result<Option<ResponsesResponse>, ModelError> {
        let events = self
            .decoder
            .push(bytes)
            .map_err(|reason| self.interrupted(reason))?;
        for data in events {
            if data == b"[DONE]" {
                // An early [DONE] is bytes stopping, not contradictory
                // bytes: a truncation like an EOF, never a protocol
                // violation.
                return Err(self.truncated("received [DONE] before a terminal response event"));
            }
            let event: Value = serde_json::from_slice(&data)
                .map_err(|error| self.interrupted(format!("invalid SSE event JSON: {error}")))?;
            self.events_received += 1;
            self.last_event = Some(event.clone());
            if let Some(id) = event["response"]["id"]
                .as_str()
                .or_else(|| event["response_id"].as_str())
            {
                if let Some(expected) = &self.response_id {
                    if expected != id {
                        return Err(self.interrupted("response ID changed within a stream"));
                    }
                } else {
                    self.response_id = Some(id.to_owned());
                    on_progress(ModelProgress::Started {
                        response_id: id.to_owned(),
                    });
                }
            }
            let kind = event["type"]
                .as_str()
                .ok_or_else(|| self.interrupted("SSE event is missing string type"))?;
            match kind {
                "response.completed"
                | "response.failed"
                | "response.incomplete"
                | "response.cancelled" => {
                    let expected = kind.strip_prefix("response.").unwrap();
                    if event["response"]["status"].as_str() != Some(expected) {
                        return Err(
                            self.interrupted("terminal event type and response status disagree")
                        );
                    }
                    // The event root's `headers` (the provider's hint
                    // channel for terminal failures, the second position
                    // Codex reads) supplements the response object's own
                    // hint headers. Both live in the typed `hint_headers`
                    // side channel — NEVER merged into `raw`, so neither
                    // a successful response's committed copy nor a
                    // failure's diagnostic gains bytes the server did
                    // not send.
                    return parse_response(&event["response"].to_string()).map(|mut response| {
                        // Only when the nested hint is absent or
                        // invalid does the event ROOT's headers get
                        // consulted — validated the same way. Never
                        // written into the response object itself.
                        if response.retry_after_hint.is_none()
                            && let Some(headers) = event.get("headers")
                            && let Some(value) =
                                crate::model::wire::responses::retry_after_header_value(headers)
                            && crate::model::parse_retry_after(&value, 0).is_some()
                        {
                            response.retry_after_hint = Some(value);
                        }
                        Some(response)
                    });
                }
                "error" => {
                    return Err(ModelError::response_with_origin(
                        format!(
                            "Responses stream error for {:?}: {}: {}; transient kinds are retried within the bounded retry budget",
                            self.response_id,
                            event["code"].as_str().unwrap_or("unknown"),
                            event["message"]
                                .as_str()
                                .unwrap_or("see stream event diagnostic")
                        ),
                        event,
                        None,
                        crate::model::StreamErrorOrigin::ErrorEnvelope,
                    ));
                }
                "response.output_item.added" => {
                    let item = &event["item"];
                    match item["type"].as_str() {
                        Some("message") => {
                            let index = event["output_index"].as_u64().ok_or_else(|| {
                                self.interrupted("message item is missing output_index")
                            })?;
                            let kind = if item["phase"] == "commentary" {
                                ModelTextKind::Commentary
                            } else {
                                ModelTextKind::Answer
                            };
                            self.text_kinds.insert(index, kind);
                        }
                        Some("function_call") => {
                            if let (Some(name), Some(call_id)) =
                                (item["name"].as_str(), item["call_id"].as_str())
                            {
                                on_progress(ModelProgress::ToolCall {
                                    name: name.to_owned(),
                                    call_id: call_id.to_owned(),
                                });
                            }
                        }
                        Some("reasoning") => on_progress(ModelProgress::Reasoning),
                        _ => {}
                    }
                }
                "response.output_text.delta" | "response.refusal.delta" => {
                    let index = event["output_index"]
                        .as_u64()
                        .ok_or_else(|| self.interrupted("text delta is missing output_index"))?;
                    let delta = event["delta"]
                        .as_str()
                        .ok_or_else(|| self.interrupted("text delta is not a string"))?;
                    let kind = if kind == "response.refusal.delta" {
                        ModelTextKind::Refusal
                    } else {
                        *self.text_kinds.get(&index).ok_or_else(|| {
                            self.interrupted("text delta arrived before its message item")
                        })?
                    };
                    on_progress(ModelProgress::TextDelta {
                        kind,
                        delta: delta.to_owned(),
                        block: Some(crate::model::TextBlockId {
                            output: index,
                            content: event["content_index"].as_u64().unwrap_or(0),
                        }),
                    });
                }
                _ => {}
            }
        }
        Ok(None)
    }
}
