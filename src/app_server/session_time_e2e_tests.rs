//! Headless end-to-end evidence for the session list time (plan
//! session-last-message-time §7.3): a real `Server` and the production
//! `serve_conn` loop, sessions written by this build's kernel, a loopback
//! scripted model where a turn runs. No GUI, no spawned daemon, nothing
//! from the user's home.
//!
//! Waits are only for notifications the test's own request causally
//! guarantees, each under one absolute deadline — no sleep, no polling.
//! A test that attributes a `catalog/changed` to one cause runs on a fresh
//! server and listens on a connection registered only after every earlier
//! publish was enumerated; turns publish several catalog changes
//! asynchronously, so the turn scenarios assert effects (times read back
//! by request -> reply), never which change arrived.
use super::rpc_harness::Rpc;
use crate::context::{ContextRuntime, Origin};
use crate::project::{ProjectIdentity, RuagentPaths};
use crate::protocol::PROTOCOL_VERSION;
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;

/// A private home and project under the system temp directory, resolved
/// to its canonical path (the recorded project root must equal its
/// identity root — macOS's `/var` is a link to `/private/var`), removed on
/// drop.
struct Home {
    directory: PathBuf,
    project_root: PathBuf,
    paths: RuagentPaths,
    project: ProjectIdentity,
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

impl Home {
    /// `endpoint` is the loopback model the `local/first` model answers
    /// from; without one the model is unreachable and never asked.
    fn new(label: &str, endpoint: Option<&str>) -> Self {
        let directory = std::env::temp_dir().join(format!(
            "ruagent-list-time-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&directory).unwrap();
        let directory = std::fs::canonicalize(&directory).unwrap();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        let home = directory.join("home");
        let project_root = directory.join("project");
        std::fs::create_dir(&home).unwrap();
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::create_dir(&project_root).unwrap();
        let base_url = endpoint
            .map(|endpoint| endpoint.trim_end_matches("/responses").to_owned())
            .unwrap_or_else(|| "http://127.0.0.1:1/v1".to_owned());
        std::fs::write(
            home.join("config.toml"),
            format!(
                "defaultProvider = \"local\"\ndefaultModel = \"first\"\n\
                 [providers.local]\nbaseUrl = \"{base_url}\"\n\
                 api = \"responses\"\napiKey = \"ut-no-network\"\n\
                 [[providers.local.models]]\nid = \"first\"\nname = \"First\"\n\
                 contextWindow = 110000\nmaxInputTokens = 100000\nmaxOutputTokens = 10000\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(
            home.join("config.toml"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        let paths = RuagentPaths::from_root_for_test(home);
        let project = ProjectIdentity::from_recorded_root(&project_root, false).unwrap();
        Home {
            directory,
            project_root,
            paths,
            project,
        }
    }

    /// A cleanly stopped session created by the kernel.
    fn session(&self, title: &str) -> String {
        let (metadata, guard) = crate::session::create(
            &self.paths,
            &self.project,
            &self.project_root,
            "local/first",
            title,
            &uuid::Uuid::new_v4().to_string(),
            None,
        )
        .unwrap();
        guard.stop().unwrap();
        metadata.id
    }

    fn context_path(&self, id: &str) -> PathBuf {
        self.paths
            .session_dir(&self.project, id)
            .join("context.json")
    }

    /// One user input saved through the production runtime.
    fn save_input(&self, id: &str, text: &str) {
        use crate::context::exchange::{Message, MessageContent, Role, canonical_from_messages};
        let mut runtime = ContextRuntime::open(&self.context_path(id)).unwrap();
        let records = canonical_from_messages(
            &[Message {
                role: Role::User,
                content: MessageContent::Text(text.into()),
            }],
            0,
        )
        .unwrap();
        runtime.append_input_and_prepare(&records).unwrap();
    }

    /// Both metadata stamps at a fixed instant far from now.
    fn stamp(&self, id: &str, at: &str) {
        let mut metadata = crate::session::load(&self.paths, &self.project, id).unwrap();
        metadata.created_at = at.into();
        metadata.updated_at = at.into();
        crate::session::save_metadata_for_cli(
            &self.paths.session_dir(&self.project, id),
            &metadata,
        )
        .unwrap();
    }

    /// The list-format stamp of the newest `origin` record on disk.
    fn newest(&self, id: &str, origin: Origin) -> String {
        let context = crate::context::ContextState::load(&self.context_path(id)).unwrap();
        let message = context
            .messages()
            .iter()
            .rev()
            .find(|message| message.origin == origin)
            .unwrap_or_else(|| panic!("no {origin:?} record"));
        crate::context::last_message::normalize(message.metadata["timestamp"].as_str().unwrap())
            .unwrap()
    }
}

async fn initialize(rpc: &mut Rpc) {
    rpc.request(
        "initialize",
        json!({"clientInfo":{"name":"list-time-test","version":"1"},"protocolVersion":PROTOCOL_VERSION}),
    )
    .await
    .unwrap();
}

/// `(ids, updatedAt by id)` of the window and of the full listing, which
/// must agree.
async fn listed(rpc: &mut Rpc, project: &str) -> (Vec<String>, Value) {
    let window = rpc
        .request("session/window", json!({"projectKey": project, "rows": 50}))
        .await
        .unwrap();
    let list = rpc
        .request("session/list", json!({"projectKey": project}))
        .await
        .unwrap();
    let ids = |rows: &Value| -> Vec<String> {
        rows.as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap().to_owned())
            .collect()
    };
    let window_ids: Vec<String> = window["ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids(&window["rows"]), window_ids, "rows follow the ids");
    assert_eq!(ids(&list), window_ids, "the listing has the window's order");
    let mut times = serde_json::Map::new();
    for (window_row, list_row) in window["rows"]
        .as_array()
        .unwrap()
        .iter()
        .zip(list.as_array().unwrap())
    {
        assert_eq!(window_row["updatedAt"], list_row["updatedAt"]);
        times.insert(
            window_row["id"].as_str().unwrap().to_owned(),
            window_row["updatedAt"].clone(),
        );
    }
    (window_ids, Value::Object(times))
}

fn sse(events: &[Value]) -> String {
    let mut body = String::new();
    for event in events {
        body.push_str("data: ");
        body.push_str(&serde_json::to_string(event).unwrap());
        body.push_str("\n\n");
    }
    body.push_str("data: [DONE]\n\n");
    body
}

/// A complete Responses stream answering `text`.
fn text_answer(text: &str) -> String {
    sse(&[
        json!({"type":"response.created","response":{"id":"resp-t","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"message","id":"m-1","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.completed","response":{
            "id":"resp-t","status":"completed","output":[
                {"type":"message","id":"m-1","role":"assistant","status":"completed",
                 "content":[{"type":"output_text","text":text}]}],
            "usage":{"input_tokens":11,"output_tokens":5,"total_tokens":16}}}),
    ])
}

/// A permanent request error: never retried, the turn fails.
fn bad_request() -> String {
    let body = r#"{"error":{"message":"scripted bad request","type":"invalid_request_error"}}"#;
    format!(
        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// Starts a turn and waits for its own `turn/finished`.
async fn run_turn(rpc: &mut Rpc, session: &str, text: &str) -> Value {
    rpc.request("turn/start", json!({"sessionId": session, "text": text}))
        .await
        .unwrap();
    rpc.await_notification("session/event", |params| {
        params["sessionId"] == session && params["kind"] == "turn/finished"
    })
    .await
    .unwrap()
}

/// The startup backfill indexes a session saved before the index
/// existed, announces it with `catalog/changed`, and the lists reorder by
/// the real message time.
#[tokio::test]
async fn backfill_publishes_catalog_and_reorders() {
    let home = Home::new("backfill", None);
    let a = home.session("a");
    home.save_input(&a, "question");
    home.stamp(&a, "2099-01-01T00:00:00.000Z");
    std::fs::remove_file(crate::context::last_message::index_path(
        &home.context_path(&a),
    ))
    .unwrap();
    let b = home.session("b");
    home.stamp(&b, "2050-01-01T00:00:00.000Z");
    let message_time = home.newest(&a, Origin::UserInput);

    let server = Arc::new(super::server::Server::new(home.paths.clone()));
    let mut rpc = Rpc::connect(server.clone());
    initialize(&mut rpc).await;
    let (ids, times) = listed(&mut rpc, &home.project.key).await;
    assert_eq!(ids, vec![a.clone(), b.clone()], "before: A's legacy 2099");
    assert_eq!(times[&a], json!("2099-01-01T00:00:00.000Z"));

    let report = server.run_message_index(|_| {}).await.unwrap();
    assert_eq!(report.written, 1, "{report:?}");
    assert!(report.failures.is_empty(), "{report:?}");
    // Nothing else on this server publishes: the change is the backfill's.
    rpc.await_notification("catalog/changed", |_| true)
        .await
        .unwrap();
    let (ids, times) = listed(&mut rpc, &home.project.key).await;
    assert_eq!(ids, vec![b.clone(), a.clone()]);
    assert_eq!(times[&a], json!(message_time));
    assert_eq!(times[&b], json!("2050-01-01T00:00:00.000Z"));
    rpc.close_process().await.unwrap();
}

/// Opening and closing move nothing; a completed turn moves the time to
/// its answer; a failed turn's input — on disk before the request failed
/// — moves it again; undoing that turn moves it back to the answer.
#[tokio::test]
async fn open_close_keep_time_turn_and_undo_update_it() {
    let mut model = crate::model::test_server::ScriptedServer::serve(
        "/v1/responses",
        vec![text_answer("first answer"), bad_request()],
    );
    let home = Home::new("turns", Some(model.endpoint()));
    let a = home.session("a");
    home.save_input(&a, "seeded question");
    let b = home.session("b");
    home.stamp(&b, "2000-01-01T00:00:00.000Z");
    let seeded = home.newest(&a, Origin::UserInput);
    let server = Arc::new(super::server::Server::new(home.paths.clone()));
    let mut rpc = Rpc::connect(server);
    initialize(&mut rpc).await;
    let project = home.project.key.clone();
    let session = json!({"projectKey": project, "sessionId": a});

    let (ids, times) = listed(&mut rpc, &project).await;
    assert_eq!(ids, vec![a.clone(), b.clone()]);
    assert_eq!(times[&a], json!(seeded));
    rpc.request("session/open", session.clone()).await.unwrap();
    assert_eq!(
        listed(&mut rpc, &project).await.1[&a],
        json!(seeded),
        "open moved nothing"
    );
    rpc.request(
        "session/close",
        json!({"sessionId": a, "cancelWorkers": false}),
    )
    .await
    .unwrap();
    assert_eq!(
        listed(&mut rpc, &project).await.1[&a],
        json!(seeded),
        "close moved nothing"
    );

    rpc.request("session/open", session.clone()).await.unwrap();
    rpc.request("session/attach", json!({"sessionId": a}))
        .await
        .unwrap();
    let finished = run_turn(&mut rpc, &a, "first").await;
    assert!(finished["payload"]["error"].is_null(), "{finished}");
    let answered = home.newest(&a, Origin::ModelOutput);
    let (ids, times) = listed(&mut rpc, &project).await;
    assert_eq!(ids, vec![a.clone(), b.clone()]);
    assert_eq!(times[&a], json!(answered), "the completed turn's answer");

    let failed = run_turn(&mut rpc, &a, "second").await;
    assert!(failed["payload"]["error"].is_string(), "{failed}");
    let failed_input = home.newest(&a, Origin::UserInput);
    assert_eq!(
        listed(&mut rpc, &project).await.1[&a],
        json!(failed_input),
        "the failed turn's input is the last message"
    );

    rpc.request("turn/undo", json!({"sessionId": a}))
        .await
        .unwrap();
    assert_eq!(
        listed(&mut rpc, &project).await.1[&a],
        json!(answered),
        "the undo moves the time back to the completed turn's answer"
    );
    let restored = crate::context::ContextState::load(&home.context_path(&a)).unwrap();
    assert_eq!(restored.last_message_at(), Some(answered));
    assert_eq!(
        restored.messages().last().map(|message| message.origin),
        Some(Origin::ModelOutput),
        "the undone input is gone"
    );

    rpc.close_process().await.unwrap();
    let outcome = model.join();
    assert_eq!(outcome.captured.len(), 2, "one request per turn");
    assert_eq!(
        outcome.extra_connections, 0,
        "the bad request is never retried"
    );
}

/// A clear publishes `catalog/changed` through the list-time watch alone
/// — neither the clear request nor the host publishes the catalog — and
/// the list falls back to the creation time.
#[tokio::test]
async fn clear_publishes_catalog_via_watch() {
    let home = Home::new("clear", None);
    let a = home.session("a");
    home.save_input(&a, "question");
    home.stamp(&a, "2001-01-01T00:00:00.000Z");
    let server = Arc::new(super::server::Server::new(home.paths.clone()));
    let mut rpc = Rpc::connect(server.clone());
    initialize(&mut rpc).await;
    rpc.request(
        "session/open",
        json!({"projectKey": home.project.key, "sessionId": a}),
    )
    .await
    .unwrap();
    rpc.request("session/attach", json!({"sessionId": a}))
        .await
        .unwrap();
    // Registered after every publish of the open was enumerated: the
    // watcher can only see what happens from here on.
    let mut watcher = Rpc::connect(server);
    initialize(&mut watcher).await;

    rpc.request("session/clear", json!({"sessionId": a}))
        .await
        .unwrap();
    watcher
        .await_notification("catalog/changed", |_| true)
        .await
        .unwrap();
    let (_, times) = listed(&mut rpc, &home.project.key).await;
    assert_eq!(
        times[&a],
        json!("2001-01-01T00:00:00.000Z"),
        "no message left: the creation time"
    );
    watcher.close_process().await.unwrap();
    rpc.close_process().await.unwrap();
}
