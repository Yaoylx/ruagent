//! Stage-2 query-layer tests: bounded page cache, pushed-down task filters,
//! recency-ordered task outlines. Every test is deterministic — fixed call
//! order, real files, real budget arithmetic, no waiting between threads.

use crate::context::query_service::QueryService;
use crate::context::{Origin, request_budget::BudgetConfig};
use crate::host::test_host_fixture;
use crate::project::ProjectIdentity;
use crate::tool::{ContextQueryTool, Tool};
use crate::worker::task::WorkTaskStore;
use crate::worker::{CheckoutMode, WorkRequest, WorkerSession};
use serde_json::{Value, json};
use std::sync::Arc;

fn request(id: &str) -> WorkRequest {
    WorkRequest {
        worker_profile: Some("generic".into()),
        pi_operation: Default::default(),
        task_id: id.to_owned(),
        prompt: "stage2 fixture task".into(),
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

pub(crate) fn create_task(store: &WorkTaskStore, id: &str) {
    store.create_pending(&request(id)).unwrap();
}

/// Writes one `delivery_chunk` and any number of events into the task's
/// real received file, exactly as a worker's persistence would.
pub(crate) fn save_received(
    store: &WorkTaskStore,
    id: &str,
    needle: Option<&str>,
    events: &[Value],
) {
    let directory = store
        .query_source_path(id)
        .unwrap()
        .with_extension("received");
    std::fs::create_dir_all(&directory).unwrap();
    let mut lines = String::new();
    if let Some(needle) = needle {
        lines.push_str(
            &json!({"field":"delivery_chunk","value":format!("needle {id} {needle}")}).to_string(),
        );
        lines.push('\n');
    }
    for event in events {
        lines.push_str(&json!({"field":"event","value":event}).to_string());
        lines.push('\n');
    }
    std::fs::write(directory.join("content.jsonl"), lines).unwrap();
}

/// Rewrites the whole task record with a chosen `updated_at_ms` — the
/// production load/validate/write shape, not a string patch.
fn set_updated_at(store: &WorkTaskStore, id: &str, updated_at_ms: u64) {
    let mut record = store.load(id).unwrap().expect("the task exists");
    record.updated_at_ms = updated_at_ms;
    std::fs::write(
        store.query_source_path(id).unwrap(),
        serde_json::to_vec_pretty(&record).unwrap(),
    )
    .unwrap();
}

fn corrupt_task(store: &WorkTaskStore, id: &str) {
    std::fs::write(store.query_source_path(id).unwrap(), "not json at all").unwrap();
}

/// The real budget chain: a configured model, one user message and the
/// installed request template. Without any of the three the result budget
/// is unavailable; here it is deliberately generous.
pub(crate) fn setup_budget_for_test(context: &crate::context::SharedContext, capacity: u64) {
    setup_budget(context, capacity)
}

fn setup_budget(context: &crate::context::SharedContext, capacity: u64) {
    context.lock().unwrap().configure_model(
        "fixture".into(),
        BudgetConfig {
            context_window: capacity + 10000,
            max_input_tokens: capacity,
            max_output_tokens: 10000,
        },
        false,
        None,
    );
    context.lock().unwrap().install_request_template(
        json!({"model":"fixture","tools":[]}),
        crate::config::ApiProtocol::Responses,
    );
}

pub(crate) fn append_user(context: &crate::context::SharedContext, text: &str) {
    context
        .lock()
        .unwrap()
        .append_input_and_prepare(&[crate::context::ContextMessage {
            origin: Origin::UserInput,
            id: crate::context::MessageId::new(0),
            role: crate::context::ContextRole::User,
            blocks: vec![crate::context::CanonicalBlock::Text {
                text: text.to_owned(),
            }],
            provenance: None,
            raw_payload: None,
            metadata: Default::default(),
        }])
        .unwrap();
}

pub(crate) struct Env {
    pub(crate) fixture: crate::host::TestFixture,
    pub(crate) service: Arc<QueryService>,
    pub(crate) store: WorkTaskStore,
}

/// One host fixture with the budget installed: the default (generous)
/// capacity leaves ample result room.
pub(crate) fn make_env() -> Env {
    let fixture = test_host_fixture();
    setup_budget(fixture.host.context(), 410000);
    append_user(fixture.host.context(), "stage2 fixture user message");
    let store = WorkTaskStore::open(
        &fixture.paths,
        fixture.host.project().clone(),
        Some(fixture.host.session_id().to_owned()),
    )
    .unwrap();
    let service = Arc::new(QueryService::new(
        fixture.paths.clone(),
        fixture.host.project().clone(),
    ));
    Env {
        fixture,
        service,
        store,
    }
}

fn tool(env: &Env, name: &'static str) -> ContextQueryTool {
    ContextQueryTool::new(
        name,
        env.fixture.host.context().clone(),
        env.service.clone(),
    )
}

pub(crate) async fn search(env: &Env, args: Value) -> Result<Value, crate::tool::ToolError> {
    let out = tool(env, "search_context")
        .execute(&args.to_string())
        .await?;
    Ok(serde_json::from_str(&out).expect("the tool returns JSON"))
}

pub(crate) async fn search_err(env: &Env, args: Value) -> String {
    tool(env, "search_context")
        .execute(&args.to_string())
        .await
        .expect_err("this query must fail")
        .to_string()
}

async fn outline(env: &Env, args: Value) -> Result<Value, crate::tool::ToolError> {
    let out = tool(env, "context_outline")
        .execute(&args.to_string())
        .await?;
    Ok(serde_json::from_str(&out).expect("the tool returns JSON"))
}

async fn outline_err(env: &Env, args: Value) -> String {
    tool(env, "context_outline")
        .execute(&args.to_string())
        .await
        .expect_err("this query must fail")
        .to_string()
}

fn needle_args(env_ids: &[&str], limit: usize, cursor: Value) -> Value {
    json!({
        "scope": "tasks",
        "terms": ["needle"],
        "fields": "readable_and_metadata",
        "filters": {"task_ids": env_ids},
        "limit": limit,
        "cursor": cursor,
    })
}

fn outline_args(ids: &[&str], limit: usize, cursor: Value) -> Value {
    json!({
        "scope": "tasks",
        "selector": {"task_ids": ids},
        "limit": limit,
        "cursor": cursor,
    })
}

/// 1: single-page queries publish nothing — no snapshot is cached when
/// there is no next page.
#[tokio::test]
async fn single_page_queries_do_not_cache_snapshots() {
    let env = make_env();
    for id in ["ok-a", "ok-b", "ok-c"] {
        create_task(&env.store, id);
        save_received(&env.store, id, Some(""), &[]);
    }
    let result = search(
        &env,
        needle_args(&["ok-a", "ok-b", "ok-c"], 100, Value::Null),
    )
    .await
    .expect("the search succeeds");
    assert!(result["next_cursor"].is_null(), "single page: {result}");
    assert_eq!(result["total"].as_u64().unwrap(), 3, "all three hit");
    assert_eq!(
        env.service.cached_pages(),
        0,
        "no page is cached without a next page"
    );
    let result = outline(
        &env,
        outline_args(&["ok-a", "ok-b", "ok-c"], 200, Value::Null),
    )
    .await
    .expect("the outline succeeds");
    assert!(result["next_cursor"].is_null(), "single page: {result}");
    assert_eq!(
        env.service.cached_pages(),
        0,
        "no page is cached without a next page"
    );
}

/// 2: a three-page search walk keeps exactly one entry; the final page's
/// cursor stays resumable afterwards.
#[tokio::test]
async fn paged_search_walks_to_the_last_page_and_the_last_cursor_is_reusable() {
    let env = make_env();
    for id in ["ok-a", "ok-b", "ok-c"] {
        create_task(&env.store, id);
        save_received(&env.store, id, Some(""), &[]);
    }
    let first = search(&env, needle_args(&["ok-a", "ok-b", "ok-c"], 1, Value::Null))
        .await
        .expect("first page");
    assert_eq!(env.service.cached_pages(), 1, "one page entry after first");
    assert!(first["next_cursor"].is_string(), "there is a next page");
    let second = search(
        &env,
        needle_args(&["ok-a", "ok-b", "ok-c"], 1, first["next_cursor"].clone()),
    )
    .await
    .expect("second page");
    assert!(second["next_cursor"].is_string(), "there is a third page");
    assert_eq!(env.service.cached_pages(), 1, "still one entry");
    let third = search(
        &env,
        needle_args(&["ok-a", "ok-b", "ok-c"], 1, second["next_cursor"].clone()),
    )
    .await
    .expect("third page");
    assert!(
        third["next_cursor"].is_null(),
        "the last page has no cursor"
    );
    // The last page's snapshot stays resumable: replaying the SAME cursor
    // that produced the last page yields the same last page again.
    let replay = search(
        &env,
        needle_args(&["ok-a", "ok-b", "ok-c"], 1, second["next_cursor"].clone()),
    )
    .await
    .expect("the last page is reproducible with the same cursor");
    assert!(replay["next_cursor"].is_null());
    assert_eq!(
        replay["items"].as_array().unwrap().len(),
        1,
        "the replayed page repeats the last hit"
    );
    assert_eq!(env.service.cached_pages(), 1, "the entry survives");
}

/// 3: a failing first query (result budget too small, or an invalid
/// regex) never leaves cache entries behind.
#[tokio::test]
async fn failing_first_queries_never_cache_snapshots() {
    let env = make_env();
    for id in ["ok-a", "ok-b", "ok-c"] {
        create_task(&env.store, id);
        save_received(&env.store, id, Some(""), &[]);
    }
    setup_budget(env.fixture.host.context(), 4000);
    let error = search_err(&env, needle_args(&["ok-a", "ok-b", "ok-c"], 1, Value::Null)).await;
    assert!(
        error.contains("BudgetExceeded"),
        "the tiny budget fails the result check: {error}"
    );
    assert_eq!(env.service.cached_pages(), 0, "a failure caches nothing");
    setup_budget(env.fixture.host.context(), 410000);
    let error = search_err(
        &env,
        json!({
            "scope": "tasks",
            "regex": "(invalid",
            "limit": 1,
        }),
    )
    .await;
    assert!(error.contains("regex"), "the invalid regex fails: {error}");
    assert_eq!(env.service.cached_pages(), 0, "a failure caches nothing");
}

/// 4: a continuation starved by the budget fails WITHOUT consuming the
/// entry — restoring the budget lets the same cursor continue.
#[tokio::test]
async fn budget_starved_continuation_retries_with_the_same_cursor() {
    let env = make_env();
    for id in ["ok-a", "ok-b", "ok-c"] {
        create_task(&env.store, id);
        save_received(&env.store, id, Some(""), &[]);
    }
    let first = search(&env, needle_args(&["ok-a", "ok-b", "ok-c"], 1, Value::Null))
        .await
        .expect("first page");
    let cursor = first["next_cursor"].clone();
    assert!(cursor.is_string());
    setup_budget(env.fixture.host.context(), 4000);
    let error = search_err(
        &env,
        needle_args(&["ok-a", "ok-b", "ok-c"], 1, cursor.clone()),
    )
    .await;
    assert!(error.contains("BudgetExceeded"), "{error}");
    assert_eq!(
        env.service.cached_pages(),
        1,
        "a failed continuation does not consume the entry"
    );
    setup_budget(env.fixture.host.context(), 410000);
    let second = search(
        &env,
        needle_args(&["ok-a", "ok-b", "ok-c"], 1, cursor.clone()),
    )
    .await
    .expect("the same cursor continues after the budget recovers");
    assert!(second["next_cursor"].is_string(), "page two of three");
}

/// The twelve distinct paged first-query signatures over ok-a..ok-d the
/// pagination tests share. Every list carries at least two real tasks,
/// so `limit: 1` always paginates; the ORDER and membership differences
/// make every serialized signature distinct.
pub(crate) fn paged_args(index: usize, cursor: Value) -> Value {
    let tasks = [
        vec!["ok-a", "ok-b", "ok-c", "ok-d"],
        vec!["ok-b", "ok-c", "ok-d", "ok-a"],
        vec!["ok-c", "ok-d", "ok-a", "ok-b"],
        vec!["ok-d", "ok-a", "ok-b", "ok-c"],
        vec!["ok-a", "ok-c", "ok-b", "ok-d"],
        vec!["ok-b", "ok-d", "ok-c", "ok-a"],
        vec!["ok-a", "ok-b", "ok-c"],
        vec!["ok-a", "ok-b", "ok-d"],
        vec!["ok-a", "ok-c", "ok-d"],
        vec!["ok-b", "ok-c", "ok-d"],
        vec!["ok-a", "ok-b"],
        vec!["ok-c", "ok-d"],
    ][index]
        .clone();
    json!({
        "scope": "tasks",
        "terms": ["needle"],
        "fields": "readable_and_metadata",
        "filters": {"task_ids": tasks},
        "limit": 1,
        "cursor": cursor,
    })
}

/// 5: the cache holds at most eight pages in FIFO order; a continued page
/// moves back to the tail and survives an eviction round.
#[tokio::test]
async fn fifo_eviction_and_continuation_refresh() {
    let env = make_env();
    for id in ["ok-a", "ok-b", "ok-c", "ok-d"] {
        create_task(&env.store, id);
        save_received(&env.store, id, Some(""), &[]);
    }
    // Eight distinct first queries — the task set differs, so each cursor
    // is independent — with limit 1 forcing pagination over several hits.
    let first_args = |index: usize, cursor: Value| paged_args(index, cursor);
    let mut cursors = Vec::new();
    for index in 0..8 {
        let page = search(&env, first_args(index, Value::Null))
            .await
            .expect("first page");
        cursors.push(page["next_cursor"].clone());
        assert!(
            cursors[index].is_string(),
            "query {index} paginates: {}",
            serde_json::to_string(&page)
                .unwrap_or_default()
                .chars()
                .take(200)
                .collect::<String>()
        );
    }
    assert_eq!(env.service.cached_pages(), 8, "eight entries cached");
    // Continuing the oldest refreshes its position in the FIFO.
    let continued = search(&env, first_args(0, cursors[0].clone()))
        .await
        .expect("the oldest cursor continues");
    assert!(continued["next_cursor"].is_string());
    // One more first query evicts the now-oldest entry (the second cursor).
    let ninth_page = search(&env, first_args(8, Value::Null))
        .await
        .expect("the ninth first query");
    let ninth = ninth_page["next_cursor"].clone();
    assert!(ninth.is_string());
    assert_eq!(env.service.cached_pages(), 8, "still at capacity");
    let error = search_err(&env, first_args(1, cursors[1].clone())).await;
    assert!(
        error.contains("CursorExpired"),
        "the evicted cursor is dead: {error}"
    );
    let refreshed = search(&env, first_args(0, continued["next_cursor"].clone()))
        .await
        .expect("the refreshed cursor survives the eviction round");
    assert!(refreshed["next_cursor"].is_string() || refreshed["next_cursor"].is_null());
    let ninth_continued = search(&env, first_args(8, ninth.clone()))
        .await
        .expect("the newest cursor survives");
    assert!(
        ninth_continued["total"].as_u64().unwrap() >= 2,
        "the newest cursor still serves its snapshot"
    );
}

/// 6: evicting a frozen page BEFORE its publish must fail the publish —
/// the caller never receives a cursor into a snapshot nobody can serve.
/// Real fixture: three saved deliveries on disk, one valid first query
/// with limit 1, then the exact continuation steps a real query runs —
/// fresh snapshot, freeze, search, finish — stopping just before the
/// publish. Eight real first queries evict the entry; the publish then
/// refuses. Fixed call order, no concurrency anywhere.
#[tokio::test]
async fn publish_after_eviction_is_refused() {
    use crate::context::query::{Scope, Selector};
    let env = make_env();
    for id in ["ok-a", "ok-b", "ok-c"] {
        create_task(&env.store, id);
        save_received(&env.store, id, Some(""), &[]);
    }
    // The first query through the real tool: page one, cursor published.
    let first = search(&env, needle_args(&["ok-a", "ok-b", "ok-c"], 1, Value::Null))
        .await
        .expect("first page");
    let cursor = first["next_cursor"].as_str().expect("a next page exists");
    let wrapped: Value = serde_json::from_str(cursor).unwrap();
    let entry_id = wrapped["snapshot_id"].as_str().unwrap().to_owned();
    assert_eq!(env.service.cached_pages(), 1);

    // The continuation exactly as the tool runs it, split open before the
    // publish step: fresh snapshot → freeze → search → finish.
    let state = env.fixture.host.context().lock().unwrap().snapshot_state();
    let fresh = env
        .service
        .snapshot_selected(
            &state,
            Scope::Tasks,
            &Selector::default(),
            None,
            Some(&["ok-a".to_owned(), "ok-b".to_owned(), "ok-c".to_owned()]),
            None,
        )
        .expect("the snapshot builds");
    let mut args = json!({
        "scope": "tasks",
        "terms": ["needle"],
        "fields": "readable_and_metadata",
        "filters": {"task_ids": ["ok-a", "ok-b", "ok-c"]},
        "limit": 1,
        "cursor": cursor,
    });
    // The signature is the digest of the DESERIALIZED SearchArgs with the
    // cursor blanked, exactly as run_query computes it.
    let parsed: crate::context::query::SearchArgs =
        serde_json::from_value(args.clone()).expect("the args parse");
    let mut signature_value = serde_json::to_value(&parsed).unwrap();
    signature_value["cursor"] = Value::Null;
    let signature = crate::context::query::digest(&signature_value).unwrap();
    let page = env
        .service
        .freeze_page(fresh, Scope::Tasks, signature, Some(cursor), None)
        .expect("the continuation freezes while the entry is alive");
    args["cursor"] = Value::String(page.inner.clone().expect("the inner cursor"));
    let search_args: crate::context::query::SearchArgs =
        serde_json::from_value(args).expect("the args parse");
    let result = crate::context::query::search(&page.snapshot, &search_args, None)
        .expect("the continuation search succeeds");
    let (result, publish) = env
        .service
        .finish_page(result, &page)
        .expect("finish_page is pure");
    assert!(
        result["next_cursor"].is_string(),
        "page two of three has another cursor"
    );
    let Some(publish) = publish else {
        panic!("a continuation with a next cursor touches its entry");
    };

    // Eight REAL first queries (distinct task sets) evict the original
    // entry before its publish lands.
    let sets: [&[&str]; 8] = [
        &["ok-b", "ok-c", "ok-a"],
        &["ok-c", "ok-a", "ok-b"],
        &["ok-a", "ok-c", "ok-b"],
        &["ok-b", "ok-a", "ok-c"],
        &["ok-c", "ok-b", "ok-a"],
        &["ok-a", "ok-b", "ok-c", "ok-c"],
        &["ok-a", "ok-b"],
        &["ok-b", "ok-a"],
    ];
    for set in sets {
        let page = search(&env, needle_args(set, 1, Value::Null))
            .await
            .expect("each eviction query is a real paginated search");
        assert!(page["next_cursor"].is_string(), "each one paginates");
    }
    assert_eq!(
        env.service.cached_pages(),
        8,
        "at capacity, original evicted"
    );
    let wrapped: Value = serde_json::from_str(result["next_cursor"].as_str().unwrap()).unwrap();
    assert_eq!(
        wrapped["snapshot_id"].as_str().unwrap(),
        entry_id,
        "the finished page still points at the original entry"
    );
    // Publishing the Touch now must refuse: issuing this cursor would
    // promise a snapshot nobody can serve.
    let error = env
        .service
        .publish_page(publish)
        .expect_err("the evicted entry cannot be touched");
    assert!(
        error.contains("CursorExpired"),
        "the publish fails with CursorExpired: {error}"
    );
}

/// Cursor error priority, inherited from the pre-cache behavior: a dead
/// snapshot id reports CursorExpired no matter what the inner payload
/// looks like; a LIVE entry with valid signature and unchanged source but
/// a missing inner payload reports InvalidArguments.
#[tokio::test]
async fn cursor_error_priority_dead_id_before_missing_inner() {
    use crate::context::query::{Scope, Selector};
    let env = make_env();
    for id in ["ok-a", "ok-b", "ok-c"] {
        create_task(&env.store, id);
        save_received(&env.store, id, Some(""), &[]);
    }
    let first = search(&env, needle_args(&["ok-a", "ok-b", "ok-c"], 1, Value::Null))
        .await
        .expect("first page");
    let cursor = first["next_cursor"].as_str().expect("a next page exists");
    let wrapped: Value = serde_json::from_str(cursor).unwrap();
    let entry_id = wrapped["snapshot_id"].as_str().unwrap().to_owned();
    let state = env.fixture.host.context().lock().unwrap().snapshot_state();
    let fresh = env
        .service
        .snapshot_selected(
            &state,
            Scope::Tasks,
            &Selector::default(),
            None,
            Some(&["ok-a".to_owned(), "ok-b".to_owned(), "ok-c".to_owned()]),
            None,
        )
        .expect("the snapshot builds");
    let args = json!({
        "scope": "tasks",
        "terms": ["needle"],
        "fields": "readable_and_metadata",
        "filters": {"task_ids": ["ok-a", "ok-b", "ok-c"]},
        "limit": 1,
    });
    let parsed: crate::context::query::SearchArgs =
        serde_json::from_value(args.clone()).expect("the args parse");
    let mut signature_value = serde_json::to_value(&parsed).unwrap();
    signature_value["cursor"] = Value::Null;
    let signature = crate::context::query::digest(&signature_value).unwrap();
    // No inner at all: first against a DEAD id, then against the live one.
    let dead = json!({"snapshot_id": uuid::Uuid::new_v4().to_string()}).to_string();
    let live = json!({"snapshot_id": entry_id}).to_string();
    for (label, candidate, expected) in [
        ("dead id without inner", dead, "CursorExpired"),
        ("live id without inner", live, "InvalidArguments"),
    ] {
        let error = env
            .service
            .freeze_page(
                fresh.clone(),
                Scope::Tasks,
                signature.clone(),
                Some(&candidate),
                None,
            )
            .err()
            .expect("this freeze must fail");
        assert!(
            error.contains(expected),
            "{label}: expected {expected}, got {error}"
        );
    }
}

/// 7: a pushed-down filter skips missing, invalid and duplicated ids
/// silently — and never touches out-of-filter corrupt records.
#[tokio::test]
async fn filter_pushdown_skips_missing_invalid_and_corrupt_outside() {
    let env = make_env();
    create_task(&env.store, "ok-a");
    save_received(&env.store, "ok-a", Some(""), &[]);
    create_task(&env.store, "corrupt");
    save_received(&env.store, "corrupt", Some(""), &[]);
    corrupt_task(&env.store, "corrupt");
    let result = search(
        &env,
        needle_args(&["ok-a", "missing", "../x", "ok-a"], 100, Value::Null),
    )
    .await
    .expect("the corrupt out-of-filter task is never read");
    assert_eq!(
        result["total"].as_u64().unwrap(),
        1,
        "only ok-a hits: {result}"
    );
}

/// 8: corrupt tasks INSIDE the filter propagate; an empty filter loads
/// nothing and reports total zero.
#[tokio::test]
async fn filter_pushdown_propagates_corruption_inside_and_empty_is_zero() {
    let env = make_env();
    create_task(&env.store, "ok-a");
    save_received(&env.store, "ok-a", Some(""), &[]);
    create_task(&env.store, "corrupt");
    corrupt_task(&env.store, "corrupt");
    let error = search_err(&env, needle_args(&["ok-a", "corrupt"], 100, Value::Null)).await;
    assert!(
        error.contains("invalid task record"),
        "the corruption propagates: {error}"
    );
    let result = search(&env, needle_args(&[], 100, Value::Null))
        .await
        .expect("an empty filter succeeds with nothing");
    assert_eq!(result["total"].as_u64().unwrap(), 0, "nothing loaded");
}

/// 9: selector.task_ids keeps its hard semantics — a missing id is an
/// UnknownRef error.
#[tokio::test]
async fn selector_task_ids_stay_hard() {
    let env = make_env();
    create_task(&env.store, "ok-a");
    save_received(&env.store, "ok-a", Some(""), &[]);
    let error = search_err(
        &env,
        json!({
            "scope": "tasks",
            "terms": ["needle"],
            "selector": {"task_ids": ["missing"]},
        }),
    )
    .await;
    assert!(error.contains("UnknownRef"), "hard selector: {error}");
}

/// 10: real two-project review — the pushed-down filter hits both
/// projects' same-named tasks, never raises ambiguity, and the unknown-time
/// count covers only loaded tasks.
#[tokio::test]
async fn review_filter_hits_both_projects_without_leaking_unloaded_noise() {
    let env = make_env();
    create_task(&env.store, "dup");
    save_received(&env.store, "dup", Some(""), &[]);
    create_task(&env.store, "noise");
    save_received(&env.store, "noise", None, &[json!({})]);
    // A real second project directory with its own same-named task.
    let second_root = env
        .fixture
        .project_root
        .parent()
        .unwrap()
        .join("second-project");
    std::fs::create_dir_all(&second_root).unwrap();
    let second_root = std::fs::canonicalize(&second_root).unwrap();
    let second = ProjectIdentity::from_recorded_root(&second_root, false).unwrap();
    let second_store = WorkTaskStore::open(&env.fixture.paths, second.clone(), None).unwrap();
    create_task(&second_store, "dup");
    save_received(&second_store, "dup", Some(""), &[]);
    let review = Arc::new(
        QueryService::multi_readonly(
            env.fixture.paths.clone(),
            env.fixture.host.project().clone(),
            &[env.fixture.host.project().clone(), second.clone()],
            Some(&uuid::Uuid::new_v4().to_string()),
        )
        .unwrap(),
    );
    let tool = ContextQueryTool::new(
        "search_context",
        env.fixture.host.context().clone(),
        review.clone(),
    );
    let result: Value = serde_json::from_str(
        &tool
            .execute(
                &json!({
                    "scope": "tasks",
                    "terms": ["needle dup"],
                    "filters": {"task_ids": ["dup"]},
                    "limit": 100,
                })
                .to_string(),
            )
            .await
            .expect("the filtered review search hits both projects"),
    )
    .unwrap();
    let refs = result["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["identity"]["ref"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(refs.len(), 2, "both project-prefixed copies hit: {refs:?}");
    assert!(
        refs.iter().all(|r| r.ends_with(":tdup/delivery")),
        "each is the same task under its project: {refs:?}"
    );
    assert_eq!(
        refs.iter()
            .map(|r| r.split(':').nth(1).unwrap())
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        2,
        "the two hits come from two different projects: {refs:?}"
    );
    assert!(
        result["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .all(|w| !w.as_str().unwrap().contains("unknown time")),
        "unloaded noise never contributes unknown-time warnings: {}",
        result["warnings"]
    );
    // The hard selector keeps ambiguity detection: the same id in two
    // projects is ambiguous without project_id.
    let error = tool
        .execute(
            &json!({
                "scope": "tasks",
                "terms": ["needle dup"],
                "selector": {"task_ids": ["dup"]},
            })
            .to_string(),
        )
        .await
        .expect_err("the hard selector is ambiguous across projects")
        .to_string();
    assert!(error.contains("ambiguous"), "{error}");
}

/// 11: explicit task outlines order groups by recency (delivery time
/// descending, ties by ascending id); events keep their order inside the
/// group after the delivery.
#[tokio::test]
async fn task_outline_orders_groups_by_recency() {
    let env = make_env();
    for (id, stamp) in [
        ("t1x", 1000u64),
        ("t2x", 2000),
        ("t3x", 3000),
        ("t4x", 3000),
    ] {
        create_task(&env.store, id);
        save_received(&env.store, id, Some(""), &[]);
        set_updated_at(&env.store, id, stamp);
    }
    save_received(
        &env.store,
        "t3x",
        Some(""),
        &[
            json!({"timestamp":"1970-01-01T00:00:01Z","n":1}),
            json!({"timestamp":"1970-01-01T00:00:02Z","n":2}),
        ],
    );
    let result = outline(
        &env,
        outline_args(&["t1x", "t4x", "t3x", "t2x"], 200, Value::Null),
    )
    .await
    .expect("the outline succeeds");
    let refs = result["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["identity"]["ref"].as_str())
        .collect::<Vec<_>>();
    // The t3x/t4x tie breaks by ascending id. Inside the group,
    // delivery first, events in their original order.
    assert_eq!(
        refs,
        vec![
            "tt3x/delivery",
            "tt3x/events#1",
            "tt3x/events#2",
            "tt4x/delivery",
            "tt2x/delivery",
            "tt1x/delivery",
        ],
        "recency first, ties by ascending id, group order preserved: {refs:?}"
    );
}

/// 12: inside a review window the sort keys come only from the records
/// that survive the date filter — a filtered-out delivery timestamp never
/// leaks into the ordering.
/// 13: task outlines without explicit task ids are refused, with or
/// without an empty selector object.
#[tokio::test]
async fn task_outline_requires_explicit_task_ids() {
    let env = make_env();
    let first = outline_err(&env, json!({"scope": "tasks"})).await;
    assert!(first.contains("selector.task_ids"), "{first}");
    let second = outline_err(&env, json!({"scope": "tasks", "selector": {}})).await;
    assert!(second.contains("selector.task_ids"), "{second}");
}

/// 15: a user-turn outline pages deterministically — concatenated pages
/// equal one large page, exercising the borrowed-snapshot crop.
#[tokio::test]
async fn user_turn_outline_paging_matches_the_full_page() {
    let env = make_env();
    let context = env.fixture.host.context().clone();
    {
        let mut runtime = context.lock().unwrap();
        let input =
            |text: &str, role: crate::context::ContextRole| crate::context::ContextMessage {
                origin: Origin::UserInput,
                id: crate::context::MessageId::new(0),
                role,
                blocks: vec![crate::context::CanonicalBlock::Text {
                    text: text.to_owned(),
                }],
                provenance: None,
                raw_payload: None,
                metadata: Default::default(),
            };
        runtime
            .append_input_and_prepare(&[input("first turn", crate::context::ContextRole::User)])
            .unwrap();
        let answer = |text: &str| {
            let mut message = input(text, crate::context::ContextRole::Assistant);
            message.origin = Origin::ModelOutput;
            message.provenance = Some(crate::context::ContextProvenance {
                provider: "responses".into(),
                item_type: Some("message".into()),
            });
            message
        };
        runtime
            .append_output(&[answer("answer one")], None)
            .unwrap();
        runtime
            .append_output(&[answer("answer two")], None)
            .unwrap();
    }
    // The outline targets the FIRST user turn: it covers the turn itself
    // and everything up to the next user input (there is none).
    let first_ref = {
        let state = context.lock().unwrap().snapshot_state();
        let refs = state
            .query_records("", "session")
            .unwrap()
            .iter()
            .filter(|record| {
                record.identity.record_type == "user_input"
                    && record.identity.origin == Origin::UserInput
            })
            .map(|record| record.identity.r#ref.clone())
            .collect::<Vec<_>>();
        assert_eq!(refs.len(), 2, "setup user message plus first turn");
        refs[1].clone()
    };
    let args = |cursor: Value| {
        json!({
            "scope": "session",
            "selector": {"user_turn_id": first_ref},
            "limit": 1,
            "cursor": cursor,
        })
    };
    let mut paged = Vec::new();
    let mut cursor = Value::Null;
    loop {
        let page = outline(&env, args(cursor.clone()))
            .await
            .expect("each page succeeds");
        for item in page["items"].as_array().unwrap() {
            paged.push(item["identity"]["ref"].as_str().unwrap().to_owned());
        }
        match &page["next_cursor"] {
            Value::Null => break,
            next => cursor = next.clone(),
        }
        if paged.len() > 10 {
            panic!("paging does not terminate");
        }
    }
    let full = outline(
        &env,
        json!({
            "scope": "session",
            "selector": {"user_turn_id": first_ref},
            "limit": 200,
        }),
    )
    .await
    .expect("the full outline succeeds");
    let full_refs = full["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["identity"]["ref"].as_str().map(str::to_owned))
        .collect::<Vec<_>>();
    assert_eq!(
        paged, full_refs,
        "paged concatenation equals the single page"
    );
    assert!(
        full_refs.len() >= 3,
        "the crop covers the turn: {full_refs:?}"
    );
}

/// 16: duplicating one project inside the review selection still reports
/// the duplicated-session error for project_sessions.
#[tokio::test]
async fn duplicated_project_in_review_still_reports_session_conflict() {
    let env = make_env();
    let project = env.fixture.host.project().clone();
    let review = Arc::new(
        QueryService::multi_readonly(
            env.fixture.paths.clone(),
            project.clone(),
            &[project.clone(), project.clone()],
            // A fresh UUID: the host's own session counts as historical,
            // so its real context.json (written by the setup messages)
            // is part of the snapshot.
            Some(&uuid::Uuid::new_v4().to_string()),
        )
        .unwrap(),
    );
    let tool = ContextQueryTool::new("search_context", env.fixture.host.context().clone(), review);
    let error = tool
        .execute(
            &json!({
                "scope": "project_sessions",
                "terms": ["stage2"],
            })
            .to_string(),
        )
        .await
        .expect_err("duplicated projects conflict")
        .to_string();
    assert!(
        error.contains("session reference occurs in multiple selected projects"),
        "{error}"
    );
}

/// 17: §3.5 multi-source isolation — the authorized source set and the
/// internal owner are strictly distinct. With the DREAMING WORKSPACE as
/// the view's owner (the production rebind shape), a qualified memory
/// reference into the workspace itself is denied — internal
/// infrastructure is never user memory, owner or not — and a reference
/// into an unselected third project is denied rather than silently
/// falling back onto the owner's service. The authorized source
/// project's exact memory read still succeeds, and a raw session ref of
/// the view's own current session reads normally.
#[tokio::test]
async fn multi_source_exact_read_denies_workspace_and_unselected_memory() {
    let env = make_env();
    // The dreaming workspace exists for real: its key is computed from
    // the on-disk root, so the service cannot resolve it to nothing.
    let dreaming = crate::memory::dream::ensure_dreaming_workspace(&env.fixture.paths).unwrap();
    // Memory entries: one in the authorized source project, one in the
    // dreaming workspace itself, one in an unselected third project.
    let source_project = env.fixture.host.project().clone();
    let note_in = |project: &ProjectIdentity, title: &str| {
        let service = crate::memory::MemoryService::new(&env.fixture.paths, project);
        let written = service
            .write(
                crate::memory::WriteRequest {
                    scope: crate::memory::Scope::Project,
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
                        body: "the body".to_owned(),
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
        written["id"].as_str().unwrap().to_owned()
    };
    let source_note = note_in(&source_project, "source note");
    let workspace_note = note_in(&dreaming, "workspace internal note");
    let third_root = env
        .fixture
        .project_root
        .parent()
        .unwrap()
        .join("third-project");
    std::fs::create_dir_all(&third_root).unwrap();
    let third_root = std::fs::canonicalize(&third_root).unwrap();
    let third = ProjectIdentity::from_recorded_root(&third_root, false).unwrap();
    let third_note = note_in(&third, "unselected note");
    // The production rebind shape: owner IS the dreaming workspace,
    // the source project is the authorized selection.
    let view = QueryService::multi_readonly(
        env.fixture.paths.clone(),
        dreaming.clone(),
        std::slice::from_ref(&source_project),
        None,
    )
    .unwrap();
    let blank = crate::context::ContextState::new();
    // The authorized source project's exact memory read succeeds.
    let resolved = view.source(
        &format!("project:{}:{source_note}", source_project.key),
        &blank,
    );
    assert!(
        resolved
            .as_ref()
            .is_ok_and(|text| text.text.contains("the body")),
        "the authorized source project's memory resolves: {}",
        resolved.err().unwrap_or_default()
    );
    // The workspace's own persisted material is NOT user memory — even
    // though the view's owner IS the workspace: internal
    // infrastructure never resolves through memory references.
    let denied = view
        .source(
            &format!("project:{}:{workspace_note}", dreaming.key),
            &blank,
        )
        .expect_err("workspace memory is internal, never user memory");
    assert!(
        denied.contains("ScopeDenied"),
        "the denial is the scan's own: {denied}"
    );
    // An unselected project is denied — never a fallback onto the
    // owner's memory service, which would read persistent material of
    // a project nobody selected.
    let denied = view
        .source(&format!("project:{}:{third_note}", third.key), &blank)
        .expect_err("an unselected project is denied");
    assert!(denied.contains("ScopeDenied"), "{denied}");
    // The legitimate raw current-session object still resolves: the
    // session's own present is not workspace history. The host's
    // fixture wrote one user message into its context.
    let state = env.fixture.host.context().lock().unwrap().snapshot_state();
    let user_ref = state
        .messages()
        .iter()
        .find(|message| message.origin == Origin::UserInput)
        .and_then(|message| state.message_ref_for(&message.id))
        .expect("the fixture session has a user message");
    let session_view = QueryService::multi_readonly(
        env.fixture.paths.clone(),
        dreaming.clone(),
        std::slice::from_ref(&source_project),
        None,
    )
    .unwrap();
    let resolved = session_view.source(&user_ref, &state);
    assert!(
        resolved
            .as_ref()
            .is_ok_and(|text| text.text.contains("stage2 fixture user message")),
        "the current session's own message resolves: {}",
        resolved.err().unwrap_or_default()
    );
}

// ── P4/D2: parallel tool attribution, part filtering, origins filter ──

use crate::context::{CanonicalBlock, ContextMessage, ContextProvenance, ContextRole, MessageId};

fn parallel_assistant(calls: &[(&str, &str, Value)]) -> ContextMessage {
    ContextMessage {
        origin: Origin::ModelOutput,
        id: MessageId::new(0),
        role: ContextRole::Assistant,
        blocks: calls
            .iter()
            .map(|(name, call_id, input)| CanonicalBlock::ToolUse {
                name: (*name).to_owned(),
                call_id: (*call_id).to_owned(),
                input: input.clone(),
            })
            .collect(),
        provenance: Some(ContextProvenance {
            provider: "anthropic_messages".into(),
            item_type: Some("message".into()),
        }),
        raw_payload: None,
        metadata: Default::default(),
    }
}

fn parallel_result(call_id: &str, output: &str) -> ContextMessage {
    ContextMessage {
        origin: Origin::ToolOutput,
        id: MessageId::new(0),
        role: ContextRole::Tool,
        blocks: vec![CanonicalBlock::ToolResult {
            call_id: call_id.to_owned(),
            content: json!({"output": output}),
            is_error: None,
        }],
        provenance: None,
        raw_payload: None,
        metadata: Default::default(),
    }
}

/// Appends one assistant message batching parallel tool calls and then
/// their results — the parallel-call merge shape of the real exchange
/// path (every call of one response accumulates in ONE assistant
/// message, each result is its own tool message).
fn append_parallel(
    context: &crate::context::SharedContext,
    calls: &[(&str, &str, Value)],
    outputs: &[(&str, &str)],
) {
    let mut runtime = context.lock().unwrap();
    runtime
        .append_output(&[parallel_assistant(calls)], None)
        .unwrap();
    runtime
        .append_and_persist(
            &outputs
                .iter()
                .map(|(call_id, output)| parallel_result(call_id, output))
                .collect::<Vec<_>>(),
        )
        .unwrap();
}

/// The standard two-call parallel fixture: `list_files(c1)` and
/// `file_read(c2)` in one assistant message; c1's result carries
/// "needle-result-list", c2's carries "needle-result-read"; only the
/// file_read input carries "needle-input-path".
fn parallel_env() -> Env {
    let env = make_env();
    append_parallel(
        env.fixture.host.context(),
        &[
            ("list_files", "c1", json!({"path": "/tmp/needle-list-path"})),
            ("file_read", "c2", json!({"path": "/tmp/needle-input-path"})),
        ],
        &[("c1", "needle-result-list"), ("c2", "needle-result-read")],
    );
    env
}

/// The refs of the fixture messages: m00002 is the parallel assistant
/// message, m00003 the c1 result, m00004 the c2 result.
fn hit_ref(item: &Value) -> &str {
    item["identity"]["ref"].as_str().expect("hit ref")
}

/// P4: a parallel batch's results attribute to their OWN call — the
/// file_read result is `file_read`, and filtering by the sibling call's
/// tool no longer pulls the wrong result in.
#[tokio::test]
async fn p4_parallel_results_attributed_to_their_own_tool() {
    let env = parallel_env();
    let hits = search(
        &env,
        json!({"scope":"session","terms":["needle-result-read"],"limit":20}),
    )
    .await
    .expect("the unfiltered search succeeds");
    let items = hits["items"].as_array().expect("items");
    let file_read_hit = items
        .iter()
        .find(|item| hit_ref(item) == "m00004")
        .unwrap_or_else(|| panic!("the file_read result hits: {hits}"));
    assert_eq!(
        file_read_hit["identity"]["tool_name"],
        json!("file_read"),
        "the result attributes to its own call, not the first of the batch: {file_read_hit}"
    );
    let filtered = search(
        &env,
        json!({"scope":"session","terms":["needle-result-read"],
            "filters":{"tool_names":["list_files"]},"limit":20}),
    )
    .await
    .expect("the filtered search succeeds");
    assert_eq!(
        filtered["total"].as_u64().unwrap(),
        0,
        "the sibling tool's filter no longer claims this result: {filtered}"
    );
    // Control: the c1 result DOES attribute to list_files and its filter
    // still finds it.
    let own = search(
        &env,
        json!({"scope":"session","terms":["needle-result-list"],
            "filters":{"tool_names":["list_files"]},"limit":20}),
    )
    .await
    .expect("the control search succeeds");
    assert!(
        own["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| hit_ref(item) == "m00003"),
        "the list_files result still hits through its own filter: {own}"
    );
}

/// P4: a query tool's result stays out of the searchable snapshot even
/// when its call sits BEHIND an ordinary tool in the same parallel
/// batch — before the fix it inherited the first call's ordinary name
/// and leaked into search results.
#[tokio::test]
async fn p4_query_tool_result_is_query_activity_after_other_tool() {
    let env = make_env();
    append_parallel(
        env.fixture.host.context(),
        &[
            ("list_files", "c1", json!({"path": "/tmp/l"})),
            (
                "read_context",
                "c2",
                json!({"target": {"kind": "message", "ref": "m00001"}}),
            ),
        ],
        &[("c1", "needle-list-out"), ("c2", "needle-query-out")],
    );
    let control = search(
        &env,
        json!({"scope":"session","terms":["needle-list-out"],"limit":20}),
    )
    .await
    .expect("the control search succeeds");
    assert!(
        control["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| hit_ref(item) == "m00003"),
        "the ordinary result of the same batch is searchable: {control}"
    );
    let hidden = search(
        &env,
        json!({"scope":"session","terms":["needle-query-out"],"limit":20}),
    )
    .await
    .expect("the query search succeeds");
    assert_eq!(
        hidden["total"].as_u64().unwrap(),
        0,
        "the read_context result never enters the snapshot: {hidden}"
    );
}

/// P4: the reverse misattribution — an ordinary tool's result behind a
/// query tool's call — stays searchable: before the fix it inherited
/// the query tool's name and was hidden as query activity.
#[tokio::test]
async fn p4_ordinary_tool_after_query_tool_stays_searchable() {
    let env = make_env();
    append_parallel(
        env.fixture.host.context(),
        &[
            ("search_context", "c1", json!({"terms": ["anything"]})),
            ("file_read", "c2", json!({"path": "/tmp/f"})),
        ],
        &[("c1", "needle-search-out"), ("c2", "needle-file-out")],
    );
    let visible = search(
        &env,
        json!({"scope":"session","terms":["needle-file-out"],"limit":20}),
    )
    .await
    .expect("the search succeeds");
    assert!(
        visible["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| hit_ref(item) == "m00004"),
        "the file_read result is searchable behind the query call: {visible}"
    );
    let hidden = search(
        &env,
        json!({"scope":"session","terms":["needle-search-out"],"limit":20}),
    )
    .await
    .expect("the control search succeeds");
    assert_eq!(
        hidden["total"].as_u64().unwrap(),
        0,
        "the query tool's own result stays hidden: {hidden}"
    );
}

/// P4: part filtering is end-to-end — with `tool_names` narrowed to the
/// sibling call, the needle inside file_read's arguments hits through
/// neither the readable leaves nor the raw envelope nor the metadata
/// identity; unfiltered, the hit attributes the snippet and the top
/// identity to file_read.
#[tokio::test]
async fn p4_tool_filter_limits_multi_call_snippets() {
    let env = parallel_env();
    for extra in [
        json!({}),
        json!({"include_raw_envelope": true}),
        json!({"include_raw_envelope": true, "fields": "readable_and_metadata"}),
    ] {
        let mut args = json!({"scope":"session","terms":["needle-input-path"],
            "filters":{"tool_names":["list_files"]},"limit":20});
        args.as_object_mut().unwrap().extend(
            extra
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), v.clone())),
        );
        let filtered = search(&env, args)
            .await
            .expect("the filtered search succeeds");
        assert_eq!(
            filtered["total"].as_u64().unwrap(),
            0,
            "the disallowed call contributes no hit anywhere: {filtered}"
        );
    }
    let open = search(
        &env,
        json!({"scope":"session","terms":["needle-input-path"],"limit":20}),
    )
    .await
    .expect("the unfiltered search succeeds");
    let hit = open["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|item| hit_ref(item) == "m00002")
        .unwrap_or_else(|| panic!("the parallel assistant record hits: {open}"));
    assert_eq!(
        hit["identity"]["tool_name"],
        json!("file_read"),
        "every snippet of this hit belongs to file_read: {hit}"
    );
    let snippets = hit["snippets"].as_array().expect("snippets");
    assert!(
        snippets
            .iter()
            .all(|snippet| snippet["tool_name"] == json!("file_read")
                && snippet["call_id"] == json!("c2")),
        "the snippets carry their owning call: {snippets:?}"
    );
}

/// P4: a needle present in BOTH parallel calls' arguments hits snippets
/// of two different tools — the hit's top-level identity carries no
/// tool name, while each snippet keeps its own attribution.
#[tokio::test]
async fn p4_mixed_tool_hit_has_no_top_level_tool_name() {
    let env = make_env();
    append_parallel(
        env.fixture.host.context(),
        &[
            ("list_files", "c1", json!({"path": "/tmp/shared-needle-x"})),
            ("file_read", "c2", json!({"path": "/tmp/shared-needle-x"})),
        ],
        &[("c1", "plain list output"), ("c2", "plain read output")],
    );
    let hits = search(
        &env,
        json!({"scope":"session","terms":["shared-needle-x"],"limit":20}),
    )
    .await
    .expect("the search succeeds");
    let hit = hits["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|item| hit_ref(item) == "m00002")
        .unwrap_or_else(|| panic!("the parallel assistant record hits: {hits}"));
    assert!(
        hit["identity"]["tool_name"].is_null(),
        "a mixed hit answers no top-level tool name: {hit}"
    );
    let snippets = hit["snippets"].as_array().expect("snippets");
    let names: std::collections::BTreeSet<&str> = snippets
        .iter()
        .filter_map(|snippet| snippet["tool_name"].as_str())
        .collect();
    assert_eq!(
        names.iter().copied().collect::<Vec<_>>(),
        vec!["file_read", "list_files"],
        "each snippet keeps its own tool attribution: {snippets:?}"
    );
}

/// P4: `tool_names` and `call_ids` given together must land on the SAME
/// call — here list_files is c1 and c2 is file_read, so no part
/// satisfies both filters at once and nothing hits, even though the
/// needle is present in both inputs.
#[tokio::test]
async fn p4_tool_and_call_filters_must_hit_same_call() {
    let env = make_env();
    append_parallel(
        env.fixture.host.context(),
        &[
            ("list_files", "c1", json!({"path": "/tmp/shared-needle-x"})),
            ("file_read", "c2", json!({"path": "/tmp/shared-needle-x"})),
        ],
        &[("c1", "plain list output"), ("c2", "plain read output")],
    );
    let hits = search(
        &env,
        json!({"scope":"session","terms":["shared-needle-x"],
            "filters":{"tool_names":["list_files"],"call_ids":["c2"]},"limit":20}),
    )
    .await
    .expect("the search succeeds");
    assert_eq!(
        hits["total"].as_u64().unwrap(),
        0,
        "the filters never combine across different calls: {hits}"
    );
    // Control: the matching pair (list_files AND c1) does hit.
    let control = search(
        &env,
        json!({"scope":"session","terms":["shared-needle-x"],
            "filters":{"tool_names":["list_files"],"call_ids":["c1"]},"limit":20}),
    )
    .await
    .expect("the control search succeeds");
    assert!(
        control["total"].as_u64().unwrap() >= 1,
        "the same call satisfying both filters hits: {control}"
    );
}

/// P4: `origins` separates runtime notices from the developer's own
/// words inside the same record_type — both are `user_input` records,
/// but the notice's origin is runtime_data. Misspelled values are
/// argument errors, never silent zero-hit filters.
#[tokio::test]
async fn p4_origins_filter_separates_runtime_notices() {
    let env = make_env();
    {
        let mut runtime = env.fixture.host.context().lock().unwrap();
        runtime
            .append_and_persist(&[
                ContextMessage {
                    origin: Origin::UserInput,
                    id: MessageId::new(0),
                    role: ContextRole::User,
                    blocks: vec![CanonicalBlock::Text {
                        text: "needle-origin-check 真实的用户原话".into(),
                    }],
                    provenance: None,
                    raw_payload: None,
                    metadata: Default::default(),
                },
                ContextMessage {
                    origin: Origin::RuntimeData,
                    id: MessageId::new(0),
                    role: ContextRole::User,
                    blocks: vec![CanonicalBlock::Text {
                        text: "[wiki] needle-origin-check updated to v0001".into(),
                    }],
                    provenance: None,
                    raw_payload: None,
                    metadata: Default::default(),
                },
            ])
            .unwrap();
    }
    let by_type = search(
        &env,
        json!({"scope":"session","terms":["needle-origin-check"],
            "filters":{"record_types":["user_input"]},"limit":20}),
    )
    .await
    .expect("the record_type search succeeds");
    assert_eq!(
        by_type["total"].as_u64().unwrap(),
        2,
        "record_type alone cannot separate the notice from the real input: {by_type}"
    );
    let real_only = search(
        &env,
        json!({"scope":"session","terms":["needle-origin-check"],
            "filters":{"record_types":["user_input"],"origins":["user_input"]},"limit":20}),
    )
    .await
    .expect("the origins search succeeds");
    assert_eq!(
        real_only["total"].as_u64().unwrap(),
        1,
        "only the real user input remains: {real_only}"
    );
    let hit = &real_only["items"][0];
    assert!(
        serde_json::to_string(hit)
            .unwrap()
            .contains("真实的用户原话"),
        "the surviving hit is the developer's own words: {hit}"
    );
    let notice_only = search(
        &env,
        json!({"scope":"session","terms":["needle-origin-check"],
            "filters":{"origins":["runtime_data"]},"limit":20}),
    )
    .await
    .expect("the runtime_data search succeeds");
    assert_eq!(
        notice_only["total"].as_u64().unwrap(),
        1,
        "the notice is the only runtime_data hit: {notice_only}"
    );
    assert!(
        serde_json::to_string(&notice_only["items"][0])
            .unwrap()
            .contains("[wiki]"),
        "the surviving hit is the notice: {}",
        notice_only["items"][0]
    );
    let error = tool(&env, "search_context")
        .execute(
            &json!({"scope":"session","terms":["needle-origin-check"],
                "filters":{"origins":["user_inptu"]}})
            .to_string(),
        )
        .await
        .expect_err("a misspelled origin never parses silently");
    assert!(
        matches!(error, crate::tool::ToolError::InvalidArguments(_)),
        "the misspelling is an argument error: {error:?}"
    );
}

// ── P4 review fixes: zero-allowed-part skip, per-result attribution,
// metadata/raw-only hit identity ──

/// A tool message carrying SEVERAL ToolResult blocks of different tools
/// in one message — legal by the canonical shape — optionally in the
/// reversed order.
fn multi_result_message(results: &[(&str, &str)]) -> ContextMessage {
    ContextMessage {
        origin: Origin::ToolOutput,
        id: MessageId::new(0),
        role: ContextRole::Tool,
        blocks: results
            .iter()
            .map(|(call_id, output)| CanonicalBlock::ToolResult {
                call_id: (*call_id).to_owned(),
                content: json!({"output": output}),
                is_error: None,
            })
            .collect(),
        provenance: None,
        raw_payload: None,
        metadata: Default::default(),
    }
}

/// Appends an assistant batch of calls and then ONE tool message
/// bundling all their results — the multi-result shape.
fn append_multi_result_batch(
    context: &crate::context::SharedContext,
    calls: &[(&str, &str, Value)],
    results: &[(&str, &str)],
) {
    let mut runtime = context.lock().unwrap();
    runtime
        .append_output(&[parallel_assistant(calls)], None)
        .unwrap();
    runtime
        .append_and_persist(&[multi_result_message(results)])
        .unwrap();
}

fn hit_refs(result: &Value) -> Vec<String> {
    result["items"]
        .as_array()
        .expect("items array")
        .iter()
        .map(|hit| hit["identity"]["ref"].as_str().unwrap().to_owned())
        .collect()
}

/// Review fix 1: when part filtering leaves NO allowed part, the whole
/// record drops out — the metadata identity and the empty raw envelope
/// must not keep it searchable. `tool_names=["list_files"]` together
/// with `call_ids=["c2"]` can never land on the same call.
#[tokio::test]
async fn p4fix_zero_allowed_parts_never_hit_through_metadata_or_raw() {
    let env = parallel_env();
    let filters = json!({"tool_names":["list_files"],"call_ids":["c2"]});
    // The metadata path: `tool_call` is the record_type of the parallel
    // assistant message — before the fix it matched the unscrubbed
    // identity JSON of a record that should have been skipped entirely.
    let metadata = search(
        &env,
        json!({"scope":"session","terms":["tool_call"],"fields":"readable_and_metadata",
               "filters": filters, "limit":20}),
    )
    .await
    .expect("the metadata search succeeds");
    assert!(
        !hit_refs(&metadata).contains(&"m00002".to_owned()),
        "no allowed part — the record is gone from metadata hits: {metadata}"
    );
    // The raw path: the pre-fix raw envelope of a fully disallowed
    // record serialized to `[]`, which a search for "[]" would match.
    let raw = search(
        &env,
        json!({"scope":"session","terms":["\\[\\]"],"include_raw_envelope":true,
               "filters": filters, "limit":20}),
    )
    .await
    .expect("the raw search succeeds");
    assert!(
        !hit_refs(&raw).contains(&"m00002".to_owned()),
        "no allowed part — the record is gone from raw hits: {raw}"
    );
    // Control: with filters that DO land on one call the record is
    // searchable again — the skip only fires when nothing is allowed.
    let control = search(
        &env,
        json!({"scope":"session","terms":["needle-input-path"],"filters":{"tool_names":["file_read"],"call_ids":["c2"]},"limit":20}),
    )
    .await
    .expect("the control search succeeds");
    assert!(
        hit_refs(&control).contains(&"m00002".to_owned()),
        "a consistent tool+call filter still hits: {control}"
    );
}

/// Review fix 3: metadata-only hits carry the SCRUBBED attribution of
/// the allowed parts — `c2` appears verbatim only inside the identity
/// JSON (as call_id), never in any readable text.
#[tokio::test]
async fn p4fix_metadata_only_hit_keeps_the_allowed_tools_name() {
    let env = parallel_env();
    let result = search(
        &env,
        json!({"scope":"session","terms":["c2"],"fields":"readable_and_metadata",
               "filters":{"tool_names":["file_read"]},"limit":20}),
    )
    .await
    .expect("the metadata-only search succeeds");
    let hit = result["items"]
        .as_array()
        .expect("items array")
        .iter()
        .find(|hit| hit["identity"]["ref"] == "m00002")
        .unwrap_or_else(|| panic!("the parallel assistant record hits: {result}"));
    assert_eq!(
        hit["identity"]["tool_name"].as_str(),
        Some("file_read"),
        "the scrubbed identity names the allowed tool — never the excluded sibling list_files: {hit}"
    );
    assert!(
        hit["snippets"]
            .as_array()
            .expect("snippets")
            .iter()
            .all(|snippet| snippet["part"].as_u64().unwrap_or(0) as usize >= usize::MAX - 1),
        "only the synthetic metadata snippet matched: {}",
        hit["snippets"]
    );
}

/// Review fix 3: a hit mixing a real tool part with metadata keeps the
/// single tool's name, and a hit exclusively inside the compact raw
/// envelope attributes to the allowed tool — both were mis-attributed
/// or dropped before the effective-identity fix.
#[tokio::test]
async fn p4fix_raw_only_and_mixed_hits_keep_the_allowed_tools_name() {
    let env = parallel_env();
    // `":"/` exists only in the COMPACT raw JSON serialization —
    // pretty-printed readable text renders `": /` with a space, no leaf
    // value carries the quotes, and the scrubbed identity has no such
    // sequence. This hit is raw-only.
    let raw_only = search(
        &env,
        json!({"scope":"session","terms":["\":\"/"],"include_raw_envelope":true,
               "filters":{"tool_names":["file_read"]},"limit":20}),
    )
    .await
    .expect("the raw-only search succeeds");
    let hit = raw_only["items"]
        .as_array()
        .expect("items array")
        .iter()
        .find(|hit| hit["identity"]["ref"] == "m00002")
        .unwrap_or_else(|| panic!("the raw envelope hits: {raw_only}"));
    assert_eq!(
        hit["identity"]["tool_name"].as_str(),
        Some("file_read"),
        "a raw-only hit answers the allowed tool, not the excluded sibling: {hit}"
    );
    // Mixed hit under match=all: `needle-input-path` lives only in the
    // file_read input leaf while `c2` lives only in the metadata
    // identity — BOTH must match, so the snippets must carry a real
    // file_read part fragment AND the metadata synthetic fragment, and
    // the top-level name must stay file_read.
    let mixed = search(
        &env,
        json!({"scope":"session","terms":["needle-input-path","c2"],"match":"all",
               "fields":"readable_and_metadata",
               "filters":{"tool_names":["file_read"]},"limit":20}),
    )
    .await
    .expect("the mixed search succeeds");
    let hit = mixed["items"]
        .as_array()
        .expect("items array")
        .iter()
        .find(|hit| hit["identity"]["ref"] == "m00002")
        .unwrap_or_else(|| panic!("the mixed hit exists: {mixed}"));
    let snippets = hit["snippets"].as_array().expect("snippets array");
    assert!(
        snippets
            .iter()
            .any(|snippet| snippet["part"].as_u64().unwrap_or(0) < 100
                && snippet["tool_name"] == "file_read"),
        "a real file_read part snippet is present: {}",
        hit["snippets"]
    );
    assert!(
        snippets
            .iter()
            .any(|snippet| snippet["part"].as_u64().unwrap_or(0) == usize::MAX as u64),
        "the metadata synthetic snippet is present: {}",
        hit["snippets"]
    );
    assert_eq!(
        hit["identity"]["tool_name"].as_str(),
        Some("file_read"),
        "part + metadata snippets of one tool keep that tool's name: {hit}"
    );
}

/// Review fix 2: ONE tool message bundling results of DIFFERENT tools —
/// in both orders. The ordinary result stays searchable under its own
/// attribution; the query tool's result is invisible in default search,
/// metadata view and raw envelope, without hiding its ordinary sibling.
#[tokio::test]
async fn p4fix_multi_result_message_attributes_and_filters_per_part() {
    for reversed in [false, true] {
        let env = make_env();
        let mut results = vec![("c1", "needle-multi-list"), ("c2", "needle-multi-query")];
        if reversed {
            results.reverse();
        }
        append_multi_result_batch(
            env.fixture.host.context(),
            &[
                ("list_files", "c1", json!({"path": "/tmp/multi"})),
                ("read_context", "c2", json!({"ref": "m00001"})),
            ],
            &results,
        );
        let order = if reversed { "reversed" } else { "forward" };
        // The ordinary result is found and attributed to list_files.
        let ordinary = search(
            &env,
            json!({"scope":"session","terms":["needle-multi-list"],"limit":20}),
        )
        .await
        .expect("the ordinary-result search succeeds");
        let hit = ordinary["items"]
            .as_array()
            .expect("items array")
            .iter()
            .find(|hit| hit["identity"]["ref"] == "m00003")
            .unwrap_or_else(|| panic!("{order}: the bundled result hits: {ordinary}"));
        assert_eq!(
            hit["identity"]["tool_name"].as_str(),
            Some("list_files"),
            "{order}: the visible half of the bundle attributes to list_files: {hit}"
        );
        // The query tool's half is invisible in every view — without
        // hiding the whole message.
        for (label, args) in [
            (
                "default",
                json!({"scope":"session","terms":["needle-multi-query"],"limit":20}),
            ),
            (
                "metadata",
                json!({"scope":"session","terms":["needle-multi-query"],"fields":"readable_and_metadata","limit":20}),
            ),
            (
                "raw",
                json!({"scope":"session","terms":["needle-multi-query"],"include_raw_envelope":true,"limit":20}),
            ),
        ] {
            let result = search(&env, args)
                .await
                .expect("the query-result search succeeds");
            assert!(
                !hit_refs(&result).contains(&"m00003".to_owned()),
                "{order}/{label}: the read_context half never leaks through {label}: {result}"
            );
        }
    }
}

/// Review fix 2: two ORDINARY tools bundled in one result message
/// filter per part without crosstalk — the file_read half cannot be
/// pulled in through the list_files filter and vice versa.
#[tokio::test]
async fn p4fix_multi_result_message_filters_two_ordinary_tools_per_part() {
    let env = make_env();
    append_multi_result_batch(
        env.fixture.host.context(),
        &[
            ("list_files", "c1", json!({"path": "/tmp/xtalk"})),
            ("file_read", "c2", json!({"path": "/tmp/xtalk-file"})),
        ],
        &[("c1", "needle-xtalk-list"), ("c2", "needle-xtalk-read")],
    );
    // Filtering by list_files: the file_read needle cannot hit.
    let filtered = search(
        &env,
        json!({"scope":"session","terms":["needle-xtalk-read"],"filters":{"tool_names":["list_files"]},"limit":20}),
    )
    .await
    .expect("the filtered search succeeds");
    assert!(
        !hit_refs(&filtered).contains(&"m00003".to_owned()),
        "the file_read half does not leak through the list_files filter: {filtered}"
    );
    // The allowed half still hits under the same filter, attributed.
    let allowed = search(
        &env,
        json!({"scope":"session","terms":["needle-xtalk-list"],"filters":{"tool_names":["list_files"]},"limit":20}),
    )
    .await
    .expect("the allowed search succeeds");
    let hit = allowed["items"]
        .as_array()
        .expect("items array")
        .iter()
        .find(|hit| hit["identity"]["ref"] == "m00003")
        .unwrap_or_else(|| panic!("the list_files half hits: {allowed}"));
    assert_eq!(
        hit["identity"]["tool_name"].as_str(),
        Some("list_files"),
        "the allowed half attributes to list_files: {hit}"
    );
    // call_ids must land on the same call as tool_names: c2 is
    // file_read's call, so filtering list_files+c2 excludes both parts.
    let cross = search(
        &env,
        json!({"scope":"session","terms":["needle-xtalk"],"filters":{"tool_names":["list_files"],"call_ids":["c2"]},"limit":20}),
    )
    .await
    .expect("the cross search succeeds");
    assert!(
        !hit_refs(&cross).contains(&"m00003".to_owned()),
        "tool and call filters must hit the same call — here neither part is allowed: {cross}"
    );
    // Both halves attribute to their own call in an unfiltered search —
    // the snippets carry per-part owner keys.
    let unfiltered = search(
        &env,
        json!({"scope":"session","terms":["needle-xtalk-read"],"limit":20}),
    )
    .await
    .expect("the unfiltered search succeeds");
    let hit = unfiltered["items"]
        .as_array()
        .expect("items array")
        .iter()
        .find(|hit| hit["identity"]["ref"] == "m00003")
        .unwrap_or_else(|| panic!("the file_read half hits unfiltered: {unfiltered}"));
    assert_eq!(
        hit["identity"]["tool_name"].as_str(),
        Some("file_read"),
        "the hit of one tool's snippets attributes to that tool: {hit}"
    );
    assert!(
        hit["snippets"]
            .as_array()
            .expect("snippets")
            .iter()
            .any(|s| s["tool_name"] == "file_read"),
        "the snippet carries its own per-part owner: {}",
        hit["snippets"]
    );
}

/// Review follow-up: an assistant message mixing explanatory Text with
/// ToolUse parts attributes honestly — a hit of only the text or only
/// the metadata never claims the one tool, while a hit of the tool's
/// own content still does.
#[tokio::test]
async fn p4fix_text_only_hit_on_mixed_assistant_clears_tool_name() {
    let env = make_env();
    {
        let mut runtime = env.fixture.host.context().lock().unwrap();
        runtime
            .append_output(
                &[ContextMessage {
                    origin: Origin::ModelOutput,
                    id: MessageId::new(0),
                    role: ContextRole::Assistant,
                    blocks: vec![
                        CanonicalBlock::Text {
                            text: "assistant-only-needle".into(),
                        },
                        CanonicalBlock::ToolUse {
                            name: "file_read".into(),
                            call_id: "c1".into(),
                            input: json!({"path": "tool-only-needle"}),
                        },
                    ],
                    provenance: Some(ContextProvenance {
                        provider: "anthropic_messages".into(),
                        item_type: Some("message".into()),
                    }),
                    raw_payload: None,
                    metadata: Default::default(),
                }],
                None,
            )
            .unwrap();
    }
    // Text-only hit: the explanatory text belongs to no call, so the
    // answer must not claim file_read.
    let text_hit = search(
        &env,
        json!({"scope":"session","terms":["assistant-only-needle"],"limit":20}),
    )
    .await
    .expect("the text-only search succeeds");
    let hit = text_hit["items"]
        .as_array()
        .expect("items array")
        .iter()
        .find(|hit| hit["identity"]["ref"] == "m00002")
        .unwrap_or_else(|| panic!("the text hit exists: {text_hit}"));
    assert!(
        hit["identity"]["tool_name"].is_null(),
        "a text-only hit on a mixed record answers no tool: {hit}"
    );
    assert!(
        hit["identity"]["call_id"].is_null(),
        "a text-only hit answers no call either: {hit}"
    );
    // Metadata-only hit: `tool_call` matches only inside the identity
    // JSON of the mixed record — same null attribution.
    let metadata_hit = search(
        &env,
        json!({"scope":"session","terms":["tool_call"],"fields":"readable_and_metadata","limit":20}),
    )
    .await
    .expect("the metadata search succeeds");
    let hit = metadata_hit["items"]
        .as_array()
        .expect("items array")
        .iter()
        .find(|hit| hit["identity"]["ref"] == "m00002")
        .unwrap_or_else(|| panic!("the metadata hit exists: {metadata_hit}"));
    assert!(
        hit["identity"]["tool_name"].is_null(),
        "a metadata-only hit on a mixed record answers no tool: {hit}"
    );
    // Positive control: the tool input content still attributes.
    let tool_hit = search(
        &env,
        json!({"scope":"session","terms":["tool-only-needle"],"limit":20}),
    )
    .await
    .expect("the tool-content search succeeds");
    let hit = tool_hit["items"]
        .as_array()
        .expect("items array")
        .iter()
        .find(|hit| hit["identity"]["ref"] == "m00002")
        .unwrap_or_else(|| panic!("the tool hit exists: {tool_hit}"));
    assert_eq!(
        hit["identity"]["tool_name"].as_str(),
        Some("file_read"),
        "a hit of the tool's own content still attributes: {hit}"
    );
}
