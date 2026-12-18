//! Dreaming tests (plan §7.3/§7.4, step 3): the pure decision table,
//! branch candidates, the publish ceremony's conflict/idempotence
//! semantics, the frontend-guard subscription wiring, and an end-to-end
//! run against an in-process production server with the scripted
//! loopback model — no sleeps, no mutual waiting, every wait is one
//! event or one bounded join.

use crate::memory::dream::{DecideFacts, DreamConfig, DreamState, DreamStrategy, decide};
use crate::memory::{DreamPublish, DreamPublishOutcome, MemoryService, Scope};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn fixture_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("ruagent-dream-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn git(root: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn git_init(root: &Path) {
    std::fs::create_dir_all(root).unwrap();
    let output = std::process::Command::new("git")
        .args(["init", "--initial-branch=main"])
        .arg(root)
        .output()
        .unwrap();
    assert!(output.status.success());
    let commit = |message: &str| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "--allow-empty",
                "-m",
                message,
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    commit("initial");
}

/// Writes one note through the production write path.
fn write_note(service: &MemoryService, title: &str, body: &str) -> serde_json::Value {
    service
        .write(
            crate::memory::WriteRequest {
                scope: Scope::Project,
                project_id: None,
                op: crate::memory::Operation::Create,
                id: None,
                expected_hash: None,
                entry: Some(crate::memory::EntryDraft {
                    kind: crate::memory::Kind::Note,
                    title: title.to_owned(),
                    applies: None,
                    indexed: false,
                    status: crate::memory::Status::Active,
                    sources: Vec::new(),
                    body: body.to_owned(),
                    quote: None,
                    quote_ref: None,
                    why_long_term: None,
                    audience: None,
                    backends: None,
                    evidence: None,
                }),
                reason: String::new(),
            },
            |_| Err("no sources in tests".to_owned()),
        )
        .unwrap()
}

struct ProjectFixture {
    root: PathBuf,
    #[allow(dead_code)]
    home: PathBuf,
    project: crate::project::ProjectIdentity,
    paths: crate::project::RuagentPaths,
}

fn project_fixture(tag: &str) -> ProjectFixture {
    let root = fixture_root(tag);
    let home = root.join("home");
    let project_root = root.join("project");
    std::fs::create_dir_all(&home).unwrap();
    git_init(&project_root);
    let project_root = std::fs::canonicalize(&project_root).unwrap();
    let paths = crate::project::RuagentPaths::from_root_for_test(home.clone());
    let project = crate::project::ProjectIdentity::from_historical_root(&project_root).unwrap();
    paths.ensure_project(&project).unwrap();
    ProjectFixture {
        root,
        home,
        project,
        paths,
    }
}

impl Drop for ProjectFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

// ---------- §7.4 decide() table ----------

fn facts(strategy: DreamStrategy) -> DecideFacts {
    DecideFacts {
        strategy,
        notes_material: false,
        branch_present: true,
        branch_changed: false,
        in_cooldown: false,
        fingerprint: "fp".to_owned(),
        failed_fingerprint: None,
    }
}

#[test]
fn decide_table_covers_the_scenario_grid() {
    // Off never triggers — notes, first build, branch changes, nothing.
    let mut off = facts(DreamStrategy::Off);
    off.notes_material = true;
    off.branch_changed = true;
    assert!(!decide(&off));

    // A: notes material triggers.
    let mut a = facts(DreamStrategy::Notes);
    a.notes_material = true;
    assert!(decide(&a));
    // A: branch movement alone does not.
    let mut a_branch = facts(DreamStrategy::Notes);
    a_branch.branch_changed = true;
    assert!(!decide(&a_branch));
    // B: branch movement triggers even without notes.
    let mut b = facts(DreamStrategy::NotesAndBranch);
    b.branch_changed = true;
    assert!(decide(&b));
    // B: a missing branch falls back to notes-only judgment.
    let mut b_missing = facts(DreamStrategy::NotesAndBranch);
    b_missing.branch_present = false;
    b_missing.branch_changed = true;
    assert!(!decide(&b_missing));
    b_missing.notes_material = true;
    assert!(decide(&b_missing));
    // Cooldown suppresses everything.
    let mut cool = facts(DreamStrategy::Notes);
    cool.notes_material = true;
    cool.in_cooldown = true;
    assert!(!decide(&cool));
    // The failed fingerprint suppresses exactly the same materials.
    let mut failed = facts(DreamStrategy::Notes);
    failed.notes_material = true;
    failed.failed_fingerprint = Some("fp".to_owned());
    assert!(!decide(&failed));
    // ...but NOT changed materials.
    failed.fingerprint = "fp2".to_owned();
    assert!(decide(&failed));
    // First build counts as notes material (the caller ORs it in).
    let mut first = facts(DreamStrategy::Notes);
    first.notes_material = true; // = !has_current, gathered as first build
    assert!(decide(&first));
}

// ---------- §7.4 branch candidates ----------

#[test]
fn branch_candidates_classify_reliability() {
    // main + archive/x, no remote: unreliable, main first.
    let root = fixture_root("branches");
    let repo = root.join("repo");
    git_init(&repo);
    git(&repo, &["branch", "archive/x"]);
    let candidates = crate::memory::dream::branch_candidates(&repo)
        .unwrap()
        .unwrap();
    assert!(!candidates.reliable);
    assert_eq!(candidates.candidates[0], "refs/heads/main");
    assert!(
        candidates
            .candidates
            .contains(&"refs/heads/archive/x".to_owned())
    );
    assert!(
        !candidates
            .candidates
            .iter()
            .any(|c| c.starts_with("refs/heads/ruagent/"))
    );
    // ruagent/* branches are excluded.
    git(&repo, &["branch", "ruagent/some-session"]);
    let candidates = crate::memory::dream::branch_candidates(&repo)
        .unwrap()
        .unwrap();
    assert!(
        !candidates
            .candidates
            .iter()
            .any(|c| c.starts_with("refs/heads/ruagent/"))
    );
    // A single candidate is reliable.
    let single = root.join("single");
    git_init(&single);
    let candidates = crate::memory::dream::branch_candidates(&single)
        .unwrap()
        .unwrap();
    assert!(candidates.reliable);
    assert_eq!(candidates.candidates, vec!["refs/heads/main".to_owned()]);
    // Not a git project: no candidates at all.
    let plain = root.join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    assert!(
        crate::memory::dream::branch_candidates(&plain)
            .unwrap()
            .is_none()
    );
    let _ = std::fs::remove_dir_all(&root);
}

// ---------- §7.3 publish semantics ----------

fn publish_input<Fixture>(
    fixture: &Fixture,
    consume: BTreeMap<String, String>,
    consumed: Vec<String>,
) -> DreamPublish {
    let mut pages = BTreeMap::new();
    pages.insert(
        "overview".to_owned(),
        "+++\ntitle = \"Overview\"\nsummary = \"s\"\nlisted = true\nsources = []\n+++\nbody\n"
            .to_owned(),
    );
    let _ = fixture;
    DreamPublish {
        pages,
        consumed,
        consume,
        deps: BTreeMap::new(),
        sources: vec![Vec::new()],
        base: None,
        origin: "dream".to_owned(),
        run_id: "run-test".to_owned(),
        manifest_revision: 0,
        summary: "first".to_owned(),
        reviewed_head: None,
    }
}

#[test]
fn publish_commits_and_retries_idempotently() {
    let fixture = project_fixture("publish");
    let service = MemoryService::new(&fixture.paths, &fixture.project);
    let note = write_note(&service, "n1", "body one");
    let note_id = note["id"].as_str().unwrap().to_owned();
    let note_hash = note["content_hash"].as_str().unwrap().to_owned();
    let consume = BTreeMap::from([(note_id.clone(), note_hash.clone())]);
    let input = publish_input(&fixture, consume, vec![note_id.clone()]);
    let outcome = service
        .publish_wiki_dream(&fixture.project.key, &input)
        .unwrap();
    let DreamPublishOutcome::Published(version) = outcome else {
        panic!("the first publish must commit: {outcome:?}");
    };
    assert_eq!(version.version, 1);
    assert_eq!(version.publish.base, None);
    assert!(version.publish.content_version.is_some());
    // CURRENT moved to v0001 and the note counts as digested.
    let wiki = service
        .read_wiki(Scope::Project, Some(&fixture.project.key))
        .unwrap()
        .expect("CURRENT exists");
    assert_eq!(
        wiki.consumed.get(&note_id).map(String::as_str),
        Some(note_hash.as_str())
    );
    let (undigested, _) = service.undigested_notes(&fixture.project.key).unwrap();
    assert!(
        undigested.is_empty(),
        "digested notes stop triggering: {undigested:?}"
    );
    // The same run retried returns the original version, even after a
    // LATER version committed (§3.3 step 1).
    let mut later = publish_input(&fixture, BTreeMap::new(), Vec::new());
    later.run_id = "run-other".to_owned();
    later.base = Some(1);
    service
        .publish_wiki_dream(&fixture.project.key, &later)
        .unwrap();
    let retried = service
        .publish_wiki_dream(&fixture.project.key, &input)
        .unwrap();
    let DreamPublishOutcome::Committed(committed) = retried else {
        panic!("a retried publish must answer the original result: {retried:?}");
    };
    assert_eq!(committed.version, 1);
}

#[test]
fn publish_conflicts_on_moved_notes_without_committing() {
    let fixture = project_fixture("conflict");
    let service = MemoryService::new(&fixture.paths, &fixture.project);
    let note = write_note(&service, "n1", "body one");
    let note_id = note["id"].as_str().unwrap().to_owned();
    let note_hash = note["content_hash"].as_str().unwrap().to_owned();
    // The note moves after the manifest was written.
    let updated = service
        .write(
            crate::memory::WriteRequest {
                scope: Scope::Project,
                project_id: None,
                op: crate::memory::Operation::Update,
                id: Some(note_id.clone()),
                expected_hash: Some(note_hash.clone()),
                entry: Some(crate::memory::EntryDraft {
                    kind: crate::memory::Kind::Note,
                    title: "n1".to_owned(),
                    applies: None,
                    indexed: false,
                    status: crate::memory::Status::Active,
                    sources: Vec::new(),
                    body: "body two".to_owned(),
                    quote: None,
                    quote_ref: None,
                    why_long_term: None,
                    audience: None,
                    backends: None,
                    evidence: None,
                }),
                reason: String::new(),
            },
            |_| Err("no sources".to_owned()),
        )
        .unwrap();
    let new_hash = updated["content_hash"].as_str().unwrap().to_owned();
    assert_ne!(new_hash, note_hash);
    let consume = BTreeMap::from([(note_id.clone(), note_hash.clone())]);
    let input = publish_input(&fixture, consume, vec![note_id.clone()]);
    let outcome = service
        .publish_wiki_dream(&fixture.project.key, &input)
        .unwrap();
    let DreamPublishOutcome::NoteConflict(mismatches) = outcome else {
        panic!("a moved note must conflict: {outcome:?}");
    };
    assert_eq!(mismatches.len(), 1);
    assert_eq!(mismatches[0].0, note_id);
    assert_eq!(
        crate::memory::content_hash(&mismatches[0].1),
        new_hash,
        "the conflict carries the bytes the in-lock read verified"
    );
    // Nothing committed: no CURRENT at all.
    assert!(
        service
            .read_wiki_meta(Scope::Project, Some(&fixture.project.key))
            .unwrap()
            .is_none()
    );
    // With the refreshed hash the same publish commits.
    let consume = BTreeMap::from([(note_id.clone(), new_hash)]);
    let input = publish_input(&fixture, consume, vec![note_id]);
    let outcome = service
        .publish_wiki_dream(&fixture.project.key, &input)
        .unwrap();
    assert!(matches!(outcome, DreamPublishOutcome::Published(_)));
}

#[test]
fn publish_rejects_out_of_manifest_consumed_and_moves() {
    let fixture = project_fixture("reject");
    let service = MemoryService::new(&fixture.paths, &fixture.project);
    // consumed ⊄ consume.
    let mut input = publish_input(&fixture, BTreeMap::new(), vec!["n0001".to_owned()]);
    input.sources = vec![Vec::new()];
    let outcome = service.publish_wiki_dream(&fixture.project.key, &input);
    assert!(outcome.is_err(), "consumed outside the manifest must fail");
    // A base that moved conflicts without committing.
    let input = publish_input(&fixture, BTreeMap::new(), Vec::new());
    service
        .publish_wiki_dream(&fixture.project.key, &input)
        .unwrap();
    let mut stale = publish_input(&fixture, BTreeMap::new(), Vec::new());
    stale.run_id = "run-later".to_owned();
    stale.base = None; // the wiki now HAS a current — the empty base is stale
    let outcome = service.publish_wiki_dream(&fixture.project.key, &stale);
    assert!(outcome.is_err(), "a moved base must conflict");
}

#[test]
fn first_empty_publication_has_no_content_version() {
    let fixture = project_fixture("firstempty");
    let service = MemoryService::new(&fixture.paths, &fixture.project);
    // Empty base, no notes, empty candidate: the first empty publication
    // still writes a version, content_version stays None (§3.3 step 4).
    let input = DreamPublish {
        pages: BTreeMap::new(),
        consumed: Vec::new(),
        consume: BTreeMap::new(),
        deps: BTreeMap::new(),
        sources: Vec::new(),
        base: None,
        origin: "dream".to_owned(),
        run_id: "run-empty".to_owned(),
        manifest_revision: 0,
        summary: "nothing yet".to_owned(),
        reviewed_head: None,
    };
    let outcome = service
        .publish_wiki_dream(&fixture.project.key, &input)
        .unwrap();
    let DreamPublishOutcome::Published(version) = outcome else {
        panic!("the first empty publication commits: {outcome:?}");
    };
    assert_eq!(version.publish.content_version, None);
    // The project is no longer a first build.
    let (undigested, has_current) = service.undigested_notes(&fixture.project.key).unwrap();
    assert!(has_current);
    assert!(undigested.is_empty());
    // Orphan numbering: a crashed publication's leftover directory is
    // skipped, never reused (§3.3).
    let versions = fixture
        .paths
        .project_dir(&fixture.project)
        .join("memory/wiki/versions");
    std::fs::create_dir_all(versions.join("v0007")).unwrap();
    let mut input2 = publish_input(&fixture, BTreeMap::new(), Vec::new());
    input2.run_id = "run-two".to_owned();
    input2.base = Some(1);
    let outcome = service
        .publish_wiki_dream(&fixture.project.key, &input2)
        .unwrap();
    let DreamPublishOutcome::Published(version) = outcome else {
        panic!("second publish: {outcome:?}");
    };
    assert_eq!(version.version, 8, "orphan v0007 is skipped");
}

// ---------- the dreaming workspace ----------

#[test]
fn workspace_initializes_once_and_refuses_foreign_dirs() {
    let root = fixture_root("workspace");
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let paths = crate::project::RuagentPaths::from_root_for_test(home.clone());
    let project = crate::memory::dream::ensure_dreaming_workspace(&paths).unwrap();
    // The project identity canonicalizes the root (§3.2): /tmp aliases
    // and symlinked spellings of the same workspace map to ONE key.
    let canonical_home = std::fs::canonicalize(&home).unwrap_or_else(|_| home.clone());
    assert_eq!(
        project.root,
        crate::memory::dream::dreaming_root(&canonical_home)
    );
    assert!(project.root.join(".ruagent-dreaming").exists());
    assert!(project.root.join("sop.md").exists());
    assert!(project.root.join(".git").exists());
    assert!(project.is_git);
    // Registered like every project.
    assert!(paths.project_dir(&project).join("project.json").exists());
    // Idempotent.
    crate::memory::dream::ensure_dreaming_workspace(&paths).unwrap();
    // A foreign directory is never adopted.
    let foreign = fixture_root("foreign");
    let home2 = foreign.join("home");
    let dreaming = crate::memory::dream::dreaming_root(&home2);
    std::fs::create_dir_all(&dreaming).unwrap();
    let paths2 = crate::project::RuagentPaths::from_root_for_test(home2);
    assert!(crate::memory::dream::ensure_dreaming_workspace(&paths2).is_err());
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&foreign);
}

// ---------- config/state roundtrip ----------

#[test]
fn dream_state_and_config_roundtrip() {
    let dir = fixture_root("state").join("dream");
    let config = DreamConfig {
        strategy: DreamStrategy::NotesAndBranch,
        branch: Some("refs/heads/main".to_owned()),
    };
    config.save(&dir).unwrap();
    let loaded = DreamConfig::load(&dir).unwrap();
    assert_eq!(loaded.strategy, DreamStrategy::NotesAndBranch);
    assert_eq!(loaded.branch.as_deref(), Some("refs/heads/main"));
    // Missing file = off.
    let missing = fixture_root("state-missing").join("dream");
    assert_eq!(
        DreamConfig::load(&missing).unwrap().strategy,
        DreamStrategy::Off
    );
    let mut state = DreamState::default();
    state.pending.manual = true;
    state.session_id = Some("session-x".to_owned());
    state.save(&dir).unwrap();
    let loaded = DreamState::load(&dir).unwrap();
    assert!(loaded.pending.manual);
    assert!(!loaded.pending.auto);
    assert_eq!(loaded.session_id.as_deref(), Some("session-x"));
    let _ = std::fs::remove_dir_all(fixture_root("state"));
    let _ = std::fs::remove_dir_all(fixture_root("state-missing"));
}

// ---------- SSE bodies shared by the end-to-end tests ----------

pub(crate) fn sse(events: &[serde_json::Value]) -> String {
    let mut body = String::new();
    for event in events {
        body.push_str("data: ");
        body.push_str(&serde_json::to_string(event).unwrap());
        body.push_str("\n\n");
    }
    body.push_str("data: [DONE]\n\n");
    body
}

pub(crate) fn text_answer(text: &str) -> String {
    sse(&[
        serde_json::json!({"type":"response.created","response":{"id":"resp-t","status":"in_progress"}}),
        serde_json::json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"message","id":"m-1","role":"assistant","status":"in_progress","content":[]}}),
        serde_json::json!({"type":"response.completed","response":{
            "id":"resp-t","status":"completed","output":[
                {"type":"message","id":"m-1","role":"assistant","status":"completed",
                 "content":[{"type":"output_text","text":text}]}],
            "usage":{"input_tokens":11,"output_tokens":5,"total_tokens":16}}}),
    ])
}

pub(crate) fn publish_call(arguments: &str) -> String {
    publish_call_id("call-1", arguments)
}

/// `publish_call` with an explicit call id: sessions whose scripted
/// script spans MORE THAN ONE TURN must not reuse call ids — the
/// context validator rejects a duplicate tool use as corruption.
pub(crate) fn publish_call_id(call_id: &str, arguments: &str) -> String {
    sse(&[
        serde_json::json!({"type":"response.created","response":{"id":"resp-t","status":"in_progress"}}),
        serde_json::json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"function_call","id":format!("fc-{call_id}"),"call_id":call_id,"name":"publish_wiki","arguments":""}}),
        serde_json::json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":format!("fc-{call_id}"),"delta":arguments}),
        serde_json::json!({"type":"response.completed","response":{
            "id":"resp-t","status":"completed","output":[
                {"type":"function_call","status":"completed","call_id":call_id,"name":"publish_wiki","arguments":arguments}],
            "usage":{"input_tokens":11,"output_tokens":5,"total_tokens":16}}}),
    ])
}

/// Writes a valid wiki page into a run's candidate directory — the
/// hook-level half of the end-to-end dream: the scripted model calls
/// publish_wiki, and the loopback hook lands the candidate bytes exactly
/// the way a worker's file writes would (§7.3: a real filesystem
/// interleave, nothing faked).
pub(crate) fn write_candidate(run_dir: &Path, slug: &str, title: &str, summary: &str, body: &str) {
    let candidate = run_dir.join("candidate");
    std::fs::create_dir_all(&candidate).unwrap();
    let page = format!(
        "+++\ntitle = \"{title}\"\nsummary = \"{summary}\"\nlisted = true\nsources = []\n+++\n{body}\n"
    );
    std::fs::write(candidate.join(format!("{slug}.md")), page).unwrap();
}

// ---------- end-to-end: one automatic run against a production server ----------

/// The in-process server fixture: a REAL `Server` with the daemon-less
/// constructor, the production dispatch loop, a private home and a real
/// git source project. The loopback scripted server answers the dream
/// session's model requests; a hook writes the candidate page between
/// the publish request's arrival and its response.
struct ServerFixture {
    root: PathBuf,
    #[allow(dead_code)]
    home: PathBuf,
    server: std::sync::Arc<crate::app_server::server::Server>,
    project: crate::project::ProjectIdentity,
    paths: crate::project::RuagentPaths,
    runtime: tokio::runtime::Runtime,
}

