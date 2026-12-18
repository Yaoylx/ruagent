//! P4b regression tests for the incremental journal store (plan §9.1).
//! Every test names its assertion; none waits on another test, sleeps or
//! touches a real user directory.

use super::journal::{self, JournalFault, arm_journal_fault, load_session};
use super::state::ContextState;
use super::{CanonicalBlock, ContextMessage, ContextRole, ContextRuntime, MessageId, Origin};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ruagent-jt-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn anchor(dir: &Path) -> PathBuf {
    dir.join("context.json")
}

fn journal_file(dir: &Path) -> PathBuf {
    anchor(dir).with_extension("journal")
}

fn user(text: &str) -> ContextMessage {
    ContextMessage {
        origin: Origin::UserInput,
        id: MessageId::new(0),
        role: ContextRole::User,
        blocks: vec![CanonicalBlock::Text { text: text.into() }],
        provenance: None,
        raw_payload: None,
        metadata: Default::default(),
    }
}

fn assistant(text: &str) -> ContextMessage {
    ContextMessage {
        origin: Origin::ModelOutput,
        id: MessageId::new(0),
        role: ContextRole::Assistant,
        blocks: vec![CanonicalBlock::Text { text: text.into() }],
        provenance: None,
        raw_payload: None,
        metadata: Default::default(),
    }
}

/// The canonical equality basis of every round-trip assertion: the
/// export projection of both states must be byte-identical.
fn assert_canonical_equal(a: &ContextState, b: &ContextState) {
    let pa = serde_json::to_string(&a.export_value().unwrap()).unwrap();
    let pb = serde_json::to_string(&b.export_value().unwrap()).unwrap();
    assert_eq!(pa, pb, "canonical states diverge");
    assert_eq!(
        serde_json::to_string(&a.view.content_store.objects).unwrap(),
        serde_json::to_string(&b.view.content_store.objects).unwrap(),
        "object tables diverge"
    );
    assert_eq!(
        serde_json::to_string(&a.view.content_store.bindings).unwrap(),
        serde_json::to_string(&b.view.content_store.bindings).unwrap(),
        "binding tables diverge"
    );
}

fn opened(dir: &Path) -> ContextRuntime {
    ContextRuntime::open(&anchor(dir)).expect("runtime opens")
}

/// A crc-valid frame of arbitrary type and payload, exactly the frame
/// codec the store writes.
fn frame(ftype: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"RJ1F");
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.push(ftype);
    let hcrc = crc32fast::hash(&out[4..9]);
    out.extend_from_slice(&hcrc.to_le_bytes());
    let mut crc_input = vec![ftype];
    crc_input.extend_from_slice(payload);
    out.extend_from_slice(&crc32fast::hash(&crc_input).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn append_bytes(path: &Path, bytes: &[u8]) {
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(bytes).unwrap();
    file.sync_all().unwrap();
}

fn torn_evidence_names(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".torn-"))
        .collect()
}

// ---------- T1: incremental write volume is proportional to the append ----------

