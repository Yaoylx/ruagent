//! Working-state chain tests (stage5 §6): W semantics through the real tool
//! and runtime, L legacy load/convert/import compatibility, B over-budget
//! behaviour and C wire/report compatibility. Every test is one fixture
//! plus a direct call — no threads, no waiting. W tests go through the
//! tool's JSON interface only, so they compile against the baseline too.

use crate::host::test_host_fixture;
use crate::tool::{Tool, WorkingStateUpdateTool};
use serde_json::{Value, json};

fn update_tool(fixture: &crate::host::TestFixture) -> WorkingStateUpdateTool {
    WorkingStateUpdateTool::new(fixture.host.context().clone())
}

async fn ws_call(fixture: &crate::host::TestFixture, args: Value) -> Result<Value, String> {
    update_tool(fixture)
        .execute(&args.to_string())
        .await
        .map(|out| serde_json::from_str(&out).expect("the tool returns JSON"))
        .map_err(|error| error.to_string())
}

fn context_json_path(fixture: &crate::host::TestFixture) -> std::path::PathBuf {
    fixture
        .paths
        .session_dir(fixture.host.project(), fixture.host.session_id())
        .join("context.json")
}

// ---------------------------------------------------------------------------
// L series: legacy v5 fixtures, byte-exact legacy shapes.
// ---------------------------------------------------------------------------

/// The legacy working_state of the L1 fixture: goal, one entry of every
/// form structure, three UUID-keyed todos and a task-returned binding.
fn legacy_working_state() -> Value {
    let id_open = "11111111-1111-4111-8111-111111111111";
    let id_delivery = "22222222-2222-4222-8222-222222222222";
    let id_done = "33333333-3333-4333-8333-333333333333";
    json!({
        "revision": 42,
        "model_state": {
            "goal_interpretation": "fixture-goal",
            "beliefs": [{
                "text": "fixture-belief",
                "evidence_refs": ["m00001"],
                "confidence": "medium",
                "uncertainties": ["u1"],
                "refutation_conditions": ["r1"]
            }],
            "claims_to_verify": [{
                "text": "fixture-claim",
                "source_refs": ["m00002"],
                "verification_needed": "verify-x"
            }],
            "open_questions": [{
                "text": "fixture-question",
                "source_refs": ["m00003"]
            }],
            "next_actions": [{
                "text": "fixture-action",
                "task_id": "t-fixture",
                "evidence_refs": ["m00004"]
            }]
        },
        "todos": {
            id_open: {"id": id_open, "body": "open-task", "status": "open",
                "when": {"kind":"task_returned","task_id":"t-fixture"}},
            id_delivery: {"id": id_delivery, "body": "delivery-todo", "status": "open",
                "when": {"kind":"before_delivery"}},
            id_done: {"id": id_done, "body": "done-todo", "status": "done", "when": null}
        }
    })
}

fn legacy_intent_reminders() -> Value {
    json!([{
        "ref": "todo/11111111-1111-4111-8111-111111111111",
        "body": "open-task",
        "task_id": "t-fixture",
        "reminder_not_authorization": true
    }])
}

/// The notes the conversion of `legacy_working_state` must produce,
/// byte-exact (§2.5.4 fixed section order and joins).
fn expected_notes() -> String {
    [
        "[Legacy Beliefs]\n- fixture-belief | evidence: m00001 | confidence: medium | uncertainties: u1 | refuted if: r1",
        "[Legacy Claims to Verify]\n- fixture-claim | sources: m00002 | verification needed: verify-x",
        "[Legacy Open Questions]\n- fixture-question | sources: m00003",
        "[Legacy Next Actions]\n- fixture-action | task: t-fixture | evidence: m00004",
        "[Legacy Todo Triggers]\n- todo 11111111-1111-4111-8111-111111111111: remind when task t-fixture returns (this trigger is retired; the todo itself is kept unchanged)",
    ]
    .join("\n")
}

/// A real exported v5 context with `working_state` and `intent_reminders`
/// replaced by caller-chosen values, written to a fresh temp path.
fn write_legacy_fixture(
    fixture: &crate::host::TestFixture,
    working_state: Value,
    intent_reminders: Option<Value>,
) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("ruagent-lfix-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&path).unwrap();
    let context_path = path.join("context.json");
    let mut exported = fixture
        .host
        .context()
        .lock()
        .unwrap()
        .loaded_state()
        .export_value()
        .expect("export");
    exported["working_state"] = working_state;
    match intent_reminders {
        Some(reminders) => exported["intent_reminders"] = reminders,
        None => {
            exported.as_object_mut().unwrap().remove("intent_reminders");
        }
    }
    std::fs::write(
        &context_path,
        serde_json::to_string_pretty(&exported).unwrap(),
    )
    .unwrap();
    context_path
}

