use super::{Tool, ToolFuture, ToolParameter};
use crate::context::SharedContext;
use crate::tool::ToolError;
use serde_json::{Value, json};

pub(crate) struct CompressContextTool {
    context: SharedContext,
}
impl CompressContextTool {
    pub(crate) fn new(context: SharedContext) -> Self {
        Self { context }
    }
}
impl Tool for CompressContextTool {
    fn name(&self) -> &str {
        "compress_context"
    }
    fn description(&self) -> &str {
        "Compress one or more converged ranges of history in a single step. Each range must end before the current response, must not include the latest real user message, must not split tool call/result pairs, must fully cover any active summary it intersects, and ranges must not overlap. `state`: facts and outcomes that hold now — verified results with evidence, unverified boundaries, git state; one item per line. `decisions`: choices that still constrain later work, with their reasons. `constraints`: user requirements still in force, each with its m reference. `refs`: anchors (files, refs, task ids) for later recovery. Write next steps in working_state, never here. Do not mention the compression itself. Valid ranges commit immediately; any failure changes nothing. Past successful calls appear in history as {\"input_omitted\": true}; that is a placeholder, never an argument. If validation fails, the error lists each invalid ranges[i] with its problem, plus a suggested start_ref/end_ref when the range can be completed safely."
    }
    fn parameters(&self) -> Vec<ToolParameter> {
        Vec::new()
    }
    fn schema(&self) -> Value {
        json!({"type":"object","additionalProperties":false,"required":["ranges"],
         "properties":{"ranges":{"type":"array","minItems":1,"items":{
           "type":"object","additionalProperties":false,
           "required":["start_ref","end_ref","topic","state"],
           "properties":{
             "start_ref":{"type":"string"},
             "end_ref":{"type":"string"},
             "topic":{"type":"string"},
             "state":{"type":"array","minItems":1,"items":{"type":"string"}},
             "decisions":{"type":"array","items":{"type":"string"}},
             "constraints":{"type":"array","items":{"type":"string"}},
             "refs":{"type":"array","items":{"type":"string"}}}}}}})
    }
    fn execute<'a>(&'a self, arguments: &'a str) -> ToolFuture<'a> {
        Box::pin(async move {
            // The projection replaces the input of every COMMITTED
            // compress call with a stateless placeholder; a model copying
            // that history shape verbatim gets the explanation of what
            // it actually copied. Only the exact placeholder byte shape
            // takes this branch — every other schema error keeps the
            // generic message below.
            if serde_json::from_str::<Value>(arguments).ok().as_ref()
                == Some(&json!({"input_omitted": true}))
            {
                return Err(ToolError::InvalidArguments(
                    "InvalidArguments: {\"input_omitted\": true} is the placeholder history shows for already committed compress_context calls, not an argument format; pass ranges:[{start_ref,end_ref,topic,state:[…]}]".into(),
                ));
            }
            let mut runtime = self
                .context
                .lock()
                .map_err(|_| ToolError::Execution("context lock poisoned".into()))?;
            let ranges: Vec<crate::context::transaction::RangeSpec> =
                serde_json::from_str::<Ranges>(arguments)
                    .map_err(|error| {
                        ToolError::InvalidArguments(format!(
                            "InvalidArguments: compress_context ranges schema required: {error}"
                        ))
                    })?
                    .ranges;
            let committed = runtime
                .compress_ranges(&ranges)
                .map_err(|error| match error {
                    // Argument/span validation is the model's input error —
                    // typed, never string-sniffed. Persistence, serialization
                    // and internal invalid-state failures keep their real
                    // kind and never masquerade as argument errors.
                    crate::context::ContextError::InvalidRange(message) => {
                        ToolError::InvalidArguments(format!("InvalidArguments: {message}"))
                    }
                    other => ToolError::Execution(other.to_string()),
                })?;
            let result = crate::context::transaction::receipt_value(&committed);
            serde_json::to_string(&result).map_err(|error| ToolError::Execution(error.to_string()))
        })
    }
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Ranges {
    ranges: Vec<crate::context::transaction::RangeSpec>,
}
