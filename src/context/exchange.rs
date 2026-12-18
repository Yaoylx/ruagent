use crate::context::{CanonicalBlock, ContextError, ContextMessage, ContextRole, MessageId};
use crate::model::ModelError;
use serde::Serialize;

pub(crate) fn tool_input_object(
    input: &serde_json::Value,
) -> Result<serde_json::Value, ContextError> {
    let value = match input {
        serde_json::Value::String(arguments) => serde_json::from_str(arguments).map_err(|e| {
            ContextError::InvalidMessage(format!("tool arguments are not JSON: {e}"))
        })?,
        value => value.clone(),
    };
    if !value.is_object() {
        return Err(ContextError::InvalidMessage(
            "tool arguments must be a JSON object".into(),
        ));
    }
    Ok(value)
}

pub(crate) fn tool_arguments(input: &serde_json::Value) -> Result<String, ContextError> {
    let value = tool_input_object(input)?;
    match input {
        serde_json::Value::String(arguments) => Ok(arguments.clone()),
        _ => serde_json::to_string(&value).map_err(|e| ContextError::Serialization(e.to_string())),
    }
}

pub(crate) fn canonical_from_messages(
    ms: &[Message],
    start: u64,
) -> Result<Vec<ContextMessage>, ModelError> {
    canonical_from_messages_origin(ms, start, crate::context::Origin::UserInput)
}

/// `canonical_from_messages` with an explicit origin for user-role
/// input (§3.2): scheduled daemon turns commit as `RuntimeContinuation`
/// instead of `UserInput`. Only user-role records are affected.
pub(crate) fn canonical_from_messages_origin(
    ms: &[Message],
    start: u64,
    user_origin: crate::context::Origin,
) -> Result<Vec<ContextMessage>, ModelError> {
    let mut records: Vec<ContextMessage> = Vec::new();
    for m in ms {
        if matches!((&m.role, &m.content), (Role::User, MessageContent::Text(text)) if text.is_empty())
        {
            return Err(ModelError::EmptyInput);
        }
        let (role, block) = match (&m.role, &m.content) {
            (Role::User, MessageContent::Text(text)) => (
                ContextRole::User,
                CanonicalBlock::Text { text: text.clone() },
            ),
            (Role::Assistant, MessageContent::Text(text)) => (
                ContextRole::Assistant,
                CanonicalBlock::Text { text: text.clone() },
            ),
            (Role::Assistant, MessageContent::ToolCall(call)) => {
                let input = tool_input_object(&serde_json::Value::String(call.arguments.clone()))
                    .map_err(|e| ModelError::Serialization(e.to_string()))?;
                (
                    ContextRole::Assistant,
                    CanonicalBlock::ToolUse {
                        name: call.name.clone(),
                        call_id: call.id.clone(),
                        input,
                    },
                )
            }
            (Role::Tool, MessageContent::ToolResult(result)) => (
                ContextRole::Tool,
                CanonicalBlock::ToolResult {
                    call_id: result.call_id.clone(),
                    content: serde_json::Value::String(result.output.clone()),
                    is_error: Some(result.is_error),
                },
            ),
            _ => {
                return Err(ModelError::Serialization(
                    "message content does not match its role".into(),
                ));
            }
        };
        if role == ContextRole::Assistant
            && let Some(last) = records
                .last_mut()
                .filter(|last| last.role == ContextRole::Assistant)
        {
            last.blocks.push(block);
            continue;
        }
        let sequence = start
            .checked_add(records.len() as u64)
            .ok_or_else(|| ModelError::Serialization("message sequence overflow".into()))?;
        let record = ContextMessage {
            origin: match role {
                ContextRole::User => user_origin,
                ContextRole::Assistant => crate::context::Origin::ModelOutput,
                ContextRole::Tool => crate::context::Origin::ToolOutput,
                ContextRole::System => crate::context::Origin::RuntimeData,
            },
            id: MessageId::new(sequence),
            role,
            blocks: vec![block],
            provenance: None,
            raw_payload: None,
            metadata: Default::default(),
        };
        record
            .validate_canonical()
            .map_err(|e| ModelError::Serialization(e.to_string()))?;
        records.push(record);
    }
    for record in &records {
        record
            .validate_canonical()
            .map_err(|e| ModelError::Serialization(e.to_string()))?;
    }
    Ok(records)
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Role {
    User,
    Assistant,
    Tool,
}

pub(crate) enum ModelResponse {
    FinalAnswer(String),
    Commentary(String),
    Refusal(String),
    ToolCalls(Vec<ToolCall>),
}

#[derive(Serialize, Clone)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub(crate) enum MessageContent {
    Text(String),
    ToolCall(ToolCall),
    ToolResult(ToolResult),
}

#[derive(Serialize, Clone)]
pub(crate) struct Message {
    pub(crate) role: Role,
    pub(crate) content: MessageContent,
}

#[derive(Serialize, Clone)]
pub(crate) struct ToolCall {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) arguments: String,
}

#[derive(Serialize, Clone)]
pub(crate) struct ToolResult {
    pub(crate) call_id: String,
    pub(crate) output: String,
    pub(crate) is_error: bool,
}
