use super::query_views::{DeliveryArgs, delivery_result, outline_result, outline_selector};
use super::{ConcurrencyGroup, StopClass, Tool, ToolFuture, ToolParameter};
use crate::context::{
    SharedContext,
    query::{self, OutlineArgs, ReadArgs, Scope, SearchArgs, Selector},
    query_service::QueryService,
};
use crate::tool::ToolError;
use serde_json::{Value, json};
use std::sync::Arc;

pub(crate) struct ContextQueryTool {
    name: &'static str,
    context: SharedContext,
    service: Arc<QueryService>,
}
impl ContextQueryTool {
    pub(crate) fn new(
        name: &'static str,
        context: SharedContext,
        service: Arc<QueryService>,
    ) -> Self {
        Self {
            name,
            context,
            service,
        }
    }
}
fn object(properties: Value, required: &[&str]) -> Value {
    json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
}
fn described(mut schema: Value, description: &str) -> Value {
    if !description.is_empty() {
        schema["description"] = json!(description);
    }
    schema
}
fn text(description: &str) -> Value {
    described(json!({"type":"string"}), description)
}
fn array(items: Value, description: &str) -> Value {
    described(json!({"type":"array","items":items}), description)
}
fn number(min: usize, description: &str) -> Value {
    described(json!({"type":"integer","minimum":min}), description)
}
fn enumeration(values: &[&str], description: &str) -> Value {
    described(json!({"type":"string","enum":values}), description)
}
fn boolean(description: &str) -> Value {
    described(json!({"type":"boolean"}), description)
}
const REFS: &str = "ref forms: bare message m00001 (session scope), session-qualified s<session-uuid>/m00001 (project_sessions), task t<id>/delivery or t<id>/events#<n> (tasks; in multi-project review or with project_id the project-qualified project:<key>:t<id>/delivery form selects that project's task store), memory entries global:<id> or project:<key>:<id> and wiki pages global:wiki/<slug> or project:<key>:wiki/<slug> (memory scope — exact refs also open archived, invalid and digested entries hidden from search). compression blocks are not object refs: read them with kind=block or crop with selector.block_id";
fn range(kind: &str) -> Value {
    let note = if kind == "outline" {
        // Outline cropping (`query_views::outline_result`) matches
        // record.identity.ref for equality against `<prefix><endpoint>`
        // where the prefix is s<session-uuid>/ in project_sessions and
        // empty in session scope — so the selector takes the bare
        // endpoint ref in BOTH scopes; the qualified display form is
        // prefixed again and never matches.
        "endpoints are the bare message refs of the session being outlined (m00001), matched exactly — never the s<session-uuid>/m00001 display form the items carry, which is prefixed again and fails as an unknown ref"
    } else {
        // Search filtering (`query::filter`) compares message sequence
        // positions within ONE shared ref prefix: in session scope the
        // records are bare m00001, so endpoints must be bare; in
        // project_sessions they are s<session-uuid>/m00001, so
        // endpoints must carry the same qualifier. A mismatched form
        // never matches positions and silently filters everything out;
        // non-message records (memory, tasks) are never inside.
        "endpoints are message refs of the searched session compared by position: bare m00001 in session scope, the same s<session-uuid>/m00001 qualifier the items carry in project_sessions — mixing a bare endpoint with a qualified one is an error, and endpoints that share a different prefix than the records select nothing"
    };
    described(
        object(
            json!({
                "start_ref":text(&format!("first record of the range; {note}")),
                "end_ref":text(&format!("last record of the range (inclusive); {note}")),
            }),
            &["start_ref", "end_ref"],
        ),
        "inclusive record range; when the object is present both endpoints are required non-null strings",
    )
}
fn cursor_field() -> Value {
    text(
        "opaque next_cursor of the previous page; pass all other arguments exactly as on the first page",
    )
}
fn project_field() -> Value {
    text(
        "Optional project key. In review mode, omit to search the selected projects; specify one to narrow or disambiguate. A project-qualified ref must agree with it.",
    )
}
fn limit_field(min: usize, max: usize, default: usize) -> Value {
    json!({"type":"integer","minimum":min,"maximum":max,
        "description":format!("page size {min}-{max}; default {default}")})
}
impl Tool for ContextQueryTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        match self.name {
            "context_outline" => {
                "List identities and previews by scope/project_id and typed selector."
            }
            "read_context" => {
                "Read target in scope/project_id, then zero-based part, JSON pointer and 1-based lines, in text or raw view. Returns identities, text and next_cursor."
            }
            "read_delivery" => {
                "Read saved task_id summary, final_message or delivery, optionally selecting project_id. Returns full lengths, completeness and next_cursor."
            }
            _ => {
                "Search scope/project_id with nonempty terms XOR regex, filters, all/any match and relevance/oldest/newest sort. Returns accurate total, snippets and cursor. Query-tool results are excluded."
            }
        }
    }
    fn parameters(&self) -> Vec<ToolParameter> {
        Vec::new()
    }
    fn schema(&self) -> Value {
        let scope = enumeration(
            &["session", "project_sessions", "tasks", "memory"],
            "query scope; default session",
        );
        if self.name == "read_delivery" {
            return object(
                json!({
                "task_id": text("task id as written in work_agent, without the leading t; without project_id the read hits the task when exactly one selected project has it, fails as unknown when none does, and requires project_id when several do"),
                    "project_id": project_field(),
                "field": enumeration(&["summary","final_message","delivery"],"saved task field to read; default summary"),
                "cursor": cursor_field(),
                }),
                &["task_id"],
            );
        }
        if self.name == "context_outline" {
            let selector = object(
                json!({
                    "range": range("outline"),
                    "block_id": text("bare compression block ref such as b00001 of the session being outlined in BOTH scopes — never the s<session-uuid>/b00001 display form the items carry, which is prefixed again and fails as an unknown ref; session or project_sessions only; one local selector at most (range, block_id or user_turn_id)"),
                    "user_turn_id": text("bare ref of the real user input starting the turn, such as m00001, in BOTH scopes — never the s<session-uuid>/m00001 display form the items carry, which is prefixed again and fails as an unknown ref; one local selector at most"),
                    "session_id": text("session uuid; required for project_sessions, forbidden elsewhere"),
                    "task_ids": array(text(""), "task ids as written in work_agent, without the leading t; required for scope=tasks and the only allowed field there"),
                    "memory_scope": enumeration(&["global","project"],"required for scope=memory and the only allowed field there"),
                }),
                &[],
            );
            return object(
                json!({
                "scope": scope,
                    "project_id": project_field(),
                "selector": json!({
                    "type":"object","properties":selector["properties"],"required":[],"additionalProperties":false,
                    "description":"combination rules: session takes at most one local selector (range, block_id or user_turn_id); project_sessions requires session_id plus at most one local selector; tasks requires task_ids alone; memory requires memory_scope alone; a range object needs both endpoints as non-null strings"}),
                "group_by": enumeration(&["none","user_turn"],"group items under their user turn; default none"),
                "cursor": cursor_field(),
                "limit": limit_field(1, 200, 50),
                }),
                &[],
            );
        }
        if self.name == "read_context" {
            let targets = object(
                json!({
                    "kind": enumeration(&["message","object","range","block","call_pair"],"required: message or object reads one ref — object accepts message, task and memory refs, never a compression block; range reads start_ref..end_ref inclusive; block reads a compression block; call_pair reads the call and result of call_id"),
                    "ref": text(&format!("target ref for kind message/object; {REFS}")),
                    "start_ref": text("range start ref; required with end_ref for kind=range"),
                    "end_ref": text("range end ref (inclusive); same session as start_ref"),
                    "per_record_lines": number(1, "lines per record for kind=range; default 100"),
                    "block_id": text("compression block ref exactly as the items carry it: bare b00001 in session scope, s<session-uuid>/b00001 in project_sessions; required for kind=block"),
                    "call_id": text("tool call id; required for kind=call_pair"),
                    "session_id": text("session uuid narrowing kind=call_pair; requires project_sessions scope"),
                }),
                &["kind"],
            );
            return object(
                json!({
                "scope": scope,
                    "project_id": project_field(),
                "target": json!({
                    "type":"object","properties":targets["properties"],"required":["kind"],"additionalProperties":false,
                    "description":"one object; kind is required, fields of other kinds must stay null or be omitted: message/object take ref; range takes start_ref, end_ref and optional per_record_lines; block takes block_id; call_pair takes call_id and optional session_id"}),
                "view": enumeration(&["text","raw"],"text is the readable rendering, raw the original payload; default text"),
                "part": number(0, "zero-based part index; omit for all parts"),
                "pointer": text("RFC6901 JSON pointer into the decoded part, for example /content_hash"),
                "lines": json!({
                    "type":"object","properties":{
                        "start": number(1, "first line, 1-based; default 1"),
                        "count": number(1, "line count; default 200")},
                    "required":[],"additionalProperties":false,
                    "description":"1-based line window inside the selected part"}),
                "cursor": cursor_field(),
                }),
                &["target"],
            );
        }
        let selector = object(
            json!({
                "session_ids": array(text(""), "session uuids to search inside; valid in project_sessions scope"),
                "task_ids": array(text(""), "task ids as written in work_agent, without the leading t (distinct from the t<id>/delivery object refs task records carry); selector semantics: an id missing in one project of a multi-project review still matches it in another — a mixed list errors only when no listed id exists anywhere, never naming which one was missing"),
                "memory_scope": enumeration(&["global","project"],"memory scope selector"),
            }),
            &[],
        );
        let filters = object(
            json!({
                "range": range("search"),
                "record_types": array(text(""), "record types to keep, for example user_input or summary"),
                "tool_names": array(text(""), "tool names to keep"),
                "task_ids": array(text(""), "task id filter; unlike selector, missing ids are skipped silently"),
                "call_ids": array(text(""), "tool call ids to keep"),
                "block_ids": array(text(""), "summary block ids to keep"),
                "visibility": array(enumeration(&["visible","covered","archived","omitted","not_in_current_session"],""), "visibility classes to keep"),
                "protected": boolean("true keeps protected records only, false the unprotected"),
                "time_from": text("RFC3339 lower time bound, inclusive"),
                "time_to": text("RFC3339 upper time bound"),
                "origins": array(
                    enumeration(&["user_input","runtime_continuation","memory_snapshot","runtime_data","model_output","tool_output","legacy"], ""),
                    "origin classes to keep, filtered independently of record_type: the developer's own words are user_input (legacy inside imported old sessions), runtime notices such as [wiki] updates and [Memory Change] memory-change lines are runtime_data even though they surface as user_input records; misspelled values are rejected as argument errors")}),
            &[],
        );
        object(
            json!({
            "scope": scope,
                    "project_id": project_field(),
            "selector": json!({
                "type":"object","properties":selector["properties"],"required":[],"additionalProperties":false,
                "description":"record selection inside one scope; the fields do not mix across scopes — tasks take only task_ids, project_sessions only session_ids, memory only memory_scope, session none. selector.task_ids drops ids missing from a project silently — the query errors with an unknown-ref when nothing the selector names exists in the selected projects at all, and so does a session_ids list whose ids are all missing; the filters.task_ids filter skips missing ids silently"}),
            "terms": array(text(""), "literal search terms, nonempty strings; exactly one of terms or regex must be given"),
            "match": enumeration(&["all","any"],"all requires every term, any one of them; default all"),
            "regex": text("single regex, at most 4 KiB; exactly one of terms or regex must be given"),
            "filters": json!({
                "type":"object","properties":filters["properties"],"required":[],"additionalProperties":false,
                "description":"post filters; a range object needs both endpoints as non-null strings in one session"}),
            "fields": enumeration(&["readable","readable_and_metadata"],"Text to search: readable (default), or readable_and_metadata to also match record identity."),
            "include_unreadable": boolean("include records whose text cannot be decoded; default false"),
            "include_raw_envelope": boolean("Also search the serialized raw record (default false); results remain snippets."),
            "case_sensitive": boolean("case-sensitive matching; default false"),
            "sort": enumeration(&["relevance","oldest","newest"],"result order; default relevance"),
            "cursor": cursor_field(),
            "limit": limit_field(1, 100, 20),
            }),
            &[],
        )
    }
    fn stop_class(&self, _tool_call: &crate::context::exchange::ToolCall) -> StopClass {
        StopClass::Abandonable
    }

    fn concurrency_group(&self) -> Option<ConcurrencyGroup> {
        Some(ConcurrencyGroup::ReadOnly)
    }

    fn execute_cancellable<'a>(
        &'a self,
        tool_call: &'a crate::context::exchange::ToolCall,
        claim: crate::stop_gate::AbandonClaim,
    ) -> ToolFuture<'a> {
        Box::pin(async move {
            let state = self
                .context
                .lock()
                .map_err(|_| ToolError::Execution("context lock poisoned".into()))?
                .snapshot_state();
            let service = self.service.clone();
            let name = self.name;
            let arguments = tool_call.arguments.clone();
            let cancel = claim.cancel.clone();
            let publish_cancel = cancel.clone();
            // Read BEFORE the claim moves into the closure: a multi-read
            // group budgets this result against its share, a lone read or
            // a direct execute against the whole remaining budget.
            let shared_budget = claim.shared_budget;
            // The service work is all synchronous reads; it runs on a
            // blocking thread with the cancel flag checked between units.
            // The claim moves in wholesale: the thread's exit is what
            // releases the slot. The blocking thread only prepares what a
            // publication would look like; it never touches the cache.
            let (result, publish) = tokio::task::spawn_blocking(move || {
                let _claim = claim;
                Self::run_query(name, &service, &state, &arguments, Some(&cancel))
            })
            .await
            .map_err(|e| ToolError::Execution(format!("context query task failed: {e}")))??;
            // Publication order, with no await between the final cancel
            // check and the publish: fully validate the result first, then
            // publish only if the call was not abandoned in the meantime.
            // A query abandoned before this point never reaches here — the
            // select in the agent drops the whole future — so nothing ever
            // publishes on behalf of an abandoned call.
            let text = self.check_result(result, shared_budget)?;
            if publish_cancel.load(std::sync::atomic::Ordering::Acquire) {
                return Err(ToolError::Abandoned(
                    crate::stop_gate::StopCause::ManualStop,
                ));
            }
            if let Some(publish) = publish {
                self.service
                    .publish_page(publish)
                    .map_err(ToolError::Execution)?;
            }
            Ok(text)
        })
    }

    fn execute<'a>(&'a self, arguments: &'a str) -> ToolFuture<'a> {
        Box::pin(async move {
            let state = self
                .context
                .lock()
                .map_err(|_| ToolError::Execution("context lock poisoned".into()))?
                .snapshot_state();
            let (result, publish) =
                Self::run_query(self.name, &self.service, &state, arguments, None)?;
            let text = self.check_result(result, false)?;
            if let Some(publish) = publish {
                self.service
                    .publish_page(publish)
                    .map_err(ToolError::Execution)?;
            }
            Ok(text)
        })
    }
}

