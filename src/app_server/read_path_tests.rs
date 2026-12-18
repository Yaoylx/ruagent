//! Stage 4 evidence (moved out of `connection.rs` unchanged — same
//! assertions, same semantics): live history pages are projected from
//! memory without touching the file (H1), cold reads stay correct,
//! bounded and off the runtime threads (H2-H8, H10), and worker record
//! reads happen without the context lock (W1-W4). Every test is one
//! request -> assertions, or pure observation counters; the only timed
//! await is H10's own timeout against permits the test itself holds.
//! Nothing waits on another test or party.

use crate::app_server::connection::{Auth, Connection, Transport, dispatch};
use crate::context::exchange::{Message, MessageContent, Role, ToolCall, canonical_from_messages};
use crate::host::test_host_fixture;
use crate::protocol::ErrorCode;
use crate::worker::task::WorkTaskStore;
use crate::worker::{CheckoutMode, WorkRequest, WorkerSession};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Real host + real server + one local connection. The host is NOT
/// registered by default; tests that need the live path insert it.
struct Harness {
    fixture: crate::host::TestFixture,
    server: Arc<crate::app_server::server::Server>,
    connection: Arc<Connection>,
    project_key: String,
    session_id: String,
    /// Keeps the outbound queue's receiver alive for the harness's
    /// lifetime instead of leaking it; dropped with the harness.
    _outbound_rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
}