/// L1: the old shape loads, converts byte-exactly, drops the reminders
/// and survives a save/load roundtrip in the new shape without them.
#[tokio::test]
async fn l1_legacy_v5_loads_and_converts() {
    let fixture = test_host_fixture();
    let context_path = write_legacy_fixture(
        &fixture,
        legacy_working_state(),
        Some(legacy_intent_reminders()),
    );
    let mut state = super::ContextState::load(&context_path).expect("legacy file loads");
    let snapshot = serde_json::to_value(state.working_state_public()).unwrap();
    let working = state.working_state_public().clone();
    assert_eq!(working.revision, 42, "the revision carries over");
    assert_eq!(working.goal, "fixture-goal");
    assert_eq!(working.notes, expected_notes(), "byte-exact conversion");
    let ids: Vec<&str> = working.todos.iter().map(|todo| todo.id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "11111111-1111-4111-8111-111111111111",
            "22222222-2222-4222-8222-222222222222",
            "33333333-3333-4333-8333-333333333333"
        ],
        "key order of the old map"
    );
    assert_eq!(working.todos[0].body, "open-task");
    assert!(!working.todos[0].before_delivery, "task_returned is gone");
    assert!(working.todos[1].before_delivery, "before_delivery survives");
    assert_eq!(
        working.todos[2].status,
        super::working_state::TodoStatus::Done
    );
    // Save and reload: the on-disk shape is the new one, without any
    // intent_reminders key, and the roundtrip is stable.
    state.save_atomic(&context_path).expect("save");
    // The save stores in the journal; the projection text is the exact
    // bytes a legacy save would write, so the same shape assertions hold.
    let saved = super::ContextState::load(&context_path).expect("reload");
    let on_disk: Value = serde_json::from_str(&saved.persisted_projection_text().unwrap()).unwrap();
    assert!(
        on_disk.get("intent_reminders").is_none(),
        "the reminders key is gone"
    );
    assert!(
        on_disk["working_state"].get("model_state").is_none(),
        "the new shape is persisted"
    );
    let reloaded = super::ContextState::load(&context_path).expect("reload");
    assert_eq!(
        serde_json::to_value(reloaded.working_state_public()).unwrap(),
        snapshot,
        "save/load roundtrip is stable"
    );
    let _ = std::fs::remove_dir_all(context_path.parent().unwrap());
}

/// L2: each old-rule corruption fails the load and leaves the source file
/// byte-identical. These files could never be opened by the old program
/// either (budget, key/id mismatch, empty id/body, bad task ref, unknown
/// field) or could not be opened without the reminders array at all.
#[tokio::test]
async fn l2_corrupt_legacy_states_fail_without_touching_the_source() {
    let fixture = test_host_fixture();
    let mut over_budget = legacy_working_state();
    over_budget["model_state"]["goal_interpretation"] = json!("x".repeat(17000));
    let mut key_mismatch = legacy_working_state();
    key_mismatch["todos"]["22222222-2222-4222-8222-222222222222"]["id"] =
        json!("99999999-9999-4999-8999-999999999999");
    let mut empty_id = legacy_working_state();
    empty_id["todos"]["22222222-2222-4222-8222-222222222222"]["id"] = json!("");
    let mut empty_body = legacy_working_state();
    empty_body["todos"]["11111111-1111-4111-8111-111111111111"]["body"] = json!("  ");
    let mut bad_task = legacy_working_state();
    bad_task["todos"]["11111111-1111-4111-8111-111111111111"]["when"]["task_id"] = json!("Bad ID");
    let mut unknown_field = legacy_working_state();
    unknown_field["surprise"] = json!(true);
    let cases: Vec<(Value, Option<Value>, &str)> = vec![
        (
            over_budget,
            Some(legacy_intent_reminders()),
            "over-budget model_state",
        ),
        (
            key_mismatch,
            Some(legacy_intent_reminders()),
            "key/id mismatch",
        ),
        (empty_id, Some(legacy_intent_reminders()), "empty id"),
        (empty_body, Some(legacy_intent_reminders()), "empty body"),
        (bad_task, Some(legacy_intent_reminders()), "bad task id"),
        (
            unknown_field,
            Some(legacy_intent_reminders()),
            "unknown field",
        ),
        (legacy_working_state(), None, "missing intent_reminders"),
        (
            legacy_working_state(),
            Some(json!({})),
            "intent_reminders object",
        ),
        (
            legacy_working_state(),
            Some(json!(null)),
            "intent_reminders null",
        ),
    ];
    for (working_state, reminders, label) in cases {
        let context_path = write_legacy_fixture(&fixture, working_state, reminders);
        let before = std::fs::read(&context_path).unwrap();
        let result = super::ContextState::load(&context_path);
        assert!(result.is_err(), "{label} must fail the load");
        assert_eq!(
            std::fs::read(&context_path).unwrap(),
            before,
            "{label}: the source bytes are untouched"
        );
        let _ = std::fs::remove_dir_all(context_path.parent().unwrap());
    }
}

