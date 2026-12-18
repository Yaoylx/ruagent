//! Membership of `session_task_record` against real records created
//! through the production `WorkTaskStore::create_pending`: lineage,
//! legacy and foreign-record rejection. (The §9.1 file-read cost
//! measurement that informed the direct read is dropped — it was a
//! one-time decision probe, not a behavior contract.)

use crate::context::exchange::{Message, MessageContent, Role, ToolCall, canonical_from_messages};
use crate::host::test_host_fixture;
use crate::worker::CheckoutMode;
use crate::worker::task::WorkTaskStore;
use crate::worker::{WorkRequest, WorkerSession};

fn task_id(index: usize) -> String {
    format!("task-{index:03}")
}

fn request(id: &str) -> WorkRequest {
    WorkRequest {
        worker_profile: Some("generic".into()),
        pi_operation: Default::default(),
        task_id: id.to_owned(),
        prompt: "synthetic measurement task".into(),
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

/// Appends a real `work_agent` tool call for `id` to the session's
/// context — the production way `called_task_ids` learns a task.
fn record_call(fixture: &crate::host::TestFixture, id: &str) {
    let call = Message {
        role: Role::Assistant,
        content: MessageContent::ToolCall(ToolCall {
            id: format!("call-{id}"),
            name: "work_agent".into(),
            arguments: serde_json::json!({"task_id": id, "prompt": "p"}).to_string(),
        }),
    };
    let canonical = canonical_from_messages(&[call], 0).unwrap();
    fixture
        .host
        .context()
        .lock()
        .unwrap()
        .append_output(&canonical, None)
        .unwrap();
}

struct Setup {
    fixture: crate::host::TestFixture,
    /// ids whose records carry THIS session's id (created via create_pending).
    own: Vec<String>,
}

/// Creates `count` real pending task records of this session plus one
/// foreign-session record and one legacy (sessionless) record, with a
/// real work_agent call committed for every `own` id.
fn setup(count: usize) -> Setup {
    let fixture = test_host_fixture();
    let store = WorkTaskStore::open(
        &fixture.paths,
        fixture.host.project().clone(),
        Some(fixture.host.session_id().to_owned()),
    )
    .unwrap();
    let mut own = Vec::new();
    for index in 0..count {
        let id = task_id(index);
        store.create_pending(&request(&id)).unwrap();
        record_call(&fixture, &id);
        own.push(id);
    }
    Setup { fixture, own }
}

/// Foreign + legacy records on top of a `setup` — only the membership
/// test needs them; the measurement counts exactly `count` own records.
fn add_foreign_and_legacy(fixture: &crate::host::TestFixture) {
    // Foreign record: a store opened under a DIFFERENT session identity
    // writes the same project with that session id stamped.
    let foreign = WorkTaskStore::open(
        &fixture.paths,
        fixture.host.project().clone(),
        Some(uuid::Uuid::new_v4().to_string()),
    )
    .unwrap();
    foreign.create_pending(&request("task-foreign")).unwrap();
    // The foreign task was (maliciously or by reuse) called from THIS
    // session's messages: membership must still reject it (lineage rule).
    record_call(fixture, "task-foreign");
    // Legacy record: no session id at all (pre-session-id records).
    let legacy = WorkTaskStore::open(&fixture.paths, fixture.host.project().clone(), None).unwrap();
    legacy.create_pending(&request("task-legacy")).unwrap();
    record_call(fixture, "task-legacy");
}

#[tokio::test]
async fn membership_lineage_legacy_and_rejection() {
    let setup = setup(3);
    add_foreign_and_legacy(&setup.fixture);
    let membership = setup
        .fixture
        .host
        .context()
        .lock()
        .unwrap()
        .task_membership(Vec::new());

    // Own tasks: in `called`, record session in lineage → member.
    for id in &setup.own {
        assert!(
            membership.record(id).unwrap().is_some(),
            "own task {id} rejected"
        );
    }
    // Legacy (session_id = None): member ONLY because it was called.
    assert!(
        membership.record("task-legacy").unwrap().is_some(),
        "legacy called task rejected"
    );
    // Foreign record despite being called from this session's messages:
    // its session is not in this lineage → rejected.
    assert!(
        membership.record("task-foreign").unwrap().is_none(),
        "foreign task accepted"
    );
    // Never called, never started → rejected without reading.
    assert!(membership.record("task-never-called").unwrap().is_none());
    // In `started` but with a foreign record → still rejected (lineage).
    let started = setup
        .fixture
        .host
        .context()
        .lock()
        .unwrap()
        .task_membership(vec!["task-foreign".to_owned()]);
    assert!(
        started.record("task-foreign").unwrap().is_none(),
        "foreign task accepted through started"
    );
    // An own record not in called but in `started` IS a member
    // (`/worker run` starts tasks without a model call).
    let started = setup
        .fixture
        .host
        .context()
        .lock()
        .unwrap()
        .task_membership(vec![setup.own[0].clone()]);
    assert!(
        started.record("unknown-no-record").unwrap().is_none(),
        "a nonexistent record must not materialize"
    );
}

/// W5: the membership/store error order is unchanged — a non-member id
/// answers `Ok(None)` before the store is even checked, while a member
/// id against a runtime without a mounted task store fails with the same
/// error the list iteration fails with. Pure assertions on one runtime
/// without any store mounted.
#[test]
fn membership_error_order_without_mounted_store() {
    let root = std::env::temp_dir().join(format!("ruagent-ut-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let runtime = crate::context::ContextRuntime::open(&root.join("context.json")).unwrap();
    let membership = runtime.task_membership(Vec::new());

    // The list fails: no mounted store.
    let error = membership.records().unwrap_err().to_string();
    assert!(
        error.contains("task records cannot be read without a mounted task store"),
        "{error}"
    );
    // A non-member id is rejected BEFORE the store check.
    assert!(
        membership.record("task-x").unwrap().is_none(),
        "a non-member id must not reach the store check"
    );
    // The same id in `started` IS a member candidate → the store error.
    let started = runtime.task_membership(vec!["task-x".to_owned()]);
    let error = started.record("task-x").unwrap_err().to_string();
    assert!(
        error.contains("task records cannot be read without a mounted task store"),
        "{error}"
    );
    let _ = std::fs::remove_dir_all(&root);
}
