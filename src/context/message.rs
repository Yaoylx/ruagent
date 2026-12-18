use super::ContextError;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use ts_rs::TS;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct MessageId(u64);

impl MessageId {
    pub(crate) fn new(value: u64) -> Self {
        Self(value)
    }
    pub(crate) fn value(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ContextRole {
    User,
    Assistant,
    Tool,
    System,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum CanonicalBlock {
    Text {
        text: String,
    },
    ToolUse {
        name: String,
        call_id: String,
        input: serde_json::Value,
    },
    ToolResult {
        call_id: String,
        content: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
    },
    Summary {
        topic: String,
        summary: String,
    },
    Opaque {
        kind: String,
        payload: serde_json::Value,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct ContextProvenance {
    pub(crate) provider: String,
    pub(crate) item_type: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Origin {
    UserInput,
    RuntimeContinuation,
    MemorySnapshot,
    RuntimeData,
    ModelOutput,
    #[serde(alias = "retrieval_copy")]
    ToolOutput,
    #[default]
    Legacy,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct ContextMessage {
    #[serde(default)]
    pub(crate) origin: Origin,
    pub(crate) id: MessageId,
    pub(crate) role: ContextRole,
    pub(crate) blocks: Vec<CanonicalBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) provenance: Option<ContextProvenance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) raw_payload: Option<serde_json::Value>,
    #[serde(default)]
    pub(crate) metadata: serde_json::Map<String, serde_json::Value>,
}

impl ContextMessage {
    pub(crate) fn has_native_tool_result_content(
        &self,
        call_id: &str,
        content: &serde_json::Value,
        provider: &str,
    ) -> Result<bool, ContextError> {
        if let Some(formats) = self.metadata.get("tool_result_content_format") {
            let formats = formats.as_object().ok_or_else(|| {
                ContextError::InvalidMessage("tool_result_content_format must be an object".into())
            })?;
            if let Some(format) = formats.get(call_id) {
                let format = format.as_str().ok_or_else(|| {
                    ContextError::InvalidMessage(
                        "tool result content format must be a string".into(),
                    )
                })?;
                if !matches!(format, "openai_responses" | "anthropic_messages") {
                    return Err(ContextError::InvalidMessage(
                        "unsupported tool result content format".into(),
                    ));
                }
                if !self
                    .provenance
                    .as_ref()
                    .is_some_and(|source| source.provider == format)
                {
                    return Err(ContextError::InvalidMessage(
                        "native tool result format requires matching protocol provenance".into(),
                    ));
                }
                return Ok(format == provider);
            }
        }
        // Older native records retain their wire format through provenance and raw payload.
        if !self
            .provenance
            .as_ref()
            .is_some_and(|source| source.provider == provider)
        {
            return Ok(false);
        }
        let Some(raw) = &self.raw_payload else {
            return Ok(false);
        };
        let (kind, id_field, content_field) = match provider {
            "openai_responses" => ("function_call_output", "call_id", "output"),
            "anthropic_messages" => ("tool_result", "tool_use_id", "content"),
            _ => {
                return Err(ContextError::InvalidMessage(
                    "unsupported native tool result provider".into(),
                ));
            }
        };
        Ok(
            raw.get("type").and_then(serde_json::Value::as_str) == Some(kind)
                && raw.get(id_field).and_then(serde_json::Value::as_str) == Some(call_id)
                && raw.get(content_field) == Some(content)
                && content.is_array(),
        )
    }

    pub(crate) fn validate_canonical(&self) -> Result<(), ContextError> {
        if self.blocks.is_empty() {
            return Err(ContextError::InvalidMessage(format!(
                "message {:?} has no canonical blocks",
                self.id
            )));
        }
        for block in &self.blocks {
            match block {
                CanonicalBlock::Text { text } if text.is_empty() => {
                    return Err(ContextError::InvalidMessage(
                        "text block must not be empty".into(),
                    ));
                }
                CanonicalBlock::Text { .. } if self.role == ContextRole::Tool => {
                    return Err(ContextError::InvalidMessage(
                        "text block cannot use tool role".into(),
                    ));
                }
                CanonicalBlock::ToolUse {
                    name,
                    call_id,
                    input,
                } => {
                    if self.role != ContextRole::Assistant {
                        return Err(ContextError::InvalidMessage(
                            "tool_use block requires assistant role".into(),
                        ));
                    }
                    if name.trim().is_empty() || call_id.trim().is_empty() {
                        return Err(ContextError::InvalidMessage(
                            "tool_use name and call_id must not be empty".into(),
                        ));
                    }
                    crate::context::exchange::tool_input_object(input)?;
                }
                CanonicalBlock::ToolResult { call_id, .. } => {
                    if self.role != ContextRole::Tool {
                        return Err(ContextError::InvalidMessage(
                            "tool_result block requires tool role".into(),
                        ));
                    }
                    if call_id.trim().is_empty() {
                        return Err(ContextError::InvalidMessage(
                            "tool_result call_id must not be empty".into(),
                        ));
                    }
                }
                CanonicalBlock::Summary { topic, summary } => {
                    if self.role != ContextRole::User {
                        return Err(ContextError::InvalidMessage(
                            "summary block requires user role".into(),
                        ));
                    }
                    if topic.trim().is_empty() || summary.trim().is_empty() {
                        return Err(ContextError::InvalidMessage(
                            "summary topic and summary must not be empty".into(),
                        ));
                    }
                }
                CanonicalBlock::Opaque { kind, .. } if kind.trim().is_empty() => {
                    return Err(ContextError::InvalidMessage(
                        "opaque block kind must not be empty".into(),
                    ));
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub(crate) fn primary_tool_call(&self) -> Option<(&str, &str)> {
        self.blocks.iter().find_map(|block| match block {
            CanonicalBlock::ToolUse { name, call_id, .. } => {
                Some((name.as_str(), call_id.as_str()))
            }
            _ => None,
        })
    }
    pub(crate) fn primary_tool_call_id(&self) -> Option<&str> {
        self.blocks.iter().find_map(|block| match block {
            CanonicalBlock::ToolUse { call_id, .. }
            | CanonicalBlock::ToolResult { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
    }
    pub(crate) fn has_text(&self) -> bool {
        self.blocks
            .iter()
            .any(|b| matches!(b, CanonicalBlock::Text { .. }))
    }
    pub(crate) fn rendered_json(&self) -> Result<serde_json::Value, ContextError> {
        self.raw_payload.clone().map(Ok).unwrap_or_else(|| {
            serde_json::to_value(self).map_err(|e| ContextError::Serialization(e.to_string()))
        })
    }
}

pub(crate) fn tool_pair_index(
    messages: &[ContextMessage],
) -> Result<HashMap<String, (Option<MessageId>, Option<MessageId>)>, ContextError> {
    let mut index = HashMap::new();
    for message in messages {
        for block in &message.blocks {
            let (call_id, is_call, is_result) = match block {
                CanonicalBlock::ToolUse { call_id, .. } => (call_id, true, false),
                CanonicalBlock::ToolResult { call_id, .. } => (call_id, false, true),
                _ => continue,
            };
            let entry = index.entry(call_id.clone()).or_insert((None, None));
            if is_call && entry.0.replace(message.id).is_some() {
                return Err(ContextError::InvalidMessage(format!(
                    "duplicate tool use for tool call id `{call_id}`"
                )));
            }
            if is_result && entry.1.replace(message.id).is_some() {
                return Err(ContextError::InvalidMessage(format!(
                    "duplicate tool result for tool call id `{call_id}`"
                )));
            }
        }
    }
    Ok(index)
}

pub(crate) fn validate_tool_results_have_prior_calls(
    messages: &[ContextMessage],
) -> Result<(), ContextError> {
    let mut calls = HashSet::new();
    for message in messages {
        for block in &message.blocks {
            match block {
                CanonicalBlock::ToolUse { call_id, .. } => {
                    calls.insert(call_id.as_str());
                }
                CanonicalBlock::ToolResult { call_id, .. } if !calls.contains(call_id.as_str()) => {
                    return Err(ContextError::InvalidMessage(format!(
                        "tool result for call id `{call_id}` has no preceding tool use"
                    )));
                }
                CanonicalBlock::ToolResult { .. } => {}
                _ => {}
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_no_orphan_tool_items(
    messages: &[ContextMessage],
) -> Result<(), ContextError> {
    for (tool_call_id, (call_id, result_id)) in tool_pair_index(messages)? {
        match (call_id, result_id) {
            (Some(call), Some(result)) if call.value() < result.value() => {}
            (Some(_), Some(_)) => {
                return Err(ContextError::InvalidMessage(format!(
                    "tool result for call id `{tool_call_id}` must follow its tool use"
                )));
            }
            (Some(_), None) => {
                return Err(ContextError::InvalidMessage(format!(
                    "tool call id `{tool_call_id}` is missing tool result"
                )));
            }
            (None, Some(_)) => {
                return Err(ContextError::InvalidMessage(format!(
                    "tool call id `{tool_call_id}` is missing tool use"
                )));
            }
            (None, None) => unreachable!(),
        }
    }
    Ok(())
}
