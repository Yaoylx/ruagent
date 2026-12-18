//! Q series (stage5 §6): flattened query schemas, sparse/strict-null
//! equivalence, cross-page signature compatibility and range validation —
//! all through the tools' JSON interface, so this file compiles unchanged
//! on baseline 06408072 where every one of them must fail.

use crate::context::{CanonicalBlock, ContextMessage, ContextRole, MessageId, Origin};
use crate::tool::context_query_tests::{create_task, make_env, save_received};
use crate::tool::{ContextQueryTool, Tool};
use serde_json::{Value, json};
use std::sync::Arc;

fn tool(env: &crate::tool::context_query_tests::Env, name: &'static str) -> ContextQueryTool {
    ContextQueryTool::new(
        name,
        env.fixture.host.context().clone(),
        env.service.clone(),
    )
}

async fn call(
    env: &crate::tool::context_query_tests::Env,
    name: &'static str,
    args: Value,
) -> Result<Value, String> {
    tool(env, name)
        .execute(&args.to_string())
        .await
        .map(|out| serde_json::from_str(&out).expect("the tool returns JSON"))
        .map_err(|error| error.to_string())
}

fn session_ids(env: &crate::tool::context_query_tests::Env) -> Vec<String> {
    let state = env.fixture.host.context().lock().unwrap().snapshot_state();
    state
        .query_records("", "session")
        .unwrap()
        .iter()
        .filter(|record| record.identity.record_type == "user_input")
        .map(|record| record.identity.r#ref.clone())
        .collect()
}

/// Appends one real tool_use/tool_result pair and returns its refs
/// `(use_ref, result_ref)` — the read targets of the call_pair tests.
fn append_tool_pair(env: &crate::tool::context_query_tests::Env, call_id: &str) {
    let context = env.fixture.host.context().clone();
    let use_message = ContextMessage {
        origin: Origin::ModelOutput,
        id: MessageId::new(0),
        role: ContextRole::Assistant,
        blocks: vec![CanonicalBlock::ToolUse {
            name: "file_read".into(),
            call_id: call_id.into(),
            input: json!({"path":"probe.txt"}),
        }],
        provenance: Some(crate::context::ContextProvenance {
            provider: "responses".into(),
            item_type: Some("function_call".into()),
        }),
        raw_payload: None,
        metadata: Default::default(),
    };
    let result_message = ContextMessage {
        origin: Origin::ToolOutput,
        id: MessageId::new(0),
        role: ContextRole::Tool,
        blocks: vec![CanonicalBlock::ToolResult {
            call_id: call_id.into(),
            content: Value::String("pair body".into()),
            is_error: Some(false),
        }],
        provenance: None,
        raw_payload: None,
        metadata: Default::default(),
    };
    let mut runtime = context.lock().unwrap();
    runtime.append_output(&[use_message], None).unwrap();
    runtime.append_and_persist(&[result_message]).unwrap();
}

fn message_refs(env: &crate::tool::context_query_tests::Env) -> Vec<String> {
    session_ids(env)
}

/// Builds three real user/assistant exchanges and compresses the first
/// one — producing the real committed compression block b00001 the
/// block read targets need. Returns the committed block id.
fn commit_block(env: &crate::tool::context_query_tests::Env) -> String {
    let context = env.fixture.host.context().clone();
    let mut runtime = context.lock().unwrap();
    let input = |text: &str| ContextMessage {
        origin: Origin::UserInput,
        id: MessageId::new(0),
        role: ContextRole::User,
        blocks: vec![CanonicalBlock::Text { text: text.into() }],
        provenance: None,
        raw_payload: None,
        metadata: Default::default(),
    };
    let answer = |text: &str| ContextMessage {
        origin: Origin::ModelOutput,
        id: MessageId::new(0),
        role: ContextRole::Assistant,
        blocks: vec![CanonicalBlock::Text { text: text.into() }],
        provenance: Some(crate::context::ContextProvenance {
            provider: "responses".into(),
            item_type: Some("message".into()),
        }),
        raw_payload: None,
        metadata: Default::default(),
    };
    runtime
        .append_input_and_prepare(&[input("q2 first turn")])
        .unwrap();
    runtime
        .append_and_persist(&[answer("first answer")])
        .unwrap();
    runtime
        .append_input_and_prepare(&[input("q2 second turn")])
        .unwrap();
    runtime
        .append_and_persist(&[answer("second answer")])
        .unwrap();
    runtime
        .append_input_and_prepare(&[input("q2 open turn")])
        .unwrap();
    let refs = runtime
        .loaded_state()
        .query_records("", "session")
        .unwrap()
        .iter()
        .map(|record| record.identity.r#ref.clone())
        .collect::<Vec<_>>();
    let committed = runtime
        .compress_ranges(&[crate::context::transaction::RangeSpec {
            start_ref: refs[0].clone(),
            end_ref: refs[2].clone(),
            topic: "q2 compressed topic".into(),
            state: vec!["q2 compressed fact".into()],
            decisions: vec![],
            constraints: vec![],
            refs: vec![],
        }])
        .expect("the first exchange compresses");
    assert_eq!(committed.len(), 1);
    committed[0].block_id.clone()
}

/// Q1: tasks without task_ids is refused with the exact field — whether
/// the selector is missing, empty, or all-null — and every legal scope
/// combination succeeds while illegal mixes name their rule.
#[tokio::test]
async fn q1_outline_selector_combination_rules() {
    let env = make_env();
    create_task(&env.store, "q1a");
    save_received(&env.store, "q1a", Some(""), &[]);
    for args in [
        json!({"scope":"tasks"}),
        json!({"scope":"tasks","selector":{}}),
        json!({"scope":"tasks","selector":{"range":null,"block_id":null,"user_turn_id":null,"session_id":null,"task_ids":null,"memory_scope":null}}),
    ] {
        let error = call(&env, "context_outline", args)
            .await
            .expect_err("tasks without task_ids fails");
        assert!(
            error.contains("selector.task_ids"),
            "the refusal names selector.task_ids: {error}"
        );
    }
    // Legal combinations of every scope.
    let first_ref = message_refs(&env)[0].clone();
    let session = env.fixture.host.session_id().to_owned();
    let legal = [
        json!({"scope":"session"}),
        json!({"scope":"session","selector":{"range":{"start_ref":first_ref,"end_ref":first_ref}}}),
        json!({"scope":"project_sessions","selector":{"session_id":session}}),
        json!({"scope":"tasks","selector":{"task_ids":["q1a"]}}),
        json!({"scope":"memory","selector":{"memory_scope":"global"}}),
    ];
    for args in legal {
        call(&env, "context_outline", args.clone())
            .await
            .unwrap_or_else(|error| panic!("legal combination succeeds: {args}: {error}"));
    }
    // Illegal mixes name the combination rule.
    let tasks_with_session = call(
        &env,
        "context_outline",
        json!({"scope":"tasks","selector":{"task_ids":["q1a"],"session_id":session}}),
    )
    .await
    .expect_err("tasks with session_id is refused");
    assert!(
        tasks_with_session.contains("accepts no other selector field"),
        "{tasks_with_session}"
    );
    let two_locals = call(
        &env,
        "context_outline",
        json!({"scope":"session","selector":{"range":{"start_ref":first_ref,"end_ref":first_ref},"block_id":"b1"}}),
    )
    .await
    .expect_err("two local selectors are refused");
    assert!(
        two_locals.contains("at most one of selector.range"),
        "{two_locals}"
    );
}

/// Strict-null skeleton for a read target of the given kind: every
/// optional target field explicitly null.
fn strict_target(kind: &str, fields: Value) -> Value {
    let mut target = json!({
        "kind": kind,
        "ref": null, "start_ref": null, "end_ref": null,
        "per_record_lines": null, "block_id": null, "call_id": null, "session_id": null,
    });
    for (key, value) in fields.as_object().expect("fields object") {
        target[key] = value.clone();
    }
    target
}

/// Q2: all five read kinds give identical results in the sparse and the
/// strict-null spellings; missing required fields, foreign fields and a
/// null kind each error with their exact rule.
#[tokio::test]
async fn q2_read_target_sparse_and_strict_null_are_equivalent() {
    let env = make_env();
    append_tool_pair(&env, "q2-call");
    let refs = {
        let state = env.fixture.host.context().lock().unwrap().snapshot_state();
        state
            .query_records("", "session")
            .unwrap()
            .iter()
            .map(|record| record.identity.r#ref.clone())
            .collect::<Vec<_>>()
    };
    let user_ref = refs
        .iter()
        .find(|r| r.starts_with('m'))
        .expect("a user message exists")
        .clone();
    let first = refs.first().expect("records exist").clone();
    let last = refs.last().expect("records exist").clone();
    // message and object read the same user input record.
    let cases: Vec<(String, Value)> = vec![
        ("message".into(), json!({"ref": user_ref})),
        ("object".into(), json!({"ref": user_ref})),
        ("range".into(), json!({"start_ref": first, "end_ref": last})),
        ("call_pair".into(), json!({"call_id": "q2-call"})),
    ];
    for (kind, fields) in cases {
        // Sparse target: only the kind's own fields, the rest omitted.
        let mut sparse_target = json!({"kind": kind});
        for key in ["ref", "start_ref", "end_ref", "call_id"] {
            if !fields[key].is_null() {
                sparse_target[key] = fields[key].clone();
            }
        }
        let sparse = call(
            &env,
            "read_context",
            json!({"scope":"session","target":sparse_target}),
        )
        .await
        .unwrap_or_else(|error| panic!("{kind} sparse reads: {error}"));
        let strict = call(
            &env,
            "read_context",
            json!({"scope":"session","target":strict_target(&kind, fields.clone())}),
        )
        .await
        .unwrap_or_else(|error| panic!("{kind} strict-null reads: {error}"));
        assert_eq!(
            sparse["parts"], strict["parts"],
            "{kind}: sparse and strict-null agree"
        );
    }
    // kind=block reads the real committed compression block b00001 —
    // sparse and strict-null spellings identical, and the summary text
    // actually arrives.
    let block_id = commit_block(&env);
    assert_eq!(block_id, "b00001", "the first committed block is b00001");
    for spelling in [
        json!({"kind":"block","block_id":block_id}),
        strict_target("block", json!({"block_id": block_id})),
    ] {
        let read = call(
            &env,
            "read_context",
            json!({"scope":"session","target":spelling}),
        )
        .await
        .expect("the real compression block reads");
        let text = read["parts"][0]["text"].as_str().expect("block text");
        assert!(
            text.contains("q2 compressed topic") || text.contains("q2 compressed fact"),
            "the block read carries the committed summary: {text}"
        );
        assert_eq!(
            read["parts"][0]["identity"]["ref"], block_id,
            "the read resolves the block ref: {}",
            read["parts"][0]["identity"]
        );
    }
    // A range target with per_record_lines spelled out in both forms.
    let sparse = call(
        &env,
        "read_context",
        json!({"scope":"session","target":{"kind":"range","start_ref":first,"end_ref":last,"per_record_lines":50}}),
    )
    .await
    .expect("range with per_record_lines reads");
    let strict = call(
        &env,
        "read_context",
        json!({"scope":"session","target":strict_target("range", json!({"start_ref":sparse["parts"][0]["identity"]["ref"],"end_ref":last,"per_record_lines":50}))}),
    )
    .await
    .expect("strict-null range with per_record_lines reads");
    assert_eq!(
        sparse["parts"][0]["identity"]["ref"],
        strict["parts"][0]["identity"]["ref"]
    );

    // Errors: missing required, foreign fields, null kind.
    let missing = call(
        &env,
        "read_context",
        json!({"scope":"session","target":{"kind":"range","start_ref":first}}),
    )
    .await
    .expect_err("range without end_ref fails");
    assert!(
        missing.contains("target.kind=range requires start_ref and end_ref"),
        "{missing}"
    );
    let foreign = call(
        &env,
        "read_context",
        json!({"scope":"session","target":{"kind":"message","ref":user_ref,"block_id":"b1"}}),
    )
    .await
    .expect_err("message with block_id fails");
    assert!(
        foreign.contains("target.kind=message does not take block_id"),
        "{foreign}"
    );
    let null_kind = call(
        &env,
        "read_context",
        json!({"scope":"session","target":{"kind":null,"ref":user_ref}}),
    )
    .await
    .expect_err("null kind fails");
    assert!(
        null_kind.contains("expected") || null_kind.contains("kind"),
        "{null_kind}"
    );
    let missing_ref = call(
        &env,
        "read_context",
        json!({"scope":"session","target":{"kind":"object"}}),
    )
    .await
    .expect_err("object without ref fails");
    assert!(
        missing_ref.contains("target.kind=object requires ref"),
        "{missing_ref}"
    );
    let missing_call = call(
        &env,
        "read_context",
        json!({"scope":"session","target":{"kind":"call_pair"}}),
    )
    .await
    .expect_err("call_pair without call_id fails");
    assert!(
        missing_call.contains("target.kind=call_pair requires call_id"),
        "{missing_call}"
    );
    let missing_block = call(
        &env,
        "read_context",
        json!({"scope":"session","target":{"kind":"block"}}),
    )
    .await
    .expect_err("block without block_id fails");
    assert!(
        missing_block.contains("target.kind=block requires block_id"),
        "{missing_block}"
    );
}

/// Q3: first pages written sparse continue with a strict-null second
/// page — and the other way round — with no CursorExpired, the
/// concatenation equaling one full read, for outline, search and read.
#[tokio::test]
async fn q3_cross_page_sparse_and_strict_null_signatures_match() {
    let env = make_env();
    for id in ["q3-a", "q3-b", "q3-c"] {
        create_task(&env.store, id);
        save_received(&env.store, id, Some(""), &[]);
    }
    let tasks = ["q3-a", "q3-b", "q3-c"];

    // Outline: page one sparse (selector carries only task_ids), page
    // two strict-null (every other selector key null).
    let outline_sparse = json!({
        "scope":"tasks","selector":{"task_ids":tasks},"limit":1,
    });
    let strictify_selector = |mut args: Value, cursor: Value| {
        args["selector"] = json!({
            "range":null,"block_id":null,"user_turn_id":null,"session_id":null,
            "task_ids":tasks,"memory_scope":null});
        args["cursor"] = cursor;
        args["group_by"] = Value::Null;
        args["project_id"] = Value::Null;
        args
    };
    let first = call(&env, "context_outline", outline_sparse.clone())
        .await
        .expect("outline first page");
    assert!(first["next_cursor"].is_string(), "outline paginates");
    let second = call(
        &env,
        "context_outline",
        strictify_selector(outline_sparse.clone(), first["next_cursor"].clone()),
    )
    .await
    .expect("the strict-null continuation is accepted");
    assert!(
        second["next_cursor"].is_string(),
        "outline page two of three: {second}"
    );
    // Reverse order: strict-null first, sparse continuation.
    let first_strict = call(
        &env,
        "context_outline",
        strictify_selector(outline_sparse.clone(), Value::Null),
    )
    .await
    .expect("outline strict-null first page");
    let mut sparse_continuation = outline_sparse.clone();
    sparse_continuation["cursor"] = first_strict["next_cursor"].clone();
    let second_sparse = call(&env, "context_outline", sparse_continuation)
        .await
        .expect("the sparse continuation of a strict-null first page is accepted");
    assert_eq!(
        second["items"], second_sparse["items"],
        "both continuation directions agree"
    );

    // Search: same exercise over the same tasks.
    let search_sparse = json!({
        "scope":"tasks","terms":["needle"],"filters":{"task_ids":tasks},"limit":1,
    });
    let strictify_search = |mut args: Value, cursor: Value| {
        args["filters"] = json!({
            "range":null,"record_types":null,"tool_names":null,"task_ids":tasks,
            "call_ids":null,"block_ids":null,"visibility":null,"protected":null,
            "time_from":null,"time_to":null});
        args["selector"] = json!({"session_ids":null,"task_ids":null,"memory_scope":null});
        args["project_id"] = Value::Null;
        args["match"] = Value::Null;
        args["regex"] = Value::Null;
        args["fields"] = Value::Null;
        args["include_unreadable"] = Value::Null;
        args["include_raw_envelope"] = Value::Null;
        args["case_sensitive"] = Value::Null;
        args["sort"] = Value::Null;
        args["cursor"] = cursor;
        args
    };
    let first = call(&env, "search_context", search_sparse.clone())
        .await
        .expect("search first page");
    assert!(first["next_cursor"].is_string(), "search paginates");
    let second = call(
        &env,
        "search_context",
        strictify_search(search_sparse.clone(), first["next_cursor"].clone()),
    )
    .await
    .expect("strict-null search continuation accepted");
    assert!(second["total"].as_u64().unwrap() == 3, "{second}");
    let first_strict = call(
        &env,
        "search_context",
        strictify_search(search_sparse.clone(), Value::Null),
    )
    .await
    .expect("search strict-null first page");
    let mut sparse_continuation = search_sparse.clone();
    sparse_continuation["cursor"] = first_strict["next_cursor"].clone();
    let second_sparse = call(&env, "search_context", sparse_continuation)
        .await
        .expect("sparse continuation of strict-null first page");
    assert_eq!(
        second["items"], second_sparse["items"],
        "search directions agree"
    );

    // Read: one long user input paginates byte-wise inside its single
    // part — sparse first page, strict-null continuation with every
    // optional target field null.
    {
        let context = env.fixture.host.context().clone();
        let long_message = ContextMessage {
            origin: Origin::UserInput,
            id: MessageId::new(0),
            role: ContextRole::User,
            blocks: vec![CanonicalBlock::Text {
                text: "page filler ".repeat(6000),
            }],
            provenance: None,
            raw_payload: None,
            metadata: Default::default(),
        };
        context
            .lock()
            .unwrap()
            .append_input_and_prepare(&[long_message])
            .unwrap();
    }
    let refs = {
        let state = env.fixture.host.context().lock().unwrap().snapshot_state();
        state
            .query_records("", "session")
            .unwrap()
            .iter()
            .filter(|record| record.identity.record_type == "user_input")
            .map(|record| record.identity.r#ref.clone())
            .collect::<Vec<_>>()
    };
    let long_ref = refs.last().expect("the long user input exists").clone();
    let read_sparse = json!({
        "scope":"session",
        "target":{"kind":"object","ref":long_ref},
    });
    let read_strict = |cursor: Value| {
        json!({
            "scope":"session","project_id":null,
            "target":{
                "kind":"object","ref":long_ref,
                "start_ref":null,"end_ref":null,
                "per_record_lines":null,"block_id":null,"call_id":null,"session_id":null},
            "view":null,"part":null,"pointer":null,
            "lines":null,
            "cursor":cursor,
        })
    };
    let first = call(&env, "read_context", read_sparse.clone())
        .await
        .expect("read first page");
    assert!(
        first["next_cursor"].is_string(),
        "the range read paginates: {first}"
    );
    let second = call(
        &env,
        "read_context",
        read_strict(first["next_cursor"].clone()),
    )
    .await
    .expect("strict-null read continuation accepted");
    assert!(second["parts"].as_array().unwrap().len() == 1, "{second}");
    let first_strict = call(&env, "read_context", read_strict(Value::Null))
        .await
        .expect("read strict-null first page");
    let mut sparse_continuation = read_sparse.clone();
    sparse_continuation["cursor"] = first_strict["next_cursor"].clone();
    let second_sparse = call(&env, "read_context", sparse_continuation)
        .await
        .expect("sparse continuation of strict-null first page");
    assert_eq!(
        second["parts"], second_sparse["parts"],
        "read directions agree"
    );

    // Full pagination, finite cap, both directions: the concatenated
    // sequence matches the known full content with no omission and no
    // duplication.
    macro_rules! paginate {
        ($name:expr, $first_args:expr, $continue:expr, $key:expr) => {{
            let mut cursor = Value::Null;
            let mut sequence = Vec::new();
            let mut finished = false;
            for page_number in 0..20 {
                let args = if page_number == 0 {
                    $first_args.clone()
                } else {
                    $continue($first_args.clone(), cursor.clone())
                };
                let page = call(&env, $name, args)
                    .await
                    .unwrap_or_else(|error| panic!("{} page {}: {error}", $name, page_number));
                sequence.extend(
                    page[$key]
                        .as_array()
                        .expect("page items")
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>(),
                );
                cursor = page["next_cursor"].clone();
                if cursor.is_null() {
                    finished = true;
                    break;
                }
            }
            assert!(finished, "{} terminated within 20 pages", $name);
            sequence
        }};
    }
    let sparse_cursor = |mut args: Value, cursor: Value| {
        args["cursor"] = cursor;
        args
    };

    // Outline: three tasks at limit 1 — exactly three items, the known
    // delivery refs, no duplicates, both directions identical.
    let sparse_first = paginate!("context_outline", outline_sparse, sparse_cursor, "items");
    let strict_first = paginate!(
        "context_outline",
        outline_sparse,
        strictify_selector,
        "items"
    );
    assert_eq!(
        sparse_first, strict_first,
        "outline directions agree end to end"
    );
    let refs: Vec<&str> = sparse_first
        .iter()
        .map(|item| item["identity"]["ref"].as_str().expect("ref"))
        .collect();
    assert_eq!(refs.len(), 3, "every task appears exactly once: {refs:?}");
    let mut dedup = refs.clone();
    dedup.sort();
    dedup.dedup();
    assert_eq!(dedup.len(), 3, "no duplicated items: {refs:?}");
    assert!(
        refs.iter().all(|r| r.contains("/delivery")),
        "the known task delivery sequence: {refs:?}"
    );

    // Search: same three records, both directions, no omission.
    let sparse_first = paginate!("search_context", search_sparse, sparse_cursor, "items");
    let strict_first = paginate!("search_context", search_sparse, strictify_search, "items");
    assert_eq!(
        sparse_first, strict_first,
        "search directions agree end to end"
    );
    assert_eq!(sparse_first.len(), 3, "every hit exactly once");
    let mut dedup: Vec<&str> = sparse_first
        .iter()
        .map(|item| item["identity"]["ref"].as_str().expect("ref"))
        .collect();
    dedup.sort();
    dedup.dedup();
    assert_eq!(dedup.len(), 3, "no duplicated hits: {dedup:?}");

    // Read: the long user input rebuilt byte for byte — the known full
    // text, in both directions, with no missing or doubled byte.
    let full_text = "page filler ".repeat(6000);
    macro_rules! read_all {
        ($continue:expr) => {{
            let mut cursor = Value::Null;
            let mut text = String::new();
            let mut pages = 0usize;
            let mut finished = false;
            for page_number in 0..40 {
                let args = if page_number == 0 {
                    read_sparse.clone()
                } else {
                    $continue(cursor.clone())
                };
                let page = call(&env, "read_context", args)
                    .await
                    .unwrap_or_else(|error| panic!("read page {page_number}: {error}"));
                for part in page["parts"].as_array().expect("parts") {
                    text.push_str(part["text"].as_str().expect("part text"));
                }
                pages += 1;
                cursor = page["next_cursor"].clone();
                if cursor.is_null() {
                    finished = true;
                    break;
                }
            }
            assert!(finished, "read terminated within 40 pages");
            (text, pages)
        }};
    }
    let (sparse_text, sparse_pages) = read_all!(|cursor| {
        let mut args = read_sparse.clone();
        args["cursor"] = cursor;
        args
    });
    let (strict_text, strict_pages) = read_all!(read_strict);
    assert!(
        sparse_pages > 1,
        "the long message really paginates: {sparse_pages}"
    );
    assert_eq!(
        sparse_pages, strict_pages,
        "both directions take the same pages"
    );
    assert_eq!(
        sparse_text, strict_text,
        "both directions rebuild the same text"
    );
    assert_eq!(
        sparse_text, full_text,
        "the concatenated pages are the known full text — no omission, no duplication"
    );
}

/// Q7: compact identity — object_revision appears ONLY on exact memory
/// object reads. The 9-item fixture outline/search pages carry no
/// revision field anywhere and no extra objects; the exact read of the
/// same memory entry is the one surface that has it (the memory_write
/// retry handshake).
fn contains_key_deep(value: &Value, key: &str) -> bool {
    match value {
        Value::Object(map) => {
            map.contains_key(key) || map.values().any(|v| contains_key_deep(v, key))
        }
        Value::Array(items) => items.iter().any(|v| contains_key_deep(v, key)),
        _ => false,
    }
}

#[tokio::test]
async fn q7_object_revision_only_on_exact_memory_reads() {
    let env = make_env();
    for _ in 0..8 {
        crate::tool::context_query_tests::append_user(
            env.fixture.host.context(),
            "measure repeated identity",
        );
    }
    let page = call(
        &env,
        "context_outline",
        json!({"scope":"session","limit":9}),
    )
    .await
    .expect("the session outline pages");
    assert_eq!(
        page["items"].as_array().unwrap().len(),
        9,
        "the 9-item fixture"
    );
    assert!(
        !contains_key_deep(&page, "object_revision"),
        "no revision on enumeration pages: {page}"
    );
    println!(
        "Q7 9-item outline bytes={} (pre-fix evidence was 3462, baseline 2696)",
        page["budget"]["bytes"]
    );
    let search = call(
        &env,
        "search_context",
        json!({"scope":"session","terms":["measure"],"limit":9}),
    )
    .await
    .expect("the session search pages");
    assert!(
        !contains_key_deep(&search, "object_revision"),
        "no revision on search pages"
    );
    // Session object reads stay compact as well — only memory objects
    // need the hash handshake.
    let user_ref = message_refs(&env).first().expect("a user message").clone();
    let read = call(
        &env,
        "read_context",
        json!({"scope":"session","target":{"kind":"object","ref":user_ref}}),
    )
    .await
    .expect("the session object reads");
    assert!(
        !contains_key_deep(&read, "object_revision"),
        "session object reads stay compact"
    );

    // Memory: one real entry — the exact object read carries the
    // content hash as object_revision, the memory enumeration does not.
    let memory_env = crate::memory::tests::write_conflict::memory_env();
    let created = crate::memory::tests::write_conflict::write_call(
        &memory_env,
        crate::memory::tests::write_conflict::create_args(
            "project",
            crate::memory::tests::write_conflict::note_entry("q7 note", "q7 body"),
        ),
    )
    .await
    .expect("the memory entry is created");
    let read = memory_env
        .read_tool
        .execute(
            &json!({"scope":"memory","target":{"kind":"object","ref":created["ref"]}}).to_string(),
        )
        .await
        .expect("the exact memory read succeeds");
    let read: Value = serde_json::from_str(&read).expect("the read parses");
    assert_eq!(
        read["parts"][0]["identity"]["object_revision"], created["content_hash"],
        "the exact memory read carries the hash handshake"
    );
    let outline = ContextQueryTool::new(
        "context_outline",
        memory_env.fixture.host.context().clone(),
        Arc::new(crate::context::query_service::QueryService::new(
            memory_env.fixture.paths.clone(),
            memory_env.fixture.host.project().clone(),
        )),
    )
    .execute(&json!({"scope":"memory","selector":{"memory_scope":"global"}}).to_string())
    .await;
    if let Ok(outline) = outline {
        let outline: Value = serde_json::from_str(&outline).expect("the outline parses");
        assert!(
            !contains_key_deep(&outline, "object_revision"),
            "memory enumeration stays compact"
        );
    }
}

/// Q4: parse errors come back without the legacy V4 prefix.
#[tokio::test]
async fn q4_parse_errors_drop_the_v4_prefix() {
    let env = make_env();
    let error = call(
        &env,
        "search_context",
        json!({"scope":"tasks","surprise":true}),
    )
    .await
    .expect_err("an unknown field fails parsing");
    assert!(
        !error.contains("V4 query schema required"),
        "the legacy prefix is gone: {error}"
    );
    assert!(
        error.contains("surprise") || error.contains("unknown field"),
        "{error}"
    );
    let error = call(
        &env,
        "read_context",
        json!({"scope":"session","target":{"kind":"bogus","ref":"m00001"}}),
    )
    .await
    .expect_err("a bogus kind fails parsing");
    assert!(!error.contains("V4 query schema required"), "{error}");
}

/// Q5: range objects never normalize away — every incomplete spelling
/// errors with the exact field requirement, a null or omitted range is
/// the absent case, and a complete range behaves exactly as before.
#[tokio::test]
async fn q5_range_objects_require_both_endpoints() {
    let env = make_env();
    create_task(&env.store, "q5a");
    save_received(&env.store, "q5a", Some(""), &[]);
    let incomplete = [
        json!({"start_ref":null,"end_ref":null}),
        json!({"start_ref":"m00001"}),
        json!({"start_ref":"m00001","end_ref":null}),
        json!({}),
    ];
    for range in incomplete {
        let outline_error = call(
            &env,
            "context_outline",
            json!({"scope":"session","selector":{"range":range}}),
        )
        .await
        .expect_err("incomplete outline range fails");
        assert!(
            outline_error.contains("selector.range requires start_ref and end_ref"),
            "outline: {outline_error}"
        );
        let search_error = call(
            &env,
            "search_context",
            json!({"scope":"tasks","terms":["needle"],"filters":{"range":range}}),
        )
        .await
        .expect_err("incomplete search range fails");
        assert!(
            search_error.contains("filters.range requires start_ref and end_ref"),
            "search: {search_error}"
        );
    }
    // Null or omitted range: exactly the absent case — the queries run.
    for filters in [json!({"range":null}), json!({"task_ids":["q5a"]})] {
        call(
            &env,
            "search_context",
            json!({"scope":"tasks","terms":["needle"],"filters":filters}),
        )
        .await
        .expect("null or omitted range is the absent case");
    }
    // A complete range validates as before: reversed endpoints error.
    let reversed = call(
        &env,
        "search_context",
        json!({"scope":"session","terms":["stage2"],"filters":{"range":{"start_ref":"m00002","end_ref":"m00001"}}}),
    )
    .await;
    assert!(
        reversed.is_err() && !reversed.unwrap_err().contains("requires start_ref"),
        "a complete range reaches semantic validation"
    );
}

/// Q6 (supporting Q2/Q3): a null `lines` object in all-null spelling
/// behaves exactly like an omitted one even outside pagination.
#[tokio::test]
async fn q6_all_null_lines_is_the_omitted_case() {
    let env = make_env();
    let refs = {
        let state = env.fixture.host.context().lock().unwrap().snapshot_state();
        state
            .query_records("", "session")
            .unwrap()
            .iter()
            .map(|record| record.identity.r#ref.clone())
            .collect::<Vec<_>>()
    };
    let user_ref = refs.iter().find(|r| r.starts_with('m')).unwrap().clone();
    let omitted = call(
        &env,
        "read_context",
        json!({"scope":"session","target":{"kind":"object","ref":user_ref}}),
    )
    .await
    .expect("omitted lines reads");
    let nulled = call(
        &env,
        "read_context",
        json!({"scope":"session","target":{"kind":"object","ref":user_ref},"lines":{"start":null,"count":null}}),
    )
    .await
    .expect("all-null lines reads");
    assert_eq!(
        omitted["parts"], nulled["parts"],
        "null lines is omitted lines"
    );
    // And a search with all-null selector and filters equals the bare one.
    create_task(&env.store, "q6a");
    save_received(&env.store, "q6a", Some(""), &[]);
    let bare = call(
        &env,
        "search_context",
        json!({"scope":"tasks","terms":["needle"],"filters":{"task_ids":["q6a"]}}),
    )
    .await
    .expect("bare search");
    let nulled = call(
        &env,
        "search_context",
        json!({"scope":"tasks","terms":["needle"],"filters":{"task_ids":["q6a"],"range":null,"record_types":null,"tool_names":null,"call_ids":null,"block_ids":null,"visibility":null,"protected":null,"time_from":null,"time_to":null}}),
    )
    .await
    .expect("nulled search");
    assert_eq!(
        bare["items"], nulled["items"],
        "null filter fields drop out"
    );
}

/// Q8: fields/include_raw_envelope ADD to the searched text — they are
/// not projections of it. Positive and negative against real records:
/// a metadata-only term hits only with readable_and_metadata, an
/// envelope-only term hits only with include_raw_envelope, and content
/// terms hit either way.
#[tokio::test]
async fn q8_fields_and_raw_envelope_widen_the_matched_text() {
    let env = make_env();
    append_tool_pair(&env, "q8-call");
    let search = |args: Value| call(&env, "search_context", args);

    // "tool_result" is the record_type the tool result carries — never
    // present in its readable text.
    let plain = search(json!({
        "scope":"session","terms":["tool_result"],"limit":20,
    }))
    .await
    .expect("the plain search succeeds");
    assert_eq!(
        plain["total"].as_u64().unwrap(),
        0,
        "the metadata term does not hit content alone: {plain}"
    );
    let widened = search(json!({
        "scope":"session","terms":["tool_result"],"limit":20,
        "fields":"readable_and_metadata",
    }))
    .await
    .expect("the metadata-widened search succeeds");
    assert!(
        widened["total"].as_u64().unwrap() >= 1,
        "readable_and_metadata ADDS the identity to the matched text: {widened}"
    );
    // "is_error" appears only inside the serialized raw envelope of the
    // tool result — the readable rendering never carries it.
    let plain = search(json!({
        "scope":"session","terms":["is_error"],"limit":20,
    }))
    .await
    .expect("the plain search succeeds");
    assert_eq!(
        plain["total"].as_u64().unwrap(),
        0,
        "the envelope term does not hit readable text: {plain}"
    );
    let widened = search(json!({
        "scope":"session","terms":["is_error"],"limit":20,
        "include_raw_envelope":true,
    }))
    .await
    .expect("the envelope-widened search succeeds");
    assert!(
        widened["total"].as_u64().unwrap() >= 1,
        "include_raw_envelope ADDS the raw envelope to the matched text: {widened}"
    );
    // Negative control: a term absent from everything still hits nothing
    // even with both widenings on.
    let nothing = search(json!({
        "scope":"session","terms":["q8-such-term-never-exists"],"limit":20,
        "fields":"readable_and_metadata","include_raw_envelope":true,
    }))
    .await
    .expect("the control search succeeds");
    assert_eq!(
        nothing["total"].as_u64().unwrap(),
        0,
        "no widening invents hits: {nothing}"
    );
}

/// Q9: selector.task_ids mixed present/missing — production drops the
/// missing ids per project and errors only when NOTHING the selector
/// names exists. Verified in both directions against real task records.
#[tokio::test]
async fn q9_selector_task_ids_mixed_present_and_missing() {
    let env = make_env();
    create_task(&env.store, "q9-real");
    save_received(&env.store, "q9-real", Some(""), &[]);

    // Mixed: one real id plus one that does not exist — the query
    // succeeds and returns the real task, never the unknown-ref error
    // the old schema text promised for "a missing id".
    let mixed = call(
        &env,
        "context_outline",
        json!({"scope":"tasks","selector":{"task_ids":["q9-real","q9-missing"]}}),
    )
    .await
    .expect("mixed present/missing task_ids succeeds");
    assert!(
        !mixed["items"].as_array().expect("items").is_empty(),
        "the existing task is returned: {mixed}"
    );
    let refs: Vec<&str> = mixed["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["identity"]["ref"].as_str())
        .collect();
    assert!(
        refs.iter().all(|r| r.contains("q9-real")),
        "only the real task appears: {refs:?}"
    );

    // All-missing IS the error case — and it errors as an unknown ref,
    // not by naming the missing id as invalid input.
    let error = call(
        &env,
        "context_outline",
        json!({"scope":"tasks","selector":{"task_ids":["q9-missing"]}}),
    )
    .await
    .expect_err("an all-missing selector errors");
    assert!(
        error.contains("UnknownRef"),
        "all-missing is unknown-ref: {error}"
    );

    // The search filters.task_ids spelling skips missing ids silently —
    // no error even when every filter id is missing.
    let filtered = call(
        &env,
        "search_context",
        json!({"scope":"tasks","terms":["needle"],"filters":{"task_ids":["q9-missing"]},"limit":10}),
    )
    .await
    .expect("the filters spelling never errors on missing ids");
    assert_eq!(
        filtered["total"].as_u64().unwrap(),
        0,
        "missing filter ids select nothing: {filtered}"
    );
}

/// Q10: search range endpoints compare positions within ONE shared ref
/// prefix. Positive in both display forms; negative: the mismatched
/// form VALIDATES but silently selects nothing.
#[tokio::test]
async fn q10_search_range_endpoints_share_one_ref_prefix() {
    let env = make_env();
    for text in ["q10 second", "q10 third"] {
        crate::tool::context_query_tests::append_user(env.fixture.host.context(), text);
    }
    let session = env.fixture.host.session_id().to_owned();
    let range = json!({"start_ref":"m00001","end_ref":"m00002"});
    let qualified =
        json!({"start_ref":format!("s{session}/m00001"),"end_ref":format!("s{session}/m00002")});

    // Positive, session scope, bare endpoints: in-range content hits.
    let hits = call(
        &env,
        "search_context",
        json!({"scope":"session","terms":["fixture user"],"filters":{"range":range},"limit":20}),
    )
    .await
    .expect("bare endpoints in session scope hit");
    assert!(
        hits["total"].as_u64().unwrap() >= 1,
        "the bare range matches bare records: {hits}"
    );

    // Negative, session scope, qualified endpoints: structurally valid
    // input (both endpoints parse and share one prefix), but that
    // prefix differs from the bare records' empty prefix, so the
    // positional comparison matches nothing and NO error is raised.
    let misses = call(
        &env,
        "search_context",
        json!({"scope":"session","terms":["fixture user"],"filters":{"range":qualified},"limit":20}),
    )
    .await
    .expect("qualified endpoints validate in session scope");
    assert_eq!(
        misses["total"].as_u64().unwrap(),
        0,
        "the mismatched form silently selects nothing — no error: {misses}"
    );

    // project_sessions: the qualified form hits, the bare form silently
    // selects nothing — the mirror image.
    let hits = call(
        &env,
        "search_context",
        json!({"scope":"project_sessions","terms":["fixture user"],"filters":{"range":qualified},"limit":20}),
    )
    .await
    .expect("qualified endpoints in project_sessions hit");
    assert!(
        hits["total"].as_u64().unwrap() >= 1,
        "the qualified range matches qualified records: {hits}"
    );
    let misses = call(
        &env,
        "search_context",
        json!({"scope":"project_sessions","terms":["fixture user"],"filters":{"range":range},"limit":20}),
    )
    .await
    .expect("bare endpoints validate in project_sessions");
    assert_eq!(
        misses["total"].as_u64().unwrap(),
        0,
        "bare endpoints silently select nothing among qualified records: {misses}"
    );

    // Validation does reject structurally broken ranges in both scopes:
    // reversed endpoints and non-message refs error as invalid input.
    for (scope, start, end) in [
        ("session", "m00002", "m00001"),
        (
            "project_sessions",
            &format!("s{session}/m00002"),
            &format!("s{session}/m00001"),
        ),
    ] {
        let error = call(
            &env,
            "search_context",
            json!({"scope":scope,"terms":["fixture"],"filters":{"range":{"start_ref":start,"end_ref":end}},"limit":20}),
        )
        .await
        .expect_err("a reversed range is invalid input");
        assert!(
            error.contains("range must contain ordered canonical message references"),
            "{error}"
        );
    }
}

/// Q11: outline local selectors take BARE refs in both scopes — the
/// production cropping prepends the session qualifier itself, so the
/// qualified display form is prefixed twice and never matches. Verified
/// with real compression blocks and user turns in both directions.
#[tokio::test]
async fn q11_outline_local_selectors_are_bare_in_both_scopes() {
    let env = make_env();
    let block_id = commit_block(&env);
    let session = env.fixture.host.session_id().to_owned();
    let user_ref = message_refs(&env).first().expect("a user message").clone();

    // Positive: bare block_id/user_turn_id/range crop in session scope.
    for selector in [
        json!({"block_id":block_id}),
        json!({"user_turn_id":user_ref}),
        json!({"range":{"start_ref":user_ref,"end_ref":user_ref}}),
    ] {
        let mut args = json!({"scope":"session","selector":selector});
        let outlined = call(&env, "context_outline", args.clone())
            .await
            .expect("bare selectors crop in session scope");
        assert!(
            !outlined["items"].as_array().expect("items").is_empty(),
            "the crop is nonempty: {args}"
        );
        // Same in project_sessions with the session_id — the selectors
        // stay bare there too.
        args["scope"] = json!("project_sessions");
        args["selector"]["session_id"] = json!(session);
        let outlined = call(&env, "context_outline", args.clone())
            .await
            .expect("bare selectors crop in project_sessions");
        assert!(
            !outlined["items"].as_array().expect("items").is_empty(),
            "the crop is nonempty: {args}"
        );
    }

    // Negative: the qualified display form the items carry is prefixed
    // again by the cropping and fails as an unknown ref — in BOTH scopes.
    for (scope, extra) in [
        ("session", Value::Null),
        ("project_sessions", json!(session)),
    ] {
        for (key, value) in [
            ("user_turn_id", format!("s{session}/{user_ref}")),
            ("block_id", format!("s{session}/{block_id}")),
        ] {
            let mut selector = json!({key: value});
            if !extra.is_null() {
                selector["session_id"] = extra.clone();
            }
            let error = call(
                &env,
                "context_outline",
                json!({"scope":scope,"selector":selector}),
            )
            .await
            .expect_err("the qualified display form never matches");
            assert!(
                error.contains("UnknownRef"),
                "{scope} {key}: qualified input is unknown-ref: {error}"
            );
        }
    }

    // read kind=block is the mirror: it matches the ref EXACTLY, so it
    // takes the bare form in session scope and the qualified one in
    // project_sessions.
    let bare = call(
        &env,
        "read_context",
        json!({"scope":"session","target":{"kind":"block","block_id":block_id}}),
    )
    .await
    .expect("kind=block reads the bare ref in session scope");
    assert!(
        bare["parts"][0]["text"]
            .as_str()
            .is_some_and(|t| t.contains("q2 compressed")),
        "the bare block read carries the summary: {bare}"
    );
    let qualified = call(
        &env,
        "read_context",
        json!({"scope":"project_sessions","target":{"kind":"block","block_id":format!("s{session}/{block_id}")}}),
    )
    .await
    .expect("kind=block reads the qualified ref in project_sessions");
    assert!(
        qualified["parts"][0]["text"]
            .as_str()
            .is_some_and(|t| t.contains("q2 compressed")),
        "the qualified block read carries the summary: {qualified}"
    );
    let error = call(
        &env,
        "read_context",
        json!({"scope":"session","target":{"kind":"block","block_id":format!("s{session}/{block_id}")}}),
    )
    .await
    .expect_err("the qualified form is unknown in session scope");
    assert!(error.contains("UnknownRef"), "{error}");
}

/// Q12: pagination prices FULL identities like HEAD — object_revision
/// included — and only the finished page drops it. The 50-message,
/// limit=50 fixture must stay within the baseline shape: at most the
/// baseline's 20 items, smaller wire bytes because the revision is
/// stripped (never more items, never a false BudgetExceeded), and the
/// low-budget page must fit where the baseline fits.
#[tokio::test]
async fn q12_pagination_prices_full_identity_then_strips() {
    let env = make_env();
    for _ in 0..49 {
        crate::tool::context_query_tests::append_user(
            env.fixture.host.context(),
            "measure repeated identity",
        );
    }
    // The 50-item page: exactly the baseline's 20 items — HEAD always
    // measured the revision and never output it, so matching the baseline
    // means matching its count AND its wire bytes (never more, never an
    // error); the output itself carries no revision anywhere.
    let page = call(
        &env,
        "context_outline",
        json!({"scope":"session","limit":50}),
    )
    .await
    .expect("the 50-message outline pages without error");
    let count = page["items"].as_array().expect("items").len();
    let bytes = serde_json::to_vec(&page).expect("serializable").len();
    assert_eq!(
        count, 20,
        "exactly the baseline's 20 items — full-identity pricing restored"
    );
    assert!(
        bytes <= 5976,
        "the page never exceeds the baseline's 5976 wire bytes: {bytes}"
    );
    assert!(
        !contains_key_deep(&page, "object_revision"),
        "no revision on the finished page"
    );
    // The continuation MUST exist — the fit loop cannot consume the
    // whole 50-message range in one page — and the pages tile the
    // sequence exactly (the probe's baseline shape: 20/20/10).
    assert!(
        page["next_cursor"].is_string(),
        "the first page is partial — a continuation cursor is required"
    );
    let mut refs: Vec<String> = Vec::new();
    let mut counts = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..6 {
        let mut args = json!({"scope":"session","limit":50});
        if let Some(c) = &cursor {
            args["cursor"] = json!(c);
        }
        let page = call(&env, "context_outline", args)
            .await
            .expect("each continuation page succeeds");
        let items = page["items"].as_array().expect("items");
        counts.push(items.len());
        refs.extend(
            items
                .iter()
                .map(|item| item["identity"]["ref"].as_str().expect("ref").to_owned()),
        );
        assert!(
            !contains_key_deep(&page, "object_revision"),
            "no revision on any page"
        );
        if page["next_cursor"].is_null() {
            break;
        }
        cursor = page["next_cursor"].as_str().map(str::to_owned);
    }
    let expected: Vec<String> = (1..=50).map(|index| format!("m{index:05}")).collect();
    assert_eq!(refs, expected, "the pages tile all 50 messages exactly");
    assert_eq!(
        counts,
        vec![20, 20, 10],
        "the baseline's exact page shape: {counts:?}"
    );

    // The low-budget case: capacity tuned so the result budget is the
    // probe's 2150 tokens — the baseline fits 20 items there, so this
    // page must succeed, never exceed the baseline's item count, and
    // never error out as over-budget.
    let mut low = 1u64;
    let mut high = 100_000u64;
    while low < high {
        let mid = (low + high) / 2;
        crate::tool::context_query_tests::setup_budget_for_test(env.fixture.host.context(), mid);
        let available = env
            .fixture
            .host
            .context()
            .lock()
            .unwrap()
            .available_result_tokens()
            .unwrap_or(0);
        if available >= 2150 {
            high = mid;
        } else {
            low = mid + 1;
        }
    }
    crate::tool::context_query_tests::setup_budget_for_test(env.fixture.host.context(), low);
    let page = call(
        &env,
        "context_outline",
        json!({"scope":"session","limit":50}),
    )
    .await
    .expect("the low-budget page fits exactly like the baseline");
    let count = page["items"].as_array().expect("items").len();
    assert_eq!(
        count, 20,
        "the low-budget page fits exactly the baseline's 20 items: {count}"
    );
}

/// Q13: the schema descriptions match production — the negative forms
/// the review measured. Each probe errors exactly the way the schema
/// text promises; positive controls guard against over-strictness.
#[tokio::test]
async fn q13_documented_query_semantics_hold_in_production() {
    let env = make_env();
    let block_id = commit_block(&env);
    let session = env.fixture.host.session_id().to_owned();

    // kind=object cannot read a compression block — the ref shape is
    // malformed input, never a successful block read.
    let error = call(
        &env,
        "read_context",
        json!({"scope":"session","target":{"kind":"object","ref":block_id}}),
    )
    .await
    .expect_err("kind=object refuses a block ref");
    assert!(
        error.contains("unsupported or malformed source reference")
            || error.contains("InvalidArguments"),
        "the object read of a block is invalid input: {error}"
    );

    // project_sessions read kind=block needs the QUALIFIED block id —
    // the bare id is an unknown ref there (positive in q11).
    let error = call(
        &env,
        "read_context",
        json!({"scope":"project_sessions","target":{"kind":"block","block_id":block_id}}),
    )
    .await
    .expect_err("bare block_id is unknown in project_sessions");
    assert!(error.contains("UnknownRef"), "{error}");

    // Mixed bare/qualified range endpoints are invalid input — never a
    // silent empty result.
    let error = call(
        &env,
        "search_context",
        json!({"scope":"session","terms":["fixture"],"filters":{"range":{"start_ref":"m00001","end_ref":format!("s{session}/m00002")}},"limit":20}),
    )
    .await
    .expect_err("mixed endpoints are invalid input");
    assert!(
        error.contains("range must contain ordered canonical message references"),
        "{error}"
    );

    // session_ids all missing → the unknown-ref error, never silent.
    let error = call(
        &env,
        "search_context",
        json!({"scope":"project_sessions","terms":["fixture"],"selector":{"session_ids":[uuid::Uuid::new_v4().to_string()]},"limit":20}),
    )
    .await
    .expect_err("all-missing session_ids error");
    assert!(error.contains("UnknownRef"), "{error}");

    // Cross-scope selector mixing is invalid input.
    let error = call(
        &env,
        "search_context",
        json!({"scope":"tasks","terms":["fixture"],"selector":{"task_ids":["a"],"memory_scope":"global"},"limit":20}),
    )
    .await
    .expect_err("mixed selector fields error");
    assert!(error.contains("selector contradicts scope"), "{error}");
}

/// Q14: read_delivery without project_id hits a task that is unique
/// across the review's projects, reports unknown when none has it, and
/// demands disambiguation when several do — exactly what the schema says.
#[tokio::test]
async fn q14_read_delivery_uniqueness_and_disambiguation() {
    let env = make_env();
    let current = env.fixture.host.project().clone();
    let root = env
        .fixture
        .project_root
        .parent()
        .unwrap()
        .join("q14-project");
    std::fs::create_dir_all(&root).unwrap();
    let second = crate::project::ProjectIdentity::from_recorded_root(
        &std::fs::canonicalize(&root).unwrap(),
        false,
    )
    .unwrap();
    let other =
        crate::worker::task::WorkTaskStore::open(&env.fixture.paths, second.clone(), None).unwrap();
    create_task(&other, "q14-unique");
    save_received(&other, "q14-unique", Some("only here"), &[]);
    for store in [&other, &env.store] {
        create_task(store, "q14-dup");
        save_received(store, "q14-dup", Some("same id"), &[]);
    }
    let review = Arc::new(
        crate::context::query_service::QueryService::multi_readonly(
            env.fixture.paths.clone(),
            current.clone(),
            &[current, second.clone()],
            Some(&uuid::Uuid::new_v4().to_string()),
        )
        .unwrap(),
    );
    let reader = crate::tool::ContextQueryTool::new(
        "read_delivery",
        env.fixture.host.context().clone(),
        review,
    );
    let read = |args: Value| {
        let reader = &reader;
        async move {
            reader
                .execute(&args.to_string())
                .await
                .map(|out| serde_json::from_str::<Value>(&out).expect("json"))
                .map_err(|e| e.to_string())
        }
    };

    // Unique in one project: hits without project_id.
    read(json!({"task_id":"q14-unique","field":"delivery"}))
        .await
        .expect("a unique task reads without project_id");

    // Present nowhere: unknown.
    let error = read(json!({"task_id":"q14-nothing","field":"delivery"}))
        .await
        .expect_err("a missing task is unknown");
    assert!(error.contains("UnknownRef"), "{error}");

    // Present in both: disambiguation required.
    let error = read(json!({"task_id":"q14-dup","field":"delivery"}))
        .await
        .expect_err("a duplicated task is ambiguous without project_id");
    assert!(error.contains("ambiguous"), "{error}");

    // Disambiguated: hits.
    read(json!({"task_id":"q14-dup","field":"delivery","project_id":second.key}))
        .await
        .expect("project_id disambiguates");
}

/// Q15: normal-read pagination and the delivery shape are HEAD's — the
/// fit loop measures full identities including every already-loaded
/// part, so pages never exceed what HEAD's byte cap allows; and the
/// finished output NEVER carries object_revision: not on range parts,
/// not on delivery, not on the project-qualified task object (which is
/// not a memory reference). Only exact memory object reads keep the
/// hash, through pagination AND the second compaction check_result
/// performs.
#[tokio::test]
async fn q15_read_range_delivery_and_memory_revision_contract() {
    let env = make_env();
    let body = "x".repeat(440);
    for _ in 0..64 {
        crate::tool::context_query_tests::append_user(env.fixture.host.context(), &body);
    }
    // Range read, exactly 3 pages like the baseline, no revision on any
    // part, pages tile the 65 messages with at most the baseline's 22
    // parts per page.
    let mut seen: Vec<String> = Vec::new();
    let mut counts = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..8 {
        let mut args = json!({"scope":"session","target":{"kind":"range","start_ref":"m00001","end_ref":"m00065"}});
        if let Some(c) = &cursor {
            args["cursor"] = json!(c);
        }
        let page = call(&env, "read_context", args)
            .await
            .expect("each range page reads without a budget error");
        let parts = page["parts"].as_array().expect("parts");
        counts.push(parts.len());
        assert!(
            parts.len() <= 22,
            "no page packs more than the baseline's 22 parts: {}",
            parts.len()
        );
        seen.extend(
            parts
                .iter()
                .map(|part| part["identity"]["ref"].as_str().expect("ref").to_owned()),
        );
        assert!(
            !contains_key_deep(&page, "object_revision"),
            "a session range never carries the hash"
        );
        if page["next_cursor"].is_null() {
            break;
        }
        cursor = page["next_cursor"].as_str().map(str::to_owned);
    }
    assert_eq!(
        counts.len(),
        3,
        "exactly the baseline's 3 pages: {counts:?}"
    );
    let mut unique: std::collections::BTreeSet<_> = seen.iter().cloned().collect();
    for index in 1..=65 {
        assert!(
            unique.remove(&format!("m{index:05}")),
            "m{index:05} appears in the pages"
        );
    }

    // Delivery: neither the bare nor the project-qualified task object
    // carries object_revision — `project:<key>:t<id>/delivery` is NOT a
    // memory reference.
    crate::tool::context_query_tests::create_task(&env.store, "report");
    crate::tool::context_query_tests::save_received(&env.store, "report", Some("result"), &[]);
    for project in [Value::Null, json!(env.fixture.host.project().key)] {
        let page = call(
            &env,
            "read_delivery",
            json!({"task_id":"report","field":"delivery","project_id":project}),
        )
        .await
        .expect("the delivery reads");
        assert!(
            !contains_key_deep(&page, "object_revision"),
            "delivery never carries the hash: {page}"
        );
    }

    // The one exception: an exact memory object read keeps the hash on
    // EVERY part across pagination, and a second compaction (the pass
    // check_result performs) cannot strip it.
    let memory = crate::memory::tests::write_conflict::memory_env();
    let payload = "full memory page text\n".repeat(2700);
    let created = crate::memory::tests::write_conflict::write_call(
        &memory,
        crate::memory::tests::write_conflict::create_args(
            "project",
            crate::memory::tests::write_conflict::note_entry("q15 memory", &payload),
        ),
    )
    .await
    .expect("the memory entry is created");
    let hash = created["content_hash"].as_str().expect("hash").to_owned();
    let mut args = json!({
        "scope":"memory","target":{"kind":"object","ref":created["ref"]},
        "pointer":"/body","lines":{"count":3200}
    });
    let mut collected = String::new();
    let mut pages = 0;
    for _ in 0..10 {
        let out = crate::memory::tests::write_conflict::read_call_public(&memory, args.clone())
            .await
            .expect("the memory page reads");
        // The second compaction — what check_result does — is a no-op
        // and cannot lose the hash.
        let repeated = crate::context::query::limited_for_test(out.clone(), 8000, 32768)
            .expect("the second compaction still fits");
        assert_eq!(repeated, out, "repeated compaction is idempotent");
        for part in repeated["parts"].as_array().expect("parts") {
            assert_eq!(
                part["identity"]["object_revision"],
                json!(hash),
                "every memory part carries the content hash"
            );
            collected.push_str(part["text"].as_str().expect("text"));
        }
        pages += 1;
        if out["next_cursor"].is_null() {
            break;
        }
        args["cursor"] = out["next_cursor"].clone();
    }
    assert!(pages >= 2, "the payload really paginated: {pages}");
    assert_eq!(collected, payload, "the pages reassemble the payload");
}

/// P5 E1: the real 429 shape — codex needs_review + termination returned
/// + stop_reason end_turn + error null, a multi-kilobyte progress
/// delivery folded away behind a one-line 429 final. The view must carry
/// end_facts with byte counts and a read_with pointing at read_delivery,
/// no fabricated reason; executing read_with's arguments verbatim against
/// the persisted record — whose delivery lives ONLY in the codex outcome,
/// never in received — must return the full delivery.
#[tokio::test]
async fn p5_real_429_shape_triggers_end_facts_and_reads_back() {
    let final_text = "OpenAI error: 429 rate limit reached";
    let progress = "exploring the repository layout\n".repeat(100);
    let delivery = format!("{progress}{final_text}");
    assert!(
        delivery
            .len()
            .saturating_sub(final_text.len().max(final_text.len()))
            >= 1024,
        "the fixture really hides more than a kilobyte of progress"
    );
    let codex_outcome = json!({
        "cancelled_before_dispatch": false,
        "termination": "returned",
        "cancellation_requested": null,
        "stop_reason": "end_turn",
        "error": null,
        "protocol_error": null,
        "final_message": final_text,
        "delivery": delivery,
        "truncated": false,
    });
    let output_json = json!({
        "worker": {
            "task_id": "p5rl",
            "status": "needs_review",
            "summary": final_text,
            "session_id": uuid::Uuid::new_v4(),
            "usage": null,
            "changed_files": null,
            "tests": null,
            "remaining_issues": [],
            "worktree_path": null
        },
        "candidate": {"state": "not_applicable"},
        "native": null,
        "generic": null,
        "claude": null,
        "codex": {"outcome": codex_outcome},
        "antigravity": null,
        "grok": null
    });
    let received_json = json!({
        "final_message": final_text,
        "delivery": "",
        "observations": [],
        "events": []
    });
    let view =
        crate::context::result_view::worker_result("p5rl", output_json, &received_json, None)
            .expect("the view builds");
    let facts = &view["end_facts"];
    assert!(facts.is_object(), "end_facts exist: {view}");
    assert_eq!(facts["backend"], json!("codex"));
    assert_eq!(facts["status"], json!("needs_review"));
    assert_eq!(facts["termination"], json!("returned"));
    assert_eq!(facts["stop_reason"], json!("end_turn"));
    assert!(
        facts.get("reason").is_none(),
        "no error exists, so no reason is fabricated: {facts}"
    );
    assert!(
        !serde_json::to_string(facts).unwrap().contains("rate limit"),
        "nothing in end_facts is scraped out of the natural-language text"
    );
    assert_eq!(facts["delivery"]["delivery_bytes"], json!(delivery.len()));
    assert_eq!(facts["delivery"]["summary_bytes"], json!(final_text.len()));
    assert_eq!(
        facts["delivery"]["final_message_bytes"],
        json!(final_text.len())
    );
    let read_with = facts["delivery"]["read_with"].clone();
    assert_eq!(read_with["tool"], json!("read_delivery"));
    assert_eq!(
        read_with["arguments"],
        json!({"task_id": "p5rl", "field": "delivery"}),
        "the codex outcome delivery pointer is covered by read_delivery"
    );

    // The persisted task: the delivery lives ONLY in the codex outcome —
    // no received file exists at all, so /received/delivery cannot win
    // the fallback race as an empty string.
    let env = make_env();
    create_task(&env.store, "p5rl");
    let mut record = env.store.load("p5rl").unwrap().expect("the task exists");
    let outcome: crate::worker::backend::codex::CodexOutcome =
        serde_json::from_value(codex_outcome).expect("the outcome decodes");
    record.backend =
        crate::worker::task::BackendField(Some(crate::worker::task::BackendState::Codex(
            Box::new(crate::worker::backend::codex::CodexTaskRecord {
                outcome: Some(outcome),
                ..Default::default()
            }),
        )));
    std::fs::write(
        env.store.query_source_path("p5rl").unwrap(),
        serde_json::to_vec_pretty(&record).unwrap(),
    )
    .unwrap();

    // Executing read_with's arguments verbatim returns the full delivery.
    let page = call(&env, "read_delivery", read_with["arguments"].clone())
        .await
        .expect("read_delivery follows the codex outcome fallback");
    assert_eq!(
        page["text"].as_str().expect("text"),
        delivery,
        "the complete delivery reads back"
    );
    assert!(
        page["next_cursor"].is_null(),
        "the delivery fits one page: {}",
        page["next_cursor"]
    );
}

/// P5 E1: a received file that EXISTS but records no delivery_chunk —
/// the run streamed nothing, only events and the final message — still
/// parses to `"delivery": ""` in the received store. That empty string
/// must not shadow the non-empty outcome fallback: read_delivery skips
/// it and returns the codex outcome's 3.5KB progress delivery whole.
/// The end_facts side is re-derived from the same shape: the view names
/// read_delivery, and executing its arguments verbatim reads the full
/// outcome copy rather than the empty received one.
#[tokio::test]
async fn p5_received_without_delivery_chunk_falls_back_to_outcome() {
    let final_text = "codex final report";
    // ~3.5KB of progress ahead of the final report, exactly what a
    // verbose codex run keeps in its outcome delivery.
    let progress = "exploring the repository layout\n".repeat(111);
    let delivery = format!("{progress}{final_text}");
    assert!(
        delivery.len().saturating_sub(final_text.len()) >= 1024,
        "the fixture really hides more than a kilobyte of progress"
    );
    let codex_outcome = json!({
        "cancelled_before_dispatch": false,
        "termination": "returned",
        "cancellation_requested": null,
        "stop_reason": "end_turn",
        "error": null,
        "protocol_error": null,
        "final_message": final_text,
        "delivery": delivery,
        "truncated": false,
    });
    let output_json = json!({
        "worker": {
            "task_id": "p5empty",
            "status": "needs_review",
            "summary": final_text,
            "session_id": uuid::Uuid::new_v4(),
            "usage": null,
            "changed_files": null,
            "tests": null,
            "remaining_issues": [],
            "worktree_path": null
        },
        "candidate": {"state": "not_applicable"},
        "native": null,
        "generic": null,
        "claude": null,
        "codex": {"outcome": codex_outcome},
        "antigravity": null,
        "grok": null
    });
    // What the received store yields for a content.jsonl without any
    // delivery_chunk line: delivery is the empty string.
    let received_json = json!({
        "final_message": final_text,
        "delivery": "",
        "observations": [],
        "events": []
    });
    let view =
        crate::context::result_view::worker_result("p5empty", output_json, &received_json, None)
            .expect("the view builds");
    let facts = &view["end_facts"];
    assert!(
        facts.is_object(),
        "the hidden progress fires end_facts: {view}"
    );
    let read_with = facts["delivery"]["read_with"].clone();
    assert_eq!(read_with["tool"], json!("read_delivery"));
    assert_eq!(
        read_with["arguments"],
        json!({"task_id": "p5empty", "field": "delivery"}),
        "the codex outcome delivery pointer is covered by read_delivery"
    );

    // The persisted task: the outcome carries the delivery, and the
    // received file EXISTS — recording only the final message and one
    // event, never a delivery_chunk — so /received/delivery parses to
    // the empty string that must not win the fallback race.
    let env = make_env();
    create_task(&env.store, "p5empty");
    let mut record = env.store.load("p5empty").unwrap().expect("the task exists");
    let outcome: crate::worker::backend::codex::CodexOutcome =
        serde_json::from_value(codex_outcome).expect("the outcome decodes");
    record.backend =
        crate::worker::task::BackendField(Some(crate::worker::task::BackendState::Codex(
            Box::new(crate::worker::backend::codex::CodexTaskRecord {
                outcome: Some(outcome),
                ..Default::default()
            }),
        )));
    std::fs::write(
        env.store.query_source_path("p5empty").unwrap(),
        serde_json::to_vec_pretty(&record).unwrap(),
    )
    .unwrap();
    let directory = env
        .store
        .query_source_path("p5empty")
        .unwrap()
        .with_extension("received");
    std::fs::create_dir_all(&directory).unwrap();
    let mut lines = String::new();
    for (field, value) in [
        ("final_message", json!(final_text)),
        ("event", json!({"kind": "turn_started"})),
    ] {
        lines.push_str(&json!({"field": field, "value": value}).to_string());
        lines.push('\n');
    }
    std::fs::write(directory.join("content.jsonl"), lines).unwrap();
    let parsed = env.store.received("p5empty").expect("received parses");
    assert_eq!(
        parsed["delivery"],
        json!(""),
        "fixture precondition: no delivery_chunk means an empty received delivery"
    );

    // Executing read_with's arguments verbatim returns the full outcome
    // copy — the empty /received/delivery must not shadow it.
    let page = call(&env, "read_delivery", read_with["arguments"].clone())
        .await
        .expect("read_delivery skips the empty received delivery");
    assert_eq!(
        page["text"].as_str().expect("text"),
        delivery,
        "the complete outcome delivery reads back, not the empty received copy"
    );
    assert!(
        page["next_cursor"].is_null(),
        "the delivery fits one page: {}",
        page["next_cursor"]
    );
}
