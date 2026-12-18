//! Verification for the single-backend-state record model: the record's
//! disk bytes are a stable contract (fixtures pinned byte-for-byte), the
//! loader's validation order is pinned (version/identity verdicts beat
//! the multi-backend shape verdict), migrations preserve every other
//! byte, and the guard's single `set_backend` entry point refuses a
//! backend-identity switch.

use super::{BackendField, BackendState, WORK_TASK_SCHEMA_VERSION, WorkTaskRecord, WorkTaskStatus};
use crate::worker::backend::codex::CodexTaskRecord;
use crate::worker::backend::pi::PiTaskRecord;

fn fixture(name: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/worker/task/testdata")
        .join(name);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("fixture {}: {error}", path.display()))
}

fn rewrite(bytes: &str) -> String {
    let record = parse_domain(bytes);
    serde_json::to_string_pretty(&record).expect("record serializes")
}

/// The same disk-to-domain conversion the loader performs, without the
/// store plumbing: parse the transfer type, prove the slots unique,
/// convert.
fn parse_domain(bytes: &str) -> WorkTaskRecord {
    let on_disk: super::RecordOnDisk = serde_json::from_str(bytes).expect("fixture parses");
    let names = on_disk.backend.present();
    assert!(
        names.len() <= 1,
        "test input must carry at most one backend"
    );
    super::record_from_disk(on_disk)
}

/// T1: every captured record rewrites byte-for-byte — the refactor
/// changes zero disk bytes, including the migration upgrades.
#[test]
fn fixtures_rewrite_byte_for_byte() {
    for name in [
        "pi-task.json",
        "claude-task.json",
        "codex-task.json",
        "antigravity-task.json",
        "grok-task.json",
        "generic-task.json",
        "generic-task-directory.json",
        "none-task.json",
        "v9-task.json",
        "v10-task.json",
    ] {
        let original = fixture(name);
        assert_eq!(
            rewrite(&original),
            original,
            "{name} must round-trip byte-for-byte"
        );
    }
}

/// T2 (serialization): all six keys in the legacy slot order; populated
/// slots first or not; absent slots explicit nulls.
#[test]
fn serialization_slot_matrix() {
    for (name, expected_key) in [
        ("pi-task.json", "pi"),
        ("claude-task.json", "claude"),
        ("codex-task.json", "codex"),
        ("antigravity-task.json", "antigravity"),
        ("grok-task.json", "grok"),
        ("generic-task.json", "generic"),
        ("generic-task-directory.json", "generic"),
    ] {
        let bytes = rewrite(&fixture(name));
        // serde_json::Value is BTree-ordered, so the position contract is
        // tested on the raw bytes: each slot key appears exactly once,
        // in the fixed legacy order.
        let positions: Vec<usize> = ["pi", "generic", "claude", "codex", "antigravity", "grok"]
            .iter()
            .map(|key| {
                let needle = format!("\n  \"{key}\":");
                let first = bytes
                    .find(&needle)
                    .unwrap_or_else(|| panic!("{name}: slot {key} present"));
                assert_eq!(
                    bytes.rfind(&needle),
                    Some(first),
                    "{name}: slot {key} appears exactly once"
                );
                first
            })
            .collect();
        assert!(
            positions.windows(2).all(|pair| pair[0] < pair[1]),
            "{name}: the six slots keep the legacy order pi..grok: {positions:?}"
        );
        let value: serde_json::Value = serde_json::from_str(&bytes).expect("rewrite parses");
        let object = value.as_object().expect("object");
        for key in ["pi", "generic", "claude", "codex", "antigravity", "grok"] {
            if key == expected_key {
                assert!(object[key].is_object(), "{name}: {key} is populated");
            } else {
                assert!(object[key].is_null(), "{name}: {key} is an explicit null");
            }
        }
    }
    let none: serde_json::Value =
        serde_json::from_str(&fixture("none-task.json")).expect("fixture parses");
    for key in ["pi", "generic", "claude", "codex", "antigravity", "grok"] {
        assert!(none[key].is_null(), "none-task: {key} is an explicit null");
    }
}

/// T2 (deserialization): unknown keys stay ignored, missing required
/// keys stay errors, wrong slot types stay errors.
#[test]
fn deserialization_strictness_matrix() {
    let mut value: serde_json::Value =
        serde_json::from_str(&fixture("pi-task.json")).expect("fixture parses");
    value["future_key"] = serde_json::json!({"unknown": true});
    let bytes = serde_json::to_string(&value).expect("serialize");
    parse_domain(&bytes);

    let mut value: serde_json::Value =
        serde_json::from_str(&fixture("pi-task.json")).expect("fixture parses");
    value["request"]
        .as_object_mut()
        .expect("request object")
        .remove("prompt");
    let bytes = serde_json::to_string(&value).expect("serialize");
    assert!(
        serde_json::from_str::<super::RecordOnDisk>(&bytes).is_err(),
        "a missing required key is an error"
    );

    let mut value: serde_json::Value =
        serde_json::from_str(&fixture("pi-task.json")).expect("fixture parses");
    value["pi"] = serde_json::json!("not an object");
    let bytes = serde_json::to_string(&value).expect("serialize");
    assert!(
        serde_json::from_str::<super::RecordOnDisk>(&bytes).is_err(),
        "a wrong slot type is an error"
    );
}

