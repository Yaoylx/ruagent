//! Hostless regression evidence for `worker/activity` (iphone-loading-
//! design-20261203 §6): every cross-page request runs through the REAL
//! production server-side pipeline `activity_pipeline` — the same
//! function the RPC handler drives — with the same membership source
//! shape, the same host-side anchor admission (`anchor_entry`, what the
//! real host's `lookback_entry` wraps), the same per-blocking-closure
//! admission ticket shape, and full conversion to the wire response on
//! every request. Between requests NOTHING survives except the JSON of
//! the wire responses and the paging cursor: no outcome, no generation,
//! no entry — the exact discipline of the real RPC. The host emulation
//! is a bare entry table and a counter ticket (it counts so close-
//! ordering can be observed); there is no session host, no runtime, no
//! daemon, no device, no network and no subprocess anywhere.
//!
//! Every concurrency step is explicit and one-way: leaders and
//! followers are driven through the real entry claim, polls are single
//! `poll_once` observations of ready work, publications are single
//! explicit acts. Nothing sleeps, retries, or waits on another party;
//! `timeout` appears exactly once as a failure surface for what must
//! already be complete — it never synchronizes anything.

use crate::context::exchange::{Message, MessageContent, Role, ToolCall, canonical_from_messages};
use crate::project::{ProjectIdentity, RuagentPaths};
use crate::worker::lookback::cache::{ActivityRegistry, Built, Entry, Generation};
use crate::worker::membership::TaskMembership;
use crate::worker::task::{WorkTaskRecord, WorkTaskStatus, WorkTaskStore};
use crate::worker::{CheckoutMode, WorkRequest, WorkerSession};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------- harness

struct Fx {
    tree: crate::testing::util::TempTree,
    project_root: PathBuf,
    paths: RuagentPaths,
    project: ProjectIdentity,
    server: Arc<crate::app_server::server::Server>,
}

impl Fx {
    fn new() -> Self {
        let tree = crate::testing::util::TempTree::unique("worker-activity");
        let home = tree.path().join("home");
        let project_root = tree.path().join("project");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project_root).unwrap();
        // Canonicalized like production discovery: /tmp is a symlink
        // chain on macOS and the record identity compares canonical
        // roots.
        let project_root = std::fs::canonicalize(&project_root).unwrap();
        let paths = RuagentPaths::from_root_for_test(home);
        let project = ProjectIdentity::from_recorded_root(&project_root, true).unwrap();
        let server = Arc::new(crate::app_server::server::Server::new(paths.clone()));
        Self {
            tree,
            project_root,
            paths,
            project,
            server,
        }
    }

    fn registry(&self) -> Arc<ActivityRegistry> {
        Arc::clone(&self.server.activity)
    }

    fn task_dir(&self) -> PathBuf {
        self.paths.task_dir(&self.project)
    }

    fn task_file(&self, task_id: &str) -> PathBuf {
        self.task_dir().join(format!("{task_id}.json"))
    }

    fn received_file(&self, task_id: &str) -> PathBuf {
        self.task_dir()
            .join(format!("{task_id}.received"))
            .join("content.jsonl")
    }

    fn grok_file(&self, task_id: &str) -> PathBuf {
        self.task_dir().join(format!("{task_id}.grok.events.jsonl"))
    }

    fn store(&self, session: uuid::Uuid) -> WorkTaskStore {
        WorkTaskStore::open(&self.paths, self.project.clone(), Some(session.to_string())).unwrap()
    }

    /// A task record created through the real store, owned by `session`.
    fn create(&self, task_id: &str, session: uuid::Uuid) {
        self.store(session)
            .create_pending(&WorkRequest {
                worker_profile: Some("profile".into()),
                pi_operation: Default::default(),
                task_id: task_id.into(),
                prompt: "p".into(),
                cwd: self.project_root.clone(),
                session_cwd: None,
                session: WorkerSession::New {
                    session_id: session,
                },
                checkout_mode: CheckoutMode::CurrentDirectory,
                baseline: None,
                system_prompt: None,
                rules_hash: None,
            })
            .unwrap();
    }

    /// Mutates a record through the real load/atomic-write path.
    fn mutate(&self, task_id: &str, mutation: impl FnOnce(&mut WorkTaskRecord)) {
        let probe = WorkTaskStore::read_only(&self.paths, self.project.clone());
        let mut record = probe.load(task_id).unwrap().unwrap();
        mutation(&mut record);
        crate::persist::atomic_write(
            &self.task_file(task_id),
            &serde_json::to_string_pretty(&record).unwrap(),
        )
        .unwrap();
    }

    /// A running codex task: backend state, owner and attempt exactly
    /// like a real claim wrote them.
    fn running_codex(&self, task_id: &str) {
        self.mutate(task_id, |record| {
            record.backend = crate::worker::task::BackendField(Some(
                crate::worker::task::BackendState::Codex(Box::default()),
            ));
            record.owner_run_id = Some("run-1".into());
            record.attempt = 1;
            record.status = WorkTaskStatus::Running;
        });
    }

    /// The private flat cache root of this server.
    fn cache_root(&self) -> PathBuf {
        self.paths.root().join("cache").join("worker-activity")
    }
}

/// The host emulation: ONLY the pieces the pipeline drives, of the same
/// shapes — the entry table the real host anchors through
/// `lookback_entry` (same `anchor_entry` mechanics, same
/// task-id-keyed mutex table), and a counted admission ticket standing
/// in for the live-op ticket (it counts so tests observe that each
/// request's blocking work really holds admission; it gates nothing).
/// `close` is the real close discipline: the table is dropped, and
/// with it every anchor this host held.
struct HostEmu {
    entries: Arc<Mutex<HashMap<String, Arc<Entry>>>>,
    live: Arc<AtomicUsize>,
}

