use super::message::{CanonicalBlock, ContextMessage, ContextProvenance};
use super::state::ContextState;
use super::{CompressionBlock, ContextError, ContextRole};
use serde_json::json;
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PreparedContext {
    pub(crate) records: Vec<ContextMessage>,
    pub(crate) visible_message_count: usize,
    pub(crate) active_block_count: usize,
    pub(crate) last_input_tokens: Option<u64>,
}

fn summary_record(
    state: &ContextState,
    block: &CompressionBlock,
) -> Result<ContextMessage, ContextError> {
    let start_ref = block
        .message_ids
        .first()
        .and_then(|id| state.message_ref_for(id))
        .ok_or_else(|| {
            ContextError::InvalidMessage(format!(
                "compression block `{}` is missing a start ref",
                block.id
            ))
        })?;
    let end_ref = block
        .message_ids
        .last()
        .and_then(|id| state.message_ref_for(id))
        .ok_or_else(|| {
            ContextError::InvalidMessage(format!(
                "compression block `{}` is missing an end ref",
                block.id
            ))
        })?;
    let mut metadata = serde_json::Map::new();
    metadata.insert("block_id".into(), json!(block.id));
    metadata.insert("start_ref".into(), json!(start_ref));
    metadata.insert("end_ref".into(), json!(end_ref));
    metadata.insert("message_ref".into(), json!(start_ref));
    let summary = block.summary.clone();
    Ok(ContextMessage {
        origin: super::Origin::RuntimeData,
        id: *block.message_ids.first().ok_or_else(|| {
            ContextError::InvalidMessage("compression block has no messages".into())
        })?,
        role: ContextRole::User,
        blocks: vec![CanonicalBlock::Summary {
            topic: block.topic.clone(),
            summary,
        }],
        provenance: Some(ContextProvenance {
            provider: "ruagent_context".into(),
            item_type: Some("compression_summary".into()),
        }),
        raw_payload: None,
        metadata,
    })
}

/// Whether a compress_context call committed: its tool result exists and is
/// not an error. Only successful calls have their input projected as a
/// stateless placeholder; failed calls keep their input so the model sees
/// what it wrote.
fn compress_input_results(state: &ContextState) -> HashMap<String, bool> {
    let mut outcomes = HashMap::new();
    for message in state.messages() {
        for block in &message.blocks {
            if let CanonicalBlock::ToolResult {
                call_id, is_error, ..
            } = block
            {
                outcomes.insert(call_id.clone(), *is_error != Some(true));
            }
        }
    }
    outcomes
}

pub(crate) fn project_visible_messages(
    state: &ContextState,
) -> Result<PreparedContext, ContextError> {
    state.validate_structure()?;
    let active_blocks = state
        .blocks()
        .iter()
        .filter(|block| block.active)
        .collect::<Vec<_>>();
    let compress_results = compress_input_results(state);
    let mut records = Vec::new();
    for message in state.messages() {
        if let Some(block) = active_blocks
            .iter()
            .find(|block| block.message_ids.first() == Some(&message.id))
        {
            records.push(summary_record(state, block)?);
        }
        let covering = active_blocks
            .iter()
            .find(|block| block.message_ids.contains(&message.id));
        if let Some(block) = covering {
            // Blocks of the single-step protocol archive their user
            // originals: everything covered is hidden and the originals
            // stay readable by reference. Legacy blocks keep their user
            // originals verbatim after the summary.
            let keeps_originals = !block.archives_user_originals
                && (message.origin == super::Origin::UserInput
                    || (message.origin == super::Origin::Legacy
                        && message.role == ContextRole::User));
            if !keeps_originals {
                continue;
            }
        }
        message.validate_canonical()?;
        let mut projected = message.clone();
        let open_start = state
            .view
            .protocol_turns
            .last()
            .filter(|turn| turn.closed_by.is_none())
            .map(|turn| {
                state
                    .message_by_ref(&turn.start_ref)
                    .map(|message| message.id.value())
            })
            .transpose()?;
        if open_start.is_some_and(|start| message.id.value() >= start) {
            projected
                .metadata
                .insert("native_turn_untouched".into(), json!(true));
        }
        // Stateless placeholder for compress_context inputs: the first time
        // such an input appears as request input is already after the
        // commit, so the placeholder never edits a prefix that thinking or
        // caching depends on. raw_payload is untouched: Responses replays
        // the native items of the open turn verbatim, and the projection of
        // a closed turn uses the canonical blocks.
        for block in &mut projected.blocks {
            if let CanonicalBlock::ToolUse {
                name,
                input,
                call_id,
            } = block
                && name == "compress_context"
                && compress_results.get(call_id).copied() == Some(true)
            {
                *input = json!({"input_omitted": true});
            }
        }
        if let Some(message_ref) = state.message_ref_for(&message.id) {
            projected
                .metadata
                .insert("message_ref".into(), json!(message_ref));
        }
        records.push(projected);
    }
    Ok(PreparedContext {
        visible_message_count: records.len(),
        records,
        active_block_count: active_blocks.len(),
        last_input_tokens: state.last_input_tokens(),
    })
}
