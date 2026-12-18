//! The authoritative wire bytes of `worker/rows` light rows, pinned
//! against the mobile fixture `mobile/fixtures/wire/worker-rows.json`:
//! fixed synthetic `WorkTaskRecord`s — running, completed-with-result,
//! failed — converted ONCE through the production `convert::worker_row`
//! and serialized by the production `serde_json` path, then compared
//! field for field with the exact fixture values the Swift client
//! decodes. Pure memory plus one read of the committed fixture file:
//! no store, no files written, no host, no runtime, no network.
//!
//! Coverage the mobile side cannot self-certify: success (completed
//! carries the result summary preview), failure (the terminal error
//! preview), exact created/updated millisecond values, status strings
//! of the real camelCase projection, and the invariant that a RUNNING
//! row carries no `result` key at all.

use crate::app_server::convert;
use crate::project::ProjectIdentity;
use crate::protocol::WorkerRow;
use crate::worker::candidate::CandidateState;
use crate::worker::task::{CheckoutRecord, WorkTaskRecord, WorkTaskStatus};
use crate::worker::{CheckoutMode, WorkRequest, WorkResult, WorkStatus, WorkerSession};

/// One fixed synthetic record — every field an explicit constant, so a
/// drift in the conversion or the schema fails THIS test with the
/// exact expected values in the assertion text.
fn record(
    task_id: &str,
    profile: &str,
    prompt: &str,
    status: WorkTaskStatus,
    created_at_ms: u64,
    updated_at_ms: u64,
    last_result: Option<WorkResult>,
    last_error: Option<String>,
) -> WorkTaskRecord {
    WorkTaskRecord {
        schema_version: 1,
        task_id: task_id.to_owned(),
        project: ProjectIdentity {
            root: std::path::PathBuf::from("/private/fixture/project"),
            key: "fixture-project-key".to_owned(),
            display_name: "fixture".to_owned(),
            is_git: true,
        },
        owner_run_id: None,
        session_id: None,
        request: WorkRequest {
            worker_profile: Some(profile.to_owned()),
            pi_operation: Default::default(),
            task_id: task_id.to_owned(),
            prompt: prompt.to_owned(),
            cwd: std::path::PathBuf::from("/private/fixture/project"),
            session_cwd: None,
            session: WorkerSession::New {
                session_id: uuid::Uuid::nil(),
            },
            checkout_mode: CheckoutMode::CurrentDirectory,
            baseline: None,
            system_prompt: None,
            rules_hash: None,
        },
        checkout: CheckoutRecord {
            mode: CheckoutMode::CurrentDirectory,
            path: None,
            branch: None,
        },
        status,
        attempt: 1,
        created_at_ms,
        updated_at_ms,
        last_result,
        last_error,
        candidate: CandidateState::NotApplicable,
        backend: crate::worker::task::BackendField(None),
        process: None,
        stop_request: None,
        invocation_end_proof: None,
        later_processes: Vec::new(),
        delivered_rules_hash: None,
    }
}

/// The three fixture records — one running, one completed, one failed —
/// in the fixture's own array order. The prompt of the first record is
/// deliberately longer than the 160-character preview bound so the
/// truncation itself is part of the pinned truth.
fn fixture_records() -> Vec<WorkTaskRecord> {
    vec![
        record(
            "task-fixture-a",
            "worker-pi",
            &format!("implement the feature {}", "x".repeat(300)),
            WorkTaskStatus::Running,
            1_764_000_001_000,
            1_764_000_002_000,
            None,
            None,
        ),
        record(
            "task-fixture-b",
            "worker-claude",
            "review the diff",
            WorkTaskStatus::Completed,
            1_764_000_000_000,
            1_764_000_003_000,
            Some(WorkResult {
                task_id: "task-fixture-b".to_owned(),
                status: WorkStatus::Completed,
                summary: "done: three findings fixed".to_owned(),
                session_id: uuid::Uuid::nil(),
                usage: None,
                changed_files: None,
                tests: None,
                remaining_issues: vec![],
                worktree_path: None,
            }),
            None,
        ),
        record(
            "task-fixture-c",
            "worker-codex",
            "repair the build",
            WorkTaskStatus::Failed,
            1_764_000_004_000,
            1_764_000_006_000,
            None,
            // Path-free prose passes verbatim for either audience — the
            // failure preview a phone legitimately sees.
            Some("worker process exited before producing a result".to_owned()),
        ),
    ]
}

fn fixture_rows(remote: bool) -> Vec<WorkerRow> {
    fixture_records()
        .iter()
        .map(|record| convert::worker_row(record, remote))
        .collect()
}

#[test]
fn worker_rows_wire_matches_mobile_fixture() {
    let rows = fixture_rows(true);
    let serialized = serde_json::to_value(&rows).expect("the rows serialize");

    let fixture_text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/mobile/fixtures/wire/worker-rows.json"
    ))
    .expect("the committed mobile fixture exists next to the crate");
    let fixture: serde_json::Value =
        serde_json::from_str(&fixture_text).expect("the fixture is valid JSON");

    // Byte-truth, not shape-truth: the production serialization of the
    // real conversion is the fixture itself. The comparison is the full
    // ordered array — every field, every value, every presence or
    // absence of the optional keys.
    assert_eq!(
        serialized, fixture,
        "the production serialization must equal the committed fixture exactly"
    );

    // Independent spot assertions: the failure modes above compare
    // whole documents, so these pin the semantics a diff-dump does not
    // narrate.
    let array = serialized.as_array().unwrap();
    assert_eq!(array.len(), 3);

    let running = &array[0];
    assert_eq!(running["taskId"], "task-fixture-a");
    assert_eq!(running["profile"], "worker-pi");
    assert_eq!(running["status"], "running");
    assert_eq!(running["createdAtMs"], 1_764_000_001_000_u64);
    assert_eq!(running["updatedAtMs"], 1_764_000_002_000_u64);
    assert!(
        running.get("result").is_none(),
        "a running row carries no result key at all"
    );
    // The 160-character preview bound: the fixture prompt is longer
    // than the bound and the preview is exactly its leading cut.
    let prompt_preview = running["promptPreview"].as_str().unwrap();
    assert_eq!(prompt_preview.chars().count(), 160);
    assert!(prompt_preview.starts_with("implement the feature"));

    let completed = &array[1];
    assert_eq!(completed["status"], "completed");
    assert_eq!(completed["result"], "done: three findings fixed");
    assert_eq!(completed["createdAtMs"], 1_764_000_000_000_u64);
    assert_eq!(completed["updatedAtMs"], 1_764_000_003_000_u64);
    assert_eq!(completed["promptPreview"], "review the diff");

    let failed = &array[2];
    assert_eq!(failed["status"], "failed");
    assert_eq!(
        failed["result"], "worker process exited before producing a result",
        "the terminal error preview passes for path-free prose"
    );
    assert_eq!(failed["createdAtMs"], 1_764_000_004_000_u64);
    assert_eq!(failed["updatedAtMs"], 1_764_000_006_000_u64);

    // The same records for the local audience serialize the same light
    // fields — the conversion builds the final row once per audience.
    let local = serde_json::to_value(fixture_rows(false)).unwrap();
    assert_eq!(
        local, serialized,
        "path-free inputs make the audiences identical here"
    );
}
