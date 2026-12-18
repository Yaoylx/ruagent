//! S series (stage5 §6): protocol-true wire evidence of the tool
//! schemas — the exact `tools` arrays of real first requests captured
//! by scripted loopback servers for both providers — plus the memory
//! passthrough evidence M4 (the model's memory_write error reaching the
//! wire unwrapped) driven through real `run_agent` turns.

use super::responses_tests::{build, completed_answer, sse, terminal_usage_id};
use super::test_server::ScriptedServer;
use crate::agent::{TurnControl, run_agent};
use crate::context::exchange::{Message, MessageContent, Role};
use crate::context::query_service::QueryService;
use crate::event::AgentEvent;
use crate::host::test_host_fixture;
use crate::memory::MemoryService;
use crate::memory::tests::write_conflict::{
    create_args, error_json, memory_env, note_entry, write_call,
};
use crate::model::Model;
use crate::stop_gate::{AbandonRegistry, StopGate};
use crate::tool::{MemoryTool, ToolRegistry};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

struct NullSink;
impl crate::event::EventSink for NullSink {
    fn emit(&mut self, _event: AgentEvent) {}
    fn is_ui(&self) -> bool {
        false
    }
}

/// The real registry: every changed tool in its production construction.
fn registry(
    fixture: &crate::host::TestFixture,
    memory: MemoryService,
) -> (ToolRegistry, Arc<QueryService>) {
    let service = Arc::new(QueryService::new(
        fixture.paths.clone(),
        fixture.host.project().clone(),
    ));
    let mut tools = ToolRegistry::new();
    for name in [
        "context_outline",
        "search_context",
        "read_context",
        "read_delivery",
    ] {
        tools.register(Box::new(crate::tool::ContextQueryTool::new(
            name,
            fixture.host.context().clone(),
            service.clone(),
        )));
    }
    tools.register(Box::new(crate::tool::WorkingStateUpdateTool::new(
        fixture.host.context().clone(),
    )));
    tools.register(Box::new(MemoryTool::new(
        memory,
        fixture.host.context().clone(),
        service.clone(),
    )));
    tools.register(Box::new(crate::tool::SearchFilesTool::new(
        crate::tool::workspace::Workspace::new(&fixture.project_root)
            .expect("the fixture project root is a valid workspace"),
    )));
    (tools, service)
}

