//! §8.4 regression evidence for the v7 catalog methods
//! (iphone-loading-design-20261203 §3): the `session/window` total
//! order, first-batch-only probing, the targeted `sessionIds` selector
//! of `session/list`, remote authorization/stripping and the protocol
//! gate.
//!
//! Fixtures are short, host-less and disk-only: `metadata.json` records
//! written directly in the exact shape the production readers validate
//! (schema, identity, RFC 3339 stamps — a record the validator rejects
//! never reaches the reader), then in-memory `dispatch`/`serve_conn`
//! against a real `Server`. No host, no model endpoint, no spawned
//! daemon; the one exception is `probe_owner`'s own `hostname` call
//! inside production code, which only runs for a session with a lock
//! file (the remote strip test — its absence would skip the very
//! foreign-host branch under test). Every test is one request ->
//! assertions or pre-filled one-way frames; nothing waits on another
//! party and nothing sleeps.

use crate::app_server::connection::{Connection, Transport, dispatch, serve_conn};
use crate::app_server::stdio::Frame;
use crate::project::{ProjectIdentity, RuagentPaths};
use crate::protocol::PROTOCOL_VERSION;
use futures_util::FutureExt;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;

/// One scratch root per test; dropped contents only, never pre-existing
/// user data — the paths are fresh UUIDs under the system temp dir.
struct Scratch {
    root: PathBuf,
    paths: RuagentPaths,
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Scratch {
    fn new(label: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("ruagent-sw-{label}-{}", uuid::Uuid::new_v4()));
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        Scratch {
            paths: RuagentPaths::from_root_for_test(home),
            root,
        }
    }

    /// A project whose root is a real directory inside this scratch —
    /// the verbatim path in the metadata and in the identity derivation
    /// are the same string, exactly as `read_sessions` requires.
    fn project(&self, name: &str) -> ProjectIdentity {
        let root = self.root.join(name);
        fs::create_dir_all(&root).unwrap();
        ProjectIdentity::from_recorded_root(&root, false).unwrap()
    }
}

/// Writes one `metadata.json` in the exact production shape — same
/// fields the real `session::create` persists, including the RFC 3339
/// millisecond stamps, with `updated_at` chosen by the test as the
/// ordering input. `status` is the snake_case wire spelling of
/// `SessionStatus`.
fn write_session(
    scratch: &Scratch,
    project: &ProjectIdentity,
    id: &str,
    status: &str,
    stamp: &str,
) {
    let dir = scratch.paths.session_dir(project, id);
    fs::create_dir_all(&dir).unwrap();
    let record = json!({
        "schema_version": 1,
        "id": id,
        "project_id": project.key,
        "status": status,
        "created_at": stamp,
        "updated_at": stamp,
        "title": "window test",
        "model": "local/first",
        "git_root": project.root,
        "is_git": false,
        "last_cwd": project.root,
        "lock_token": null,
        "tags": [],
        "parent_id": null,
    });
    fs::write(
        dir.join("metadata.json"),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
}

fn connection(server: &Arc<crate::app_server::server::Server>) -> Arc<Connection> {
    Connection::new(server.clone(), Transport::Local, mpsc::channel(8).0)
}

fn ids_of(rows: &Value) -> Vec<String> {
    rows.as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_owned())
        .collect()
}

/// `dispatch` errors without requiring `Debug` of the success type
/// (`Attach` has none): the failure itself is the evidence.
fn expect_error(
    result: Result<
        (Value, Option<crate::app_server::connection::Attach>),
        crate::protocol::RpcError,
    >,
    because: &str,
) -> crate::protocol::RpcError {
    match result {
        Err(error) => error,
        Ok((value, _)) => panic!("{because}: unexpectedly succeeded with {value}"),
    }
}