impl HostEmu {
    fn new() -> Self {
        Self {
            entries: Arc::new(Mutex::new(HashMap::new())),
            live: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// The real close discipline of `SessionHost::close_with_outcome`:
    /// the host's entry table is dropped. In-flight work holding its
    /// own cloned Arcs finishes first in production (the tickets); here
    /// there is none in flight because tests advance one step at a time.
    fn close(self) -> Arc<AtomicUsize> {
        self.live.clone()
    }
}

/// The counted ticket: same role as the live-op ticket — held by the
/// blocking closure from enqueue to exit, dropping when the work ends.
struct CountedTicket(Arc<AtomicUsize>);

impl Drop for CountedTicket {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn admit(
    host: &HostEmu,
) -> impl Fn() -> Result<CountedTicket, crate::protocol::RpcError> + Send + Sync + 'static {
    let live = Arc::clone(&host.live);
    move || {
        live.fetch_add(1, Ordering::SeqCst);
        Ok(CountedTicket(Arc::clone(&live)))
    }
}

/// The runtime every async pipeline runs on: current-thread, created
/// per test, never shared.
fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// One request through the REAL production pipeline — the same function
/// the RPC handler drives — with full conversion to the wire response.
/// Returns the wire result as a JSON VALUE: nothing else survives the
/// call — no outcome, no generation, no entry — the exact discipline
/// of the real RPC, so continuity across pages can only come from the
/// production anchoring.
fn rpc_page(
    rt: &tokio::runtime::Runtime,
    fx: &Fx,
    host: &HostEmu,
    membership: TaskMembership,
    task_id: &str,
    before: Option<u64>,
    max_bytes: Option<u64>,
) -> Result<Value, crate::protocol::RpcError> {
    let registry = fx.registry();
    let entries = {
        let table = Arc::clone(&host.entries);
        let registry = Arc::clone(&registry);
        let key = fx.project.key.clone();
        move |task: &str| {
            crate::worker::lookback::cache::anchor_entry(&table, &registry, &key, task)
        }
    };
    let membership_source = move || Ok(membership);
    let result = rt.block_on(crate::app_server::handlers::workers::activity_pipeline(
        registry,
        fx.project.clone(),
        entries,
        membership_source,
        admit(host),
        task_id,
        before,
        max_bytes.unwrap_or(crate::worker::lookback::derived::PAGE_MAX_BYTES as u64),
    ));
    result.map(|wire| serde_json::to_value(&wire).unwrap())
}

fn text_message(text: &str) -> Value {
    json!({"jsonrpc":"2.0","method":"session/update","params":{"update":{
        "sessionUpdate":"agent_message_chunk",
        "content":{"type":"text","text":text},
    }}})
}

/// One `received` line encoded exactly like `WorkTaskStore::save_received`.
fn received_event(prompt: bool, message: Value) -> String {
    let mut line = crate::worker::task::encode_received_line(&json!({
        "field": "event",
        "value": {"prompt": prompt, "message": message},
    }));
    line.push('\n');
    line
}

fn write_source(path: &std::path::Path, bytes: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn append_source(path: &std::path::Path, bytes: &str) {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(bytes.as_bytes()).unwrap();
    file.sync_data().unwrap();
}

/// A real `TaskMembership` the way the production host produces it —
/// built from a real `ContextRuntime` (never a host): lineage set like
/// the session's own, the `work_agent` tool call appended into the
/// real canonical message stream, sources mounted at the real store.
fn membership(fx: &Fx, lineage: &[uuid::Uuid], called: &[&str]) -> TaskMembership {
    // One directory per membership journal: test data hygiene only.
    // The earlier claim that same-stem siblings collapse onto one
    // shared `<stem>.write.lock` does not hold — `with_extension`
    // keeps the full file stem, so each journal already had its own
    // lock file; the real root cause of the parallel-run flakiness
    // seen here was never identified.
    let context_dir = fx.tree.path().join(format!("ctx-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&context_dir).unwrap();
    let context_path = context_dir.join("context.jsonl");
    let mut runtime = crate::context::runtime::ContextRuntime::open(&context_path).unwrap();
    runtime.mount_sources(fx.paths.clone(), fx.project.clone());
    runtime.set_session_lineage(lineage.iter().map(|id| id.to_string()).collect());
    for task_id in called {
        let message = Message {
            role: Role::Assistant,
            content: MessageContent::ToolCall(ToolCall {
                id: format!("call-{task_id}"),
                name: "work_agent".into(),
                arguments: json!({"task_id": task_id, "prompt": "p"}).to_string(),
            }),
        };
        runtime
            .append_output(&canonical_from_messages(&[message], 0).unwrap(), None)
            .unwrap();
    }
    runtime.task_membership(Vec::new())
}

/// Drives one explicit leader position of the real entry: minting
/// first when the claim says there is no anchored generation, then
/// leading exactly like the production first pass does. Pure test
/// sequencing — the same two steps `activity_first_pass` performs,
/// never any waiting.
fn lead_of(
    fx: &Fx,
    entry: &Arc<Entry>,
    task_id: &str,
) -> (
    Arc<Generation>,
    Arc<crate::worker::lookback::cache::SharedBuild>,
) {
    use crate::worker::lookback::cache::Claim;
    match entry.claim() {
        Claim::Leader(generation, shared) => (generation, shared),
        Claim::Mint(shared) => {
            let generation = entry
                .mint(&fx.registry().paths, task_id)
                .expect("the test cache root mints");
            (generation, shared)
        }
        other => panic!("expected a leader position, got {other:?}"),
    }
}

// ------------------------------------------------------------- tests

/// The cross-page continuity suite, run at wire level: a backwards
/// walk through REAL pages — budget F, the tightest legal one, so the
/// fixture provably spans at least three — every single request
/// through the real production pipeline and converted to the real
/// wire response, nothing retained between requests except the JSON
/// values and the paging cursor. Proves: one identical derived
/// identity across all pages of one host's walk (the host anchors),
/// byte-exact contiguous reassembly of the committed facts, no path
/// ever published on the wire, and — because the later pages are
/// incremental by construction — a follow-up white-box pass through
/// the same anchor proves ZERO re-read of the committed source lines
/// and exactly-new-bytes reads after an append.
#[test]
fn three_wire_pages_share_one_derived_and_reassemble_byte_exact() {
    let fx = Fx::new();
    let rt = runtime();
    let session = uuid::Uuid::new_v4();
    fx.create("page", session);
    fx.running_codex("page");
    // Three large events so the derived generation spans several
    // pages even at the maximum budget — and far more at the tightest
    // legal one this test actually uses.
    write_source(
        &fx.received_file("page"),
        &format!(
            "{}{}{}",
            received_event(
                true,
                text_message(&format!("alphauniq{}", "x".repeat(20_000)))
            ),
            received_event(
                true,
                text_message(&format!("betauniq{}", "y".repeat(20_000)))
            ),
            received_event(
                true,
                text_message(&format!("gammauniq{}", "z".repeat(20_000)))
            ),
        ),
    );
    let host = HostEmu::new();
    let member = || {
        membership(
            &fx,
            &[session],
            &[
                "page", "term", "shared", "fail", "sf", "permits", "pending", "empty", "gapped",
                "stopped",
            ],
        )
    };
    // The tightest legal budget F: fragment lines are at most F, so
    // one page can carry as little as a single line — the walk MUST
    // span several pages or the test is vacuous.
    let budget = crate::worker::lookback::derived::FRAGMENT_LINE_BYTES as u64;

    // Backwards wire walk to the start of the file, each page an
    // independent wire request; nothing but the JSON and the cursor
    // crosses between. The step count is bounded by construction: a
    // non-final page is never empty, so a stalled walk fails the
    // assertion instead of looping.
    let mut before: Option<u64> = None;
    let mut pages: Vec<Value> = Vec::new();
    let mut image: Vec<(u64, String)> = Vec::new();
    loop {
        let wire = rpc_page(&rt, &fx, &host, member(), "page", before, Some(budget))
            .expect("page answers");
        let b = wire["b"].as_u64().unwrap();
        let e = wire["e"].as_u64().unwrap();
        assert_eq!(
            e,
            before.unwrap_or(wire["end"].as_u64().unwrap()),
            "cursor contract"
        );
        let mut position = b;
        let mut page_bytes = 0u64;
        let mut page_image = String::new();
        for line in wire["lines"].as_array().unwrap() {
            assert_eq!(
                line["position"].as_u64().unwrap(),
                position,
                "contiguous lines"
            );
            let raw = line["raw"].as_str().unwrap();
            assert!(raw.ends_with('\n'), "every fragment is one whole line");
            assert!(raw.len() <= crate::worker::lookback::derived::FRAGMENT_LINE_BYTES);
            position += raw.len() as u64;
            page_bytes += raw.len() as u64;
            page_image.push_str(raw);
        }
        assert_eq!(position, e, "page end after the last line");
        assert!(page_bytes <= budget, "the page never exceeds the budget");
        if b != 0 {
            assert!(
                !wire["lines"].as_array().unwrap().is_empty(),
                "a non-final page is never empty"
            );
        }
        image.push((b, page_image));
        pages.push(wire.clone());
        assert!(
            pages.len() <= 64,
            "the walk advances or fails — never loops"
        );
        if b == 0 {
            break;
        }
        before = Some(b);
    }
    assert!(
        pages.len() >= 3,
        "the fixture must genuinely span at least three pages at budget F, got {}",
        pages.len()
    );

    // Reassemble and compare byte-exact against the facts the fixture
    // wrote — decoded through the real wire fragment schema, never
    // letter arithmetic.
    image.sort_by_key(|(b, _)| *b);
    let reassembled: String = image.iter().map(|(_, s)| s.as_str()).collect();
    for fact in ["alphauniq", "betauniq", "gammauniq"] {
        assert!(reassembled.contains(fact), "fact missing: {fact}");
        assert_eq!(
            reassembled.matches(fact).count(),
            1,
            "exactly one copy of {fact}"
        );
    }
    let alpha = format!("alphauniq{}", "x".repeat(20_000));
    let beta = format!("betauniq{}", "y".repeat(20_000));
    let gamma = format!("gammauniq{}", "z".repeat(20_000));
    let mut entries: std::collections::BTreeMap<u64, Vec<(u64, u64, String)>> =
        std::collections::BTreeMap::new();
    for line in reassembled.lines() {
        if line.is_empty() {
            continue;
        }
        let fragment: Value =
            serde_json::from_str(line).expect("every line is valid fragment JSON");
        entries
            .entry(fragment["o"].as_u64().unwrap())
            .or_default()
            .push((
                fragment["u"].as_u64().unwrap(),
                fragment["i"].as_u64().unwrap(),
                fragment["d"].as_str().unwrap().to_owned(),
            ));
    }
    let decoded: Vec<String> = entries
        .into_values()
        .map(|mut fragments| {
            fragments.sort();
            let mut by_unit: std::collections::BTreeMap<u64, Vec<(u64, String)>> =
                std::collections::BTreeMap::new();
            for (u, i, d) in fragments {
                by_unit.entry(u).or_default().push((i, d));
            }
            let mut text = String::new();
            for (_, mut unit) in by_unit {
                unit.sort();
                for (position, (i, d)) in unit.into_iter().enumerate() {
                    assert_eq!(i, position as u64, "contiguous fragments inside one unit");
                    text.push_str(&d);
                }
            }
            text
        })
        .collect();
    let merged: String = decoded.concat();
    let expected = format!("{alpha}{beta}{gamma}");
    assert_eq!(
        merged.len(),
        expected.len(),
        "total decoded bytes match the originals exactly"
    );
    assert_eq!(merged, expected, "byte-exact content across the wire walk");

    // THE continuity fact: one identical derived identity across every
    // page of the walk. Also: nothing path-shaped anywhere on the wire.
    let derived: Vec<&str> = pages
        .iter()
        .map(|w| w["derived"].as_str().unwrap())
        .collect();
    assert!(
        derived.windows(2).all(|pair| pair[0] == pair[1]),
        "pages of one host's walk share one derived generation: {derived:?}"
    );
    assert!(
        uuid::Uuid::parse_str(derived[0]).is_ok(),
        "opaque uuid identity"
    );
    for wire in &pages {
        let text = serde_json::to_string(wire).unwrap();
        assert!(
            !text.contains(&fx.tree.path().to_string_lossy().to_string()),
            "no local path ever published"
        );
    }

    // The white-box cross-check through the SAME production anchor the
    // wire pages used: build once more and the committed lines are
    // never re-read — zero bytes — because nothing was appended.
    let entry = crate::worker::lookback::cache::anchor_entry(
        &host.entries,
        &fx.registry(),
        &fx.project.key,
        "page",
    );
    let (generation, shared) = lead_of(&fx, &entry, "page");
    let step =
        crate::worker::lookback::cache::run_build(&generation, &fx.project, &fx.registry().paths)
            .unwrap();
    assert_eq!(
        step.bytes_read, 0,
        "zero re-read of the committed lines — the state and the writer are stateful"
    );
    entry.finish_build(
        &shared,
        Ok(Arc::new(Built {
            generation: Arc::clone(&generation),
            step,
        })),
    );

    // Append exactly one event of known length and rebuild: the bytes
    // read are EXACTLY the appended suffix, never the committed lines.
    let added = received_event(true, text_message("third"));
    append_source(&fx.received_file("page"), &added);
    let (generation, shared) = lead_of(&fx, &entry, "page");
    let step =
        crate::worker::lookback::cache::run_build(&generation, &fx.project, &fx.registry().paths)
            .unwrap();
    assert_eq!(
        step.bytes_read,
        added.len() as u64,
        "only the appended bytes are ever read: {} vs {}",
        step.bytes_read,
        added.len()
    );
    entry.finish_build(
        &shared,
        Ok(Arc::new(Built {
            generation: Arc::clone(&generation),
            step,
        })),
    );

    // A fresh wire page now carries the appended fact on the SAME
    // derived identity — the generation was never swapped.
    let wire = rpc_page(&rt, &fx, &host, member(), "page", None, Some(budget)).expect("page");
    assert_eq!(
        wire["derived"].as_str().unwrap(),
        derived[0],
        "same generation after the append"
    );
    let text = serde_json::to_string(&wire).unwrap();
    assert!(text.contains("third"), "the appended fact is visible");
}

/// Terminal freeze at wire level: once the real terminal event lands,
/// the generation freezes; later wire pages hit it WITHOUT ANY further
/// builds — proven beyond doubt by DELETING the source and the record
/// content becoming irrelevant: the frozen pages still answer byte-
/// identical content on the same derived identity.
#[test]
fn terminal_pages_never_touch_the_source_again() {
    let fx = Fx::new();
    let rt = runtime();
    let session = uuid::Uuid::new_v4();
    fx.create("term", session);
    fx.running_codex("term");
    write_source(
        &fx.received_file("term"),
        &received_event(true, text_message("frozen fact")),
    );
    // The terminal proof is the RECORD's status (design §1): mutate it
    // through the real record path like the real completion write did.
    fx.mutate("term", |record| record.status = WorkTaskStatus::Completed);
    let host = HostEmu::new();
    let member = || {
        membership(
            &fx,
            &[session],
            &[
                "page", "term", "shared", "fail", "sf", "permits", "pending", "empty", "gapped",
                "stopped",
            ],
        )
    };
    let first = rpc_page(&rt, &fx, &host, member(), "term", None, None).expect("first page");
    assert!(
        first["complete"].as_bool().unwrap(),
        "the terminal event froze the build"
    );

    // Delete the source entirely. If any later request rebuilt, the
    // missing source would change the flags and content — instead the
    // frozen hit answers byte-identically.
    std::fs::remove_file(fx.received_file("term")).unwrap();
    let second = rpc_page(&rt, &fx, &host, member(), "term", None, None).expect("frozen page");
    assert_eq!(
        serde_json::to_string(&first).unwrap(),
        serde_json::to_string(&second).unwrap(),
        "frozen pages are byte-identical, the source never touched again"
    );
    assert!(!second["sourceMissing"].as_bool().unwrap());
}

/// Close and reopen: the host's close drops its anchor table, so the
/// next wire request mints a NEW generation identity (and must rebuild
/// it — the source is re-read once). A second host of the same server
/// sharing the same task keeps its OWN lifecycle: closing one does not
/// disturb the other, because the registry holds only weak references.
#[test]
fn close_releases_and_two_hosts_have_independent_lifecycles() {
    let fx = Fx::new();
    let rt = runtime();
    let session = uuid::Uuid::new_v4();
    let fork = uuid::Uuid::new_v4();
    fx.create("shared", session);
    fx.running_codex("shared");
    write_source(
        &fx.received_file("shared"),
        &received_event(true, text_message("shared fact")),
    );
    // The parent owns the task; the fork is in the same lineage chain,
    // so both hosts are members through the real rule.
    let member = || membership(&fx, &[session, fork], &["shared"]);
    let parent = HostEmu::new();
    let forked = HostEmu::new();

    let p1 = rpc_page(&rt, &fx, &parent, member(), "shared", None, None).expect("parent page");
    let f1 = rpc_page(&rt, &fx, &forked, member(), "shared", None, None).expect("fork page");
    assert_eq!(
        p1["derived"].as_str().unwrap(),
        f1["derived"].as_str().unwrap(),
        "two authorized hosts of one server share one generation"
    );

    // Close the fork: the parent's generation is undisturbed.
    drop(forked.close());
    let p2 =
        rpc_page(&rt, &fx, &parent, member(), "shared", None, None).expect("parent still warm");
    assert_eq!(
        p2["derived"].as_str().unwrap(),
        p1["derived"].as_str().unwrap()
    );

    // Close the parent too: now NO host anchors the generation, so the
    // registry's weak reference is dead and a reopened host mints a NEW
    // identity — proven by uuid inequality and the one-time rebuild.
    drop(parent.close());
    let reopened = HostEmu::new();
    let r1 = rpc_page(&rt, &fx, &reopened, member(), "shared", None, None).expect("reopen");
    assert_ne!(
        r1["derived"].as_str().unwrap(),
        p1["derived"].as_str().unwrap(),
        "reopen after full close re-uuids: the OS generation is gone"
    );
    let r2 = rpc_page(&rt, &fx, &reopened, member(), "shared", None, None).expect("reopen warm");
    assert_eq!(
        r2["derived"].as_str().unwrap(),
        r1["derived"].as_str().unwrap(),
        "the reopened host anchors its own generation incrementally"
    );
    let text = serde_json::to_string(&r2).unwrap();
    assert!(text.contains("shared fact"), "rebuilt content is correct");
}

/// Failed incremental builds unanchor: readers already holding a page
/// of the successful era keep the old end and the committed prefix
/// (independently paginated, forever valid); the next request mints a
/// NEW generation that rebuilds everything from the start.
#[test]
fn failed_build_unanchors_and_readers_keep_the_committed_prefix() {
    let fx = Fx::new();
    let rt = runtime();
    let session = uuid::Uuid::new_v4();
    fx.create("fail", session);
    fx.running_codex("fail");
    write_source(
        &fx.received_file("fail"),
        &received_event(true, text_message("committed prefix")),
    );
    let host = HostEmu::new();
    let member = || {
        membership(
            &fx,
            &[session],
            &[
                "page", "term", "shared", "fail", "sf", "permits", "pending", "empty", "gapped",
                "stopped",
            ],
        )
    };
    let ok = rpc_page(&rt, &fx, &host, member(), "fail", None, None).expect("first build");
    let committed_end = ok["end"].as_u64().unwrap();

    // Emulate exactly what a live page closure holds — nothing more:
    // the generation handle, captured through the host's own entry,
    // the way the real second blocking closure holds it.
    let entry = crate::worker::lookback::cache::anchor_entry(
        &host.entries,
        &fx.registry(),
        &fx.project.key,
        "fail",
    );
    let old_generation: Arc<Generation> = {
        let state = crate::worker::lookback::cache::anchor_of(&entry);
        state.expect("the successful build anchored")
    };

    // Break the source so the incremental rebuild FAILS (a directory
    // where the file must be — the real failure class, no test hook).
    std::fs::remove_file(fx.received_file("fail")).unwrap();
    std::fs::create_dir_all(fx.received_file("fail")).unwrap();
    let error = rpc_page(&rt, &fx, &host, member(), "fail", None, None)
        .expect_err("the incremental rebuild fails");
    assert_eq!(error.code, -32000, "kernel class error on the wire");

    // The captured reader of the successful era still reads the old
    // committed prefix, forever valid at the old end.
    let mut replay = crate::worker::lookback::derived::ReverseReader::new(Arc::clone(
        old_generation.file_for_test(),
    ));
    let page = replay
        .paginate(
            committed_end,
            None,
            crate::worker::lookback::derived::PAGE_MAX_BYTES as u64,
        )
        .expect("old pages remain valid");
    let text: Vec<u8> = page.lines.iter().flat_map(|l| l.raw.clone()).collect();
    assert!(
        String::from_utf8_lossy(&text).contains("committed prefix"),
        "old readers keep the committed prefix"
    );

    // Repair and request again: a NEW generation minted fresh — uuid
    // inequality is the whole proof of unanchoring — rebuilt from zero.
    std::fs::remove_dir(fx.received_file("fail")).unwrap();
    write_source(
        &fx.received_file("fail"),
        &format!(
            "{}{}",
            received_event(true, text_message("committed prefix")),
            received_event(true, text_message("after repair")),
        ),
    );
    let repaired =
        rpc_page(&rt, &fx, &host, member(), "fail", None, None).expect("repair rebuilds");
    assert_ne!(
        repaired["derived"].as_str().unwrap(),
        ok["derived"].as_str().unwrap(),
        "failure unanchored: the next generation is fresh"
    );
    let text = serde_json::to_string(&repaired).unwrap();
    assert!(
        text.contains("after repair"),
        "the fresh generation carries everything"
    );
}

/// The singleflight mechanics, explicit: leader and follower claims
/// driven by hand through the real entry — one manual poll observing
/// the follower PENDING before publication, one explicit publish, one
/// manual poll observing readiness. No threads wait on each other, no
/// channels, no sleeps. Also proven: a dropped in-flight request does
/// not lose the build — the blocking work runs to completion inside
/// its own closure regardless of the awaiting frontend.
#[test]
fn singleflight_mechanics_explicit_and_abandoned_requests_still_build() {
    let fx = Fx::new();
    let rt = runtime();
    let session = uuid::Uuid::new_v4();
    fx.create("sf", session);
    fx.running_codex("sf");
    write_source(
        &fx.received_file("sf"),
        &received_event(true, text_message("singleflight fact")),
    );
    let entry = crate::worker::lookback::cache::anchor_entry(
        &Arc::new(Mutex::new(HashMap::new())),
        &fx.registry(),
        &fx.project.key,
        "sf",
    );

    // Explicit leader position (minting first, exactly like the
    // production first pass), then the follower claim of the SAME entry.
    use crate::worker::lookback::cache::Claim;
    let (generation, shared) = lead_of(&fx, &entry, "sf");
    let follower = entry.claim();
    let Claim::Follower(followed) = follower else {
        panic!("the second claim must follow the in-flight build: {follower:?}");
    };
    assert!(
        Arc::ptr_eq(&shared, &followed),
        "one shared slot for everyone"
    );

    // One manual poll: the follower's wait is PENDING before any
    // publication — enrollment happened before the check, so no missed
    // wakeup is possible by construction.
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};
    let mut waiting = pin!(followed.wait());
    assert!(
        matches!(
            waiting
                .as_mut()
                .poll(&mut Context::from_waker(&Waker::noop())),
            Poll::Pending
        ),
        "the follower waits — exactly one manual poll, no spinning"
    );

    // The leader builds and publishes ONCE, explicitly.
    let step =
        crate::worker::lookback::cache::run_build(&generation, &fx.project, &fx.registry().paths)
            .unwrap();
    let built = Arc::new(Built {
        generation: Arc::clone(&generation),
        step,
    });
    entry.finish_build(&shared, Ok(Arc::clone(&built)));

    // One manual poll again: the shared outcome is ready, and it IS
    // the leader's build — same generation, same step.
    match waiting
        .as_mut()
        .poll(&mut Context::from_waker(&Waker::noop()))
    {
        Poll::Ready(Ok(shared_built)) => {
            assert!(Arc::ptr_eq(&shared_built.generation, &generation));
        }
        other => panic!("the follower must observe the publication: {other:?}"),
    }

    // After publication the slot freed: the next claim leads a fresh
    // incremental build of the SAME anchored generation.
    let again = entry.claim();
    let Claim::Leader(next_generation, next_shared) = again else {
        panic!("the slot freed, so an incomplete generation leads again: {again:?}");
    };
    assert!(
        Arc::ptr_eq(&next_generation, &generation),
        "still anchored — incremental"
    );
    let step = crate::worker::lookback::cache::run_build(
        &next_generation,
        &fx.project,
        &fx.registry().paths,
    )
    .unwrap();
    assert_eq!(
        step.bytes_read, 0,
        "the follow-up incremental build re-reads nothing"
    );
    entry.finish_build(
        &next_shared,
        Ok(Arc::new(Built {
            generation: next_generation,
            step,
        })),
    );

    // A leader failure publishes one shared error to every follower:
    // enroll a follower first, fail the slot, observe the error once.
    let failing = entry.claim();
    let Claim::Leader(_, failed_shared) = failing else {
        panic!("still leading: {failing:?}");
    };
    let follower2 = entry.claim();
    let Claim::Follower(followed2) = follower2 else {
        panic!("following: {follower2:?}");
    };
    entry.finish_build(
        &failed_shared,
        Err(Arc::new(crate::worker::lookback::cache::LookbackError::Io(
            crate::worker::lookback::cache::io_error(std::io::ErrorKind::Other, "boom"),
        ))),
    );
    let outcome = rt.block_on(followed2.wait());
    assert!(outcome.is_err(), "the failure is shared with followers");

    // The failure unanchored the generation: the next claim MINTS a
    // fresh one — uuid inequality is the proof the old anchor is gone.
    let fresh = entry.claim();
    let Claim::Mint(fresh_shared) = fresh else {
        panic!("an unanchored entry must mint fresh: {fresh:?}");
    };
    let fresh_generation = entry.mint(&fx.registry().paths, "sf").expect("mint");
    assert!(
        !Arc::ptr_eq(&fresh_generation, &generation),
        "unanchored — the rebuild mints fresh"
    );
    entry.finish_build(
        &fresh_shared,
        Err(Arc::new(
            crate::worker::lookback::cache::LookbackError::Join("test cleanup".into()),
        )),
    );

    // An abandoned waiter corrupts nothing: enroll a follower through
    // the REAL production pipeline as a spawned task — deterministically
    // a follower because the test holds the leader claim — then abort
    // the task while it waits. The leader's outcome is unaffected, the
    // slot is intact, and the entry is still consistent afterwards.
    let member = || {
        membership(
            &fx,
            &[session],
            &[
                "page", "term", "shared", "fail", "sf", "permits", "pending", "empty", "gapped",
                "stopped",
            ],
        )
    };
    let host = HostEmu::new();
    let (leader_generation, leader_shared) = lead_of(&fx, &entry, "sf");
    // The abort lands INSIDE the follower branch — the test hook is
    // the deterministic proof the task was really parked on the shared
    // wait, not a schedule-dependent yield. The handle is installed
    // before the task can first run (spawn never yields on a
    // current-thread runtime), so the one-way chain is: hook fires →
    // abort → the wait future is dropped mid-wait.
    let abort_slot: Arc<Mutex<Option<tokio::task::AbortHandle>>> = Arc::new(Mutex::new(None));
    let aborting = Arc::clone(&abort_slot);
    let hook = crate::worker::lookback::source::install_test_effect("follower", "sf", move || {
        if let Some(handle) = aborting.lock().unwrap().as_ref() {
            handle.abort();
        }
    });
    let cancelled = rt.block_on(async {
        let registry = fx.registry();
        let entries = {
            let table = Arc::clone(&host.entries);
            let registry = Arc::clone(&registry);
            let key = fx.project.key.clone();
            move |task: &str| {
                crate::worker::lookback::cache::anchor_entry(&table, &registry, &key, task)
            }
        };
        let membership_source = {
            let membership = member();
            move || Ok(membership)
        };
        let task = tokio::spawn(crate::app_server::handlers::workers::activity_pipeline(
            registry,
            fx.project.clone(),
            entries,
            membership_source,
            admit(&host),
            "sf",
            None,
            crate::worker::lookback::derived::PAGE_MAX_BYTES as u64,
        ));
        *abort_slot.lock().unwrap() = Some(task.abort_handle());
        task.await
    });
    crate::worker::lookback::source::disarm_test_effect(&hook);
    assert!(
        cancelled
            .expect_err("the follower task was cancelled")
            .is_cancelled(),
        "the abort landed inside the follower wait"
    );
    // Publish the leader's outcome AFTER the waiter is gone: the build
    // completes regardless — the closure owned it, never the frontend.
    let step = crate::worker::lookback::cache::run_build(
        &leader_generation,
        &fx.project,
        &fx.registry().paths,
    )
    .unwrap();
    entry.finish_build(
        &leader_shared,
        Ok(Arc::new(Built {
            generation: Arc::clone(&leader_generation),
            step,
        })),
    );
    // The slot freed and the state is consistent: a fresh request
    // through the real pipeline answers with the leader's generation.
    let wire = rpc_page(&rt, &fx, &host, member(), "sf", None, None).expect("the state survived");
    assert_eq!(
        wire["derived"].as_str().unwrap(),
        leader_generation.uuid(),
        "the abandoned waiter cost nothing — the build outlived it"
    );
}

/// `Hit` pages never need the pool for building and followers never
/// occupy it for waiting: the follower decision is observable
/// SYNCHRONOUSLY without any blocking pool (called here on the main
/// test thread), and the async wait afterwards is pure `Notify` — plus
/// the bulk-read permits stay untouched through a whole wire walk.
#[test]
fn builds_and_pages_never_touch_bulk_read_permits() {
    let fx = Fx::new();
    let rt = runtime();
    let session = uuid::Uuid::new_v4();
    fx.create("permits", session);
    fx.running_codex("permits");
    write_source(
        &fx.received_file("permits"),
        &received_event(true, text_message("permit fact")),
    );
    let host = HostEmu::new();
    let member = || {
        membership(
            &fx,
            &[session],
            &[
                "page", "term", "shared", "fail", "sf", "permits", "pending", "empty", "gapped",
                "stopped",
            ],
        )
    };
    rpc_page(&rt, &fx, &host, member(), "permits", None, None).expect("warm");

    // Inside the REAL build, at both observation points bracketing
    // the authoritative record read, the acquisition probe asserts
    // `try_acquire` succeeds — proving nothing the build already did
    // holds a permit — and releases IMMEDIATELY, in the same call.
    // Nothing is ever forgotten and nothing is held across any wait:
    // the permits are the test's own for a handful of instructions
    // only. A regression making the build itself consume a permit
    // fails the acquisition and turns the test red on the spot — it
    // can never hang, because no permit is ever withheld.
    let occupied = Arc::new(AtomicUsize::new(0));
    for point in ["pre", "post"] {
        let observed = Arc::clone(&occupied);
        let permits = Arc::clone(&fx.server.bulk_reads);
        crate::worker::lookback::source::install_test_effect(point, "permits", move || {
            let held = permits
                .clone()
                .try_acquire_many_owned(2)
                .expect("nothing the build did up to this point consumed a bulk-read permit");
            assert_eq!(
                permits.available_permits(),
                0,
                "the probe holds both, briefly"
            );
            drop(held);
            assert_eq!(
                permits.available_permits(),
                2,
                "released immediately, inside the probe"
            );
            observed.fetch_add(1, Ordering::SeqCst);
        });
    }
    // Force a real build: the warm generation is incomplete, but a
    // deleted-and-rewritten longer source makes this build do real work.
    append_source(
        &fx.received_file("permits"),
        &received_event(true, text_message("more permit work")),
    );
    let page =
        rpc_page(&rt, &fx, &host, member(), "permits", None, None).expect("the page answers");
    assert_eq!(
        occupied.load(Ordering::SeqCst),
        2,
        "both in-build observations ran"
    );
    assert!(
        serde_json::to_string(&page)
            .unwrap()
            .contains("more permit work")
    );
    // The counting half: after the whole wire round trip — build,
    // pagination, conversion — every permit is back. Transient use is
    // the probe's business (above); anything HELD across the request
    // is visible right here.
    assert_eq!(
        fx.server.bulk_reads.available_permits(),
        2,
        "no bulk-read permit is held by anything the request left behind"
    );

    // The no-waiting proof, as a one-way controlled probe that can
    // never wait on anything: this fixture's OWN bulk-read semaphore
    // is CLOSED — no permit is taken or held, nothing is released
    // later, there is no state the probe must give back at all. A
    // closed semaphore answers every later acquisition immediately
    // with `Closed`, so a regression that makes the build or the page
    // acquire a bulk-read permit fails ON THE SPOT inside the real
    // first pass below instead of parking: there is nothing it could
    // even wait for. Then the REAL pipeline — membership, the
    // incremental build, the pagination and the wire conversion —
    // runs one more time end to end and must answer the correct page
    // on the same derived identity, proving the whole path never
    // touches this semaphore.
    fx.server.bulk_reads.close();
    assert!(
        fx.server.bulk_reads.is_closed(),
        "the fixture semaphore is closed"
    );
    assert!(
        fx.server.bulk_reads.clone().try_acquire_owned().is_err(),
        "every acquisition of the closed semaphore fails immediately"
    );
    let closed = rpc_page(&rt, &fx, &host, member(), "permits", None, None)
        .expect("the real pipeline builds and pages with a closed bulk semaphore");
    assert_eq!(
        closed["derived"].as_str().unwrap(),
        page["derived"].as_str().unwrap(),
        "same generation identity across the closed-semaphore page"
    );
    assert!(
        serde_json::to_string(&closed)
            .unwrap()
            .contains("more permit work"),
        "the closed-semaphore page carries the real content"
    );

    // The follower decision needs no pool at all: claim a leader slot
    // and observe — synchronously, on THIS thread, no blocking pool
    // involved — that a second pass through the real production first
    // pass comes back `Follower` immediately.
    let entry = crate::worker::lookback::cache::anchor_entry(
        &host.entries,
        &fx.registry(),
        &fx.project.key,
        "permits",
    );
    use crate::worker::lookback::cache::Claim;
    let leader = entry.claim();
    let Claim::Leader(_, shared) = leader else {
        panic!("incomplete generation leads: {leader:?}");
    };
    let probe = crate::worker::lookback::cache::activity_first_pass(
        &fx.registry(),
        &fx.project,
        &member(),
        "permits",
        None,
        crate::worker::lookback::derived::PAGE_MAX_BYTES as u64,
        || Arc::clone(&entry),
    );
    match probe {
        crate::worker::lookback::cache::FirstPass::Follower(_) => {}
        other => panic!("the concurrent request follows, synchronously, no pool: {other:?}"),
    }
    entry.finish_build(
        &shared,
        Err(Arc::new(
            crate::worker::lookback::cache::LookbackError::Join("test cleanup".into()),
        )),
    );
}

/// Membership gates everything: a task the session never started is
/// refused BEFORE any source or cache IO — proven by the cache root
/// staying empty — and the refusal is the exact typed invalid-params
/// shape with the valid taskId echoed.
#[test]
fn non_members_are_refused_before_any_io() {
    let fx = Fx::new();
    let rt = runtime();
    let session = uuid::Uuid::new_v4();
    let stranger = uuid::Uuid::new_v4();
    fx.create("alien", stranger); // owned by a DIFFERENT session
    fx.running_codex("alien");
    write_source(
        &fx.received_file("alien"),
        &received_event(true, text_message("not yours")),
    );
    let host = HostEmu::new();
    let member = membership(
        &fx,
        &[session],
        &[
            "page", "term", "shared", "fail", "sf", "permits", "pending", "empty", "gapped",
            "stopped",
        ],
    );
    let error = rpc_page(&rt, &fx, &host, member, "alien", None, None)
        .expect_err("a non-member task is refused");
    assert_eq!(
        error.code,
        crate::protocol::INVALID_PARAMS,
        "refusal is a typed invalid-params error"
    );
    let data = serde_json::to_value(&error).unwrap();
    assert_eq!(
        data["data"]["taskId"].as_str().unwrap(),
        "alien",
        "the valid taskId echo travels in the error data"
    );
    assert!(
        !fx.cache_root().exists() || std::fs::read_dir(fx.cache_root()).unwrap().next().is_none(),
        "no cache object was ever created for a non-member"
    );
}

/// Never-started and zero-byte sources are honest at wire level, and
/// the two gap kinds distinguish the skipped-lines run from the
/// stopped-saving tail exactly.
#[test]
fn honest_states_and_gap_kinds_at_wire_level() {
    let fx = Fx::new();
    let rt = runtime();
    let session = uuid::Uuid::new_v4();
    let member = || {
        membership(
            &fx,
            &[session],
            &[
                "page", "term", "shared", "fail", "sf", "permits", "pending", "empty", "gapped",
                "stopped",
            ],
        )
    };
    let host = HostEmu::new();

    // Never started: a pending record with no source at all.
    fx.create("pending", session);
    let wire = rpc_page(&rt, &fx, &host, member(), "pending", None, None).expect("honest answer");
    assert!(wire["sourceMissing"].as_bool().unwrap());
    assert!(wire["neverStarted"].as_bool().unwrap());
    assert!(wire["sourceLen"].is_null());
    assert_eq!(
        wire["lines"].as_array().unwrap().len(),
        0,
        "no invented content"
    );

    // Zero-byte started source: not never-started, still missing-nothing.
    fx.create("empty", session);
    fx.running_codex("empty");
    write_source(&fx.received_file("empty"), "");
    let wire = rpc_page(&rt, &fx, &host, member(), "empty", None, None).expect("honest answer");
    assert!(
        !wire["sourceMissing"].as_bool().unwrap(),
        "the file exists — nothing missing"
    );
    assert!(
        !wire["neverStarted"].as_bool().unwrap(),
        "and it is not never-started"
    );
    assert_eq!(wire["sourceLen"].as_u64().unwrap(), 0, "zero bytes exactly");
    assert_eq!(
        wire["lines"].as_array().unwrap().len(),
        0,
        "no invented content"
    );

    // Skipped-lines kind: a grok record whose real truncation flag is
    // set (the backend's own fact) — the wire carries `skippedLines`.
    fx.create("gapped", session);
    fx.mutate("gapped", |record| {
        let mut grok = crate::worker::backend::grok::GrokTaskRecord::default();
        grok.events_truncated = true;
        record.backend = crate::worker::task::BackendField(Some(
            crate::worker::task::BackendState::Grok(Box::new(grok)),
        ));
        record.owner_run_id = Some("run-1".into());
        record.attempt = 1;
        record.status = WorkTaskStatus::Running;
    });
    let target = session.to_string();
    let mut message = text_message("kept");
    message["params"]["sessionId"] = Value::String(target);
    let mut line = json!({"prompt": true, "message": message}).to_string();
    line.push('\n');
    write_source(&fx.grok_file("gapped"), &line);
    let wire = rpc_page(&rt, &fx, &host, member(), "gapped", None, None).expect("gap answers");
    assert_eq!(wire["sourceGap"].as_str().unwrap(), "skippedLines");
    assert!(wire["eventsTruncated"].as_bool().unwrap());

    // Stopped-saving kind: an antigravity record with the same real
    // flag — same wire shape, the backend-typed different kind.
    fx.create("stopped", session);
    fx.mutate("stopped", |record| {
        let mut anti = crate::worker::backend::antigravity::AntigravityTaskRecord::default();
        anti.events_truncated = true;
        // A real antigravity run writes its binding before any prompt
        // frame lands (design §1) — the fixture is honest about it.
        anti.binding = Some(crate::worker::backend::antigravity::AntigravityBinding {
            profile_id: "profile".into(),
            external_session_id: "ext-1".into(),
            local_session_id: session,
            cwd: record.request.cwd.clone(),
            command: record.request.cwd.join("ag"),
        });
        record.backend = crate::worker::task::BackendField(Some(
            crate::worker::task::BackendState::Antigravity(Box::new(anti)),
        ));
        record.owner_run_id = Some("run-1".into());
        record.attempt = 1;
        record.status = WorkTaskStatus::Running;
    });
    write_source(
        &fx.received_file("stopped"),
        &received_event(true, text_message("kept")),
    );
    let wire = rpc_page(&rt, &fx, &host, member(), "stopped", None, None).expect("stopped answers");
    assert_eq!(wire["sourceGap"].as_str().unwrap(), "stoppedSaving");
    assert!(wire["eventsTruncated"].as_bool().unwrap());
}
/// The remote projection of the typed bounds error: local detail stays
/// rich, the remote form is the fixed category string with ONLY the
/// typed numeric fields — no host paths, no local text — scoped to
/// this method (the shared projection itself is untouched).
#[test]
fn remote_bounds_projection_is_typed_and_scoped() {
    use crate::protocol::RpcError;
    use crate::worker::lookback::derived::{FRAGMENT_LINE_BYTES as F, PAGE_MAX_BYTES as MAX};
    let local = crate::app_server::handlers::workers::activity_budget_bytes(
        crate::app_server::connection::parse_params::<crate::protocol::WorkerActivityParams>(
            Some(json!({"sessionId":"s","taskId":"task-9","maxBytes":-1})),
        )
        .expect("a wire-expressible negative integer must PARSE — the verdict is the range, not the shape")
        .max_bytes,
        "task-9",
    )
    .expect_err("a negative budget is the activity-specific typed range error");
    let remote = crate::app_server::connection::project_error(local);
    let wire = serde_json::to_value(&remote).unwrap();
    assert_eq!(
        wire["code"].as_i64().unwrap(),
        crate::protocol::INVALID_PARAMS
    );
    assert_eq!(
        wire["message"].as_str().unwrap(),
        "the parameters are invalid (task task-9)",
        "remote clients get the fixed category text"
    );
    assert_eq!(
        wire["data"]["min"].as_u64().unwrap(),
        F as u64,
        "typed numeric bounds"
    );
    assert_eq!(wire["data"]["max"].as_u64().unwrap(), MAX as u64);
    assert_eq!(wire["data"]["code"].as_str().unwrap(), "INVALID_PARAMS");
    assert_eq!(wire["data"]["taskId"].as_str().unwrap(), "task-9");
    let text = serde_json::to_string(&wire).unwrap();
    assert!(
        !text.contains("is outside"),
        "no local detail text in the remote form"
    );

    // Scope proof: the SHARED invalid-params constructor keeps its
    // baseline shape — no data added for methods other than
    // worker/activity.
    let shared = RpcError::invalid_params("some other method complaint");
    let wire = serde_json::to_value(&shared).unwrap();
    assert!(
        wire.get("data").is_none() || wire["data"].is_null(),
        "the shared constructor is unchanged: {wire}"
    );
}

/// The cache root is created private (0700) with the trusted-parent
/// check BEFORE creation, and the startup sweep removes ONLY empty
/// canonical-uuid leftovers — never non-empty files, never foreign
/// names, and removing the window file of an OPEN generation never
/// hurts it.
#[test]
fn cache_root_privacy_and_sweep_exactness() {
    let fx = Fx::new();
    let root =
        crate::worker::lookback::cache::trusted_cache_root(&fx.paths).expect("root creation");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o700,
            "the private root is 0700"
        );
    }

    // A generation created and immediately unlinked: no path exists,
    // yet the open file works.
    let generation = Generation::create(&fx.paths, "sweep").expect("generation");
    let uuid = generation.uuid().to_owned();
    assert!(
        !root.join(format!("{uuid}.jsonl")).exists(),
        "no path ever — the file is unlinked in the creation instant"
    );

    // Sweep leftovers: one empty canonical-uuid file dies; non-empty
    // uuid files, foreign names and directories all survive untouched.
    let empty = uuid::Uuid::new_v4();
    let nonempty = uuid::Uuid::new_v4();
    std::fs::write(root.join(format!("{empty}.jsonl")), b"").unwrap();
    std::fs::write(root.join(format!("{nonempty}.jsonl")), b"x").unwrap();
    std::fs::write(root.join("foreign.txt"), b"").unwrap();
    std::fs::create_dir_all(root.join(uuid::Uuid::new_v4().to_string())).unwrap();
    let report = crate::worker::lookback::cache::sweep_crash_leftovers(&fx.paths).expect("sweep");
    assert_eq!(report.removed, 1, "exactly the empty canonical leftover");
    assert!(report.skipped >= 3, "everything else skipped");
    assert!(
        root.join(format!("{nonempty}.jsonl")).exists(),
        "non-empty survives"
    );
    assert!(root.join("foreign.txt").exists(), "foreign names survive");
    assert!(
        std::fs::read_dir(&root)
            .unwrap()
            .any(|entry| entry.unwrap().file_type().unwrap().is_dir()),
        "directories survive"
    );
}

// ------------------------------------------------ fault-injection and lifecycle regressions

/// A permanent write failure mid-build is never published: the
/// request fails, the entry unanchors, and the very next request —
/// fault script consumed exactly once — mints a fresh generation with
/// the correct contents. The script is armed on the generation
/// INSTANCE the real pipeline anchored, so the interleaved build of
/// an unrelated task — running while the fault is armed but not yet
/// consumed — must succeed untouched. This is the publish-side half
/// of the write-integrity contract (the retry half lives in
/// `worker_cache`'s file-level exacts).
#[test]
fn permanent_write_failure_is_never_published_and_recovers_fresh() {
    let fx = Fx::new();
    let rt = runtime();
    let session = uuid::Uuid::new_v4();
    fx.create("perm", session);
    fx.running_codex("perm");
    write_source(
        &fx.received_file("perm"),
        &received_event(true, text_message(&"durable".repeat(10_000))),
    );
    let host = HostEmu::new();
    let member = || membership(&fx, &[session], &["perm", "permfree"]);
    // A second member task whose build interleaves BEFORE the armed
    // one: its writer must not consume the fault bound to "perm".
    fx.create("permfree", session);
    fx.running_codex("permfree");
    write_source(
        &fx.received_file("permfree"),
        &received_event(true, text_message("unaffected")),
    );
    // The warm build anchors the target generation through the real
    // pipeline; the script is armed on that exact object afterwards.
    let warm = rpc_page(&rt, &fx, &host, member(), "perm", None, None).expect("warm build");
    let armed_uuid = warm["derived"].as_str().unwrap().to_owned();
    let entry = crate::worker::lookback::cache::anchor_entry(
        &host.entries,
        &fx.registry(),
        &fx.project.key,
        "perm",
    );
    let generation =
        crate::worker::lookback::cache::anchor_of(&entry).expect("the warm build anchored");
    generation.arm_write_fault(crate::worker::lookback::cache::write_fault::Script::permanent());
    // The armed build must have real bytes to write: append one more
    // event so the incremental build genuinely exercises the write
    // path the script intercepts.
    append_source(
        &fx.received_file("perm"),
        &received_event(true, text_message("after the arm")),
    );
    // Interleaving one-way: the unarmed task builds while the fault is
    // armed but not yet consumed — it must succeed untouched because
    // the script lives inside another object entirely.
    let clean = rpc_page(&rt, &fx, &host, member(), "permfree", None, None)
        .expect("the fault is bound to its own generation object, nowhere else");
    assert!(
        serde_json::to_string(&clean)
            .unwrap()
            .contains("unaffected")
    );
    let error = rpc_page(&rt, &fx, &host, member(), "perm", None, None)
        .expect_err("the poisoned build is an error, never a page");
    assert_eq!(
        error.code, -32000,
        "an internal failure, not a parameter error"
    );
    assert!(
        error.message.contains("injected permanent write failure"),
        "the fault hit exactly its own generation: {}",
        error.message
    );
    // The failure unanchored: the next request mints fresh and —
    // the source untouched — rebuilds the identical content. The fresh
    // generation succeeding is also the proof the armed script was
    // consumed exactly once by the failed build: had it survived
    // anywhere, the rebuild would fail identically.
    let healthy = rpc_page(&rt, &fx, &host, member(), "perm", None, None).expect("fresh rebuild");
    assert_ne!(
        healthy["derived"].as_str().unwrap(),
        armed_uuid,
        "failure unanchored: the next generation is fresh"
    );
    assert_eq!(healthy["end"].as_u64().unwrap() > 0, true);
    assert!(
        serde_json::to_string(&healthy).unwrap().contains("durable"),
        "the rebuilt generation carries the content"
    );
    let again = rpc_page(&rt, &fx, &host, member(), "perm", None, None).expect("incremental");
    assert_eq!(
        again["derived"].as_str().unwrap(),
        healthy["derived"].as_str().unwrap(),
        "the healthy generation anchors normally afterwards"
    );
}

/// The project isolation of the fault binding: two independent
/// projects of the SAME server may carry a task of the very same
/// task-id — the records, sources and host tables are genuinely
/// separate — yet a fault armed on one project's generation object
/// can never leak into the other project's build, because the binding
/// IS the object. The other project builds first, one-way, while the
/// fault is armed.
#[test]
fn write_faults_stay_inside_their_own_project_and_generation() {
    let target = Fx::new();
    let mut other = Fx::new();
    // One server, one cache root, two genuinely distinct projects —
    // exactly the shape in which a task-id-keyed registry crosstalked.
    other.paths = target.paths.clone();
    other.server = Arc::clone(&target.server);
    assert_ne!(
        target.project.key, other.project.key,
        "distinct project keys"
    );
    let task = "same-task-id";
    assert_ne!(
        target.task_file(task),
        other.task_file(task),
        "distinct records"
    );
    let owner = uuid::Uuid::new_v4();
    for (fixture, text) in [
        (&target, "target project fact"),
        (&other, "other project fact"),
    ] {
        fixture.create(task, owner);
        fixture.running_codex(task);
        write_source(
            &fixture.received_file(task),
            &received_event(true, text_message(text)),
        );
    }
    let rt = runtime();
    let target_host = HostEmu::new();
    let other_host = HostEmu::new();
    // Warm the target's generation, then arm a permanent fault on THAT
    // object alone.
    let warm = rpc_page(
        &rt,
        &target,
        &target_host,
        membership(&target, &[owner], &[task]),
        task,
        None,
        None,
    )
    .expect("target warm build");
    let entry = crate::worker::lookback::cache::anchor_entry(
        &target_host.entries,
        &target.registry(),
        &target.project.key,
        task,
    );
    crate::worker::lookback::cache::anchor_of(&entry)
        .expect("anchored")
        .arm_write_fault(crate::worker::lookback::cache::write_fault::Script::permanent());
    // Real bytes for the armed incremental build to write.
    append_source(
        &target.received_file(task),
        &received_event(true, text_message("target append")),
    );
    // The other project's same-named task builds FIRST — while the
    // fault is armed — and must be untouched in every fact.
    let healthy = rpc_page(
        &rt,
        &other,
        &other_host,
        membership(&other, &[owner], &[task]),
        task,
        None,
        None,
    )
    .expect("the other project's build is not the target object");
    assert!(
        serde_json::to_string(&healthy)
            .unwrap()
            .contains("other project fact")
    );
    // The target's next build consumes exactly its own script.
    let error = rpc_page(
        &rt,
        &target,
        &target_host,
        membership(&target, &[owner], &[task]),
        task,
        None,
        None,
    )
    .expect_err("the target build consumes exactly its own fault");
    assert_eq!(error.code, -32000);
    assert!(
        error.message.contains("injected permanent write failure"),
        "{}",
        error.message
    );
    // And afterwards both projects page healthily on their own
    // generations — the fault never escaped its object in either
    // direction.
    let recovered = rpc_page(
        &rt,
        &target,
        &target_host,
        membership(&target, &[owner], &[task]),
        task,
        None,
        None,
    )
    .expect("the target recovers fresh");
    assert_ne!(
        recovered["derived"].as_str().unwrap(),
        warm["derived"].as_str().unwrap()
    );
    assert!(
        serde_json::to_string(&recovered)
            .unwrap()
            .contains("target project fact")
    );
    let still_healthy = rpc_page(
        &rt,
        &other,
        &other_host,
        membership(&other, &[owner], &[task]),
        task,
        None,
        None,
    )
    .expect("the other project stays healthy");
    assert_eq!(
        still_healthy["derived"], healthy["derived"],
        "one stable other generation"
    );
}

/// The abandonment isolation of the fault binding: a generation armed
/// and then dropped before any writer was ever constructed for it
/// takes its script with it — the re-minted generation of the SAME
/// task in the SAME server builds clean. Proven with real production
/// objects only: the abandonment is the entry publishing a failure
/// for the minted-but-never-built generation (dropping the anchor),
/// the re-mint is the next real pipeline request.
#[test]
fn abandoned_armed_generation_never_pollutes_the_remint() {
    let fx = Fx::new();
    let rt = runtime();
    let session = uuid::Uuid::new_v4();
    fx.create("abandoned", session);
    fx.running_codex("abandoned");
    write_source(
        &fx.received_file("abandoned"),
        &received_event(true, text_message("reminted fact")),
    );
    let host = HostEmu::new();
    let member = || membership(&fx, &[session], &["abandoned"]);
    // Mint the generation through the real entry mechanics, arm it,
    // then abandon it without ever constructing a writer: the slot
    // finishes with an honest error, unanchoring the generation, and
    // the test drops its last reference. The script dies right there.
    let entry = crate::worker::lookback::cache::anchor_entry(
        &host.entries,
        &fx.registry(),
        &fx.project.key,
        "abandoned",
    );
    let (generation, shared) = lead_of(&fx, &entry, "abandoned");
    generation.arm_write_fault(crate::worker::lookback::cache::write_fault::Script::permanent());
    entry.finish_build(
        &shared,
        Err(Arc::new(
            crate::worker::lookback::cache::LookbackError::Join(
                "the build died before it ever constructed a writer".into(),
            ),
        )),
    );
    drop(shared);
    drop(generation);
    // The very next real pipeline request re-mints and builds: any
    // leak of the abandoned script — by descriptor, by task name, by
    // anything — would fail this build with the injected error.
    let wire = rpc_page(&rt, &fx, &host, member(), "abandoned", None, None)
        .expect("the re-minted generation builds clean");
    assert!(
        serde_json::to_string(&wire)
            .unwrap()
            .contains("reminted fact"),
        "the fresh generation carries the real content"
    );
}

/// Server-side corruption of the published generation — here the byte
/// just before the committed end overwritten so the end is no longer
/// a line boundary — is an INTERNAL error, never the user's `-32602`;
/// it retires exactly that generation by identity, so the next
/// request mints fresh and recovers even with the default cursor.
/// A user's own bad cursor on a HEALTHY generation stays the typed
/// parameter error and invalidates nothing.
#[test]
fn corrupt_committed_end_is_internal_and_recovers_by_identity() {
    let fx = Fx::new();
    let rt = runtime();
    let session = uuid::Uuid::new_v4();
    fx.create("corrupt", session);
    fx.running_codex("corrupt");
    write_source(
        &fx.received_file("corrupt"),
        &received_event(true, text_message(&"payload".repeat(10_000))),
    );
    let host = HostEmu::new();
    let member = || membership(&fx, &[session], &["corrupt"]);
    let healthy =
        rpc_page(&rt, &fx, &host, member(), "corrupt", None, None).expect("healthy build");
    let end = healthy["end"].as_u64().unwrap();
    let uuid = healthy["derived"].as_str().unwrap().to_owned();

    // Corrupt the generation externally — the same observable damage
    // a torn write would leave: the byte at end-1 is no longer the
    // newline every committed line must end with.
    let entry = crate::worker::lookback::cache::anchor_entry(
        &host.entries,
        &fx.registry(),
        &fx.project.key,
        "corrupt",
    );
    let generation = crate::worker::lookback::cache::anchor_of(&entry).expect("anchored");
    use std::os::unix::fs::FileExt;
    generation.file_for_test().write_at(b"X", end - 1).unwrap();

    // The explicit cursor equal to this generation's own published
    // end — exactly what a client echoing the last page sends: the
    // same internal damage, never a parameter error, and the
    // generation retires. (The default-cursor form is covered by the
    // same verdict below after the re-anchor.)
    let error = rpc_page(&rt, &fx, &host, member(), "corrupt", Some(end), None)
        .expect_err("echoing the published end of corrupt data is internal damage");
    assert_eq!(
        error.code, -32000,
        "explicit published end corruption is never the user's error"
    );
    assert!(
        crate::worker::lookback::cache::anchor_of(&entry).is_none(),
        "the corrupt generation was retired by identity"
    );

    // The next request — even again without a cursor — mints fresh
    // and recovers: this is exactly what the torn-write defect made
    // impossible for a terminal generation.
    let recovered = rpc_page(&rt, &fx, &host, member(), "corrupt", None, None).expect("recovery");
    assert_ne!(
        recovered["derived"].as_str().unwrap(),
        uuid,
        "a fresh generation minted"
    );
    assert!(
        serde_json::to_string(&recovered)
            .unwrap()
            .contains("payload")
    );

    // The same damage verdict through the DEFAULT cursor, on a fresh
    // corruption of the rebuilt generation: omitting `before` reads
    // the server's own end directly.
    let entry2 = crate::worker::lookback::cache::anchor_entry(
        &host.entries,
        &fx.registry(),
        &fx.project.key,
        "corrupt",
    );
    let generation2 =
        crate::worker::lookback::cache::anchor_of(&entry2).expect("anchored after recovery");
    let end2 = recovered["end"].as_u64().unwrap();
    generation2
        .file_for_test()
        .write_at(b"X", end2 - 1)
        .unwrap();
    let error = rpc_page(&rt, &fx, &host, member(), "corrupt", None, None)
        .expect_err("default-cursor corruption is internal damage");
    assert_eq!(error.code, -32000);
    assert!(
        crate::worker::lookback::cache::anchor_of(&entry2).is_none(),
        "retired by identity again"
    );
    let recovered2 =
        rpc_page(&rt, &fx, &host, member(), "corrupt", None, None).expect("recovered again");
    assert_ne!(
        recovered2["derived"].as_str().unwrap(),
        recovered["derived"].as_str().unwrap()
    );

    // A USER's bad cursor on a healthy generation: typed parameter
    // error, nothing invalidated — proven by the generation surviving.
    // A mid-line position strictly inside the file and one BEYOND the
    // end are both the caller's own error, never corruption.
    for cursor in [1, end2 + 1000] {
        let error = rpc_page(&rt, &fx, &host, member(), "corrupt", Some(cursor), None)
            .expect_err("a bad user cursor is the user's error");
        assert_eq!(
            error.code,
            crate::protocol::INVALID_PARAMS,
            "cursor {cursor}"
        );
        let data = serde_json::to_value(&error).unwrap();
        assert_eq!(data["data"]["taskId"].as_str().unwrap(), "corrupt");
    }
    let after = rpc_page(&rt, &fx, &host, member(), "corrupt", None, None).expect("still anchored");
    assert_eq!(
        after["derived"].as_str().unwrap(),
        recovered2["derived"].as_str().unwrap(),
        "one user's bad cursor never disturbs the generation or other readers"
    );
}

/// A build that succeeded while the ONLY host's request closure was
/// already done must not keep the generation file open through an
/// unconsumed reply future: the wire conversion happened inside the
/// blocking closure, so once the host table is cleared the weak file
/// reference must be dead EVEN WHILE the unpolled future still exists.
/// Dropping the future afterwards changes nothing — it never held the
/// descriptor in the first place.
#[test]
fn unconsumed_done_result_never_holds_the_file_descriptor() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};
    let fx = Fx::new();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    let owner = uuid::Uuid::new_v4();
    fx.create("fdless", owner);
    fx.running_codex("fdless");
    write_source(
        &fx.received_file("fdless"),
        &received_event(true, text_message("retained")),
    );
    let host = HostEmu::new();
    let table = Arc::clone(&host.entries);
    let registry = fx.registry();
    let key = fx.project.key.clone();
    let member = membership(&fx, &[owner], &["fdless"]);
    let future = crate::app_server::handlers::workers::activity_pipeline(
        fx.registry(),
        fx.project.clone(),
        move |id| crate::worker::lookback::cache::anchor_entry(&table, &registry, &key, id),
        move || Ok(member),
        admit(&host),
        "fdless",
        None,
        crate::worker::lookback::derived::PAGE_MAX_BYTES as u64,
    );
    // Drive the pipeline's first pass to completion inside the
    // blocking pool without ever consuming the result: the future is
    // parked unpolled while its blocking work has already finished —
    // exactly the schedule the defect needed.
    let parked = rt.block_on(async {
        let parked = tokio::task::spawn_blocking(move || {
            let mut future = Box::pin(future);
            assert!(matches!(
                future
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop())),
                Poll::Pending
            ));
            future
        })
        .await
        .unwrap();
        // One more blocking round-trip: the pipeline's first closure
        // has now certainly completed and dropped its ticket.
        tokio::task::spawn_blocking(|| ()).await.unwrap();
        parked
    });
    assert_eq!(host.live.load(Ordering::SeqCst), 0, "no ticket remains");
    let generation = crate::worker::lookback::cache::anchor_of(
        host.entries.lock().unwrap().get("fdless").unwrap(),
    )
    .expect("the build anchored");
    let file = Arc::downgrade(generation.file_for_test());
    drop(generation);
    host.entries.lock().unwrap().clear();
    assert!(
        file.upgrade().is_none(),
        "the unconverted outcome held no FD: with the anchor table gone the file is closed \
         even though the unconsumed future still exists"
    );
    drop(parked);
    assert!(
        file.upgrade().is_none(),
        "dropping the future changes nothing"
    );
}