fn responses_tool_call_sse(call_id: &str, name: &str, arguments: &str) -> String {
    sse(&[
        json!({"type":"response.created","response":{"id":"resp-t","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"function_call","id":format!("fc-{call_id}"),"call_id":call_id,"name":name,"arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":format!("fc-{call_id}"),"delta":arguments}),
        terminal_usage_id(
            "completed",
            vec![
                json!({"type":"function_call","status":"completed","call_id":call_id,"name":name,"arguments":arguments}),
            ],
            200,
            "resp-t",
        ),
    ])
}

fn anthropic_message_start() -> Value {
    json!({"type":"message_start","message":{"id":"msg-t","type":"message","role":"assistant",
        "content":[],"model":"first","stop_reason":null,"stop_sequence":null,
        "usage":{"input_tokens":11,"output_tokens":1}}})
}

fn anthropic_sse(events: &[Value]) -> String {
    let mut wire = String::new();
    for event in events {
        wire.push_str(&format!("data: {event}\r\n\r\n"));
    }
    wire
}

fn anthropic_tool_use_sse(call_id: &str, name: &str, arguments: &str) -> String {
    anthropic_sse(&[
        anthropic_message_start(),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":call_id,"name":name,"input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":arguments}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}),
        json!({"type":"message_stop"}),
    ])
}

fn anthropic_text_sse(text: &str) -> String {
    anthropic_sse(&[
        anthropic_message_start(),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}),
        json!({"type":"message_stop"}),
    ])
}

/// Runs one turn against the scripted server with the real registry,
/// returning the captured request bodies.
async fn run_turn(
    fixture: &crate::host::TestFixture,
    tools: &ToolRegistry,
    model: &mut impl Model,
    server: ScriptedServer,
    label: &str,
) -> Vec<Vec<u8>> {
    let mut server = server;
    let mut sink = NullSink;
    let gate = StopGate::new();
    let slot = AbandonRegistry::global().slot(
        &fixture.host.project().key,
        &format!("{label}-{}", uuid::Uuid::new_v4()),
    );
    let mut history = Vec::new();
    let outcome = tokio::time::timeout(
        Duration::from_secs(20),
        run_agent(
            model,
            tools,
            &mut sink,
            label,
            Message {
                role: Role::User,
                content: MessageContent::Text("stage5 probe".into()),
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
    server.captured()
}

/// The flattened query tools of one protocol's first-request `tools`
/// array, keyed by name.
fn tools_by_name(body: &[u8], protocol: &str) -> serde_json::Map<String, Value> {
    let request: Value = serde_json::from_slice(body).expect("the request body parses");
    let mut result = serde_json::Map::new();
    for tool in request["tools"].as_array().expect("tools array") {
        let name = tool["name"].as_str().expect("tool name").to_owned();
        let schema = if protocol == "anthropic" {
            tool["input_schema"].clone()
        } else {
            tool["parameters"].clone()
        };
        result.insert(name, schema);
    }
    result
}

/// Any `anyOf` key anywhere inside the schema.
fn contains_any_of(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.contains_key("anyOf") || map.values().any(contains_any_of),
        Value::Array(items) => items.iter().any(contains_any_of),
        _ => false,
    }
}

/// Every property anywhere in the schema must carry a non-empty
/// description.
fn assert_described(schema: &Value, path: &str) {
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        for (name, property) in properties {
            let property = unwrap_any_of(property);
            let description = property
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            assert!(
                !description.is_empty(),
                "{path}.{name} carries a non-empty description"
            );
            assert_described(property, &format!("{path}.{name}"));
        }
    }
    if let Some(items) = schema.get("items") {
        assert_described(unwrap_any_of(items), &format!("{path}[]"));
    }
}

fn unwrap_any_of(value: &Value) -> &Value {
    if let Some(variants) = value.get("anyOf").and_then(Value::as_array)
        && variants.len() == 2
        && variants[1] == json!({"type":"null"})
    {
        return &variants[0];
    }
    value
}

/// The strict-mode invariants of one Responses object schema: objects
/// are closed, required covers every key, anyOf is exactly [T, null].
fn assert_strict(schema: &Value, path: &str) {
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        assert_eq!(
            schema.get("additionalProperties"),
            Some(&json!(false)),
            "{path} is closed"
        );
        let required = schema
            .get("required")
            .and_then(Value::as_array)
            .expect("required array")
            .iter()
            .filter_map(Value::as_str)
            .collect::<std::collections::BTreeSet<_>>();
        let keys = properties
            .keys()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(required, keys, "{path} requires every key");
        for (name, property) in properties {
            if let Some(variants) = property.get("anyOf").and_then(Value::as_array) {
                assert_eq!(
                    variants.len(),
                    2,
                    "{path}.{name}: anyOf is exactly [T, null]"
                );
                assert_eq!(variants[1], json!({"type":"null"}), "{path}.{name}");
            }
            assert_strict(unwrap_any_of(property), &format!("{path}.{name}"));
        }
    }
    if let Some(items) = schema.get("items") {
        assert_strict(unwrap_any_of(items), &format!("{path}[]"));
    }
}

/// Every description/enum/minimum/maximum of the source schema appears
/// at the matching position of the wire schema, descending into
/// anyOf[0] where the strict rewrite placed it.
fn assert_schema_details_covered(source: &Value, wire: &Value, path: &str) {
    let wire = unwrap_any_of(wire);
    for key in ["description", "enum", "minimum", "maximum"] {
        if let Some(expected) = source.get(key) {
            assert_eq!(
                wire.get(key),
                Some(expected),
                "{path}.{key} survives on the wire"
            );
        }
    }
    if let Some(properties) = source.get("properties").and_then(Value::as_object) {
        for (name, property) in properties {
            let wire_property = wire
                .get("properties")
                .and_then(Value::as_object)
                .and_then(|p| p.get(name))
                .unwrap_or_else(|| panic!("{path}.{name} exists on the wire"));
            assert_schema_details_covered(property, wire_property, &format!("{path}.{name}"));
        }
    }
    if let Some(items) = source.get("items")
        && let Some(wire_items) = wire.get("items")
    {
        assert_schema_details_covered(items, wire_items, &format!("{path}[]"));
    }
}

/// Asserts the whole S1 contract over one captured first request.
fn assert_s1(body: &[u8], protocol: &str, definitions: &[(String, Value)]) {
    let tools = tools_by_name(body, protocol);
    let source: std::collections::BTreeMap<&str, &Value> = definitions
        .iter()
        .map(|(name, schema)| (name.as_str(), schema))
        .collect();
    // (a) no anyOf anywhere in the flattened tools on Anthropic.
    if protocol == "anthropic" {
        for name in ["working_state_update", "context_outline", "read_context"] {
            assert!(
                !contains_any_of(&tools[name]),
                "{name} carries no anyOf in the anthropic schema"
            );
        }
    }
    // (b) the strict-mode invariants on Responses.
    if protocol == "responses" {
        for (name, schema) in &tools {
            assert_strict(schema, name);
        }
    }
    // (c) every source constraint appears in the wire schema.
    for (name, schema) in &tools {
        let Some(source_schema) = source.get(name.as_str()) else {
            continue;
        };
        assert_schema_details_covered(source_schema, schema, name);
    }
    // (d) every property of the changed tools is described.
    for name in [
        "working_state_update",
        "context_outline",
        "read_context",
        "search_context",
        "read_delivery",
        "memory_write",
        "search_files",
    ] {
        assert_described(&tools[name], name);
    }
    // (f) the optional search_files context_lines parameter is a strict
    // nullable integer carrying its description on the wire. Optional
    // parameters of ToolParameter-built tools (read_file, list_files)
    // serialize with the shared nullable-type encoding type:[T,"null"],
    // which the strict rewrite then wraps in anyOf — search_files follows
    // the same production shape.
    if protocol == "responses" {
        let context_lines = &tools["search_files"]["properties"]["context_lines"];
        let variants = context_lines["anyOf"]
            .as_array()
            .expect("context_lines is a strict anyOf");
        assert_eq!(variants.len(), 2, "anyOf is exactly [integer, null]");
        assert_eq!(
            variants[0]["type"],
            json!(["integer", "null"]),
            "the nullable-integer encoding of optional integer parameters: {context_lines}"
        );
        assert_eq!(variants[1], json!({"type":"null"}), "{context_lines}");
        assert!(
            variants[0]["description"]
                .as_str()
                .is_some_and(|text| !text.is_empty()),
            "context_lines carries its description: {context_lines}"
        );
    }
    // (e) memory backends are exactly the six values.
    let backends = unwrap_any_of(&tools["memory_write"]["properties"]["entry"]);
    let backends = unwrap_any_of(&backends["properties"]["backends"]);
    let items = &backends["items"];
    assert_eq!(
        items["enum"],
        json!([
            "grok",
            "pi",
            "generic_agent",
            "claude_code",
            "codex",
            "antigravity"
        ]),
        "backends.items.enum: {}",
        items["enum"]
    );
}

fn source_definitions(tools: &ToolRegistry) -> Vec<(String, Value)> {
    tools
        .definitions()
        .iter()
        .map(|definition| (definition.name.clone(), definition.parameters.clone()))
        .collect()
}

/// S1 (Anthropic): the first request's tools carry the flattened
/// schemas without anyOf, with every description and constraint.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s1_anthropic_first_request_tools() {
    let fixture = test_host_fixture();
    let memory = MemoryService::new(&fixture.paths, fixture.host.project());
    let (tools, _service) = registry(&fixture, memory);
    let definitions = source_definitions(&tools);
    let mut server = ScriptedServer::serve("/v1/messages", vec![anthropic_text_sse("done")]);
    let _ = &mut server;
    let mut model = crate::model::AnthropicMessagesModel::new(
        server.endpoint().to_owned(),
        "fixture-key".into(),
        "first".into(),
        100_000,
        10_000,
        None,
        Duration::from_secs(30),
        fixture.host.context().clone(),
    )
    .unwrap();
    let captured = run_turn(&fixture, &tools, &mut model, server, "stage5-s1-anthropic").await;
    assert_eq!(captured.len(), 1, "one final-answer request");
    assert_s1(&captured[0], "anthropic", &definitions);
}

