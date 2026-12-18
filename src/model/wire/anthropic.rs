use crate::context::exchange::{ToolCall, tool_input_object};
use crate::context::{CanonicalBlock, ContextMessage, ContextRole, MessageId};
use crate::model::ModelError;
use crate::model::wire::tools::ToolDefinition;
use crate::model::{ModelProgress, ModelUsage};
use serde::{Deserialize, Serialize};
pub(crate) const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Placeholder first user message when the projected history does not start
/// with a user message (Anthropic requires a user message first).
pub(crate) const HISTORY_CARRIER_TEXT: &str = "<history>Saved session history follows.</history>";

/// Prepends the historical-system block and the memory snapshot to the
/// front of the message list while preserving strict user/assistant
/// alternation: both become the first text blocks of the first user
/// message, IN THAT ORDER; if the first message is not a user they form
/// one synthetic user message together; if neither exists and the first
/// message is not a user, the bare carrier goes in. Never two adjacent
/// same-role messages — the send path and the forecast share this one
/// implementation so they cannot drift apart.
pub(crate) fn prepend_front(
    messages: &mut Vec<serde_json::Value>,
    historical_system: &str,
    snapshot: Option<&str>,
) -> Result<(), String> {
    let mut front: Vec<serde_json::Value> = Vec::new();
    if !historical_system.is_empty() {
        front.push(serde_json::json!({"type":"text","text":history_block_text(historical_system)}));
    }
    if let Some(snapshot) = snapshot {
        front.push(serde_json::json!({"type":"text","text":snapshot}));
    }
    if front.is_empty() {
        if messages
            .first()
            .is_some_and(|message| message["role"] != "user")
        {
            messages.insert(
                0,
                serde_json::json!({"role":"user","content":[{
                    "type":"text","text":HISTORY_CARRIER_TEXT}]}),
            );
        }
        return Ok(());
    }
    if let Some(first) = messages.first_mut().filter(|m| m["role"] == "user") {
        let content = first["content"]
            .as_array_mut()
            .ok_or_else(|| "canonical user content must be blocks".to_string())?;
        let mut merged = front;
        merged.append(content);
        *content = merged;
    } else {
        messages.insert(0, serde_json::json!({"role":"user","content":front}));
    }
    Ok(())
}

/// Historical system text carried as the first user message.
pub(crate) fn history_block_text(historical_system: &str) -> String {
    format!("<history>\n{historical_system}\n</history>")
}

/// Outer text of a compressed range summary (both protocols).
pub(crate) fn summary_text(
    block_id: &str,
    start_ref: &str,
    end_ref: &str,
    topic: &str,
    summary: &str,
) -> String {
    format!(
        "<history block_id={block_id} start_ref={start_ref} end_ref={end_ref}>\n{topic}\n{summary}\n</history>"
    )
}

/// How assistant thinking blocks are stripped for one projection. The
/// decision order is: `foreign_cutoff` first (unconditional), then
/// `keep_enabled` (exempts BOTH `strip_all` and the compression waterline
/// `cutoff`), then `strip_all` or `cutoff`.
///
/// `cutoff` is the compression waterline: every record at or below it
/// loses its thinking/redacted_thinking blocks, which is the legal
/// continuous strip from the front. `strip_all` is the restricted
/// (compression-only) request shape. When the request's thinking
/// parameter is `enabled` (budget mode of older models) both of these
/// are exempted entirely, because those models require the tool-turn
/// thinking back.
///
/// `foreign_cutoff` is the line of the newest cross-upstream
/// (non-Anthropic) model output: everything at or below it loses its
/// thinking UNCONDITIONALLY — it is checked before `keep_enabled`, so it
/// applies in every mode, `enabled` included. Crossing providers or
/// relays can make old thinking signatures fail validation at some
/// upstreams, so a switched-back Anthropic projection uniformly strips
/// the pre-switch blocks by this line rather than negotiating per
/// upstream. `enabled` exempts only the compression stripping
/// (`cutoff`/`strip_all`), never the foreign line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ThinkingStrip {
    /// The compression waterline; `keep_enabled` exempts this line and
    /// `strip_all`, nothing else.
    pub(crate) cutoff: Option<MessageId>,
    /// Restricted-request strip; exempted by `keep_enabled` together with
    /// the compression waterline.
    pub(crate) strip_all: bool,
    pub(crate) keep_enabled: bool,
    /// The cross-upstream output line: checked BEFORE `keep_enabled`, so
    /// it applies in every mode — `keep_enabled` never shields it.
    pub(crate) foreign_cutoff: Option<MessageId>,
}
impl ThinkingStrip {
    pub(crate) const NONE: Self = Self {
        cutoff: None,
        strip_all: false,
        keep_enabled: false,
        foreign_cutoff: None,
    };
    pub(crate) fn strips(&self, id: MessageId) -> bool {
        // The foreign-output line is checked first and applies in every
        // mode — enabled mode keeps no pre-switch thinking either: after
        // crossing providers or relays, some upstreams reject foreign
        // thinking signatures, so the switch-back policy strips them
        // uniformly.
        if self
            .foreign_cutoff
            .is_some_and(|cutoff| id.value() <= cutoff.value())
        {
            return true;
        }
        if self.keep_enabled {
            return false;
        }
        self.strip_all
            || self
                .cutoff
                .is_some_and(|cutoff| id.value() <= cutoff.value())
    }
}

