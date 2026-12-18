//! §8.4 regression evidence for the v7 worker catalog methods
//! (iphone-loading-design-20261203 §3), offline form: every test is a
//! synchronous, in-memory-plus-private-files exercise of the SAME
//! production entries the RPC handlers run — `scan_window_rows` and
//! `targeted_rows` (handlers/workers.rs), `convert::worker_row`,
//! `convert::snapshot` and `project_error` (connection.rs,
//! protocol.rs). No session host, no model endpoint, no async
//! runtime work, no `start_turn`, no hostname probes, no network.
//!
//! Fixtures: real private task records written through the production
//! `WorkTaskStore` mutation paths (`create_pending`, `claim`, `finish`,
//! `mark_pending_failure` — and record-file edits through the store's
//! own load/save shape for states no public constructor reaches);
//! membership inputs through the production `ContextRuntime`
//! (persisted `work_agent` calls in a private context.json, real
//! `restore_and_persist` for the undo shape) and the production
//! `EventHub` (`Queued` events are exactly what `worker/run`'s pump
//! publishes; `worker_task_ids` is the production `started` input).
//! Read counting uses the production `test_read_hook` inside
//! `WorkTaskStore::load` — the same read entry stage-4 W1 counts.
//! Undo is the deterministic form: the undo point IS
//! `ContextRuntime::snapshot_state` (exactly what `start_turn`
//! captures) and undo IS `restore_and_persist` (exactly what
//! `undo_claimed` runs) — the same state transition without a turn.

use crate::app_server::connection::project_error;
use crate::context::exchange::{Message, MessageContent, Role, ToolCall, canonical_from_messages};
use crate::host::EventHub;
use crate::host::{HostEvent, projection};
use crate::project::{ProjectIdentity, RuagentPaths};
use crate::protocol::{RpcError, WorkerRow};
use crate::worker::task::WorkTaskStore;
use crate::worker::{CheckoutMode, WorkRequest, WorkResult, WorkStatus, WorkerSession};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// One scratch root per test, removed on drop; the paths are fresh
/// UUIDs under the system temp dir — private files only. `label` may
/// carry spaces and punctuation on purpose: the scratch root itself
/// then has the path shape of the redaction regression.
struct Scratch {
    root: std::path::PathBuf,
    paths: RuagentPaths,
    project: ProjectIdentity,
}