/// The follower's lease: admission spans the async wait AND the page
/// read, deterministically driven through the real pipeline with the
/// test-held leader position. While the follower waits, its ticket is
/// counted; a host fencing the second admission fails the follower
/// honestly instead of paging unfenced; and when everything ends the
/// descriptor dies with the last reference.
#[test]
fn follower_wait_is_leased_and_fencing_is_honest() {
    for refuse in [false, true] {
        let fx = Fx::new();
        let rt = runtime();
        let owner = uuid::Uuid::new_v4();
        fx.create("fence", owner);
        fx.running_codex("fence");
        write_source(
            &fx.received_file("fence"),
            &received_event(true, text_message(&"abcd".repeat(20_000))),
        );
        let member = || membership(&fx, &[owner], &["fence"]);
        let host = HostEmu::new();
        let warm = rpc_page(&rt, &fx, &host, member(), "fence", None, Some(16384)).unwrap();
        let before = warm["b"].as_u64().unwrap();
        let entry = crate::worker::lookback::cache::anchor_entry(
            &host.entries,
            &fx.registry(),
            &fx.project.key,
            "fence",
        );
        let (generation, shared) = lead_of(&fx, &entry, "fence");
        // The deterministic one-way step: when the follower branch is
        // reached, the lease must ALREADY be counted; then the leader
        // outcome is built and published inline — never any waiting on
        // another party.
        let finished = Arc::clone(&entry);
        let publisher_generation = Arc::clone(&generation);
        let project = fx.project.clone();
        let paths = fx.paths.clone();
        let live = Arc::clone(&host.live);
        let hook =
            crate::worker::lookback::source::install_test_effect("follower", "fence", move || {
                assert_eq!(
                    live.load(Ordering::SeqCst),
                    1,
                    "the follower branch is entered with the async lease counted — the first-pass \
                 ticket is already released and the lease alone covers the wait"
                );
                let step = crate::worker::lookback::cache::run_build(
                    &publisher_generation,
                    &project,
                    &paths,
                )
                .unwrap();
                assert_eq!(
                    step.bytes_read, 0,
                    "nothing new appended since the warm build"
                );
                finished.finish_build(
                    &shared,
                    Ok(Arc::new(Built {
                        generation: Arc::clone(&publisher_generation),
                        step,
                    })),
                );
            });
        let attempts = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&attempts);
        let real_admit = admit(&host);
        let task_entry = Arc::clone(&entry);
        let result = rt.block_on(crate::app_server::handlers::workers::activity_pipeline(
            fx.registry(),
            fx.project.clone(),
            move |_| Arc::clone(&task_entry),
            {
                let membership = member();
                move || Ok(membership)
            },
            move || {
                // Admissions per request: the first-pass ticket, the
                // async lease taken inside the follower decision, and
                // the page-read ticket. Fencing the PAGE admission —
                // the third — is what the close fence would do to a
                // follower arriving after close began.
                if counted.fetch_add(1, Ordering::SeqCst) == 2 && refuse {
                    return Err(crate::protocol::RpcError::kernel("fenced"));
                }
                real_admit()
            },
            "fence",
            Some(before),
            crate::worker::lookback::derived::PAGE_MAX_BYTES as u64,
        ));
        crate::worker::lookback::source::disarm_test_effect(&hook);
        if refuse {
            assert!(result.is_err(), "a fenced second admission fails honestly");
        } else {
            let page = result.expect("the follower pages with the shared outcome");
            assert_eq!(page.derived, warm["derived"].as_str().unwrap());
            assert_eq!(page.e, before, "the follower reads ITS OWN cursor");
            assert!(
                page.b < page.e
                    && page.e - page.b <= crate::worker::lookback::derived::PAGE_MAX_BYTES as u64
            );
        }
        assert_eq!(
            host.live.load(Ordering::SeqCst),
            0,
            "every ticket was released"
        );
        assert!(generation.file_for_test().metadata().unwrap().len() > 0);
    }
}

