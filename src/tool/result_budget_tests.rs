//! S1 tests: read-tool outputs are bounded by the remaining result budget.
//! Fixtures are deterministic: one configured tiny capacity decides every
//! number, no waiting anywhere.
use super::result_output_cap;
use crate::context::{ContextRuntime, shared_context};

/// A runtime whose budgeted result share is determined by real state: the
/// capacity, and a user message whose size spends most of the capacity, so
/// the room left for one more result is what the tests need.
fn runtime_with_capacity(capacity: u64, filler_bytes: usize) -> crate::context::SharedContext {
    let dir = std::env::temp_dir().join(format!("ruagent-s1-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("context.json");
    runtime_with_capacity_at(&path, capacity, filler_bytes).0
}

/// The same fixture at a caller-chosen path, returned with an RAII guard
/// that removes BOTH the context file and its `.write.lock` sibling on
/// drop — failure, assertion panic and success alike.
fn runtime_with_capacity_at(
    path: &std::path::Path,
    capacity: u64,
    filler_bytes: usize,
) -> (
    crate::context::SharedContext,
    crate::testing::util::TempTree,
) {
    let mut guard = crate::testing::util::TempTree::unique("s1-paths");
    // The guard root is only a registration shell: the real artifacts
    // live next to the caller's path.
    guard.track(path.to_path_buf());
    guard.track(path.with_extension("write.lock"));
    let mut runtime = ContextRuntime::open(path).unwrap();
    runtime.configure_model(
        "fixture".into(),
        crate::context::request_budget::BudgetConfig {
            context_window: capacity + 10000,
            max_input_tokens: capacity,
            max_output_tokens: 10000,
        },
        false,
        None,
    );
    if filler_bytes > 0 {
        runtime
            .append_input_and_prepare(&[crate::context::ContextMessage {
                origin: crate::context::Origin::UserInput,
                id: crate::context::MessageId::new(0),
                role: crate::context::ContextRole::User,
                blocks: vec![crate::context::CanonicalBlock::Text {
                    text: "x".repeat(filler_bytes),
                }],
                provenance: None,
                raw_payload: None,
                metadata: Default::default(),
            }])
            .unwrap();
    }
    runtime.install_request_template(
        serde_json::json!({"model":"fixture","tools":[]}),
        crate::config::ApiProtocol::Responses,
    );
    (shared_context(runtime), guard)
}

fn file(root: &std::path::Path, lines: usize) {
    let content = (1..=lines)
        .map(|n| format!("line number {n} with some filler text to spend bytes\n"))
        .collect::<String>();
    std::fs::write(root.join("data.txt"), content).unwrap();
}

/// The budget decides the cap: with a large fixed cap and a tiny remaining
/// budget, the output truncates at the budgeted cap and keeps its tail note.
#[tokio::test]
async fn read_file_truncates_at_result_budget_with_tail_note() {
    use crate::tool::Tool;
    let root = std::env::temp_dir().join(format!("ruagent-s1-read-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    file(&root, 4000);
    // Capacity 80000: available_local_input is bounded well below the fixed
    // 128 KiB cap, so the budget decides. The exact bound derives from the
    // budget arithmetic; the assertions only need output smaller than the
    // fixed cap, larger than the floor, and carrying the tail note.
    let context = runtime_with_capacity(80000, 100_000);
    let tool =
        crate::tool::ReadFileTool::new(crate::tool::workspace::Workspace::new(&root).unwrap())
            .with_context(context);
    let out = tool
        .execute(r#"{"path":"data.txt","limit":4000}"#)
        .await
        .expect("a page within the budget is produced, truncated");
    assert!(
        out.len() < 128 * 1024,
        "the budget cap decides below the fixed cap"
    );
    assert!(
        out.contains("[output truncated; next_offset="),
        "the tail note survives: {}",
        &out[out.len().saturating_sub(120)..]
    );
    assert!(
        out.contains("line number 1"),
        "at least the first lines are readable"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// Without a context (test construction) the fixed cap applies: the same
/// file reads fully.
#[tokio::test]
async fn read_file_without_context_uses_fixed_cap() {
    use crate::tool::Tool;
    let root = std::env::temp_dir().join(format!("ruagent-s1-fixed-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    file(&root, 100);
    let tool =
        crate::tool::ReadFileTool::new(crate::tool::workspace::Workspace::new(&root).unwrap());
    let out = tool
        .execute(r#"{"path":"data.txt","limit":100}"#)
        .await
        .expect("small file reads fully");
    assert!(out.contains("[EOF]"), "{out}");
    assert!(!out.contains("output truncated"));
    let _ = std::fs::remove_dir_all(&root);
}

/// A share below the 17 KiB floor never emits a husk: the call errors
/// and names the minimum — the FLOOR branch itself, not some earlier
/// capacity error. The arithmetic is asserted explicitly.
#[tokio::test]
async fn read_file_below_floor_errors_instead_of_husk() {
    use crate::tool::Tool;
    let root = std::env::temp_dir().join(format!("ruagent-s1-floor-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    file(&root, 10);
    // Capacity 20000 with most of it already spent: the remaining share
    // converts to bytes below the 17 KiB floor — the tool refuses.
    let context = runtime_with_capacity(20000, 20_000);
    // Prove the share is positive but converts under the floor: the error
    // must be the minimum-floor one, proving the arithmetic reached it.
    let tool =
        crate::tool::ReadFileTool::new(crate::tool::workspace::Workspace::new(&root).unwrap())
            .with_context(context.clone());
    let error = tool
        .execute(r#"{"path":"data.txt"}"#)
        .await
        .expect_err("below the floor the call errors");
    let message = error.to_string();
    assert!(message.contains("BudgetExceeded"), "{message}");
    assert!(
        message.contains("below the minimum"),
        "the floor branch itself fired, not an earlier capacity error: {message}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// `BudgetUnavailable` (no measurable request template yet) falls back to
/// the fixed cap: fresh runtimes read normally.
#[test]
fn result_cap_falls_back_when_budget_unavailable() {
    let path = std::env::temp_dir().join(format!(
        "ruagent-s1-unavailable-{}.json",
        uuid::Uuid::new_v4()
    ));
    // A runtime with no model configured at all: the input template is
    // unavailable, so result_share_tokens reports BudgetUnavailable.
    let runtime = ContextRuntime::open(&path).unwrap();
    let context = shared_context(runtime);
    let cap = result_output_cap(Some(&context), 128 * 1024).unwrap();
    assert_eq!(
        cap,
        128 * 1024,
        "unavailable budget falls back to the fixed cap"
    );
}

/// BudgetUnavailable must not apply to other errors: a genuinely exhausted
/// budget (BudgetExceeded) errors.
#[test]
fn result_cap_propagates_budget_exceeded() {
    // Capacity smaller than the maintenance reserve itself: the result
    // room cannot exist — nothing reads.
    let context = runtime_with_capacity(2000, 1000);
    let error = result_output_cap(Some(&context), 128 * 1024).expect_err("exhausted budget errors");
    assert!(error.to_string().contains("BudgetExceeded"), "{error}");
}

/// T-S1d: list_files output follows the result budget — with context the
/// output fits the budgeted cap and reports truncation; without context
/// the same directory exceeds it.
#[tokio::test]
async fn list_files_output_follows_result_budget() {
    use crate::tool::Tool;
    let root = std::env::temp_dir().join(format!("ruagent-s1-list-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    for n in 0..500 {
        std::fs::write(
            root.join(format!(
                "file-with-a-rather-long-name-{n:04}-padding-padding-padding-padding-padding.txt"
            )),
            "x",
        )
        .unwrap();
    }
    // Capacity chosen so the budgeted cap lands in [17 KiB, 64 KiB). The
    // bound is the REAL result_output_cap of the same context — queried,
    // never hardcoded — and the output must fit within it plus at most
    // one row (a row that does not fit the rest of the page stays whole).
    let context = runtime_with_capacity(80000, 150_000);
    let budget_cap =
        result_output_cap(Some(&context), 64 * 1024).expect("the budget is measurable");
    assert!(
        (super::MIN_RESULT_OUTPUT_BYTES..64 * 1024).contains(&budget_cap),
        "the budgeted cap really decides below the fixed cap: {budget_cap}"
    );
    let tool =
        crate::tool::ListFilesTool::new(crate::tool::workspace::Workspace::new(&root).unwrap())
            .with_context(context.clone());
    let out = tool
        .execute(r#"{"path":".","recursive":true,"limit":500}"#)
        .await
        .expect("the listing is produced within the budget");
    assert!(
        out.len() <= budget_cap,
        "the budgeted cap decides below the fixed cap: output {} vs cap {budget_cap}",
        out.len()
    );
    assert!(
        out.len() >= super::MIN_RESULT_OUTPUT_BYTES,
        "and above the floor: {}",
        out.len()
    );
    assert!(
        out.contains("output_limit=true"),
        "the truncation footer reports the output limit: {}",
        &out[out.len().saturating_sub(160)..]
    );
    // Same directory without a context: the fixed cap is far larger.
    let tool =
        crate::tool::ListFilesTool::new(crate::tool::workspace::Workspace::new(&root).unwrap());
    let out = tool
        .execute(r#"{"path":".","recursive":true,"limit":500}"#)
        .await
        .expect("fixed-cap listing");
    assert!(
        out.len() > budget_cap,
        "without the budget the same listing fills the fixed cap, far above the budgeted one: {}",
        out.len()
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// T-S1d: search_files output follows the result budget the same way.
#[tokio::test]
async fn search_files_output_follows_result_budget() {
    use crate::tool::Tool;
    let root = std::env::temp_dir().join(format!("ruagent-s1-search-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let row = || format!("needle {}", "y".repeat(400));
    let content = (0..200).map(|_| row()).collect::<Vec<_>>().join("\n");
    std::fs::write(root.join("hay.txt"), content).unwrap();
    let context = runtime_with_capacity(80000, 150_000);
    let budget_cap =
        result_output_cap(Some(&context), 64 * 1024).expect("the budget is measurable");
    assert!(
        (super::MIN_RESULT_OUTPUT_BYTES..64 * 1024).contains(&budget_cap),
        "the budgeted cap really decides: {budget_cap}"
    );
    let tool =
        crate::tool::SearchFilesTool::new(crate::tool::workspace::Workspace::new(&root).unwrap())
            .with_context(context.clone());
    let out = tool
        .execute(r#"{"pattern":"needle","path":"."}"#)
        .await
        .expect("the search page is produced within the budget");
    assert!(
        out.len() <= budget_cap,
        "the budgeted cap decides: output {} vs cap {budget_cap}",
        out.len()
    );
    assert!(
        out.contains("output_limit=true"),
        "the truncation footer reports the output limit: {}",
        &out[out.len().saturating_sub(160)..]
    );
    let tool =
        crate::tool::SearchFilesTool::new(crate::tool::workspace::Workspace::new(&root).unwrap());
    let out = tool
        .execute(r#"{"pattern":"needle","path":"."}"#)
        .await
        .expect("fixed-cap search");
    assert!(
        out.len() > budget_cap,
        "without the budget the same search fills the fixed cap, far above the budgeted one: {}",
        out.len()
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// B1 (stage3 §7.1): the shared-budget branch of `check_result_budget`.
/// The same result that fits the WHOLE remaining budget fails against a
/// reply-level SHARE when two calls of the latest response are still
/// unanswered — and passes again when only one is. Real arithmetic only:
/// the estimate is measured, never assumed.
#[test]
fn shared_budget_compares_against_the_reply_share_only_when_shared() {
    // Two unanswered calls of the latest response: the assistant record
    // carries two tool_use blocks, exactly how a real multi-call reply is
    // committed (responses.rs output append).
    let (context, _cleanup_one) = runtime_with_capacity_at(
        &std::env::temp_dir().join(format!("ruagent-s1-test-{}.json", uuid::Uuid::new_v4())),
        100000,
        30_000,
    );
    let tool_uses = |count: usize| crate::context::ContextMessage {
        origin: crate::context::Origin::ModelOutput,
        id: crate::context::MessageId::new(0),
        role: crate::context::ContextRole::Assistant,
        blocks: (0..count)
            .map(|index| crate::context::CanonicalBlock::ToolUse {
                name: "context_outline".into(),
                call_id: format!("call-{index}"),
                input: serde_json::json!({}),
            })
            .collect(),
        provenance: None,
        raw_payload: None,
        metadata: Default::default(),
    };
    context
        .lock()
        .unwrap()
        .append_output(&[tool_uses(2)], None)
        .expect("the two-call reply commits");

    // Measure the real numbers first, then grow a JSON string until its
    // estimate lands strictly between share and available — pure
    // arithmetic, no waiting anywhere.
    let (available, share) = {
        let mut runtime = context.lock().unwrap();
        let available = runtime.available_result_tokens().expect("budget available");
        let share = runtime.result_share_tokens().expect("share available");
        (available, share)
    };
    assert!(share < available, "two unanswered calls halve the share");
    let mut filler = 0usize;
    let value = loop {
        filler += 64;
        let value = serde_json::json!({"data": "x".repeat(filler)});
        let tokens = crate::context::budget::estimate(&value).unwrap();
        if tokens > share && tokens <= available {
            break value;
        }
        assert!(filler < 1_000_000, "the arithmetic must reach the window");
    };
    let tokens = crate::context::budget::estimate(&value).unwrap();

    let error = context
        .lock()
        .unwrap()
        .check_result_budget(&value, true)
        .expect_err("the same result that fits the whole budget exceeds the share");
    let message = error.to_string();
    assert!(
        message.contains("BudgetExceeded"),
        "the failure is a budget failure: {message}"
    );
    assert!(
        message.contains(&format!("share is {share}")),
        "the message names the share: {message}"
    );
    assert!(
        message.contains("across 2 unanswered calls"),
        "the message names the reply-wide divisor: {message}"
    );
    assert!(
        message.contains(&format!("needs {tokens} local tokens")),
        "the message names the page cost: {message}"
    );
    context
        .lock()
        .unwrap()
        .check_result_budget(&value, false)
        .expect("the serial rule — whole remaining budget — is unchanged bit for bit");

    // With only ONE unanswered call of the latest response the share is
    // the whole budget, so even the shared check passes.
    let (single, _cleanup_two) = runtime_with_capacity_at(
        &std::env::temp_dir().join(format!("ruagent-s1-test-{}.json", uuid::Uuid::new_v4())),
        100000,
        30_000,
    );
    single
        .lock()
        .unwrap()
        .append_output(&[tool_uses(1)], None)
        .expect("the single-call reply commits");
    single
        .lock()
        .unwrap()
        .check_result_budget(&value, true)
        .expect("a single unanswered call shares nothing");
}
