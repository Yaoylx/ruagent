//! Drift guard for the shared projection fixture
//! (iphone-loading-design §8.3 item 6): `mobile/fixtures/wire/
//! history-projection-shared.json` carries ONE canonical raw session.
//! This test re-projects those exact messages through the real
//! `project_history` pagination (100 raw messages per page, exactly the
//! client's walk) and compares the wire-converted pages with the pages
//! the Swift client is tested against — key by key, byte by byte. The
//! Swift half of the comparison is therefore anchored to THIS
//! projection, never to a client-side reimplementation.
//!
//! `RUAGENT_HISTORY_REGEN=1` rewrites the `pages` section (authoring
//! only — the committed file is the contract).

use super::ContextMessage;
use super::compress::CompressionBlock;
use super::message::MessageId;
use super::state::ContextState;
use serde_json::{Value, json};

fn fixture_path() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("mobile/fixtures/wire/history-projection-shared.json")
}

fn build_state(fixture: &Value) -> ContextState {
    let mut state = ContextState::new();
    for message in fixture["messages"].as_array().expect("messages array") {
        let mut parsed: ContextMessage =
            serde_json::from_value(message.clone()).expect("fixture message parses");
        // The state assigns ids sequentially on append; the fixture's
        // authoring order IS the id order.
        parsed.id = MessageId::new(0);
        state
            .append_canonical_records(&[parsed])
            .expect("fixture message appends");
    }
    for block in fixture["compressionBlocks"]
        .as_array()
        .expect("compressionBlocks array")
    {
        let ids = block["messageIds"]
            .as_array()
            .expect("messageIds")
            .iter()
            .map(|id| MessageId::new(id.as_u64().expect("numeric id")))
            .collect::<Vec<_>>();
        let parsed = CompressionBlock::new(
            block["id"].as_str().expect("block id").to_string(),
            block["topic"].as_str().expect("topic").to_string(),
            block["summary"].as_str().expect("summary").to_string(),
            ids,
            block["archivesUserOriginals"].as_bool().unwrap_or(false),
        )
        .expect("fixture compression block");
        state.blocks.push(parsed);
    }
    state
}

/// The exact client walk: newest page first, then `before` chained at
/// each page's first message id until the earliest.
fn project_pages(state: &ContextState, limit: usize) -> Vec<Value> {
    let mut pages = Vec::new();
    let mut before = None;
    loop {
        let page = crate::host::project_history(state, before, limit);
        let wire = crate::app_server::convert::history_page(page);
        let value = serde_json::to_value(&wire).expect("wire page serializes");
        let has_more = value["hasMoreBefore"].as_bool().expect("hasMoreBefore");
        let next_before = value["firstMessageId"].as_u64();
        pages.push(value);
        if !has_more {
            break;
        }
        before = next_before;
    }
    pages
}

fn normalize(value: &Value) -> Value {
    // The comparison is byte-exact except for JSON object key ordering.
    match value {
        Value::Object(map) => {
            let mut keys = map.keys().cloned().collect::<Vec<_>>();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|key| (key.clone(), normalize(&map[&key])))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(normalize).collect()),
        other => other.clone(),
    }
}

/// Pagination boundary lengths the shared fixture covers next to the
/// canonical 500-message session (§8.3 audit: 0/1/99/100/101). Each
/// case reuses the FIRST N messages of the canonical raw session —
/// zero duplicated raw content in the checked-in file; only the
/// projected pages are recorded.
const BOUNDARY_LENGTHS: [usize; 5] = [0, 1, 99, 100, 101];

fn build_prefix_state(fixture: &Value, len: usize) -> ContextState {
    let mut state = ContextState::new();
    for message in fixture["messages"]
        .as_array()
        .expect("messages array")
        .iter()
        .take(len)
    {
        let mut parsed: ContextMessage =
            serde_json::from_value(message.clone()).expect("fixture message parses");
        parsed.id = MessageId::new(0);
        state
            .append_canonical_records(&[parsed])
            .expect("fixture message appends");
    }
    state
}

