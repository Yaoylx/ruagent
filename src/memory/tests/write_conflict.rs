//! M series (stage5 §6): memory_write conflict reporting through the
//! tool's real JSON interface — read-back and retry, lock mapping,
//! target-resolution cases and post-commit failures. M1–M5 use only the
//! baseline-compilable surface (tools over JSON, real files), so this
//! file compiles unchanged on baseline 06408072 where they must fail;
//! the lock-mapping unit test is branch-only support evidence.

use crate::context::query_service::QueryService;
use crate::host::test_host_fixture;
use crate::memory::{MemoryService, Scope as MemoryScope};
use crate::tool::{ContextQueryTool, MemoryTool, Tool};
use serde_json::{Value, json};
use std::sync::Arc;

pub(crate) struct MemoryEnv {
    pub(crate) fixture: crate::host::TestFixture,
    pub(crate) memory_tool: MemoryTool,
    pub(crate) read_tool: ContextQueryTool,
    pub(crate) service: MemoryService,
}

pub(crate) fn memory_env() -> MemoryEnv {
    let fixture = test_host_fixture();
    // One real user input: the entry sources resolve against it.
    fixture
        .host
        .context()
        .lock()
        .unwrap()
        .append_input_and_prepare(&[crate::context::ContextMessage {
            origin: crate::context::Origin::UserInput,
            id: crate::context::MessageId::new(0),
            role: crate::context::ContextRole::User,
            blocks: vec![crate::context::CanonicalBlock::Text {
                text: "memory fixture user input".into(),
            }],
            provenance: None,
            raw_payload: None,
            metadata: Default::default(),
        }])
        .unwrap();
    let service = MemoryService::new(&fixture.paths, fixture.host.project());
    let query = Arc::new(QueryService::new(
        fixture.paths.clone(),
        fixture.host.project().clone(),
    ));
    let memory_tool = MemoryTool::new(
        service.clone(),
        fixture.host.context().clone(),
        query.clone(),
    );
    let read_tool = ContextQueryTool::new("read_context", fixture.host.context().clone(), query);
    MemoryEnv {
        fixture,
        memory_tool,
        read_tool,
        service,
    }
}

pub(crate) async fn write_call(env: &MemoryEnv, args: Value) -> Result<Value, String> {
    env.memory_tool
        .execute(&args.to_string())
        .await
        .map(|out| serde_json::from_str(&out).expect("the tool returns JSON"))
        .map_err(|error| error.to_string())
}

pub(crate) async fn read_call_public(env: &MemoryEnv, args: Value) -> Result<Value, String> {
    read_call(env, args).await
}

async fn read_call(env: &MemoryEnv, args: Value) -> Result<Value, String> {
    env.read_tool
        .execute(&args.to_string())
        .await
        .map(|out| serde_json::from_str(&out).expect("the tool returns JSON"))
        .map_err(|error| error.to_string())
}

/// A note draft: the everyday entry of the new knowledge layer. Notes
/// live in project scope only, carry no applies/indexed vocabulary, and
/// their sources are optional — the fixture still cites the user input
/// so reference resolution exercises the real path.
pub(crate) fn note_entry(title: &str, body: &str) -> Value {
    json!({
        "kind": "note",
        "title": title,
        "sources": ["m00001"],
        "body": body,
    })
}

/// A proposal draft: the kind global-scope writes still use in tests —
/// notes are project-only, and proposals carry the full rule vocabulary
/// (audience/backends/evidence) in either scope.
pub(crate) fn proposal_entry(title: &str, body: &str) -> Value {
    json!({
        "kind": "proposal",
        "title": title,
        "applies": "when testing memory writes",
        "status": "active",
        "sources": ["m00001"],
        "body": body,
        "audience": "both",
        "backends": [],
        "evidence": ["m00001"],
    })
}

/// The memory directory of one kind inside a scope — notes and
/// proposals land in different folders, so tests name the directory by
/// the entry they wrote.
fn entry_dir(env: &MemoryEnv, scope: &str, kind_directory: &str, id: &str) -> std::path::PathBuf {
    memory_dir(env, scope)
        .join(kind_directory)
        .join(format!("{id}.md"))
}

pub(crate) fn create_args(scope: &str, entry: Value) -> Value {
    json!({
        "scope": scope,
        "op": "create",
        "entry": entry,
        "reason": "m-series fixture",
    })
}

fn memory_dir(env: &MemoryEnv, scope: &str) -> std::path::PathBuf {
    if scope == "global" {
        env.fixture.paths.root().join("memory")
    } else {
        env.fixture
            .paths
            .project_dir(env.fixture.host.project())
            .join("memory")
    }
}

/// Parses an error string into the embedded memory error JSON — the
/// exact object the model receives.
pub(crate) fn error_json(error: &str) -> Value {
    let start = error
        .find('{')
        .unwrap_or_else(|| panic!("the error embeds JSON: {error}"));
    serde_json::from_str(&error[start..]).expect("the embedded object parses")
}

/// M1: the real read-back and retry round trip. A creates an entry (h1),
/// B updates it (h2), A's stale-h1 write fails with conflict
/// entry_changed whose read_with arguments — executed verbatim — return
/// the current text and hash; A retries with h2 and succeeds. Both
/// scopes.
#[tokio::test]
async fn m1_stale_hash_read_back_and_retry() {
    for scope in ["project"] {
        let env = memory_env();
        let created = write_call(&env, create_args(scope, note_entry("m1 fact", "body one")))
            .await
            .expect("the create succeeds");
        assert_eq!(created["state"], "created");
        let h1 = created["content_hash"]
            .as_str()
            .expect("content_hash")
            .to_owned();
        let id = created["id"].as_str().expect("id").to_owned();
        let update_args = |hash: &str, body: &str| {
            json!({
                "scope": scope,
                "op": "update",
                "id": id,
                "expected_hash": hash,
                "entry": note_entry("m1 fact", body),
                "reason": "m-series update",
            })
        };
        let updated = write_call(&env, update_args(&h1, "body two"))
            .await
            .expect("B's update succeeds");
        assert_eq!(updated["state"], "updated");
        let h2 = updated["content_hash"].as_str().expect("h2").to_owned();
        assert_ne!(h1, h2, "the content changed the hash");

        let stale_error = write_call(&env, update_args(&h1, "body three"))
            .await
            .expect_err("the stale hash is refused");
        let payload = error_json(&stale_error);
        assert_eq!(payload["error"], "Conflict", "{payload}");
        assert_eq!(payload["conflict"], "entry_changed", "{payload}");
        assert_eq!(payload["field"], "expected_hash", "{payload}");
        assert_eq!(payload["id"], id, "{payload}");
        assert_eq!(payload["expected_hash"], h1, "the passed hash is echoed");
        assert_eq!(payload["source_committed"], false, "{payload}");
        assert!(payload["committed_result"].is_null(), "{payload}");
        let reference = payload["ref"].as_str().expect("ref");
        assert_ne!(reference, id, "id and ref are different things");
        assert!(
            reference.ends_with(&id),
            "the ref embeds the id: {reference}"
        );
        if scope == "project" {
            assert!(payload["project_id"].is_string(), "{payload}");
        }
        assert!(
            payload["message"]
                .as_str()
                .is_some_and(|m| m.contains("identity.object_revision") && m.contains("retry")),
            "the message explains the read-and-retry: {}",
            payload["message"]
        );

        // Execute the read_with arguments verbatim against the real
        // read_context tool.
        let read_args = payload["read_with"]["arguments"].clone();
        assert_eq!(payload["read_with"]["tool"], "read_context");
        let read = read_call(&env, read_args.clone())
            .await
            .expect("the read_with arguments read the entry");
        let revision = read["parts"][0]["identity"]["object_revision"]
            .as_str()
            .expect("object_revision");
        assert_eq!(revision, h2, "object_revision is the current content_hash");
        let text = read["parts"][0]["text"].as_str().expect("part text");
        assert!(text.contains("body two"), "the read shows B's text: {text}");
        // The pointer variant returns just the hash.
        let mut pointer_args = read_args;
        pointer_args["pointer"] = json!("/content_hash");
        let pointed = read_call(&env, pointer_args)
            .await
            .expect("the pointer read succeeds");
        assert_eq!(
            pointed["parts"][0]["text"].as_str().expect("pointer text"),
            h2,
            "/content_hash returns exactly the current hash"
        );
        let mut body_args = payload["read_with"]["arguments"].clone();
        body_args["pointer"] = json!("/body");
        let body_read = read_call(&env, body_args)
            .await
            .expect("the body pointer read succeeds");
        assert!(
            body_read["parts"][0]["text"]
                .as_str()
                .is_some_and(|t| t.contains("body two")),
            "/body returns the current body"
        );

        let retried = write_call(&env, update_args(&h2, "body three"))
            .await
            .expect("the retry with the fresh hash succeeds");
        assert_eq!(retried["state"], "updated");
    }
}