/// Wire-level budget verdicts: out-of-range budgets (including those
/// arriving through the exact-integer path) are the typed
/// `-32602` with both bounds, the valid taskId and NO page; boundary
/// budgets succeed; and the wire-expressible negative integer parses
/// into the same typed verdict — identical shape locally and through
/// the remote projection — instead of the shapeless deserialization
/// failure an unsigned field produced before.
#[test]
fn activity_budget_wire_verdicts_cover_the_whole_integer_range() {
    use crate::protocol::WorkerActivityParams;
    let fx = Fx::new();
    let rt = runtime();
    let session = uuid::Uuid::new_v4();
    fx.create("budget", session);
    fx.running_codex("budget");
    write_source(
        &fx.received_file("budget"),
        &received_event(true, text_message("budget fact")),
    );
    let host = HostEmu::new();
    let member = || membership(&fx, &[session], &["budget"]);
    use crate::worker::lookback::derived::{FRAGMENT_LINE_BYTES as F, PAGE_MAX_BYTES as MAX};

    // Pipeline-level verdicts for the classic out-of-range values.
    for bad in [0u64, F as u64 - 1, MAX as u64 + 1, u64::MAX] {
        let error = rpc_page(&rt, &fx, &host, member(), "budget", None, Some(bad))
            .expect_err("out of range");
        assert_eq!(error.code, crate::protocol::INVALID_PARAMS, "{bad}");
        let data = serde_json::to_value(&error).unwrap();
        assert_eq!(data["data"]["min"].as_u64().unwrap(), F as u64, "{bad}");
        assert_eq!(data["data"]["max"].as_u64().unwrap(), MAX as u64, "{bad}");
        assert_eq!(data["data"]["taskId"].as_str().unwrap(), "budget", "{bad}");
        assert_eq!(
            data["data"]["code"].as_str().unwrap(),
            "INVALID_PARAMS",
            "{bad}"
        );
    }
    // Both boundaries and the default answer real pages.
    for good in [F as u64, MAX as u64] {
        let wire =
            rpc_page(&rt, &fx, &host, member(), "budget", None, Some(good)).expect("in range");
        assert_eq!(wire["b"].as_u64().unwrap(), 0);
    }

    // The exact-integer wire range. REPRESENTABLE positives — the
    // band above i64::MAX a plain signed type would silently lose —
    // convert with their exact value (their range verdict is the
    // pipeline's typed check, covered at wire level above). Negatives
    // and integral floats beyond u64::MAX yield the SAME typed verdict
    // locally and through the remote projection.
    for raw in [
        "-1",
        "-9223372036854775808",
        "18446744073709551616", // 2^64 — serde_json parses as an integral float
        "1e30",
    ] {
        let params: WorkerActivityParams = crate::app_server::connection::parse_params(Some(
            serde_json::from_str(&format!(
                "{{\"sessionId\":\"s\",\"taskId\":\"budget\",\"maxBytes\":{raw}}}"
            ))
            .unwrap(),
        ))
        .unwrap_or_else(|error| panic!("wire integer {raw} must parse: {}", error.message));
        let error =
            crate::app_server::handlers::workers::activity_budget_bytes(params.max_bytes, "budget")
                .expect_err("out of range");
        let data = serde_json::to_value(&error).unwrap();
        assert_eq!(data["data"]["min"].as_u64().unwrap(), F as u64, "{raw}");
        assert_eq!(data["data"]["max"].as_u64().unwrap(), MAX as u64, "{raw}");
        assert_eq!(data["data"]["taskId"].as_str().unwrap(), "budget", "{raw}");
        assert_eq!(error.code, crate::protocol::INVALID_PARAMS, "{raw}");
        let remote =
            serde_json::to_value(crate::app_server::connection::project_error(error)).unwrap();
        assert_eq!(
            remote["code"].as_i64().unwrap(),
            crate::protocol::INVALID_PARAMS,
            "{raw}"
        );
        assert_eq!(remote["data"]["min"].as_u64().unwrap(), F as u64, "{raw}");
        assert_eq!(remote["data"]["max"].as_u64().unwrap(), MAX as u64, "{raw}");
        assert_eq!(
            remote["data"]["taskId"].as_str().unwrap(),
            "budget",
            "{raw}"
        );
        assert_eq!(
            remote["data"]["code"].as_str().unwrap(),
            "INVALID_PARAMS",
            "{raw}"
        );
    }
    // Representable positives in the unsigned band above i64::MAX
    // convert exactly — proof the band was not lost to a signed type.
    for (raw, expected) in [
        ("9223372036854775808", 9223372036854775808u64),
        ("18446744073709551615", u64::MAX),
    ] {
        let params: WorkerActivityParams = crate::app_server::connection::parse_params(Some(
            serde_json::from_str(&format!(
                "{{\"sessionId\":\"s\",\"taskId\":\"budget\",\"maxBytes\":{raw}}}"
            ))
            .unwrap(),
        ))
        .unwrap();
        assert_eq!(
            crate::app_server::handlers::workers::activity_budget_bytes(params.max_bytes, "budget")
                .unwrap(),
            expected,
            "{raw}"
        );
    }
    // In-range exact integers — including one expressed as an integral
    // float, which TS `number` clients naturally produce — convert.
    for raw in ["16384", "65536", "16384.0"] {
        let params: WorkerActivityParams = crate::app_server::connection::parse_params(Some(
            serde_json::from_str(&format!(
                "{{\"sessionId\":\"s\",\"taskId\":\"budget\",\"maxBytes\":{raw}}}"
            ))
            .unwrap(),
        ))
        .unwrap();
        assert_eq!(
            crate::app_server::handlers::workers::activity_budget_bytes(params.max_bytes, "budget")
                .unwrap(),
            if raw == "65536" { 65536 } else { 16384 },
            "{raw}"
        );
    }
    // Non-integral and non-numeric input stays the baseline shapeless
    // invalid-params parse error — no bounds, no typed data.
    for raw in ["1.5", "\"16384\"", "true"] {
        let error = crate::app_server::connection::parse_params::<WorkerActivityParams>(Some(
            serde_json::from_str(&format!(
                "{{\"sessionId\":\"s\",\"taskId\":\"budget\",\"maxBytes\":{raw}}}"
            ))
            .unwrap(),
        ))
        .expect_err("not a byte budget");
        assert_eq!(error.code, crate::protocol::INVALID_PARAMS, "{raw}");
        let data = serde_json::to_value(&error).unwrap();
        assert!(
            data.get("data").is_none() || data["data"].is_null(),
            "the generic parse error keeps the baseline shape: {data}"
        );
    }
}