/// L5: the persisted new shape is strict — every key the writer emits is
/// required on read, so a truncated or hand-edited object fails instead of
/// being silently filled with empty values. `{"revision":42}` alone (the
/// audit counter-example, reminders array present or not) must be
/// refused, and so must every mixture of the old and new shapes. The one
/// positive control (the complete minimal shape) guards against
/// over-strictness; L1 and L4 cover the legacy and v3 positives.
#[tokio::test]
async fn l5_strict_new_shape_requires_every_persisted_field() {
    let fixture = test_host_fixture();
    let complete = json!({"revision":42,"goal":"g","notes":"n","todos":[]});
    let mut missing_todos = complete.clone();
    missing_todos.as_object_mut().unwrap().remove("todos");
    let mut missing_goal = complete.clone();
    missing_goal.as_object_mut().unwrap().remove("goal");
    let mut missing_notes = complete.clone();
    missing_notes.as_object_mut().unwrap().remove("notes");
    let revision_only = json!({"revision":42});
    let todo_missing_before_delivery = json!({
        "revision":42,"goal":"","notes":"",
        "todos":[{"id":"a","body":"b","status":"open"}]
    });
    let mut mixed_new_keys = legacy_working_state();
    mixed_new_keys["goal"] = json!("g");
    mixed_new_keys["notes"] = json!("n");
    let mut mixed_old_keys = complete.clone();
    mixed_old_keys["model_state"] = legacy_working_state()["model_state"].clone();
    let mut unknown_key = complete.clone();
    unknown_key["surprise"] = json!(true);
    let failing: Vec<(Value, Option<Value>, &str)> = vec![
        (revision_only.clone(), None, "revision only"),
        (
            revision_only,
            Some(legacy_intent_reminders()),
            "revision only, reminders present (the audit probe shape)",
        ),
        (missing_todos, None, "missing todos"),
        (missing_goal, None, "missing goal"),
        (missing_notes, None, "missing notes"),
        (
            todo_missing_before_delivery,
            None,
            "todo missing before_delivery",
        ),
        (mixed_new_keys, None, "legacy shape plus slim keys"),
        (mixed_old_keys, None, "slim shape plus model_state"),
        (unknown_key, None, "unknown key"),
    ];
    for (working_state, reminders, label) in failing {
        let context_path = write_legacy_fixture(&fixture, working_state, reminders);
        let before = std::fs::read(&context_path).unwrap();
        let result = super::ContextState::load(&context_path);
        assert!(result.is_err(), "{label} must fail the load");
        assert_eq!(
            std::fs::read(&context_path).unwrap(),
            before,
            "{label}: the source bytes are untouched"
        );
        let _ = std::fs::remove_dir_all(context_path.parent().unwrap());
    }
    // Positive control: the complete minimal new shape loads.
    let context_path = write_legacy_fixture(&fixture, complete, None);
    let state = super::ContextState::load(&context_path).expect("the complete shape loads");
    assert_eq!(state.working_state_public().revision, 42);
    assert_eq!(state.working_state_public().goal, "g");
    assert_eq!(state.working_state_public().notes, "n");
    let _ = std::fs::remove_dir_all(context_path.parent().unwrap());
}