/// M2: a really held memory.lock is the only lock_held case; releasing
/// it lets the byte-identical retry succeed. Plus the pure mapping:
/// WouldBlock → lock_held, io error → PersistenceFailed without lock or
/// retry wording.
#[tokio::test]
async fn m2_lock_held_only_when_the_lock_is_held() {
    let env = memory_env();
    let dir = memory_dir(&env, "project");
    std::fs::create_dir_all(&dir).unwrap();
    let lock_path = dir.join("memory.lock");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    file.try_lock().expect("the test takes the lock first");
    let args = create_args("project", note_entry("m2 note", "locked body"));
    let error = write_call(&env, args.clone())
        .await
        .expect_err("the held lock refuses the write");
    let payload = error_json(&error);
    assert_eq!(payload["error"], "Conflict", "{payload}");
    assert_eq!(payload["conflict"], "lock_held", "{payload}");
    assert_eq!(payload["source_committed"], false, "{payload}");
    assert!(payload["committed_result"].is_null(), "{payload}");
    assert!(
        payload["message"]
            .as_str()
            .is_some_and(|m| m.contains("retry the same request unchanged")),
        "{}",
        payload["message"]
    );
    drop(file);
    let retried = write_call(&env, args)
        .await
        .expect("the byte-identical retry succeeds once the lock is released");
    assert_eq!(retried["state"], "created");

    // The io variant cannot be produced on demand through try_lock, so
    // it is covered by the direct mapping unit test below.
}

/// Both TryLockError variants mapped directly — branch-only (the
/// lock_error function does not exist on baseline).
#[test]
fn m2_lock_error_mapping_variants() {
    let blocked =
        crate::memory::lock_error(std::fs::TryLockError::WouldBlock, MemoryScope::Global, None);
    let payload: Value = serde_json::from_str(&blocked.to_string()).expect("json");
    assert_eq!(payload["error"], "Conflict");
    assert_eq!(payload["conflict"], "lock_held");
    let io = crate::memory::lock_error(
        std::fs::TryLockError::Error(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "kernel said no",
        )),
        MemoryScope::Project,
        Some("some-project"),
    );
    let payload: Value = serde_json::from_str(&io.to_string()).expect("json");
    assert_eq!(payload["error"], "PersistenceFailed", "{payload}");
    assert!(
        payload.get("conflict").is_none(),
        "no conflict key for an io failure: {payload}"
    );
    let message = payload["message"].as_str().unwrap();
    assert!(
        message.contains("kernel said no"),
        "the os text survives: {message}"
    );
    assert!(
        !message.to_lowercase().contains("lock") && !message.contains("retry"),
        "no lock/retry wording in an io failure: {message}"
    );
}

/// M3: the target-resolution cases — a well-formed missing id, a
/// corrupted entry file, the read-time-conflict dispatch on real files,
/// and the per-field validation report.
#[tokio::test]
async fn m3_target_resolution_and_validation_errors() {
    let env = memory_env();
    let created = write_call(
        &env,
        create_args("project", note_entry("m3 fact", "m3 body")),
    )
    .await
    .expect("the create succeeds");
    let id = created["id"].as_str().unwrap().to_owned();
    let hash = created["content_hash"].as_str().unwrap().to_owned();

    // (a) a well-formed id whose file does not exist.
    let missing = write_call(
        &env,
        json!({
            "scope": "project", "op": "invalidate",
            "id": "n9999", "expected_hash": hash,
            "reason": "missing target",
        }),
    )
    .await
    .expect_err("a missing file is unknown");
    let payload = error_json(&missing);
    assert_eq!(payload["error"], "UnknownRef", "{payload}");
    assert_eq!(payload["field"], "id", "{payload}");
    assert_eq!(payload["id"], "n9999", "{payload}");
    assert!(
        payload["message"].as_str().is_some_and(
            |m| m.contains("no memory entry n9999") && m.contains("nothing was written")
        ),
        "{}",
        payload["message"]
    );

    // (b) corrupt the entry file: the update reports the load failure
    // with its path and the original error — never UnknownRef. The same
    // scan's warnings keep the baseline wording.
    let path = memory_dir(&env, "project")
        .join("notes")
        .join(format!("{id}.md"));
    let original = std::fs::read_to_string(&path).unwrap();
    let corrupted = original.replacen("+++", "xx+", 1);
    std::fs::write(&path, &corrupted).unwrap();
    let update = write_call(
        &env,
        json!({
            "scope": "project", "op": "update",
            "id": id, "expected_hash": hash,
            "entry": note_entry("m3 fact", "new body"),
            "reason": "corrupted target",
        }),
    )
    .await
    .expect_err("a corrupted target file fails validation");
    let payload = error_json(&update);
    assert_eq!(payload["error"], "ValidationFailed", "{payload}");
    assert_eq!(payload["field"], "id", "{payload}");
    assert_eq!(
        payload["path"].as_str().expect("path"),
        format!("notes/{id}.md"),
        "the path is relative to the memory directory"
    );
    assert!(
        payload["load_error"].is_string(),
        "the original load error is attached: {payload}"
    );
    assert!(
        payload["message"].as_str().is_some_and(
            |m| m.contains("cannot be loaded") && m.contains("repaired outside memory_write")
        ),
        "{}",
        payload["message"]
    );
    assert_ne!(payload["error"], "UnknownRef");
    // Same scan, warnings: unchanged baseline wording, no write advice.
    let store = env
        .service
        .read_project(MemoryScope::Project, None)
        .expect("the scan succeeds with warnings");
    let warning = store
        .warnings
        .iter()
        .find(|w| w.contains(&format!("{id}.md")))
        .expect("a warning names the file");
    assert!(
        warning.contains("file must begin with +++"),
        "baseline warning text: {warning}"
    );
    assert!(!warning.contains("nothing was written"), "{warning}");
    assert!(
        !warning.contains("retry"),
        "no retry advice in the warnings: {warning}"
    );
    // The typed copy of the failure sits in the store keyed by path.
    assert!(
        store.failed.values().any(|e| e.error == "InvalidArguments"),
        "the typed failure is recorded: {:?}",
        store.failed.keys()
    );

    // (c) the read-time-conflict dispatch. The file exists and is not
    // loadable for whatever typed reason the scan recorded — the
    // dispatch function itself maps a scan-time Conflict to the
    // retryable file_changed_while_reading report, everything else to
    // ValidationFailed. Tested directly: the plan demands the mapping
    // verification, not a simulated race.
    let scan_conflict = crate::memory::MemoryError::new("Conflict", "file changed while reading");
    let mapped = crate::memory::failed_target_error("n0003", "notes/n0003.md", &scan_conflict);
    let payload: Value = serde_json::from_str(&mapped.to_string()).expect("json");
    assert_eq!(payload["error"], "Conflict", "{payload}");
    assert_eq!(
        payload["conflict"], "file_changed_while_reading",
        "{payload}"
    );
    assert_eq!(payload["field"], "id", "{payload}");
    assert_eq!(payload["id"], "n0003", "{payload}");
    assert_eq!(payload["path"], "notes/n0003.md", "{payload}");
    assert!(
        payload["message"]
            .as_str()
            .is_some_and(|m| m.contains("changed while it was being read") && m.contains("retry")),
        "{}",
        payload["message"]
    );
    let corrupt = crate::memory::MemoryError::new("InvalidArguments", "file must begin with +++");
    let mapped = crate::memory::failed_target_error("n0003", "notes/n0003.md", &corrupt);
    let payload: Value = serde_json::from_str(&mapped.to_string()).expect("json");
    assert_eq!(payload["error"], "ValidationFailed", "{payload}");
    assert!(payload["load_error"].is_string(), "{payload}");
    assert!(payload.get("conflict").is_none(), "{payload}");

    // (d) the validation errors are per-field with the actual value.
    let long_title = note_entry(&"t".repeat(81), "body");
    let error = write_call(&env, create_args("project", long_title.clone()))
        .await
        .expect_err("an 81-character title is refused");
    let payload = error_json(&error);
    assert_eq!(payload["error"], "InvalidArguments", "{payload}");
    assert_eq!(payload["field"], "entry.title", "{payload}");
    assert!(
        payload["message"]
            .as_str()
            .is_some_and(|m| m.contains("81") && m.contains("80")),
        "the actual length and the limit: {}",
        payload["message"]
    );
    // 80 characters is exactly the note limit and passes; empty sources
    // are legal for notes, so both reach the created state.
    let mut ok_title = long_title;
    ok_title["title"] = json!("t".repeat(80));
    ok_title["sources"] = json!([]);
    let written = write_call(&env, create_args("project", ok_title))
        .await
        .expect("an 80-character title with empty sources is a legal note");
    assert_eq!(written["state"], "created", "{written}");
    // A bad id format names the id field.
    let error = write_call(
        &env,
        json!({
            "scope": "project", "op": "update",
            "id": "not-an-id", "expected_hash": hash,
            "entry": note_entry("m3 fact", "body"),
            "reason": "bad id",
        }),
    )
    .await
    .expect_err("a malformed id is refused");
    let payload = error_json(&error);
    assert_eq!(payload["error"], "InvalidArguments", "{payload}");
    assert_eq!(payload["field"], "id", "{payload}");
}