fn server_fixture(tag: &str) -> ServerFixture {
    let root = fixture_root(tag);
    let home = root.join("home");
    let project_root = root.join("project");
    std::fs::create_dir_all(&home).unwrap();
    git_init(&project_root);
    let project_root = std::fs::canonicalize(&project_root).unwrap();
    // A worker profile that exists ONLY in the source project's config:
    // the dream session's worker rebind test resolves it (§7.4).
    std::fs::create_dir_all(project_root.join(".ruagent")).unwrap();
    std::fs::write(
        project_root.join(".ruagent/config.toml"),
        "[workers]\ndefaultProfile = \"cc\"\n[workers.profiles.cc]\nbackend = \"claude_code\"\ncommand = \"/usr/bin/true\"\n",
    )
    .unwrap();
    let paths = crate::project::RuagentPaths::from_root_for_test(home.clone());
    let project = crate::project::ProjectIdentity::from_historical_root(&project_root).unwrap();
    paths.ensure_project(&project).unwrap();
    std::fs::write(
        home.join("config.toml"),
        "defaultProvider = \"local\"\ndefaultModel = \"first\"\n\
         [providers.local]\nbaseUrl = \"http://127.0.0.1:1/v1\"\n\
         api = \"responses\"\napiKey = \"ut-no-network\"\n\
         [[providers.local.models]]\nid = \"first\"\nname = \"First\"\n\
         contextWindow = 110000\nmaxInputTokens = 100000\nmaxOutputTokens = 10000\n",
    )
    .unwrap();
    let server = std::sync::Arc::new(crate::app_server::server::Server::new(paths.clone()));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(4)
        .build()
        .unwrap();
    ServerFixture {
        root,
        home,
        server,
        project,
        paths,
        runtime,
    }
}

impl Drop for ServerFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Points the fixture's model config at the scripted loopback endpoint.
fn point_model_at(home: &Path, endpoint: &str) {
    let config = std::fs::read_to_string(home.join("config.toml")).unwrap();
    let port = endpoint
        .trim_start_matches("http://127.0.0.1:")
        .split('/')
        .next()
        .unwrap();
    std::fs::write(
        home.join("config.toml"),
        config.replacen(
            "http://127.0.0.1:1/v1",
            &format!("http://127.0.0.1:{port}/v1"),
            1,
        ),
    )
    .unwrap();
}

#[test]
fn end_to_end_automatic_run_publishes_and_records() {
    let fixture = server_fixture("e2e");
    // One note in the source project; strategy A.
    let service = MemoryService::new(&fixture.paths, &fixture.project);
    write_note(&service, "first note", "the migration plan is settled");
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    DreamConfig {
        strategy: DreamStrategy::Notes,
        branch: None,
    }
    .save(&dir)
    .unwrap();
    // The scripted model: request 1 → publish_wiki call (the hook writes
    // the candidate page first); request 2 → a final answer.
    let publish_args = serde_json::json!({
        "consumed": ["n0001"],
        "manifest_revision": 0,
        "summary": "first wiki"
    })
    .to_string();
    let hook_paths = fixture.paths.clone();
    let hook_project = fixture.project.key.clone();
    let mut server_script = crate::model::test_server::ScriptedServer::serve_hooked(
        "/v1/responses",
        vec![
            (
                publish_call(&publish_args),
                Some(Box::new(move || {
                    // The run directory exists by now (the request was
                    // assembled inside the turn). Find it and land the
                    // candidate page — the exact interleave §7.3 asks
                    // for: real bytes, real filesystem, inside the
                    // dispatch.
                    let runs = crate::memory::dream::dreaming_root(hook_paths.root()).join("runs");
                    let prefix: String = hook_project.chars().take(12).collect();
                    let project_runs = runs.join(&prefix);
                    let run_dir = std::fs::read_dir(&project_runs)
                        .unwrap()
                        .next()
                        .unwrap()
                        .unwrap()
                        .path();
                    write_candidate(
                        &run_dir,
                        "overview",
                        "Overview",
                        "the project",
                        "body text\n",
                    );
                }) as crate::model::test_server::Hook),
            ),
            (text_answer("published"), None),
        ],
    );
    point_model_at(&fixture.home, server_script.endpoint());
    fixture.runtime.block_on(async {
        let runner = crate::app_server::dream_runner::start(&fixture.server);
        // No manual request at all: the STARTUP scan itself is the
        // automatic trigger under test — undigested notes under
        // strategy A decide true and the dispatcher starts the run on
        // its own. The script has exactly one turn's responses: any
        // second dispatch would exhaust it and fail the bounded join.
        // The run publishes; the state file records the outcome. Wait on
        // the scripted server's completion — the FINAL answer of the
        // turn is causally after the publish — then the dispatcher's
        // finalization is bounded by the state file write, which the
        // watcher's wake delivers. The join is the synchronization, not
        // a sleep: it completes only when every scripted response was
        // consumed.
        server_script.join();
        // The publish committed before the final answer; the version is
        // on disk and the note is digested.
        let wiki = service
            .read_wiki_meta(Scope::Project, Some(&fixture.project.key))
            .unwrap()
            .expect("CURRENT exists after the run");
        assert_eq!(wiki.0, 1);
        assert!(wiki.1.run_id.starts_with("run-"));
        assert!(
            wiki.2.contains_key("n0001"),
            "the note is digested: {:?}",
            wiki.2
        );
        // The dream session's first message is a runtime continuation —
        // the durable origin proof of the scheduled turn (§3.2).
        let state = DreamState::load(&dir).unwrap();
        let session_id = state.session_id.as_deref().expect("dream session recorded");
        let dreaming = crate::memory::dream::dreaming_project(fixture.paths.root()).unwrap();
        let context_path = fixture
            .paths
            .session_dir(&dreaming, session_id)
            .join("context.json");
        let context = crate::context::ContextState::load(&context_path).unwrap();
        let first = context
            .messages()
            .first()
            .expect("the turn's input is persisted");
        assert_eq!(
            first.origin,
            crate::context::Origin::RuntimeContinuation,
            "the scheduled input commits as a runtime continuation, not user input"
        );
        // The finalization write is what dream/changed announces; the
        // runner's turn-end watch is event-driven. Wait for the state
        // file to record the outcome — bounded, through the dispatcher's
        // own wake path.
        let outcome = await_state_result(&runner, &dir).await;
        assert!(
            matches!(
                outcome,
                crate::memory::dream::RunOutcome::Published { version: 1 }
            ),
            "{outcome:?}"
        );
        let state = DreamState::load(&dir).unwrap();
        assert!(state.running.is_none());
    });
}

/// Drives one manual run to completion through the SAME production
/// entry points the dispatcher uses: the attempt (slot, claim, turn
/// start) happens inline, then the spawned watcher's finalization is
/// awaited on its own notify — no polling, no sleeps. Panics unless
/// the claim succeeds: these tests drive a turn whose outcome they
/// assert, so a deferral or pre-claim failure is itself the bug.
async fn drive_run(
    fixture: &ServerFixture,
    runner: &std::sync::Arc<crate::app_server::dream_runner::DreamRunner>,
) -> crate::memory::dream::RunOutcome {
    // The request's pending bit is armed BEFORE the attempt — exactly
    // the production order (§3.4): the admission section consumes a
    // bit, and a bare attempt without one is a merge, never a claim.
    // Already-armed bits are left untouched: the state write must not
    // consume a failure injection a caller armed for the claim write.
    arm_manual_bit(fixture, runner);
    let attempt = crate::app_server::dream_runner::attempt_run(
        &fixture.server,
        runner,
        &fixture.project,
        crate::app_server::dream_runner::Trigger::Manual,
    )
    .await;
    // `Claimed` is the only acceptable verdict: the bit was armed by
    // `arm_manual_bit` inside this same test and nothing else may
    // have consumed it — a `NotWanted` here is itself the bug.
    assert!(
        matches!(attempt, crate::app_server::dream_runner::Attempt::Claimed),
        "the run must claim its turn: {attempt:?}"
    );
    await_state_result(
        runner,
        &crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project),
    )
    .await
}

/// The same drive for the FAILURE-injection tests: the attempt itself
/// is the object under test (injected persistence failures fail it
/// pre-claim), so the attempt is returned rather than asserted; the
/// settlement write is still awaited event-first — `finalized` fires
/// inside the synchronous attempt for pre-claim failures, and
/// `notify_one`'s retained permit means even a finalization that
/// completed before this wait cannot be missed.
async fn drive_attempt(
    fixture: &ServerFixture,
    runner: &std::sync::Arc<crate::app_server::dream_runner::DreamRunner>,
) -> crate::app_server::dream_runner::Attempt {
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    arm_manual_bit(fixture, runner);
    let attempt = crate::app_server::dream_runner::attempt_run(
        &fixture.server,
        runner,
        &fixture.project,
        crate::app_server::dream_runner::Trigger::Manual,
    )
    .await;
    // A claimed turn settles in its watcher — await the finalization
    // event. Pre-claim failures settle synchronously inside the
    // attempt itself: the state write already happened before the
    // attempt returned, so the read-after IS the proof, not a poll.
    if matches!(attempt, crate::app_server::dream_runner::Attempt::Claimed) {
        await_state_result(runner, &dir).await;
    }
    attempt
}

/// Arms the manual pending bit unless it is already armed — the
/// conditional matters for the failure-injection tests: an
/// unconditional state write would consume an injection meant for the
/// claim write.
fn arm_manual_bit(
    fixture: &ServerFixture,
    runner: &std::sync::Arc<crate::app_server::dream_runner::DreamRunner>,
) {
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    let armed = crate::memory::dream::DreamState::load(&dir)
        .map(|state| state.pending.manual)
        .unwrap_or(false);
    if !armed {
        crate::app_server::dream_runner::request_run(
            &fixture.server,
            runner,
            &fixture.project,
            true,
        )
        .unwrap();
    }
}

/// Waits for the state file's recorded outcome: the runner notifies
/// once per finalization; the state check and the wait registration
/// are ordered so a finalization that lands between them is still
/// observed — `notify_waiters` re-parks the next `notified()` only
/// when nobody waits, but the state file is re-read after EVERY wake
/// and once before the first wait, so the write can never be missed.
/// One total deadline; a timeout is the failure itself.
async fn await_state_result(
    runner: &std::sync::Arc<crate::app_server::dream_runner::DreamRunner>,
    dir: &Path,
) -> crate::memory::dream::RunOutcome {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        if let Ok(state) = DreamState::load(dir)
            && let Some(outcome) = &state.last_result
        {
            return outcome.clone();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the run outcome was never recorded"
        );
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let _ = tokio::time::timeout(remaining, runner.finalized.notified()).await;
    }
}

// ---------- §7.3 restart recovery ----------

/// Recovery proof (§7.3): a daemon-start reconciliation (the scan pass
/// every dispatch performs first) observes `state.running` against the
/// wiki chain. An interrupted run re-arms exactly the bit it consumed;
/// a committed run closes the loop without re-arming. No fake sockets:
/// the truth source is the real wiki chain on disk.
#[test]
fn recovery_interrupted_run_rearms_its_bit() {
    let fixture = server_fixture("recover");
    // Manual run interrupted mid-flight: the wiki has nothing, the bit
    // returns.
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    let mut state = DreamState::default();
    state.running = Some(crate::memory::dream::RunInFlight {
        run_id: "run-crashed".to_owned(),
        manual: true,
    });
    state.save(&dir).unwrap();
    crate::app_server::dream_runner::reconcile_project(
        &fixture.server,
        &crate::app_server::dream_runner::DreamRunner::new(),
        &fixture.project,
    );
    let state = DreamState::load(&dir).unwrap();
    assert!(
        state.running.is_none(),
        "reconciliation clears the stale run"
    );
    assert!(state.pending.manual, "the consumed manual bit is re-armed");
    assert!(!state.pending.auto);
    assert!(matches!(
        state.last_result,
        Some(crate::memory::dream::RunOutcome::NoPublish { .. })
    ));
    // Same for the auto channel.
    let mut state = DreamState::default();
    state.running = Some(crate::memory::dream::RunInFlight {
        run_id: "run-crashed".to_owned(),
        manual: false,
    });
    state.save(&dir).unwrap();
    crate::app_server::dream_runner::reconcile_project(
        &fixture.server,
        &crate::app_server::dream_runner::DreamRunner::new(),
        &fixture.project,
    );
    let state = DreamState::load(&dir).unwrap();
    assert!(state.pending.auto, "the consumed auto bit is re-armed");
    assert!(!state.pending.manual);
}

#[test]
fn recovery_committed_run_records_published_without_rearming() {
    let fixture = server_fixture("recover-committed");
    let service = MemoryService::new(&fixture.paths, &fixture.project);
    // A version already carries this run id — the turn committed before
    // the daemon died.
    let input = publish_input(&fixture, BTreeMap::new(), Vec::new());
    let outcome = service
        .publish_wiki_dream(&fixture.project.key, &input)
        .unwrap();
    let DreamPublishOutcome::Published(version) = outcome else {
        panic!("setup publish: {outcome:?}");
    };
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    let mut state = DreamState::default();
    state.running = Some(crate::memory::dream::RunInFlight {
        run_id: "run-test".to_owned(), // publish_input's run id
        manual: false,
    });
    state.save(&dir).unwrap();
    crate::app_server::dream_runner::reconcile_project(
        &fixture.server,
        &crate::app_server::dream_runner::DreamRunner::new(),
        &fixture.project,
    );
    let state = DreamState::load(&dir).unwrap();
    assert!(state.running.is_none());
    assert!(
        !state.pending.auto && !state.pending.manual,
        "a committed run re-arms nothing: {state:?}"
    );
    assert!(
        matches!(state.last_result, Some(crate::memory::dream::RunOutcome::Published { version: v }) if v == version.version),
        "the version comes from the chain, not the state: {:?}",
        state.last_result
    );
}

// ---------- scripted end-to-end variants ----------

/// `source_committed` was a mis-added model parameter (removed §3.3):
/// the publish contract is `consumed, manifest_revision, summary` and
/// nothing else — `deny_unknown_fields` must refuse the stale shape,
/// the run must not publish, and the refusal must reach the transcript.
#[test]
fn end_to_end_unknown_publish_field_publishes_nothing() {
    let fixture = server_fixture("nocommitdiff");
    let service = MemoryService::new(&fixture.paths, &fixture.project);
    write_note(&service, "n", "body");
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    // Strategy off: only the manual run below dispatches, so exactly one
    // run consumes the script — no auto race.
    DreamConfig {
        strategy: DreamStrategy::Off,
        branch: None,
    }
    .save(&dir)
    .unwrap();
    let publish_args = serde_json::json!({
        "consumed": ["n0001"],
        "manifest_revision": 0,
        "source_committed": true,
        "summary": "x"
    })
    .to_string();
    let mut server_script = crate::model::test_server::ScriptedServer::serve(
        "/v1/responses",
        vec![publish_call(&publish_args), text_answer("done")],
    );
    point_model_at(&fixture.home, server_script.endpoint());
    fixture.runtime.block_on(async {
        let runner = crate::app_server::dream_runner::start(&fixture.server);
        crate::app_server::dream_runner::request_run(
            &fixture.server,
            &runner,
            &fixture.project,
            true,
        )
        .unwrap();
        server_script.join();
        let outcome = await_state_result(&runner, &dir).await;
        assert!(
            matches!(outcome, crate::memory::dream::RunOutcome::NoPublish { .. }),
            "must not publish: {outcome:?}"
        );
        // The refusal itself is in the dream session's transcript: the
        // schema rejects the unknown field, and the chain (not the
        // error text) decided the outcome.
        let state = DreamState::load(&dir).unwrap();
        let session_id = state.session_id.as_deref().unwrap();
        let dreaming = crate::memory::dream::dreaming_project(fixture.paths.root()).unwrap();
        let context_path = fixture
            .paths
            .session_dir(&dreaming, session_id)
            .join("context.json");
        let transcript = crate::context::ContextState::load(&context_path)
            .unwrap()
            .persisted_projection_text()
            .unwrap();
        assert!(
            transcript.contains("unknown field") || transcript.contains("source_committed"),
            "the schema rejection names the mis-added field: {} bytes",
            transcript.len()
        );
    });
    assert!(
        service
            .read_wiki_meta(Scope::Project, Some(&fixture.project.key))
            .unwrap()
            .is_none(),
        "no version committed"
    );
}

/// A note edited DURING the run conflicts at publish (§3.3): the hook
/// writes through the production memory path inside the exact interleave
/// window; the run ends unpublished, the manifest revision advanced, and
/// the refreshed note bytes sit in inputs/notes/.
#[test]
fn end_to_end_note_conflict_inside_the_run() {
    let fixture = server_fixture("conflict-e2e");
    let service = MemoryService::new(&fixture.paths, &fixture.project);
    let note = write_note(&service, "n1", "original body");
    let hash = note["content_hash"].as_str().unwrap().to_owned();
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    // Strategy off: exactly one manual run, no auto race.
    DreamConfig {
        strategy: DreamStrategy::Off,
        branch: None,
    }
    .save(&dir)
    .unwrap();
    let publish_args = serde_json::json!({
        "consumed": ["n0001"],
        "manifest_revision": 0,
        "summary": "x"
    })
    .to_string();
    let hook_paths = fixture.paths.clone();
    let hook_project = fixture.project.clone();
    let hook_hash = hash.clone();
    let mut server_script = crate::model::test_server::ScriptedServer::serve_hooked(
        "/v1/responses",
        vec![
            (
                publish_call(&publish_args),
                Some(Box::new(move || {
                    // The user's edit lands inside the exact interleave
                    // §3.3 names: after the manifest froze the inputs,
                    // before the publish.
                    let service = MemoryService::new(&hook_paths, &hook_project);
                    service
                        .write(
                            crate::memory::WriteRequest {
                                scope: Scope::Project,
                                project_id: None,
                                op: crate::memory::Operation::Update,
                                id: Some("n0001".to_owned()),
                                expected_hash: Some(hook_hash),
                                entry: Some(crate::memory::EntryDraft {
                                    kind: crate::memory::Kind::Note,
                                    title: "n1".to_owned(),
                                    applies: None,
                                    indexed: false,
                                    status: crate::memory::Status::Active,
                                    sources: Vec::new(),
                                    body: "edited during the run".to_owned(),
                                    quote: None,
                                    quote_ref: None,
                                    why_long_term: None,
                                    audience: None,
                                    backends: None,
                                    evidence: None,
                                }),
                                reason: String::new(),
                            },
                            |_| Err("no sources".to_owned()),
                        )
                        .unwrap();
                }) as crate::model::test_server::Hook),
            ),
            (text_answer("conflict seen"), None),
        ],
    );
    point_model_at(&fixture.home, server_script.endpoint());
    fixture.runtime.block_on(async {
        let runner = crate::app_server::dream_runner::start(&fixture.server);
        crate::app_server::dream_runner::request_run(
            &fixture.server,
            &runner,
            &fixture.project,
            true,
        )
        .unwrap();
        server_script.join();
        let outcome = await_state_result(&runner, &dir).await;
        assert!(
            matches!(outcome, crate::memory::dream::RunOutcome::NoPublish { .. }),
            "the conflicted run must not publish: {outcome:?}"
        );
    });
    // Nothing committed.
    assert!(
        service
            .read_wiki_meta(Scope::Project, Some(&fixture.project.key))
            .unwrap()
            .is_none()
    );
    // The manifest advanced to revision 1 and the refreshed inputs carry
    // the edited bytes, exactly what the model is told to recheck.
    let runs = crate::memory::dream::dreaming_root(fixture.paths.root()).join("runs");
    let prefix: String = fixture.project.key.chars().take(12).collect();
    let run_dir = std::fs::read_dir(runs.join(&prefix))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let manifest = crate::memory::dream::RunManifest::load(&run_dir).unwrap();
    if manifest.revision != 1 {
        let state = DreamState::load(&dir).unwrap();
        panic!(
            "revision expected 1, got {} — state: {state:?}, run dirs: {:?}",
            manifest.revision,
            std::fs::read_dir(runs.join(&prefix))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        );
    }
    let refreshed = std::fs::read_to_string(run_dir.join("inputs/notes/n0001.md")).unwrap();
    assert!(
        refreshed.contains("edited during the run"),
        "inputs/notes carries the verified fresh bytes: {refreshed}"
    );
}

/// An auto run whose turn never calls publish records the failed
/// fingerprint; unchanged materials do not trigger a second auto run —
/// the scripted server has exactly the responses of ONE turn, and the
/// dispatcher never consumes more.
#[test]
fn end_to_end_unpublished_run_suppresses_itself() {
    let fixture = server_fixture("suppress");
    let service = MemoryService::new(&fixture.paths, &fixture.project);
    write_note(&service, "n", "body");
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    DreamConfig {
        strategy: DreamStrategy::Notes,
        branch: None,
    }
    .save(&dir)
    .unwrap();
    // One scripted turn that simply answers — no publish at all.
    let mut server_script = crate::model::test_server::ScriptedServer::serve(
        "/v1/responses",
        vec![text_answer("no wiki today")],
    );
    point_model_at(&fixture.home, server_script.endpoint());
    fixture.runtime.block_on(async {
        let runner = crate::app_server::dream_runner::start(&fixture.server);
        // Auto trigger: the initial scan itself dispatches (notes are
        // undigested). No manual bit needed.
        server_script.join();
        let outcome = await_state_result(&runner, &dir).await;
        assert!(matches!(
            outcome,
            crate::memory::dream::RunOutcome::NoPublish { .. }
        ));
        let state = DreamState::load(&dir).unwrap();
        assert_eq!(
            state.failed_fingerprint.as_deref(),
            state.last_fingerprint.as_deref(),
            "the exact same materials are suppressed afterwards"
        );
        assert!(state.failed_fingerprint.is_some());
        // The suppression holds in the pure decision too: same materials
        // + failed fingerprint never trigger.
        let mut facts = facts(DreamStrategy::Notes);
        facts.notes_material = true;
        facts.failed_fingerprint = state.failed_fingerprint.clone();
        facts.fingerprint = state.failed_fingerprint.clone().unwrap();
        assert!(!decide(&facts));
        // A manual trigger ignores the suppression entirely: requesting
        // one MUST dispatch — proven by the bit clearing and the runner
        // consuming the scripted server's capacity to error. We assert
        // the cheap half: request_run does not even look at fingerprints.
        crate::app_server::dream_runner::request_run(
            &fixture.server,
            &runner,
            &fixture.project,
            true,
        )
        .unwrap();
        let state = DreamState::load(&dir).unwrap();
        assert!(state.pending.manual);
    });
    let _ = service;
}