/// S1 (Responses): the strict rewrite over the flattened schemas.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s1_responses_first_request_tools() {
    let fixture = test_host_fixture();
    let memory = MemoryService::new(&fixture.paths, fixture.host.project());
    let (tools, _service) = registry(&fixture, memory);
    let definitions = source_definitions(&tools);
    let server = ScriptedServer::serve("/v1/responses", vec![sse(&completed_answer("done"))]);
    let mut model = build(&fixture, server.endpoint());
    super::responses_tests::compress(&mut model, &[5], 10_000);
    let captured = run_turn(&fixture, &tools, &mut model, server, "stage5-s1-responses").await;
    assert_eq!(captured.len(), 1, "one final-answer request");
    assert_s1(&captured[0], "responses", &definitions);
}

/// The exact strict-mode memory_write schema of baseline 06408072 — the
/// compatibility constant S2 compares against. Key order inside the
/// comparison is irrelevant (serde_json Value equality is structural);
/// the content is the baseline schema verbatim after strict rewriting.
const BASELINE_MEMORY_WRITE_STRICT: &str = include_str!("memory_write_schema_baseline.json");

/// Strips exactly what stage5 added, from the REAL strict wire schema:
/// every description recursively (the strict rewrite never moves
/// them), plus the backends items enum at its single exact strict path
/// — `/properties/entry/anyOf/0/properties/backends/anyOf/0/items/enum`.
/// Enums anywhere else survive the strip, so a misplaced enum can never
/// pass as baseline.
fn strip_stage5_additions(wire: &Value) -> Value {
    let strip_descriptions = |value: &Value| -> Value {
        fn go(value: &Value) -> Value {
            match value {
                Value::Object(map) => {
                    let mut result = serde_json::Map::new();
                    for (key, inner) in map {
                        if key == "description" {
                            continue;
                        }
                        result.insert(key.clone(), go(inner));
                    }
                    Value::Object(result)
                }
                Value::Array(items) => Value::Array(items.iter().map(go).collect()),
                other => other.clone(),
            }
        }
        go(value)
    };
    let mut stripped = strip_descriptions(wire);
    let items = stripped
        .pointer_mut("/properties/entry/anyOf/0/properties/backends/anyOf/0/items")
        .expect("the strict backends items node exists");
    assert_eq!(
        items["enum"],
        json!([
            "grok",
            "pi",
            "generic_agent",
            "claude_code",
            "codex",
            "antigravity"
        ]),
        "the enum sits at its exact stage5 path — the strip is honest"
    );
    items.as_object_mut().expect("items object").remove("enum");
    stripped
}