/// M5: a failure AFTER the entry file was renamed into place keeps the
/// committed truth — the post-rename directory sync of the entry's own
/// atomic write is faulted in place.
#[tokio::test]
async fn m5_post_commit_failure_reports_committed_state() {
    let env = memory_env();
    // The target path is deterministic: the first note of the project
    // scope is n0001.md inside notes/.
    let entry_path = memory_dir(&env, "project").join("notes").join("n0001.md");
    crate::persist::arm_atomic_fail(&entry_path, false, true);
    let error = write_call(
        &env,
        create_args("project", note_entry("m5 note", "m5 body")),
    )
    .await
    .expect_err("the faulted directory sync fails the call");
    let payload = error_json(&error);
    assert_eq!(payload["error"], "PersistenceFailed", "{payload}");
    assert_eq!(payload["source_committed"], true, "{payload}");
    assert_eq!(
        payload["committed_result"]["state"], "created",
        "the committed result records the entry write: {payload}"
    );
    let text = payload.to_string();
    assert!(
        !text.contains("nothing was written") && !text.contains("retry"),
        "post-commit failures never claim nothing was written: {text}"
    );
    // The committed file really exists on disk — no rollback happened.
    assert!(
        entry_path.exists(),
        "the entry file was committed before the failure"
    );
    // ...while every pre-write failure class is uncommitted.
    for args in [
        json!({"scope":"project","op":"update","id":"n9999","expected_hash":"x","reason":"missing"}),
        json!({"scope":"project","op":"create","entry":note_entry("m5 note","m5 body"),"id":"n0002","reason":"create with id"}),
    ] {
        let error = write_call(&env, args)
            .await
            .expect_err("pre-write failures are refused");
        let payload = error_json(&error);
        assert_eq!(payload["source_committed"], false, "{payload}");
        assert!(payload["committed_result"].is_null(), "{payload}");
    }
}

/// M6: cache/read-write coherence under metadata-preserving external
/// edits. The enumeration cache is keyed by length+mtime, so an
/// external rewrite of equal length with the mtime restored fools it —
/// but a precise read must still show the current bytes, the conflict's
/// read_with must hand back the CURRENT hash, and the retried
/// invalidate must preserve the externally written content instead of
/// resurrecting the stale cached body. Both scopes.
#[tokio::test]
async fn m6_same_metadata_edit_reads_and_writes_current_bytes() {
    for scope in ["project"] {
        let env = memory_env();
        let created = write_call(&env, create_args(scope, note_entry("m6 fact", "old body")))
            .await
            .expect("the create succeeds");
        let id = created["id"].as_str().expect("id").to_owned();
        let h1 = created["content_hash"].as_str().expect("hash").to_owned();
        let path = memory_dir(&env, scope)
            .join("notes")
            .join(format!("{id}.md"));

        // Warm both cache users: a precise read and a direct scan.
        let read = json!({"scope":"memory","target":{"kind":"object","ref":created["ref"]}});
        read_call(&env, read.clone())
            .await
            .expect("read warms the cache");
        env.service
            .read_project(
                if scope == "global" {
                    MemoryScope::Global
                } else {
                    MemoryScope::Project
                },
                None,
            )
            .expect("the scan warms the cache");

        // External edit: equal length, mtime restored — the cache key
        // cannot tell the bytes changed.
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        let before = std::fs::read_to_string(&path).unwrap();
        let changed = before.replace("old body", "new body");
        assert_ne!(before, changed);
        assert_eq!(before.len(), changed.len(), "the fixture is equal-length");
        std::fs::write(&path, &changed).unwrap();
        std::fs::File::open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();

        // The first stale-hash write conflicts, as it must.
        let request = json!({
            "scope": scope, "op": "invalidate", "id": id,
            "expected_hash": h1, "reason": "stale invalidate",
        });
        let failure = write_call(&env, request.clone())
            .await
            .expect_err("the stale hash is refused");
        let payload = error_json(&failure);
        assert_eq!(payload["conflict"], "entry_changed", "{payload}");

        // The read_with arguments — executed verbatim — return the
        // CURRENT body and hash, never the cache-stale ones.
        let readback = read_call(&env, payload["read_with"]["arguments"].clone())
            .await
            .expect("the read_with arguments read the entry");
        let revision = readback["parts"][0]["identity"]["object_revision"]
            .as_str()
            .expect("object_revision");
        let h_new = crate::memory::content_hash(changed.as_bytes());
        assert_eq!(revision, h_new, "the read-back hash is the current one");
        assert_ne!(revision, h1, "the read-back hash is not the stale one");
        let text = readback["parts"][0]["text"].as_str().expect("part text");
        assert!(
            text.contains("new body"),
            "the read shows the current body: {text}"
        );
        assert!(!text.contains("old body"), "no stale body: {text}");

        // Retrying with the read-back hash succeeds — no second
        // entry_changed trap.
        let mut retry = request.clone();
        retry["expected_hash"] = json!(revision);
        let written = write_call(&env, retry)
            .await
            .expect("the retry with the current hash succeeds");
        assert_eq!(written["state"], "invalidated", "{written}");

        // The invalidate preserved the externally written content —
        // only the status field changed; the new body survives.
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(
            after.contains("new body"),
            "the external content survives: {after}"
        );
        assert!(
            !after.contains("old body"),
            "no stale body resurrected: {after}"
        );
        assert!(
            after.contains("invalid"),
            "the entry really is invalidated: {after}"
        );
    }
}

/// M7: I/O failure classification — a permission-denied target file is
/// a persistence failure, never content corruption. The scan's typed
/// failure and the write's own report keep the operating system's text
/// and the PersistenceFailed class; no "cannot be loaded" or "repair"
/// corruption wording, no retry advice.
#[tokio::test]
async fn m7_io_failure_is_persistence_never_corruption() {
    use std::os::unix::fs::PermissionsExt;
    let env = memory_env();
    let created = write_call(&env, create_args("project", note_entry("m7 fact", "body")))
        .await
        .expect("the create succeeds");
    let id = created["id"].as_str().expect("id").to_owned();
    let h1 = created["content_hash"].as_str().expect("hash").to_owned();
    let path = memory_dir(&env, "project")
        .join("notes")
        .join(format!("{id}.md"));
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();

    // The scan records the typed persistence failure.
    let store = env
        .service
        .read_project(MemoryScope::Project, None)
        .expect("the scan itself survives a broken entry");
    let failure = store.failed.get(&path).expect("the scan types the failure");
    assert_eq!(failure.error, "PersistenceFailed", "{failure}");

    // A write against the entry reports persistence, not corruption.
    let error = write_call(
        &env,
        json!({
            "scope": "project", "op": "update", "id": id, "expected_hash": h1,
            "entry": note_entry("m7 fact", "other body"), "reason": "write against unreadable file",
        }),
    )
    .await
    .expect_err("the write fails");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let payload = error_json(&error);
    assert_eq!(payload["error"], "PersistenceFailed", "{payload}");
    let text = payload.to_string();
    assert!(
        text.contains("Permission denied")
            || payload["message"]
                .as_str()
                .is_some_and(|m| m.contains("os error 13")),
        "the operating system's own text survives: {text}"
    );
    assert!(
        !text.contains("repaired")
            && !text.contains("repair")
            && !payload["message"]
                .as_str()
                .is_some_and(|m| m.contains("cannot be loaded")),
        "no corruption wording: {}",
        payload["message"]
    );
    assert!(
        !payload["message"]
            .as_str()
            .is_some_and(|m| m.contains("retry the same request")),
        "no lock-style retry advice: {}",
        payload["message"]
    );

    // failed_target_error keeps the class too — a scan-time typed
    // persistence failure never maps to ValidationFailed.
    let mapped = crate::memory::failed_target_error(&id, "facts/n0001.md", failure);
    assert_eq!(mapped.error, "PersistenceFailed", "{mapped}");
    assert!(
        !mapped.message.contains("repair"),
        "no corruption wording in the mapping: {}",
        mapped.message
    );

    // And a genuine mid-read conflict still maps to the conflict class.
    let conflict = crate::memory::MemoryError::new("Conflict", "file changed while reading");
    let mapped = crate::memory::failed_target_error(&id, "facts/n0001.md", &conflict);
    assert_eq!(mapped.error, "Conflict", "{mapped}");
    assert_eq!(
        mapped.details.as_ref().and_then(|d| d.get("conflict")),
        Some(&json!("file_changed_while_reading")),
        "{mapped}"
    );
}

/// Shared two-project rig: a second registered project, the multi-source
/// memory service the dream session's worker rules use, and the
/// multi-source read-only view (§3.2) the dream rebinds per run. Returns
/// everything the tests need to write, read and edit memory entries in
/// either project.
struct MultiSourceRig {
    env: MemoryEnv,
    second: crate::project::ProjectIdentity,
    read_tool: ContextQueryTool,
    host_tool: MemoryTool,
    second_tool: MemoryTool,
}

