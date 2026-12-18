use super::*;
use crate::context::{ContextRuntime, ContextState, SharedContext, shared_context};
use crate::model::ModelBackend;
use std::{path::Path, sync::Arc};

fn reopened(fixture: &crate::host::TestFixture, path: &Path) -> SharedContext {
    let mut runtime = ContextRuntime::open(path).unwrap();
    runtime.mount_memory(memory_service(fixture)).unwrap();
    shared_context(runtime)
}

fn backend(responses: bool, shared: SharedContext, server: &ScriptedServer) -> ModelBackend {
    let endpoint = server.endpoint().to_owned();
    if responses {
        ModelBackend::Responses(
            ResponsesModel::new(
                endpoint,
                "fixture".into(),
                "first".into(),
                100_000,
                10_000,
                Duration::from_secs(5),
                shared,
            )
            .unwrap(),
        )
    } else {
        ModelBackend::Anthropic(
            AnthropicMessagesModel::new(
                endpoint,
                "fixture".into(),
                "first".into(),
                100_000,
                10_000,
                None,
                Duration::from_secs(5),
                shared,
            )
            .unwrap(),
        )
    }
}

fn scripted(responses: bool, count: usize) -> ScriptedServer {
    if responses {
        ScriptedServer::serve("/v1/responses", vec![responses_done("ok"); count])
    } else {
        ScriptedServer::serve("/v1/messages", vec![anthropic_done("ok"); count])
    }
}

fn captures(server: &mut ScriptedServer) -> Vec<Value> {
    server
        .captured()
        .iter()
        .map(|body| serde_json::from_slice(body).unwrap())
        .collect()
}

fn data_blocks(wire: &Value, responses: bool) -> Vec<(String, String)> {
    let mut blocks = Vec::new();
    for item in wire[if responses { "input" } else { "messages" }]
        .as_array()
        .unwrap()
    {
        let role = item["role"].as_str().unwrap_or("");
        if let Some(text) = item["content"].as_str() {
            blocks.push((role.into(), text.into()));
        }
        for block in item["content"].as_array().into_iter().flatten() {
            if let Some(text) = block["text"].as_str() {
                blocks.push((role.into(), text.into()));
            }
        }
    }
    blocks
}

fn old_file(fixture: &crate::host::TestFixture, snapshot: Value) -> std::path::PathBuf {
    let source = context_path(fixture);
    // The live session is a journal: the legacy bytes a v5 json would
    // carry are the projection text of the same state.
    let live = ContextState::load(&source).unwrap();
    let mut value: Value =
        serde_json::from_str(&live.persisted_projection_text().unwrap()).unwrap();
    value.as_object_mut().unwrap().remove("memory_prefix");
    value["memory_snapshot"] = snapshot;
    value["memory_snapshot_refresh_pending"] = true.into();
    let path = source.with_file_name("legacy.json");
    std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    path
}

#[tokio::test]
async fn legacy_null_and_corruption() {
    let fixture = test_host_fixture();
    let null_path = old_file(&fixture, Value::Null);
    let null = ContextState::load(&null_path)
        .map(|state| matches!(state.memory_prefix(), MemoryPrefix::Unfrozen));
    let invalid = old_file(
        &fixture,
        json!({"revision":3,"resident":{"rules":[],"indexes":[{"scope":"global","entries":"broken"}]}}),
    );
    let bad = ContextState::load(&invalid).is_err();
    assert!(matches!(null, Ok(true)) && bad);
}

async fn old_wire(responses: bool) {
    let fixture = test_host_fixture();
    let index = json!({"scope":"global","project_id":null,"rows":1,"text":"# 自动生成，请编辑条目文件\n\n- [f0001](facts/f0001.md) [Fact] archived sample — for review\n"});
    let project = json!({"scope":"project","project_id":"fixture","rows":0,"text":"# 自动生成，请编辑条目文件\n\n"});
    let expected = format!(
        "[会话记忆快照资料；规则只限声明范围，不增加外部行动授权]\n[user_rules]\n[]\n[accepted_lessons]\n[]\n[global_index]\n{}\n[project_index]\n{}\n",
        json!([index]),
        json!([project])
    );
    let path = old_file(
        &fixture,
        json!({"revision":4,"resident":{"rules":[],"indexes":[index,project],"warnings":[]}}),
    );
    write_rule(&fixture, "u0009", "new value");
    let mut server = scripted(responses, 1);
    let mut model = backend(responses, reopened(&fixture, &path), &server);
    dispatch(&mut model, &user("read legacy"), &[])
        .await
        .unwrap();
    let records = data_blocks(&captures(&mut server)[0], responses);
    let matches = records.iter().any(|(role, text)| {
        role == if responses { "developer" } else { "user" } && text == &expected
    });
    let fresh = records
        .iter()
        .any(|(_, text)| text.starts_with("<memory_snapshot>") && text.contains("new value"));
    assert!(matches);
    assert!(
        !fresh,
        "the frozen legacy prefix is never re-rendered from the current scan"
    );
    let disk: Value = serde_json::from_str(
        &ContextState::load(&path)
            .unwrap()
            .persisted_projection_text()
            .unwrap(),
    )
    .unwrap();
    let parts = &disk["last_sent_request_manifest"]["partitions"];
    let memory: u64 = parts
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| {
            matches!(
                p["name"].as_str(),
                Some(
                    "memory_snapshot"
                        | "user_rules"
                        | "accepted_lessons"
                        | "project_index"
                        | "global_index"
                        | "global_wiki"
                        | "project_wiki"
                )
            )
        })
        .filter_map(|p| p["bytes"].as_u64())
        .sum();
    assert!(memory >= expected.len() as u64);
}