/// L3: an archive carrying the old shape imports, converts and behaves;
/// a corrupt archive fails the import without leaving a session behind.
#[tokio::test]
async fn l3_legacy_archive_imports_and_converts() {
    let fixture = test_host_fixture();
    let export_path = std::env::temp_dir()
        .join(format!("ruagent-l3-{}", uuid::Uuid::new_v4()))
        .join("archive.json");
    std::fs::create_dir_all(export_path.parent().unwrap()).unwrap();
    crate::session::export(
        &fixture.paths,
        fixture.host.project(),
        fixture.host.session_id(),
        &export_path,
    )
    .expect("export");
    // Patch the archive's context into the old shape.
    let mut archive: Value =
        serde_json::from_str(&std::fs::read_to_string(&export_path).unwrap()).unwrap();
    archive["context"]["working_state"] = legacy_working_state();
    archive["context"]["intent_reminders"] = legacy_intent_reminders();
    std::fs::write(
        &export_path,
        serde_json::to_string_pretty(&archive).unwrap(),
    )
    .unwrap();
    let metadata = crate::session::import(
        &fixture.paths,
        fixture.host.project(),
        &fixture.project_root,
        &export_path,
    )
    .expect("the old-shape archive imports");
    let imported_context = fixture
        .paths
        .session_dir(fixture.host.project(), &metadata.id)
        .join("context.json");
    // Before the first save the file on disk is still the old shape and
    // every load converts it.
    let state = super::ContextState::load(&imported_context).expect("imported session loads");
    let working = state.working_state_public();
    assert_eq!(working.revision, 42);
    assert_eq!(working.goal, "fixture-goal");
    assert_eq!(working.notes, expected_notes());
    assert_eq!(working.todos.len(), 3);
    // The first real update on the imported session: revision advances on
    // top of the carried-over 42, the state persists in the new shape and
    // the reopen is byte-identical in memory.
    let (candidate, report) = state
        .update_working_state_with(super::working_state::WorkingStateUpdate {
            goal: Some("imported-goal".into()),
            notes: None,
            todos: None,
        })
        .expect("the first update applies");
    assert_eq!(report.revision, 43);
    let mut candidate = candidate.expect("a real update changes the state");
    candidate
        .save_atomic(&imported_context)
        .expect("save after update");
    let saved = super::ContextState::load(&imported_context).expect("saved session loads");
    let on_disk: Value = serde_json::from_str(&saved.persisted_projection_text().unwrap()).unwrap();
    assert_eq!(on_disk["working_state"]["revision"], 43);
    assert!(on_disk["working_state"].get("model_state").is_none());
    assert!(on_disk.get("intent_reminders").is_none());
    let reopened = super::ContextState::load(&imported_context).expect("reopen after update");
    let reopened_working = reopened.working_state_public();
    assert_eq!(reopened_working.revision, 43);
    assert_eq!(reopened_working.goal, "imported-goal");
    assert_eq!(reopened_working.notes, expected_notes());
    assert_eq!(reopened_working.todos.len(), 3);

    // A corrupt archive — here: reminders missing — fails the import,
    // leaves the archive byte-identical and creates no session directory.
    let corrupt_path = export_path.with_file_name("corrupt.json");
    archive["context"]
        .as_object_mut()
        .unwrap()
        .remove("intent_reminders");
    std::fs::write(
        &corrupt_path,
        serde_json::to_string_pretty(&archive).unwrap(),
    )
    .unwrap();
    let before = std::fs::read(&corrupt_path).unwrap();
    let sessions_before = std::fs::read_dir(fixture.paths.project_dir(fixture.host.project()))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".session-import-")
        })
        .count();
    assert!(
        crate::session::import(
            &fixture.paths,
            fixture.host.project(),
            &fixture.project_root,
            &corrupt_path,
        )
        .is_err(),
        "the corrupt archive is refused"
    );
    assert_eq!(
        std::fs::read(&corrupt_path).unwrap(),
        before,
        "the archive bytes are untouched"
    );
    let staging_left = std::fs::read_dir(fixture.paths.project_dir(fixture.host.project()))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".session-import-")
        })
        .count();
    assert_eq!(
        staging_left, sessions_before,
        "no import staging directory remains"
    );

    // The strict new shape at the import boundary: `{"revision":42}` with
    // or without the reminders array, and a new/old mixture — every one is
    // refused with the archive byte-identical and no new session or
    // staging directory in the project.
    let dir_entries = || -> Vec<String> {
        let mut entries: Vec<String> =
            std::fs::read_dir(fixture.paths.project_dir(fixture.host.project()))
                .unwrap()
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect();
        entries.sort();
        entries
    };
    let mut mixed = json!({"revision":42,"goal":"","notes":"","todos":[]});
    mixed["model_state"] = legacy_working_state()["model_state"].clone();
    for (index, (state_value, with_reminders, label)) in [
        (
            json!({"revision":42}),
            true,
            "revision only, reminders present",
        ),
        (json!({"revision":42}), false, "revision only, no reminders"),
        (mixed, false, "mixed old/new shape"),
    ]
    .into_iter()
    .enumerate()
    {
        let path = export_path.with_file_name(format!("strict-corrupt-{index}.json"));
        archive["context"]["working_state"] = state_value;
        if with_reminders {
            archive["context"]["intent_reminders"] = legacy_intent_reminders();
        } else {
            archive["context"]
                .as_object_mut()
                .unwrap()
                .remove("intent_reminders");
        }
        std::fs::write(&path, serde_json::to_string_pretty(&archive).unwrap()).unwrap();
        let before = std::fs::read(&path).unwrap();
        let entries_before = dir_entries();
        assert!(
            crate::session::import(
                &fixture.paths,
                fixture.host.project(),
                &fixture.project_root,
                &path,
            )
            .is_err(),
            "{label} must be refused"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "{label}: the archive bytes are untouched"
        );
        assert_eq!(
            dir_entries(),
            entries_before,
            "{label}: no session or staging directory remains"
        );
    }
    let _ = std::fs::remove_dir_all(export_path.parent().unwrap());
}