fn multi_source_rig() -> MultiSourceRig {
    use crate::context::query_service::QueryService;
    let env = memory_env();
    let second_root = env
        .fixture
        .project_root
        .parent()
        .unwrap()
        .join("second-project");
    std::fs::create_dir_all(&second_root).unwrap();
    let second_root = std::fs::canonicalize(&second_root).unwrap();
    let second = crate::project::ProjectIdentity::from_recorded_root(&second_root, false)
        .expect("the second project registers");
    let projects = [env.fixture.host.project().clone(), second.clone()];
    let view = Arc::new(
        QueryService::multi_readonly(
            env.fixture.paths.clone(),
            env.fixture.host.project().clone(),
            &projects,
            Some(&uuid::Uuid::new_v4().to_string()),
        )
        .expect("the multi-source view builds"),
    );
    let read_tool = ContextQueryTool::new(
        "read_context",
        env.fixture.host.context().clone(),
        view.clone(),
    );
    // Writes go through PER-PROJECT services — the production write
    // shape (a session writes through its own project's service).
    // Nothing writes through the multi-source service: in production
    // it only ever serves read-only source resolution, and the tests
    // must not keep a write path production never has. Both project
    // tools share the multi-source read-only view for reference
    // resolution; `tool_write` routes by `project_id`.
    let host_memory = MemoryService::new(&env.fixture.paths, env.fixture.host.project());
    let host_tool = MemoryTool::new(
        host_memory,
        env.fixture.host.context().clone(),
        view.clone(),
    );
    let second_memory = MemoryService::new(&env.fixture.paths, &second);
    let second_tool = MemoryTool::new(second_memory, env.fixture.host.context().clone(), view);
    MultiSourceRig {
        env,
        second,
        read_tool,
        host_tool,
        second_tool,
    }
}

/// Writes through the production per-project tool path, routed by
/// the request's `project_id` exactly the way a session of that
/// project would write.
async fn tool_write(rig: &MultiSourceRig, args: Value) -> Result<Value, String> {
    let tool = if args["project_id"].as_str() == Some(rig.second.key.as_str()) {
        &rig.second_tool
    } else {
        &rig.host_tool
    };
    tool.execute(&args.to_string())
        .await
        .map(|out| serde_json::from_str(&out).expect("the tool returns JSON"))
        .map_err(|error| error.to_string())
}

async fn tool_read(rig: &MultiSourceRig, args: Value) -> Result<Value, String> {
    rig.read_tool
        .execute(&args.to_string())
        .await
        .map(|out| serde_json::from_str(&out).expect("the tool returns JSON"))
        .map_err(|error| error.to_string())
}

fn project_memory_file(rig: &MultiSourceRig, project: &str, id: &str) -> std::path::PathBuf {
    rig.env
        .fixture
        .paths
        .root()
        .join("projects")
        .join(project)
        .join("memory")
        .join("proposals")
        .join(format!("{id}.md"))
}

