use crate::context::exchange::{ModelResponse, ToolCall};
use crate::context::{
    CanonicalBlock, ContextError, ContextMessage, ContextProvenance, ContextRole, MessageId,
};
use crate::model::ModelError;
use crate::model::ModelUsage;
use crate::model::wire::tools::ResponsesToolDefinition;
use serde::{Deserialize, Serialize};
pub(crate) mod stream;

#[derive(Serialize)]
pub(crate) struct ResponsesRequest {
    pub(crate) model: String,
    pub(crate) max_output_tokens: u64,
    pub(crate) instructions: String,
    pub(crate) input: Vec<serde_json::Value>,
    pub(crate) tools: Vec<ResponsesToolDefinition>,
    pub(crate) parallel_tool_calls: bool,
    pub(crate) store: bool,
    pub(crate) stream: bool,
    pub(crate) include: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) prompt_cache_key: Option<String>,
}
#[derive(Serialize)]
pub(crate) struct EffortResponsesRequest {
    #[serde(flatten)]
    pub(crate) request: ResponsesRequest,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reasoning: Option<ResponsesReasoning>,
}

#[derive(Serialize)]
pub(crate) struct ResponsesReasoning {
    pub(crate) effort: String,
}

impl std::ops::Deref for EffortResponsesRequest {
    type Target = ResponsesRequest;
    fn deref(&self) -> &Self::Target {
        &self.request
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct ResponseUsage {
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) total_tokens: u64,
    pub(crate) input_tokens_details: Option<ResponseInputTokensDetails>,
    pub(crate) output_tokens_details: Option<ResponseOutputTokensDetails>,
    #[serde(flatten)]
    pub(crate) extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct ResponseInputTokensDetails {
    pub(crate) cached_tokens: Option<u64>,
    pub(crate) cache_write_tokens: Option<u64>,
    #[serde(flatten)]
    pub(crate) extra: serde_json::Map<String, serde_json::Value>,
}
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct ResponseOutputTokensDetails {
    pub(crate) reasoning_tokens: Option<u64>,
    #[serde(flatten)]
    pub(crate) extra: serde_json::Map<String, serde_json::Value>,
}
impl From<ResponseUsage> for ModelUsage {
    fn from(usage: ResponseUsage) -> Self {
        let raw_usage =
            Some(serde_json::to_value(&usage).expect("usage fields serialize infallibly"));
        let cached_tokens = usage
            .input_tokens_details
            .as_ref()
            .and_then(|details| details.cached_tokens);

        let cache_write_tokens = usage
            .input_tokens_details
            .as_ref()
            .and_then(|details| details.cache_write_tokens);

        Self {
            raw_usage,
            input_tokens: usage.input_tokens,
            complete_input_tokens: Some(usage.input_tokens),
            output_tokens: usage.output_tokens,
            total_tokens: Some(usage.total_tokens),
            cached_tokens,
            cache_write_tokens,
            reasoning_tokens: usage
                .output_tokens_details
                .and_then(|details| details.reasoning_tokens),
        }
    }
}
#[derive(Deserialize)]
pub(crate) struct ResponsesResponse {
    pub(crate) id: String,
    pub(crate) status: String,
    pub(crate) output: Vec<serde_json::Value>,
    pub(crate) usage: Option<ResponseUsage>,
    error: Option<ResponseApiError>,
    incomplete_details: Option<ResponseIncompleteDetails>,
    #[serde(skip)]
    pub(crate) raw: serde_json::Value,
    /// The validated retry-after hint for a terminal response: nested
    /// `error.headers["retry-after"]` when it PARSES as a valid hint,
    /// otherwise the event root's (supplemented in `stream.rs`). Lives
    /// in this typed side channel only — never written into `raw`, so a
    /// successful response's history copy and a failure's diagnostic
    /// stay exactly what the server sent.
    #[serde(skip)]
    pub(crate) retry_after_hint: Option<String>,
}

#[derive(Deserialize)]
struct ResponseApiError {
    code: String,
    message: String,
}

#[derive(Deserialize)]
struct ResponseIncompleteDetails {
    reason: String,
}

impl ResponsesResponse {
    pub(crate) fn model_response(&self) -> Result<ModelResponse, ModelError> {
        let reject = |reason: String| {
            ModelError::response(
                format!(
                    "Responses response {} ({}): {}",
                    self.id, self.status, reason
                ),
                self.raw.clone(),
                self.usage.clone().map(ModelUsage::from),
            )
        };
        if self.status != "completed" || self.error.is_some() || self.incomplete_details.is_some() {
            let detail = if let Some(error) = &self.error {
                format!("{}: {}", error.code, error.message)
            } else if let Some(details) = &self.incomplete_details {
                details.reason.clone()
            } else {
                String::from("expected a completed foreground response")
            };
            let partial_text: String = self
                .output
                .iter()
                .filter_map(|item| item.get("content").and_then(serde_json::Value::as_array))
                .flatten()
                .filter_map(|part| part.get("text").and_then(serde_json::Value::as_str))
                .collect();
            let preview: String = partial_text.chars().take(2000).collect();
            let detail = if preview.is_empty() {
                detail
            } else {
                format!("{detail}\nPartial output (not a final answer):\n{preview}")
            };
            return Err(reject(detail));
        }
        if self.output.iter().any(|item| {
            item.get("type").and_then(serde_json::Value::as_str) == Some("function_call")
        }) && self.status != "completed"
        {
            return Err(reject("function call output is not complete".into()));
        }
        model_response_from_output(&self.output).map_err(|error| reject(error.to_string()))
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponsesOutputItem {
    Message {
        content: Vec<ResponsesContentPart>,
        role: String,
        phase: Option<String>,
    },
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
    },
    Reasoning,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponsesContentPart {
    OutputText {
        text: String,
    },
    Refusal {
        refusal: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponsesResultContent {
    InputText {
        #[serde(rename = "text")]
        _text: String,
    },
    InputImage {
        image_url: Option<String>,
        file_id: Option<String>,
        detail: Option<ImageDetail>,
    },
    InputFile {
        file_id: Option<String>,
        file_data: Option<String>,
        file_url: Option<String>,
        #[serde(rename = "filename")]
        _filename: Option<String>,
        #[serde(rename = "detail")]
        _detail: Option<FileDetail>,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ImageDetail {
    Auto,
    Low,
    High,
    Original,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum FileDetail {
    Auto,
    Low,
    High,
}

fn validate_responses_result_content(content: &serde_json::Value) -> Result<(), ContextError> {
    let parts: Vec<ResponsesResultContent> =
        serde_json::from_value(content.clone()).map_err(|error| {
            ContextError::InvalidMessage(format!("invalid native Responses tool result: {error}"))
        })?;
    for part in parts {
        let valid = match part {
            ResponsesResultContent::InputText { .. } => true,
            ResponsesResultContent::InputImage {
                image_url,
                file_id,
                detail,
            } => {
                let _ = detail;
                [image_url, file_id]
                    .iter()
                    .any(|value| value.as_ref().is_some_and(|value| !value.is_empty()))
            }
            ResponsesResultContent::InputFile {
                file_id,
                file_data,
                file_url,
                ..
            } => [file_id, file_data, file_url]
                .iter()
                .any(|value| value.as_ref().is_some_and(|value| !value.is_empty())),
        };
        if !valid {
            return Err(ContextError::InvalidMessage(
                "native Responses image/file result requires a source".into(),
            ));
        }
    }
    Ok(())
}

pub(crate) fn context_message_from_responses_item(
    id: MessageId,
    raw_item: serde_json::Value,
) -> Result<ContextMessage, ContextError> {
    let mut result_formats = serde_json::Map::new();
    let item_type = raw_item
        .get("type")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let (role, blocks) = match item_type.as_deref() {
        Some("function_call") => {
            let name = raw_item
                .get("name")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    ContextError::InvalidMessage(
                        "function call is missing string field `name`".into(),
                    )
                })?;
            let call_id = raw_item
                .get("call_id")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    ContextError::InvalidMessage(
                        "function call is missing string field `call_id`".into(),
                    )
                })?;
            let arguments = raw_item
                .get("arguments")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    ContextError::InvalidMessage(
                        "function call is missing string field `arguments`".into(),
                    )
                })?;
            let input = serde_json::from_str(arguments).map_err(|error| {
                ContextError::InvalidMessage(format!(
                    "function call arguments are not valid JSON: {error}"
                ))
            })?;
            (
                ContextRole::Assistant,
                vec![CanonicalBlock::ToolUse {
                    name: name.into(),
                    call_id: call_id.into(),
                    input,
                }],
            )
        }
        Some("function_call_output") => {
            let call_id = raw_item
                .get("call_id")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    ContextError::InvalidMessage(
                        "function call output is missing string field `call_id`".into(),
                    )
                })?;
            let content = raw_item.get("output").cloned().ok_or_else(|| {
                ContextError::InvalidMessage("function call output is missing `output`".into())
            })?;
            if content.is_array() {
                validate_responses_result_content(&content)?;
                result_formats.insert(call_id.into(), serde_json::json!("openai_responses"));
            } else if !content.is_string() {
                return Err(ContextError::InvalidMessage(
                    "Responses tool output must be a string or native content array".into(),
                ));
            }
            (
                ContextRole::Tool,
                vec![CanonicalBlock::ToolResult {
                    call_id: call_id.into(),
                    content,
                    is_error: None,
                }],
            )
        }
        Some("reasoning") => (
            ContextRole::Assistant,
            vec![CanonicalBlock::Opaque {
                kind: "thinking".into(),
                payload: raw_item.clone(),
            }],
        ),
        Some(_) if raw_item.get("role").is_none() => (
            ContextRole::Assistant,
            vec![CanonicalBlock::Opaque {
                kind: item_type.clone().unwrap_or_else(|| "unknown".into()),
                payload: raw_item.clone(),
            }],
        ),
        _ => {
            let role = match raw_item.get("role").and_then(serde_json::Value::as_str) {
                Some("user") => ContextRole::User,
                Some("assistant") => ContextRole::Assistant,
                Some("system") => ContextRole::System,
                Some(other) => {
                    return Err(ContextError::InvalidMessage(format!(
                        "unsupported role `{other}`"
                    )));
                }
                None => {
                    return Err(ContextError::InvalidMessage(
                        "missing string field `role`".into(),
                    ));
                }
            };
            let content = raw_item.get("content").ok_or_else(|| {
                ContextError::InvalidMessage("message is missing `content`".into())
            })?;
            let mut blocks = Vec::new();
            match content {
                serde_json::Value::String(text) => {
                    blocks.push(CanonicalBlock::Text { text: text.clone() })
                }
                serde_json::Value::Array(parts) => {
                    for part in parts {
                        let part_type = part
                            .get("type")
                            .and_then(serde_json::Value::as_str)
                            .ok_or_else(|| {
                                ContextError::InvalidMessage(
                                    "message content part is missing string field `type`".into(),
                                )
                            })?;
                        match part_type {
                            "output_text" | "input_text" => {
                                let text = part
                                    .get("text")
                                    .and_then(serde_json::Value::as_str)
                                    .ok_or_else(|| {
                                        ContextError::InvalidMessage(
                                            "output_text part is missing string field `text`"
                                                .into(),
                                        )
                                    })?;
                                blocks.push(CanonicalBlock::Text { text: text.into() });
                            }
                            "refusal" => {
                                let text = part
                                    .get("refusal")
                                    .and_then(serde_json::Value::as_str)
                                    .ok_or_else(|| {
                                        ContextError::InvalidMessage(
                                            "refusal part is missing string field `refusal`".into(),
                                        )
                                    })?;
                                blocks.push(CanonicalBlock::Text { text: text.into() });
                            }
                            "reasoning" => blocks.push(CanonicalBlock::Opaque {
                                kind: "thinking".into(),
                                payload: part.clone(),
                            }),
                            other => blocks.push(CanonicalBlock::Opaque {
                                kind: other.into(),
                                payload: part.clone(),
                            }),
                        }
                    }
                }
                _ => {
                    return Err(ContextError::InvalidMessage(
                        "message `content` must be a string or array".into(),
                    ));
                }
            }
            if blocks.is_empty() {
                return Err(ContextError::InvalidMessage(
                    "message content must contain at least one canonical block".into(),
                ));
            }
            (role, blocks)
        }
    };
    let mut metadata = serde_json::Map::new();
    if !result_formats.is_empty() {
        metadata.insert("tool_result_content_format".into(), result_formats.into());
    }
    if let Some(phase) = raw_item.get("phase").and_then(serde_json::Value::as_str) {
        metadata.insert("phase".into(), serde_json::json!(phase));
    }
    if raw_item
        .get("content")
        .and_then(serde_json::Value::as_array)
        .map_or(false, |parts| {
            parts
                .iter()
                .any(|part| part.get("type").and_then(serde_json::Value::as_str) == Some("refusal"))
        })
    {
        metadata.insert("refusal".into(), serde_json::json!(true));
    }
    let phase = serde_json::from_value::<Option<String>>(
        raw_item
            .get("phase")
            .cloned()
            .unwrap_or(serde_json::Value::Null),
    )
    .map_err(|error| ContextError::InvalidMessage(format!("invalid assistant phase: {error}")))?;
    if phase
        .as_deref()
        .is_some_and(|phase| !matches!(phase, "commentary" | "final_answer"))
    {
        return Err(ContextError::InvalidMessage(
            "unsupported assistant phase".into(),
        ));
    }
    let parts = raw_item
        .get("content")
        .and_then(serde_json::Value::as_array);
    let block_metadata = blocks
        .iter()
        .enumerate()
        .map(|(index, _)| ResponsesBlockMetadata {
            phase: phase.clone(),
            refusal: parts
                .and_then(|parts| parts.get(index))
                .is_some_and(|part| {
                    part.get("type").and_then(serde_json::Value::as_str) == Some("refusal")
                }),
        })
        .collect::<Vec<_>>();
    metadata.insert(
        "block_metadata".into(),
        serde_json::to_value(block_metadata)
            .map_err(|error| ContextError::Serialization(error.to_string()))?,
    );
    Ok(ContextMessage {
        // Historical protocol imports do not establish user authorization.
        origin: if role == ContextRole::Assistant {
            crate::context::Origin::ModelOutput
        } else {
            crate::context::Origin::Legacy
        },
        id,
        role,
        blocks,
        provenance: Some(ContextProvenance {
            provider: "openai_responses".into(),
            item_type,
        }),
        raw_payload: Some(raw_item),
        metadata,
    })
}

pub(crate) fn context_messages_from_responses_items(
    start_sequence: u64,
    raw_items: &[serde_json::Value],
) -> Result<Vec<ContextMessage>, ContextError> {
    let is_assistant_turn_item = |item: &serde_json::Value| {
        matches!(
            item.get("type").and_then(serde_json::Value::as_str),
            Some("function_call" | "reasoning")
        ) || item.get("role").and_then(serde_json::Value::as_str) == Some("assistant")
    };
    let mut records = Vec::new();
    let mut index = 0usize;
    while index < raw_items.len() {
        let sequence =
            start_sequence
                .checked_add(u64::try_from(records.len()).map_err(|_| {
                    ContextError::InvalidMessage("message sequence overflow".into())
                })?)
                .ok_or_else(|| ContextError::InvalidMessage("message sequence overflow".into()))?;
        if is_assistant_turn_item(&raw_items[index]) {
            let mut blocks = Vec::new();
            let mut raw_group = Vec::new();
            let mut metadata = serde_json::Map::new();
            let mut block_metadata = Vec::new();
            while index < raw_items.len() && is_assistant_turn_item(&raw_items[index]) {
                let raw = raw_items[index].clone();
                let record =
                    context_message_from_responses_item(MessageId::new(sequence), raw.clone())?;
                block_metadata.extend(responses_block_metadata(&record)?);
                blocks.extend(record.blocks);
                metadata.extend(record.metadata.into_iter().filter(|(key, _)| {
                    !matches!(key.as_str(), "phase" | "refusal" | "block_metadata")
                }));
                raw_group.push(raw);
                index += 1;
            }
            metadata.insert(
                "block_metadata".into(),
                serde_json::to_value(block_metadata)
                    .map_err(|error| ContextError::Serialization(error.to_string()))?,
            );
            records.push(ContextMessage {
                origin: crate::context::Origin::ModelOutput,
                id: MessageId::new(sequence),
                role: ContextRole::Assistant,
                blocks,
                provenance: Some(ContextProvenance {
                    provider: "openai_responses".into(),
                    item_type: Some("assistant_turn".into()),
                }),
                raw_payload: Some(serde_json::Value::Array(raw_group)),
                metadata,
            });
        } else {
            records.push(context_message_from_responses_item(
                MessageId::new(sequence),
                raw_items[index].clone(),
            )?);
            index += 1;
        }
    }
    Ok(records)
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
struct ResponsesBlockMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    phase: Option<String>,
    #[serde(default)]
    refusal: bool,
}

fn responses_block_metadata(
    record: &ContextMessage,
) -> Result<Vec<ResponsesBlockMetadata>, ContextError> {
    let metadata = if let Some(value) = record.metadata.get("block_metadata") {
        serde_json::from_value::<Vec<ResponsesBlockMetadata>>(value.clone()).map_err(|error| {
            ContextError::InvalidMessage(format!("invalid block metadata: {error}"))
        })?
    } else if !record.has_text() {
        vec![
            ResponsesBlockMetadata {
                phase: None,
                refusal: false
            };
            record.blocks.len()
        ]
    } else if record
        .provenance
        .as_ref()
        .is_some_and(|source| source.provider == "openai_responses")
        && let Some(raw) = &record.raw_payload
    {
        // Recover per-block semantics from the saved native records without rewriting history.
        let raw_items = if let Some(group) = raw.as_array() {
            group.as_slice()
        } else {
            std::slice::from_ref(raw)
        };
        let mut metadata = Vec::new();
        for raw_item in raw_items {
            let imported = context_message_from_responses_item(record.id, raw_item.clone())?;
            metadata.extend(responses_block_metadata(&imported)?);
        }
        if raw.is_object() && raw.get("phase").is_none() {
            let phase = serde_json::from_value::<Option<String>>(
                record
                    .metadata
                    .get("phase")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            )
            .map_err(|error| {
                ContextError::InvalidMessage(format!("invalid legacy assistant phase: {error}"))
            })?;
            for block in &mut metadata {
                block.phase = phase.clone();
            }
        }
        metadata
    } else {
        let legacy: ResponsesBlockMetadata = serde_json::from_value(serde_json::Value::Object(
            record.metadata.clone(),
        ))
        .map_err(|error| {
            ContextError::InvalidMessage(format!("invalid legacy text metadata: {error}"))
        })?;
        vec![legacy; record.blocks.len()]
    };
    if metadata.len() != record.blocks.len() {
        return Err(ContextError::InvalidMessage(
            "block metadata count does not match canonical blocks".into(),
        ));
    }
    for block in &metadata {
        if block
            .phase
            .as_deref()
            .is_some_and(|phase| !matches!(phase, "commentary" | "final_answer"))
        {
            return Err(ContextError::InvalidMessage(
                "unsupported assistant phase in block metadata".into(),
            ));
        }
    }
    Ok(metadata)
}

pub(crate) fn responses_input_from_canonical(
    records: &[ContextMessage],
) -> Result<Vec<serde_json::Value>, ContextError> {
    responses_input_with_clock(records, &crate::context::clock::SystemClock)
}

pub(crate) fn responses_input_with_clock(
    records: &[ContextMessage],
    clock: &dyn crate::context::clock::Clock,
) -> Result<Vec<serde_json::Value>, ContextError> {
    let mut input = Vec::new();
    // Index of the open wire user message that adjacent user records join.
    let mut open_user: Option<usize> = None;
    for record in records {
        record.validate_canonical()?;
        if record.role != ContextRole::User {
            open_user = None;
        }
        if record.role == ContextRole::Assistant
            && record
                .metadata
                .get("native_turn_untouched")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
            && record
                .provenance
                .as_ref()
                .is_some_and(|source| source.provider == "openai_responses")
            && let Some(raw) = &record.raw_payload
        {
            match raw {
                serde_json::Value::Array(items) => input.extend(items.iter().cloned()),
                serde_json::Value::Object(_) => input.push(raw.clone()),
                _ => {
                    return Err(ContextError::InvalidMessage(
                        "native response group must be an object or item array".into(),
                    ));
                }
            }
            continue;
        }
        let mut time_marker = crate::context::clock::user_marker(record, clock);
        let block_metadata = responses_block_metadata(record)?;
        for (block, block_metadata) in record.blocks.iter().zip(block_metadata) {
            match block {
                CanonicalBlock::Text { text } => {
                    let marker_ref = record.metadata.get("message_ref").and_then(serde_json::Value::as_str).ok_or_else(|| ContextError::InvalidMessage(format!("canonical record {} is missing prepared message_ref", record.id.value())))?;
                    let native_turn = record.role == ContextRole::Assistant
                        && record.metadata.get("native_turn_untouched")
                            .and_then(serde_json::Value::as_bool) == Some(true)
                        && record.provenance.as_ref()
                            .is_some_and(|source| source.provider == "openai_responses");
                    let marker = if native_turn {
                        String::new()
                    } else {
                        format!("[{marker_ref}]\n")
                    };
                    let role = match record.role { ContextRole::User => "user", ContextRole::Assistant => "assistant", ContextRole::System => "system", ContextRole::Tool => return Err(ContextError::InvalidMessage("text block cannot use tool role".into())) };
                    if record.role == ContextRole::User && !block_metadata.refusal && block_metadata.phase.is_none() {
                        // Adjacent user records form one message; content is
                        // always an input_text array, time marker first.
                        let mut parts = Vec::new();
                        if let Some(time_marker) = time_marker.take() {
                            parts.push(serde_json::json!({"type":"input_text", "text":time_marker}));
                        }
                        parts.push(serde_json::json!({"type":"input_text", "text":format!("{}{}", marker, text)}));
                        match open_user {
                            Some(index) => input[index]["content"].as_array_mut().ok_or_else(|| ContextError::InvalidMessage("merged user message content must be an array".into()))?.extend(parts),
                            None => {
                                input.push(serde_json::json!({"type":"message","role":"user","content":parts}));
                                open_user = Some(input.len() - 1);
                            }
                        }
                        continue;
                    }
                    open_user = None;
                    let mut item = if block_metadata.refusal {
                        serde_json::json!({"type":"message","role":role,"content":[{"type":"refusal","refusal":format!("{}{}", marker, text)}]})
                    } else {
                        serde_json::json!({"type":"message","role":role,"content":format!("{}{}", marker, text)})
                    };
                    if let Some(time_marker) = time_marker.take() {
                        item["content"] = serde_json::json!([
                            {"type":"input_text", "text":time_marker},
                            {"type":"input_text", "text":format!("{}{}", marker, text)}
                        ]);
                    }
                    if let Some(phase) = block_metadata.phase { item["phase"] = phase.into(); }
                    input.push(item);
                }
                CanonicalBlock::ToolUse { name, call_id, input: arguments } => input.push(serde_json::json!({"type":"function_call","call_id":call_id,"name":name,"arguments":crate::context::exchange::tool_arguments(arguments)?})),
                CanonicalBlock::ToolResult { call_id, content, is_error } => {
                    let native = record.has_native_tool_result_content(call_id, content, "openai_responses")?;
                    if native { validate_responses_result_content(content)?; }
                    // Responses conveys execution errors in output content.
                    let output = if *is_error == Some(true) {
                        serde_json::Value::String(serde_json::to_string(&serde_json::json!({"ruagent_tool_result_version":1,"is_error":true,"content":content}))
                            .map_err(|e| ContextError::Serialization(e.to_string()))?)
                    } else if native {
                        content.clone()
                    } else if let Some(text) = content.as_str() {
                        serde_json::Value::String(text.to_owned())
                    } else {
                        serde_json::Value::String(serde_json::to_string(content).map_err(|e| ContextError::Serialization(e.to_string()))?)
                    };
                    let value = serde_json::json!({"type":"function_call_output","call_id":call_id,"output":output});
                    input.push(value);
                }
                CanonicalBlock::Summary { topic, summary } => {
                    let block_id = record.metadata.get("block_id").and_then(serde_json::Value::as_str).unwrap_or("unknown");
                    let start_ref = record.metadata.get("start_ref").and_then(serde_json::Value::as_str).unwrap_or("unknown");
                    let end_ref = record.metadata.get("end_ref").and_then(serde_json::Value::as_str).unwrap_or("unknown");
                    // The summary is a user message on the wire: it joins the
                    // open user carrier or opens one, so later user text
                    // stays in order behind it.
                    let part = serde_json::json!({"type":"input_text","text":crate::model::wire::anthropic::summary_text(block_id, start_ref, end_ref, topic, summary)});
                    match open_user {
                        Some(index) => input[index]["content"].as_array_mut().ok_or_else(|| ContextError::InvalidMessage("merged user message content must be an array".into()))?.push(part),
                        None => {
                            input.push(serde_json::json!({"type":"message","role":"user","content":[part]}));
                            open_user = Some(input.len() - 1);
                        }
                    }
                }
                CanonicalBlock::Opaque { kind, payload } if kind == "thinking" || kind == "redacted_thinking" => {
                    if record.provenance.as_ref().is_some_and(|p| p.provider == "openai_responses")
                        && payload.get("type").and_then(serde_json::Value::as_str) == Some("reasoning") {
                        input.push(payload.clone());
                    }
                }
                CanonicalBlock::Opaque { kind, .. } => return Err(ContextError::InvalidMessage(format!("opaque canonical block `{kind}` cannot be projected to Responses"))),
            }
        }
    }
    Ok(input)
}

/// Case-insensitive `retry-after` lookup in a JSON headers object; the
/// value may be a string or a bare number (seconds).
pub(crate) fn retry_after_header_value(headers: &serde_json::Value) -> Option<String> {
    let object = headers.as_object()?;
    let (_, value) = object
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))?;
    match value {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Number(number) => number.as_u64().map(|seconds| seconds.to_string()),
        _ => None,
    }
}

