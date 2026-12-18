use super::{Tool, ToolFuture, ToolParameter};
use crate::context::SharedContext;
use crate::tool::ToolError;
use serde_json::{Value, json};

pub(crate) struct ContextStatusTool {
    context: SharedContext,
}
impl ContextStatusTool {
    pub(crate) fn new(context: SharedContext) -> Self {
        Self { context }
    }
}
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    target: Option<String>,
    include: Option<Vec<String>>,
    cursor: Option<String>,
}
impl Tool for ContextStatusTool {
    fn name(&self) -> &str {
        "context_status"
    }
    fn description(&self) -> &str {
        "Read immutable last-sent request and separate next preview, usage/occupancy/cache partitions, protected references, ranges and working counters. include defaults to all; target defaults to both. Paginated lists preserve totals and warnings; cursor is revision/query bound. The top-level compress_must_end_before names the first ref of the current response group: every compress_context range must end before it, and it applies together with latest_real_user_ref — neither replaces the other."
    }
    fn parameters(&self) -> Vec<ToolParameter> {
        Vec::new()
    }
    fn schema(&self) -> Value {
        json!({"type":"object","properties":{
                "target": {"type":"string","enum":["last_sent","next_preview","both"]},
                "include": {
                    "type": "array",
                    "items": {
                        "type": "string",
                        "enum": ["partitions","protected","ranges","largest","tasks"]}},
                "cursor": {
                    "type": "string"},
},
            "required": [],
            "additionalProperties": false})
    }
    fn execute<'a>(&'a self, arguments: &'a str) -> ToolFuture<'a> {
        Box::pin(async move {
            let args: Args = serde_json::from_str(arguments)
                .map_err(|e| ToolError::InvalidArguments(e.to_string()))?;
            // The domain report serialized into the display document
            // FIRST, then the target/include surgery removes keys —
            // byte-for-byte what the untyped report always was. The
            // compress end boundary joins inside the SAME lock: it is a
            // global boundary of the report, present on every page and
            // independent of `include`, absent only when no response
            // group exists at all. It lands BEFORE the snapshot digest,
            // so a boundary change expires every outstanding cursor.
            let (mut report, compress_end_limit) = {
                let mut runtime = self
                    .context
                    .lock()
                    .map_err(|_| ToolError::Execution("context lock poisoned".into()))?;
                let report = serde_json::to_value(
                    runtime
                        .context_report()
                        .map_err(|e| ToolError::Execution(e.to_string()))?,
                )
                .map_err(|e| ToolError::Execution(e.to_string()))?;
                (report, runtime.compress_end_limit())
            };
            if let Some(boundary) = compress_end_limit {
                report["compress_must_end_before"] = json!(boundary);
            }
            match args.target.as_deref().unwrap_or("both") {
                "last_sent" => {
                    report
                        .as_object_mut()
                        .expect("report")
                        .remove("next_preview");
                }
                "next_preview" => {
                    report.as_object_mut().expect("report").remove("last_sent");
                }
                "both" => {}
                _ => return Err(ToolError::InvalidArguments("target".into())),
            }
            if let Some(include) = &args.include {
                for value in include {
                    if !matches!(
                        value.as_str(),
                        "partitions" | "protected" | "ranges" | "largest" | "tasks"
                    ) {
                        return Err(ToolError::InvalidArguments("include".into()));
                    }
                }
            }
            if let Some(include) = &args.include {
                let selected = |part: &str| include.iter().any(|value| value == part);
                if !selected("partitions") {
                    for target in ["last_sent", "next_preview"] {
                        if let Some(manifest) =
                            report.get_mut(target).and_then(Value::as_object_mut)
                        {
                            manifest.remove("partitions");
                        }
                    }
                }
                for (part, fields) in [
                    ("protected", vec!["protected_records"]),
                    ("ranges", vec!["active_ranges", "uncompressed_ranges"]),
                    ("largest", vec!["largest"]),
                    ("tasks", vec!["intent_reminders"]),
                ] {
                    if !selected(part) {
                        for field in fields {
                            report.as_object_mut().expect("report").remove(field);
                        }
                    }
                }
            }
            let snapshot = crate::context::query::digest(&report).map_err(ToolError::Execution)?;
            let mut records = Vec::new();
            for key in [
                "active_ranges",
                "uncompressed_ranges",
                "before_delivery_intents",
                "protected_records",
                "largest",
                "intent_reminders",
            ] {
                if let Some(values) = report.get_mut(key).and_then(Value::as_array_mut) {
                    report[format!("{key}_total")] = json!(values.len());
                }
                if let Some(values) = report
                    .as_object_mut()
                    .expect("report")
                    .remove(key)
                    .and_then(|v| v.as_array().cloned())
                {
                    for value in values {
                        records.push(json!({"section":key,"value":value}));
                    }
                }
            }
            let query = crate::context::query::digest(&(args.target, args.include))
                .map_err(ToolError::Execution)?;
            let start = if let Some(cursor) = args.cursor {
                let cursor: Value = serde_json::from_str(&cursor)
                    .map_err(|e| ToolError::InvalidArguments(e.to_string()))?;
                if cursor["snapshot"] != snapshot || cursor["query"] != query {
                    return Err(ToolError::Execution("CursorExpired".into()));
                }
                cursor["offset"]
                    .as_u64()
                    .ok_or_else(|| ToolError::InvalidArguments("cursor offset".into()))?
                    as usize
            } else {
                0
            };
            if start > records.len() {
                return Err(ToolError::Execution("CursorExpired".into()));
            }
            report["snapshot_revision"] = json!(snapshot);
            report["items"] = json!([]);
            report["next_cursor"] = Value::Null;
            let mut next = start;
            for record in &records[start..] {
                report["items"]
                    .as_array_mut()
                    .expect("items")
                    .push(record.clone());
                if crate::context::budget::Usage::measure(&report, 3900, 15984)
                    .map_err(|e| ToolError::Execution(e.to_string()))?
                    .exceeded()
                {
                    report["items"].as_array_mut().expect("items").pop();
                    break;
                }
                next += 1;
            }
            if next < records.len() {
                if next == start {
                    return Err(ToolError::Execution(String::from(
                        "BudgetExceeded: status required metadata or warning does not fit; nothing was silently discarded",
                    )));
                }
                report["next_cursor"] =
                    json!(json!({"snapshot":snapshot,"query":query,"offset":next}).to_string());
            }
            let report = crate::context::query::limited(report, 4000, 16384)
                .map_err(ToolError::Execution)?;
            serde_json::to_string(&report).map_err(|e| ToolError::Execution(e.to_string()))
        })
    }
}
