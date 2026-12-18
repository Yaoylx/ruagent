use super::{Tool, ToolFuture, ToolParameter};
use crate::context::{SharedContext, working_state::WorkingStateUpdate};
use crate::tool::ToolError;
use serde_json::{Value, json};

pub(crate) struct WorkingStateUpdateTool {
    context: SharedContext,
}
impl WorkingStateUpdateTool {
    pub(crate) fn new(context: SharedContext) -> Self {
        Self { context }
    }
}
fn object(properties: Value, required: &[&str]) -> Value {
    json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
}
fn text(description: &str) -> Value {
    json!({"type":"string","description":description})
}

impl Tool for WorkingStateUpdateTool {
    fn name(&self) -> &str {
        "working_state_update"
    }
    fn description(&self) -> &str {
        "Update session working memory: goal, optional free-form notes and ordered todo upserts. Omitted or null fields stay unchanged; an empty string clears goal or notes. Todos not listed stay unchanged. Returns revision, changed fields and each todo's ID in request order."
    }
    fn parameters(&self) -> Vec<ToolParameter> {
        Vec::new()
    }
    fn schema(&self) -> Value {
        let todo = object(
            json!({
                "id": text("Existing ID updates that todo; a new ID creates one with it; null creates one with an automatic ID"),
                "body": text("Required and non-empty when creating; null keeps it"),
                "status": {"type":"string","enum":["open","done","dropped"],"description":"null keeps it; new todos default to open"},
                "before_delivery": {"type":"boolean","description":"true lists the todo again before your final answer while it is open; null keeps it; new todos default to false"}
            }),
            &[],
        );
        object(
            json!({
                "goal": text("Current goal in your own words; null keeps it, empty string clears it"),
                "notes": text("Optional free-form notes (judgements, claims to verify, open questions); null keeps them, empty string clears them"),
                "todos": {"type":"array","items":todo,"description":"Upserts applied in order; todos not listed stay unchanged"}
            }),
            &[],
        )
    }
    fn execute<'a>(&'a self, arguments: &'a str) -> ToolFuture<'a> {
        Box::pin(async move {
            let arguments: WorkingStateUpdate = serde_json::from_str(arguments)
                .map_err(|e| ToolError::InvalidArguments(e.to_string()))?;
            let report = self
                .context
                .lock()
                .map_err(|_| ToolError::Execution("context lock poisoned".into()))?
                .update_working_state(arguments)
                .map_err(|e| ToolError::Execution(e.to_string()))?;
            serde_json::to_string(&report).map_err(|e| ToolError::Execution(e.to_string()))
        })
    }
}