/// The lock-free creation path: a mint whose file creation fails
/// publishes that same failure to everyone who joined, the slot
/// frees, and a retry after the cause is gone mints and builds
/// normally — one-way throughout, driven by hand through the real
/// entry mechanics.
#[test]
fn mint_creation_outside_the_lock_shares_failures_and_recovers() {
    let fx = Fx::new();
    let session = uuid::Uuid::new_v4();
    fx.create("mint", session);
    fx.running_codex("mint");
    write_source(
        &fx.received_file("mint"),
        &received_event(true, text_message("minted fact")),
    );
    let entry = crate::worker::lookback::cache::anchor_entry(
        &Arc::new(Mutex::new(HashMap::new())),
        &fx.registry(),
        &fx.project.key,
        "mint",
    );
    use crate::worker::lookback::cache::Claim;
    // The first claim of a task never seen must be a MINT decision —
    // the file does not exist yet, and crucially creation has NOT run
    // inside the entry lock.
    let first = entry.claim();
    let Claim::Mint(shared) = first else {
        panic!("the first claim mints outside the lock: {first:?}");
    };
    // Joiners of the in-flight slot follow the same outcome.
    let joined = entry.claim();
    let Claim::Follower(_) = joined else {
        panic!("a concurrent claim joins the mint: {joined:?}");
    };
    // Make creation fail honestly: no cache root directory at all —
    // the parent of the cache root is missing because the home itself
    // is obstructed at that exact path.
    let cache_parent = fx.paths.root().join("cache");
    std::fs::create_dir_all(&cache_parent).unwrap();
    let root_path = cache_parent.join("worker-activity");
    std::fs::write(&root_path, b"obstruction").unwrap();
    let error = entry
        .mint(&fx.registry().paths, "mint")
        .expect_err("creation fails");
    entry.finish_build(&shared, Err(error));
    // The slot freed; a fresh claim after the failure is again a mint.
    std::fs::remove_file(&root_path).unwrap();
    let retry = entry.claim();
    let Claim::Mint(retry_shared) = retry else {
        panic!("the retry mints again: {retry:?}");
    };
    let generation = entry
        .mint(&fx.registry().paths, "mint")
        .expect("creation recovers");
    let step =
        crate::worker::lookback::cache::run_build(&generation, &fx.project, &fx.registry().paths)
            .unwrap();
    entry.finish_build(
        &retry_shared,
        Ok(Arc::new(Built {
            generation: Arc::clone(&generation),
            step,
        })),
    );
    // The anchored generation is now healthy and hits incremental.
    assert!(
        matches!(entry.claim(), Claim::Leader(_, _) | Claim::Hit(_)),
        "anchored after the recovery"
    );
}