#[tokio::test]
async fn legacy_wire_messages() {
    old_wire(false).await;
}
#[tokio::test]
async fn legacy_wire_responses() {
    old_wire(true).await;
}

async fn fork_case(responses: bool) {
    let fixture = test_host_fixture();
    write_rule(&fixture, "u0001", "parent-A");
    let mut source = scripted(responses, 2);
    let mut parent = backend(responses, fixture.host.context().clone(), &source);
    dispatch(&mut parent, &user("parent 1"), &[]).await.unwrap();
    write_rule(&fixture, "u0001", "parent-B");
    dispatch(&mut parent, &user("parent 2"), &[]).await.unwrap();
    assert_eq!(captures(&mut source).len(), 2);
    let mut state = ContextState::load(&context_path(&fixture))
        .unwrap()
        .forked()
        .unwrap();
    let path = context_path(&fixture).with_file_name("child.json");
    state.save_atomic(&path).unwrap();
    write_rule(&fixture, "u0001", "child-C");
    let mut child_wire = scripted(responses, 2);
    let mut child = backend(responses, reopened(&fixture, &path), &child_wire);
    dispatch(&mut child, &user("child first"), &[])
        .await
        .unwrap();
    write_rule(&fixture, "u0001", "parent-B");
    dispatch(&mut child, &user("child second"), &[])
        .await
        .unwrap();
    let wires = captures(&mut child_wire);
    let counts: Vec<_> = wires
        .iter()
        .map(|wire| {
            data_blocks(wire, responses)
                .into_iter()
                .filter(|(_, text)| text.contains("[Memory Change]"))
                .count()
        })
        .collect();
    assert!(
        data_blocks(&wires[0], responses)
            .iter()
            .any(|(_, text)| text.contains("child-C") && text.starts_with("<memory_snapshot>"))
    );
    assert_eq!(
        counts,
        vec![1, 2],
        "the 2nd child send needs the C→B notice in addition to the inherited one"
    );
}

#[tokio::test]
async fn fork_messages() {
    fork_case(false).await;
}
#[tokio::test]
async fn fork_responses() {
    fork_case(true).await;
}