impl ContextQueryTool {
    fn check_result(&self, result: Value, shared_budget: bool) -> Result<String, ToolError> {
        let (tokens, bytes) = match self.name {
            "read_delivery" => (32768, 131072),
            "read_context" => (8000, 32768),
            _ => (4000, 16384),
        };
        let result = query::limited(result, tokens, bytes).map_err(ToolError::Execution)?;
        self.context
            .lock()
            .map_err(|_| ToolError::Execution("context lock poisoned".into()))?
            .check_result_budget(&result, shared_budget)
            .map_err(|e| ToolError::Execution(e.to_string()))?;
        serde_json::to_string(&result).map_err(|e| ToolError::Execution(e.to_string()))
    }

    fn run_query(
        name: &str,
        service: &QueryService,
        state: &crate::context::ContextState,
        arguments: &str,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<(Value, Option<crate::context::query_service::PagePublish>), ToolError> {
        {
            // Serde errors carry the expected field names directly;
            // a range object present with a missing or null endpoint
            // errors through Range's own message, prefixed here with
            // the only object that can carry a range in this tool.
            let parse = |error: serde_json::Error| {
                let mut text = error.to_string();
                let location = match name {
                    "search_context" => Some("filters.range"),
                    "context_outline" => Some("selector.range"),
                    _ => None,
                };
                if let Some(location) = location {
                    text = text.replacen(
                        "range requires start_ref and end_ref",
                        &format!("{location} requires start_ref and end_ref"),
                        1,
                    );
                }
                ToolError::InvalidArguments(text)
            };
            let snapshot = |scope,
                            selector: &Selector,
                            project_id: Option<&str>,
                            task_filter: Option<&[String]>| {
                service
                    .snapshot_selected(state, scope, selector, project_id, task_filter, cancel)
                    .map_err(ToolError::Execution)
            };
            let result = match name {
                "search_context" => {
                    let mut args: SearchArgs = serde_json::from_str(arguments).map_err(parse)?;
                    args.normalize();
                    let task_filter = args
                        .filters
                        .as_ref()
                        .and_then(|filters| filters.task_ids.as_deref());
                    let source = snapshot(
                        args.scope.unwrap_or_default(),
                        &args.selector.clone().unwrap_or_default(),
                        args.project_id.as_deref(),
                        task_filter,
                    )?;
                    let mut signature = serde_json::to_value(&args).map_err(parse)?;
                    signature["cursor"] = Value::Null;
                    let page = service
                        .freeze_page(
                            source,
                            args.scope.unwrap_or_default(),
                            query::digest(&signature).map_err(ToolError::Execution)?,
                            args.cursor.as_deref(),
                            cancel,
                        )
                        .map_err(ToolError::Execution)?;
                    args.cursor = page.inner.clone();
                    service
                        .finish_page(
                            query::search(&page.snapshot, &args, cancel)
                                .map_err(ToolError::Execution)?,
                            &page,
                        )
                        .map_err(ToolError::Execution)?
                }
                "read_context" => {
                    let mut args: ReadArgs = serde_json::from_str(arguments).map_err(parse)?;
                    args.normalize();
                    // Selection validation FIRST: an explicit project_id
                    // outside the selection is refused before any read —
                    // global memory references included.
                    if let Some(project_id) = args.project_id.as_deref()
                        && !service.project_in_selection(project_id)
                    {
                        return Err(ToolError::InvalidArguments(format!(
                            "ScopeDenied: project_id {project_id} is outside the selection"
                        )));
                    }
                    let scope = args.scope.unwrap_or_default();
                    let selector = super::query_views::read_selector(&args)
                        .map_err(ToolError::InvalidArguments)?;
                    let reference = match &args.target {
                        query::ReadTarget::Object { r#ref }
                        | query::ReadTarget::Message { r#ref } => Some(r#ref.as_str()),
                        _ => None,
                    };
                    let qualified = reference
                        .and_then(|r| r.strip_prefix("project:"))
                        .and_then(|r| r.split_once(':'))
                        .map(|(id, _)| id);
                    if args
                        .project_id
                        .as_deref()
                        .zip(qualified)
                        .is_some_and(|(a, b)| a != b)
                    {
                        return Err(ToolError::InvalidArguments(
                            "project_id contradicts reference".into(),
                        ));
                    }
                    // A full memory reference never builds the scan
                    // snapshot: the read is scope-authorized first,
                    // then decoded precisely — corruption anywhere else
                    // in memory cannot break it, and the projection's
                    // filtering does not apply to exact reads.
                    let full_memory_reference = scope == Scope::Memory
                        && reference.is_some_and(|r| {
                            r.starts_with("global:")
                                || (r.starts_with("project:") && r.split(':').count() >= 3)
                        });
                    let mut source = if full_memory_reference {
                        query::Snapshot {
                            revision: String::new(),
                            records: Vec::new(),
                            warnings: Vec::new(),
                        }
                    } else {
                        snapshot(
                            scope,
                            &selector,
                            args.project_id.as_deref().or(qualified),
                            None,
                        )?
                    };
                    // A precise object read of one memory entry decodes
                    // the current file bytes — never the enumeration
                    // cache, which length+mtime equality can fool.
                    if scope == Scope::Memory
                        && let Some(reference) = reference
                    {
                        service
                            .refresh_memory_record(&mut source, reference)
                            .map_err(ToolError::Execution)?;
                        // The exact-read snapshot's revision is the
                        // digest of the records actually read, so
                        // read-then-change-then-read revises normally.
                        if full_memory_reference {
                            source.revision =
                                query::digest(&source.records).map_err(ToolError::Execution)?;
                        }
                    }
                    if let query::ReadTarget::Object { r#ref } = &mut args.target
                        && r#ref.starts_with('t')
                        && let Some(record) = source
                            .records
                            .iter()
                            .find(|record| record.identity.r#ref.ends_with(&format!(":{}", r#ref)))
                    {
                        *r#ref = record.identity.r#ref.clone();
                    }
                    // Exact memory object reads fold the record-set
                    // revision — computed above from the annotated
                    // records — into the page cursor: the effective
                    // status line and changed-source notices live in
                    // the record text, not the file hash, so without
                    // it a wiki publication or a source-note edit
                    // would leave a valid cursor over moved content.
                    // Every other read digests the same tuple it
                    // always did.
                    (
                        if full_memory_reference {
                            query::read_with_revision(
                                &source,
                                &args,
                                false,
                                Some(source.revision.as_str()),
                            )
                        } else {
                            query::read(&source, &args, false)
                        }
                        .map_err(ToolError::Execution)?,
                        None,
                    )
                }
                "context_outline" => {
                    let mut args: OutlineArgs = serde_json::from_str(arguments).map_err(parse)?;
                    args.normalize();
                    let selector = outline_selector(&args).map_err(ToolError::InvalidArguments)?;
                    let scope = args.scope.unwrap_or_default();
                    let mut source = snapshot(scope, &selector, args.project_id.as_deref(), None)?;
                    if scope == Scope::Tasks {
                        // Task groups order by recency; the sort reads only
                        // the records that survived the review window.
                        super::query_views::sort_recent_tasks(&mut source.records);
                    }
                    let mut signature = serde_json::to_value(&args).map_err(parse)?;
                    signature["cursor"] = Value::Null;
                    let page = service
                        .freeze_page(
                            source,
                            scope,
                            query::digest(&signature).map_err(ToolError::Execution)?,
                            args.cursor.as_deref(),
                            cancel,
                        )
                        .map_err(ToolError::Execution)?;
                    args.cursor = page.inner.clone();
                    service
                        .finish_page(
                            outline_result(state, &page.snapshot, &args)
                                .map_err(ToolError::Execution)?,
                            &page,
                        )
                        .map_err(ToolError::Execution)?
                }
                "read_delivery" => {
                    let args: DeliveryArgs = serde_json::from_str(arguments).map_err(parse)?;
                    let selector = Selector {
                        task_ids: Some(vec![args.task_id.clone()]),
                        ..Default::default()
                    };
                    let source =
                        snapshot(Scope::Tasks, &selector, args.project_id.as_deref(), None)?;
                    (
                        delivery_result(source, args).map_err(ToolError::Execution)?,
                        None,
                    )
                }
                _ => return Err(ToolError::UnknownTool),
            };
            Ok(result)
        }
    }
}