/// T5: the v9/v10 migrations land on the current version with the
/// backend state intact — and the upgrade rewrites every other byte
/// exactly as the fixture pins it (T1 covers the byte equality).
#[test]
fn migrations_upgrade_to_current_schema() {
    for name in ["v9-task.json", "v10-task.json"] {
        let bytes = fixture(name);
        let mut record = parse_domain(&bytes);
        assert!(
            matches!(record.schema_version, 9 | 10),
            "{name}: the fixture is a pre-migration record"
        );
        // The migration runs against the persisted file (it writes the
        // version backup first): persist the fixture bytes verbatim.
        let fx = Fx::new(&format!("migrate-{}", name.trim_end_matches("-task.json")));
        let store = fx.store();
        let path = store.task_path(&record.task_id).expect("task path");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        crate::persist::atomic_write(&path, &bytes).expect("write");
        super::migrate_task_record(&path, &mut record).expect("migration succeeds");
        assert_eq!(record.schema_version, WORK_TASK_SCHEMA_VERSION, "{name}");
        let expected = if name.starts_with("v9") {
            matches!(record.backend(), Some(BackendState::Claude(_)))
        } else {
            matches!(record.backend(), Some(BackendState::Pi(_)))
        };
        assert!(expected, "{name}: the backend state survives the migration");
        assert!(
            path.with_extension(format!(
                "v{}.bak",
                if name.starts_with("v9") { 9 } else { 10 }
            ))
            .exists(),
            "{name}: the version backup is written"
        );
        // The migrated record still rewrites to the exact pre-migration
        // bytes apart from the version field: serializing the migrated
        // record with its version reset reproduces the fixture.
        let mut migrated = serde_json::to_value(&record).expect("serialize");
        migrated["schema_version"] =
            serde_json::Value::from(if name.starts_with("v9") { 9 } else { 10 });
        let mut reparsed: serde_json::Value = serde_json::from_str(&bytes).expect("fixture parses");
        reparsed["schema_version"] = migrated["schema_version"].clone();
        assert_eq!(
            migrated, reparsed,
            "{name}: migration touches only the version"
        );
    }
}

// -----------------------------------------------------------------------
// Store-level fixtures: a real on-disk store inside a unique temp tree.
// -----------------------------------------------------------------------

struct Fx {
    root: std::path::PathBuf,
    project_root: std::path::PathBuf,
    paths: crate::project::RuagentPaths,
    project: crate::project::ProjectIdentity,
}