/// Validity is parseability as delta-seconds or HTTP-date, nothing
/// more. `parse_retry_after` does the real epoch math at receipt time.
fn valid_retry_after(value: &str) -> bool {
    crate::model::parse_retry_after(value, 0).is_some()
}

pub(crate) fn parse_response(body: &str) -> Result<ResponsesResponse, ModelError> {
    let raw: serde_json::Value = serde_json::from_str(body).map_err(|error| {
        ModelError::response(
            format!("failed to decode Responses API JSON: {error}"),
            serde_json::Value::String(body.to_owned()),
            None,
        )
    })?;
    let mut response =
        serde_json::from_value::<ResponsesResponse>(raw.clone()).map_err(|error| {
            let usage = raw
                .get("usage")
                .cloned()
                .and_then(|usage| serde_json::from_value::<ResponseUsage>(usage).ok())
                .map(ModelUsage::from);
            ModelError::response(
                format!("invalid Responses API envelope: {error}"),
                raw.clone(),
                usage,
            )
        })?;
    // Nested hint first, VALIDATED: an `error.headers` object that
    // carries no parseable retry-after does not veto the event root's
    // valid hint (merged in `stream.rs` only when this is None).
    response.retry_after_hint = raw
        .get("error")
        .and_then(|error| error.get("headers"))
        .and_then(retry_after_header_value)
        .filter(|value| valid_retry_after(value));
    response.raw = raw;
    Ok(response)
}

