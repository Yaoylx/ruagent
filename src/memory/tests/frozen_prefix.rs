//! §7.2 acceptance: the frozen memory prefix and persistent change
//! notices, driven through the real request chain of BOTH protocols
//! against scripted loopback servers — actual wire bytes, never a mock.
//! No test waits on another: each drives its own independent fixture,
//! scripted server and context file.

pub(crate) mod lifecycle;

use crate::context::exchange::{Message, MessageContent, Role};
use crate::context::memory_prefix::{MEMORY_CHANGE_ITEM_TYPE, MemoryPrefix};
use crate::context::{CanonicalBlock, ContextMessage, ContextRole, MessageId, Origin};
use crate::host::test_host_fixture;
use crate::memory::{MemoryService, Scope as MemoryScope};
use crate::model::{AnthropicMessagesModel, Model, ResponsesModel};
use serde_json::{Value, json};
use std::time::Duration;

use crate::model::test_server::ScriptedServer;

// ── fixtures ───────────────────────────────────────────────────────

fn user(text: &str) -> Vec<Message> {
    vec![Message {
        role: Role::User,
        content: MessageContent::Text(text.to_owned()),
    }]
}

fn anthropic_sse(events: &[Value]) -> String {
    let mut wire = String::new();
    for event in events {
        wire.push_str(&format!("data: {event}\r\n\r\n"));
    }
    wire
}

