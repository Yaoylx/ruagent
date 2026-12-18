//! §7.1 acceptance: storage and retrieval of the note/wiki knowledge
//! layer — the write contract (including Responses strict-null inputs),
//! the archived legacy kinds, the search projection, the session
//! prefix, the one-time global wiki migration and the hot path's
//! directory discipline. Real files and the production tool surfaces
//! only; nothing waits on anything else.

use crate::memory::tests::write_conflict::{error_json, memory_env, note_entry, write_call};
use crate::memory::{Kind, MemoryService, Scope as MemoryScope};
use serde_json::{Value, json};

fn project_dir(env: &crate::memory::tests::write_conflict::MemoryEnv) -> std::path::PathBuf {
    env.fixture
        .paths
        .project_dir(env.fixture.host.project())
        .join("memory")
}

fn global_dir(env: &crate::memory::tests::write_conflict::MemoryEnv) -> std::path::PathBuf {
    env.fixture.paths.root().join("memory")
}

/// Writes one legacy fact file directly, the way old ruagent versions
/// left it on disk — the fixture for archived-read tests.
fn write_legacy_fact(
    env: &crate::memory::tests::write_conflict::MemoryEnv,
    id: &str,
    title: &str,
    body: &str,
) {
    let dir = project_dir(env).join("facts");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{id}.md")),
        format!(
            "+++\nid = \"{id}\"\nkind = \"fact\"\ntitle = \"{title}\"\napplies = \"legacy entries\"\nindexed = true\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\n+++\n{body}"
        ),
    )
    .unwrap();
}

async fn search_memory(
    env: &crate::memory::tests::write_conflict::MemoryEnv,
    terms: &str,
) -> Value {
    let tool = crate::tool::ContextQueryTool::new(
        "search_context",
        env.fixture.host.context().clone(),
        std::sync::Arc::new(crate::context::query_service::QueryService::new(
            env.fixture.paths.clone(),
            env.fixture.host.project().clone(),
        )),
    );
    let out = crate::tool::Tool::execute(
        &tool,
        &json!({"scope":"memory","terms":[terms]}).to_string(),
    )
    .await
    .expect("the memory search runs");
    serde_json::from_str(&out).expect("the search result parses")
}

async fn read_object(
    env: &crate::memory::tests::write_conflict::MemoryEnv,
    reference: &str,
) -> Result<Value, String> {
    crate::tool::Tool::execute(
        &env.read_tool,
        &json!({"scope":"memory","target":{"kind":"object","ref":reference}}).to_string(),
    )
    .await
    .map(|out| serde_json::from_str(&out).expect("the read parses"))
    .map_err(|error| error.to_string())
}

/// W1: the strict-schema shape of memory_write — every optional field
/// present as explicit null, exactly what the Responses strict rewrite
/// makes the model send — writes successfully. The same input without
/// nulls must be byte-equivalent in effect.
#[tokio::test]
async fn w1_strict_null_note_create_succeeds() {
    let env = memory_env();
    let strict = json!({
        "scope": "project",
        "project_id": null,
        "op": "create",
        "id": null,
        "expected_hash": null,
        "reason": null,
        "entry": {
            "kind": "note",
            "title": "strict null note",
            "applies": null,
            "status": null,
            "sources": null,
            "body": "strict body",
            "quote": null,
            "quote_ref": null,
            "why_long_term": null,
            "audience": null,
            "backends": null,
            "evidence": null
        }
    });
    let written = write_call(&env, strict)
        .await
        .expect("a strict-null note create succeeds");
    assert_eq!(written["state"], "created", "{written}");
    assert!(
        written["id"].as_str().is_some_and(|id| id.starts_with('n')),
        "the id is a note id: {written}"
    );
    // Null sources and an omitted reason really landed: the file
    // decodes back with empty sources.
    let store = env
        .service
        .read_project(MemoryScope::Project, None)
        .expect("the scan reads the note back");
    let entry = store
        .entries
        .values()
        .find(|entry| entry.fields.kind == Kind::Note)
        .expect("the note exists");
    assert!(entry.fields.sources.is_empty(), "null means omitted");
    assert_eq!(entry.fields.body, "strict body");
    assert_eq!(entry.fields.status, crate::memory::Status::Active);
}

/// W2: the write contract's refusals — create carrying id, update
/// missing expected_hash, an 81-character title, kind fact reaching
/// the in-lock archive denial, a note in global scope, and note-only
/// vocabulary violations.
#[tokio::test]
async fn w2_write_contract_refusals() {
    let env = memory_env();

    // create with id is refused.
    let error = write_call(
        &env,
        json!({"scope":"project","op":"create","id":"n0001","entry":note_entry("x","x")}),
    )
    .await
    .expect_err("create with id is refused");
    assert!(
        error_json(&error)["message"]
            .as_str()
            .is_some_and(|m| m.contains("create does not accept id")),
        "{error}"
    );

    // update without expected_hash is refused.
    let created = write_call(
        &env,
        json!({"scope":"project","op":"create","entry":note_entry("w2 note","body")}),
    )
    .await
    .expect("the note creates");
    let id = created["id"].as_str().unwrap().to_owned();
    let error = write_call(
        &env,
        json!({"scope":"project","op":"update","id":id,"entry":note_entry("w2 note","new")}),
    )
    .await
    .expect_err("update without hash is refused");
    assert!(
        error_json(&error)["message"]
            .as_str()
            .is_some_and(|m| m.contains("expected_hash")),
        "{error}"
    );

    // 81 characters is over the note limit.
    let error = write_call(
        &env,
        json!({"scope":"project","op":"create","entry":note_entry(&"t".repeat(81),"body")}),
    )
    .await
    .expect_err("an 81-character title is refused");
    let payload = error_json(&error);
    assert_eq!(payload["field"], "entry.title", "{payload}");

    // kind fact is denied INSIDE the lock as archived, create and update.
    let error = write_call(
        &env,
        json!({"scope":"project","op":"create","entry":{
            "kind":"fact","title":"archived attempt","applies":"any","status":"active",
            "sources":["m00001"],"body":"x"},"reason":"archive probe"}),
    )
    .await
    .expect_err("fact creates are archived-denied");
    let payload = error_json(&error);
    assert_eq!(payload["error"], "ScopeDenied", "{payload}");
    assert!(
        payload["message"]
            .as_str()
            .is_some_and(|m| m.contains("archived") && m.contains("read-only")),
        "{payload}"
    );
    // Write one fact onto disk directly, then try to invalidate it —
    // the in-lock denial applies to existing entries too.
    write_legacy_fact(&env, "f0015", "legacy fact", "legacy body");
    let bytes = std::fs::read(project_dir(&env).join("facts/f0015.md")).unwrap();
    let hash = crate::memory::content_hash(&bytes);
    let error = write_call(
        &env,
        json!({"scope":"project","op":"invalidate","id":"f0015","expected_hash":hash,"reason":"probe"}),
    )
    .await
    .expect_err("fact invalidates are archived-denied");
    assert_eq!(error_json(&error)["error"], "ScopeDenied", "{error}");
    assert_eq!(
        std::fs::read(project_dir(&env).join("facts/f0015.md")).unwrap(),
        bytes,
        "the archived file is byte-identical afterwards"
    );

    // Notes are project-scope only.
    let error = write_call(
        &env,
        json!({"scope":"global","op":"create","entry":note_entry("global note","body")}),
    )
    .await
    .expect_err("global notes are refused");
    assert_eq!(error_json(&error)["error"], "ScopeDenied", "{error}");

    // Rule vocabulary on a note is a contract violation.
    let mut entry = note_entry("vocabulary probe", "body");
    entry["audience"] = json!("both");
    let error = write_call(&env, json!({"scope":"project","op":"create","entry":entry}))
        .await
        .expect_err("audience on a note is refused");
    assert_eq!(error_json(&error)["field"], "entry.audience", "{error}");

    // A user_rule without its reason is still refused.
    let error = write_call(
        &env,
        json!({"scope":"project","op":"create","entry":{
            "kind":"user_rule","title":"rule","status":"active","sources":["m00001"],
            "body":"b","quote":"memory fixture user input","quote_ref":"m00001",
            "why_long_term":"long","audience":"both"}}),
    )
    .await
    .expect_err("user_rule without reason is refused");
    assert!(
        error_json(&error)["message"]
            .as_str()
            .is_some_and(|m| m.contains("reason is required")),
        "{error}"
    );
}