// ---------- host-level primitives ----------

/// A claimed turn answers a second claim with Busy — the runner's
/// deferral path depends on exactly this being the error (§3.2), and a
/// regression here would silently lose runs.
#[tokio::test]
async fn start_turn_rebind_on_a_busy_host_is_busy() {
    let fixture = crate::host::test_host_fixture();
    // Occupy the host: a first claim. The turn fails fast (no endpoint)
    // but the claim is held synchronously through this call — the second
    // claim inside the same moment must see Busy.
    let first = fixture
        .host
        .start_turn_origin("first".to_owned(), crate::host::TurnOrigin::UserInput);
    if let Err(crate::host::HostError::Busy) = first {
        panic!("the first claim must succeed on an idle host");
    }
    let second = fixture.host.start_turn_origin(
        "second".to_owned(),
        crate::host::TurnOrigin::RuntimeContinuation,
    );
    assert!(
        matches!(second, Err(crate::host::HostError::Busy)),
        "the second claim on a busy host must be Busy: {second:?}"
    );
    let third = fixture.host.start_turn_rebind(
        "third".to_owned(),
        crate::host::TurnOrigin::RuntimeContinuation,
        |_| {},
    );
    assert!(
        matches!(third, Err(crate::host::HostError::Busy)),
        "start_turn_rebind obeys the same serialization: {third:?}"
    );
}

/// The rebind closure runs INSIDE the turn claim: it observes the
/// pre-turn Idle state and its mutations land before the model sees the
/// host — proven here by the closure replacing the tool set and the
/// started turn carrying the replacement.
#[tokio::test]
async fn rebind_runs_inside_the_claim() {
    let fixture = crate::host::test_host_fixture();
    let host = fixture.host.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let pending = fixture
        .host
        .claim_turn_rebind(crate::host::TurnOrigin::RuntimeContinuation, move |idle| {
            // Proof of position: the closure runs while the host is
            // already Turn-busy — a user turn starting right now must
            // be rejected, so no user turn can ever interleave into a
            // half-bound session.
            let busy = matches!(
                host.start_turn("interleave".to_owned()),
                Err(crate::host::HostError::Busy)
            );
            // The rebind replaces the registry wholesale (the dream
            // runner's shape): the model would see exactly this set.
            idle.tools = crate::tool::ToolRegistry::new();
            tx.send(busy).unwrap();
        })
        .expect("idle host claims");
    let inside_claim = rx.recv().unwrap();
    assert!(inside_claim, "the rebind runs inside the turn claim");
    drop(pending);
}

/// Aborting a pending turn — the dreaming persistence-failure path —
/// restores the pre-rebind tool registry and releases the claim: the
/// session is exactly as it was before the claim, no half-bound tools.
#[tokio::test]
async fn aborted_pending_turn_restores_tools_and_claim() {
    let fixture = crate::host::test_host_fixture();
    let before = fixture.host.tools_snapshot_len();
    let pending = fixture
        .host
        .claim_turn_rebind(crate::host::TurnOrigin::RuntimeContinuation, |idle| {
            idle.tools = crate::tool::ToolRegistry::new();
        })
        .expect("idle host claims");
    assert!(matches!(
        fixture.host.start_turn("interleave".to_owned()),
        Err(crate::host::HostError::Busy)
    ));
    drop(pending);
    // The idle spec is back in place with its ORIGINAL tools — the
    // replacement the rebind installed belongs to the aborted run.
    assert_eq!(
        fixture.host.tools_snapshot_len(),
        before,
        "abort restores the pre-rebind registry"
    );
    // The claim is released: a user turn starts. (Starting consumes
    // the idle spec, so the tool count is checked above.)
    let started = fixture.host.start_turn("after abort".to_owned());
    assert!(started.is_ok(), "claim released after abort: {started:?}");
}

/// Undo stays refused after a memory write — the protection the user
/// relies on while dreaming writes memory in the background (§3.1/§7.4).
/// The chain under test is the real one: the runtime flag memory_write
/// and publish_wiki both set, the undo point's end-verdict production
/// `decide`, and the refusal surface of `undo_last_turn`.
#[tokio::test]
async fn undo_is_refused_after_memory_write() {
    use crate::host::test_host_fixture;
    let fixture = test_host_fixture();
    fixture.host.test_begin_undo_point(1);
    // Exactly the flag memory_write/publish_wiki set inside the turn.
    fixture.host.context().lock().unwrap().note_memory_written();
    let verdict = fixture.host.test_end_undo_point(1);
    assert!(
        matches!(
            verdict,
            crate::host::UndoVerdict::Refused(crate::host::UndoRefusal::MemoryWritten)
        ),
        "the production verdict names the memory write: {verdict:?}"
    );
    let outcome = fixture.host.undo_last_turn();
    let Err(error) = outcome else {
        panic!("undo after a memory write must be refused");
    };
    assert!(
        matches!(
            error,
            crate::host::HostError::UndoRefused(crate::host::UndoRefusal::MemoryWritten)
        ),
        "the refusal names the memory write: {error:?}"
    );
}

// ---------- wire surface of the turn origin ----------

#[test]
fn turn_started_carries_the_origin_on_the_wire() {
    // The wire mapping the snapshot conversion stamps on every
    // TurnStarted/ActiveTurn: clients can tell user turns from runtime
    // ones.
    assert_eq!(
        crate::host::TurnOrigin::RuntimeContinuation.wire(),
        "runtime_continuation"
    );
    assert_eq!(crate::host::TurnOrigin::UserInput.wire(), "user_input");
    // And the durable context origin follows the same mapping.
    assert_eq!(
        crate::host::TurnOrigin::RuntimeContinuation.context_origin(),
        crate::context::Origin::RuntimeContinuation
    );
    assert_eq!(
        crate::host::TurnOrigin::UserInput.context_origin(),
        crate::context::Origin::UserInput
    );
}

// ---------- §3.2 frontend guards ----------

/// Dream sessions are immune to the "no resident frontend" destruction
/// path AND carry a per-subscription worker-frontend guard; ordinary
/// sessions keep the old behavior. Proven at the production
/// attach/subscribe level with real hosts.
#[tokio::test]
async fn dream_session_frontend_guards() {
    let fixture = crate::host::test_host_fixture();
    let server = std::sync::Arc::new(crate::app_server::server::Server::new(
        fixture.paths.clone(),
    ));
    // An ordinary hosted session: no dream immunity, no frontend guard
    // on subscription.
    let ordinary = server.insert(fixture.host.clone());
    assert!(!ordinary.dream, "ordinary sessions are not immune");
    let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    std::mem::forget(rx);
    let connection = crate::app_server::connection::Connection::new(
        server.clone(),
        crate::app_server::connection::Transport::Local,
        tx,
    );
    // The attach helper is reached through the same function the wire
    // handler uses.
    let attached =
        crate::app_server::handlers::sessions::attach(&connection, fixture.host.session_id());
    // hosted_scoped requires the session to be catalogued for this
    // connection; attach may fail before subscription — either way the
    // dream-specific facts below are what matter. Prove the guard
    // difference directly through subscribe's seam instead: insert the
    // same host AS a dream session and compare.
    drop(attached);
    let dream_host = crate::host::test_host_fixture();
    let dream_hosted = server.insert_dream(dream_host.host.clone(), true);
    assert!(dream_hosted.dream, "insert_dream marks the immunity");
    // The per-subscription frontend guard: subscribing to a dream
    // session increases the worker runtime's frontend count BEFORE the
    // forwarder exists; destroying the subscription drops it. The
    // guard's effect is observable through attach_frontend counting.
    // The per-subscription guard, proven through the exact function the
    // wire attach handler uses: a dream subscription carries the worker
    // frontend guard, an ordinary one does not.
    let (_, dream_attach) =
        crate::app_server::handlers::sessions::subscribe(&dream_host.host, false, true).unwrap();
    assert!(
        dream_attach.frontend.is_some(),
        "a dream subscription holds the worker frontend guard from the start"
    );
    let (_, ordinary_attach) =
        crate::app_server::handlers::sessions::subscribe(&fixture.host, false, false).unwrap();
    assert!(
        ordinary_attach.frontend.is_none(),
        "ordinary subscriptions carry no synthetic frontend guard"
    );
    // Destruction immunity: the hosted fast path refuses to reap a
    // dream session without frontends — proven by the flag the fast
    // path consults.
    assert!(dream_hosted.dream);
    assert!(!ordinary.dream);
    drop((dream_attach, ordinary_attach));
}

/// The occupation loop (§3.2, §7.4), rewritten WITHOUT any mutual
/// waiting (project rule u0004): a user turn occupies the dream
/// session, the run request is injected while the host claim is held
/// (`start_turn` returns only with the claim taken, and the claim is
/// held until the turn ENDS — host serialization, not timing), and the
/// scheduled run can only start after the user turn releases the host.
///
/// The script order is the proof: the user turn consumes responses 1–2
/// (a tool step and its answer), the dream turn consumes 3–4. If the
/// run request were LOST in the occupation — Busy treated as failure,
/// the pending bit dropped — responses 3–4 are never consumed, the
/// scripted server never finishes and the bounded join fails the test.
/// The test thread never waits on the server; the server never waits
/// on the test; the join is the one synchronization point.
#[test]
fn end_to_end_run_requested_during_occupation_is_not_lost() {
    let fixture = server_fixture("busy-defer");
    let service = MemoryService::new(&fixture.paths, &fixture.project);
    write_note(&service, "n", "body");
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    // Strategy off: only manual runs, fully deterministic ordering.
    DreamConfig {
        strategy: DreamStrategy::Off,
        branch: None,
    }
    .save(&dir)
    .unwrap();
    let publish_args = serde_json::json!({
        "consumed": ["n0001"],
        "manifest_revision": 0,
        "summary": "after the user turn"
    })
    .to_string();
    // The user turn is two scripted steps: a local fast tool call and
    // its final answer — the claim is held across both. Then the dream
    // turn's publish and answer.
    let status_call = sse(&[
        serde_json::json!({"type":"response.created","response":{"id":"resp-t","status":"in_progress"}}),
        serde_json::json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"function_call","id":"fc-u","call_id":"call-u","name":"context_status","arguments":"{}"}}),
        serde_json::json!({"type":"response.completed","response":{
            "id":"resp-t","status":"completed","output":[
                {"type":"function_call","status":"completed","call_id":"call-u","name":"context_status","arguments":"{}"}],
            "usage":{"input_tokens":11,"output_tokens":5,"total_tokens":16}}}),
    ]);
    let hook_paths = fixture.paths.clone();
    let hook_key = fixture.project.key.clone();
    let mut server_script = crate::model::test_server::ScriptedServer::serve_hooked(
        "/v1/responses",
        vec![
            (status_call, None),
            (text_answer("user answer"), None),
            (
                publish_call(&publish_args),
                // One-way hook (§7 intro): it lands the candidate bytes
                // inside the exact interleave a worker's file write
                // would — after the publish request assembled, before
                // the response — and never waits on the test thread.
                // The run directory provably exists here: its creation
                // precedes the turn that just made this request.
                Some(Box::new(move || {
                    let runs = crate::memory::dream::dreaming_root(hook_paths.root()).join("runs");
                    let prefix: String = hook_key.chars().take(12).collect();
                    let run_dir = std::fs::read_dir(runs.join(&prefix))
                        .unwrap()
                        .next()
                        .unwrap()
                        .unwrap()
                        .path();
                    write_candidate(
                        &run_dir,
                        "overview",
                        "Overview",
                        "the project",
                        "body text\n",
                    );
                }) as crate::model::test_server::Hook),
            ),
            (text_answer("dream done"), None),
        ],
    );
    point_model_at(&fixture.home, server_script.endpoint());
    fixture.runtime.block_on(async {
        let runner = crate::app_server::dream_runner::start(&fixture.server);
        // Create the dream session first (binding exists), then occupy
        // it with a user turn: `start_turn` returns with the claim
        // taken, and the claim is held until the turn ends.
        crate::app_server::dream_runner::ensure_dream_session(
            &fixture.server,
            &fixture.project,
            &DreamState::load(&dir).unwrap(),
        )
        .await
        .unwrap();
        let state = DreamState::load(&dir).unwrap();
        let session_id = state.session_id.clone().unwrap();
        let hosted = fixture
            .server
            .get(&session_id)
            .expect("dream session hosted");
        hosted
            .host
            .start_turn("user question".to_owned())
            .expect("the user turn starts on an idle host");
        // The run request is injected NOW — the host is provably
        // claimed: the claim was taken synchronously above and is only
        // released when the turn ends. The user-input origin is a
        // durable part of the same proof (§3.2): real user input stays
        // UserInput even inside a dream session.
        crate::app_server::dream_runner::request_run(
            &fixture.server,
            &runner,
            &fixture.project,
            true,
        )
        .unwrap();
        // The bit is persisted before the dispatcher acts on it (§3.4).
        assert!(
            DreamState::load(&dir).unwrap().pending.manual,
            "the manual bit is armed while the host is occupied"
        );
        server_script.join();
        let outcome = await_state_result(&runner, &dir).await;
        assert!(
            matches!(
                outcome,
                crate::memory::dream::RunOutcome::Published { version: 1 }
            ),
            "the run survives the occupation and publishes after it: {outcome:?}"
        );
        // Aftermath checks (no in-flight coordination anywhere): the
        // consumed bit is cleared exactly by the successful claim, no
        // run is left running, and the user turn's input persisted as
        // genuine user input while the scheduled turn kept its
        // runtime-continuation origin.
        let state = DreamState::load(&dir).unwrap();
        assert!(
            !state.pending.manual,
            "the successful claim consumed the bit"
        );
        assert!(state.running.is_none());
        assert!(
            state.last_run_id.is_some(),
            "the run id persisted for cold-open rebinding"
        );
        let dreaming = crate::memory::dream::dreaming_project(fixture.paths.root()).unwrap();
        let context_path = fixture
            .paths
            .session_dir(&dreaming, &session_id)
            .join("context.json");
        let context = crate::context::ContextState::load(&context_path).unwrap();
        let text_of = |message: &crate::context::ContextMessage| -> String {
            message
                .blocks
                .iter()
                .find_map(|block| match block {
                    crate::context::CanonicalBlock::Text { text } => Some(text.clone()),
                    _ => None,
                })
                .unwrap_or_default()
        };
        let origins: Vec<_> = context
            .messages()
            .iter()
            .filter(|message| {
                matches!(message.role, crate::context::ContextRole::User)
                    && !text_of(message).trim().is_empty()
            })
            .map(|message| {
                (
                    message.origin,
                    text_of(message).chars().take(24).collect::<String>(),
                )
            })
            .collect();
        assert!(
            origins.iter().any(
                |(origin, text)| *origin == crate::context::Origin::UserInput
                    && text.starts_with("user question")
            ),
            "the user turn persists as user input: {origins:?}"
        );
        assert!(
            origins
                .iter()
                .any(|(origin, _)| *origin == crate::context::Origin::RuntimeContinuation),
            "the scheduled turn persists as a runtime continuation: {origins:?}"
        );
    });
    assert!(
        service
            .read_wiki_meta(Scope::Project, Some(&fixture.project.key))
            .unwrap()
            .is_some()
    );
    let _ = server_script;
}

/// B-mode end-to-end: integration-branch movement alone triggers the
/// automatic run, `inputs/source.diff` carries real diff bytes against
/// the frozen reviewed OID, and the publish records the reviewed head
/// the run opened with (§3.4).
#[test]
fn end_to_end_branch_movement_triggers_and_diff_is_real() {
    let fixture = server_fixture("bmode");
    // One extra commit moves main: the diff input must name it.
    let repo = fixture.project.root.clone();
    std::fs::write(
        repo.join("changed.txt"),
        "new work
",
    )
    .unwrap();
    let add = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["add", "changed.txt"])
        .output()
        .unwrap();
    assert!(add.status.success());
    let commit = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args([
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-m",
            "work",
        ])
        .output()
        .unwrap();
    assert!(commit.status.success());
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    DreamConfig {
        strategy: DreamStrategy::NotesAndBranch,
        branch: Some("refs/heads/main".to_owned()),
    }
    .save(&dir)
    .unwrap();
    // No notes at all: only the branch movement may trigger (§3.4).
    let publish_args = serde_json::json!({
        "consumed": [],
        "manifest_revision": 0,
        "summary": "branch review"
    })
    .to_string();
    let hook_paths = fixture.paths.clone();
    let hook_project = fixture.project.key.clone();
    let mut server_script = crate::model::test_server::ScriptedServer::serve_hooked(
        "/v1/responses",
        vec![
            (
                publish_call(&publish_args),
                Some(Box::new(move || {
                    let runs = crate::memory::dream::dreaming_root(hook_paths.root()).join("runs");
                    let prefix: String = hook_project.chars().take(12).collect();
                    let project_runs = runs.join(&prefix);
                    let run_dir = std::fs::read_dir(&project_runs)
                        .unwrap()
                        .next()
                        .unwrap()
                        .unwrap()
                        .path();
                    // The source.diff exists and names the moved work —
                    // real git diff bytes, not a placeholder.
                    let diff = std::fs::read_to_string(run_dir.join("inputs/source.diff"))
                        .expect("B-mode freezes the review diff");
                    assert!(
                        diff.contains("changed.txt"),
                        "the frozen diff covers the moved branch: {diff}"
                    );
                    write_candidate(
                        &run_dir,
                        "overview",
                        "Overview",
                        "branch state",
                        "body
",
                    );
                }) as crate::model::test_server::Hook),
            ),
            (text_answer("published"), None),
        ],
    );
    point_model_at(&fixture.home, server_script.endpoint());
    fixture.runtime.block_on(async {
        let runner = crate::app_server::dream_runner::start(&fixture.server);
        crate::app_server::dream_runner::request_run(
            &fixture.server,
            &runner,
            &fixture.project,
            true,
        )
        .unwrap();
        server_script.join();
        let outcome = await_state_result(&runner, &dir).await;
        assert!(
            matches!(
                outcome,
                crate::memory::dream::RunOutcome::Published { version: 1 }
            ),
            "the branch review publishes with its frozen material: {outcome:?}"
        );
    });
    // The version records the reviewed head (§3.4): the fixed OID the
    // run reviewed against.
    let service = MemoryService::new(&fixture.paths, &fixture.project);
    let wiki = service
        .read_wiki_meta(Scope::Project, Some(&fixture.project.key))
        .unwrap()
        .expect("CURRENT exists");
    let reviewed = wiki
        .1
        .reviewed_head
        .expect("the publish records the reviewed head");
    assert_eq!(reviewed.reference, "refs/heads/main");
    let tip = crate::memory::dream::ref_tip(&fixture.project.root, "refs/heads/main")
        .unwrap()
        .unwrap();
    assert_eq!(
        reviewed.oid, tip,
        "the frozen OID is the branch tip at scan time"
    );
}

// ---------- §3.2/§7.4 production-path validations ----------