/// Runtime data is a separate text block after all tool results, never inside
/// a tool_result. This wire carrier does not change its internal provenance.
pub(crate) fn append_runtime_tail(
    messages: &mut Vec<serde_json::Value>,
    tail: &str,
) -> Result<(), ModelError> {
    // A server-tool continuation has a stricter wire contract: only client
    // tool_result blocks may follow it. Never hide real text to meet it.
    if let Some(assistant) = messages.iter().rposition(|m| m["role"] == "assistant") {
        let mut pending = std::collections::HashSet::new();
        for message in &messages[assistant..] {
            if let Some(blocks) = message["content"].as_array() {
                for block in blocks {
                    if block["type"] == "server_tool_use" {
                        if let Some(id) = block["id"].as_str() {
                            pending.insert(id);
                        }
                    } else if block["type"]
                        .as_str()
                        .is_some_and(|t| t.ends_with("tool_result"))
                        && let Some(id) = block["tool_use_id"].as_str()
                    {
                        pending.remove(id);
                    }
                }
            }
        }
        if !pending.is_empty() {
            for message in &messages[assistant + 1..] {
                if !message["content"]
                    .as_array()
                    .is_some_and(|blocks| blocks.iter().all(|b| b["type"] == "tool_result"))
                {
                    let message = "pending server tool requires only tool_result blocks; original text was not removed";
                    return Err(ModelError::Serialization(message.into()));
                }
            }
            return Ok(());
        }
    }
    let block = serde_json::json!({"type":"text","text":tail});
    if let Some(last) = messages.last_mut().filter(|m| m["role"] == "user") {
        if let Some(text) = last["content"].as_str() {
            last["content"] = serde_json::json!([{"type":"text","text":text}]);
        }
        let content = last
            .get_mut("content")
            .and_then(serde_json::Value::as_array_mut)
            .ok_or_else(|| {
                ModelError::Serialization("user content must be text or a block array".into())
            })?;
        content.push(block);
    } else {
        messages.push(serde_json::json!({"role":"user","content":[block]}));
    }
    Ok(())
}
#[derive(Serialize)]
pub(crate) struct MessagesRequest {
    pub(crate) model: String,
    pub(crate) max_tokens: u64,
    pub(crate) system: Vec<serde_json::Value>,
    pub(crate) messages: Vec<serde_json::Value>,
    pub(crate) tools: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) thinking: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tool_choice: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) stop_sequences: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) top_k: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) metadata: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) output_config: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) service_tier: Option<String>,
    pub(crate) stream: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct MessagesUsage {
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
    #[serde(default)]
    pub(crate) cache_read_input_tokens: Option<u64>,
    #[serde(default)]
    pub(crate) cache_creation_input_tokens: Option<u64>,
    #[serde(default)]
    pub(crate) thinking_tokens: Option<u64>,
    #[serde(flatten)]
    pub(crate) extra: serde_json::Map<String, serde_json::Value>,
}
impl From<MessagesUsage> for ModelUsage {
    fn from(u: MessagesUsage) -> Self {
        let raw_usage = Some(serde_json::to_value(&u).expect("usage fields serialize infallibly"));
        Self {
            raw_usage,
            input_tokens: u.input_tokens,
            complete_input_tokens: u
                .cache_read_input_tokens
                .zip(u.cache_creation_input_tokens)
                .and_then(|(read, created)| u.input_tokens.checked_add(read)?.checked_add(created)),
            output_tokens: u.output_tokens,
            total_tokens: u
                .cache_read_input_tokens
                .zip(u.cache_creation_input_tokens)
                .and_then(|(read, created)| {
                    u.input_tokens
                        .checked_add(read)?
                        .checked_add(created)?
                        .checked_add(u.output_tokens)
                }),
            cached_tokens: u.cache_read_input_tokens,
            cache_write_tokens: u.cache_creation_input_tokens,
            reasoning_tokens: u.thinking_tokens,
        }
    }
}
#[derive(Clone, Debug)]
pub(crate) enum ContentBlock {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    Thinking {
        thinking: String,
        signature: Option<String>,
    },
    RedactedThinking {
        data: String,
    },
    Unsupported(serde_json::Value),
}
impl<'de> Deserialize<'de> for ContentBlock {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(d)?;
        match raw.get("type").and_then(|v| v.as_str()) {
            Some("text") => Ok(Self::Text {
                text: raw
                    .get("text")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| serde::de::Error::custom("text block missing text"))?
                    .into(),
            }),
            Some("tool_use") => Ok(Self::ToolUse {
                id: raw
                    .get("id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| serde::de::Error::custom("tool_use missing id"))?
                    .into(),
                name: raw
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| serde::de::Error::custom("tool_use missing name"))?
                    .into(),
                input: raw
                    .get("input")
                    .cloned()
                    .ok_or_else(|| serde::de::Error::custom("tool_use missing input"))?,
            }),
            Some("thinking") => Ok(Self::Thinking {
                thinking: raw
                    .get("thinking")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| serde::de::Error::custom("thinking block missing thinking"))?
                    .into(),
                signature: raw
                    .get("signature")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned),
            }),
            Some("redacted_thinking") => Ok(Self::RedactedThinking {
                data: raw
                    .get("data")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        serde::de::Error::custom("redacted_thinking block missing data")
                    })?
                    .into(),
            }),
            _ => Ok(Self::Unsupported(raw)),
        }
    }
}
impl Serialize for ContentBlock {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Text { text } => serde_json::json!({"type":"text","text":text}).serialize(s),
            Self::ToolUse { id, name, input } => {
                serde_json::json!({"type":"tool_use","id":id,"name":name,"input":input})
                    .serialize(s)
            }
            Self::Thinking {
                thinking,
                signature,
            } => serde_json::json!({"type":"thinking","thinking":thinking,"signature":signature})
                .serialize(s),
            Self::RedactedThinking { data } => {
                serde_json::json!({"type":"redacted_thinking","data":data}).serialize(s)
            }
            Self::Unsupported(raw) => raw.serialize(s),
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct MessagesResponse {
    pub(crate) id: String,
    pub(crate) role: String,
    pub(crate) content: Vec<ContentBlock>,
    pub(crate) stop_reason: Option<String>,
    pub(crate) usage: Option<MessagesUsage>,
    #[serde(flatten)]
    pub(crate) extra: serde_json::Map<String, serde_json::Value>,
}
impl MessagesResponse {
    pub(crate) fn usage_model(&self) -> Option<ModelUsage> {
        self.usage.clone().map(Into::into)
    }
    pub(crate) fn model_response(
        &self,
    ) -> Result<(crate::context::exchange::ModelResponse, Vec<ContextMessage>), ModelError> {
        if self.id.trim().is_empty() {
            return Err(self.err("message id must be non-empty"));
        }
        if self.role != "assistant" {
            return Err(self.err("message role must be assistant"));
        }
        let stop = self
            .stop_reason
            .as_deref()
            .ok_or_else(|| self.err("missing stop_reason"))?;
        if !matches!(
            stop,
            "end_turn" | "max_tokens" | "stop_sequence" | "tool_use" | "refusal" | "pause_turn"
        ) {
            return Err(self.err(format!("unknown stop_reason `{stop}`")));
        }
        if stop == "pause_turn" {
            return Err(
                self.err("pause_turn requires server-tool continuation, which is unsupported")
            );
        }
        if stop == "max_tokens" {
            return Err(self.err("stop_reason=max_tokens indicates truncation; response is not executable or committable"));
        }
        let mut text = String::new();
        let mut calls = Vec::new();
        let mut seen_call_ids = std::collections::HashSet::new();
        let mut blocks = Vec::new();
        for b in &self.content {
            match b {
                ContentBlock::Text { text: t } => {
                    text.push_str(t);
                    blocks.push(CanonicalBlock::Text { text: t.clone() });
                }
                ContentBlock::Thinking {
                    thinking,
                    signature,
                } => {
                    if signature.as_deref().is_none_or(str::is_empty) {
                        return Err(self.err("thinking requires a signature"));
                    }
                    blocks.push(CanonicalBlock::Opaque { kind: "thinking".into(), payload: serde_json::json!({"type":"thinking","thinking":thinking,"signature":signature}) });
                }
                ContentBlock::RedactedThinking { data } => {
                    if data.is_empty() {
                        return Err(self.err("redacted_thinking requires data"));
                    }
                    blocks.push(CanonicalBlock::Opaque {
                        kind: "redacted_thinking".into(),
                        payload: serde_json::json!({"type":"redacted_thinking","data":data}),
                    });
                }
                ContentBlock::ToolUse { id, name, input } => {
                    if id.trim().is_empty()
                        || name.trim().is_empty()
                        || input.is_null()
                        || !input.is_object()
                        || !seen_call_ids.insert(id.clone())
                    {
                        return Err(
                            self.err("tool_use requires non-empty id/name and object input")
                        );
                    }
                    calls.push(ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: serde_json::to_string(input)
                            .map_err(|e| self.err(e.to_string()))?,
                    });
                    blocks.push(CanonicalBlock::ToolUse {
                        name: name.clone(),
                        call_id: id.clone(),
                        input: input.clone(),
                    });
                }
                ContentBlock::Unsupported(_) => {
                    return Err(self.err("unsupported Anthropic content block"));
                }
            }
        }
        if blocks.is_empty() {
            return Err(self.err("message content is empty"));
        }
        if stop == "tool_use" && calls.is_empty() {
            return Err(self.err("stop_reason=tool_use requires at least one tool_use block"));
        }
        if stop != "tool_use" && !calls.is_empty() {
            return Err(self.err(format!(
                "stop_reason={stop} cannot accompany tool_use blocks"
            )));
        }
        let mut raw_payload = serde_json::to_value(self).unwrap_or_default();
        if let Some(usage) = raw_payload.get_mut("usage") {
            *usage = crate::model::typed_usage(usage);
        }
        let record = ContextMessage {
            origin: crate::context::Origin::ModelOutput,
            id: MessageId::new(0),
            role: ContextRole::Assistant,
            blocks,
            provenance: Some(crate::context::ContextProvenance {
                provider: "anthropic_messages".into(),
                item_type: Some("message".into()),
            }),
            raw_payload: Some(raw_payload),
            metadata: Default::default(),
        };
        Ok((
            if stop == "refusal" {
                crate::context::exchange::ModelResponse::Refusal(text)
            } else if calls.is_empty() {
                crate::context::exchange::ModelResponse::FinalAnswer(text)
            } else {
                crate::context::exchange::ModelResponse::ToolCalls(calls)
            },
            vec![record],
        ))
    }
    fn err(&self, s: impl Into<String>) -> ModelError {
        ModelError::response(
            format!("Anthropic response {}: {}", self.id, s.into()),
            serde_json::to_value(self).unwrap_or_default(),
            self.usage_model(),
        )
    }
}
fn text(s: String) -> serde_json::Value {
    serde_json::json!({"type":"text","text":s})
}
fn marked_text(record: &ContextMessage, value: &str) -> Result<serde_json::Value, ModelError> {
    let reference = record
        .metadata
        .get("message_ref")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            ModelError::Serialization(format!(
                "canonical record {} is missing prepared message_ref",
                record.id.value()
            ))
        })?;
    Ok(text(format!("[{reference}]\n{value}")))
}
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResultContent {
    Text {
        #[serde(rename = "text")]
        _text: String,
    },
    Image {
        source: ResultSource,
    },
    Document {
        source: ResultSource,
    },
    SearchResult {
        #[serde(rename = "source")]
        _source: String,
        #[serde(rename = "title")]
        _title: String,
        #[serde(rename = "content")]
        _content: Vec<ResultText>,
    },
}

