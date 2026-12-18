//! Fixture tests of the context projection view: multi-range and
//! overlapping commits with their receipts, legacy multi-piece blocks,
//! the three compress-call outcomes, batched calls, token and class-byte
//! accounting, paging and detail reads. Every test builds its own state,
//! persists it once into its own temporary directory (the content version
//! is the file hash — an in-memory state with messages has none) and
//! asserts one projection. No waiting, no sharing between tests.
use super::projection_view::{CallResult, ItemState, fallback_call_valid, overview, page, summary};
use super::transaction::{CommittedRange, RangeSpec, apply_ranges, receipt_value};
use super::{
    CanonicalBlock, ContextMessage, ContextProvenance, ContextRole, ContextState, MessageId, Origin,
};
use crate::protocol::{ItemsCursor, ItemsScope};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

fn msg(origin: Origin, role: ContextRole, blocks: Vec<CanonicalBlock>) -> ContextMessage {
    ContextMessage {
        origin,
        id: MessageId::new(0),
        role,
        blocks,
        provenance: None,
        raw_payload: None,
        metadata: Default::default(),
    }
}
fn user_input(text: &str) -> ContextMessage {
    msg(
        Origin::UserInput,
        ContextRole::User,
        vec![CanonicalBlock::Text { text: text.into() }],
    )
}
fn assistant(blocks: Vec<CanonicalBlock>) -> ContextMessage {
    let mut message = msg(Origin::ModelOutput, ContextRole::Assistant, blocks);
    message.provenance = Some(ContextProvenance {
        provider: "anthropic_messages".into(),
        item_type: Some("message".into()),
    });
    message
}
fn asst_text(text: &str) -> ContextMessage {
    assistant(vec![CanonicalBlock::Text { text: text.into() }])
}
fn call(name: &str, call_id: &str, input: Value) -> CanonicalBlock {
    CanonicalBlock::ToolUse {
        name: name.into(),
        call_id: call_id.into(),
        input,
    }
}
fn compress_call(call_id: &str) -> ContextMessage {
    assistant(vec![call(
        "compress_context",
        call_id,
        json!({"ranges":[{"start_ref":"m00002","end_ref":"m00002","topic":"t","state":["s"]}]}),
    )])
}
fn result_msg(call_id: &str, content: Value, is_error: Option<bool>) -> ContextMessage {
    msg(
        Origin::ToolOutput,
        ContextRole::Tool,
        vec![CanonicalBlock::ToolResult {
            call_id: call_id.into(),
            content,
            is_error,
        }],
    )
}
fn receipt_result(call_id: &str, committed: &[CommittedRange]) -> ContextMessage {
    let body = serde_json::to_string(&receipt_value(committed)).unwrap();
    result_msg(call_id, json!(body), None)
}
fn spec(start: &str, end: &str, topic: &str) -> RangeSpec {
    RangeSpec {
        start_ref: start.into(),
        end_ref: end.into(),
        topic: topic.into(),
        state: vec!["事实一".into()],
        decisions: vec![],
        constraints: vec![],
        refs: vec![],
    }
}
fn refs(state: &ContextState) -> Vec<String> {
    state
        .messages()
        .iter()
        .map(|message| state.message_ref_for(&message.id).unwrap())
        .collect()
}

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let directory = std::env::temp_dir().join(format!(
            "ruagent-projection-view-{tag}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&directory).unwrap();
        Self(directory)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Saves the state into `dir`, giving it a persisted content version.
fn persist(state: &ContextState, dir: &Path) -> ContextState {
    let mut state = state.clone();
    state.save_atomic(&dir.join("context.json")).unwrap();
    state
}

/// One chain of three overlapping commits plus one independent batch:
/// b00001 and b00002 are committed together, b00003 replaces b00001,
/// b00004 replaces b00003 — every commit by its own compress call whose
/// receipt result is persisted. Layout (1-indexed message ids):
/// m1 user, m2..m5 exchange (compressed by b00001, then b00003, then
/// b00004), m6 user (never compressed), m7..m8 exchange (compressed by
/// b00002), m9/m11/m13 the compress calls, m10/m12/m14 their receipts.
fn chain_fixture() -> (ContextState, TempDir) {
    let mut state = ContextState::new();
    state
        .append_canonical_records(&[user_input("任务一")])
        .unwrap();
    state
        .append_canonical_records(&[asst_text("先看一下")])
        .unwrap();
    state
        .append_canonical_records(&[assistant(vec![call(
            "file_read",
            "c1",
            json!({"path": "a.rs"}),
        )])])
        .unwrap();
    state
        .append_canonical_records(&[result_msg("c1", json!("file body"), None)])
        .unwrap();
    state
        .append_canonical_records(&[asst_text("看完了")])
        .unwrap();
    state
        .append_canonical_records(&[user_input("继续")])
        .unwrap();
    state
        .append_canonical_records(&[asst_text("第二段")])
        .unwrap();
    state
        .append_canonical_records(&[asst_text("第三段")])
        .unwrap();
    let base_refs = refs(&state);

    // Commit A: one call, two ranges — b00001 over m2..m5, b00002 over m7..m8.
    state
        .append_canonical_records(&[compress_call("cc1")])
        .unwrap();
    let (candidate, committed_a) = apply_ranges(
        &state,
        &[
            spec(&base_refs[1], &base_refs[4], "第一块"),
            spec(&base_refs[6], &base_refs[7], "第二块"),
        ],
    )
    .unwrap();
    state = candidate;
    assert_eq!(committed_a[0].block_id, "b00001");
    assert_eq!(committed_a[1].block_id, "b00002");
    state
        .append_canonical_records(&[receipt_result("cc1", &committed_a)])
        .unwrap();

    // Commit B: b00003 replaces b00001.
    state
        .append_canonical_records(&[compress_call("cc2")])
        .unwrap();
    let (candidate, committed_b) =
        apply_ranges(&state, &[spec(&base_refs[1], &base_refs[4], "第一块修订")]).unwrap();
    state = candidate;
    assert_eq!(committed_b[0].block_id, "b00003");
    assert_eq!(committed_b[0].replaced, vec!["b00001".to_owned()]);
    state
        .append_canonical_records(&[receipt_result("cc2", &committed_b)])
        .unwrap();

    // Commit C: b00004 replaces b00003 — NOT the long-dead b00001.
    state
        .append_canonical_records(&[compress_call("cc3")])
        .unwrap();
    let (candidate, committed_c) = apply_ranges(
        &state,
        &[spec(&base_refs[1], &base_refs[4], "第一块再修订")],
    )
    .unwrap();
    state = candidate;
    assert_eq!(committed_c[0].block_id, "b00004");
    assert_eq!(committed_c[0].replaced, vec!["b00003".to_owned()]);
    state
        .append_canonical_records(&[receipt_result("cc3", &committed_c)])
        .unwrap();

    let directory = TempDir::new("chain");
    (persist(&state, directory.path()), directory)
}

#[test]
fn overlapping_commits_report_pieces_batch_and_direct_replacement() {
    let (state, _dir) = chain_fixture();
    let projection = overview(&state).unwrap();

    // Five pieces: m1, the b00004 piece, m6, the b00002 piece, the tail.
    let shape: Vec<(u64, u64, Option<String>)> = projection
        .pieces
        .iter()
        .map(|piece| (piece.start_id, piece.end_id, piece.block_id.clone()))
        .collect();
    assert_eq!(
        shape,
        vec![
            (1, 1, None),
            (2, 5, Some("b00004".into())),
            (6, 6, None),
            (7, 8, Some("b00002".into())),
            (9, 14, None),
        ]
    );
    // Only active blocks appear as entities.
    let mut block_ids: Vec<&str> = projection
        .blocks
        .iter()
        .map(|block| block.block_id.as_str())
        .collect();
    block_ids.sort();
    assert_eq!(block_ids, vec!["b00002", "b00004"]);

    let b2 = projection
        .blocks
        .iter()
        .find(|block| block.block_id == "b00002")
        .unwrap();
    let commit = b2.commit.as_ref().expect("the receipt is read");
    assert_eq!(commit.call_id, "cc1");
    assert_eq!(commit.call_message_id, 9);
    assert_eq!(commit.result_message_id, 10);
    // The batch carries BOTH blocks of the receipt, each with its CURRENT
    // activeness: b00001 was replaced later, b00002 is still active.
    let batch: Vec<(&str, bool)> = commit
        .batch
        .iter()
        .map(|mark| (mark.block_id.as_str(), mark.active))
        .collect();
    assert_eq!(batch, vec![("b00001", false), ("b00002", true)]);
    assert!(
        commit.direct_replaced.is_empty(),
        "b00002 replaced nothing — the receipt says so explicitly"
    );

    let b4 = projection
        .blocks
        .iter()
        .find(|block| block.block_id == "b00004")
        .unwrap();
    let commit = b4.commit.as_ref().expect("the receipt is read");
    assert_eq!(commit.call_id, "cc3");
    assert_eq!(commit.call_message_id, 13);
    assert_eq!(commit.result_message_id, 14);
    assert_eq!(commit.batch.len(), 1);
    // The chain b00001 → b00003 → b00004: the direct replacement is only
    // the block that was still active at commit time — never the ancestor
    // b00001 that member-set containment would falsely accuse.
    let replaced: Vec<&str> = commit
        .direct_replaced
        .iter()
        .map(|mark| mark.block_id.as_str())
        .collect();
    assert_eq!(replaced, vec!["b00003"]);
    assert!(!commit.direct_replaced[0].active);

    // A single piece per single-range block, and the summary seat.
    assert_eq!(b4.pieces, vec![1]);
    assert!(projection.pieces[1].has_summary);
    assert!(!projection.pieces[4].has_summary);
    assert!(projection.pieces[3].has_summary, "b00002's only piece");
}

/// A legacy multi-piece block, injected directly the way pre-single-step
/// writers produced it: members m2, m3, m6, m8 with the gaps m4/m5/m7
/// uncompressed. The first member is a kept user original; m6 is a fully
/// hidden lone piece; m8 is the latest real user message — protected
/// inside a block piece.
fn legacy_fixture() -> (ContextState, TempDir) {
    let mut state = ContextState::new();
    state
        .append_canonical_records(&[user_input("开场")])
        .unwrap();
    state
        .append_canonical_records(&[user_input("保留的原话")])
        .unwrap();
    state
        .append_canonical_records(&[asst_text("成员一")])
        .unwrap();
    state
        .append_canonical_records(&[asst_text("间隙一")])
        .unwrap();
    state
        .append_canonical_records(&[asst_text("间隙二")])
        .unwrap();
    state
        .append_canonical_records(&[asst_text("成员二")])
        .unwrap();
    state
        .append_canonical_records(&[asst_text("间隙三")])
        .unwrap();
    state
        .append_canonical_records(&[user_input("最新的用户原话")])
        .unwrap();
    let ids = [2, 3, 6, 8]
        .iter()
        .map(|id| MessageId::new(*id))
        .collect::<Vec<_>>();
    let block = super::compress::CompressionBlock::new(
        "b00001".into(),
        "legacy 块".into(),
        "legacy 摘要正文".into(),
        ids,
        false,
    )
    .unwrap();
    state.blocks.push(block);
    state.next_block_sequence += 1;
    state.validate_structure().unwrap();
    let directory = TempDir::new("legacy");
    (persist(&state, directory.path()), directory)
}

#[test]
fn legacy_multi_piece_block_counts_summary_once_and_keeps_originals() {
    let (state, _dir) = legacy_fixture();
    let projection = overview(&state).unwrap();

    let shape: Vec<(u64, u64, Option<String>)> = projection
        .pieces
        .iter()
        .map(|piece| (piece.start_id, piece.end_id, piece.block_id.clone()))
        .collect();
    assert_eq!(
        shape,
        vec![
            (1, 1, None),
            (2, 3, Some("b00001".into())),
            (4, 5, None),
            (6, 6, Some("b00001".into())),
            (7, 7, None),
            (8, 8, Some("b00001".into())),
        ],
        "gap messages stay uncompressed pieces of their own"
    );
    // The summary exists exactly once, in the piece of the FIRST member.
    assert!(projection.pieces[1].has_summary);
    assert!(!projection.pieces[3].has_summary);
    assert!(!projection.pieces[5].has_summary);
    assert_eq!(
        projection
            .pieces
            .iter()
            .filter(|piece| piece.has_summary)
            .count(),
        1
    );

    // The fully hidden piece is zero-width on the projected track.
    assert_eq!(projection.pieces[3].projected_tokens, 0);
    assert!(projection.pieces[3].raw_tokens > 0);
    // The first piece's projection is the summary plus the kept originals
    // inside it — m2 only, m8 sits in the piece of its own.
    let block = &projection.blocks[0];
    assert_eq!(block.pieces, vec![1, 3, 5]);
    assert_eq!(block.kept_messages, 2, "both user originals are kept");
    assert!(block.summary_tokens > 0);
    // No receipt names a pre-receipt-era block, so nothing is claimed
    // about its commit — the receipt-backed blocks of the chain fixture
    // prove the two shapes coexist in one projection.
    assert!(
        block.commit.is_none(),
        "a legacy block carries no commit evidence: unknown, never invented"
    );
    let kept_m2 = projection_item(&state, 2);
    assert_eq!(
        projection.pieces[1].projected_tokens,
        block.summary_tokens + kept_m2.projected_tokens,
        "summary counted once, then only the kept original m2"
    );

    // Protection travels with the piece: the latest real user message is
    // a kept legacy member and still marked.
    let protected = &projection.pieces[5].protected;
    assert_eq!(protected.len(), 1);
    assert_eq!(protected[0].message_id, 8);
    assert_eq!(protected[0].reasons, vec!["latest_real_user".to_owned()]);

    // Item states: visible gaps, hidden members, kept originals.
    let item = |id: u64| projection_item(&state, id);
    assert_eq!(item(4).state, ItemState::Visible);
    assert_eq!(item(3).state, ItemState::Hidden);
    assert_eq!(item(6).state, ItemState::Hidden);
    assert_eq!(item(2).state, ItemState::Kept);
    assert_eq!(item(8).state, ItemState::Kept);
    assert!(item(2).summary_before);
    assert!(!item(3).summary_before);

    // No compress call exists: the commit record is unknown.
    assert!(block.commit.is_none());
}

// Small helper: read one item back through the real paging path, so the
// item assertions exercise the same construction the RPC serves. The scope
// is the piece the overview reports for the message (never a guessed
// boundary); block members page their whole block.
fn projection_item(state: &ContextState, id: u64) -> super::projection_view::ProjectionItem {
    let projection = overview(state).unwrap();
    let block = state
        .compression_blocks()
        .iter()
        .find(|block| block.active && block.message_ids.contains(&MessageId::new(id)));
    let (items, _, _) = match block {
        Some(block) => page(
            state,
            &ItemsScope::Block {
                block_id: block.id.clone(),
            },
            &ItemsCursor::Start,
            100,
        )
        .unwrap(),
        None => {
            let piece = projection
                .pieces
                .iter()
                .find(|piece| piece.start_id <= id && id <= piece.end_id)
                .unwrap_or_else(|| panic!("no piece holds message {id}"));
            page(
                state,
                &ItemsScope::Piece {
                    start_id: piece.start_id,
                    end_id: piece.end_id,
                },
                &ItemsCursor::Start,
                100,
            )
            .unwrap()
        }
    };
    items
        .into_iter()
        .find(|item| item.message_id == id)
        .unwrap_or_else(|| panic!("item {id}"))
}

/// The three compress-call outcomes in one state: cc_ok committed b00001
/// (receipt persisted), cc_pend committed b00002 but its result was never
/// written, cc_fail failed and committed nothing.
fn outcome_fixture() -> (ContextState, TempDir) {
    let mut state = ContextState::new();
    state
        .append_canonical_records(&[user_input("开始")])
        .unwrap();
    state
        .append_canonical_records(&[asst_text("可压缩甲")])
        .unwrap();
    let base_refs = refs(&state);

    state
        .append_canonical_records(&[compress_call("cc_ok")])
        .unwrap();
    let (candidate, committed) =
        apply_ranges(&state, &[spec(&base_refs[1], &base_refs[1], "甲块")]).unwrap();
    state = candidate;
    state
        .append_canonical_records(&[receipt_result("cc_ok", &committed)])
        .unwrap();

    state
        .append_canonical_records(&[user_input("继续")])
        .unwrap();
    state
        .append_canonical_records(&[asst_text("可压缩乙")])
        .unwrap();
    let mid_refs = refs(&state);
    state
        .append_canonical_records(&[compress_call("cc_pend")])
        .unwrap();
    let (candidate, committed) =
        apply_ranges(&state, &[spec(&mid_refs[5], &mid_refs[5], "乙块")]).unwrap();
    state = candidate;
    assert_eq!(committed[0].block_id, "b00002");
    // NO result for cc_pend: the block is active, the receipt unwritten.

    state
        .append_canonical_records(&[compress_call("cc_fail")])
        .unwrap();
    state
        .append_canonical_records(&[result_msg(
            "cc_fail",
            json!("InvalidArguments: overlapping ranges"),
            Some(true),
        )])
        .unwrap();

    let directory = TempDir::new("outcomes");
    (persist(&state, directory.path()), directory)
}

#[test]
fn compress_call_outcomes_drive_input_omission_and_commit_evidence() {
    let (state, _dir) = outcome_fixture();
    let projection = overview(&state).unwrap();

    // Layout check, then the three compress calls read as items: m3 (cc_ok)
    // and m7 (cc_pend) are uncompressed pieces of their own; m8/m9 (cc_fail
    // and its result) close the tail.
    let shape: Vec<(u64, u64)> = projection
        .pieces
        .iter()
        .map(|piece| (piece.start_id, piece.end_id))
        .collect();
    assert_eq!(shape, vec![(1, 1), (2, 2), (3, 5), (6, 6), (7, 9)]);
    let items: Vec<super::projection_view::ProjectionItem> =
        (3..=9).map(|id| projection_item(&state, id)).collect();
    let by_call = |call_id: &str| {
        items
            .iter()
            .find(|item| item.calls.iter().any(|call| call.call_id == call_id))
            .unwrap_or_else(|| panic!("item of {call_id}"))
    };
    // Success: exactly this call's input is omitted in the projection.
    let ok = by_call("cc_ok");
    let ok_call = &ok.calls[0];
    assert!(ok_call.input_omitted);
    assert_eq!(
        ok_call.result,
        CallResult::Returned {
            message_id: 4,
            is_error: false
        }
    );
    assert_eq!(ok.message_id, 3);
    // Failure: the input stays — the model must see what it wrote.
    let fail = by_call("cc_fail");
    assert!(!fail.calls[0].input_omitted);
    assert!(matches!(
        fail.calls[0].result,
        CallResult::Returned { is_error: true, .. }
    ));
    // Pending: no result yet, input intact.
    let pend = by_call("cc_pend");
    assert!(!pend.calls[0].input_omitted);
    assert_eq!(pend.calls[0].result, CallResult::Pending);

    // Regression for the mislabeled-pending bug: with b00001's receipt
    // written and b00002's compress call still unanswered IN THE SAME
    // state, b00001 carries its full commit evidence — call, batch,
    // result — while b00002 carries none. The pending compress call must
    // not leak any committer guess onto EITHER block: a never-returned
    // call may fail or never execute, and commits nothing. The only
    // pending facts are the global count and the item-level pending
    // result below.
    let b1 = projection
        .blocks
        .iter()
        .find(|block| block.block_id == "b00001")
        .unwrap();
    let commit = b1.commit.as_ref().expect("b00001 has its receipt");
    assert_eq!(commit.call_id, "cc_ok");
    assert!(
        !commit
            .direct_replaced
            .iter()
            .any(|mark| mark.block_id == "b00002")
    );
    let b2 = projection
        .blocks
        .iter()
        .find(|block| block.block_id == "b00002")
        .unwrap();
    assert!(
        b2.commit.is_none(),
        "a block whose committer is unknown carries no record: {b2:?}"
    );
    assert_eq!(projection.pending_calls, 1);
    assert_eq!(
        projection
            .pieces
            .iter()
            .map(|p| p.pending_calls)
            .sum::<u32>(),
        1
    );
}

#[test]
fn batched_calls_of_one_message_pair_and_omit_individually() {
    let mut state = ContextState::new();
    state
        .append_canonical_records(&[user_input("第一批")])
        .unwrap();
    state
        .append_canonical_records(&[user_input("第二批")])
        .unwrap();
    let base_refs = refs(&state);
    // One assistant message carrying text, thinking and three calls.
    state
        .append_canonical_records(&[assistant(vec![
            CanonicalBlock::Opaque {
                kind: "thinking".into(),
                payload: json!({"type":"thinking","thinking":"plan","signature":"sig"}),
            },
            CanonicalBlock::Text {
                text: "先压缩再读".into(),
            },
            call(
                "read_context",
                "rc1",
                json!({"target": {"kind": "message", "ref": "m00001"}}),
            ),
            compress_call("cc_batch").blocks[0].clone(),
            call(
                "read_context",
                "rc2",
                json!({"target": {"kind": "message", "ref": "m00002"}}),
            ),
        ])])
        .unwrap();
    let (candidate, committed) =
        apply_ranges(&state, &[spec(&base_refs[0], &base_refs[0], "开场块")]).unwrap();
    state = candidate;
    state
        .append_canonical_records(&[result_msg("rc1", json!("内容一"), None)])
        .unwrap();
    state
        .append_canonical_records(&[receipt_result("cc_batch", &committed)])
        .unwrap();
    state
        .append_canonical_records(&[result_msg("rc2", json!("内容二"), None)])
        .unwrap();
    let directory = TempDir::new("batch");
    let state = persist(&state, directory.path());

    // The calls share message m3; the results are m4..m6. The uncompressed
    // piece runs from m2 (the user input) to m6 — pieces group contiguous
    // same-block runs, not exchange boundaries.
    let scope = ItemsScope::Piece {
        start_id: 2,
        end_id: 6,
    };
    let (items, has_before, has_after) = page(&state, &scope, &ItemsCursor::Start, 100).unwrap();
    assert!(!has_after && !has_before, "one full page inside the scope");
    let multi = items.iter().find(|item| item.message_id == 3).unwrap();
    assert_eq!(multi.calls.len(), 3);
    let omitted: Vec<(&str, bool)> = multi
        .calls
        .iter()
        .map(|call| (call.call_id.as_str(), call.input_omitted))
        .collect();
    assert_eq!(
        omitted,
        vec![("rc1", false), ("cc_batch", true), ("rc2", false)],
        "only the successful compress call is omitted; text, thinking and the other calls project untouched"
    );
    // Every result message carries the id of THIS shared call message.
    for (id, call_id) in [(4, "rc1"), (5, "cc_batch"), (6, "rc2")] {
        let result = items.iter().find(|item| item.message_id == id).unwrap();
        assert_eq!(result.results.len(), 1);
        assert_eq!(result.results[0].call_id, call_id);
        assert_eq!(result.results[0].call_message_id, Some(3));
        assert!(!result.results[0].is_error);
    }
    // Text and thinking survive in the projected classes of m3: the
    // projection still carries real bytes, only the one input shrank.
    assert!(multi.projected_tokens > 0);
    assert!(multi.projected_tokens < multi.raw_tokens);
}

#[test]
fn tokens_follow_record_bytes_and_classes_sum_exactly() {
    let (state, _dir) = chain_fixture();
    let projection = overview(&state).unwrap();

    // Whole-message tokens are ceil(serialized block bytes / 3).
    let message = &state.messages()[8]; // m9, the first compress call
    let bytes = serde_json::to_vec(&message.blocks).unwrap().len();
    let piece = &projection.pieces[4];
    let (items, _, _) = page(
        &state,
        &ItemsScope::Piece {
            start_id: piece.start_id,
            end_id: piece.end_id,
        },
        &ItemsCursor::Start,
        100,
    )
    .unwrap();
    let item = items.iter().find(|item| item.message_id == 9).unwrap();
    assert_eq!(item.raw_tokens, bytes.div_ceil(3) as u64);
    // Class bytes sum exactly to the blocks' individually serialized
    // bytes — the page never rounds classes independently. (The block
    // list's own JSON array framing belongs to no single block.)
    let class_sum: u64 = item.raw_classes.iter().map(|class| class.bytes).sum();
    let block_bytes_sum: usize = message
        .blocks
        .iter()
        .map(|block| serde_json::to_vec(block).unwrap().len())
        .sum();
    assert_eq!(class_sum, block_bytes_sum as u64);
    // Piece raw tokens are the sum of member tokens.
    let member_sum: u64 = items.iter().map(|item| item.raw_tokens).sum();
    assert_eq!(piece.raw_tokens, member_sum);
    // The b00004 piece's raw is its members; its projection is exactly
    // the summary record (new-protocol blocks archive everything).
    let b4 = projection
        .blocks
        .iter()
        .find(|block| block.block_id == "b00004")
        .unwrap();
    assert!(b4.summary_tokens > 0);
    assert_eq!(projection.pieces[1].projected_tokens, b4.summary_tokens);
    assert!(projection.pieces[1].raw_tokens > b4.summary_tokens);
}

#[test]
fn paging_cursors_boundaries_and_validation() {
    let (state, _dir) = chain_fixture();
    // The uncompressed tail piece m9..m14, six messages.
    let scope = ItemsScope::Piece {
        start_id: 9,
        end_id: 14,
    };
    let ids = |items: &[super::projection_view::ProjectionItem]| {
        items.iter().map(|item| item.message_id).collect::<Vec<_>>()
    };

    let (items, before, after) = page(&state, &scope, &ItemsCursor::Start, 2).unwrap();
    assert_eq!(ids(&items), vec![9, 10]);
    assert!(!before && after);

    let (items, before, after) = page(&state, &scope, &ItemsCursor::After { id: 10 }, 2).unwrap();
    assert_eq!(ids(&items), vec![11, 12]);
    assert!(before && after);

    let (items, before, after) = page(&state, &scope, &ItemsCursor::Before { id: 14 }, 2).unwrap();
    assert_eq!(ids(&items), vec![12, 13], "exclusive of the cursor edge");
    assert!(before && after);

    let (items, before, after) = page(&state, &scope, &ItemsCursor::Around { id: 11 }, 4).unwrap();
    assert_eq!(ids(&items), vec![10, 11, 12, 13]);
    assert!(before && after);
    // Around at the boundary clamps instead of running out.
    let (items, _, _) = page(&state, &scope, &ItemsCursor::Around { id: 9 }, 4).unwrap();
    assert_eq!(ids(&items), vec![9, 10, 11, 12]);

    // The whole block reads its members by id, gaps never included.
    let (items, _, _) = page(
        &state,
        &ItemsScope::Block {
            block_id: "b00002".into(),
        },
        &ItemsCursor::Start,
        100,
    )
    .unwrap();
    assert_eq!(ids(&items), vec![7, 8]);
    // A shorter limit pages inside the block.
    let (items, before, after) = page(
        &state,
        &ItemsScope::Block {
            block_id: "b00002".into(),
        },
        &ItemsCursor::Start,
        1,
    )
    .unwrap();
    assert_eq!(ids(&items), vec![7]);
    assert!(!before && after);

    // Validation failures are caller errors.
    for bad in [
        page(&state, &scope, &ItemsCursor::Start, 0).unwrap_err(),
        page(&state, &scope, &ItemsCursor::Start, 101).unwrap_err(),
    ] {
        assert!(bad.to_string().contains("limit"), "{bad}");
    }
    // Cursor outside the scope.
    let error = page(&state, &scope, &ItemsCursor::After { id: 5 }, 2).unwrap_err();
    assert!(error.to_string().contains("outside the scope"), "{error}");
    // Piece bounds must be exactly one piece's bounds.
    let error = page(
        &state,
        &ItemsScope::Piece {
            start_id: 9,
            end_id: 13,
        },
        &ItemsCursor::Start,
        2,
    )
    .unwrap_err();
    assert!(error.to_string().contains("no piece"), "{error}");
    let error = page(
        &state,
        &ItemsScope::Block {
            block_id: "b00099".into(),
        },
        &ItemsCursor::Start,
        2,
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("unknown compression block"),
        "{error}"
    );
}

#[test]
fn detail_reads_rows_calls_and_summaries() {
    let (state, _dir) = chain_fixture();

    // One mixed message reads ALL its rows; a paired result message reads
    // zero rows of its own (it displays inside the call's row).
    let rows = crate::host::message_rows(&state, 3).expect("m3 exists");
    assert!(
        rows.iter().any(|row| matches!(
            row,
            crate::host::HistoryRow::ToolCall { call_id, result: Some(_), .. } if call_id == "c1"
        )),
        "the call row carries its paired result: {rows:?}"
    );
    assert!(
        crate::host::message_rows(&state, 4).unwrap().is_empty(),
        "the result message adds no rows of its own"
    );
    assert!(crate::host::message_rows(&state, 99).is_none());

    // The call target names both sides of the pairing.
    let (call_message, paired) = super::projection_view::call_target(&state, "cc1").unwrap();
    assert_eq!(call_message.value(), 9);
    assert_eq!(paired.map(|id| id.value()), Some(10));
    let error = super::projection_view::call_target(&state, "nope").unwrap_err();
    assert!(error.to_string().contains("unknown tool call"), "{error}");

    // Summaries read for active AND replaced blocks.
    let (topic, body, covered, active) = summary(&state, "b00004").unwrap();
    assert_eq!(topic, "第一块再修订");
    assert!(body.contains("事实一"), "{body}");
    assert_eq!(covered, 4);
    assert!(active);
    let (_, _, _, active) = summary(&state, "b00001").unwrap();
    assert!(!active, "replaced blocks stay readable");
    assert!(summary(&state, "b00099").is_err());
}

#[test]
fn reads_never_touch_state_revision_or_structure() {
    let (state, _dir) = chain_fixture();
    let before = serde_json::to_string(&state.export_value().unwrap()).unwrap();
    let hash = state.source_wire();
    let view_revision = state.view_revision();
    let projection = overview(&state).unwrap();
    assert_eq!(projection.revision, hash.clone().unwrap());
    let _ = page(
        &state,
        &ItemsScope::Piece {
            start_id: 9,
            end_id: 14,
        },
        &ItemsCursor::Start,
        100,
    )
    .unwrap();
    let _ = summary(&state, "b00002").unwrap();
    let _ = super::projection_view::call_target(&state, "cc1").unwrap();
    assert_eq!(state.source_wire(), hash);
    assert_eq!(state.view_revision(), view_revision);
    assert_eq!(
        before,
        serde_json::to_string(&state.export_value().unwrap()).unwrap(),
        "the reads are pure: not one byte of the state moved"
    );
    // Sanity: the version is a real token, never a counter.
    assert!(!projection.revision.is_empty());
}

/// The lone-result fallback validation contract over the real blocks:
/// one message's exact ToolResult reference, a real pairing — and never
/// a guess for multiple results, a mismatched hint or a call that does
/// not exist. The content protection itself (a mixed message never
/// falls back because its OWN rows are non-empty) is the handler's row
/// check, proven by the row shapes here and covered end-to-end in the
/// in-process RPC tests.
#[test]
fn fallback_call_valid_never_guesses() {
    let mut state = ContextState::new();
    state
        .append_canonical_records(&[user_input("任务")])
        .unwrap();
    // m2: the call cd of the pure result, ce+ct for the multi-result
    // message and ca whose result carries its own Opaque row.
    state
        .append_canonical_records(&[assistant(vec![
            call("file_read", "cd", json!({"path": "a.rs"})),
            call("file_read", "ce", json!({"path": "b.rs"})),
            call("file_read", "ct", json!({"path": "c.rs"})),
            call("file_read", "ca", json!({"path": "d.rs"})),
        ])])
        .unwrap();
    // m3: a PURE paired result — the only true fallback candidate.
    state
        .append_canonical_records(&[result_msg("cd", json!("data"), None)])
        .unwrap();
    // m4: result + its own thinking — mixed content.
    state
        .append_canonical_records(&[msg(
            Origin::ToolOutput,
            ContextRole::Tool,
            vec![
                CanonicalBlock::ToolResult {
                    call_id: "ca".into(),
                    content: json!("adata"),
                    is_error: None,
                },
                CanonicalBlock::Opaque {
                    kind: "thinking".into(),
                    payload: json!({"thinking": "让我想想"}),
                },
            ],
        )])
        .unwrap();
    // m5: two distinct results in one message.
    state
        .append_canonical_records(&[msg(
            Origin::ToolOutput,
            ContextRole::Tool,
            vec![
                CanonicalBlock::ToolResult {
                    call_id: "ce".into(),
                    content: json!("edata"),
                    is_error: None,
                },
                CanonicalBlock::ToolResult {
                    call_id: "ct".into(),
                    content: json!("tdata"),
                    is_error: None,
                },
            ],
        )])
        .unwrap();
    let directory = TempDir::new("fallback");
    let state = persist(&state, directory.path());

    // The row shapes the handler's protection reads: pure results
    // project to zero rows, mixed ones do not. (A result without any
    // preceding use cannot be persisted at all — validate_structure
    // rejects it — so the unpaired shape is not constructible here.)
    assert!(crate::host::message_rows(&state, 3).unwrap().is_empty());
    assert!(crate::host::message_rows(&state, 5).unwrap().is_empty());
    let mixed_rows = crate::host::message_rows(&state, 4).unwrap();
    assert_eq!(mixed_rows.len(), 1);
    assert!(
        matches!(mixed_rows[0], crate::host::HistoryRow::Thinking { .. }),
        "the Opaque thinking survives as the message's own row: {mixed_rows:?}"
    );

    // The pure result's exact pairing is the only valid fallback.
    assert!(fallback_call_valid(&state, 3, "cd").unwrap());
    assert!(
        !fallback_call_valid(&state, 3, "ca").unwrap(),
        "a hint naming another call is never followed"
    );
    assert!(
        !fallback_call_valid(&state, 3, "zz").unwrap(),
        "a hint no call exists for is never followed"
    );
    // Validation names the pairing, not the content — the mixed
    // message passes validation yet never falls back in the handler
    // because its own rows are non-empty.
    assert!(fallback_call_valid(&state, 4, "ca").unwrap());
    // A message with two results: neither call is ever guessed.
    assert!(!fallback_call_valid(&state, 5, "ce").unwrap());
    assert!(!fallback_call_valid(&state, 5, "ct").unwrap());
    // Unknown messages error out.
    assert!(fallback_call_valid(&state, 99, "cd").is_err());
}

/// The preview contract: one line of at most 80 characters, whitespace
/// collapsed, whitespace-only segments contributing nothing, truncation
/// marked by the ellipsis — and megabyte inputs never fully copied.
#[test]
fn preview_collapses_and_caps_at_eighty_characters() {
    // Every read goes through the persisted-state paging path like the
    // other tests — never a private-function shortcut.
    fn single_message_state(text: &str) -> (ContextState, TempDir) {
        let mut state = ContextState::new();
        state.append_canonical_records(&[user_input(text)]).unwrap();
        let directory = TempDir::new("preview");
        (persist(&state, directory.path()), directory)
    }

    let (state, _dir) = single_message_state("  多空格   折叠  \n\t 换行  ");
    let item = projection_item(&state, 1);
    assert_eq!(item.preview, "多空格 折叠 换行");

    // Whitespace-only text segments join nothing: no dangling separator.
    let (state, _dir) = single_message_state("   \n\t  ");
    let item = projection_item(&state, 1);
    assert_eq!(item.preview, "");

    // Long input: exactly 80 characters plus the ellipsis mark, and the
    // first 80 match the full-collapse prefix — never a different cut.
    let long = "字".repeat(500);
    let (state, _dir) = single_message_state(&long);
    let item = projection_item(&state, 1);
    assert!(item.preview.ends_with('…'));
    assert_eq!(item.preview.chars().count(), 81);
    let prefix: String = long.chars().take(80).collect();
    assert!(item.preview.starts_with(&prefix));

    // Mixed segments join with ` · ` and the cap counts the JOINED form.
    let (state, _dir) = single_message_state(&format!("{}\n\n后续", "甲".repeat(100)));
    let item = projection_item(&state, 1);
    assert!(item.preview.chars().count() <= 81);
    assert!(item.preview.ends_with('…'));
}