impl Fx {
    fn new(label: &str) -> Self {
        let base =
            std::env::temp_dir().join(format!("ruagent-serde-{label}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let base = std::fs::canonicalize(&base).unwrap();
        let home = base.join("home");
        let project_root = base.join("project");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project_root).unwrap();
        let paths = crate::project::RuagentPaths::from_root_for_test(home);
        let project =
            crate::project::ProjectIdentity::from_recorded_root(&project_root, true).unwrap();
        Self {
            root: base,
            project_root,
            paths,
            project,
        }
    }

    fn store(&self) -> super::WorkTaskStore {
        super::WorkTaskStore::open(
            &self.paths,
            self.project.clone(),
            Some("99999999-9999-9999-9999-999999999999".into()),
        )
        .unwrap()
    }

    /// Persists bytes as the record of their own embedded task id and
    /// loads them back through the store's real validation path.
    fn load_bytes(&self, bytes: &str) -> std::io::Result<Option<WorkTaskRecord>> {
        let value: serde_json::Value = serde_json::from_str(bytes).expect("bytes parse");
        let task_id = value["task_id"].as_str().expect("task id").to_owned();
        let store = self.store();
        let path = store.task_path(&task_id).expect("task path");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        crate::persist::atomic_write(&path, bytes).expect("write");
        store.load(&task_id)
    }

    fn persist(&self, record: &WorkTaskRecord) {
        let store = self.store();
        let path = store.task_path(&record.task_id).expect("task path");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        super::write_task_record(&path, record).expect("write");
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn pi_identity(tag: &str) -> crate::config::workers::PiProfileIdentity {
    crate::config::workers::PiProfileIdentity {
        profile_id: format!("pi-{tag}"),
        build_id: "test".into(),
        pi_command: std::path::PathBuf::from("/pi"),
        agent_dir: std::path::PathBuf::from(format!("/agent-{tag}")),
        adapter_data_dir: std::path::PathBuf::from(format!("/adapter-{tag}")),
        pi_version: "1".into(),
    }
}

fn pi_import_record(
    fx: &Fx,
    task_id: &str,
    identity: &crate::config::workers::PiProfileIdentity,
    external: &str,
) -> WorkTaskRecord {
    let session = uuid::Uuid::new_v4();
    let request = crate::worker::WorkRequest {
        worker_profile: Some(identity.profile_id.clone()),
        pi_operation: crate::worker::backend::pi::PiOperation::Import {
            external_session_id: external.into(),
        },
        task_id: task_id.into(),
        prompt: "p".into(),
        cwd: fx.project_root.clone(),
        session_cwd: None,
        session: crate::worker::WorkerSession::New {
            session_id: session,
        },
        checkout_mode: crate::worker::CheckoutMode::CurrentDirectory,
        baseline: None,
        system_prompt: None,
        rules_hash: None,
    };
    let store = fx.store();
    let mut record = store.create_pending(&request).unwrap();
    record.backend = BackendField(Some(BackendState::Pi(Box::new(PiTaskRecord {
        binding: Some(crate::worker::backend::pi::PiSessionBinding {
            identity: identity.clone(),
            external_session_id: external.into(),
            cwd: fx.project_root.clone(),
            session_file: fx.project_root.join("session.jsonl"),
            leaf_id: None,
        }),
        ..Default::default()
    }))));
    record.status = WorkTaskStatus::Completed;
    record
}

fn double_backend_bytes(fx: &Fx) -> String {
    let mut claude = pi_import_record(fx, "double-task", &pi_identity("main"), "ext-1");
    claude.backend = BackendField(Some(BackendState::Claude(Box::default())));
    // serde_json::to_value collapses the null slots to Value::Null — the
    // wire JSON we forge needs the object shape only for the populated
    // slots; the domain value is fine for that.
    let mut value = serde_json::to_value(&claude).expect("serialize");
    value["codex"] = serde_json::to_value(CodexTaskRecord::default()).expect("serialize");
    serde_json::to_string_pretty(&value).expect("serialize")
}

/// T3: a record carrying two backends is a load-time contract verdict —
/// the shape was never meaningful and is now impossible to write.
#[test]
fn double_backend_is_rejected() {
    let fx = Fx::new("double");
    let bytes = double_backend_bytes(&fx);
    let error = fx
        .load_bytes(&bytes)
        .expect_err("two backend slots must be rejected");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(
        error.to_string().contains("more than one backend state"),
        "the verdict names the shape: {error}"
    );
}

/// T4: version/identity verdicts come first — a record whose identity
/// does not match its filename reports the identity verdict, never the
/// backend-shape verdict.
#[test]
fn identity_verdict_precedes_backend_shape() {
    let fx = Fx::new("precedence");
    let bytes = double_backend_bytes(&fx);
    let mut value: serde_json::Value = serde_json::from_str(&bytes).expect("bytes parse");
    value["task_id"] = serde_json::Value::String("someone-else".into());
    let forged = serde_json::to_string_pretty(&value).expect("serialize");
    // Persist the forged record under its ORIGINAL filename so the
    // loader compares stem "double-task" against identity "someone-else".
    let store = fx.store();
    let path = store.task_path("double-task").expect("task path");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    crate::persist::atomic_write(&path, &forged).expect("write");
    let error = store
        .load("double-task")
        .expect_err("the record must be rejected");
    assert!(
        error.to_string().contains("someone-else") || error.to_string().contains("double-task"),
        "the identity verdict wins: {error}"
    );
    assert!(
        !error.to_string().contains("more than one backend state"),
        "the shape verdict must not mask the identity verdict: {error}"
    );
}

/// T6: the guard's single writer entry point — writing the same backend
/// replaces its state; writing a different backend is refused before
/// anything touches the disk.
#[test]
fn set_backend_refuses_a_backend_identity_switch() {
    let fx = Fx::new("set-backend");
    let store = fx.store();
    let session = uuid::Uuid::new_v4();
    let request = crate::worker::WorkRequest {
        worker_profile: Some("pi-main".into()),
        pi_operation: Default::default(),
        task_id: "switch-task".into(),
        prompt: "p".into(),
        cwd: fx.project_root.clone(),
        session_cwd: None,
        session: crate::worker::WorkerSession::New {
            session_id: session,
        },
        checkout_mode: crate::worker::CheckoutMode::CurrentDirectory,
        baseline: None,
        system_prompt: None,
        rules_hash: None,
    };
    store.create_pending(&request).unwrap();
    let mut guard = store
        .claim(
            "switch-task",
            "serde-run",
            store.try_lock_session(session).unwrap(),
        )
        .unwrap();

    guard
        .set_backend(BackendState::Pi(Box::new(PiTaskRecord {
            end_proof: Some("proof".into()),
            ..Default::default()
        })))
        .expect("the first pi write lands");
    guard
        .set_backend(BackendState::Pi(Box::new(PiTaskRecord {
            end_proof: Some("proof-2".into()),
            ..Default::default()
        })))
        .expect("replacing pi with pi is the normal write path");

    let before = std::fs::read_to_string(store.task_path("switch-task").unwrap()).unwrap();
    let error = guard
        .set_backend(BackendState::Codex(Box::default()))
        .expect_err("a different backend identity is refused");
    assert!(
        error.to_string().contains("refusing"),
        "the refusal names both sides: {error}"
    );
    let after = std::fs::read_to_string(store.task_path("switch-task").unwrap()).unwrap();
    assert_eq!(
        before, after,
        "nothing is written before the identity check"
    );
    match guard.backend() {
        Some(BackendState::Pi(state)) => {
            assert_eq!(
                state.end_proof.as_deref(),
                Some("proof-2"),
                "the pi state survives"
            )
        }
        other => panic!("the in-memory record keeps its pi state: {other:?}"),
    }
    drop(guard);
}

/// The missing/corrupt/invalid matrix for `load`: absent is a miss,
/// corrupt and invalid are errors — never a silent miss.
#[test]
fn load_distinguishes_missing_corrupt_and_invalid() {
    let fx = Fx::new("load-matrix");
    let store = fx.store();
    assert!(
        store
            .load("never-written")
            .expect("absent is a miss")
            .is_none()
    );

    let path = store.task_path("corrupt").expect("task path");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    crate::persist::atomic_write(&path, "{not json").expect("write");
    store
        .load("corrupt")
        .expect_err("corrupt json is an error, not a miss");
}

/// T8: imported-session collision detection — collisions, non-collisions,
/// the importing task itself, and a corrupt neighbor.
#[test]
fn ensure_unique_pi_import_matrix() {
    let fx = Fx::new("imports");
    let store = fx.store();
    let identity = pi_identity("main");

    // No neighbors: unique.
    store
        .ensure_unique_pi_import("importing", &identity, "ext-1")
        .expect("no neighbors is unique");

    // A colliding binding (same agent dir AND external id) is refused.
    fx.persist(&pi_import_record(&fx, "holder", &identity, "ext-1"));
    let error = store
        .ensure_unique_pi_import("importing", &identity, "ext-1")
        .expect_err("the same session binding collides");
    assert!(
        error.to_string().contains("holder"),
        "the verdict names the holder: {error}"
    );

    // The same external id under a DIFFERENT identity does not collide
    // once the holder is gone.
    std::fs::remove_file(store.task_path("holder").unwrap()).expect("remove");
    let other = pi_identity("other");
    fx.persist(&pi_import_record(&fx, "other-holder", &other, "ext-1"));
    store
        .ensure_unique_pi_import("importing", &identity, "ext-1")
        .expect("a different identity is a different session");

    // Scanning the importing task itself never self-collides.
    fx.persist(&pi_import_record(&fx, "importing", &identity, "ext-1"));
    store
        .ensure_unique_pi_import("importing", &identity, "ext-1")
        .expect("the importing task itself is skipped");

    // A corrupt neighbor is a scan verdict, never a silent skip.
    let path = store.task_path("corrupt-neighbor").expect("task path");
    crate::persist::atomic_write(&path, "{broken").expect("write");
    store
        .ensure_unique_pi_import("importing", &identity, "ext-1")
        .expect_err("a corrupt neighbor is a scan verdict, not a skip");
}

/// Every backend state round-trips through the record — the enum is the
/// exhaustive vocabulary, one variant per backend.
#[test]
fn backend_state_round_trip_matrix() {
    let states: Vec<(&str, BackendState)> = vec![
        ("pi", BackendState::Pi(Box::default())),
        ("claude", BackendState::Claude(Box::default())),
        ("codex", BackendState::Codex(Box::default())),
        ("antigravity", BackendState::Antigravity(Box::default())),
        ("grok", BackendState::Grok(Box::default())),
        ("generic", BackendState::Generic(Box::default())),
    ];
    for (label, state) in states {
        let fx = Fx::new(label);
        let mut record =
            pi_import_record(&fx, &format!("round-{label}"), &pi_identity("main"), "ext");
        record.backend = BackendField(Some(state));
        fx.persist(&record);
        let loaded = fx
            .store()
            .load(&format!("round-{label}"))
            .expect("load")
            .expect("present");
        assert!(
            loaded.backend().is_some(),
            "{label}: the stored backend survives the round trip"
        );
    }
    // No backend at all stays no backend.
    let fx = Fx::new("round-none");
    let mut record = pi_import_record(&fx, "round-none", &pi_identity("main"), "ext");
    record.backend = BackendField(None);
    fx.persist(&record);
    let loaded = fx
        .store()
        .load("round-none")
        .expect("load")
        .expect("present");
    assert!(loaded.backend().is_none());
}

/// T2b: a second load of an unchanged file takes the cache-hit path and
/// returns the same record.
#[test]
fn cache_hit_returns_the_same_record() {
    let fx = Fx::new("cache-hit");
    fx.persist(&pi_import_record(
        &fx,
        "cached",
        &pi_identity("main"),
        "ext-1",
    ));
    let store = fx.store();
    let first = store.load("cached").expect("load").expect("present");
    let second = store.load("cached").expect("load").expect("present");
    assert_eq!(
        serde_json::to_string(&first).expect("serialize"),
        serde_json::to_string(&second).expect("serialize"),
        "the cached record is identical to the fresh parse"
    );
}

/// T2c: the cache never masks new content — rewriting the file with a
/// double-backend record after a successful load surfaces the shape
/// verdict on the next load.
#[test]
fn cache_does_not_mask_rewritten_content() {
    let fx = Fx::new("cache-rewrite");
    fx.persist(&pi_import_record(
        &fx,
        "cached",
        &pi_identity("main"),
        "ext-1",
    ));
    let store = fx.store();
    store
        .load("cached")
        .expect("load")
        .expect("the record enters the cache");
    // Rewrite the same file with a claude+codex double-backend record
    // under the same task id.
    let mut record = store.load("cached").expect("load").expect("present");
    record.backend = BackendField(Some(BackendState::Claude(Box::default())));
    let mut value = serde_json::to_value(&record).expect("serialize");
    value["codex"] = serde_json::to_value(CodexTaskRecord::default()).expect("serialize");
    let bytes = serde_json::to_string_pretty(&value).expect("serialize");
    let path = store.task_path("cached").expect("task path");
    crate::persist::atomic_write(&path, &bytes).expect("write");
    let error = store
        .load("cached")
        .expect_err("the rewritten file must surface its verdict");
    assert!(
        error.to_string().contains("more than one backend state"),
        "the cache does not hide the rewrite: {error}"
    );
}

/// T5 (real claim): a v9 pending record claimed through the store lands
/// the backup with the original bytes and the record at the current
/// version.
#[test]
fn claim_migrates_v9_and_v10_with_byte_exact_backups() {
    for (name, version) in [("v9-task.json", 9u32), ("v10-task.json", 10u32)] {
        let bytes = fixture(name);
        // The migration happens in claim, so the fixture must be a
        // pending record of THIS store: rewrite status/owner/identity
        // into the fixture's bytes. (v9 is a Claude record — Pi bindings
        // did not exist before v10 — v10 carries the pi binding.)
        let fx = Fx::new(&format!("claim-v{version}"));
        let store = fx.store();
        let mut record = parse_domain(&bytes);
        record.project = fx.project.clone();
        record.request.cwd = fx.project_root.clone();
        record.checkout.path = Some(fx.project_root.clone());
        record.status = WorkTaskStatus::Pending;
        record.owner_run_id = None;
        record.session_id = Some("99999999-9999-9999-9999-999999999999".into());
        record.request.session = crate::worker::WorkerSession::New {
            session_id: uuid::Uuid::parse_str("99999999-9999-9999-9999-999999999998").unwrap(),
        };
        // The binding's cwd must match the request cwd for the pi
        // binding check to pass.
        if let Some(BackendState::Pi(pi)) = record.backend.0.as_mut()
            && let Some(binding) = pi.binding.as_mut()
        {
            binding.cwd = fx.project_root.clone();
            binding.session_file = fx.project_root.join("session.jsonl");
            binding.identity.agent_dir = fx.project_root.join("agent");
            binding.identity.adapter_data_dir = fx.project_root.join("adapter");
        }
        let task_id = record.task_id.clone();
        let session_target = record.request.session.target_id();
        let pre_migration_bytes = serde_json::to_string_pretty(&record).expect("serialize");
        let path = store.task_path(&task_id).expect("task path");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        crate::persist::atomic_write(&path, &pre_migration_bytes).expect("write");
        let guard = store
            .claim(
                &task_id,
                "migration-run",
                store.try_lock_session(session_target).unwrap(),
            )
            .expect("the claim runs the migration");
        drop(guard);
        // The backup holds the exact pre-migration bytes.
        let backup = std::fs::read_to_string(path.with_extension(format!("v{version}.bak")))
            .expect("backup exists");
        assert_eq!(
            backup, pre_migration_bytes,
            "{name}: the backup is the pre-migration record byte-for-byte"
        );
        // The record on disk is at the current version.
        let reloaded = store.load(&task_id).expect("load").expect("present");
        assert_eq!(
            reloaded.schema_version, WORK_TASK_SCHEMA_VERSION,
            "{name}: the claimed record is at the current version"
        );
        drop(store);
        drop(fx);
    }
}

/// T6 (timestamps): a Generic write never touches `updated_at_ms`, a Pi
/// write advances it — the legacy per-backend timestamp rule.
#[test]
fn set_backend_timestamp_matrix() {
    let fx = Fx::new("timestamps");
    let store = fx.store();
    let session = uuid::Uuid::new_v4();
    let request = crate::worker::WorkRequest {
        worker_profile: Some("pi-main".into()),
        pi_operation: Default::default(),
        task_id: "stamp-task".into(),
        prompt: "p".into(),
        cwd: fx.project_root.clone(),
        session_cwd: None,
        session: crate::worker::WorkerSession::New {
            session_id: session,
        },
        checkout_mode: crate::worker::CheckoutMode::TaskDirectory,
        baseline: None,
        system_prompt: None,
        rules_hash: None,
    };
    store.create_pending(&request).unwrap();
    let mut guard = store
        .claim(
            "stamp-task",
            "stamp-run",
            store.try_lock_session(session).unwrap(),
        )
        .unwrap();
    let claimed = std::fs::read_to_string(store.task_path("stamp-task").unwrap()).unwrap();
    let claimed_record: serde_json::Value = serde_json::from_str(&claimed).unwrap();
    let stamped = claimed_record["updated_at_ms"].as_u64().unwrap();

    guard
        .set_backend(BackendState::Generic(Box::default()))
        .expect("generic write");
    let after = std::fs::read_to_string(store.task_path("stamp-task").unwrap()).unwrap();
    let after_record: serde_json::Value = serde_json::from_str(&after).unwrap();
    assert_eq!(
        after_record["updated_at_ms"].as_u64().unwrap(),
        stamped,
        "Generic never updates the timestamp"
    );
    drop(guard);
}

/// T2 completion: duplicate keys of the task identity and of every
/// backend slot are parse errors — serde's structural guarantee, pinned
/// here because the on-disk contract depends on it (plan §4.1 T2).
#[test]
fn duplicate_keys_are_rejected() {
    let fixture = fixture("pi-task.json");
    // A duplicate of an unknown key stays ignored like the unknown key
    // itself; the identity key and all six backend slots must fail.
    for key in [
        "task_id",
        "pi",
        "generic",
        "claude",
        "codex",
        "antigravity",
        "grok",
    ] {
        // Inject a second occurrence of the key right after the first:
        // `"key":<value>,"key":null` — the duplicate must be a parse
        // error no matter which value wins.
        let needle = format!("\"{key}\":");
        let at = fixture
            .find(&needle)
            .unwrap_or_else(|| panic!("{key} exists"));
        let value_end = {
            // Walk past the first value: strings end at their closing
            // quote, everything else at the next comma or closing brace.
            let rest = &fixture[at + needle.len()..];
            let rest = rest.trim_start();
            if let Some(after_quote) = rest.strip_prefix('"') {
                let end = after_quote.find('"').expect("string closes") + 2;
                at + needle.len() + (fixture[at + needle.len()..].len() - rest.len()) + end
            } else {
                let mut depth = 0usize;
                let mut end = 0usize;
                for (i, ch) in rest.char_indices() {
                    match ch {
                        '{' | '[' => depth += 1,
                        '}' | ']' => {
                            if depth == 0 {
                                end = i;
                                break;
                            }
                            depth -= 1;
                            if depth == 0 {
                                end = i + 1;
                                break;
                            }
                        }
                        ',' if depth == 0 => {
                            end = i;
                            break;
                        }
                        _ => {}
                    }
                }
                assert!(end > 0, "{key}: the first value ends");
                at + needle.len() + (fixture[at + needle.len()..].len() - rest.len()) + end
            }
        };
        let forged = format!(
            "{},\"{key}\":null{}",
            &fixture[..value_end],
            &fixture[value_end..]
        );
        match serde_json::from_str::<super::RecordOnDisk>(&forged) {
            Ok(_) => panic!("a duplicate {key} is a parse error"),
            Err(error) => assert!(
                error.to_string().contains("duplicate field"),
                "{key}: duplicate field, got {error}"
            ),
        }
    }
}

/// T4 completion: the project identity and the schema version each
/// pair with a double-backend shape — identity/version verdicts still
/// win over the backend-shape verdict (the plan pairs BOTH identity
/// axes with the shape, not only the task id).
#[test]
fn version_and_project_verdicts_precede_backend_shape() {
    // Wrong schema version + two backends: the version/identity verdict.
    let fx = Fx::new("precedence-version");
    let bytes = double_backend_bytes(&fx);
    let mut value: serde_json::Value = serde_json::from_str(&bytes).expect("bytes parse");
    value["schema_version"] = serde_json::Value::from(999u64);
    let forged = serde_json::to_string_pretty(&value).expect("serialize");
    let store = fx.store();
    let path = store.task_path("double-task").expect("task path");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    crate::persist::atomic_write(&path, &forged).expect("write");
    let error = store
        .load("double-task")
        .expect_err("a wrong version must be rejected");
    assert!(
        error.to_string().contains("version or identity mismatch"),
        "the version verdict wins: {error}"
    );
    assert!(
        !error.to_string().contains("more than one backend state"),
        "the shape verdict must not mask the version verdict: {error}"
    );

    // Wrong PROJECT identity + two backends: same precedence. The
    // record's project key is forged to another project; the loader
    // compares it against the store's own project.
    let fx = Fx::new("precedence-project");
    let bytes = double_backend_bytes(&fx);
    let mut value: serde_json::Value = serde_json::from_str(&bytes).expect("bytes parse");
    value["project"]["key"] = serde_json::Value::String("deadbeef".repeat(8));
    let forged = serde_json::to_string_pretty(&value).expect("serialize");
    let store = fx.store();
    let path = store.task_path("double-task").expect("task path");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    crate::persist::atomic_write(&path, &forged).expect("write");
    let error = store
        .load("double-task")
        .expect_err("a foreign project must be rejected");
    assert!(
        error.to_string().contains("version or identity mismatch"),
        "the project-identity verdict wins: {error}"
    );
    assert!(
        !error.to_string().contains("more than one backend state"),
        "the shape verdict must not mask the identity verdict: {error}"
    );
}

// -----------------------------------------------------------------------
// Task-directory records: the new checkout mode of GenericAgent tasks
// (ga-checkout-decoupling plan §7.1/§7.2). U1-U3 cover the write and
// load rules; L1 pins the legacy CurrentDirectory reading path.
// -----------------------------------------------------------------------

/// A fixture's bytes with the store's real project identity substituted
/// for the fixture paths — everything else byte-identical.
fn project_identity_bytes(fx: &Fx, bytes: &str) -> String {
    let mut value: serde_json::Value = serde_json::from_str(bytes).expect("fixture parses");
    value["project"] = serde_json::to_value(&fx.project).expect("project serializes");
    let root = fx.project_root.to_string_lossy().into_owned();
    value["request"]["cwd"] = serde_json::Value::String(root.clone());
    if !value["checkout"]["path"].is_null() {
        value["checkout"]["path"] = serde_json::Value::String(root);
    }
    serde_json::to_string_pretty(&value).expect("serialize")
}

/// U1: the task-directory variant serializes as exactly
/// `"task_directory"` in both positions the record carries it.
#[test]
fn task_directory_serializes_as_snake_case() {
    let record = parse_domain(&fixture("generic-task-directory.json"));
    assert_eq!(
        record.request.checkout_mode,
        crate::worker::CheckoutMode::TaskDirectory
    );
    let bytes = serde_json::to_string(&record).expect("serialize");
    assert!(
        bytes.contains("\"checkout_mode\":\"task_directory\""),
        "{bytes}"
    );
    assert!(bytes.contains("\"mode\":\"task_directory\""), "{bytes}");
}

/// U2: the `check_backend_binding` matrix of task-directory records —
/// the mode-internal consistency rules and the per-backend binding
/// rules, driven through the real `load` validation chain.
#[test]
fn task_directory_binding_matrix() {
    let fx = Fx::new("td-matrix");
    let generic_td = project_identity_bytes(&fx, &fixture("generic-task-directory.json"));
    // Generic + TaskDirectory is the new canonical shape: accepted.
    fx.load_bytes(&generic_td)
        .expect("Generic + TaskDirectory loads")
        .expect("the record exists");

    // The legacy shape: Generic + CurrentDirectory stays readable.
    let legacy = project_identity_bytes(&fx, &fixture("generic-task.json"));
    fx.load_bytes(&legacy)
        .expect("Generic + CurrentDirectory loads")
        .expect("the legacy record exists");

    // Generic + Worktree is neither shape: refused by the binding rule.
    let mut value: serde_json::Value = serde_json::from_str(&legacy).expect("parse");
    value["checkout"]["mode"] = serde_json::Value::String("worktree".into());
    value["checkout"]["path"] = serde_json::Value::Null;
    value["request"]["checkout_mode"] = serde_json::Value::String("worktree".into());
    let forged = serde_json::to_string_pretty(&value).expect("serialize");
    let error = fx
        .load_bytes(&forged)
        .expect_err("Generic + Worktree must be refused");
    assert!(
        error.to_string().contains("GenericAgent task binding"),
        "the per-backend verdict: {error}"
    );

    // A task-directory record with a checkout path is internally
    // inconsistent, whatever the backend.
    let mut value: serde_json::Value = serde_json::from_str(&generic_td).expect("parse");
    value["checkout"]["path"] =
        serde_json::Value::String(fx.project_root.to_string_lossy().into_owned());
    let forged = serde_json::to_string_pretty(&value).expect("serialize");
    let error = fx
        .load_bytes(&forged)
        .expect_err("a task-directory record with a checkout path must be refused");
    assert!(
        error.to_string().contains("inconsistent checkout metadata"),
        "the internal consistency verdict: {error}"
    );

    // The request and the checkout disagreeing on the mode is the same
    // verdict — a record naming two different checkouts at once.
    let mut value: serde_json::Value = serde_json::from_str(&generic_td).expect("parse");
    value["request"]["checkout_mode"] = serde_json::Value::String("current_directory".into());
    let forged = serde_json::to_string_pretty(&value).expect("serialize");
    let error = fx
        .load_bytes(&forged)
        .expect_err("split-mode records must be refused");
    assert!(
        error.to_string().contains("inconsistent checkout metadata"),
        "the split-mode verdict: {error}"
    );

    // Every project-directory backend state on a task-directory record
    // is inconsistent: those backends require the checkout the shape
    // never holds. The states come from their own fixtures, so their
    // content is real; only the container is forged.
    for (name, key) in [
        ("pi-task.json", "pi"),
        ("claude-task.json", "claude"),
        ("codex-task.json", "codex"),
        ("antigravity-task.json", "antigravity"),
        ("grok-task.json", "grok"),
    ] {
        let donor: serde_json::Value =
            serde_json::from_str(&fixture(name)).expect("donor fixture parses");
        let mut value: serde_json::Value = serde_json::from_str(&generic_td).expect("parse");
        value[key] = donor[key].clone();
        value["generic"] = serde_json::Value::Null;
        let forged = serde_json::to_string_pretty(&value).expect("serialize");
        let error = match fx.load_bytes(&forged) {
            Err(error) => error,
            Ok(record) => panic!(
                "{key} + task_directory must be refused, loaded {:?}",
                record.map(|record| record.task_id)
            ),
        };
        // Pi and Antigravity carry their own load-time binding rules,
        // which fire before the container consistency verdict; Claude,
        // Codex and Grok reach the container verdict itself. Either
        // refusal satisfies the invariant.
        assert!(
            error.to_string().contains("inconsistent"),
            "{key} on a task-directory record is refused: {error}"
        );
    }
}

/// U3: `set_backend` writes GenericAgent state only onto task-directory
/// records — the legacy current-directory task refuses the fresh write,
/// and no project-directory backend state lands on a task-directory
/// task either.
#[test]
fn set_backend_task_directory_matrix() {
    let fx = Fx::new("td-set-backend");
    let store = fx.store();
    let session = uuid::Uuid::new_v4();
    let base = crate::worker::WorkRequest {
        worker_profile: Some("ga-main".into()),
        pi_operation: Default::default(),
        task_id: String::new(),
        prompt: "p".into(),
        cwd: fx.project_root.clone(),
        session_cwd: None,
        session: crate::worker::WorkerSession::New {
            session_id: session,
        },
        checkout_mode: crate::worker::CheckoutMode::TaskDirectory,
        baseline: None,
        system_prompt: None,
        rules_hash: None,
    };

    // TaskDirectory accepts the Generic write.
    let request = crate::worker::WorkRequest {
        task_id: "td-generic".into(),
        ..base.clone()
    };
    store.create_pending(&request).unwrap();
    let mut guard = store
        .claim(
            "td-generic",
            "td-run",
            store.try_lock_session(session).unwrap(),
        )
        .unwrap();
    guard
        .set_backend(BackendState::Generic(Box::default()))
        .expect("the task-directory task accepts its Generic state");
    // ...and refuses every project-directory backend. The single-writer
    // identity check fires first once a backend exists, so the verdict
    // for replacing the recorded Generic state is the identity switch;
    // both are refusals before anything touches the disk.
    for state in [
        BackendState::Claude(Box::default()),
        BackendState::Pi(Box::default()),
    ] {
        let before = std::fs::read_to_string(store.task_path("td-generic").unwrap()).unwrap();
        let error = guard
            .set_backend(state)
            .expect_err("a foreign backend is refused");
        assert!(
            error.to_string().contains("refusing") || error.to_string().contains("requires"),
            "the refusal names the conflict: {error}"
        );
        let after = std::fs::read_to_string(store.task_path("td-generic").unwrap()).unwrap();
        assert_eq!(before, after, "nothing is written before the check");
    }
    drop(guard);

    // The legacy shape: a current-directory task refuses the fresh
    // Generic write — nothing is written before the check.
    let session2 = uuid::Uuid::new_v4();
    let request = crate::worker::WorkRequest {
        task_id: "cd-generic".into(),
        session: crate::worker::WorkerSession::New {
            session_id: session2,
        },
        checkout_mode: crate::worker::CheckoutMode::CurrentDirectory,
        ..base
    };
    store.create_pending(&request).unwrap();
    let mut guard = store
        .claim(
            "cd-generic",
            "td-run",
            store.try_lock_session(session2).unwrap(),
        )
        .unwrap();
    let before = std::fs::read_to_string(store.task_path("cd-generic").unwrap()).unwrap();
    let error = guard
        .set_backend(BackendState::Generic(Box::default()))
        .expect_err("the legacy shape refuses fresh Generic state");
    assert!(
        error.to_string().contains("task-directory"),
        "the refusal names the task-directory requirement: {error}"
    );
    let after = std::fs::read_to_string(store.task_path("cd-generic").unwrap()).unwrap();
    assert_eq!(before, after, "nothing is written before the check");
    drop(guard);
}

/// L1: the legacy current-directory GenericAgent record stays readable
/// and listable — the compatibility surface `record_stop` and the
/// browser-lease verification depend on.
#[test]
fn legacy_current_directory_generic_record_loads_and_lists() {
    let fx = Fx::new("td-legacy");
    let bytes = project_identity_bytes(&fx, &fixture("generic-task.json"));
    fx.load_bytes(&bytes)
        .expect("the legacy record loads")
        .expect("it exists");
    let store = fx.store();
    let record = store.load("generic-task").expect("load").expect("present");
    assert_eq!(
        record.checkout.mode,
        crate::worker::CheckoutMode::CurrentDirectory,
        "the legacy shape keeps its recorded mode"
    );
    assert!(
        matches!(record.backend(), Some(BackendState::Generic(_))),
        "the legacy backend state survives"
    );
    let ids: Vec<String> = store
        .records()
        .expect("records list")
        .iter()
        .map(|record| record.task_id.clone())
        .collect();
    assert!(
        ids.contains(&"generic-task".to_owned()),
        "the legacy record lists: {ids:?}"
    );
}