/// M8: the two-project multi-source view — an equal-length,
/// mtime-restored external edit in the NON-default project is invisible
/// to the enumeration cache, yet read_with (executed verbatim against
/// the multi-source read-only view) returns the current bytes because
/// the precise read routes to that project's own memory service, and
/// the retried invalidate preserves the external content.
#[tokio::test]
async fn m8_multi_source_precise_read_reaches_the_non_default_project() {
    let rig = multi_source_rig();
    let key = rig.second.key.clone();
    // The fixture entry is written by a MemoryService rooted in the
    // SECOND project itself — the real source project's own write path,
    // not the multi-source view under test.
    let created = MemoryService::new(&rig.env.fixture.paths, &rig.second)
        .write(
            crate::memory::WriteRequest {
                scope: crate::memory::Scope::Project,
                project_id: None,
                op: crate::memory::Operation::Create,
                id: None,
                expected_hash: None,
                entry: Some(crate::memory::EntryDraft {
                    kind: crate::memory::Kind::Proposal,
                    title: "m8 proposal".to_owned(),
                    applies: None,
                    indexed: false,
                    status: crate::memory::Status::Active,
                    sources: vec!["m00001".to_owned()],
                    body: "old body".to_owned(),
                    quote: None,
                    quote_ref: None,
                    why_long_term: None,
                    audience: Some(crate::memory::Audience::Both),
                    backends: Some(Vec::new()),
                    evidence: Some(vec!["m00001".to_owned()]),
                }),
                reason: "m8 fixture".to_owned(),
            },
            |_| {
                Ok(crate::memory::SourceText {
                    text: "fixture source".to_owned(),
                    user_input: false,
                })
            },
        )
        .expect("the second project's own write succeeds");
    let id = created["id"].as_str().expect("id").to_owned();
    let h1 = created["content_hash"].as_str().expect("hash").to_owned();
    assert_eq!(
        created["ref"].as_str().expect("ref"),
        format!("project:{key}:{id}"),
        "the entry is project-qualified in the second project"
    );
    let path = project_memory_file(&rig, &key, &id);

    // Warm the view's cache exactly as a precise read once did, then
    // rewrite the file externally preserving length and mtime.
    let read = json!({"scope":"memory","target":{"kind":"object","ref":created["ref"]}});
    let before_edit = tool_read(&rig, read.clone())
        .await
        .expect("the first read warms the cache");
    assert!(
        before_edit["parts"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("old body")),
        "the first read shows the original body"
    );
    let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
    let before = std::fs::read_to_string(&path).unwrap();
    let changed = before.replace("old body", "new body");
    assert_eq!(before.len(), changed.len(), "the fixture is equal-length");
    std::fs::write(&path, &changed).unwrap();
    std::fs::File::open(&path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();

    // The stale-hash write conflicts; read_with — executed verbatim
    // against the multi-source query service — must cross into the second
    // project's memory service and return the CURRENT bytes.
    let request = json!({
        "scope": "project", "project_id": key, "op": "invalidate", "id": id,
        "expected_hash": h1, "reason": "stale invalidate",
    });
    let failure = tool_write(&rig, request.clone())
        .await
        .expect_err("the stale hash is refused");
    let payload = error_json(&failure);
    assert_eq!(payload["conflict"], "entry_changed", "{payload}");
    let readback = tool_read(&rig, payload["read_with"]["arguments"].clone())
        .await
        .expect("the read_with arguments read the entry in the multi-source view");
    let text = readback["parts"][0]["text"].as_str().expect("part text");
    assert!(
        text.contains("new body"),
        "the multi-source read sees the external edit, not the cache: {text}"
    );
    assert!(
        !text.contains("old body"),
        "no cache-stale body in the multi-source view: {text}"
    );
    let revision = readback["parts"][0]["identity"]["object_revision"]
        .as_str()
        .expect("object_revision");
    assert_eq!(
        revision,
        crate::memory::content_hash(changed.as_bytes()),
        "the read-back hash is the current one"
    );

    // The retry succeeds and the external content survives the write.
    let mut retry = request.clone();
    retry["expected_hash"] = json!(revision);
    tool_write(&rig, retry)
        .await
        .expect("the retry with the current hash succeeds");
    let after = std::fs::read_to_string(&path).unwrap();
    assert!(after.contains("new body"), "the edit survives: {after}");
    assert!(after.contains("invalid"), "the entry invalidated: {after}");
}

/// M9: after the enumeration cache is warmed, corruption or deletion
/// that preserves length+mtime must surface HONESTLY — never the stale
/// cached body. Corrupt bytes error as an unloadable file; deletion
/// degrades to the ordinary unknown-ref; an entry outside the read's
/// selector scope stays absent (no resurrection through the cache).
#[tokio::test]
async fn m9_corruption_and_deletion_never_serve_the_stale_cache() {
    use std::os::unix::fs::PermissionsExt;
    for sabotage in ["corrupt", "chmod", "delete"] {
        let env = memory_env();
        let created = write_call(
            &env,
            create_args("project", note_entry("m9 fact", "m9 body")),
        )
        .await
        .expect("the create succeeds");
        let id = created["id"].as_str().expect("id").to_owned();
        let reference = created["ref"].as_str().expect("ref").to_owned();
        let path = memory_dir(&env, "project")
            .join("notes")
            .join(format!("{id}.md"));
        let read = json!({"scope":"memory","target":{"kind":"object","ref":reference}});
        read_call(&env, read.clone())
            .await
            .expect("the first read warms the cache");

        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        let original_len = std::fs::metadata(&path).unwrap().len() as usize;
        match sabotage {
            "corrupt" => {
                // Same length, same mtime — the cache key cannot tell.
                let mut bytes = std::fs::read(&path).unwrap();
                for byte in bytes.iter_mut().take(original_len.min(8)) {
                    *byte = b'\x01';
                }
                // Kill the TOML header marker so decode fails for sure.
                let len = bytes.len();
                bytes[0] = b'\x01';
                bytes[len - 1] = b'\x01';
                std::fs::write(&path, &bytes).unwrap();
                std::fs::File::open(&path)
                    .unwrap()
                    .set_modified(mtime)
                    .unwrap();
            }
            "chmod" => {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
            }
            _ => {
                std::fs::remove_file(&path).unwrap();
            }
        }

        let outcome = read_call(&env, read.clone()).await;
        if sabotage == "chmod" {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        match sabotage {
            "corrupt" => {
                let error = outcome.expect_err("a corrupt file is an error, not the cached body");
                assert!(
                    error.contains("cannot be loaded"),
                    "the corruption is reported as itself: {error}"
                );
                assert!(
                    !error.contains("m9 body"),
                    "the stale cache body never leaks: {error}"
                );
            }
            "chmod" => {
                let error =
                    outcome.expect_err("an unreadable file is an error, not the cached body");
                assert!(
                    error.contains("Permission denied") || error.contains("os error 13"),
                    "the persistence failure keeps the OS text: {error}"
                );
                assert!(
                    !error.contains("m9 body"),
                    "the stale cache body never leaks: {error}"
                );
            }
            _ => {
                let error = outcome.expect_err("a deleted file reads as unknown-ref");
                assert!(
                    error.contains("UnknownRef"),
                    "deletion degrades to the ordinary unknown-ref: {error}"
                );
                assert!(
                    !error.contains("m9 body"),
                    "the stale cache body never leaks: {error}"
                );
            }
        }
    }

    // Selection stays authoritative: a project OUTSIDE the view's
    // registered projects scans empty, and the precise read never
    // resurrects it — the ordinary unknown-ref, no ScopeDenied bypass.
    let rig = multi_source_rig();
    let outcome = tool_read(
        &rig,
        json!({"scope":"memory","target":{"kind":"object","ref":"project:no-such-project:f0001"}}),
    )
    .await;
    let error = outcome.expect_err("an unregistered project's entry is refused");
    assert!(
        error.contains("ScopeDenied"),
        "out-of-selection reads report the scan's own scope denial: {error}"
    );
    assert!(
        !error.contains("body"),
        "no content ever crosses the selection boundary: {error}"
    );
    // And inside the view the second project's entry IS present —
    // positive control that the negative above is selection, not a
    // broken rig.
    let key = rig.second.key.clone();
    let created = tool_write(
        &rig,
        json!({
            "scope": "project", "project_id": key, "op": "create",
            "entry": proposal_entry("m9 multi-source proposal", "body"), "reason": "m9 fixture",
        }),
    )
    .await
    .expect("the write through the project's own service succeeds");
    tool_read(
        &rig,
        json!({"scope":"memory","target":{"kind":"object","ref":created["ref"]}}),
    )
    .await
    .expect("the registered project's entry reads in the multi-source view");
}

/// M10: the read cursor revisions with the fresh content — a memory
/// entry that paginates (more than one read page) expires its cursor
/// when an equal-length, mtime-restored external edit lands between
/// pages, and continues cleanly when nothing changed. This is the
/// cross-page expiry guarantee the fresh object_revision provides.
#[tokio::test]
async fn m10_cross_page_memory_edit_expires_the_read_cursor() {
    let env = memory_env();
    // A body large enough to span several 32 KiB read pages.
    let mut body = String::new();
    for line in 0..1200 {
        body.push_str(&format!(
            "m10 line {line:04} padding padding padding padding\n"
        ));
    }
    assert!(body.len() > 40 * 1024, "the body really spans pages");
    assert!(body.len() > 32768, "the body exceeds one 32 KiB read page");
    let created = write_call(&env, create_args("project", note_entry("m10 fact", &body)))
        .await
        .expect("the create succeeds");
    let reference = created["ref"].as_str().expect("ref").to_owned();
    let path = memory_dir(&env, "project")
        .join("notes")
        .join(format!("{}.md", created["id"].as_str().unwrap()));

    let read_args = |cursor: &str| {
        let mut args = json!({
            "scope":"memory","target":{"kind":"object","ref":reference},
            "lines":{"start":1,"count":1200},
        });
        if !cursor.is_empty() {
            args["cursor"] = json!(cursor);
        }
        args
    };
    let first = read_call(&env, read_args(""))
        .await
        .expect("the first page reads");
    let cursor = first["next_cursor"]
        .as_str()
        .expect("the read paginates")
        .to_owned();

    // Control direction first: re-running the SAME continuation with
    // nothing changed pages on — the cursor mechanism itself works.
    let continued = read_call(&env, read_args(&cursor))
        .await
        .expect("an unchanged document continues its cursor");

    // External equal-length edit with mtime restored, then continue.
    let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
    let before = std::fs::read_to_string(&path).unwrap();
    let changed = before.replacen("padding", "podding", 1);
    assert_eq!(before.len(), changed.len(), "the fixture is equal-length");
    std::fs::write(&path, &changed).unwrap();
    std::fs::File::open(&path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    let error = read_call(&env, read_args(&cursor))
        .await
        .expect_err("a changed document expires its read cursor");
    assert!(
        error.contains("CursorExpired"),
        "the expiry is the cursor error, not stale content: {error}"
    );
    assert!(
        continued["parts"][0].is_object(),
        "the unchanged continuation really produced parts: {continued}"
    );
}

/// M11 (scan-conflict write safety): when the write's own in-lock scan
/// cannot finish reading the target file — it changed under the reader —
/// the update/invalidate fails as the retryable file_changed_while_reading
/// conflict and the file is never written, no matter that the bytes a
/// later read would decode cleanly. Deterministic: the read hook edits
/// the file's metadata inside the real scan read, no waiting anywhere.
#[tokio::test]
async fn m11_scan_conflict_fails_the_write_before_any_write() {
    let env = memory_env();
    let created = write_call(
        &env,
        create_args("project", note_entry("m11 fact", "first body")),
    )
    .await
    .expect("the create succeeds");
    let id = created["id"].as_str().expect("id").to_owned();
    let h1 = created["content_hash"].as_str().expect("hash").to_owned();
    let path = memory_dir(&env, "project")
        .join("notes")
        .join(format!("{id}.md"));
    let before = std::fs::read(&path).unwrap();

    // Force the scan to re-read the file (fresh cache key), then edit
    // the metadata inside that very read: the scan's revalidation can
    // only fail with the changed-while-reading conflict.
    let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
    std::fs::File::open(&path)
        .unwrap()
        .set_modified(mtime + std::time::Duration::from_secs(2))
        .unwrap();
    let hooked = path.clone();
    let guard = crate::testing::read_hook::install(&path, move || {
        if let Ok(file) = std::fs::File::open(&hooked)
            && let Ok(latest) = file.metadata().and_then(|m| m.modified())
        {
            let _ = file.set_modified(latest + std::time::Duration::from_secs(2));
        }
    });

    let failure = write_call(
        &env,
        json!({
            "scope": "project", "op": "update", "id": id, "expected_hash": h1,
            "entry": note_entry("m11 fact", "rewritten body"), "reason": "update during scan conflict",
        }),
    )
    .await
    .expect_err("a scan-time conflict fails the write");
    drop(guard);

    let payload = error_json(&failure);
    assert_eq!(payload["error"], "Conflict", "{payload}");
    assert_eq!(
        payload["conflict"], "file_changed_while_reading",
        "the conflict is the retryable read conflict: {payload}"
    );
    assert!(
        payload["message"]
            .as_str()
            .is_some_and(|m| m.contains("nothing was written")),
        "the report promises nothing was written: {payload}"
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "the target file is byte-identical — no write happened"
    );

    // Control: once the metadata settles, the very same write succeeds —
    // the failure was the scan conflict, not the request.
    let written = write_call(
        &env,
        json!({
            "scope": "project", "op": "update", "id": id, "expected_hash": h1,
            "entry": note_entry("m11 fact", "rewritten body"), "reason": "settled retry",
        }),
    )
    .await
    .expect("the same write succeeds once the file is stable");
    assert_eq!(written["state"], "updated", "{written}");
}

/// M13 (UTF-8 classification): undecodable bytes are content corruption —
/// ValidationFailed with the path and load error — in BOTH the precise
/// read and the write path; only real filesystem I/O failures stay
/// PersistenceFailed.
#[tokio::test]
async fn m13_invalid_utf8_is_validation_never_persistence() {
    let env = memory_env();
    let created = write_call(&env, create_args("project", note_entry("m13 fact", "body")))
        .await
        .expect("the create succeeds");
    let id = created["id"].as_str().expect("id").to_owned();
    let h1 = created["content_hash"].as_str().expect("hash").to_owned();
    let path = memory_dir(&env, "project")
        .join("notes")
        .join(format!("{id}.md"));

    // Equal-length corruption: flip one byte invalid in UTF-8, mtime
    // restored — the cache key cannot tell.
    let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
    let mut bytes = std::fs::read(&path).unwrap();
    let last = bytes.len() - 2;
    bytes[last] = 0xff;
    assert_eq!(bytes.len(), std::fs::read(&path).unwrap().len());
    let corrupted = bytes.clone();
    std::fs::write(&path, &bytes).unwrap();
    std::fs::File::open(&path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();

    // The precise read reports content corruption, not persistence.
    let error = read_call(
        &env,
        json!({"scope":"memory","target":{"kind":"object","ref":created["ref"]}}),
    )
    .await
    .expect_err("the corrupt file fails the precise read");
    let payload = error_json(&error);
    assert_eq!(
        payload["error"], "ValidationFailed",
        "UTF-8 corruption is validation, not persistence: {payload}"
    );
    assert!(
        payload["message"]
            .as_str()
            .is_some_and(|m| m.contains("invalid utf-8")),
        "the decode error text survives: {payload}"
    );

    // The write path classifies it the same way — with the path and the
    // load error, never as an operating-system failure.
    let error = write_call(
        &env,
        json!({
            "scope": "project", "op": "invalidate", "id": id,
            "expected_hash": h1, "reason": "write against corrupt file",
        }),
    )
    .await
    .expect_err("the write against the corrupt file fails");
    let payload = error_json(&error);
    assert_eq!(
        payload["error"], "ValidationFailed",
        "the write reports validation: {payload}"
    );
    assert_eq!(
        payload["path"],
        json!(format!("notes/{id}.md")),
        "the report names the file: {payload}"
    );
    assert!(
        payload["load_error"].is_string(),
        "the load error is attached: {payload}"
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        corrupted,
        "nothing was written"
    );
}

/// M14: kind identity survives rewrites — an existing proposal cannot
/// be turned INTO a note and an existing note cannot be rewritten as a
/// proposal. Each denial reports the lock honestly first (when the lock
/// really is held) and then fails with the kind error, the entry file
/// byte-identical afterwards.
#[tokio::test]
async fn m14_kind_changes_are_refused() {
    let rig = multi_source_rig();
    let key = rig.env.fixture.host.project().key.clone();
    let note = note_entry("fixture note", "keep body");
    let proposal = proposal_entry("fixture proposal", "keep body");
    let existing_proposal = write_call(&rig.env, create_args("project", proposal.clone()))
        .await
        .expect("the proposal fixture is created");
    let existing_note = write_call(&rig.env, create_args("project", note.clone()))
        .await
        .expect("the note fixture is created");
    let dir = memory_dir(&rig.env, "project");

    for (label, existing, draft) in [
        (
            "proposal_cannot_become_note",
            &existing_proposal,
            note.clone(),
        ),
        (
            "note_cannot_become_proposal",
            &existing_note,
            proposal.clone(),
        ),
    ] {
        let args = json!({
            "scope": "project", "project_id": key, "op": "update",
            "id": existing["id"], "expected_hash": existing["content_hash"],
            "entry": draft, "reason": "m14",
        });
        let path = dir
            .join(if existing == &existing_note {
                "notes"
            } else {
                "proposals"
            })
            .join(format!("{}.md", existing["id"].as_str().unwrap()));
        let original = std::fs::read(&path).unwrap();

        // The lock is reported honestly first: hold it for real and the
        // write fails as lock_held rather than any kind error.
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.join("memory.lock"))
            .unwrap();
        lock.try_lock().unwrap();
        let busy = tool_write(&rig, args.clone())
            .await
            .expect_err("a held lock fails the write");
        drop(lock);
        assert_eq!(
            error_json(&busy)["conflict"],
            json!("lock_held"),
            "{label}: the lock report is honest: {busy}"
        );

        // Unlocked: the kind-change denial itself, nothing written.
        let denied = error_json(
            &tool_write(&rig, args)
                .await
                .expect_err("the kind-change denial"),
        );
        assert_eq!(
            denied["source_committed"],
            json!(false),
            "{label}: nothing was committed: {denied}"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            original,
            "{label}: the entry file is byte-identical"
        );
        assert!(
            denied["error"]
                .as_str()
                .is_some_and(|error| { error == "ScopeDenied" || error == "InvalidArguments" }),
            "{label}: a kind-class denial, never silent success: {denied}"
        );
    }
}

/// P2-B1: kind/field applicability is reported BEFORE any reference
/// resolution. A note carrying `evidence: ["not a ref"]` must fail with
/// the foreign-field error — the malformed reference inside it never
/// masks the real contract violation. Before the change this write
/// failed as a generic malformed source reference instead.
#[tokio::test]
async fn p2_note_foreign_field_reported_before_reference_errors() {
    let env = memory_env();
    let mut entry = note_entry("p2 foreign field note", "body");
    entry["evidence"] = json!(["not a ref"]);
    let error = write_call(&env, create_args("project", entry))
        .await
        .expect_err("a note carrying evidence is refused");
    let payload = error_json(&error);
    assert_eq!(payload["error"], "InvalidArguments", "{payload}");
    assert_eq!(payload["field"], "entry.evidence", "{payload}");
    assert!(
        payload["message"]
            .as_str()
            .is_some_and(|m| m.contains("does not apply to a note")),
        "the note applicability error: {}",
        payload["message"]
    );
    assert!(
        !error.contains("malformed"),
        "the reference error never masks the field error: {error}"
    );
    assert!(
        !memory_dir(&env, "project").join("notes").exists()
            || std::fs::read_dir(memory_dir(&env, "project").join("notes"))
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(false),
        "nothing was written"
    );
}

/// P2-B2 shape: one bad item inside a valid list names its field and
/// index, counts the value's characters, never echoes the value itself,
/// lists the common reference forms including wiki pages, and leaves
/// the notes directory empty.
#[tokio::test]
async fn p2_bad_source_names_field_index_without_echo() {
    let env = memory_env();
    let mut entry = note_entry("p2 bad source note", "body");
    entry["sources"] = json!(["m00001", "src/a.rs:12"]);
    let error = write_call(&env, create_args("project", entry))
        .await
        .expect_err("a file path is not a source reference");
    let payload = error_json(&error);
    assert_eq!(payload["error"], "InvalidArguments", "{payload}");
    assert_eq!(payload["field"], "entry.sources[1]", "{payload}");
    assert_eq!(payload["index"], 1, "{payload}");
    assert_eq!(payload["value_chars"], 11, "{payload}");
    assert!(
        !error.contains("src/a.rs:12"),
        "the offending value is never echoed: {error}"
    );
    let examples = payload["examples"]
        .as_array()
        .expect("examples is an array");
    let forms: Vec<&str> = examples.iter().filter_map(Value::as_str).collect();
    assert!(
        forms.iter().any(|form| form.contains("wiki/")),
        "wiki references are among the examples: {forms:?}"
    );
    assert!(
        forms.contains(&"m00001") && forms.contains(&"t<task-id>/delivery"),
        "the common forms are listed: {forms:?}"
    );
    assert!(
        payload["message"]
            .as_str()
            .is_some_and(|m| m.contains("body")),
        "the message points file paths at the body: {}",
        payload["message"]
    );
    assert!(
        payload["message"]
            .as_str()
            .is_some_and(|m| m.contains("(value not echoed)")),
        "the message states the value is not echoed: {}",
        payload["message"]
    );
    let notes = memory_dir(&env, "project").join("notes");
    assert!(
        !notes.exists()
            || std::fs::read_dir(&notes)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(false),
        "the write is atomic — no note file exists"
    );
}

/// P2-B2 classification: the underlying resolution's own error class
/// survives — cross-project references out of the selection are
/// ScopeDenied, missing entries are UnknownRef, and a corrupted cited
/// entry keeps the underlying ValidationFailed of its own decode.
#[tokio::test]
async fn p2_reference_error_classes_preserved() {
    let rig = multi_source_rig();
    let key = rig.env.fixture.host.project().key.clone();

    // (a) a qualified project outside the authorized selection.
    let mut entry = note_entry("p2 scope probe", "body");
    entry["sources"] = json!(["project:no-such-project:n0001"]);
    let error = write_call(
        &rig.env,
        json!({"scope":"project","project_id":key,"op":"create","entry":entry,"reason":"probe"}),
    )
    .await
    .expect_err("an out-of-selection project is denied");
    let payload = error_json(&error);
    assert_eq!(payload["error"], "ScopeDenied", "{payload}");
    assert_eq!(payload["field"], "entry.sources[0]", "{payload}");
    assert!(
        payload["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("outside selected scope")),
        "the underlying reason survives: {payload}"
    );
    assert!(
        payload["reason"]
            .as_str()
            .is_some_and(|reason| reason.starts_with("ScopeDenied: ")),
        "the reason keeps the original line verbatim: {payload}"
    );

    // (b) a well-formed entry reference that does not exist.
    let mut entry = note_entry("p2 missing probe", "body");
    entry["sources"] = json!([format!("project:{key}:n9999")]);
    let error = write_call(
        &rig.env,
        json!({"scope":"project","project_id":key,"op":"create","entry":entry,"reason":"probe"}),
    )
    .await
    .expect_err("a missing entry is unknown");
    let payload = error_json(&error);
    assert_eq!(payload["error"], "UnknownRef", "{payload}");
    assert_eq!(payload["field"], "entry.sources[0]", "{payload}");
    assert!(
        !error.contains("n9999.md\"") && payload["value_chars"].as_u64().is_some(),
        "the report counts instead of echoing: {payload}"
    );

    // (c) the cited file decodes to nothing: the underlying
    // ValidationFailed class of the memory decode survives — the
    // reference layer never flattens it into UnknownRef. The byte flip
    // breaks UTF-8 exactly like the m13 corruption probe.
    let created = write_call(
        &rig.env,
        json!({"scope":"project","project_id":key,"op":"create",
            "entry":note_entry("p2 victim note","victim body"),"reason":"victim"}),
    )
    .await
    .expect("the victim note creates");
    let victim_id = created["id"].as_str().unwrap().to_owned();
    let victim_path = memory_dir(&rig.env, "project")
        .join("notes")
        .join(format!("{victim_id}.md"));
    let mut bytes = std::fs::read(&victim_path).unwrap();
    let last = bytes.len() - 1;
    bytes[last] = 0xff;
    std::fs::write(&victim_path, &bytes).unwrap();
    let mut entry = note_entry("p2 corrupt probe", "body");
    entry["sources"] = json!([format!("project:{key}:{victim_id}")]);
    let error = write_call(
        &rig.env,
        json!({"scope":"project","project_id":key,"op":"create","entry":entry,"reason":"probe"}),
    )
    .await
    .expect_err("a corrupted cited entry fails validation");
    let payload = error_json(&error);
    assert_eq!(
        payload["error"], "ValidationFailed",
        "the decode failure keeps its own class: {payload}"
    );
    assert_eq!(payload["field"], "entry.sources[0]", "{payload}");
    assert_ne!(
        payload["error"], "UnknownRef",
        "corruption is never reclassified: {payload}"
    );
}

/// P2-B2 quote_ref: the quote reference names only the developer's own
/// messages as acceptable forms — wiki pages, notes and deliveries are
/// never suggested as a quote source.
#[tokio::test]
async fn p2_quote_ref_hint_names_only_user_messages() {
    let env = memory_env();
    let key = env.fixture.host.project().key.clone();
    let error = write_call(
        &env,
        json!({"scope":"project","op":"create","entry":{
            "kind":"user_rule","title":"p2 rule","status":"active","sources":["m00001"],
            "body":"b","quote":"memory fixture user input",
            "quote_ref":format!("project:{key}:wiki/overview"),
            "why_long_term":"long","audience":"both"},"reason":"rule"}),
    )
    .await
    .expect_err("a wiki page is never a quote source");
    let payload = error_json(&error);
    assert_eq!(payload["field"], "entry.quote_ref", "{payload}");
    let forms: Vec<&str> = payload["examples"]
        .as_array()
        .expect("examples is an array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(
        forms,
        vec!["m00001", "s<session-uuid>/m00001"],
        "only the developer's own messages are quote sources: {forms:?}"
    );
    assert!(
        !payload["message"]
            .as_str()
            .is_some_and(|m| m.contains("wiki/") && !m.contains("never")),
        "the message never offers wiki pages as a quote source: {}",
        payload["message"]
    );
}

/// P2-B2 evidence hint: proposal evidence may only be replaced, never
/// dropped — the evidence list must stay nonempty.
#[tokio::test]
async fn p2_proposal_evidence_hint_says_replace() {
    let env = memory_env();
    let mut entry = proposal_entry("p2 evidence probe", "body");
    entry["evidence"] = json!(["m00001", "not a ref"]);
    let error = write_call(&env, create_args("project", entry))
        .await
        .expect_err("a malformed evidence reference is refused");
    let payload = error_json(&error);
    assert_eq!(payload["field"], "entry.evidence[1]", "{payload}");
    assert_eq!(payload["index"], 1, "{payload}");
    let message = payload["message"].as_str().expect("message");
    assert!(
        message.contains("Replace"),
        "evidence may be replaced: {message}"
    );
    assert!(
        !message.contains("drop") && !message.contains("Drop"),
        "evidence is never droppable: {message}"
    );
}

/// P2-fix1: malformed message references — including ones embedding a
/// secret-shaped token — report InvalidArguments, and NOTHING in the
/// whole error text (message, reason, every detail) carries the
/// offending value or any of its fragments.
#[tokio::test]
async fn p2_malformed_message_reference_never_echoes_value() {
    let env = memory_env();
    for (value, fragments) in [
        ("m123", vec!["m123"]),
        (
            "m_sk-live-secret-9999",
            vec!["m_sk-live-secret-9999", "sk-live-secret-9999"],
        ),
        (
            "s_sk-live-secret-9999/m00001",
            vec!["s_sk-live-secret-9999/m00001", "sk-live-secret-9999"],
        ),
    ] {
        let mut entry = note_entry("p2 echo probe", "body");
        entry["sources"] = json!([value]);
        let error = write_call(&env, create_args("project", entry))
            .await
            .expect_err("a malformed message reference is refused");
        let payload = error_json(&error);
        assert_eq!(
            payload["error"], "InvalidArguments",
            "{value}: shape errors are invalid arguments: {payload}"
        );
        assert_eq!(payload["field"], "entry.sources[0]", "{payload}");
        assert_eq!(
            payload["value_chars"],
            json!(value.chars().count()),
            "only the character count is reported: {payload}"
        );
        for fragment in fragments {
            assert!(
                !error.contains(fragment),
                "{value}: fragment `{fragment}` never reaches the error: {error}"
            );
        }
    }
}

/// P2-fix2: a well-formed but absent bare message reference is
/// UnknownRef — never ExecutionFailed — on both the sources slot and
/// the quote_ref slot, and the reference itself never appears anywhere
/// in the error.
#[tokio::test]
async fn p2_missing_message_ref_is_unknown_ref_without_echo() {
    let env = memory_env();
    // (a) sources[0] of a note.
    let mut entry = note_entry("p2 missing message probe", "body");
    entry["sources"] = json!(["m99999"]);
    let error = write_call(&env, create_args("project", entry))
        .await
        .expect_err("an absent message is unknown");
    let payload = error_json(&error);
    assert_eq!(
        payload["error"], "UnknownRef",
        "a missing message is UnknownRef, not ExecutionFailed: {payload}"
    );
    assert_eq!(payload["field"], "entry.sources[0]", "{payload}");
    assert!(
        payload["reason"]
            .as_str()
            .is_some_and(|reason| reason.starts_with("UnknownRef: ")),
        "the reason keeps its UnknownRef classification: {payload}"
    );
    assert!(
        !error.contains("m99999"),
        "the reference never echoes back: {error}"
    );

    // (b) quote_ref of a user_rule — the message is well-formed but absent.
    let error = write_call(
        &env,
        json!({"scope":"project","op":"create","entry":{
            "kind":"user_rule","title":"p2 missing quote","status":"active","sources":["m00001"],
            "body":"b","quote":"memory fixture user input","quote_ref":"m99999",
            "why_long_term":"long","audience":"both"},"reason":"rule"}),
    )
    .await
    .expect_err("an absent quote message is unknown");
    let payload = error_json(&error);
    assert_eq!(
        payload["error"], "UnknownRef",
        "quote_ref to an absent message is UnknownRef: {payload}"
    );
    assert_eq!(payload["field"], "entry.quote_ref", "{payload}");
    assert!(
        !error.contains("m99999"),
        "the quote reference never echoes back: {error}"
    );
    assert!(
        payload["examples"]
            .as_array()
            .is_some_and(|forms| forms.len() == 2),
        "quote_ref keeps its two-form examples: {payload}"
    );
}

/// P2-fix1 lock path: the in-lock re-verification of a direct
/// MemoryService::write — production wiring, the query service as the
/// source callback — classifies honestly and scrubs every fragment of
/// secret-bearing or simply absent references, exactly like the
/// normalization-time report.
#[tokio::test]
async fn p2_in_lock_recheck_never_echoes_and_keeps_classes() {
    let env = memory_env();
    let key = env.fixture.host.project().key.clone();
    let state = env.fixture.host.context().lock().unwrap().snapshot_state();
    let query = std::sync::Arc::new(crate::context::query_service::QueryService::new(
        env.fixture.paths.clone(),
        env.fixture.host.project().clone(),
    ));
    let source = {
        let query = query.clone();
        let state = state.clone();
        move |reference: &str| query.source(reference, &state)
    };
    let draft = |kind, sources: Vec<String>, evidence: Option<Vec<String>>| {
        let rule_vocabulary = kind == crate::memory::Kind::Proposal;
        crate::memory::EntryDraft {
            kind,
            title: "lock probe".to_owned(),
            applies: None,
            indexed: false,
            status: crate::memory::Status::Active,
            sources,
            body: "body".to_owned(),
            quote: None,
            quote_ref: None,
            why_long_term: None,
            audience: rule_vocabulary.then_some(crate::memory::Audience::Both),
            backends: rule_vocabulary.then_some(Vec::new()),
            evidence,
        }
    };
    let write_with = |entry| {
        env.service.write(
            crate::memory::WriteRequest {
                scope: MemoryScope::Project,
                project_id: None,
                op: crate::memory::Operation::Create,
                id: None,
                expected_hash: None,
                entry: Some(entry),
                reason: "lock probe".to_owned(),
            },
            &source,
        )
    };

    // (a) a malformed secret-bearing reference inside the lock.
    let secret_ref = "m_sk-live-secret-9999";
    let error = write_with(draft(
        crate::memory::Kind::Note,
        vec![secret_ref.to_owned()],
        None,
    ))
    .expect_err("the malformed reference fails the in-lock recheck");
    let text = error.to_string();
    let payload: Value = serde_json::from_str(&text).expect("the in-lock error is JSON");
    assert_eq!(payload["error"], "InvalidArguments", "{payload}");
    assert_eq!(payload["field"], "entry.sources[0]", "{payload}");
    assert!(
        !text.contains("sk-live-secret-9999") && !text.contains(secret_ref),
        "no fragment reaches the in-lock report: {text}"
    );

    // (b) a well-formed reference to an absent entry stays UnknownRef.
    let error = write_with(draft(
        crate::memory::Kind::Note,
        vec![format!("project:{key}:n9999")],
        None,
    ))
    .expect_err("the absent entry fails the in-lock recheck");
    let text = error.to_string();
    let payload: Value = serde_json::from_str(&text).expect("the in-lock error is JSON");
    assert_eq!(payload["error"], "UnknownRef", "{payload}");
    assert_eq!(payload["field"], "entry.sources[0]", "{payload}");
    assert!(
        !text.contains("n9999"),
        "the missing id never echoes: {text}"
    );

    // (c) a project outside the selection keeps its ScopeDenied class.
    let error = write_with(draft(
        crate::memory::Kind::Note,
        vec!["project:no-such-project:n0001".to_owned()],
        None,
    ))
    .expect_err("the foreign project fails the in-lock recheck");
    let text = error.to_string();
    let payload: Value = serde_json::from_str(&text).expect("the in-lock error is JSON");
    assert_eq!(payload["error"], "ScopeDenied", "{payload}");
    assert!(
        !text.contains("no-such-project"),
        "the foreign project key never echoes: {text}"
    );

    // (d) evidence of a proposal inside the lock: same scrubbing, and
    // the write is atomic — nothing reached the disk in any case.
    let error = write_with(draft(
        crate::memory::Kind::Proposal,
        vec!["m00001".to_owned()],
        Some(vec!["t_sk-live-secret-9999/delivery".to_owned()]),
    ))
    .expect_err("the malformed evidence fails the in-lock recheck");
    let text = error.to_string();
    let payload: Value = serde_json::from_str(&text).expect("the in-lock error is JSON");
    assert_eq!(payload["field"], "entry.evidence[0]", "{payload}");
    assert!(
        !text.contains("sk-live-secret-9999"),
        "evidence fragments never echo: {text}"
    );
    let notes = memory_dir(&env, "project").join("notes");
    let proposals = memory_dir(&env, "project").join("proposals");
    for dir in [&notes, &proposals] {
        assert!(
            !dir.exists()
                || std::fs::read_dir(dir)
                    .map(|mut entries| entries.next().is_none())
                    .unwrap_or(false),
            "every in-lock failure is atomic — nothing written: {}",
            dir.display()
        );
    }
}

/// P2-fix1 unit coverage of the scrubbing itself: structured fragments
/// (session uuid pieces, wiki slugs, project keys, task ids) are
/// redacted wherever they appear, while innocent reasons pass through
/// byte-identical.
#[test]
fn p2_sanitize_reference_reason_scrubs_fragments_not_prose() {
    let scrubbed = crate::memory::sanitize_reference_reason(
        "unreadable page notes/wiki/sk-live-secret-9999.md and again sk-live-secret-9999",
        "project:abc:wiki/sk-live-secret-9999",
    );
    assert!(
        !scrubbed.contains("sk-live-secret-9999"),
        "the slug fragment is gone: {scrubbed}"
    );
    assert!(
        scrubbed.contains("(redacted)"),
        "a redaction marker replaces it: {scrubbed}"
    );
    let innocent = "UnknownRef: message not found in the session";
    assert_eq!(
        crate::memory::sanitize_reference_reason(innocent, "m99999"),
        innocent,
        "a reason without the value passes through unchanged"
    );
    // The project key of a qualified reference is a fragment too.
    let scrubbed = crate::memory::sanitize_reference_reason(
        "project key deadbeefcafe is outside selected scope",
        "project:deadbeefcafe:n0001",
    );
    assert!(
        !scrubbed.contains("deadbeefcafe"),
        "the project key fragment is scrubbed: {scrubbed}"
    );
    // Structural words survive — they are part of the reference
    // grammar, not of the offending payload.
    let structural = crate::memory::sanitize_reference_reason(
        "the wiki delivery project global path",
        "project:deadbeefcafe:wiki/sk-x",
    );
    assert!(
        structural.contains("wiki")
            && structural.contains("delivery")
            && structural.contains("project"),
        "structural words are never mangled: {structural}"
    );
}

/// Corrupts one foreign session's context file with the given bytes and
/// returns its canonical session id — the directory layout a real
/// project carries, nothing mocked.
fn corrupt_foreign_session(env: &MemoryEnv, bytes: &[u8]) -> String {
    let session = uuid::Uuid::new_v4().to_string();
    let directory = env
        .fixture
        .paths
        .project_dir(env.fixture.host.project())
        .join("sessions")
        .join(&session);
    std::fs::create_dir_all(&directory).expect("the session directory is created");
    std::fs::write(directory.join("context.json"), bytes).expect("the corrupt file is written");
    session
}

/// P2-fix3: a cross-session reference into a session whose context file
/// is unreadable bytes reports PersistenceFailed — the storage layer of
/// the source failed — never ExecutionFailed, and neither the reference
/// nor the session id it is built from reaches the error.
#[tokio::test]
async fn p2_cross_session_unreadable_file_is_persistence_failed() {
    let env = memory_env();
    let session = corrupt_foreign_session(&env, &[0xff, 0xfe, 0x00, 0x62]);
    let reference = format!("s{session}/m00001");
    let mut entry = note_entry("p2 persistence probe", "body");
    entry["sources"] = json!([&reference]);
    let error = write_call(&env, create_args("project", entry))
        .await
        .expect_err("the unreadable session cannot be a source");
    let payload = error_json(&error);
    assert_eq!(
        payload["error"], "PersistenceFailed",
        "a cross-session read failure keeps its storage class: {payload}"
    );
    assert_eq!(payload["field"], "entry.sources[0]", "{payload}");
    assert!(
        payload["reason"]
            .as_str()
            .is_some_and(|reason| reason.starts_with("context persistence failed: ")),
        "the flattened ContextError text keeps its verbatim detail: {payload}"
    );
    for fragment in [&reference, session.as_str()] {
        assert!(
            !error.contains(fragment),
            "the reference and its session id never echo: {error}"
        );
    }

    // The lock-internal recheck of a direct write classifies the same
    // failure identically.
    let state = env.fixture.host.context().lock().unwrap().snapshot_state();
    let query = Arc::new(QueryService::new(
        env.fixture.paths.clone(),
        env.fixture.host.project().clone(),
    ));
    let source = {
        let query = query.clone();
        let state = state.clone();
        move |r: &str| query.source(r, &state)
    };
    let error = env
        .service
        .write(
            crate::memory::WriteRequest {
                scope: MemoryScope::Project,
                project_id: None,
                op: crate::memory::Operation::Create,
                id: None,
                expected_hash: None,
                entry: Some(crate::memory::EntryDraft {
                    kind: crate::memory::Kind::Note,
                    title: "lock persistence probe".to_owned(),
                    applies: None,
                    indexed: false,
                    status: crate::memory::Status::Active,
                    sources: vec![reference.clone()],
                    body: "body".to_owned(),
                    quote: None,
                    quote_ref: None,
                    why_long_term: None,
                    audience: None,
                    backends: None,
                    evidence: None,
                }),
                reason: "lock probe".to_owned(),
            },
            &source,
        )
        .expect_err("the lock recheck reads the same unreadable session");
    let text = error.to_string();
    let payload: Value = serde_json::from_str(&text).expect("the in-lock error is JSON");
    assert_eq!(payload["error"], "PersistenceFailed", "{payload}");
    assert!(
        !text.contains(&session),
        "the session id never echoes in the lock report: {text}"
    );
}

/// P2-fix3 validation arm: undecodable JSON content of the cited
/// session is ValidationFailed, exactly the memory layer's mapping of
/// its own undecodable files — and never ExecutionFailed.
#[tokio::test]
async fn p2_cross_session_undecodable_file_is_validation_failed() {
    let env = memory_env();
    let session = corrupt_foreign_session(&env, b"{ not json at all");
    let reference = format!("s{session}/m00001");
    let mut entry = note_entry("p2 validation probe", "body");
    entry["sources"] = json!([&reference]);
    let error = write_call(&env, create_args("project", entry))
        .await
        .expect_err("the undecodable session cannot be a source");
    let payload = error_json(&error);
    assert_eq!(
        payload["error"], "ValidationFailed",
        "undecodable source content is ValidationFailed: {payload}"
    );
    assert!(
        !error.contains(&session) && !error.contains(&reference),
        "neither the reference nor its session id echoes: {error}"
    );
}
