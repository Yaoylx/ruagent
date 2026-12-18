use super::message::ContextMessage;
use super::state::ContextState;
use super::{ContextError, MessageId};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct CompressionBlock {
    pub(crate) id: String,
    pub(crate) topic: String,
    pub(crate) summary: String,
    pub(crate) message_ids: Vec<MessageId>,
    pub(crate) active: bool,
    /// Blocks committed by the single-step compress protocol archive the
    /// user originals of their range: covered records are hidden wholesale
    /// and the originals remain readable by reference. Blocks written before
    /// that protocol (missing the key) keep the old projection, where user
    /// originals follow the summary verbatim.
    #[serde(default)]
    pub(crate) archives_user_originals: bool,
}
impl CompressionBlock {
    pub(super) fn new(
        id: String,
        topic: String,
        summary: String,
        message_ids: Vec<MessageId>,
        archives_user_originals: bool,
    ) -> Result<Self, ContextError> {
        if message_ids.is_empty() {
            return Err(ContextError::InvalidMessage(String::from(
                "compression coverage must not be empty",
            )));
        }
        let mut seen_message_ids = HashSet::new();
        for message_id in &message_ids {
            if !seen_message_ids.insert(*message_id) {
                return Err(ContextError::InvalidMessage(format!(
                    "compression coverage contains duplicate message id {:?}",
                    message_id
                )));
            }
        }
        for (field_name, value) in [("topic", topic.as_str()), ("summary", summary.as_str())] {
            if value.trim().is_empty() {
                return Err(ContextError::InvalidMessage(format!(
                    "compression {field_name} must not be empty"
                )));
            }
        }
        Ok(Self {
            id,
            topic,
            summary,
            message_ids,
            active: true,
            archives_user_originals,
        })
    }
}

/// The message positions one call/result pair occupies, keyed by call
/// id — the shape `tool_pair_index` returns.
pub(crate) type ToolPairIndex = HashMap<String, (Option<MessageId>, Option<MessageId>)>;

fn position_of(messages: &[ContextMessage], message_id: MessageId) -> Result<usize, ContextError> {
    messages
        .iter()
        .position(|message| message.id == message_id)
        .ok_or_else(|| {
            ContextError::InvalidMessage(format!(
                "compression range references unknown message id {:?}",
                message_id
            ))
        })
}

/// Widens the position window until every tool pair it intersects is
/// completely inside, reusing the caller's pair index. The index is
/// built once per batch — the completion fixpoint runs this loop many
/// times and the batch validates many ranges against the same state.
fn widen_positions_for_tool_pairs(
    messages: &[ContextMessage],
    pair_index: &ToolPairIndex,
    mut start_index: usize,
    mut end_index: usize,
) -> Result<(usize, usize), ContextError> {
    loop {
        let previous_start = start_index;
        let previous_end = end_index;
        for pair in pair_index.values() {
            let (Some(call_id), Some(result_id)) = pair else {
                continue;
            };
            let call_index = position_of(messages, *call_id)?;
            let result_index = position_of(messages, *result_id)?;
            let call_is_inside = (start_index..=end_index).contains(&call_index);
            let result_is_inside = (start_index..=end_index).contains(&result_index);
            if call_is_inside != result_is_inside {
                start_index = start_index.min(call_index).min(result_index);
                end_index = end_index.max(call_index).max(result_index);
            }
        }
        if start_index == previous_start && end_index == previous_end {
            break;
        }
    }
    Ok((start_index, end_index))
}

/// Widening with the pair index built ONCE by the caller: a batch of
/// N ranges shares one index instead of rebuilding it per range.
pub(crate) fn widen_range_for_tool_pairs_with_index(
    messages: &[ContextMessage],
    pair_index: &ToolPairIndex,
    requested_ids: Vec<MessageId>,
) -> Result<Vec<MessageId>, ContextError> {
    if requested_ids.is_empty() {
        return Err(ContextError::InvalidMessage(String::from(
            "requested compression range must not be empty",
        )));
    }

    let start_index = position_of(messages, requested_ids[0])?;
    let end_index = position_of(
        messages,
        *requested_ids
            .last()
            .expect("non-empty range must have a last message"),
    )?;
    if start_index > end_index {
        return Err(ContextError::InvalidMessage(String::from(
            "compression range is reversed",
        )));
    }
    let actual_requested_ids = messages[start_index..=end_index]
        .iter()
        .map(|message| message.id)
        .collect::<Vec<_>>();
    if actual_requested_ids != requested_ids {
        return Err(ContextError::InvalidMessage(String::from(
            "compression range must be contiguous",
        )));
    }
    let (start_index, end_index) =
        widen_positions_for_tool_pairs(messages, pair_index, start_index, end_index)?;
    Ok(messages[start_index..=end_index]
        .iter()
        .map(|message| message.id)
        .collect())
}

/// The outward completion of one contiguous position window to the
/// fixpoint of all three coverage rules at once: split tool pairs,
/// intersecting response groups and partially covered active blocks
/// each pull the window outward until nothing intersects partially any
/// more. The completion is a SUGGESTION input only — committing never
/// widens silently. Positions, not ids: the window only ever grows,
/// and position arithmetic keeps the growth order-independent.
pub(crate) fn complete_range(
    state: &ContextState,
    pair_index: &ToolPairIndex,
    start_index: usize,
    end_index: usize,
) -> Result<(usize, usize), ContextError> {
    let messages = state.messages();
    let mut start = start_index;
    let mut end = end_index;
    loop {
        let previous = (start, end);
        let widened = widen_positions_for_tool_pairs(messages, pair_index, start, end)?;
        start = widened.0;
        end = widened.1;
        for group in &state.view.response_groups {
            let positions = group
                .message_refs
                .iter()
                .filter_map(|reference| state.message_by_ref(reference).ok())
                .filter_map(|message| position_of(messages, message.id).ok())
                .collect::<Vec<_>>();
            if positions.is_empty() {
                continue;
            }
            let inside = positions
                .iter()
                .filter(|position| (start..=end).contains(position))
                .count();
            if inside > 0 && inside < positions.len() {
                start = start.min(*positions.iter().min().expect("nonempty group"));
                end = end.max(*positions.iter().max().expect("nonempty group"));
            }
        }
        for block in state.blocks().iter().filter(|block| block.active) {
            let positions = block
                .message_ids
                .iter()
                .filter_map(|id| position_of(messages, *id).ok())
                .collect::<Vec<_>>();
            if positions.is_empty() {
                continue;
            }
            let inside = positions
                .iter()
                .filter(|position| (start..=end).contains(position))
                .count();
            if inside > 0 && inside < positions.len() {
                start = start.min(*positions.iter().min().expect("nonempty block"));
                end = end.max(*positions.iter().max().expect("nonempty block"));
            }
        }
        if (start, end) == previous {
            break;
        }
    }
    Ok((start, end))
}