/// S2: the memory_write strict wire schema — built the way the real
/// Responses protocol build makes it — minus stage5's exact additions
/// equals the baseline strict schema verbatim. Enums anywhere except
/// the one backends items path would survive the strip and fail this.
#[tokio::test]
async fn s2_memory_write_strict_schema_matches_baseline() {
    let fixture = test_host_fixture();
    let memory = MemoryService::new(&fixture.paths, fixture.host.project());
    let (tools, _service) = registry(&fixture, memory);
    let definition = tools
        .definitions()
        .into_iter()
        .find(|definition| definition.name == "memory_write")
        .expect("memory_write is registered");
    // The actual strict wire first — the strip works on what the
    // protocol really sends, not on a pre-rewrite source guess.
    let strict = serde_json::to_value(crate::model::wire::tools::ResponsesToolDefinition::from(
        &definition,
    ))
    .expect("the strict definition serializes");
    let wire_parameters = strict["parameters"].clone();
    let stripped = strip_stage5_additions(&wire_parameters);
    let baseline: Value =
        serde_json::from_str(BASELINE_MEMORY_WRITE_STRICT).expect("the baseline constant parses");
    assert_eq!(
        stripped, baseline,
        "stripped of stage5's exact additions the strict wire is the baseline schema"
    );

    // Negative control: an enum smuggled onto another field survives
    // the strip and MUST fail the baseline comparison — the strip never
    // hides it.
    let mut sabotaged = definition.clone();
    sabotaged.parameters["properties"]["id"]["enum"] = json!([
        "grok",
        "pi",
        "generic_agent",
        "claude_code",
        "codex",
        "antigravity"
    ]);
    let strict = serde_json::to_value(crate::model::wire::tools::ResponsesToolDefinition::from(
        &sabotaged,
    ))
    .expect("the sabotaged definition serializes");
    let stripped = strip_stage5_additions(&strict["parameters"]);
    assert_ne!(
        stripped, baseline,
        "an enum on the wrong field never strips away"
    );
    assert!(
        stripped.pointer("/properties/id/enum").is_some()
            || stripped.pointer("/properties/id/anyOf/0/enum").is_some(),
        "the foreign enum is still visibly present after the strip"
    );
}

/// Asserts the memory conflict JSON of one captured continuation
/// request: protocol-specific carrier, one shared payload contract.
fn assert_memory_error_payload(error: &Value, call_id: &str) {
    assert_eq!(error["error"], "Conflict", "{error}");
    assert_eq!(error["conflict"], "entry_changed", "{error}");
    assert_eq!(error["field"], "expected_hash", "{error}");
    assert!(error["id"].is_string(), "{error}");
    assert!(error["ref"].is_string(), "{error}");
    assert!(error["read_with"]["arguments"].is_object(), "{error}");
    assert_eq!(error["source_committed"], false, "{error}");
    assert!(error["committed_result"].is_null(), "{error}");
    // Never double-wrapped: no ExecutionFailed envelope around the JSON.
    assert_ne!(error["error"], "ExecutionFailed", "{error}");
    assert!(
        !error["message"]
            .as_str()
            .is_some_and(|m| m.starts_with('{')),
        "the message is prose, not embedded JSON: {}",
        error["message"]
    );
    let _ = call_id;
}