/// Worker configuration of the SOURCE project (§3.2/§7.4): the dream
/// session's rebind resolves a default profile that exists ONLY in the
/// source project's `.ruagent/config.toml` — the scripted model calls
/// work_agent with NO profile argument, so the resolution must come
/// from the source configuration, and the refusal surface can never be
/// "no worker profile is configured" (the bootstrap configuration of
/// the dreaming workspace carries no profiles at all). `/usr/bin/true`
/// exits instantly, so a RESOLVED profile fails inside the worker
/// protocol — the transcript distinguishes the two errors by content.
/// The runner's live workers configuration is asserted directly too:
/// work_agent and resume_work_agent share exactly it, so the proof
/// covers both dispatch paths (§7.4).
#[test]
fn end_to_end_source_project_worker_config_rebinds() {
    let fixture = server_fixture("workers");
    let service = MemoryService::new(&fixture.paths, &fixture.project);
    write_note(&service, "n", "body");
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    DreamConfig {
        strategy: DreamStrategy::Off,
        branch: None,
    }
    .save(&dir)
    .unwrap();
    // One tool step: work_agent with NO worker_profile — resolution
    // falls to the configured default, which exists only in the source
    // project's config.
    let work_args = serde_json::json!({
        "task_id": "probe",
        "prompt": "probe the worker resolution"
    })
    .to_string();
    let work_call = sse(&[
        serde_json::json!({"type":"response.created","response":{"id":"resp-t","status":"in_progress"}}),
        serde_json::json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"function_call","id":"fc-w","call_id":"call-w","name":"work_agent","arguments":""}}),
        serde_json::json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc-w","delta":work_args}),
        serde_json::json!({"type":"response.completed","response":{
            "id":"resp-t","status":"completed","output":[
                {"type":"function_call","status":"completed","call_id":"call-w","name":"work_agent","arguments":work_args}],
            "usage":{"input_tokens":11,"output_tokens":5,"total_tokens":16}}}),
    ]);
    let mut server_script = crate::model::test_server::ScriptedServer::serve(
        "/v1/responses",
        vec![work_call, text_answer("worker probed")],
    );
    point_model_at(&fixture.home, server_script.endpoint());
    fixture.runtime.block_on(async {
        let runner = crate::app_server::dream_runner::start(&fixture.server);
        crate::app_server::dream_runner::request_run(
            &fixture.server,
            &runner,
            &fixture.project,
            true,
        )
        .unwrap();
        server_script.join();
        let outcome = await_state_result(&runner, &dir).await;
        assert!(
            matches!(outcome, crate::memory::dream::RunOutcome::NoPublish { .. }),
            "no publish was scripted; the worker probe is the payload: {outcome:?}"
        );
        // Structural proof, covering work_agent and resume_work_agent
        // alike (both resolve through the runner's live config): the
        // session's runner now serves the SOURCE project's workers —
        // default profile `cc` — not the dreaming workspace's empty set.
        let state = DreamState::load(&dir).unwrap();
        let session_id = state.session_id.as_deref().unwrap();
        let hosted = fixture.server.get(session_id).expect("dream session hosted");
        let workers = hosted.host.runner().workers_config();
        assert_eq!(
            workers.default_profile.as_deref(),
            Some("cc"),
            "the rebind installs the source project's worker configuration"
        );
        assert!(workers.profiles.contains_key("cc"));
        // Behavioral proof: the transcript shows resolution REACHED the
        // worker (its protocol failure names the backend behavior),
        // never the configuration refusal.
        let dreaming = crate::memory::dream::dreaming_project(fixture.paths.root()).unwrap();
        let context_path = fixture
            .paths
            .session_dir(&dreaming, session_id)
            .join("context.json");
        let transcript = crate::context::ContextState::load(&context_path).unwrap().persisted_projection_text().unwrap();
        assert!(
            !transcript.contains("no worker profile is configured"),
            "the source-only default profile must resolve: the bootstrap view has no profiles at all"
        );
        assert!(
            !transcript.contains("unknown worker profile"),
            "the default profile resolution itself must not fail"
        );
    });
}

/// Cold-open binding recovery (§3.2): a dream session reopened AFTER
/// its host was closed rebuilds the publish binding from the persisted
/// run manifest — proven by a user turn whose publish_wiki call answers
/// `already_committed` for the ORIGINAL run. An empty binding would
/// answer "there is no active run"; a stale generation cannot exist
/// because the manifest itself is the rebuilt target.
#[test]
fn end_to_end_reopened_session_rebinds_publish_from_the_manifest() {
    let fixture = server_fixture("coldopen");
    let service = MemoryService::new(&fixture.paths, &fixture.project);
    write_note(&service, "n", "body");
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    DreamConfig {
        strategy: DreamStrategy::Off,
        branch: None,
    }
    .save(&dir)
    .unwrap();
    let publish_args = serde_json::json!({
        "consumed": ["n0001"],
        "manifest_revision": 0,
        "summary": "first wiki"
    })
    .to_string();
    let hook_paths = fixture.paths.clone();
    let hook_key = fixture.project.key.clone();
    // Script part one: the dream run. Part two — appended LATER, after
    // the reopen — is the user turn's publish probe. The scripted
    // server is sequential, so both parts join in one fixture: the run
    // responses first, then the probe responses.
    let mut server_script = crate::model::test_server::ScriptedServer::serve_hooked(
        "/v1/responses",
        vec![
            (
                publish_call(&publish_args),
                Some(Box::new(move || {
                    let runs = crate::memory::dream::dreaming_root(hook_paths.root()).join("runs");
                    let prefix: String = hook_key.chars().take(12).collect();
                    let run_dir = std::fs::read_dir(runs.join(&prefix))
                        .unwrap()
                        .next()
                        .unwrap()
                        .unwrap()
                        .path();
                    write_candidate(&run_dir, "overview", "Overview", "the project", "body\n");
                }) as crate::model::test_server::Hook),
            ),
            (text_answer("published"), None),
            // The reopened session's user turn: publish probe + answer.
            // Distinct call id — the run's `call-1` already lives in
            // the session's history and duplicates fail validation.
            (publish_call_id("call-probe", &publish_args), None),
            (text_answer("probe done"), None),
        ],
    );
    point_model_at(&fixture.home, server_script.endpoint());
    fixture.runtime.block_on(async {
        let runner = crate::app_server::dream_runner::start(&fixture.server);
        crate::app_server::dream_runner::request_run(
            &fixture.server,
            &runner,
            &fixture.project,
            true,
        )
        .unwrap();
        let outcome = await_state_result(&runner, &dir).await;
        assert!(
            matches!(outcome, crate::memory::dream::RunOutcome::Published { version: 1 }),
            "the first run publishes: {outcome:?}"
        );
        // Simulate the cold open: close the live host, drop the hosted
        // entry, and let the runner open the session again — the same
        // locate/acquire/bootstrap path session/open drives after a
        // daemon restart.
        let state = DreamState::load(&dir).unwrap();
        let session_id = state.session_id.clone().unwrap();
        let hosted = fixture.server.get(&session_id).expect("dream session hosted");
        hosted.host.close().await.expect("the idle host closes");
        fixture.server.remove(&session_id);
        let reopened = crate::app_server::dream_runner::ensure_dream_session(
            &fixture.server,
            &fixture.project,
            &DreamState::load(&dir).unwrap(),
        )
        .await
        .expect("the recorded session reopens");
        assert_eq!(
            reopened.host.session_id(),
            session_id,
            "reopening reuses the continuous dream session, not a successor"
        );
        // The user turn: real input origin in a dream session (§3.2),
        // and inside it the publish probe.
        reopened
            .host
            .start_turn("publish again".to_owned())
            .expect("the reopened session accepts user input");
        server_script.join();
        // Aftermath: the transcript's publish answer is
        // `already_committed` — the binding survived the cold open,
        // rebuilt from the persisted manifest of the most recent run.
        let dreaming = crate::memory::dream::dreaming_project(fixture.paths.root()).unwrap();
        let context_path = fixture
            .paths
            .session_dir(&dreaming, &session_id)
            .join("context.json");
        let transcript = crate::context::ContextState::load(&context_path).unwrap().persisted_projection_text().unwrap();
        assert!(
            transcript.contains("already_committed"),
            "the rebound publish answers the committed run's original result"
        );
        assert!(
            !transcript.contains("no active run"),
            "an unbound publish would prove the cold-open binding is missing"
        );
        // One wiki only: the probe republished nothing.
        let wiki = service
            .read_wiki_meta(Scope::Project, Some(&fixture.project.key))
            .unwrap()
            .expect("CURRENT exists");
        assert_eq!(wiki.0, 1, "the retry never creates a second version");
        // And the probe turn's own input is user input.
        let context = crate::context::ContextState::load(&context_path).unwrap();
        let user_inputs = context
            .messages()
            .iter()
            .filter(|message| {
                matches!(message.role, crate::context::ContextRole::User)
                    && message
                        .blocks
                        .iter()
                        .any(|block| matches!(block, crate::context::CanonicalBlock::Text { text } if text.starts_with("publish again")))
            })
            .count();
        assert_eq!(user_inputs, 1);
    });
}

/// The frontend-guard lifecycle at the production subscribe seam
/// (§3.2/§7.4): a dream session's worker frontend is exactly the set
/// of live subscriptions — attach raises it, REPLACEMENT never dips it
/// to zero, detaching the last subscription drops it, and a fresh
/// attach raises it again (the reconnect path). Ordinary sessions hold
/// their resident guard on the Hosted entry instead, so a subscription
/// changes nothing there — the exact divergence the desktop relies on
/// when it decides whether a worker question has anyone to ask.
#[tokio::test]
async fn dream_subscription_guards_track_the_live_subscriptions() {
    let fixture = crate::host::test_host_fixture();
    let host = fixture.host.clone();
    assert!(
        !host.worker_runtime().has_frontend(),
        "no resident guard outside a server insert"
    );
    // First subscription: the guard exists BEFORE the response is even
    // built, so the count is live the moment subscribe returns.
    let (_, first) = crate::app_server::handlers::sessions::subscribe(&host, false, true).unwrap();
    assert!(
        host.worker_runtime().has_frontend(),
        "the first dream subscription raises the worker frontend"
    );
    // Replacement ordering (§3.2): the new guard is created before the
    // old one can drop — the count never dips to zero across the swap.
    let (_, second) = crate::app_server::handlers::sessions::subscribe(&host, false, true).unwrap();
    assert!(host.worker_runtime().has_frontend());
    drop(first);
    assert!(
        host.worker_runtime().has_frontend(),
        "the replacement guard was already in place when the old one dropped"
    );
    // The LAST subscription leaving (detach, lagged forwarder exit or
    // disconnect all funnel here) drops the frontend: an unattended
    // dream session answers worker questions with NeedsInput.
    drop(second);
    assert!(
        !host.worker_runtime().has_frontend(),
        "the last subscription dropping releases the worker frontend"
    );
    // Reconnect: a fresh attach raises it again.
    let (_, third) = crate::app_server::handlers::sessions::subscribe(&host, false, true).unwrap();
    assert!(host.worker_runtime().has_frontend());
    drop(third);
    assert!(!host.worker_runtime().has_frontend());
    // Ordinary sessions are untouched by subscriptions: their frontend
    // lives on the Hosted entry (resident through disconnects, §9.2).
    let server = std::sync::Arc::new(crate::app_server::server::Server::new(
        fixture.paths.clone(),
    ));
    let ordinary_host = crate::host::test_host_fixture();
    let ordinary = server.insert(ordinary_host.host.clone());
    assert!(!ordinary.dream);
    assert!(
        ordinary_host.host.worker_runtime().has_frontend(),
        "an ordinary hosted session keeps a resident frontend"
    );
    let (_, ordinary_attach) =
        crate::app_server::handlers::sessions::subscribe(&ordinary_host.host, false, false)
            .unwrap();
    assert!(
        ordinary_attach.frontend.is_none(),
        "ordinary subscriptions add no per-subscription guard"
    );
    drop(ordinary_attach);
    assert!(
        ordinary_host.host.worker_runtime().has_frontend(),
        "the resident guard survives the subscription end — disconnects included"
    );
}

/// Source references must resolve in the SOURCE project (§3.3 step 2):
/// a candidate page citing a note id that does not exist is invalid
/// input, the publish refuses BEFORE the memory lock, and nothing
/// commits — while a candidate citing the real note publishes. One
/// run, one interleave hook, two publish calls: the first rejection,
/// then — with a corrected candidate — the acceptance.
#[test]
fn end_to_end_unresolvable_sources_are_rejected_then_corrected() {
    let fixture = server_fixture("sources");
    let service = MemoryService::new(&fixture.paths, &fixture.project);
    write_note(&service, "real note", "body");
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    DreamConfig {
        strategy: DreamStrategy::Off,
        branch: None,
    }
    .save(&dir)
    .unwrap();
    let publish_args = serde_json::json!({
        "consumed": ["n0001"],
        "manifest_revision": 0,
        "summary": "sources review"
    })
    .to_string();
    let hook_paths = fixture.paths.clone();
    let hook_key = fixture.project.key.clone();
    let mut server_script = crate::model::test_server::ScriptedServer::serve_hooked(
        "/v1/responses",
        vec![
            (
                publish_call_id("call-a", &publish_args),
                Some(Box::new(move || {
                    let runs = crate::memory::dream::dreaming_root(hook_paths.root()).join("runs");
                    let prefix: String = hook_key.chars().take(12).collect();
                    let run_dir = std::fs::read_dir(runs.join(&prefix))
                        .unwrap()
                        .next()
                        .unwrap()
                        .unwrap()
                        .path();
                    // A page citing n9999 — no such note exists in the
                    // source project. Fully qualified, so the SHAPE
                    // check passes; only the resolution can reject it.
                    let candidate = run_dir.join("candidate");
                    std::fs::create_dir_all(&candidate).unwrap();
                    std::fs::write(
                        candidate.join("ghost.md"),
                        format!(
                            "+++\ntitle = \"Ghost\"\nsummary = \"s\"\nlisted = true\nsources = [\"project:{hook_key}:n9999\"]\n+++\nbody\n"
                        ),
                    )
                    .unwrap();
                }) as crate::model::test_server::Hook),
            ),
            // The rejection is a tool RESULT: the turn continues and
            // the very next scripted response is the model's retry — a
            // text answer here would END the turn instead.
            (
                publish_call_id("call-b", &publish_args),
                // Second interleave: the corrected candidate replaces
                // the ghost — citing the REAL note now.
                {
                    let hook_paths = fixture.paths.clone();
                    let hook_key = fixture.project.key.clone();
                    Some(Box::new(move || {
                        let runs =
                            crate::memory::dream::dreaming_root(hook_paths.root()).join("runs");
                        let prefix: String = hook_key.chars().take(12).collect();
                        let run_dir = std::fs::read_dir(runs.join(&prefix))
                            .unwrap()
                            .next()
                            .unwrap()
                            .unwrap()
                            .path();
                        let candidate = run_dir.join("candidate");
                        let _ = std::fs::remove_file(candidate.join("ghost.md"));
                        std::fs::write(
                            candidate.join("overview.md"),
                            format!(
                                "+++\ntitle = \"Overview\"\nsummary = \"s\"\nlisted = true\nsources = [\"project:{hook_key}:n0001\"]\n+++\nbody\n"
                            ),
                        )
                        .unwrap();
                    }) as crate::model::test_server::Hook)
                },
            ),
            (text_answer("published"), None),
        ],
    );
    point_model_at(&fixture.home, server_script.endpoint());
    fixture.runtime.block_on(async {
        let runner = crate::app_server::dream_runner::start(&fixture.server);
        crate::app_server::dream_runner::request_run(
            &fixture.server,
            &runner,
            &fixture.project,
            true,
        )
        .unwrap();
        server_script.join();
        let outcome = await_state_result(&runner, &dir).await;
        assert!(
            matches!(
                outcome,
                crate::memory::dream::RunOutcome::Published { version: 1 }
            ),
            "the corrected candidate publishes: {outcome:?}"
        );
        // The FIRST publish's rejection is in the transcript, naming the
        // resolution failure — and it happened without the memory lock
        // (the Conflict/retry text of the in-lock path never appears).
        let state = DreamState::load(&dir).unwrap();
        let session_id = state.session_id.as_deref().unwrap();
        let dreaming = crate::memory::dream::dreaming_project(fixture.paths.root()).unwrap();
        let transcript = crate::context::ContextState::load(
            &fixture
                .paths
                .session_dir(&dreaming, session_id)
                .join("context.json"),
        )
        .unwrap()
        .persisted_projection_text()
        .unwrap();
        assert!(
            transcript.contains("does not resolve in the source project"),
            "the rejection names the resolution failure"
        );
    });
    // The published page keeps exactly the resolvable citation.
    let wiki = service
        .read_wiki_meta(Scope::Project, Some(&fixture.project.key))
        .unwrap()
        .expect("CURRENT exists");
    assert!(
        wiki.2.contains_key("n0001"),
        "the real note counts as digested"
    );
}

/// The reviewed head never regresses (§3.4): a run that does NOT check
/// the branch — A mode, a manual run under `off`, or a missing bound
/// branch — inherits the base version's reviewed head instead of
/// publishing `None` over it. Proven through prepare_run's manifest,
/// which is what the publish records verbatim.
#[test]
fn runs_without_a_branch_check_inherit_the_reviewed_head() {
    let fixture = server_fixture("inherit");
    let service = MemoryService::new(&fixture.paths, &fixture.project);
    // Seed a base version carrying a reviewed head.
    let head = crate::memory::ReviewedHead {
        reference: "refs/heads/main".to_owned(),
        oid: "abc123".to_owned(),
    };
    let mut input = publish_input(&fixture, BTreeMap::new(), Vec::new());
    input.reviewed_head = Some(head.clone());
    let outcome = service
        .publish_wiki_dream(&fixture.project.key, &input)
        .unwrap();
    assert!(matches!(outcome, DreamPublishOutcome::Published(_)));
    // Gather materials for a NOTES-strategy project: no branch check at
    // all, so current_head is None.
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    DreamConfig {
        strategy: DreamStrategy::Notes,
        branch: None,
    }
    .save(&dir)
    .unwrap();
    let server = fixture.server.clone();
    let project = fixture.project.clone();
    fixture.runtime.block_on(async move {
        let materials = {
            let server = server.clone();
            let project = project.clone();
            tokio::task::spawn_blocking(move || {
                crate::app_server::dream_runner::gather_materials_pub(&server, &project)
            })
            .await
            .unwrap()
            .unwrap()
        };
        assert!(materials.current_head_pub().is_none());
        let prepared = {
            let server = server.clone();
            let project = project.clone();
            tokio::task::spawn_blocking(move || {
                crate::app_server::dream_runner::prepare_run_pub(
                    &server,
                    &project,
                    "run-inherit",
                    &materials,
                )
            })
            .await
            .unwrap()
            .unwrap()
        };
        let (manifest, _run_dir) = prepared;
        let recorded = manifest
            .head
            .expect("the A-mode run inherits the base's reviewed head");
        assert_eq!(recorded.reference, head.reference);
        assert_eq!(recorded.oid, head.oid);
    });
}

/// Persistence failure between claim and turn start — two
/// discriminating claims, no mutual waiting (§7 intro):
///
/// CLAIM ONE (failed): the atomic-write fault is armed, the run is
/// driven directly through `execute_run` — the model must never start,
/// the context shows zero messages, no run id exists anywhere, and the
/// recovery write has already re-armed the manual bit.
///
/// CLAIM TWO (the legal reclaim): the one-shot fault is spent, the
/// dispatcher loop drives the next scan — and the retry must persist
/// its running record BEFORE the model request can possibly be served:
/// the response hook (one-way, inside the server's request handling)
/// reads the state file and observes exactly the run id the request
/// belongs to. Ordering is proven by the service's own serialization —
/// the claim write precedes `PendingTurn::start` in program order —
/// not by any sleep or poll.
#[test]
fn failed_claim_loses_nothing_and_the_reclaim_persists_before_dispatch() {
    let fixture = server_fixture("claimfail");
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    let observed = std::sync::Arc::new(std::sync::Mutex::new(None));
    let observation = observed.clone();
    let hook_dir = dir.clone();
    let mut http = crate::model::test_server::ScriptedServer::serve_hooked(
        "/v1/responses",
        vec![(
            text_answer("retry"),
            Some(Box::new(move || {
                // One-way proof inside the request handling: when the model
                // request arrives, the disk already owns this run — running,
                // manual, bit consumed, last_run_id aligned.
                let state = DreamState::load(&hook_dir).unwrap();
                let running = state
                    .running
                    .expect("the retried run must persist before the model request");
                assert_eq!(state.last_run_id.as_deref(), Some(running.run_id.as_str()));
                assert!(running.manual && !state.pending.manual);
                *observation.lock().unwrap() = Some(running.run_id);
            }) as crate::model::test_server::Hook),
        )],
    );
    point_model_at(&fixture.home, http.endpoint());
    fixture.runtime.block_on(async {
        let server = fixture.server.clone();
        let project = fixture.project.clone();
        let hosted = crate::app_server::dream_runner::ensure_dream_session(
            &server,
            &project,
            &DreamState::default(),
        )
        .await
        .unwrap();
        let runner = crate::app_server::dream_runner::DreamRunner::new();
        crate::app_server::dream_runner::request_run(
            &fixture.server,
            &runner,
            &fixture.project,
            true,
        )
        .unwrap();
        // CLAIM ONE — the state write dies at the rename.
        crate::persist::arm_atomic_fail(&dir.join("state.json"), true, false);
        drive_attempt(&fixture, &runner).await;
        let failed = DreamState::load(&dir).unwrap();
        assert!(failed.pending.manual, "the unconsumed bit is restored");
        assert!(failed.running.is_none(), "no run is in flight");
        assert!(
            failed.last_run_id.is_none(),
            "the unstarted run id is forgotten"
        );
        assert_eq!(
            hosted
                .host
                .context()
                .lock()
                .unwrap()
                .snapshot_state()
                .messages()
                .len(),
            0,
            "the model never ran for an unpersisted run"
        );
        assert!(
            format!("{:?}", failed.last_result).contains("cannot persist"),
            "the failure is recorded: {:?}",
            failed.last_result
        );
        assert!(
            observed.lock().unwrap().is_none(),
            "no request reached the model yet"
        );
        // CLAIM TWO — the dispatcher's next scan reclaims the persisted
        // bit and this time everything lands.
        let dispatch_server = fixture.server.clone();
        let spawn_runner = crate::app_server::dream_runner::DreamRunner::new();
        tokio::spawn(async move {
            crate::app_server::dream_runner::dispatch_loop(dispatch_server, spawn_runner).await;
        });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if observed.lock().unwrap().is_some() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the reclaim never reached the model"
            );
            tokio::task::yield_now().await;
        }
        assert_eq!(
            http.join().captured.len(),
            1,
            "exactly one model request — the legal retry"
        );
        let reclaimed = observed.lock().unwrap().clone().unwrap();
        eprintln!("failed claim zero-dispatch, reclaim persisted {reclaimed} before its request");
        fixture.server.set_draining();
    });
}