impl Scratch {
    fn new(label: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("ruagent-ww-{label}-{}", uuid::Uuid::new_v4()));
        let project_root = root.join("project");
        std::fs::create_dir_all(&project_root).unwrap();
        // Canonicalized like production discovery, so recorded paths and
        // lookups agree byte for byte.
        let project_root = std::fs::canonicalize(&project_root).unwrap();
        let project = ProjectIdentity::from_recorded_root(&project_root, false).unwrap();
        Scratch {
            paths: RuagentPaths::from_root_for_test(root.join("home")),
            project,
            root,
        }
    }

    /// The real context runtime of one private context.json, mounted on
    /// this scratch's task store, with `owner` as the session lineage.
    fn context(&self, owner: &str) -> crate::context::ContextRuntime {
        let mut context =
            crate::context::ContextRuntime::open(&self.root.join("context.json")).unwrap();
        context.mount_sources(self.paths.clone(), self.project.clone());
        context.set_session_lineage(vec![owner.to_owned()]);
        context
    }

    fn task_dir(&self) -> std::path::PathBuf {
        self.paths.task_dir(&self.project)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// A real `WorkRequest`: the worker's own session object behind it, the
/// scratch project root as cwd — the shape `worker/run` and the model's
/// delegation write. `prompt` is verbatim user text.
fn task_request(scratch: &Scratch, id: &str, prompt: &str) -> WorkRequest {
    WorkRequest {
        worker_profile: Some("generic".into()),
        pi_operation: Default::default(),
        task_id: id.to_owned(),
        prompt: prompt.to_owned(),
        cwd: scratch.project.root.clone(),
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

/// A pending task record written by the store's real create path;
/// `session` Some(id) binds it to that outer session (lineage), None is
/// the legacy shape.
fn create_task(scratch: &Scratch, id: &str, session: Option<&str>) {
    let store = WorkTaskStore::open(
        &scratch.paths,
        scratch.project.clone(),
        session.map(str::to_owned),
    )
    .unwrap();
    store
        .create_pending(&task_request(scratch, id, &format!("prompt of {id}")))
        .unwrap();
}

/// Real `work_agent` calls in the session's persisted context — the
/// production membership input `called_task_ids` reads. All ids of one
/// invocation land in the same assistant output, the same-message
/// parallel-delegation shape.
fn record_calls(context: &mut crate::context::ContextRuntime, ids: &[&str]) {
    let messages: Vec<Message> = ids
        .iter()
        .map(|id| Message {
            role: Role::Assistant,
            content: MessageContent::ToolCall(ToolCall {
                id: format!("call-{id}"),
                name: "work_agent".into(),
                arguments: json!({"task_id": id, "prompt": "p"}).to_string(),
            }),
        })
        .collect();
    context
        .append_output(&canonical_from_messages(&messages, 0).unwrap(), None)
        .unwrap();
}

/// Publishes the real hub transition of a queued worker — exactly what
/// `worker/run`'s worker pump publishes; the id enters
/// `worker_task_ids` (the production `started` membership input).
fn queue_task(hub: &EventHub, id: &str) {
    hub.publish(HostEvent::Worker(crate::worker::WorkerEvent::Queued {
        task_id: id.into(),
        delegation_prompt: "p".into(),
        resumed_from: None,
    }));
}

/// The membership the production handler would compute for this
/// context and hub — the same constructor `task_membership` runs.
fn membership<'a>(
    context: &'a crate::context::ContextRuntime,
    hub: &EventHub,
) -> crate::worker::membership::TaskMembership {
    context.task_membership(hub.worker_task_ids())
}

fn row_ids(rows: &[WorkerRow]) -> Vec<String> {
    rows.iter().map(|row| row.task_id.clone()).collect()
}

/// Overwrite record fields through the store's own load/save shape —
/// explicit deterministic states (ordering keys, terminal notes) that
/// no public constructor reaches, never the wall clock.
fn edit_record(
    scratch: &Scratch,
    id: &str,
    edit: impl FnOnce(&mut crate::worker::task::WorkTaskRecord),
) {
    let store = WorkTaskStore::read_only(&scratch.paths, scratch.project.clone());
    let mut record = store.load(id).unwrap().unwrap();
    edit(&mut record);
    crate::persist::atomic_write(
        &scratch.task_dir().join(format!("{id}.json")),
        &serde_json::to_string_pretty(&record).unwrap(),
    )
    .unwrap();
}

fn set_created_at(scratch: &Scratch, id: &str, ms: u64) {
    edit_record(scratch, id, |record| record.created_at_ms = ms);
}

/// The six-record fixture in one batch of parallel same-message calls
/// where applicable: (a) called+own, (b) called legacy, (c) called
/// foreign, (d) queued own, (e) queued foreign, (f) queued legacy.
/// Members: aaa, bbb, ddd.
fn setup_six(scratch: &Scratch, owner: &str) -> (crate::context::ContextRuntime, EventHub) {
    let foreign = uuid::Uuid::new_v4().to_string();
    create_task(scratch, "task-aaa", Some(owner));
    create_task(scratch, "task-bbb", None);
    create_task(scratch, "task-ccc", Some(&foreign));
    create_task(scratch, "task-ddd", Some(owner));
    create_task(scratch, "task-eee", Some(&foreign));
    create_task(scratch, "task-fff", None);
    let mut context = scratch.context(owner);
    // One batch: the same-message parallel delegation shape.
    record_calls(&mut context, &["task-aaa", "task-bbb", "task-ccc"]);
    let hub = EventHub::new();
    for id in ["task-ddd", "task-eee", "task-fff"] {
        queue_task(&hub, id);
    }
    (context, hub)
}

/// §8.4: real lineage/legacy/queued membership and the total order —
/// called+own, called legacy and queued-for-this-host are the members;
/// foreign-owned and uncalled legacy candidates never appear. `ids`
/// matches the independent `(createdAtMs desc, taskId desc)` order of
/// the real record files with EXPLICIT keys (no clock), ties broken by
/// id desc proven with forced-equal keys; `rows` is the leading slice
/// of the same order; the pure id check carries every id and no row.
#[test]
fn window_scan_membership_order_and_slicing() {
    let scratch = Scratch::new("order");
    let owner = uuid::Uuid::new_v4().to_string();
    let (context, hub) = setup_six(&scratch, &owner);
    // Explicit ordering keys: ccc's foreignness is irrelevant, the
    // members are aaa(300) bbb(200) ddd(100) — and aaa/bbb then forced
    // equal for the tie proof.
    set_created_at(&scratch, "task-aaa", 300);
    set_created_at(&scratch, "task-bbb", 200);
    set_created_at(&scratch, "task-ddd", 100);
    set_created_at(&scratch, "task-ccc", 400); // newest but foreign — must not lead
    let scan = |take: usize| {
        crate::app_server::handlers::workers::scan_window_rows(
            &membership(&context, &hub),
            take,
            true,
        )
        .expect("the scan answers")
    };

    let (ids, rows) = scan(50);
    assert_eq!(
        ids,
        vec!["task-aaa", "task-bbb", "task-ddd"],
        "members only, newest first: foreign task-ccc leads by key but is not a member; queued-legacy fff and foreign eee are absent"
    );
    assert_eq!(
        row_ids(&rows),
        ids,
        "rows is the leading slice of the same order"
    );

    let (ids, rows) = scan(1);
    assert_eq!(ids.len(), 3);
    assert_eq!(row_ids(&rows), vec!["task-aaa"]);

    let (ids, rows) = scan(0);
    assert_eq!(ids.len(), 3, "the pure id check carries the complete order");
    assert!(rows.is_empty(), "rows: 0 constructs no row at all");

    // Tie-break proof with forced-equal keys: id desc decides.
    set_created_at(&scratch, "task-aaa", 200);
    let (ids, _) = scan(50);
    assert_eq!(
        ids,
        vec!["task-bbb", "task-aaa", "task-ddd"],
        "equal createdAtMs orders by taskId desc"
    );
}

/// §8.4: ONE scan reads every candidate exactly once — members AND
/// non-members alike (lineage needs the record) — counted inside the
/// production read entry; `rows: 0` scans the same single pass because
/// the ordering keys come from the records.
#[test]
fn window_scan_reads_each_candidate_exactly_once() {
    let scratch = Scratch::new("reads");
    let owner = uuid::Uuid::new_v4().to_string();
    let (context, hub) = setup_six(&scratch, &owner);
    for take in [50, 0] {
        let fires = Arc::new(AtomicUsize::new(0));
        let capture = fires.clone();
        let guard = crate::testing::read_hook::install(&scratch.task_dir(), move || {
            capture.fetch_add(1, Ordering::SeqCst);
        });
        crate::app_server::handlers::workers::scan_window_rows(
            &membership(&context, &hub),
            take,
            false,
        )
        .expect("the scan answers");
        drop(guard);
        assert_eq!(
            fires.load(Ordering::SeqCst),
            6,
            "take {take}: six candidates, each read exactly once"
        );
    }
}

/// §8.4: undo shrinks the real membership without touching the rest.
/// The undo point is the production `snapshot_state` (what `start_turn`
/// captures) and the undo the production `restore_and_persist` (what
/// `undo_claimed` runs) — deterministic, no turn needed. Same-message
/// parallel calls survive/shrink together; the host-queued task is
/// unaffected (started membership does not come from the context); a
/// fresh hub (a reopened host) loses the queued-only member exactly as
/// production does.
#[test]
fn membership_before_and_after_restore() {
    let scratch = Scratch::new("undo");
    let owner = uuid::Uuid::new_v4().to_string();
    // Own members via a resumable seed (aaa) and legacy pending (bbb).
    create_task(&scratch, "task-aaa", Some(&owner));
    create_task(&scratch, "task-bbb", None);
    create_task(&scratch, "task-ddd", Some(&owner));
    let mut context = scratch.context(&owner);
    let hub = EventHub::new();
    queue_task(&hub, "task-ddd");

    // The undo point: context BEFORE this turn's delegations.
    let before = context.snapshot_state();
    // One batch — the same-message parallel delegation shape.
    record_calls(&mut context, &["task-aaa", "task-bbb"]);

    let member_ids = |context: &crate::context::ContextRuntime, hub: &EventHub| {
        let mut ids = Vec::new();
        crate::worker::membership::TaskMembership::for_each_record(
            &membership(context, hub),
            |record| ids.push(record.task_id),
        )
        .unwrap();
        ids.sort();
        ids
    };
    assert_eq!(
        member_ids(&context, &hub),
        vec!["task-aaa", "task-bbb", "task-ddd"],
        "called own+legacy and queued own are members before the undo"
    );
    // The scan agrees through the production window entry.
    let (ids, _) = crate::app_server::handlers::workers::scan_window_rows(
        &membership(&context, &hub),
        50,
        false,
    )
    .unwrap();
    assert_eq!(ids.len(), 3);

    // The undo itself: the turn's messages leave the context.
    context.restore_and_persist(&before).unwrap();
    assert_eq!(
        member_ids(&context, &hub),
        vec!["task-ddd"],
        "undo removed the delegation calls — legacy and called-own are gone, the host-queued task keeps its exact membership"
    );
    let (ids, _) = crate::app_server::handlers::workers::scan_window_rows(
        &membership(&context, &hub),
        50,
        false,
    )
    .unwrap();
    assert_eq!(ids, vec!["task-ddd"]);

    // A fresh hub models the reopened host: nothing was queued since,
    // nothing was called — no members at all.
    assert!(
        member_ids(&context, &EventHub::new()).is_empty(),
        "the reopened host sees no started tasks and no calls"
    );
}

/// §8.4: the targeted batch — request order of first occurrences proven
/// against id order, duplicates read once inside the production read
/// entry, non-members (foreign, uncalled, nonexistent) are absent
/// without erroring.
#[test]
fn targeted_rows_order_dedup_and_nonmembers() {
    let scratch = Scratch::new("targeted");
    let owner = uuid::Uuid::new_v4().to_string();
    let (context, hub) = setup_six(&scratch, &owner);
    let rows_of = |ids: &[&str]| {
        let owned: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
        crate::app_server::handlers::workers::targeted_rows(
            &membership(&context, &hub),
            &owned,
            false,
        )
        .expect("the batch answers")
    };

    // Reverse alphabetical order: only request order can produce it.
    let rows = rows_of(&["task-ddd", "task-aaa", "task-bbb"]);
    assert_eq!(
        row_ids(&rows),
        vec!["task-ddd", "task-aaa", "task-bbb"],
        "request order, not the membership's id order"
    );

    // Duplicates read exactly once, counted in the real read entry.
    let fires = Arc::new(AtomicUsize::new(0));
    let capture = fires.clone();
    let guard = crate::testing::read_hook::install(&scratch.task_dir(), move || {
        capture.fetch_add(1, Ordering::SeqCst);
    });
    let rows = rows_of(&["task-aaa", "task-bbb", "task-aaa"]);
    drop(guard);
    assert_eq!(row_ids(&rows), vec!["task-aaa", "task-bbb"]);
    assert_eq!(fires.load(Ordering::SeqCst), 2, "the repeat never re-reads");

    // Non-members are absent — foreign, uncalled legacy and an id whose
    // file does not even exist, in the same batch.
    let rows = rows_of(&["task-ccc", "task-aaa", "task-fff", "task-never"]);
    assert_eq!(row_ids(&rows), vec!["task-aaa"]);
}

/// §8.4 review item 1: a damaged member record fails the batch; the
/// LOCAL error is the full diagnostic (path included) AND carries the
/// validated task id in `data.taskId`; the production remote projection
/// keeps exactly that id — in the structured field AND in the templated
/// message the phone actually renders (it does not read `data.taskId`)
/// — and nothing else: no path, no parse detail. The damaged window
/// scan fails the same way, unbound. A batch not touching the damage
/// still answers.
///
/// The invalid-id regression: `with_task_id` itself re-validates (the
/// id may originate in client params and `data.taskId` crosses to the
/// wire) — a non-conforming id is never bound; and even an out-of-band
/// populated `data.taskId` is filtered by the projection itself, so an
/// invalid id never enters the outbound message or the structured
/// field. A VALID id reaches both.
#[test]
fn read_failure_binds_validated_task_id_through_remote_projection() {
    let scratch = Scratch::new("damage");
    let owner = uuid::Uuid::new_v4().to_string();
    let (context, hub) = setup_six(&scratch, &owner);
    std::fs::write(scratch.task_dir().join("task-bbb.json"), "{ not json").unwrap();

    let batch = |ids: &[&str]| {
        let owned: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
        crate::app_server::handlers::workers::targeted_rows(
            &membership(&context, &hub),
            &owned,
            true,
        )
    };
    let error = batch(&["task-aaa", "task-bbb"]).expect_err("a damaged member must fail the batch");

    // The local diagnostic keeps everything — this is what the daemon
    // operator reads.
    assert!(
        error.message.contains("task-bbb") && error.message.contains("invalid task record at"),
        "local diagnostic: id plus the real decode error: {}",
        error.message
    );
    assert!(
        error.message.contains(scratch.task_dir().to_str().unwrap()),
        "the local message keeps the path for diagnosis"
    );
    // The bound id is the VALIDATED kernel identifier in structured
    // data — not something a client must parse out of free text.
    let data = error.data.as_ref().expect("a business error carries data");
    assert_eq!(data.task_id.as_deref(), Some("task-bbb"));
    assert!(
        crate::protocol::is_valid_task_id(data.task_id.as_deref().unwrap()),
        "the bound id is a kernel-validated task id"
    );

    // The production remote projection: the id survives in the
    // structured field AND in the templated message the phone renders;
    // the diagnostic does not cross in either.
    let projected = project_error(error);
    let projected_data = projected.data.as_ref().unwrap();
    assert_eq!(
        projected_data.task_id.as_deref(),
        Some("task-bbb"),
        "the phone can mark the exact row failed"
    );
    assert_eq!(
        projected.message, "the operation failed (task task-bbb)",
        "the templated message carries the validated id — the phone renders message, not data.taskId"
    );
    assert!(
        !projected
            .message
            .contains(scratch.task_dir().to_str().unwrap())
            && !projected.message.contains("invalid task record"),
        "no path and no parse detail crosses: {}",
        projected.message
    );
    // And at the serialization boundary the id is actually on the wire
    // shape the client decodes.
    let wire = serde_json::to_value(&projected).unwrap();
    assert_eq!(wire["data"]["taskId"], json!("task-bbb"));

    // An error without a bound task id keeps the plain template.
    let plain = project_error(RpcError::kernel("some local detail /tmp/secret"));
    assert_eq!(plain.message, "the operation failed");
    assert!(plain.data.as_ref().unwrap().task_id.is_none());
    assert!(!plain.message.contains("/tmp/secret"));

    // The window scan reports the same damage (unbound — it does not
    // read by requested id); a batch avoiding it answers.
    let scan_error = crate::app_server::handlers::workers::scan_window_rows(
        &membership(&context, &hub),
        50,
        true,
    )
    .expect_err("the window scan reports the same damage");
    assert!(scan_error.data.as_ref().unwrap().task_id.is_none());
    let rows = batch(&["task-aaa"]).expect("other rows answer");
    assert_eq!(row_ids(&rows), vec!["task-aaa"]);

    // The invalid-id regression at the setter: a non-conforming id —
    // uppercase, separators, shell metacharacters, a 65-character
    // overrun — is never bound, so it can never leave the daemon.
    for invalid in [
        "Task-BBB",
        "task bbb",
        "task/bbb",
        "task;rm -rf",
        "",
        &"x".repeat(65),
    ] {
        let error = RpcError::kernel("read failed").with_task_id(invalid);
        assert!(
            error.data.as_ref().unwrap().task_id.is_none(),
            "a non-conforming id {invalid:?} is never bound"
        );
    }
    let valid = RpcError::kernel("read failed").with_task_id("task-bbb");
    assert_eq!(
        valid.data.as_ref().unwrap().task_id.as_deref(),
        Some("task-bbb")
    );

    // And even if `data.taskId` were populated out of band, the
    // projection itself filters it: the invalid id is in NEITHER the
    // outbound message nor the structured field.
    let mut forged = RpcError::kernel("read failed");
    forged.data.as_mut().unwrap().task_id = Some("Task/Bad".into());
    let projected = project_error(forged);
    assert!(
        projected.data.as_ref().unwrap().task_id.is_none(),
        "an invalid out-of-band id never reaches the wire structured field"
    );
    assert_eq!(projected.message, "the operation failed");
    assert!(
        !projected.message.contains("Task/Bad"),
        "an invalid id never enters the outbound message"
    );
}

/// §8.4 review item 2: rows are LIGHT — the prompt preview is the
/// user's verbatim beginning bounded in characters (multibyte-proof),
/// terminal rows carry the result summary or the terminal error
/// preview, never a `WorkResult` object or path-bearing detail. The
/// daemon-generated launch failure (a REAL `finish` of a claim that
/// could not create the files directory) keeps its readable reason
/// locally, paths included. The scratch root itself has SPACES AND
/// PUNCTUATION — the exact shape the token-guessing redaction leaked:
/// a space cut the path before its end, leaving real directory
/// fragments on the phone.
///
/// The FINAL row is built once for its audience (`convert::worker_row`
/// with the remote flag): the remote error preview is not the original
/// text minus guessed tokens but the deterministic display
/// classification — the known directory failure collapses to its fixed
/// operation reason, so NOTHING of the path (no matter how spaces or
/// punctuation shape it) can cross; the user-facing result summary
/// passes through verbatim, intentional paths and all, exactly like
/// the full `worker/list` already sent it. Pending rows carry no result
/// at all.
#[test]
fn previews_bounded_and_remote_classification_is_error_only() {
    let scratch = Scratch::new("previews (with spaces), and 'punct'");
    let owner = uuid::Uuid::new_v4().to_string();
    let mut context = scratch.context(&owner);
    let hub = EventHub::new();
    // The regression repro needs the SPACE-bearing scratch root inside
    // the real error text — proven below, asserted per character.
    assert!(scratch.root.to_str().unwrap().contains(' '));
    assert!(scratch.root.to_str().unwrap().contains(','));

    // A prompt whose 160th character boundary would split UTF-8 if cut
    // by bytes: 159 ASCII chars then 汉 (3 bytes each).
    let ascii: String = std::iter::repeat_n('a', 159).collect();
    let prompt = format!("{ascii}{}", "汉".repeat(40));
    let store =
        WorkTaskStore::open(&scratch.paths, scratch.project.clone(), Some(owner.clone())).unwrap();
    let request = task_request(&scratch, "task-long", &prompt);
    let worker_session = request.session.target_id();
    store.create_pending(&request).unwrap();
    let guard = store
        .claim(
            "task-long",
            "run-window-test",
            store.try_lock_session(worker_session).unwrap(),
        )
        .unwrap();
    // The terminal summary deliberately names a path the user asked
    // about — it must survive everywhere.
    let summary = format!(
        "done · see /users/dev/design/spec.md · {}",
        "结".repeat(200)
    );
    guard
        .finish(&Ok(WorkResult {
            task_id: "task-long".into(),
            status: WorkStatus::Completed,
            summary: summary.clone(),
            session_id: worker_session,
            usage: None,
            changed_files: Some(vec![std::path::PathBuf::from("/secret/internal/path.rs")]),
            tests: None,
            remaining_issues: vec!["leftover".into()],
            worktree_path: Some(std::path::PathBuf::from("/secret/worktree")),
        }))
        .await_in_test();
    record_calls(&mut context, &["task-long"]);

    // A REAL daemon-generated failure: the worker files directory
    // cannot be created, so the launch configuration error embeds the
    // daemon's private absolute path — with this scratch's spaces and
    // punctuation, the review's exact repro shape. One request object
    // throughout — the claim's session guard must match the record's
    // own target session.
    {
        let files = scratch.paths.files_dir(&scratch.project);
        std::fs::create_dir_all(files.parent().unwrap()).ok();
        std::fs::write(&files, b"regular file").unwrap();
        let create_error = std::fs::create_dir_all(&files).unwrap_err();
        let reason = format!(
            "cannot create worker files directory {}; worker was not started: {create_error}",
            files.display()
        );
        let request = task_request(&scratch, "task-fail", "p");
        store.create_pending(&request).unwrap();
        let lock = store.try_lock_session(request.session.target_id()).unwrap();
        let guard = store.claim("task-fail", "run-window-test", lock).unwrap();
        guard
            .finish(&Err(crate::worker::WorkAgentError::Configuration(reason)))
            .await_in_test();
    }
    record_calls(&mut context, &["task-fail"]);

    create_task(&scratch, "task-pend", Some(&owner));
    record_calls(&mut context, &["task-pend"]);

    let batch = |remote: bool| {
        crate::app_server::handlers::workers::targeted_rows(
            &membership(&context, &hub),
            &[
                "task-long".to_owned(),
                "task-fail".to_owned(),
                "task-pend".to_owned(),
            ],
            remote,
        )
        .expect("the batch answers")
    };
    let local = batch(false);
    let remote = batch(true);
    assert_eq!(local.len(), 3);

    // Keys pinned: only the light fields exist — no prompt/result
    // object/candidate anywhere.
    let keys: Vec<String> = serde_json::to_value(&local[0])
        .unwrap()
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(
        keys,
        [
            "createdAtMs",
            "profile",
            "promptPreview",
            "result",
            "status",
            "taskId",
            "updatedAtMs"
        ]
        .iter()
        .map(|k| k.to_string())
        .collect::<Vec<_>>(),
        "the row carries only the light fields"
    );

    // The prompt preview is the verbatim beginning, bounded in
    // characters — the independent literal expectation proves the cut
    // never splits UTF-8.
    let preview_text = &local[0].prompt_preview;
    assert_eq!(
        *preview_text,
        format!("{ascii}汉"),
        "160 characters, cut on the boundary"
    );
    assert_eq!(preview_text.len(), 162, "160 characters, 162 bytes");
    assert!(prompt.starts_with(preview_text.as_str()));
    // The summary preview keeps the user-facing path and is bounded —
    // in BOTH audiences: a result summary is the worker's own report,
    // never display-classified.
    let summary_preview = local[0].result.as_deref().unwrap();
    assert_eq!(summary_preview.chars().count(), 160);
    assert!(summary_preview.starts_with("done · see /users/dev/design/spec.md"));
    assert_eq!(
        remote[0].result.as_deref(),
        Some(summary_preview),
        "the user-facing summary passes through verbatim, intentional paths and all"
    );
    assert!(
        remote[0]
            .result
            .as_deref()
            .unwrap()
            .contains("/users/dev/design/spec.md"),
        "the summary keeps its intentional path even for the phone"
    );

    // The daemon failure: locally the full readable reason, path
    // included — the diagnostic is never censored for the operator.
    let failure_preview = local[1].result.as_deref().unwrap();
    assert!(
        failure_preview.starts_with("cannot create worker files directory"),
        "the readable reason survives locally: {failure_preview}"
    );
    // The preview is bounded at 160 characters: what follows the
    // fixed prefix is a verbatim PREFIX of the daemon's files
    // directory — truncated inside the path rather than cut away, the
    // operator's diagnosis intact up to the bound.
    let files_dir = scratch.paths.files_dir(&scratch.project);
    let files_text = files_dir.to_str().unwrap().to_owned();
    let after_prefix = failure_preview
        .strip_prefix("cannot create worker files directory ")
        .expect("the failure preview leads with the fixed operation text");
    assert!(
        files_text.starts_with(after_prefix),
        "the preview is the verbatim beginning of the real daemon path: {after_prefix}"
    );
    assert!(
        after_prefix.chars().count() > 60,
        "a substantial piece of the path is present, not a token or nothing: {} chars",
        after_prefix.chars().count()
    );

    // The remote row of the same record, built once for its audience:
    // the fixed operation reason — and the regression proof: the
    // scratch root has SPACES AND PUNCTUATION, yet NOTHING of it (or
    // any fragment the old token scanner would have left behind)
    // crosses, because the preview is not the original text at all.
    let redacted = remote[1].result.as_deref().unwrap();
    assert_eq!(
        redacted, "cannot create worker files directory; worker was not started",
        "the known directory failure collapses to its fixed operation reason"
    );
    let root = scratch.root.to_str().unwrap();
    assert!(!redacted.contains(root), "the full path never crosses");
    for fragment in ["(with spaces)", "'punct'", "ruagent-ww-previews"] {
        assert!(
            !redacted.contains(fragment),
            "no space/punctuation fragment of the path survives: {fragment} in {redacted}"
        );
    }

    // Pending carries no result at all.
    assert!(
        local[2].result.is_none(),
        "a pending task carries no result"
    );
    assert!(remote[2].result.is_none());
}

/// §8.4 review item 2, classification coverage: the deterministic
/// remote display classes of terminal error previews — every fixture a
/// real production write path or the record's own persisted shape.
///
/// - The exact user-readable stop note of `record_stop`
///   (`INTERRUPTED_STOP_NOTE`) passes verbatim — punctuation,
///   apostrophes and all: it is a fixed kernel string free of any
///   path/host detail, recognized exactly rather than scanned.
/// - A launch-preparation failure of the daemon's own family whose
///   head carries only the validated task id (the real
///   `mark_pending_failure` write of the claim-failure message shape
///   `tool/work_agent.rs` produces) keeps its operation reason and
///   drops the variable io/git detail after the colon.
/// - Short prose provably free of path/host detail (no `/` `\` `.`
///   `@` `:`) passes verbatim — a backend configuration error like
///   "Pi profile is missing" stays readable on the phone.
/// - A diagnostic embedding host or path detail (backend protocol
///   errors carry endpoint paths, io messages carry `host:port` or
///   absolute paths — shapes no token scanner can enumerate) is NEVER
///   reduced to fragments: the preview is the fixed trustworthy reason
///   plus the full-text entry, and the original's host/path pieces are
///   absent — verified byte for byte against the row.
#[test]
fn remote_classification_exact_notes_family_prose_and_fallback() {
    let scratch = Scratch::new("classify");
    let owner = uuid::Uuid::new_v4().to_string();
    let mut context = scratch.context(&owner);
    let hub = EventHub::new();
    let store =
        WorkTaskStore::open(&scratch.paths, scratch.project.clone(), Some(owner.clone())).unwrap();

    // 1. The interrupted stop notes — today's `record_stop` wording
    // AND the older-schema wording that ancestor records persisted
    // (schema 11 records are part of today's supported task records).
    // Both are fixed strings written into `last_error` in the record's
    // own persisted shape; `record_stop`'s proof machinery is not
    // constructible offline, so the fixture writes the constant
    // through the record file like the stop path itself does.
    create_task(&scratch, "task-stop", Some(&owner));
    edit_record(&scratch, "task-stop", |record| {
        record.status = crate::worker::task::WorkTaskStatus::Interrupted;
        record.last_error = Some(crate::worker::task::INTERRUPTED_STOP_NOTE.to_owned());
    });
    record_calls(&mut context, &["task-stop"]);
    create_task(&scratch, "task-legacy", Some(&owner));
    edit_record(&scratch, "task-legacy", |record| {
        record.status = crate::worker::task::WorkTaskStatus::Interrupted;
        record.last_error = Some(crate::worker::task::INTERRUPTED_STOP_NOTE_LEGACY.to_owned());
    });
    record_calls(&mut context, &["task-legacy"]);

    // 1b. The Pi binding-mismatch configuration note — the exact fixed
    // string `pi_worker` produces and `finish` writes verbatim, through
    // the real claim/finish path.
    {
        let request = task_request(&scratch, "task-binding", "p");
        store.create_pending(&request).unwrap();
        let lock = store.try_lock_session(request.session.target_id()).unwrap();
        let guard = store
            .claim("task-binding", "run-window-test", lock)
            .unwrap();
        guard
            .finish(&Err(crate::worker::WorkAgentError::Configuration(
                crate::worker::backend::pi::PI_BINDING_MISMATCH_NOTE.into(),
            )))
            .await_in_test();
    }
    record_calls(&mut context, &["task-binding"]);

    // 2. The claim-failure family, written by the real
    // `mark_pending_failure` with the exact message shape
    // `tool/work_agent.rs` produces for it.
    create_task(&scratch, "task-claim", Some(&owner));
    store
        .mark_pending_failure(
            "task-claim",
            "failed to claim task task-claim; worker was not started: lock busy (os error 35) at /private/var/folders/x y/lock",
        )
        .unwrap();
    record_calls(&mut context, &["task-claim"]);

    // 3. Short path-free prose: a real backend configuration failure.
    {
        let request = task_request(&scratch, "task-prose", "p");
        store.create_pending(&request).unwrap();
        let lock = store.try_lock_session(request.session.target_id()).unwrap();
        let guard = store.claim("task-prose", "run-window-test", lock).unwrap();
        guard
            .finish(&Err(crate::worker::WorkAgentError::Configuration(
                "Pi profile is missing".into(),
            )))
            .await_in_test();
    }
    record_calls(&mut context, &["task-prose"]);

    // 4. An arbitrary backend diagnostic carrying host AND path detail —
    // the shape no remote preview may ever fragment.
    {
        let request = task_request(&scratch, "task-arb", "p");
        store.create_pending(&request).unwrap();
        let lock = store.try_lock_session(request.session.target_id()).unwrap();
        let guard = store.claim("task-arb", "run-window-test", lock).unwrap();
        guard
            .finish(&Err(crate::worker::WorkAgentError::Protocol(
                "cannot reach api.internal.example.com:8443 while reading /var/run/private key/socket: connection refused"
                    .into(),
            )))
            .await_in_test();
    }
    record_calls(&mut context, &["task-arb"]);

    let batch = |remote: bool| {
        crate::app_server::handlers::workers::targeted_rows(
            &membership(&context, &hub),
            &[
                "task-stop".to_owned(),
                "task-legacy".to_owned(),
                "task-binding".to_owned(),
                "task-claim".to_owned(),
                "task-prose".to_owned(),
                "task-arb".to_owned(),
            ],
            remote,
        )
        .expect("the batch answers")
    };
    let local = batch(false);
    let remote = batch(true);

    // The stop notes pass verbatim — in both audiences, since they
    // are exactly the user-facing reasons today's supported task
    // records carry. (Previews are bounded at 160 characters after
    // classification.)
    let note_preview: String = crate::worker::task::INTERRUPTED_STOP_NOTE
        .chars()
        .take(160)
        .collect();
    assert_eq!(remote[0].result.as_deref(), Some(note_preview.as_str()));
    assert_eq!(local[0].result.as_deref(), Some(note_preview.as_str()));
    assert!(
        note_preview.starts_with("ruagent's stop check passed"),
        "punctuation and apostrophes are not stripped: {note_preview}"
    );
    // The legacy wording — semicolons, sentence periods and all —
    // passes byte for byte in BOTH audiences; it is the exact reason
    // persisted records carry, not a classification casualty.
    let legacy_preview: String = crate::worker::task::INTERRUPTED_STOP_NOTE_LEGACY
        .chars()
        .take(160)
        .collect();
    assert_eq!(remote[1].result.as_deref(), Some(legacy_preview.as_str()));
    assert_eq!(local[1].result.as_deref(), Some(legacy_preview.as_str()));
    assert!(
        legacy_preview.starts_with("Process cleanup confirmed after interruption;"),
        "the legacy note keeps its exact wording"
    );
    // The Pi binding note is the exact constant pi_worker produces —
    // verbatim in both audiences.
    assert_eq!(
        remote[2].result.as_deref(),
        Some(crate::worker::backend::pi::PI_BINDING_MISMATCH_NOTE)
    );
    assert_eq!(
        local[2].result.as_deref(),
        Some(crate::worker::backend::pi::PI_BINDING_MISMATCH_NOTE)
    );

    // The claim failure: locally the full diagnostic (lock path and os
    // detail included); remotely the operation reason only — the
    // validated task id head kept, the variable detail gone.
    assert!(
        local[3]
            .result
            .as_deref()
            .unwrap()
            .contains("/private/var/folders/x y/lock"),
        "the local operator keeps the lock path"
    );
    assert_eq!(
        remote[3].result.as_deref(),
        Some("failed to claim task task-claim; worker was not started"),
        "the family head — fixed text plus the validated task id — survives; the io detail does not"
    );
    assert!(!remote[3].result.as_deref().unwrap().contains("os error"));

    // Short path-free prose passes verbatim in both audiences.
    assert_eq!(remote[4].result.as_deref(), Some("Pi profile is missing"));
    assert_eq!(local[4].result.as_deref(), Some("Pi profile is missing"));

    // The arbitrary diagnostic: locally verbatim, remotely the fixed
    // trustworthy reason — and the byte-for-byte proof that no piece
    // of the original host or path crosses.
    assert!(
        local[5]
            .result
            .as_deref()
            .unwrap()
            .contains("api.internal.example.com"),
        "the local operator keeps the full diagnostic"
    );
    let fallback = remote[5].result.as_deref().unwrap();
    assert_eq!(
        fallback, "the worker run failed — open the task detail for the full error",
        "a trustworthy reason plus the full-text entry, never fragments"
    );
    for piece in [
        "api.internal.example.com",
        "8443",
        "/var/run",
        "private key",
    ] {
        assert!(
            !fallback.contains(piece),
            "no piece of the original diagnostic crosses: {piece} in {fallback}"
        );
    }
}

/// §8.4 / §6 line 114: `activityTruncated` is the production snapshot
/// conversion of the REAL truncation fact — exercised through the
/// production `projection::Snapshot::apply` (the same accumulation the
/// host runs) and `convert::snapshot` (the same conversion the attach
/// handler runs), all in memory. Over 64 KiB of streamed text truncates
/// and reports true; within budget reports false.
#[test]
fn snapshot_conversion_reports_real_activity_truncation() {
    let scratch = Scratch::new("snapshot");
    let mut projection = projection::Snapshot::default();
    let worker_event = |event: crate::worker::WorkerEvent| HostEvent::Worker(event);
    for (task_id, text) in [
        ("task-big", "x".repeat(70 * 1024)),
        ("task-small", "a short answer".to_owned()),
    ] {
        projection.apply(&worker_event(crate::worker::WorkerEvent::Queued {
            task_id: task_id.into(),
            delegation_prompt: "p".into(),
            resumed_from: None,
        }));
        projection.apply(&worker_event(crate::worker::WorkerEvent::ActivityDelta {
            task_id: task_id.into(),
            text,
        }));
    }
    let metadata = crate::session::SessionMetadata {
        schema_version: 1,
        id: uuid::Uuid::new_v4().to_string(),
        project_id: scratch.project.key.clone(),
        status: crate::session::SessionStatus::Active,
        created_at: "2026-01-01T00:00:00.000Z".into(),
        updated_at: "2026-01-01T00:00:00.000Z".into(),
        title: "t".into(),
        model: "local/first".into(),
        git_root: scratch.project.root.to_string_lossy().into_owned(),
        is_git: false,
        last_cwd: scratch.project.root.to_string_lossy().into_owned(),
        lock_token: None,
        tags: vec![],
        parent_id: None,
        imported_from_session_id: None,
        checkout: None,
    };
    let model = crate::config::ModelIdentity {
        provider_id: "local".into(),
        model_id: "first".into(),
        api: crate::config::ApiProtocol::Responses,
        effort: None,
    };
    let wire = crate::app_server::convert::snapshot(
        crate::app_server::convert::SnapshotSource {
            metadata: &metadata,
            project: &scratch.project,
            run_id: "run-test",
            trace_file: "trace.jsonl",
            fallback_model: &model,
            epoch: uuid::Uuid::new_v4(),
            seq: 1,
        },
        &projection,
    );
    let worker = |task_id: &str| {
        wire.workers
            .iter()
            .find(|worker| worker.task_id == task_id)
            .unwrap_or_else(|| panic!("{task_id} in the snapshot"))
    };
    let big = worker("task-big");
    assert!(
        big.activity_truncated,
        "the 64 KiB bound was applied by the real WorkerActivity — the snapshot must say so"
    );
    let bytes: usize = big
        .activity
        .iter()
        .map(|entry| match entry {
            crate::protocol::WorkerActivityEntry::Text { text } => text.len(),
            _ => 0,
        })
        .sum();
    assert!(
        bytes <= 64 * 1024,
        "the visible entries respect the byte budget: {bytes}"
    );
    assert!(
        !worker("task-small").activity_truncated,
        "within budget nothing is claimed dropped"
    );
    // The wire serialization carries the field under its camelCase name.
    let value = serde_json::to_value(&wire).unwrap();
    let big_json = value["workers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|worker| worker["taskId"] == "task-big")
        .unwrap();
    assert_eq!(big_json["activityTruncated"], json!(true));
}

// `finish` is async only because worktree candidate capture can be;
// CurrentDirectory tasks complete synchronously inside it. Tests drive
// it through a minimal one-shot blocker instead of a runtime — pure
// in-test scheduling of an already-ready future, no background work.
use std::future::Future;
fn block_in_place<F: Future>(future: F) -> F::Output {
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake};
    struct Noop;
    impl Wake for Noop {
        fn wake(self: Arc<Self>) {}
    }
    let waker = std::task::Waker::from(Arc::new(Noop));
    let mut context = Context::from_waker(&waker);
    let mut pinned = Box::pin(future);
    loop {
        match pinned.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => panic!("a CurrentDirectory finish never pends"),
        }
    }
}

trait AwaitInTest: Future + Sized {
    fn await_in_test(self) -> Self::Output {
        block_in_place(self)
    }
}
impl<F: Future + Sized> AwaitInTest for F {}