/// M4: a scripted memory_write with a stale hash — the captured second
/// request carries the MemoryError JSON verbatim in the protocol's own
/// tool-result carrier, never re-wrapped.
async fn m4_roundtrip(protocol: &str) {
    let env = memory_env();
    // Real prior history: create (h1), update to h2 — the scripted
    // write below then uses the stale h1.
    let created = write_call(
        &env,
        create_args("project", note_entry("m4 note", "m4 body one")),
    )
    .await
    .expect("the create succeeds");
    let h1 = created["content_hash"].as_str().unwrap().to_owned();
    let id = created["id"].as_str().unwrap().to_owned();
    write_call(
        &env,
        json!({
            "scope":"project","op":"update","id":id,"expected_hash":h1,
            "entry":note_entry("m4 note","m4 body two"),"reason":"second write"}),
    )
    .await
    .expect("the update succeeds");
    let stale_args = json!({
        "scope":"project","op":"update","id":id,"expected_hash":h1,
        "entry":note_entry("m4 note","m4 body three"),"reason":"stale write"})
    .to_string();
    let memory = MemoryService::new(&env.fixture.paths, env.fixture.host.project());
    let (tools, _service) = registry(&env.fixture, memory);
    let (endpoint_path, first, answer) = if protocol == "responses" {
        (
            "/v1/responses",
            responses_tool_call_sse("call-m4", "memory_write", &stale_args),
            sse(&completed_answer("done")),
        )
    } else {
        (
            "/v1/messages",
            anthropic_tool_use_sse("call-m4", "memory_write", &stale_args),
            anthropic_text_sse("done"),
        )
    };
    let server = ScriptedServer::serve(endpoint_path, vec![first, answer]);
    let captured = if protocol == "responses" {
        let mut model = build(&env.fixture, server.endpoint());
        super::responses_tests::compress(&mut model, &[5], 10_000);
        run_turn(
            &env.fixture,
            &tools,
            &mut model,
            server,
            "stage5-m4-responses",
        )
        .await
    } else {
        let mut model = crate::model::AnthropicMessagesModel::new(
            server.endpoint().to_owned(),
            "fixture-key".into(),
            "first".into(),
            100_000,
            10_000,
            None,
            Duration::from_secs(30),
            env.fixture.host.context().clone(),
        )
        .unwrap();
        run_turn(
            &env.fixture,
            &tools,
            &mut model,
            server,
            "stage5-m4-anthropic",
        )
        .await
    };
    assert_eq!(captured.len(), 2, "tool step plus final answer");
    let continuation: Value =
        serde_json::from_slice(&captured[1]).expect("the continuation parses");
    if protocol == "anthropic" {
        // The tool_result block for call-m4: is_error true, content the
        // verbatim MemoryError JSON.
        let mut blocks = Vec::new();
        for message in continuation["messages"].as_array().expect("messages") {
            for block in message["content"].as_array().cloned().unwrap_or_default() {
                if block["type"] == "tool_result" && block["tool_use_id"] == "call-m4" {
                    blocks.push(block);
                }
            }
        }
        assert_eq!(blocks.len(), 1, "exactly one tool_result for call-m4");
        assert_eq!(blocks[0]["is_error"], json!(true), "is_error is set");
        let content = blocks[0]["content"].as_str().expect("string content");
        let parsed = error_json(content);
        assert_memory_error_payload(&parsed, "call-m4");
    } else {
        let outputs: Vec<&Value> = continuation["input"]
            .as_array()
            .expect("input array")
            .iter()
            .filter(|item| item["type"] == "function_call_output" && item["call_id"] == "call-m4")
            .collect();
        assert_eq!(outputs.len(), 1, "exactly one output for call-m4");
        let output = outputs[0]["output"].as_str().expect("output string");
        // Errors travel inside the native error envelope; the inner
        // content is the verbatim MemoryError JSON either way.
        let envelope: Value = serde_json::from_str(output).expect("the output parses");
        let inner_text = if envelope.get("ruagent_tool_result_version").is_some() {
            assert_eq!(envelope["is_error"], json!(true), "{envelope}");
            match &envelope["content"] {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            }
        } else {
            output.to_owned()
        };
        let parsed = error_json(&inner_text);
        assert_memory_error_payload(&parsed, "call-m4");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m4_memory_error_passthrough_responses() {
    m4_roundtrip("responses").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m4_memory_error_passthrough_anthropic() {
    m4_roundtrip("anthropic").await;
}
