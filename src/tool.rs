pub(crate) mod error;
pub(crate) mod workspace;

pub(crate) use error::ToolError;

use crate::context::exchange::ToolCall;
use crate::model::wire::tools::ToolDefinition;
use serde::Serialize;
use serde::ser::SerializeStruct;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

/// How a tool call reacts to an accepted stop. This is the call's own
/// effect class, independent of where the stop came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopClass {
    /// Already running must finish: writes may be committed to the store
    /// mid-way. `file_edit`, `file_write`, `memory_write`, `work_agent`,
    /// `report_image`.
    Atomic,
    /// Started before the stop may be left in the background; the result
    /// is recorded `Abandoned` and never persisted. `file_read`,
    /// `search_files`, `list_files`, `context_outline`, `read_context`,
    /// `read_delivery`, `search_context`.
    Abandonable,
}

/// Consecutive calls of the same group run at the same time
/// (`agent::execute_tool_group`); results are still written back in call
/// order. A call returning `None` forms a group of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConcurrencyGroup {
    /// The seven read-only tools; every one of them is `StopClass::Abandonable`.
    ReadOnly,
    /// work_agent / resume_work_agent.
    Delegation,
}

/// The most read-only calls one group runs at once. It must not exceed
/// the query page cache: a cursor returned by one call of a group is
/// guaranteed to still be cached when the group ends because at most
/// MAX_READ_GROUP − 1 further inserts can intervene, all of them behind
/// the tail position the cursor's own publish just took.
pub(crate) const MAX_READ_GROUP: usize = 4;
const _: () = assert!(MAX_READ_GROUP <= crate::context::query_service::PAGE_CACHE_CAPACITY);

pub(crate) mod file_walk;
mod read_file;
#[cfg(test)]
mod result_budget_tests;
pub(crate) use read_file::ReadFileTool;

/// Test-only construction with an explicit workspace root (the production
/// wiring builds it from the session's project).
#[cfg(test)]
pub(crate) fn read_file_for_test(root: std::path::PathBuf) -> ReadFileTool {
    ReadFileTool::new(
        crate::tool::workspace::Workspace::new(&root).expect("test workspace root exists"),
    )
}
mod search_files;
pub(crate) use search_files::SearchFilesTool;
mod list_files;
pub(crate) use list_files::ListFilesTool;
mod memory;
pub(crate) use memory::MemoryTool;
mod publish_wiki;
pub(crate) use publish_wiki::{
    PublishBinding, PublishTarget, PublishWikiTool, empty_binding, publish_locked,
};
mod working_state_update;
pub(crate) use working_state_update::WorkingStateUpdateTool;
mod compress_context;
pub(crate) use compress_context::CompressContextTool;
mod context_status;
pub(crate) use context_status::ContextStatusTool;
mod context_query;
#[cfg(test)]
mod context_query_schema_tests;
#[cfg(test)]
pub(crate) mod context_query_tests;
mod query_views;
pub(crate) use context_query::ContextQueryTool;
mod work_agent;
pub(crate) use work_agent::{ResumeWorkAgentTool, WorkAgentRunner, WorkAgentTool};

pub(crate) type ToolFuture<'a> =
    Pin<Box<dyn Future<Output = Result<String, ToolError>> + Send + 'a>>;

/// 17 KiB = the `file_read` single-line cap LINE_BYTES (16 KiB) plus 1 KiB
/// for the line-number prefix, the truncation marker and the page footer;
/// it also covers the longest `search_files` row (2000 characters plus its
/// path) and one `list_files` path entry. Below this a page cannot carry
/// even its first row, so the tool errors instead of emitting a husk —
/// and when a single row does not fit even an empty page, the tool itself
/// reports BudgetExceeded rather than looping the offset.
pub(crate) const MIN_RESULT_OUTPUT_BYTES: usize = 17 * 1024;

/// The byte cap one read result may take: the smaller of the fixed cap and
/// this call's share of the remaining result budget (3 bytes per local
/// token). The context lock is taken only inside this call — callers pass
/// the result into their blocking work so the blocking thread never holds
/// it. `BudgetUnavailable` (no measurable template yet) falls back to the
/// fixed cap; any other budget failure, and a share below the minimum
/// floor, errors without producing a husk.
pub(crate) fn result_output_cap(
    context: Option<&crate::context::SharedContext>,
    fixed: usize,
) -> Result<usize, ToolError> {
    let Some(context) = context else {
        return Ok(fixed);
    };
    let share = {
        let mut runtime = context
            .lock()
            .map_err(|_| ToolError::Execution("context lock poisoned".into()))?;
        runtime.result_share_tokens()
    };
    let tokens = match share {
        Ok(tokens) => tokens,
        Err(crate::context::ContextError::InvalidMessage(message))
            if message.starts_with("BudgetUnavailable") =>
        {
            return Ok(fixed);
        }
        Err(error) => return Err(ToolError::Execution(error.to_string())),
    };
    let budgeted = usize::try_from(tokens.saturating_mul(3)).unwrap_or(usize::MAX);
    let cap = fixed.min(budgeted);
    if cap < MIN_RESULT_OUTPUT_BYTES {
        return Err(ToolError::Execution(format!(
            "BudgetExceeded: result budget {cap} bytes is below the minimum; compress context first"
        )));
    }
    Ok(cap)
}

#[derive(Clone, Copy)]
pub(crate) enum ToolPermission {
    NoNeedApproval,
    RequiresApproval,
}
pub(crate) trait Tool: Send + Sync {
    fn name(&self) -> &str;

    fn description(&self) -> &str;

