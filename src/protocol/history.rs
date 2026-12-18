use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ToolResultView {
    pub(crate) message_id: u64,
    pub(crate) preview: String,
    pub(crate) truncated: bool,
    pub(crate) is_error: bool,
}

/// One displayed row of `session/history` (plan §6.4): every persisted
/// message is shown, and each active compression block adds a
/// `compressionPoint` before the first message it covers.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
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
    /// Reasoning stored only encrypted; nothing to display.
    HiddenReasoning {
        message_id: u64,
    },
    ToolCall {
        message_id: u64,
        call_id: String,
        name: String,
        input: serde_json::Value,
        /// Task of a `work_agent`/`resume_work_agent` call.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        task_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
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
        covered_messages: u32,
    },
    /// Anything without a dedicated row, shown folded rather than hidden.
    Other {
        message_id: u64,
        label: String,
        content: serde_json::Value,
    },
}