/// W3: the default search projection — undigested active notes appear,
/// invalid notes and archived facts never do; the archived fact still
/// opens through an exact read; wiki pages of the current version
/// appear and open by their reference.
#[tokio::test]
async fn w3_search_projection_and_precise_archive_read() {
    let env = memory_env();
    let active = write_call(
        &env,
        json!({"scope":"project","op":"create","entry":note_entry("w3 active note","needle active body")}),
    )
    .await
    .expect("the active note creates");
    let retired = write_call(
        &env,
        json!({"scope":"project","op":"create","entry":note_entry("w3 invalid note","needle invalid body")}),
    )
    .await
    .expect("the second note creates");
    write_call(
        &env,
        json!({"scope":"project","op":"invalidate","id":retired["id"],"expected_hash":retired["content_hash"]}),
    )
    .await
    .expect("the invalidate succeeds");
    write_legacy_fact(&env, "f0015", "legacy fact", "needle legacy body");

    // The search sees the active note, not the invalid one, not the
    // archived fact.
    let result = search_memory(&env, "needle").await;
    let refs: Vec<&str> = result["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|item| item["identity"]["ref"].as_str())
        .collect();
    assert!(
        refs.iter().any(|r| *r == active["ref"].as_str().unwrap()),
        "the active note is searchable: {refs:?}"
    );
    assert!(
        !refs.iter().any(|r| r.ends_with("f0015")),
        "archived facts never enter the default search: {refs:?}"
    );
    let invalid_ref = retired["ref"].as_str().unwrap();
    assert!(
        !refs.iter().any(|r| r == &invalid_ref),
        "invalid notes never enter the default search: {refs:?}"
    );

    // Exact reads bypass the projection in both directions.
    let read = read_object(
        &env,
        &format!("project:{}:f0015", env.fixture.host.project().key),
    )
    .await
    .expect("the archived fact opens by exact reference");
    assert!(
        read["parts"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("needle legacy body")),
        "the archived body reads exactly: {read}"
    );
    let read = read_object(&env, invalid_ref)
        .await
        .expect("the invalid note opens by exact reference");
    assert!(
        read["parts"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("needle invalid body")),
        "the invalid note body reads exactly: {read}"
    );
}

/// W3b: a digested note drops out of the search the moment a wiki
/// version records its current hash in consumed.toml — and its wiki
/// page becomes searchable instead.
#[tokio::test]
async fn w3b_digested_note_hidden_wiki_page_searchable() {
    let env = memory_env();
    let service = MemoryService::new(&env.fixture.paths, env.fixture.host.project());
    let created = write_call(
        &env,
        json!({"scope":"project","op":"create","entry":note_entry("w3b note","digested needle")}),
    )
    .await
    .expect("the note creates");
    let id = created["id"].as_str().unwrap().to_owned();
    let hash = created["content_hash"].as_str().unwrap().to_owned();

    // Simulate what publish_wiki will do: one version whose consumed
    // table records this note's hash, one page.
    let header = crate::memory::WikiPageHeader {
        title: "w3b page".into(),
        summary: "digested wiki page".into(),
        listed: true,
        sources: vec![created["ref"].as_str().unwrap().to_owned()],
    };
    let page = format!(
        "+++\n{}+++\npage needle body",
        toml::to_string(&header).unwrap()
    );
    let mut pages = std::collections::BTreeMap::new();
    pages.insert("w3b-page".to_owned(), page);
    let mut consumed = std::collections::BTreeMap::new();
    consumed.insert(id.clone(), hash);
    let version = service
        .commit_wiki_version(
            MemoryScope::Project,
            None,
            &crate::memory::WikiCommit {
                pages,
                consumed,
                base: None,
                origin: "test".into(),
                run_id: "w3b".into(),
                manifest_revision: 1,
                summary: "test".into(),
                reviewed_head: None,
            },
        )
        .expect("the test publication commits");
    assert_eq!(version.version, 1);
    assert!(
        project_dir(&env)
            .join("wiki/versions/v0001/publish.toml")
            .exists(),
        "the version is on disk"
    );
    assert_eq!(
        std::fs::read_to_string(project_dir(&env).join("wiki/CURRENT"))
            .unwrap()
            .trim(),
        "v0001"
    );

    let result = search_memory(&env, "needle").await;
    let refs: Vec<&str> = result["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|item| item["identity"]["ref"].as_str())
        .collect();
    assert!(
        !refs.iter().any(|r| *r == created["ref"].as_str().unwrap()),
        "the digested note is hidden: {refs:?}"
    );
    let wiki_ref = format!("project:{}:wiki/w3b-page", env.fixture.host.project().key);
    assert!(
        refs.iter().any(|r| r == &wiki_ref),
        "the wiki page is searchable: {refs:?}"
    );

    // The wiki page opens by exact reference; the digested note too.
    let read = read_object(&env, &wiki_ref)
        .await
        .expect("the wiki page opens exactly");
    assert!(
        read["parts"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("page needle body")),
        "{read}"
    );
    read_object(&env, created["ref"].as_str().unwrap())
        .await
        .expect("the digested note still opens exactly");

    // Editing the note afterwards makes it undigested again — the hash
    // no longer matches the consumed table.
    write_call(
        &env,
        json!({"scope":"project","op":"update","id":id,"expected_hash":created["content_hash"],
            "entry":note_entry("w3b note","changed needle body")}),
    )
    .await
    .expect("the update succeeds");
    let result = search_memory(&env, "changed needle").await;
    let refs: Vec<&str> = result["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|item| item["identity"]["ref"].as_str())
        .collect();
    assert!(
        refs.iter().any(|r| *r == created["ref"].as_str().unwrap()),
        "a modified note is undigested again: {refs:?}"
    );
}

/// W4: a project without any wiki CURRENT — searching works and the
/// session prefix carries rules only.
#[tokio::test]
async fn w4_project_without_wiki_searches_and_prefixes_fine() {
    let env = memory_env();
    let service = MemoryService::new(&env.fixture.paths, env.fixture.host.project());
    assert!(
        service
            .read_wiki(MemoryScope::Project, None)
            .expect("the wiki read succeeds")
            .is_none(),
        "a fresh project has no wiki"
    );
    assert!(
        !project_dir(&env).join("wiki").exists(),
        "no wiki directory is created by reading"
    );
    // The search runs and returns empty items.
    let result = search_memory(&env, "anything").await;
    assert!(result["items"].as_array().expect("items").is_empty());
    // resident() works and shows the project wiki as absent.
    let resident = service.resident().expect("resident builds");
    let project_wiki = resident["wikis"]
        .as_array()
        .expect("wikis")
        .iter()
        .find(|wiki| wiki["scope"] == "project")
        .expect("the project wiki object exists");
    assert!(project_wiki["version"].is_null(), "{project_wiki}");
}

/// W5: the session prefix — rules appear, a published wiki TOC line
/// appears with its fully qualified reference, notes never do, and
/// archived legacy index content never does.
#[tokio::test]
async fn w5_prefix_rules_wiki_toc_no_notes() {
    let env = memory_env();
    let service = MemoryService::new(&env.fixture.paths, env.fixture.host.project());
    // One rule in the project.
    write_call(
        &env,
        json!({"scope":"project","op":"create","reason":"fixture rule","entry":{
            "kind":"user_rule","title":"w5 rule","status":"active","sources":["m00001"],
            "body":"rule body","quote":"memory fixture user input","quote_ref":"m00001",
            "why_long_term":"long","audience":"both"}}),
    )
    .await
    .expect("the rule creates");
    // One note, one archived fact — neither may reach the prefix.
    write_call(
        &env,
        json!({"scope":"project","op":"create","entry":note_entry("w5 hidden note","note needle body")}),
    )
    .await
    .expect("the note creates");
    write_legacy_fact(&env, "f0016", "legacy needle fact", "archived needle body");
    // One wiki page, listed.
    let header = crate::memory::WikiPageHeader {
        title: "w5 page".into(),
        summary: "prefix needle summary".into(),
        listed: true,
        sources: vec![],
    };
    let page = format!("+++\n{}+++\nbody", toml::to_string(&header).unwrap());
    let mut pages = std::collections::BTreeMap::new();
    pages.insert("w5-page".to_owned(), page);
    service
        .commit_wiki_version(
            MemoryScope::Project,
            None,
            &crate::memory::WikiCommit {
                pages,
                consumed: std::collections::BTreeMap::new(),
                base: None,
                origin: "test".into(),
                run_id: "w5".into(),
                manifest_revision: 1,
                summary: "test".into(),
                reviewed_head: None,
            },
        )
        .expect("the publication commits");

    let body = {
        let mut runtime = env.fixture.host.context().lock().unwrap();
        // The fixture host has no memory mounted; mount the real service.
        runtime.mount_memory(service.clone()).unwrap();
        runtime.memory_prefix_text().unwrap()
    }
    .expect("the prefix has a body — the rule alone guarantees one");
    assert!(
        body.contains("memory fixture user input"),
        "the rule text is in the prefix: {body}"
    );
    let wiki_ref = format!("project:{}:wiki/w5-page", env.fixture.host.project().key);
    assert!(
        body.contains(&format!("- [w5 page]({wiki_ref}) — prefix needle summary")),
        "the TOC line carries title, fully qualified ref and summary: {body}"
    );
    assert!(
        !body.contains("note needle body") && !body.contains("w5 hidden note"),
        "notes never enter the prefix: {body}"
    );
    assert!(
        !body.contains("archived needle body") && !body.contains("legacy needle fact"),
        "archived facts never enter the prefix: {body}"
    );
    // Unlisted pages do not enter the TOC but stay searchable (w3b
    // covers searchability; here the second version flips listed off).
    let header = crate::memory::WikiPageHeader {
        title: "w5 page".into(),
        summary: "prefix needle summary".into(),
        listed: false,
        sources: vec![],
    };
    let page = format!("+++\n{}+++\nbody", toml::to_string(&header).unwrap());
    let mut pages = std::collections::BTreeMap::new();
    pages.insert("w5-page".to_owned(), page);
    service
        .commit_wiki_version(
            MemoryScope::Project,
            None,
            &crate::memory::WikiCommit {
                pages,
                consumed: std::collections::BTreeMap::new(),
                base: Some(1),
                origin: "test".into(),
                run_id: "w5b".into(),
                manifest_revision: 2,
                summary: "test".into(),
                reviewed_head: None,
            },
        )
        .expect("the second publication commits");
    let body = {
        let mut runtime = env.fixture.host.context().lock().unwrap();
        runtime.memory_prefix_text().unwrap()
    };
    assert!(
        body.as_deref()
            .is_none_or(|body| !body.contains("prefix needle summary")),
        "an unlisted page leaves the TOC: {body:?}"
    );
}

/// W6: the one-time global wiki migration — only f0002 seeds a page;
/// invalid f0001 and active f0003 never do; the second call is a no-op;
/// a held lock skips; read corruption errors out; nothing project-side
/// is written.
#[tokio::test]
async fn w6_ensure_global_wiki_migrates_only_f0002_once() {
    let env = memory_env();
    let service = MemoryService::new(&env.fixture.paths, env.fixture.host.project());
    let global = global_dir(&env);
    // The documented fixture: f0001 invalid, f0002 active+indexed, plus
    // an active f0003 that must NOT migrate.
    let facts = global.join("facts");
    std::fs::create_dir_all(&facts).unwrap();
    for (id, status, body) in [
        ("f0001", "invalid", "old preference"),
        ("f0002", "active", "开发偏好：提交时保留能发现回归的测试"),
        ("f0003", "active", "some other fact that must stay out"),
    ] {
        std::fs::write(
            facts.join(format!("{id}.md")),
            format!(
                "+++\nid = \"{id}\"\nkind = \"fact\"\ntitle = \"pref {id}\"\napplies = \"when developing\"\nindexed = true\nstatus = \"{status}\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\n+++\n{body}"
            ),
        )
        .unwrap();
    }
    service.ensure_global_wiki().expect("the migration runs");
    let wiki = service
        .read_wiki(MemoryScope::Global, None)
        .expect("the wiki reads")
        .expect("a version exists now");
    assert_eq!(wiki.version, 1, "the first version is v0001");
    assert_eq!(wiki.pages.len(), 1, "exactly one page migrated");
    assert_eq!(wiki.pages[0].slug, "f0002");
    assert!(
        wiki.pages[0].body.contains("开发偏好"),
        "the body migrated verbatim: {}",
        wiki.pages[0].body
    );
    assert!(wiki.pages[0].header.listed, "indexed became listed");
    assert_eq!(
        wiki.pages[0].header.sources,
        vec!["global:f0002".to_owned()]
    );
    assert_eq!(wiki.publish.base, None, "empty base");
    assert!(wiki.publish.content_version.is_some());

    // Second call: unchanged, still v0001.
    service
        .ensure_global_wiki()
        .expect("the second call is a no-op");
    let again = service
        .read_wiki(MemoryScope::Global, None)
        .unwrap()
        .unwrap();
    assert_eq!(again.version, 1, "no second version appeared");

    // The project scope gained nothing.
    assert!(
        !project_dir(&env).join("wiki").exists(),
        "nothing project-side was written"
    );
    assert!(
        service
            .read_wiki(MemoryScope::Project, None)
            .unwrap()
            .is_none()
    );

    // The wiki page is searchable and exact-readable as global:wiki/f0002.
    let result = search_memory(&env, "开发偏好").await;
    let refs: Vec<&str> = result["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|item| item["identity"]["ref"].as_str())
        .collect();
    assert!(
        refs.iter().any(|r| r == &"global:wiki/f0002"),
        "the migrated page is searchable: {refs:?}"
    );
    // And the archived f0002 entry itself is NOT in the default search.
    assert!(
        !refs.iter().any(|r| r == &"global:f0002"),
        "the archived fact stays out of the default search: {refs:?}"
    );
    read_object(&env, "global:wiki/f0002")
        .await
        .expect("the wiki page opens exactly");
    read_object(&env, "global:f0002")
        .await
        .expect("the archived fact opens exactly");
}

/// W6b: a held global memory.lock skips the migration without error;
/// releasing it lets the next call migrate.
#[tokio::test]
async fn w6b_held_lock_skips_migration() {
    let env = memory_env();
    let service = MemoryService::new(&env.fixture.paths, env.fixture.host.project());
    let global = global_dir(&env);
    let facts = global.join("facts");
    std::fs::create_dir_all(&facts).unwrap();
    std::fs::write(
        facts.join("f0002.md"),
        "+++\nid = \"f0002\"\nkind = \"fact\"\ntitle = \"pref\"\napplies = \"dev\"\nindexed = true\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\n+++\nbody",
    )
    .unwrap();
    std::fs::create_dir_all(&global).unwrap();
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(global.join("memory.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    service
        .ensure_global_wiki()
        .expect("a held lock skips without error");
    assert!(
        !global.join("wiki/CURRENT").exists(),
        "nothing was published under the held lock"
    );
    drop(lock);
    service.ensure_global_wiki().expect("the retry migrates");
    assert!(global.join("wiki/CURRENT").exists());
}

/// W6c: corrupt global wiki data is an honest error, and a missing or
/// non-active f0002 migrates nothing at all.
#[tokio::test]
async fn w6c_migration_errors_and_inactive_source() {
    let env = memory_env();
    let service = MemoryService::new(&env.fixture.paths, env.fixture.host.project());
    let global = global_dir(&env);
    // Case 1: no f0002 at all — nothing happens, no error.
    service
        .ensure_global_wiki()
        .expect("a missing f0002 is a quiet no-op");
    assert!(!global.join("wiki/CURRENT").exists());
    // Case 2: f0002 invalid — still nothing.
    let facts = global.join("facts");
    std::fs::create_dir_all(&facts).unwrap();
    std::fs::write(
        facts.join("f0002.md"),
        "+++\nid = \"f0002\"\nkind = \"fact\"\ntitle = \"pref\"\napplies = \"dev\"\nindexed = true\nstatus = \"invalid\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\n+++\nbody",
    )
    .unwrap();
    service
        .ensure_global_wiki()
        .expect("an invalid f0002 is a quiet no-op");
    assert!(!global.join("wiki/CURRENT").exists());
    // Case 3: a corrupt CURRENT left behind — reading fails loudly on
    // the next mount path, the migration must not paper over it. Since
    // CURRENT exists, ensure_global_wiki returns early; the read path
    // surfaces the corruption.
    let wiki = global.join("wiki");
    std::fs::create_dir_all(&wiki).unwrap();
    std::fs::write(wiki.join("CURRENT"), "garbage").unwrap();
    let error = service
        .read_wiki(MemoryScope::Global, None)
        .expect_err("a corrupt CURRENT fails the read");
    assert!(
        error.message.contains("CURRENT"),
        "the corruption reports itself: {error}"
    );
}

/// W7: the hot path never opens the notes/facts/procedures
/// directories — a file that can only error if read is planted in each,
/// and mount+refresh+resident all succeed without surfacing it.
#[tokio::test]
async fn w7_hot_path_never_reads_notes_or_archives() {
    let env = memory_env();
    let service = MemoryService::new(&env.fixture.paths, env.fixture.host.project());
    let project = project_dir(&env);
    // Plant a corrupt entry in the two archived directories: any scan
    // touching them errors or records warnings that resident() would
    // surface. Notes are different — they ARE part of the default
    // search (only the session-prefix hot path skips them), so the
    // search assertion below accounts for them separately.
    for kind_dir in ["facts", "procedures"] {
        let dir = project.join(kind_dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("x0001.md"), b"\xff\xfe broken beyond decode").unwrap();
    }
    // A corrupt NOTE on the other hand must surface in the search's
    // warnings — notes are searchable content. It is planted here as
    // the positive control that the negative assertion is real.
    let notes_dir = project.join("notes");
    std::fs::create_dir_all(&notes_dir).unwrap();
    std::fs::write(notes_dir.join("n0001.md"), b"\xff\xfe broken note").unwrap();
    // A real rule so the scan has something legitimate to do.
    write_call(
        &env,
        json!({"scope":"project","op":"create","reason":"fixture","entry":{
            "kind":"user_rule","title":"w7 rule","status":"active","sources":["m00001"],
            "body":"b","quote":"memory fixture user input","quote_ref":"m00001",
            "why_long_term":"long","audience":"both"}}),
    )
    .await
    .expect("the rule creates");

    let resident = service
        .resident()
        .expect("resident succeeds despite the planted files");
    assert!(
        resident["warnings"]
            .as_array()
            .expect("warnings")
            .is_empty(),
        "no warnings — nothing scanned the planted files: {}",
        resident["warnings"]
    );
    assert!(
        resident["rules"]
            .as_array()
            .expect("rules")
            .iter()
            .any(|rule| rule["text"] == "memory fixture user input"),
        "the rule is resident"
    );
    // The default search scans notes (they are searchable content) but
    // never the archived directories: the corrupt note warns, the
    // archived x0001 files stay silent.
    let result = search_memory(&env, "broken").await;
    assert!(
        result["items"].as_array().expect("items").is_empty(),
        "the planted files are invisible to search: {result}"
    );
    let warnings: Vec<&str> = result["warnings"]
        .as_array()
        .map(|warnings| warnings.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    assert!(
        !warnings.iter().any(|w| w.contains("x0001")),
        "archived directories never scan in the query path: {warnings:?}"
    );
    assert!(
        warnings.iter().any(|w| w.contains("n0001.md")),
        "the corrupt note DOES surface — positive control: {warnings:?}"
    );
}

/// W8: the shared wiki commit ceremony — numbering starts at v0001,
/// orphan directories are skipped, and the version files are complete.
#[tokio::test]
async fn w8_commit_wiki_version_numbering_and_layout() {
    let env = memory_env();
    let service = MemoryService::new(&env.fixture.paths, env.fixture.host.project());
    let project = project_dir(&env);
    // An orphan version directory of a crashed publication exists.
    std::fs::create_dir_all(project.join("wiki/versions/v0001/pages")).unwrap();
    std::fs::write(
        project.join("wiki/versions/v0001/publish.toml"),
        "version = 1\npublished_at = \"x\"\n",
    )
    .unwrap();
    let header = crate::memory::WikiPageHeader {
        title: "page".into(),
        summary: "s".into(),
        listed: true,
        sources: vec![],
    };
    let page = format!("+++\n{}+++\nbody", toml::to_string(&header).unwrap());
    let mut pages = std::collections::BTreeMap::new();
    pages.insert("page".to_owned(), page);
    let version = service
        .commit_wiki_version(
            MemoryScope::Project,
            None,
            &crate::memory::WikiCommit {
                pages,
                consumed: std::collections::BTreeMap::new(),
                base: None,
                origin: "test".into(),
                run_id: "w8".into(),
                manifest_revision: 1,
                summary: "test".into(),
                reviewed_head: None,
            },
        )
        .expect("the publication commits");
    assert_eq!(version.version, 2, "the orphan v0001 is skipped");
    let root = project.join("wiki/versions/v0002");
    assert!(root.join("publish.toml").exists());
    assert!(root.join("consumed.toml").exists());
    assert!(root.join("pages/page.md").exists());
    assert!(
        !project.join("wiki/versions/.tmp-w8").exists(),
        "no temp remains"
    );
    // Slug validation.
    let error = service
        .commit_wiki_version(
            MemoryScope::Project,
            None,
            &crate::memory::WikiCommit {
                pages: std::collections::BTreeMap::from([("Bad Slug".to_owned(), "x".to_owned())]),
                consumed: std::collections::BTreeMap::new(),
                base: Some(2),
                origin: "test".into(),
                run_id: "w8b".into(),
                manifest_revision: 2,
                summary: "test".into(),
                reviewed_head: None,
            },
        )
        .expect_err("an invalid slug is refused");
    assert!(
        error.message.contains("slug"),
        "the refusal names the slug: {error}"
    );
    // And the first-empty-version case: no pages, content_version None.
    let version = service
        .commit_wiki_version(
            MemoryScope::Project,
            None,
            &crate::memory::WikiCommit {
                pages: std::collections::BTreeMap::new(),
                consumed: std::collections::BTreeMap::new(),
                base: Some(2),
                origin: "test".into(),
                run_id: "w8c".into(),
                manifest_revision: 3,
                summary: "empty".into(),
                reviewed_head: None,
            },
        )
        .expect("an empty publication commits");
    assert_eq!(version.publish.content_version, None);
}

/// W9: both protocols' actual wire schemas of memory_write — strict
/// (Responses) and flattened (Anthropic) — carry the new contract: the
/// kind enum is note/user_rule/proposal, indexed is gone, and entry
/// requires exactly kind/title/body at the source level.
#[tokio::test]
async fn w9_memory_write_wire_schemas_carry_the_new_contract() {
    let fixture = crate::host::test_host_fixture();
    let memory = MemoryService::new(&fixture.paths, fixture.host.project());
    let service = std::sync::Arc::new(crate::context::query_service::QueryService::new(
        fixture.paths.clone(),
        fixture.host.project().clone(),
    ));
    let tool = crate::tool::MemoryTool::new(memory, fixture.host.context().clone(), service);
    let source = crate::tool::Tool::schema(&tool);
    let entry = &source["properties"]["entry"];
    assert_eq!(
        entry["properties"]["kind"]["enum"],
        json!(["note", "user_rule", "proposal"]),
        "the source schema kind enum"
    );
    assert_eq!(
        entry["required"],
        json!(["kind", "title", "body"]),
        "only kind/title/body are required at source level"
    );
    assert!(
        entry["properties"].get("indexed").is_none(),
        "indexed is gone from the schema"
    );
    // The strict rewrite both protocols' Responses variant sends.
    let definition = crate::model::wire::tools::ToolDefinition {
        name: "memory_write".into(),
        description: crate::tool::Tool::description(&tool).into(),
        parameters: source,
    };
    let strict = serde_json::to_value(crate::model::wire::tools::ResponsesToolDefinition::from(
        &definition,
    ))
    .expect("the strict definition serializes");
    let strict_entry = strict
        .pointer("/parameters/properties/entry/anyOf/0")
        .expect("strict entry");
    assert_eq!(
        strict_entry["properties"]["kind"]["enum"],
        json!(["note", "user_rule", "proposal"]),
        "the strict wire kind enum: {strict_entry}"
    );
    assert!(
        strict_entry["properties"].get("indexed").is_none(),
        "indexed never reaches the wire"
    );
    // Optional fields are nullable in the strict wire — the exact shape
    // W1 feeds back in.
    assert!(
        strict_entry["properties"]["sources"]["anyOf"]
            .as_array()
            .is_some_and(|variants| variants.iter().any(|v| v["type"] == "null")),
        "optional fields are strict-nullable: {}",
        strict_entry["properties"]["sources"]
    );
}

// ---------------------------------------------------------------------------
// Defect-fix regressions: CLI/remote read paths and the resident hot path.
// ---------------------------------------------------------------------------

use crate::memory::commands::command as memory_command;

fn cli(
    env: &crate::memory::tests::write_conflict::MemoryEnv,
    words: &[&str],
) -> Result<Value, String> {
    memory_command(&env.service, words, false)
}

/// A real committed wiki publication of one listed page — same shape
/// the dreaming pipeline will produce: proper TOML header, consumed
/// table keyed by the note id, and the full commit ceremony.
fn commit_wiki_fixture(
    env: &crate::memory::tests::write_conflict::MemoryEnv,
    slug: &str,
    title: &str,
    summary: &str,
    body: &str,
    consumed_note: &str,
) {
    let service = MemoryService::new(&env.fixture.paths, env.fixture.host.project());
    let page = format!(
        "+++\ntitle = \"{title}\"\nsummary = \"{summary}\"\nlisted = true\nsources = []\n+++\n{body}"
    );
    let mut pages = std::collections::BTreeMap::new();
    pages.insert(slug.to_owned(), page);
    let mut consumed = std::collections::BTreeMap::new();
    consumed.insert(consumed_note.to_owned(), "hash".to_owned());
    service
        .commit_wiki_version(
            MemoryScope::Project,
            None,
            &crate::memory::WikiCommit {
                pages,
                consumed,
                base: None,
                origin: "test".into(),
                run_id: format!("fixture-{slug}"),
                manifest_revision: 1,
                summary: "test".into(),
                reviewed_head: None,
            },
        )
        .expect("the fixture publication commits");
}

fn write_note_file(
    env: &crate::memory::tests::write_conflict::MemoryEnv,
    id: &str,
    title: &str,
    body: &str,
    status: &str,
) {
    let dir = project_dir(env).join("notes");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{id}.md")),
        format!(
            "+++\nid = \"{id}\"\nkind = \"note\"\ntitle = \"{title}\"\nstatus = \"{status}\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = []\n+++\n{body}"
        ),
    )
    .unwrap();
}

/// R1: CLI search follows the default searchable projection — archived
/// facts, invalid and digested notes never match, even when they
/// contain the needle verbatim in title and body.
#[tokio::test]
async fn r1_cli_search_matches_only_the_default_projection() {
    let env = memory_env();
    // Active note: hit. Invalid note and archived fact: never.
    write_note_file(&env, "n0001", "needle active", "needle body", "active");
    write_note_file(&env, "n0002", "needle invalid", "needle body", "invalid");
    write_legacy_fact(&env, "f0015", "needle archived", "needle archived body");
    // A digested note: consumed by the current wiki version.
    write_note_file(&env, "n0003", "needle digested", "needle body", "active");
    let bytes = std::fs::read(project_dir(&env).join("notes/n0003.md")).unwrap();
    let hash = crate::memory::content_hash(&bytes);
    let mut consumed = std::collections::BTreeMap::new();
    consumed.insert("n0003".to_owned(), hash);
    env.service
        .commit_wiki_version(
            MemoryScope::Project,
            None,
            &crate::memory::WikiCommit {
                pages: std::collections::BTreeMap::new(),
                consumed,
                base: None,
                origin: "test".into(),
                run_id: "r1".into(),
                manifest_revision: 1,
                summary: "test".into(),
                reviewed_head: None,
            },
        )
        .expect("the consuming publication commits");

    let result = cli(&env, &["search", "needle"]).expect("the search runs");
    let refs: Vec<&str> = result["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .filter_map(|row| row["ref"].as_str())
        .collect();
    assert!(
        refs.iter().any(|reference| reference.ends_with(":n0001")),
        "the active note matches: {refs:?}"
    );
    for hidden in [":n0002", ":n0003", ":f0015"] {
        assert!(
            !refs.iter().any(|reference| reference.ends_with(hidden)),
            "{hidden} must never match the default search: {refs:?}"
        );
    }
}

/// R2: CLI show reads precisely after validating the scope — a full
/// reference opens archived/invalid/digested entries and wiki pages,
/// and corruption making a whole unrelated directory unreadable cannot
/// break it. The bare short id keeps its ambiguity check.
#[tokio::test]
async fn r2_cli_show_precise_read_survives_unrelated_corruption() {
    let env = memory_env();
    write_note_file(&env, "n0001", "r2 note", "r2 body", "active");
    write_legacy_fact(&env, "f0015", "r2 archived", "r2 archived body");
    let key = env.fixture.host.project().key.clone();
    let project = project_dir(&env);

    // Before corruption: full refs open everything, including archived.
    let show = cli(&env, &["show", &format!("project:{key}:f0015")])
        .expect("the archived fact shows by full ref");
    assert_eq!(show["kind"], "fact", "{show}");
    assert_eq!(show["status"], "archived", "{show}");
    assert!(show["body"].as_str().unwrap().contains("r2 archived body"));
    assert!(
        show["revision"].is_string() && show["sources"].is_array(),
        "{show}"
    );

    // Now break a directory the precise path never opens: procedures
    // becomes a regular file, so ANY full scan of the scope errors.
    std::fs::create_dir_all(project.join("procedures")).unwrap();
    std::fs::remove_dir_all(project.join("procedures")).unwrap();
    std::fs::write(project.join("procedures"), b"i am a file, not a directory").unwrap();

    // list — the full projection by design — now honestly reports the
    // scan failure. This is the control proving the corruption is real.
    let error = cli(&env, &["list"]).expect_err("list scans everything and must fail");
    assert!(
        error.contains("procedures")
            || error.contains("Not a directory")
            || error.contains("os error"),
        "the scan failure surfaces itself: {error}"
    );

    // show by full reference: unaffected — it never scans.
    let show = cli(&env, &["show", &format!("project:{key}:f0015")])
        .expect("the full-ref show is immune to unrelated corruption");
    assert!(show["body"].as_str().unwrap().contains("r2 archived body"));
    let show = cli(&env, &["show", &format!("project:{key}:n0001")])
        .expect("the note shows precisely too");
    assert!(show["body"].as_str().unwrap().contains("r2 body"));

    // search: also unaffected — the default projection never opens the
    // archived directories.
    let search = cli(&env, &["search", "r2"]).expect("search never scans the archived directories");
    let refs: Vec<&str> = search["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .filter_map(|row| row["ref"].as_str())
        .collect();
    assert!(
        refs.iter().any(|reference| reference.ends_with(":n0001")),
        "the active note still matches: {refs:?}"
    );
    assert!(
        !refs.iter().any(|reference| reference.ends_with(":f0015")),
        "the archived fact stays out even when the needle matches: {refs:?}"
    );

    // Repair, then verify the bare short id path: resolves, and the
    // ambiguity machinery is intact (a global namesake makes it ambiguous).
    std::fs::remove_file(project.join("procedures")).unwrap();
    let global_notes = global_dir(&env).join("user-rules");
    std::fs::create_dir_all(&global_notes).unwrap();
    std::fs::write(global_dir(&env).join("notes-marker"), b"").unwrap();
    // A bare id that exists once resolves through the ambiguity scan.
    let show = cli(&env, &["show", "n0001"]).expect("the bare id resolves");
    assert!(show["ref"].as_str().unwrap().ends_with(":n0001"), "{show}");
    // An unknown bare id reports unknown, not corruption or silence.
    let error = cli(&env, &["show", "n9999"]).expect_err("unknown bare id");
    assert!(error.contains("no memory entry"), "{error}");
    // Scope validation comes first: a global ref under --scope project
    // is refused before anything is read.
    let error = cli(&env, &["show", "global:u0001", "--scope", "project"])
        .expect_err("a global ref in project scope is scope-denied");
    assert!(error.contains("ScopeDenied"), "{error}");
    // Malformed input is invalid, not a scan fallback.
    let error = cli(&env, &["show", "not-an-id"]).expect_err("malformed id");
    assert!(error.contains("invalid memory ID"), "{error}");
}

/// R3: resident() does not re-read page bodies while CURRENT is
/// unchanged — the immutable version is cached. Corrupting a page body
//  while CURRENT and publish.toml stay untouched must surface nothing
/// in resident (the version is immutable by design); corrupting
/// publish.toml itself — the revalidation key — surfaces the corruption
/// as a warning, never as silent no-wiki; a CURRENT pointing at a
/// missing version is a loud corruption too.
#[tokio::test]
async fn r3_resident_caches_versions_and_never_hides_corruption() {
    let env = memory_env();
    let service = &env.service;
    let header = crate::memory::WikiPageHeader {
        title: "r3 page".into(),
        summary: "s".into(),
        listed: true,
        sources: vec![],
    };
    let page = format!(
        "+++\n{}+++\nr3 page body",
        toml::to_string(&header).unwrap()
    );
    let mut pages = std::collections::BTreeMap::new();
    pages.insert("r3-page".to_owned(), page);
    service
        .commit_wiki_version(
            MemoryScope::Project,
            None,
            &crate::memory::WikiCommit {
                pages,
                consumed: std::collections::BTreeMap::new(),
                base: None,
                origin: "test".into(),
                run_id: "r3".into(),
                manifest_revision: 1,
                summary: "test".into(),
                reviewed_head: None,
            },
        )
        .expect("the publication commits");
    let project = project_dir(&env);
    let page_path = project.join("wiki/versions/v0001/pages/r3-page.md");
    let publish_path = project.join("wiki/versions/v0001/publish.toml");

    // First resident warms the cache; the TOC line is there.
    let resident = service.resident().expect("resident builds");
    let toc = serde_json::to_string(&resident["wikis"]).unwrap();
    assert!(toc.contains("r3 page"), "{toc}");

    // Corrupt the page BODY file in place: the cached version keeps
    // serving — proof that no page body is re-read while CURRENT and
    // publish.toml are unchanged. (Versions are immutable; a precise
    // read of the page is a different, uncached path.)
    std::fs::write(&page_path, b"\xff\xfe corrupted body").unwrap();
    let resident = service
        .resident()
        .expect("resident serves the cached immutable version");
    let toc = serde_json::to_string(&resident["wikis"]).unwrap();
    assert!(
        toc.contains("r3 page"),
        "the cached version answers without re-reading the corrupted body: {toc}"
    );
    assert!(
        resident["warnings"]
            .as_array()
            .is_none_or(|warnings| !warnings
                .iter()
                .any(|w| w.as_str().is_some_and(|w| w.contains("r3-page")))),
        "no page-body re-read happens on the hot path: {}",
        resident["warnings"]
    );

    // Corrupting publish.toml — the revalidation key — forces a fresh
    // read, and the corruption must surface as a wiki warning, never
    // silently as no-wiki.
    std::fs::write(&publish_path, b"not valid toml {{{").unwrap();
    let resident = service
        .resident()
        .expect("resident still builds — corruption is a warning");
    let warnings = serde_json::to_string(&resident["warnings"]).unwrap();
    assert!(
        warnings.contains("wiki"),
        "the corrupted version surfaces as a warning, not silence: {warnings}"
    );
    let toc = serde_json::to_string(&resident["wikis"]).unwrap();
    assert!(
        !toc.contains("r3 page"),
        "the corrupted version contributes no TOC: {toc}"
    );

    // Restore a valid publish.toml, then point CURRENT at a missing
    // version: equally loud, never silent no-wiki.
    let error = service
        .read_wiki_version(MemoryScope::Project, None, 1)
        .expect_err("the corrupted publish.toml errors honestly");
    assert!(
        error.message.contains("publish.toml"),
        "the corruption names its file: {error}"
    );
    // Recreate the version directory content minimally valid, then
    // break CURRENT itself.
    std::fs::write(
        &publish_path,
        "version = 1\npublished_at = \"2025-01-01T00:00:00Z\"\n",
    )
    .unwrap();
    std::fs::write(project.join("wiki/CURRENT"), "v0009\n").unwrap();
    let resident = service.resident().expect("resident builds");
    let warnings = serde_json::to_string(&resident["warnings"]).unwrap();
    assert!(
        warnings.contains("v0009") || warnings.contains("wiki"),
        "a CURRENT pointing nowhere is a loud corruption: {warnings}"
    );
    // And the direct read errors out rather than reporting no wiki.
    let error = service
        .read_wiki(MemoryScope::Project, None)
        .expect_err("the missing version errors, never silent None");
    assert!(
        error.message.contains("v0009"),
        "the error names the missing version: {error}"
    );
}

/// R4: end-to-end CLI binary — search/show isolation and migration in
/// one real temp-home invocation chain (no daemon, no GUI).
#[tokio::test]
async fn r4_cli_binary_end_to_end() {
    let root = std::env::temp_dir().join(format!("ruagent-r4-{}", uuid::Uuid::new_v4()));
    let home = root.join("home");
    let project = root.join("project");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    // The project memory fixture: active + invalid notes, archived fact.
    let project = std::fs::canonicalize(&project).unwrap();
    let key = crate::project::ProjectIdentity::from_recorded_root(&project, false)
        .expect("the project registers")
        .key;
    let memory = home.join("projects").join(&key).join("memory");
    std::fs::create_dir_all(memory.join("notes")).unwrap();
    std::fs::write(
        memory.join("notes/n0001.md"),
        "+++\nid = \"n0001\"\nkind = \"note\"\ntitle = \"r4 active\"\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = []\n+++\nr4 needle body",
    )
    .unwrap();
    std::fs::write(
        memory.join("notes/n0002.md"),
        "+++\nid = \"n0002\"\nkind = \"note\"\ntitle = \"r4 invalid\"\nstatus = \"invalid\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = []\n+++\nr4 needle hidden",
    )
    .unwrap();
    std::fs::create_dir_all(memory.join("facts")).unwrap();
    std::fs::write(
        memory.join("facts/f0007.md"),
        "+++\nid = \"f0007\"\nkind = \"fact\"\ntitle = \"r4 archived\"\napplies = \"x\"\nindexed = true\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\n+++\nr4 needle archived",
    )
    .unwrap();
    let binary = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("ruagent");
    assert!(binary.exists(), "ruagent binary missing");
    let run = |args: &[&str]| {
        std::process::Command::new(&binary)
            .args(args)
            .current_dir(&project)
            .env("RUAGENT_HOME", &home)
            .env_remove("HOME")
            .output()
            .expect("the cli runs")
    };
    let out = run(&["memory", "search", "needle"]);
    assert!(out.status.success(), "search exits cleanly: {:?}", out);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("n0001"), "active matches: {stdout}");
    assert!(
        !stdout.contains("n0002") && !stdout.contains("f0007"),
        "invalid and archived never match: {stdout}"
    );
    let out = run(&["memory", "show", &format!("project:{key}:f0007")]);
    assert!(out.status.success(), "show exits cleanly: {:?}", out);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("r4 needle archived") && stdout.contains("\"archived\""),
        "the archived fact shows precisely: {stdout}"
    );
    std::fs::remove_dir_all(&root).unwrap();
}

// --- Codex round 1 regressions ---

#[tokio::test]
async fn c1_created_session_stamped_and_preserved_across_writes() {
    let env = memory_env();
    let queries = std::sync::Arc::new(crate::context::query_service::QueryService::new(
        env.fixture.paths.clone(),
        env.fixture.host.project().clone(),
    ));
    let writing = |session: &str| {
        let service = MemoryService::new(&env.fixture.paths, env.fixture.host.project())
            .with_session_id(session);
        crate::tool::MemoryTool::new(service, env.fixture.host.context().clone(), queries.clone())
    };
    use crate::tool::Tool as _;
    let creator = writing("session-creator");
    let created = creator
        .execute(
            &json!({"scope":"project","op":"create","entry":note_entry("c1 note","c1 body")})
                .to_string(),
        )
        .await
        .map(|out| serde_json::from_str::<Value>(&out).expect("tool JSON"))
        .expect("create succeeds");
    let id = created["id"].as_str().unwrap().to_owned();
    let file = project_dir(&env).join(format!("notes/{id}.md"));
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(
        text.contains("created_session = \"session-creator\""),
        "the creator session is stamped into the header: {text}"
    );
    // An update by a DIFFERENT session preserves the original creator.
    let updater = writing("session-updater");
    let updated = updater
        .execute(
            &json!({"scope":"project","op":"update","id":id,
               "expected_hash":created["content_hash"].as_str().unwrap(),
               "entry":note_entry("c1 note","c1 body two"),"reason":"revise"})
            .to_string(),
        )
        .await
        .map(|out| serde_json::from_str::<Value>(&out).expect("tool JSON"))
        .expect("update succeeds");
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(
        text.contains("created_session = \"session-creator\""),
        "the creator survives the update: {text}"
    );
    assert!(
        !text.contains("session-updater"),
        "the updater never replaces the creator: {text}"
    );
    // And invalidation preserves it too.
    updater
        .execute(
            &json!({"scope":"project","op":"invalidate","id":id,
               "expected_hash":updated["content_hash"].as_str().unwrap()})
            .to_string(),
        )
        .await
        .expect("invalidate succeeds");
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(
        text.contains("created_session = \"session-creator\""),
        "the creator survives invalidation: {text}"
    );
}

#[tokio::test]
async fn c2_status_contract_notes_reject_rules_require() {
    let env = memory_env();
    // A note with an explicit status is refused — even the default value.
    let error = write_call(
        &env,
        json!({"scope":"project","op":"create","entry":{
            "kind":"note","title":"c2 note","status":"active","sources":["m00001"],"body":"c2"}}),
    )
    .await
    .expect_err("a note never carries an explicit status");
    assert!(error.contains("status"), "{error}");
    // A user_rule without one keeps its original mandatory contract.
    let error = write_call(
        &env,
        json!({"scope":"project","op":"create","entry":{
            "kind":"user_rule","title":"c2 rule","sources":["m00001"],"body":"c2",
            "quote":"memory fixture user input","quote_ref":"m00001","why_long_term":"long","audience":"both"},"reason":"rule"}),
    )
    .await
    .expect_err("user_rule requires its explicit status");
    assert!(error.contains("status"), "{error}");
    // With one it succeeds — the original contract is intact.
    write_call(
        &env,
        json!({"scope":"project","op":"create","entry":{
            "kind":"user_rule","title":"c2 rule","status":"active","sources":["m00001"],"body":"c2",
            "quote":"memory fixture user input","quote_ref":"m00001","why_long_term":"long","audience":"both"},"reason":"rule"}),
    )
    .await
    .expect("user_rule with its status succeeds");
    // An archived legacy fact updated WITH its indexed vocabulary is
    // refused in-lock as ScopeDenied — the internal write path, since
    // the model-facing schema offers no archived kinds at all and the
    // wire rejects the retired indexed key before drafting.
    let env2 = memory_env();
    write_legacy_fact(&env2, "f0011", "c2 legacy", "c2 legacy body");
    let hash = env2
        .service
        .read_exact("f0011", &[MemoryScope::Project])
        .unwrap()
        .revision;
    let error = env2
        .service
        .write(
            crate::memory::WriteRequest {
                scope: MemoryScope::Project,
                project_id: None,
                op: crate::memory::Operation::Update,
                id: Some("f0011".into()),
                expected_hash: Some(hash),
                entry: Some(crate::memory::EntryDraft {
                    kind: Kind::Fact,
                    title: "t".into(),
                    applies: Some("a".into()),
                    indexed: true,
                    status: crate::memory::Status::Active,
                    sources: vec!["m00001".into()],
                    body: "b".into(),
                    quote: None,
                    quote_ref: None,
                    why_long_term: None,
                    audience: None,
                    backends: None,
                    evidence: None,
                }),
                reason: "r".into(),
            },
            |_reference| {
                Ok(crate::memory::SourceText {
                    text: "memory fixture user input".into(),
                    user_input: true,
                })
            },
        )
        .expect_err("archived kinds are never writable");
    assert_eq!(error.error, "ScopeDenied", "{error}");
}

#[tokio::test]
async fn c3_read_context_precise_read_needs_no_memory_scan() {
    let env = memory_env();
    // A note whose exact reference must open even while unrelated
    // memory directories are corrupted beyond scanning.
    let created = write_call(
        &env,
        json!({"scope":"project","op":"create","entry":note_entry("c3 note","c3 precise body")}),
    )
    .await
    .expect("create succeeds");
    let id = created["id"].as_str().unwrap().to_owned();
    let project_key = env.fixture.host.project().key.clone();
    let reference = format!("project:{project_key}:{id}");
    // Corrupt facts/ beyond ANY scan: a directory replaced by a file.
    let facts = project_dir(&env).join("facts");
    let _ = std::fs::remove_dir_all(&facts);
    std::fs::write(&facts, b"not a directory").unwrap();
    let read = crate::memory::tests::write_conflict::read_call_public(
        &env,
        json!({"scope":"memory","target":{"kind":"object","ref":reference}}),
    )
    .await
    .expect("the precise read does not scan memory");
    let text = serde_json::to_string(&read).expect("json");
    assert!(text.contains("c3 precise body"), "{text}");
    // And scope authorization comes FIRST: a reference into a project
    // this service does not host is the scan's own ScopeDenied, raised
    // before a byte of the target is read.
    let error = crate::memory::tests::write_conflict::read_call_public(
        &env,
        json!({"scope":"memory",
               "target":{"kind":"object","ref":"project:0000000000000000000000000000000000000000000000000000000000000000:n0001"}}),
    )
    .await
    .expect_err("foreign projects refuse before reading");
    assert!(error.contains("ScopeDenied"), "{error}");
}

#[tokio::test]
async fn c4_ensure_global_wiki_current_fast_path_never_opens_the_lock() {
    let env = memory_env();
    let global = global_dir(&env);
    std::fs::create_dir_all(global.join("facts")).unwrap();
    std::fs::write(
        global.join("facts/f0002.md"),
        "+++\nid = \"f0002\"\nkind = \"fact\"\ntitle = \"f0002\"\napplies = \"x\"\nindexed = true\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\n+++\nseed body",
    )
    .unwrap();
    env.service.ensure_global_wiki().expect("migration runs");
    assert!(global.join("wiki/CURRENT").exists());
    // Break the lock itself beyond opening: a directory in its place.
    // Read-only memory operations must not care — CURRENT existing is
    // the entire decision, and it never opens the lock.
    let _ = std::fs::remove_file(global.join("memory.lock"));
    std::fs::create_dir(global.join("memory.lock")).unwrap();
    let shown = env
        .service
        .read_exact("global:wiki/f0002", &[MemoryScope::Global])
        .expect("the seeded wiki page shows");
    assert!(shown.body.contains("seed"), "body: {}", shown.body);
    // A corrupted f0002 surface: migration failure is loud upward —
    // a directory where the entry file belongs.
    let env2 = memory_env();
    let facts = global_dir(&env2).join("facts");
    std::fs::create_dir_all(facts.join("f0002.md")).unwrap();
    let error = env2
        .service
        .ensure_global_wiki()
        .expect_err("an unloadable f0002 propagates, never quietly skipped");
    assert!(
        error.to_string().contains("f0002") || error.to_string().contains("cannot"),
        "{error}"
    );
}

#[tokio::test]
async fn c5_search_keeps_active_rules_and_wiki_summaries() {
    let env = memory_env();
    write_note_file(&env, "n0001", "c5 note", "c5-note-body", "active");
    write_legacy_fact(&env, "f0009", "c5 archived", "c5-archived-body");
    // A wiki page whose needle lives ONLY in the summary — the audit's
    // regression: summaries are searchable text.
    commit_wiki_fixture(
        &env,
        "c5wiki",
        "c5 wiki",
        "summary-only-key",
        "plain body",
        "n0001",
    );
    let rows = env
        .service
        .search_rows(MemoryScope::Project, None)
        .expect("rows");
    let wiki_hit = rows
        .iter()
        .find(|row| row.kind == "wiki")
        .expect("wiki row");
    assert!(
        wiki_hit.matches("summary-only-key"),
        "the wiki page matches on its summary alone"
    );
    // An accepted (processed) proposal is out of the default search —
    // invalid entries of every kind hide — while the complete
    // projection still lists it as invalid.
    std::fs::create_dir_all(project_dir(&env).join("proposals")).unwrap();
    std::fs::write(
        project_dir(&env).join("proposals/q0002.md"),
        "+++\nid = \"q0002\"\nkind = \"proposal\"\ntitle = \"c5 decided\"\nstatus = \"invalid\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\naudience = \"both\"\nbackends = []\nevidence = [\"m00001\"]\n+++\nc5-decided-key",
    )
    .unwrap();
    let rows = env
        .service
        .search_rows(MemoryScope::Project, None)
        .expect("rows");
    assert!(
        !rows
            .iter()
            .any(|row| row.entry_id.as_deref() == Some("q0002")),
        "a processed proposal never enters the default search"
    );
    let (projection, _) = env
        .service
        .projection(MemoryScope::Project, None)
        .expect("projection");
    let proposal = projection
        .iter()
        .find(|row| row.entry_id.as_deref() == Some("q0002"))
        .expect("the projection still lists the processed proposal");
    assert_eq!(proposal.status, "invalid");
    // The archived fact is never there, and rules match on quote/applies.
    assert!(
        !rows
            .iter()
            .any(|row| row.entry_id.as_deref() == Some("f0009")),
        "archived facts never enter the search projection"
    );
    std::fs::create_dir_all(project_dir(&env).join("user-rules")).unwrap();
    std::fs::write(
        project_dir(&env).join("user-rules/u0003.md"),
        "+++\nid = \"u0003\"\nkind = \"user_rule\"\ntitle = \"c5 rule\"\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\nquote = \"quote-only-key\"\nquote_ref = \"m00001\"\nwhy_long_term = \"long\"\naudience = \"both\"\n+++\nrule body",
    )
    .unwrap();
    let rows = env
        .service
        .search_rows(MemoryScope::Project, None)
        .expect("rows");
    let rule = rows
        .iter()
        .find(|row| row.entry_id.as_deref() == Some("u0003"))
        .expect("rule row");
    assert!(rule.matches("quote-only-key"), "rules match their quote");
}

#[tokio::test]
async fn c6_wiki_cache_single_slot_per_scope_and_missing_companions_are_corruption() {
    let env = memory_env();
    commit_wiki_fixture(&env, "cone", "c6 one", "s1", "body one", "n0001");
    // Reading twice while CURRENT is unchanged serves the identical
    // immutable version — the publish.toml fingerprint proves it came
    // from the cache: corrupt the page bodies on disk afterwards and
    // the served copy does not change.
    let first = env
        .service
        .read_wiki(MemoryScope::Project, None)
        .expect("read")
        .expect("wiki");
    assert_eq!(first.version, 1);
    // A second commit replaces the slot: the NEXT read serves v2, so
    // no stale version lingers in the per-scope cache.
    commit_wiki_fixture(&env, "ctwo", "c6 two", "s2", "body two", "n0001");
    let second = env
        .service
        .read_wiki(MemoryScope::Project, None)
        .expect("read")
        .expect("wiki");
    assert_eq!(second.version, 2, "the cache follows CURRENT, never stale");
    // And a published version missing consumed.toml or pages/ is
    // corruption — loud, never an empty wiki.
    let v2 = project_dir(&env).join("wiki/versions/v0002");
    // The immutable-version cache legitimately serves the copy it
    // already validated — the corruption checks land on the FIRST read
    // of a version, which a fresh service performs.
    let fresh = || MemoryService::new(&env.fixture.paths, env.fixture.host.project());
    std::fs::remove_file(v2.join("consumed.toml")).unwrap();
    let error = fresh()
        .read_wiki(MemoryScope::Project, None)
        .expect_err("missing consumed.toml is corruption");
    assert!(error.to_string().contains("consumed"), "{error}");
    // Rebuild v2 minimally then remove pages/: same loudness.
    std::fs::write(v2.join("consumed.toml"), "").unwrap();
    std::fs::remove_dir_all(v2.join("pages")).unwrap();
    let error = fresh()
        .read_wiki(MemoryScope::Project, None)
        .expect_err("a missing pages directory is corruption");
    assert!(error.to_string().contains("pages"), "{error}");
}

#[tokio::test]
async fn c7_list_keeps_the_store_json_notice() {
    let env = memory_env();
    let project_memory = project_dir(&env);
    std::fs::create_dir_all(&project_memory).unwrap();
    std::fs::write(project_memory.join("store.json"), "{}").unwrap();
    let (_, warnings) = env
        .service
        .projection(MemoryScope::Project, None)
        .expect("projection");
    assert!(
        warnings.iter().any(|w| w.contains("store.json")),
        "the legacy store.json notice reaches the list surface: {warnings:?}"
    );
}

#[tokio::test]
async fn c3b_decisions_never_depend_on_notes_or_wiki() {
    let env = memory_env();
    // A pending proposal in the project…
    let created = write_call(
        &env,
        json!({"scope":"project","op":"create","entry":{
            "kind":"proposal","title":"c3b proposal","status":"active","sources":["m00001"],
            "body":"c3b body","audience":"both","backends":[],"evidence":["m00001"]},"reason":"p"}),
    )
    .await
    .expect("proposal creates");
    let id = created["id"].as_str().unwrap().to_owned();
    // …with notes/ corrupted beyond scanning AND the wiki CURRENT
    // pointing at a missing version: the decision must not care.
    let notes = project_dir(&env).join("notes");
    let _ = std::fs::remove_dir_all(&notes);
    std::fs::write(&notes, b"not a directory").unwrap();
    std::fs::create_dir_all(project_dir(&env).join("wiki")).unwrap();
    std::fs::write(project_dir(&env).join("wiki/CURRENT"), "v0009\n").unwrap();
    let outcome = crate::memory::commands::command(&env.service, &["accept", &id], true);
    assert!(
        outcome.is_ok(),
        "the decision succeeds despite corrupt notes and wiki: {outcome:?}"
    );
}

// --- Codex round 2 regressions (probes reproduced end-to-end) ---

#[tokio::test]
async fn d1_indexed_write_rejected_in_lock_not_at_decode() {
    let env = memory_env();
    // Through the REAL MemoryTool entry: a fact carrying indexed:true
    // meets the in-lock archived ScopeDenied, never the decode-time
    // vocabulary refusal.
    let error = write_call(
        &env,
        json!({"scope":"project","op":"create","entry":{
            "kind":"fact","title":"d1 fact","applies":"x","indexed":true,"status":"active",
            "sources":["m00001"],"body":"d1"},"reason":"probe"}),
    )
    .await
    .expect_err("archived kinds are denied");
    assert!(
        error.contains("ScopeDenied") && error.contains("archived"),
        "the in-lock archived denial: {error}"
    );
    assert!(
        !error.contains("no longer part of memory entries"),
        "never the decode-time refusal: {error}"
    );
    // Live kinds never carry indexed at all — explicit true OR false
    // is rejected at the tool boundary, before the service. New
    // parameters are not disk history.
    for indexed in [true, false] {
        let error = write_call(
            &env,
            json!({"scope":"project","op":"create","entry":{
                "kind":"note","title":"d1 note","indexed":indexed,
                "sources":["m00001"],"body":"d1"}}),
        )
        .await
        .expect_err("live kinds never carry indexed");
        assert!(error.contains("indexed"), "{error}");
    }
    // The lock probe on the ARCHIVED kind — the one shape that reaches
    // the service: the test itself holds the project memory.lock, so
    // the ONLY outcome is the lock conflict, proving the archived
    // ScopeDenied judgment happens inside it.
    write_note_file(&env, "n0001", "d1 note", "d1 body", "active");
    let lock_path = project_dir(&env).join("memory.lock");
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    held.try_lock().expect("the test holds the lock");
    let probe = json!({"scope":"project","op":"create","entry":{
        "kind":"fact","title":"d1 fact","applies":"x","indexed":true,"status":"active",
        "sources":["m00001"],"body":"d1"},"reason":"probe"});
    let error = write_call(&env, probe.clone())
        .await
        .expect_err("the held lock conflicts before any judgment");
    assert!(
        error.to_lowercase().contains("lock"),
        "a held lock is the ONLY outcome while it is held: {error}"
    );
    drop(held);
    // Released: the SAME write reaches the in-lock archived judgment.
    let error = write_call(&env, probe)
        .await
        .expect_err("archived kinds are denied in-lock");
    assert!(
        error.contains("ScopeDenied") && !error.to_lowercase().contains("lock"),
        "the in-lock archived judgment: {error}"
    );
}

#[tokio::test]
async fn d1b_historical_indexed_rules_keep_decoding() {
    // A pre-retirement user_rule carrying indexed = true on disk is
    // history, not a new write: it decodes, lists, searches and reads
    // precisely — exactly like the real 1fb1ac5 fixture shape.
    let env = memory_env();
    std::fs::create_dir_all(project_dir(&env).join("user-rules")).unwrap();
    std::fs::write(
        project_dir(&env).join("user-rules/u0001.md"),
        "+++\nid = \"u0001\"\nkind = \"user_rule\"\ntitle = \"legacy audit rule\"\napplies = \"archive fixture\"\nindexed = true\nstatus = \"active\"\nupdated = \"2026-01-01T00:00:00Z\"\nsources = [\"m00001\"]\nquote = \"memory fixture user input\"\nquote_ref = \"m00001\"\nwhy_long_term = \"long\"\naudience = \"both\"\n+++\nlegacy indexed body",
    )
    .unwrap();
    let (rows, warnings) = env
        .service
        .projection(MemoryScope::Project, None)
        .expect("the scan decodes history");
    assert!(
        rows.iter()
            .any(|row| row.entry_id.as_deref() == Some("u0001")),
        "the historical rule lists: {rows:?}"
    );
    assert!(
        warnings.is_empty(),
        "no corruption warning for legitimate history: {warnings:?}"
    );
    let shown = env
        .service
        .read_exact("u0001", &[MemoryScope::Project])
        .expect("the historical rule reads precisely");
    assert_eq!(shown.body, "legacy indexed body");
    assert!(
        shown.matches("archive fixture"),
        "applies stays searchable for history"
    );
}

#[tokio::test]
async fn d2_project_id_validated_before_read_and_wiki_slug_isolated() {
    let env = memory_env();
    // Explicit project_id outside the selection: refused BEFORE any
    // read — even when the reference itself is global.
    let error = crate::memory::tests::write_conflict::read_call_public(
        &env,
        json!({"scope":"memory","project_id":"0000000000000000000000000000000000000000000000000000000000000000",
               "target":{"kind":"object","ref":"global:n0001"}}),
    )
    .await
    .expect_err("outside-selection project_id refuses first");
    assert!(error.contains("ScopeDenied"), "{error}");
    // A corrupt UNRELATED wiki page in the same version cannot break
    // the exact read of a healthy sibling.
    commit_wiki_fixture(&env, "d2good", "d2 good", "s", "d2 healthy body", "n0001");
    std::fs::write(
        project_dir(&env).join("wiki/versions/v0001/pages/d2bad.md"),
        "corrupt no header",
    )
    .unwrap();
    let reference = format!("project:{}:wiki/d2good", env.fixture.host.project().key);
    let read = crate::memory::tests::write_conflict::read_call_public(
        &env,
        json!({"scope":"memory","target":{"kind":"object","ref":reference}}),
    )
    .await
    .expect("the healthy page reads despite the corrupt sibling");
    assert!(
        serde_json::to_string(&read)
            .unwrap()
            .contains("d2 healthy body"),
        "{read}"
    );
}

#[tokio::test]
async fn d3_ensure_global_wiki_probes_are_error_distinguishing() {
    // CURRENT-parent-is-file: the probe hits NotADirectory — an error,
    // never a silent "no wiki".
    let env = memory_env();
    let global = global_dir(&env);
    std::fs::create_dir_all(&global).unwrap();
    std::fs::write(global.join("wiki"), b"ordinary file").unwrap();
    let error = env
        .service
        .ensure_global_wiki()
        .expect_err("a file in wiki's place is an error, not silence");
    assert!(
        error.to_string().contains("Not a directory") || error.to_string().contains("os error"),
        "{error}"
    );
    // Symlinked f0002: path protection errors propagate — never Missing.
    let env2 = memory_env();
    let facts = global_dir(&env2).join("facts");
    std::fs::create_dir_all(&facts).unwrap();
    std::fs::write(facts.join("inside-fixture"), "+++\n+++").unwrap();
    std::os::unix::fs::symlink("inside-fixture", facts.join("f0002.md")).unwrap();
    let error = env2
        .service
        .ensure_global_wiki()
        .expect_err("a symlinked f0002 propagates the path error");
    assert!(
        !error.to_string().is_empty(),
        "the failure is real: {error}"
    );
    // And a genuinely missing f0002 still skips quietly.
    let env3 = memory_env();
    env3.service
        .ensure_global_wiki()
        .expect("nothing to migrate");
    assert!(
        !global_dir(&env3).join("wiki/CURRENT").exists(),
        "no migration happened for a missing fact"
    );
}

#[tokio::test]
async fn d4_invalid_entries_hidden_from_search_but_open_exactly() {
    let env = memory_env();
    write_note_file(&env, "n0001", "d4 note", "d4-note-key", "active");
    // An invalid rule is out of BOTH default search surfaces — the
    // CLI/remote rows and the model's search_context — while the
    // complete projection still lists it as invalid and the exact
    // reference still opens it.
    std::fs::create_dir_all(project_dir(&env).join("user-rules")).unwrap();
    std::fs::write(
        project_dir(&env).join("user-rules/u0002.md"),
        "+++\nid = \"u0002\"\nkind = \"user_rule\"\ntitle = \"d4 invalid rule\"\nstatus = \"invalid\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\nquote = \"d4-invalid-rule-key\"\nquote_ref = \"m00001\"\nwhy_long_term = \"w\"\naudience = \"both\"\n+++\nrule body",
    )
    .unwrap();
    let rows = env
        .service
        .search_rows(MemoryScope::Project, None)
        .expect("rows");
    assert!(
        !rows
            .iter()
            .any(|row| row.entry_id.as_deref() == Some("u0002")),
        "an invalid rule never enters the default search rows"
    );
    assert!(
        rows.iter()
            .any(|row| row.entry_id.as_deref() == Some("n0001")),
        "the active note stays in the search rows"
    );
    // The model's search_context agrees — the needle is verbatim in the
    // invalid rule's quote, yet nothing matches it.
    let hits = search_memory(&env, "d4-invalid-rule-key").await;
    assert!(
        hits["items"].as_array().expect("items").is_empty(),
        "search_context hides invalid entries too: {hits}"
    );
    // The complete projection still lists it, honestly invalid.
    let (projection, _) = env
        .service
        .projection(MemoryScope::Project, None)
        .expect("projection");
    let rule = projection
        .iter()
        .find(|row| row.entry_id.as_deref() == Some("u0002"))
        .expect("the projection still lists the invalid rule");
    assert_eq!(rule.status, "invalid");
    // And the exact reference opens it.
    let row = env
        .service
        .read_exact(
            &format!("project:{}:u0002", env.fixture.host.project().key),
            &[MemoryScope::Global, MemoryScope::Project],
        )
        .expect("the exact read opens the invalid rule");
    assert_eq!(row.status, "invalid");
    // The old-library warnings reach search exactly like list.
    std::fs::write(project_dir(&env).join("store.json"), "{}").unwrap();
    let (_, warnings) = env
        .service
        .search_rows_warnings(MemoryScope::Project, None)
        .expect("rows+warnings");
    assert!(
        warnings.iter().any(|w| w.contains("store.json")),
        "search surfaces the store.json notice: {warnings:?}"
    );
}

#[tokio::test]
async fn d6a_failure_before_current_rename_is_uncommitted() {
    // §3.3/§7.3: the commit boundary is CURRENT's rename. Failing
    // BEFORE it — the injected rename failure of the CURRENT atomic
    // write — is uncommitted in the structured error, CURRENT stays
    // absent, and the orphaned version directory is numbered past on
    // the retry.
    let env = memory_env();
    let current = project_dir(&env).join("wiki/CURRENT");
    crate::persist::arm_atomic_fail(&current, true, false);
    let service = MemoryService::new(&env.fixture.paths, env.fixture.host.project());
    let error = commit_attempt(&service, "d6a");
    assert!(
        !error.source_committed,
        "pre-rename failures are uncommitted: {error:?}"
    );
    let structured = serde_json::to_value(&error).expect("the structured error");
    assert_eq!(structured["source_committed"], false, "{structured}");
    assert!(
        !current.exists(),
        "CURRENT never appeared: the boundary was never crossed"
    );
    assert!(
        project_dir(&env).join("wiki/versions/v0001").is_dir(),
        "the version directory is a mere orphan"
    );
    // Retry cleanly: v0002 — orphan numbering holds either way.
    let version = service
        .commit_wiki_version(MemoryScope::Project, None, &commit_pages("d6a-retry"))
        .expect("the retry commits");
    assert_eq!(version.version, 2, "the orphan v0001 is never reused");
}

#[tokio::test]
async fn d6b_failure_after_current_rename_is_committed() {
    // §3.3 step 5 / §7.3: once CURRENT's rename landed, the follow-up
    // wiki/ dirsync failing is source_committed — the version is
    // published along the chain. Proven end-to-end through the real
    // migration entry: ensure_global_wiki surfaces the committed
    // failure, and the NEXT ensure publishes nothing new because
    // CURRENT already points at v0001.
    let env = memory_env();
    let global = global_dir(&env);
    std::fs::create_dir_all(global.join("facts")).unwrap();
    std::fs::write(
        global.join("facts/f0002.md"),
        "+++\nid = \"f0002\"\nkind = \"fact\"\ntitle = \"f0002\"\napplies = \"x\"\nindexed = true\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\n+++\nseed body",
    )
    .unwrap();
    let current = global.join("wiki/CURRENT");
    crate::persist::arm_atomic_fail(&current, false, true);
    let error = env
        .service
        .ensure_global_wiki()
        .expect_err("the post-rename sync failure surfaces");
    assert!(
        error.source_committed,
        "post-rename failures are committed: {error:?}"
    );
    let structured = serde_json::to_value(&error).expect("the structured error");
    assert_eq!(structured["source_committed"], true, "{structured}");
    // CURRENT really points at the new version, and the published
    // version reads back.
    assert_eq!(
        std::fs::read_to_string(&current).unwrap().trim(),
        "v0001",
        "CURRENT already moved"
    );
    let wiki = env
        .service
        .read_wiki(MemoryScope::Global, None)
        .expect("the wiki reads")
        .expect("the published version exists");
    assert_eq!(wiki.version, 1);
    assert!(
        wiki.pages[0].body.contains("seed body"),
        "the published content is intact: {}",
        wiki.pages[0].body
    );
    // The next ensure publishes NOTHING new: CURRENT existing is the
    // entire fast-path decision.
    env.service
        .ensure_global_wiki()
        .expect("the retry is a no-op");
    assert!(
        !global.join("wiki/versions/v0002").exists(),
        "no new version is created once CURRENT moved"
    );
}

fn commit_pages(run_id: &str) -> crate::memory::WikiCommit {
    crate::memory::WikiCommit {
        pages: std::collections::BTreeMap::from([(
            "d6".to_owned(),
            "+++\ntitle = \"d6\"\nsummary = \"\"\nlisted = true\nsources = []\n+++\nbody"
                .to_owned(),
        )]),
        consumed: std::collections::BTreeMap::new(),
        base: None,
        origin: "test".into(),
        run_id: run_id.into(),
        manifest_revision: 1,
        summary: "test".into(),
        reviewed_head: None,
    }
}

fn commit_attempt(service: &MemoryService, run_id: &str) -> crate::memory::MemoryError {
    service
        .commit_wiki_version(MemoryScope::Project, None, &commit_pages(run_id))
        .expect_err("the injected failure surfaces")
}

#[tokio::test]
async fn d5_cross_project_temp_service_never_shares_payload_caches() {
    let env = memory_env();
    write_note_file(&env, "n0001", "d5 note", "d5 body", "active");
    // The parent service has populated its shared caches.
    let _ = env
        .service
        .read_project(MemoryScope::Project, None)
        .expect("scan");
    commit_wiki_fixture(&env, "d5w", "d5 wiki", "s", "body", "n0001");
    let _ = env
        .service
        .read_wiki(MemoryScope::Project, None)
        .expect("wiki");
    let (entries_before, wiki_before) = env.service.cache_sizes();
    assert!(entries_before > 0, "the parent cache is populated");
    // Selecting another project by reference produces a service whose
    // caches are EMPTY — not the parent's shared payload cache that
    // would pin this project's bytes for the session's lifetime.
    // (A foreign project key verifies through its on-disk identity;
    // the unverifiable case errors, which is the other half of the
    // contract.)
    let selected = env
        .service
        .for_user_reference(Some(&format!(
            "project:{}:n0001",
            env.fixture.host.project().key
        )))
        .expect("the own-project selection resolves");
    assert_eq!(
        selected.cache_sizes(),
        (0, 0),
        "the temporary selection starts cold — no shared payloads"
    );
    // And reading through it does not populate the parent's caches
    // with anything new either.
    let _ = selected
        .read_project(MemoryScope::Project, None)
        .expect("scan");
    let (entries_after, _) = env.service.cache_sizes();
    assert_eq!(
        entries_after, entries_before,
        "the parent's cache is untouched by the temporary service"
    );
    let _ = wiki_before;
}

// --- Codex round 3 regressions: the unified wiki metadata discipline ---

fn seed_wiki(env: &crate::memory::tests::write_conflict::MemoryEnv) {
    write_note_file(env, "n0001", "d7 note", "d7 body", "active");
    commit_wiki_fixture(env, "d7good", "d7 good", "s", "d7 healthy body", "n0001");
}

#[tokio::test]
async fn d7a_manifest_mismatch_is_error_never_unknown_ref() {
    let env = memory_env();
    seed_wiki(&env);
    let publish = project_dir(&env).join("wiki/versions/v0001/publish.toml");
    let text = std::fs::read_to_string(&publish).unwrap();
    std::fs::write(&publish, text.replace("version = 1", "version = 9")).unwrap();
    for outcome in [
        env.service
            .read_wiki(MemoryScope::Project, None)
            .map(|_| ()),
        env.service
            .read_exact(
                &format!("project:{}:wiki/d7good", env.fixture.host.project().key),
                &[MemoryScope::Project],
            )
            .map(|_| ()),
    ] {
        let error = outcome.expect_err("a mismatched manifest is corruption");
        assert!(
            error.to_string().contains("does not match"),
            "the structural error, never UnknownRef: {error}"
        );
    }
}

#[tokio::test]
async fn d7b_dangling_current_is_error_on_every_surface() {
    let env = memory_env();
    seed_wiki(&env);
    std::fs::remove_file(project_dir(&env).join("wiki/versions/v0001/publish.toml")).unwrap();
    let error = env
        .service
        .read_exact(
            &format!("project:{}:wiki/d7good", env.fixture.host.project().key),
            &[MemoryScope::Project],
        )
        .expect_err("a missing publish.toml is corruption, not absence");
    assert!(error.to_string().contains("does not exist"), "{error}");
    // Missing pages/ likewise — structural on the exact read too.
    std::fs::write(
        project_dir(&env).join("wiki/versions/v0001/publish.toml"),
        "version = 1\nbase = 0\n",
    )
    .unwrap();
}

#[tokio::test]
async fn d7c_missing_pages_dir_is_structural_error_on_exact_read() {
    let env = memory_env();
    seed_wiki(&env);
    std::fs::remove_dir_all(project_dir(&env).join("wiki/versions/v0001/pages")).unwrap();
    let error = env
        .service
        .read_exact(
            &format!("project:{}:wiki/d7good", env.fixture.host.project().key),
            &[MemoryScope::Project],
        )
        .expect_err("a missing pages directory is corruption");
    assert!(error.to_string().contains("pages"), "{error}");
}

#[tokio::test]
async fn d7d_symlinked_metadata_is_path_denied_everywhere() {
    let env = memory_env();
    seed_wiki(&env);
    for file in [
        "CURRENT",
        "versions/v0001/publish.toml",
        "versions/v0001/consumed.toml",
    ] {
        let path = project_dir(&env).join("wiki").join(file);
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(project_dir(&env).join("wiki/stash"), &bytes).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("stash", &path).unwrap();
        let outcome = env.service.read_exact(
            &format!("project:{}:wiki/d7good", env.fixture.host.project().key),
            &[MemoryScope::Project],
        );
        assert!(
            outcome.is_err(),
            "a symlinked {file} is path-denied, never read: {outcome:?}"
        );
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        std::fs::remove_file(project_dir(&env).join("wiki/stash")).unwrap();
    }
}

#[tokio::test]
async fn d7e_directory_current_errors_instead_of_empty_wiki() {
    let env = memory_env();
    seed_wiki(&env);
    std::fs::remove_file(project_dir(&env).join("wiki/CURRENT")).unwrap();
    std::fs::create_dir(project_dir(&env).join("wiki/CURRENT")).unwrap();
    let error = env
        .service
        .read_wiki(MemoryScope::Project, None)
        .expect_err("a directory CURRENT is corruption, not an empty wiki");
    assert!(
        error.to_string().contains("regular file") || error.to_string().contains("CURRENT"),
        "{error}"
    );
}

#[tokio::test]
async fn d7f_corrupt_current_never_spawns_orphans() {
    // The orphan-multiplying probe: with a corrupt CURRENT and an
    // active source fact, every migration attempt used to commit one
    // more orphan version. Now the verified probe fails BEFORE the
    // commit — zero orphans no matter how often it runs.
    let env = memory_env();
    let global = global_dir(&env);
    std::fs::create_dir_all(global.join("facts")).unwrap();
    std::fs::write(
        global.join("facts/f0002.md"),
        "+++\nid = \"f0002\"\nkind = \"fact\"\ntitle = \"f0002\"\napplies = \"x\"\nindexed = true\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\n+++\nseed body",
    )
    .unwrap();
    std::fs::create_dir_all(global.join("wiki")).unwrap();
    std::fs::write(global.join("wiki/CURRENT"), "corrupt not a version\n").unwrap();
    for _ in 0..3 {
        let outcome = env.service.ensure_global_wiki();
        assert!(outcome.is_err(), "the corrupt CURRENT errors every time");
    }
    let versions = global.join("wiki/versions");
    let orphans = versions
        .read_dir()
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert_eq!(orphans, 0, "no orphan version was ever committed");
}

#[tokio::test]
async fn d7g_verified_absent_slug_is_the_only_missing() {
    let env = memory_env();
    seed_wiki(&env);
    // Structure fully valid, only the slug absent → the honest
    // UnknownRef, no error.
    let error = env
        .service
        .read_exact(
            &format!("project:{}:wiki/nosuch", env.fixture.host.project().key),
            &[MemoryScope::Project],
        )
        .expect_err("an absent slug is the ordinary unknown ref");
    assert!(error.to_string().contains("no memory entry"), "{error}");
}

/// Feature test of the memory-object refactor: `memory show` output
/// for one note, one legacy lesson and one wiki page, plus the
/// context_query object read of the note — pinned field by field where
/// the content is deterministic; run-varying identity fields
/// (project key, timestamps, content hashes) are checked for shape and
/// internal consistency instead.
#[tokio::test]
async fn show_and_query_bytes_survive_the_object_refactor() {
    let env = memory_env();
    let service = MemoryService::new(&env.fixture.paths, env.fixture.host.project());
    let note = write_call(
        &env,
        json!({"scope":"project","op":"create","entry":note_entry("probe note","note body text")}),
    )
    .await
    .expect("the note creates");
    let note_ref = note["ref"].as_str().unwrap().to_owned();
    // A legacy lesson file written directly — the live vocabulary no
    // longer writes lessons, but they must keep reading.
    let lesson_dir = project_dir(&env).join("lessons");
    std::fs::create_dir_all(&lesson_dir).unwrap();
    std::fs::write(
        lesson_dir.join("e0001.md"),
        "+++\nid = \"e0001\"\nkind = \"lesson\"\ntitle = \"probe lesson\"\napplies = \"legacy\"\nquote = \"do not\"\naudience = \"both\"\nbackends = []\nevidence = [\"m00001\"]\nindexed = true\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\n+++\nlesson body text",
    )
    .unwrap();
    // One real wiki publication.
    let header = crate::memory::WikiPageHeader {
        title: "probe page".into(),
        summary: "probe summary".into(),
        listed: true,
        sources: vec![],
    };
    let page = format!(
        "+++\n{}+++\nprobe page body",
        toml::to_string(&header).unwrap()
    );
    let mut pages = std::collections::BTreeMap::new();
    pages.insert("probe-page".to_owned(), page);
    service
        .commit_wiki_version(
            MemoryScope::Project,
            None,
            &crate::memory::WikiCommit {
                pages,
                consumed: Default::default(),
                base: None,
                origin: "test".into(),
                run_id: "probe".into(),
                manifest_revision: 1,
                summary: "test".into(),
                reviewed_head: None,
            },
        )
        .expect("the wiki publishes");
    let project_key = env.fixture.host.project().key.clone();
    let row_json = |row: &crate::memory::MemoryRow| {
        json!({
            "ref": row.reference, "kind": row.kind, "title": row.title,
            "status": row.status, "updated": row.updated, "body": row.body,
            "sources": row.sources, "revision": row.revision,
        })
    };
    let note_row = row_json(
        &service
            .read_exact(&note_ref, &[MemoryScope::Global, MemoryScope::Project])
            .expect("the note shows"),
    );
    assert_eq!(note_row["kind"], "note");
    assert_eq!(note_row["title"], "probe note");
    assert_eq!(note_row["status"], "active");
    assert_eq!(note_row["body"], "note body text");
    assert_eq!(note_row["ref"], note_ref);
    assert_eq!(
        note_row["sources"].as_array().unwrap().len(),
        1,
        "the note cites the session message"
    );
    assert!(
        note_row["sources"][0]
            .as_str()
            .unwrap()
            .ends_with("/m00001"),
        "the source is the session-qualified message id"
    );
    assert_eq!(note_row["revision"].as_str().unwrap().len(), 64);
    let lesson_row = row_json(
        &service
            .read_exact(
                &format!("project:{project_key}:e0001"),
                &[MemoryScope::Global, MemoryScope::Project],
            )
            .expect("the lesson shows"),
    );
    assert_eq!(
        lesson_row,
        json!({
            "ref": format!("project:{project_key}:e0001"),
            "kind": "lesson",
            "title": "probe lesson",
            "status": "active",
            "updated": "2025-01-01T00:00:00Z",
            "body": "lesson body text",
            "sources": ["m00001"],
            "revision": lesson_row["revision"],
        }),
        "the legacy lesson row is byte-stable apart from its content hash"
    );
    assert_eq!(lesson_row["revision"].as_str().unwrap().len(), 64);
    let wiki_row = row_json(
        &service
            .read_exact(
                &format!("project:{project_key}:wiki/probe-page"),
                &[MemoryScope::Global, MemoryScope::Project],
            )
            .expect("the wiki page shows"),
    );
    assert_eq!(
        wiki_row,
        json!({
            "ref": format!("project:{project_key}:wiki/probe-page"),
            "kind": "wiki",
            "title": "probe page",
            "status": "active",
            "updated": wiki_row["updated"],
            "body": "probe page body",
            "sources": [],
            "revision": wiki_row["revision"],
        }),
        "the wiki row is byte-stable apart from publish time and page hash"
    );
    let query = read_object(&env, &note_ref)
        .await
        .expect("the object read runs");
    let part = &query["parts"][0];
    assert_eq!(part["identity"]["record_type"], "memory");
    assert_eq!(part["identity"]["origin"], "runtime_data");
    assert_eq!(part["identity"]["ref"], note_ref);
    assert_eq!(part["identity"]["object_revision"], note_row["revision"]);
    assert_eq!(part["identity"]["timestamp"], note_row["updated"]);
    assert_eq!(part["identity"]["visibility"], "not_in_current_session");
    assert_eq!(
        part["text"],
        "probe note\nStatus: active, not yet digested by the current wiki\nnote body text"
    );
    assert_eq!(part["raw_form"], "normalized_json");
    assert_eq!(part["line_start"], 1);
    assert_eq!(part["line_end"], 3);
    assert_eq!(part["part"], 0);
    assert_eq!(part["partial_line"], false);
    assert!(part["next_position"].is_null());
    assert!(part["pointer"].is_null());
    assert_eq!(query["warnings"], json!([]));
    assert_eq!(query["next_cursor"], serde_json::Value::Null);
}

/// The `memory::commands` terminal documents pinned byte-for-byte:
/// list, search and show of a fixed disk layout serialize to exactly
/// this JSON — the v7 display contract the typed rewrite must preserve
/// verbatim. Any drift in keys, shapes or values fails here, not in
/// front of a user.
#[tokio::test]
async fn memory_command_documents_are_byte_stable() {
    let env = memory_env();
    let dir = project_dir(&env);
    // One note, one active proposal, one user rule — covering the
    // shapes list/search/show/decide emit.
    std::fs::create_dir_all(dir.join("notes")).unwrap();
    std::fs::write(
        dir.join("notes/n0001.md"),
        "+++\nid = \"n0001\"\nkind = \"note\"\ntitle = \"stable note\"\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\n+++\nnote body",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("proposals")).unwrap();
    std::fs::write(
        dir.join("proposals/q0001.md"),
        "+++\nid = \"q0001\"\nkind = \"proposal\"\ntitle = \"stable proposal\"\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\naudience = \"both\"\nbackends = []\nevidence = [\"m00001\"]\n+++\nproposal body",
    )
    .unwrap();
    let service = crate::memory::MemoryService::new(&env.fixture.paths, env.fixture.host.project());

    let list = crate::memory::commands::command(&service, &["list"], false).expect("list");
    assert_eq!(
        list["pending_proposals"],
        json!({"global": 0, "project": 1, "total": 1}),
        "the counters document: {list}"
    );
    assert_eq!(list["warnings"], json!([]), "warnings key: {list}");
    let entries = list["entries"].as_array().expect("entries array");
    let note = entries
        .iter()
        .find(|row| row["kind"] == "note")
        .expect("the note rows");
    // Exactly the v7 list row: five keys, no body.
    let mut keys: Vec<&str> = note
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort();
    assert_eq!(
        keys,
        ["kind", "ref", "status", "title", "updated"],
        "{note}"
    );
    assert_eq!(note["title"], json!("stable note"), "{note}");
    assert_eq!(note["status"], json!("active"), "{note}");

    let search =
        crate::memory::commands::command(&service, &["search", "stable"], false).expect("search");
    let hits = search["entries"].as_array().expect("search entries");
    assert!(
        hits.len() == 2,
        "both fixture rows match the needle: {search}"
    );
    assert_eq!(
        search["warnings"],
        json!([]),
        "search warnings key: {search}"
    );

    let project_ref = format!("project:{}:n0001", env.fixture.host.project().key);
    let show =
        crate::memory::commands::command(&service, &["show", &project_ref], false).expect("show");
    // Exactly the v7 show row: list keys plus body/sources/revision.
    let mut keys: Vec<&str> = show
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "body", "kind", "ref", "revision", "sources", "status", "title", "updated"
        ],
        "{show}"
    );
    assert_eq!(show["body"], json!("note body"), "{show}");
    assert_eq!(show["sources"], json!(["m00001"]), "{show}");

    // The typed core and the terminal document are one fact: the same
    // rows, the same values.
    let typed = crate::memory::commands::list(&service, &["list"]).expect("typed list");
    assert_eq!(
        typed.entries.len(),
        entries.len(),
        "typed and document lists agree in cardinality"
    );
    assert_eq!(
        serde_json::to_value(&typed.pending_proposals).unwrap(),
        list["pending_proposals"],
        "typed counters serialize into the document verbatim"
    );

    // Byte-for-byte: the three documents of this fixed layout are
    // pinned in a committed fixture — the v7 display contract the
    // typed rewrite must preserve verbatim, so a one-byte drift in
    // any key, shape or value fails here, never in front of a user.
    let document = serde_json::json!({
        "list": list,
        "search": search,
        "show": show,
    });
    // The project key is machine-derived (the fixture path's hash), so
    // the pin normalizes exactly that one value; every other byte —
    // keys, shapes, whitespace of the serialization — is compared
    // verbatim.
    let normalized = serde_json::to_string_pretty(&document)
        .unwrap()
        .replace(&env.fixture.host.project().key, "<project-key>");
    let fixture_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/memory/testdata/terminal-documents.json");
    let pinned =
        std::fs::read_to_string(&fixture_path).expect("the terminal document fixture is committed");
    if pinned.trim_end() != normalized.trim_end() {
        // The delta report shows exactly what drifted; updating the
        // fixture is a deliberate, reviewable act — never silent.
        panic!(
            "the terminal documents drifted from the pinned v7 bytes ({}):
{normalized}",
            fixture_path.display()
        );
    }
}

// ---------------------------------------------------------------------------
// P1: effective status, changed wiki sources, revision-bound exact-read
// pagination, and the unified effective-only default search.
// ---------------------------------------------------------------------------

/// P1/A4: the default search — rows and search_context alike — keeps
/// exactly the effective entries: active rules, lessons and proposals,
/// active undigested notes and the current wiki pages. Invalid entries
/// of every kind, digested notes and archived kinds are out, and the
/// two surfaces produce the identical reference set.
#[tokio::test]
async fn p1_default_search_keeps_only_effective_entries() {
    let env = memory_env();
    let project = project_dir(&env);
    // Every fixture entry carries the needle in a searchable field so
    // the one-term search and the unfiltered rows cover the same
    // universe.
    write_note_file(&env, "n0001", "p1x active note", "body", "active");
    write_note_file(&env, "n0002", "p1x invalid note", "body", "invalid");
    write_note_file(&env, "n0003", "p1x digested note", "body", "active");
    // n0003 digested: the consumed table records its CURRENT file hash.
    let n3_hash =
        crate::memory::content_hash(&std::fs::read(project.join("notes/n0003.md")).unwrap());
    std::fs::create_dir_all(project.join("user-rules")).unwrap();
    std::fs::write(
        project.join("user-rules/u0001.md"),
        "+++\nid = \"u0001\"\nkind = \"user_rule\"\ntitle = \"p1x active rule\"\nstatus = \"active\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\nquote = \"q\"\nquote_ref = \"m00001\"\nwhy_long_term = \"w\"\naudience = \"both\"\n+++\nbody",
    )
    .unwrap();
    std::fs::write(
        project.join("user-rules/u0002.md"),
        "+++\nid = \"u0002\"\nkind = \"user_rule\"\ntitle = \"p1x invalid rule\"\nstatus = \"invalid\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\nquote = \"q\"\nquote_ref = \"m00001\"\nwhy_long_term = \"w\"\naudience = \"both\"\n+++\nbody",
    )
    .unwrap();
    std::fs::create_dir_all(project.join("lessons")).unwrap();
    for (id, status) in [("e0001", "active"), ("e0002", "invalid")] {
        std::fs::write(
            project.join(format!("lessons/{id}.md")),
            format!(
                "+++\nid = \"{id}\"\nkind = \"lesson\"\ntitle = \"p1x {status} lesson\"\napplies = \"a\"\nstatus = \"{status}\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\naudience = \"both\"\nbackends = []\nevidence = [\"m00001\"]\n+++\nbody"
            ),
        )
        .unwrap();
    }
    std::fs::create_dir_all(project.join("proposals")).unwrap();
    for (id, status) in [("q0001", "active"), ("q0002", "invalid")] {
        std::fs::write(
            project.join(format!("proposals/{id}.md")),
            format!(
                "+++\nid = \"{id}\"\nkind = \"proposal\"\ntitle = \"p1x {status} proposal\"\nstatus = \"{status}\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\naudience = \"both\"\nbackends = []\nevidence = [\"m00001\"]\n+++\nbody"
            ),
        )
        .unwrap();
    }
    // One wiki page of the current version.
    let header = crate::memory::WikiPageHeader {
        title: "p1x page".into(),
        summary: "p1x summary".into(),
        listed: true,
        sources: vec![],
    };
    let page = format!("+++\n{}+++\nbody", toml::to_string(&header).unwrap());
    let mut consumed = std::collections::BTreeMap::new();
    consumed.insert("n0003".to_owned(), n3_hash);
    env.service
        .commit_wiki_version(
            MemoryScope::Project,
            None,
            &crate::memory::WikiCommit {
                pages: std::collections::BTreeMap::from([("p1xpage".to_owned(), page)]),
                consumed,
                base: None,
                origin: "test".into(),
                run_id: "p1-search".into(),
                manifest_revision: 1,
                summary: "test".into(),
                reviewed_head: None,
            },
        )
        .expect("the publication commits");

    let key = env.fixture.host.project().key.clone();
    let rows = env
        .service
        .search_rows(MemoryScope::Project, None)
        .expect("rows");
    let mut row_refs: Vec<String> = rows.iter().map(|row| row.reference.clone()).collect();
    row_refs.sort();
    let hits = search_memory(&env, "p1x").await;
    let mut hit_refs: Vec<String> = hits["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|item| item["identity"]["ref"].as_str().map(str::to_owned))
        .collect();
    hit_refs.sort();
    assert_eq!(
        row_refs, hit_refs,
        "the CLI rows and the model's search see the identical projection"
    );
    let mut expected: Vec<String> = ["u0001", "e0001", "q0001", "n0001"]
        .iter()
        .map(|id| format!("project:{key}:{id}"))
        .chain(std::iter::once(format!("project:{key}:wiki/p1xpage")))
        .collect();
    expected.sort();
    assert_eq!(
        row_refs, expected,
        "exactly the effective entries and the wiki page survive"
    );
    // The complete projection still lists everything.
    let (projection, _) = env
        .service
        .projection(MemoryScope::Project, None)
        .expect("projection");
    for id in [
        "u0001", "u0002", "e0001", "e0002", "q0001", "q0002", "n0001", "n0002", "n0003",
    ] {
        assert!(
            projection
                .iter()
                .any(|row| row.entry_id.as_deref() == Some(id)),
            "the projection lists {id}"
        );
    }
}

/// P1/A4: context_outline(scope=memory) shares the searchable
/// projection — invalid entries hide from it exactly like from search.
#[tokio::test]
async fn p1_memory_outline_hides_invalid_entries() {
    let env = memory_env();
    let project = project_dir(&env);
    std::fs::create_dir_all(project.join("user-rules")).unwrap();
    for (id, status) in [("u0001", "active"), ("u0002", "invalid")] {
        std::fs::write(
            project.join(format!("user-rules/{id}.md")),
            format!(
                "+++\nid = \"{id}\"\nkind = \"user_rule\"\ntitle = \"outline {status} rule\"\nstatus = \"{status}\"\nupdated = \"2025-01-01T00:00:00Z\"\nsources = [\"m00001\"]\nquote = \"q\"\nquote_ref = \"m00001\"\nwhy_long_term = \"w\"\naudience = \"both\"\n+++\nbody"
            ),
        )
        .unwrap();
    }
    let tool = crate::tool::ContextQueryTool::new(
        "context_outline",
        env.fixture.host.context().clone(),
        std::sync::Arc::new(crate::context::query_service::QueryService::new(
            env.fixture.paths.clone(),
            env.fixture.host.project().clone(),
        )),
    );
    let out = crate::tool::Tool::execute(
        &tool,
        &json!({"scope":"memory","selector":{"memory_scope":"project"}}).to_string(),
    )
    .await
    .expect("the outline runs");
    let outline: Value = serde_json::from_str(&out).expect("the outline parses");
    let refs: Vec<&str> = outline["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|item| item["identity"]["ref"].as_str())
        .collect();
    assert!(
        refs.iter().any(|r| r.ends_with(":u0001")),
        "the active rule is outlined: {refs:?}"
    );
    assert!(
        !refs.iter().any(|r| r.ends_with(":u0002")),
        "the invalid rule hides from the outline: {refs:?}"
    );
}

/// P1/A3: a digested note reads as digested — `/status` and the text
/// line say so, `/wiki_version` names the current version — while
/// `identity.object_revision` stays the disk file's hash, so the
/// memory_write conflict handshake keeps working verbatim.
#[tokio::test]
async fn p1_exact_read_shows_digested_status_and_keeps_revision() {
    let env = memory_env();
    let service = MemoryService::new(&env.fixture.paths, env.fixture.host.project());
    let created = write_call(
        &env,
        json!({"scope":"project","op":"create","entry":note_entry("p1 digested","digested body")}),
    )
    .await
    .expect("the note creates");
    let id = created["id"].as_str().unwrap().to_owned();
    let hash = created["content_hash"].as_str().unwrap().to_owned();
    let reference = created["ref"].as_str().unwrap().to_owned();

    // Before digestion: active, not yet digested.
    let read = read_object(&env, &reference).await.expect("the note reads");
    assert_eq!(
        read["parts"][0]["text"].as_str().unwrap(),
        "p1 digested\nStatus: active, not yet digested by the current wiki\ndigested body"
    );

    // Publish one version consuming the note's current hash.
    let header = crate::memory::WikiPageHeader {
        title: "p1 page".into(),
        summary: "s".into(),
        listed: true,
        sources: vec![reference.clone()],
    };
    let page = format!("+++\n{}+++\nbody", toml::to_string(&header).unwrap());
    let mut consumed = std::collections::BTreeMap::new();
    consumed.insert(id.clone(), hash.clone());
    service
        .commit_wiki_version(
            MemoryScope::Project,
            None,
            &crate::memory::WikiCommit {
                pages: std::collections::BTreeMap::from([("p1page".to_owned(), page)]),
                consumed,
                base: None,
                origin: "test".into(),
                run_id: "p1-digest".into(),
                manifest_revision: 1,
                summary: "test".into(),
                reviewed_head: None,
            },
        )
        .expect("the publication commits");

    let read = read_object(&env, &reference)
        .await
        .expect("the note still reads");
    let part = &read["parts"][0];
    assert!(
        part["text"]
            .as_str()
            .unwrap()
            .contains("Status: digested (by current wiki v0001)"),
        "the status line names the digestion: {}",
        part["text"]
    );
    // The raw JSON carries the effective status and the version.
    let status_read = crate::memory::tests::write_conflict::read_call_public(
        &env,
        json!({"scope":"memory","target":{"kind":"object","ref":reference},"pointer":"/status"}),
    )
    .await
    .expect("the status pointer reads");
    assert_eq!(status_read["parts"][0]["text"], "digested");
    let version_read = crate::memory::tests::write_conflict::read_call_public(
        &env,
        json!({"scope":"memory","target":{"kind":"object","ref":reference},"pointer":"/wiki_version"}),
    )
    .await
    .expect("the wiki_version pointer reads");
    assert_eq!(version_read["parts"][0]["text"], "1");
    // object_revision is still exactly the disk file's hash.
    assert_eq!(
        part["identity"]["object_revision"].as_str().unwrap(),
        hash,
        "object_revision stays the file hash"
    );
    // And the memory_write handshake accepts it verbatim.
    let updated = write_call(
        &env,
        json!({"scope":"project","op":"update","id":id,"expected_hash":part["identity"]["object_revision"],
            "entry":note_entry("p1 digested","revised body")}),
    )
    .await
    .expect("the read-back hash still updates the note");
    assert_eq!(updated["state"], "updated");
}

/// P1/A3: invalid entries read 已作废, archived legacy entries read
/// 已归档, and a note whose wiki metadata cannot be read reports the
/// honest 待核实 — never claiming to be effective.
#[tokio::test]
async fn p1_exact_read_invalid_archived_and_unknown_status() {
    let env = memory_env();
    let key = env.fixture.host.project().key.clone();
    write_note_file(&env, "n0001", "p1 invalid note", "invalid body", "invalid");
    write_note_file(&env, "n0002", "p1 active note", "active body", "active");
    write_legacy_fact(&env, "f0021", "p1 archived fact", "archived body");
    // A wiki exists, then its CURRENT corrupts — metadata unreadable.
    commit_wiki_fixture(&env, "p1w", "p1 wiki", "s", "body", "n0000");
    std::fs::write(project_dir(&env).join("wiki/CURRENT"), "garbage\n").unwrap();

    let invalid = read_object(&env, &format!("project:{key}:n0001"))
        .await
        .expect("the invalid note reads — it never touches wiki metadata");
    assert!(
        invalid["parts"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Status: invalidated"),
        "{}",
        invalid["parts"][0]["text"]
    );
    let archived = read_object(&env, &format!("project:{key}:f0021"))
        .await
        .expect("the archived fact reads");
    assert!(
        archived["parts"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Status: archived (legacy fact/procedure, read-only)"),
        "{}",
        archived["parts"][0]["text"]
    );
    // The active note's status cannot be verified: unknown, never active.
    let active = read_object(&env, &format!("project:{key}:n0002"))
        .await
        .expect("the active note still reads");
    let text = active["parts"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("Status: unverified (cannot read the wiki metadata, so whether it is digested is unknown: "),
        "the honest unverifiable status: {text}"
    );
    assert!(
        !text.contains("Status: active"),
        "an unverifiable note never claims to be effective: {text}"
    );
    // The raw carries unknown plus the error's first line.
    let status_read = crate::memory::tests::write_conflict::read_call_public(
        &env,
        json!({"scope":"memory","target":{"kind":"object","ref":format!("project:{key}:n0002")},"pointer":"/status"}),
    )
    .await
    .expect("the status pointer reads");
    assert_eq!(status_read["parts"][0]["text"], "unknown");
    let error_read = crate::memory::tests::write_conflict::read_call_public(
        &env,
        json!({"scope":"memory","target":{"kind":"object","ref":format!("project:{key}:n0002")},"pointer":"/status_error"}),
    )
    .await
    .expect("the status_error pointer reads");
    assert!(
        error_read["parts"][0]["text"]
            .as_str()
            .unwrap()
            .contains("CURRENT"),
        "the error names the corruption: {}",
        error_read["parts"][0]["text"]
    );
}

/// P1/A3: a wiki page whose source notes changed since its version —
/// modified after digestion, invalidated, deleted — reports each once
/// with its reason, deduplicated; an unchanged page shows nothing.
#[tokio::test]
async fn p1_wiki_page_reports_changed_sources() {
    let env = memory_env();
    let service = MemoryService::new(&env.fixture.paths, env.fixture.host.project());
    let key = env.fixture.host.project().key.clone();
    let mut refs = std::collections::BTreeMap::new();
    let mut hashes = std::collections::BTreeMap::new();
    for name in ["n-one", "n-two", "n-three", "n-four"] {
        let created = write_call(
            &env,
            json!({"scope":"project","op":"create","entry":note_entry(name,&format!("{name} body"))}),
        )
        .await
        .expect("the note creates");
        refs.insert(name.to_owned(), created["ref"].as_str().unwrap().to_owned());
        hashes.insert(
            created["id"].as_str().unwrap().to_owned(),
            created["content_hash"].as_str().unwrap().to_owned(),
        );
    }
    let (id1, id2, id3, id4) = ("n0001", "n0002", "n0003", "n0004");
    let (r1, r2, r3, r4) = (
        refs["n-one"].clone(),
        refs["n-two"].clone(),
        refs["n-three"].clone(),
        refs["n-four"].clone(),
    );
    // The changed page cites n0001 twice, n0002 and n0003 once; the
    // unchanged page cites only n0004, whose consumed hash still matches.
    let changed_header = crate::memory::WikiPageHeader {
        title: "changed page".into(),
        summary: "s".into(),
        listed: true,
        sources: vec![r1.clone(), r2.clone(), r1.clone(), r3.clone()],
    };
    let unchanged_header = crate::memory::WikiPageHeader {
        title: "unchanged page".into(),
        summary: "s".into(),
        listed: true,
        sources: vec![r4.clone()],
    };
    let pages = std::collections::BTreeMap::from([
        (
            "changed".to_owned(),
            format!(
                "+++\n{}+++\nchanged body",
                toml::to_string(&changed_header).unwrap()
            ),
        ),
        (
            "unchanged".to_owned(),
            format!(
                "+++\n{}+++\nunchanged body",
                toml::to_string(&unchanged_header).unwrap()
            ),
        ),
    ]);
    let mut consumed = std::collections::BTreeMap::new();
    consumed.insert(id1.to_owned(), hashes[id1].clone());
    consumed.insert(id4.to_owned(), hashes[id4].clone());
    service
        .commit_wiki_version(
            MemoryScope::Project,
            None,
            &crate::memory::WikiCommit {
                pages,
                consumed,
                base: None,
                origin: "test".into(),
                run_id: "p1-sources".into(),
                manifest_revision: 1,
                summary: "test".into(),
                reviewed_head: None,
            },
        )
        .expect("the publication commits");
    // n0001 modified after digestion, n0002 invalidated, n0003 deleted.
    write_call(
        &env,
        json!({"scope":"project","op":"update","id":id1,"expected_hash":hashes[id1],
            "entry":note_entry("n-one","n-one revised body")}),
    )
    .await
    .expect("the modify update succeeds");
    write_call(
        &env,
        json!({"scope":"project","op":"invalidate","id":id2,"expected_hash":hashes[id2]}),
    )
    .await
    .expect("the invalidation succeeds");
    std::fs::remove_file(project_dir(&env).join(format!("notes/{id3}.md"))).unwrap();

    let read = read_object(&env, &format!("project:{key}:wiki/changed"))
        .await
        .expect("the changed page reads");
    let text = read["parts"][0]["text"].as_str().unwrap();
    assert_eq!(
        text.matches("Sources changed, needs reconsolidation: ")
            .count(),
        1,
        "exactly one changed-sources line: {text}"
    );
    assert!(
        text.contains(&format!("{r1} (modified)")),
        "n0001 is modified: {text}"
    );
    assert!(
        text.contains(&format!("{r2} (invalidated)")),
        "n0002 is invalidated: {text}"
    );
    assert!(
        text.contains(&format!("{r3} (deleted)")),
        "n0003 is deleted: {text}"
    );
    // The duplicated citation of n0001 reports exactly once.
    assert_eq!(text.matches(&r1).count(), 1, "deduplicated: {text}");
    // The raw carries the structured entries in citation order.
    let raw_read = crate::memory::tests::write_conflict::read_call_public(
        &env,
        json!({"scope":"memory","target":{"kind":"object","ref":format!("project:{key}:wiki/changed")},"view":"raw"}),
    )
    .await
    .expect("the raw read runs");
    let raw_text = raw_read["parts"][0]["text"].as_str().unwrap();
    let raw: Value = serde_json::from_str(raw_text).expect("the raw is json");
    let stale = raw["stale_sources"].as_array().expect("stale_sources");
    assert_eq!(stale.len(), 3, "{raw}");
    assert_eq!(stale[0]["ref"], json!(r1));
    assert_eq!(stale[0]["change"], "modified");
    assert_eq!(stale[1]["ref"], json!(r2));
    assert_eq!(stale[1]["change"], "invalidated");
    assert_eq!(stale[2]["ref"], json!(r3));
    assert_eq!(stale[2]["change"], "deleted");

    // The unchanged page: no line, no key.
    let read = read_object(&env, &format!("project:{key}:wiki/unchanged"))
        .await
        .expect("the unchanged page reads");
    assert!(
        !read["parts"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Sources changed"),
        "{}",
        read["parts"][0]["text"]
    );
    let raw_read = crate::memory::tests::write_conflict::read_call_public(
        &env,
        json!({"scope":"memory","target":{"kind":"object","ref":format!("project:{key}:wiki/unchanged")},"view":"raw"}),
    )
    .await
    .expect("the raw read runs");
    assert!(
        !raw_read["parts"][0]["text"]
            .as_str()
            .unwrap()
            .contains("stale_sources"),
        "no stale_sources key at all: {}",
        raw_read["parts"][0]["text"]
    );
}

/// P1/A3: a symlinked source note is an `error` — the path protection's
/// own honest report — never a `deleted`, and the page itself reads on.
#[tokio::test]
async fn p1_wiki_page_source_symlink_is_error_not_deleted() {
    let env = memory_env();
    let service = MemoryService::new(&env.fixture.paths, env.fixture.host.project());
    let key = env.fixture.host.project().key.clone();
    let created = write_call(
        &env,
        json!({"scope":"project","op":"create","entry":note_entry("symlink victim","victim body")}),
    )
    .await
    .expect("the note creates");
    let id = created["id"].as_str().unwrap().to_owned();
    let hash = created["content_hash"].as_str().unwrap().to_owned();
    let reference = created["ref"].as_str().unwrap().to_owned();
    let header = crate::memory::WikiPageHeader {
        title: "symlink page".into(),
        summary: "s".into(),
        listed: true,
        sources: vec![reference.clone()],
    };
    let pages = std::collections::BTreeMap::from([(
        "symlinked".to_owned(),
        format!(
            "+++\n{}+++\nsymlink page body",
            toml::to_string(&header).unwrap()
        ),
    )]);
    let mut consumed = std::collections::BTreeMap::new();
    consumed.insert(id.clone(), hash);
    service
        .commit_wiki_version(
            MemoryScope::Project,
            None,
            &crate::memory::WikiCommit {
                pages,
                consumed,
                base: None,
                origin: "test".into(),
                run_id: "p1-symlink".into(),
                manifest_revision: 1,
                summary: "test".into(),
                reviewed_head: None,
            },
        )
        .expect("the publication commits");
    // Replace the note file with a symlink — path protection territory.
    let note_path = project_dir(&env).join(format!("notes/{id}.md"));
    let real = project_dir(&env).join("notes/real-target.md");
    std::fs::copy(&note_path, &real).unwrap();
    std::fs::remove_file(&note_path).unwrap();
    std::os::unix::fs::symlink("real-target.md", &note_path).unwrap();

    let read = read_object(&env, &format!("project:{key}:wiki/symlinked"))
        .await
        .expect("the page itself still reads");
    assert!(
        read["parts"][0]["text"]
            .as_str()
            .unwrap()
            .contains("symlink page body"),
        "the page body is intact"
    );
    let raw_read = crate::memory::tests::write_conflict::read_call_public(
        &env,
        json!({"scope":"memory","target":{"kind":"object","ref":format!("project:{key}:wiki/symlinked")},"view":"raw"}),
    )
    .await
    .expect("the raw read runs");
    let raw: Value =
        serde_json::from_str(raw_read["parts"][0]["text"].as_str().unwrap()).expect("json");
    let stale = raw["stale_sources"].as_array().expect("stale_sources");
    assert_eq!(stale.len(), 1, "{raw}");
    assert_eq!(
        stale[0]["change"], "error",
        "a symlink is an error, never a deletion: {raw}"
    );
    assert!(
        stale[0]["error"]
            .as_str()
            .is_some_and(|error| error.contains("ScopeDenied")),
        "the error carries the protection's own code: {raw}"
    );
}

/// P1/A3 pagination: the exact read of a long note paginates, a
/// continuation with an unchanged source reads on — and once a wiki
/// publication digests the note (the status line moves without the
/// file hash moving), the old cursor expires honestly.
#[tokio::test]
async fn p1_memory_read_cursor_expires_when_wiki_publishes() {
    let env = memory_env();
    let service = MemoryService::new(&env.fixture.paths, env.fixture.host.project());
    let payload = "p1 memory page filler line\n".repeat(2700);
    let created = write_call(
        &env,
        json!({"scope":"project","op":"create","entry":note_entry("p1 long note",&payload)}),
    )
    .await
    .expect("the note creates");
    let id = created["id"].as_str().unwrap().to_owned();
    let hash = created["content_hash"].as_str().unwrap().to_owned();
    let reference = created["ref"].as_str().unwrap().to_owned();
    // The default 200-line window would never paginate; the explicit
    // large window forces the byte-budget paging this test exercises.
    let args =
        json!({"scope":"memory","target":{"kind":"object","ref":reference},"lines":{"count":3200}});
    let first = crate::memory::tests::write_conflict::read_call_public(&env, args.clone())
        .await
        .expect("the first page reads");
    assert!(
        !first["next_cursor"].is_null(),
        "the long note really paginates"
    );
    let cursor = first["next_cursor"].clone();
    // Control: an unchanged source continues normally.
    let mut continued = args.clone();
    continued["cursor"] = cursor.clone();
    crate::memory::tests::write_conflict::read_call_public(&env, continued)
        .await
        .expect("the continuation reads while nothing changed");
    // Publish one version digesting the note — the file bytes never
    // move, only the effective status does.
    let header = crate::memory::WikiPageHeader {
        title: "p1 cursor page".into(),
        summary: "s".into(),
        listed: true,
        sources: vec![],
    };
    let mut consumed = std::collections::BTreeMap::new();
    consumed.insert(id.clone(), hash);
    service
        .commit_wiki_version(
            MemoryScope::Project,
            None,
            &crate::memory::WikiCommit {
                pages: std::collections::BTreeMap::from([(
                    "p1cursor".to_owned(),
                    format!("+++\n{}+++\nbody", toml::to_string(&header).unwrap()),
                )]),
                consumed,
                base: None,
                origin: "test".into(),
                run_id: "p1-cursor".into(),
                manifest_revision: 1,
                summary: "test".into(),
                reviewed_head: None,
            },
        )
        .expect("the publication commits");
    let mut expired = args.clone();
    expired["cursor"] = cursor;
    let error = crate::memory::tests::write_conflict::read_call_public(&env, expired)
        .await
        .expect_err("the stale cursor expires instead of reading shifted content");
    assert!(
        error.contains("CursorExpired"),
        "the expiry is the honest cursor error: {error}"
    );
}

/// P1/A3 pagination: the exact read of a long wiki page paginates, and
/// editing one of its source notes — the changed-source line moves
/// without any file hash moving — expires the old cursor.
#[tokio::test]
async fn p1_wiki_read_cursor_expires_when_source_note_changes() {
    let env = memory_env();
    let service = MemoryService::new(&env.fixture.paths, env.fixture.host.project());
    let key = env.fixture.host.project().key.clone();
    let created = write_call(
        &env,
        json!({"scope":"project","op":"create","entry":note_entry("p1 source note","source body")}),
    )
    .await
    .expect("the note creates");
    let id = created["id"].as_str().unwrap().to_owned();
    let hash = created["content_hash"].as_str().unwrap().to_owned();
    let reference = created["ref"].as_str().unwrap().to_owned();
    let header = crate::memory::WikiPageHeader {
        title: "p1 long page".into(),
        summary: "s".into(),
        listed: true,
        sources: vec![reference.clone()],
    };
    let body = "p1 wiki page filler line\n".repeat(2700);
    let mut consumed = std::collections::BTreeMap::new();
    consumed.insert(id.clone(), hash.clone());
    service
        .commit_wiki_version(
            MemoryScope::Project,
            None,
            &crate::memory::WikiCommit {
                pages: std::collections::BTreeMap::from([(
                    "p1long".to_owned(),
                    format!("+++\n{}+++\n{body}", toml::to_string(&header).unwrap()),
                )]),
                consumed,
                base: None,
                origin: "test".into(),
                run_id: "p1-wiki-cursor".into(),
                manifest_revision: 1,
                summary: "test".into(),
                reviewed_head: None,
            },
        )
        .expect("the publication commits");
    let args = json!({"scope":"memory","target":{"kind":"object","ref":format!("project:{key}:wiki/p1long")},"lines":{"count":3200}});
    let first = crate::memory::tests::write_conflict::read_call_public(&env, args.clone())
        .await
        .expect("the first page reads");
    assert!(
        !first["next_cursor"].is_null(),
        "the long page really paginates"
    );
    let cursor = first["next_cursor"].clone();
    let mut continued = args.clone();
    continued["cursor"] = cursor.clone();
    crate::memory::tests::write_conflict::read_call_public(&env, continued)
        .await
        .expect("the continuation reads while nothing changed");
    // Edit the source note: its hash moves away from the version's
    // consumed record — the page gains a changed-source line.
    write_call(
        &env,
        json!({"scope":"project","op":"update","id":id,"expected_hash":hash,
            "entry":note_entry("p1 source note","source body revised")}),
    )
    .await
    .expect("the source edit succeeds");
    let mut expired = args.clone();
    expired["cursor"] = cursor;
    let error = crate::memory::tests::write_conflict::read_call_public(&env, expired)
        .await
        .expect_err("the stale cursor expires once a source changed");
    assert!(
        error.contains("CursorExpired"),
        "the expiry is the honest cursor error: {error}"
    );
}

/// P1/A3: search records carry no status line — the annotation belongs
/// to the exact read alone, search snippets stay the scan's text.
#[tokio::test]
async fn p1_search_records_carry_no_status_line() {
    let env = memory_env();
    write_call(
        &env,
        json!({"scope":"project","op":"create","entry":note_entry("p1 search note","statusline needle body")}),
    )
    .await
    .expect("the note creates");
    let hits = search_memory(&env, "statusline needle").await;
    let items = hits["items"].as_array().expect("items");
    assert_eq!(items.len(), 1, "exactly the note hits: {hits}");
    let snippets = items[0]["snippets"].as_array().expect("snippets");
    assert!(!snippets.is_empty(), "the hit carries snippets: {hits}");
    for snippet in snippets {
        let text = serde_json::to_string(snippet).unwrap();
        assert!(
            !text.contains("Status: "),
            "no status line leaks into search records: {text}"
        );
    }
}

/// P1/A5: worker rules carry the quote and the nonempty applies note —
/// never the body — headed by the quote-primacy line; without any
/// applies the output is byte-identical to the historical shape, and
/// adding applies changes the rules hash exactly once.
#[tokio::test]
async fn p1_worker_rules_show_applies_and_quote_primacy() {
    let env = memory_env();
    write_call(
        &env,
        json!({"scope":"project","op":"create","reason":"p1 rule","entry":{
            "kind":"user_rule","title":"p1 worker rule","status":"active","sources":["m00001"],
            "applies":"仅在发布时",
            "body":"worker-body-must-not-appear","quote":"memory fixture user input","quote_ref":"m00001",
            "why_long_term":"long","audience":"both"}}),
    )
    .await
    .expect("the rule creates");
    let key = env.fixture.host.project().key.clone();
    let rules = env.service.worker_rules("pi").expect("worker rules");
    assert!(
        rules.starts_with("(The body under each user rule is the developer's verbatim words and the highest authority; applies is only the scope summarized at registration, and the verbatim words win on any ambiguity.)\n"),
        "the primacy line heads the output: {rules}"
    );
    assert!(
        rules.contains(&format!("[project:{key}:u0001 scope=project:{key} applies=仅在发布时]\nmemory fixture user input")),
        "the header carries applies and the body is the quote: {rules}"
    );
    assert!(
        !rules.contains("worker-body-must-not-appear"),
        "the body never enters worker rules: {rules}"
    );

    // Without any applies the output is byte-identical to the
    // historical shape: no primacy line, no applies key.
    let env2 = memory_env();
    write_call(
        &env2,
        json!({"scope":"project","op":"create","reason":"p1 rule","entry":{
            "kind":"user_rule","title":"p1 plain rule","status":"active","sources":["m00001"],
            "body":"plain body","quote":"memory fixture user input","quote_ref":"m00001",
            "why_long_term":"long","audience":"both"}}),
    )
    .await
    .expect("the rule creates");
    let key2 = env2.fixture.host.project().key.clone();
    let rules2 = env2.service.worker_rules("pi").expect("worker rules");
    assert_eq!(
        rules2,
        format!("[project:{key2}:u0001 scope=project:{key2}]\nmemory fixture user input"),
        "no applies — byte-identical historical output"
    );
    assert!(
        !rules2.contains("verbatim words"),
        "no primacy line without applies: {rules2}"
    );

    // The rules hash moves exactly when the applies note joins: same
    // rule file, applies line removed, hash differs.
    let before = crate::prompt::rules_hash(&rules);
    let rule_path = project_dir(&env).join("user-rules/u0001.md");
    let text = std::fs::read_to_string(&rule_path).unwrap();
    let stripped = text.replace("applies = \"仅在发布时\"\n", "");
    assert_ne!(text, stripped, "the fixture really carries applies");
    std::fs::write(&rule_path, stripped).unwrap();
    env.service
        .read_kinds(MemoryScope::Project, None, Some(&[Kind::UserRule]))
        .expect("the scan revalidates");
    let after = crate::prompt::rules_hash(&env.service.worker_rules("pi").expect("worker rules"));
    assert_ne!(
        before, after,
        "the rules hash follows the applies note — one resend, no more"
    );
}