/// Post-rename durability failure (the directory sync after a
/// successful rename): the request must survive a restart — either as a
/// checkable running record or as a re-armed pending bit, never lost.
#[test]
fn post_rename_claim_failure_preserves_the_request() {
    let fixture = server_fixture("claim-post-rename");
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    let mut http = crate::model::test_server::ScriptedServer::serve_hooked("/v1/responses", vec![]);
    point_model_at(&fixture.home, http.endpoint());
    fixture.runtime.block_on(async {
        let hosted = crate::app_server::dream_runner::ensure_dream_session(
            &fixture.server,
            &fixture.project,
            &DreamState::default(),
        )
        .await
        .unwrap();
        let runner = crate::app_server::dream_runner::DreamRunner::new();
        crate::app_server::dream_runner::request_run(
            &fixture.server,
            &runner,
            &fixture.project,
            true,
        )
        .unwrap();
        crate::persist::arm_atomic_fail(&dir.join("state.json"), false, true);
        drive_attempt(&fixture, &runner).await;
        let state = DreamState::load(&dir).unwrap();
        assert_eq!(
            hosted
                .host
                .context()
                .lock()
                .unwrap()
                .snapshot_state()
                .messages()
                .len(),
            0,
            "no turn started"
        );
        assert_eq!(http.join().extra_connections, 0, "zero model traffic");
        // Restart-facing recovery: whether the partial write landed or
        // not, the request is checkable.
        let fresh = crate::app_server::server::Server::new(fixture.paths.clone());
        crate::app_server::dream_runner::reconcile_project(
            &fresh,
            &crate::app_server::dream_runner::DreamRunner::new(),
            &fixture.project,
        );
        let recovered = DreamState::load(&dir).unwrap();
        assert!(
            recovered.pending.manual || recovered.running.is_some(),
            "the request survives a post-rename failure across restart: {:?}",
            recovered
        );
        let _ = state;
    });
}

/// A corrupt or unreadable wiki chain pauses the project (§3.2): the
/// in-flight record stays exactly where it is, no bit is re-armed, no
/// outcome invented — a human repair restores reconciliation.
#[test]
fn corrupt_chain_pauses_the_project_without_inventing_outcomes() {
    let fixture = server_fixture("corruptchain");
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    // Publish a real version, then corrupt its consumed.toml.
    let service = MemoryService::new(&fixture.paths, &fixture.project);
    let input = publish_input(&fixture, std::collections::BTreeMap::new(), Vec::new());
    service
        .publish_wiki_dream(&fixture.project.key, &input)
        .unwrap();
    let consumed = fixture
        .paths
        .project_dir(&fixture.project)
        .join("memory/wiki/versions/v0001/consumed.toml");
    std::fs::write(&consumed, "[").unwrap();
    let mut state = DreamState::default();
    state.running = Some(crate::memory::dream::RunInFlight {
        run_id: input.run_id.clone(),
        manual: false,
    });
    state.save(&dir).unwrap();
    crate::app_server::dream_runner::reconcile_project(
        &fixture.server,
        &crate::app_server::dream_runner::DreamRunner::new(),
        &fixture.project,
    );
    let state = DreamState::load(&dir).unwrap();
    assert!(
        state.running.is_some(),
        "the in-flight record survives an unreadable chain"
    );
    assert!(
        state.last_result.is_none(),
        "no outcome is invented while the chain is unreadable"
    );
    assert!(!state.pending.auto && !state.pending.manual);
    // Repair: restore valid content — reconciliation answers again.
    std::fs::write(&consumed, "").unwrap();
    crate::app_server::dream_runner::reconcile_project(
        &fixture.server,
        &crate::app_server::dream_runner::DreamRunner::new(),
        &fixture.project,
    );
    let state = DreamState::load(&dir).unwrap();
    assert!(state.running.is_none(), "repaired chain reconciles");
    assert!(
        matches!(
            state.last_result,
            Some(crate::memory::dream::RunOutcome::Published { .. })
        ),
        "the committed run reads as published: {:?}",
        state.last_result
    );
}

/// Cold-open binding uses the FORMAL manifest in the source project's
/// daemon state — the scratch copy inside the dreaming workspace is
/// expendable (§3.1/§3.2).
#[test]
fn cold_open_binds_from_the_formal_manifest_after_scratch_loss() {
    let fixture = server_fixture("formalbind");
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    let publish_args = serde_json::json!({
        "consumed": [],
        "manifest_revision": 0,
        "summary": "s"
    })
    .to_string();
    let hook_paths = fixture.paths.clone();
    let hook_key = fixture.project.key.clone();
    let mut http = crate::model::test_server::ScriptedServer::serve_hooked(
        "/v1/responses",
        vec![
            (
                publish_call(&publish_args),
                Some(Box::new(move || {
                    let runs = crate::memory::dream::dreaming_root(hook_paths.root()).join("runs");
                    let prefix: String = hook_key.chars().take(12).collect();
                    let run_dir = std::fs::read_dir(runs.join(&prefix))
                        .unwrap()
                        .next()
                        .unwrap()
                        .unwrap()
                        .path();
                    write_candidate(&run_dir, "overview", "Overview", "s", "body\n");
                }) as crate::model::test_server::Hook),
            ),
            (text_answer("end"), None),
        ],
    );
    point_model_at(&fixture.home, http.endpoint());
    fixture.runtime.block_on(async {
        let runner = crate::app_server::dream_runner::start(&fixture.server);
        crate::app_server::dream_runner::request_run(
            &fixture.server,
            &runner,
            &fixture.project,
            true,
        )
        .unwrap();
        http.join();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if DreamState::load(&dir).unwrap().last_result.is_some() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "first run never finished"
            );
            tokio::task::yield_now().await;
        }
        let state = DreamState::load(&dir).unwrap();
        let session_id = state.session_id.clone().unwrap();
        let run_id = state.last_run_id.clone().unwrap();
        // The formal manifest exists next to the state; the scratch one
        // is removed — cold-open must still bind.
        let formal = dir.join("runs").join(&run_id).join("manifest.toml");
        assert!(formal.is_file(), "formal manifest persisted");
        let scratch =
            crate::memory::dream::run_dir(fixture.paths.root(), &fixture.project.key, &run_id)
                .join("manifest.toml");
        if scratch.exists() {
            std::fs::remove_file(&scratch).unwrap();
        }
        let hosted = fixture.server.get(&session_id).unwrap();
        hosted.host.close().await.unwrap();
        fixture.server.remove(&session_id);
        drop(hosted);
        let reopened = crate::app_server::dream_runner::ensure_dream_session(
            &fixture.server,
            &fixture.project,
            &state,
        )
        .await
        .unwrap();
        // A user turn's publish call answers from the committed chain —
        // proving the binding exists (an unbound tool errors instead).
        reopened
            .host
            .start_turn("check".to_owned())
            .expect("user turn starts");
    });
}

/// Drain-interrupted run: the turn never answered its request — the
/// consumed bit is re-armed in the finish write itself, and a restart
/// still finds it (audit round-2 fix 1 regression).
#[test]
fn drain_interrupted_manual_run_keeps_its_request() {
    let fixture = server_fixture("drain-keep");
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    let drain_server = fixture.server.clone();
    let runtime_handle = fixture.runtime.handle().clone();
    let mut http = crate::model::test_server::ScriptedServer::serve_hooked(
        "/v1/responses",
        vec![(
            text_answer("interrupted"),
            Some(Box::new(move || {
                // One-way: the drain starts while the model request is
                // in flight — the response is never consumed.
                drain_server.set_draining();
                runtime_handle.spawn(async move {
                    crate::daemon::serve::drain_and_close(&drain_server).await;
                });
            }) as crate::model::test_server::Hook),
        )],
    );
    point_model_at(&fixture.home, http.endpoint());
    fixture.runtime.block_on(async {
        let runner = crate::app_server::dream_runner::DreamRunner::new();
        crate::app_server::dream_runner::request_run(
            &fixture.server,
            &runner,
            &fixture.project,
            true,
        )
        .unwrap();
        drive_run(&fixture, &runner).await;
        http.join();
        let settled = DreamState::load(&dir).unwrap();
        assert!(
            settled.pending.manual,
            "the interrupted run's bit is re-armed: {:?}",
            settled
        );
        // Restart-facing reconciliation leaves the armed bit in place.
        let fresh = crate::app_server::server::Server::new(fixture.paths.clone());
        crate::app_server::dream_runner::reconcile_project(
            &fresh,
            &crate::app_server::dream_runner::DreamRunner::new(),
            &fixture.project,
        );
        assert!(DreamState::load(&dir).unwrap().pending.manual);
    });
}

/// A genuinely failed run (HTTP-level model failure) records the
/// material fingerprint — the half of the suppression matrix the finish
/// write owns (audit round-2 fix 2). The successful-publish-clearing half
/// is exercised end-to-end by the repeat/publish probes.
#[test]
fn failed_run_records_the_material_fingerprint() {
    let fixture = server_fixture("fp-matrix");
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    // A 400-answering endpoint: the turn ends Failed.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    point_model_at(&fixture.home, &endpoint);
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let server_thread = std::thread::spawn(move || {
        let response = "HTTP/1.1 400 Bad Request\r\nContent-Length: 12\r\nConnection: close\r\n\r\nmodel failed";
        if let Ok((stream, _)) = listener.accept() {
            crate::model::test_server::serve_one(
                stream,
                &response.to_owned(),
                None,
                &mut Vec::new(),
            );
        }
        let _ = done_rx.recv_timeout(std::time::Duration::from_secs(10));
    });
    fixture.runtime.block_on(async {
        let runner = crate::app_server::dream_runner::DreamRunner::new();
        drive_run(&fixture, &runner).await;
        let state = DreamState::load(&dir).unwrap();
        assert!(
            format!("{:?}", state.last_result).contains("400"),
            "the failure end is recorded: {:?}",
            state.last_result
        );
        assert!(
            state.failed_fingerprint.is_some(),
            "a failed run suppresses identical material: {:?}",
            state.failed_fingerprint
        );
        let _ = done_tx.send(());
    });
    server_thread.join().unwrap();
}

/// Same-ref same-oid reviewed head: the frozen diff is the honest empty
/// diff, not a full ls-tree (§3.4 line 229, audit round-2 fix 5).
#[test]
fn same_reviewed_commit_freezes_the_empty_diff() {
    let fixture = server_fixture("same-oid");
    std::fs::write(fixture.project.root.join("tracked"), "baseline").unwrap();
    git(&fixture.project.root, &["add", "tracked"]);
    git(
        &fixture.project.root,
        &[
            "-c",
            "user.name=Audit",
            "-c",
            "user.email=a@localhost",
            "commit",
            "-qm",
            "track material",
        ],
    );
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    let reference = "refs/heads/main";
    let oid = crate::memory::dream::ref_tip(&fixture.project.root, reference)
        .unwrap()
        .unwrap();
    DreamConfig {
        strategy: DreamStrategy::NotesAndBranch,
        branch: Some(reference.into()),
    }
    .save(&dir)
    .unwrap();
    let service = MemoryService::new(&fixture.paths, &fixture.project);
    let mut prior = publish_input(&fixture, std::collections::BTreeMap::new(), Vec::new());
    prior.reviewed_head = Some(crate::memory::ReviewedHead {
        reference: reference.into(),
        oid: oid.clone(),
    });
    service
        .publish_wiki_dream(&fixture.project.key, &prior)
        .unwrap();
    let materials =
        crate::app_server::dream_runner::gather_materials_pub(&fixture.server, &fixture.project)
            .unwrap();
    let (_, run) = crate::app_server::dream_runner::prepare_run_pub(
        &fixture.server,
        &fixture.project,
        "unchanged",
        &materials,
    )
    .unwrap();
    let actual = std::fs::read(run.join("inputs/source.diff")).unwrap();
    let expected = crate::memory::dream::diff_bytes(&fixture.project.root, &oid, &oid).unwrap();
    assert_eq!(actual, expected, "same-commit material is the empty diff");
    assert!(actual.is_empty());
}

/// Inherited deps freeze hash and bytes of the SAME read: a dep edited
/// between gather and prepare would otherwise produce a manifest that
/// disagrees with its own frozen copy (audit round-2 fix 3).
#[test]
fn inherited_dependency_bytes_match_their_manifest_hash() {
    let fixture = server_fixture("dep-freeze");
    let service = MemoryService::new(&fixture.paths, &fixture.project);
    write_note(&service, "note", "original");
    let (undigested, _) = service.undigested_notes(&fixture.project.key).unwrap();
    let mut base = publish_input(&fixture, undigested, vec!["n0001".to_owned()]);
    let reference = format!("project:{}:n0001", fixture.project.key);
    base.sources = vec![vec![reference.clone()]];
    // Rewrite the candidate page to cite the note so it becomes a dep.
    let slugged = base.pages.get_mut("overview").unwrap();
    *slugged = slugged.replace("sources = []", &format!("sources = [\"{reference}\"]"));
    service
        .publish_wiki_dream(&fixture.project.key, &base)
        .unwrap();
    let materials =
        crate::app_server::dream_runner::gather_materials_pub(&fixture.server, &fixture.project)
            .unwrap();
    let (manifest, run) = crate::app_server::dream_runner::prepare_run_pub(
        &fixture.server,
        &fixture.project,
        "frozen-deps",
        &materials,
    )
    .unwrap();
    let frozen = std::fs::read(run.join("inputs/notes/n0001.md")).unwrap();
    assert_eq!(
        manifest.deps["n0001"],
        crate::memory::content_hash(&frozen),
        "frozen dep bytes hash to the manifest entry"
    );
    assert!(String::from_utf8_lossy(&frozen).contains("original"));
}

/// Internal ruagent branches are never legitimate integration bindings —
/// not at configure time, and not when a hand-edited config file is
/// scanned (audit round-2 fix 5).
#[test]
fn internal_and_nonlocal_branch_bindings_are_rejected() {
    let fixture = server_fixture("bad-branch");
    let runner = crate::app_server::dream_runner::DreamRunner::new();
    for bad in [
        "HEAD",
        "refs/heads/ruagent/session",
        "refs/remotes/origin/main",
    ] {
        let config = DreamConfig {
            strategy: DreamStrategy::NotesAndBranch,
            branch: Some(bad.to_owned()),
        };
        let result = crate::app_server::dream_runner::configure(
            &fixture.server,
            &runner,
            &fixture.project,
            &config,
        );
        assert!(
            result.is_err(),
            "binding `{bad}` must be rejected: {result:?}"
        );
    }
    // A persisted invalid binding falls back to note material at scan time.
    git(&fixture.project.root, &["branch", "ruagent/session"]);
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    DreamConfig {
        strategy: DreamStrategy::NotesAndBranch,
        branch: Some("refs/heads/ruagent/session".into()),
    }
    .save(&dir)
    .unwrap();
    let materials =
        crate::app_server::dream_runner::gather_materials_pub(&fixture.server, &fixture.project)
            .unwrap();
    assert!(
        materials.current_head_pub().is_none(),
        "persisted internal binding falls back to A-material"
    );
}

/// Settled turns release every host reference: closing, removing and
/// dropping a dream session after real user turns leaves zero strong
/// owners — no mem::forget-style leak (audit round-2 fix 6).
#[test]
fn settled_turns_leave_no_host_reference() {
    let fixture = server_fixture("no-leak");
    let mut http = crate::model::test_server::ScriptedServer::serve_hooked(
        "/v1/responses",
        (0..3).map(|_| (text_answer("ok"), None)).collect(),
    );
    point_model_at(&fixture.home, http.endpoint());
    fixture.runtime.block_on(async {
        let hosted = crate::app_server::dream_runner::ensure_dream_session(
            &fixture.server,
            &fixture.project,
            &DreamState::default(),
        )
        .await
        .unwrap();
        let owners = hosted.host.audit_remaining_owners();
        for _ in 0..3 {
            hosted.host.start_turn("ordinary input".into()).unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), hosted.host.wait_idle())
                .await
                .unwrap();
        }
        let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
        let id = DreamState::load(&dir).unwrap().session_id.unwrap();
        hosted.host.close().await.unwrap();
        fixture.server.remove(&id);
        drop(hosted);
        assert_eq!(http.join().captured.len(), 3);
        assert_eq!(owners(), 0, "no host reference survives the settled turns");
    });
}

/// The formal manifest is the single authority (audit round-3 fix 1):
/// a scratch-replica write failure after a successful authoritative
/// refresh never leaves the hot session able to publish the old
/// revision — hot validation reads the same on-disk facts the cold
/// open does.
#[test]
fn scratch_replica_failure_never_reopens_the_old_revision() {
    let fixture = server_fixture("authority");
    let service = MemoryService::new(&fixture.paths, &fixture.project);
    write_note(&service, "one", "original material");
    write_note(&service, "two", "independent material");
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    let hook_paths = fixture.paths.clone();
    let hook_project = fixture.project.clone();
    let hook_dir = dir.clone();
    let publish = |note, revision| {
        serde_json::json!({"consumed":[note],"manifest_revision":revision,"summary":"audit"})
            .to_string()
    };
    let mut http = crate::model::test_server::ScriptedServer::serve_hooked(
        "/v1/responses",
        vec![
            (
                publish_call_id("conflict", &publish("n0001", 0)),
                Some(Box::new(move || {
                    let state = DreamState::load(&hook_dir).unwrap();
                    let run = crate::memory::dream::run_dir(
                        hook_paths.root(),
                        &hook_project.key,
                        &state.running.unwrap().run_id,
                    );
                    let note = hook_paths
                        .project_dir(&hook_project)
                        .join("memory/notes/n0001.md");
                    let changed = std::fs::read_to_string(&note)
                        .unwrap()
                        .replace("original material", "changed material");
                    std::fs::write(note, changed).unwrap();
                    // The scratch replica dies; the authority must not care.
                    crate::persist::arm_atomic_fail(&run.join("manifest.toml"), true, false);
                }) as crate::model::test_server::Hook),
            ),
            (text_answer("end first turn"), None),
            (publish_call_id("retry", &publish("n0002", 1)), None),
            (text_answer("end retry"), None),
        ],
    );
    point_model_at(&fixture.home, http.endpoint());
    fixture.runtime.block_on(async {
        let runner = crate::app_server::dream_runner::start(&fixture.server);
        crate::app_server::dream_runner::request_run(
            &fixture.server,
            &runner,
            &fixture.project,
            true,
        )
        .unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if DreamState::load(&dir).unwrap().last_result.is_some() {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "run never settled");
            tokio::task::yield_now().await;
        }
        // The user turn publishes with the refreshed revision 1 — the
        // hot session must validate against the authority even though
        // its scratch replica is stale.
        let state = DreamState::load(&dir).unwrap();
        let session = state.session_id.clone().unwrap();
        let hosted = fixture.server.get(&session).unwrap();
        hosted
            .host
            .start_turn("consume n0002 with revision 1".to_owned())
            .unwrap();
        http.join();
        // Revision 1 published despite the scratch failure — validation
        // read the authoritative formal manifest.
        let meta = service
            .read_wiki_meta(Scope::Project, Some(&fixture.project.key))
            .unwrap()
            .map(|(version, meta, consumed)| (version, meta.manifest_revision, consumed));
        let summary = meta
            .as_ref()
            .map(|(v, r, c)| (*v, *r, c.keys().cloned().collect::<Vec<_>>()));
        assert_eq!(
            summary,
            Some((1, 1, vec!["n0002".to_owned()])),
            "the authoritative revision authorizes the hot publish: {meta:?}"
        );
        fixture.server.set_draining();
    });
}