fn harness() -> Harness {
    let fixture = test_host_fixture();
    let server = Arc::new(crate::app_server::server::Server::new(
        fixture.paths.clone(),
    ));
    let (outbound, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    let connection = Connection::new(server.clone(), Transport::Local, outbound);
    Harness {
        project_key: fixture.host.project().key.clone(),
        session_id: fixture.host.session_id().to_owned(),
        fixture,
        server,
        connection,
        _outbound_rx: rx,
    }
}

impl Harness {
    fn host(&mut self) {
        let hosted = self.server.insert(self.fixture.host.clone());
        hosted.mark_ready();
    }

    /// The storage file cold reads hit for this session: the journal
    /// when the session has been saved by the new storage (always, for
    /// fixtures created through `session::create`), else the json.
    fn storage_file(&self) -> std::path::PathBuf {
        let anchor = self.context_json();
        let journal = anchor.with_extension("journal");
        if journal.is_file() { journal } else { anchor }
    }

    fn context_json(&self) -> std::path::PathBuf {
        self.fixture
            .paths
            .session_dir(self.fixture.host.project(), &self.session_id)
            .join("context.json")
    }

    async fn rpc(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, crate::protocol::RpcError> {
        match dispatch(&self.connection, method, Some(params)).await {
            Ok((value, _)) => Ok(value),
            Err(error) => Err(error),
        }
    }

    async fn history(
        &self,
        before: Option<u64>,
    ) -> Result<serde_json::Value, crate::protocol::RpcError> {
        self.rpc(
            "session/history",
            serde_json::json!({
                "projectKey": self.project_key,
                "sessionId": self.session_id,
                "beforeMessageId": before,
                "limit": 100u32,
            }),
        )
        .await
    }
}

/// Append real canonical messages to the fixture host's context.
fn append(fixture: &crate::host::TestFixture, messages: &[Message]) {
    let canonical = canonical_from_messages(messages, 0).unwrap();
    fixture
        .host
        .context()
        .lock()
        .unwrap()
        .append_output(&canonical, None)
        .unwrap();
}

fn user_text(text: &str) -> Message {
    Message {
        role: Role::User,
        content: MessageContent::Text(text.into()),
    }
}

fn assistant_call(call_id: &str, name: &str, arguments: serde_json::Value) -> Message {
    Message {
        role: Role::Assistant,
        content: MessageContent::ToolCall(ToolCall {
            id: call_id.into(),
            name: name.into(),
            arguments: arguments.to_string(),
        }),
    }
}

fn tool_result_message(call_id: &str, output: &str) -> Message {
    Message {
        role: Role::Tool,
        content: MessageContent::ToolResult(crate::context::exchange::ToolResult {
            call_id: call_id.into(),
            output: output.into(),
            is_error: false,
        }),
    }
}

/// A call/result pair in the session's context.
fn append_exchange(fixture: &crate::host::TestFixture, index: usize) {
    append(
        fixture,
        &[
            user_text(&format!("question {index}")),
            assistant_call(
                &format!("call-{index}"),
                "file_read",
                serde_json::json!({"path": "x"}),
            ),
            tool_result_message(&format!("call-{index}"), "read output"),
        ],
    );
}

/// What the wire must carry, computed from the FILE the slow way:
/// a full read, parse and projection — the reference the memory
/// path is held against.
fn harness_storage(context_json: &std::path::Path) -> std::path::PathBuf {
    let journal = context_json.with_extension("journal");
    if journal.is_file() {
        journal
    } else {
        context_json.to_path_buf()
    }
}

fn file_page(context_json: &std::path::Path) -> serde_json::Value {
    let state = crate::context::ContextState::load(context_json).unwrap();
    let page = crate::host::project_history(&state, None, 100);
    serde_json::to_value(crate::app_server::convert::history_page(page)).unwrap()
}

/// H1: the live page of a hosted session comes from memory — the
/// hook on context.json never fires — and equals the file projection
/// the test computed itself beforehand.
#[tokio::test]
async fn hosted_history_page_reads_no_file() {
    let mut h = harness();
    for index in 0..3 {
        append_exchange(&h.fixture, index);
    }
    h.host();
    let context_json = h.context_json();
    let expected = file_page(&context_json);

    let reads = Arc::new(AtomicUsize::new(0));
    let capture = reads.clone();
    let _guard = crate::testing::read_hook::install(&harness_storage(&context_json), move || {
        capture.fetch_add(1, Ordering::SeqCst);
    });
    let page = h.history(None).await.expect("hosted history succeeds");
    assert_eq!(
        reads.load(Ordering::SeqCst),
        0,
        "the live page must not read context.json"
    );
    assert_eq!(page, expected, "the memory page diverges from the file");
}

/// Observation inside one context.json read: lock state of the
/// session's context, remaining bulk permits, and the thread.
struct ReadObservation {
    fires: Arc<AtomicUsize>,
    lock_free: Arc<AtomicUsize>,
    permits_one: Arc<AtomicUsize>,
    other_thread: Arc<AtomicUsize>,
}

impl ReadObservation {
    fn install(
        path: &std::path::Path,
        host: crate::host::SessionHost,
        server: Arc<crate::app_server::server::Server>,
    ) -> (Self, crate::testing::read_hook::ReadHookGuard) {
        let observation = Self {
            fires: Arc::new(AtomicUsize::new(0)),
            lock_free: Arc::new(AtomicUsize::new(0)),
            permits_one: Arc::new(AtomicUsize::new(0)),
            other_thread: Arc::new(AtomicUsize::new(0)),
        };
        let test_thread = std::thread::current().id();
        let capture = observation.clone_counters();
        let guard = crate::testing::read_hook::install(path, move || {
            capture.fires.fetch_add(1, Ordering::SeqCst);
            if host.context().try_lock().is_ok() {
                capture.lock_free.fetch_add(1, Ordering::SeqCst);
            }
            if server.bulk_reads.available_permits() == 1 {
                capture.permits_one.fetch_add(1, Ordering::SeqCst);
            }
            if std::thread::current().id() != test_thread {
                capture.other_thread.fetch_add(1, Ordering::SeqCst);
            }
        });
        (observation, guard)
    }

    fn clone_counters(&self) -> Self {
        Self {
            fires: self.fires.clone(),
            lock_free: self.lock_free.clone(),
            permits_one: self.permits_one.clone(),
            other_thread: self.other_thread.clone(),
        }
    }

    fn get(&self, counter: &Arc<AtomicUsize>) -> usize {
        counter.load(Ordering::SeqCst)
    }
}

/// H2: a session this server does not host is cold-read — once,
/// inside the bounded pool (one permit used of two), off the runtime
/// thread.
#[tokio::test]
async fn cold_history_page_is_bounded_and_off_runtime() {
    let h = harness();
    for index in 0..2 {
        append_exchange(&h.fixture, index);
    }
    let storage = h.storage_file();
    let (observation, _guard) =
        ReadObservation::install(&storage, h.fixture.host.clone(), h.server.clone());
    let page = h.history(None).await.expect("cold history succeeds");
    assert_eq!(observation.get(&observation.fires), 1, "one cold read");
    assert_eq!(
        observation.get(&observation.permits_one),
        1,
        "the read must hold one of the two bulk permits"
    );
    assert_eq!(
        observation.get(&observation.other_thread),
        1,
        "the read must not run on the runtime thread"
    );
    assert!(page["rows"].as_array().is_some_and(|rows| !rows.is_empty()));
}

/// H3: a corrupted context.json fails the cold read with the decode
/// error (unchanged) — and the permit returns afterwards.
#[tokio::test]
async fn cold_history_of_a_corrupt_file_fails_and_returns_the_permit() {
    let h = harness();
    append_exchange(&h.fixture, 0);
    std::fs::write(h.storage_file(), "{").unwrap();
    let error = h.history(None).await.expect_err("corrupt file must fail");
    assert!(
        error.message.contains("failed to decode context state")
            || error.message.contains("JournalCorrupt"),
        "{}",
        error.message
    );
    assert_eq!(
        h.server.bulk_reads.available_permits(),
        2,
        "the permit must return after a failed read"
    );
}

/// H4: after the host closed (still registered, session lock gone)
/// the page is cold-read from the file — which meanwhile grew one
/// message the closed memory never saw.
#[tokio::test]
async fn history_after_close_reads_the_file_again() {
    let mut h = harness();
    for index in 0..3 {
        append_exchange(&h.fixture, index);
    }
    h.host();
    let message_count = {
        h.fixture
            .host
            .context()
            .lock()
            .unwrap()
            .loaded_state()
            .messages()
            .len()
    };
    h.fixture.host.close().await.expect("the host closes");
    // The file moves on without the host: one more persisted message.
    let mut runtime = crate::context::ContextRuntime::open(&h.context_json()).unwrap();
    runtime
        .append_and_persist(&{ canonical_from_messages(&[user_text("after close")], 0).unwrap() })
        .unwrap();
    let page = h.history(None).await.expect("cold history succeeds");
    assert_eq!(
        page["lastMessageId"].as_u64(),
        Some((message_count + 1) as u64),
        "the page must come from the file, not the frozen memory"
    );
}

/// H5: a well-formed key of a DIFFERENT project never reaches the
/// live memory of this project's session — the lookup falls to the
/// cold path, which answers exactly the error locate always gave.
#[tokio::test]
async fn history_with_a_foreign_project_key_never_uses_live_memory() {
    let mut h = harness();
    append_exchange(&h.fixture, 0);
    h.host();
    let foreign_key = "ab".repeat(32);
    assert_ne!(foreign_key, h.project_key);
    let error = h
        .rpc(
            "session/history",
            serde_json::json!({
                "projectKey": foreign_key,
                "sessionId": h.session_id,
                "limit": 100u32,
            }),
        )
        .await
        .expect_err("a foreign project key cannot page this session");
    // Same error the cold path always produced: locate finds no
    // session under that project.
    let cold_error = crate::app_server::handlers::sessions::history(
        &h.connection,
        crate::protocol::SessionHistoryParams {
            project_key: foreign_key.clone(),
            session_id: h.session_id.clone(),
            before_message_id: None,
            limit: 100,
        },
    )
    .await
    .expect_err("the cold path must agree");
    assert_eq!(error.code, cold_error.code);
    assert_eq!(error.message, cold_error.message);
}

/// H6: a remote connection without the grant is refused before any
/// memory or file is consulted — even for the session's own key.
#[tokio::test]
async fn remote_history_without_grant_is_not_authorized() {
    let mut h = harness();
    append_exchange(&h.fixture, 0);
    h.host();
    let (outbound, _rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    let remote = Connection::new(h.server.clone(), Transport::Remote, outbound);
    remote.set_auth(Auth::Remote {
        device_id: "device-test".into(),
    });
    let result = dispatch(
        &remote,
        "session/history",
        Some(serde_json::json!({
            "projectKey": h.project_key,
            "sessionId": h.session_id,
            "limit": 100u32,
        })),
    )
    .await;
    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("an ungranted remote project must be refused"),
    };
    assert_eq!(
        error.data.as_ref().map(|data| data.code),
        Some(ErrorCode::NotAuthorized),
        "{}",
        error.message
    );
}

/// H7: a poisoned context lock does not fail the page — the file is
/// authoritative and always complete, so the cold read answers the
/// same correct page (one hooked read).
#[tokio::test]
async fn poisoned_context_lock_falls_back_to_the_file() {
    let mut h = harness();
    for index in 0..2 {
        append_exchange(&h.fixture, index);
    }
    h.host();
    let storage = h.storage_file();
    let expected = file_page(&h.context_json());
    // Poison the context lock for real: a panic while it is held.
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = h.fixture.host.context().lock().unwrap();
        panic!("poison the context lock");
    }));
    assert!(panicked.is_err());
    let reads = Arc::new(AtomicUsize::new(0));
    let capture = reads.clone();
    let _guard = crate::testing::read_hook::install(&storage, move || {
        capture.fetch_add(1, Ordering::SeqCst);
    });
    let page = h.history(None).await.expect("the cold fallback answers");
    assert_eq!(reads.load(Ordering::SeqCst), 1, "exactly the cold read");
    assert_eq!(
        page, expected,
        "the fallback must equal the file projection"
    );
}