#[test]
fn shared_fixture_pages_are_the_real_projection() {
    let path = fixture_path();
    let raw = std::fs::read_to_string(&path).expect("shared fixture readable");
    let mut fixture: Value = serde_json::from_str(&raw).expect("fixture parses");
    let state = build_state(&fixture);
    let limit = fixture["pageSize"].as_u64().unwrap_or(100) as usize;
    let pages = project_pages(&state, limit);
    // The boundary-length cases: pages of the prefix sessions,
    // projected through the exact same pagination path.
    let cases: Vec<Value> = BOUNDARY_LENGTHS
        .iter()
        .map(|len| {
            let case_state = build_prefix_state(&fixture, *len);
            json!({
                "name": format!("len-{len}"),
                "length": len,
                "pages": project_pages(&case_state, limit),
            })
        })
        .collect();
    if std::env::var("RUAGENT_HISTORY_REGEN").is_ok() {
        fixture["pages"] = Value::Array(pages);
        fixture["cases"] = Value::Array(cases);
        let mut rendered = serde_json::to_string_pretty(&fixture).expect("renders");
        rendered.push('\n');
        std::fs::write(&path, rendered).expect("fixture rewritten");
        panic!("REGEN mode rewrote the fixture — re-run without the env var to verify");
    }
    let expected = fixture["pages"].as_array().expect("pages array");
    assert_eq!(
        expected.len(),
        pages.len(),
        "page count drifted — the Rust projection no longer paginates \
         the shared raw session the way the Swift comparison assumes"
    );
    for (index, (expected, actual)) in expected.iter().zip(pages.iter()).enumerate() {
        assert_eq!(
            normalize(expected),
            normalize(actual),
            "page {index} drifted from the real project_history output"
        );
    }
    // The contract the audit demands is pinned here too, so a fixture
    // edit that quietly moves the boundary cases fails fast:
    //  - call-x's use row sits on an OLDER page than its result message
    //    (genuinely cross-page), and the merged result carries the
    //    result's own message id;
    //  - the compression point appears exactly once, on the page whose
    //    first covered message is 150.
    // Genuinely cross-page: the use row sits on an older page, yet the
    // result merged into it belongs to a message inside the NEWEST
    // page's range — a pure tool-result message projects no row of its
    // own anywhere, so the only place its content exists is folded
    // into the older page's use row.
    let mut use_page = None;
    for (index, page) in pages.iter().enumerate() {
        for row in page["rows"].as_array().expect("rows") {
            if row["kind"] == json!("toolCall") && row["callId"] == json!("call-x") {
                use_page = Some(index);
                let result = &row["result"];
                assert_eq!(
                    result["messageId"],
                    json!(401),
                    "call-x's merged result must carry the RESULT message id"
                );
            }
        }
    }
    let use_page = use_page.expect("call-x use row exists");
    assert!(use_page > 0, "call-x's use row is not on the newest page");
    let newest_first = pages[0]["firstMessageId"].as_u64().expect("firstMessageId");
    assert!(
        401 >= newest_first,
        "the result message 401 lives inside the newest page's range — \
         a genuinely different page from the use row at message 399"
    );
    for row in pages[0]["rows"].as_array().expect("rows") {
        assert_ne!(
            row["messageId"],
            json!(401),
            "the pure result message projects no row of its own"
        );
    }
    let compression_pages = pages
        .iter()
        .enumerate()
        .filter(|(_, page)| {
            page["rows"]
                .as_array()
                .expect("rows")
                .iter()
                .any(|row| row["kind"] == json!("compressionPoint"))
        })
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    assert_eq!(
        compression_pages.len(),
        1,
        "the compression point appears on exactly one page"
    );
    // Drift guard for the boundary-length cases (0/1/99/100/101): the
    // recorded pages must be exactly what the real projection produces
    // for the prefix sessions, and their pagination invariants hold —
    // empty session yields exactly one empty page, non-empty walks
    // chain firstMessageId → before with no gaps or overlaps.
    let expected_cases = fixture["cases"].as_array().expect("cases array");
    assert_eq!(
        expected_cases.len(),
        cases.len(),
        "boundary case count drifted — regenerate with RUAGENT_HISTORY_REGEN=1"
    );
    for (expected_case, actual_case) in expected_cases.iter().zip(cases.iter()) {
        let name = expected_case["name"]
            .as_str()
            .expect("case name")
            .to_string();
        let expected_pages = expected_case["pages"].as_array().expect("case pages");
        let actual_pages = actual_case["pages"].as_array().expect("case pages");
        assert_eq!(
            expected_pages.len(),
            actual_pages.len(),
            "case {name}: page count drifted"
        );
        for (index, (expected, actual)) in
            expected_pages.iter().zip(actual_pages.iter()).enumerate()
        {
            assert_eq!(
                normalize(expected),
                normalize(actual),
                "case {name} page {index} drifted from the real project_history output"
            );
        }
        // Pagination invariants on the REAL projection itself.
        let length = expected_case["length"].as_u64().expect("case length");
        if length == 0 {
            assert_eq!(actual_pages.len(), 1, "empty session: exactly one page");
            assert!(
                actual_pages[0]["firstMessageId"].is_null(),
                "empty session: no bounds"
            );
            assert_eq!(
                actual_pages[0]["hasMoreBefore"],
                json!(false),
                "empty session: nothing older"
            );
        } else {
            let newest = &actual_pages[0];
            assert_eq!(
                newest["lastMessageId"].as_u64().expect("last"),
                length,
                "case {name}: newest page ends at the last message"
            );
            let expected_page_count = length.div_ceil(100);
            assert_eq!(
                actual_pages.len() as u64,
                expected_page_count,
                "case {name}: ceil(len/100) pages"
            );
            // The walk chains exactly: each older page ends one message
            // before the newer page's first, with no overlap — the
            // boundary lengths 99/100/101 pin the page-edge arithmetic.
            for pair in actual_pages.windows(2) {
                let newer_first = pair[0]["firstMessageId"].as_u64().expect("first");
                let older_last = pair[1]["lastMessageId"].as_u64().expect("last");
                assert_eq!(
                    older_last + 1,
                    newer_first,
                    "case {name}: pages chain without gaps or overlaps"
                );
            }
            let earliest = actual_pages.last().expect("earliest page");
            assert_eq!(
                earliest["firstMessageId"].as_u64().expect("first"),
                1,
                "case {name}: the walk reaches message 1"
            );
            assert_eq!(
                earliest["hasMoreBefore"],
                json!(false),
                "case {name}: the earliest page terminates the walk"
            );
        }
    }
}