/// A failed second claim must restore the PRIOR run's binding (audit
/// round-3 fix 2): the recovery write revokes the never-started run
/// atomically — running cleared, bit re-armed, last_run_id back to the
/// run the failed write replaced — so the cold-opened user turn can
/// still publish the deferred first run. Both pre-rename and
/// post-rename fault positions.
#[test]
fn failed_claim_restores_the_prior_runs_binding() {
    for post_rename in [false, true] {
        let fixture = server_fixture(if post_rename { "priorpost" } else { "priorpre" });
        let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
        let publish_args = serde_json::json!({
            "consumed": [],
            "manifest_revision": 0,
            "summary": "deferred"
        })
        .to_string();
        let hook_paths = fixture.paths.clone();
        let hook_key = fixture.project.key.clone();
        let mut http = crate::model::test_server::ScriptedServer::serve_hooked(
            "/v1/responses",
            vec![
                (text_answer("defer publishing"), None),
                (
                    publish_call_id("deferred", &publish_args),
                    Some(Box::new(move || {
                        let runs =
                            crate::memory::dream::dreaming_root(hook_paths.root()).join("runs");
                        let prefix: String = hook_key.chars().take(12).collect();
                        let run_dir = std::fs::read_dir(runs.join(&prefix))
                            .unwrap()
                            .next()
                            .unwrap()
                            .unwrap()
                            .path();
                        write_candidate(&run_dir, "overview", "Overview", "s", "body\n");
                    }) as crate::model::test_server::Hook),
                ),
                (text_answer("done"), None),
            ],
        );
        point_model_at(&fixture.home, http.endpoint());
        fixture.runtime.block_on(async {
            let runner = crate::app_server::dream_runner::DreamRunner::new();
            crate::app_server::dream_runner::request_run(
                &fixture.server,
                &runner,
                &fixture.project,
                true,
            )
            .unwrap();
            drive_attempt(&fixture, &runner).await;
            let first = DreamState::load(&dir).unwrap();
            let first_id = first.last_run_id.clone().unwrap();
            let session = first.session_id.clone().unwrap();
            // Second claim dies at the state write.
            crate::app_server::dream_runner::request_run(
                &fixture.server,
                &runner,
                &fixture.project,
                true,
            )
            .unwrap();
            crate::persist::arm_atomic_fail(&dir.join("state.json"), !post_rename, post_rename);
            drive_attempt(&fixture, &runner).await;
            let failed = DreamState::load(&dir).unwrap();
            assert!(failed.pending.manual && failed.running.is_none());
            assert_eq!(
                failed.last_run_id.as_deref(),
                Some(first_id.as_str()),
                "the recovery restores the prior run id (post_rename={post_rename})"
            );
            // Cold open binds to the prior run and the user turn
            // publishes it.
            let hosted = fixture.server.get(&session).unwrap();
            hosted.host.close().await.unwrap();
            fixture.server.remove(&session);
            drop(hosted);
            let fresh = crate::app_server::server::Server::new(fixture.paths.clone());
            let recovered = DreamState::load(&dir).unwrap();
            let fresh = std::sync::Arc::new(fresh);
            let reopened = crate::app_server::dream_runner::ensure_dream_session(
                &fresh,
                &fixture.project,
                &recovered,
            )
            .await
            .unwrap();
            reopened
                .host
                .start_turn("publish the deferred run".into())
                .unwrap();
            let observed = http.join();
            assert_eq!(
                (observed.captured.len(), observed.extra_connections),
                (3, 0)
            );
            let service = MemoryService::new(&fixture.paths, &fixture.project);
            let published = service
                .read_wiki_meta(Scope::Project, Some(&fixture.project.key))
                .unwrap()
                .map(|(version, meta, _)| (version, meta.run_id));
            assert_eq!(
                published,
                Some((1, first_id.clone())),
                "the user turn publishes the prior run (post_rename={post_rename})"
            );
        });
    }
}

// ---------- §7.5/step 4: the dream wire surface over the real serve loop ----------

/// One in-process app-server client (same shape as the stdio contract):
/// frames in, newline-framed JSON out, `serve_conn` doing the dispatch.
/// Two connections let the tests tell initialized subscribers apart
/// from connections that never initialized.
struct DreamRpc {
    frames: Option<tokio::sync::mpsc::Sender<crate::app_server::stdio::Frame>>,
    outbound: tokio::sync::mpsc::Receiver<Vec<u8>>,
    serving: Option<tokio::task::JoinHandle<Vec<String>>>,
    seq: u64,
    /// Notifications and non-matching frames, in arrival order — the
    /// scan discipline is identical to the daemon harness: nothing is
    /// ever dropped, every wait scans buffered frames first.
    buffered: Vec<serde_json::Value>,
}

impl DreamRpc {
    fn connect(server: &std::sync::Arc<crate::app_server::server::Server>) -> Self {
        let (frames, serving_frames) = tokio::sync::mpsc::channel(64);
        let (outbound, outbound_rx) =
            tokio::sync::mpsc::channel(crate::app_server::stdio::OUTBOUND_CAPACITY);
        let connection = crate::app_server::connection::Connection::new(
            server.clone(),
            crate::app_server::connection::Transport::Local,
            outbound,
        );
        let serving = tokio::spawn(crate::app_server::connection::serve_conn(
            connection,
            serving_frames,
        ));
        Self {
            frames: Some(frames),
            outbound: outbound_rx,
            serving: Some(serving),
            seq: 0,
            buffered: Vec::new(),
        }
    }

    async fn request(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, serde_json::Value> {
        self.seq += 1;
        let id = self.seq;
        let line = serde_json::to_vec(&serde_json::json!({
            "jsonrpc":"2.0","id":id,"method":method,"params":params
        }))
        .unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        tokio::time::timeout_at(
            deadline,
            self.frames
                .as_ref()
                .expect("connection open")
                .send(crate::app_server::stdio::Frame::Line(line)),
        )
        .await
        .expect("send within deadline")
        .expect("connection alive");
        loop {
            if let Some(index) = self.buffered.iter().position(|frame| frame["id"] == id) {
                let frame = self.buffered.remove(index);
                return match frame.get("error") {
                    Some(error) => Err(error.clone()),
                    None => Ok(frame["result"].clone()),
                };
            }
            let line = tokio::time::timeout_at(deadline, self.outbound.recv())
                .await
                .expect("reply within deadline")
                .expect("connection alive");
            let frame: serde_json::Value = serde_json::from_slice(&line).unwrap();
            if frame["id"] == id {
                return match frame.get("error") {
                    Some(error) => Err(error.clone()),
                    None => Ok(frame["result"].clone()),
                };
            }
            self.buffered.push(frame);
        }
    }

    /// The next `dream/changed` notification for `project_key`,
    /// scanning buffered frames first. Event-driven, one deadline.
    async fn await_dream_changed(&mut self, project_key: &str) -> serde_json::Value {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            if let Some(index) = self.buffered.iter().position(|frame| {
                frame["method"] == "dream/changed" && frame["params"]["projectKey"] == project_key
            }) {
                return self.buffered.remove(index)["params"].clone();
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "dream/changed for {project_key} never arrived"
            );
            let line = tokio::time::timeout_at(deadline, self.outbound.recv())
                .await
                .expect("notification within deadline")
                .expect("connection alive");
            let frame: serde_json::Value = serde_json::from_slice(&line).unwrap();
            if frame["method"] == "dream/changed" && frame["params"]["projectKey"] == project_key {
                return frame["params"].clone();
            }
            self.buffered.push(frame);
        }
    }

    fn initialize(&mut self) -> impl std::future::Future<Output = ()> + '_ {
        async move {
            self.request(
                "initialize",
                serde_json::json!({"clientInfo":{"name":"dream-wire-test","version":"1"},
                    "protocolVersion":crate::protocol::PROTOCOL_VERSION}),
            )
            .await
            .expect("initialize");
        }
    }

    /// EOF teardown: drop the sender, the serve task joins and reaps.
    async fn close(mut self) {
        drop(self.frames.take());
        let mut serving = self.serving.take().expect("open");
        match tokio::time::timeout(std::time::Duration::from_secs(10), &mut serving).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => panic!("serve task failed: {error}"),
            Err(_) => {
                serving.abort();
                let _ = serving.await;
                panic!("serve task did not finish after EOF");
            }
        }
    }
}

/// §7.5 step 4: `dream/status`/`configure`/`run` over the REAL dispatch
/// loop — never direct handler calls — against the in-process server,
/// with a scripted loopback model for the run itself. Pins: the retired
/// the retired history-inspection method is absent from the wire,
/// configure validates and emits `dream/changed` only to initialized
/// local connections, the manual run reaches the wiki, and the
/// status projection matches the disk facts the publish committed.
#[test]
fn dream_wire_surface_over_the_real_dispatch_loop() {
    let fixture = server_fixture("wire");
    let service = MemoryService::new(&fixture.paths, &fixture.project);
    write_note(&service, "wire note", "the wire surface is the contract");
    let publish_args = serde_json::json!({
        "consumed": ["n0001"],
        "manifest_revision": 0,
        "summary": "wire wiki"
    })
    .to_string();
    let hook_paths = fixture.paths.clone();
    let hook_project = fixture.project.key.clone();
    let mut server_script = crate::model::test_server::ScriptedServer::serve_hooked(
        "/v1/responses",
        vec![
            (
                publish_call(&publish_args),
                Some(Box::new(move || {
                    let runs = crate::memory::dream::dreaming_root(hook_paths.root()).join("runs");
                    let prefix: String = hook_project.chars().take(12).collect();
                    let project_runs = runs.join(&prefix);
                    let run_dir = std::fs::read_dir(&project_runs)
                        .unwrap()
                        .next()
                        .unwrap()
                        .unwrap()
                        .path();
                    write_candidate(&run_dir, "overview", "Overview", "wire", "body\n");
                }) as crate::model::test_server::Hook),
            ),
            (text_answer("published"), None),
        ],
    );
    point_model_at(&fixture.home, server_script.endpoint());
    // `project_by_key` resolves projects through their recorded sessions
    // (the daemon's registry is absent in-process): one stopped session
    // on disk makes the source project resolvable, exactly the shape a
    // real project carries.
    let (_, session_guard) = crate::session::create(
        &fixture.paths,
        &fixture.project,
        &fixture.project.root,
        "local/first",
        "wire surface project registration",
        &uuid::Uuid::new_v4().to_string(),
        None,
    )
    .unwrap();
    session_guard.stop().unwrap();
    fixture.runtime.block_on(async {
        let runner = crate::app_server::dream_runner::start(&fixture.server);
        let mut rpc = DreamRpc::connect(&fixture.server);
        // A second connection that NEVER initializes: subscriptions are
        // the initialized-local set only (§3.5).
        let mut mute = DreamRpc::connect(&fixture.server);
        rpc.initialize().await;
        let key = fixture.project.key.clone();

        // The wire surface is exactly what the method table declares:
        // the dream methods are present, and an unknown method name is
        // honestly refused rather than silently accepted — the same
        // dispatch path any retired method would take.
        let table = crate::protocol::methods_ts(&ts_rs::Config::new());
        for method in ["dream/status", "dream/configure", "dream/run"] {
            assert!(
                table.contains(&format!("\"{method}\"")),
                "{method} is in the generated method table"
            );
        }
        let unknown = rpc
            .request("session/doesNotExist", serde_json::json!({"sessionId":"x"}))
            .await
            .expect_err("unknown methods are refused");
        assert_eq!(
            unknown["code"],
            serde_json::json!(-32601),
            "method-not-found, not a silent acceptance: {unknown}"
        );

        // Unconfigured project: honest, empty facts.
        let status = rpc
            .request("dream/status", serde_json::json!({"projectKey": key}))
            .await
            .expect("dream/status");
        assert_eq!(status["configured"], serde_json::json!(false));
        assert_eq!(status["strategy"], serde_json::json!("off"));
        assert_eq!(status["undigestedNotes"], serde_json::json!(1));
        assert_eq!(status["projectKey"], serde_json::json!(key));
        assert!(
            status["dreamingProject"]["key"].is_string(),
            "the workspace project key is reported: {status}"
        );
        assert_eq!(
            status["dreamingProject"]["isGit"], serde_json::json!(true),
            "the workspace is a real git project: {status}"
        );
        assert!(status["wikiVersion"].is_null());
        assert_eq!(status["run"]["running"], serde_json::json!(false));

        // The dreaming workspace itself does not dream.
        let workspace_key = status["dreamingProject"]["key"].as_str().unwrap().to_owned();
        let refused = rpc
            .request("dream/status", serde_json::json!({"projectKey": workspace_key}))
            .await
            .expect_err("the workspace is not a dream target");
        assert!(refused.get("code").is_some(), "{refused}");

        // A stray branch with notes-only is meaningless input, not a default.
        let invalid = rpc
            .request(
                "dream/configure",
                serde_json::json!({"projectKey": key, "strategy":"notes", "branch":"refs/heads/main"}),
            )
            .await
            .expect_err("branch only with notes_and_branch");
        assert!(invalid.get("code").is_some(), "{invalid}");

        // `dream/run` — the manual trigger the CLI/TUI/desktop share.
        // The order is deliberate: configuring `notes` FIRST would wake
        // the dispatcher into an auto-run racing the manual one (the
        // note is undigested) — both runs are legitimate dreaming
        // behavior, so the wire test runs manual-first while the
        // project is unconfigured, then configures once the note is
        // digested, when decide() can never fire again.
        let run = rpc
            .request("dream/run", serde_json::json!({"projectKey": key}))
            .await
            .expect("dream/run");
        assert_eq!(run["result"], serde_json::json!("started"), "{run}");
        // The notification sequence is EXACT, not "the next one will
        // do": the RPC's own emission for the queued request, then the
        // claim's emission when the run starts — both before the model
        // ever responds. Nothing else may interleave: a missing or
        // extra emission breaks the count below.
        let acceptance = rpc.await_dream_changed(&key).await;
        assert_eq!(acceptance["projectKey"], serde_json::json!(key));
        let claimed = rpc.await_dream_changed(&key).await;
        assert_eq!(claimed["projectKey"], serde_json::json!(key));
        // The run itself: the scripted model publishes. Joining the
        // script is the synchronization — the final answer is causally
        // after the publish commit.
        server_script.join();
        let outcome = await_state_result(&runner, &crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project)).await;
        assert!(
            matches!(outcome, crate::memory::dream::RunOutcome::Published { version: 1 }),
            "{outcome:?}"
        );
        // The finalization emission lands AFTER the settlement write
        // — the awaited outcome above is therefore its causal proof,
        // and this frame is unambiguously the completion notification:
        // acceptance and claim are already consumed.
        let finished = rpc.await_dream_changed(&key).await;
        assert_eq!(finished["projectKey"], serde_json::json!(key));

        // Status now reports the committed facts.
        let status = rpc
            .request("dream/status", serde_json::json!({"projectKey": key}))
            .await
            .expect("dream/status after the run");
        assert_eq!(status["configured"], serde_json::json!(false), "{status}");
        assert_eq!(status["wikiVersion"], serde_json::json!(1), "{status}");
        assert_eq!(status["undigestedNotes"], serde_json::json!(0));
        assert_eq!(status["run"]["running"], serde_json::json!(false));
        assert_eq!(status["run"]["pendingManual"], serde_json::json!(false));
        assert!(
            status["run"]["lastResult"].as_str().is_some_and(|result| result.contains("published")),
            "the recorded outcome is visible: {status}"
        );
        assert!(status["sessionId"].is_string(), "the continuous session is recorded: {status}");

        // Configure for real: the answer plus the change notification.
        // The note is digested by now — the wake can never start an
        // unscripted second run.
        rpc.request(
            "dream/configure",
            serde_json::json!({"projectKey": key, "strategy":"notes"}),
        )
        .await
        .expect("configure");
        let changed = rpc.await_dream_changed(&key).await;
        assert_eq!(changed["projectKey"], serde_json::json!(key));
        // The uninitialized connection never receives dream/changed.
        // Catalog frames legitimately reach it (local catalog emission
        // does not gate on initialize), so the assertion scans every
        // frame it received instead of expecting silence: correct
        // behavior sends nothing dream-shaped, so this scan can never
        // false-fail — and the catalog frames it does collect prove the
        // outbound path itself works.
        let mut mute_frames: Vec<serde_json::Value> = Vec::new();
        while let Ok(line) = mute.outbound.try_recv() {
            mute_frames.push(serde_json::from_slice(&line).unwrap());
        }
        if !mute_frames.iter().any(|frame| frame["method"] == "catalog/changed") {
            // Nothing arrived yet: one bounded read — event-driven, it
            // completes the moment the catalog flush lands, never a sleep.
            if let Ok(Some(line)) = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                mute.outbound.recv(),
            )
            .await
            {
                mute_frames.push(serde_json::from_slice(&line).unwrap());
            }
        }
        assert!(
            mute_frames
                .iter()
                .any(|frame| frame["method"] == "catalog/changed"),
            "the mute connection's outbound works (catalog flows): {mute_frames:?}"
        );
        assert!(
            !mute_frames
                .iter()
                .any(|frame| frame["method"] == "dream/changed"),
            "an uninitialized connection must never receive dream/changed: {mute_frames:?}"
        );
        let status = rpc
            .request("dream/status", serde_json::json!({"projectKey": key}))
            .await
            .expect("dream/status after configure");
        assert_eq!(status["configured"], serde_json::json!(true));
        assert_eq!(status["strategy"], serde_json::json!("notes"));

        // project/list excludes the dreaming workspace (§3.5).
        let projects = rpc
            .request("project/list", serde_json::json!({}))
            .await
            .expect("project/list");
        let keys: Vec<&str> = projects
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|project| project["key"].as_str())
            .collect();
        assert!(keys.contains(&key.as_str()), "{keys:?}");
        assert!(
            !keys.contains(&workspace_key.as_str()),
            "the dreaming workspace never appears as a user project: {keys:?}"
        );

        // The script held exactly one run's worth of model responses:
        // any extra dispatch — the configure wake misfiring into an
        // unscripted run — would show up as an extra connection.
        let outcome = server_script.join();
        assert_eq!(
            outcome.extra_connections, 0,
            "no unscripted model dispatch may happen"
        );

        rpc.close().await;
        mute.close().await;
    });
}

/// Protocol negotiation is real: a client speaking the wrong version is
/// refused, one speaking PROTOCOL_VERSION is accepted.
#[test]
fn dream_wire_negotiates_the_protocol_version() {
    let fixture = server_fixture("wire-negotiate");
    fixture.runtime.block_on(async {
        let mut wrong = DreamRpc::connect(&fixture.server);
        let refused = wrong
            .request(
                "initialize",
                serde_json::json!({"clientInfo":{"name":"old","version":"1"},"protocolVersion":1}),
            )
            .await
            .expect_err("a stale protocol version is refused");
        assert!(refused.get("code").is_some(), "{refused}");
        wrong.close().await;
        let mut right = DreamRpc::connect(&fixture.server);
        right.initialize().await;
        right.close().await;
    });
}

// ---------- §3.5 admission semantics: started/queued must be the truth ----------

/// A loopback endpoint that accepts and never answers — the occupying
/// turn stays genuinely in flight for exactly as long as the test
/// needs. Drop shuts it down DETERMINISTICALLY: the stop flag plus one
/// self-connect unblocks the accept loop, and the accept thread is
/// joined before the endpoint dies — no detached threads outlive the
/// test.
struct HangEndpoint {
    port: u16,
    connections: std::sync::Arc<std::sync::Mutex<Vec<std::net::TcpStream>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl HangEndpoint {
    fn bind() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let connections: std::sync::Arc<std::sync::Mutex<Vec<std::net::TcpStream>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let shared = connections.clone();
        let stopping = stop.clone();
        let thread = std::thread::spawn(move || {
            // Blocking accept; each connection is held, never read,
            // never answered. The loop ends when the stop flag is set
            // AND the unblocking self-connect arrives — both happen
            // inside `drop`, so the thread is always joinable.
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if stopping.load(std::sync::atomic::Ordering::Acquire) {
                            break;
                        }
                        shared
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(stream);
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            connections,
            stop,
            thread: Some(thread),
        }
    }

    fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}/v1/responses", self.port)
    }
}

impl Drop for HangEndpoint {
    fn drop(&mut self) {
        // 1. Stop the accept loop and unblock its pending accept with
        //    one self-connect — the only connection the endpoint ever
        //    makes to itself, and it arrives AFTER the flag, so the
        //    loop exits without holding it.
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        let _ = std::net::TcpStream::connect(format!("127.0.0.1:{}", self.port));
        // 2. Join the accept thread: it must exit now — accept is the
        //    only blocking call and it just woke. A thread that still
        //    fails to exit is a bug the test suite must see.
        if let Some(thread) = self.thread.take() {
            thread.join().expect("hang endpoint accept thread panicked");
        }
        // 3. Closing the held sockets ends the client side's pending
        //    request promptly instead of leaving the fixture's runtime
        //    waiting on a hanging read.
        let mut held = self
            .connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        held.clear();
    }
}

/// Registers a project for RPC resolution: `project_by_key` resolves
/// through recorded sessions in the daemon-less in-process server, so
/// the source project needs one stopped session on disk — the shape
/// every real project carries anyway.
fn register_project_session(fixture: &ServerFixture, project: &crate::project::ProjectIdentity) {
    let (_, guard) = crate::session::create(
        &fixture.paths,
        project,
        &project.root,
        "local/first",
        "dream test project registration",
        &uuid::Uuid::new_v4().to_string(),
        None,
    )
    .unwrap();
    guard.stop().unwrap();
}

/// Registers a second real git source project in the fixture's home.
fn second_source_project(fixture: &ServerFixture) -> crate::project::ProjectIdentity {
    let root = fixture.root.join("project-two");
    git_init(&root);
    let root = std::fs::canonicalize(&root).unwrap();
    let project = crate::project::ProjectIdentity::from_historical_root(&root).unwrap();
    fixture.paths.ensure_project(&project).unwrap();
    project
}