/// H8: reopening repairs the trailing unanswered `list_files` call
/// before the host is visible; the live page served afterwards comes
/// from memory (zero reads of the hooked file) and matches the disk.
#[tokio::test]
async fn reopened_session_serves_repaired_page_from_memory() {
    let h = harness();
    // The host is NOT registered: the whole reopening happens through
    // the real session/open handler.
    append(&h.fixture, &[user_text("do something")]);
    append(
        &h.fixture,
        &[assistant_call(
            "c1",
            "list_files",
            serde_json::json!({"path": "."}),
        )],
    );
    h.fixture
        .host
        .close()
        .await
        .expect("close with a trailing call");

    // Cold read before open: the call has no result yet.
    let p0 = h.history(None).await.expect("cold page before open");
    let row_c1 = p0["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["kind"] == "toolCall" && row["callId"] == "c1")
        .expect("the trailing call is on the page");
    assert!(
        row_c1["result"].is_null(),
        "no result before the reopen repairs it: {row_c1}"
    );

    let opened = h
        .rpc(
            "session/open",
            serde_json::json!({
                "projectKey": h.project_key,
                "sessionId": h.session_id,
            }),
        )
        .await
        .expect("session/open succeeds");
    assert_eq!(opened["sessionId"], h.session_id);

    // Only NOW the hook goes on: the live page of the reopened host
    // must not read the file at all.
    let storage = h.storage_file();
    let expected = file_page(&h.context_json());
    let reads = Arc::new(AtomicUsize::new(0));
    let capture = reads.clone();
    let guard = crate::testing::read_hook::install(&storage, move || {
        capture.fetch_add(1, Ordering::SeqCst);
    });
    let p1 = h.history(None).await.expect("live page after open");
    drop(guard);
    assert_eq!(
        reads.load(Ordering::SeqCst),
        0,
        "the live page reads no file"
    );
    assert_eq!(p1, expected, "the live page must equal the disk projection");
    let row_c1 = p1["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["kind"] == "toolCall" && row["callId"] == "c1")
        .expect("the repaired call is on the page");
    assert!(
        row_c1["result"].is_object(),
        "the reopened host repaired the trailing call: {row_c1}"
    );
}

/// H10: the live page never queues behind the bulk reads — while the
/// test itself holds BOTH permits, the page still completes. The one
/// timeout is the failure itself; nothing depends on anyone
/// releasing a permit.
#[tokio::test]
async fn hosted_history_is_not_blocked_by_bulk_reads() {
    let mut h = harness();
    for index in 0..2 {
        append_exchange(&h.fixture, index);
    }
    h.host();
    let _permits = h
        .server
        .bulk_reads
        .clone()
        .try_acquire_many_owned(2)
        .expect("both permits are free before the test takes them");
    let page = tokio::time::timeout(std::time::Duration::from_secs(10), h.history(None))
        .await
        .expect("the live page must not wait for bulk permits")
        .expect("the live page succeeds");
    assert!(page["rows"].as_array().is_some_and(|rows| !rows.is_empty()));
}

// ---- worker record reads ----

fn task_request(id: &str) -> WorkRequest {
    WorkRequest {
        worker_profile: Some("generic".into()),
        pi_operation: Default::default(),
        task_id: id.to_owned(),
        prompt: "stage4 test task".into(),
        cwd: std::path::PathBuf::from("/private/tmp"),
        session_cwd: None,
        session: WorkerSession::New {
            session_id: uuid::Uuid::new_v4(),
        },
        checkout_mode: CheckoutMode::CurrentDirectory,
        baseline: None,
        system_prompt: None,
        rules_hash: None,
    }
}

/// A real `work_agent` call for `id` in the session's context.
fn record_call(fixture: &crate::host::TestFixture, id: &str) {
    append(
        fixture,
        &[assistant_call(
            &format!("call-{id}"),
            "work_agent",
            serde_json::json!({"task_id": id, "prompt": "p"}),
        )],
    );
}

fn create_task(fixture: &crate::host::TestFixture, id: &str, session: Option<String>) {
    let store =
        WorkTaskStore::open(&fixture.paths, fixture.host.project().clone(), session).unwrap();
    store.create_pending(&task_request(id)).unwrap();
}

fn task_dir(harness: &Harness) -> std::path::PathBuf {
    harness
        .fixture
        .paths
        .task_dir(harness.fixture.host.project())
}

/// W1: the list reads every member record WITHOUT the context lock,
/// inside the bounded pool (one permit used), off the runtime thread.
#[tokio::test]
async fn worker_list_reads_off_lock_bounded_off_runtime() {
    let mut h = harness();
    for index in 0..3 {
        let id = format!("task-w1-{index}");
        create_task(&h.fixture, &id, Some(h.session_id.clone()));
        record_call(&h.fixture, &id);
    }
    h.host();
    let (observation, _guard) =
        ReadObservation::install(&task_dir(&h), h.fixture.host.clone(), h.server.clone());
    let result = h
        .rpc(
            "worker/list",
            serde_json::json!({"sessionId": h.session_id}),
        )
        .await
        .expect("the list succeeds");
    assert_eq!(observation.get(&observation.fires), 3, "three records read");
    assert_eq!(
        observation.get(&observation.lock_free),
        3,
        "every read must happen without the context lock"
    );
    assert_eq!(
        observation.get(&observation.permits_one),
        3,
        "every read must run under the bulk permit"
    );
    assert_eq!(
        observation.get(&observation.other_thread),
        3,
        "every read must run off the runtime thread"
    );
    assert_eq!(result.as_array().unwrap().len(), 3);
    assert_eq!(h.server.bulk_reads.available_permits(), 2, "permits return");
}

/// W2: `worker/get` reads the single record without the context lock.
#[tokio::test]
async fn worker_get_reads_off_lock() {
    let mut h = harness();
    create_task(&h.fixture, "task-w2", Some(h.session_id.clone()));
    record_call(&h.fixture, "task-w2");
    h.host();
    let (observation, _guard) =
        ReadObservation::install(&task_dir(&h), h.fixture.host.clone(), h.server.clone());
    let result = h
        .rpc(
            "worker/get",
            serde_json::json!({"sessionId": h.session_id, "taskId": "task-w2"}),
        )
        .await
        .expect("the get succeeds");
    assert_eq!(observation.get(&observation.fires), 1, "exactly one read");
    assert_eq!(
        observation.get(&observation.lock_free),
        1,
        "the read must happen without the context lock"
    );
    assert!(result["summary"]["taskId"].as_str().is_some());
}

/// Publish the real `Queued` event — the same hub transition the
/// worker pump performs — so the id enters `worker_task_ids`.
fn queue_task(fixture: &crate::host::TestFixture, id: &str) {
    fixture
        .host
        .publish_host_event(crate::host::HostEvent::Worker(
            crate::worker::WorkerEvent::Queued {
                task_id: id.into(),
                delegation_prompt: "p".into(),
                resumed_from: None,
            },
        ));
}

/// The W3 fixture: six real records — (a) called+own, (b) called
/// legacy, (c) called foreign, (d) started-only own, (e) started-only
/// foreign, (f) started-only legacy.
fn setup_six(h: &mut Harness) {
    create_task(&h.fixture, "task-aaa", Some(h.session_id.clone()));
    record_call(&h.fixture, "task-aaa");
    create_task(&h.fixture, "task-bbb", None);
    record_call(&h.fixture, "task-bbb");
    create_task(
        &h.fixture,
        "task-ccc",
        Some(uuid::Uuid::new_v4().to_string()),
    );
    record_call(&h.fixture, "task-ccc");
    create_task(&h.fixture, "task-ddd", Some(h.session_id.clone()));
    queue_task(&h.fixture, "task-ddd");
    create_task(
        &h.fixture,
        "task-eee",
        Some(uuid::Uuid::new_v4().to_string()),
    );
    queue_task(&h.fixture, "task-eee");
    create_task(&h.fixture, "task-fff", None);
    queue_task(&h.fixture, "task-fff");
    h.host();
}

/// W3: real membership — the list is exactly the own and legacy
/// members, sorted; `get` answers members and refuses non-members
/// with invalid_params.
#[tokio::test]
async fn worker_membership_called_started_lineage_legacy() {
    let mut h = harness();
    setup_six(&mut h);
    let list = h
        .rpc(
            "worker/list",
            serde_json::json!({"sessionId": h.session_id}),
        )
        .await
        .expect("the list succeeds");
    let ids = list
        .as_array()
        .unwrap()
        .iter()
        .map(|summary| summary["taskId"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        vec!["task-aaa", "task-bbb", "task-ddd"],
        "members only, sorted"
    );
    for (id, member) in [
        ("task-aaa", true),
        ("task-bbb", true),
        ("task-ccc", false),
        ("task-ddd", true),
        ("task-eee", false),
        ("task-fff", false),
    ] {
        let result = h
            .rpc(
                "worker/get",
                serde_json::json!({"sessionId": h.session_id, "taskId": id}),
            )
            .await;
        if member {
            assert!(result.is_ok(), "{id} must be a member");
        } else {
            let error = match result {
                Err(error) => error,
                Ok(_) => panic!("{id} must not be a member"),
            };
            assert_eq!(
                error.code,
                crate::protocol::INVALID_PARAMS,
                "{id}: {}",
                error.message
            );
        }
    }
}

/// W4: a damaged member record fails the whole list (and its own
/// get) with the real decode error in place — members before it are
/// not silently half-returned; other gets still work; the permit
/// returns.
#[tokio::test]
async fn worker_list_fails_on_a_damaged_member() {
    let mut h = harness();
    setup_six(&mut h);
    std::fs::write(task_dir(&h).join("task-ddd.json"), "{ not json").unwrap();

    let error = h
        .rpc(
            "worker/list",
            serde_json::json!({"sessionId": h.session_id}),
        )
        .await
        .expect_err("a damaged member must fail the list");
    assert!(
        error.message.contains("invalid task record at"),
        "{}",
        error.message
    );
    assert_eq!(
        h.server.bulk_reads.available_permits(),
        2,
        "the permit must return after a failed list"
    );
    let error = h
        .rpc(
            "worker/get",
            serde_json::json!({"sessionId": h.session_id, "taskId": "task-ddd"}),
        )
        .await
        .expect_err("the damaged record itself must fail");
    assert!(
        error.message.contains("invalid task record at"),
        "{}",
        error.message
    );
    h.rpc(
        "worker/get",
        serde_json::json!({"sessionId": h.session_id, "taskId": "task-aaa"}),
    )
    .await
    .expect("a healthy member still answers");
}
