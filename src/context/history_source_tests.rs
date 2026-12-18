//! Stage 4 pure-function evidence: the in-memory history projection is
//! byte-identical to the file projection (H9), and a save whose commit
//! already published the candidate is adopted in memory without any
//! re-read — by the typed `published` flag, never by hashes or error
//! text (C1, C2). Single-threaded, one-shot assertions; nothing waits.

use super::transaction::RangeSpec;
use super::{CanonicalBlock, ContextMessage, ContextRole, MessageId, Origin};
use crate::host::{HistoryRow, project_history};
use serde_json::json;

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
    msg(Origin::ModelOutput, ContextRole::Assistant, blocks)
}

fn tool_use(name: &str, call_id: &str, input: serde_json::Value) -> CanonicalBlock {
    CanonicalBlock::ToolUse {
        name: name.into(),
        call_id: call_id.into(),
        input,
    }
}

fn tool_result_with(
    call_id: &str,
    content: serde_json::Value,
    is_error: Option<bool>,
) -> ContextMessage {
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

fn spec(start: &str, end: &str) -> RangeSpec {
    RangeSpec {
        start_ref: start.into(),
        end_ref: end.into(),
        topic: "压缩主题".into(),
        state: vec!["事实一".into()],
        decisions: vec![],
        constraints: vec![],
        refs: vec![],
    }
}

fn temp_root() -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!("ruagent-ut-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// H9: for one runtime carrying user input, a call/result pair split
/// across pages, an over-4000-character string result, a JSON object
/// result and a really committed compression block, every memory page
/// equals the file page, and the paging boundaries hold. Memory
/// projection is a borrow of the loaded state; the file projection pays
/// a full load per check.
#[test]
fn memory_pages_equal_file_pages() {
    let root = temp_root();
    let path = root.join("context.json");
    let mut runtime = crate::context::ContextRuntime::open(&path).unwrap();

    // Turn one: user, assistant call c-read, string result > 4000 chars.
    runtime
        .append_and_persist(&[user_input("第一轮输入")])
        .unwrap();
    runtime
        .append_and_persist(&[assistant(vec![tool_use(
            "file_read",
            "c-read",
            json!({"path": "a"}),
        )])])
        .unwrap();
    runtime
        .append_and_persist(&[tool_result_with("c-read", json!("x".repeat(4200)), None)])
        .unwrap();
    // Turn two: user, assistant call c-json, object result, split so the
    // pair lands on different pages at limit 2.
    runtime
        .append_and_persist(&[user_input("第二轮输入")])
        .unwrap();
    runtime
        .append_and_persist(&[assistant(vec![tool_use(
            "list_files",
            "c-json",
            json!({"path": "."}),
        )])])
        .unwrap();
    runtime
        .append_and_persist(&[tool_result_with(
            "c-json",
            json!({"files": ["a", "b"]}),
            None,
        )])
        .unwrap();
    // Turn three: user, closing assistant text.
    runtime
        .append_and_persist(&[user_input("第三轮输入")])
        .unwrap();
    runtime
        .append_and_persist(&[assistant(vec![CanonicalBlock::Text {
            text: "回答".into(),
        }])])
        .unwrap();

    // A real committed compression block over the first exchange
    // (messages 1-3: input, call, result).
    let refs = {
        let state = runtime.loaded_state();
        state
            .messages()
            .iter()
            .map(|m| state.message_ref_for(&m.id).unwrap())
            .collect::<Vec<_>>()
    };
    runtime
        .compress_ranges(&[spec(&refs[0], &refs[2])])
        .expect("the first exchange compresses");

    let file = super::ContextState::load(&path).unwrap();
    let total = runtime.loaded_state().messages().len() as u64;
    for limit in [2usize, 3] {
        let mut before = None;
        loop {
            let memory_page = project_history(runtime.loaded_state(), before, limit);
            let file_page = project_history(&file, before, limit);
            assert_eq!(
                memory_page, file_page,
                "memory and file pages diverge at before={before:?} limit={limit}"
            );
            // Rows of updating pages: a call that has its result carries
            // it on the same row.
            for row in &memory_page.rows {
                if let HistoryRow::ToolCall {
                    result: Some(result),
                    ..
                } = row
                {
                    assert!(result.message_id > 0);
                }
            }
            // No orphan tool-result rows: every "tool result without
            // call" label would violate the pairing rule.
            for row in &memory_page.rows {
                if let HistoryRow::Other { label, .. } = row {
                    assert!(
                        !label.starts_with("tool result without call"),
                        "orphan result row: {label}"
                    );
                }
            }
            // A CompressionPoint sits directly before the first message
            // its block covers.
            for (index, row) in memory_page.rows.iter().enumerate() {
                if let HistoryRow::CompressionPoint { block_id, .. } = row {
                    let block = file
                        .compression_blocks()
                        .iter()
                        .find(|block| &block.id == block_id)
                        .expect("the block exists");
                    let first = block.message_ids.first().expect("coverage is nonempty");
                    assert!(
                        memory_page.rows[index + 1..]
                            .iter()
                            .any(|next| matches!(next,
                                HistoryRow::User { message_id, .. }
                                | HistoryRow::AssistantText { message_id, .. }
                                | HistoryRow::ToolCall { message_id, .. }
                                | HistoryRow::Thinking { message_id, .. }
                                | HistoryRow::HiddenReasoning { message_id }
                                | HistoryRow::RuntimeContinuation { message_id, .. }
                                | HistoryRow::Summary { message_id, .. }
                                | HistoryRow::Other { message_id, .. }
                                if *message_id == first.value())),
                        "no row of the first covered message after the compression point"
                    );
                }
            }
            if memory_page.rows.is_empty() || !memory_page.has_more_before {
                break;
            }
            before = memory_page.first_message_id;
        }
    }
    // §2.5 boundaries: before=1 is the empty page; a before beyond the
    // maximum id equals the newest page.
    let empty = project_history(runtime.loaded_state(), Some(1), 3);
    assert!(empty.rows.is_empty() && !empty.has_more_before);
    assert_eq!(empty.first_message_id, None);
    assert_eq!(empty.last_message_id, None);
    let newest = project_history(runtime.loaded_state(), None, 3);
    let beyond = project_history(runtime.loaded_state(), Some(total + 1000), 3);
    assert_eq!(newest.rows, beyond.rows);
    assert_eq!(newest.first_message_id, beyond.first_message_id);
    assert_eq!(newest.last_message_id, beyond.last_message_id);
    assert_eq!(newest.last_message_id, Some(total));
    assert!(newest.has_more_before, "more pages exist before the newest");

    let _ = std::fs::remove_dir_all(&root);
}

/// Counted observation of context.json reads through the test hook.
struct ReadCounter {
    count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    _guard: crate::testing::read_hook::ReadHookGuard,
}

fn count_reads(path: &std::path::Path) -> ReadCounter {
    let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let capture = count.clone();
    let guard = crate::testing::read_hook::install(path, move || {
        capture.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    });
    ReadCounter {
        count,
        _guard: guard,
    }
}

fn reads(counter: &ReadCounter) -> usize {
    counter.count.load(std::sync::atomic::Ordering::SeqCst)
}

/// The committed-with-secondary-error outcome of the journal: the commit
/// itself is durable, a secondary step (here the directory sync of the
/// legacy cleanup) failed, so the candidate is adopted in memory, the
/// disk already carries it, nothing is re-read, and the error is still
/// reported. The next unarmed save succeeds.
#[test]
fn published_commit_failure_adopts_candidate_without_reloading() {
    let root = temp_root();
    let path = root.join("context.json");
    // Start as a legacy session so the first save migrates; failing the
    // cleanup dirsync of that migration is exactly a Committed outcome
    // with a secondary error.
    let mut legacy = super::ContextState::new();
    legacy
        .append_canonical_records(&[user_input("已有一条")])
        .unwrap();
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&legacy.export_value().unwrap()).unwrap(),
    )
    .unwrap();
    let mut runtime = crate::context::ContextRuntime::open(&path).unwrap();

    crate::context::journal::arm_journal_fault(
        &root,
        crate::context::journal::JournalFault::DirSyncFail,
    );
    let journal = path.with_extension("journal");
    let counter = count_reads(&journal);
    let error = runtime
        .append_and_persist(&[user_input("发布但失败")])
        .expect_err("the injected sync failure is reported");
    assert!(
        error
            .to_string()
            .contains("injected directory sync failure"),
        "{error}"
    );
    assert_eq!(
        reads(&counter),
        0,
        "a published commit must not re-read the file"
    );
    // The candidate is live in memory: the appended message is there,
    // the memory projection equals the file projection, and the source
    // token is already the committed revision's.
    let state = runtime.loaded_state();
    assert!(
        state
            .messages()
            .iter()
            .flat_map(|m| &m.blocks)
            .any(|block| matches!(block, CanonicalBlock::Text { text } if text == "发布但失败")),
        "the published message is missing from memory"
    );
    let file = super::ContextState::load(&path).unwrap();
    assert_eq!(
        runtime.source_wire(),
        file.source_wire(),
        "the loaded token must already be the committed revision's"
    );
    for limit in [2usize, 100] {
        assert_eq!(
            project_history(runtime.loaded_state(), None, limit),
            project_history(&file, None, limit),
            "memory and file diverge after a published commit failure"
        );
    }
    drop(counter);
    // The next save is unarmed and succeeds — the runtime kept going.
    runtime.append_and_persist(&[user_input("下一条")]).unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

/// The NotCommitted outcome: the frame write itself failed before the
/// commit could exist. Memory, token and file are all unchanged, nothing
/// is re-read, and the next save succeeds — the write was never
/// partially effective, which the journal guarantees because an
/// incomplete tail is never a commit.
#[test]
fn unpublished_failure_on_marker_path_changes_nothing() {
    let root = temp_root();
    let path = root.join("context.json");
    let mut runtime = crate::context::ContextRuntime::open(&path).unwrap();
    runtime.append_and_persist(&[user_input("已有")]).unwrap();

    let token_before = runtime.source_wire();
    let messages_before = runtime.loaded_state().messages().len();
    let journal = path.with_extension("journal");
    let bytes_before = std::fs::read(&journal).unwrap();

    crate::context::journal::arm_journal_fault(
        &root,
        crate::context::journal::JournalFault::WriteFail { after_bytes: 0 },
    );
    let counter = count_reads(&journal);
    let error = runtime
        .append_and_persist(&[user_input("不该发布")])
        .expect_err("the injected write failure is reported");
    assert!(
        error.to_string().contains("injected write failure"),
        "{error}"
    );
    assert_eq!(reads(&counter), 0, "nothing may be re-read");
    assert_eq!(
        runtime.source_wire(),
        token_before,
        "the token must not move"
    );
    assert_eq!(
        runtime.loaded_state().messages().len(),
        messages_before,
        "memory must not adopt an unpublished candidate"
    );
    assert_eq!(
        std::fs::read(&journal).unwrap(),
        bytes_before,
        "the file must be untouched"
    );
    drop(counter);
    runtime.append_and_persist(&[user_input("恢复后")]).unwrap();
    assert_eq!(runtime.loaded_state().messages().len(), messages_before + 1);
    let _ = std::fs::remove_dir_all(&root);
}