fn frame(id: u32, method: &str, params: Value) -> Frame {
    Frame::Line(
        serde_json::to_vec(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .unwrap(),
    )
}

/// Real device/grant records on disk, loaded through `Daemon::load` —
/// the same shapes pairing and `project/grant` persist. `Daemon::load`
/// only reads files; nothing binds a socket.
fn daemon_with_grant(
    dir: &Path,
    device_id: &str,
    project: &ProjectIdentity,
) -> Arc<crate::daemon::Daemon> {
    fs::create_dir_all(dir).unwrap();
    let token = "d".repeat(64);
    std::fs::write(
        dir.join("devices.json"),
        serde_json::to_string(&json!({
            "devices": [{
                "deviceId": device_id,
                "name": "window-test phone",
                "tokenSha256": crate::persist::sha256_hex(token.as_bytes()),
                "createdAt": "2026-01-01T00:00:00.000+00:00",
                "lastSeen": "2026-01-01T00:00:00.000+00:00",
                "revoked": false,
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.join("access.json"),
        serde_json::to_string(&json!({
            "remote": {"enabled": true, "port": 4555},
            "importedProjects": [{
                "projectKey": project.key,
                "root": project.root.to_string_lossy(),
                "displayName": project.display_name,
                "isGit": project.is_git,
                "importedAt": "2026-01-01T00:00:00.000+00:00",
            }],
            "grants": [{
                "grantId": "grt-window-test",
                "deviceId": device_id,
                "projectKey": project.key,
                "root": project.root.to_string_lossy(),
                "displayName": project.display_name,
                "grantedAt": "2026-01-01T00:00:00.000+00:00",
            }],
        }))
        .unwrap(),
    )
    .unwrap();
    crate::daemon::Daemon::load(dir.to_path_buf()).expect("the daemon state loads")
}

/// The exact wire row of an unprobed session: every field of the
/// unchanged summary shape, pinned so a silent projection change fails.
fn row(id: &str, status: &str, updated: &str) -> Value {
    json!({
        "id": id,
        "title": "window test",
        "status": status,
        "updatedAt": updated,
        "model": "local/first",
        "tags": [],
        "owner": {"kind": "none"},
    })
}

const T1: &str = "2026-01-01T00:00:00.000Z";
const T2: &str = "2026-01-02T00:00:00.000Z";
const T3: &str = "2026-01-03T00:00:00.000Z";

// Deterministic UUIDs: the tie-break direction is fixed in the fixture,
// not in whatever the rng produced.
const ID_A: &str = "00000000-0000-4000-8000-00000000000a";
const ID_B: &str = "00000000-0000-4000-8000-00000000000b";
const ID_C: &str = "00000000-0000-4000-8000-00000000000c";
const ID_D: &str = "00000000-0000-4000-8000-00000000000d";

/// §8.4: `ids` is the COMPLETE total order — updatedAt desc, ties by id
/// desc — computed independently in the test; `rows` is exactly the
/// leading slice of that same ordering; a foreign project's session
/// never enters the window; the empty project answers two empty arrays;
/// rows above 50 is invalid params.
#[tokio::test]
async fn window_total_order_ties_and_scoping() {
    let scratch = Scratch::new("order");
    let project = scratch.project("proj-a");
    let foreign = scratch.project("proj-b");
    // T1 ties three times: c > b > a descends by id.
    write_session(&scratch, &project, ID_A, "stopped", T1);
    write_session(&scratch, &project, ID_B, "stopped", T1);
    write_session(&scratch, &project, ID_C, "stopped", T1);
    write_session(&scratch, &project, ID_D, "stopped", T3);
    write_session(&scratch, &foreign, ID_A, "stopped", T3); // same uuid, other project
    let server = Arc::new(crate::app_server::server::Server::new(
        scratch.paths.clone(),
    ));
    let conn = connection(&server);

    let window = dispatch(
        &conn,
        "session/window",
        Some(json!({"projectKey": project.key, "rows": 50})),
    )
    .await
    .expect("the window answers")
    .0;
    assert_eq!(
        window["ids"],
        json!([ID_D, ID_C, ID_B, ID_A]),
        "independent expectation: T3 first, then the T1 tie by id desc"
    );
    assert_eq!(
        ids_of(&window["rows"]),
        vec![ID_D, ID_C, ID_B, ID_A],
        "rows: 50 covers the whole order, same order"
    );

    let window = dispatch(
        &conn,
        "session/window",
        Some(json!({"projectKey": project.key, "rows": 2})),
    )
    .await
    .expect("truncated window answers")
    .0;
    assert_eq!(ids_of(&window["rows"]), vec![ID_D, ID_C]);
    assert_eq!(window["ids"].as_array().unwrap().len(), 4);

    let check = dispatch(
        &conn,
        "session/window",
        Some(json!({"projectKey": project.key, "rows": 0})),
    )
    .await
    .expect("the pure id check answers")
    .0;
    assert_eq!(check["ids"].as_array().unwrap().len(), 4);
    assert_eq!(check["rows"].as_array().unwrap().len(), 0);

    let empty = dispatch(
        &conn,
        "session/window",
        Some(json!({"projectKey": scratch.project("proj-empty").key, "rows": 50})),
    )
    .await
    .expect("an empty project answers")
    .0;
    assert_eq!(empty, json!({"ids": [], "rows": []}));

    let error = expect_error(
        dispatch(
            &conn,
            "session/window",
            Some(json!({"projectKey": project.key, "rows": 51})),
        )
        .await,
        "rows 51 must be refused",
    );
    assert_eq!(error.code, crate::protocol::INVALID_PARAMS);
}

/// §8.4: rows beyond the first batch are never probed — the damaged
/// lock at position two cannot fail `rows: 0` or `rows: 1`, while the
/// same damage inside the batch surfaces the real decode error. The
/// unchanged full listing is pinned field-by-field, both filters.
#[tokio::test]
async fn probe_boundary_and_legacy_rows() {
    let scratch = Scratch::new("probe");
    let project = scratch.project("proj");
    write_session(&scratch, &project, ID_A, "active", T2);
    write_session(&scratch, &project, ID_B, "archived", T1);
    let server = Arc::new(crate::app_server::server::Server::new(
        scratch.paths.clone(),
    ));
    let conn = connection(&server);

    // The legacy full listing, exact rows: default drops the archived
    // session, includeArchived keeps it — both unchanged in shape.
    let full = dispatch(
        &conn,
        "session/list",
        Some(json!({"projectKey": project.key})),
    )
    .await
    .expect("the full listing answers")
    .0;
    assert_eq!(full, json!([row(ID_A, "active", T2)]));
    let inclusive = dispatch(
        &conn,
        "session/list",
        Some(json!({"projectKey": project.key, "includeArchived": true})),
    )
    .await
    .expect("the archived-inclusive listing answers")
    .0;
    assert_eq!(
        inclusive,
        json!([row(ID_A, "active", T2), row(ID_B, "archived", T1)])
    );

    fs::write(
        scratch
            .paths
            .session_dir(&project, ID_B)
            .join("session.lock"),
        "{ not json",
    )
    .unwrap();
    let window = |rows: u32| {
        let conn = conn.clone();
        let key = project.key.clone();
        async move {
            dispatch(
                &conn,
                "session/window",
                Some(json!({"projectKey": key, "rows": rows, "includeArchived": true})),
            )
            .await
        }
    };
    assert_eq!(
        window(0).await.expect("rows: 0 probes nothing").0,
        json!({"ids": [ID_A, ID_B], "rows": []})
    );
    assert_eq!(
        window(1).await.expect("rows: 1 stays before the damage").0,
        json!({"ids": [ID_A, ID_B], "rows": [row(ID_A, "active", T2)]})
    );
    let error = expect_error(
        window(2).await,
        "the damaged lock inside the batch must fail",
    );
    assert!(
        error.message.contains("invalid lock record"),
        "{}",
        error.message
    );
}

/// §8.4 counterexample (review item 2): the window's archived tail must
/// be re-readable — by id the SAME explicit `includeArchived` filter
/// applies: omitted or false excludes archived, true returns the row.
#[tokio::test]
async fn archived_tail_is_fetchable_with_the_same_filter() {
    let scratch = Scratch::new("archived");
    let project = scratch.project("proj");
    write_session(&scratch, &project, ID_A, "active", T2);
    write_session(&scratch, &project, ID_B, "archived", T1);
    let server = Arc::new(crate::app_server::server::Server::new(
        scratch.paths.clone(),
    ));
    let conn = connection(&server);

    let window = dispatch(
        &conn,
        "session/window",
        Some(json!({"projectKey": project.key, "rows": 1, "includeArchived": true})),
    )
    .await
    .expect("the inclusive window answers")
    .0;
    assert_eq!(window["ids"], json!([ID_A, ID_B]));
    assert_eq!(ids_of(&window["rows"]), vec![ID_A]);

    let targeted = |extra: Value| {
        let conn = conn.clone();
        let key = project.key.clone();
        async move {
            let mut params = json!({"projectKey": key, "sessionIds": [ID_B]});
            params
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            dispatch(&conn, "session/list", Some(params)).await
        }
    };
    assert_eq!(
        targeted(json!({})).await.expect("by-id answers").0,
        json!([]),
        "archived is absent without the explicit filter"
    );
    assert_eq!(
        targeted(json!({"includeArchived": false}))
            .await
            .expect("by-id answers")
            .0,
        json!([]),
        "explicit false matches the default"
    );
    assert_eq!(
        targeted(json!({"includeArchived": true}))
            .await
            .expect("by-id answers")
            .0,
        json!([row(ID_B, "archived", T1)]),
        "the archived tail id is fetchable with the same explicit filter"
    );

    // The default window still excludes archived entirely.
    let default_window = dispatch(
        &conn,
        "session/window",
        Some(json!({"projectKey": project.key, "rows": 50})),
    )
    .await
    .expect("the default window answers")
    .0;
    assert_eq!(default_window["ids"], json!([ID_A]));
}

/// §8.4 counterexample (review item 3): the targeted read must not
/// cross the `opening` critical section — under the held lock NONE of
/// the three reads completes (one non-blocking poll each), and after
/// the guard drops the same targeted request answers the real row.
#[tokio::test]
async fn targeted_read_respects_opening() {
    let scratch = Scratch::new("opening");
    let project = scratch.project("proj");
    write_session(&scratch, &project, ID_A, "active", T1);
    let server = Arc::new(crate::app_server::server::Server::new(
        scratch.paths.clone(),
    ));
    let conn = connection(&server);

    let guard = server.opening.lock().await;
    assert!(
        dispatch(
            &conn,
            "session/list",
            Some(json!({"projectKey": project.key}))
        )
        .now_or_never()
        .is_none(),
        "the full list must wait for opening"
    );
    assert!(
        dispatch(
            &conn,
            "session/window",
            Some(json!({"projectKey": project.key, "rows": 0})),
        )
        .now_or_never()
        .is_none(),
        "the window must wait for opening"
    );
    assert!(
        dispatch(
            &conn,
            "session/list",
            Some(json!({"projectKey": project.key, "sessionIds": [ID_A]})),
        )
        .now_or_never()
        .is_none(),
        "the targeted read must wait for opening — it must never see a half-created session"
    );
    drop(guard);
    let answered = dispatch(
        &conn,
        "session/list",
        Some(json!({"projectKey": project.key, "sessionIds": [ID_A]})),
    )
    .await
    .expect("after opening is released the targeted read answers")
    .0;
    assert_eq!(answered, json!([row(ID_A, "active", T1)]));
}

/// §8.4 counterexample (review item 4): damage inside a surviving
/// directory is never read as disappearance — a directory without its
/// metadata fails the batch AND the window, while a directory that is
/// genuinely gone (or never existed) is skipped.
#[tokio::test]
async fn missing_metadata_is_damage_not_disappearance() {
    let scratch = Scratch::new("damage");
    let project = scratch.project("proj");
    write_session(&scratch, &project, ID_A, "stopped", T1);
    write_session(&scratch, &project, ID_B, "stopped", T2);
    let server = Arc::new(crate::app_server::server::Server::new(
        scratch.paths.clone(),
    ));
    let conn = connection(&server);

    // Corruption of a requested session fails the batch with the real error.
    fs::write(
        scratch
            .paths
            .session_dir(&project, ID_B)
            .join("metadata.json"),
        "{ not json",
    )
    .unwrap();
    let error = expect_error(
        dispatch(
            &conn,
            "session/list",
            Some(json!({"projectKey": project.key, "sessionIds": [ID_B]})),
        )
        .await,
        "a damaged requested session fails the batch",
    );
    assert!(!error.message.is_empty());

    // The directory survives but its metadata is gone: error, not absence.
    fs::remove_file(
        scratch
            .paths
            .session_dir(&project, ID_B)
            .join("metadata.json"),
    )
    .unwrap();
    let selected = dispatch(
        &conn,
        "session/list",
        Some(json!({"projectKey": project.key, "sessionIds": [ID_B]})),
    )
    .await;
    assert!(
        selected.is_err(),
        "a surviving directory without metadata must not answer Ok([]): {:?}",
        selected.map(|(value, _)| value)
    );
    assert!(
        dispatch(
            &conn,
            "session/window",
            Some(json!({"projectKey": project.key, "rows": 0})),
        )
        .await
        .is_err(),
        "the window reports the same damage"
    );

    // The directory genuinely gone: skipped — the catalog moved.
    fs::remove_dir_all(scratch.paths.session_dir(&project, ID_B)).unwrap();
    let gone = dispatch(
        &conn,
        "session/list",
        Some(json!({"projectKey": project.key, "sessionIds": [ID_B, ID_A]})),
    )
    .await
    .expect("a truly deleted directory is skipped")
    .0;
    assert_eq!(gone, json!([row(ID_A, "stopped", T1)]));

    // Never existed at all: skipped the same way.
    let never = dispatch(
        &conn,
        "session/list",
        Some(json!({"projectKey": project.key, "sessionIds": [ID_C]})),
    )
    .await
    .expect("a never-existing id is skipped")
    .0;
    assert_eq!(never, json!([]));
}

/// §8.4: the targeted answer keeps the REQUEST order — proven against
/// the time ordering, since [older, newer] is the reverse of the list
/// order — first occurrence wins on duplicates, foreign-project ids are
/// absent, and input validation holds.
#[tokio::test]
async fn targeted_order_dedup_scope_and_validation() {
    let scratch = Scratch::new("targeted");
    let project = scratch.project("proj-a");
    let foreign = scratch.project("proj-b");
    write_session(&scratch, &project, ID_A, "stopped", T1); // older
    write_session(&scratch, &project, ID_B, "stopped", T3); // newer
    write_session(&scratch, &foreign, ID_C, "stopped", T3);
    let server = Arc::new(crate::app_server::server::Server::new(
        scratch.paths.clone(),
    ));
    let conn = connection(&server);

    // [older, newer] is REVERSE time order: only a request-order answer
    // can produce exactly this sequence.
    let reversed = dispatch(
        &conn,
        "session/list",
        Some(json!({"projectKey": project.key, "sessionIds": [ID_A, ID_B]})),
    )
    .await
    .expect("the targeted list answers")
    .0;
    assert_eq!(
        ids_of(&reversed),
        vec![ID_A, ID_B],
        "request order, not time order: the older session first"
    );

    // Duplicates answer the first occurrence once.
    let dedup = dispatch(
        &conn,
        "session/list",
        Some(json!({"projectKey": project.key, "sessionIds": [ID_B, ID_A, ID_B]})),
    )
    .await
    .expect("the duplicated request answers")
    .0;
    assert_eq!(ids_of(&dedup), vec![ID_B, ID_A]);

    // The foreign project's session id is absent, the own one answers.
    let scoped = dispatch(
        &conn,
        "session/list",
        Some(json!({"projectKey": project.key, "sessionIds": [ID_C, ID_A]})),
    )
    .await
    .expect("foreign ids are skipped")
    .0;
    assert_eq!(ids_of(&scoped), vec![ID_A]);

    let too_many = (0..51)
        .map(|i| format!("00000000-0000-4000-8000-{i:012x}"))
        .collect::<Vec<_>>();
    let error = expect_error(
        dispatch(
            &conn,
            "session/list",
            Some(json!({"projectKey": project.key, "sessionIds": too_many})),
        )
        .await,
        "51 ids must be refused",
    );
    assert_eq!(error.code, crate::protocol::INVALID_PARAMS);
    let error = expect_error(
        dispatch(
            &conn,
            "session/list",
            Some(json!({"projectKey": project.key, "sessionIds": ["not-a-uuid"]})),
        )
        .await,
        "a malformed id must be refused",
    );
    assert_eq!(error.code, crate::protocol::INVALID_PARAMS);
}

/// §8.4: remote authorization and stripping end-to-end — one pre-filled
/// frame sequence, exact bounded replies, the serving task joined. The
/// device authenticates with its real token; ungranted projects get the
/// templated contract; the granted targeted row of a session locked by
/// a FOREIGN HOST is `heldByOther` — the hostname the local projection
/// carries never crosses (removing `strip_owner` fails this test).
#[tokio::test]
async fn remote_wire_auth_scope_and_owner_strip() {
    let scratch = Scratch::new("remote");
    let project = scratch.project("proj");
    write_session(&scratch, &project, ID_A, "active", T2);
    write_session(&scratch, &project, ID_B, "stopped", T1);
    // A live other process stays held on native local storage despite
    // the foreign hostname. Either storage verdict redacts its identity.
    let owner_pid = nix::unistd::getppid().as_raw() as u32;
    let owner_start = crate::process::query_process_start(owner_pid)
        .unwrap()
        .unwrap();
    fs::write(
        scratch
            .paths
            .session_dir(&project, ID_A)
            .join("session.lock"),
        serde_json::to_vec(&json!({
            "pid": owner_pid,
            "start_time": owner_start,
            "hostname": "definitely-not-this-test-host",
            "token": "t",
        }))
        .unwrap(),
    )
    .unwrap();
    let daemon_dir = scratch.root.join("daemon");
    let daemon = daemon_with_grant(&daemon_dir, "dev-window-test", &project);
    let server = Arc::new(crate::app_server::server::Server::with_daemon(
        scratch.paths.clone(),
        daemon,
    ));
    let (frames, inbound) = mpsc::channel(8);
    let (outbound, mut replies) = mpsc::channel(8);
    let conn = Connection::new(server, Transport::Remote, outbound);
    frames
        .try_send(frame(
            1,
            "initialize",
            json!({"clientInfo": {"name": "test", "version": "1"}, "protocolVersion": PROTOCOL_VERSION, "deviceToken": "d".repeat(64)}),
        ))
        .unwrap();
    frames
        .try_send(frame(
            2,
            "session/list",
            json!({"projectKey": project.key, "sessionIds": [ID_A]}),
        ))
        .unwrap();
    frames
        .try_send(frame(
            3,
            "session/window",
            json!({"projectKey": "aa".repeat(32), "rows": 0}),
        ))
        .unwrap();
    frames
        .try_send(frame(
            4,
            "session/list",
            json!({"projectKey": "aa".repeat(32), "sessionIds": [ID_A]}),
        ))
        .unwrap();
    frames
        .try_send(frame(
            5,
            "session/window",
            json!({"projectKey": project.key, "rows": 51}),
        ))
        .unwrap();
    let task = tokio::spawn(serve_conn(conn, inbound));
    let mut received = std::collections::BTreeMap::new();
    // ONE deadline around exactly the five expected replies — no
    // per-frame reset, a missing reply fails by timeout.
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        for _ in 0..5 {
            let message: Value =
                serde_json::from_slice(&replies.recv().await.expect("five replies")).unwrap();
            received.insert(message["id"].as_u64().unwrap(), message);
        }
    })
    .await
    .expect("the five replies arrive within one deadline");
    drop(frames);
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(10), task)
            .await
            .expect("the serving task ends after EOF")
            .expect("the serving task does not panic")
            .is_empty(),
        "no serving failures"
    );

    assert_eq!(
        received[&1]["result"]["protocolVersion"],
        json!(PROTOCOL_VERSION)
    );
    assert_eq!(
        received[&1]["result"]["auth"]["scope"]["grantedProjectKeys"],
        json!([project.key])
    );
    let granted_row = &received[&2]["result"][0];
    assert_eq!(granted_row["id"], json!(ID_A));
    assert_eq!(
        granted_row["owner"],
        json!({"kind": "heldByOther"}),
        "the foreign-host holder is stripped — the hostname must not cross"
    );
    for id in [3, 4] {
        assert_eq!(
            received[&id]["error"]["data"]["code"],
            json!("NOT_AUTHORIZED"),
            "{id}: ungranted projects are refused before any read"
        );
        assert_eq!(
            received[&id]["error"]["message"],
            json!("not authorized"),
            "{id}: the templated contract, never local detail"
        );
    }
    assert_eq!(received[&5]["error"]["code"], json!(-32602));

    // The local wire of the SAME lock carries its identity — proof the
    // strip removed real detail rather than the fixture never having any.
    let local_conn = Connection::new(
        {
            let server = crate::app_server::server::Server::new(scratch.paths.clone());
            std::sync::Arc::new(server)
        },
        Transport::Local,
        mpsc::channel(8).0,
    );
    let local = dispatch(
        &local_conn,
        "session/list",
        Some(json!({"projectKey": project.key, "sessionIds": [ID_A]})),
    )
    .await
    .expect("the local targeted read answers")
    .0;
    match local[0]["owner"]["kind"].as_str() {
        Some("process") => assert_eq!(local[0]["owner"]["pid"], json!(owner_pid)),
        Some("otherHost") => assert_eq!(
            local[0]["owner"]["hostname"],
            json!("definitely-not-this-test-host")
        ),
        _ => panic!("locally the same live lock reports its identity: {local}"),
    }
}

/// §8.4: protocol-5 and protocol-6 clients cannot initialize against the
/// v7 kernel; the mismatch error carries both versions and v7 connects.
/// Pre-filled one-way frames, EOF, the serving task joined.
#[tokio::test]
async fn protocols_before_eight_are_rejected_eight_is_accepted() {
    let scratch = Scratch::new("versions");
    let project = scratch.project("proj");
    write_session(&scratch, &project, ID_A, "stopped", T1);
    let server = Arc::new(crate::app_server::server::Server::new(
        scratch.paths.clone(),
    ));
    let (frames, inbound) = mpsc::channel(8);
    let (outbound, mut replies) = mpsc::channel(8);
    let conn = Connection::new(server, Transport::Stdio, outbound);
    for (id, version) in [(1, 5), (2, 6), (3, 7), (4, 8)] {
        frames
            .try_send(frame(
                id,
                "initialize",
                json!({"clientInfo": {"name": "test", "version": "1"}, "protocolVersion": version}),
            ))
            .unwrap();
    }
    frames
        .try_send(frame(
            5,
            "session/list",
            json!({"projectKey": project.key, "sessionIds": [ID_A, ID_A]}),
        ))
        .unwrap();
    drop(frames);
    assert!(
        serve_conn(conn, inbound).await.is_empty(),
        "no serving failures"
    );
    for version in [5, 6, 7] {
        let mismatch: Value = serde_json::from_slice(&replies.try_recv().unwrap()).unwrap();
        assert_eq!(
            mismatch["error"]["data"]["code"],
            json!("PROTOCOL_MISMATCH")
        );
        assert!(
            mismatch["error"]["message"]
                .as_str()
                .unwrap()
                .contains(&format!("client protocol {version} but kernel protocol 8")),
            "{}",
            mismatch["error"]["message"]
        );
    }
    let accepted: Value = serde_json::from_slice(&replies.try_recv().unwrap()).unwrap();
    assert_eq!(accepted["result"]["protocolVersion"], json!(8));
    // Wire-level dedup evidence: [id, id] answers the first occurrence once.
    let dedup: Value = serde_json::from_slice(&replies.try_recv().unwrap()).unwrap();
    assert_eq!(ids_of(&dedup["result"]), vec![ID_A]);
}

/// Saves one user input through the real append path as the session's
/// context and answers its timestamp in the list format (UTC, ms, `Z`).
fn save_user_input(scratch: &Scratch, project: &ProjectIdentity, id: &str) -> String {
    use crate::context::{CanonicalBlock, ContextMessage, ContextRole, ContextState, MessageId};
    let path = scratch.paths.session_dir(project, id).join("context.json");
    let mut context = ContextState::new();
    context
        .append_canonical_records(&[ContextMessage {
            origin: crate::context::Origin::UserInput,
            id: MessageId::new(0),
            role: ContextRole::User,
            blocks: vec![CanonicalBlock::Text {
                text: "question".into(),
            }],
            provenance: None,
            raw_payload: None,
            metadata: Default::default(),
        }])
        .unwrap();
    context.save_atomic(&path).unwrap();
    let stamp = context.messages()[0].metadata["timestamp"]
        .as_str()
        .unwrap();
    chrono::DateTime::parse_from_rfc3339(stamp)
        .unwrap()
        .with_timezone(&chrono::Utc)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// The list time is the last message's, never the metadata write time:
/// A's metadata claims 2099 (a polluted open/close stamp) while its only
/// message is from now; B has no context and keeps its 2050 stamp. The
/// window, the full listing and the project's newest time all agree.
#[tokio::test]
async fn window_and_list_report_last_message_time() {
    let scratch = Scratch::new("last-message");
    let project = scratch.project("proj-time");
    write_session(
        &scratch,
        &project,
        ID_A,
        "stopped",
        "2099-01-01T00:00:00.000Z",
    );
    let message_time = save_user_input(&scratch, &project, ID_A);
    write_session(
        &scratch,
        &project,
        ID_B,
        "stopped",
        "2050-01-01T00:00:00.000Z",
    );
    let server = Arc::new(crate::app_server::server::Server::new(
        scratch.paths.clone(),
    ));
    let conn = connection(&server);

    let window = dispatch(
        &conn,
        "session/window",
        Some(json!({"projectKey": project.key, "rows": 50})),
    )
    .await
    .expect("the window answers")
    .0;
    assert_eq!(window["ids"], json!([ID_B, ID_A]));
    assert_eq!(
        window["rows"],
        json!([
            row(ID_B, "stopped", "2050-01-01T00:00:00.000Z"),
            row(ID_A, "stopped", &message_time),
        ])
    );

    let listed = dispatch(
        &conn,
        "session/list",
        Some(json!({"projectKey": project.key})),
    )
    .await
    .expect("the listing answers")
    .0;
    assert_eq!(ids_of(&listed), vec![ID_B, ID_A]);
    assert_eq!(listed[1]["updatedAt"], json!(message_time));

    let projects = dispatch(&conn, "project/list", Some(json!({})))
        .await
        .expect("the project list answers")
        .0;
    assert_eq!(
        projects[0]["lastUpdated"],
        json!("2050-01-01T00:00:00.000Z"),
        "the project's newest time is its newest session's list time"
    );
}