#[derive(Deserialize)]
struct ResultText {
    #[serde(rename = "type")]
    _kind: TextKind,
    #[serde(rename = "text")]
    _text: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum TextKind {
    Text,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResultSource {
    Base64 { media_type: String, data: String },
    Url { url: String },
    File { file_id: String },
    Text { media_type: String, data: String },
    Content { content: serde_json::Value },
}

fn validate_anthropic_result_content(content: &serde_json::Value) -> Result<(), ModelError> {
    let parts: Vec<ResultContent> = serde_json::from_value(content.clone()).map_err(|error| {
        ModelError::Serialization(format!("invalid native Anthropic tool result: {error}"))
    })?;
    for part in parts {
        let (source, image) = match part {
            ResultContent::Text { .. } | ResultContent::SearchResult { .. } => continue,
            ResultContent::Image { source } => (source, true),
            ResultContent::Document { source } => (source, false),
        };
        let valid = match source {
            ResultSource::Base64 { media_type, data } => {
                !data.is_empty()
                    && if image {
                        matches!(
                            media_type.as_str(),
                            "image/jpeg" | "image/png" | "image/gif" | "image/webp"
                        )
                    } else {
                        media_type == "application/pdf"
                    }
            }
            ResultSource::Url { url } => !url.is_empty(),
            ResultSource::File { file_id } => image && !file_id.is_empty(),
            ResultSource::Text { media_type, data } => {
                !image && media_type == "text/plain" && !data.is_empty()
            }
            ResultSource::Content { content } if !image => {
                if !content.is_string() {
                    let nested: Vec<ResultContent> = serde_json::from_value(content.clone())
                        .map_err(|error| {
                            ModelError::Serialization(format!("invalid document content: {error}"))
                        })?;
                    if nested.iter().any(|part| {
                        !matches!(
                            part,
                            ResultContent::Text { .. } | ResultContent::Image { .. }
                        )
                    }) {
                        return Err(ModelError::Serialization(
                            "document content supports text and image blocks".into(),
                        ));
                    }
                    validate_anthropic_result_content(&content)?;
                }
                true
            }
            _ => false,
        };
        if !valid {
            return Err(ModelError::Serialization(
                "invalid native Anthropic image/document source".into(),
            ));
        }
    }
    Ok(())
}

fn result(
    record: &ContextMessage,
    call_id: &str,
    v: &serde_json::Value,
) -> Result<serde_json::Value, ModelError> {
    if record
        .has_native_tool_result_content(call_id, v, "anthropic_messages")
        .map_err(|error| ModelError::Serialization(error.to_string()))?
    {
        validate_anthropic_result_content(v)?;
        return Ok(v.clone());
    }
    match v {
        serde_json::Value::String(_) => Ok(v.clone()),
        x => serde_json::to_string(x)
            .map(serde_json::Value::String)
            .map_err(|e| ModelError::Serialization(e.to_string())),
    }
}

pub(crate) fn anthropic_context(
    rs: &[ContextMessage],
) -> Result<(String, Vec<serde_json::Value>), ModelError> {
    anthropic_context_with_clock(
        rs,
        &crate::context::clock::SystemClock,
        &ThinkingStrip::NONE,
    )
}
pub(crate) fn anthropic_context_with_clock(
    rs: &[ContextMessage],
    clock: &dyn crate::context::clock::Clock,
    strip: &ThinkingStrip,
) -> Result<(String, Vec<serde_json::Value>), ModelError> {
    context_with_pending_tail(rs, clock, false, strip)
}
/// Measurement only: retain real, incomplete trailing tool groups without
/// inventing results. The normal send projection remains strictly paired.
pub(crate) fn anthropic_pending_context_with_clock(
    rs: &[ContextMessage],
    clock: &dyn crate::context::clock::Clock,
    strip: &ThinkingStrip,
) -> Result<(String, Vec<serde_json::Value>), ModelError> {
    context_with_pending_tail(rs, clock, true, strip)
}
fn context_with_pending_tail(
    rs: &[ContextMessage],
    clock: &dyn crate::context::clock::Clock,
    allow_pending_tail: bool,
    strip: &ThinkingStrip,
) -> Result<(String, Vec<serde_json::Value>), ModelError> {
    let mut system = String::new();
    let mut conversation = Vec::new();
    for record in rs {
        if record.role == ContextRole::System {
            record
                .validate_canonical()
                .map_err(|e| ModelError::Serialization(e.to_string()))?;
            for block in &record.blocks {
                let CanonicalBlock::Text { text: value } = block else {
                    return Err(ModelError::Serialization("unsupported system block".into()));
                };
                let marked = marked_text(record, value)?;
                if !system.is_empty() {
                    system.push_str("\n\n");
                }
                system.push_str(
                    marked["text"].as_str().ok_or_else(|| {
                        ModelError::Serialization("system text is missing".into())
                    })?,
                );
            }
        } else {
            conversation.push(record.clone());
        }
    }
    let messages = if allow_pending_tail {
        messages_with_pending_tail(&conversation, clock, true, strip)?
    } else {
        anthropic_messages_with_clock(&conversation, clock, strip)?
    };
    Ok((system, messages))
}
pub(crate) fn anthropic_messages_with_clock(
    rs: &[ContextMessage],
    clock: &dyn crate::context::clock::Clock,
    strip: &ThinkingStrip,
) -> Result<Vec<serde_json::Value>, ModelError> {
    messages_with_pending_tail(rs, clock, false, strip)
}
fn messages_with_pending_tail(
    rs: &[ContextMessage],
    clock: &dyn crate::context::clock::Clock,
    allow_pending_tail: bool,
    strip: &ThinkingStrip,
) -> Result<Vec<serde_json::Value>, ModelError> {
    // Strict alternation: every user-side wire content (tool results, user
    // text, summary texts) is pushed through one choke point. When the last
    // wire message is already a user message, content joins its array, with
    // tool_result blocks kept ahead of any text as the wire contract requires.
    fn push_user_blocks(
        out: &mut Vec<serde_json::Value>,
        blocks: Vec<serde_json::Value>,
    ) -> Result<(), ModelError> {
        if blocks.is_empty() {
            return Ok(());
        }
        // Invariant: tool_result blocks are pushed right after their
        // assistant message, which always opens a fresh user carrier — so
        // a merge into an existing user message only ever receives trailing
        // text blocks, and plain extend preserves the legal order.
        if let Some(last) = out.last_mut().filter(|m| m["role"] == "user") {
            if let Some(text) = last["content"].as_str() {
                let text = text.to_owned();
                last["content"] = serde_json::json!([{"type":"text","text":text}]);
            }
            let content = last["content"].as_array_mut().ok_or_else(|| {
                ModelError::Serialization("user content must be text or a block array".into())
            })?;
            content.extend(blocks);
        } else {
            out.push(serde_json::json!({"role":"user","content":blocks}));
        }
        Ok(())
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < rs.len() {
        let r = &rs[i];
        r.validate_canonical()
            .map_err(|e| ModelError::Serialization(e.to_string()))?;
        let has_unknown_opaque = r.blocks.iter().any(|b| matches!(b, CanonicalBlock::Opaque { kind, .. } if kind != "thinking" && kind != "redacted_thinking" && kind != "refusal"));
        if has_unknown_opaque {
            return Err(ModelError::Serialization(format!(
                "canonical record {} contains opaque content that cannot be projected to Anthropic Messages",
                r.id.value()
            )));
        }
        match r.role {
            ContextRole::User => {
                // Adjacent user records become one wire message through the
                // merger; each keeps its own time marker and reference
                // marker, in order. Summary blocks are rendered as a plain
                // history text without any marker prefix (the context map
                // recognizes the tag at the start of the text).
                let mut c = Vec::new();
                let mut next = i;
                while next < rs.len() && rs[next].role == ContextRole::User {
                    let r = &rs[next];
                    r.validate_canonical()
                        .map_err(|e| ModelError::Serialization(e.to_string()))?;
                    if r.blocks
                        .iter()
                        .any(|b| matches!(b, CanonicalBlock::Summary { .. }))
                    {
                        // A summary carrier gets no time or reference marker.
                    } else if let Some(marker) = crate::context::clock::user_marker(r, clock) {
                        c.push(text(marker));
                    }
                    for b in &r.blocks {
                        match b {
                            CanonicalBlock::Text { text: t } => c.push(marked_text(r, t)?),
                            CanonicalBlock::Summary { topic, summary } => {
                                let block_id = r
                                    .metadata
                                    .get("block_id")
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or("unknown");
                                let start_ref = r
                                    .metadata
                                    .get("start_ref")
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or("unknown");
                                let end_ref = r
                                    .metadata
                                    .get("end_ref")
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or("unknown");
                                c.push(text(summary_text(
                                    block_id, start_ref, end_ref, topic, summary,
                                )));
                            }
                            _ => {
                                return Err(ModelError::Serialization(
                                    "unsupported user block".into(),
                                ));
                            }
                        }
                    }
                    next += 1;
                }
                push_user_blocks(&mut out, c)?;
                i = next
            }
            ContextRole::Assistant => {
                let mut c = Vec::new();
                let mut next = i;
                while next < rs.len() && rs[next].role == ContextRole::Assistant {
                    let r = &rs[next];
                    r.validate_canonical()
                        .map_err(|e| ModelError::Serialization(e.to_string()))?;
                    let strip_this = strip.strips(r.id);
                    for b in &r.blocks {
                        match b {
                            CanonicalBlock::Text { text: t } => {
                                if r.provenance
                                    .as_ref()
                                    .is_some_and(|p| p.provider == "anthropic_messages")
                                {
                                    c.push(text(t.clone()));
                                } else {
                                    c.push(marked_text(r, t)?);
                                }
                            }
                            CanonicalBlock::ToolUse {
                                name,
                                call_id,
                                input,
                            } => {
                                let input = tool_input_object(input)
                                    .map_err(|e| ModelError::Serialization(e.to_string()))?;
                                c.push(serde_json::json!({"type":"tool_use","id":call_id,"name":name,"input":input}));
                            }
                            CanonicalBlock::Opaque { kind, payload }
                                if kind == "thinking" || kind == "redacted_thinking" =>
                            {
                                // The waterline strip removes these blocks
                                // entirely; everything else continues.
                                if strip_this {
                                    continue;
                                }
                                if r.provenance
                                    .as_ref()
                                    .is_some_and(|p| p.provider == "openai_responses")
                                    && payload.get("type").and_then(serde_json::Value::as_str)
                                        == Some("reasoning")
                                {
                                    continue;
                                }
                                let block: ContentBlock = serde_json::from_value(payload.clone())
                                    .map_err(|e| {
                                    ModelError::Serialization(format!(
                                        "invalid native thinking block: {e}"
                                    ))
                                })?;
                                match block {
                                    ContentBlock::Thinking {
                                        signature: Some(ref signature),
                                        ..
                                    } if !signature.is_empty() && kind == "thinking" => {
                                        c.push(payload.clone())
                                    }
                                    ContentBlock::RedactedThinking { ref data }
                                        if !data.is_empty() && kind == "redacted_thinking" =>
                                    {
                                        c.push(payload.clone())
                                    }
                                    _ => {
                                        return Err(ModelError::Serialization(
                                            "thinking blocks require native signed content".into(),
                                        ));
                                    }
                                }
                            }
                            CanonicalBlock::Opaque { kind, payload } if kind == "refusal" => {
                                let refusal = payload["refusal"]
                                    .as_str()
                                    .or_else(|| payload["text"].as_str())
                                    .unwrap_or("refusal");
                                c.push(marked_text(r, refusal)?);
                            }
                            _ => {
                                return Err(ModelError::Serialization(
                                    "unsupported assistant block".into(),
                                ));
                            }
                        }
                    }
                    next += 1;
                }
                let has = c.iter().any(|x| x["type"] == "tool_use");
                if c.is_empty() {
                    // A record stripped down to nothing leaves no wire
                    // message at all; the user merger keeps strict
                    // alternation on both sides.
                    i = next;
                    continue;
                }
                if has {
                    let mut j = next;
                    let mut results = Vec::new();
                    while j < rs.len() && rs[j].role == ContextRole::Tool {
                        rs[j]
                            .validate_canonical()
                            .map_err(|e| ModelError::Serialization(e.to_string()))?;
                        for b in &rs[j].blocks {
                            if let CanonicalBlock::ToolResult {
                                call_id,
                                content,
                                is_error,
                            } = b
                            {
                                let mut block = serde_json::json!({"type":"tool_result","tool_use_id":call_id,"content":result(&rs[j], call_id, content)?});
                                if let Some(is_error) = is_error {
                                    block["is_error"] = serde_json::json!(is_error);
                                }
                                results.push(block);
                            } else {
                                return Err(ModelError::Serialization(
                                    "tool role contains unsupported block".into(),
                                ));
                            }
                        }
                        j += 1
                    }
                    let expected = c
                        .iter()
                        .filter(|b| b["type"] == "tool_use")
                        .filter_map(|b| b["id"].as_str())
                        .collect::<std::collections::HashSet<_>>();
                    let actual = results
                        .iter()
                        .filter_map(|v| v.get("tool_use_id").and_then(|x| x.as_str()))
                        .collect::<std::collections::HashSet<_>>();
                    let complete = expected == actual;
                    let measurable_tail =
                        allow_pending_tail && j == rs.len() && actual.is_subset(&expected);
                    if c.iter().filter(|b| b["type"] == "tool_use").count() != expected.len()
                        || results.len() != actual.len()
                        || (!complete && !measurable_tail)
                    {
                        return Err(ModelError::Serialization(
                            "assistant tool_use ids and tool_result ids do not match".into(),
                        ));
                    }
                    out.push(serde_json::json!({"role":"assistant","content":c}));
                    if !results.is_empty() {
                        push_user_blocks(&mut out, results)?;
                    }
                    i = j
                } else {
                    out.push(serde_json::json!({"role":"assistant","content":c}));
                    i = next
                }
            }
            ContextRole::System => {
                return Err(ModelError::Serialization(
                    "system canonical records are not projected into Anthropic messages".into(),
                ));
            }
            ContextRole::Tool => {
                return Err(ModelError::Serialization(
                    "orphan tool result cannot be projected".into(),
                ));
            }
        }
    }
    Ok(out)
}
pub(crate) fn anthropic_tools(ts: &[ToolDefinition]) -> Result<Vec<serde_json::Value>, ModelError> {
    ts.iter()
        .map(|tool| {
            let input_schema = serde_json::to_value(&tool.parameters)
                .map_err(|error| ModelError::Serialization(error.to_string()))?;
            Ok(serde_json::json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": input_schema,
            }))
        })
        .collect()
}
#[derive(Default)]
pub(crate) struct ClaudeSse {
    buf: Vec<u8>,
    data: Vec<Vec<u8>>,
    event: Option<String>,
    response: Option<MessagesResponse>,
    blocks: std::collections::BTreeMap<usize, Accum>,
    usage: Option<MessagesUsage>,
    last_event: Option<String>,
    last_raw: Option<serde_json::Value>,
    response_id: Option<String>,
    events_received: usize,
    saw_message_delta: bool,
    stopped: bool,
}
#[derive(Clone)]
enum Accum {
    Thinking {
        thinking: String,
        signature: String,
        closed: bool,
    },
    RedactedThinking {
        data: String,
        closed: bool,
    },
    Text {
        text: String,
        closed: bool,
    },
    Tool {
        id: String,
        name: String,
        initial_input: Option<serde_json::Value>,
        json: String,
        closed: bool,
    },
}
const MAX_SSE_EVENT_BYTES: usize = 1024 * 1024;
impl ClaudeSse {
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<Option<MessagesResponse>, ModelError> {
        self.push_with_progress(bytes, &mut |_| {})
    }
    pub(crate) fn push_with_progress(
        &mut self,
        bytes: &[u8],
        progress: &mut dyn FnMut(ModelProgress),
    ) -> Result<Option<MessagesResponse>, ModelError> {
        self.buf.extend_from_slice(bytes);
        while let Some(pos) = self.buf.iter().position(|b| *b == b'\n' || *b == b'\r') {
            if self.buf[pos] == b'\r' && pos + 1 == self.buf.len() {
                break;
            }
            let line = self.buf.drain(..pos).collect::<Vec<_>>();
            let first = self.buf[0];
            self.buf.remove(0);
            if first == b'\r' && self.buf.first() == Some(&b'\n') {
                self.buf.remove(0);
            }
            self.line(&line, progress)?;
        }
        if self.buf.len() > MAX_SSE_EVENT_BYTES {
            return Err(self.fail("SSE line exceeds size limit", None));
        }
        if self.stopped {
            return self.assembled_response().map(Some);
        }
        Ok(None)
    }
    pub(crate) fn interrupted(&self, detail: impl Into<String>) -> ModelError {
        self.fail(detail, None)
    }
    fn fail(&self, detail: impl Into<String>, raw: Option<serde_json::Value>) -> ModelError {
        ModelError::response(
            format!(
                "Anthropic stream error: {}; response_id={:?}; events_received={}; last_event={:?}",
                detail.into(),
                self.response_id,
                self.events_received,
                self.last_event
            ),
            serde_json::json!({"response_id":self.response_id,"events_received":self.events_received,"last_event":self.last_event,"raw_event":raw.or_else(||self.last_raw.clone()).unwrap_or(serde_json::Value::Null)}),
            self.usage.clone().map(Into::into),
        )
    }
    fn dispatch(&mut self, progress: &mut dyn FnMut(ModelProgress)) -> Result<(), ModelError> {
        if self.data.is_empty() {
            self.event = None;
            return Ok(());
        }
        let event = self.event.take().unwrap_or_default();
        // Skip known heartbeat events that do not require a JSON payload.
        if matches!(event.as_str(), "keepalive" | "ping") {
            self.data.clear();
            return Ok(());
        }
        let bytes = self
            .data
            .drain(..)
            .enumerate()
            .flat_map(|(i, part)| {
                let mut out = if i == 0 { Vec::new() } else { vec![b'\n'] };
                out.extend(part);
                out
            })
            .collect::<Vec<_>>();
        let raw: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| {
            self.fail(
                format!("invalid JSON in event `{event}`: {e}"),
                Some(serde_json::Value::String(
                    String::from_utf8_lossy(&bytes).into_owned(),
                )),
            )
        })?;
        // An event without an SSE name is identified by its JSON type.
        let event = if event.is_empty() {
            raw.get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned()
        } else {
            event
        };
        if matches!(event.as_str(), "keepalive" | "ping") {
            return Ok(());
        }
        self.events_received += 1;
        self.last_event = Some(event.clone());
        self.last_raw = Some(raw.clone());
        if let Some(kind) = raw.get("type").and_then(serde_json::Value::as_str)
            && kind != event
        {
            return Err(self.fail(
                format!("SSE event `{event}` disagrees with JSON type `{kind}`"),
                Some(raw),
            ));
        }
        if event == "ping" {
            return Ok(());
        }
        if event == "error" {
            let kind = raw["error"]["type"].as_str().unwrap_or("unknown");
            let message = raw["error"]["message"]
                .as_str()
                .unwrap_or("unstructured API error");
            // `error_kind` is a pure addition for structured retry
            // classification; the human-readable text stays unchanged.
            return Err(self.fail_kind(
                format!("provider emitted {kind}: {message}"),
                Some(raw.clone()),
                kind,
            ));
        }
        self.handle_event(&event, raw, progress)
    }
    fn line(
        &mut self,
        line: &[u8],
        progress: &mut dyn FnMut(ModelProgress),
    ) -> Result<(), ModelError> {
        if line.is_empty() {
            return self.dispatch(progress);
        }
        if line
            .len()
            .saturating_add(self.data.iter().map(Vec::len).sum::<usize>())
            > MAX_SSE_EVENT_BYTES
        {
            return Err(self.fail("SSE event exceeds size limit", None));
        }
        let line = if self.events_received == 0 && self.event.is_none() && self.data.is_empty() {
            line.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(line)
        } else {
            line
        };
        if line.first() == Some(&b':') {
            return Ok(());
        }
        if let Some(rest) = line.strip_prefix(b"event:") {
            if self.event.is_some() {
                return Err(self.fail("duplicate event field before dispatch", None));
            }
            self.event = Some(String::from_utf8_lossy(rest).trim().into());
            return Ok(());
        }
        if let Some(rest) = line.strip_prefix(b"data:") {
            let rest = rest.strip_prefix(b" ").unwrap_or(rest);
            let n = self.data.iter().map(Vec::len).sum::<usize>() + rest.len();
            if n > MAX_SSE_EVENT_BYTES {
                return Err(self.fail("SSE event exceeds size limit", None));
            }
            self.data.push(rest.to_vec());
            return Ok(());
        }
        Ok(())
    }
    fn handle_event(
        &mut self,
        event: &str,
        raw: serde_json::Value,
        progress: &mut dyn FnMut(ModelProgress),
    ) -> Result<(), ModelError> {
        match event {
            "message_start" => {
                if self.response.is_some() || self.stopped {
                    return Err(self.fail("duplicate or out-of-order message_start", Some(raw)));
                }
                let message = raw
                    .get("message")
                    .cloned()
                    .ok_or_else(|| self.fail("message_start missing message", Some(raw.clone())))?;
                let parsed: MessagesResponse = serde_json::from_value(message).map_err(|e| {
                    self.fail(format!("invalid message_start: {e}"), Some(raw.clone()))
                })?;
                if parsed.id.trim().is_empty() {
                    return Err(self.fail("message_start has empty id", Some(raw)));
                }
                if parsed.role != "assistant"
                    || !parsed.content.is_empty()
                    || parsed.stop_reason.is_some()
                {
                    return Err(self.fail(
                        "invalid message_start role, content, or stop_reason",
                        Some(raw),
                    ));
                }
                self.response_id = Some(parsed.id.clone());
                self.usage = parsed.usage.clone();
                self.response = Some(parsed);
                progress(ModelProgress::Started {
                    response_id: self.response_id.clone().unwrap(),
                });
            }
            "content_block_start" => {
                if self.response.is_none() || self.stopped || self.saw_message_delta {
                    return Err(self.fail("content_block_start before message_start, after message_delta, or after message_stop",Some(raw)));
                }
                let index = raw["index"].as_u64().ok_or_else(|| {
                    self.fail("content_block_start missing index", Some(raw.clone()))
                })? as usize;
                if index != self.blocks.len() {
                    return Err(self.fail("content block indices must be contiguous", Some(raw)));
                }
                if self.blocks.contains_key(&index) {
                    return Err(self.fail(
                        format!("duplicate content_block_start index {index}"),
                        Some(raw),
                    ));
                }
                let b = &raw["content_block"];
                match b["type"].as_str() {
                    Some("text") => {
                        self.blocks.insert(
                            index,
                            Accum::Text {
                                text: b["text"].as_str().unwrap_or("").into(),
                                closed: false,
                            },
                        );
                    }
                    Some("thinking") => {
                        let thinking = b["thinking"].as_str().unwrap_or("").to_owned();
                        progress(ModelProgress::TextDelta {
                            kind: crate::model::ModelTextKind::Reasoning,
                            delta: thinking.clone(),
                            block: Some(crate::model::TextBlockId {
                                output: index as u64,
                                content: 0,
                            }),
                        });
                        self.blocks.insert(
                            index,
                            Accum::Thinking {
                                thinking,
                                signature: b["signature"].as_str().unwrap_or("").into(),
                                closed: false,
                            },
                        );
                    }
                    Some("redacted_thinking") => {
                        let data =
                            b["data"]
                                .as_str()
                                .filter(|s| !s.is_empty())
                                .ok_or_else(|| {
                                    self.fail("redacted_thinking missing data", Some(raw.clone()))
                                })?;
                        self.blocks.insert(
                            index,
                            Accum::RedactedThinking {
                                data: data.into(),
                                closed: false,
                            },
                        );
                    }
                    Some("tool_use") => {
                        let id = b["id"]
                            .as_str()
                            .filter(|x| !x.trim().is_empty())
                            .ok_or_else(|| self.fail("tool_use missing id", Some(raw.clone())))?;
                        let name = b["name"]
                            .as_str()
                            .filter(|x| !x.trim().is_empty())
                            .ok_or_else(|| self.fail("tool_use missing name", Some(raw.clone())))?;
                        self.blocks.insert(
                            index,
                            Accum::Tool {
                                id: id.into(),
                                name: name.into(),
                                initial_input: b.get("input").cloned(),
                                json: String::new(),
                                closed: false,
                            },
                        );
                    }
                    Some(k) => {
                        return Err(
                            self.fail(format!("unsupported content block type `{k}`"), Some(raw))
                        );
                    }
                    None => return Err(self.fail("content block type missing", Some(raw))),
                }
            }
            "content_block_delta" => {
                if self.stopped || self.saw_message_delta {
                    return Err(self.fail("content delta after message completion", Some(raw)));
                }
                let index = raw["index"].as_u64().ok_or_else(|| {
                    self.fail("content_block_delta missing index", Some(raw.clone()))
                })? as usize;
                let d = &raw["delta"];
                let kind = d["type"]
                    .as_str()
                    .ok_or_else(|| self.fail("content delta type missing", Some(raw.clone())))?;
                if !self.blocks.contains_key(&index) {
                    return Err(self.fail(
                        format!("delta for unopened block {index}"),
                        Some(raw.clone()),
                    ));
                }
                let text_delta = d["text"].as_str();
                let json_delta = d["partial_json"].as_str();
                if kind == "text_delta" && text_delta.is_none() {
                    return Err(self.fail("text_delta missing text", Some(raw.clone())));
                }
                if kind == "input_json_delta" && json_delta.is_none() {
                    return Err(
                        self.fail("input_json_delta missing partial_json", Some(raw.clone()))
                    );
                }
                if kind == "thinking_delta" && d["thinking"].as_str().is_none()
                    || kind == "signature_delta" && d["signature"].as_str().is_none()
                {
                    return Err(
                        self.fail("thinking/signature delta missing string", Some(raw.clone()))
                    );
                }
                let block = self.blocks.get_mut(&index).expect("checked block index");
                match (block, kind) {
                    (Accum::Text { text, closed }, "text_delta") if !*closed => {
                        let v = text_delta.expect("validated text delta");
                        text.push_str(v);
                        progress(ModelProgress::TextDelta {
                            kind: crate::model::ModelTextKind::Answer,
                            delta: v.into(),
                            block: Some(crate::model::TextBlockId {
                                output: index as u64,
                                content: 0,
                            }),
                        });
                    }
                    (
                        Accum::Thinking {
                            thinking, closed, ..
                        },
                        "thinking_delta",
                    ) if !*closed => {
                        let delta = d["thinking"].as_str().unwrap();
                        thinking.push_str(delta);
                        progress(ModelProgress::TextDelta {
                            kind: crate::model::ModelTextKind::Reasoning,
                            delta: delta.into(),
                            block: Some(crate::model::TextBlockId {
                                output: index as u64,
                                content: 0,
                            }),
                        });
                    }
                    (
                        Accum::Thinking {
                            signature, closed, ..
                        },
                        "signature_delta",
                    ) if !*closed => {
                        signature.push_str(d["signature"].as_str().unwrap());
                    }
                    (Accum::Tool { json, closed, .. }, "input_json_delta") if !*closed => {
                        let v = json_delta.expect("validated input JSON delta");
                        json.push_str(v);
                    }
                    _ => {
                        return Err(self.fail(
                            format!("delta for closed or mismatched block {index}"),
                            Some(raw),
                        ));
                    }
                }
            }
            "content_block_stop" => {
                let index = raw["index"].as_u64().ok_or_else(|| {
                    self.fail("content_block_stop missing index", Some(raw.clone()))
                })? as usize;
                if !self.blocks.contains_key(&index) {
                    return Err(self.fail(
                        format!("stop for unopened block {index}"),
                        Some(raw.clone()),
                    ));
                }
                let b = self.blocks.get_mut(&index).expect("checked block index");
                match b {
                    Accum::Text { closed, .. }
                    | Accum::Tool { closed, .. }
                    | Accum::Thinking { closed, .. }
                    | Accum::RedactedThinking { closed, .. }
                        if !*closed =>
                    {
                        *closed = true
                    }
                    _ => return Err(self.fail("duplicate content_block_stop", Some(raw))),
                }
            }
            "message_delta" => {
                if self.response.is_none()
                    || self.stopped
                    || self.blocks.values().any(|b| match b {
                        Accum::Text { closed, .. }
                        | Accum::Tool { closed, .. }
                        | Accum::Thinking { closed, .. }
                        | Accum::RedactedThinking { closed, .. } => !*closed,
                    })
                {
                    return Err(
                        self.fail("message_delta out of order or with open block", Some(raw))
                    );
                }
                self.saw_message_delta = true;
                if let Some(r) = self.response.as_mut() {
                    if let Some(s) = raw["delta"]["stop_reason"].as_str() {
                        r.stop_reason = Some(s.into());
                    }
                    if let Some(stop_sequence) = raw["delta"].get("stop_sequence") {
                        r.extra
                            .insert("stop_sequence".into(), stop_sequence.clone());
                    }
                }
                if let Some(u) = raw.get("usage") {
                    let out = u["output_tokens"].as_u64().ok_or_else(|| {
                        self.fail(
                            "message_delta usage missing output_tokens",
                            Some(raw.clone()),
                        )
                    })?;
                    let old = self.usage.clone().unwrap_or(MessagesUsage {
                        input_tokens: 0,
                        output_tokens: 0,
                        cache_read_input_tokens: None,
                        cache_creation_input_tokens: None,
                        thinking_tokens: None,
                        extra: Default::default(),
                    });
                    // The counts in `message_delta` are cumulative: one it carries
                    // replaces the `message_start` one (some gateways only count here).
                    let count = |field: &str| match u.get(field) {
                        None | Some(serde_json::Value::Null) => Ok(None),
                        Some(value) => value.as_u64().map(Some).ok_or_else(|| {
                            self.fail(
                                format!("message_delta usage has an invalid {field}"),
                                Some(raw.clone()),
                            )
                        }),
                    };
                    let input = count("input_tokens")?;
                    let cache_read = count("cache_read_input_tokens")?;
                    let cache_creation = count("cache_creation_input_tokens")?;
                    let mut extra = old.extra;
                    if let Some(fields) = u.as_object() {
                        for (key, value) in fields {
                            if !matches!(
                                key.as_str(),
                                "input_tokens"
                                    | "output_tokens"
                                    | "cache_read_input_tokens"
                                    | "cache_creation_input_tokens"
                                    | "thinking_tokens"
                            ) {
                                extra.insert(key.clone(), value.clone());
                            }
                        }
                    }
                    self.usage = Some(MessagesUsage {
                        extra,
                        thinking_tokens: u["thinking_tokens"].as_u64().or(old.thinking_tokens),
                        input_tokens: input.unwrap_or(old.input_tokens),
                        output_tokens: out,
                        cache_read_input_tokens: cache_read.or(old.cache_read_input_tokens),
                        cache_creation_input_tokens: cache_creation
                            .or(old.cache_creation_input_tokens),
                    });
                }
            }
            "message_stop" => {
                if self.response.is_none()
                    || self.stopped
                    || !self.saw_message_delta
                    || self.blocks.values().any(|b| match b {
                        Accum::Text { closed, .. }
                        | Accum::Tool { closed, .. }
                        | Accum::Thinking { closed, .. }
                        | Accum::RedactedThinking { closed, .. } => !*closed,
                    })
                {
                    return Err(
                        self.fail("message_stop out of order or with open block", Some(raw))
                    );
                }
                self.stopped = true;
            }
            _ => {
                // Forward-compatible provider events are recorded in diagnostics and ignored.
            }
        }
        Ok(())
    }
    fn assembled_response(&self) -> Result<MessagesResponse, ModelError> {
        let mut response = self
            .response
            .clone()
            .ok_or_else(|| self.fail("missing message_start", None))?;
        response.content = self
            .blocks
            .values()
            .cloned()
            .map(|b| match b {
                Accum::Text { text, closed: true } => Ok(ContentBlock::Text { text }),
                Accum::Thinking {
                    thinking,
                    signature,
                    closed: true,
                } => Ok(ContentBlock::Thinking {
                    thinking,
                    signature: Some(signature),
                }),
                Accum::RedactedThinking { data, closed: true } => {
                    Ok(ContentBlock::RedactedThinking { data })
                }
                Accum::Tool {
                    id,
                    name,
                    initial_input,
                    json,
                    closed: true,
                } => {
                    let input = if json.is_empty() {
                        initial_input.ok_or_else(|| self.fail("tool_use missing input", None))?
                    } else {
                        serde_json::from_str(&json).map_err(|e| {
                            self.fail(format!("invalid complete tool input JSON: {e}"), None)
                        })?
                    };
                    if !input.is_object() {
                        return Err(self.fail("tool input must be an object", None));
                    }
                    Ok(ContentBlock::ToolUse { id, name, input })
                }
                _ => Err(self.fail("open content block at EOF", None)),
            })
            .collect::<Result<Vec<_>, _>>()?;
        response.usage = self.usage.clone();
        Ok(response)
    }
    /// Like `fail`, with the provider error type additionally at the
    /// diagnostic's top level for structured classification.
    fn fail_kind(
        &self,
        detail: impl Into<String>,
        raw: Option<serde_json::Value>,
        kind: &str,
    ) -> ModelError {
        ModelError::response(
            format!(
                "Anthropic stream error: {}; response_id={:?}; events_received={}; last_event={:?}",
                detail.into(),
                self.response_id,
                self.events_received,
                self.last_event
            ),
            serde_json::json!({"response_id":self.response_id,"events_received":self.events_received,"last_event":self.last_event,"error_kind":kind,"raw_event":raw.or_else(||self.last_raw.clone()).unwrap_or(serde_json::Value::Null)}),
            self.usage.clone().map(Into::into),
        )
    }

