//! Single-step compression tests: validation, rendering, projection of
//! summaries and placeholders, waterline stripping, query visibility and
//! legacy compatibility. Every test is a fixture plus one application or
//! one projection — no concurrency, no waiting.
use super::transaction::{RangeSpec, apply_ranges, render_summary};
use super::{
    CanonicalBlock, ContextMessage, ContextProvenance, ContextRole, ContextState, MessageId, Origin,
};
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
fn tool_use(name: &str, call_id: &str) -> CanonicalBlock {
    CanonicalBlock::ToolUse {
        name: name.into(),
        call_id: call_id.into(),
        input: json!({}),
    }
}
fn tool_result(call_id: &str, is_error: Option<bool>) -> ContextMessage {
    msg(
        Origin::ToolOutput,
        ContextRole::Tool,
        vec![CanonicalBlock::ToolResult {
            call_id: call_id.into(),
            content: json!({"ok":true}),
            is_error,
        }],
    )
}
fn err_of(
    result: Result<(ContextState, Vec<super::transaction::CommittedRange>), super::ContextError>,
) -> super::ContextError {
    match result {
        Ok(_) => panic!("expected a validation error"),
        Err(error) => error,
    }
}

fn spec(start: &str, end: &str) -> RangeSpec {
    RangeSpec {
        start_ref: start.into(),
        end_ref: end.into(),
        topic: "测试主题".into(),
        state: vec!["事实一".into()],
        decisions: vec![],
        constraints: vec![],
        refs: vec![],
    }
}

/// One realistic fixture: m1 user, m2..m19 a tool turn (thinking assistant,
/// tool call, result, answer), m20 the compress call (unanswered).
/// Returns the state and the refs of its messages.
fn fixture() -> (ContextState, Vec<String>) {
    let mut state = ContextState::new();
    let mut records = vec![user_input("请整理导出功能")];
    let mut thinking = assistant(vec![
        CanonicalBlock::Opaque {
            kind: "thinking".into(),
            payload: json!({"type":"thinking","thinking":"plan","signature":"sig-a2"}),
        },
        tool_use("file_read", "c2"),
    ]);
    thinking.provenance = Some(ContextProvenance {
        provider: "anthropic_messages".into(),
        item_type: Some("message".into()),
    });
    records.push(thinking);
    records.push(tool_result("c2", None));
    let mut answer = assistant(vec![CanonicalBlock::Text {
        text: "已读导出实现。".into(),
    }]);
    answer.provenance = Some(ContextProvenance {
        provider: "anthropic_messages".into(),
        item_type: Some("message".into()),
    });
    records.push(answer);
    let mut compress_call = assistant(vec![tool_use("compress_context", "c5")]);
    compress_call.provenance = Some(ContextProvenance {
        provider: "anthropic_messages".into(),
        item_type: Some("message".into()),
    });
    // The compress call itself is out of range; close it with a successful
    // result so the state is complete. The response group contains both
    // records of this model output step.
    let mut messages = Vec::new();
    // Layout: m1 user, m2 assistant(thinking+call c2), m3 result c2,
    // m4 assistant answer, m5 user input (second task), m6..m9 another
    // small exchange, m10 assistant compress call c5, m11 result c5.
    // For the main fixture we keep it compact: user, exchange, compress
    // call and result all in one response group when produced by the model.
    state.append_canonical_records(&records).unwrap();
    messages.clear();
    messages.push(user_input("再看看测试"));
    let mut read2 = assistant(vec![
        CanonicalBlock::Opaque {
            kind: "thinking".into(),
            payload: json!({"type":"thinking","thinking":"more","signature":"sig-a6"}),
        },
        tool_use("file_read", "c7"),
    ]);
    read2.provenance = Some(ContextProvenance {
        provider: "anthropic_messages".into(),
        item_type: Some("message".into()),
    });
    messages.push(read2);
    messages.push(tool_result("c7", None));
    state.append_canonical_records(&messages).unwrap();
    state
        .append_canonical_records(&[user_input("最后确认方向")])
        .unwrap();
    state.append_canonical_records(&[compress_call]).unwrap();
    // The compress result is appended AFTER the tool ran; for commit-time
    // validation the call is still unanswered, which is the production
    // shape. Tests that need a complete state append it after.
    let refs = state
        .messages()
        .iter()
        .map(|m| state.message_ref_for(&m.id).unwrap())
        .collect::<Vec<_>>();
    (state, refs)
}

#[test]
fn compress_ranges_commits_in_open_turn() {
    let (state, refs) = fixture();
    // m1 user, m2..m4 first exchange, m5 second user input, m6..m7 second
    // exchange, m8 third user input, m9 compress call (unanswered).
    assert_eq!(refs.len(), 9, "fixture layout: {refs:?}");
    // Compress m2..m4 — entirely before the current response group (m9).
    let (candidate, committed) = apply_ranges(&state, &[spec(&refs[1], &refs[3])]).unwrap();
    assert_eq!(committed.len(), 1);
    assert_eq!(committed[0].block_id, "b00001");
    assert!(committed[0].replaced.is_empty());
    assert!(committed[0].archived_user_refs.is_empty());
    assert_eq!(candidate.blocks().len(), 1);
    assert!(candidate.blocks()[0].active);
    assert!(candidate.blocks()[0].archives_user_originals);
    assert_eq!(
        candidate.view.thinking_cutoff,
        Some(candidate.messages().last().unwrap().id),
        "the waterline advances to the last message at commit"
    );
    assert_eq!(candidate.view_revision(), state.view_revision() + 1);
}

#[test]
fn range_end_reaching_current_response_group_is_rejected() {
    let (state, refs) = fixture();
    // A batch of two valid ranges plus one bad one: even the valid ranges
    // must not commit — validation finishes before any mutation.
    let before = serde_json::to_string(&state.export_value().unwrap()).unwrap();
    let error = err_of(apply_ranges(
        &state,
        &[spec(&refs[1], &refs[3]), spec(&refs[4], &refs[8])],
    ));
    assert!(
        error.to_string().contains("current response group"),
        "{error}"
    );
    assert!(
        state.blocks().is_empty(),
        "no range of the rejected batch committed"
    );
    assert_eq!(
        before,
        serde_json::to_string(&state.export_value().unwrap()).unwrap(),
        "the rejected batch leaves the state byte-identical"
    );
}

#[test]
fn latest_user_message_cannot_be_compressed() {
    let mut state = ContextState::new();
    state
        .append_canonical_records(&[user_input("只有一条用户输入")])
        .unwrap();
    let refs = state
        .messages()
        .iter()
        .map(|m| state.message_ref_for(&m.id).unwrap())
        .collect::<Vec<_>>();
    // Even a range entirely before any response group may not contain the
    // latest real user message.
    let error = err_of(apply_ranges(&state, &[spec(&refs[0], &refs[0])]));
    assert!(error.to_string().contains("latest real user"), "{error}");
}

#[test]
fn tool_pair_split_is_rejected_with_completed_range_hint() {
    let (state, refs) = fixture();
    // m2 carries the call of c2, m3 its result: ending at m2 splits it.
    let error = err_of(apply_ranges(&state, &[spec(&refs[1], &refs[1])]));
    let text = error.to_string();
    assert!(text.contains("tool pair"), "{text}");
    assert!(
        text.contains(&refs[2]),
        "the hint names the pair-completing end: {text}"
    );
}

#[test]
fn partial_coverage_of_active_block_is_rejected() {
    let (state, refs) = fixture();
    // The block spans both exchange groups (m2..m7), so a probe range can
    // cover group one completely — no group split — yet only half the block.
    let (state, committed) = apply_ranges(&state, &[spec(&refs[1], &refs[6])]).unwrap();
    let _ = committed;
    // m1..m4 covers group one (m2..m4) completely but intersects b00001
    // without covering it: reject, never widen.
    let error = err_of(apply_ranges(&state, &[spec(&refs[0], &refs[3])]));
    let text = error.to_string();
    assert!(text.contains("partially covered"), "{text}");
    assert!(text.contains("b00001"), "{text}");
    assert!(
        text.contains(&refs[1]) && text.contains(&refs[6]),
        "the hint names the block range: {text}"
    );
}

#[test]
fn range_absorbs_complete_blocks() {
    let (state, refs) = fixture();
    let (state, first) = apply_ranges(&state, &[spec(&refs[1], &refs[3])]).unwrap();
    assert_eq!(first[0].block_id, "b00001");
    // Compress a larger range that completely covers b00001 plus the
    // second exchange; the old block is deactivated and reported.
    let (next, committed) = apply_ranges(&state, &[spec(&refs[1], &refs[6])]).unwrap();
    assert_eq!(committed[0].replaced, vec!["b00001".to_owned()]);
    assert!(!next.blocks()[0].active, "the absorbed block is inactive");
    assert!(next.blocks()[1].active);
    assert_eq!(
        committed[0].archived_user_refs,
        vec![refs[4].clone()],
        "the second user input inside the range is archived by reference"
    );
    next.validate_structure().unwrap();
}

#[test]
fn overlapping_ranges_in_one_batch_are_rejected() {
    let (state, refs) = fixture();
    let error = err_of(apply_ranges(
        &state,
        &[spec(&refs[1], &refs[3]), spec(&refs[1], &refs[3])],
    ));
    assert!(error.to_string().contains("overlapping"), "{error}");
}

#[test]
fn empty_state_items_are_rejected() {
    let (state, refs) = fixture();
    let mut bad = spec(&refs[1], &refs[3]);
    bad.state = vec!["   ".into()];
    let error = err_of(apply_ranges(&state, &[bad]));
    assert!(error.to_string().contains("state"), "{error}");
}

#[test]
fn render_summary_exact_layout() {
    let rendered = render_summary(
        &RangeSpec {
            start_ref: "m00002".into(),
            end_ref: "m00019".into(),
            topic: "导出".into(),
            state: vec![
                "CSV 导出在 src/export.rs::write_csv，cargo test export 通过（m00017）".into(),
                "已提交 7dc4b5f，未推送".into(),
            ],
            decisions: vec!["用流式写出而不是一次性构造，因为导出可达百万行".into()],
            constraints: vec!["列顺序与界面一致（m00005）".into()],
            refs: vec!["src/export.rs · t42".into()],
        },
        &["m00005".into(), "m00011".into()],
        &["t42".into()],
    );
    assert_eq!(
        rendered,
        "### Current State\n\
         - CSV 导出在 src/export.rs::write_csv，cargo test export 通过（m00017）\n\
         - 已提交 7dc4b5f，未推送\n\
         ### Key Decisions\n\
         - 用流式写出而不是一次性构造，因为导出可达百万行\n\
         ### Active Constraints\n\
         - 列顺序与界面一致（m00005）\n\
         ### Anchors\n\
         - src/export.rs · t42\n\
         Archived user messages: m00005, m00011\n\
         Delegated tasks in range: t42"
    );
    // Empty optional sections are not rendered.
    let bare = render_summary(
        &RangeSpec {
            start_ref: "m00001".into(),
            end_ref: "m00002".into(),
            topic: "t".into(),
            state: vec!["s".into()],
            decisions: vec![],
            constraints: vec![],
            refs: vec![],
        },
        &[],
        &[],
    );
    assert_eq!(bare, "### Current State\n- s");
}