/// L4: a v3 file opens with the default empty working state.
#[tokio::test]
async fn l4_v3_opens_with_default_working_state() {
    let fixture = test_host_fixture();
    let mut exported = fixture
        .host
        .context()
        .lock()
        .unwrap()
        .loaded_state()
        .export_value()
        .expect("export");
    // Reduce the export to the v3 shape: the base keys only, version 3.
    let mut v3 = serde_json::Map::new();
    for key in [
        "schema_version",
        "next_message_sequence",
        "next_block_sequence",
        "messages",
        "blocks",
        "refs",
        "last_input_tokens",
    ] {
        v3.insert(
            key.into(),
            exported.as_object_mut().unwrap().remove(key).unwrap(),
        );
    }
    v3.insert("schema_version".into(), json!(3));
    let path = std::env::temp_dir().join(format!("ruagent-v3fix-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&path).unwrap();
    let context_path = path.join("context.json");
    std::fs::write(
        &context_path,
        serde_json::to_string_pretty(&Value::Object(v3)).unwrap(),
    )
    .unwrap();
    let state = super::ContextState::load(&context_path).expect("v3 loads");
    let working = state.working_state_public();
    assert_eq!(working.revision, 0);
    assert!(working.goal.is_empty());
    assert!(working.notes.is_empty());
    assert!(working.todos.is_empty());
    let _ = std::fs::remove_dir_all(&path);
}

// ---------------------------------------------------------------------------
// B series: over-budget states never wedge.
// ---------------------------------------------------------------------------

/// B1: an over-budget notes payload loads and saves; todo-only updates,
/// clearing and shrinking always succeed, and only a further-growing
/// goal/notes update is refused with the budget error.
#[tokio::test]
async fn b1_over_budget_state_stays_editable() {
    let fixture = test_host_fixture();
    let mut exported = fixture
        .host
        .context()
        .lock()
        .unwrap()
        .loaded_state()
        .export_value()
        .expect("export");
    exported["working_state"] = json!({
        "revision": 7,
        "goal": "",
        "notes": "x".repeat(20000),
        "todos": []
    });
    // A new-shape envelope must not carry the reminders key; exports
    // never do, so nothing else to patch.
    let path = std::env::temp_dir().join(format!("ruagent-b1fix-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&path).unwrap();
    let context_path = path.join("context.json");
    std::fs::write(
        &context_path,
        serde_json::to_string_pretty(&exported).unwrap(),
    )
    .unwrap();
    let state = super::ContextState::load(&context_path).expect("over-budget file loads");
    assert_eq!(state.working_state_public().notes.len(), 20000);
    let mut state = state;
    state
        .save_atomic(&context_path)
        .expect("over-budget file saves");

    // Verify the update logic directly on the loaded state and its
    // budget rules through the state-level semantics: todo-only updates
    // and shrinking/clearing must succeed even though the state is way
    // over budget.
    let loaded = super::ContextState::load(&context_path).expect("load the over-budget state");
    let (candidate, report) = loaded
        .update_working_state_with(super::working_state::WorkingStateUpdate {
            goal: None,
            notes: None,
            todos: Some(vec![super::working_state::TodoUpdate {
                id: None,
                body: Some("todo-only".into()),
                status: None,
                before_delivery: None,
            }]),
        })
        .expect("todo-only updates succeed over budget");
    assert!(candidate.is_some());
    assert!(report.changed);
    // Clearing the notes succeeds and is allowed even though the result
    // is still an ordinary state.
    let (cleared, _) = loaded
        .update_working_state_with(super::working_state::WorkingStateUpdate {
            goal: None,
            notes: Some(String::new()),
            todos: None,
        })
        .expect("clearing notes succeeds");
    assert!(cleared.is_some());
    // Growing the notes further is refused with the budget error.
    let error = match loaded.update_working_state_with(super::working_state::WorkingStateUpdate {
        goal: None,
        notes: Some("y".repeat(21000)),
        todos: None,
    }) {
        Ok(_) => panic!("further growth must be refused"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("BudgetExceeded") && error.to_string().contains("shorten"),
        "{error}"
    );
    let _ = std::fs::remove_dir_all(&path);
}

// ---------------------------------------------------------------------------
// C series: wire and report compatibility.
// ---------------------------------------------------------------------------

/// C1: the wire conversion carries the order, the beforeDelivery kind
/// only where flagged, and never a taskReturned.
#[tokio::test]
async fn c1_wire_conversion_shape() {
    let fixture = test_host_fixture();
    ws_call(
        &fixture,
        json!({"todos":[
            {"id":"w-plain","body":"c"},
            {"id":"w-mid","body":"b"},
            {"id":"w-bd","body":"a","before_delivery":true}
        ]}),
    )
    .await
    .expect("setup");
    let wire = crate::app_server::convert::working_state(
        fixture.host.context().lock().unwrap().working_state(),
    );
    let json = serde_json::to_value(&wire).unwrap();
    let ids: Vec<&str> = json["todos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|todo| todo["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["w-plain", "w-mid", "w-bd"], "insertion order");
    assert!(
        json["todos"][0].get("when").is_none() || json["todos"][0]["when"].is_null(),
        "unflagged todos carry no when: {json}"
    );
    assert_eq!(json["todos"][2]["when"]["kind"], "beforeDelivery");
    assert!(
        !json.to_string().contains("taskReturned"),
        "taskReturned never appears: {json}"
    );
}

/// C3: the context report carries a fixed empty intent_reminders array
/// and context_status reports its total as zero.
#[tokio::test]
async fn c3_report_and_status_carry_empty_reminders() {
    let fixture = test_host_fixture();
    let report = fixture
        .host
        .context()
        .lock()
        .unwrap()
        .context_report()
        .expect("report");
    assert!(
        report.intent_reminders.is_empty(),
        "the reminders key is a fixed empty array"
    );
    let tool = crate::tool::ContextStatusTool::new(fixture.host.context().clone());
    let output = tool
        .execute(&json!({"target":"both"}).to_string())
        .await
        .expect("context_status succeeds");
    let value: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(
        value["intent_reminders_total"],
        json!(0),
        "context_status mirrors the empty list: {value}"
    );
}

/// §4.9/§4.11 文本 fixture: the context_status tool's answer for an
/// empty UNCONFIGURED runtime is pinned byte-for-byte in a committed
/// fixture — exactly the invocation M2 answered, exactly the bytes M2
/// emitted (838 bytes, `{"budget": null}` manifest stubs included),
/// compared with zero tolerance so a one-byte drift in any key, shape
/// or punctuation fails here, never in front of the model. The bare
/// runtime keeps machine identity out of the document entirely, so no
/// normalization is needed — the equality itself proves that.
#[tokio::test]
async fn context_status_text_is_byte_stable() {
    let dir = std::env::temp_dir().join(format!("ruagent-csbyte-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let runtime = crate::context::ContextRuntime::open(&dir.join("context.json"))
        .expect("bare runtime opens");
    let tool = crate::tool::ContextStatusTool::new(crate::context::shared_context(runtime));
    let output = tool.execute("{}").await.expect("context_status succeeds");
    let fixture_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/context/testdata/context-status-empty.txt");
    let pinned = std::fs::read_to_string(&fixture_path)
        .expect("the context_status byte fixture is committed");
    let _cleanup = std::fs::remove_dir_all(&dir);
    assert_eq!(
        pinned,
        output,
        "context_status drifted from the pinned M2 bytes ({}):\n{output}",
        fixture_path.display()
    );
}

/// L6: the archive damage matrix — every missing-field shape of the new
/// and the legacy working state fails BOTH the context load and the
/// session import. Before and after each failure the comparison covers
/// the damaged source bytes themselves, the project root's direct
/// children AND the sessions/ directory's direct children — nothing is
/// written, staged or left behind in any of them. The optional-field
/// shapes stay loadable as a control against over-strictness.
#[tokio::test]
async fn l6_archive_damage_matrix_never_writes_anything() {
    let fixture = test_host_fixture();
    let project = fixture.host.project();
    let top = fixture.paths.project_dir(project);
    let sessions = top.join("sessions");
    let names = |dir: &std::path::Path| {
        let mut items: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        items.sort();
        items
    };
    let scratch = std::env::temp_dir().join(format!("ruagent-l6-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&scratch).unwrap();
    let source = scratch.join("archive.json");
    crate::session::export(&fixture.paths, project, fixture.host.session_id(), &source)
        .expect("the real archive exports");
    let archive: Value = serde_json::from_slice(&std::fs::read(&source).unwrap()).unwrap();

    let new_state = json!({
        "revision": 0, "goal": "x", "notes": "",
        "todos": [{"id":"1","body":"a","before_delivery":false,"status":"open"}]
    });
    let legacy = legacy_working_state();
    let todo = "/todos/11111111-1111-4111-8111-111111111111";
    let mut cases: Vec<(Value, bool, String)> = Vec::new();
    for (state, parent, fields, old) in [
        (
            &new_state,
            "",
            vec!["revision", "goal", "notes", "todos"],
            false,
        ),
        (
            &new_state,
            "/todos/0",
            vec!["id", "body", "before_delivery", "status"],
            false,
        ),
        (&legacy, "", vec!["revision", "model_state"], true),
        (
            &legacy,
            "/model_state",
            vec![
                "goal_interpretation",
                "beliefs",
                "claims_to_verify",
                "open_questions",
                "next_actions",
            ],
            true,
        ),
        (
            &legacy,
            "/model_state/beliefs/0",
            vec![
                "text",
                "evidence_refs",
                "uncertainties",
                "refutation_conditions",
            ],
            true,
        ),
        (
            &legacy,
            "/model_state/claims_to_verify/0",
            vec!["text", "source_refs", "verification_needed"],
            true,
        ),
        (
            &legacy,
            "/model_state/open_questions/0",
            vec!["text", "source_refs"],
            true,
        ),
        (
            &legacy,
            "/model_state/next_actions/0",
            vec!["text", "evidence_refs"],
            true,
        ),
        (&legacy, todo, vec!["id", "body", "status"], true),
        (
            &legacy,
            "/todos/11111111-1111-4111-8111-111111111111/when",
            vec!["kind", "task_id"],
            true,
        ),
    ] {
        for field in fields {
            let mut damaged = state.clone();
            damaged
                .pointer_mut(parent)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove(field)
                .unwrap();
            cases.push((damaged, old, format!("{parent}/{field}")));
        }
    }
    cases.push((legacy.clone(), false, "missing reminders".into()));

    for (state, reminders, label) in cases {
        let mut doc = archive.clone();
        doc["context"]["working_state"] = state;
        if reminders {
            doc["context"]["intent_reminders"] = legacy_intent_reminders();
        } else {
            doc["context"]
                .as_object_mut()
                .unwrap()
                .remove("intent_reminders");
        }
        // The standalone context fails the load with its bytes untouched.
        let standalone = scratch.join("standalone.json");
        let context_bytes = serde_json::to_vec(&doc["context"]).unwrap();
        std::fs::write(&standalone, &context_bytes).unwrap();
        assert!(
            super::ContextState::load(&standalone).is_err(),
            "load must fail: {label}"
        );
        assert_eq!(
            std::fs::read(&standalone).unwrap(),
            context_bytes,
            "{label}: the context file bytes are untouched"
        );
        // The full archive fails the import: same bytes afterwards, and
        // the project root plus sessions/ keep exactly the same direct
        // children — no session, no staging residue.
        std::fs::write(&source, serde_json::to_vec(&doc).unwrap()).unwrap();
        let original = std::fs::read(&source).unwrap();
        let before = (names(&top), names(&sessions));
        assert!(
            crate::session::import(&fixture.paths, project, &fixture.project_root, &source)
                .is_err(),
            "import must fail: {label}"
        );
        assert_eq!(
            std::fs::read(&source).unwrap(),
            original,
            "{label}: the archive bytes are untouched"
        );
        assert_eq!(
            (names(&top), names(&sessions)),
            before,
            "{label}: project root and sessions/ direct children unchanged"
        );
    }

    // Control: the genuinely optional legacy fields stay loadable.
    for (parent, field) in [
        ("", "todos"),
        ("/model_state/beliefs/0", "confidence"),
        ("/model_state/next_actions/0", "task_id"),
        (todo, "when"),
    ] {
        let mut state = legacy.clone();
        if parent.is_empty() {
            state.as_object_mut().unwrap().remove(field).unwrap();
        } else {
            state
                .pointer_mut(parent)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove(field)
                .unwrap();
        }
        let path = write_legacy_fixture(&fixture, state, Some(legacy_intent_reminders()));
        assert!(
            super::ContextState::load(&path).is_ok(),
            "optional {parent}/{field} still loads"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
    let _ = std::fs::remove_dir_all(&scratch);
}

/// The wire conversion is a faithful serialization of the domain
/// report: `convert::context_report_result` and the direct domain
/// serialization agree on every key and value — including the explicit
/// nulls that must never be dropped — apart from the documented key
/// casing of the wire projection. Any drift between the model tool
/// text and the RPC document fails here, not in production.
#[test]
fn wire_conversion_matches_domain_serialization_key_for_key() {
    let root = std::env::temp_dir().join(format!("ruagent-report-wire-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let context_path = root.join("context.json");
    let mut runtime = crate::context::runtime::ContextRuntime::open(&context_path).unwrap();
    runtime
        .append_input_and_prepare(&[crate::context::ContextMessage {
            origin: crate::context::Origin::UserInput,
            id: crate::context::MessageId::new(0),
            role: crate::context::ContextRole::User,
            blocks: vec![crate::context::CanonicalBlock::Text {
                text: "wire fidelity probe".into(),
            }],
            provenance: None,
            raw_payload: None,
            metadata: Default::default(),
        }])
        .unwrap();
    let report = runtime.context_report().expect("the report assembles");
    let map = runtime.context_map();
    let wire = crate::app_server::convert::context_report_result(&report, map);
    let wire_value = serde_json::to_value(&wire).expect("the wire result serializes");
    let domain_value = serde_json::to_value(&report).expect("the domain serializes");
    // The domain serializes snake_case keys; the wire conversion must
    // reproduce the SAME key set — the report is the local document
    // whose keys are its contract.
    let domain_keys: std::collections::BTreeSet<String> = domain_value
        .as_object()
        .expect("report object")
        .keys()
        .cloned()
        .collect();
    let wire_keys: std::collections::BTreeSet<String> = wire_value
        .as_object()
        .expect("wire object")
        .keys()
        .cloned()
        .collect();
    // The wire adds exactly one key the domain does not own: the
    // context map view, which the runtime projects separately.
    let mut expected_keys = domain_keys.clone();
    expected_keys.insert("context_map".to_owned());
    assert_eq!(
        wire_keys, expected_keys,
        "the wire conversion carries exactly the domain's key set plus context_map"
    );
    // Field by field the values agree — the conversion is a rename of
    // the typed facts, never a re-computation.
    for key in &domain_keys {
        assert_eq!(
            wire_value[key], domain_value[key],
            "{key} converts value-exactly"
        );
    }
    // The contract's explicit nulls survive the conversion on a
    // session without any measured request.
    for key in ["actual_minus_estimate", "cache_read_ratio"] {
        assert_eq!(
            wire_value[key],
            serde_json::Value::Null,
            "{key} is an explicit null on the wire"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// P4/D1: `compress_must_end_before` — the first ref of the current
/// response group — rides the `context_status` answer on every page:
/// with an empty include, with a partial include, and on the second
/// page of a paginated report. It is folded into the snapshot digest,
/// so once the boundary moves the outstanding cursor expires. The
/// empty-runtime byte fixture (no response group at all) is pinned
/// separately in `context_status_text_is_byte_stable`.
#[tokio::test]
async fn p4_context_status_names_compress_end_bound() {
    let fixture = test_host_fixture();
    let context = fixture.host.context().clone();
    let answer = |text: &str| crate::context::ContextMessage {
        origin: crate::context::Origin::ModelOutput,
        id: crate::context::MessageId::new(0),
        role: crate::context::ContextRole::Assistant,
        blocks: vec![crate::context::CanonicalBlock::Text {
            text: text.to_owned(),
        }],
        provenance: Some(crate::context::ContextProvenance {
            provider: "anthropic_messages".into(),
            item_type: Some("message".into()),
        }),
        raw_payload: None,
        metadata: Default::default(),
    };
    let user = |text: &str| crate::context::ContextMessage {
        origin: crate::context::Origin::UserInput,
        id: crate::context::MessageId::new(0),
        role: crate::context::ContextRole::User,
        blocks: vec![crate::context::CanonicalBlock::Text {
            text: text.to_owned(),
        }],
        provenance: None,
        raw_payload: None,
        metadata: Default::default(),
    };
    {
        let mut runtime = context.lock().unwrap();
        runtime
            .append_input_and_prepare(&[user("第一句话")])
            .unwrap();
        runtime
            .append_output(&[answer("第一个回答")], None)
            .unwrap();
    }
    // The boundary is the first ref of the current response group —
    // the assistant answer just appended (m00002).
    let boundary = "m00002";
    let tool = crate::tool::ContextStatusTool::new(context.clone());
    for include in [json!([]), json!(["tasks"])] {
        let output = tool
            .execute(&json!({"include": include}).to_string())
            .await
            .expect("context_status succeeds");
        let value: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(
            value["compress_must_end_before"],
            json!(boundary),
            "the boundary rides an include={include} answer: {value}"
        );
    }
    // Enough before-delivery todos to paginate the report: the boundary
    // is a global fact, not a paginated record, so it rides page two
    // unchanged.
    let todos: Vec<Value> = (0..80)
        .map(|index| {
            json!({"id": format!("todo-{index:02}"), "body": format!("{} {}", "x".repeat(140), index), "before_delivery": true})
        })
        .collect();
    ws_call(&fixture, json!({"todos": todos}))
        .await
        .expect("the todos write");
    let first = tool.execute("{}").await.expect("the first page answers");
    let first: Value = serde_json::from_str(&first).unwrap();
    assert!(
        first["next_cursor"].is_string(),
        "the fixture paginates: {first}"
    );
    assert_eq!(
        first["compress_must_end_before"],
        json!(boundary),
        "the boundary rides the first page"
    );
    let second = tool
        .execute(&json!({"cursor": first["next_cursor"]}).to_string())
        .await
        .expect("the second page answers");
    let second: Value = serde_json::from_str(&second).unwrap();
    assert_eq!(
        second["compress_must_end_before"],
        json!(boundary),
        "the boundary rides the second page unchanged: {second}"
    );
    // The boundary moves when the current response group does: another
    // answer starts a new group, and the cursor minted against the old
    // report expires instead of mis-paginating a changed document.
    {
        let mut runtime = context.lock().unwrap();
        runtime
            .append_input_and_prepare(&[user("第二句话")])
            .unwrap();
        runtime
            .append_output(&[answer("第二个回答")], None)
            .unwrap();
    }
    let moved = tool.execute("{}").await.expect("the moved report answers");
    let moved: Value = serde_json::from_str(&moved).unwrap();
    assert_eq!(
        moved["compress_must_end_before"],
        json!("m00004"),
        "the boundary follows the new current response group: {moved}"
    );
    let error = tool
        .execute(&json!({"cursor": first["next_cursor"]}).to_string())
        .await
        .expect_err("the cursor minted before the boundary moved expires");
    assert!(
        error.to_string().contains("CursorExpired"),
        "the expiry is the honest cursor error: {error}"
    );
}