/// The follower half of the FD-lifecycle contract: a follower whose
/// first pass already finished — but whose reply future was never
/// consumed — holds the FD-carrying shared outcome THROUGH ITS LEASE.
/// The count `session/close` waits on is nonzero exactly as long as
/// any unconsumed reference can still pin the file: while the parked
/// future exists the admission count is 1; once it drops, the count
/// falls to zero and — with the host table cleared — the descriptor
/// itself is closed. This is the mirror image of the leader test
/// above: there nothing survives unticketed because conversion
/// happened inside the closure; here survival is explicit and
/// bounded by the lease.
#[test]
fn follower_outcome_is_leased_until_the_future_is_consumed_or_dropped() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};
    let fx = Fx::new();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    let owner = uuid::Uuid::new_v4();
    fx.create("fdwait", owner);
    fx.running_codex("fdwait");
    write_source(
        &fx.received_file("fdwait"),
        &received_event(true, text_message("leased outcome")),
    );
    let host = HostEmu::new();
    let member = membership(&fx, &[owner], &["fdwait"]);
    // The test holds the leader position of the real entry, so the
    // pipeline request is deterministically a follower.
    let entry = crate::worker::lookback::cache::anchor_entry(
        &host.entries,
        &fx.registry(),
        &fx.project.key,
        "fdwait",
    );
    let (generation, shared) = lead_of(&fx, &entry, "fdwait");
    let table = Arc::clone(&host.entries);
    let registry = fx.registry();
    let key = fx.project.key.clone();
    let pipeline_entry = Arc::clone(&entry);
    let future = crate::app_server::handlers::workers::activity_pipeline(
        fx.registry(),
        fx.project.clone(),
        move |_| Arc::clone(&pipeline_entry),
        move || Ok(member),
        admit(&host),
        "fdwait",
        None,
        crate::worker::lookback::derived::PAGE_MAX_BYTES as u64,
    );
    let parked = rt.block_on(async {
        let parked = tokio::task::spawn_blocking(move || {
            let mut future = Box::pin(future);
            assert!(matches!(
                future
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop())),
                Poll::Pending
            ));
            future
        })
        .await
        .unwrap();
        tokio::task::spawn_blocking(|| ()).await.unwrap();
        parked
    });
    // The leader now finishes and publishes: the shared outcome —
    // carrying the generation and its open file — is already inside
    // the unconsumed follower's completed first pass.
    let step =
        crate::worker::lookback::cache::run_build(&generation, &fx.project, &fx.registry().paths)
            .unwrap();
    entry.finish_build(
        &shared,
        Ok(Arc::new(Built {
            generation: Arc::clone(&generation),
            step,
        })),
    );
    // The leader's closure is done — its own copies of the shared slot
    // die with it, exactly like the production first pass exiting.
    drop(shared);
    assert_eq!(
        host.live.load(Ordering::SeqCst),
        1,
        "the async lease covers the unconsumed FD-carrying outcome — close would wait"
    );
    // Drop every non-lease anchor: the host table, the test's own
    // references. The file must STILL be open — leased — but only
    // through the parked future.
    let file = Arc::downgrade(generation.file_for_test());
    drop(generation);
    host.entries.lock().unwrap().clear();
    drop(entry);
    assert!(
        file.upgrade().is_some(),
        "the lease keeps the outcome reachable — bounded, honest retention"
    );
    // The moment the unconsumed future dies, the lease and the
    // outcome die together: count zero, descriptor closed.
    drop(parked);
    assert_eq!(
        host.live.load(Ordering::SeqCst),
        0,
        "the lease dropped with the future"
    );
    assert!(
        file.upgrade().is_none(),
        "with the lease gone and the table cleared the file is closed"
    );
}