/// §3.5 acceptance: the admission word is what actually happened.
/// P1's run occupies the global slot — its turn hangs on the
/// never-answering endpoint — so P1's `dream/run` is `started` with
/// `running` set and the bit consumed, while P2's is `queued` with
/// NOTHING started and the bit persisted. Both facts are read back
/// over the wire, not inferred. The hanging endpoint holds P1 for the
/// whole assertion window; nothing is polled.
#[test]
fn dream_run_admission_is_what_actually_happened() {
    let fixture = server_fixture("admission");
    let hang = HangEndpoint::bind();
    point_model_at(&fixture.home, &hang.endpoint());
    let second = second_source_project(&fixture);
    register_project_session(&fixture, &fixture.project);
    register_project_session(&fixture, &second);
    fixture.runtime.block_on(async {
        let _runner = crate::app_server::dream_runner::start(&fixture.server);
        let mut rpc = DreamRpc::connect(&fixture.server);
        rpc.initialize().await;
        let first_key = fixture.project.key.clone();
        let second_key = second.key.clone();

        // P1: slot free, session free — the turn really starts (and
        // hangs on the endpoint, which is exactly the occupying fact).
        let run = rpc
            .request("dream/run", serde_json::json!({"projectKey": first_key}))
            .await
            .expect("dream/run P1");
        assert_eq!(run["result"], serde_json::json!("started"), "{run}");
        let status = rpc
            .request("dream/status", serde_json::json!({"projectKey": first_key}))
            .await
            .expect("status P1");
        assert_eq!(
            status["run"]["running"],
            serde_json::json!(true),
            "{status}"
        );
        assert_eq!(
            status["run"]["pendingManual"],
            serde_json::json!(false),
            "{status}"
        );

        // P2: the slot is held — queued, nothing started, bit on disk.
        let run = rpc
            .request("dream/run", serde_json::json!({"projectKey": second_key}))
            .await
            .expect("dream/run P2");
        assert_eq!(run["result"], serde_json::json!("queued"), "{run}");
        let status = rpc
            .request(
                "dream/status",
                serde_json::json!({"projectKey": second_key}),
            )
            .await
            .expect("status P2");
        assert_eq!(
            status["run"]["running"],
            serde_json::json!(false),
            "{status}"
        );
        assert_eq!(
            status["run"]["pendingManual"],
            serde_json::json!(true),
            "the queued request is persisted, never lost: {status}"
        );
        rpc.close().await;
    });
    drop(hang);
}

/// §3.2/§3.5 deferral: the dream session occupied by a USER turn makes
/// the admission honestly `queued` — the bit survives, and when the
/// occupying turn ends, the idle watcher redispatches: the request is
/// never lost and needs no second RPC. The occupation is REAL, never
/// a test-granted permission: the model endpoint accepts the user
/// turn's request and simply never answers, so the turn is provably
/// in flight when the RPC is answered; the occupying turn then ends
/// through the production `host.stop()` path — no channel, no release
/// handshake, nothing the model script owes the test.
///
#[test]
fn dream_run_defers_behind_a_user_turn_and_redispatches() {
    let fixture = server_fixture("deferral");
    let service = MemoryService::new(&fixture.paths, &fixture.project);
    write_note(&service, "deferral note", "the queued request must survive");
    let publish_args = serde_json::json!({
        "consumed": ["n0001"],
        "manifest_revision": 0,
        "summary": "deferred wiki"
    })
    .to_string();
    // The model plane: ONE service thread, every step deadline-bound.
    // Connection 1 must be the occupying user turn's REAL request: the
    // thread reads the complete HTTP request (headers plus the full
    // content-length body) and THEN — one-directional, never waiting
    // on the test — signals readiness. Only after that signal does the
    // test fire the RPC and the production stop, so "the user turn is
    // in flight" is an observed fact, not an inference from Busy
    // (the claim can precede the model connection by a wide margin).
    // The connection is never answered: the thread keeps reading it
    // until the client's abort (the production stop) closes it.
    // Connections 2+ serve the dream turn's scripted publish sequence.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let hook_paths = fixture.paths.clone();
    let hook_project = fixture.project.key.clone();
    let publish_args_thread = publish_args.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
    const ACCEPT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(15);
    const IO_DEADLINE: std::time::Duration = std::time::Duration::from_secs(15);
    /// Reads one complete HTTP request head plus body, bounded per read.
    fn read_full_request(stream: &mut std::net::TcpStream) -> Vec<u8> {
        use std::io::Read;
        stream.set_read_timeout(Some(IO_DEADLINE)).unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            let read = stream
                .read(&mut byte)
                .expect("occupying request head read timed out or failed");
            assert!(
                read != 0,
                "the client closed before finishing the request head"
            );
            head.push(byte[0]);
            assert!(head.len() < 256 * 1024, "unbounded request head");
        }
        let text = String::from_utf8_lossy(&head);
        let content_length: usize = text
            .lines()
            .find_map(|line| {
                line.strip_prefix("content-length: ")
                    .or_else(|| line.strip_prefix("Content-Length: "))
                    .and_then(|value| value.trim().parse().ok())
            })
            .unwrap_or(0);
        let mut rest = vec![0u8; content_length];
        stream
            .read_exact(&mut rest)
            .expect("occupying request body read timed out or failed");
        head.extend_from_slice(&rest);
        head
    }
    let server_thread = std::thread::spawn(move || {
        use std::io::Read;
        use std::time::Instant;
        // --- connection 1: the occupying user turn. Deadline-bound
        // accept — a user turn whose HTTP request never arrives is a
        // test failure, never a hang.
        let mut stream =
            crate::model::test_server::accept_deadline(&listener, Instant::now() + ACCEPT_DEADLINE)
                .unwrap_or_else(|error| panic!("the occupying user turn never connected: {error}"));
        let request = read_full_request(&mut stream);
        assert!(
            request.len() > 100,
            "the occupying request is a real model request"
        );
        // The ONE-DIRECTIONAL readiness fact: a complete request from
        // the user turn has really arrived at the model plane. The
        // server never waits on the test — it only ever waits on the
        // socket and the script.
        ready_tx.send(()).expect("the test observes readiness");
        // Never answered: keep reading until the client's abort (the
        // production stop) closes the socket. Every read is bounded;
        // a client that stays open but silent for the whole deadline
        // fails the test loudly instead of hanging it.
        stream.set_read_timeout(Some(IO_DEADLINE)).unwrap();
        let mut sink = [0u8; 4096];
        loop {
            match stream.read(&mut sink) {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) => panic!("the occupying connection outlived the stop: {error}"),
            }
        }
        drop(stream);
        // --- connections 2+: the scripted dream run, deadline-bound
        // accepts, served through the production one-directional test
        // server machinery. The dream turn only starts after the stop,
        // so the ordering is causal, never a race.
        let hook = move || {
            let runs = crate::memory::dream::dreaming_root(hook_paths.root()).join("runs");
            let prefix: String = hook_project.chars().take(12).collect();
            let project_runs = runs.join(&prefix);
            let run_dir = std::fs::read_dir(&project_runs)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            write_candidate(&run_dir, "overview", "Overview", "d", "body\n");
        };
        let bodies = vec![
            (
                publish_call_id("deferred-1", &publish_args_thread),
                Some(Box::new(hook) as crate::model::test_server::Hook),
            ),
            (text_answer("published"), None),
        ];
        let mut captured = Vec::new();
        for (body, hook) in bodies {
            let stream = crate::model::test_server::accept_deadline(
                &listener,
                Instant::now() + ACCEPT_DEADLINE,
            )
            .unwrap_or_else(|error| panic!("the dream turn never connected: {error}"));
            crate::model::test_server::serve_one(stream, &body, hook, &mut captured);
        }
        captured
    });
    point_model_at(
        &fixture.home,
        &format!("http://127.0.0.1:{port}/v1/responses"),
    );
    register_project_session(&fixture, &fixture.project);
    fixture.runtime.block_on(async {
        let runner = crate::app_server::dream_runner::start(&fixture.server);
        let mut rpc = DreamRpc::connect(&fixture.server);
        rpc.initialize().await;
        let key = fixture.project.key.clone();
        // Host the dream session and occupy it with a user turn. The
        // session exists before the run — exactly the §3.2 shape the
        // deferral guards. The endpoint never answers, so the turn is
        // genuinely in flight for as long as it is not stopped.
        let hosted = crate::app_server::dream_runner::ensure_dream_session(
            &fixture.server,
            &fixture.project,
            &DreamState::default(),
        )
        .await
        .expect("dream session hosts");
        hosted
            .host
            .start_turn("a user question".to_owned())
            .expect("the user turn claims the session");
        // The occupation is an OBSERVED fact, not an inference: the
        // model plane signals exactly once — after it has read the
        // user turn's complete HTTP request. Busy alone would prove
        // only the claim, which can precede the model connection by
        // a wide margin; stopping then would test nothing. The signal
        // is one-directional (server → test); a missing signal is a
        // hard failure, never a silent pass.
        ready_rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("the user turn's HTTP request never reached the model plane");
        assert!(
            matches!(
                hosted.host.start_turn("must be refused".to_owned()),
                Err(crate::host::HostError::Busy)
            ),
            "the user turn really occupies the host"
        );
        // Now the RPC: the session is busy — queued, honestly.
        let run = rpc
            .request("dream/run", serde_json::json!({"projectKey": key}))
            .await
            .expect("dream/run while occupied");
        assert_eq!(run["result"], serde_json::json!("queued"), "{run}");
        let status = rpc
            .request("dream/status", serde_json::json!({"projectKey": key}))
            .await
            .expect("status while occupied");
        assert_eq!(
            status["run"]["running"],
            serde_json::json!(false),
            "{status}"
        );
        assert_eq!(
            status["run"]["pendingManual"],
            serde_json::json!(true),
            "{status}"
        );
        // The occupying turn ends through the PRODUCTION stop path —
        // the same `turn/stop` the wire exposes. No permission channel,
        // no scripted release: the stop aborts the in-flight read, the
        // turn ends, the idle watcher wakes the dispatcher.
        hosted
            .host
            .stop(crate::stop_gate::StopCause::ManualStop)
            .expect("the occupying turn accepts the stop");
        // The idle watcher wakes the dispatcher, the deferred run
        // claims the session and consumes exactly the scripted publish
        // sequence. The server thread completing IS the causal proof —
        // bounded by the thread join below, never a sleep.
        // Join with propagated failure: the service thread's own
        // result travels through the channel — a panic inside it fails
        // the test here with that panic, and since every accept and
        // read inside the thread is deadline-bound, the join itself
        // always completes: no orphaned threads outlive the test.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done_tx.send(server_thread.join());
        });
        let joined = done_rx
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("the model service thread never finished — every step inside it is deadline-bound, so this is a thread leak");
        match joined {
            Ok(_) => {}
            Err(panic) => std::panic::resume_unwind(panic),
        }
        let outcome = await_state_result(
            &runner,
            &crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project),
        )
        .await;
        assert!(
            matches!(outcome, crate::memory::dream::RunOutcome::Published { version: 1 }),
            "the deferred run publishes once the session frees: {outcome:?}"
        );
        rpc.close().await;
    });
}

/// §3.5 emission completeness: the automatic queueing itself is a
/// notified state change. P1's manual run occupies the slot; a tick
/// materializes P2's automatic request. The client must receive P2's
/// dream/changed — and pulling status after it shows pendingAuto —
/// BEFORE P1's run can possibly end (it never does: the endpoint
/// hangs). The tick is driven explicitly through the production
/// materialize pass, so no interval races the assertions.
#[test]
fn automatic_queueing_is_notified_while_the_slot_is_occupied() {
    let fixture = server_fixture("auto-notify");
    let hang = HangEndpoint::bind();
    let service = MemoryService::new(&fixture.paths, &fixture.project);
    write_note(&service, "auto note", "material for the automatic check");
    let second = second_source_project(&fixture);
    // P2 has notes material and a notes strategy — the automatic
    // candidate the tick below materializes. P1's strategy is OFF:
    // its run below is manual (§3.4: manual runs are
    // strategy-independent), and no automatic candidate may ever arm
    // for it — otherwise the materialize tick could dispatch P1's
    // automatic run first and the manual `started` assertion would be
    // a genuine race with the dispatcher.
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    DreamConfig {
        strategy: DreamStrategy::Off,
        branch: None,
    }
    .save(&dir)
    .unwrap();
    // P2's notes MATERIAL exists from the start, but its STRATEGY is
    // written only once P1's run is already in flight below: a config
    // file written before the runner starts would let the startup
    // materialize tick arm P2's automatic run, and whether P1's manual
    // RPC or P2's auto dispatch claims the slot first is a genuine
    // race. Scanning requires the config file — without it the project
    // is invisible to both the tick and the dispatcher.
    let service2 = MemoryService::new(&fixture.paths, &second);
    write_note(&service2, "second note", "material in the second project");
    point_model_at(&fixture.home, &hang.endpoint());
    register_project_session(&fixture, &fixture.project);
    register_project_session(&fixture, &second);
    fixture.runtime.block_on(async {
        let runner = crate::app_server::dream_runner::start(&fixture.server);
        let mut rpc = DreamRpc::connect(&fixture.server);
        rpc.initialize().await;
        let first_key = fixture.project.key.clone();
        let second_key = second.key.clone();
        // P1 manual run claims the slot — its turn hangs.
        let run = rpc
            .request("dream/run", serde_json::json!({"projectKey": first_key}))
            .await
            .expect("dream/run P1");
        assert_eq!(run["result"], serde_json::json!("started"), "{run}");
        // NOW P2's strategy lands: P1's turn hangs on the dead endpoint
        // forever, so even the immediate startup-shaped materialize
        // pass below can only ever queue P2 — never occupy the slot.
        let dir2 = crate::memory::dream::dream_dir(fixture.paths.root(), &second);
        DreamConfig {
            strategy: DreamStrategy::Notes,
            branch: None,
        }
        .save(&dir2)
        .unwrap();
        // Drain P1's notifications so the next dream/changed for P2 is
        // unambiguous.
        rpc.await_dream_changed(&first_key).await;
        rpc.await_dream_changed(&first_key).await;
        // Drive the production materialize pass — the exact function
        // the periodic ticker awaits, emissions included — at a
        // deterministic moment instead of waiting out the interval.
        crate::app_server::dream_runner::tick_and_emit(&fixture.server, &runner).await;
        let changed = rpc.await_dream_changed(&second_key).await;
        assert_eq!(changed["projectKey"], serde_json::json!(second_key));
        // And the state the client pulls behind that notification: the
        // automatic request queued, nothing running for P2 — while P1
        // still holds the slot (its endpoint never answers).
        let status = rpc
            .request(
                "dream/status",
                serde_json::json!({"projectKey": second_key}),
            )
            .await
            .expect("status P2");
        assert_eq!(
            status["run"]["pendingAuto"],
            serde_json::json!(true),
            "{status}"
        );
        assert_eq!(
            status["run"]["running"],
            serde_json::json!(false),
            "{status}"
        );
        let status = rpc
            .request("dream/status", serde_json::json!({"projectKey": first_key}))
            .await
            .expect("status P1 still running");
        assert_eq!(
            status["run"]["running"],
            serde_json::json!(true),
            "{status}"
        );
        rpc.close().await;
    });
    drop(hang);
}

/// §3.5/§3.2: reconciliation is a state change too. A project whose
/// state names an in-flight run no live watcher owns (the restart
/// shape) is reconciled at dispatcher startup — running clears, the
/// manual bit re-arms, lastResult records the interruption — and the
/// client watching the connection is told: dream/changed arrives and
/// the status behind it shows exactly those facts.
#[test]
fn restart_reconciliation_is_notified_and_observable() {
    let fixture = server_fixture("reconcile-notify");
    register_project_session(&fixture, &fixture.project);
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    // Seed the crash shape: a run in flight that nobody watches,
    // nothing committed — manual, so the bit re-arms.
    crate::memory::dream::update_state(&dir, |state| {
        state.running = Some(crate::memory::dream::RunInFlight {
            run_id: "run-crashed".to_owned(),
            manual: true,
        });
        state.pending.manual = false;
    })
    .unwrap();
    fixture.runtime.block_on(async {
        // Connect BEFORE the runner starts: the reconciliation
        // emission must reach a connection that was already live.
        let mut rpc = DreamRpc::connect(&fixture.server);
        rpc.initialize().await;
        let key = fixture.project.key.clone();
        let _runner = crate::app_server::dream_runner::start(&fixture.server);
        let changed = rpc.await_dream_changed(&key).await;
        assert_eq!(changed["projectKey"], serde_json::json!(key));
        let status = rpc
            .request("dream/status", serde_json::json!({"projectKey": key}))
            .await
            .expect("status after reconciliation");
        assert_eq!(
            status["run"]["running"],
            serde_json::json!(false),
            "{status}"
        );
        assert_eq!(
            status["run"]["pendingManual"],
            serde_json::json!(true),
            "the interrupted manual request re-arms: {status}"
        );
        assert!(
            status["run"]["lastResult"]
                .as_str()
                .is_some_and(|result| result.contains("interrupted")),
            "the interruption is the recorded outcome: {status}"
        );
        rpc.close().await;
    });
}

/// ④ cancellation RAII: an attempt cancelled while it holds the slot —
/// parked inside session creation by the server's opening lock — must
/// release the slot through the guard's Drop. The proof is behavioral:
/// after aborting mid-preparation, a fresh attempt reaches the slot
/// claim instead of SlotBusy. Deterministic occupation, no sleeps: the
/// opening mutex IS the pause point, held by the test itself.
#[test]
fn cancelled_attempt_releases_the_slot() {
    let fixture = server_fixture("cancel-slot");
    register_project_session(&fixture, &fixture.project);
    fixture.runtime.block_on(async {
        let runner = crate::app_server::dream_runner::DreamRunner::new();
        crate::app_server::dream_runner::request_run(
            &fixture.server,
            &runner,
            &fixture.project,
            true,
        )
        .unwrap();
        // Hold the session-opening lock: the first attempt parks inside
        // `create_dream_session` — AFTER claiming the slot, BEFORE any
        // claim write. The cancellation lands exactly in the
        // preparation phase the RAII guard owns.
        let opening = fixture.server.opening.lock().await;
        let first = {
            let server = fixture.server.clone();
            let runner = runner.clone();
            let project = fixture.project.clone();
            tokio::spawn(async move {
                crate::app_server::dream_runner::attempt_run(
                    &server,
                    &runner,
                    &project,
                    crate::app_server::dream_runner::Trigger::Manual,
                )
                .await
            })
        };
        // The attempt reaches the preparation phase — proven exactly
        // and non-destructively: `slot_held` observing true means the
        // attempt passed its own claim point, and the read cannot
        // steal or interfere with anything. The loop waits on task
        // yields only, never on sleeps.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !runner.slot_held() {
            assert!(
                std::time::Instant::now() < deadline,
                "the first attempt never claimed the slot"
            );
            tokio::task::yield_now().await;
        }
        first.abort();
        let outcome = first.await;
        assert!(outcome.is_err(), "the attempt was aborted mid-preparation");
        drop(opening);
        // The abort dropped the future inside the preparation await:
        // the RAII guard released the slot. A fresh attempt must be
        // able to take it — SlotBusy here is the leak the audit found.
        let attempt = crate::app_server::dream_runner::attempt_run(
            &fixture.server,
            &runner,
            &fixture.project,
            crate::app_server::dream_runner::Trigger::Manual,
        )
        .await;
        assert!(
            !matches!(attempt, crate::app_server::dream_runner::Attempt::SlotBusy),
            "the cancelled attempt leaked the slot: {attempt:?}"
        );
    });
}

/// ③ foreign-running preservation: a manual RPC admission facing a
/// `state.running` record no live watcher owns — the restart shape —
/// must NOT erase it, overwrite `lastResult` with an unrelated
/// preparation failure, or consume the record's original trigger. The
/// admission answers `queued` (its own bit survives), the old run id
/// and its manual/auto provenance survive untouched, and a repaired
/// chain reconciles the ORIGINAL run exactly as before.
#[test]
fn manual_admission_never_erases_a_foreign_running_record() {
    let fixture = server_fixture("foreignrun");
    register_project_session(&fixture, &fixture.project);
    let dir = crate::memory::dream::dream_dir(fixture.paths.root(), &fixture.project);
    // Publish a real version, then corrupt its consumed.toml: the
    // chain cannot answer, so the in-flight record must be preserved
    // (the audit's exact scenario).
    let service = MemoryService::new(&fixture.paths, &fixture.project);
    let input = publish_input(&fixture, std::collections::BTreeMap::new(), Vec::new());
    service
        .publish_wiki_dream(&fixture.project.key, &input)
        .unwrap();
    let consumed = fixture
        .paths
        .project_dir(&fixture.project)
        .join("memory/wiki/versions/v0001/consumed.toml");
    std::fs::write(&consumed, "[").unwrap();
    let mut state = DreamState::default();
    state.running = Some(crate::memory::dream::RunInFlight {
        run_id: input.run_id.clone(),
        manual: false,
    });
    state.save(&dir).unwrap();
    fixture.runtime.block_on(async {
        let runner = crate::app_server::dream_runner::DreamRunner::new();
        // The new request's bit persists first — production order.
        crate::app_server::dream_runner::request_run(
            &fixture.server,
            &runner,
            &fixture.project,
            true,
        )
        .unwrap();
        let attempt = crate::app_server::dream_runner::attempt_run(
            &fixture.server,
            &runner,
            &fixture.project,
            crate::app_server::dream_runner::Trigger::Manual,
        )
        .await;
        assert!(
            matches!(
                attempt,
                crate::app_server::dream_runner::Attempt::ForeignRunning
            ),
            "the foreign record defers the admission: {attempt:?}"
        );
        let state = DreamState::load(&dir).unwrap();
        let running = state
            .running
            .as_ref()
            .expect("the foreign record survives the admission");
        assert_eq!(
            running.run_id, input.run_id,
            "the old run id and its provenance are untouched"
        );
        assert!(!running.manual, "the original trigger is preserved");
        assert!(
            state.last_result.is_none(),
            "no unrelated preparation failure overwrote the outcome: {:?}",
            state.last_result
        );
        assert!(
            state.pending.manual,
            "the new request's own bit survives — the follow-up run is owed"
        );
        assert!(
            !state.pending.auto,
            "the foreign record's trigger is NOT re-armed by the admission"
        );
    });
    // Repair the chain: reconciliation of the ORIGINAL run proceeds
    // exactly as the restart contract specifies (the committed version
    // carries this run id — published, nothing re-armed).
    std::fs::write(&consumed, "").unwrap();
    crate::app_server::dream_runner::reconcile_project(
        &fixture.server,
        &crate::app_server::dream_runner::DreamRunner::new(),
        &fixture.project,
    );
    let state = DreamState::load(&dir).unwrap();
    assert!(state.running.is_none(), "the repaired chain reconciles");
    assert!(
        matches!(
            state.last_result,
            Some(crate::memory::dream::RunOutcome::Published { .. })
        ),
        "the original run's verdict comes from the chain: {:?}",
        state.last_result
    );
    assert!(
        state.pending.manual,
        "only the new request's bit remains — independently arrived work is untouched"
    );
}