async fn lifecycle(responses: bool) {
    let fixture = test_host_fixture();
    let mut server = scripted(responses, 4);
    let mut model = backend(responses, fixture.host.context().clone(), &server);
    write_rule(&fixture, "u0001", "budget-fixture");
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
    dispatch(&mut model, &user("ordinary"), &[]).await.unwrap();
    let path = context_path(&fixture);
    let disk = || -> Value {
        serde_json::from_str(
            &ContextState::load(&path)
                .unwrap()
                .persisted_projection_text()
                .unwrap(),
        )
        .unwrap()
    };
    let state = disk();
    let partition = state["last_sent_request_manifest"]["partitions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "user_rules")
        .unwrap()["bytes"]
        .as_u64()
        .unwrap();
    write_rule(&fixture, "u0002", "only pending delta");
    model.preview(&[]).unwrap();
    let prediction = {
        let shared = model.context();
        let mut runtime = shared.lock().unwrap();
        runtime.ensure_context_prediction().unwrap();
        runtime.test_prediction_wire().unwrap().0.clone()
    };
    let predicted = data_blocks(&prediction, responses)
        .iter()
        .any(|(_, text)| text.contains("only pending delta"));
    let tools = [
        crate::model::wire::tools::ToolDefinition {
            name: "file_read".into(),
            description: "a".repeat(600000),
            parameters: json!({"type":"object","properties":{}}),
        },
        crate::model::wire::tools::ToolDefinition {
            name: "compress_context".into(),
            description: "compress".into(),
            parameters: json!({"type":"object","properties":{}}),
        },
    ];
    dispatch(&mut model, &user("maintenance"), &tools)
        .await
        .unwrap();
    let maintenance_disk = persisted_notices(&fixture).len();
    let restricted = disk()["last_sent_request_manifest"].clone();
    dispatch(&mut model, &user("ordinary 2"), &[])
        .await
        .unwrap();
    dispatch(&mut model, &user("ordinary 3"), &[])
        .await
        .unwrap();
    let wires = captures(&mut server);
    assert_eq!(wires[1]["tools"].as_array().unwrap().len(), 1);
    let counts: Vec<_> = wires
        .iter()
        .map(|wire| {
            data_blocks(wire, responses)
                .iter()
                .filter(|(_, text)| text.contains("[Memory Change]"))
                .count()
        })
        .collect();
    assert_eq!(restricted["maintenance"], true);
    assert_eq!(
        (maintenance_disk, counts, partition > 0, predicted),
        (0, vec![0, 0, 1, 1], true, true)
    );
}

#[tokio::test]
async fn lifecycle_messages() {
    lifecycle(false).await;
}
#[tokio::test]
async fn lifecycle_responses() {
    lifecycle(true).await;
}

async fn replay_case(responses: bool) {
    let fixture = test_host_fixture();
    fixture.host.test_begin_undo_point(81);
    write_rule(&fixture, "u0007", "base");
    let mut server = scripted(responses, 3);
    let mut model = backend(responses, fixture.host.context().clone(), &server);
    dispatch(&mut model, &user("turn to undo"), &[])
        .await
        .unwrap();
    fixture.host.test_end_undo_point_stopped(81);
    fixture.host.undo_last_turn().unwrap();
    drop(model);
    let mut model = backend(
        responses,
        reopened(&fixture, &context_path(&fixture)),
        &server,
    );
    write_rule(&fixture, "u0008", "identity evidence");
    dispatch(&mut model, &user("turn after undo"), &[])
        .await
        .unwrap();
    dispatch(&mut model, &user("replay"), &[]).await.unwrap();
    let wires = captures(&mut server);
    let state = ContextState::load(&context_path(&fixture)).unwrap();
    let notice = state
        .messages()
        .iter()
        .find(|record| {
            record
                .provenance
                .as_ref()
                .and_then(|source| source.item_type.as_deref())
                == Some("memory_change")
        })
        .unwrap();
    assert_eq!(notice.role, ContextRole::User);
    let reference = state.message_ref_for(&notice.id).unwrap();
    let block = |wire: &Value| {
        data_blocks(wire, responses)
            .into_iter()
            .find(|(_, text)| text.contains("identity evidence"))
            .unwrap()
    };
    let original = block(&wires[1]);
    assert_eq!(original.0, "user");
    assert!(original.1.starts_with(&format!("[{reference}]\n")));
    assert_eq!(original, block(&wires[2]));
    let prefixes: Vec<_> = wires
        .iter()
        .map(|wire| {
            if responses {
                responses_prefix(wire).unwrap()
            } else {
                anthropic_prefix(wire).unwrap()
            }
        })
        .collect();
    assert!(prefixes.windows(2).all(|pair| pair[0] == pair[1]));
}
#[tokio::test]
async fn replay_messages() {
    replay_case(false).await;
}
#[tokio::test]
async fn replay_responses() {
    replay_case(true).await;
}

#[tokio::test]
async fn unlisted_tail() {
    let fixture = test_host_fixture();
    let mut server = scripted(true, 3);
    let mut model = backend(true, fixture.host.context().clone(), &server);
    dispatch(&mut model, &user("freeze"), &[]).await.unwrap();
    write_rule(&fixture, "u0001", "pending on system tail");
    model
        .context()
        .lock()
        .unwrap()
        .append_and_persist(&[ContextMessage {
            origin: Origin::Legacy,
            id: MessageId::new(0),
            role: ContextRole::System,
            blocks: vec![CanonicalBlock::Text {
                text: "historical system input".into(),
            }],
            provenance: None,
            raw_payload: None,
            metadata: Default::default(),
        }])
        .unwrap();
    dispatch(&mut model, &[], &[]).await.unwrap();
    let premature = persisted_notices(&fixture).len();
    dispatch(&mut model, &user("safe tail"), &[]).await.unwrap();
    let wires = captures(&mut server);
    assert!(
        wires[1]["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["role"] == "system")
    );
    let counts: Vec<_> = wires
        .iter()
        .map(|wire| {
            data_blocks(wire, true)
                .iter()
                .filter(|(_, text)| text.contains("[Memory Change]"))
                .count()
        })
        .collect();
    assert_eq!((premature, counts), (0, vec![0, 0, 1]));
}

#[tokio::test]
async fn remote_handler_archive_store() {
    use crate::app_server::{
        connection::{Auth, Connection, Transport, dispatch as rpc},
        server::Server,
    };
    let fixture = test_host_fixture();
    let mut server = scripted(true, 2);
    let mut model = backend(true, fixture.host.context().clone(), &server);
    dispatch(&mut model, &user("freeze empty"), &[])
        .await
        .unwrap();
    let secret = format!("audit-global-only-{}", "q".repeat(220));
    let public = "public project rule in same notice";
    write_rule(&fixture, "u0001", &secret);
    let src = fixture
        .paths
        .project_dir(fixture.host.project())
        .join("memory/user-rules/u0001.md");
    let global = fixture.paths.root().join("memory/user-rules");
    std::fs::create_dir_all(&global).unwrap();
    std::fs::rename(src, global.join("u0001.md")).unwrap();
    write_rule(&fixture, "u0002", public);
    dispatch(&mut model, &user("local update"), &[])
        .await
        .unwrap();
    assert_eq!(captures(&mut server).len(), 2);
    let project = &fixture.host.project().key;
    let dir = fixture.project_root.join("fixture_auth");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("devices.json"),json!({"devices":[{"deviceId":"fixture","name":"audit","tokenSha256":crate::persist::sha256_hex(b"fixture-token"),"createdAt":"2025-01-01","lastSeen":"2025-01-01"}]}).to_string()).unwrap();
    let authority = crate::daemon::Daemon::load(dir).unwrap();
    authority
        .import_project(fixture.project_root.to_str().unwrap())
        .await
        .unwrap();
    authority.grant("fixture", project).unwrap();
    let app = Arc::new(Server::with_daemon(
        fixture.paths.clone(),
        authority.clone(),
    ));
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let remote = Connection::new(app.clone(), Transport::Remote, tx);
    remote.set_auth(Auth::Remote {
        device_id: authority.authenticate("fixture-token").unwrap(),
    });
    let params = json!({"projectKey":project,"sessionId":fixture.host.session_id(),"limit":100});
    let cold = rpc(&remote, "session/history", Some(params.clone()))
        .await
        .unwrap()
        .0;
    app.insert(fixture.host.clone()).mark_ready();
    let file = context_path(&fixture);
    // The stored bytes of the session live in the journal: parking the
    // journal proves the hot read never touches the file.
    let journal = file.with_extension("journal");
    let off = journal.with_extension("parked");
    std::fs::rename(&journal, &off).unwrap();
    let hot = rpc(&remote, "session/history", Some(params))
        .await
        .unwrap()
        .0;
    std::fs::rename(off, &journal).unwrap();
    assert_eq!(cold, hot);
    let state = ContextState::load(&file).unwrap();
    let notice = state
        .messages()
        .iter()
        .find(|msg| {
            msg.provenance.as_ref().and_then(|p| p.item_type.as_deref()) == Some("memory_change")
        })
        .unwrap();
    assert!(
        hot["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["messageId"] == notice.id.value() && row.to_string().contains(public))
    );
    assert!(!hot.to_string().contains(&secret));
    assert!(
        hot.to_string()
            .contains(crate::context::memory_prefix::GLOBAL_REDACTED)
    );
    let archive = fixture.project_root.join("session.json");
    crate::session::export(
        &fixture.paths,
        fixture.host.project(),
        fixture.host.session_id(),
        &archive,
    )
    .unwrap();
    let bytes = std::fs::read_to_string(&archive).unwrap();
    assert!(!bytes.contains(&secret));
    assert!(bytes.contains(public));
    let imported = crate::session::import(
        &fixture.paths,
        fixture.host.project(),
        &fixture.project_root,
        &archive,
    )
    .unwrap();
    let new = ContextState::load(
        &fixture
            .paths
            .session_dir(fixture.host.project(), &imported.id)
            .join("context.json"),
    )
    .unwrap();
    assert_eq!(
        new.message_ref_for(&notice.id),
        state.message_ref_for(&notice.id)
    );
    assert!(matches!(new.memory_prefix(), MemoryPrefix::Unfrozen));
    let history = rpc(
        &remote,
        "session/history",
        Some(json!({"projectKey":project,"sessionId":imported.id,"limit":100})),
    )
    .await
    .unwrap()
    .0;
    let row = history["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["messageId"] == notice.id.value())
        .unwrap();
    let second = fixture.project_root.join("second.json");
    crate::session::export(
        &fixture.paths,
        fixture.host.project(),
        &imported.id,
        &second,
    )
    .unwrap();
    let twice = std::fs::read_to_string(&second).unwrap();
    let archive_value: Value = serde_json::from_str(&twice).unwrap();
    let msg = archive_value["context"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|msg| msg["id"] == notice.id.value())
        .unwrap();
    assert!(row.to_string().contains(public) && msg.to_string().contains(public));
}

#[tokio::test]
async fn responses_hash_of_input_projection() {
    let fixture = test_host_fixture();
    let mut server = scripted(true, 0);
    let mut model = backend(true, fixture.host.context().clone(), &server);
    {
        let shared = model.context();
        crate::model::test_hooks::install_after_input_commit(move || {
            let messages = crate::context::exchange::canonical_from_messages(
                &user("separate committed input"),
                0,
            )
            .unwrap();
            shared
                .lock()
                .unwrap()
                .append_and_persist(&messages)
                .unwrap();
        });
    }
    let gate = crate::stop_gate::StopGate::new();
    let result = model
        .respond(&user("original input"), &[], &mut |_| {}, &gate)
        .await;
    if result.is_err() {
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("RevisionConflict")
        );
        let outcome = server.join();
        assert!(outcome.captured.is_empty());
        assert_eq!(outcome.extra_connections, 0);
        return;
    }
    let wire = captures(&mut server);
    assert!(!wire[0].to_string().contains("separate committed input"));
    let state = ContextState::load(&context_path(&fixture)).unwrap();
    assert!(state.messages().iter().any(|record|record.blocks.iter().any(|block|matches!(block, CanonicalBlock::Text{text} if text == "separate committed input"))));
    panic!("one HTTP received using the older projection after the other input persisted");
}

async fn stop_and_conflict(responses: bool) {
    use crate::stop_gate::{StopCause, StopGate};
    let fixture = test_host_fixture();
    let mut none = scripted(responses, 0);
    let mut model = backend(responses, fixture.host.context().clone(), &none);
    let stop = StopGate::new();
    let prepared = model
        .prepare_response(
            &user("stop before HTTP"),
            &[],
            &mut |_| {},
            &stop,
            crate::context::Origin::UserInput,
        )
        .unwrap();
    let path = context_path(&fixture);
    let journal = path.with_extension("journal");
    let before = std::fs::read(&journal).unwrap();
    stop.request_stop(StopCause::ManualStop);
    assert!(model.dispatch(prepared, &mut |_| {}, &stop).await.is_err());
    assert_eq!(std::fs::read(&journal).unwrap(), before);
    let stop = StopGate::new();
    let prepared = model
        .prepare_response(
            &user("disk conflict"),
            &[],
            &mut |_| {},
            &stop,
            crate::context::Origin::UserInput,
        )
        .unwrap();
    let external =
        crate::context::exchange::canonical_from_messages(&user("separate disk writer"), 0)
            .unwrap();
    let mut other = ContextRuntime::open(&path).unwrap();
    other.append_and_persist(&external).unwrap();
    let competing = std::fs::read(&journal).unwrap();
    assert!(
        model
            .dispatch(prepared, &mut |_| {}, &stop)
            .await
            .err()
            .unwrap()
            .to_string()
            .contains("RevisionConflict")
    );
    assert_eq!(std::fs::read(&journal).unwrap(), competing);
    assert!(captures(&mut none).is_empty());
    assert_eq!(none.extra_connections(), 0);
    assert!(matches!(stored_prefix(&fixture), MemoryPrefix::Unfrozen));
    write_rule(&fixture, "u0007", "actually sent");
    let hook_gate = stop.clone();
    let mut first=ScriptedServer::serve_hooked(if responses {"/v1/responses"} else {"/v1/messages"},vec![("HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}".into(),Some(Box::new(move || {hook_gate.request_stop(StopCause::ManualStop);})))]);
    let mut model = backend(responses, reopened(&fixture, &path), &first);
    let result = model
        .respond(&user("stop after HTTP"), &[], &mut |_| {}, &stop)
        .await;
    assert!(result.is_err());
    let wires = captures(&mut first);
    assert_eq!(wires.len(), 1);
    assert_eq!(first.extra_connections(), 0);
    let MemoryPrefix::Frozen { text, .. } = stored_prefix(&fixture) else {
        panic!("lost sent prefix")
    };
    assert!(
        data_blocks(&wires[0], responses)
            .iter()
            .any(|(_, block)| block == &text)
    );
}

#[tokio::test]
async fn stop_disk_conflict_messages() {
    stop_and_conflict(false).await;
}
#[tokio::test]
async fn stop_disk_conflict_responses() {
    stop_and_conflict(true).await;
}

#[tokio::test]
async fn responses_first_maintenance_then_reopen_clear() {
    let fixture = test_host_fixture();
    let path = context_path(&fixture);
    write_rule(&fixture, "u0007", "basis-old");
    let mut server = scripted(true, 3);
    let mut model = backend(true, fixture.host.context().clone(), &server);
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
    let mut tool = crate::model::wire::tools::ToolDefinition {
        name: "compress_context".into(),
        description: "abc".repeat(200000),
        parameters: json!({"type":"object","properties":{}}),
    };
    assert!(
        model
            .prepare_response(
                &user("both too big"),
                std::slice::from_ref(&tool),
                &mut |_| {},
                &crate::stop_gate::StopGate::new(),
                crate::context::Origin::UserInput
            )
            .err()
            .unwrap()
            .to_string()
            .contains("BudgetBlocked")
    );
    assert!(matches!(stored_prefix(&fixture), MemoryPrefix::Unfrozen));
    let filler = crate::model::wire::tools::ToolDefinition {
        name: "file_read".into(),
        ..tool.clone()
    };
    tool.description = "compress".into();
    dispatch(&mut model, &user("only maintenance fits"), &[tool, filler])
        .await
        .unwrap();
    write_rule(&fixture, "u0007", "basis-new");
    let mut model = backend(true, reopened(&fixture, &path), &server);
    dispatch(&mut model, &user("ordinary after reopen"), &[])
        .await
        .unwrap();
    model.clear_context().unwrap();
    dispatch(&mut model, &user("ordinary after clear"), &[])
        .await
        .unwrap();
    let wires = captures(&mut server);
    assert_eq!(wires[0]["tools"].as_array().unwrap().len(), 1);
    assert_eq!(responses_prefix(&wires[0]), responses_prefix(&wires[1]));
    assert!(responses_prefix(&wires[0]).unwrap().contains("basis-old"));
    assert!(responses_prefix(&wires[2]).unwrap().contains("basis-new"));
}

#[tokio::test]
async fn single_line_file_error() {
    let fixture = test_host_fixture();
    let wiki = fixture
        .paths
        .project_dir(fixture.host.project())
        .join("memory/wiki");
    let version = wiki.join("versions/v0001");
    std::fs::create_dir_all(&version).unwrap();
    std::fs::write(wiki.join("CURRENT"), "v0001").unwrap();
    std::fs::write(version.join("publish.toml"), "version = [\n").unwrap();
    let mut server = scripted(true, 1);
    let mut model = backend(true, fixture.host.context().clone(), &server);
    dispatch(&mut model, &user("show data issue"), &[])
        .await
        .unwrap();
    let wires = captures(&mut server);
    let records = data_blocks(&wires[0], true);
    let (_, tail) = records
        .iter()
        .find(|(_, text)| text.contains("[Memory File Errors]"))
        .unwrap();
    let error = tail
        .split_once("[Memory File Errors]")
        .unwrap()
        .1
        .split_once("\n</runtime>")
        .unwrap()
        .0;
    assert!(!error.contains(fixture.paths.root().to_str().unwrap()));
    assert_eq!(
        error.lines().count(),
        1,
        "diagnostic visible in runtime block"
    );
}

async fn external_write_during_retry(responses: bool) {
    let fixture = test_host_fixture();
    write_lesson(
        &fixture,
        "e0001",
        "original applicability",
        "same lesson text",
    );
    let mut initial = scripted(responses, 1);
    let mut model = backend(responses, fixture.host.context().clone(), &initial);
    dispatch(
        &mut model,
        &user("first preference and second preference"),
        &[],
    )
    .await
    .unwrap();
    assert_eq!(captures(&mut initial).len(), 1);
    let state = ContextState::load(&context_path(&fixture)).unwrap();
    let query = crate::context::query_service::QueryService::new(
        fixture.paths.clone(),
        fixture.host.project().clone(),
    );
    let paths = fixture.paths.clone();
    let project = fixture.host.project().clone();
    let register = move |quote: &str| {
        let writer = MemoryService::new(&paths, &project);
        let request = serde_json::from_value(json!({
            "op":"create", "scope":"project", "reason":"fixture preference", "entry":{
                "kind":"user_rule", "title":quote, "status":"active", "indexed":false, "sources":["m00001"],
                "body":"retain preference", "quote":quote, "quote_ref":"m00001",
                "why_long_term":"repeated use", "audience":"main"
            }
        })).unwrap();
        writer
            .write(request, |reference| query.source(reference, &state))
            .unwrap()
    };
    assert_eq!(register("first preference")["id"], "u0001");
    write_lesson(
        &fixture,
        "e0001",
        "revised applicability",
        "same lesson text",
    );
    let path = if responses {
        "/v1/responses"
    } else {
        "/v1/messages"
    };
    let body = if responses {
        responses_done("done")
    } else {
        anthropic_done("done")
    };
    let mut server = ScriptedServer::serve_hooked(path,vec![
        ("HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: 2\r\n\r\n{}".into(), Some(Box::new(move || {assert_eq!(register("second preference")["id"], "u0002");}))),
        (body.clone(),None), (body,None)
    ]);
    let mut model = if responses {
        ModelBackend::Responses(build_responses(&fixture, server.endpoint()))
    } else {
        ModelBackend::Anthropic(build_anthropic(&fixture, server.endpoint()))
    };
    dispatch(&mut model, &user("send then retry"), &[])
        .await
        .unwrap();
    assert_eq!(persisted_notices(&fixture).len(), 1);
    dispatch(&mut model, &user("subsequent turn"), &[])
        .await
        .unwrap();
    let raw = server.captured();
    assert_eq!(raw.len(), 3);
    assert_eq!(raw[0], raw[1]);
    let saved = persisted_notices(&fixture);
    assert_eq!(saved.len(), 2);
    assert!(
        saved[0].contains("u0001")
            && saved[0].contains("revised applicability")
            && !saved[0].contains("u0002")
    );
    assert!(saved[1].contains("u0002") && !saved[1].contains("u0001"));
}

#[tokio::test]
async fn foreign_registration_retry_messages() {
    external_write_during_retry(false).await;
}
#[tokio::test]
async fn foreign_registration_retry_responses() {
    external_write_during_retry(true).await;
}

#[tokio::test]
async fn review_null_wire() {
    let mut results = Vec::new();
    for responses in [false, true] {
        for resident_null in [false, true] {
            let fixture = test_host_fixture();
            let snapshot = if resident_null {
                json!({"revision":1,"resident":null})
            } else {
                Value::Null
            };
            // The pinned era expectation (b2a3793 baseline): the typed
            // `{revision, resident}` snapshot deserializes `resident:
            // null` as an empty resident whose `body()` is `None` —
            // the session sent NOTHING, so it is frozen empty and the
            // change travels as a notice. An outer null never
            // deserialized at all: unfrozen, the change rides inside
            // the freshly frozen prefix.
            let was_empty = resident_null;
            let path = old_file(&fixture, snapshot);
            write_rule(&fixture, "u0003", "after null");
            let mut server = scripted(responses, 1);
            let mut model = backend(responses, reopened(&fixture, &path), &server);
            dispatch(&mut model, &user("reopen"), &[]).await.unwrap();
            let blocks = data_blocks(&captures(&mut server)[0], responses);
            let prefix = blocks.iter().any(|(_, text)| {
                text.starts_with("<memory_snapshot>") && text.contains("after null")
            });
            let notice = blocks
                .iter()
                .any(|(_, text)| text.contains("[Memory Change]") && text.contains("after null"));
            results.push(prefix == !was_empty && notice == was_empty);
        }
    }
    assert!(results.iter().all(|result| *result));
}

#[tokio::test]
async fn review_corruption() {
    let fixture = test_host_fixture();
    let mut failed = Vec::new();
    for (key, raw) in [
        ("missing_resident", json!({"revision":1})),
        (
            "missing_revision",
            json!({"resident":{"rules":[],"wikis":[]}}),
        ),
        (
            "invalid_revision",
            json!({"revision":"bad","resident":{"rules":[],"wikis":[]}}),
        ),
        (
            "bad_wiki_entries",
            json!({"revision":1,"resident":{"rules":[],"wikis":[{"scope":"project","entries":"bad"}]}}),
        ),
    ] {
        // Each of these fails the b2a3793 typed baseline for a fixed
        // structural reason: `serde` requires both fields of
        // `MemorySnapshot{revision: u64, resident: Value}` and the
        // wikis-era `body()` errors on non-array entries. The pinned
        // expectations stand in for the baseline implementation.
        let path = old_file(&fixture, raw);
        let result = ContextState::load(&path);
        assert!(
            result.is_err(),
            "{key}: the conversion must reject it as corruption, got {:?}",
            result.map(|state| format!("{:?}", state.memory_prefix()))
        );
        if result.is_ok() {
            failed.push(key);
        }
    }
    assert!(failed.is_empty(), "accepted={failed:?}");
}

async fn review_entries(responses: bool) {
    let fixture = test_host_fixture();
    let path = old_file(
        &fixture,
        json!({"revision":2,"resident":{"rules":[],"indexes":[{"scope":"project","project_id":"k","text":"index content","entries":[{"id":"f0001","line":"historical row"}]}]}}),
    );
    let mut server = scripted(responses, 1);
    let mut model = backend(responses, reopened(&fixture, &path), &server);
    dispatch(&mut model, &user("open the entries era session"), &[])
        .await
        .unwrap();
    let blocks = data_blocks(&captures(&mut server)[0], responses);
    assert!(blocks.iter().any(|(_, text)| text
        == "<memory_snapshot>\n[project_index]\nproject:k\nhistorical row\n</memory_snapshot>"));
}

#[tokio::test]
async fn review_entries_messages() {
    review_entries(false).await;
}
#[tokio::test]
async fn review_entries_responses() {
    review_entries(true).await;
}

#[tokio::test]
async fn review_fork_receipt() {
    let mut counts = Vec::new();
    for responses in [false, true] {
        let fixture = test_host_fixture();
        let args=json!({"op":"create","scope":"project","reason":"fixture","entry":{"kind":"user_rule","title":"register B","status":"active","sources":["m00001"],"body":"sample","quote":"parent B","quote_ref":"m00001","why_long_term":"lasting","audience":"main"}}).to_string();
        let mut call = if responses {
            responses_tool_call("owner-call")
        } else {
            anthropic_tool_call("owner-call")
        };
        call = call.replace("compress_context", "memory_write").replace(
            &serde_json::to_string("{\"ranges\":[]}").unwrap(),
            &serde_json::to_string(&args).unwrap(),
        );
        let done = if responses {
            responses_done("parent done")
        } else {
            anthropic_done("parent done")
        };
        let mut server = ScriptedServer::serve(
            if responses {
                "/v1/responses"
            } else {
                "/v1/messages"
            },
            vec![call, done],
        );
        let mut parent = backend(responses, fixture.host.context().clone(), &server);
        let tool = crate::tool::MemoryTool::new(
            memory_service(&fixture),
            parent.context(),
            Arc::new(crate::context::query_service::QueryService::new(
                fixture.paths.clone(),
                fixture.host.project().clone(),
            )),
        );
        let schema = crate::model::wire::tools::ToolDefinition {
            name: crate::tool::Tool::name(&tool).into(),
            description: crate::tool::Tool::description(&tool).into(),
            parameters: crate::tool::Tool::schema(&tool),
        };
        dispatch(
            &mut parent,
            &user("parent B"),
            std::slice::from_ref(&schema),
        )
        .await
        .unwrap();
        let output = crate::tool::Tool::execute(&tool, &args).await.unwrap();
        let registered: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(registered["registration"]["quote"], "parent B");
        parent
            .append_tool_result(&crate::context::exchange::ToolResult {
                call_id: "owner-call".into(),
                output,
                is_error: false,
            })
            .unwrap();
        dispatch(&mut parent, &[], std::slice::from_ref(&schema))
            .await
            .unwrap();
        assert_eq!(captures(&mut server).len(), 2);
        let host = fixture.host.clone();
        let fork = tokio::task::spawn_blocking(move || {
            host.fork_source_blocking(None, crate::session::ForkTarget::MainDirectory)
        })
        .await
        .unwrap()
        .unwrap();
        let path = fixture
            .paths
            .session_dir(fixture.host.project(), &fork.metadata.id)
            .join("context.json");
        let original = fixture
            .paths
            .project_dir(fixture.host.project())
            .join("memory/user-rules/u0001.md");
        let prior = std::fs::read(&original).unwrap();
        write_rule(&fixture, "u0001", "child C");
        let mut child_server = scripted(responses, 2);
        let mut child = backend(responses, reopened(&fixture, &path), &child_server);
        dispatch(&mut child, &user("child first"), &[])
            .await
            .unwrap();
        drop(child);
        std::fs::write(original, prior).unwrap();
        let mut child = backend(responses, reopened(&fixture, &path), &child_server);
        dispatch(&mut child, &user("child second"), &[])
            .await
            .unwrap();
        let wires = captures(&mut child_server);
        let count = wires
            .iter()
            .map(|wire| {
                data_blocks(wire, responses)
                    .iter()
                    .filter(|(_, text)| text.contains("[Memory Change]"))
                    .count()
            })
            .collect::<Vec<_>>();
        let baselines = wires
            .iter()
            .filter(|wire| {
                data_blocks(wire, responses).iter().any(|(_, text)| {
                    text.starts_with("<memory_snapshot>") && text.contains("child C")
                })
            })
            .count();
        assert_eq!(baselines, 2);
        counts.push(count);
    }
    assert_eq!(counts, vec![vec![0, 1], vec![0, 1]]);
}

#[tokio::test]
async fn review_waiting() {
    let mut states = Vec::new();
    for responses in [false, true] {
        for restricted in [false, true] {
            let fixture = test_host_fixture();
            let call = if responses {
                responses_tool_call("wait")
            } else {
                anthropic_tool_call("wait")
            };
            let done = if responses {
                responses_done("ok")
            } else {
                anthropic_done("ok")
            };
            let mut server = ScriptedServer::serve(
                if responses {
                    "/v1/responses"
                } else {
                    "/v1/messages"
                },
                vec![call, done],
            );
            let mut model = backend(responses, fixture.host.context().clone(), &server);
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
            let tools = [
                crate::model::wire::tools::ToolDefinition {
                    name: "file_read".into(),
                    description: if restricted {
                        "a".repeat(600000)
                    } else {
                        "read".into()
                    },
                    parameters: json!({"type":"object","properties":{}}),
                },
                crate::model::wire::tools::ToolDefinition {
                    name: "compress_context".into(),
                    description: "compress".into(),
                    parameters: json!({"type":"object","properties":{}}),
                },
            ];
            dispatch(&mut model, &user("start"), &tools).await.unwrap();
            assert_eq!(model.context().lock().unwrap().restricted(), restricted);
            let mut control = tools.clone();
            control[1].description.push(' ');
            assert!(
                model.preview(&control).is_ok(),
                "the preview before the change is healthy"
            );
            write_rule(&fixture, "u0004", "changed while tool pending");
            let result = model.preview(&tools).map_err(|e| e.to_string());
            let (notice, toolcount) = model
                .context()
                .lock()
                .unwrap()
                .test_prediction_wire()
                .map(|(wire, _)| {
                    (
                        wire.to_string().contains("[Memory Change]"),
                        wire["tools"].as_array().unwrap().len(),
                    )
                })
                .unwrap_or_default();
            let available = model
                .context()
                .lock()
                .unwrap()
                .available_result_tokens()
                .map_err(|e| e.to_string());
            model
                .append_tool_result(&crate::context::exchange::ToolResult {
                    call_id: "wait".into(),
                    output: "result".into(),
                    is_error: false,
                })
                .unwrap();
            dispatch(&mut model, &[], &tools).await.unwrap();
            let wires = captures(&mut server);
            let actual = wires[1].to_string().contains("[Memory Change]");
            // §2.2: while tool results are pending the prediction keeps
            // tool_use pairing intact (result and availability succeed),
            // carries NO memory notice in any shape, a restricted waiting
            // prediction carries only the maintenance tools, and the next
            // ordinary continuation — tool results first — carries the
            // pending notice exactly when the shape is ordinary.
            states.push(
                result.is_ok()
                    && available.is_ok()
                    && !notice
                    && toolcount == if restricted { 1 } else { 2 }
                    && actual == !restricted,
            );
        }
    }
    assert!(states.iter().all(|s| *s));
}