pub(crate) fn model_response_from_output(
    output: &[serde_json::Value],
) -> Result<ModelResponse, ModelError> {
    let mut tool_calls = Vec::new();
    let mut answer = String::new();
    let mut commentary = String::new();
    let mut refusal = String::new();

    for value in output {
        if let Some(status) = value.get("status").filter(|value| !value.is_null()) {
            if status.as_str() != Some("completed") {
                return Err(ModelError::Serialization(format!(
                    "output item is not completed: {status}"
                )));
            }
        }
        let item = match serde_json::from_value::<ResponsesOutputItem>(value.clone()) {
            Ok(item) => item,
            Err(error) => {
                return Err(ModelError::Serialization(format!(
                    "failed to decode Response output item: {}",
                    error
                )));
            }
        };
        match item {
            ResponsesOutputItem::FunctionCall {
                call_id,
                name,
                arguments,
            } => {
                if call_id.trim().is_empty()
                    || name.trim().is_empty()
                    || tool_calls.iter().any(|call: &ToolCall| call.id == call_id)
                {
                    return Err(ModelError::Serialization(String::from(
                        "invalid or duplicate function call identity",
                    )));
                }
                tool_calls.push(ToolCall {
                    id: call_id,
                    name,
                    arguments,
                });
            }
            ResponsesOutputItem::Message {
                content,
                role,
                phase,
            } => {
                if role != "assistant" {
                    return Err(ModelError::Serialization(String::from(
                        "response message role must be assistant",
                    )));
                }
                if content.is_empty() {
                    return Err(ModelError::Serialization(String::from(
                        "response message has no content parts",
                    )));
                }
                let text_target = match phase.as_deref() {
                    Some("commentary") => &mut commentary,
                    Some("final_answer") | None => &mut answer,
                    Some(unknown) => {
                        return Err(ModelError::Serialization(format!(
                            "unknown assistant phase: {unknown}"
                        )));
                    }
                };
                for part in content {
                    match part {
                        ResponsesContentPart::OutputText { text } => {
                            text_target.push_str(&text);
                        }
                        ResponsesContentPart::Refusal { refusal: text } => refusal.push_str(&text),
                        ResponsesContentPart::Other => {
                            return Err(ModelError::Serialization(String::from(
                                "unsupported response message content type",
                            )));
                        }
                    }
                }
            }
            ResponsesOutputItem::Reasoning => {}
            ResponsesOutputItem::Other => {
                return Err(ModelError::Serialization(format!(
                    "unsupported Responses output item type: {}",
                    value["type"]
                )));
            }
        }
    }
    if !refusal.is_empty() {
        if !tool_calls.is_empty() {
            return Err(ModelError::Serialization(String::from(
                "response mixes refusal with function calls",
            )));
        }
        return Ok(ModelResponse::Refusal(refusal));
    }
    if !tool_calls.is_empty() {
        return Ok(ModelResponse::ToolCalls(tool_calls));
    }
    if answer.is_empty() {
        if !commentary.is_empty() {
            return Ok(ModelResponse::Commentary(commentary));
        }
        return Err(ModelError::UnexpectedMessage);
    }
    Ok(ModelResponse::FinalAnswer(answer))
}

pub(crate) fn estimate_request_input_tokens(request: &ResponsesRequest) -> Result<u64, ModelError> {
    crate::context::budget::estimate(&serde_json::json!({
        "instructions": request.instructions,
        "tools": request.tools,
        "input": request.input}))
    .map_err(|error| {
        ModelError::Serialization(format!(
            "failed to encode input for token estimate: {error}"
        ))
    })
}

pub(crate) fn responses_input_with_context_status(
    projected_input: &[serde_json::Value],
    status_text: &str,
) -> Vec<serde_json::Value> {
    let mut input = projected_input.to_vec();

    input.push(serde_json::json!({
        "role": "developer",
        "content": status_text
    }));

    input
}