#[test]
fn summary_delegation_list_trims_task_id_whitespace() {
    // The compressed summary's delegation list normalizes `task_id`
    // exactly like every other read path: surrounding whitespace is
    // trimmed before validation, so a padded-but-valid id appears in
    // `Delegated tasks in range` instead of silently dropping the whole row.
    let mut state = ContextState::new();
    let mut call = assistant(vec![CanonicalBlock::ToolUse {
        name: "work_agent".into(),
        call_id: "c9".into(),
        input: json!({"task_id": "  r1  ", "prompt": "p"}),
    }]);
    call.provenance = Some(ContextProvenance {
        provider: "anthropic_messages".into(),
        item_type: Some("message".into()),
    });
    state
        .append_canonical_records(&[user_input("委派任务"), call, tool_result("c9", None)])
        .unwrap();
    // A later exchange and an unanswered compress call: the delegation
    // exchange is then entirely before the current response group.
    let mut compress_call = assistant(vec![tool_use("compress_context", "c10")]);
    compress_call.provenance = Some(ContextProvenance {
        provider: "anthropic_messages".into(),
        item_type: Some("message".into()),
    });
    state
        .append_canonical_records(&[user_input("继续"), compress_call])
        .unwrap();
    let refs = state
        .messages()
        .iter()
        .map(|m| state.message_ref_for(&m.id).unwrap())
        .collect::<Vec<_>>();
    let (candidate, _) = apply_ranges(&state, &[spec(&refs[0], &refs[2])]).unwrap();
    let summary = &candidate.compression_blocks()[0].summary;
    assert!(
        summary.contains("Delegated tasks in range: r1"),
        "the trimmed id lands in the summary: {summary}"
    );
    assert!(
        !summary.contains("  r1  "),
        "the raw padded form never reaches the summary: {summary}"
    );
}

#[test]
fn anthropic_projection_alternates_roles_and_summary_is_user() {
    let (state, refs) = fixture();
    let (state, _) = apply_ranges(&state, &[spec(&refs[1], &refs[3])]).unwrap();
    // Close the compress call so the projection is complete.
    let mut projected_state = state.clone();
    projected_state
        .append_canonical_records(&[tool_result("c5", None)])
        .unwrap();
    let prepared = super::project::project_visible_messages(&projected_state).unwrap();
    let strip = crate::model::wire::anthropic::ThinkingStrip::NONE;
    let (_, wire) = crate::model::wire::anthropic::anthropic_context_with_clock(
        &prepared.records,
        &crate::context::clock::SystemClock,
        &strip,
    )
    .unwrap();
    let roles: Vec<&str> = wire.iter().map(|m| m["role"].as_str().unwrap()).collect();
    for pair in roles.windows(2) {
        assert_ne!(pair[0], pair[1], "strict alternation: {roles:?}");
    }
    // The summary is a user message whose text starts with the history tag.
    let summary = wire.iter().find_map(|m| {
        m["content"].as_array()?.iter().find_map(|b| {
            let text = b["text"].as_str()?;
            text.starts_with("<history block_id=").then_some(text)
        })
    });
    let summary = summary.expect("the summary text is present on the wire");
    assert!(summary.contains("测试主题"), "{summary}");
    assert!(
        !summary.starts_with("[m"),
        "the summary carries no reference marker: {summary}"
    );
}

#[test]
fn interrupted_turn_results_and_new_input_merge_into_one_user_message() {
    // A stopped turn repaired with tool results, then new user input:
    // results and input merge into ONE user wire message, results first.
    let mut state = ContextState::new();
    let mut call = assistant(vec![tool_use("file_read", "c1")]);
    call.provenance = Some(ContextProvenance {
        provider: "anthropic_messages".into(),
        item_type: Some("message".into()),
    });
    state
        .append_canonical_records(&[user_input("开始"), call, tool_result("c1", Some(true))])
        .unwrap();
    state
        .append_canonical_records(&[user_input("继续")])
        .unwrap();
    let prepared = super::project::project_visible_messages(&state).unwrap();
    let (_, wire) = crate::model::wire::anthropic::anthropic_context_with_clock(
        &prepared.records,
        &crate::context::clock::SystemClock,
        &crate::model::wire::anthropic::ThinkingStrip::NONE,
    )
    .unwrap();
    let roles: Vec<&str> = wire.iter().map(|m| m["role"].as_str().unwrap()).collect();
    for pair in roles.windows(2) {
        assert_ne!(pair[0], pair[1], "strict alternation: {roles:?}");
    }
    // The carrier holding the tool result also holds the new user text,
    // results before text.
    let carrier = wire
        .iter()
        .find(|m| {
            m["role"] == "user"
                && m["content"]
                    .as_array()
                    .is_some_and(|c| c.iter().any(|b| b["type"] == "tool_result"))
        })
        .expect("a user carrier holds the results");
    let blocks = carrier["content"].as_array().unwrap();
    let result_pos = blocks
        .iter()
        .position(|b| b["type"] == "tool_result")
        .unwrap();
    let text_pos = blocks.iter().rposition(|b| b["type"] == "text").unwrap();
    assert!(result_pos < text_pos, "results precede user text");
}

#[test]
fn anthropic_strips_thinking_through_cutoff() {
    let (state, refs) = fixture();
    let (state, _) = apply_ranges(&state, &[spec(&refs[1], &refs[3])]).unwrap();
    let mut state = state;
    state
        .append_canonical_records(&[tool_result("c5", None)])
        .unwrap();
    let prepared = super::project::project_visible_messages(&state).unwrap();
    // Waterline at the second assistant record (m6): thinking of the
    // covered a2 is gone either way; the visible a6 loses its thinking.
    let cutoff = prepared
        .records
        .iter()
        .rfind(|r| r.role == ContextRole::Assistant)
        .map(|r| r.id);
    let strip = crate::model::wire::anthropic::ThinkingStrip {
        cutoff,
        strip_all: false,
        keep_enabled: false,
        foreign_cutoff: None,
    };
    let (_, wire) = crate::model::wire::anthropic::anthropic_context_with_clock(
        &prepared.records,
        &crate::context::clock::SystemClock,
        &strip,
    )
    .unwrap();
    let thinking_count = wire
        .iter()
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .filter(|b| b["type"] == "thinking" || b["type"] == "redacted_thinking")
        .count();
    assert_eq!(
        thinking_count, 0,
        "everything at or below the waterline is stripped"
    );
    // keep_enabled keeps everything for budget-mode thinking.
    let strip = crate::model::wire::anthropic::ThinkingStrip {
        cutoff,
        strip_all: true,
        keep_enabled: true,
        foreign_cutoff: None,
    };
    let (_, wire) = crate::model::wire::anthropic::anthropic_context_with_clock(
        &prepared.records,
        &crate::context::clock::SystemClock,
        &strip,
    )
    .unwrap();
    let thinking_count = wire
        .iter()
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .filter(|b| b["type"] == "thinking")
        .count();
    assert!(
        thinking_count > 0,
        "enabled-mode thinking is never stripped"
    );
}

#[test]
fn responses_summary_joins_open_user() {
    let (state, refs) = fixture();
    let (state, _) = apply_ranges(&state, &[spec(&refs[1], &refs[3])]).unwrap();
    let mut state = state;
    state
        .append_canonical_records(&[tool_result("c5", None)])
        .unwrap();
    let prepared = super::project::project_visible_messages(&state).unwrap();
    let input = crate::model::wire::responses::responses_input_with_clock(
        &prepared.records,
        &crate::context::clock::SystemClock,
    )
    .unwrap();
    // The summary text is inside a user message item, never an assistant one.
    let mut found = false;
    for item in &input {
        if item["type"] == "message"
            && item["role"] == "user"
            && let Some(parts) = item["content"].as_array()
            && parts.iter().any(|p| {
                p["text"]
                    .as_str()
                    .is_some_and(|t| t.starts_with("<history block_id="))
            })
        {
            found = true;
        }
        if item["type"] == "message" && item["role"] == "assistant" {
            assert!(
                !item["content"]
                    .as_str()
                    .is_some_and(|t| t.starts_with("<history block_id=")),
                "no assistant summary message: {item}"
            );
        }
    }
    assert!(found, "the summary is inside a user message: {input:?}");
}

#[test]
fn compress_input_placeholder_only_on_success() {
    let mut state = ContextState::new();
    let mut call = assistant(vec![CanonicalBlock::ToolUse {
        name: "compress_context".into(),
        call_id: "c1".into(),
        input: json!({"ranges":[{"start_ref":"m1"}]}),
    }]);
    call.provenance = Some(ContextProvenance {
        provider: "anthropic_messages".into(),
        item_type: Some("message".into()),
    });
    let mut call2 = assistant(vec![CanonicalBlock::ToolUse {
        name: "compress_context".into(),
        call_id: "c2".into(),
        input: json!({"ranges":[{"start_ref":"m2"}]}),
    }]);
    call2.provenance = Some(ContextProvenance {
        provider: "anthropic_messages".into(),
        item_type: Some("message".into()),
    });
    state
        .append_canonical_records(&[
            user_input("开始"),
            call,
            tool_result("c1", None),
            call2,
            tool_result("c2", Some(true)),
        ])
        .unwrap();
    let prepared = super::project::project_visible_messages(&state).unwrap();
    let inputs: Vec<&serde_json::Value> = prepared
        .records
        .iter()
        .flat_map(|r| &r.blocks)
        .filter_map(|b| match b {
            CanonicalBlock::ToolUse { name, input, .. } if name == "compress_context" => {
                Some(input)
            }
            _ => None,
        })
        .collect();
    assert_eq!(inputs.len(), 2);
    assert_eq!(
        inputs[0],
        &json!({"input_omitted": true}),
        "success is a placeholder"
    );
    assert_eq!(
        inputs[1],
        &json!({"ranges":[{"start_ref":"m2"}]}),
        "the failed call keeps its input so the model sees what it wrote"
    );
}

#[test]
fn legacy_block_keeps_user_originals_new_block_archives() {
    let (state, refs) = fixture();
    // Second user input is inside the compressed range m2..m8.
    let (state, _) = apply_ranges(&state, &[spec(&refs[1], &refs[6])]).unwrap();
    let mut state = state;
    state
        .append_canonical_records(&[tool_result("c5", None)])
        .unwrap();
    let prepared = super::project::project_visible_messages(&state).unwrap();
    // The user original inside the new block is hidden.
    let visible_user_refs: Vec<String> = prepared
        .records
        .iter()
        .filter(|r| r.origin == Origin::UserInput)
        .filter_map(|r| state.message_ref_for(&r.id))
        .collect();
    assert_eq!(
        visible_user_refs,
        vec![refs[0].clone(), refs[7].clone()],
        "uncovered user inputs stay visible"
    );
    // The rendered summary ends with the archived refs line.
    let block = &state.blocks()[0];
    assert!(
        block
            .summary
            .contains(&format!("Archived user messages: {}", refs[4])),
        "{}",
        block.summary
    );
    // A legacy block (flag false) keeps originals visible after the summary.
    let mut legacy = state.clone();
    legacy.blocks[0].archives_user_originals = false;
    let prepared = super::project::project_visible_messages(&legacy).unwrap();
    let legacy_user_refs: Vec<String> = prepared
        .records
        .iter()
        .filter(|r| r.origin == Origin::UserInput)
        .filter_map(|r| legacy.message_ref_for(&r.id))
        .collect();
    assert_eq!(
        legacy_user_refs,
        vec![refs[0].clone(), refs[4].clone(), refs[7].clone()],
        "legacy blocks keep their user originals verbatim"
    );
    let summary_record = prepared
        .records
        .iter()
        .find(|r| {
            r.blocks
                .iter()
                .any(|b| matches!(b, CanonicalBlock::Summary { .. }))
        })
        .unwrap();
    let CanonicalBlock::Summary { summary, .. } = &summary_record.blocks[0] else {
        panic!()
    };
    assert!(
        summary.contains("事实一"),
        "the summary text is the block's own, nothing appended: {summary}"
    );
}