/// After warm-up commits of growing history, the per-commit growth of the
/// journal stays in a small constant band around the appended content
/// size — never proportional to the accumulated history.
#[test]
fn t1_incremental_growth_is_independent_of_history_size() {
    let dir = tempdir("t1");
    let mut runtime = opened(&dir);
    let filler = "x".repeat(400);
    for i in 0..3 {
        runtime
            .append_and_persist(&[user(&format!("seed {i} {filler}"))])
            .unwrap();
    }
    let mut growths = Vec::new();
    for round in 0..6 {
        let before = std::fs::metadata(journal_file(&dir)).unwrap().len();
        runtime
            .append_and_persist(&[user(&format!("round {round} {filler}"))])
            .unwrap();
        let after = std::fs::metadata(journal_file(&dir)).unwrap().len();
        growths.push(after - before);
    }
    // Every commit of one ~400-byte message grows the journal by a small
    // constant multiple of the content, and crucially the LATE commits
    // grow no more than the early ones despite the longer history.
    let first = growths[0];
    let last = *growths.last().unwrap();
    assert!(
        first < 4 * 1024 && last <= first + 512,
        "growth must be constant-ish, not history-proportional: {growths:?}"
    );
    // A whole-file rewrite of this history would already exceed this.
    let total = std::fs::metadata(journal_file(&dir)).unwrap().len();
    assert!(
        last < total / 4,
        "one commit ({last}) must be far below the whole store ({total})"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- T2: reload == candidate, including live-mutated bounded keys ----------

#[test]
fn t2_reload_equals_candidate_across_random_operations() {
    let dir = tempdir("t2");
    let mut runtime = opened(&dir);
    // configure_model mutates the identity in place on the live state
    // (ruling 1, no commit): the next commit must capture it.
    runtime.configure_model(
        "fixture".into(),
        crate::context::request_budget::BudgetConfig {
            context_window: 100_000,
            max_input_tokens: 80_000,
            max_output_tokens: 8_000,
        },
        false,
        None,
    );
    let mut rng: u64 = 0x5eed;
    let mut next = move || {
        rng = rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (rng >> 33) as usize
    };
    for round in 0..12 {
        match next() % 4 {
            0 => {
                runtime
                    .append_and_persist(&[user(&format!("question {round}"))])
                    .unwrap();
            }
            1 => {
                runtime
                    .append_and_persist(&[assistant(&format!("answer {round}"))])
                    .unwrap();
            }
            2 => {
                // Live mutation of the cache anchors outside any commit
                // (ruling 1): an unrelated commit must still capture them.
                runtime.cache_anchors().previous_history_hash = Some(format!("anchor-{round}"));
                runtime
                    .append_and_persist(&[user(&format!("probe {round}"))])
                    .unwrap();
            }
            _ => {
                use crate::context::working_state::{TodoUpdate, WorkingStateUpdate};
                runtime
                    .update_working_state(WorkingStateUpdate {
                        goal: None,
                        notes: None,
                        todos: Some(vec![TodoUpdate {
                            id: None,
                            body: Some(format!("todo {round}")),
                            status: None,
                            before_delivery: None,
                        }]),
                    })
                    .unwrap();
            }
        }
        let live = runtime.snapshot_state();
        let reloaded = ContextState::load(&anchor(&dir)).unwrap();
        assert_canonical_equal(&live, &reloaded);
        assert_eq!(
            live.view.cache_anchors.previous_history_hash,
            reloaded.view.cache_anchors.previous_history_hash,
            "cache anchors diverge after commit {round}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- T2b: restore is unambiguous; literal reference objects survive ----------

#[test]
fn t2b_literal_reference_objects_are_never_restored() {
    let dir = tempdir("t2");
    let mut runtime = opened(&dir);
    let big = "big-content ".repeat(40); // > 128 bytes, interned
    let literal_hash = crate::persist::sha256_hex(big.as_bytes());
    let mut tool_input = serde_json::Map::new();
    tool_input.insert(
        "nested".into(),
        json!({"$ruagent_content_ref": literal_hash}),
    );
    let message = ContextMessage {
        origin: Origin::ModelOutput,
        id: MessageId::new(0),
        role: ContextRole::Assistant,
        blocks: vec![
            CanonicalBlock::Text { text: big.clone() },
            CanonicalBlock::ToolUse {
                name: "read_file".into(),
                call_id: "call-lit".into(),
                input: Value::Object(tool_input),
            },
        ],
        provenance: None,
        raw_payload: Some(json!({"echo": big.clone()})),
        metadata: Default::default(),
    };
    runtime.append_and_persist(&[message]).unwrap();
    // The big text appears exactly once in the journal bytes even though
    // the message carries it twice (block and raw payload).
    let bytes = std::fs::read(journal_file(&dir)).unwrap();
    let occurrences = bytes
        .windows(big.len())
        .filter(|window| *window == big.as_bytes())
        .count();
    assert_eq!(occurrences, 1, "the interned text is stored exactly once");
    let reloaded = ContextState::load(&anchor(&dir)).unwrap();
    assert_canonical_equal(runtime.loaded_state(), &reloaded);
    let restored = &reloaded.messages()[0];
    let CanonicalBlock::ToolUse { input, .. } = &restored.blocks[1] else {
        panic!("the tool call survives");
    };
    // The literal object inside the tool input is NOT inflated into the
    // text: only the row's content_refs pointers are ever restored.
    assert!(
        input["nested"].is_object(),
        "the literal reference object stays literal: {input}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- T3: incomplete-tail recovery with durable evidence ----------

fn committed_fixture(dir: &Path, commits: usize) -> ContextRuntime {
    let mut runtime = opened(dir);
    for index in 0..commits {
        runtime
            .append_and_persist(&[user(&format!("commit {index}"))])
            .unwrap();
    }
    runtime
}

#[test]
fn t3_incomplete_tail_recovers_with_quarantined_evidence() {
    for cut in ["mid-mutation", "mid-commit", "post-commit-garbage"] {
        let dir = tempdir("t3");
        let mut runtime = committed_fixture(&dir, 2);
        // The third commit is written without its sync outcome mattering:
        // we construct the tail by hand instead — a valid uncommitted
        // mutation frame plus a torn suffix.
        let journal = journal_file(&dir);
        let committed_len = std::fs::metadata(&journal).unwrap().len();
        drop(runtime);
        // Craft the uncommitted tail: copy the mutation frame of a real
        // third commit, then truncate it depending on the variant.
        let shadow = tempdir("t3shadow");
        let mut shadow_rt = opened(&shadow);
        for index in 0..2 {
            shadow_rt
                .append_and_persist(&[user(&format!("commit {index}"))])
                .unwrap();
        }
        let before = std::fs::metadata(journal_file(&shadow)).unwrap().len();
        shadow_rt.append_and_persist(&[user("commit 2")]).unwrap();
        let shadow_bytes = std::fs::read(journal_file(&shadow)).unwrap();
        let third_frames = shadow_bytes[before as usize..].to_vec();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&journal)
            .unwrap();
        use std::io::Write as _;
        match cut {
            "mid-mutation" => {
                // Only half of the mutation frame: a genuinely incomplete
                // suffix.
                file.write_all(&third_frames[..third_frames.len() / 4])
                    .unwrap();
            }
            "mid-commit" => {
                // The whole mutation frame plus part of the commit frame:
                // valid uncommitted mutation, then incomplete commit.
                let split = third_frames.len() * 3 / 4;
                file.write_all(&third_frames[..split]).unwrap();
            }
            _ => {
                // A bare magic prefix: the shortest genuinely incomplete
                // suffix — every byte verifies as the start of a frame.
                file.write_all(b"RJ").unwrap();
            }
        }
        file.sync_all().unwrap();
        drop(file);
        let torn_len = std::fs::metadata(&journal).unwrap().len() - committed_len;
        // Recovery: the load sees the last committed revision only.
        let reloaded = ContextState::load(&anchor(&dir)).unwrap();
        assert_eq!(
            reloaded.messages().len(),
            2,
            "{cut}: only committed commits replay"
        );
        // The next write quarantines the tail, truncates and appends.
        let mut runtime = opened(&dir);
        runtime
            .append_and_persist(&[user("after recovery")])
            .unwrap();
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        let evidence = names
            .iter()
            .find(|name| name.contains(".torn-"))
            .unwrap_or_else(|| panic!("{cut}: evidence exists: {names:?}"));
        let evidence_bytes = std::fs::read(dir.join(evidence)).unwrap();
        assert_eq!(
            evidence_bytes.len() as u64,
            torn_len,
            "{cut}: the evidence holds exactly the truncated tail"
        );
        let final_state = ContextState::load(&anchor(&dir)).unwrap();
        assert_eq!(
            final_state.messages().len(),
            3,
            "{cut}: recovery commit is durable"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&shadow);
    }
}

// ---------- T4: complete bad frames fail closed ----------

#[test]
fn t4_complete_bad_frames_fail_closed_and_never_move_the_file() {
    for damage in ["payload-crc", "last-frame-crc", "magic", "hcrc", "len-flip"] {
        let dir = tempdir("t4");
        let runtime = committed_fixture(&dir, 2);
        drop(runtime);
        let journal = journal_file(&dir);
        let original = std::fs::read(&journal).unwrap();
        let mut damaged = original.clone();
        match damage {
            // Flip one byte inside the first frame's payload.
            "payload-crc" => damaged[30] ^= 0xff,
            // Flip one byte inside the final (commit) frame's payload:
            // even as the last frame a complete bad frame is corruption.
            "last-frame-crc" => {
                let len = damaged.len();
                damaged[len - 2] ^= 0xff;
            }
            // Bad magic of the second frame.
            "magic" => {
                let first_len = u32::from_le_bytes(damaged[4..8].try_into().unwrap()) as usize + 17;
                damaged[first_len] = b'X';
            }
            // Corrupt the header checksum field itself.
            "hcrc" => damaged[9] ^= 0xff,
            // Flip the length so the frame ends early — trailing garbage
            // can never validate, and the len no longer matches hcrc.
            "len-flip" => damaged[4] ^= 0x01,
            _ => unreachable!(),
        }
        std::fs::write(&journal, &damaged).unwrap();
        let error = ContextState::load(&anchor(&dir))
            .err()
            .expect("corruption is typed");
        assert!(
            error.to_string().contains("JournalCorrupt"),
            "{damage}: {error}"
        );
        // The writer refuses as well, and nothing ever moves.
        let mut runtime = opened_expecting_failure(&dir);
        if let Some(rt) = runtime.as_mut() {
            let failure = rt
                .append_and_persist(&[user("must not commit")])
                .expect_err("the writer refuses a corrupt store");
            assert!(
                failure.to_string().contains("JournalCorrupt"),
                "{damage}: {failure}"
            );
        }
        assert_eq!(
            std::fs::read(&journal).unwrap(),
            damaged,
            "{damage}: the file is untouched"
        );
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !names.iter().any(|name| name.contains(".torn-")),
            "{damage}: no quarantine for fail-closed corruption"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

fn opened_expecting_failure(dir: &Path) -> Option<ContextRuntime> {
    // Corrupt stores fail the load itself; when they do not, the first
    // save must refuse. Either outcome satisfies fail-closed. A plain
    // Result match — never a catch_unwind.
    ContextRuntime::open(&anchor(dir)).ok()
}

// ---------- T5: unknown frames and transaction mismatches fail closed ----------

#[test]
fn t5_unknown_frames_and_transaction_mismatch_fail_closed() {
    let dir = tempdir("t5");
    let runtime = committed_fixture(&dir, 1);
    drop(runtime);
    let journal = journal_file(&dir);
    let original = std::fs::read(&journal).unwrap();

    // 1. Unknown frame type with valid checksums.
    let mut bytes = original.clone();
    bytes.extend_from_slice(&frame(0x7f, b"{}"));
    std::fs::write(&journal, &bytes).unwrap();
    let error = ContextState::load(&anchor(&dir))
        .err()
        .expect("unknown frame type fails closed");
    assert!(error.to_string().contains("JournalUnsupported"), "{error}");
    std::fs::write(&journal, &original).unwrap();

    // 2. A commit frame whose format v is unknown. Salt and counters
    // are well-formed so the VERSION check is what fails, nothing else.
    let payload =
        json!({"v":2,"rev":2,"salt":"0123456789abcdef","mut_count":0,"mut_bytes":0,"mut_crc":0});
    let mut bytes = original.clone();
    bytes.extend_from_slice(&frame(0x03, payload.to_string().as_bytes()));
    std::fs::write(&journal, &bytes).unwrap();
    let error = ContextState::load(&anchor(&dir))
        .err()
        .expect("unknown version fails closed");
    assert!(error.to_string().contains("JournalUnsupported"), "{error}");
    std::fs::write(&journal, &original).unwrap();

    // 3. A commit frame whose transaction fields do not match its
    // mutation sequence: committed content can never be smuggled in.
    // The mutation frame is schema-valid — strict row validation passes
    // it — so ONLY the transaction verification can refuse the commit.
    let payload =
        json!({"v":1,"rev":2,"salt":"0123456789abcdef","mut_count":0,"mut_bytes":0,"mut_crc":0});
    let mut bytes = original.clone();
    let ws = serde_json::to_value(&ContextState::new().working_state).unwrap();
    let mutation = json!([["set", "working_state", ws]]);
    bytes.extend_from_slice(&frame(0x02, mutation.to_string().as_bytes()));
    bytes.extend_from_slice(&frame(0x03, payload.to_string().as_bytes()));
    std::fs::write(&journal, &bytes).unwrap();
    let error = ContextState::load(&anchor(&dir))
        .err()
        .expect("transaction mismatch fails closed");
    assert!(
        error
            .to_string()
            .contains("transaction verification mismatch"),
        "{error}"
    );
    assert_eq!(
        std::fs::read(&journal).unwrap(),
        bytes,
        "fail-closed never truncates"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- T6 / T6b: real CAS and file identity ----------

#[test]
fn t6_concurrent_writers_conflict() {
    let dir = tempdir("t6");
    let mut a = opened(&dir);
    a.append_and_persist(&[user("a1")]).unwrap();
    let mut b = ContextRuntime::open(&anchor(&dir)).unwrap();
    b.append_and_persist(&[user("b1")]).unwrap();
    let failure = a
        .append_and_persist(&[user("a2")])
        .expect_err("A is stale after B committed");
    assert!(
        failure.to_string().contains("RevisionConflict"),
        "{failure}"
    );
    let state = ContextState::load(&anchor(&dir)).unwrap();
    assert_eq!(state.messages().len(), 2, "the file is exactly B's content");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn t6b_pure_compaction_keeps_the_token_and_size_collision_conflicts() {
    // Scenario 1: a PURE compaction replaces the file (new inode) but
    // preserves the complete token. A runtime opened before it must
    // still commit — the full-scan CAS proves the tokens identical.
    let dir = tempdir("t6b-pure");
    build_retired_fixture(&dir, 10, 1024 * 1024);
    let mut a = opened(&dir);
    let token_before = a.source_wire().unwrap();
    let compacted = journal::compact_if_needed(&dir)
        .unwrap()
        .expect("the retired fixture compacts");
    assert_eq!(
        compacted.rev.to_string(),
        token_before.split(':').nth(2).unwrap(),
        "pure compaction preserves the revision"
    );
    a.append_and_persist(&[user("a after compaction")]).unwrap();
    let state = ContextState::load(&anchor(&dir)).unwrap();
    assert_eq!(state.messages().len(), 1, "A's commit lands on disk");
    assert_ne!(
        state.source_wire().unwrap(),
        token_before,
        "the commit advanced the token"
    );
    let _ = std::fs::remove_dir_all(&dir);

    // Scenario 2: after the compaction, ANOTHER commit is appended whose
    // frames are sized so the file length lands EXACTLY on A's cached
    // committed_end — the B3 attack shape. The inode differs and the
    // revision advanced: A's commit must be a RevisionConflict that
    // never writes a byte.
    let dir = tempdir("t6b-collision");
    build_retired_fixture(&dir, 10, 1024 * 1024);
    let mut a = opened(&dir);
    let committed_end_a = std::fs::metadata(journal_file(&dir)).unwrap().len();
    journal::compact_if_needed(&dir)
        .unwrap()
        .expect("the retired fixture compacts");
    let journal = journal_file(&dir);
    let compacted_bytes = std::fs::read(&journal).unwrap();
    let compacted_len = compacted_bytes.len() as u64;
    let scan = journal::scan_journal(&compacted_bytes).unwrap();
    assert!(
        committed_end_a > compacted_len + 512,
        "the fixture leaves room for the collision padding: {committed_end_a} vs {compacted_len}"
    );
    // Append exactly enough filler to land on committed_end_a. The
    // padding rides inside schema-valid `bind` ops whose keys are
    // arbitrary-length strings (legacy stores carry orphan bindings
    // whose keys never followed a shape, so keys are deliberately
    // unvalidated), costing no hashing at all — and every binding
    // points at a REAL object committed by the same frame: a bare
    // binding without its object would scan fine but leave the crafted
    // image a dangling store no cold load accepts, weakening the
    // proof to bytes that are not a complete legal journal. Frame
    // length is linear in the key length except for the digit lengths
    // of mut_bytes and mut_crc inside the commit json — never
    // predictable in closed form, so the exact hit is found by
    // measuring a neighborhood of paddings, pure computation.
    let build_frames = |padding: usize, rev: u64| -> Vec<u8> {
        let key = "k".repeat(padding + 1);
        let digest = crate::persist::sha256_hex(b"filler-object");
        // Repeating the same object across filler commits is legal:
        // `obj` collides only when the text differs.
        let ops = json!([["obj", digest, "filler-object"], ["bind", key, digest]]);
        let mutation = frame(0x02, &serde_json::to_vec(&ops).unwrap());
        let commit = json!({
            "v": 1,
            "rev": rev,
            "salt": "0123456789abcdef",
            "mut_count": 1,
            "mut_bytes": mutation.len(),
            "mut_crc": crc32fast::hash(&mutation),
        });
        let mut bytes = mutation;
        bytes.extend_from_slice(&frame(0x03, &serde_json::to_vec(&commit).unwrap()));
        bytes
    };
    let mut rev = scan.rev + 1;
    // Crude fill: big commits close the bulk of the gap until the
    // leftover is exactly the target band the precise scan covers. The
    // 64-byte margin exceeds every digit-length slack, so no crude
    // filler ever overshoots — and stopping on `remaining` rather than
    // on the padding keeps the final gap inside the scannable band.
    const TARGET_GAP: u64 = 12 * 1024;
    loop {
        let size = std::fs::metadata(&journal).unwrap().len();
        let remaining = committed_end_a - size;
        let overhead = build_frames(0, rev).len() as u64;
        if remaining <= overhead + TARGET_GAP + 64 {
            break;
        }
        let padding = (remaining - overhead - TARGET_GAP - 64).min(1024 * 1024) as usize;
        let filler = build_frames(padding, rev);
        assert!(
            (filler.len() as u64) < remaining,
            "crude filler never overshoots"
        );
        append_bytes(&journal, &filler);
        rev += 1;
    }
    // The final gap sits around 8–16 KiB, cheap to scan. The exact
    // hit: estimate the padding from the empty-key overhead, then scan
    // a neighborhood — digit-length jumps of mut_bytes/mut_crc can skip
    // individual lengths, so a rare miss moves the gap by one small
    // filler commit and rescans.
    let mut attempts = 0;
    loop {
        attempts += 1;
        assert!(attempts <= 16, "the exact-size scan always converges");
        let size = std::fs::metadata(&journal).unwrap().len();
        let remaining = committed_end_a - size;
        assert!(remaining > 0, "the filler never overshoots");
        let overhead = build_frames(0, rev).len() as u64;
        let center = (remaining - overhead) as usize;
        let mut hit = None;
        let mut window = 4096usize;
        while window <= 65536 && hit.is_none() {
            let start = center.saturating_sub(window);
            for padding in start..center + window {
                let candidate = build_frames(padding, rev);
                if candidate.len() as u64 == remaining {
                    hit = Some(candidate);
                    break;
                }
            }
            window *= 4;
        }
        if let Some(filler) = hit {
            append_bytes(&journal, &filler);
            break;
        }
        // No exact hit in the window: the gap sits on digit-jump-skipped
        // lengths. One small filler commit re-rolls it.
        let small = build_frames(0, rev);
        if (small.len() as u64) < remaining {
            append_bytes(&journal, &small);
            rev += 1;
        } else {
            panic!("the gap cannot move further without overshooting");
        }
    }
    assert_eq!(
        std::fs::metadata(&journal).unwrap().len(),
        committed_end_a,
        "the file length now collides exactly with A's cached committed_end"
    );
    // Sanity: the crafted sequence is a legal committed journal — only
    // the revision lineage diverges from A's parent token. A full cold
    // load must succeed: the filler bindings resolve against real
    // objects, so this is a complete store, not merely a scannable one.
    journal::scan_journal(&std::fs::read(&journal).unwrap()).unwrap();
    let crafted_load = load_session(&dir).expect("the crafted journal is a complete legal store");
    assert!(
        crafted_load.state.messages().is_empty(),
        "the compacted fixture carries no live messages"
    );
    let bytes_before = std::fs::read(&journal).unwrap();
    let failure = a
        .append_and_persist(&[user("A must conflict")])
        .expect_err("the size-colliding replacement is not A's parent");
    assert!(
        failure.to_string().contains("RevisionConflict"),
        "{failure}"
    );
    assert_eq!(
        std::fs::read(&journal).unwrap(),
        bytes_before,
        "the conflicted writer never touches the file"
    );
    assert_eq!(
        std::fs::metadata(&journal).unwrap().len(),
        committed_end_a,
        "the conflict never moves the exactly-colliding file length"
    );
    // The cold read after the conflict is exactly the crafted store's
    // state — B's content, none of A's.
    let after_conflict = load_session(&dir).unwrap();
    assert_canonical_equal(&crafted_load.state, &after_conflict.state);
    assert!(
        !after_conflict
            .state
            .messages()
            .iter()
            .flat_map(|m| &m.blocks)
            .any(
                |block| matches!(block, CanonicalBlock::Text { text } if text == "A must conflict")
            ),
        "the conflicted content never lands"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- T7: the three commit outcomes under fault injection ----------

#[test]
fn t7_write_failure_before_commit_last_byte_is_not_committed() {
    let dir = tempdir("t7");
    let mut runtime = committed_fixture(&dir, 1);
    let before = std::fs::read(journal_file(&dir)).unwrap();
    let token_before = runtime.source_wire();
    // Fail after HALF the frames: the commit frame is never complete.
    arm_journal_fault(&dir, JournalFault::WriteFail { after_bytes: 7 });
    let failure = runtime
        .append_and_persist(&[user("half-written commit")])
        .expect_err("the write failure is reported");
    assert!(
        failure.to_string().contains("injected write failure"),
        "{failure}"
    );
    // NotCommitted behavior: the candidate is not adopted, the token
    // does not move and the retry commits cleanly.
    assert_eq!(
        runtime.source_wire(),
        token_before,
        "the candidate is not adopted"
    );
    // The retry truncates the partial tail and commits cleanly.
    runtime.append_and_persist(&[user("retry")]).unwrap();
    let state = ContextState::load(&anchor(&dir)).unwrap();
    assert_eq!(state.messages().len(), 2);
    let evidence: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".torn-"))
        .collect();
    assert!(!evidence.is_empty(), "the partial tail is quarantined");
    let after = std::fs::read(journal_file(&dir)).unwrap();
    assert!(after.len() > before.len());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn t7_sync_failure_after_full_write_is_unknown_and_poisons() {
    let dir = tempdir("t7u");
    let mut runtime = committed_fixture(&dir, 1);
    arm_journal_fault(&dir, JournalFault::SyncFail);
    let failure = runtime
        .append_and_persist(&[user("unsynced commit")])
        .expect_err("the sync failure is reported");
    assert!(
        failure.to_string().contains("injected sync failure"),
        "{failure}"
    );
    // Unknown outcome behavior: the candidate IS adopted (the bytes may
    // be effective) but every further save is refused until reopen.
    assert!(
        runtime
            .loaded_state()
            .messages()
            .iter()
            .flat_map(|m| &m.blocks)
            .any(
                |block| matches!(block, CanonicalBlock::Text { text } if text == "unsynced commit")
            ),
        "an Unknown commit adopts its candidate"
    );
    let failure = runtime
        .append_and_persist(&[user("must be refused")])
        .expect_err("a poisoned writer never saves again");
    assert!(failure.to_string().contains("SavePoisoned"), "{failure}");
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- T8: crash recovery in a child process ----------

fn crash_child(mode: &str, dir: &Path) {
    // Re-entrant child: write one commit, then construct the torn tail
    // and exit WITHOUT unwinding, exactly like a power loss mid-save.
    let mut runtime = ContextRuntime::open(&anchor(dir)).unwrap();
    runtime.append_and_persist(&[user("committed")]).unwrap();
    if mode == "before-commit" {
        // Append half of a would-be commit by hand (the shape a dead
        // writer leaves), then exit before any cleanup.
        let journal = journal_file(dir);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&journal)
            .unwrap();
        use std::io::Write as _;
        file.write_all(b"RJ1F\x10\x00\x00\x00\x02").unwrap();
        file.sync_all().ok();
    }
    std::process::exit(0);
}

#[test]
fn t8_crash_recovery_committed_survives_torn_is_ignored() {
    if std::env::var("RUAGENT_JT_CRASH_CHILD").is_ok() {
        let dir = PathBuf::from(std::env::var("RUAGENT_JT_CRASH_DIR").unwrap());
        let mode = std::env::var("RUAGENT_JT_CRASH_MODE").unwrap();
        crash_child(&mode, &dir);
    }
    for mode in ["clean", "before-commit"] {
        let dir = tempdir("t8");
        let exe = std::env::current_exe().unwrap();
        let output = std::process::Command::new(exe)
            .arg("context::journal_tests::t8_crash_recovery_committed_survives_torn_is_ignored")
            .arg("--exact")
            .arg("--nocapture")
            .env("RUAGENT_JT_CRASH_CHILD", "1")
            .env("RUAGENT_JT_CRASH_MODE", mode)
            .env("RUAGENT_JT_CRASH_DIR", &dir)
            .output()
            .expect("the child runs");
        assert!(output.status.success(), "{mode}: child exits itself");
        // The parent reaps the child naturally; the committed commit is
        // effective and the torn tail is ignored then quarantined.
        let reloaded = ContextState::load(&anchor(&dir)).unwrap();
        assert_eq!(
            reloaded.messages().len(),
            1,
            "{mode}: only the committed commit"
        );
        let mut runtime = opened(&dir);
        runtime.append_and_persist(&[user("after crash")]).unwrap();
        assert_eq!(runtime.loaded_state().messages().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ---------- T9: migration truth table ----------

#[test]
fn t9_v5_migration_unlinks_the_legacy_json_without_backup() {
    let dir = tempdir("t9");
    let path = anchor(&dir);
    let mut legacy = ContextState::new();
    legacy
        .append_canonical_records(&[user("legacy message")])
        .unwrap();
    let json = serde_json::to_string_pretty(&legacy.export_value().unwrap()).unwrap();
    std::fs::write(&path, &json).unwrap();
    let hash = crate::persist::sha256_hex(json.as_bytes());
    let _ = hash;
    let mut runtime = ContextRuntime::open(&path).unwrap();
    runtime
        .append_and_persist(&[user("first write migrates")])
        .unwrap();
    assert!(!path.exists(), "the migrated legacy json is unlinked");
    assert!(journal_file(&dir).exists());
    let names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        !names.iter().any(|name| name.ends_with(".bak")),
        "a V5 migration never leaves a backup: {names:?}"
    );
    let reloaded = ContextState::load(&path).unwrap();
    assert_canonical_equal(runtime.loaded_state(), &reloaded);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn t9_cleanup_failure_is_committed_and_the_next_write_completes_it() {
    let dir = tempdir("t9c");
    let path = anchor(&dir);
    let mut legacy = ContextState::new();
    legacy.append_canonical_records(&[user("legacy")]).unwrap();
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&legacy.export_value().unwrap()).unwrap(),
    )
    .unwrap();
    let mut runtime = ContextRuntime::open(&path).unwrap();
    arm_journal_fault(&dir, JournalFault::UnlinkFail);
    let failure = runtime
        .append_and_persist(&[user("migrating commit")])
        .expect_err("the cleanup failure is reported");
    assert!(
        failure.to_string().contains("injected unlink failure"),
        "{failure}"
    );
    // Committed-with-secondary-error behavior: the migration is durable
    // and adopted, the json survives in the legal cleanup window.
    assert!(
        journal_file(&dir).exists(),
        "the migration itself is durable"
    );
    assert!(
        runtime
            .loaded_state()
            .messages()
            .iter()
            .flat_map(|m| &m.blocks)
            .any(
                |block| matches!(block, CanonicalBlock::Text { text } if text == "migrating commit")
            ),
        "the committed candidate is adopted"
    );
    assert!(path.exists(), "the legal cleanup window: the json survives");
    // The next write completes the unlink under the same lock.
    runtime
        .append_and_persist(&[user("second commit")])
        .unwrap();
    assert!(!path.exists(), "the cleanup completes idempotently");
    let reloaded = ContextState::load(&path).unwrap();
    assert_eq!(reloaded.messages().len(), 3);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn t9_v3_backup_is_content_addressed_and_never_overwritten() {
    let dir = tempdir("t9v3");
    let path = anchor(&dir);
    // A minimal schema-3 fixture through the production loader path.
    let mut legacy = ContextState::new();
    legacy
        .append_canonical_records(&[user("v3 message")])
        .unwrap();
    let mut exported = legacy.export_value().unwrap();
    let object = exported.as_object_mut().unwrap();
    object.remove("working_state");
    object.remove("memory_prefix");
    object.insert("schema_version".into(), json!(3));
    object.remove("thinking_cutoff");
    object.remove("view");
    object.remove("view_revision");
    let json = serde_json::to_string_pretty(&exported).unwrap();
    std::fs::write(&path, &json).unwrap();
    let hash = crate::persist::sha256_hex(json.as_bytes());
    // The fixture MUST load as schema-3: a fixture that silently skipped
    // here would test nothing at all, so drift in the v3 loader contract
    // is a loud failure, never a skip.
    ContextState::load(&path).unwrap_or_else(|error| {
        panic!("the v3 fixture must load through the legacy reader: {error}")
    });
    let mut runtime = ContextRuntime::open(&path).unwrap();
    runtime.append_and_persist(&[user("migration")]).unwrap();
    let backup = dir.join(format!("context.v3.{hash}.bak"));
    assert!(backup.exists(), "the V3 backup is content-addressed");
    assert_eq!(
        std::fs::read(&backup).unwrap().as_slice(),
        json.as_bytes(),
        "the backup is byte-identical to the source"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- T10: query service sees journal sessions ----------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t10_query_service_discovers_and_reads_journal_sessions() {
    let fixture = crate::host::test_host_fixture();
    let session_dir = fixture
        .paths
        .session_dir(fixture.host.project(), fixture.host.session_id());
    assert!(
        journal_file(&session_dir).exists(),
        "the fixture session is journalized"
    );
    {
        let mut context = fixture.host.context().lock().unwrap();
        context.append_and_persist(&[user("t10 message")]).unwrap();
    }
    let service = crate::context::query_service::QueryService::new(
        fixture.paths.clone(),
        fixture.host.project().clone(),
    );
    let current = fixture.host.context().lock().unwrap().snapshot_state();
    let snapshot = service
        .snapshot_selected(
            &current,
            crate::context::query::Scope::ProjectSessions,
            &crate::context::query::Selector::default(),
            None,
            None,
            None,
        )
        .expect("project session scan succeeds");
    assert!(
        snapshot.records.iter().any(|record| record
            .identity
            .r#ref
            .starts_with(&format!("s{}", fixture.host.session_id()))),
        "the journal session is discovered"
    );
}

// ---------- T11: search / export / import round-trips ----------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t11_search_and_export_import_roundtrip() {
    let fixture = crate::host::test_host_fixture();
    // A projected large string must be found by its ORIGINAL text.
    let big = "needle-payload ".repeat(30);
    {
        let mut context = fixture.host.context().lock().unwrap();
        context.append_and_persist(&[user(&big)]).unwrap();
    }
    let hits =
        crate::session::search(&fixture.paths, fixture.host.project(), "needle-payload").unwrap();
    assert!(
        hits.iter().any(|m| m.id == *fixture.host.session_id()),
        "the journal session is searchable by projected content"
    );
    // Export then import: canonical equality of the context.
    let archive = fixture.project_root.join("export.json");
    crate::session::export(
        &fixture.paths,
        fixture.host.project(),
        fixture.host.session_id(),
        &archive,
    )
    .unwrap();
    let imported = crate::session::import(
        &fixture.paths,
        fixture.host.project(),
        &fixture.project_root,
        &archive,
    )
    .unwrap();
    let source_state = ContextState::load(
        &fixture
            .paths
            .session_dir(fixture.host.project(), fixture.host.session_id())
            .join("context.json"),
    )
    .unwrap();
    let imported_state = ContextState::load(
        &fixture
            .paths
            .session_dir(fixture.host.project(), &imported.id)
            .join("context.json"),
    )
    .unwrap();
    assert_canonical_equal(&source_state, &imported_state);
    // The import is materialized independently: writing the source does
    // not move the child's token.
    {
        let mut context = fixture.host.context().lock().unwrap();
        context.append_and_persist(&[user("after export")]).unwrap();
    }
    let reloaded = ContextState::load(
        &fixture
            .paths
            .session_dir(fixture.host.project(), &imported.id)
            .join("context.json"),
    )
    .unwrap();
    assert_eq!(
        reloaded.messages().len(),
        imported_state.messages().len(),
        "the imported session never shares the parent's store identity"
    );
}

// ---------- T12: clear purges the store ----------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t12_clear_purges_pre_clear_content_from_the_store() {
    let fixture = crate::host::test_host_fixture();
    {
        let mut context = fixture.host.context().lock().unwrap();
        context
            .append_and_persist(&[user("pre-clear-secret")])
            .unwrap();
        context.clear_and_persist().unwrap();
    }
    let session_dir = fixture
        .paths
        .session_dir(fixture.host.project(), fixture.host.session_id());
    // The CURRENT effective store never carries the cleared content.
    let journal_bytes = std::fs::read(session_dir.join("context.journal")).unwrap();
    assert!(
        !journal_bytes
            .windows(b"pre-clear-secret".len())
            .any(|window| window == b"pre-clear-secret"),
        "the effective journal is purged"
    );
    // And no backup of the context exists anywhere in the session dir.
    let names: Vec<String> = std::fs::read_dir(&session_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        !names.iter().any(|name| name.ends_with(".bak")),
        "a V5-generation session never gains backups: {names:?}"
    );
    assert!(
        !names.iter().any(|name| name == "context.json"),
        "no leftover legacy json after clear: {names:?}"
    );
    // The T12 promise, verbatim: recursively grep EVERY regular file in
    // the session directory (crash-leftover temps and torn evidence are
    // the documented exceptions) for the cleared marker text. Nothing
    // may carry it — not a hidden backup, not a quarantine copy.
    fn grep_recursive(dir: &Path, needle: &[u8]) -> Vec<String> {
        let mut hits = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type().unwrap().is_dir() {
                hits.extend(grep_recursive(&path, needle));
                continue;
            }
            if !entry.file_type().unwrap().is_file() {
                continue;
            }
            if name.contains(".agent-tmp-") || name.contains(".torn-") {
                continue;
            }
            // A read failure must fail the test — treating it as an
            // empty file would silently pass over a file that could
            // carry the cleared content.
            let bytes = std::fs::read(&path)
                .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
            if bytes.windows(needle.len()).any(|window| window == needle) {
                hits.push(name);
            }
        }
        hits
    }
    assert!(
        grep_recursive(&session_dir, b"pre-clear-secret").is_empty(),
        "no regular file in the session directory carries the cleared original text"
    );
}

// ---------- T12b: compaction ----------

/// The shared retired-bytes fixture of t12b/t21/t22b: the incremental
/// path retires one large interned object per cycle, never the whole-
/// file replacement of clear (which retires nothing).
fn build_retired_fixture(dir: &Path, cycles: usize, bytes_per_cycle: usize) -> u64 {
    let path = anchor(dir);
    let mut state = ContextState::new();
    let mut writer = None;
    for index in 0..cycles {
        let base = state.clone();
        let mut appended = base.clone();
        appended
            .append_canonical_records(&[user(&format!("{index}-{}", "z".repeat(bytes_per_cycle)))])
            .unwrap();
        journal::save_published(&path, &base, &mut appended, &mut writer, false).unwrap();
        state = appended;
        let base = state.clone();
        let mut retired = base.cleared();
        journal::save_published(&path, &base, &mut retired, &mut writer, false).unwrap();
        state = retired;
    }
    std::fs::metadata(journal_file(dir)).unwrap().len()
}

#[test]
fn t12b_compaction_shrinks_the_store_and_preserves_the_token() {
    let dir = tempdir("t12b");
    let before_bytes = build_retired_fixture(&dir, 20, 512 * 1024);
    assert!(
        before_bytes > 8 * 1024 * 1024,
        "the retired fixture is deep inside the compaction band: {before_bytes}"
    );
    // The complete token before compaction — compaction must preserve
    // (store_id, rev, salt) EXACTLY so undo, memory and projection
    // caches keyed by it stay valid.
    let token_before = ContextState::load(&anchor(&dir))
        .unwrap()
        .source_wire()
        .unwrap();
    let state_before = ContextState::load(&anchor(&dir)).unwrap();
    let compacted = journal::compact_if_needed(&dir)
        .unwrap()
        .expect("compaction triggers for the retired fixture");
    let after_bytes = std::fs::metadata(journal_file(&dir)).unwrap().len();
    assert!(
        after_bytes < before_bytes / 2,
        "the store shrinks: {before_bytes} -> {after_bytes}"
    );
    let state_after = ContextState::load(&anchor(&dir)).unwrap();
    assert_eq!(
        state_after.source_wire().unwrap(),
        token_before,
        "the FULL token (store id, revision and salt) survives compaction"
    );
    assert_eq!(
        compacted.rev.to_string(),
        token_before.split(':').nth(2).unwrap(),
        "the writer cache carries the preserved revision"
    );
    // The committed CONTENT is untouched: canonical equality across the
    // replacement.
    assert_canonical_equal(&state_before, &state_after);
    // And the compacted store accepts the next incremental commit.
    let mut runtime = opened(&dir);
    runtime
        .append_and_persist(&[user("after compaction")])
        .unwrap();
    assert_eq!(runtime.loaded_state().messages().len(), 1);
    assert!(
        runtime.source_wire().unwrap() != token_before,
        "the commit after compaction advances the token"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- T13: read-only load is side-effect free ----------

#[test]
fn t13_cold_read_never_moves_a_byte() {
    let dir = tempdir("t13");
    let runtime = committed_fixture(&dir, 2);
    drop(runtime);
    let snapshot = |dir: &Path| -> Vec<(String, Vec<u8>, std::time::SystemTime)> {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let path = entry.path();
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    std::fs::read(&path).unwrap_or_default(),
                    entry.metadata().unwrap().modified().unwrap(),
                )
            })
            .collect();
        entries.sort();
        entries
    };
    let before = snapshot(&dir);
    let state = ContextState::load(&anchor(&dir)).unwrap();
    assert_eq!(state.messages().len(), 2);
    let _ = load_session(&dir).unwrap();
    assert_eq!(snapshot(&dir), before, "a cold read never writes");
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- T15: refs and bindings survive exactly ----------

#[test]
fn t15_refs_and_legacy_objects_are_preserved_exactly() {
    let dir = tempdir("t15");
    let path = anchor(&dir);
    let mut legacy = ContextState::new();
    legacy
        .append_canonical_records(&[user("first"), assistant("second")])
        .unwrap();
    let json = serde_json::to_string_pretty(&legacy.export_value().unwrap()).unwrap();
    let mut value: Value = serde_json::from_str(&json).unwrap();
    // Legacy object and binding nothing references any more.
    // Orphan content: an object and a binding nothing references any
    // more, injected into the persisted content store.
    let store = value["content_store"].as_object_mut().unwrap();
    store["objects"].as_object_mut().unwrap().insert(
        crate::persist::sha256_hex(b"orphan object"),
        json!("orphan object"),
    );
    store["bindings"].as_object_mut().unwrap().insert(
        "m00099".into(),
        json!(crate::persist::sha256_hex(b"orphan object")),
    );
    std::fs::write(&path, serde_json::to_string_pretty(&value).unwrap()).unwrap();
    let loaded = ContextState::load(&path).unwrap();
    let objects_before = serde_json::to_string(&loaded.view.content_store.objects).unwrap();
    let bindings_before = serde_json::to_string(&loaded.view.content_store.bindings).unwrap();
    // Migrate and replay: the tables must be exactly what the legacy
    // file carried, orphans included.
    let mut runtime = ContextRuntime::open(&path).unwrap();
    runtime
        .append_and_persist(&[user("migrating write")])
        .unwrap();
    let reloaded = ContextState::load(&path).unwrap();
    // Everything the legacy file carried is preserved exactly — orphans
    // included; the migrating write itself may add rows but never alters
    // or drops a legacy one.
    let before_objects: serde_json::Map<String, Value> =
        serde_json::from_str(&objects_before).unwrap();
    let before_bindings: serde_json::Map<String, Value> =
        serde_json::from_str(&bindings_before).unwrap();
    for (hash, text) in &before_objects {
        assert_eq!(
            reloaded
                .view
                .content_store
                .objects
                .get(hash)
                .map(String::as_str),
            text.as_str(),
            "legacy object {hash} is preserved"
        );
    }
    for (binding, hash) in &before_bindings {
        assert_eq!(
            reloaded
                .view
                .content_store
                .bindings
                .get(binding)
                .map(String::as_str),
            hash.as_str(),
            "legacy binding {binding} is preserved"
        );
    }
    // Refs pairings of the inherited messages are unchanged.
    let before_refs: Vec<String> = loaded
        .messages()
        .iter()
        .map(|m| m.id.value().to_string())
        .collect();
    let after_refs: Vec<String> = reloaded.messages()[..before_refs.len()]
        .iter()
        .map(|m| m.id.value().to_string())
        .collect();
    assert_eq!(before_refs, after_refs, "message identities are preserved");
    let _ = std::fs::remove_dir_all(&dir);
}

/// T15's pairing clause: a legacy file whose id/ref pairing is legal but
/// NONSTANDARD (id 1 ↔ m00002, id 2 ↔ m00001) migrates with the pairing
/// preserved exactly — the projection never re-derives refs from ids,
/// and protocol turn/group refs keep their verbatim meaning.
#[test]
fn t15_nonstandard_ref_pairings_survive_migration_verbatim() {
    let dir = tempdir("t15-pairing");
    let path = anchor(&dir);
    let mut legacy = ContextState::new();
    legacy
        .append_canonical_records(&[user("first question"), assistant("first answer")])
        .unwrap();
    let mut value: Value = serde_json::from_str(
        &serde_json::to_string_pretty(&legacy.export_value().unwrap()).unwrap(),
    )
    .unwrap();
    // Sanity: production pairs ids and refs in lockstep before the swap.
    let bindings = value["refs"]["bindings"].as_array().unwrap();
    assert_eq!(bindings.len(), 2);
    assert_eq!(bindings[0]["message_id"], json!(1));
    assert_eq!(bindings[0]["message_ref"], json!("m00001"));
    assert_eq!(bindings[1]["message_ref"], json!("m00002"));
    // The nonstandard but legal swap: id 1 ↔ m00002, id 2 ↔ m00001.
    // Swapping the pairing AND every reference to those refs in the
    // protocol turns and response groups keeps every ref resolving to
    // the same message — the fixture stays structurally valid while
    // its pairing is nothing the production writer ever assigns.
    fn swap_refs(value: &mut Value) {
        if let Some(text) = value.as_str() {
            let swapped = match text {
                "m00001" => Some("m00002"),
                "m00002" => Some("m00001"),
                _ => None,
            };
            if let Some(swapped) = swapped {
                *value = json!(swapped);
            }
            return;
        }
        if let Some(array) = value.as_array_mut() {
            for item in array {
                swap_refs(item);
            }
        } else if let Some(object) = value.as_object_mut() {
            for (_, item) in object.iter_mut() {
                swap_refs(item);
            }
        }
    }
    value["refs"]["bindings"].as_array_mut().unwrap()[0]["message_ref"] = json!("m00002");
    value["refs"]["bindings"].as_array_mut().unwrap()[1]["message_ref"] = json!("m00001");
    // The persisted V5 envelope flattens the view, so the turn and
    // group refs live at the top level, not under a view key.
    swap_refs(&mut value["protocol_turns"]);
    swap_refs(&mut value["response_groups"]);
    std::fs::write(&path, serde_json::to_string_pretty(&value).unwrap()).unwrap();
    // The legacy load accepts the pairing as-is.
    let loaded = ContextState::load(&path).unwrap();
    assert_eq!(
        loaded.message_ref_for(&MessageId::new(1)),
        Some("m00002".into())
    );
    assert_eq!(
        loaded.message_ref_for(&MessageId::new(2)),
        Some("m00001".into())
    );
    // Migrate: the first write materializes the journal.
    let mut runtime = ContextRuntime::open(&path).unwrap();
    runtime
        .append_and_persist(&[user("migrating write")])
        .unwrap();
    // The replayed journal preserves the exact pairing — the rows were
    // projected through the TRUE refs, not the id-derived ones.
    let reloaded = ContextState::load(&path).unwrap();
    assert_eq!(
        reloaded.message_ref_for(&MessageId::new(1)),
        Some("m00002".into()),
        "the nonstandard pairing survives migration exactly"
    );
    assert_eq!(
        reloaded.message_ref_for(&MessageId::new(2)),
        Some("m00001".into()),
        "the nonstandard pairing survives migration exactly"
    );
    // Canonical equality of the pre-migration load and the replayed
    // journal for the shared prefix: the migration is content-faithful
    // for the nonstandard pairing, not merely ref-consistent.
    for (before, after) in loaded.messages().iter().zip(reloaded.messages().iter()) {
        assert_eq!(before, after, "message content survives verbatim");
    }
    // The migrating write itself appends a third message with its own
    // turn/group; the comparison covers exactly the inherited prefix.
    let inherited_turns = loaded.view.protocol_turns.len();
    let inherited_groups = loaded.view.response_groups.len();
    assert_eq!(
        serde_json::to_string(&loaded.view.protocol_turns).unwrap(),
        serde_json::to_string(&reloaded.view.protocol_turns[..inherited_turns]).unwrap(),
        "protocol turns keep their verbatim refs"
    );
    assert_eq!(
        serde_json::to_string(&loaded.view.response_groups).unwrap(),
        serde_json::to_string(&reloaded.view.response_groups[..inherited_groups]).unwrap(),
        "response groups keep their verbatim refs"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- T16: legacy sessions coexist read-only until first write ----------

#[test]
fn t16_unmigrated_legacy_session_reads_without_side_effects() {
    let dir = tempdir("t16");
    let path = anchor(&dir);
    let mut legacy = ContextState::new();
    legacy
        .append_canonical_records(&[user("legacy content")])
        .unwrap();
    let json = serde_json::to_string_pretty(&legacy.export_value().unwrap()).unwrap();
    std::fs::write(&path, &json).unwrap();
    let mtime_before = std::fs::metadata(&path).unwrap().modified().unwrap();
    // Read-only paths work without migration.
    let loaded = ContextState::load(&path).unwrap();
    assert_eq!(loaded.messages().len(), 1);
    assert!(
        !journal_file(&dir).exists(),
        "no journal is created by reads"
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        mtime_before,
        "the legacy file is untouched"
    );
    assert_eq!(std::fs::read(&path).unwrap().as_slice(), json.as_bytes());
    // The first write migrates.
    let mut runtime = ContextRuntime::open(&path).unwrap();
    runtime.append_and_persist(&[user("migration")]).unwrap();
    assert!(journal_file(&dir).exists());
    // The legacy load kernel errors on a missing file (ruling 6).
    let missing = dir.join("vanished.json");
    assert!(ContextState::load_legacy_json(&missing).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- T17: strict schema — valid-crc frames with bad schema fail closed ----------

/// One minimal valid journal image built from a scalars group: header,
/// one mutation frame carrying the scalars op, one transaction-exact
/// commit frame. The commit fields are well-formed unless mutated by the
/// caller, so every failure below is the STRICTNESS being tested, never
/// an incidental framing error.
fn strict_schema_image(header: Value, scalars: Value, commit: Value) -> Vec<u8> {
    let mut image = frame(0x01, &serde_json::to_vec(&header).unwrap());
    let mutation = frame(
        0x02,
        &serde_json::to_vec(&json!([["scalars", scalars]])).unwrap(),
    );
    image.extend_from_slice(&mutation);
    image.extend_from_slice(&frame(0x03, &serde_json::to_vec(&commit).unwrap()));
    image
}

fn strict_schema_fixtures() -> (Value, Value, Value) {
    let state = ContextState::new();
    let scalars = journal::rows_from_state(&state).unwrap().scalars;
    let mutation_ops = json!([["scalars", scalars]]);
    let mutation_bytes = serde_json::to_vec(&mutation_ops).unwrap();
    let mutation_frame = frame(0x02, &mutation_bytes);
    let commit = json!({
        "v": 1,
        "rev": 1,
        "salt": "0123456789abcdef",
        "mut_count": 1,
        "mut_bytes": mutation_frame.len(),
        "mut_crc": crc32fast::hash(&mutation_frame),
    });
    let header = json!({
        "v": 1,
        "store": "00000000-0000-4000-8000-000000000001",
        "migrated_from": null,
    });
    (header, scalars, commit)
}

fn expect_corrupt(image: &[u8], case: &str) {
    let error = journal::scan_journal(image)
        .err()
        .unwrap_or_else(|| panic!("{case} fails closed"));
    assert!(
        error.to_string().contains("JournalCorrupt"),
        "{case}: {error}"
    );
}

#[test]
fn t17_valid_crc_frames_with_bad_schema_fail_closed() {
    let (header, scalars, commit) = strict_schema_fixtures();
    // The unmodified image is valid: the strict schema accepts exactly
    // what the writers produce, nothing more.
    journal::scan_journal(&strict_schema_image(
        header.clone(),
        scalars.clone(),
        commit.clone(),
    ))
    .expect("the strict schema accepts the writers' own output");

    // header migrated_from carries an unknown extra key.
    let mut bad = header.clone();
    bad["migrated_from"] = json!({
        "schema": 5,
        "sha256": crate::persist::sha256_hex(b"source"),
        "extra": true,
    });
    expect_corrupt(
        &strict_schema_image(bad, scalars.clone(), commit.clone()),
        "migrated_from extra key",
    );

    // header migrated_from sha256 is not a 64-digit lowercase hex digest.
    let mut bad = header.clone();
    bad["migrated_from"] = json!({"schema": 5, "sha256": "abc"});
    expect_corrupt(
        &strict_schema_image(bad, scalars.clone(), commit.clone()),
        "migrated_from short sha256",
    );

    // commit salt too short.
    let mut bad = commit.clone();
    bad["salt"] = json!("x");
    expect_corrupt(
        &strict_schema_image(header.clone(), scalars.clone(), bad),
        "one-character salt",
    );

    // commit salt of the right length but not lowercase hex.
    let mut bad = commit.clone();
    bad["salt"] = json!("0123456789abcdeg");
    expect_corrupt(
        &strict_schema_image(header.clone(), scalars.clone(), bad),
        "non-hex salt",
    );

    // commit mut_crc exceeding u32 is never truncated into acceptance.
    let mut bad = commit.clone();
    bad["mut_crc"] = json!(commit["mut_crc"].as_u64().unwrap() + (1u64 << 32));
    expect_corrupt(
        &strict_schema_image(header.clone(), scalars.clone(), bad),
        "mut_crc above u32",
    );

    // scalars carrying a foreign schema version: typed unsupported, and
    // never replayed into a live state.
    let mut bad = scalars.clone();
    bad["schema_version"] = json!(4);
    let error = journal::scan_journal(&strict_schema_image(header.clone(), bad, commit.clone()))
        .err()
        .expect("schema_version 4 fails closed");
    assert!(
        error.to_string().contains("JournalUnsupported"),
        "schema_version 4: {error}"
    );

    // scalars last_input_tokens of the wrong type.
    let mut bad = scalars.clone();
    bad["last_input_tokens"] = json!("not a number");
    expect_corrupt(
        &strict_schema_image(header.clone(), bad, commit.clone()),
        "string last_input_tokens",
    );

    // scalars carrying a key the current format does not define.
    let mut bad = scalars.clone();
    bad["unexpected"] = json!(true);
    expect_corrupt(
        &strict_schema_image(header.clone(), bad, commit.clone()),
        "unexpected scalar key",
    );

    // scalars missing a key of the exact set.
    let mut bad = scalars.clone();
    bad.as_object_mut().unwrap().remove("view_revision");
    expect_corrupt(
        &strict_schema_image(header.clone(), bad, commit.clone()),
        "missing scalar key",
    );

    // The scalars op value itself must be an object.
    let image = {
        let mut image = frame(0x01, &serde_json::to_vec(&header).unwrap());
        let mutation = frame(0x02, br#"[["scalars",42]]"#);
        image.extend_from_slice(&mutation);
        let commit = json!({
            "v": 1, "rev": 1, "salt": "0123456789abcdef",
            "mut_count": 1, "mut_bytes": mutation.len(),
            "mut_crc": crc32fast::hash(&mutation),
        });
        image.extend_from_slice(&frame(0x03, &serde_json::to_vec(&commit).unwrap()));
        image
    };
    expect_corrupt(&image, "non-object scalars value");
}

#[test]
fn t17_strict_schema_fail_closed_keeps_journal_bytes_untouched() {
    let dir = tempdir("t17-file");
    let runtime = committed_fixture(&dir, 1);
    drop(runtime);
    let journal = journal_file(&dir);
    let before = std::fs::read(&journal).unwrap();
    // Append a crc-valid committed sequence whose scalars are malformed:
    // mut_crc and mut_bytes are exact, so only the schema strictness can
    // refuse it.
    let mut scalars = journal::rows_from_state(&ContextState::new())
        .unwrap()
        .scalars;
    scalars["schema_version"] = json!(4);
    scalars["last_input_tokens"] = json!("not a number");
    scalars["unexpected"] = json!(true);
    let mutation = frame(
        0x02,
        &serde_json::to_vec(&json!([["scalars", scalars]])).unwrap(),
    );
    let commit = json!({
        "v": 1, "rev": 2, "salt": "0123456789abcdef",
        "mut_count": 1, "mut_bytes": mutation.len(),
        "mut_crc": crc32fast::hash(&mutation),
    });
    let mut tail = mutation.clone();
    tail.extend_from_slice(&frame(0x03, &serde_json::to_vec(&commit).unwrap()));
    append_bytes(&journal, &tail);
    // Reader and writer both refuse; the file never moves and nothing is
    // quarantined — the bytes are still physically there for inspection.
    let error = ContextState::load(&anchor(&dir))
        .err()
        .expect("bad schema fails closed");
    assert!(
        error.to_string().contains("JournalCorrupt"),
        "load: {error}"
    );
    let error = ContextRuntime::open(&anchor(&dir))
        .err()
        .expect("writer refuses to open");
    assert!(
        error.to_string().contains("JournalCorrupt"),
        "open: {error}"
    );
    assert_eq!(
        std::fs::read(&journal).unwrap(),
        before
            .iter()
            .chain(tail.iter())
            .copied()
            .collect::<Vec<u8>>(),
        "fail-closed never truncates bad schema"
    );
    assert!(
        torn_evidence_names(&dir).is_empty(),
        "no quarantine for a fail-closed scene"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- T18: deterministic tail classification ----------

/// After `tail` is appended to a one-commit journal: load must fail with
/// JournalCorrupt, the runtime must refuse to open, the journal bytes
/// must be untouched and no evidence file may appear.
fn assert_short_suffix_fails_closed(dir: &Path, journal: &Path, case: &str) {
    let error = ContextState::load(&anchor(dir))
        .err()
        .unwrap_or_else(|| panic!("{case}: load fails closed"));
    assert!(
        error.to_string().contains("JournalCorrupt"),
        "{case}: {error}"
    );
    assert!(
        ContextRuntime::open(&anchor(dir)).is_err(),
        "{case}: the writer refuses the corrupt scene"
    );
    let names = torn_evidence_names(dir);
    assert!(
        names.is_empty(),
        "{case}: fail-closed never quarantines: {names:?}"
    );
    let _ = journal;
}

#[test]
fn t18_garbage_short_suffixes_fail_closed() {
    // 3 bytes of plain ASCII garbage: the audit's `b"BAD"` case.
    let dir = tempdir("t18-bad");
    let runtime = committed_fixture(&dir, 1);
    drop(runtime);
    let journal = journal_file(&dir);
    let before = std::fs::read(&journal).unwrap();
    append_bytes(&journal, b"BAD");
    assert_short_suffix_fails_closed(&dir, &journal, "BAD suffix");
    let mut expect = before.clone();
    expect.extend_from_slice(b"BAD");
    assert_eq!(std::fs::read(&journal).unwrap(), expect, "file untouched");
    let _ = std::fs::remove_dir_all(&dir);

    // Random short bytes that share no valid frame prefix at all.
    for (tag, tail) in [
        ("zero-page", &b"\x00\x00"[..]),
        ("binary garbage", &b"\xff\xfe"[..]),
        ("wrong magic but long enough", b"RJ2F\x10\x00\x00\x00\x02"),
        ("unknown type", b"RJ1F\x10\x00\x00\x00\x09"),
        ("hcrc mismatch", b"RJ1F\x10\x00\x00\x00\x02\xde\xad"),
    ] {
        let dir = tempdir(&format!("t18-{tag}"));
        let runtime = committed_fixture(&dir, 1);
        drop(runtime);
        let journal = journal_file(&dir);
        let before = std::fs::read(&journal).unwrap();
        append_bytes(&journal, tail);
        assert_short_suffix_fails_closed(&dir, &journal, tag);
        let mut expect = before;
        expect.extend_from_slice(tail);
        assert_eq!(
            std::fs::read(&journal).unwrap(),
            expect,
            "{tag}: file untouched"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn t18_verifiable_incomplete_frames_recover_and_repair() {
    // Every byte verifiable as a frame prefix of this format — the shape
    // a commit written halfway leaves — MUST recover: the load sees the
    // committed revision and the next write quarantines exactly the torn
    // bytes before truncating.
    for (tag, tail) in [
        ("bare magic prefix", &b"RJ"[..]),
        ("magic plus len", b"RJ1F\x10\x00\x00\x00"),
        ("magic plus len and type", b"RJ1F\x10\x00\x00\x00\x02"),
    ] {
        let dir = tempdir(&format!("t18-ok-{tag}"));
        let mut runtime = committed_fixture(&dir, 1);
        let journal = journal_file(&dir);
        append_bytes(&journal, tail);
        let reloaded = ContextState::load(&anchor(&dir)).unwrap();
        assert_eq!(reloaded.messages().len(), 1, "{tag}: committed state loads");
        runtime.append_and_persist(&[user("after repair")]).unwrap();
        let evidence = torn_evidence_names(&dir);
        assert_eq!(evidence.len(), 1, "{tag}: exactly one evidence file");
        assert_eq!(
            std::fs::read(dir.join(&evidence[0])).unwrap(),
            tail,
            "{tag}: the evidence is exactly the torn bytes"
        );
        assert_eq!(runtime.loaded_state().messages().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Valid magic, complete correct hcrc, len honest, a type this format
    // writes — but the frame body runs past EOF: a genuinely incomplete
    // frame, recoverable. Every cut at or above 17 bytes carries the
    // COMPLETE frame header, so the scan takes the end-past-EOF path
    // rather than the short-prefix path — including writer-realistic
    // mutation payloads, commit frames cut at exactly their header and
    // commit frames cut mid-payload. None of them may be refused: they
    // are exactly what a torn writer leaves.
    let mutation_ops = json!([["app", "messages", {"pending": true}]]);
    let mutation_payload = serde_json::to_vec(&mutation_ops).unwrap();
    let mutation_frame = frame(0x02, &mutation_payload);
    let commit_frame = frame(
        0x03,
        &serde_json::to_vec(&json!({
            "v": 1, "rev": 2, "salt": "0123456789abcdef",
            "mut_count": 1, "mut_bytes": mutation_frame.len(),
            "mut_crc": crc32fast::hash(&mutation_frame),
        }))
        .unwrap(),
    );
    for (tag, full_len, tail) in [
        (
            "mutation frame cut at exactly the 17-byte header",
            mutation_frame.len(),
            mutation_frame[..17].to_vec(),
        ),
        (
            "mutation frame missing its last payload byte",
            mutation_frame.len(),
            mutation_frame[..mutation_frame.len() - 1].to_vec(),
        ),
        (
            "commit frame cut at exactly the 17-byte header",
            commit_frame.len(),
            commit_frame[..17].to_vec(),
        ),
        (
            "commit frame cut mid-payload",
            commit_frame.len(),
            commit_frame[..commit_frame.len() / 2].to_vec(),
        ),
    ] {
        assert!(
            tail.len() >= 17,
            "{tag}: the full-header path, cut {}",
            tail.len()
        );
        assert!(tail.len() < full_len, "{tag}: genuinely incomplete");
        let dir = tempdir("t18-ok-full-header");
        let mut runtime = committed_fixture(&dir, 1);
        let journal = journal_file(&dir);
        let before = std::fs::read(&journal).unwrap();
        append_bytes(&journal, &tail);
        let reloaded = ContextState::load(&anchor(&dir)).unwrap();
        assert_eq!(
            reloaded.messages().len(),
            1,
            "{tag}: the committed revision survives the incomplete tail"
        );
        runtime.append_and_persist(&[user("after repair")]).unwrap();
        let evidence = torn_evidence_names(&dir);
        assert_eq!(evidence.len(), 1, "{tag}: exactly one evidence file");
        assert_eq!(
            std::fs::read(dir.join(&evidence[0])).unwrap(),
            tail,
            "{tag}: the evidence is exactly the torn bytes"
        );
        assert_eq!(runtime.loaded_state().messages().len(), 2);
        assert!(
            std::fs::read(&journal).unwrap().len() >= before.len(),
            "{tag}: the committed content is never truncated"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn t18_full_header_foreign_type_fails_closed() {
    // A foreign frame type byte that has already fully arrived — inside
    // a complete, hcrc-valid 17-byte header — can never be a torn write
    // of this format, no matter how much of the payload is missing.
    // The scanner must reject it BEFORE the end-past-EOF incomplete-tail
    // classification: 16 bytes still fall to the short-prefix check, but
    // 17 and 18 bytes used to be silently accepted as a recoverable tail
    // and quarantined away on the next write.
    for cut in [16usize, 17, 18] {
        let dir = tempdir("t18-foreign-full-header");
        let runtime = committed_fixture(&dir, 1);
        drop(runtime);
        let journal = journal_file(&dir);
        let before = std::fs::read(&journal).unwrap();
        let foreign = frame(0x09, br#"[]"#);
        append_bytes(&journal, &foreign[..cut]);
        let error = ContextState::load(&anchor(&dir))
            .err()
            .unwrap_or_else(|| panic!("cut {cut}: the foreign type fails closed"));
        assert!(
            journal::is_corruption(&error),
            "cut {cut}: typed as corruption/unsupported, never a recoverable tail: {error}"
        );
        assert!(
            ContextRuntime::open(&anchor(&dir)).is_err(),
            "cut {cut}: the writer refuses the foreign scene"
        );
        assert!(
            torn_evidence_names(&dir).is_empty(),
            "cut {cut}: fail-closed never quarantines foreign bytes"
        );
        let mut expect = before;
        expect.extend_from_slice(&foreign[..cut]);
        assert_eq!(
            std::fs::read(&journal).unwrap(),
            expect,
            "cut {cut}: fail-closed never moves a byte"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ---------- T19: quarantine same-name conflict fails closed ----------

#[test]
fn t19_conflicting_quarantine_evidence_fails_closed_without_truncation() {
    let dir = tempdir("t19");
    let mut runtime = committed_fixture(&dir, 1);
    let journal = journal_file(&dir);
    let committed_end = std::fs::metadata(&journal).unwrap().len();
    let tail = b"RJ1F\x10\0\0";
    append_bytes(&journal, tail);
    // Pre-seed the exact evidence name with DIFFERENT content: the slot
    // cannot be trusted to hold this tail's bytes.
    let name = format!(
        "context.journal.torn-{committed_end}-{}",
        &crate::persist::sha256_hex(tail)[..8]
    );
    let evidence = dir.join(&name);
    std::fs::write(&evidence, b"different evidence").unwrap();
    let before = std::fs::read(&journal).unwrap();
    let failure = runtime
        .append_and_persist(&[user("must not truncate")])
        .expect_err("conflicting evidence fails the write closed");
    assert!(
        failure.to_string().contains("JournalQuarantineConflict"),
        "{failure}"
    );
    // Fail-closed means NOTHING moved: the journal keeps every byte
    // including the uncommitted tail, and the existing evidence is
    // byte-identical to what was there before.
    assert_eq!(
        std::fs::read(&journal).unwrap(),
        before,
        "the journal is never truncated without durable evidence"
    );
    assert_eq!(
        std::fs::read(&evidence).unwrap(),
        b"different evidence",
        "the pre-existing evidence is never touched"
    );
    assert_eq!(
        std::fs::metadata(&journal).unwrap().len(),
        committed_end + tail.len() as u64,
        "the tail bytes are still physically present"
    );
    // Repairing the evidence slot — making it hold exactly these tail
    // bytes — lets the next write reuse it and commit normally: the
    // content-addressed evidence of the same tail is genuinely the same
    // evidence.
    std::fs::write(&evidence, tail).unwrap();
    runtime.append_and_persist(&[user("after repair")]).unwrap();
    assert_eq!(
        std::fs::read(&evidence).unwrap(),
        tail,
        "identical evidence is reused, never rewritten"
    );
    assert_eq!(
        torn_evidence_names(&dir).len(),
        1,
        "exactly one evidence file"
    );
    assert_eq!(runtime.loaded_state().messages().len(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- T20: clear completes the migration cleanup window ----------

/// A legacy V5 session whose first write migrates while the unlink of
/// the legacy json is faulted away: the legal cleanup window.
fn legacy_cleanup_window(dir: &Path, marker: &str) -> ContextRuntime {
    let path = anchor(dir);
    let mut legacy = ContextState::new();
    legacy.append_canonical_records(&[user(marker)]).unwrap();
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&legacy.export_value().unwrap()).unwrap(),
    )
    .unwrap();
    let mut runtime = ContextRuntime::open(&path).unwrap();
    arm_journal_fault(dir, JournalFault::UnlinkFail);
    let failure = runtime
        .append_and_persist(&[user("migrating commit")])
        .expect_err("the migration-time unlink failure is reported");
    assert!(
        failure.to_string().contains("injected unlink failure"),
        "{failure}"
    );
    assert!(
        journal_file(dir).exists() && path.exists(),
        "the cleanup window: journal authoritative, legacy json surviving"
    );
    runtime
}

#[test]
fn t20_clear_completes_pending_migration_cleanup_in_the_same_lock() {
    let dir = tempdir("t20");
    let mut runtime = legacy_cleanup_window(&dir, "pre-clear-legacy");
    // The runtime's next operation is a CLEAR, not an incremental save:
    // clear must close the cleanup window itself, not leave the mixed
    // directory behind.
    runtime.clear_and_persist().unwrap();
    assert!(
        !anchor(&dir).exists(),
        "clear unlinked the migrated legacy json"
    );
    assert!(journal_file(&dir).exists());
    // The next save and reopen see no mixed state at all.
    runtime.append_and_persist(&[user("after clear")]).unwrap();
    let reloaded = ContextState::load(&anchor(&dir)).unwrap();
    assert_eq!(reloaded.messages().len(), 1);
    let names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        !names.iter().any(|name| name == "context.json"),
        "no mixed state survives the reopen: {names:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn t20_clear_cleanup_unlink_failure_is_a_secondary_error_the_next_write_completes() {
    let dir = tempdir("t20b");
    let mut runtime = legacy_cleanup_window(&dir, "pre-clear-legacy");
    // The migration consumed one injected unlink failure; arm another so
    // CLEAR's own cleanup unlink fails too.
    arm_journal_fault(&dir, JournalFault::UnlinkFail);
    let failure = runtime
        .clear_and_persist()
        .expect_err("the cleanup failure is reported as a secondary error");
    assert!(
        failure.to_string().contains("injected unlink failure"),
        "{failure}"
    );
    // The clear itself committed: the candidate (empty context) is
    // adopted and the journal is the cleared replacement.
    assert!(
        runtime.loaded_state().messages().is_empty(),
        "the committed clear adopts its candidate"
    );
    assert!(
        anchor(&dir).exists(),
        "the json survives only inside the legal cleanup window"
    );
    // The next write completes the cleanup idempotently; the reopen is clean.
    runtime.append_and_persist(&[user("after clear")]).unwrap();
    assert!(
        !anchor(&dir).exists(),
        "cleanup completes on the next write"
    );
    let reloaded = ContextState::load(&anchor(&dir)).unwrap();
    assert_eq!(reloaded.messages().len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn t20_clear_never_deletes_a_legacy_json_that_is_not_the_migrated_source() {
    let dir = tempdir("t20c");
    let mut runtime = legacy_cleanup_window(&dir, "pre-clear-legacy");
    // Overwrite the surviving json with unrelated bytes: it is no longer
    // the migrated source, so nothing may ever delete it.
    std::fs::write(anchor(&dir), b"foreign json content").unwrap();
    let journal_before = std::fs::read(journal_file(&dir)).unwrap();
    let failure = runtime
        .clear_and_persist()
        .expect_err("a foreign json fails the clear closed");
    assert!(failure.to_string().contains("JournalConflict"), "{failure}");
    assert_eq!(
        std::fs::read(anchor(&dir)).unwrap(),
        b"foreign json content",
        "the foreign json is never deleted or overwritten"
    );
    assert_eq!(
        std::fs::read(journal_file(&dir)).unwrap(),
        journal_before,
        "the journal is untouched by the fail-closed clear"
    );
    // Once the foreign file is removed by hand, the clear succeeds and
    // there is nothing left to clean up.
    std::fs::remove_file(anchor(&dir)).unwrap();
    runtime.clear_and_persist().unwrap();
    assert!(runtime.loaded_state().messages().is_empty());
    assert!(!anchor(&dir).exists());
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- T21: compaction quarantines the uncommitted tail it retires ----------

#[test]
fn t21_compaction_quarantines_the_uncommitted_tail_before_replacing() {
    let dir = tempdir("t21");
    let before = build_retired_fixture(&dir, 20, 512 * 1024);
    assert!(
        before > 4 * 1024 * 1024,
        "the retired fixture is large enough: {before}"
    );
    // A valid uncommitted tail: half of a mutation frame.
    let journal = journal_file(&dir);
    let full = frame(0x02, &serde_json::to_vec(&json!([])).unwrap());
    let cut = full.len() / 2;
    append_bytes(&journal, &full[..cut]);
    let compacted = journal::compact_if_needed(&dir)
        .unwrap()
        .expect("compaction triggers for the retired fixture");
    let _ = compacted;
    let evidence = torn_evidence_names(&dir);
    assert_eq!(
        evidence.len(),
        1,
        "compaction quarantines the tail it retires: {evidence:?}"
    );
    assert_eq!(
        std::fs::read(dir.join(&evidence[0])).unwrap(),
        full[..cut],
        "the evidence is exactly the retired tail bytes"
    );
    let after = std::fs::metadata(&journal).unwrap().len();
    assert!(after < before / 2, "the store shrank: {before} -> {after}");
    // The committed state is intact and writable afterwards.
    let mut reopened = opened(&dir);
    reopened
        .append_and_persist(&[user("after compact")])
        .unwrap();
    assert_eq!(reopened.loaded_state().messages().len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- T22: the write lock is non-blocking (pre-journal semantics) ----------

/// Opens `context.write.lock` and holds the exclusive std file lock on
/// it. flock locks attach to the open file description, so this handle
/// conflicts with every other open of the same path — including the one
/// the store opens inside this very process. No thread or subprocess is
/// needed, so nothing here waits on anything: the operations under test
/// must fail immediately, and if they ever regressed to blocking this
/// test deadlocks instead of passing, which is the regression signal.
fn hold_write_lock(dir: &Path) -> std::fs::File {
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(anchor(dir).with_extension("write.lock"))
        .unwrap();
    lock.try_lock()
        .expect("the test is the only lock holder at setup time");
    lock
}

fn assert_write_lock_contended(error: &super::ContextError, operation: &str) {
    let message = error.to_string();
    assert!(
        message.contains("context write lock: "),
        "{operation} reports the lock contention with the underlying error, \
         not a swallowed, unrelated or open-class error: {message}"
    );
    assert!(
        !message.contains("RevisionConflict"),
        "{operation} lock contention is not a revision conflict: {message}"
    );
}

/// With `context.write.lock` held by a foreign writer, every save path
/// that shares `lock_write_lock` — incremental store, clear, migration
/// — fails immediately instead of waiting. NotCommitted outcomes leave
/// the journal untouched: all three fixtures remain exactly as before.
#[test]
fn t22_held_write_lock_fails_every_save_path_immediately() {
    // Store path: an established journal session.
    let store_dir = tempdir("t22s");
    let mut store_runtime = opened(&store_dir);
    store_runtime
        .append_and_persist(&[user("committed before contention")])
        .unwrap();
    let store_journal_before = std::fs::read(journal_file(&store_dir)).unwrap();
    let _store_lock = hold_write_lock(&store_dir);
    let failure = store_runtime
        .append_and_persist(&[user("never written")])
        .expect_err("the incremental store fails fast on the held lock");
    assert_write_lock_contended(&failure, "the incremental store");

    // Clear path: same session, force_replace whole-file replacement.
    let failure = store_runtime
        .clear_and_persist()
        .expect_err("clear fails fast on the held lock");
    assert_write_lock_contended(&failure, "clear");
    assert_eq!(
        std::fs::read(journal_file(&store_dir)).unwrap(),
        store_journal_before,
        "nothing was written while the lock was contended"
    );
    assert!(
        !store_runtime
            .loaded_state()
            .messages()
            .iter()
            .flat_map(|m| &m.blocks)
            .any(|block| matches!(block, CanonicalBlock::Text { text } if text == "never written")),
        "a NotCommitted candidate is never adopted"
    );

    // Migration path: a legacy json session whose first write migrates.
    let migration_dir = tempdir("t22m");
    let migration_path = anchor(&migration_dir);
    let mut legacy = ContextState::new();
    legacy.append_canonical_records(&[user("legacy")]).unwrap();
    let json = serde_json::to_string_pretty(&legacy.export_value().unwrap()).unwrap();
    std::fs::write(&migration_path, &json).unwrap();
    let mut migration_runtime = ContextRuntime::open(&migration_path).unwrap();
    let _migration_lock = hold_write_lock(&migration_dir);
    let failure = migration_runtime
        .append_and_persist(&[user("never migrated")])
        .expect_err("the migration fails fast on the held lock");
    assert_write_lock_contended(&failure, "the migration");
    assert!(
        !journal_file(&migration_dir).exists(),
        "no journal is born while the lock is contended"
    );
    assert_eq!(
        std::fs::read_to_string(&migration_path).unwrap(),
        json,
        "the legacy json is byte-identical"
    );

    // Releasing the locks restores writability: the contention error is
    // transient, not poisoning.
    drop(_store_lock);
    drop(_migration_lock);
    store_runtime
        .append_and_persist(&[user("after release")])
        .unwrap();
    migration_runtime
        .append_and_persist(&[user("migrated after release")])
        .unwrap();
    assert!(journal_file(&migration_dir).exists());
    let _ = std::fs::remove_dir_all(&store_dir);
    let _ = std::fs::remove_dir_all(&migration_dir);
}

/// Compaction takes the same non-blocking `lock_write_lock` as the
/// saves: with the lock held it fails fast and replaces nothing.
#[test]
fn t22b_held_write_lock_fails_compaction_immediately() {
    let dir = tempdir("t22b");
    let before = build_retired_fixture(&dir, 20, 512 * 1024);
    assert!(
        before > 4 * 1024 * 1024,
        "the retired fixture is large enough: {before}"
    );
    let _lock = hold_write_lock(&dir);
    let error = journal::compact_if_needed(&dir)
        .err()
        .expect("compaction fails fast on the held lock");
    assert_write_lock_contended(&error, "compaction");
    assert_eq!(
        std::fs::metadata(journal_file(&dir)).unwrap().len(),
        before,
        "compaction replaced nothing while the lock was contended"
    );
    drop(_lock);
    journal::compact_if_needed(&dir)
        .unwrap()
        .expect("compaction proceeds once the lock is released");
    let after = std::fs::metadata(journal_file(&dir)).unwrap().len();
    assert!(after < before / 2, "the store shrank: {before} -> {after}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The open of the lock file is a different failure class than lock
/// contention: a directory squatting on `context.write.lock` makes the
/// open itself fail, and the save must report the open — the pre-0558
/// observable wording — never contention. The underlying os error text
/// survives after the prefix because io_error formats `{context}:
/// {error}`.
#[test]
fn t22c_unopenable_write_lock_reports_the_open_failure() {
    let dir = tempdir("t22c");
    let mut runtime = opened(&dir);
    runtime
        .append_and_persist(&[user("committed before the open failure")])
        .unwrap();
    let journal_before = std::fs::read(journal_file(&dir)).unwrap();
    // The first save created the lock file as a regular file; a
    // directory in its place fails every open(2) with write access on
    // unix and Windows alike.
    std::fs::remove_file(anchor(&dir).with_extension("write.lock")).unwrap();
    std::fs::create_dir(anchor(&dir).with_extension("write.lock")).unwrap();
    let failure = runtime
        .append_and_persist(&[user("never written")])
        .expect_err("the save fails on the unopenable lock file");
    let message = failure.to_string();
    assert!(
        message.contains("context write lock open: "),
        "the open failure keeps its own context and the os error text: {message}"
    );
    assert!(
        !message.contains("context write lock: "),
        "an open failure is never reported as lock contention: {message}"
    );
    #[cfg(unix)]
    assert!(
        message.contains("Is a directory"),
        "the underlying os error survives the wrapping: {message}"
    );
    assert_eq!(
        std::fs::read(journal_file(&dir)).unwrap(),
        journal_before,
        "nothing was written through the unopenable lock"
    );
    // Removing the impostor directory restores writability: the open
    // failure is transient, not poisoning — the lock file is recreated.
    std::fs::remove_dir(anchor(&dir).with_extension("write.lock")).unwrap();
    runtime
        .append_and_persist(&[user("written after the open heals")])
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- T17 continued: row-level strict schema for complete-crc mutations ----------

/// A standalone one-commit journal image: header frame plus ONE mutation
/// frame carrying `ops` plus the transaction-exact commit frame. Every
/// checksum and counter is correct by construction, so any rejection of
/// the image is the schema strictness itself, never a framing artifact.
fn committed_image(store: &str, rev: u64, ops: &Value) -> Vec<u8> {
    let header = json!({
        "v": 1,
        "store": store,
        "migrated_from": null,
    });
    let mut image = frame(0x01, &serde_json::to_vec(&header).unwrap());
    let mutation = frame(0x02, &serde_json::to_vec(ops).unwrap());
    let commit = json!({
        "v": 1,
        "rev": rev,
        "salt": "0123456789abcdef",
        "mut_count": 1,
        "mut_bytes": mutation.len(),
        "mut_crc": crc32fast::hash(&mutation),
    });
    image.extend_from_slice(&mutation);
    image.extend_from_slice(&frame(0x03, &serde_json::to_vec(&commit).unwrap()));
    image
}

/// Rows exactly as the writers produce them, plus the individual op
/// operands a mutation image can be built from.
struct WriterOps {
    ops: Value,
    message_row: Value,
    object_hash: String,
    object_text: String,
    binding: String,
    input_item_row: Value,
    block_row: Value,
    working_state: Value,
}

/// Writer-canonical rows of every shape: a >128-byte interned message
/// with a content ref, a compression block, one content object and its
/// binding, input items and every bounded key, exactly as the production
/// row extraction produces them.
fn writer_ops_fixture() -> WriterOps {
    let mut state = ContextState::new();
    state
        .append_canonical_records(&[user(&"x".repeat(200))])
        .unwrap();
    let rows = journal::rows_from_state(&state).unwrap();
    let mut ops = Vec::new();
    for row in &rows.messages {
        ops.push(json!(["app", "messages", row]));
    }
    for row in &rows.blocks {
        ops.push(json!(["app", "blocks", row]));
    }
    for row in &rows.input_items {
        ops.push(json!(["app", "input_items", row]));
    }
    for (hash, text) in &rows.objects {
        ops.push(json!(["obj", hash, text]));
    }
    for (binding, hash) in &rows.bindings {
        ops.push(json!(["bind", binding, hash]));
    }
    ops.push(json!(["set", "working_state", rows.working_state]));
    ops.push(json!(["set", "budget_state", rows.budget_state]));
    ops.push(json!(["set", "memory_prefix", rows.memory_prefix]));
    ops.push(json!(["scalars", rows.scalars]));
    let message_row = rows.messages[0].clone();
    let (object_hash, object_text) = rows.objects.iter().next().unwrap();
    let (binding, _) = rows.bindings.iter().next().unwrap();
    // Input items and compression blocks do not exist in a fresh state
    // (no manifest, no compression): their canonical rows are built
    // through the exact serialization the writers use.
    let input_item_row =
        serde_json::to_value(&(crate::persist::sha256_hex(b"input item"), 42u64)).unwrap();
    let block_row = serde_json::to_value(&super::CompressionBlock {
        id: "b00001".into(),
        topic: "topic".into(),
        summary: "summary".into(),
        message_ids: vec![MessageId::new(1)],
        active: true,
        archives_user_originals: true,
    })
    .unwrap();
    ops.insert(0, json!(["app", "input_items", input_item_row.clone()]));
    ops.insert(0, json!(["app", "blocks", block_row.clone()]));
    WriterOps {
        ops: Value::Array(ops),
        message_row,
        object_hash: object_hash.clone(),
        object_text: object_text.clone(),
        binding: binding.clone(),
        input_item_row,
        block_row,
        working_state: rows.working_state.clone(),
    }
}

#[test]
fn t17c_row_level_strict_schema_of_complete_crc_mutations() {
    let fixture = writer_ops_fixture();
    // Positive control: the writers' own full materialization passes the
    // strict schema. If this ever fails the schema is stricter than the
    // writer — a bug in the validation, not in the data.
    journal::scan_journal(&committed_image(
        "00000000-0000-4000-8000-000000000001",
        1,
        &fixture.ops,
    ))
    .expect("the strict schema accepts every writer-canonical row shape");

    // Every case is (name, the REAL three/four-element op, the exact
    // target-layer validation text). The ops below reach the payload
    // as `[op]` — `committed_image` wraps the array itself — so a
    // failure naming `op verb is not a string` or `op is not an array`
    // means the op never reached its target validation layer and the
    // case is silently vacuous: the final loop rejects that shape.
    let mut corrupt_cases: Vec<(&str, Value, &str)> = vec![
        // The audit's reproduction: a committed app row that is not the
        // collection's row shape at all.
        (
            "app input_items scalar row",
            json!(["app", "input_items", 42]),
            "input item row is not an array",
        ),
        (
            "app input_items wrong digest shape",
            json!(["app", "input_items", ["not-a-digest", 1]]),
            "input item digest is not a 64-digit lowercase hex sha256",
        ),
        (
            "app input_items non-numeric tokens",
            json!([
                "app",
                "input_items",
                [crate::persist::sha256_hex(b"x"), "a lot"]
            ]),
            "input item estimate is not an unsigned integer",
        ),
        (
            "upd input_items scalar row",
            json!(["upd", "input_items", 0, 42]),
            "input item row is not an array",
        ),
        // Object rows: the digest must be a 64-digit lowercase hex sha256
        // of the exact text — never merely "a string".
        (
            "obj digest does not match its text",
            json!(["obj", crate::persist::sha256_hex(b"other"), "some text"]),
            "object text does not match its hash",
        ),
        (
            "obj non-hex key",
            json!(["obj", "zz", "some text"]),
            "object hash is not a 64-digit lowercase hex sha256",
        ),
        // Binding rows: the value must be a 64-hex digest.
        (
            "bind non-hex object hash",
            json!(["bind", "m00001#/blocks/0/text", "not-a-digest"]),
            "binding value is not a 64-digit lowercase hex sha256",
        ),
        // Bounded keys: the value must decode as the key's own type.
        (
            "set working_state number",
            json!(["set", "working_state", 42]),
            "working state does not decode",
        ),
        (
            "set budget_state number",
            json!(["set", "budget_state", 42]),
            "budget state does not decode",
        ),
        (
            "set memory_prefix number",
            json!(["set", "memory_prefix", 42]),
            "memory prefix does not decode",
        ),
        (
            "set manifest_head number",
            json!(["set", "manifest_head", 42]),
            "manifest head is not an object or null",
        ),
        (
            "set manifest_head carries input_items",
            json!(["set", "manifest_head", {"input_items": []}]),
            "manifest head carries input_items",
        ),
        // trunc counts are unsigned integers.
        (
            "trunc negative count",
            json!(["trunc", "messages", -1]),
            "op `trunc` has invalid shape",
        ),
    ];

    // Message-row corruption cases, built from the writer-canonical
    // row. Each is a REAL three-element `app`/`upd`-shaped op — never
    // the bare row and never one extra array deep.
    {
        let mut row = fixture.message_row.clone();
        row.as_object_mut()
            .unwrap()
            .insert("unknown".into(), json!(1));
        corrupt_cases.push((
            "message row unknown wrapper key",
            json!(["app", "messages", row]),
            "message row keys are not exactly msg/content_refs/ref",
        ));
    }
    {
        let mut row = fixture.message_row.clone();
        row["msg"]
            .as_object_mut()
            .unwrap()
            .insert("unknown".into(), json!(1));
        corrupt_cases.push((
            "message unknown key",
            json!(["app", "messages", row]),
            "message row is not the canonical serialization of its type",
        ));
    }
    {
        let mut row = fixture.message_row.clone();
        row["msg"]["role"] = json!(42);
        corrupt_cases.push((
            "message wrong role type",
            json!(["app", "messages", row]),
            "message row does not decode",
        ));
    }
    {
        let mut row = fixture.message_row.clone();
        row["content_refs"] = json!(["/no/such/pointer"]);
        corrupt_cases.push((
            "content_refs pointer unavailable",
            json!(["app", "messages", row]),
            "content_refs pointer is unavailable",
        ));
    }
    {
        let mut row = fixture.message_row.clone();
        row["ref"] = json!("garbage");
        corrupt_cases.push((
            "message row invalid ref",
            json!(["app", "messages", row]),
            "message row ref is not a canonical message ref",
        ));
    }
    // Explicit `provenance: null` is a shape NO writer ever produced
    // (provenance is typed, never an Option<Value>): the serde
    // explicit-null/omitted asymmetry applies only to `raw_payload`,
    // and this one must keep failing closed forever.
    {
        let mut row = fixture.message_row.clone();
        row["msg"]
            .as_object_mut()
            .unwrap()
            .insert("provenance".into(), Value::Null);
        corrupt_cases.push((
            "message provenance null",
            json!(["app", "messages", row]),
            "message row is not the canonical serialization of its type",
        ));
    }
    // The writer-legal explicit `raw_payload: null` — the parent
    // writer's real output — is accepted, but the strictness around it
    // is unchanged: an unknown sibling key still fails closed.
    {
        let mut row = fixture.message_row.clone();
        let msg = row["msg"].as_object_mut().unwrap();
        msg.insert("raw_payload".into(), Value::Null);
        msg.insert("unknown".into(), json!(1));
        corrupt_cases.push((
            "message raw_payload null plus unknown key",
            json!(["app", "messages", row]),
            "message row is not the canonical serialization of its type",
        ));
    }
    // The content-ref placeholder slot must be EXACTLY one marker key
    // carrying a lowercase hex digest: a foreign key, a non-string
    // marker or extra keys are corruption — never a panic.
    for (case, slot) in [
        (
            "content_ref foreign key",
            json!({"foreign": crate::persist::sha256_hex(b"x")}),
        ),
        (
            "content_ref non-string marker",
            json!({"$ruagent_content_ref": 123}),
        ),
        (
            "content_ref two-key object",
            json!({"$ruagent_content_ref": crate::persist::sha256_hex(b"x"), "extra": 1}),
        ),
    ] {
        let mut row = fixture.message_row.clone();
        row["msg"]["blocks"][0]["text"] = slot;
        row["content_refs"] = json!(["/blocks/0/text"]);
        corrupt_cases.push((
            case,
            json!(["app", "messages", row]),
            "content_refs slot is not exactly a content reference",
        ));
    }
    {
        let mut block = fixture.block_row.clone();
        block
            .as_object_mut()
            .unwrap()
            .insert("unknown".into(), json!(1));
        corrupt_cases.push((
            "compression block unknown key",
            json!(["app", "blocks", block]),
            "compression block is not the canonical serialization of its type",
        ));
    }
    // A wrong-type cache_anchors inside an otherwise writer-canonical
    // scalars value.
    let mut scalars = journal::rows_from_state(&ContextState::new())
        .unwrap()
        .scalars;
    scalars["cache_anchors"] = json!({"unexpected_key": true});
    corrupt_cases.push((
        "scalars cache_anchors foreign keys",
        json!(["scalars", scalars]),
        "cache anchors is not the canonical serialization of its type",
    ));

    for (case, op, expected) in &corrupt_cases {
        let image = committed_image("00000000-0000-4000-8000-000000000001", 1, &json!([op]));
        let error = journal::scan_journal(&image)
            .err()
            .unwrap_or_else(|| panic!("{case} fails closed"));
        let text = error.to_string();
        assert!(text.contains("JournalCorrupt"), "{case}: {text}");
        assert!(
            text.contains(expected),
            "{case}: the failure names its target layer `{expected}`: {text}"
        );
        assert!(
            !text.contains("op verb is not a string") && !text.contains("op is not an array"),
            "{case}: the op never reached its target validation layer — the case shape is wrong: {text}"
        );
    }

    // The writer-legal explicit `raw_payload: null` — the shape the
    // parent writer actually emitted — scans clean: serde collapses an
    // explicit null into the same `None` as an omitted key, and the
    // journal schema accepts exactly what the writers produce.
    {
        let mut row = fixture.message_row.clone();
        row["msg"]
            .as_object_mut()
            .unwrap()
            .insert("raw_payload".into(), Value::Null);
        journal::scan_journal(&committed_image(
            "00000000-0000-4000-8000-000000000001",
            1,
            &json!([["app", "messages", row]]),
        ))
        .expect("a writer-legal explicit null raw_payload passes the strict schema");
    }

    // The header store id must be a canonical UUID v4: the nil UUID
    // parses as a uuid but is never a valid store identity.
    let nil = committed_image("00000000-0000-0000-0000-000000000000", 1, &json!([]));
    expect_corrupt(&nil, "nil UUID store id");
    let v1 = committed_image("00000000-0000-1000-8000-000000000001", 1, &json!([]));
    expect_corrupt(&v1, "v1 UUID store id");
    // Non-canonical spellings (uppercase, braces) are not the store ids
    // the writers produce either.
    let upper = committed_image("00000000-0000-4000-8000-00000000000A", 1, &json!([]));
    expect_corrupt(&upper, "uppercase UUID store id");
    // Positive: a canonical v4 id passes (empty mutation sequences are legal).
    journal::scan_journal(&committed_image(
        "00000000-0000-4000-a000-000000000001",
        1,
        &json!([]),
    ))
    .expect("a canonical v4 store id passes");
}

#[test]
fn t17d_uncommitted_bad_schema_frames_fail_closed_like_committed_ones() {
    // A complete-crc but schema-invalid UNCOMMITTED mutation frame must
    // not be replayable as a legal uncommitted tail: replaying past it
    // and later quarantining it away silently discards bytes the format
    // cannot account for. Reader and writer both fail closed and the
    // journal never moves.
    let bad_cases: Vec<(&str, Value)> = vec![
        (
            "uncommitted set wrong value",
            json!(["set", "working_state", 42]),
        ),
        (
            "uncommitted obj digest mismatch",
            json!(["obj", crate::persist::sha256_hex(b"other"), "some text"]),
        ),
    ];
    for (case, op) in bad_cases {
        let dir = tempdir("t17d");
        let runtime = committed_fixture(&dir, 1);
        drop(runtime);
        let journal = journal_file(&dir);
        let before = std::fs::read(&journal).unwrap();
        let tail = frame(0x02, &serde_json::to_vec(&json!([op])).unwrap());
        append_bytes(&journal, &tail);
        let error = ContextState::load(&anchor(&dir))
            .err()
            .unwrap_or_else(|| panic!("{case}: the reader fails closed"));
        assert!(
            error.to_string().contains("JournalCorrupt"),
            "{case}: {error}"
        );
        assert!(
            ContextRuntime::open(&anchor(&dir)).is_err(),
            "{case}: the writer refuses the corrupt scene"
        );
        let mut expect = before;
        expect.extend_from_slice(&tail);
        assert_eq!(
            std::fs::read(&journal).unwrap(),
            expect,
            "{case}: fail-closed never truncates bad schema"
        );
        assert!(
            torn_evidence_names(&dir).is_empty(),
            "{case}: no quarantine for a fail-closed scene"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Positive control: a schema-VALID uncommitted mutation frame is a
    // legal uncommitted tail — the reader replays the committed state
    // and the next write quarantines exactly these bytes.
    let dir = tempdir("t17d-ok");
    let mut runtime = committed_fixture(&dir, 1);
    let journal = journal_file(&dir);
    let fixture = writer_ops_fixture();
    let valid = json!([["set", "working_state", fixture.working_state]]);
    let tail = frame(0x02, &serde_json::to_vec(&valid).unwrap());
    append_bytes(&journal, &tail);
    let reloaded = ContextState::load(&anchor(&dir)).unwrap();
    assert_eq!(
        reloaded.messages().len(),
        1,
        "a schema-valid uncommitted tail replays only committed state"
    );
    runtime.append_and_persist(&[user("after repair")]).unwrap();
    let evidence = torn_evidence_names(&dir);
    assert_eq!(evidence.len(), 1, "the valid tail is quarantined");
    assert_eq!(std::fs::read(dir.join(&evidence[0])).unwrap(), tail);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn t17e_file_level_committed_row_schema_fails_closed_untouched() {
    // Same strictness through the file-level load: a committed sequence
    // whose mut_count/mut_bytes/mut_crc are exact but whose row schema
    // is wrong fails reader and writer alike, bytes untouched.
    let dir = tempdir("t17e");
    let runtime = committed_fixture(&dir, 1);
    drop(runtime);
    let journal = journal_file(&dir);
    let before = std::fs::read(&journal).unwrap();
    let mutation = frame(
        0x02,
        &serde_json::to_vec(&json!([["app", "input_items", 42]])).unwrap(),
    );
    let commit = json!({
        "v": 1, "rev": 2, "salt": "0123456789abcdef",
        "mut_count": 1, "mut_bytes": mutation.len(),
        "mut_crc": crc32fast::hash(&mutation),
    });
    let mut tail = mutation.clone();
    tail.extend_from_slice(&frame(0x03, &serde_json::to_vec(&commit).unwrap()));
    append_bytes(&journal, &tail);
    let error = ContextState::load(&anchor(&dir))
        .err()
        .expect("the audit's reproduction fails closed");
    assert!(error.to_string().contains("JournalCorrupt"), "{error}");
    assert!(ContextRuntime::open(&anchor(&dir)).is_err());
    let mut expect = before;
    expect.extend_from_slice(&tail);
    assert_eq!(
        std::fs::read(&journal).unwrap(),
        expect,
        "the journal never moves"
    );
    assert!(torn_evidence_names(&dir).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- T24: an Unknown commit's candidate never reuses the old token ----------

#[test]
fn t24_unknown_commit_advances_the_token_and_never_aliases_the_projection_cache() {
    let dir = tempdir("t24");
    let mut runtime = committed_fixture(&dir, 1);
    let token_before = runtime.source_wire().unwrap();
    // The pre-commit analysis under the old token: two projected records
    // of exactly the first commit's content.
    let pre = crate::context::projection_view::analysis_for(runtime.loaded_state()).unwrap();
    let pre_records = pre.projected_records;

    arm_journal_fault(&dir, JournalFault::SyncFail);
    let failure = runtime
        .append_and_persist(&[user("unsynced second commit")])
        .expect_err("the sync failure is reported");
    assert!(
        failure.to_string().contains("injected sync failure"),
        "{failure}"
    );

    // The candidate IS adopted (the bytes may be effective), but the
    // adopted state must never carry the old token: the projection
    // analysis cache is keyed by that token, and reusing it would serve
    // the pre-commit analysis for a state whose content differs.
    let token_after = runtime
        .source_wire()
        .expect("the adopted candidate carries a source token");
    assert_ne!(
        token_after, token_before,
        "an Unknown outcome still advances the published content's token"
    );
    let analysis = crate::context::projection_view::analysis_for(runtime.loaded_state()).unwrap();
    assert!(
        !std::sync::Arc::ptr_eq(&pre, &analysis),
        "the projection cache never aliases different contents under one token"
    );
    assert!(
        analysis.projected_records > pre_records,
        "the analysis is of the new content: {} -> {}",
        pre_records,
        analysis.projected_records
    );
    assert!(
        runtime
            .loaded_state()
            .messages()
            .iter()
            .flat_map(|m| &m.blocks)
            .any(|block| matches!(
                block,
                CanonicalBlock::Text { text } if text == "unsynced second commit"
            )),
        "the unknown commit's candidate is adopted"
    );

    // fail-stop: every further save is refused until reopen.
    let failure = runtime
        .append_and_persist(&[user("must be refused")])
        .expect_err("a poisoned writer never saves again");
    assert!(failure.to_string().contains("SavePoisoned"), "{failure}");

    // On this host the injected sync failure lies: the bytes actually
    // reached disk, so a cold reload reads the same content under the
    // same token — and the analysis cache entry keyed by it is then a
    // CORRECT hit, not an alias.
    let reloaded = ContextState::load(&anchor(&dir)).unwrap();
    assert_eq!(
        reloaded.source_wire().as_deref(),
        Some(token_after.as_str()),
        "the effective-on-disk commit keeps the adopted token"
    );
    assert_eq!(reloaded.messages().len(), 2);
    let reloaded_analysis = crate::context::projection_view::analysis_for(&reloaded).unwrap();
    assert!(
        std::sync::Arc::ptr_eq(&analysis, &reloaded_analysis),
        "identical content under an identical token is a legitimate cache hit"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- T23: bootstrap compaction failures never block the open ----------

/// A journal byte image heavy with retired bytes, built once per test in
/// a scratch directory: 10 rounds of one 1 MiB interned append plus its
/// incremental retirement, the same fixture shape as t21/t22b.
fn retired_fixture_image() -> Vec<u8> {
    let build = tempdir("t23-build");
    build_retired_fixture(&build, 10, 1024 * 1024);
    let bytes = std::fs::read(journal_file(&build)).unwrap();
    let _ = std::fs::remove_dir_all(&build);
    bytes
}

/// One session of a fresh 0700 home, created through the production
/// `session::create`, with the given journal bytes in place. Returns the
/// pieces an `open_session_runtime` needs.
struct BootstrapFixture {
    root: PathBuf,
    session_dir: PathBuf,
    project_root: PathBuf,
    paths: crate::project::RuagentPaths,
    project: crate::project::ProjectIdentity,
    config: crate::config::AppConfig,
    model_config: crate::config::ModelConfig,
    identity: crate::config::ModelIdentity,
    metadata: crate::session::SessionMetadata,
    guard: crate::session::SessionGuard,
}

fn bootstrap_fixture(journal_bytes: &[u8]) -> BootstrapFixture {
    use std::os::unix::fs::PermissionsExt;
    let root = std::env::temp_dir().join(format!("ruagent-bt-{}", uuid::Uuid::new_v4()));
    let home = root.join("home");
    let project_root = root.join("project");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&project_root).unwrap();
    let project_root = std::fs::canonicalize(&project_root).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        home.join("config.toml"),
        "defaultProvider = \"local\"\ndefaultModel = \"first\"\n\
         [providers.local]\nbaseUrl = \"http://127.0.0.1:1/v1\"\n\
         api = \"responses\"\napiKey = \"ut-no-network\"\n\
         [[providers.local.models]]\nid = \"first\"\nname = \"First\"\n\
         contextWindow = 110000\nmaxInputTokens = 100000\nmaxOutputTokens = 10000\n",
    )
    .unwrap();
    let paths = crate::project::RuagentPaths::from_root_for_test(home);
    let project =
        crate::project::ProjectIdentity::from_recorded_root(&project_root, false).unwrap();
    let config = crate::config::AppConfig::load(
        &paths.root().join("config.toml"),
        &project_root.join(".ruagent/config.toml"),
        &[],
    )
    .unwrap();
    let (model_config, identity) = config.registry.resolve_model("local", "first").unwrap();
    let (metadata, guard) = crate::session::create(
        &paths,
        &project,
        &project_root,
        "local/first",
        "bootstrap compaction test",
        &uuid::Uuid::new_v4().to_string(),
        None,
    )
    .unwrap();
    let session_dir = paths.session_dir(&project, &metadata.id);
    std::fs::write(session_dir.join("context.journal"), journal_bytes).unwrap();
    BootstrapFixture {
        root,
        session_dir,
        project_root,
        paths,
        project,
        config,
        model_config,
        identity,
        metadata,
        guard,
    }
}

#[test]
fn t23_compaction_lock_contention_never_blocks_the_session_open() {
    let journal_bytes = retired_fixture_image();
    assert!(
        journal_bytes.len() as u64 > 8 * 1024 * 1024,
        "the fixture is deep inside the compaction band"
    );
    let fixture = bootstrap_fixture(&journal_bytes);
    // The context the real mark_resumed would hand over: journal truth,
    // writer cache adopted.
    let loaded = load_session(&fixture.session_dir).expect("the fixture journal replays");
    // A foreign writer holds context.write.lock: compaction cannot
    // proceed, but the session must open anyway — compaction failure is
    // a recovery notice, never an open failure (plan §6.2/T12b).
    let _held = hold_write_lock(&fixture.session_dir);
    let runtime = crate::host::open_session_runtime(
        crate::host::OpenSession {
            paths: fixture.paths.clone(),
            project: fixture.project.clone(),
            config: fixture.config,
            model_config: fixture.model_config,
            identity: fixture.identity,
            metadata: fixture.metadata.clone(),
            guard: fixture.guard,
            context: Some(loaded.state),
            context_writer: loaded.writer,
            recovery: Some(crate::session::SessionRecovery {
                exit_cause: None,
                lock_disposition: None,
                recovered_bytes: 0,
                torn_events_bytes: 0,
                torn_lock_copy: None,
                torn_events_copy: None,
                repaired_calls: Vec::new(),
                left_files: Vec::new(),
                interrupted_tasks: Vec::new(),
                unconfirmed_exits: Vec::new(),
                compaction_error: None,
            }),
        },
        &fixture.project_root,
        false,
    )
    .unwrap_or_else(|error| panic!("compaction contention must not block the open: {error:?}"));
    // The journal is untouched: compaction failed, nothing was replaced.
    assert_eq!(
        std::fs::read(fixture.session_dir.join("context.journal")).unwrap(),
        journal_bytes,
        "the contended compaction replaced nothing"
    );
    // The session is genuinely open and usable.
    assert!(
        runtime
            .context
            .lock()
            .unwrap()
            .loaded_state()
            .source_wire()
            .is_some(),
        "the opened session carries its journal token"
    );
    // The failure is a durable observable recovery notice: the runtime
    // carries it on the recovery struct and the events journal records
    // it inside session_recovered.
    let notice = runtime
        .recovery
        .as_ref()
        .and_then(|recovery| recovery.compaction_error.as_deref())
        .expect("the compaction failure is the recovery notice");
    assert!(
        notice.contains("context write lock"),
        "the notice is the lock contention itself: {notice}"
    );
    let events = std::fs::read_to_string(fixture.session_dir.join("events.jsonl")).unwrap();
    assert!(
        events.contains("session_recovered") && events.contains("compactionError"),
        "the compaction failure is recorded as a recovery notice: {events}"
    );
    drop(_held);
    drop(runtime);
    let _ = std::fs::remove_dir_all(&fixture.root);
}

#[test]
fn t23_compaction_corruption_still_blocks_the_open() {
    // Genuine journal corruption must never be downgraded to a notice:
    // a compactor that cannot even scan the store cannot open the
    // session. The corruption is injected after the initial load, the
    // shape of a foreign writer replacing the file between load and
    // compaction.
    let flip_at = 17 * 3 + 40;
    let intact = retired_fixture_image();
    let fixture = bootstrap_fixture(&intact);
    // The load replays the INTACT journal (what mark_resumed would hand
    // over); the corruption lands afterwards, the shape of a foreign
    // writer replacing the file between load and compaction.
    let loaded = load_session(&fixture.session_dir).expect("the intact fixture replays");
    let mut corrupted = intact.clone();
    corrupted[flip_at] ^= 0xff;
    assert_ne!(
        corrupted, intact,
        "the corruption injection is a real byte flip"
    );
    std::fs::write(fixture.session_dir.join("context.journal"), &corrupted).unwrap();
    let error = crate::host::open_session_runtime(
        crate::host::OpenSession {
            paths: fixture.paths.clone(),
            project: fixture.project.clone(),
            config: fixture.config,
            model_config: fixture.model_config,
            identity: fixture.identity,
            metadata: fixture.metadata.clone(),
            guard: fixture.guard,
            context: Some(loaded.state),
            context_writer: loaded.writer,
            recovery: None,
        },
        &fixture.project_root,
        false,
    )
    .err()
    .expect("journal corruption still fails the open closed");
    let message = match &error {
        crate::host::BootstrapError::Reported { label, message } => {
            format!("{label}: {message}")
        }
        other => format!("{other:?}"),
    };
    assert!(
        message.contains("JournalCorrupt"),
        "the open failure is the typed corruption: {message}"
    );
    let _ = std::fs::remove_dir_all(&fixture.root);
}

// ---------- N1/T25: the parent writer's explicit null raw_payload is legal ----------

/// A one-commit journal image whose single message carries the explicit
/// `"raw_payload": null` the parent writer emitted for
/// `Some(Value::Null)` — byte shape and transaction exactly what that
/// writer produced. Returns the image and the message it was built from.
fn null_raw_payload_image() -> (Vec<u8>, ContextMessage) {
    let mut message = user("writer-legal optional payload");
    message.raw_payload = Some(Value::Null);
    let mut state = ContextState::new();
    state
        .append_canonical_records(std::slice::from_ref(&message))
        .unwrap();
    let rows = journal::rows_from_state(&state).unwrap();
    let mut ops = Vec::new();
    for row in &rows.messages {
        ops.push(json!(["app", "messages", row]));
    }
    for (hash, text) in &rows.objects {
        ops.push(json!(["obj", hash, text]));
    }
    for (binding, hash) in &rows.bindings {
        ops.push(json!(["bind", binding, hash]));
    }
    ops.push(json!(["set", "working_state", rows.working_state]));
    ops.push(json!(["set", "budget_state", rows.budget_state]));
    ops.push(json!(["set", "memory_prefix", rows.memory_prefix]));
    ops.push(json!(["scalars", rows.scalars]));
    let ops = Value::Array(ops);
    // The fixture carries the shape under test, not some accidental
    // omission: an explicit null payload, exactly what the parent
    // writer emitted for Some(Value::Null).
    assert!(
        ops[0][2]["msg"]
            .as_object()
            .unwrap()
            .contains_key("raw_payload")
            && ops[0][2]["msg"]["raw_payload"].is_null(),
        "the fixture carries the explicit null raw_payload: {}",
        ops[0][2]["msg"]
    );
    (
        committed_image("00000000-0000-4000-8000-000000000001", 1, &ops),
        state.messages()[0].clone(),
    )
}

/// N1: the parent writer's journal — complete CRC, exact transaction,
/// explicit null raw_payload — is a legal store. Cold reads load it as
/// `None` (the serde-null/omitted asymmetry both writers share), every
/// other field survives verbatim, and the journal bytes never move.
#[test]
fn t25_parent_writer_null_raw_payload_cold_reads_as_none() {
    let (image, written) = null_raw_payload_image();
    let dir = tempdir("t25");
    std::fs::write(journal_file(&dir), &image).unwrap();
    let loaded = ContextState::load(&anchor(&dir)).unwrap_or_else(|error| {
        panic!("the parent writer's explicit null raw_payload must load: {error}")
    });
    assert_eq!(loaded.messages().len(), 1);
    let restored = &loaded.messages()[0];
    let mut expected = written;
    expected.raw_payload = None;
    assert_eq!(
        restored, &expected,
        "the cold read normalizes the explicit null exactly the way the parent's own serde read-back did"
    );
    assert!(
        restored.raw_payload.is_none(),
        "serde normalizes the explicit null to None, never back to Some(Null)"
    );
    // The strict schema accepts the row: bytes never move.
    assert_eq!(
        std::fs::read(journal_file(&dir)).unwrap(),
        image,
        "the accepted legacy-shape journal never moves a byte"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// N1, save path: an in-memory `Some(Value::Null)` payload commits
/// through the real `save_published` writer and cold-reloads as the
/// normalized `None` — the regression the review reproduced as the
/// save failing at offset 0.
#[test]
fn t25b_null_raw_payload_saves_and_reloads_normalized() {
    let dir = tempdir("t25b");
    let mut state = ContextState::new();
    let mut message = user("in-memory null payload");
    message.raw_payload = Some(Value::Null);
    state
        .append_canonical_records(std::slice::from_ref(&message))
        .unwrap();
    let base = state.clone();
    let mut candidate = state;
    let mut writer = None;
    journal::save_published(&anchor(&dir), &base, &mut candidate, &mut writer, false)
        .unwrap_or_else(|failure| {
            panic!(
                "the writer accepts its own null-payload row: {}",
                failure.error
            )
        });
    let bytes = std::fs::read(journal_file(&dir)).unwrap();
    let reloaded = ContextState::load(&anchor(&dir))
        .unwrap_or_else(|error| panic!("the writer's own null-payload journal reloads: {error}"));
    assert_eq!(reloaded.messages().len(), 1);
    assert!(
        reloaded.messages()[0].raw_payload.is_none(),
        "the cold read normalizes the explicit null to None"
    );
    assert_eq!(
        std::fs::read(journal_file(&dir)).unwrap(),
        bytes,
        "cold reloads never move the journal"
    );
    // And the store stays writable afterwards.
    let mut runtime = opened(&dir);
    runtime
        .append_and_persist(&[user("after the null payload")])
        .unwrap();
    assert_eq!(runtime.loaded_state().messages().len(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- N2/T17f: malformed content-ref placeholders are corruption, never panics ----------

/// N2: a content_refs slot whose object lacks the marker key used to
/// panic the scan (and with it any daemon process loading the store).
/// Every malformed placeholder — foreign key, non-string marker, extra
/// keys — is typed corruption; the writer-canonical placeholder passes.
#[test]
fn t17f_malformed_content_ref_placeholders_fail_closed_never_panic() {
    let fixture = writer_ops_fixture();
    for (case, slot) in [
        (
            "foreign key",
            json!({"foreign": crate::persist::sha256_hex(b"x")}),
        ),
        ("non-string marker", json!({"$ruagent_content_ref": 123})),
        (
            "two-key object",
            json!({"$ruagent_content_ref": crate::persist::sha256_hex(b"x"), "extra": 1}),
        ),
    ] {
        let mut row = fixture.message_row.clone();
        row["msg"]["blocks"][0]["text"] = slot;
        row["content_refs"] = json!(["/blocks/0/text"]);
        let image = committed_image(
            "00000000-0000-4000-8000-000000000001",
            1,
            &json!([["app", "messages", row]]),
        );
        let error = journal::scan_journal(&image)
            .err()
            .unwrap_or_else(|| panic!("{case}: the scan fails closed instead of panicking"));
        assert!(
            error
                .to_string()
                .contains("content_refs slot is not exactly a content reference"),
            "{case}: {error}"
        );
        // Same verdict through the real file-level load, bytes untouched.
        let dir = tempdir("t17f");
        std::fs::write(journal_file(&dir), &image).unwrap();
        let error = ContextState::load(&anchor(&dir))
            .err()
            .unwrap_or_else(|| panic!("{case}: the file-level load fails closed"));
        assert!(
            error.to_string().contains("JournalCorrupt"),
            "{case}: {error}"
        );
        assert_eq!(
            std::fs::read(journal_file(&dir)).unwrap(),
            image,
            "{case}: fail-closed never moves the journal"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    // The writer's own canonical placeholder is unaffected.
    journal::scan_journal(&committed_image(
        "00000000-0000-4000-8000-000000000001",
        1,
        &fixture.ops,
    ))
    .expect("the writer-canonical content reference still passes");
}

// ---------- N6/T17u: the store id must be an RFC4122-variant canonical uuid v4 ----------

/// N6: production store ids are `Uuid::new_v4()`, which is always the
/// RFC4122 variant. v4 ids of the NCS, Microsoft or future variants
/// parse as uuids and pass the version check but are foreign content
/// the writers never mint — they fail closed.
#[test]
fn t17u_store_id_requires_the_rfc4122_variant() {
    for digit in ['0', '7', 'c', 'e'] {
        let store = format!("00000000-0000-4000-{digit}000-000000000001");
        let image = committed_image(&store, 1, &json!([]));
        let error = journal::scan_journal(&image).err().unwrap_or_else(|| {
            panic!("variant digit {digit}: the non-RFC4122 variant fails closed")
        });
        assert!(
            error.to_string().contains("canonical uuid v4"),
            "variant digit {digit}: {error}"
        );
    }
    // The RFC4122 band is exactly 8/9/a/b in the variant position:
    // every one of them is a legal writer identity.
    for digit in ['8', '9', 'a', 'b'] {
        let store = format!("00000000-0000-4000-{digit}000-000000000001");
        journal::scan_journal(&committed_image(&store, 1, &json!([])))
            .unwrap_or_else(|error| panic!("variant digit {digit} is a legal writer id: {error}"));
    }
}

// ---------- N3/T23c: semantic corruption found by compaction fails the open closed ----------

/// The N3 fixture: a session whose intact retired journal (> 8 MiB,
/// retired > live under both the old and the new compaction gates) has
/// been damaged AFTER its load-time replay with the dangling-binding
/// commit — the production load-then-compact window. Returns the
/// fixture, the handover load (state and writer of the intact journal)
/// and the final damaged bytes.
fn damaged_semantic_fixture() -> (BootstrapFixture, journal::LoadedContext, Vec<u8>) {
    let image = retired_fixture_image();
    assert!(
        image.len() as u64 > 8 * 1024 * 1024,
        "the fixture enters the compaction scan under both gates"
    );
    let fixture = bootstrap_fixture(&image);
    let rev = journal::scan_journal(&image).unwrap().rev;
    let loaded = load_session(&fixture.session_dir).expect("the intact fixture replays");
    // The damage lands between the load and the open, the shape of a
    // foreign writer committing between the two.
    append_bytes(
        &fixture.session_dir.join("context.journal"),
        &dangling_commit_tail(rev + 1),
    );
    let damaged = std::fs::read(fixture.session_dir.join("context.journal")).unwrap();
    (fixture, loaded, damaged)
}

/// One `open_session_runtime` over the fixture, exactly the shape the
/// production resume path takes: the state and writer cache of the
/// earlier load, the caller's recovery. A macro rather than a helper
/// function: `SessionGuard` is not `Clone`, so the guard moves out of
/// the fixture — and a disjoint field move is only legal because the
/// expansion never borrows the fixture struct itself.
macro_rules! open_with {
    ($fixture:ident, $context:expr, $writer:expr, $recovery:expr) => {{
        let root = $fixture.project_root.clone();
        crate::host::open_session_runtime(
            crate::host::OpenSession {
                paths: $fixture.paths.clone(),
                project: $fixture.project.clone(),
                // One open per fixture: the non-cloneable pieces move
                // out of the fixture (disjoint field moves, never a
                // struct borrow).
                config: $fixture.config,
                model_config: $fixture.model_config,
                identity: $fixture.identity,
                metadata: $fixture.metadata.clone(),
                guard: $fixture.guard,
                context: Some($context),
                context_writer: $writer,
                recovery: $recovery,
            },
            &root,
            false,
        )
    }};
}

/// One fully CRC- and transaction-correct commit for `rev`: a single
/// mutation frame carrying `ops` plus its commit frame, exactly the
/// transaction shape the writers append. The commit can be scan-legal
/// yet semantically corrupt — the damage scenarios decide which.
fn commit_tail_frames(rev: u64, ops: &Value) -> Vec<u8> {
    let mutation = frame(0x02, &serde_json::to_vec(ops).unwrap());
    let commit = frame(
        0x03,
        &serde_json::to_vec(&json!({
            "v": 1, "rev": rev,
            "salt": "0123456789abcdef", "mut_count": 1,
            "mut_bytes": mutation.len(),
            "mut_crc": crc32fast::hash(&mutation),
        }))
        .unwrap(),
    );
    let mut tail = mutation;
    tail.extend_from_slice(&commit);
    tail
}

/// The one-commit dangling-binding tail of the N3 scenario: a fully
/// CRC- and transaction-correct commit (successor of `scan.rev`) whose
/// `bind` row points at an object that does not exist. Scan-legal,
/// semantically corrupt.
fn dangling_commit_tail(rev: u64) -> Vec<u8> {
    commit_tail_frames(rev, &json!([["bind", "orphan", "0".repeat(64)]]))
}

/// N3, layer one — the typed classification: semantic corruption the
/// compaction scan only discovers at materialization-verification time
/// is `is_corruption` (fail closed), not a deferrable maintenance
/// notice. The failure precedes quarantine and replacement, so the
/// journal bytes never move.
#[test]
fn t23c_compaction_semantic_corruption_is_typed_corruption() {
    let (fixture, _loaded, damaged) = damaged_semantic_fixture();
    let error = journal::compact_if_needed(&fixture.session_dir)
        .err()
        .expect("the damaged store cannot compact cleanly");
    assert!(
        error
            .to_string()
            .contains("dangling content object reference"),
        "the failure is the semantic damage itself, proving the verification window was hit: {error}"
    );
    assert!(
        journal::is_corruption(&error),
        "semantic corruption committed in the store classifies as corruption, never a deferrable notice: {error}"
    );
    assert_eq!(
        std::fs::read(fixture.session_dir.join("context.journal")).unwrap(),
        damaged,
        "the failed verification precedes replacement: nothing moves"
    );
    // The control: the same damaged file still fails the cold load
    // closed (the pre-existing behavior), unrelated to classification.
    assert!(
        load_session(&fixture.session_dir).is_err(),
        "the cold load of the damaged store fails closed"
    );
    let _ = std::fs::remove_dir_all(&fixture.root);
}

/// N3, layer two — the real bootstrap: opening the session over the
/// same damaged store (state handed over from the earlier load, the
/// production resume shape) fails with the typed `context compaction`
/// report instead of opening with a deferrable notice.
#[test]
fn t23c_semantic_corruption_fails_the_open_as_context_compaction() {
    // mark_resumed's handover: the intact journal's load, taken before
    // the damage lands (the production load-then-compact window).
    let (fixture, loaded, damaged) = damaged_semantic_fixture();
    let error = match open_with!(fixture, loaded.state, loaded.writer, None) {
        Ok(runtime) => panic!(
            "semantic corruption must block the open, it opened with compaction notice {:?}",
            runtime
                .recovery
                .as_ref()
                .and_then(|recovery| recovery.compaction_error.as_deref())
        ),
        Err(error) => error,
    };
    match error {
        crate::host::BootstrapError::Reported { label, .. } => assert_eq!(
            label, "context compaction",
            "the failure is the typed compaction corruption report"
        ),
        other => panic!("the failure is the reported compaction error: {other:?}"),
    }
    assert_eq!(
        std::fs::read(fixture.session_dir.join("context.journal")).unwrap(),
        damaged,
        "the blocked open never moves the journal"
    );
    let _ = std::fs::remove_dir_all(&fixture.root);
}

// ---------- N3/T23d,T23e: already-classified corruption fails compaction and the open closed ----------

/// N3, the audit's missing-content scenario: a retired-heavy store (5
/// rounds of 1 MiB appends plus retirement, deep inside the compaction
/// gate) plus one LIVE message whose interned content has both its
/// binding row and its object. A scan-legal commit — successor rev,
/// every CRC, mut_count, mut_bytes and mut_crc correct — then removes
/// the binding (`kind == "binding"` via `bind_del`) or the object
/// (`kind == "object"` via `obj_del`). The scan, the row replay and
/// even the materialization round-trip all succeed: only the semantic
/// state restore finds the dangling content_refs pointer or the missing
/// object, and it reports them as ALREADY-CLASSIFIED `JournalCorrupt`.
/// Returns the fixture, the intact handover load taken BEFORE the
/// damage (the production load-then-compact window) and the damaged
/// journal bytes.
fn missing_content_fixture(kind: &str) -> (BootstrapFixture, journal::LoadedContext, Vec<u8>) {
    let build = tempdir("t23d-build");
    build_retired_fixture(&build, 5, 1024 * 1024);
    let mut runtime = opened(&build);
    // 256 bytes of content: above the 128-byte content-ref minimum, so
    // the row interning replaces it with a content_ref, a binding row
    // and a content object — the targets the damage removes.
    runtime
        .append_and_persist(&[user(&"live interned content ".repeat(16))])
        .unwrap();
    drop(runtime);
    let image = std::fs::read(journal_file(&build)).unwrap();
    let _ = std::fs::remove_dir_all(&build);
    assert!(
        image.len() as u64 > 4 * 1024 * 1024,
        "the fixture enters the compaction scan: {} bytes",
        image.len()
    );
    let fixture = bootstrap_fixture(&image);
    let loaded = load_session(&fixture.session_dir).expect("the intact fixture replays");
    // Locate the live message's binding key and object hash exactly as
    // the rows record them — never recomputed or guessed.
    let rows = journal::rows_from_state(&loaded.state).unwrap();
    assert_eq!(
        rows.messages.len(),
        1,
        "the live state is exactly the interned message"
    );
    let row = &rows.messages[0];
    let reference = row["ref"].as_str().expect("the message row ref");
    let pointer = row["content_refs"][0]
        .as_str()
        .expect("the interned content is a content ref");
    let binding = format!("{reference}#{pointer}");
    let hash = rows
        .bindings
        .get(&binding)
        .unwrap_or_else(|| panic!("the binding row exists: {binding}"))
        .clone();
    let op = match kind {
        "binding" => json!(["bind_del", binding]),
        "object" => json!(["obj_del", hash]),
        other => unreachable!("unknown damage kind {other}"),
    };
    // The damage lands between the load and the compaction — the
    // shape of a foreign writer committing in the production
    // load-then-compact window.
    let rev = journal::scan_journal(&image).unwrap().rev;
    append_bytes(
        &fixture.session_dir.join("context.journal"),
        &commit_tail_frames(rev + 1, &json!([op])),
    );
    let damaged = std::fs::read(fixture.session_dir.join("context.journal")).unwrap();
    journal::scan_journal(&damaged).expect(
        "the damage passes every frame CRC and transaction check — scan-legal by construction",
    );
    let error = load_session(&fixture.session_dir)
        .err()
        .expect("the damage prevents the cold load");
    assert!(
        journal::is_corruption(&error),
        "the damage is already-classified corruption, never a conversion candidate: {error}"
    );
    (fixture, loaded, damaged)
}

/// N3: a scan-legal commit that deletes the live message's BINDING row
/// fails compaction closed. `state_from_rows` reports the dangling
/// content_refs pointer as `JournalCorrupt` inside the materialization
/// verification — an already-classified corruption the compaction must
/// return instead of replacing the 5+ MB store with a meaningless
/// 2.7 KB image. The journal keeps every byte.
#[test]
fn t23d_compaction_fails_closed_on_missing_message_binding() {
    let (fixture, _loaded, damaged) = missing_content_fixture("binding");
    let error = journal::compact_if_needed(&fixture.session_dir)
        .err()
        .expect("the damaged store cannot compact cleanly");
    assert!(
        error
            .to_string()
            .contains("JournalCorrupt: content_refs pointer has no matching binding row"),
        "the failure is the already-classified corruption itself, returned as-is: {error}"
    );
    assert!(
        journal::is_corruption(&error),
        "the failure classifies as corruption, never a deferrable notice: {error}"
    );
    assert_eq!(
        std::fs::read(fixture.session_dir.join("context.journal")).unwrap(),
        damaged,
        "the failed verification precedes quarantine and replacement: every byte survives"
    );
    let _ = std::fs::remove_dir_all(&fixture.root);
}

/// N3: the same verdict for a scan-legal commit that deletes the live
/// message's OBJECT — `state_from_rows` reports the missing object as
/// `JournalCorrupt` inside the verification. Compaction fails closed
/// and the damaged journal keeps every byte.
#[test]
fn t23e_compaction_fails_closed_on_missing_content_object() {
    let (fixture, _loaded, damaged) = missing_content_fixture("object");
    let error = journal::compact_if_needed(&fixture.session_dir)
        .err()
        .expect("the damaged store cannot compact cleanly");
    assert!(
        error
            .to_string()
            .contains("JournalCorrupt: content object missing for restore"),
        "the failure is the already-classified corruption itself, returned as-is: {error}"
    );
    assert!(
        journal::is_corruption(&error),
        "the failure classifies as corruption, never a deferrable notice: {error}"
    );
    assert_eq!(
        std::fs::read(fixture.session_dir.join("context.journal")).unwrap(),
        damaged,
        "the failed verification precedes quarantine and replacement: every byte survives"
    );
    let _ = std::fs::remove_dir_all(&fixture.root);
}

/// N3, the real resume shape: `open_session_runtime` with the intact
/// handover load and the production clean recovery must fail as the
/// typed `context compaction` report — for BOTH damage kinds — instead
/// of replacing the damaged store and opening successfully.
#[test]
fn t23e_missing_content_corruption_fails_the_open_as_context_compaction() {
    for kind in ["binding", "object"] {
        let (fixture, loaded, damaged) = missing_content_fixture(kind);
        let error = match open_with!(fixture, loaded.state, loaded.writer, Some(clean_recovery())) {
            Ok(runtime) => panic!(
                "{kind}: already-classified corruption must block the open, it opened with compaction notice {:?}",
                runtime
                    .recovery
                    .as_ref()
                    .and_then(|recovery| recovery.compaction_error.as_deref())
            ),
            Err(error) => error,
        };
        match error {
            crate::host::BootstrapError::Reported { label, .. } => assert_eq!(
                label, "context compaction",
                "{kind}: the failure is the typed compaction corruption report"
            ),
            other => panic!("{kind}: the failure is the reported compaction error: {other:?}"),
        }
        assert_eq!(
            std::fs::read(fixture.session_dir.join("context.journal")).unwrap(),
            damaged,
            "{kind}: the blocked open never moves the journal"
        );
        let _ = std::fs::remove_dir_all(&fixture.root);
    }
}

// ---------- R1/T28: the compaction gate is retired > live AND retired > 4 MiB ----------

/// R1: the audit's reproduction — five rounds of 1 MiB appends each
/// retired in full: 5.26 MB of journal, an empty live state, retired
/// far above both 4 MiB and live. The old `file < 8 MiB` early return
/// skipped the scan entirely; the gate is the retired/live comparison
/// plus the strict 4 MiB retired threshold, so this compacts.
#[test]
fn t28_five_mib_retired_fixture_compacts() {
    let dir = tempdir("t28");
    let before_bytes = build_retired_fixture(&dir, 5, 1024 * 1024);
    assert!(
        before_bytes > 4 * 1024 * 1024 && before_bytes < 8 * 1024 * 1024,
        "the audit fixture sits inside the band the old early return skipped: {before_bytes}"
    );
    let token_before = ContextState::load(&anchor(&dir))
        .unwrap()
        .source_wire()
        .unwrap();
    let state_before = ContextState::load(&anchor(&dir)).unwrap();
    assert!(
        state_before.messages().is_empty(),
        "the fixture's live state is empty — retired bytes dominate"
    );
    journal::compact_if_needed(&dir)
        .unwrap()
        .expect("retired above both live and 4 MiB triggers compaction");
    let after_bytes = std::fs::metadata(journal_file(&dir)).unwrap().len();
    assert!(
        after_bytes < before_bytes / 2,
        "the store shrinks: {before_bytes} -> {after_bytes}"
    );
    let state_after = ContextState::load(&anchor(&dir)).unwrap();
    assert_eq!(
        state_after.source_wire().unwrap(),
        token_before,
        "the full token survives compaction"
    );
    assert_canonical_equal(&state_before, &state_after);
    // The next incremental commit advances the token.
    let mut runtime = opened(&dir);
    runtime
        .append_and_persist(&[user("after compaction")])
        .unwrap();
    assert!(
        runtime.source_wire().unwrap() != token_before,
        "the commit after compaction advances the token"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// R1, ratio gate: a journal above 4 MiB whose bytes are overwhelmingly
/// LIVE never compacts — the scan runs now (the early return no longer
/// covers 4–8 MiB), and the retired/live comparison decides.
#[test]
fn t28b_live_dominated_store_never_compacts() {
    let dir = tempdir("t28b");
    let mut runtime = opened(&dir);
    for index in 0..5 {
        runtime
            .append_and_persist(&[user(&format!("{index}-{}", "m".repeat(1024 * 1024)))])
            .unwrap();
    }
    // One small churn commit: what little is retired is nowhere near
    // the megabytes of live content.
    runtime.append_and_persist(&[user("small-churn")]).unwrap();
    let before = std::fs::metadata(journal_file(&dir)).unwrap().len();
    assert!(
        before > 4 * 1024 * 1024,
        "the store is above 4 MiB: {before}"
    );
    assert!(
        journal::compact_if_needed(&dir).unwrap().is_none(),
        "a live-dominated store never compacts"
    );
    assert_eq!(
        std::fs::metadata(journal_file(&dir)).unwrap().len(),
        before,
        "nothing moved"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// R1, fast path: at or below 4 MiB of total file the retired share is
/// mathematically below the 4 MiB threshold — the scan itself is
/// skipped. The whole truth table lives in the retired/live comparison
/// for everything larger.
#[test]
fn t28c_at_most_four_mib_skips_the_scan() {
    let dir = tempdir("t28c");
    let before = build_retired_fixture(&dir, 3, 1024 * 1024);
    assert!(
        before < 4 * 1024 * 1024,
        "the fixture stays under the fast-path limit: {before}"
    );
    assert!(
        journal::compact_if_needed(&dir).unwrap().is_none(),
        "retired can never reach 4 MiB inside a <= 4 MiB file — no scan, no compaction"
    );
    assert_eq!(
        std::fs::metadata(journal_file(&dir)).unwrap().len(),
        before,
        "nothing moved"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- N4/T27: compaction maintenance notices reach the first local frontend ----------

fn clean_recovery() -> crate::session::SessionRecovery {
    crate::session::SessionRecovery {
        compaction_error: None,
        ..Default::default()
    }
}

/// The compaction-only failure runtime: a resume-shaped open (clean
/// recovery handed over, exactly what production always passes) whose
/// compaction dies on a foreign-held write lock. The lock guard is
/// dropped once the open returned — compaction is over by then.
fn contention_runtime() -> (PathBuf, crate::host::SessionRuntime) {
    let bytes = retired_fixture_image();
    let fixture = bootstrap_fixture(&bytes);
    let loaded = load_session(&fixture.session_dir).expect("the intact fixture replays");
    let held = hold_write_lock(&fixture.session_dir);
    let runtime = open_with!(fixture, loaded.state, loaded.writer, Some(clean_recovery()))
        .expect("compaction contention never blocks the open");
    drop(held);
    assert!(
        runtime
            .recovery
            .as_ref()
            .and_then(|recovery| recovery.compaction_error.as_deref())
            .is_some_and(|notice| notice.contains("context write lock")),
        "the fixture really produced the compaction-only failure"
    );
    (fixture.root.clone(), runtime)
}

fn start_host(runtime: crate::host::SessionRuntime) -> crate::host::SessionHost {
    crate::host::SessionHost::start_with_draining(
        runtime,
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    )
}

/// Drains every buffered event of the receiver, returning the first
/// host notice text if one is there. `try_recv` only — the publish
/// happens-before the attach returns, so nothing ever needs waiting.
fn recv_notice(
    receiver: &mut tokio::sync::broadcast::Receiver<crate::host::SequencedHostEvent>,
) -> Option<String> {
    let mut found = None;
    while let Ok(sequenced) = receiver.try_recv() {
        if let crate::host::HostEvent::Notice(text) = sequenced.event.as_ref() {
            found = Some(text.clone());
        }
    }
    found
}

/// N4: the compaction maintenance notice is published after the first
/// LOCAL frontend's receiver exists — the daemon `session/attach` path
/// receives it as the durable `host/notice` wire event, once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t27_compaction_notice_reaches_the_first_local_attach() {
    let (root, runtime) = contention_runtime();
    let host = start_host(runtime);
    // The daemon attach path, local frontend: the notice must already
    // sit in this receiver's buffer when subscribe returns — the
    // publish strictly follows the receiver creation of THIS attach.
    let (_snapshot, mut attach) =
        crate::app_server::handlers::sessions::subscribe(&host, false, false)
            .expect("the daemon attach succeeds");
    let mut buffered = Vec::new();
    while let Ok(sequenced) = attach.receiver.try_recv() {
        buffered.push(sequenced);
    }
    let sequenced = buffered
        .iter()
        .find(|sequenced| matches!(sequenced.event.as_ref(), crate::host::HostEvent::Notice(_)))
        .expect("the first local frontend attach receives the compaction maintenance notice");
    let crate::host::HostEvent::Notice(text) = sequenced.event.as_ref() else {
        unreachable!()
    };
    assert!(
        text.contains("上下文压缩维护") && text.contains("下次打开"),
        "the static, path-free maintenance text: {text}"
    );
    assert!(
        !text.contains("context write lock") && !text.contains('/'),
        "no error detail and no path leak into the user-visible notice: {text}"
    );
    // The wire conversion is the durable, pre-existing host/notice
    // kind — no new event kind anywhere.
    assert!(sequenced.seq.is_some(), "a notice is a durable hub event");
    let notification = crate::app_server::wire::notification(
        host.session_id(),
        &attach.epoch,
        &attach.run_id,
        sequenced,
    )
    .expect("the notice converts to a wire event");
    assert!(
        matches!(
            &notification.event,
            crate::protocol::SessionEvent::HostNotice { .. }
        ),
        "the wire kind is the pre-existing host/notice"
    );
    let wire_json = serde_json::to_value(&notification).unwrap();
    assert_eq!(wire_json["kind"], json!("host/notice"));
    // Exactly once: the next attach carries no notice at all.
    let (_snapshot, mut second) =
        crate::app_server::handlers::sessions::subscribe(&host, false, false)
            .expect("the second attach succeeds");
    assert!(
        recv_notice(&mut second.receiver).is_none(),
        "the pending notice is consumed exactly once"
    );
    drop(host);
    let _ = std::fs::remove_dir_all(&root);
}

/// N4: a remote (paired-phone) attach never CONSUMES the pending
/// notice — it is reserved for a real local frontend. A receiver
/// subscribed before the publish still hears the broadcast (receiving
/// is not consuming); the local attach afterwards consumes and
/// publishes exactly once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t27b_remote_attach_never_consumes_the_pending_notice() {
    let (root, runtime) = contention_runtime();
    let host = start_host(runtime);
    // Remote first: subscribes, receives events, never consumes.
    let (_snapshot, mut remote) =
        crate::app_server::handlers::sessions::subscribe(&host, true, false)
            .expect("the remote attach succeeds");
    assert!(
        recv_notice(&mut remote.receiver).is_none(),
        "the remote attach itself publishes nothing"
    );
    // The first local frontend consumes and publishes: the remote
    // receiver — subscribed before the publish — hears the same
    // broadcast. That is fan-out, not consumption.
    let (_snapshot, mut local) =
        crate::app_server::handlers::sessions::subscribe(&host, false, false)
            .expect("the local attach succeeds");
    let text = recv_notice(&mut local.receiver)
        .expect("the local frontend receives the notice the remote attach preserved");
    assert!(text.contains("上下文压缩维护"), "{text}");
    assert_eq!(
        recv_notice(&mut remote.receiver).as_deref(),
        Some(text.as_str()),
        "the already-subscribed remote receiver hears the same broadcast without having consumed it"
    );
    // Consumed exactly once: neither another frontend subscription nor
    // a third attach carries anything.
    let mut again = host.subscribe_frontend();
    assert!(
        recv_notice(&mut again.receiver).is_none(),
        "subscribe_frontend consumes exactly once"
    );
    let (_snapshot, mut third) =
        crate::app_server::handlers::sessions::subscribe(&host, false, false)
            .expect("the third attach succeeds");
    assert!(
        recv_notice(&mut third.receiver).is_none(),
        "no replay for late subscribers"
    );
    drop(host);
    let _ = std::fs::remove_dir_all(&root);
}

/// N4: internal subscriptions (catalog pump, dream runner, test
/// fixtures) never consume the pending notice — they merely hear the
/// broadcast once the real frontend consumes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t27c_internal_subscriptions_never_consume_the_notice() {
    let (root, runtime) = contention_runtime();
    let host = start_host(runtime);
    let mut internal = host.subscribe().receiver;
    assert!(
        recv_notice(&mut internal).is_none(),
        "an internal subscription publishes nothing by itself"
    );
    // The real frontend path still finds the notice intact — consumed
    // here through subscribe_frontend directly, the exact entry the
    // standalone TUI and begin_attach(consume = true) share.
    let mut frontend = host.subscribe_frontend();
    let text = recv_notice(&mut frontend.receiver)
        .expect("the notice survives every internal subscription");
    assert_eq!(
        recv_notice(&mut internal).as_deref(),
        Some(text.as_str()),
        "the earlier internal receiver hears the broadcast once the frontend consumes"
    );
    drop(host);
    let _ = std::fs::remove_dir_all(&root);
}

/// N4: the standalone TUI is a real local frontend — its
/// `TuiHost::subscribe` consumes the pending notice into the live
/// receiver; a `resync` afterwards stays silent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t27d_standalone_tui_subscribe_consumes_the_notice() {
    let (root, runtime) = contention_runtime();
    let host = start_host(runtime);
    let mut subscription = crate::tui::TuiHost::subscribe(&host);
    assert!(
        !subscription
            .initial
            .iter()
            .any(|event| matches!(event, crate::host::HostEvent::Notice(text) if text.contains("上下文压缩维护"))),
        "the notice is a live event, never part of the snapshot"
    );
    let text = recv_notice(&mut subscription.receiver)
        .expect("the standalone TUI frontend receives the compaction notice");
    assert!(text.contains("上下文压缩维护"), "{text}");
    let mut resynced =
        crate::tui::TuiHost::resync(&host).expect("the standalone resync re-subscribes");
    assert!(
        recv_notice(&mut resynced.receiver).is_none(),
        "consumed once: the resync carries no repeat"
    );
    drop(host);
    let _ = std::fs::remove_dir_all(&root);
}

/// N4: a compaction-only failure is maintenance, never a crash — the
/// recovery gate drops it from both the Recovered event and the
/// system-notification pipeline, which used to misreport it as an
/// unclean-exit repair.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t27e_compaction_only_is_neither_recovered_nor_notified() {
    let (root, runtime) = contention_runtime();
    let recovery = runtime.recovery.as_ref().expect("the resume recovery");
    assert!(
        !recovery.crash_facts(),
        "compaction maintenance is never crash evidence"
    );
    assert!(
        !recovery.nontrivial(),
        "compaction-only maintenance is not recovery evidence"
    );
    assert!(
        recovery.recordable(),
        "the failure still records into events.jsonl — persistence semantics unchanged"
    );
    let host = start_host(runtime);
    assert!(
        !host.recovery_nontrivial(),
        "compaction-only maintenance is not a crash recovery"
    );
    let (notifier, mut rx) = crate::notify::Notifier::new();
    notifier.watch_session(&host, &host.project().key, host.recovery_nontrivial());
    let mut kinds = Vec::new();
    while let Ok(work) = rx.try_recv() {
        if let crate::notify::NotifyWork::Deliver(notice) = work {
            kinds.push(notice.kind);
        }
    }
    assert!(
        !kinds
            .iter()
            .any(|kind| matches!(kind, crate::protocol::NoticeKind::Recovered)),
        "a compaction-only maintenance failure never raises the unclean-exit notification: {kinds:?}"
    );
    drop(host);
    let _ = std::fs::remove_dir_all(&root);
}

/// N4, gating control: a fabricated compaction notice on a fresh
/// session (`recovery: None` — the shape production never generates but
/// tests reach) records the failure without enabling the interrupted
/// repair pass and without the recovered notification.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t27g_none_recovery_compaction_stays_a_notice() {
    let bytes = retired_fixture_image();
    let fixture = bootstrap_fixture(&bytes);
    let loaded = load_session(&fixture.session_dir).expect("the intact fixture replays");
    let held = hold_write_lock(&fixture.session_dir);
    let runtime = open_with!(fixture, loaded.state, loaded.writer, None)
        .expect("compaction contention never blocks the open");
    drop(held);
    let recovery = runtime
        .recovery
        .as_ref()
        .expect("the fabricated notice carrier");
    assert!(
        recovery.compaction_error.is_some(),
        "the failure is recorded on the fabricated recovery"
    );
    assert!(
        recovery.repaired_calls.is_empty(),
        "the compaction-only carrier never enables the repair pass"
    );
    let host = start_host(runtime);
    assert!(
        !host.recovery_nontrivial(),
        "no crash facts — nothing reports a crash recovery"
    );
    drop(host);
    let _ = std::fs::remove_dir_all(&fixture.root);
}

/// A retired-compacting journal whose live tail is one unanswered
/// read-only tool call: repairable crash content over a compacting
/// store, for the real-crash and mixed scenarios.
fn interrupted_retired_image() -> Vec<u8> {
    let build = tempdir("t27-build");
    build_retired_fixture(&build, 10, 1024 * 1024);
    let mut runtime = opened(&build);
    let call = ContextMessage {
        origin: Origin::ModelOutput,
        id: MessageId::new(0),
        role: ContextRole::Assistant,
        blocks: vec![CanonicalBlock::ToolUse {
            name: "file_read".into(),
            call_id: "c-crash".into(),
            input: json!({"path": "x"}),
        }],
        provenance: None,
        raw_payload: None,
        metadata: Default::default(),
    };
    runtime.append_and_persist(&[user("start"), call]).unwrap();
    let bytes = std::fs::read(journal_file(&build)).unwrap();
    let _ = std::fs::remove_dir_all(&build);
    bytes
}

fn unclean_recovery() -> crate::session::SessionRecovery {
    crate::session::SessionRecovery {
        exit_cause: Some(crate::stop_gate::ExitCause::UncleanExit),
        ..Default::default()
    }
}

/// N4, crash invariant: a real unclean exit repairs the interrupted
/// call, keeps the recovery nontrivial and the system notification —
/// and carries no compaction notice anywhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t27f_real_crash_repair_and_notification_unchanged() {
    let bytes = interrupted_retired_image();
    let fixture = bootstrap_fixture(&bytes);
    let loaded = load_session(&fixture.session_dir).expect("the interrupted fixture replays");
    let runtime = open_with!(
        fixture,
        loaded.state,
        loaded.writer,
        Some(unclean_recovery())
    )
    .expect("the crash-recovery open succeeds");
    let recovery = runtime.recovery.as_ref().expect("the crash recovery");
    assert_eq!(
        recovery.repaired_calls.len(),
        1,
        "the interrupted trailing call is repaired"
    );
    assert!(
        recovery.crash_facts(),
        "a real unclean exit is crash evidence"
    );
    assert!(
        recovery.nontrivial() && recovery.recordable(),
        "a real crash stays nontrivial and recordable"
    );
    assert!(
        recovery.compaction_error.is_none(),
        "no compaction failure in this scenario"
    );
    let host = start_host(runtime);
    assert!(
        host.recovery_nontrivial(),
        "a real crash reports through the recovery gate"
    );
    let (notifier, mut rx) = crate::notify::Notifier::new();
    notifier.watch_session(&host, &host.project().key, host.recovery_nontrivial());
    let mut kinds = Vec::new();
    while let Ok(work) = rx.try_recv() {
        if let crate::notify::NotifyWork::Deliver(notice) = work {
            kinds.push(notice.kind);
        }
    }
    assert!(
        kinds
            .iter()
            .any(|kind| matches!(kind, crate::protocol::NoticeKind::Recovered)),
        "a real crash keeps its recovered notification: {kinds:?}"
    );
    // Without a compaction failure there is no maintenance notice for
    // the frontend either.
    let (_snapshot, mut attach) =
        crate::app_server::handlers::sessions::subscribe(&host, false, false)
            .expect("the attach succeeds");
    assert!(
        recv_notice(&mut attach.receiver).is_none(),
        "a pure crash carries no maintenance notice"
    );
    drop(host);
    let _ = std::fs::remove_dir_all(&fixture.root);
}

/// N4, mixed scenario: a real unclean exit AND a failed compaction in
/// one open — the crash side is unchanged (repair, recovery gate,
/// system notification) and the maintenance notice still reaches the
/// first local frontend exactly once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t27h_crash_plus_compaction_failure_delivers_both_channels() {
    let bytes = interrupted_retired_image();
    let fixture = bootstrap_fixture(&bytes);
    let loaded = load_session(&fixture.session_dir).expect("the interrupted fixture replays");
    // The compaction replacement dies at the rename: the maintenance is
    // deferred, the journal intact, and the repair pass commits its own
    // incremental save unaffected.
    journal::arm_journal_fault(&fixture.session_dir, journal::JournalFault::RenameFail);
    let runtime = open_with!(
        fixture,
        loaded.state,
        loaded.writer,
        Some(unclean_recovery())
    )
    .expect("a deferred compaction never blocks the crash-recovery open");
    let recovery = runtime.recovery.as_ref().expect("the crash recovery");
    assert_eq!(
        recovery.repaired_calls.len(),
        1,
        "the crash side repairs the interrupted call"
    );
    assert!(
        recovery
            .compaction_error
            .as_deref()
            .is_some_and(|notice| notice.contains("injected rename failure")),
        "the compaction side is the deferred maintenance failure"
    );
    let host = start_host(runtime);
    assert!(
        host.recovery_nontrivial(),
        "the crash side keeps the recovery gate"
    );
    let (notifier, mut rx) = crate::notify::Notifier::new();
    notifier.watch_session(&host, &host.project().key, host.recovery_nontrivial());
    let mut kinds = Vec::new();
    while let Ok(work) = rx.try_recv() {
        if let crate::notify::NotifyWork::Deliver(notice) = work {
            kinds.push(notice.kind);
        }
    }
    assert!(
        kinds
            .iter()
            .any(|kind| matches!(kind, crate::protocol::NoticeKind::Recovered)),
        "the crash side keeps its notification: {kinds:?}"
    );
    let (_snapshot, mut attach) =
        crate::app_server::handlers::sessions::subscribe(&host, false, false)
            .expect("the first local attach succeeds");
    let text = recv_notice(&mut attach.receiver)
        .expect("the maintenance side reaches the first local frontend");
    assert!(text.contains("上下文压缩维护"), "{text}");
    drop(host);
    let _ = std::fs::remove_dir_all(&fixture.root);
}

/// N4: the wire `session/recovered` shape no longer carries the
/// compaction failure — it never reached any client through that
/// field. The internal diagnostic keeps it (events.jsonl), the user
/// hint rides the host/notice channel instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t27i_wire_recovered_event_drops_the_compaction_field() {
    let mut fixture = crate::host::test_host_fixture();
    let mut recovery = crate::session::SessionRecovery::default();
    recovery.compaction_error = Some("the internal diagnostic detail".into());
    // The real conversion chain: published host event, receiver,
    // wire::notification. Only the input recovery is fabricated. The
    // receiver must predate the publish — broadcast never replays — so
    // it is the fixture's own subscription.
    fixture
        .host
        .hub()
        .publish(crate::host::HostEvent::Recovered(recovery));
    let mut converted = None;
    while let Ok(sequenced) = fixture.subscription.receiver.try_recv() {
        if matches!(
            sequenced.event.as_ref(),
            crate::host::HostEvent::Recovered(_)
        ) {
            converted = crate::app_server::wire::notification(
                fixture.host.session_id(),
                &uuid::Uuid::new_v4(),
                fixture.host.run_id(),
                &sequenced,
            );
        }
    }
    let notification = converted.expect("the recovered event converts");
    let wire_json = serde_json::to_value(&notification).unwrap();
    assert!(
        wire_json["payload"]["recovery"].is_object(),
        "the wire event really carries the recovery payload: {wire_json}"
    );
    assert!(
        wire_json["payload"]["recovery"]
            .get("compactionError")
            .is_none(),
        "the wire recovery shape carries no compactionError: {wire_json}"
    );
    assert_eq!(wire_json["kind"], json!("session/recovered"));
    // The persistent record keeps the full detail: events.jsonl still
    // records compactionError verbatim (t23 locks this in place).
    drop(fixture);
}
