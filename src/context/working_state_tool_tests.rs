//! W series (stage5 §6): working-state update semantics through the real
//! tool. Deliberately uses ONLY baseline-compilable surface: the tool's
//! JSON interface, the runtime tail text and the persisted context.json —
//! so this exact file also compiles on baseline 06408072, where it must
//! fail (the fail-first half of the evidence).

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

fn tail_text(fixture: &crate::host::TestFixture) -> String {
    fixture
        .host
        .context()
        .lock()
        .unwrap()
        .runtime_body(&crate::context::clock::SystemClock)
        .unwrap()
        .text()
        .to_owned()
}

fn uuids(values: &Value) -> Vec<String> {
    values["todos"]
        .as_array()
        .expect("report has todos")
        .iter()
        .map(|todo| todo["id"].as_str().expect("id").to_owned())
        .collect()
}

fn assert_uuid_v4(id: &str) {
    let parsed = uuid::Uuid::parse_str(id).expect("a UUID");
    assert_eq!(parsed.get_version(), Some(uuid::Version::Random), "{id}");
    assert_eq!(parsed.to_string(), id, "canonical form");
}

fn ws_of(fixture: &crate::host::TestFixture) -> Value {
    // Read the persisted projection: the journal replays into the same
    // view bytes the legacy json was, independent of either shape's
    // in-memory type.
    let state = crate::context::ContextState::load(&context_json_path(fixture))
        .expect("the session state loads");
    let file: Value = serde_json::from_str(
        &state
            .persisted_projection_text()
            .expect("the projection renders"),
    )
    .expect("the projection parses");
    file["working_state"].clone()
}