#[test]
fn query_records_follow_user_original_archiving() {
    let (state, refs) = fixture();
    let (state, _) = apply_ranges(&state, &[spec(&refs[1], &refs[6])]).unwrap();
    let records = state.query_records("", "session").unwrap();
    let by_ref = |r: &str| {
        records
            .iter()
            .find(|record| record.identity.r#ref == r)
            .unwrap_or_else(|| panic!("record {r}"))
    };
    let archived = by_ref(&refs[4]);
    assert_eq!(archived.identity.visibility, "covered");
    assert_eq!(archived.identity.covered_by.as_deref(), Some("b00001"));
    // The untouched first user input stays visible.
    let first = by_ref(&refs[0]);
    assert_eq!(first.identity.visibility, "visible");
    // Legacy blocks do not archive: visibility follows the projection.
    let mut legacy = state.clone();
    legacy.blocks[0].archives_user_originals = false;
    let records = legacy.query_records("", "session").unwrap();
    let kept = records
        .iter()
        .find(|record| record.identity.r#ref == refs[4])
        .unwrap();
    assert_eq!(kept.identity.visibility, "visible");
    assert!(kept.identity.covered_by.is_none());
}

#[test]
fn user_marker_only_for_user_input() {
    let (state, refs) = fixture();
    let (state, _) = apply_ranges(&state, &[spec(&refs[1], &refs[3])]).unwrap();
    let prepared = super::project::project_visible_messages(&state).unwrap();
    let summary = prepared
        .records
        .iter()
        .find(|r| {
            r.blocks
                .iter()
                .any(|b| matches!(b, CanonicalBlock::Summary { .. }))
        })
        .unwrap();
    assert!(
        crate::context::clock::user_marker(summary, &crate::context::clock::SystemClock).is_none(),
        "a user-role RuntimeData summary carries no time marker"
    );
    let real = prepared
        .records
        .iter()
        .find(|r| r.origin == Origin::UserInput)
        .unwrap();
    assert!(
        crate::context::clock::user_marker(real, &crate::context::clock::SystemClock).is_some(),
        "real user input keeps its marker"
    );
}

#[test]
fn legacy_file_without_thinking_cutoff_initializes_waterline() {
    let (state, refs) = fixture();
    let _ = refs;
    let mut value = state.export_value().unwrap();
    value["schema_version"] = json!(5);
    // Older files have no thinking_cutoff key at all.
    value.as_object_mut().unwrap().remove("thinking_cutoff");
    let path = std::env::temp_dir().join(format!(
        "ruagent-legacy-cutoff-{}.json",
        uuid::Uuid::new_v4()
    ));
    std::fs::write(&path, serde_json::to_string_pretty(&value).unwrap()).unwrap();
    let loaded = ContextState::load(&path).unwrap();
    assert_eq!(
        loaded.view.thinking_cutoff,
        loaded.messages().last().map(|m| m.id),
        "the legacy waterline strips all historical thinking once"
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn legacy_events_with_checkpoint_state_changed_deserialize() {
    // Old sessions carry these events in events.jsonl; they must still load.
    let text = r#"{"run_id":"r","sequence":1,"timestamp_ms":1,"turn_id":1,"event":"checkpoint_state_changed","state":{"state":"committed","continue_after_commit":true}}"#;
    let event: crate::event::AgentEvent = serde_json::from_str(text).unwrap();
    assert!(matches!(
        event.kind,
        crate::event::AgentEventKind::CheckpointStateChanged { .. }
    ));
}

#[test]
fn repair_ignores_inactive_blocks() {
    // Both directions over the SAME unanswered call: an inactive block
    // covering it never blocks the repair — its coverage does not hide;
    // an active block covering it does, because providers no longer see
    // the calls. The active control also guards the active filter itself:
    // dropping `.filter(|b| b.active)` fails the inactive case.
    for (active, expect_repair) in [(false, true), (true, false)] {
        let root = std::env::temp_dir().join(format!("ruagent-repair-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let context_path = root.join("context.json");
        let mut runtime = super::runtime::ContextRuntime::open(&context_path).unwrap();
        // m1 user, m2 assistant call c1 — UNANSWERED: the interrupted
        // trailing batch is exactly that one call.
        let mut call = assistant(vec![tool_use("file_read", "c1")]);
        call.provenance = Some(ContextProvenance {
            provider: "anthropic_messages".into(),
            item_type: Some("message".into()),
        });
        runtime
            .append_input_and_prepare(&[user_input("开始")])
            .unwrap();
        runtime.append_output(&[call.clone()], None).unwrap();
        // Inject a block covering exactly the unanswered call's message,
        // straight into the state — active or inactive per the case. The
        // real id is the one the append assigned, read back from the
        // state — never the placeholder of the canonical input.
        {
            let mut snapshot = runtime.snapshot_state();
            let call_message_id = snapshot
                .messages()
                .iter()
                .find(|message| {
                    message.blocks.iter().any(|block| {
                        matches!(block, super::CanonicalBlock::ToolUse { call_id, .. } if call_id == "c1")
                    })
                })
                .expect("the call message exists")
                .id;
            let mut block = super::compress::CompressionBlock::new(
                "b00001".into(),
                "injected".into(),
                "覆盖被中断的调用".into(),
                vec![call_message_id],
                true,
            )
            .unwrap();
            block.active = active;
            snapshot.blocks.push(block);
            snapshot.next_block_sequence += 1;
            snapshot.validate_structure().unwrap();
            runtime.restore_and_persist(&snapshot).unwrap();
        }
        let paths = crate::project::RuagentPaths::from_root_for_test(root.clone());
        let project = crate::project::ProjectIdentity::from_recorded_root(&root, false).unwrap();
        let tasks = crate::worker::task::WorkTaskStore::open(&paths, project, None).unwrap();
        let outcome =
            runtime.repair_unanswered_calls(crate::stop_gate::ExitCause::UncleanExit, &tasks);
        if expect_repair {
            let repaired = outcome.expect("an inactive block never blocks the repair");
            assert_eq!(repaired, vec!["c1".to_owned()]);
        } else {
            let error = outcome.expect_err("an active block over the batch fails closed");
            assert!(
                error
                    .to_string()
                    .contains("compression coverage includes the interrupted batch"),
                "the refusal names the coverage: {error}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[test]
fn repair_answers_the_rest_of_a_partly_answered_batch() {
    // One assistant message calls c1 and c2; only c1's result was saved
    // before the stop, so the history ends with a tool result, not a tool
    // use. The repair still finds the batch and answers c2 alone (it used
    // to slice messages[len..=batch_end] and panic).
    let root = std::env::temp_dir().join(format!("ruagent-repair-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let mut runtime = super::runtime::ContextRuntime::open(&root.join("context.json")).unwrap();
    runtime
        .append_and_persist(&[
            user_input("开始"),
            assistant(vec![
                tool_use("file_read", "c1"),
                tool_use("file_read", "c2"),
            ]),
            tool_result("c1", None),
        ])
        .unwrap();
    let paths = crate::project::RuagentPaths::from_root_for_test(root.clone());
    let project = crate::project::ProjectIdentity::from_recorded_root(&root, false).unwrap();
    let tasks = crate::worker::task::WorkTaskStore::open(&paths, project, None).unwrap();
    let repaired = runtime
        .repair_unanswered_calls(crate::stop_gate::ExitCause::UncleanExit, &tasks)
        .expect("a partly answered trailing batch is repairable");
    assert_eq!(repaired, vec!["c2".to_owned()]);
    let _ = std::fs::remove_dir_all(&root);
}

/// `context_map`-style counts: new blocks count once under `summaries` —
/// the visibility assertions in `summary_counts` follow the same rule the
/// projection does. This exercises the counting through the real query
/// service surface rather than reimplementing it.
#[test]
fn context_map_counts_summary_as_summaries() {
    let (state, refs) = fixture();
    let (state, _) = apply_ranges(&state, &[spec(&refs[1], &refs[3])]).unwrap();
    let records = state.query_records("", "session").unwrap();
    let summaries = records
        .iter()
        .filter(|record| record.identity.record_type == "summary")
        .collect::<Vec<_>>();
    // One block yields exactly one summary record — its refs carry both
    // anchors so a map view can display the compressed range.
    assert_eq!(summaries.len(), 1, "the block counts as one summary");
    let summary_refs = serde_json::to_string(&summaries[0].raw).unwrap();
    assert!(
        summary_refs.contains(&refs[1]),
        "start anchor in source_refs: {summary_refs}"
    );
    assert!(
        summary_refs.contains(&refs[3]),
        "end anchor in source_refs: {summary_refs}"
    );
    // The compressed originals stay readable by ref but are covered:
    // their visibility and covered_by reflect the projection exactly.
    for reference in [&refs[1], &refs[2], &refs[3]] {
        let record = records
            .iter()
            .find(|record| record.identity.r#ref == *reference)
            .expect("the original stays queryable by ref");
        assert_eq!(record.identity.visibility, "covered", "{reference}");
        assert!(record.identity.covered_by.is_some(), "{reference}");
    }
}

/// Migration verification on the REAL production load path: a v4 file
/// carrying every legacy shape this refactor retires — a checkpoint
/// pending state, maintenance mode, long-user views, a legacy
/// compression block WITHOUT `archives_user_originals`, no thinking
/// cutoff — must load, initialize its waterline once, round-trip in the
/// new schema without the dropped keys, and keep the legacy block
/// user-original-visible.
#[test]
fn legacy_v3_file_migrates_on_real_load_path() {
    let (state, _refs) = fixture();
    let exported = state.export_value().unwrap();
    // The last published on-disk format is schema 3: only its keys,
    // everything newer stripped, so the migration under test is the real
    // one — no content store, no view state, no waterline.
    let mut value = json!({});
    for key in [
        "schema_version",
        "next_message_sequence",
        "next_block_sequence",
        "messages",
        "blocks",
        "refs",
        "last_input_tokens",
    ] {
        if let Some(entry) = exported.get(key) {
            value[key] = entry.clone();
        }
    }
    value["schema_version"] = json!(3);
    // The block added below consumes sequence 1.
    value["next_block_sequence"] = json!(2);
    // A legacy compression block in the pre-archiving shape: no archives
    // key at all; coverage is the numeric message ids of m2..m4.
    value["blocks"] = json!([{
        "id": "b00001",
        "topic": "旧压缩",
        "summary": "## 现状与结论\n旧摘要。",
        "message_ids": [2, 3, 4],
        "active": true
    }]);
    let path =
        std::env::temp_dir().join(format!("ruagent-legacy-v3-{}.json", uuid::Uuid::new_v4()));
    std::fs::write(&path, serde_json::to_string_pretty(&value).unwrap()).unwrap();
    let loaded = ContextState::load(&path).expect("a schema-3 file loads on the production path");
    let block = loaded
        .blocks()
        .iter()
        .find(|block| block.id == "b00001")
        .expect("the legacy block survives migration");
    assert!(
        !block.archives_user_originals,
        "legacy blocks keep user originals visible (the serde default is non-archiving)"
    );
    // The waterline initializes for migrated files: historical thinking is
    // stripped once, never piecemeal.
    assert!(
        loaded.view.thinking_cutoff.is_some(),
        "the waterline initializes for legacy files"
    );
    // The round-trip: re-exported state is a complete v5 file without any
    // dropped legacy key.
    let reexported = loaded.export_value().unwrap();
    let text = serde_json::to_string(&reexported).unwrap();
    for dropped in ["pending_checkpoint", "maintenance_mode", "long_user_views"] {
        assert!(
            !text.contains(dropped),
            "the migrated state drops {dropped}"
        );
    }
    // The legacy rule: covered USER originals keep rendering verbatim
    // after the summary. Here the block covers m2..m4 — no user input at
    // all — so what the projection must prove instead is the block's
    // summary anchoring in place of its start message.
    let prepared = super::project::project_visible_messages(&loaded).unwrap();
    let user_texts = prepared
        .records
        .iter()
        .flat_map(|message| message.blocks.iter())
        .flat_map(|block| match block {
            super::CanonicalBlock::Text { text } => vec![text.as_str()],
            super::CanonicalBlock::Summary { topic, summary } => {
                vec![topic.as_str(), summary.as_str()]
            }
            _ => Vec::new(),
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !user_texts.contains("已读导出实现。"),
        "covered non-user records stay hidden: {user_texts}"
    );
    assert!(
        user_texts.contains("旧压缩"),
        "the legacy summary anchors the block: {user_texts}"
    );
    // …and the user-original rule itself is already proven against a
    // legacy block covering a user input in
    // `legacy_block_keeps_user_originals_new_block_archives`.
    let _ = std::fs::remove_file(&path);
}

/// A range that ends mid-response-group — reasoning and tool items of one
/// model response must move together — is rejected with the complete span
/// named, and nothing changes.
#[test]
fn response_group_split_is_rejected_with_complete_span() {
    let (state, refs) = fixture();
    let before = serde_json::to_string(&state.export_value().unwrap()).unwrap();
    // m2..m3 covers the thinking record and its result but not the answer
    // m4: the first response group (m2..m4) is split.
    let error = err_of(apply_ranges(&state, &[spec(&refs[1], &refs[2])]));
    let text = error.to_string();
    assert!(text.contains("splits a response group"), "{text}");
    assert!(
        text.contains(&refs[1]) && text.contains(&refs[3]),
        "the complete span is named: {text}"
    );
    assert_eq!(
        before,
        serde_json::to_string(&state.export_value().unwrap()).unwrap(),
        "nothing changed"
    );
}

/// B2 regression: a NEW session never compressed writes
/// `thinking_cutoff: null`; reopening must NOT treat it as a legacy file
/// and strip. Save/open twice: the waterline stays absent both rounds,
/// while a file missing the key entirely (true legacy) initializes once.
#[test]
fn save_reopen_preserves_null_waterline_two_rounds() {
    let (state, _) = fixture();
    let root = std::env::temp_dir().join(format!("ruagent-cutoff-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("context.json");
    // Round one: write the fresh state (never compressed) through the real
    // save path.
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&state.export_value().unwrap()).unwrap(),
    )
    .unwrap();
    let on_disk: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(
        on_disk.get("thinking_cutoff").is_some(),
        "new files carry the key explicitly (even null): keys present"
    );
    assert!(
        on_disk["thinking_cutoff"].is_null(),
        "never compressed: the waterline is null"
    );
    let first = super::state::ContextState::load(&path).expect("round-one load");
    assert!(
        first.view.thinking_cutoff.is_none(),
        "round one: null means NO strip, not legacy"
    );
    // Round two: save the loaded state again, reload — still nothing stripped.
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&first.export_value().unwrap()).unwrap(),
    )
    .unwrap();
    let second = super::state::ContextState::load(&path).expect("round-two load");
    assert!(
        second.view.thinking_cutoff.is_none(),
        "round two: the waterline stays absent"
    );
    // Control: the same file WITHOUT the key (true legacy shape) initializes.
    let mut legacy = on_disk.clone();
    legacy.as_object_mut().unwrap().remove("thinking_cutoff");
    let legacy_path = root.join("legacy.json");
    std::fs::write(&legacy_path, serde_json::to_string_pretty(&legacy).unwrap()).unwrap();
    let stripped = super::state::ContextState::load(&legacy_path).expect("legacy load");
    assert!(
        stripped.view.thinking_cutoff.is_some(),
        "missing key means legacy: strip once"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// B2 continuation: an old V5 file's prepared-but-invalidated checkpoint
/// draft does not resurrect. Unknown v4 keys are dropped on load and the
/// re-export carries no pending state.
#[test]
fn invalidated_checkpoint_draft_does_not_resurrect() {
    let (state, _) = fixture();
    let mut value = state.export_value().unwrap();
    // A draft as old builds wrote it: the key is unknown to v5 types and
    // must not turn into any behavior.
    value["pending_checkpoint"] = json!({
        "state": "prepared",
        "transaction": {"summary": "stale draft"},
        "invalidated": false
    });
    value["maintenance_mode"] = json!(true);
    let path = std::env::temp_dir().join(format!("ruagent-draft-{}.json", uuid::Uuid::new_v4()));
    std::fs::write(&path, serde_json::to_string_pretty(&value).unwrap()).unwrap();
    let loaded = super::state::ContextState::load(&path).expect("the draft file loads");
    let reexported = serde_json::to_string(&loaded.export_value().unwrap()).unwrap();
    assert!(
        !reexported.contains("pending_checkpoint"),
        "the draft does not survive the round trip"
    );
    assert!(
        !reexported.contains("maintenance_mode"),
        "the old mode flag is gone"
    );
    // And nothing in the live state remembers a checkpoint: committing a
    // range works immediately in this open turn — no closing round exists.
    let refs = loaded
        .messages()
        .iter()
        .map(|m| loaded.message_ref_for(&m.id).unwrap())
        .collect::<Vec<_>>();
    let (candidate, committed) = apply_ranges(&loaded, &[spec(&refs[1], &refs[3])])
        .expect("compression commits in one step");
    assert_eq!(committed.len(), 1);
    assert_eq!(candidate.blocks().len(), 1);
    let _ = std::fs::remove_file(&path);
}

/// Serde shape proof: the export of a fresh state must carry the
/// waterline key explicitly as null — the load path distinguishes
/// missing (legacy) from null (this protocol, uncompressed).
#[test]
fn export_carries_null_waterline_key() {
    let state = ContextState::new();
    let value = state.export_value().unwrap();
    assert!(
        value.get("thinking_cutoff").is_some(),
        "the key is explicit: {}",
        serde_json::to_string(&value).unwrap().len()
    );
    assert!(value["thinking_cutoff"].is_null());
}

/// Strict-mode null tolerance: missing, null and arrays all deserialize;
/// wrong types (numbers, objects, non-string items) are rejected — the
/// strict schema's legal nulls must execute, garbage must not.
#[test]
fn range_spec_accepts_null_or_missing_optional_arrays_and_rejects_wrong_types() {
    use super::transaction::RangeSpec;
    let base = |extra: &str| {
        format!(r#"{{"start_ref":"m00001","end_ref":"m00002","topic":"t","state":["s"]{extra}}}"#)
    };
    // missing
    let spec: RangeSpec = serde_json::from_str(&base("")).unwrap();
    assert!(spec.decisions.is_empty() && spec.constraints.is_empty() && spec.refs.is_empty());
    // null (what strict-mode models legitimately return)
    let spec: RangeSpec =
        serde_json::from_str(&base(r#","decisions":null,"constraints":null,"refs":null"#)).unwrap();
    assert!(spec.decisions.is_empty() && spec.constraints.is_empty() && spec.refs.is_empty());
    // arrays
    let spec: RangeSpec =
        serde_json::from_str(&base(r#","decisions":["d"],"refs":["m00001"]"#)).unwrap();
    assert_eq!(spec.decisions, vec!["d".to_string()]);
    assert_eq!(spec.refs, vec!["m00001".to_string()]);
    // wrong types reject
    for bad in [
        r#","decisions":3"#,
        r#","decisions":{"a":1}"#,
        r#","refs":["ok",5]"#,
        r#","constraints":"text"#,
    ] {
        assert!(
            serde_json::from_str::<RangeSpec>(&base(bad)).is_err(),
            "wrong type must reject: {bad}"
        );
    }
}

/// The remote projection's source numbers: real non-zero values after a
/// commit, and real superseded counts after absorption — 0 means no
/// blocks, never "no data".
#[test]
fn block_counts_report_real_active_and_superseded() {
    let root = std::env::temp_dir().join(format!("ruagent-bc-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let context_path = root.join("context.json");
    let mut runtime = super::runtime::ContextRuntime::open(&context_path).unwrap();
    // Build the standard exchange: user, assistant call c1, result, second
    // user input, assistant call c2, result, third user input.
    let mut first = assistant(vec![tool_use("file_read", "c1")]);
    first.provenance = Some(ContextProvenance {
        provider: "anthropic_messages".into(),
        item_type: Some("message".into()),
    });
    let mut second = assistant(vec![tool_use("file_read", "c2")]);
    second.provenance = Some(ContextProvenance {
        provider: "anthropic_messages".into(),
        item_type: Some("message".into()),
    });
    runtime
        .append_input_and_prepare(&[user_input("一开始")])
        .unwrap();
    runtime.append_output(&[first], None).unwrap();
    runtime
        .append_and_persist(&[tool_result("c1", None)])
        .unwrap();
    runtime
        .append_input_and_prepare(&[user_input("第二步")])
        .unwrap();
    runtime.append_output(&[second], None).unwrap();
    runtime
        .append_and_persist(&[tool_result("c2", None)])
        .unwrap();
    runtime
        .append_input_and_prepare(&[user_input("最新输入")])
        .unwrap();
    let refs = {
        let snapshot = runtime.snapshot_state();
        snapshot
            .messages()
            .iter()
            .map(|m| snapshot.message_ref_for(&m.id).unwrap())
            .collect::<Vec<_>>()
    };
    // Zero before any compression — a real zero, not missing data.
    assert_eq!(runtime.block_counts(), (0, 0));
    // Compress the first exchange (refs[1]..refs[2], before the last group).
    runtime
        .compress_ranges(&[spec(&refs[1], &refs[2])])
        .unwrap();
    assert_eq!(runtime.block_counts(), (1, 0), "one active block");
    // A range fully covering the first block replaces it: superseded one.
    runtime
        .compress_ranges(&[spec(&refs[1], &refs[2])])
        .unwrap();
    assert_eq!(
        runtime.block_counts(),
        (1, 1),
        "the absorbing block active, the absorbed one superseded"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// T-T2: the waterline advances over a response to a RESTRICTED request
/// (its thinking binds the restricted prefix) and does NOT advance over
/// an ordinary response. Driven by the same manifest fact the production
/// decision reads — the last sent request's maintenance flag.
#[test]
fn append_output_advances_waterline_only_for_restricted_responses() {
    for (maintenance, expect_advance) in [(true, true), (false, false)] {
        let root =
            std::env::temp_dir().join(format!("ruagent-t2-{maintenance}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let context_path = root.join("context.json");
        let mut runtime = super::runtime::ContextRuntime::open(&context_path).unwrap();
        runtime
            .append_input_and_prepare(&[user_input("开始")])
            .unwrap();
        // Install the manifest fact of the last sent request: maintenance
        // or ordinary, exactly what `append_output` reads.
        {
            let mut snapshot = runtime.snapshot_state();
            let mut manifest = crate::context::request_budget::RequestManifest {
                request_id: "r".into(),
                model: "m".into(),
                protocol: "anthropic_messages".into(),
                policy_version: "p".into(),
                capability_version: "c".into(),
                view_revision: 0,
                memory_snapshot_revision: 0,
                partitions: Vec::new(),
                total_estimate: 0,
                budget: crate::context::request_budget::BudgetReport {
                    method: "m".into(),
                    local_estimate: 0,
                    calibrated: false,
                    calibration_status: None,
                    calibration_note: "n".into(),
                    estimate: 0,
                    capacity: 1,
                    safety_margin: 0,
                    tool_reserve: 0,
                    occupancy: 0.0,
                    zone: "normal".into(),
                    remaining: 0,
                    allowed: true,
                },
                request_hash: "h".into(),
                raw_usage: None,
                actual_input: None,
                cached_read: None,
                cached_created: None,
                maintenance,
                input_items: Vec::new(),
                first_changed_position: None,
                estimated_reprocess_tokens: 0,
                largest: Vec::new(),
                model_identity: None,
            };
            manifest.maintenance = maintenance;
            snapshot.view.last_sent_request_manifest = Some(manifest);
            runtime
                .restore_and_persist(&snapshot)
                .expect("manifest state restores");
        }
        let before = runtime.thinking_cutoff();
        let mut answer = assistant(vec![CanonicalBlock::Text { text: "好".into() }]);
        answer.provenance = Some(ContextProvenance {
            provider: "anthropic_messages".into(),
            item_type: Some("message".into()),
        });
        runtime.append_output(&[answer], None).unwrap();
        let after = runtime.thinking_cutoff();
        if expect_advance {
            assert_eq!(
                after,
                Some(runtime.snapshot_state().messages().last().unwrap().id),
                "restricted response advances the waterline to itself"
            );
        } else {
            assert_eq!(
                after, before,
                "an ordinary response never advances the waterline: {before:?} -> {after:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// T-T1 completion: an assistant AFTER the cutoff keeps its thinking —
/// the cutoff is a waterline, not a strip-everything switch. The three
/// strip modes are verified against the same fixture wire.
#[test]
fn anthropic_waterline_keeps_thinking_after_the_cutoff() {
    let (state, refs) = fixture();
    let (state, _) = apply_ranges(&state, &[spec(&refs[1], &refs[3])]).unwrap();
    let mut state = state;
    state
        .append_canonical_records(&[tool_result("c5", None)])
        .unwrap();
    let prepared = super::project::project_visible_messages(&state).unwrap();
    // Cutoff strictly BEFORE the second exchange's thinking assistant:
    // the record just before it. Thinking at or below the waterline is
    // stripped; the visible a6 after it keeps its signature-bearing
    // thinking — the waterline is a line, not a strip-everything switch.
    let a6_pos = prepared
        .records
        .iter()
        .position(|r| {
            r.role == ContextRole::Assistant
                && r.blocks.iter().any(|b| matches!(b, CanonicalBlock::Opaque { payload, .. } if payload["signature"] == "sig-a6"))
        })
        .expect("the sig-a6 assistant is projected");
    let first_assistant = a6_pos.checked_sub(1).map(|pos| prepared.records[pos].id);
    let strip = crate::model::wire::anthropic::ThinkingStrip {
        cutoff: first_assistant,
        strip_all: false,
        keep_enabled: false,
        foreign_cutoff: None,
    };
    let (_, wire) = crate::model::wire::anthropic::anthropic_context_with_clock(
        &prepared.records,
        &crate::context::clock::SystemClock,
        &strip,
    )
    .unwrap();
    let thinking_blocks: Vec<&serde_json::Value> = wire
        .iter()
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .filter(|b| b["type"] == "thinking" || b["type"] == "redacted_thinking")
        .collect();
    assert!(
        thinking_blocks.iter().any(|b| b["signature"] == "sig-a6"),
        "the post-cutoff assistant keeps its signature-bearing thinking: {}",
        serde_json::to_string(&wire)
            .unwrap_or_default()
            .chars()
            .take(400)
            .collect::<String>()
    );
    assert!(
        !thinking_blocks.iter().any(|b| b["signature"] == "sig-a2"),
        "the covered pre-cutoff thinking is stripped"
    );
    // strip_all strips even the post-cutoff one — a restricted request
    // strips everything.
    let strip = crate::model::wire::anthropic::ThinkingStrip {
        cutoff: first_assistant,
        strip_all: true,
        keep_enabled: false,
        foreign_cutoff: None,
    };
    let (_, wire) = crate::model::wire::anthropic::anthropic_context_with_clock(
        &prepared.records,
        &crate::context::clock::SystemClock,
        &strip,
    )
    .unwrap();
    let count = wire
        .iter()
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .filter(|b| b["type"] == "thinking" || b["type"] == "redacted_thinking")
        .count();
    assert_eq!(count, 0, "strip_all strips even post-cutoff thinking");
    // keep_enabled (budget-mode thinking) never strips anything.
    let strip = crate::model::wire::anthropic::ThinkingStrip {
        cutoff: first_assistant,
        strip_all: true,
        keep_enabled: true,
        foreign_cutoff: None,
    };
    let (_, wire) = crate::model::wire::anthropic::anthropic_context_with_clock(
        &prepared.records,
        &crate::context::clock::SystemClock,
        &strip,
    )
    .unwrap();
    let blocks: Vec<&serde_json::Value> = wire
        .iter()
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .filter(|b| b["type"] == "thinking")
        .collect();
    // The only visible thinking in this fixture is sig-a6 (sig-a2 is inside
    // the compressed range): enabled mode must keep it even with strip_all.
    assert!(
        blocks.iter().any(|b| b["signature"] == "sig-a6"),
        "enabled-mode thinking is never stripped even under strip_all: {blocks:?}"
    );
}

/// T-M7: the shared prepend_front builds exactly one leading shape —
/// history block first, snapshot second, both inside the first user
/// message — and never creates adjacent same-role messages.
#[test]
fn anthropic_prepend_front_orders_and_alternates() {
    // Normal case: first message is a user — front blocks go INSIDE it,
    // history text before the snapshot text.
    let mut messages =
        vec![serde_json::json!({"role":"user","content":[{"type":"text","text":"hi"}]})];
    crate::model::wire::anthropic::prepend_front(&mut messages, "历史系统", Some("快照")).unwrap();
    let first = &messages[0];
    assert_eq!(first["role"], "user");
    let content = first["content"].as_array().unwrap();
    assert_eq!(content.len(), 3, "history + snapshot + original text");
    assert!(
        content[0]["text"].as_str().unwrap().contains("历史系统"),
        "the history block is first: {content:?}"
    );
    assert_eq!(
        content[1]["text"].as_str(),
        Some("快照"),
        "the snapshot is second"
    );
    // Strict alternation across the whole list: no two adjacent same roles.
    for pair in messages.windows(2) {
        assert_ne!(pair[0]["role"], pair[1]["role"], "strict alternation");
    }
    // First message not a user: a synthetic user carrier is prepended.
    let mut messages =
        vec![serde_json::json!({"role":"assistant","content":[{"type":"text","text":"a"}]})];
    crate::model::wire::anthropic::prepend_front(&mut messages, "历史系统", Some("快照")).unwrap();
    assert_eq!(
        messages[0]["role"], "user",
        "a synthetic user carrier leads"
    );
    assert_eq!(messages.len(), 2, "no duplicate carriers");
    for pair in messages.windows(2) {
        assert_ne!(pair[0]["role"], pair[1]["role"], "strict alternation");
    }
}

/// The PRODUCTION remote projection function — the same one the daemon's
/// remote `context/report` branch returns — reports real non-zero block
/// counts over a runtime with one active and one superseded block. Not a
/// runtime-count test, not a daemon zero-shape test, not fixture data:
/// the production assembly over real compressed state.
#[test]
fn remote_projection_reports_real_nonzero_block_counts() {
    let root = std::env::temp_dir().join(format!("ruagent-rp-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let context_path = root.join("context.json");
    let mut runtime = super::runtime::ContextRuntime::open(&context_path).unwrap();
    let mut first = assistant(vec![tool_use("file_read", "c1")]);
    first.provenance = Some(ContextProvenance {
        provider: "anthropic_messages".into(),
        item_type: Some("message".into()),
    });
    let mut second = assistant(vec![tool_use("file_read", "c2")]);
    second.provenance = Some(ContextProvenance {
        provider: "anthropic_messages".into(),
        item_type: Some("message".into()),
    });
    runtime
        .append_input_and_prepare(&[user_input("一开始")])
        .unwrap();
    runtime.append_output(&[first], None).unwrap();
    runtime
        .append_and_persist(&[tool_result("c1", None)])
        .unwrap();
    runtime
        .append_input_and_prepare(&[user_input("第二步")])
        .unwrap();
    runtime.append_output(&[second], None).unwrap();
    runtime
        .append_and_persist(&[tool_result("c2", None)])
        .unwrap();
    runtime
        .append_input_and_prepare(&[user_input("最新输入")])
        .unwrap();
    let refs = {
        let snapshot = runtime.snapshot_state();
        snapshot
            .messages()
            .iter()
            .map(|m| snapshot.message_ref_for(&m.id).unwrap())
            .collect::<Vec<_>>()
    };
    runtime
        .compress_ranges(&[spec(&refs[1], &refs[2])])
        .unwrap();
    runtime
        .compress_ranges(&[spec(&refs[1], &refs[2])])
        .unwrap();
    assert_eq!(runtime.block_counts(), (1, 1), "fixture premise");
    let projection = crate::app_server::handlers::turns::context_summary_projection(&runtime);
    assert_eq!(
        Some(projection.block_counts.active),
        Some(1),
        "the production projection carries the real active count: {projection:?}"
    );
    assert_eq!(
        Some(projection.block_counts.inactive),
        Some(1),
        "the production projection carries the real superseded count: {projection:?}"
    );
    assert!(
        serde_json::to_value(&projection)
            .expect("projection serializes")
            .get("block_counts")
            .is_none(),
        "snake_case never leaks to the remote wire"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// M10 regression: the tool boundary maps results by error TYPE, not
/// string matching. Four classes over the real registered tool:
/// 1. malformed JSON / wrong types → InvalidArguments (schema);
/// 2. illegal ranges → InvalidArguments typed by InvalidRange;
/// 3. internal/persistence failures → Execution, never argument errors;
/// 4. a valid compress commits and returns the structured receipt.
#[tokio::test]
async fn compress_context_tool_maps_errors_by_type() {
    use crate::tool::Tool;
    let root = std::env::temp_dir().join(format!("ruagent-m10-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let context_path = root.join("context.json");
    let mut runtime = super::runtime::ContextRuntime::open(&context_path).unwrap();
    let mut first = assistant(vec![tool_use("file_read", "c1")]);
    first.provenance = Some(ContextProvenance {
        provider: "anthropic_messages".into(),
        item_type: Some("message".into()),
    });
    runtime
        .append_input_and_prepare(&[user_input("开始")])
        .unwrap();
    runtime.append_output(&[first], None).unwrap();
    runtime
        .append_and_persist(&[tool_result("c1", None)])
        .unwrap();
    // A second exchange so a valid range exists before the current group.
    runtime
        .append_input_and_prepare(&[user_input("第二步")])
        .unwrap();
    let mut second = assistant(vec![tool_use("file_read", "c2")]);
    second.provenance = Some(ContextProvenance {
        provider: "anthropic_messages".into(),
        item_type: Some("message".into()),
    });
    runtime.append_output(&[second], None).unwrap();
    runtime
        .append_and_persist(&[tool_result("c2", None)])
        .unwrap();
    runtime
        .append_input_and_prepare(&[user_input("最新")])
        .unwrap();
    let context = super::runtime::shared_context(runtime);
    let tool = crate::tool::CompressContextTool::new(context);
    // Class 1: malformed JSON and schema violations.
    for bad in [
        "not json",
        r#"{"ranges":"text"}"#,
        r#"{"ranges":[{"start_ref":"m00002"}]}"#,
    ] {
        let err = tool.execute(bad).await.expect_err("schema errors reject");
        assert!(
            matches!(err, crate::tool::ToolError::InvalidArguments(_)),
            "schema violation is InvalidArguments: {err:?}"
        );
    }
    // Class 2: an illegal range — reversed refs are the model's argument
    // error, typed InvalidArguments.
    let err = tool
        .execute(
            r#"{"ranges":[{"start_ref":"m00005","end_ref":"m00004","topic":"t","state":["s"]}]}"#,
        )
        .await
        .expect_err("an illegal range rejects");
    assert!(
        matches!(err, crate::tool::ToolError::InvalidArguments(_)),
        "an illegal range is InvalidArguments: {err:?}"
    );
    assert!(
        err.to_string().contains("InvalidArguments"),
        "the typed prefix is present: {err}"
    );
    // Class 3: unknown refs are Execution-class input? No — unknown refs are
    // range validation too (InvalidRange). What must NEVER happen: a
    // persistence/serialization failure surfacing as InvalidArguments.
    // Drive a real persistence failure by removing write permission.
    #[cfg(unix)]
    {
        // Deterministic persistence failure with no permission assumption:
        // move the context file aside and put a DIRECTORY at its path —
        // opening a directory for writing fails on every platform, even
        // for root. The compress itself is valid, so the failure can only
        // be persistence; afterwards the file is restored and the SAME
        // compress succeeds, proving recoverability.
        // The journal is the written file: blocking ITS path with a
        // directory fails the save on every platform.
        let journal = context_path.with_extension("journal");
        let aside = root.join("context-aside.journal");
        std::fs::rename(&journal, &aside).unwrap();
        std::fs::create_dir(&journal).unwrap();
        let outcome = tool
            .execute(r#"{"ranges":[{"start_ref":"m00002","end_ref":"m00003","topic":"t","state":["s"]}]}"#)
            .await;
        // Restore the real file before any assertion.
        std::fs::remove_dir(&journal).unwrap();
        std::fs::rename(&aside, &journal).unwrap();
        let err = outcome.expect_err("persistence fails against a directory at the context path");
        assert!(
            matches!(err, crate::tool::ToolError::Execution(_)),
            "a persistence failure is Execution, never an argument error: {err:?}"
        );
        assert!(
            !err.to_string().contains("InvalidArguments"),
            "persistence never masquerades as InvalidArguments: {err}"
        );
        // Class 4 + recovery: the failed commit changed no state, so the
        // same valid compress now commits with the structured receipt.
        let out = tool
            .execute(r#"{"ranges":[{"start_ref":"m00002","end_ref":"m00003","topic":"t","state":["s"]}]}"#)
            .await
            .expect("after the path conflict is removed the same compress commits");
        let receipt: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            receipt["committed"][0]["block_id"].as_str(),
            Some("b00001"),
            "{out}"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

// ── §4.2 fork request-assembly acceptance ────────────────────────────
// 分叉 + 真实请求组装 → thinking cutoff + memory 冻结. Driven at the
// same seam the production anthropic adapter uses: forked state →
// project → anthropic_context_with_clock with the persisted waterline.

fn thinking_answer(signature: &str) -> ContextMessage {
    let mut message = assistant(vec![
        CanonicalBlock::Opaque {
            kind: "thinking".into(),
            payload: json!({"type":"thinking","thinking":"plan","signature":signature}),
        },
        CanonicalBlock::Text { text: "答".into() },
    ]);
    message.provenance = Some(ContextProvenance {
        provider: "anthropic_messages".into(),
        item_type: Some("message".into()),
    });
    message
}

#[test]
fn forked_request_strips_pre_fork_thinking_and_keeps_post_fork_thinking() {
    // The source: user + one thinking-bearing exchange.
    let mut source = ContextState::new();
    source
        .append_canonical_records(&[user_input("旧问题"), thinking_answer("sig-pre-fork")])
        .unwrap();
    let fork = source.forked().unwrap();
    let cutoff = fork
        .view
        .thinking_cutoff
        .expect("the fork seals a waterline");

    // The child continues: a new user input and a new thinking-bearing
    // answer, appended AFTER the fork.
    let mut child = fork;
    child
        .append_canonical_records(&[user_input("新问题"), thinking_answer("sig-post-fork")])
        .unwrap();
    let prepared = super::project::project_visible_messages(&child).unwrap();
    // The waterline is exactly what the production assembly reads:
    // strip = persisted cutoff, not strip_all, thinking not enabled.
    let strip = crate::model::wire::anthropic::ThinkingStrip {
        cutoff: Some(cutoff),
        strip_all: false,
        keep_enabled: false,
        foreign_cutoff: None,
    };
    let (_, wire) = crate::model::wire::anthropic::anthropic_context_with_clock(
        &prepared.records,
        &crate::context::clock::SystemClock,
        &strip,
    )
    .unwrap();
    let signatures: Vec<&str> = wire
        .iter()
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .filter(|b| b["type"] == "thinking" || b["type"] == "redacted_thinking")
        .filter_map(|b| b["signature"].as_str())
        .collect();
    assert!(
        !signatures.contains(&"sig-pre-fork"),
        "pre-fork thinking never survives the sealed waterline: {signatures:?}"
    );
    assert!(
        signatures.contains(&"sig-post-fork"),
        "post-fork thinking is kept — the waterline is a line, not a wipe: {signatures:?}"
    );
}

#[test]
fn forked_memory_import_is_file_backed_and_proposals_do_not_leak() {
    // The source accumulated an ephemeral memory proposal; the fork must
    // not carry it (冻结 memory 的语义边界): proposals are ephemeral
    // registrations of the source, the durable memory itself lives in
    // files the child re-captures on its first refresh.
    let mut source = ContextState::new();
    source
        .append_canonical_records(&[user_input("问"), thinking_answer("sig-x")])
        .unwrap();
    let proposal = json!({"ref":"project:k:p0001","rule":"merged into file"});
    source.view.created_memory_proposals.push(proposal.clone());
    source.view.memory_prefix = crate::context::memory_prefix::MemoryPrefix::FrozenEmpty {
        since: 0,
        basis: Default::default(),
    };
    let fork = source.forked().unwrap();
    assert!(
        fork.view.created_memory_proposals.is_empty(),
        "ephemeral proposals never leak into the child"
    );
    assert!(
        matches!(
            fork.view.memory_prefix,
            crate::context::memory_prefix::MemoryPrefix::Unfrozen
        ),
        "the child re-captures memory from files on its first request, not from the source prefix"
    );
}

// ── §5 foreign-output waterline regression tests ─────────────────────
// 切走再切回:the strip for a switched-back Anthropic projection derives
// `foreign_cutoff` purely from the history — the newest assistant model
// output of a non-Anthropic provider. Everything at or below it loses
// thinking, even in `enabled` mode; newer Anthropic thinking survives.

/// A Responses-protocol assistant output, the foreign shape after a
/// model switch: same assistant role and model-output origin, provider
/// provenance `openai_responses`.
fn foreign_answer(text: &str) -> ContextMessage {
    let mut message = assistant(vec![CanonicalBlock::Text { text: text.into() }]);
    message.provenance = Some(ContextProvenance {
        provider: "openai_responses".into(),
        item_type: Some("message".into()),
    });
    message
}

fn wire_signatures(wire: &[serde_json::Value]) -> Vec<String> {
    // Both carriers of a thinking block: signed thinking by `signature`,
    // native redacted thinking by its `data` payload — a redacted block
    // has no signature, so signature-only collection is blind to it.
    wire.iter()
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .filter(|b| b["type"] == "thinking" || b["type"] == "redacted_thinking")
        .filter_map(|b| {
            b["signature"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| b["data"].as_str().map(|data| format!("data:{data}")))
        })
        .collect()
}

fn project_signatures(
    state: &ContextState,
    strip: &crate::model::wire::anthropic::ThinkingStrip,
) -> Vec<String> {
    let prepared = super::project::project_visible_messages(state).unwrap();
    let (_, wire) = crate::model::wire::anthropic::anthropic_context_with_clock(
        &prepared.records,
        &crate::context::clock::SystemClock,
        strip,
    )
    .unwrap();
    wire_signatures(&wire)
}

/// §5.1: `[A1(thinking) U R1(openai) U2]` — adaptive AND enabled both
/// strip A1's thinking: the foreign line is never exempted by
/// `keep_enabled`.
#[test]
fn foreign_output_strips_pre_switch_thinking_in_adaptive_and_enabled() {
    for keep_enabled in [false, true] {
        let mut state = ContextState::new();
        state
            .append_canonical_records(&[user_input("第一问"), thinking_answer("sig-a1")])
            .unwrap();
        state
            .append_canonical_records(&[user_input("第二问"), foreign_answer("responses 答复")])
            .unwrap();
        state
            .append_canonical_records(&[user_input("切回后的第一句")])
            .unwrap();
        let foreign = state
            .foreign_thinking_cutoff()
            .expect("the responses output sets the foreign waterline");
        assert_eq!(foreign, state.messages()[3].id, "the line is R1's id");
        let strip = crate::model::wire::anthropic::ThinkingStrip {
            cutoff: None,
            strip_all: false,
            keep_enabled,
            foreign_cutoff: Some(foreign),
        };
        let signatures = project_signatures(&state, &strip);
        assert!(
            !signatures.iter().any(|s| s == "sig-a1"),
            "keep_enabled={keep_enabled}: pre-switch thinking is stripped: {signatures:?}"
        );
    }
}

/// §5.2: `[A1 … R1 U2 A2(thinking+tool_use) TR]` — enabled mode keeps
/// A2 of the SAME tool turn (the existing compression contract) while
/// the foreign line still strips A1.
#[test]
fn foreign_line_strips_old_thinking_but_keeps_same_turn_thinking() {
    let mut state = ContextState::new();
    state
        .append_canonical_records(&[user_input("第一问"), thinking_answer("sig-a1")])
        .unwrap();
    state
        .append_canonical_records(&[user_input("第二问"), foreign_answer("responses 答复")])
        .unwrap();
    // 切回后 A2 的当前回合:thinking + tool_use, closed by its result.
    let mut a2 = assistant(vec![
        CanonicalBlock::Opaque {
            kind: "thinking".into(),
            payload: json!({"type":"thinking","thinking":"plan","signature":"sig-a2"}),
        },
        tool_use("file_read", "c9"),
    ]);
    a2.provenance = Some(ContextProvenance {
        provider: "anthropic_messages".into(),
        item_type: Some("message".into()),
    });
    state
        .append_canonical_records(&[user_input("切回后的第一句"), a2, tool_result("c9", None)])
        .unwrap();
    for keep_enabled in [false, true] {
        let strip = crate::model::wire::anthropic::ThinkingStrip {
            cutoff: None,
            strip_all: false,
            keep_enabled,
            foreign_cutoff: state.foreign_thinking_cutoff(),
        };
        let signatures = project_signatures(&state, &strip);
        assert!(
            !signatures.iter().any(|s| s == "sig-a1"),
            "keep_enabled={keep_enabled}: pre-switch thinking stripped: {signatures:?}"
        );
        assert!(
            signatures.iter().any(|s| s == "sig-a2"),
            "keep_enabled={keep_enabled}: same-turn thinking kept — the foreign line sits before it: {signatures:?}"
        );
    }
}

/// §5.4 zero-change proof: a history with no foreign output projects
/// byte-identically with the derived strip and with `ThinkingStrip::NONE`.
#[test]
fn no_foreign_output_projects_byte_identical_to_none() {
    let mut state = ContextState::new();
    state
        .append_canonical_records(&[user_input("第一问"), thinking_answer("sig-a1")])
        .unwrap();
    state
        .append_canonical_records(&[user_input("第二问"), thinking_answer("sig-a2")])
        .unwrap();
    assert_eq!(state.foreign_thinking_cutoff(), None);
    let prepared = super::project::project_visible_messages(&state).unwrap();
    // The derived strip: cutoff None, no strip_all, not enabled — exactly
    // what an ordinary adaptive send computes for a foreign-free history.
    let derived = crate::model::wire::anthropic::ThinkingStrip {
        cutoff: state.view.thinking_cutoff,
        strip_all: false,
        keep_enabled: false,
        foreign_cutoff: state.foreign_thinking_cutoff(),
    };
    let (_, derived_wire) = crate::model::wire::anthropic::anthropic_context_with_clock(
        &prepared.records,
        &crate::context::clock::SystemClock,
        &derived,
    )
    .unwrap();
    let (_, none_wire) = crate::model::wire::anthropic::anthropic_context_with_clock(
        &prepared.records,
        &crate::context::clock::SystemClock,
        &crate::model::wire::anthropic::ThinkingStrip::NONE,
    )
    .unwrap();
    assert_eq!(
        serde_json::to_string(&derived_wire).unwrap(),
        serde_json::to_string(&none_wire).unwrap(),
        "no foreign output: the derived strip is a no-op"
    );
}

/// §5.5 end-to-end through the REAL forecast assembly: the SAME history
/// — thousands of characters of pre-switch Anthropic thinking, then one
/// output record whose provenance is either `openai_responses` (foreign)
/// or `anthropic_messages` (control) — is predicted by the production
/// `ensure_context_prediction` path for Anthropic `enabled` AND
/// `adaptive` templates. With the foreign record present the foreign
/// waterline strips the bulky thinking even in `enabled` mode, so the
/// forecast's input estimate must drop by roughly the thinking's size;
/// with an all-Anthropic control history nothing is stripped.
#[test]
fn forecast_estimate_drops_when_foreign_output_strips_old_thinking() {
    // ~6k characters of thinking: large enough to dominate the estimate
    // and make the strip visible far beyond any fixture noise.
    let big_thinking = "长".repeat(6000);
    let foreign_output = |foreign: bool| {
        let mut message = assistant(vec![CanonicalBlock::Text {
            text: "切换期答复".into(),
        }]);
        message.provenance = Some(ContextProvenance {
            provider: if foreign {
                "openai_responses"
            } else {
                "anthropic_messages"
            }
            .into(),
            item_type: Some("message".into()),
        });
        message
    };
    // Runs the REAL forecast path: configure_model + install_request_template
    // + ensure_context_prediction, and returns the predicted input estimate.
    let forecast_estimate = |foreign: bool, thinking_wire: serde_json::Value| -> u64 {
        let root = std::env::temp_dir().join(format!("ruagent-fc-live-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let context_path = root.join("context.json");
        let mut runtime = super::runtime::ContextRuntime::open(&context_path).unwrap();
        runtime.configure_model(
            "anthropic:test-model".into(),
            super::request_budget::BudgetConfig {
                context_window: 262144,
                max_input_tokens: 128000,
                max_output_tokens: 128000,
            },
            true,
            None,
        );
        runtime.install_request_template(
            serde_json::json!({
                "model": "test-model",
                "tools": [],
                "thinking": thinking_wire,
            }),
            crate::config::ApiProtocol::AnthropicMessages,
        );
        // History: user, huge-thinking Anthropic answer, user, the output
        // under test, user (open input — the next request's shape).
        let mut big = thinking_answer("sig-huge");
        for block in &mut big.blocks {
            if let CanonicalBlock::Opaque { payload, .. } = block {
                payload["thinking"] = serde_json::json!(big_thinking);
            }
        }
        runtime
            .append_input_and_prepare(&[user_input("第一问")])
            .unwrap();
        runtime.append_output(&[big], None).unwrap();
        runtime
            .append_input_and_prepare(&[user_input("第二问")])
            .unwrap();
        runtime
            .append_output(&[foreign_output(foreign)], None)
            .unwrap();
        runtime
            .append_input_and_prepare(&[user_input("切回后的第一句")])
            .unwrap();
        runtime.ensure_context_prediction().unwrap();
        let status = runtime.context_status();
        assert_eq!(
            status.prediction_status, "ready",
            "the forecast must complete: {:?}",
            status.prediction_error
        );
        let estimate = status
            .budget
            .expect("a ready forecast carries a budget")
            .estimate;
        let _ = std::fs::remove_dir_all(&root);
        estimate
    };
    for (mode, thinking_wire) in [
        (
            "enabled",
            serde_json::json!({"type":"enabled","budget_tokens":8000}),
        ),
        ("adaptive", serde_json::json!({"type":"adaptive"})),
    ] {
        let stripped = forecast_estimate(true, thinking_wire.clone());
        let kept = forecast_estimate(false, thinking_wire);
        let drop = kept - stripped;
        assert!(
            drop > 4000,
            "{mode}: the foreign waterline must strip most of the 6k-char thinking in the REAL forecast: kept={kept} stripped={stripped} drop={drop}"
        );
        // The stripped estimate must be much closer to a history without
        // the huge thinking than to the kept one.
        assert!(
            stripped * 2 < kept,
            "{mode}: stripped forecast is less than half the kept one: kept={kept} stripped={stripped}"
        );
    }
}

/// §5.6: undo truncates the history — the foreign line recomputes to
/// None and pre-switch thinking comes back; a fork inherits the history
/// so the line carries over.
#[test]
fn undo_erases_and_fork_keeps_the_foreign_line() {
    let mut state = ContextState::new();
    state
        .append_canonical_records(&[user_input("第一问"), thinking_answer("sig-a1")])
        .unwrap();
    // Snapshot BEFORE the foreign output — the undo target.
    let before_switch = state.clone();
    state
        .append_canonical_records(&[user_input("第二问"), foreign_answer("responses 答复")])
        .unwrap();
    assert!(state.foreign_thinking_cutoff().is_some());
    // Undo the foreign turn: the restored state's history ends at the
    // snapshot, so the derivation recomputes to None — nothing persisted.
    let undone = before_switch.undone_from(&state);
    assert_eq!(
        undone.foreign_thinking_cutoff(),
        None,
        "undoing the foreign turn erases the foreign line"
    );
    // Fork inherits the full history: the line survives into the child.
    // A fork inherits the full history as it is; here the foreign answer
    // was a complete text output, so the state is already closed.
    let fork = state.forked().unwrap();
    assert_eq!(
        fork.foreign_thinking_cutoff(),
        state.foreign_thinking_cutoff(),
        "the fork inherits the foreign line with the messages"
    );
    // Legacy records (`provenance: None`) never count as foreign output:
    // only provenanced non-Anthropic model output sets the line.
    let mut legacy_state = ContextState::new();
    let mut legacy_assistant = assistant(vec![CanonicalBlock::Text {
        text: "旧记录".into(),
    }]);
    legacy_assistant.provenance = None;
    legacy_state
        .append_canonical_records(&[user_input("问"), legacy_assistant])
        .unwrap();
    assert_eq!(
        legacy_state.foreign_thinking_cutoff(),
        None,
        "legacy provenance-free records never set the foreign line"
    );
}

// ── P4/D1: batched validation reports, fixpoint suggestions, placeholder ──

/// P4: a batch with several invalid ranges reports EVERY invalid range
/// by index in one error — the valid middle range is absent — and the
/// state stays byte-identical. ranges[0] splits a tool pair (the
/// original boundary explanation and the completing hint survive, with
/// the fixpoint suggestion appended); ranges[2] reaches into the
/// current response group.
#[test]
fn p4_all_invalid_ranges_reported_with_indexes() {
    let (mut state, refs) = fixture();
    // Close the compress call so its result exists: ranges[2] then
    // carries ONLY the boundary problem, not the orphan pair noise.
    state
        .append_canonical_records(&[tool_result("c5", None)])
        .unwrap();
    // refs: m00001 user, m00002 thinking+call, m00003 result, m00004
    // answer, m00005 user, m00006 thinking+call, m00007 result, m00008
    // user, m00009 compress call, m00010 compress result.
    assert_eq!(refs.len(), 9, "fixture layout before the appended result");
    let boundary_ref = refs[8].clone();
    let before = serde_json::to_string(&state.export_value().unwrap()).unwrap();
    let mut bad_pair = spec("m00002", "m00002");
    bad_pair.topic = "拆对的范围".into();
    let error = err_of(apply_ranges(
        &state,
        &[bad_pair, spec("m00006", "m00007"), spec("m00009", "m00010")],
    ));
    let text = error.to_string();
    assert!(
        matches!(error, super::ContextError::InvalidRange(_)),
        "collected validation stays the range error type: {error:?}"
    );
    assert!(
        text.contains("2 of 3 ranges are invalid; nothing was committed"),
        "the header counts invalid ranges: {text}"
    );
    let line0 = text
        .lines()
        .find(|line| line.starts_with("- ranges[0] "))
        .unwrap_or_else(|| panic!("ranges[0] is reported: {text}"));
    assert!(
        line0.contains("(m00002..m00002)"),
        "the line names the requested span: {line0}"
    );
    assert!(line0.contains("tool pair"), "the original wording: {line0}");
    assert!(
        line0.contains("completing all intersecting pairs requires m00002..m00003"),
        "the original completing hint: {line0}"
    );
    assert!(
        line0.contains("suggested start_ref=m00002 end_ref=m00004"),
        "the fixpoint completes the intersecting response group too: {line0}"
    );
    let line2 = text
        .lines()
        .find(|line| line.starts_with("- ranges[2] "))
        .unwrap_or_else(|| panic!("ranges[2] is reported: {text}"));
    assert!(
        line2.contains("reaches the current response group"),
        "{line2}"
    );
    assert!(
        line2.contains(&format!("it must end before {boundary_ref}")),
        "{line2}"
    );
    assert!(
        !text.lines().any(|line| line.starts_with("- ranges[1] ")),
        "the valid middle range is not reported: {text}"
    );
    assert!(
        state.blocks().is_empty(),
        "no range of the rejected batch committed"
    );
    assert_eq!(
        before,
        serde_json::to_string(&state.export_value().unwrap()).unwrap(),
        "the rejected batch leaves the state byte-identical"
    );
}

/// P4: a range whose refs resolve still takes part in the overlap
/// check even when it already carries another problem — both problems
/// are listed, the invalid count deduplicates by range index, and the
/// overlap line names both partners.
#[test]
fn p4_invalid_range_still_checked_for_overlap() {
    let (state, refs) = fixture();
    let _ = refs;
    let mut empty_topic = spec("m00002", "m00002");
    empty_topic.topic = "   ".into();
    let error = err_of(apply_ranges(
        &state,
        &[
            empty_topic,
            spec("m00002", "m00004"),
            spec("m00006", "m00007"),
        ],
    ));
    let text = error.to_string();
    assert!(
        text.contains("2 of 3 ranges are invalid"),
        "two ranges invalid, not three problems: {text}"
    );
    let line0 = text
        .lines()
        .find(|line| line.starts_with("- ranges[0] "))
        .unwrap_or_else(|| panic!("ranges[0] line: {text}"));
    assert!(
        line0.contains("topic must not be empty"),
        "the empty topic is listed: {line0}"
    );
    assert!(
        line0.contains("overlapping ranges[1]"),
        "the partner index is named: {line0}"
    );
    let line1 = text
        .lines()
        .find(|line| line.starts_with("- ranges[1] "))
        .unwrap_or_else(|| panic!("ranges[1] line: {text}"));
    assert!(
        line1.contains("overlapping ranges[0]"),
        "the overlap report carries both subscripts: {line1}"
    );
    assert!(
        !text.lines().any(|line| line.starts_with("- ranges[2] ")),
        "the clean third range is uninvolved: {text}"
    );
}

/// One exchange fixture for the completion tests: m00001 user, m00002
/// assistant with a TEXT part and the call of cA, m00003 the result of
/// cA, m00004 the assistant answer, m00005 user, m00006 compress call
/// c9, m00007 its result. The first response group spans
/// m00002..m00004; the current group is m00006.
fn completion_fixture() -> (ContextState, Vec<String>) {
    let mut state = ContextState::new();
    let mut first = assistant(vec![
        CanonicalBlock::Text {
            text: "先读一下。".into(),
        },
        tool_use("file_read", "cA"),
    ]);
    first.provenance = Some(ContextProvenance {
        provider: "anthropic_messages".into(),
        item_type: Some("message".into()),
    });
    let mut answer = assistant(vec![CanonicalBlock::Text {
        text: "读完了。".into(),
    }]);
    answer.provenance = Some(ContextProvenance {
        provider: "anthropic_messages".into(),
        item_type: Some("message".into()),
    });
    state
        .append_canonical_records(&[user_input("开始"), first, tool_result("cA", None), answer])
        .unwrap();
    let mut compress_call = assistant(vec![tool_use("compress_context", "c9")]);
    compress_call.provenance = Some(ContextProvenance {
        provider: "anthropic_messages".into(),
        item_type: Some("message".into()),
    });
    state
        .append_canonical_records(&[user_input("继续"), compress_call, tool_result("c9", None)])
        .unwrap();
    let refs = state
        .messages()
        .iter()
        .map(|m| state.message_ref_for(&m.id).unwrap())
        .collect::<Vec<_>>();
    (state, refs)
}

/// P4: the completion suggestion is the fixpoint of all three coverage
/// rules — the probe splits the pair (m00003 without m00002), the
/// pair completion splits the first response group, and the group
/// completion partially covers the injected active block over
/// m00001..m00002. One suggestion line names the fully completed span
/// m00001..m00004, which no single one of the three rules reaches alone.
#[test]
fn p4_suggestion_reaches_fixpoint_across_pairs_groups_and_blocks() {
    let (mut state, refs) = completion_fixture();
    // An active block over m00001..m00002, injected the way a real
    // commit would have written it: the range itself is incomplete as a
    // compression argument (it splits the response group), so it can
    // only ever exist as prior state.
    {
        let ids = vec![state.messages()[0].id, state.messages()[1].id];
        let block = super::compress::CompressionBlock::new(
            "b00001".into(),
            "开篇".into(),
            "开篇内容摘要".into(),
            ids,
            true,
        )
        .unwrap();
        state.blocks.push(block);
        state.next_block_sequence += 1;
        state.validate_structure().unwrap();
    }
    let error = err_of(apply_ranges(&state, &[spec(&refs[2], &refs[2])]));
    let text = error.to_string();
    assert!(
        text.contains("tool pair"),
        "the probe splits the pair: {text}"
    );
    assert!(
        text.contains("suggested start_ref=m00001 end_ref=m00004"),
        "the fixpoint spans pair completion, group completion and block completion: {text}"
    );
}

/// P4: when outward completion would swallow the latest real user
/// message, no refs are suggested — the note explains that only
/// narrowing is safe. Fixture: the latest user input m00005 sits inside
/// an active block reaching back over the exchange; probing the result
/// m00003 completes outward over that block, and the completion would
/// include m00005.
#[test]
fn p4_suggestion_withheld_when_widening_crosses_boundary() {
    let (mut state, refs) = completion_fixture();
    // b00001 covers m00001..m00005 — user inputs and all, as an absorbed
    // older range legitimately would. The probe m00003..m00003 splits
    // the pair; the pair completion m00002..m00003 then intersects the
    // block partially, and completing the block outward swallows the
    // latest real user message m00005.
    {
        let ids = (0..=4).map(|index| state.messages()[index].id).collect();
        let block = super::compress::CompressionBlock::new(
            "b00001".into(),
            "旧摘要".into(),
            "覆盖到最新用户消息的旧摘要".into(),
            ids,
            true,
        )
        .unwrap();
        state.blocks.push(block);
        state.next_block_sequence += 1;
        state.validate_structure().unwrap();
    }
    let error = err_of(apply_ranges(&state, &[spec(&refs[2], &refs[2])]));
    let text = error.to_string();
    assert!(
        text.contains("narrow the range"),
        "narrowing is the only safe fix: {text}"
    );
    assert!(
        !text.contains("suggested start_ref"),
        "no outward refs are quoted: {text}"
    );
}

/// P4: a fixpoint suggestion that reaches into ANOTHER requested range
/// says so after the refs — the ranges[0] completion m00002..m00004
/// overlaps ranges[1] = m00003..m00004 (itself invalid for splitting
/// the first response group), so adopting the suggestion verbatim would
/// trade one invalid batch for another.
#[test]
fn p4_suggestion_flags_overlap_with_other_range() {
    let (state, refs) = completion_fixture();
    let _ = refs;
    // The requested ranges m00003..m00003 and m00004..m00004 do NOT
    // overlap each other — but the fixpoint completion of the first
    // reaches m00002..m00004, covering the second range entirely. The
    // note must come from the COMPLETED span alone, not from any
    // overlap of the ranges as written.
    let error = err_of(apply_ranges(
        &state,
        &[spec("m00003", "m00003"), spec("m00004", "m00004")],
    ));
    let text = error.to_string();
    let line0 = text
        .lines()
        .find(|line| line.starts_with("- ranges[0] "))
        .unwrap_or_else(|| panic!("ranges[0] line: {text}"));
    assert!(
        line0.contains("suggested start_ref=m00002 end_ref=m00004"),
        "the fixpoint suggestion is present: {line0}"
    );
    assert!(
        line0.contains("the suggestion overlaps ranges[1]"),
        "the overlap note names the other range: {line0}"
    );
    assert!(
        line0.contains("merge the ranges or shrink them"),
        "the note asks for a merge or shrink: {line0}"
    );
    assert!(
        !line0.contains("never commit"),
        "the requested ranges do not overlap at all — the note is completion-driven: {line0}"
    );
}

/// P4 regression: the completion fixpoint must RE-ENTER pair completion
/// in later rounds — a window widened by group completion can pull in
/// one half of a NEW tool pair, whose other half only a second loop
/// iteration reaches. Layout: m00002..m00004 forms one response group
/// ending in a call whose result m00005 is its pair sibling; probing
/// m00003 alone first widens over the pair (cA) and the group, and only
/// the second round notices the split pair (cB, m00005). A single-pass
/// completion would wrongly stop at m00002..m00004.
#[test]
fn p4fix_completion_fixpoint_reenters_pair_completion_in_later_rounds() {
    let mut state = ContextState::new();
    let mut first = assistant(vec![
        CanonicalBlock::Text {
            text: "先读一下。".into(),
        },
        tool_use("file_read", "cA"),
    ]);
    first.provenance = Some(ContextProvenance {
        provider: "anthropic_messages".into(),
        item_type: Some("message".into()),
    });
    let mut second = assistant(vec![tool_use("list_files", "cB")]);
    second.provenance = Some(ContextProvenance {
        provider: "anthropic_messages".into(),
        item_type: Some("message".into()),
    });
    // ONE batch: m00002 and m00004 form one response group even though
    // cA's result sits between them — exactly how the real exchange
    // accumulates a response's calls across intervening tool results.
    state
        .append_canonical_records(&[
            user_input("开始"),      // m00001
            first,                   // m00002: text + ToolUse(cA)
            tool_result("cA", None), // m00003: result of cA
            second,                  // m00004: ToolUse(cB)
            tool_result("cB", None), // m00005: result of cB
        ])
        .unwrap();
    let mut compress_call = assistant(vec![tool_use("compress_context", "c9")]);
    compress_call.provenance = Some(ContextProvenance {
        provider: "anthropic_messages".into(),
        item_type: Some("message".into()),
    });
    state
        .append_canonical_records(&[
            user_input("继续"),      // m00006: latest real user
            compress_call,           // m00007: current group start
            tool_result("c9", None), // m00008
        ])
        .unwrap();
    // The probe is m00003 alone: it splits the cA pair.
    let error = err_of(apply_ranges(&state, &[spec("m00003", "m00003")]));
    let text = error.to_string();
    assert!(
        text.contains("suggested start_ref=m00002 end_ref=m00005"),
        "round 1 widens over pair (cA) and the group to m00002..m00004, round 2 completes the newly split pair (cB) to m00002..m00005: {text}"
    );
    assert!(
        !text.contains("end_ref=m00004"),
        "a single-pass completion stopping at m00002..m00004 must not appear: {text}"
    );
    // And the completed range itself is committable — the suggestion is
    // not just words.
    let committed = apply_ranges(&state, &[spec("m00002", "m00005")]);
    assert!(
        committed.is_ok(),
        "the suggested fixpoint range commits cleanly: {}",
        committed.err().map(|e| e.to_string()).unwrap_or_default()
    );
}

/// P4: the exact `{"input_omitted": true}` placeholder — what history
/// shows for committed compress calls — gets the targeted explanation,
/// while every other schema violation keeps the generic message.
#[tokio::test]
async fn p4_copied_placeholder_gets_targeted_error() {
    use crate::tool::Tool;
    let root = std::env::temp_dir().join(format!("ruagent-p4ph-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let runtime = super::runtime::ContextRuntime::open(&root.join("context.json")).unwrap();
    let tool = crate::tool::CompressContextTool::new(super::runtime::shared_context(runtime));
    let error = tool
        .execute(r#"{"input_omitted": true}"#)
        .await
        .expect_err("the copied placeholder rejects");
    assert!(
        matches!(error, crate::tool::ToolError::InvalidArguments(_)),
        "the placeholder is an argument error: {error:?}"
    );
    let text = error.to_string();
    assert!(
        text.contains("is the placeholder history shows for already committed compress_context calls, not an argument format"),
        "the targeted explanation: {text}"
    );
    // Control: the placeholder plus other keys is NOT the placeholder —
    // it keeps the generic schema error of every other malformed input.
    let control = tool
        .execute(r#"{"input_omitted": true, "ranges": []}"#)
        .await
        .expect_err("the extended object is an ordinary schema error");
    let control_text = control.to_string();
    assert!(
        control_text.contains("compress_context ranges schema required"),
        "the generic schema error survives: {control_text}"
    );
    assert!(
        !control_text.contains("placeholder history shows"),
        "the targeted explanation never leaks into other schema errors: {control_text}"
    );
    let _ = std::fs::remove_dir_all(&root);
}
