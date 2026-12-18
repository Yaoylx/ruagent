//! Read-only projection of a session's persisted conversation for display.
//!
//! Every persisted raw message is shown, including messages a compression
//! block summarizes for the model: compression changes only the model's view
//! (context/project.rs), never the raw messages. Each active block adds a
//! compression point before the first message it covers.

use crate::context::{CanonicalBlock, ContextMessage, ContextRole, ContextState, Origin};
use std::collections::HashMap;

// The cap moved next to the live finish preview it now shares:
// `crate::event::TOOL_RESULT_PREVIEW_CHARS` — one truncation rule, so a
// row's content does not change when history replaces the live row.

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ToolResultView {
    pub(crate) message_id: u64,
    pub(crate) preview: String,
    pub(crate) truncated: bool,
    pub(crate) is_error: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum HistoryRow {
    User {
        message_id: u64,
        text: String,
    },
    AssistantText {
        message_id: u64,
        text: String,
    },
    Thinking {
        message_id: u64,
        text: String,
    },
    /// Reasoning whose text is only stored encrypted; nothing to display.
    HiddenReasoning {
        message_id: u64,
    },
    ToolCall {
        message_id: u64,
        call_id: String,
        name: String,
        input: serde_json::Value,
        /// `task_id` of a `work_agent`/`resume_work_agent` call.
        task_id: Option<String>,
        result: Option<ToolResultView>,
    },
    RuntimeContinuation {
        message_id: u64,
        text: String,
    },
    Summary {
        message_id: u64,
        topic: String,
        summary: String,
    },
    CompressionPoint {
        block_id: String,
        topic: String,
        summary: String,
        covered_messages: usize,
    },
    /// Anything without a dedicated row, shown folded rather than hidden.
    Other {
        message_id: u64,
        label: String,
        content: serde_json::Value,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HistoryPage {
    pub(crate) rows: Vec<HistoryRow>,
    /// Smallest message id on this page; pass it back as `before` for the
    /// previous page.
    pub(crate) first_message_id: Option<u64>,
    /// Largest message id on this page: the upper bound of the tail
    /// range this page covers. Absent only on an empty page.
    pub(crate) last_message_id: Option<u64>,
    pub(crate) has_more_before: bool,
    /// The session predates origins: runtime continuations and real user
    /// input look the same.
    pub(crate) legacy_format: bool,
}

/// One page of history: up to `limit` messages with id below `before`.
pub(crate) fn project_history(
    state: &ContextState,
    before: Option<u64>,
    limit: usize,
) -> HistoryPage {
    project_history_impl(state, before, limit, false)
}

/// `project_history` for remote project-level connections (§2.2):
/// memory-change notices lose every global rule body — the placeholder
/// keeps the message and its id visible, the content never leaves the
/// host. Local projections are unaffected.
pub(crate) fn project_history_redacted(
    state: &ContextState,
    before: Option<u64>,
    limit: usize,
) -> HistoryPage {
    project_history_impl(state, before, limit, true)
}

/// The global pairing evidence every projection shares: each call id's
/// result (its message, content, error flag) and the set of ids that are
/// calls at all. A result whose call exists displays inside the call's
/// row; a lone result keeps a row of its own.
type ResultIndex<'a> = HashMap<&'a str, (&'a ContextMessage, &'a serde_json::Value, bool)>;

fn result_call_indexes(state: &ContextState) -> (ResultIndex<'_>, std::collections::HashSet<&str>) {
    let messages = state.messages();
    let results: ResultIndex<'_> = messages
        .iter()
        .flat_map(|message| {
            message.blocks.iter().filter_map(move |block| match block {
                CanonicalBlock::ToolResult {
                    call_id,
                    content,
                    is_error,
                } => Some((
                    call_id.as_str(),
                    (message, content, is_error.unwrap_or(false)),
                )),
                _ => None,
            })
        })
        .collect();
    let calls: std::collections::HashSet<&str> = messages
        .iter()
        .flat_map(|message| &message.blocks)
        .filter_map(|block| match block {
            CanonicalBlock::ToolUse { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    (results, calls)
}

/// Every row of exactly one message, paired against the whole history's
/// results and calls — the precise single-message expansion the context
/// projection page uses, unredacted (the page is a local-only surface).
/// `None` when no message with this id exists.
pub(crate) fn message_rows(state: &ContextState, message_id: u64) -> Option<Vec<HistoryRow>> {
    let message = state
        .messages()
        .iter()
        .find(|message| message.id.value() == message_id)?;
    let (results, calls) = result_call_indexes(state);
    let mut rows = Vec::new();
    project_message(message, &results, &calls, &mut rows, false);
    Some(rows)
}

fn project_history_impl(
    state: &ContextState,
    before: Option<u64>,
    limit: usize,
    redact_memory: bool,
) -> HistoryPage {
    let messages = state.messages();
    let (results, calls) = result_call_indexes(state);
    let eligible = messages
        .iter()
        .filter(|message| before.is_none_or(|before| message.id.value() < before))
        .collect::<Vec<_>>();
    let start = eligible.len().saturating_sub(limit);
    let page = &eligible[start..];
    let active_blocks = state
        .compression_blocks()
        .iter()
        .filter(|block| block.active)
        .collect::<Vec<_>>();

    let mut rows = Vec::new();
    for message in page {
        for block in &active_blocks {
            if block.message_ids.first() == Some(&message.id) {
                rows.push(HistoryRow::CompressionPoint {
                    block_id: block.id.clone(),
                    topic: block.topic.clone(),
                    summary: block.summary.clone(),
                    covered_messages: block.message_ids.len(),
                });
            }
        }
        project_message(message, &results, &calls, &mut rows, redact_memory);
    }
    HistoryPage {
        rows,
        first_message_id: page.first().map(|message| message.id.value()),
        last_message_id: page.last().map(|message| message.id.value()),
        has_more_before: start > 0,
        legacy_format: messages
            .iter()
            .any(|message| message.origin == Origin::Legacy),
    }
}

fn project_message(
    message: &ContextMessage,
    results: &HashMap<&str, (&ContextMessage, &serde_json::Value, bool)>,
    calls: &std::collections::HashSet<&str>,
    rows: &mut Vec<HistoryRow>,
    redact_memory: bool,
) {
    let message_id = message.id.value();
    let memory_change_notice = redact_memory
        && message
            .provenance
            .as_ref()
            .and_then(|p| p.item_type.as_deref())
            == Some(crate::context::memory_prefix::MEMORY_CHANGE_ITEM_TYPE);
    for block in &message.blocks {
        let row = match block {
            CanonicalBlock::Text { text } => match (message.origin, message.role) {
                (Origin::RuntimeContinuation, _) => HistoryRow::RuntimeContinuation {
                    message_id,
                    text: text.clone(),
                },
                (Origin::MemorySnapshot | Origin::RuntimeData, _) => HistoryRow::Other {
                    message_id,
                    label: format!("{:?}", message.origin),
                    content: serde_json::Value::String(if memory_change_notice {
                        // Rebuilt from the trusted structured metadata;
                        // unrecognized notices collapse to one
                        // placeholder. The row keeps the message id and
                        // never carries metadata or global content.
                        crate::context::memory_prefix::redacted_notice_text(message)
                    } else {
                        text.clone()
                    }),
                },
                (_, ContextRole::User) => HistoryRow::User {
                    message_id,
                    text: text.clone(),
                },
                (_, ContextRole::Assistant) => HistoryRow::AssistantText {
                    message_id,
                    text: text.clone(),
                },
                (_, role) => HistoryRow::Other {
                    message_id,
                    label: format!("{role:?} text"),
                    content: serde_json::Value::String(text.clone()),
                },
            },
            CanonicalBlock::ToolUse {
                name,
                call_id,
                input,
            } => {
                let task_id = (name == "work_agent" || name == "resume_work_agent")
                    .then(|| input.get("task_id").and_then(serde_json::Value::as_str))
                    .flatten()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned);
                let result = results
                    .get(call_id.as_str())
                    .map(|(result, content, is_error)| {
                        let (preview, truncated) = preview(content);
                        ToolResultView {
                            message_id: result.id.value(),
                            preview,
                            truncated,
                            is_error: *is_error,
                        }
                    });
                HistoryRow::ToolCall {
                    message_id,
                    call_id: call_id.clone(),
                    name: name.clone(),
                    input: input.clone(),
                    task_id,
                    result,
                }
            }
            // Shown with its call; a result without a call has its own row.
            CanonicalBlock::ToolResult {
                call_id, content, ..
            } => {
                if calls.contains(call_id.as_str()) {
                    continue;
                }
                HistoryRow::Other {
                    message_id,
                    label: format!("tool result without call {call_id}"),
                    content: content.clone(),
                }
            }
            CanonicalBlock::Summary { topic, summary } => HistoryRow::Summary {
                message_id,
                topic: topic.clone(),
                summary: summary.clone(),
            },
            CanonicalBlock::Opaque { kind, payload } => opaque_row(message_id, kind, payload),
        };
        rows.push(row);
    }
}

/// Anthropic thinking carries its text; Responses reasoning carries a
/// readable `summary` and an encrypted body.
fn opaque_row(message_id: u64, kind: &str, payload: &serde_json::Value) -> HistoryRow {
    if let Some(text) = payload.get("thinking").and_then(serde_json::Value::as_str) {
        return HistoryRow::Thinking {
            message_id,
            text: text.to_owned(),
        };
    }
    if let Some(summary) = payload.get("summary").and_then(serde_json::Value::as_array) {
        let text = summary
            .iter()
            .filter_map(|part| part.get("text").and_then(serde_json::Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        return if text.is_empty() {
            HistoryRow::HiddenReasoning { message_id }
        } else {
            HistoryRow::Thinking { message_id, text }
        };
    }
    HistoryRow::Other {
        message_id,
        label: kind.to_owned(),
        content: payload.clone(),
    }
}

fn preview(content: &serde_json::Value) -> (String, bool) {
    // String content is borrowed — the page copies only the preview,
    // never the whole result text. Output is byte-identical either way.
    let text: std::borrow::Cow<'_, str> = match content {
        serde_json::Value::String(text) => std::borrow::Cow::Borrowed(text),
        other => std::borrow::Cow::Owned(other.to_string()),
    };
    // One shared helper with the live finish preview: same cap, same
    // boundary rule, same trailing ellipsis — a row's content does not
    // change when history replaces the live row.
    let cut = crate::event::preview_tool_output(&text);
    (cut.text, cut.truncated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{MessageId, Origin};

    fn msg(blocks: Vec<CanonicalBlock>) -> ContextMessage {
        ContextMessage {
            origin: Origin::ModelOutput,
            id: MessageId::new(0),
            role: ContextRole::Assistant,
            blocks,
            provenance: None,
            raw_payload: None,
            metadata: Default::default(),
        }
    }

    #[test]
    fn tool_call_row_task_id_trims_surrounding_whitespace() {
        let mut state = ContextState::new();
        state
            .append_canonical_records(&[msg(vec![CanonicalBlock::ToolUse {
                name: "work_agent".into(),
                call_id: "call-padded".into(),
                input: serde_json::json!({"task_id": "  r1  ", "prompt": "p"}),
            }])])
            .expect("canonical records append");
        let page = project_history(&state, None, 100);
        let row = page
            .rows
            .iter()
            .find_map(|row| match row {
                HistoryRow::ToolCall { task_id, .. } => Some(task_id.clone()),
                _ => None,
            })
            .expect("the tool call projects a row");
        assert_eq!(
            row.as_deref(),
            Some("r1"),
            "history rows trim exactly like the server payload read"
        );
    }
}