/// W1: two automatic creates keep request order and report `created:true`
/// with UUIDv4 ids; updating the first to done keeps the order and the
/// tail lists only the open one.
#[tokio::test]
async fn w1_creates_keep_order_and_tail_lists_open_only() {
    let fixture = test_host_fixture();
    let first = ws_call(&fixture, json!({"todos":[{"body":"a"},{"body":"b"}]}))
        .await
        .expect("the create succeeds");
    assert_eq!(first["changed"], true);
    let ids = uuids(&first);
    assert_eq!(first["todos"][0]["created"], true);
    assert_eq!(first["todos"][1]["created"], true);
    for id in &ids {
        assert_uuid_v4(id);
    }
    let second = ws_call(&fixture, json!({"todos":[{"id":ids[0],"status":"done"}]}))
        .await
        .expect("the status update succeeds");
    assert_eq!(second["todos"][0]["created"], false);
    assert_eq!(second["todos"][0]["id"], ids[0]);
    let state = ws_of(&fixture);
    let bodies: Vec<&str> = state["todos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|todo| todo["body"].as_str().unwrap())
        .collect();
    assert_eq!(bodies, vec!["a", "b"], "the order is the insertion order");
    let tail = tail_text(&fixture);
    let section = tail
        .split("\n[Session Todos]\n")
        .nth(1)
        .expect("the tail has the todo section");
    assert!(section.contains("\"b\""), "{section}");
    assert!(
        !section.contains("\"a\""),
        "the done todo is not listed: {section}"
    );
}

/// W2: a self-chosen ID creates; a later update with only the status
/// keeps the body byte-identical.
#[tokio::test]
async fn w2_custom_id_upserts_and_partial_updates_keep_the_body() {
    let fixture = test_host_fixture();
    let created = ws_call(&fixture, json!({"todos":[{"id":"review","body":"x"}]}))
        .await
        .expect("custom id creates");
    assert_eq!(created["todos"][0]["created"], true);
    assert_eq!(created["todos"][0]["id"], "review");
    let updated = ws_call(&fixture, json!({"todos":[{"id":"review","status":"done"}]}))
        .await
        .expect("the status-only update succeeds");
    assert_eq!(updated["todos"][0]["created"], false);
    let state = ws_of(&fixture);
    let todo = state["todos"]
        .as_array()
        .unwrap()
        .iter()
        .find(|todo| todo["id"] == "review")
        .expect("the todo exists");
    assert_eq!(todo["body"], "x", "the body is unchanged");
    assert_eq!(todo["status"], "done");
}

/// W3: insertion order survives in the file, the tail and the wire
/// conversion — c, b, a, not the UUID sort order of the old map.
#[tokio::test]
async fn w3_insertion_order_is_stored_and_rendered() {
    let fixture = test_host_fixture();
    for body in ["c", "b", "a"] {
        ws_call(&fixture, json!({"todos":[{"body":body}]}))
            .await
            .expect("create");
    }
    let state = ws_of(&fixture);
    let order: Vec<&str> = state["todos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|todo| todo["body"].as_str().unwrap())
        .collect();
    assert_eq!(order, vec!["c", "b", "a"]);
    let tail = tail_text(&fixture);
    let section = tail
        .split("\n[Session Todos]\n")
        .nth(1)
        .expect("todos in tail");
    let positions = ["\"c\"", "\"b\"", "\"a\""]
        .iter()
        .map(|needle| section.find(needle).expect("listed"))
        .collect::<Vec<_>>();
    assert!(
        positions[0] < positions[1] && positions[1] < positions[2],
        "tail order is insertion order: {section}"
    );
}

/// W4: null leaves goal/notes unchanged; `""` clears them explicitly.
#[tokio::test]
async fn w4_null_keeps_and_empty_string_clears() {
    let fixture = test_host_fixture();
    ws_call(&fixture, json!({"goal":"g","notes":"n"}))
        .await
        .expect("set");
    let before = ws_of(&fixture);
    ws_call(&fixture, json!({"goal":null,"notes":null}))
        .await
        .expect("null keeps");
    let kept = ws_of(&fixture);
    assert_eq!(kept["goal"], "g");
    assert_eq!(kept["notes"], "n");
    assert_eq!(
        kept["revision"], before["revision"],
        "a pure no-op does not bump the revision"
    );
    ws_call(&fixture, json!({"goal":"","notes":""}))
        .await
        .expect("empty clears");
    let cleared = ws_of(&fixture);
    assert_eq!(cleared["goal"], "");
    assert_eq!(cleared["notes"], "");
    assert!(
        cleared["revision"].as_u64().unwrap() > before["revision"].as_u64().unwrap(),
        "clearing is a change"
    );
}

/// W5: duplicate ids, empty ids, clearing an existing body and creating
/// without a body are all refused; the revision and the file bytes do not
/// move.
#[tokio::test]
async fn w5_invalid_updates_are_refused_without_any_write() {
    let fixture = test_host_fixture();
    ws_call(&fixture, json!({"todos":[{"id":"one","body":"x"}]}))
        .await
        .expect("setup");
    let revision_before = ws_of(&fixture)["revision"].as_u64().unwrap();
    let bytes_before =
        std::fs::read(context_json_path(&fixture).with_extension("journal")).unwrap();
    for args in [
        json!({"todos":[{"id":"d","body":"x"},{"id":"d","body":"y"}]}),
        json!({"todos":[{"id":"","body":"x"}]}),
        json!({"todos":[{"id":"one","body":""}]}),
        json!({"todos":[{"body":null}]}),
        json!({"todos":[{}]}),
    ] {
        let error = ws_call(&fixture, args)
            .await
            .expect_err("this update must be refused");
        assert!(
            error.contains("InvalidArguments"),
            "refused as an argument error: {error}"
        );
    }
    assert_eq!(
        ws_of(&fixture)["revision"].as_u64().unwrap(),
        revision_before,
        "the revision did not move"
    );
    assert_eq!(
        std::fs::read(context_json_path(&fixture).with_extension("journal")).unwrap(),
        bytes_before,
        "the journal bytes are identical — a refused update writes nothing"
    );
}

/// W6: an all-null update and `{}` are no-ops — `changed:false`, no
/// revision bump, and neither the file bytes nor its mtime move.
#[tokio::test]
async fn w6_noop_updates_never_persist() {
    let fixture = test_host_fixture();
    ws_call(&fixture, json!({"goal":"g"})).await.expect("setup");
    let path = context_json_path(&fixture).with_extension("journal");
    let bytes_before = std::fs::read(&path).unwrap();
    let mtime_before = std::fs::metadata(&path).unwrap().modified().unwrap();
    let revision_before = ws_of(&fixture)["revision"].as_u64().unwrap();
    for args in [
        json!({"goal":null,"notes":null,"todos":null}),
        json!({}),
        json!({"goal":null}),
    ] {
        let report = ws_call(&fixture, args).await.expect("a no-op succeeds");
        assert_eq!(report["changed"], false, "nothing changed");
        assert_eq!(report["revision"].as_u64().unwrap(), revision_before);
    }
    assert_eq!(
        std::fs::read(&path).unwrap(),
        bytes_before,
        "bytes unchanged"
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        mtime_before,
        "no write happened at all"
    );
}

/// W7: the sparse and the strict-null spellings of the same update
/// produce identical states, the automatic UUID aside.
#[tokio::test]
async fn w7_sparse_and_strict_null_inputs_are_equivalent() {
    let sparse = test_host_fixture();
    let strict = test_host_fixture();
    ws_call(&sparse, json!({"todos":[{"body":"a"}]}))
        .await
        .expect("sparse");
    ws_call(
        &strict,
        json!({"goal":null,"notes":null,"todos":[{"id":null,"body":"a","status":null,"before_delivery":null}]}),
    )
    .await
    .expect("strict-null");
    let normalize = |state: Value| {
        let mut todos = state["todos"].as_array().unwrap().clone();
        for todo in &mut todos {
            todo.as_object_mut().unwrap().remove("id");
        }
        json!({"goal":state["goal"],"notes":state["notes"],"todos":todos})
    };
    assert_eq!(normalize(ws_of(&sparse)), normalize(ws_of(&strict)));
}

/// W8: open before-delivery todos surface in `pending_delivery_intents`
/// in order; done ones drop out.
#[tokio::test]
async fn w8_delivery_intents_follow_order_and_status() {
    let fixture = test_host_fixture();
    ws_call(
        &fixture,
        json!({"todos":[
            {"id":"bd-one","body":"first","before_delivery":true},
            {"id":"plain","body":"second"},
            {"id":"bd-two","body":"third","before_delivery":true}
        ]}),
    )
    .await
    .expect("setup");
    let pending = fixture
        .host
        .context()
        .lock()
        .unwrap()
        .pending_delivery_intents()
        .unwrap();
    let bodies: Vec<&str> = pending
        .iter()
        .map(|item| item["body"].as_str().unwrap())
        .collect();
    assert_eq!(bodies, vec!["first", "third"], "ordered, open-only");
    ws_call(&fixture, json!({"todos":[{"id":"bd-one","status":"done"}]}))
        .await
        .expect("done");
    let pending = fixture
        .host
        .context()
        .lock()
        .unwrap()
        .pending_delivery_intents()
        .unwrap();
    let bodies: Vec<&str> = pending
        .iter()
        .map(|item| item["body"].as_str().unwrap())
        .collect();
    assert_eq!(bodies, vec!["third"]);
}