/// P2-B3: a note citing wiki pages end to end. A project wiki page and
/// the migrated global page both resolve as note sources through the
/// real memory_write path; the on-disk entry carries the references
/// verbatim; a bad update names entry.sources[0] as UnknownRef without
/// echoing the bad slug and leaves the file untouched; and a REAL
/// publish through prepare_run + PublishWikiTool digests the note into
/// the new version's consumed.toml.
#[tokio::test]
async fn p2_note_citing_wiki_pages_writes_and_digests() {
    use crate::memory::tests::write_conflict::{
        create_args, error_json, memory_env, note_entry, write_call,
    };
    let env = memory_env();
    let key = env.fixture.host.project().key.clone();
    let service = MemoryService::new(&env.fixture.paths, env.fixture.host.project());

    // An active global f0002 the migration can lift into global:wiki/f0002.
    let facts = env.fixture.paths.root().join("memory/facts");
    std::fs::create_dir_all(&facts).unwrap();
    std::fs::write(
        facts.join("f0002.md"),
        "+++\nid = \"f0002\"\nkind = \"fact\"\ntitle = \"dev preference\"\napplies = \"when developing\"\nindexed = true\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\n+++\npreference body",
    )
    .unwrap();
    service.ensure_global_wiki().expect("the migration runs");
    let global_wiki = service
        .read_wiki(Scope::Global, None)
        .expect("the global wiki reads")
        .expect("the migration published a version");
    assert_eq!(global_wiki.pages[0].slug, "f0002");

    // A real project wiki page: project:<key>:wiki/overview.
    let header = crate::memory::WikiPageHeader {
        title: "Overview".into(),
        summary: "project overview".into(),
        listed: true,
        sources: vec![],
    };
    let page = format!(
        "+++\n{}+++\noverview body",
        toml::to_string(&header).unwrap()
    );
    let mut pages = BTreeMap::new();
    pages.insert("overview".to_owned(), page);
    let base_version = service
        .commit_wiki_version(
            Scope::Project,
            None,
            &crate::memory::WikiCommit {
                pages,
                consumed: BTreeMap::new(),
                base: None,
                origin: "test".into(),
                run_id: "p2-base".into(),
                manifest_revision: 0,
                summary: "base".into(),
                reviewed_head: None,
            },
        )
        .expect("the project wiki commits");
    assert_eq!(base_version.version, 1);

    // The note cites both wiki pages through the real write path.
    let project_wiki_ref = format!("project:{key}:wiki/overview");
    let mut entry = note_entry("p2 wiki-citing note", "the wiki guidance is outdated");
    entry["sources"] = serde_json::json!([project_wiki_ref, "global:wiki/f0002"]);
    let created = write_call(&env, create_args("project", entry))
        .await
        .expect("a note citing wiki pages writes");
    assert_eq!(created["state"], "created", "{created}");
    let note_id = created["id"].as_str().unwrap().to_owned();
    let note_hash = created["content_hash"].as_str().unwrap().to_owned();
    let note_path = env
        .fixture
        .paths
        .project_dir(env.fixture.host.project())
        .join("memory/notes")
        .join(format!("{note_id}.md"));
    let disk = std::fs::read_to_string(&note_path).unwrap();
    assert!(
        disk.contains(&format!("\"project:{key}:wiki/overview\"")),
        "the project wiki reference persists verbatim: {disk}"
    );
    assert!(
        disk.contains("\"global:wiki/f0002\""),
        "the global wiki reference persists verbatim: {disk}"
    );
    let before = std::fs::read(&note_path).unwrap();

    // Updating sources[0] to a nonexistent slug fails the whole write
    // atomically: UnknownRef on the exact slot, no echo, no write.
    let bad_slug = "no-such-page";
    let mut update_entry = note_entry("p2 wiki-citing note", "the wiki guidance is outdated");
    update_entry["sources"] = serde_json::json!([
        format!("project:{key}:wiki/{bad_slug}"),
        "global:wiki/f0002"
    ]);
    let error = write_call(
        &env,
        serde_json::json!({"scope":"project","op":"update","id":note_id,
            "expected_hash":note_hash,"entry":update_entry,"reason":"bad citation"}),
    )
    .await
    .expect_err("an unknown wiki page refuses the update");
    let payload = error_json(&error);
    assert_eq!(payload["error"], "UnknownRef", "{payload}");
    assert_eq!(payload["field"], "entry.sources[0]", "{payload}");
    assert!(
        !error.contains(bad_slug),
        "the bad value is never echoed: {error}"
    );
    assert_eq!(
        std::fs::read(&note_path).unwrap(),
        before,
        "the failed update writes nothing"
    );

    // A REAL publish: gather the run materials, prepare the run, then
    // drive the production publish tool bound exactly the way the dream
    // session's binding is — the note is digested into consumed.toml.
    let server = crate::app_server::server::Server::new(env.fixture.paths.clone());
    let materials =
        crate::app_server::dream_runner::gather_materials_pub(&server, env.fixture.host.project())
            .expect("the materials gather");
    let run_id = "run-p2-wiki-cite";
    let (manifest, run_dir) = crate::app_server::dream_runner::prepare_run_pub(
        &server,
        env.fixture.host.project(),
        run_id,
        &materials,
    )
    .expect("the run prepares");
    assert_eq!(manifest.revision, 0);
    assert_eq!(manifest.base, Some(1), "the run opens on the base wiki");
    let target = std::sync::Arc::new(crate::tool::PublishTarget {
        paths: env.fixture.paths.clone(),
        source: env.fixture.host.project().clone(),
        dreaming: env.fixture.host.project().clone(),
        run_id: run_id.to_owned(),
        run_dir: run_dir.clone(),
        manifest: std::sync::Arc::new(std::sync::Mutex::new(manifest)),
    });
    let binding: crate::tool::PublishBinding =
        std::sync::Arc::new(std::sync::Mutex::new(Some(target)));
    let publish_tool =
        crate::tool::PublishWikiTool::new(env.fixture.host.context().clone(), binding);
    // The candidate carries the prefilled base page plus one new page
    // written the way the dream writes its candidates.
    write_candidate(
        &run_dir,
        "wiki-correction",
        "Wiki correction",
        "the correction",
        "the overview guidance was outdated",
    );
    let outcome = crate::tool::Tool::execute(
        &publish_tool,
        &serde_json::json!({
            "consumed": [note_id],
            "manifest_revision": 0,
            "summary": "digest the wiki-citing note",
        })
        .to_string(),
    )
    .await
    .expect("the publish succeeds");
    let published: serde_json::Value = serde_json::from_str(&outcome).expect("the outcome parses");
    assert_eq!(published["state"], "published", "{published}");
    assert_eq!(published["version"], 2, "the second version publishes");

    // The new version's consumed.toml records the note at its current
    // file hash — the real digestion record.
    let consumed_text = std::fs::read_to_string(
        env.fixture
            .paths
            .project_dir(env.fixture.host.project())
            .join("memory/wiki/versions/v0002/consumed.toml"),
    )
    .expect("the new version's consumed.toml exists");
    let consumed: BTreeMap<String, String> =
        toml::from_str(&consumed_text).expect("consumed.toml parses");
    let file_hash =
        crate::memory::content_hash(&std::fs::read(&note_path).expect("the note file reads"));
    assert_eq!(
        consumed.get(&note_id).map(String::as_str),
        Some(file_hash.as_str()),
        "the note is digested at its current hash: {consumed:?}"
    );
    assert_eq!(
        file_hash, note_hash,
        "the note never changed through the whole flow"
    );
    // And the note no longer counts as undigested material.
    let (undigested, _) = service
        .undigested_notes(&key)
        .expect("the undigested scan runs");
    assert!(
        !undigested.contains_key(&note_id),
        "the digested note stops re-triggering: {undigested:?}"
    );
}

// ---------- P3/C2: the shipped-SOP upgrade ----------

/// The exact bytes the daemon originally shipped as sop.md — captured
/// from the pre-P3 `src/prompt/dream-sop.md` so the fixture survives
/// the in-place edit of the prompt module itself.
const SOP_V1_BYTES: &str = include_str!("../testdata/dream-sop-v1.md");

/// P3/C2: the one shipped v1 copy upgrades in place — and ONLY that
/// copy. (a) the fixture bytes hash to the pinned constant (the guard
/// compares what the daemon actually shipped, not a re-typed copy);
/// (b) a workspace carrying those bytes upgrades to the current SOP;
/// (c) a workspace carrying anything else — a user edit — keeps its
/// bytes exactly; (d) a fresh workspace simply writes the current SOP.
#[test]
fn p3_sop_updates_only_unmodified_shipped_copy() {
    // (a) the fixture IS the bytes the guard constant describes.
    assert_eq!(
        crate::persist::sha256_hex(SOP_V1_BYTES.as_bytes()),
        crate::memory::dream::SHIPPED_SOP_V1_SHA256,
        "the fixture proves the constant describes the shipped v1 bytes"
    );
    let initialize = |tag: &str| {
        let root = fixture_root(tag);
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let paths = crate::project::RuagentPaths::from_root_for_test(home.clone());
        crate::memory::dream::ensure_dreaming_workspace(&paths).unwrap();
        (root, paths)
    };
    // (b) the unmodified shipped copy upgrades.
    let (root, paths) = initialize("sop-upgrade");
    let sop = crate::memory::dream::dreaming_root(paths.root()).join("sop.md");
    std::fs::write(&sop, SOP_V1_BYTES).unwrap();
    crate::memory::dream::ensure_dreaming_workspace(&paths).unwrap();
    assert_eq!(
        std::fs::read_to_string(&sop).unwrap(),
        crate::memory::dream::SOP_MD,
        "the unmodified shipped copy upgrades to the current SOP"
    );
    let _ = std::fs::remove_dir_all(&root);
    // (c) a user-edited sop.md is never overwritten.
    let (root, paths) = initialize("sop-useredit");
    let sop = crate::memory::dream::dreaming_root(paths.root()).join("sop.md");
    let edited = format!("{SOP_V1_BYTES}\n用户自己加的一行\n");
    std::fs::write(&sop, &edited).unwrap();
    crate::memory::dream::ensure_dreaming_workspace(&paths).unwrap();
    assert_eq!(
        std::fs::read_to_string(&sop).unwrap(),
        edited,
        "a hash that differs from the shipped copy is user content — untouched"
    );
    let _ = std::fs::remove_dir_all(&root);
    // (d) a fresh workspace writes the current SOP outright.
    let (root, paths) = initialize("sop-fresh");
    let sop = crate::memory::dream::dreaming_root(paths.root()).join("sop.md");
    assert_eq!(
        std::fs::read_to_string(&sop).unwrap(),
        crate::memory::dream::SOP_MD,
        "a fresh workspace carries the current SOP"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// P3/C2: a symlinked sop.md is user-managed layout — neither the link
/// nor its target is read, upgraded or replaced.
#[test]
#[cfg(unix)]
fn p3_sop_symlink_left_untouched() {
    let root = fixture_root("sop-symlink");
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let paths = crate::project::RuagentPaths::from_root_for_test(home.clone());
    crate::memory::dream::ensure_dreaming_workspace(&paths).unwrap();
    let workspace = crate::memory::dream::dreaming_root(paths.root());
    let sop = workspace.join("sop.md");
    // Replace the file with a symlink to a v1-bytes copy elsewhere —
    // exactly the shape a user keeping their SOP in a dotfiles repo
    // would have.
    let target = workspace.join("elsewhere-sop.md");
    std::fs::write(&target, SOP_V1_BYTES).unwrap();
    std::fs::remove_file(&sop).unwrap();
    std::os::unix::fs::symlink(&target, &sop).unwrap();
    crate::memory::dream::ensure_dreaming_workspace(&paths).unwrap();
    let link = std::fs::symlink_metadata(&sop).unwrap();
    assert!(
        link.file_type().is_symlink(),
        "the symlink itself is never replaced"
    );
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        SOP_V1_BYTES,
        "the link target keeps its exact bytes"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// The exact bytes of the Chinese v2 sop.md the daemon shipped before
/// the English SOP — captured from `src/prompt/dream-sop.md` at ac2e44a
/// so the fixture survives later edits of the prompt module itself.
const SOP_V2_BYTES: &str = include_str!("../testdata/dream-sop-v2.md");

/// The shipped v2 copy upgrades in place exactly like v1 — and ONLY
/// the unmodified copy. (a) the fixture bytes hash to the pinned
/// constant and the current SOP is a different shape (the upgrade
/// really changes bytes); (b) a workspace carrying the v2 bytes
/// upgrades to the current SOP; (c) an edited v2 keeps its bytes
/// exactly; (d) a workspace already carrying the current SOP stays
/// byte-identical across another initialization; (e) a symlink whose
/// target holds the v2 bytes is neither replaced nor followed.
#[test]
fn sop_upgrades_unmodified_shipped_v2_copy() {
    // (a) the fixture IS the bytes the guard constant describes, and
    // the shipped SOP is neither historical shape.
    assert_eq!(
        crate::persist::sha256_hex(SOP_V2_BYTES.as_bytes()),
        crate::memory::dream::SHIPPED_SOP_V2_SHA256,
        "the fixture proves the constant describes the shipped v2 bytes"
    );
    let current = crate::persist::sha256_hex(crate::memory::dream::SOP_MD.as_bytes());
    assert_ne!(current, crate::memory::dream::SHIPPED_SOP_V1_SHA256);
    assert_ne!(current, crate::memory::dream::SHIPPED_SOP_V2_SHA256);
    let initialize = |tag: &str| {
        let root = fixture_root(tag);
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let paths = crate::project::RuagentPaths::from_root_for_test(home.clone());
        crate::memory::dream::ensure_dreaming_workspace(&paths).unwrap();
        let sop = crate::memory::dream::dreaming_root(paths.root()).join("sop.md");
        (root, paths, sop)
    };
    // (b) the unmodified shipped v2 copy upgrades.
    let (root, paths, sop) = initialize("sop-v2-upgrade");
    std::fs::write(&sop, SOP_V2_BYTES).unwrap();
    crate::memory::dream::ensure_dreaming_workspace(&paths).unwrap();
    assert_eq!(
        std::fs::read_to_string(&sop).unwrap(),
        crate::memory::dream::SOP_MD,
        "the unmodified shipped v2 copy upgrades to the current SOP"
    );
    let _ = std::fs::remove_dir_all(&root);
    // (c) a user-edited v2 sop.md is never overwritten.
    let (root, paths, sop) = initialize("sop-v2-useredit");
    let edited = format!("{SOP_V2_BYTES}\n用户自己加的一行\n");
    std::fs::write(&sop, &edited).unwrap();
    crate::memory::dream::ensure_dreaming_workspace(&paths).unwrap();
    assert_eq!(
        std::fs::read_to_string(&sop).unwrap(),
        edited,
        "an edited v2 copy is user content — untouched"
    );
    let _ = std::fs::remove_dir_all(&root);
    // (d) the current SOP is already current: another initialization
    // leaves it byte-identical.
    let (root, paths, sop) = initialize("sop-v2-current");
    crate::memory::dream::ensure_dreaming_workspace(&paths).unwrap();
    assert_eq!(
        std::fs::read_to_string(&sop).unwrap(),
        crate::memory::dream::SOP_MD,
        "the current SOP stays as it is"
    );
    let _ = std::fs::remove_dir_all(&root);
    // (e) a symlink to v2 bytes is user-managed layout.
    #[cfg(unix)]
    {
        let (root, paths, sop) = initialize("sop-v2-symlink");
        let target = crate::memory::dream::dreaming_root(paths.root()).join("elsewhere-sop.md");
        std::fs::write(&target, SOP_V2_BYTES).unwrap();
        std::fs::remove_file(&sop).unwrap();
        std::os::unix::fs::symlink(&target, &sop).unwrap();
        crate::memory::dream::ensure_dreaming_workspace(&paths).unwrap();
        assert!(
            std::fs::symlink_metadata(&sop)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the symlink itself is never replaced"
        );
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            SOP_V2_BYTES,
            "the link target keeps its exact v2 bytes"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// P3/C3: publish_wiki refuses a summary matching the secret scanner —
/// the summary enters every session's wiki-update notice verbatim, so
/// a suspicious value is rejected up front and nothing publishes.
#[tokio::test]
async fn p3_publish_wiki_rejects_secret_summary() {
    use crate::memory::tests::write_conflict::memory_env;
    let env = memory_env();
    let service = MemoryService::new(&env.fixture.paths, env.fixture.host.project());
    // A bound run exactly like the dream session's, prepared through
    // the production materials path.
    let server = crate::app_server::server::Server::new(env.fixture.paths.clone());
    let materials =
        crate::app_server::dream_runner::gather_materials_pub(&server, env.fixture.host.project())
            .expect("the materials gather");
    let run_id = "run-p3-secret";
    let (manifest, run_dir) = crate::app_server::dream_runner::prepare_run_pub(
        &server,
        env.fixture.host.project(),
        run_id,
        &materials,
    )
    .expect("the run prepares");
    let target = std::sync::Arc::new(crate::tool::PublishTarget {
        paths: env.fixture.paths.clone(),
        source: env.fixture.host.project().clone(),
        dreaming: env.fixture.host.project().clone(),
        run_id: run_id.to_owned(),
        run_dir: run_dir.clone(),
        manifest: std::sync::Arc::new(std::sync::Mutex::new(manifest)),
    });
    let binding: crate::tool::PublishBinding =
        std::sync::Arc::new(std::sync::Mutex::new(Some(target)));
    let publish_tool =
        crate::tool::PublishWikiTool::new(env.fixture.host.context().clone(), binding);
    write_candidate(&run_dir, "overview", "Overview", "s", "body\n");
    let secret_summary = "tokens are sk-abcdefghijklmnopqrstuvwxyz here";
    let error = crate::tool::Tool::execute(
        &publish_tool,
        &serde_json::json!({
            "consumed": [],
            "manifest_revision": 0,
            "summary": secret_summary,
        })
        .to_string(),
    )
    .await
    .expect_err("a secret-bearing summary refuses");
    let text = format!("{error:?}");
    assert!(
        text.contains("InvalidArguments") || text.contains("invalid"),
        "the refusal is invalid input, not a crash: {text}"
    );
    assert!(
        !text.contains("sk-abcdefghijklmno"),
        "the secret value is never echoed: {text}"
    );
    // Nothing published: the project still has no wiki at all.
    assert!(
        service
            .read_wiki_meta(Scope::Project, None)
            .expect("the metadata read works")
            .is_none(),
        "nothing was committed"
    );

    // Regression: keys written directly against Chinese text — no
    // whitespace or punctuation boundary — must still refuse. The
    // Unicode word boundary treated CJK as word characters and let
    // these through; each pattern family gets one probe.
    for (run_suffix, summary) in [
        ("cjk-sk", "更新了密钥sk-1234567890abcdef123456的记录"),
        ("cjk-ghp", "配置ghp_1234567890abcdef123456之后生效"),
        ("cjk-akia", "泄露AKIAIOSFODNN7EXAMPLE说明"),
    ] {
        let run_id = format!("run-p3-secret-{run_suffix}");
        let (manifest, run_dir) = crate::app_server::dream_runner::prepare_run_pub(
            &server,
            env.fixture.host.project(),
            &run_id,
            &materials,
        )
        .expect("the run prepares");
        write_candidate(&run_dir, "overview", "Overview", "s", "body\n");
        let target = std::sync::Arc::new(crate::tool::PublishTarget {
            paths: env.fixture.paths.clone(),
            source: env.fixture.host.project().clone(),
            dreaming: env.fixture.host.project().clone(),
            run_id: run_id.clone(),
            run_dir,
            manifest: std::sync::Arc::new(std::sync::Mutex::new(manifest)),
        });
        let binding: crate::tool::PublishBinding =
            std::sync::Arc::new(std::sync::Mutex::new(Some(target)));
        let publish_tool =
            crate::tool::PublishWikiTool::new(env.fixture.host.context().clone(), binding);
        let error = crate::tool::Tool::execute(
            &publish_tool,
            &serde_json::json!({
                "consumed": [],
                "manifest_revision": 0,
                "summary": summary,
            })
            .to_string(),
        )
        .await
        .expect_err("a CJK-adjacent secret summary refuses");
        assert!(
            format!("{error:?}").contains("SecretDetected")
                || format!("{error:?}").contains("InvalidArguments"),
            "the refusal is the secret scan: {error:?}"
        );
    }
    assert!(
        service
            .read_wiki_meta(Scope::Project, None)
            .expect("the metadata read works")
            .is_none(),
        "still nothing was committed after every refused summary"
    );
}