/// The destruction order of the follower's page closure: the working
/// ticket is the LAST thing the closure releases — strictly after
/// every FD-carrying reference it protects. Driven exactly like a
/// cancelled request: the future is dropped while the page closure is
/// already queued, so the closure runs to completion on its own and
/// the ordering must come from its own scope structure, never from
/// the capture order. `session/close` waits on the ticket count; this
/// test emulates the close instant inside the last ticket's drop:
/// the host table is cleared there, and because the entry and the
/// generation are already gone by then, the file is already closed.
/// Before the fix the closure captured both into its environment —
/// released only after the ticket — so the file was still readable at
/// exactly that moment.
struct ObservedTicket {
    live: Arc<AtomicUsize>,
    on_drop: Option<Box<dyn FnOnce() + Send>>,
}

impl Drop for ObservedTicket {
    fn drop(&mut self) {
        let previous = self.live.fetch_sub(1, Ordering::SeqCst);
        if let Some(observe) = self.on_drop.take() {
            assert_eq!(previous, 1, "this is the very last ticket");
            observe();
        }
    }
}

#[test]
fn page_closure_releases_fd_before_the_last_ticket() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};
    let fx = Fx::new();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    let owner = uuid::Uuid::new_v4();
    let task = "page-drop";
    fx.create(task, owner);
    fx.running_codex(task);
    write_source(
        &fx.received_file(task),
        &received_event(true, text_message(task)),
    );
    let host = HostEmu::new();
    let membership_once = membership(&fx, &[owner], &[task]);
    let table = Arc::clone(&host.entries);
    let registry = fx.registry();
    let project_key = fx.project.key.clone();
    let entry = crate::worker::lookback::cache::anchor_entry(&table, &registry, &project_key, task);
    let (generation, shared) = lead_of(&fx, &entry, task);
    let weak = Arc::downgrade(generation.file_for_test());
    // The close emulation: at the drop of the LAST ticket (the page
    // closure's own) the host table is cleared, exactly like the close
    // path after the count reaches zero, and the file must already be
    // unreachable.
    let table_at_close = Arc::clone(&host.entries);
    let weak_at_close = Arc::downgrade(generation.file_for_test());
    let seen = Arc::new(AtomicUsize::new(0));
    let seen_at_close = Arc::clone(&seen);
    let admits = Arc::new(AtomicUsize::new(0));
    let sequence = Arc::clone(&admits);
    let count = Arc::clone(&host.live);
    let future = crate::app_server::handlers::workers::activity_pipeline(
        fx.registry(),
        fx.project.clone(),
        move |id| crate::worker::lookback::cache::anchor_entry(&table, &registry, &project_key, id),
        move || Ok(membership_once),
        move || {
            let serial = sequence.fetch_add(1, Ordering::SeqCst);
            count.fetch_add(1, Ordering::SeqCst);
            let mut ticket = ObservedTicket {
                live: Arc::clone(&count),
                on_drop: None,
            };
            if serial == 2 {
                let file = weak_at_close.clone();
                let table = Arc::clone(&table_at_close);
                let observation = Arc::clone(&seen_at_close);
                ticket.on_drop = Some(Box::new(move || {
                    drop(std::mem::take(&mut *table.lock().unwrap()));
                    let verdict = if file.upgrade().is_some() { 2 } else { 1 };
                    observation.store(verdict, Ordering::SeqCst);
                }));
            }
            Ok(ticket)
        },
        task,
        None,
        16384,
    );
    // Park the future after its first pass without consuming it, then
    // drop it while the page closure is queued: the cancelled-request
    // shape. Everything is one-way — manual single polls, explicit
    // publication.
    let parked = rt.block_on(async {
        let parked = tokio::task::spawn_blocking(move || {
            let mut future = Box::pin(future);
            assert!(matches!(
                future
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop())),
                Poll::Pending
            ));
            future
        })
        .await
        .unwrap();
        tokio::task::spawn_blocking(|| ()).await.unwrap();
        parked
    });
    assert_eq!(
        host.live.load(Ordering::SeqCst),
        1,
        "the follower's lease alone is counted"
    );
    let step =
        crate::worker::lookback::cache::run_build(&generation, &fx.project, &fx.registry().paths)
            .unwrap();
    entry.finish_build(
        &shared,
        Ok(Arc::new(Built {
            generation: Arc::clone(&generation),
            step,
        })),
    );
    drop(shared);
    drop(entry);
    drop(generation);
    // Advance once more so the follower wake-up enqueues the page
    // closure, then drop the future unconsumed: the closure completes
    // on its own, inside the pool.
    rt.block_on(async {
        tokio::task::spawn_blocking(move || {
            let mut parked = parked;
            assert!(
                parked
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
            drop(parked);
        })
        .await
        .unwrap();
        // Let the queued closure run to completion: the pool round
        // trip is a one-way boundary, never a wait on another party.
        tokio::task::spawn_blocking(|| ()).await.unwrap();
    });
    assert_eq!(admits.load(Ordering::SeqCst), 3, "first pass, lease, page");
    assert_eq!(host.live.load(Ordering::SeqCst), 0, "every ticket released");
    assert_eq!(
        seen.load(Ordering::SeqCst),
        1,
        "at the last ticket's drop — the close instant — the file was ALREADY closed"
    );
    assert!(weak.upgrade().is_none(), "no strong reference survives");
}