    /// Like `fail`, with `"eof": true` in the diagnostic: the error is a
    /// TRUNCATION (the connection ended mid-protocol), which the retry
    /// classifier treats as transient — unlike the same structural
    /// condition reported by a complete stream, which is a protocol
    /// violation and terminal.
    fn fail_eof(&self, detail: impl Into<String>) -> ModelError {
        ModelError::response(
            format!(
                "Anthropic stream error: {}; response_id={:?}; events_received={}; last_event={:?}",
                detail.into(),
                self.response_id,
                self.events_received,
                self.last_event
            ),
            serde_json::json!({"response_id":self.response_id,"events_received":self.events_received,"last_event":self.last_event,"eof":true,"raw_event":self.last_raw.clone().unwrap_or(serde_json::Value::Null)}),
            self.usage.clone().map(Into::into),
        )
    }

    fn has_open_blocks(&self) -> bool {
        self.blocks.values().any(|block| match block {
            Accum::Text { closed, .. }
            | Accum::Thinking { closed, .. }
            | Accum::RedactedThinking { closed, .. }
            | Accum::Tool { closed, .. } => !closed,
        })
    }

    pub(crate) fn finish(mut self) -> Result<MessagesResponse, ModelError> {
        if !self.buf.is_empty() {
            return Err(self.fail_eof("EOF with incomplete SSE line"));
        }
        self.dispatch(&mut |_| {})?;
        if self.response.is_none() || !self.stopped {
            return Err(self.fail_eof("EOF before message_stop"));
        }
        if self.has_open_blocks() {
            return Err(self.fail_eof("EOF with an open content block"));
        }
        self.assembled_response()
    }
}
pub(crate) fn parse_json_response(raw: &str) -> Result<MessagesResponse, ModelError> {
    let value: serde_json::Value = serde_json::from_str(raw).map_err(|e| {
        ModelError::response(
            format!("invalid Anthropic JSON response: {e}"),
            serde_json::Value::String(raw.into()),
            None,
        )
    })?;
    let response: MessagesResponse = serde_json::from_value(value.clone()).map_err(|e| {
        ModelError::response(
            format!("invalid Anthropic message envelope: {e}"),
            value.clone(),
            None,
        )
    })?;
    if response.id.trim().is_empty() {
        return Err(ModelError::response(
            "Anthropic JSON response has empty id",
            value,
            response.usage_model(),
        ));
    }
    Ok(response)
}