    fn permission(&self) -> ToolPermission {
        ToolPermission::NoNeedApproval
    }
    /// Consecutive calls of one concurrency group form a group whose
    /// members run at the same time (`agent::execute_tool_group`); their
    /// results are still written back in call order. `None` — the default
    /// — runs alone: writes and unknown tools never share a group.
    fn concurrency_group(&self) -> Option<ConcurrencyGroup> {
        None
    }
    fn approval_preview(&self, arguments: &str) -> Result<String, ToolError> {
        Ok(arguments.to_string())
    }
    fn parameters(&self) -> Vec<ToolParameter>;

    /// The same structured schema is used by both protocols. Optional values
    /// may be omitted or null; null never means clearing a stored field.
    fn schema(&self) -> serde_json::Value {
        let mut properties = serde_json::Map::new();
        let mut required = Vec::new();
        for parameter in self.parameters() {
            if parameter.required {
                required.push(parameter.name.clone());
            }
            let property = ToolProperty {
                parameter_type: parameter.parameter_type,
                description: parameter.description,
                nullable: !parameter.required,
            };
            properties.insert(
                parameter.name,
                serde_json::to_value(property).expect("tool property serialization is infallible"),
            );
        }
        serde_json::json!({"type":ParameterType::Object, "properties":properties,
            "required":required, "additionalProperties":false})
    }

    fn execute<'a>(&'a self, arguments: &'a str) -> ToolFuture<'a>;

    /// The call's reaction to a stop; see `StopClass`.
    fn stop_class(&self, tool_call: &ToolCall) -> StopClass {
        let _ = tool_call;
        StopClass::Atomic
    }

    /// Runs the call's work on a blocking thread with a cancel flag the
    /// agent sets when abandoning it. Only `Abandonable` tools override
    /// this; the flag is the task's cooperative checkpoint — it may exit
    /// early but must never write a partial result.
    /// The claim is captured by the returned future itself: even a future
    /// that is never polled — only dropped — releases the slot as its
    /// capture frame dies.
    fn execute_cancellable<'a>(
        &'a self,
        tool_call: &'a ToolCall,
        claim: crate::stop_gate::AbandonClaim,
    ) -> ToolFuture<'a> {
        Box::pin(async move {
            let _claim = claim;
            self.execute(&tool_call.arguments).await
        })
    }
}

pub(crate) struct ToolRegistry {
    tools: BTreeMap<String, Box<dyn Tool>>,
}

impl ToolRegistry {
    pub(crate) fn new() -> Self {
        Self {
            tools: BTreeMap::new(),
        }
    }

    pub(crate) fn register(&mut self, tool: Box<dyn Tool>) {
        let name = tool.name().to_string();
        let _ = self.tools.insert(name, tool);
    }

    pub(crate) fn definitions(&self) -> Vec<ToolDefinition> {
        let mut definitions = Vec::new();

        for tool in self.tools.values() {
            let parameters = tool.schema();

            let definition = ToolDefinition {
                name: tool.name().to_string(),
                description: tool.description().to_string(),
                parameters,
            };

            definitions.push(definition);
        }

        definitions
    }

    pub(crate) fn permission(&self, tool_call: &ToolCall) -> Result<ToolPermission, ToolError> {
        let tool = match self.tools.get(&tool_call.name) {
            Some(tool) => tool,
            None => return Err(ToolError::UnknownTool),
        };

        Ok(tool.permission())
    }

    /// An unknown tool returns `None` and runs alone; its call fails on
    /// execution.
    pub(crate) fn concurrency_group(&self, tool_call: &ToolCall) -> Option<ConcurrencyGroup> {
        self.tools
            .get(&tool_call.name)
            .and_then(|tool| tool.concurrency_group())
    }

    /// An unknown tool call is `Atomic`: it fails on execution anyway.
    pub(crate) fn stop_class(&self, tool_call: &ToolCall) -> StopClass {
        self.tools
            .get(&tool_call.name)
            .map_or(StopClass::Atomic, |tool| tool.stop_class(tool_call))
    }

    pub(crate) fn execute_cancellable<'a>(
        &'a self,
        tool_call: &'a ToolCall,
        claim: crate::stop_gate::AbandonClaim,
    ) -> ToolFuture<'a> {
        match self.tools.get(&tool_call.name) {
            Some(tool) => tool.execute_cancellable(tool_call, claim),
            None => Box::pin(async move {
                let _claim = claim;
                Err(ToolError::UnknownTool)
            }),
        }
    }

    pub(crate) fn approval_preview(&self, tool_call: &ToolCall) -> Result<String, ToolError> {
        let tool = match self.tools.get(&tool_call.name) {
            Some(tool) => tool,
            None => return Err(ToolError::UnknownTool),
        };

        tool.approval_preview(&tool_call.arguments)
    }
    pub(crate) async fn execute(&self, tool_call: &ToolCall) -> Result<String, ToolError> {
        let tool = match self.tools.get(&tool_call.name) {
            Some(tool) => tool,
            None => return Err(ToolError::UnknownTool),
        };

        tool.execute(&tool_call.arguments).await
    }
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ParameterType {
    String,
    Object,
    Integer,
    Boolean,
}

pub(crate) struct ToolParameter {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) parameter_type: ParameterType,
    pub(crate) required: bool,
}

pub(crate) struct ToolProperty {
    pub(crate) parameter_type: ParameterType,
    pub(crate) description: String,
    pub(crate) nullable: bool,
}

impl Serialize for ToolProperty {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut property = serializer.serialize_struct("ToolProperty", 2)?;
        if self.nullable {
            property.serialize_field("type", &(&self.parameter_type, "null"))?;
        } else {
            property.serialize_field("type", &self.parameter_type)?;
        }
        property.serialize_field("description", &self.description)?;
        property.end()
    }
}