fn anthropic_done(text: &str) -> String {
    anthropic_sse(&[
        json!({"type":"message_start","message":{"id":"msg-t","type":"message","role":"assistant",
            "content":[],"model":"first","stop_reason":null,"stop_sequence":null,
            "usage":{"input_tokens":11,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}),
        json!({"type":"message_stop"}),
    ])
}

fn responses_sse(events: &[Value]) -> String {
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

fn responses_done(text: &str) -> String {
    responses_sse(&[
        json!({"type":"response.created","response":{"id":"resp-t","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"message","phase":"final_answer","content":[{"type":"output_text","text":""}]}}),
        json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":text}),
        json!({"type":"response.completed","response":{"id":"resp-t","status":"completed",
            "output":[{"type":"message","role":"assistant","status":"completed","phase":"final_answer",
                "content":[{"type":"output_text","text":text}]}],
            "usage":{"input_tokens":11,"output_tokens":5,"total_tokens":16}}}),
    ])
}

/// One tool-use step: the model calls `compress_context` (a maintenance
/// tool, so no session state moves — the tool is never executed in
/// these tests), the test writes back the result itself.
fn anthropic_tool_call(call_id: &str) -> String {
    anthropic_sse(&[
        json!({"type":"message_start","message":{"id":"msg-t","type":"message","role":"assistant",
            "content":[],"model":"first","stop_reason":null,"stop_sequence":null,
            "usage":{"input_tokens":11,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":call_id,"name":"compress_context","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"ranges\":[]}"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}),
        json!({"type":"message_stop"}),
    ])
}

fn responses_tool_call(call_id: &str) -> String {
    responses_sse(&[
        json!({"type":"response.created","response":{"id":"resp-t","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"function_call","id":"fc-1","call_id":call_id,"name":"compress_context","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc-1","delta":"{\"ranges\":[]}"}),
        json!({"type":"response.completed","response":{"id":"resp-t","status":"completed",
            "output":[{"type":"function_call","status":"completed","call_id":call_id,
                "name":"compress_context","arguments":"{\"ranges\":[]}"}],
            "usage":{"input_tokens":11,"output_tokens":5,"total_tokens":16}}}),
    ])
}

fn build_anthropic(fixture: &crate::host::TestFixture, endpoint: &str) -> AnthropicMessagesModel {
    let mut model = AnthropicMessagesModel::new(
        endpoint.to_owned(),
        "fixture-key".into(),
        "first".into(),
        100_000,
        10_000,
        None,
        Duration::from_secs(30),
        fixture.host.context().clone(),
    )
    .unwrap();
    model.set_retry_schedule_for_test(vec![1], 10_000);
    model
}

fn build_responses(fixture: &crate::host::TestFixture, endpoint: &str) -> ResponsesModel {
    let mut model = ResponsesModel::new(
        endpoint.to_owned(),
        "fixture-key".into(),
        "first".into(),
        100_000,
        10_000,
        Duration::from_secs(30),
        fixture.host.context().clone(),
    )
    .unwrap();
    model.set_retry_schedule_for_test(vec![1], 10_000);
    model
}

/// The real prepare/dispatch cycle both backends share, with the tools
/// the caller chose.
async fn dispatch<M: Model>(
    model: &mut M,
    messages: &[Message],
    tools: &[crate::model::wire::tools::ToolDefinition],
) -> Result<crate::model::ModelOutput, crate::model::ModelError> {
    let prepared = model
        .prepare_response(
            messages,
            tools,
            &mut |_| {},
            &crate::stop_gate::StopGate::new(),
            crate::context::Origin::UserInput,
        )
        .expect("preparation succeeds");
    model
        .dispatch(prepared, &mut |_| {}, &crate::stop_gate::StopGate::new())
        .await
}

fn memory_service(fixture: &crate::host::TestFixture) -> MemoryService {
    MemoryService::new(&fixture.paths, fixture.host.project())
        .with_session_id(fixture.host.session_id())
}

/// Writes one active user-rule file directly, the bytes a memory_write
/// create would publish — other sessions write rules exactly like this.
fn write_rule(fixture: &crate::host::TestFixture, id: &str, quote: &str) {
    let dir = fixture
        .paths
        .project_dir(fixture.host.project())
        .join("memory")
        .join("user-rules");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{id}.md")),
        format!(
            "+++\nid = \"{id}\"\nkind = \"user_rule\"\ntitle = \"rule {id}\"\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\nquote = \"{quote}\"\nquote_ref = \"m00001\"\nwhy_long_term = \"lasting\"\naudience = \"both\"\n+++\nrule body {id}"
        ),
    )
    .unwrap();
}

/// Writes one active lesson file: `applies` is the field whose change
/// must notify.
fn write_lesson(fixture: &crate::host::TestFixture, id: &str, applies: &str, body: &str) {
    let dir = fixture
        .paths
        .project_dir(fixture.host.project())
        .join("memory")
        .join("lessons");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{id}.md")),
        format!(
            "+++\nid = \"{id}\"\nkind = \"lesson\"\ntitle = \"lesson {id}\"\napplies = \"{applies}\"\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"project:k:q0001\"]\naudience = \"both\"\nbackends = []\nevidence = [\"m00001\"]\n+++\n{body}"
        ),
    )
    .unwrap();
}

/// A fresh directory holding `context.json` built from the live session's
/// persisted projection with `patch` applied: legacy-shape fixtures must
/// never share a directory with the journalized live session.
fn legacy_variant(
    fixture: &crate::host::TestFixture,
    patch: impl FnOnce(&mut Value),
) -> std::path::PathBuf {
    let live = crate::context::ContextState::load(&context_path(fixture)).unwrap();
    let mut value: Value =
        serde_json::from_str(&live.persisted_projection_text().unwrap()).unwrap();
    patch(&mut value);
    let dir = std::env::temp_dir().join(format!("ruagent-fpvar-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("context.json");
    std::fs::write(&path, serde_json::to_string_pretty(&value).unwrap()).unwrap();
    path
}

fn context_path(fixture: &crate::host::TestFixture) -> std::path::PathBuf {
    fixture
        .paths
        .session_dir(fixture.host.project(), fixture.host.session_id())
        .join("context.json")
}

/// The memory-change notice texts persisted so far, in order.
fn persisted_notices(fixture: &crate::host::TestFixture) -> Vec<String> {
    let state = crate::context::ContextState::load(&context_path(fixture)).unwrap();
    state
        .messages()
        .iter()
        .filter(|message| {
            message
                .provenance
                .as_ref()
                .and_then(|p| p.item_type.as_deref())
                == Some(MEMORY_CHANGE_ITEM_TYPE)
        })
        .flat_map(|message| {
            message.blocks.iter().filter_map(|block| match block {
                CanonicalBlock::Text { text } => Some(text.clone()),
                _ => None,
            })
        })
        .collect()
}

fn stored_prefix(fixture: &crate::host::TestFixture) -> MemoryPrefix {
    crate::context::ContextState::load(&context_path(fixture))
        .unwrap()
        .memory_prefix()
        .clone()
}

/// The `<memory_snapshot>` prefix text of one captured anthropic wire,
/// wherever it landed inside the first user carrier.
fn anthropic_prefix(wire: &Value) -> Option<String> {
    wire["messages"].as_array()?.iter().find_map(|message| {
        message["content"].as_array()?.iter().find_map(|block| {
            block["text"]
                .as_str()
                .filter(|text| text.starts_with("<memory_snapshot>"))
                .map(str::to_owned)
        })
    })
}

fn anthropic_wire_text(wire: &Value) -> String {
    serde_json::to_string(&wire["messages"]).unwrap()
}

fn responses_prefix(wire: &Value) -> Option<String> {
    wire["input"].as_array()?.iter().find_map(|item| {
        (item["role"] == "developer")
            .then(|| item["content"].as_str())
            .flatten()
            .filter(|text| text.starts_with("<memory_snapshot>"))
            .map(str::to_owned)
    })
}

/// Publishes one wiki version with a caller-controlled page set and
/// summary — the multi-page fixture the change-detail tests need,
/// which the single-page `publish_wiki` helper above cannot express.
/// Each page gets a valid TOML header named after its slug.
fn publish_pages(
    fixture: &crate::host::TestFixture,
    run_id: &str,
    base: Option<u32>,
    pages: &[(String, String)],
    summary: &str,
) -> u32 {
    let mut page_map = std::collections::BTreeMap::new();
    for (slug, body) in pages {
        let header = crate::memory::WikiPageHeader {
            title: format!("page {slug}"),
            summary: format!("summary of {slug}"),
            listed: true,
            sources: vec![],
        };
        page_map.insert(
            slug.clone(),
            format!("+++\n{}+++\n{body}", toml::to_string(&header).unwrap()),
        );
    }
    memory_service(fixture)
        .commit_wiki_version(
            MemoryScope::Project,
            None,
            &crate::memory::WikiCommit {
                pages: page_map,
                consumed: std::collections::BTreeMap::new(),
                base,
                origin: "test".into(),
                run_id: run_id.into(),
                manifest_revision: 1,
                summary: summary.into(),
                reviewed_head: None,
            },
        )
        .expect("the publication commits")
        .version
}

/// The persisted memory-change notices with their full metadata —
/// text AND the parsed structured changes of each.
fn persisted_notice_changes(
    fixture: &crate::host::TestFixture,
) -> Vec<(String, crate::context::memory_prefix::MemoryChanges)> {
    let state = crate::context::ContextState::load(&context_path(fixture)).unwrap();
    state
        .messages()
        .iter()
        .filter(|message| {
            message
                .provenance
                .as_ref()
                .and_then(|p| p.item_type.as_deref())
                == Some(MEMORY_CHANGE_ITEM_TYPE)
        })
        .filter_map(|message| {
            let text = message
                .blocks
                .iter()
                .filter_map(|block| match block {
                    CanonicalBlock::Text { text } => Some(text.clone()),
                    _ => None,
                })
                .next()?;
            let changes = crate::context::memory_prefix::MemoryChanges::from_metadata(
                message.metadata.get("memory_change"),
            )?;
            Some((text, changes))
        })
        .collect()
}

/// Publishes one wiki version with a single listed page; returns the
/// committed version number.
fn publish_wiki(fixture: &crate::host::TestFixture, run_id: &str, base: Option<u32>) -> u32 {
    let header = crate::memory::WikiPageHeader {
        title: format!("page {run_id}"),
        summary: format!("summary {run_id}"),
        listed: true,
        sources: vec![],
    };
    let page = format!(
        "+++\n{}+++\nbody of {run_id}",
        toml::to_string(&header).unwrap()
    );
    let mut pages = std::collections::BTreeMap::new();
    pages.insert("main".to_owned(), page);
    memory_service(fixture)
        .commit_wiki_version(
            MemoryScope::Project,
            None,
            &crate::memory::WikiCommit {
                pages,
                consumed: std::collections::BTreeMap::new(),
                base,
                origin: "test".into(),
                run_id: run_id.into(),
                manifest_revision: 1,
                summary: "test".into(),
                reviewed_head: None,
            },
        )
        .expect("the publication commits")
        .version
}

// ── F1/F2: frozen prefix across real requests, both protocols ──────

/// §7.2: two real user inputs carry the SAME frozen prefix bytes; the
/// rule written between them arrives as a persistent tail notice, the
/// prefix itself never re-renders. Runs on both protocols through the
/// production prepare/dispatch chain.
async fn frozen_prefix_case(responses: bool) {
    let fixture = test_host_fixture();
    write_rule(&fixture, "u0007", "original rule quote");
    let (first, second) = if responses {
        (
            responses_done("first answer"),
            responses_done("second answer"),
        )
    } else {
        (
            anthropic_done("first answer"),
            anthropic_done("second answer"),
        )
    };
    let path = if responses {
        "/v1/responses"
    } else {
        "/v1/messages"
    };
    let mut server = ScriptedServer::serve(path, vec![first, second]);
    let endpoint = server.endpoint().to_owned();
    if responses {
        let mut model = build_responses(&fixture, &endpoint);
        dispatch(&mut model, &user("第一个问题"), &[])
            .await
            .expect("first dispatch succeeds");
    } else {
        let mut model = build_anthropic(&fixture, &endpoint);
        dispatch(&mut model, &user("第一个问题"), &[])
            .await
            .expect("first dispatch succeeds");
    }
    // The first sent request froze the prefix with the rule in it.
    let prefix = stored_prefix(&fixture);
    let MemoryPrefix::Frozen {
        text: frozen_text, ..
    } = &prefix
    else {
        panic!("the first sent request freezes the prefix: {prefix:?}");
    };
    assert!(
        frozen_text.contains("original rule quote"),
        "the frozen bytes carry the rule: {frozen_text}"
    );
    // Another session edits the rule between turns.
    write_rule(&fixture, "u0007", "revised rule quote");
    if responses {
        let mut model = build_responses(&fixture, &endpoint);
        dispatch(&mut model, &user("第二个问题"), &[])
            .await
            .expect("second dispatch succeeds");
    } else {
        let mut model = build_anthropic(&fixture, &endpoint);
        dispatch(&mut model, &user("第二个问题"), &[])
            .await
            .expect("second dispatch succeeds");
    }
    let captured: Vec<Value> = server
        .captured()
        .iter()
        .map(|body| serde_json::from_slice(body).unwrap())
        .collect();
    assert_eq!(captured.len(), 2, "exactly the scripted two requests");
    let first_prefix = if responses {
        responses_prefix(&captured[0])
    } else {
        anthropic_prefix(&captured[0])
    }
    .expect("the first wire carries a prefix");
    let second_prefix = if responses {
        responses_prefix(&captured[1])
    } else {
        anthropic_prefix(&captured[1])
    };
    assert_eq!(
        second_prefix.as_deref(),
        Some(first_prefix.as_str()),
        "two real inputs carry byte-identical frozen prefixes"
    );
    assert!(
        first_prefix.contains("original rule quote"),
        "the prefix holds the ORIGINAL bytes — never re-rendered"
    );
    // The change arrived as a persistent notice in the second wire only.
    let second_text = if responses {
        serde_json::to_string(&captured[1]["input"]).unwrap()
    } else {
        anthropic_wire_text(&captured[1])
    };
    assert!(
        second_text.contains("[Memory Change]") && second_text.contains("revised rule quote"),
        "the second wire's tail notice carries the new content: {second_text}"
    );
    let first_text = if responses {
        serde_json::to_string(&captured[0]["input"]).unwrap()
    } else {
        anthropic_wire_text(&captured[0])
    };
    assert!(
        !first_text.contains("[Memory Change]"),
        "the first wire carries no notice: everything was in the prefix"
    );
    // The notice persisted atomically with the sent request; the third
    // request would fold it — verified at the state level: exactly one
    // notice exists and its content is the rule line.
    let notices = persisted_notices(&fixture);
    assert_eq!(notices.len(), 1, "exactly one persistent notice");
    assert!(
        notices[0].contains("revised rule quote") && notices[0].contains("u0007"),
        "the notice names the updated rule: {}",
        notices[0]
    );
}

#[tokio::test]
async fn f1_frozen_prefix_identical_across_inputs_anthropic() {
    frozen_prefix_case(false).await;
}

#[tokio::test]
async fn f1_frozen_prefix_identical_across_inputs_responses() {
    frozen_prefix_case(true).await;
}

/// §7.2: an old V5 file whose empty snapshot converts to FrozenEmpty —
/// after reopening, a new rule travels as a tail notice and the wire
/// still carries NO prefix.
#[tokio::test]
async fn f2_empty_v5_snapshot_reopen_new_rule_notices_without_prefix() {
    let fixture = test_host_fixture();
    // Rewrite the fresh context file into the pre-prefix V5 shape: an
    // empty `memory_snapshot` plus the legacy refresh flag.
    let path = legacy_variant(&fixture, |value| {
        let object = value.as_object_mut().unwrap();
        object.remove("memory_prefix");
        object.insert(
            "memory_snapshot".into(),
            json!({"revision": 1, "resident": {"rules": [], "wikis": [], "warnings": []}}),
        );
        object.insert("memory_snapshot_refresh_pending".into(), json!(true));
    });
    // The conversion must not even load the old refresh flag as a
    // reason to unfreeze: the empty prefix is frozen empty.
    let state = crate::context::ContextState::load(&path).unwrap();
    assert!(
        matches!(state.memory_prefix(), MemoryPrefix::FrozenEmpty { .. }),
        "an empty V5 snapshot converts to FrozenEmpty: {:?}",
        state.memory_prefix()
    );
    // Reopen the runtime on the converted file exactly like a session
    // open does, mount memory and drive a real request.
    let runtime = crate::context::runtime::ContextRuntime::open(&path).unwrap();
    let shared = crate::context::shared_context(runtime);
    shared
        .lock()
        .unwrap()
        .mount_memory(memory_service(&fixture))
        .unwrap();
    write_rule(&fixture, "u0008", "post-reopen rule");
    let mut server = ScriptedServer::serve("/v1/messages", vec![anthropic_done("answer")]);
    let mut model = AnthropicMessagesModel::new(
        server.endpoint().to_owned(),
        "fixture-key".into(),
        "first".into(),
        100_000,
        10_000,
        None,
        Duration::from_secs(30),
        shared,
    )
    .unwrap();
    dispatch(&mut model, &user("reopened input"), &[])
        .await
        .expect("the dispatch succeeds");
    let wire: Value = serde_json::from_slice(&server.captured()[0]).unwrap();
    assert!(
        anthropic_prefix(&wire).is_none(),
        "a frozen-empty prefix sends no memory block"
    );
    let text = anthropic_wire_text(&wire);
    assert!(
        text.contains("[Memory Change]") && text.contains("post-reopen rule"),
        "the new rule travels as a tail notice: {text}"
    );
    drop(model);
}

/// §7.2: legacy conversions of the pre-entries era. (a) The indexes
/// shape reconstructs and freezes the exact original bytes. (b) Rows
/// without the entries array cannot be reconstructed — the session
/// becomes Unfrozen and freezes at its next send. (c) A row that is
//  malformed in a KNOWN shape is corruption: the load errors.
#[tokio::test]
async fn f3_legacy_snapshot_conversion_matrix() {
    let fixture = test_host_fixture();
    let path = context_path(&fixture);
    let base: Value = serde_json::from_str(
        &crate::context::ContextState::load(&path)
            .unwrap()
            .persisted_projection_text()
            .unwrap(),
    )
    .unwrap();
    let write_variant = |name: &str, resident: Value| -> std::path::PathBuf {
        let mut value = base.clone();
        let object = value.as_object_mut().unwrap();
        object.remove("memory_prefix");
        object.insert(
            "memory_snapshot".into(),
            json!({"revision": 1, "resident": resident}),
        );
        let dir =
            std::env::temp_dir().join(format!("ruagent-fpvar-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let variant = dir.join("context.json");
        std::fs::write(&variant, serde_json::to_string_pretty(&value).unwrap()).unwrap();
        variant
    };
    // (a) the oldest indexes era: the original wire bytes are the
    // full index objects serialized — reconstructed verbatim.
    let index = json!({"scope":"global","project_id":null,"rows":1,"text":"# 自动生成，请编辑条目文件\n\n- [f0001](facts/f0001.md) [Fact] archived sample — for review\n"});
    let project = json!({"scope":"project","project_id":"fixture","rows":0,"text":"# 自动生成，请编辑条目文件\n\n"});
    let oldest = json!({
        "rules": [],
        "indexes": [index.clone(), project.clone()],
        "warnings": []
    });
    let variant = write_variant("oldest", oldest);
    let state = crate::context::ContextState::load(&variant).unwrap();
    let MemoryPrefix::Frozen { text, .. } = state.memory_prefix() else {
        panic!(
            "the oldest indexes era freezes: {:?}",
            state.memory_prefix()
        );
    };
    let expected = format!(
        "[会话记忆快照资料；规则只限声明范围，不增加外部行动授权]\n[user_rules]\n[]\n[accepted_lessons]\n[]\n[global_index]\n{}\n[project_index]\n{}\n",
        serde_json::json!([index]),
        serde_json::json!([project])
    );
    assert_eq!(
        text, &expected,
        "the frozen bytes are exactly what the d9715f8-era rendering sent"
    );
    // (b) the entries era: reconstructed from entries rows.
    let entries_index = json!({"scope":"project","project_id":"k","rows":1,"text":"",
        "entries":[{"id":"f0001","line":"- [legacy fact](project:k:f0001) — old index line"}]});
    let entries_era = json!({
        "rules": [],
        "indexes": [entries_index],
        "warnings": []
    });
    let variant = write_variant("entries", entries_era);
    let state = crate::context::ContextState::load(&variant).unwrap();
    let MemoryPrefix::Frozen { text, .. } = state.memory_prefix() else {
        panic!("the entries era freezes: {:?}", state.memory_prefix());
    };
    assert!(
        text.starts_with("<memory_snapshot>\n")
            && text.contains("- [legacy fact](project:k:f0001) — old index line"),
        "the entries era renders the wrapped modern shape: {text}"
    );
    // (c) neither entries nor text anywhere: unreconstructible → Unfrozen.
    let bare = json!({
        "rules": [],
        "indexes": [{"scope":"global","project_id":null,"rows":0}],
        "warnings": []
    });
    let variant = write_variant("bare", bare);
    let state = crate::context::ContextState::load(&variant).unwrap();
    assert!(
        matches!(state.memory_prefix(), MemoryPrefix::Unfrozen),
        "a pre-material snapshot becomes Unfrozen: {:?}",
        state.memory_prefix()
    );
    // (d) null is simply a never-sent snapshot: Unfrozen.
    let path_null = path.with_file_name("context-null.json");
    let mut null_value = base.clone();
    let object = null_value.as_object_mut().unwrap();
    object.remove("memory_prefix");
    object.insert("memory_snapshot".into(), Value::Null);
    std::fs::write(
        &path_null,
        serde_json::to_string_pretty(&null_value).unwrap(),
    )
    .unwrap();
    let state = crate::context::ContextState::load(&path_null).unwrap();
    assert!(
        matches!(state.memory_prefix(), MemoryPrefix::Unfrozen),
        "a null snapshot is Unfrozen"
    );
    // (e) entries present with the WRONG TYPE: corruption, never a
    // silent unfreezing.
    let corrupted = json!({
        "rules": [],
        "indexes": [{"scope":"global","entries":"broken"}],
        "warnings": []
    });
    let variant = write_variant("corrupted", corrupted);
    let error = crate::context::ContextState::load(&variant)
        .err()
        .expect("wrong-typed entries are corruption");
    assert!(
        error.to_string().contains("memory snapshot"),
        "the corruption is reported as such: {error}"
    );
}

/// §7.2: the first-turn undo. The freeze commits before the first
/// request goes out; undoing that first turn rolls back its messages
/// and notice but the frozen prefix SURVIVES — the next request carries
/// the same bytes.
#[tokio::test]
async fn f4_first_turn_undo_keeps_the_frozen_prefix() {
    let fixture = test_host_fixture();
    write_rule(&fixture, "u0009", "undo-stable rule");
    let host = fixture.host.clone();
    // The undo point opens before anything happens, exactly like
    // start_turn does.
    let point = host.test_begin_undo_point(41);
    assert!(point, "the undo point is registered");
    // The first real request — a tool step of the SAME turn: input
    // commit, freeze. The mid-turn rule change lands after the freeze,
    // and the continuation carries it as the turn's notice.
    let server = ScriptedServer::serve(
        "/v1/messages",
        vec![
            anthropic_tool_call("c1"),
            anthropic_done("done"),
            anthropic_done("again"),
        ],
    );
    let mut model = build_anthropic(&fixture, server.endpoint());
    dispatch(&mut model, &user("first input"), &[])
        .await
        .expect("the first dispatch succeeds");
    write_rule(&fixture, "u0010", "mid-turn rule");
    model
        .append_tool_result(&crate::context::exchange::ToolResult {
            call_id: "c1".into(),
            output: "tool outcome".into(),
            is_error: false,
        })
        .unwrap();
    dispatch(&mut model, &[], &[])
        .await
        .expect("the continuation dispatch succeeds");
    let frozen = stored_prefix(&fixture);
    let MemoryPrefix::Frozen {
        text: frozen_before,
        ..
    } = frozen.clone()
    else {
        panic!("frozen: {frozen:?}");
    };
    assert_eq!(
        persisted_notices(&fixture).len(),
        1,
        "the mid-turn rule produced one persistent notice"
    );
    let messages_before = crate::context::ContextState::load(&context_path(&fixture))
        .unwrap()
        .messages()
        .len();
    // End the point as a stopped (undoable) turn and undo it.
    host.test_end_undo_point_stopped(41);
    host.undo_last_turn().expect("the undo runs");
    let after = crate::context::ContextState::load(&context_path(&fixture)).unwrap();
    assert!(
        after.messages().len() < messages_before,
        "the turn's messages rolled back"
    );
    assert!(
        persisted_notices(&fixture).is_empty(),
        "the turn's notice rolled back with it"
    );
    let MemoryPrefix::Frozen {
        text: frozen_after, ..
    } = after.memory_prefix()
    else {
        panic!(
            "the frozen prefix survives the undo: {:?}",
            after.memory_prefix()
        );
    };
    assert_eq!(
        &frozen_before, frozen_after,
        "the first-turn undo never re-renders the prefix"
    );
    // And the next real request — served independently — carries the
    // same bytes while the re-pending rule change notifies again.
    let mut server = ScriptedServer::serve("/v1/messages", vec![anthropic_done("again")]);
    let mut model = build_anthropic(&fixture, server.endpoint());
    dispatch(&mut model, &user("after undo"), &[])
        .await
        .expect("the post-undo dispatch succeeds");
    let wire: Value = serde_json::from_slice(&server.captured()[0]).unwrap();
    assert_eq!(
        anthropic_prefix(&wire).as_deref(),
        Some(frozen_before.as_str()),
        "the post-undo request carries the frozen bytes"
    );
    assert!(
        anthropic_wire_text(&wire).contains("mid-turn rule"),
        "the rolled-back notice is re-sent: it never reached the model"
    );
}

/// §7.2: the first network egress IS a maintenance request (the
/// ordinary shape never fit) — it freezes the prefix it carries; a rule
/// change and a reopen later, the next ordinary request carries those
/// same bytes.
#[tokio::test]
async fn f5_first_send_maintenance_freezes_then_reopen_matches() {
    let fixture = test_host_fixture();
    write_rule(&fixture, "u0011", "maintenance-era rule");
    // A giant filler tool makes the ordinary shape unaffordable while
    // the restricted shape (maintenance tools only) fits.
    let filler = crate::model::wire::tools::ToolDefinition {
        name: "file_read".into(),
        description: "y".repeat(600_000),
        parameters: json!({"type":"object","properties":{}}),
    };
    let compress = crate::model::wire::tools::ToolDefinition {
        name: "compress_context".into(),
        description: "compress ranges".into(),
        parameters: json!({"type":"object","properties":{}}),
    };
    let mut server = ScriptedServer::serve("/v1/messages", vec![anthropic_done("done")]);
    let mut model = build_anthropic(&fixture, server.endpoint());
    model.context().lock().unwrap().configure_model(
        "fixture".into(),
        crate::context::request_budget::BudgetConfig {
            context_window: 100000,
            max_input_tokens: 90000,
            max_output_tokens: 10000,
        },
        false,
        None,
    );
    dispatch(
        &mut model,
        &user("first input"),
        &[filler.clone(), compress.clone()],
    )
    .await
    .expect("the maintenance fallback dispatch succeeds");
    let frozen = stored_prefix(&fixture);
    let MemoryPrefix::Frozen {
        text: frozen_text, ..
    } = frozen.clone()
    else {
        panic!("the first egress — even restricted — freezes: {frozen:?}");
    };
    assert!(
        frozen_text.contains("maintenance-era rule"),
        "the maintenance request's own prefix is what froze"
    );
    let wire: Value = serde_json::from_slice(&server.captured()[0]).unwrap();
    assert_eq!(
        anthropic_prefix(&wire).as_deref(),
        Some(frozen_text.as_str()),
        "the frozen bytes are exactly what the restricted wire carried"
    );
    // Change the rule, reopen the runtime from disk (the session-open
    // path) and send an ordinary request: same frozen bytes, notice at
    // the tail.
    write_rule(&fixture, "u0011", "post-reopen revision");
    let reopened = crate::context::runtime::ContextRuntime::open(&context_path(&fixture)).unwrap();
    let shared = crate::context::shared_context(reopened);
    shared
        .lock()
        .unwrap()
        .mount_memory(memory_service(&fixture))
        .unwrap();
    let mut server = ScriptedServer::serve("/v1/messages", vec![anthropic_done("ordinary")]);
    let mut model = AnthropicMessagesModel::new(
        server.endpoint().to_owned(),
        "fixture-key".into(),
        "first".into(),
        100_000,
        10_000,
        None,
        Duration::from_secs(30),
        shared,
    )
    .unwrap();
    dispatch(&mut model, &user("ordinary input"), &[])
        .await
        .expect("the ordinary dispatch succeeds");
    let wire: Value = serde_json::from_slice(&server.captured()[0]).unwrap();
    assert_eq!(
        anthropic_prefix(&wire).as_deref(),
        Some(frozen_text.as_str()),
        "the reopen never re-renders: identical frozen bytes"
    );
    assert!(
        anthropic_wire_text(&wire).contains("post-reopen revision"),
        "the revision travels as a notice"
    );
}

/// §7.2: over-budget fallback — the ordinary candidate's notices never
/// persist; the maintenance request that actually goes out carries and
/// commits its own. Then a double-over-budget shape commits nothing,
/// and a bare preview commits nothing either.
#[tokio::test]
async fn f6_fallback_drops_ordinary_candidate_and_preview_commits_nothing() {
    let fixture = test_host_fixture();
    write_rule(&fixture, "u0012", "fallback rule v1");
    let filler = crate::model::wire::tools::ToolDefinition {
        name: "file_read".into(),
        description: "y".repeat(600_000),
        parameters: json!({"type":"object","properties":{}}),
    };
    let compress = crate::model::wire::tools::ToolDefinition {
        name: "compress_context".into(),
        description: "compress ranges".into(),
        parameters: json!({"type":"object","properties":{}}),
    };
    // Turn one (affordable): freeze the prefix. Then the rule changes.
    let mut server = ScriptedServer::serve("/v1/messages", vec![anthropic_done("one")]);
    let mut model = build_anthropic(&fixture, server.endpoint());
    dispatch(&mut model, &user("setup input"), &[])
        .await
        .expect("setup dispatch succeeds");
    server.captured();
    write_rule(&fixture, "u0012", "fallback rule v2");
    // Turn two: the ordinary shape cannot fit — only the restricted
    // maintenance request goes out.
    let mut server = ScriptedServer::serve("/v1/messages", vec![anthropic_done("two")]);
    let mut model = build_anthropic(&fixture, server.endpoint());
    model.context().lock().unwrap().configure_model(
        "fixture".into(),
        crate::context::request_budget::BudgetConfig {
            context_window: 100000,
            max_input_tokens: 90000,
            max_output_tokens: 10000,
        },
        false,
        None,
    );
    dispatch(
        &mut model,
        &user("tight input"),
        &[filler.clone(), compress.clone()],
    )
    .await
    .expect("the restricted fallback goes out");
    let wire: Value = serde_json::from_slice(&server.captured()[0]).unwrap();
    assert_eq!(
        wire["tools"].as_array().map(|tools| tools.len()),
        Some(1),
        "the sent request is the restricted one — compress_context only"
    );
    // The maintenance wire carries NO new notice (§2): the ordinary
    // candidate's copy never landed, and the restricted replacement is
    // notice-free by contract — the change stays pending for the next
    // ordinary shape.
    assert!(
        persisted_notices(&fixture).is_empty(),
        "no notice commits with a maintenance request"
    );
    assert!(
        !anthropic_wire_text(&wire).contains("[Memory Change]"),
        "the maintenance wire itself carries no notice"
    );
    // The next ordinary request — unrestricted shape again — carries
    // and commits the pending change exactly once.
    let server = ScriptedServer::serve("/v1/messages", vec![anthropic_done("ordinary again")]);
    let mut model = build_anthropic(&fixture, server.endpoint());
    dispatch(&mut model, &user("ordinary input"), &[])
        .await
        .expect("the ordinary dispatch succeeds");
    let notices = persisted_notices(&fixture);
    assert_eq!(
        notices.len(),
        1,
        "the pending change commits with the next ordinary request"
    );
    assert!(
        notices[0].contains("fallback rule v2"),
        "the notice carries the pending content: {}",
        notices[0]
    );
    // Double over-budget: even the restricted shape cannot fit — nothing
    // commits, no request goes out.
    write_rule(&fixture, "u0012", "fallback rule v3");
    let huge_compress = crate::model::wire::tools::ToolDefinition {
        name: "compress_context".into(),
        description: "z".repeat(600_000),
        parameters: json!({"type":"object","properties":{}}),
    };
    let mut server = ScriptedServer::serve("/v1/messages", vec![]);
    let mut model = build_anthropic(&fixture, server.endpoint());
    model.context().lock().unwrap().configure_model(
        "fixture".into(),
        crate::context::request_budget::BudgetConfig {
            context_window: 100000,
            max_input_tokens: 90000,
            max_output_tokens: 10000,
        },
        false,
        None,
    );
    let prepared = model.prepare_response(
        &user("doomed input"),
        &[huge_compress],
        &mut |_| {},
        &crate::stop_gate::StopGate::new(),
        crate::context::Origin::UserInput,
    );
    assert!(
        prepared.is_err()
            || model
                .dispatch(
                    prepared.unwrap(),
                    &mut |_| {},
                    &crate::stop_gate::StopGate::new()
                )
                .await
                .is_err(),
        "a restricted request that cannot fit blocks the turn"
    );
    assert!(
        server.captured().is_empty(),
        "no request ever went out for the blocked turn"
    );
    assert!(
        persisted_notices(&fixture)
            .iter()
            .all(|notice| !notice.contains("fallback rule v3")),
        "the blocked turn committed no notice"
    );
    // Preview alone persists nothing: no freeze flip, no notices.
    let before = std::fs::read(context_path(&fixture).with_extension("journal")).unwrap();
    let model = build_anthropic(&fixture, server.endpoint());
    model
        .preview(&[])
        .expect("the preview runs without committing");
    let after = std::fs::read(context_path(&fixture).with_extension("journal")).unwrap();
    assert_eq!(before, after, "a preview never touches context.json");
}

/// §7.2: the loaded-hash guard. State that moved between prepare and
/// dispatch refuses the whole send with RevisionConflict — nothing is
/// committed and no HTTP request leaves.
#[tokio::test]
async fn f7_loaded_hash_mismatch_refuses_the_send() {
    let fixture = test_host_fixture();
    let mut server = ScriptedServer::serve("/v1/messages", vec![]);
    let mut model = build_anthropic(&fixture, server.endpoint());
    let prepared = model
        .prepare_response(
            &user("prepared input"),
            &[],
            &mut |_| {},
            &crate::stop_gate::StopGate::new(),
            crate::context::Origin::UserInput,
        )
        .expect("preparation succeeds");
    // An interleaving commit — another writer landed between prepare
    // and dispatch (the input commit already persisted, so the hash
    // difference is real).
    fixture
        .host
        .context()
        .lock()
        .unwrap()
        .append_and_persist(&[ContextMessage {
            origin: Origin::RuntimeData,
            id: MessageId::new(0),
            role: ContextRole::User,
            blocks: vec![CanonicalBlock::Text {
                text: "interleaving commit".into(),
            }],
            provenance: None,
            raw_payload: None,
            metadata: Default::default(),
        }])
        .unwrap();
    let error = model
        .dispatch(prepared, &mut |_| {}, &crate::stop_gate::StopGate::new())
        .await
        .err()
        .expect("a moved context refuses the send");
    assert!(
        error.to_string().contains("RevisionConflict"),
        "the failure is the hash guard: {error}"
    );
    assert!(
        server.captured().is_empty(),
        "no request left the machine: {:?}",
        server.extra_connections()
    );
}

/// §7.2: notification semantics. A rule the session itself registered
//  (receipt folded) never notifies; the same write WITHOUT a receipt —
//  another session's — does, exactly once; a lesson's applies change
//  notifies; two concurrent writes arrive in one notice; five wiki
//  publications fold into one line.
#[tokio::test]
async fn f8_notification_semantics() {
    let fixture = test_host_fixture();
    let env_tool = {
        let query = std::sync::Arc::new(crate::context::query_service::QueryService::new(
            fixture.paths.clone(),
            fixture.host.project().clone(),
        ));
        crate::tool::MemoryTool::new(
            memory_service(&fixture),
            fixture.host.context().clone(),
            query,
        )
    };
    // A real user input exists so quote_ref resolves — the fixture host
    // has none yet; append one directly.
    fixture
        .host
        .context()
        .lock()
        .unwrap()
        .append_input_and_prepare(&[ContextMessage {
            origin: Origin::UserInput,
            id: MessageId::new(0),
            role: ContextRole::User,
            blocks: vec![CanonicalBlock::Text {
                text: "memory fixture user input".into(),
            }],
            provenance: None,
            raw_payload: None,
            metadata: Default::default(),
        }])
        .unwrap();
    // Freeze with one baseline rule already in place.
    write_rule(&fixture, "u0007", "frozen baseline");
    let mut server = ScriptedServer::serve(
        "/v1/messages",
        vec![
            anthropic_done("one"),
            anthropic_done("two"),
            anthropic_done("three"),
        ],
    );
    let endpoint = server.endpoint().to_owned();
    let mut model = build_anthropic(&fixture, &endpoint);
    dispatch(&mut model, &user("setup"), &[]).await.unwrap();
    // The session itself registers a user rule through the real
    // memory_write tool — and its receipt lands in the history exactly
    // like a production turn's would.
    let written = crate::tool::Tool::execute(
        &env_tool,
        &json!({
            "scope": "project", "op": "create",
            "entry": {
                "kind": "user_rule", "title": "self rule", "status": "active",
                "sources": ["m00001"], "body": "self rule body",
                "quote": "memory fixture user input",
                "quote_ref": "m00001", "why_long_term": "long term", "audience": "both"
            },
            "reason": "f8 self registration",
        })
        .to_string(),
    )
    .await
    .expect("the self registration writes");
    let output: Value = serde_json::from_str(&written).unwrap();
    assert!(output["registration"].is_object(), "{output}");
    // The model's own call and result, appended in the exact shape a
    // production turn persists them.
    fixture
        .host
        .context()
        .lock()
        .unwrap()
        .append_and_persist(&[
            ContextMessage {
                origin: Origin::ModelOutput,
                id: MessageId::new(0),
                role: ContextRole::Assistant,
                blocks: vec![CanonicalBlock::ToolUse {
                    name: "memory_write".into(),
                    call_id: "self-write-call".into(),
                    input: json!({}),
                }],
                provenance: Some(crate::context::ContextProvenance {
                    provider: "anthropic_messages".into(),
                    item_type: Some("message".into()),
                }),
                raw_payload: None,
                metadata: Default::default(),
            },
            ContextMessage {
                origin: Origin::ToolOutput,
                id: MessageId::new(0),
                role: ContextRole::Tool,
                blocks: vec![CanonicalBlock::ToolResult {
                    call_id: "self-write-call".into(),
                    content: json!(written),
                    is_error: Some(false),
                }],
                provenance: None,
                raw_payload: None,
                metadata: Default::default(),
            },
        ])
        .unwrap();
    // Another session writes a rule (no receipt here) and edits a
    // lesson's applies.
    write_rule(&fixture, "u0020", "other session rule");
    write_lesson(&fixture, "e0001", "when testing", "lesson body");
    // Request two: the other session's rule AND the new lesson notify —
    // the self-written one must NOT.
    dispatch(&mut model, &user("second"), &[]).await.unwrap();
    // Request three without any further change: nothing re-notifies.
    dispatch(&mut model, &user("third"), &[]).await.unwrap();
    let captured: Vec<Value> = server
        .captured()
        .iter()
        .map(|body| serde_json::from_slice(body).unwrap())
        .collect();
    assert_eq!(captured.len(), 3);
    let second_text = anthropic_wire_text(&captured[1]);
    assert!(
        second_text.contains("other session rule"),
        "the foreign registration notifies: {second_text}"
    );
    assert!(
        second_text.contains("when testing"),
        "the lesson applies travels in the notice object: {second_text}"
    );
    assert!(
        !second_text.contains("self rule body"),
        "the session's own registered rule never re-notifies — \
         the receipt already told the model: {second_text}"
    );
    let third_text = anthropic_wire_text(&captured[2]);
    assert_eq!(
        third_text.matches("[Memory Change]").count(),
        second_text.matches("[Memory Change]").count(),
        "the third wire carries the SAME single historical notice — nothing new: {third_text}"
    );
    assert_eq!(
        persisted_notices(&fixture).len(),
        1,
        "exactly one notice ever committed for these changes"
    );
    // Two concurrent foreign writes land in ONE notice; five wiki
    // publications land in ONE line naming the latest version.
    write_rule(&fixture, "u0009", "concurrent one");
    write_rule(&fixture, "u0010", "concurrent two");
    let mut server = ScriptedServer::serve("/v1/messages", vec![anthropic_done("four")]);
    let mut model = build_anthropic(&fixture, server.endpoint());
    for index in 1..=5u32 {
        publish_wiki(
            &fixture,
            &format!("f8-run{index}"),
            (index > 1).then_some(index - 1),
        );
    }
    dispatch(&mut model, &user("fourth"), &[]).await.unwrap();
    let wire: Value = serde_json::from_slice(&server.captured()[0]).unwrap();
    let text = anthropic_wire_text(&wire);
    assert!(
        text.contains("concurrent one") && text.contains("concurrent two"),
        "both registrations arrive: {text}"
    );
    // The NEW notice (the second one ever persisted) carries both rules
    // on its one rule line and one wiki line for all five publications.
    let notices = persisted_notices(&fixture);
    assert_eq!(notices.len(), 2, "one notice per changed request");
    let new_notice = &notices[1];
    assert_eq!(
        new_notice.matches("[Memory Change]").count(),
        1,
        "both concurrent rules share ONE rule line: {new_notice}"
    );
    assert!(
        new_notice.contains("concurrent one") && new_notice.contains("concurrent two"),
        "both rules in it: {new_notice}"
    );
    assert_eq!(
        new_notice.matches("[wiki]").count(),
        1,
        "five publications fold into one wiki line: {new_notice}"
    );
    assert!(
        new_notice.contains("updated to v0005"),
        "the line names the latest version: {new_notice}"
    );
}

/// §7.2: a continuation step (empty input) places the notice after the
//  tool result in both protocols' wire shapes.
#[tokio::test]
async fn f9_continuation_notice_after_tool_result() {
    let fixture = test_host_fixture();
    write_rule(&fixture, "u0007", "baseline");
    let mut server = ScriptedServer::serve(
        "/v1/messages",
        vec![anthropic_tool_call("call-1"), anthropic_done("done")],
    );
    let endpoint = server.endpoint().to_owned();
    let mut model = build_anthropic(&fixture, &endpoint);
    dispatch(&mut model, &user("start"), &[]).await.unwrap();
    model
        .append_tool_result(&crate::context::exchange::ToolResult {
            call_id: "call-1".into(),
            output: "compressed outcome".into(),
            is_error: false,
        })
        .unwrap();
    write_rule(&fixture, "u0008", "continuation rule");
    // The continuation: no new user input at all.
    dispatch(&mut model, &[], &[]).await.unwrap();
    let captured: Vec<Value> = server
        .captured()
        .iter()
        .map(|body| serde_json::from_slice(body).unwrap())
        .collect();
    let wire = anthropic_wire_text(&captured[1]);
    let result_at = wire
        .find("compressed outcome")
        .expect("tool result present");
    let notice_at = wire.find("[Memory Change]").expect("notice present");
    assert!(
        notice_at > result_at,
        "the notice lands after the tool result in the merged carrier"
    );

    // Same shape on the responses protocol: the function_call_output
    // stays verbatim and the notice opens a fresh user message after it.
    let fixture = test_host_fixture();
    write_rule(&fixture, "u0007", "baseline");
    let mut server = ScriptedServer::serve(
        "/v1/responses",
        vec![responses_tool_call("call-1"), responses_done("done")],
    );
    let endpoint = server.endpoint().to_owned();
    let mut model = build_responses(&fixture, &endpoint);
    dispatch(&mut model, &user("start"), &[]).await.unwrap();
    model
        .append_tool_result(&crate::context::exchange::ToolResult {
            call_id: "call-1".into(),
            output: "compressed outcome".into(),
            is_error: false,
        })
        .unwrap();
    write_rule(&fixture, "u0008", "continuation rule");
    dispatch(&mut model, &[], &[]).await.unwrap();
    let captured: Vec<Value> = server
        .captured()
        .iter()
        .map(|body| serde_json::from_slice(body).unwrap())
        .collect();
    let input = captured[1]["input"].as_array().unwrap();
    let output_at = input
        .iter()
        .position(|item| item["type"] == "function_call_output")
        .expect("the output item is present");
    assert_eq!(input[output_at]["output"], json!("compressed outcome"));
    let notice_at = input
        .iter()
        .position(|item| {
            item["type"] == "message"
                && serde_json::to_string(&item["content"])
                    .unwrap()
                    .contains("[Memory Change]")
        })
        .expect("the notice message is present");
    assert!(
        notice_at > output_at,
        "the notice opens a fresh user message after the output"
    );
}

/// §7.2: HTTP 500 retry — the retried wire is byte-identical, and the
//  freeze/notice commit happened exactly once.
async fn retry_case(responses: bool) {
    let fixture = test_host_fixture();
    write_rule(&fixture, "u0007", "retry-rule");
    let error500 = "HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}";
    {
        let (path, ok) = if responses {
            ("/v1/responses", responses_done("recovered"))
        } else {
            ("/v1/messages", anthropic_done("recovered"))
        };
        let mut server = ScriptedServer::serve(path, vec![error500.to_owned(), ok]);
        let endpoint = server.endpoint().to_owned();
        let outcome = if responses {
            let mut model = build_responses(&fixture, &endpoint);
            dispatch(&mut model, &user("retry input"), &[]).await
        } else {
            let mut model = build_anthropic(&fixture, &endpoint);
            dispatch(&mut model, &user("retry input"), &[]).await
        };
        outcome.expect("the retry recovers");
        let captured = server.captured();
        assert_eq!(captured.len(), 2, "500 then retry");
        assert_eq!(
            captured[0], captured[1],
            "the retry reuses the exact same wire bytes"
        );
        let notices = persisted_notices(&fixture);
        assert!(
            notices.len() <= 1,
            "one commit across both attempts: {notices:?}"
        );
        assert!(
            matches!(
                stored_prefix(&fixture),
                MemoryPrefix::Frozen { .. } | MemoryPrefix::FrozenEmpty { .. }
            ),
            "frozen exactly once"
        );
    }
}

#[tokio::test]
async fn f10_http500_retry_sends_identical_bytes_anthropic() {
    retry_case(false).await;
}

#[tokio::test]
async fn f10_http500_retry_sends_identical_bytes_responses() {
    retry_case(true).await;
}

/// §7.2: a corrupted rule file is NOT a revocation — no notice — while
//  a real revocation notifies; compression that hides the notice makes
//  the next request re-send it.
#[tokio::test]
async fn f11_corruption_is_not_revocation_and_compressed_notices_resend() {
    let fixture = test_host_fixture();
    write_rule(&fixture, "u0007", "corruption victim");
    write_rule(&fixture, "u0008", "revocation victim");
    let mut server = ScriptedServer::serve(
        "/v1/messages",
        vec![
            anthropic_done("one"),
            anthropic_done("two"),
            anthropic_done("three"),
        ],
    );
    let endpoint = server.endpoint().to_owned();
    let mut model = build_anthropic(&fixture, &endpoint);
    dispatch(&mut model, &user("setup"), &[]).await.unwrap();
    // Corrupt u0007's file bytes; delete u0008's entirely.
    let rules = fixture
        .paths
        .project_dir(fixture.host.project())
        .join("memory")
        .join("user-rules");
    std::fs::write(rules.join("u0007.md"), "+++ not valid toml [").unwrap();
    std::fs::remove_file(rules.join("u0008.md")).unwrap();
    dispatch(&mut model, &user("second"), &[]).await.unwrap();
    let notices = persisted_notices(&fixture);
    // Corruption heals with DIFFERENT content → the third request
    // carries an update notice. All three requests are dispatched
    // before the server join — the join waits for the full script.
    write_rule(&fixture, "u0007", "healed content");
    dispatch(&mut model, &user("third"), &[]).await.unwrap();
    let captured: Vec<Value> = server
        .captured()
        .iter()
        .map(|body| serde_json::from_slice(body).unwrap())
        .collect();
    let second_text = anthropic_wire_text(&captured[1]);
    assert_eq!(notices.len(), 1, "one notice for the deletion");
    assert!(
        !notices[0].contains("u0007"),
        "a corrupted file is never reported as revoked: {}",
        notices[0]
    );
    assert!(
        notices[0].contains("Rules invalidated") && notices[0].contains("u0008"),
        "a genuinely deleted rule IS invalidated: {}",
        notices[0]
    );
    assert!(
        second_text.contains("[Memory File Errors]")
            || !second_text.contains("user-rules/u0007.md"),
        "the memory error line carries no absolute path: {second_text}"
    );
    // The error line, when present, names only the file — never the
    // machine-absolute path.
    if second_text.contains("[Memory File Errors]") {
        assert!(
            second_text.contains("u0007.md"),
            "the file name is enough: {second_text}"
        );
        assert!(
            !second_text.contains(fixture.paths.root().to_str().unwrap()),
            "no absolute path leaks: {second_text}"
        );
    }
    let third_text = anthropic_wire_text(&captured[2]);
    assert!(
        third_text.contains("healed content"),
        "the healed rule notifies its new content: {third_text}"
    );

    // Compressed-away notices resend. Fresh session: a foreign rule
    // notifies on request two; that notice is then compressed away; the
    // third request re-sends it.
    let fixture = test_host_fixture();
    write_rule(&fixture, "u0007", "resend baseline");
    let mut server = ScriptedServer::serve(
        "/v1/messages",
        vec![
            anthropic_done("one"),
            anthropic_done("two"),
            anthropic_tool_call("c-compress"),
            anthropic_done("four"),
        ],
    );
    let endpoint = server.endpoint().to_owned();
    let mut model = build_anthropic(&fixture, &endpoint);
    dispatch(&mut model, &user("setup"), &[]).await.unwrap();
    write_rule(&fixture, "u0008", "resend rule");
    dispatch(&mut model, &user("second"), &[]).await.unwrap();
    assert_eq!(persisted_notices(&fixture).len(), 1, "the notice committed");
    // The compress step: the tool call goes out; the compression itself
    // is applied through the real commit path covering the notice.
    dispatch(&mut model, &[], &[]).await.unwrap();
    // Compress the notice's range through the production validation.
    let (start_ref, end_ref) = {
        let context = fixture.host.context().lock().unwrap();
        let state = context.loaded_state();
        let notice = state
            .messages()
            .iter()
            .find(|message| {
                message
                    .provenance
                    .as_ref()
                    .and_then(|p| p.item_type.as_deref())
                    == Some(MEMORY_CHANGE_ITEM_TYPE)
            })
            .expect("the notice exists");
        let reference = state
            .message_ref_for(&notice.id)
            .expect("the notice has a ref");
        (reference.clone(), reference)
    };
    fixture
        .host
        .context()
        .lock()
        .unwrap()
        .compress_ranges(&[crate::context::transaction::RangeSpec {
            start_ref,
            end_ref,
            topic: "notice coverage".into(),
            state: vec!["notice was sent".into()],
            decisions: vec![],
            constraints: vec![],
            refs: vec![],
        }])
        .expect("the compression commits");
    model
        .append_tool_result(&crate::context::exchange::ToolResult {
            call_id: "c-compress".into(),
            output: "compressed".into(),
            is_error: false,
        })
        .unwrap();
    dispatch(&mut model, &user("fourth"), &[]).await.unwrap();
    let captured: Vec<Value> = server
        .captured()
        .iter()
        .map(|body| serde_json::from_slice(body).unwrap())
        .collect();
    let fourth_text = anthropic_wire_text(&captured[3]);
    assert!(
        fourth_text.contains("resend rule"),
        "the compressed-away notice is re-sent: {fourth_text}"
    );
    // Partial compression never re-renders the prefix: byte-identical
    // across every request of the session.
    let prefixes: Vec<Option<String>> = captured.iter().map(anthropic_prefix).collect();
    assert!(
        prefixes.windows(2).all(|pair| pair[0] == pair[1]),
        "compression never re-renders the frozen prefix"
    );
}

/// §7.2: a stop accepted before the first attempt — nothing persists:
/// no freeze, no notices, no HTTP request.
#[tokio::test]
async fn f13_stop_before_first_attempt_commits_nothing() {
    let fixture = test_host_fixture();
    write_rule(&fixture, "u0007", "stopped rule");
    let mut server = ScriptedServer::serve("/v1/messages", vec![]);
    let mut model = build_anthropic(&fixture, server.endpoint());
    let prepared = model
        .prepare_response(
            &user("stopped input"),
            &[],
            &mut |_| {},
            &crate::stop_gate::StopGate::new(),
            crate::context::Origin::UserInput,
        )
        .expect("preparation succeeds");
    let stop = crate::stop_gate::StopGate::new();
    stop.request_stop(crate::stop_gate::StopCause::ManualStop);
    let before = std::fs::read(context_path(&fixture).with_extension("journal")).unwrap();
    let error = model
        .dispatch(prepared, &mut |_| {}, &stop)
        .await
        .err()
        .expect("a stopped gate rejects the first attempt");
    assert!(
        error.to_string().contains("stop"),
        "the stop is reported: {error}"
    );
    assert!(
        server.captured().is_empty(),
        "no request ever left the machine"
    );
    let after = std::fs::read(context_path(&fixture).with_extension("journal")).unwrap();
    assert_eq!(
        before, after,
        "a stop before the first attempt persists nothing — no freeze, no notices"
    );
    assert!(
        matches!(stored_prefix(&fixture), MemoryPrefix::Unfrozen),
        "still unfrozen"
    );
}

/// Round-3: a wikis-era record in the IDENTIFIED production format
/// that is missing its required entries is corruption — the load
/// errors immediately and neither backend sends a request. The
/// resident here is a REAL production `resident()` capture (one
/// published wiki version), not a hand-built shape.
#[tokio::test]
async fn f14_identified_wiki_era_missing_entries_is_corruption() {
    let fixture = test_host_fixture();
    assert_eq!(publish_wiki(&fixture, "original", None), 1);
    let mut resident = memory_service(&fixture).resident().unwrap();
    let project = resident["wikis"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|wiki| wiki["scope"] == "project")
        .unwrap();
    assert_eq!(project["version"], 1, "a real publication");
    assert!(
        !project["entries"].as_array().unwrap().is_empty(),
        "the production resident carries entries rows"
    );
    assert!(project["content_version"].is_string());
    project.as_object_mut().unwrap().remove("entries");
    let path = legacy_variant(&fixture, |value| {
        let object = value.as_object_mut().unwrap();
        object.remove("memory_prefix");
        object.insert(
            "memory_snapshot".into(),
            json!({"revision": 7, "resident": resident}),
        );
    });
    let error = crate::context::ContextState::load(&path)
        .err()
        .expect("an identified wiki-era record missing its entries is damaged");
    assert!(
        error.to_string().contains("entries"),
        "the corruption names the missing structure: {error}"
    );
    // Neither backend can open the runtime, let alone send a request:
    // the load failure is immediate, never a silent unfreezing.
    for responses in [false, true] {
        let opened = crate::context::runtime::ContextRuntime::open(&path);
        assert!(
            opened.is_err(),
            "responses={responses}: the runtime refuses the corrupted file"
        );
    }
}

/// Round-3: a non-object scope record inside an otherwise valid
/// production wikis array is corruption — the load errors.
#[tokio::test]
async fn f15_non_object_wiki_scope_record_is_corruption() {
    let fixture = test_host_fixture();
    let resident = memory_service(&fixture).resident().unwrap();
    assert!(
        resident["wikis"].as_array().unwrap().len() >= 2,
        "global and project scopes both exist in a production resident"
    );
    // Control: the unmodified production resident converts cleanly.
    let write_legacy = |resident: &Value, name: &str| -> std::path::PathBuf {
        legacy_variant(&fixture, |value| {
            let object = value.as_object_mut().unwrap();
            object.remove("memory_prefix");
            object.insert(
                "memory_snapshot".into(),
                json!({"revision": 2, "resident": resident}),
            );
            let _ = name;
        })
    };
    let good = write_legacy(&resident, "f15-good");
    assert!(
        crate::context::ContextState::load(&good).is_ok(),
        "the untouched production resident converts"
    );
    let mut corrupted = resident.clone();
    corrupted["wikis"][1] = json!("corrupted scope record");
    let bad = write_legacy(&corrupted, "f15-bad");
    let error = crate::context::ContextState::load(&bad)
        .err()
        .expect("a non-object scope record is corrupt in the identified format");
    assert!(
        error.to_string().contains("scope record"),
        "the corruption names the broken record: {error}"
    );
}

/// Round-3 counterpart: the pre-entries indexes leniency stands — a
/// historically real shape that lacks the reconstruction material
/// (neither entries rows nor the raw index text) converts to Unfrozen
/// and freezes freshly at its next sent request, on both backends.
#[tokio::test]
async fn f16_pre_material_indexes_stay_unfrozen() {
    for responses in [false, true] {
        let fixture = test_host_fixture();
        let mut patched: Option<Value> = None;
        let path = legacy_variant(&fixture, |value| {
            let object = value.as_object_mut().unwrap();
            object.remove("memory_prefix");
            object.insert(
                "memory_snapshot".into(),
                json!({"revision": 2, "resident": {
                    "rules": [],
                    "indexes": [{"scope":"global","project_id":null,"rows":0}],
                    "warnings": []
                }}),
            );
            patched = Some(value.clone());
        });
        // The legacy file is a separate path — rewriting the live
        // context in place would trip the loaded-hash guard, exactly
        // as it should.
        let legacy = path.with_file_name(format!("legacy-f16-{responses}.json"));
        std::fs::write(
            &legacy,
            serde_json::to_string_pretty(&patched.expect("the patch ran")).unwrap(),
        )
        .unwrap();
        let state = crate::context::ContextState::load(&legacy).unwrap();
        assert!(
            matches!(state.memory_prefix(), MemoryPrefix::Unfrozen),
            "pre-material indexes defer to Unfrozen"
        );
        write_rule(&fixture, "u0003", "post-defer rule");
        let server = ScriptedServer::serve(
            if responses {
                "/v1/responses"
            } else {
                "/v1/messages"
            },
            vec![if responses {
                responses_done("ok")
            } else {
                anthropic_done("ok")
            }],
        );
        let endpoint = server.endpoint().to_owned();
        let runtime = crate::context::runtime::ContextRuntime::open(&legacy).unwrap();
        let shared = crate::context::shared_context(runtime);
        shared
            .lock()
            .unwrap()
            .mount_memory(memory_service(&fixture))
            .unwrap();
        let outcome = if responses {
            let mut model = ResponsesModel::new(
                endpoint,
                "fixture-key".into(),
                "first".into(),
                100_000,
                10_000,
                Duration::from_secs(30),
                shared,
            )
            .unwrap();
            dispatch(&mut model, &user("deferred send"), &[]).await
        } else {
            let mut model = AnthropicMessagesModel::new(
                endpoint,
                "fixture-key".into(),
                "first".into(),
                100_000,
                10_000,
                None,
                Duration::from_secs(30),
                shared,
            )
            .unwrap();
            dispatch(&mut model, &user("deferred send"), &[]).await
        };
        outcome.expect("the deferred session freezes at its next send");
        let frozen = crate::context::ContextState::load(&legacy)
            .unwrap()
            .memory_prefix()
            .clone();
        assert!(
            matches!(frozen, MemoryPrefix::Frozen { .. }),
            "the next real send freezes the fresh prefix"
        );
    }
}

/// §7.2: remote history redaction — hot and cold projections both —
//  and the export: no global content, bindings rebuilt, import succeeds.
#[tokio::test]
async fn f12_remote_redaction_and_export() {
    let fixture = test_host_fixture();
    // A global rule whose content is long enough to hit the content
    // store (>128 bytes) and unique enough to grep for.
    let secret_text = format!("global-only-development-preference-{}", "x".repeat(200));
    let global_rules = fixture.paths.root().join("memory").join("user-rules");
    std::fs::create_dir_all(&global_rules).unwrap();
    std::fs::write(
        global_rules.join("u0001.md"),
        format!(
            "+++\nid = \"u0001\"\nkind = \"user_rule\"\ntitle = \"global rule\"\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\nquote = \"{secret_text}\"\nquote_ref = \"m00001\"\nwhy_long_term = \"lasting\"\naudience = \"both\"\n+++\nbody"
        ),
    )
    .unwrap();
    // Freeze with the global rule in the prefix; then CHANGE it so the
    // notice carries the global body too.
    let server = ScriptedServer::serve(
        "/v1/messages",
        vec![anthropic_done("one"), anthropic_done("two")],
    );
    let endpoint = server.endpoint().to_owned();
    let mut model = build_anthropic(&fixture, &endpoint);
    dispatch(&mut model, &user("setup"), &[]).await.unwrap();
    {
        let prefix = stored_prefix(&fixture);
        let MemoryPrefix::Frozen { text, .. } = &prefix else {
            panic!("frozen: {prefix:?}");
        };
        assert!(
            text.contains(&secret_text),
            "the local prefix carries the global rule (locally fine)"
        );
    }
    std::fs::write(
        global_rules.join("u0001.md"),
        format!(
            "+++\nid = \"u0001\"\nkind = \"user_rule\"\ntitle = \"global rule\"\nstatus = \"active\"\nupdated = \"2025-01-02T00:00:00Z\"\nsources = [\"m00001\"]\nquote = \"revised-{secret_text}\"\nquote_ref = \"m00001\"\nwhy_long_term = \"lasting\"\naudience = \"both\"\n+++\nbody"
        ),
    )
    .unwrap();
    dispatch(&mut model, &user("second"), &[]).await.unwrap();
    let notices = persisted_notices(&fixture);
    assert_eq!(notices.len(), 1, "the global change notified once");
    assert!(
        notices[0].contains(&format!("revised-{secret_text}")),
        "locally the notice carries the content"
    );
    let state = crate::context::ContextState::load(&context_path(&fixture)).unwrap();
    // Both projections, hot-style (same state object the host runtime
    // holds) and cold-style (freshly loaded): identical redaction.
    for (label, page) in [
        (
            "hot",
            crate::host::project_history_redacted(&state, None, 100),
        ),
        (
            "cold",
            crate::host::project_history_redacted(
                &crate::context::ContextState::load(&context_path(&fixture)).unwrap(),
                None,
                100,
            ),
        ),
    ] {
        let text = format!("{page:?}");
        assert!(
            !text.contains(&secret_text),
            "{label}: no global content in the remote projection"
        );
        assert!(
            text.contains(crate::context::memory_prefix::GLOBAL_REDACTED),
            "{label}: the placeholder keeps the message visible"
        );
    }
    // An unrecognized notice — one whose structured metadata this
    // version cannot parse — collapses to the placeholder in the
    // remote projection while the message and its id stay visible,
    // and no metadata or original text ever leaves.
    let mut foreign = state.clone();
    foreign
        .append_canonical_records(&[ContextMessage {
            origin: Origin::RuntimeData,
            id: MessageId::new(0),
            role: ContextRole::User,
            blocks: vec![CanonicalBlock::Text {
                text: format!("[Memory Change] hand-written notice carrying {secret_text}"),
            }],
            provenance: Some(crate::context::ContextProvenance {
                provider: "ruagent_context".into(),
                item_type: Some(MEMORY_CHANGE_ITEM_TYPE.into()),
            }),
            raw_payload: None,
            metadata: Default::default(),
        }])
        .unwrap();
    let foreign_id = foreign.messages().last().unwrap().id;
    let foreign_ref = foreign.message_ref_for(&foreign_id).unwrap();
    let redacted = crate::host::project_history_redacted(&foreign, None, 200);
    let row = redacted
        .rows
        .iter()
        .find(|row| {
            format!("{row:?}").contains(&foreign_id.value().to_string())
                && format!("{row:?}").contains("unrecognized memory-change notice")
        })
        .unwrap_or_else(|| panic!("the unrecognized notice row is the placeholder: {redacted:?}"));
    let row_text = format!("{row:?}");
    assert!(
        !row_text.contains(&secret_text),
        "the original text never leaves: {row_text}"
    );
    // The export projection drops the metadata too.
    let exported_state = foreign.export_value().unwrap();
    let exported_text = serde_json::to_string(&exported_state).unwrap();
    assert!(
        exported_text.contains(crate::context::memory_prefix::UNRECOGNIZED_NOTICE),
        "the export carries the placeholder"
    );
    assert!(
        !exported_text.contains(&secret_text),
        "no byte of the export carries the hand-written content"
    );
    assert!(
        exported_text.contains(&foreign_ref),
        "the message ref survives: the message identity is preserved"
    );
    let local = format!("{:?}", crate::host::project_history(&state, None, 100));
    assert!(
        local.contains(&format!("revised-{secret_text}")),
        "the LOCAL projection is untouched"
    );
    // The export: every byte of the file is free of the global content
    // — including the content store's objects — and the archive
    // imports cleanly.
    let export_target = fixture
        .project_root
        .join(format!("export-{}.json", uuid::Uuid::new_v4()));
    crate::session::export(
        &fixture.paths,
        fixture.host.project(),
        fixture.host.session_id(),
        &export_target,
    )
    .expect("the export writes");
    let bytes = std::fs::read(&export_target).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        !text.contains(&secret_text),
        "no byte of the export carries the >128-byte global content"
    );
    let exported: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        exported["context"]["memory_prefix"]["state"],
        json!("unfrozen"),
        "the export drops the frozen prefix"
    );
    assert!(
        exported["context"].get("memory_snapshot").is_none(),
        "no legacy snapshot key either"
    );
    let imported = crate::session::import(
        &fixture.paths,
        fixture.host.project(),
        &fixture.project_root,
        &export_target,
    )
    .expect("the redacted export imports");
    let imported_context = crate::context::ContextState::load(
        &fixture
            .paths
            .session_dir(fixture.host.project(), &imported.id)
            .join("context.json"),
    )
    .expect("the imported context loads");
    assert!(
        matches!(imported_context.memory_prefix(), MemoryPrefix::Unfrozen),
        "the import starts unfrozen"
    );
}

// ── P1/A5: user rules carry the applies note through the prefix, the
// receipt fold and the notify diff ─────────────────────────────────

/// Writes one active user-rule file carrying a nonempty applies note —
/// the shape registration-time applicability produces on disk.
fn write_rule_with_applies(
    fixture: &crate::host::TestFixture,
    id: &str,
    quote: &str,
    applies: &str,
) {
    let dir = fixture
        .paths
        .project_dir(fixture.host.project())
        .join("memory")
        .join("user-rules");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{id}.md")),
        format!(
            "+++\nid = \"{id}\"\nkind = \"user_rule\"\ntitle = \"rule {id}\"\napplies = \"{applies}\"\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\nquote = \"{quote}\"\nquote_ref = \"m00001\"\nwhy_long_term = \"lasting\"\naudience = \"both\"\n+++\nrule body {id}"
        ),
    )
    .unwrap();
}

/// P1/A5: the unfrozen prefix carries the rule's applies note and its
/// verbatim quote — never the body the model wrote.
#[tokio::test]
async fn p1_user_rule_prefix_carries_quote_and_applies_not_body() {
    let fixture = test_host_fixture();
    write_rule_with_applies(&fixture, "u0007", "original rule quote", "仅在发布时");
    let mut server = ScriptedServer::serve("/v1/messages", vec![anthropic_done("answer")]);
    let mut model = build_anthropic(&fixture, server.endpoint());
    dispatch(&mut model, &user("first input"), &[])
        .await
        .expect("the dispatch succeeds");
    let wire: Value = serde_json::from_slice(&server.captured()[0]).unwrap();
    let prefix = anthropic_prefix(&wire).expect("the first wire carries the prefix");
    assert!(
        prefix.contains("\"applies\":\"仅在发布时\""),
        "the applies note travels with the rule object: {prefix}"
    );
    assert!(
        prefix.contains("original rule quote"),
        "the verbatim quote is the rule text: {prefix}"
    );
    assert!(
        !prefix.contains("rule body u0007"),
        "the written body never enters the prefix: {prefix}"
    );
}

/// P1/A5 anti-regression: a rule the session itself registers WITH an
/// applies note folds from its receipt into exactly the object the next
/// scan produces — the persistent notices never grow, and no wire ever
/// re-notifies it. (Before the change NEITHER side carried applies, so
/// the same test passed vacuously; it exists to catch a scan/fold
/// asymmetry introduced by the applies support itself.)
#[tokio::test]
async fn p1_registered_rule_with_applies_adds_no_notice() {
    let fixture = test_host_fixture();
    let env_tool = {
        let query = std::sync::Arc::new(crate::context::query_service::QueryService::new(
            fixture.paths.clone(),
            fixture.host.project().clone(),
        ));
        crate::tool::MemoryTool::new(
            memory_service(&fixture),
            fixture.host.context().clone(),
            query,
        )
    };
    // The quote must be a verbatim user-input substring.
    fixture
        .host
        .context()
        .lock()
        .unwrap()
        .append_input_and_prepare(&[ContextMessage {
            origin: Origin::UserInput,
            id: MessageId::new(0),
            role: ContextRole::User,
            blocks: vec![CanonicalBlock::Text {
                text: "memory fixture user input".into(),
            }],
            provenance: None,
            raw_payload: None,
            metadata: Default::default(),
        }])
        .unwrap();
    let mut server = ScriptedServer::serve(
        "/v1/messages",
        vec![
            anthropic_done("one"),
            anthropic_done("two"),
            anthropic_done("three"),
        ],
    );
    let endpoint = server.endpoint().to_owned();
    let mut model = build_anthropic(&fixture, &endpoint);
    dispatch(&mut model, &user("setup"), &[]).await.unwrap();
    let baseline_notices = persisted_notices(&fixture).len();
    assert_eq!(baseline_notices, 0, "an unchanged setup notifies nothing");
    // The session registers a user rule carrying applies through the
    // real memory_write tool, and the production-shaped receipt pair
    // lands in the history.
    let written = crate::tool::Tool::execute(
        &env_tool,
        &json!({
            "scope": "project", "op": "create",
            "entry": {
                "kind": "user_rule", "title": "self rule", "status": "active",
                "applies": "仅在发布时",
                "sources": ["m00001"], "body": "self rule body",
                "quote": "memory fixture user input",
                "quote_ref": "m00001", "why_long_term": "long term", "audience": "both"
            },
            "reason": "p1 self registration",
        })
        .to_string(),
    )
    .await
    .expect("the self registration writes");
    let output: Value = serde_json::from_str(&written).unwrap();
    assert_eq!(
        output["registration"]["applies"],
        json!("仅在发布时"),
        "the registration receipt carries the nonempty applies note: {output}"
    );
    fixture
        .host
        .context()
        .lock()
        .unwrap()
        .append_and_persist(&[
            ContextMessage {
                origin: Origin::ModelOutput,
                id: MessageId::new(0),
                role: ContextRole::Assistant,
                blocks: vec![CanonicalBlock::ToolUse {
                    name: "memory_write".into(),
                    call_id: "p1-self-write-call".into(),
                    input: json!({}),
                }],
                provenance: Some(crate::context::ContextProvenance {
                    provider: "anthropic_messages".into(),
                    item_type: Some("message".into()),
                }),
                raw_payload: None,
                metadata: Default::default(),
            },
            ContextMessage {
                origin: Origin::ToolOutput,
                id: MessageId::new(0),
                role: ContextRole::Tool,
                blocks: vec![CanonicalBlock::ToolResult {
                    call_id: "p1-self-write-call".into(),
                    content: json!(written),
                    is_error: Some(false),
                }],
                provenance: None,
                raw_payload: None,
                metadata: Default::default(),
            },
        ])
        .unwrap();
    // Two ordinary requests: neither the notice count nor the wire's
    // notice lines may grow — the receipt fold and the scan agree.
    dispatch(&mut model, &user("second"), &[]).await.unwrap();
    let notices_after_first = persisted_notices(&fixture).len();
    dispatch(&mut model, &user("third"), &[]).await.unwrap();
    let notices_after_second = persisted_notices(&fixture).len();
    assert_eq!(
        notices_after_first, baseline_notices,
        "the receipt-folded rule never notifies"
    );
    assert_eq!(
        notices_after_second, baseline_notices,
        "still nothing on the second follow-up request"
    );
    let captured: Vec<Value> = server
        .captured()
        .iter()
        .map(|body| serde_json::from_slice(body).unwrap())
        .collect();
    assert_eq!(captured.len(), 3);
    let first = anthropic_wire_text(&captured[0]);
    let second = anthropic_wire_text(&captured[1]);
    let third = anthropic_wire_text(&captured[2]);
    assert_eq!(
        second.matches("[Memory Change]").count(),
        first.matches("[Memory Change]").count(),
        "the first post-registration wire carries no more notice lines than before it"
    );
    assert_eq!(
        third.matches("[Memory Change]").count(),
        second.matches("[Memory Change]").count(),
        "and the follow-up still grows nothing"
    );
}

/// P1/A5: a frozen basis whose rule object lacks applies meets a scan
/// that now carries it — exactly one update notice, then silence: the
/// folded object agrees with the scan ever after.
#[tokio::test]
async fn p1_frozen_basis_without_applies_notifies_once() {
    let fixture = test_host_fixture();
    // Freeze with the applies-less shape — exactly what sessions frozen
    // before the upgrade carry in their basis.
    write_rule(&fixture, "u0007", "original rule quote");
    let mut server = ScriptedServer::serve(
        "/v1/messages",
        vec![
            anthropic_done("one"),
            anthropic_done("two"),
            anthropic_done("three"),
        ],
    );
    let endpoint = server.endpoint().to_owned();
    let mut model = build_anthropic(&fixture, &endpoint);
    dispatch(&mut model, &user("setup"), &[]).await.unwrap();
    // The SAME rule gains its applies note (the upgrade-era shape).
    write_rule_with_applies(&fixture, "u0007", "original rule quote", "仅在发布时");
    dispatch(&mut model, &user("second"), &[]).await.unwrap();
    let notices = persisted_notices(&fixture);
    assert_eq!(
        notices.len(),
        1,
        "exactly one notice for the applies change"
    );
    assert!(
        notices[0].contains("仅在发布时"),
        "the notice carries the updated object: {}",
        notices[0]
    );
    dispatch(&mut model, &user("third"), &[]).await.unwrap();
    assert_eq!(
        persisted_notices(&fixture).len(),
        1,
        "no second notice — the folded object agrees with the scan"
    );
    let captured: Vec<Value> = server
        .captured()
        .iter()
        .map(|body| serde_json::from_slice(body).unwrap())
        .collect();
    let third = anthropic_wire_text(&captured[2]);
    let second = anthropic_wire_text(&captured[1]);
    assert_eq!(
        third.matches("[Memory Change]").count(),
        second.matches("[Memory Change]").count(),
        "the historical notice replays verbatim — nothing new is appended"
    );
}

// ── P3/C3: wiki update notices carry the sanitized change detail ───

/// P3/C3: the model knew v1 (pages alpha, charlie); v2 updates alpha,
/// adds bravo and removes charlie with a custom summary. The one
/// persisted notice names the version, the summary and exactly those
/// three page changes — and its metadata carries the structured
/// detail.
#[tokio::test]
async fn p3_wiki_notice_names_summary_and_changed_pages() {
    let fixture = test_host_fixture();
    // v1 exists BEFORE the freeze so the model's notified basis knows
    // its content version.
    let v1 = publish_pages(
        &fixture,
        "p3-base",
        None,
        &[
            ("alpha".to_owned(), "alpha v1 body".to_owned()),
            ("charlie".to_owned(), "charlie v1 body".to_owned()),
        ],
        "first version",
    );
    assert_eq!(v1, 1);
    let server = ScriptedServer::serve(
        "/v1/messages",
        vec![anthropic_done("one"), anthropic_done("two")],
    );
    let endpoint = server.endpoint().to_owned();
    let mut model = build_anthropic(&fixture, &endpoint);
    dispatch(&mut model, &user("setup"), &[]).await.unwrap();
    // v2: alpha edited, bravo added, charlie removed.
    let v2 = publish_pages(
        &fixture,
        "p3-second",
        Some(1),
        &[
            ("alpha".to_owned(), "alpha v2 rewritten".to_owned()),
            ("bravo".to_owned(), "bravo v2 body".to_owned()),
        ],
        "reorganized pages s2",
    );
    assert_eq!(v2, 2);
    dispatch(&mut model, &user("second"), &[]).await.unwrap();
    let notices = persisted_notice_changes(&fixture);
    assert_eq!(notices.len(), 1, "one notice for the publication");
    let (text, changes) = &notices[0];
    assert!(
        text.contains("updated to v0002"),
        "the line names the notified version: {text}"
    );
    assert!(
        text.contains("reorganized pages s2"),
        "the line carries the sanitized summary: {text}"
    );
    assert!(
        text.contains("added bravo"),
        "the added page is named: {text}"
    );
    assert!(
        text.contains("updated alpha"),
        "the updated page is named: {text}"
    );
    assert!(
        text.contains("removed charlie"),
        "the removed page is named: {text}"
    );
    assert!(
        text.contains("Search with search_context"),
        "the retrieval guidance survives: {text}"
    );
    let detail = changes
        .wiki_details
        .iter()
        .find(|detail| detail.scope.starts_with("project:") && detail.version == 2)
        .expect("the metadata carries the detail");
    let pages = detail.pages.as_ref().expect("the diff was traced");
    assert_eq!(pages.added, vec!["bravo".to_owned()]);
    assert_eq!(pages.updated, vec!["alpha".to_owned()]);
    assert_eq!(pages.removed, vec!["charlie".to_owned()]);
    assert_eq!(detail.summary, "reorganized pages s2");
    // And nothing re-notifies on an unchanged follow-up: the folded
    // tuple matches the scan exactly like before the detail existed.
    let server = ScriptedServer::serve("/v1/messages", vec![anthropic_done("three")]);
    let mut model = build_anthropic(&fixture, server.endpoint());
    dispatch(&mut model, &user("third"), &[]).await.unwrap();
    assert_eq!(
        persisted_notice_changes(&fixture).len(),
        1,
        "no duplicate notification for an already-notified version"
    );
}

/// P3/C3: with no wiki at freeze time the model has no known content
/// version — the notice carries the summary alone and honestly omits
/// any page list rather than painting every page as new.
#[tokio::test]
async fn p3_unknown_basis_shows_summary_only() {
    let fixture = test_host_fixture();
    let server = ScriptedServer::serve(
        "/v1/messages",
        vec![anthropic_done("one"), anthropic_done("two")],
    );
    let endpoint = server.endpoint().to_owned();
    let mut model = build_anthropic(&fixture, &endpoint);
    dispatch(&mut model, &user("setup"), &[]).await.unwrap();
    // The project's first wiki appears only now: there is no ancestor
    // chain to compare against at all.
    publish_pages(
        &fixture,
        "p3-first",
        None,
        &[("alpha".to_owned(), "alpha body".to_owned())],
        "initial build s1",
    );
    dispatch(&mut model, &user("second"), &[]).await.unwrap();
    let notices = persisted_notice_changes(&fixture);
    assert_eq!(notices.len(), 1);
    let (text, changes) = &notices[0];
    assert!(
        text.contains("initial build s1"),
        "the summary still reports: {text}"
    );
    assert!(
        !text.contains("新增"),
        "no invented page list without a known basis: {text}"
    );
    let detail = changes
        .wiki_details
        .iter()
        .find(|detail| detail.scope.starts_with("project:"))
        .expect("the detail exists");
    assert!(
        detail.pages.is_none(),
        "pages honestly stay unknown: {detail:?}"
    );
    assert!(detail.error.is_none(), "this is not an error: {detail:?}");
}

/// P3/C3: the budget forecast never walks the ancestry — its candidate
/// carries the summary-only detail, while the real send computes the
/// full page diff. Both are the same candidate computation apart from
/// the detail depth, and the forecast wire omits exactly the slug list.
#[tokio::test]
async fn p3_forecast_skips_ancestor_pages() {
    let fixture = test_host_fixture();
    publish_pages(
        &fixture,
        "p3fc-base",
        None,
        &[
            ("alpha".to_owned(), "alpha v1".to_owned()),
            ("charlie".to_owned(), "charlie v1".to_owned()),
        ],
        "first",
    );
    let mut server = ScriptedServer::serve(
        "/v1/messages",
        vec![anthropic_done("one"), anthropic_done("two")],
    );
    let endpoint = server.endpoint().to_owned();
    let mut model = build_anthropic(&fixture, &endpoint);
    dispatch(&mut model, &user("setup"), &[]).await.unwrap();
    publish_pages(
        &fixture,
        "p3fc-second",
        Some(1),
        &[("alpha".to_owned(), "alpha v2".to_owned())],
        "second s2",
    );
    // The two detail depths of the same candidate: summary-only for
    // the forecast, full for the send.
    let (summary_detail, full_detail) = {
        let runtime = fixture.host.context().lock().unwrap();
        let forecast = runtime
            .memory_request_candidate(true, crate::context::memory_prefix::WikiDetail::SummaryOnly)
            .expect("the forecast candidate computes");
        let real = runtime
            .memory_request_candidate(true, crate::context::memory_prefix::WikiDetail::Full)
            .expect("the send candidate computes");
        let parse = |candidate: crate::context::memory_prefix::MemoryRequestCandidate| {
            let notice = candidate.notices.first().expect("the notice exists");
            crate::context::memory_prefix::MemoryChanges::from_metadata(
                notice.metadata.get("memory_change"),
            )
            .expect("the metadata parses")
        };
        (parse(forecast), parse(real))
    };
    let forecast_detail = summary_detail
        .wiki_details
        .iter()
        .find(|detail| detail.scope.starts_with("project:"))
        .expect("the forecast detail exists");
    assert!(
        forecast_detail.pages.is_none(),
        "the forecast never walks the ancestry: {forecast_detail:?}"
    );
    assert_eq!(forecast_detail.summary, "second s2");
    let send_detail = full_detail
        .wiki_details
        .iter()
        .find(|detail| detail.scope.starts_with("project:"))
        .expect("the send detail exists");
    assert!(
        send_detail.pages.is_some(),
        "the real send diffs the pages: {send_detail:?}"
    );
    // The forecast wire the prediction assembles carries the summary
    // but no slug list; the actually-sent wire carries both.
    model.preview(&[]).expect("the preview computes");
    let prediction = {
        let shared = fixture.host.context().clone();
        let mut runtime = shared.lock().unwrap();
        runtime.ensure_context_prediction().unwrap();
        runtime
            .test_prediction_wire()
            .map(|(wire, _)| wire.clone())
            .expect("an anthropic prediction assembles a wire")
    };
    let prediction_text = anthropic_wire_text(&prediction);
    assert!(
        prediction_text.contains("second s2"),
        "the forecast wire carries the summary: {prediction_text}"
    );
    assert!(
        !prediction_text.contains("removed charlie"),
        "the forecast wire omits the slug list: {prediction_text}"
    );
    dispatch(&mut model, &user("second"), &[]).await.unwrap();
    let captured: Vec<Value> = server
        .captured()
        .iter()
        .map(|body| serde_json::from_slice(body).unwrap())
        .collect();
    let sent = anthropic_wire_text(&captured[1]);
    assert!(
        sent.contains("removed charlie") && sent.contains("second s2"),
        "the real send carries the full detail: {sent}"
    );
}

/// P3/C3 end-to-end through export and re-import: a notice carrying
/// both a global-scope detail (long unique summary, slug and error
/// strings sized to hit the content store) and a project detail. The
/// remote projection, the export bytes, the rebuilt content store and
/// the re-imported context must be free of every global string while
/// the project summary survives.
#[tokio::test]
async fn p3_wiki_detail_redacted_through_export_and_import() {
    use crate::context::memory_prefix::{
        MemoryChanges, PageChanges, WikiUpdateDetail, notice_message,
    };
    let fixture = test_host_fixture();
    let server = ScriptedServer::serve("/v1/messages", vec![anthropic_done("one")]);
    let mut model = build_anthropic(&fixture, server.endpoint());
    dispatch(&mut model, &user("setup"), &[]).await.unwrap();
    // Unique, long marker strings — over 128 bytes so the export's
    // content store picks them up if they survive anywhere.
    let global_summary = format!("glsum-{}-end", "g".repeat(160));
    let global_slug = format!("glslug-{}", "s".repeat(160));
    let global_error = format!("glerr-{}-end", "e".repeat(160));
    let project_summary = format!("prsum-{}-end", "p".repeat(160));
    let mut changes = MemoryChanges::default();
    changes
        .wiki_updates
        .push(("global".to_owned(), 4, Some("gcv".to_owned())));
    changes
        .wiki_updates
        .push(("project:k".to_owned(), 2, Some("pcv".to_owned())));
    changes.wiki_details.push(WikiUpdateDetail {
        scope: "global".to_owned(),
        version: 4,
        summary: global_summary.clone(),
        pages: Some(PageChanges {
            added: vec![global_slug.clone()],
            updated: Vec::new(),
            removed: Vec::new(),
            more: 0,
        }),
        error: Some(global_error.clone()),
    });
    changes.wiki_details.push(WikiUpdateDetail {
        scope: "project:k".to_owned(),
        version: 2,
        summary: project_summary.clone(),
        pages: Some(PageChanges {
            added: vec!["project-page".to_owned()],
            updated: Vec::new(),
            removed: Vec::new(),
            more: 0,
        }),
        error: None,
    });
    // The notice rides the session through the real persist path, with
    // ids reassigned exactly like a committed candidate's.
    let notice = notice_message(crate::context::MessageId::new(0), "m-pending", &changes);
    fixture
        .host
        .context()
        .lock()
        .unwrap()
        .append_and_persist(&[notice])
        .unwrap();
    let state = crate::context::ContextState::load(&context_path(&fixture)).unwrap();
    // The remote projection carries nothing global of the detail.
    let redacted = format!(
        "{:?}",
        crate::host::project_history_redacted(&state, None, 100)
    );
    for forbidden in [&global_summary, &global_slug, &global_error] {
        assert!(
            !redacted.contains(forbidden),
            "the remote projection never carries the global detail: {forbidden}"
        );
    }
    assert!(
        redacted.contains("prsum-"),
        "the project summary survives the remote projection"
    );
    // The export: bytes, context tree and re-import all clean.
    let export_target = fixture
        .project_root
        .join(format!("export-p3-{}.json", uuid::Uuid::new_v4()));
    crate::session::export(
        &fixture.paths,
        fixture.host.project(),
        fixture.host.session_id(),
        &export_target,
    )
    .expect("the export writes");
    let bytes = std::fs::read(&export_target).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    for forbidden in [&global_summary, &global_slug, &global_error] {
        assert!(
            !text.contains(forbidden.as_str()),
            "no export byte carries the global detail string"
        );
    }
    let exported_value = state.export_value().unwrap();
    let exported_text = serde_json::to_string(&exported_value).unwrap();
    for forbidden in [&global_summary, &global_slug, &global_error] {
        assert!(
            !exported_text.contains(forbidden.as_str()),
            "the export projection drops the global detail"
        );
    }
    assert!(
        exported_text.contains("prsum-"),
        "the project detail survives the export"
    );
    let imported = crate::session::import(
        &fixture.paths,
        fixture.host.project(),
        &fixture.project_root,
        &export_target,
    )
    .expect("the redacted export imports");
    let imported_context = crate::context::ContextState::load(
        &fixture
            .paths
            .session_dir(fixture.host.project(), &imported.id)
            .join("context.json"),
    )
    .expect("the imported context loads");
    assert!(
        !imported_context.messages().is_empty(),
        "the import carries the session messages"
    );
    // The imported session's own remote projection stays clean and
    // keeps the project summary.
    let reprojected = format!(
        "{:?}",
        crate::host::project_history_redacted(&imported_context, None, 100)
    );
    for forbidden in [&global_summary, &global_slug, &global_error] {
        assert!(
            !reprojected.contains(forbidden.as_str()),
            "the re-imported projection stays free of the global detail"
        );
    }
    assert!(
        reprojected.contains("prsum-"),
        "the project detail round-trips through export and import"
    );
    // Beyond the projection: the imported RAW messages themselves —
    // the persisted text blocks and the memory_change metadata —
    // carry no byte of the global detail while keeping the project
    // summary. This inspects the message records directly, not any
    // rendering of them.
    let notice = imported_context
        .messages()
        .iter()
        .find(|message| crate::context::memory_prefix::is_memory_change_notice(message))
        .expect("the imported session keeps the notice message");
    let raw_block_text: String = notice
        .blocks
        .iter()
        .filter_map(|block| match block {
            CanonicalBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect();
    let raw_metadata = serde_json::to_string(
        &notice
            .metadata
            .get("memory_change")
            .expect("the notice keeps its structured metadata"),
    )
    .unwrap();
    for forbidden in [&global_summary, &global_slug, &global_error] {
        assert!(
            !raw_block_text.contains(forbidden.as_str()),
            "the imported text block carries no global detail: {forbidden}"
        );
        assert!(
            !raw_metadata.contains(forbidden.as_str()),
            "the imported metadata carries no global detail: {forbidden}"
        );
    }
    assert!(
        raw_block_text.contains("prsum-") && raw_metadata.contains("prsum-"),
        "the project summary survives in both the text and the metadata"
    );
    // The content store of the redacted export cannot reference the
    // dropped strings either — grep the raw file once more for the
    // store's object keys by content.
    let store_text = serde_json::to_string(&exported_value["content_store"]).unwrap();
    assert!(
        !store_text.contains(&global_summary)
            && !store_text.contains(&global_slug)
            && !store_text.contains(&global_error),
        "the rebuilt content store carries no global detail bytes"
    );
}

/// Drives the minimal two-request flow of the wiki-notice detail
/// tests: v1 of the project wiki exists, the first request freezes the
/// model's knowledge of it, `between` mutates the world (publishes,
/// corrupts), and the second request commits exactly one notice whose
/// project-scope detail the caller receives.
async fn wiki_detail_after_freeze(
    pages_v1: &[(String, String)],
    summary_v1: &str,
    between: impl FnOnce(&crate::host::TestFixture),
) -> (
    crate::host::TestFixture,
    crate::context::memory_prefix::WikiUpdateDetail,
    String,
) {
    let fixture = test_host_fixture();
    publish_pages(&fixture, "p3d-base", None, pages_v1, summary_v1);
    let server = ScriptedServer::serve(
        "/v1/messages",
        vec![anthropic_done("one"), anthropic_done("two")],
    );
    let endpoint = server.endpoint().to_owned();
    let mut model = build_anthropic(&fixture, &endpoint);
    dispatch(&mut model, &user("setup"), &[]).await.unwrap();
    between(&fixture);
    dispatch(&mut model, &user("second"), &[]).await.unwrap();
    let notices = persisted_notice_changes(&fixture);
    assert_eq!(notices.len(), 1, "one notice for the change");
    let (text, changes) = notices.into_iter().next().unwrap();
    let detail = changes
        .wiki_details
        .iter()
        .find(|detail| detail.scope.starts_with("project:"))
        .expect("the project detail exists")
        .clone();
    (fixture, detail, text)
}

fn wiki_versions_dir(fixture: &crate::host::TestFixture) -> std::path::PathBuf {
    fixture
        .paths
        .project_dir(fixture.host.project())
        .join("memory/wiki/versions")
}

/// P3: a tampered ancestor page file — deleted, rewritten wholesale,
/// or rewritten in its body alone behind an intact TOML header — must
/// never produce a diff: the recomputed content no longer matches what
/// the model knows, so the notice degrades to the bare summary with
/// `pages = None` instead of misreporting deletions or additions.
/// `publish.toml` itself stays untouched in every case. The body-only
/// rewrite is the one sub-case that reaches the
/// `actual_content_version != known_content` integrity check itself:
/// the deletion degrades through a missing file and the wholesale
/// rewrite through the header decode failure, both before it.
#[tokio::test]
async fn p3_tampered_ancestor_pages_degrade_to_summary_only() {
    let pages_v1: Vec<(String, String)> = vec![
        ("alpha".to_owned(), "alpha v1 body".to_owned()),
        ("charlie".to_owned(), "charlie v1 body".to_owned()),
    ];
    for tamper in ["delete", "rewrite", "rewrite-body"] {
        let pages = pages_v1.clone();
        let (_, detail, text) = wiki_detail_after_freeze(&pages, "first", move |fixture| {
            publish_pages(
                fixture,
                "p3d-second",
                Some(1),
                &[
                    ("alpha".to_owned(), "alpha v2 rewritten".to_owned()),
                    ("bravo".to_owned(), "bravo v2 body".to_owned()),
                ],
                "second summary",
            );
            let alpha = wiki_versions_dir(fixture).join("v0001/pages/alpha.md");
            if tamper == "delete" {
                std::fs::remove_file(&alpha).expect("the page deletes");
            } else if tamper == "rewrite-body" {
                // Header-preserving tamper: the page file is complete
                // and still parses as TOML front matter plus a body,
                // so the version load SUCCEEDS and only the recomputed
                // content version fails to match what the model knows
                // — the integrity comparison, not a missing file or a
                // decode failure, is what degrades the diff here.
                let original = std::fs::read_to_string(&alpha).expect("the page reads");
                let rest = original
                    .strip_prefix("+++\n")
                    .expect("the front matter opens");
                let close = rest.find("+++\n").expect("the front matter closes");
                let header = &rest[..close + "+++\n".len()];
                std::fs::write(&alpha, format!("+++\n{header}tampered body bytes"))
                    .expect("the body rewrites");
            } else {
                std::fs::write(&alpha, "tampered page bytes").expect("the page rewrites");
            }
        })
        .await;
        assert!(
            detail.pages.is_none(),
            "{tamper}: a tampered ancestor never produces a diff: {detail:?}"
        );
        assert!(
            detail.error.is_none(),
            "{tamper}: degradation is silent — not an error: {detail:?}"
        );
        assert_eq!(
            detail.summary, "second summary",
            "{tamper}: the summary survives"
        );
        assert!(
            text.contains("second summary"),
            "{tamper}: the notice line carries the summary: {text}"
        );
        assert!(
            !text.contains("新增") && !text.contains("删除"),
            "{tamper}: no invented page changes: {text}"
        );
    }
}

/// P3: a corrupt publish chain whose base does not strictly decrease —
/// a self-reference here — ends the walk immediately: no loop, no
/// pages, the summary survives.
#[tokio::test]
async fn p3_nondecreasing_base_chain_degrades_without_looping() {
    let pages_v1: Vec<(String, String)> = vec![("alpha".to_owned(), "alpha v1 body".to_owned())];
    let (_, detail, _) = wiki_detail_after_freeze(&pages_v1, "first", move |fixture| {
        publish_pages(
            fixture,
            "p3d-second",
            Some(1),
            &[("alpha".to_owned(), "alpha v2 rewritten".to_owned())],
            "second summary",
        );
        // Corrupt v2's chain into a self-reference: base = 2. The
        // version check inside read_publish_meta only validates the
        // version number itself, so the file still parses.
        let publish_toml = wiki_versions_dir(fixture).join("v0002/publish.toml");
        let text = std::fs::read_to_string(&publish_toml).expect("publish.toml reads");
        assert!(text.contains("base = 1"), "the chain links back: {text}");
        std::fs::write(&publish_toml, text.replace("base = 1", "base = 2"))
            .expect("publish.toml rewrites");
    })
    .await;
    assert!(
        detail.pages.is_none(),
        "a self-referencing chain degrades: {detail:?}"
    );
    assert_eq!(detail.summary, "second summary", "the summary survives");
    assert!(detail.error.is_none(), "no error — honest degradation");
}

/// P3 boundary: the ancestry walk budget is exactly eight steps. A
/// chain where the known content sits eight steps below the notified
/// version still produces the diff; one step deeper it truncates to
/// the summary alone.
#[tokio::test]
async fn p3_ancestor_walk_step_eight_hits_step_nine_truncates() {
    // Depth counter: intermediate versions v2..v(n-1) each carry
    // unique content so the walk cannot match early; v1 holds the
    // content the model knows. The walk matches v1 after exactly
    // (depth) steps, where depth = final_version - 1.
    let drive = |depth: u32, tag: &'static str| async move {
        let pages_v1: Vec<(String, String)> = vec![
            ("alpha".to_owned(), "alpha v1 body".to_owned()),
            ("charlie".to_owned(), "charlie v1 body".to_owned()),
        ];
        let (fixture, detail, _) = wiki_detail_after_freeze(&pages_v1, "first", move |fixture| {
            // v2..v(depth): filler versions, each unique.
            for version in 2..=depth {
                publish_pages(
                    fixture,
                    &format!("p3d-{tag}-fill-{version}"),
                    Some(version - 1),
                    &[
                        ("alpha".to_owned(), format!("alpha filler v{version}")),
                        ("charlie".to_owned(), "charlie v1 body".to_owned()),
                    ],
                    &format!("filler {version}"),
                );
            }
            // The notified version: depth+1, basing on depth.
            publish_pages(
                fixture,
                &format!("p3d-{tag}-final"),
                Some(depth),
                &[
                    ("alpha".to_owned(), "alpha final rewritten".to_owned()),
                    ("bravo".to_owned(), "bravo added".to_owned()),
                ],
                "final summary",
            );
        })
        .await;
        let _ = fixture;
        detail
    };
    // Exactly eight steps: v9's chain 9→8→…→1 matches v1 on step 8.
    let detail = drive(8, "hit").await;
    let pages = detail
        .pages
        .as_ref()
        .unwrap_or_else(|| panic!("step eight still diffs: {detail:?}"));
    assert_eq!(pages.added, vec!["bravo".to_owned()]);
    assert_eq!(pages.updated, vec!["alpha".to_owned()]);
    assert_eq!(pages.removed, vec!["charlie".to_owned()]);
    // Nine steps: v10's chain needs one step more than the budget —
    // the walk truncates and the detail carries the summary alone.
    let detail = drive(9, "over").await;
    assert!(
        detail.pages.is_none(),
        "step nine is beyond the budget: {detail:?}"
    );
    assert_eq!(detail.summary, "final summary");
}
