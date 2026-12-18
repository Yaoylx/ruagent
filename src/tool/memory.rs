use super::{Tool, ToolFuture, ToolParameter};
use crate::context::SharedContext;
use crate::memory::{EntryDraft, Kind, MemoryService, Operation, WriteRequest};
use crate::tool::ToolError;
use serde::Deserialize;
use serde_json::{Value, json};

/// The tool input layer accepts every field as optional so strict-schema
/// nulls and omissions mean the same thing; the conversion into the
/// internal `WriteRequest` then supplies per-kind defaults and reports
/// the first missing required field as one InvalidArguments error.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireEntry {
    kind: Option<Kind>,
    title: Option<String>,
    applies: Option<String>,
    indexed: Option<bool>,
    status: Option<crate::memory::Status>,
    sources: Option<Vec<String>>,
    body: Option<String>,
    quote: Option<String>,
    quote_ref: Option<String>,
    why_long_term: Option<String>,
    audience: Option<crate::memory::Audience>,
    backends: Option<Vec<String>>,
    evidence: Option<Vec<String>>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireRequest {
    scope: Option<crate::memory::Scope>,
    project_id: Option<String>,
    op: Option<Operation>,
    id: Option<String>,
    expected_hash: Option<String>,
    entry: Option<WireEntry>,
    reason: Option<String>,
}
impl WireEntry {
    fn into_draft(self) -> Result<EntryDraft, String> {
        let kind = self.kind.ok_or("entry.kind is required")?;
        // `indexed` judgment is split by what the parameter IS, not by
        // what the disk ever tolerated: live kinds never carry it — an
        // explicit true OR false is a contract violation of the new
        // write itself, rejected here at the tool boundary. Archived
        // fact/procedure kinds travel into the draft so the write's
        // own in-lock judgment answers with the archived ScopeDenied.
        let missing = |field: &str| format!("entry.{field} is required");
        if self.indexed.is_some() && !kind.archived() {
            return Err("entry.indexed is not part of live memory entries".into());
        }
        let status = match kind {
            // Notes never carry a status in the write — ruagent's
            // invalidate operation alone transitions them; passing one
            // is rejected even when it is the default value.
            crate::memory::Kind::Note => {
                if self.status.is_some() {
                    return Err(
                        "entry.status is not part of a note — use invalidate instead".into(),
                    );
                }
                crate::memory::Status::Active
            }
            // Rules and proposals keep their original contract: the
            // status is explicit, exactly as before the rebuild.
            _ => self.status.ok_or_else(|| missing("status"))?,
        };
        Ok(EntryDraft {
            kind,
            title: self.title.ok_or_else(|| missing("title"))?,
            applies: self.applies,
            indexed: self.indexed.unwrap_or(false),
            status,
            sources: self.sources.unwrap_or_default(),
            body: self.body.ok_or_else(|| missing("body"))?,
            quote: self.quote,
            quote_ref: self.quote_ref,
            why_long_term: self.why_long_term,
            audience: self.audience,
            backends: self.backends,
            evidence: self.evidence,
        })
    }
}
impl WireRequest {
    fn into_request(self) -> Result<WriteRequest, String> {
        Ok(WriteRequest {
            scope: self.scope.ok_or("scope is required")?,
            project_id: self.project_id,
            op: self.op.ok_or("op is required")?,
            id: self.id,
            expected_hash: self.expected_hash,
            entry: self.entry.map(WireEntry::into_draft).transpose()?,
            reason: self.reason.unwrap_or_default(),
        })
    }
}

pub(crate) struct MemoryTool {
    service: MemoryService,
    context: SharedContext,
    query: std::sync::Arc<crate::context::query_service::QueryService>,
}
impl MemoryTool {
    pub(crate) fn new(
        service: MemoryService,
        context: SharedContext,
        query: std::sync::Arc<crate::context::query_service::QueryService>,
    ) -> Self {
        Self {
            service,
            context,
            query,
        }
    }
}
fn object(properties: Value, required: &[&str]) -> Value {
    json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
}
/// Where one reference item lives inside a draft — sources, evidence
/// or the quote reference — so a rewritten value lands back in exactly
/// the slot it came from and the on-disk order never changes.
#[derive(Clone, Copy)]
enum SlotPosition {
    Sources(usize),
    Evidence(usize),
    QuoteRef,
}
impl SlotPosition {
    fn index(self) -> Option<usize> {
        match self {
            SlotPosition::Sources(index) | SlotPosition::Evidence(index) => Some(index),
            SlotPosition::QuoteRef => None,
        }
    }
}
/// One reference resolution failure shaped for the model: the exact
/// slot, the underlying error class preserved by the splitter, and no
/// echo of the offending value — a rejected value may carry a key the
/// secret scan has not seen yet (B2).
fn reference_failure(
    hint: crate::memory::SourceHint,
    field: &str,
    index: Option<usize>,
    reference: &str,
    failure: String,
) -> ToolError {
    let (code, reason) = crate::memory::split_error_code(&failure);
    ToolError::Execution(
        crate::memory::source_reference_error(
            code,
            field.to_owned(),
            index,
            reference,
            &reason,
            hint,
        )
        .to_string(),
    )
}
/// The reference slots of one draft in their stable order — sources,
/// evidence, quote_ref — each with the hint kind its error reports
/// carry: a note's optional sources may be dropped, the mandatory
/// rule/proposal references may only be replaced, the quote must cite
/// the developer's own message.
fn slots_of(
    entry: &EntryDraft,
) -> Vec<(
    crate::memory::SourceHint,
    &'static str,
    SlotPosition,
    String,
)> {
    let mut slots = Vec::new();
    let sources_hint = if entry.kind == Kind::Note {
        crate::memory::SourceHint::NoteSources
    } else {
        crate::memory::SourceHint::MandatorySources
    };
    for (index, reference) in entry.sources.iter().enumerate() {
        slots.push((
            sources_hint,
            "entry.sources",
            SlotPosition::Sources(index),
            reference.clone(),
        ));
    }
    if let Some(evidence) = entry.evidence.as_ref() {
        let evidence_hint = if entry.kind == Kind::Proposal {
            crate::memory::SourceHint::ProposalEvidence
        } else {
            crate::memory::SourceHint::MandatorySources
        };
        for (index, reference) in evidence.iter().enumerate() {
            slots.push((
                evidence_hint,
                "entry.evidence",
                SlotPosition::Evidence(index),
                reference.clone(),
            ));
        }
    }
    if let Some(reference) = entry.quote_ref.as_ref() {
        slots.push((
            crate::memory::SourceHint::QuoteRef,
            "entry.quote_ref",
            SlotPosition::QuoteRef,
            reference.clone(),
        ));
    }
    slots
}
/// Writes the rewritten reference back into the slot it came from —
/// never reordered, so the on-disk sources keep the author's order.
fn rewrite_slot(entry: &mut EntryDraft, position: SlotPosition, rewritten: String) {
    match position {
        SlotPosition::Sources(index) => {
            if let Some(slot) = entry.sources.get_mut(index) {
                *slot = rewritten;
            }
        }
        SlotPosition::Evidence(index) => {
            if let Some(slot) = entry
                .evidence
                .as_mut()
                .and_then(|evidence| evidence.get_mut(index))
            {
                *slot = rewritten;
            }
        }
        SlotPosition::QuoteRef => entry.quote_ref = Some(rewritten),
    }
}
impl Tool for MemoryTool {
    fn name(&self) -> &str {
        "memory_write"
    }
    fn description(&self) -> &str {
        "Create, update or invalidate a scoped Markdown entry. kind=note is the everyday scratch note: project scope only, just title and body, sources optional, reason optional. user_rule is create-only and requires an exact user quote including its conditions. A proposal requires audience, backends and evidence. kind offers no lesson: lessons come only from the user accepting a proposal. If a wiki page is wrong, write a new note citing that page in sources. create accepts no id or expected_hash; update/invalidate require both, with expected_hash taken from the content_hash of the last write result or read back with read_context. Returns state, ref and content_hash."
    }
    fn parameters(&self) -> Vec<ToolParameter> {
        vec![]
    }
    fn schema(&self) -> Value {
        let entry = json!({
            "type":"object",
            "properties":{
                "kind":{"type":"string","enum":["note","user_rule","proposal"],"description":"entry kind; note is the everyday scratch note (project scope only); there is no lesson here because lessons come only from the user accepting a proposal"},
                "title":{"type":"string","description":"short title, at most 80 characters"},
                "applies":{"type":"string","description":"when the entry applies, at most 80 characters; user_rule/proposal vocabulary only — notes reject it"},
                "status":{"type":"string","enum":["active","invalid"],"description":"required for user_rule and proposal; notes carry no status — invalidate is the only transition, passing one is rejected"},
                "sources":{"type":"array","items":{"type":"string"},"description":"source references backing the entry; required nonempty for user_rule/proposal, optional for notes; common forms: m00001, s<session-uuid>/m00001, t<task-id>/delivery, project:<key>:n0001, project:<key>:wiki/<slug>, global:wiki/<slug>; file paths and line numbers belong in body, never in sources"},
                "body":{"type":"string","description":"Markdown body of the entry"},
                "quote":{"type":"string","description":"user_rule: the user's exact words, including their conditions"},
                "quote_ref":{"type":"string","description":"user_rule: reference of the user message the quote comes from — the developer's message ref m00001 or s<session-uuid>/m00001 only"},
                "why_long_term":{"type":"string","description":"user_rule: why this stays relevant long term"},
                "audience":{"type":"string","enum":["main","worker","both"],"description":"who the entry is for; required for user_rule and proposal"},
                "backends":{"type":"array","items":{"type":"string","enum":["grok","pi","generic_agent","claude_code","codex","antigravity"],"description":"one worker backend"},"description":"proposal: worker backends the lesson applies to; empty means all"},
                "evidence":{"type":"array","items":{"type":"string"},"description":"proposal: nonempty list of references backing the proposal; same reference forms as sources"}
            },
            "required":["kind", "title", "body"],
            "additionalProperties":false
        });
        object(
            json!({"scope":{"type":"string","enum":["global","project"],"description":"memory scope the entry lives in"},"project_id":{"type":"string","description":"project key; forbidden for global scope"},
            "op":{"type":"string","enum":["create","update","invalidate"],"description":"create makes a new entry, update replaces one, invalidate marks one invalid"},
            "id":{"type":"string","description":"entry id such as n0003; update/invalidate only — create rejects it"},
            "expected_hash":{"type":"string","description":"update/invalidate only — the content_hash of the last write result, or read back with read_context; create rejects it"},
            "entry":json!({"type":"object","properties":entry["properties"],"required":entry["required"],"additionalProperties":false,"description":"entry content; required for create and update, forbidden for invalidate"}),
            "reason":{"type":"string","description":"nonempty reason for this write; required for user_rule and proposal, optional for notes"}}),
            &["scope", "op"],
        )
    }
    fn execute<'a>(&'a self, arguments: &'a str) -> ToolFuture<'a> {
        Box::pin(async move {
            let mut request: WriteRequest = serde_json::from_str::<WireRequest>(arguments)
                .map_err(|e| ToolError::InvalidArguments(e.to_string()))?
                .into_request()
                .map_err(ToolError::InvalidArguments)?;
            // Kind/field applicability is checked BEFORE any reference
            // resolution: a note illegally carrying rule/proposal
            // vocabulary reports the foreign field itself, never the
            // malformed-reference noise its invalid content would raise
            // (B1). Only this one check moves ahead — the rest of
            // `validate` keeps its in-lock order.
            if let Some(entry) = request.entry.as_ref()
                && let Some(field) = crate::memory::note_foreign_field(entry)
            {
                return Err(ToolError::Execution(
                    crate::memory::invalid_field(
                        field,
                        format!("{field} does not apply to a note — a note carries only kind, title, body and optional sources"),
                        Value::Null,
                    )
                    .to_string(),
                ));
            }
            // References are resolved per field and per index, so every
            // failure names its exact slot and keeps the underlying
            // resolution's own error class (B2).
            let mut runtime = Some(
                self.context
                    .lock()
                    .map_err(|_| ToolError::Execution("context lock poisoned".into()))?,
            );
            let mut state = None;
            if let Some(entry) = request.entry.as_ref() {
                let slots = slots_of(entry);
                // Phase 1, inside the runtime lock: the shape check and
                // the session-local `m…` resolution. A bare message
                // reference rewrites to its session-qualified form so it
                // stays resolvable in later sessions.
                let locked = runtime.as_deref().expect("the lock is held");
                let mut normalized = Vec::with_capacity(slots.len());
                for (hint, field, position, reference) in slots {
                    if let Err(failure) = crate::context::identity::ObjectRef::parse(&reference) {
                        // A malformed reference shape is InvalidArguments
                        // outright — the parse error is natural-language
                        // text without a stable code prefix, so it never
                        // goes through the splitter's guessing.
                        return Err(ToolError::Execution(
                            crate::memory::source_reference_error(
                                "InvalidArguments",
                                field.to_owned(),
                                position.index(),
                                &reference,
                                &failure,
                                hint,
                            )
                            .to_string(),
                        ));
                    }
                    let rewritten = if reference.starts_with('m') {
                        match locked.memory_source(&reference) {
                            Ok(rewritten) => rewritten,
                            Err(error) => {
                                // The classification reads the typed
                                // error, never the Display boilerplate:
                                // persistence and serialization failures
                                // of a cross-session read are the
                                // source's storage failing —
                                // PersistenceFailed/ValidationFailed
                                // exactly like the memory layer's own
                                // vocabulary — while an InvalidMessage
                                // already carries its "Code: " prefix
                                // or MemoryError JSON inside.
                                let inner = match error {
                                    crate::context::ContextError::Persistence(message) => {
                                        format!("PersistenceFailed: {message}")
                                    }
                                    crate::context::ContextError::Serialization(message) => {
                                        format!("ValidationFailed: {message}")
                                    }
                                    crate::context::ContextError::InvalidMessage(message) => {
                                        message
                                    }
                                    other => other.to_string(),
                                };
                                return Err(reference_failure(
                                    hint,
                                    field,
                                    position.index(),
                                    &reference,
                                    inner,
                                ));
                            }
                        }
                    } else {
                        reference.clone()
                    };
                    normalized.push((hint, field, position, rewritten));
                }
                let snapshot = locked.snapshot_state();
                drop(runtime.take());
                // Phase 2, lock released: the cross-scope normalization
                // qualifies task references and proves resolution.
                let mut finalized = Vec::with_capacity(normalized.len());
                for (hint, field, position, reference) in normalized {
                    match self.query.normalize_source(&reference, &snapshot) {
                        Ok(rewritten) => finalized.push((position, rewritten)),
                        Err(failure) => {
                            return Err(reference_failure(
                                hint,
                                field,
                                position.index(),
                                &reference,
                                failure,
                            ));
                        }
                    }
                }
                if let Some(entry) = request.entry.as_mut() {
                    for (position, rewritten) in finalized {
                        rewrite_slot(entry, position, rewritten);
                    }
                }
                state = Some(snapshot);
            }
            let state = match state {
                Some(state) => state,
                None => runtime
                    .as_deref()
                    .expect("the lock survives an entry-less write")
                    .snapshot_state(),
            };
            drop(runtime);
            let write = self
                .service
                .write(request, |reference| self.query.source(reference, &state));
            let result = match write {
                Ok(result) => result,
                Err(error) => {
                    if error.source_committed {
                        self.context
                            .lock()
                            .map_err(|_| {
                                ToolError::Execution(format!("{error}; context lock poisoned"))
                            })?
                            .note_memory_written();
                    }
                    if error.source_committed
                        && let Some(result) = &error.committed_result
                    {
                        let mut runtime = self.context.lock().map_err(|_| {
                            ToolError::Execution(format!("{error}; context lock poisoned"))
                        })?;
                        runtime.register_memory_proposal(result["proposal_created"].clone());
                        if result["registration"].is_object() {
                            runtime
                                .register_memory_rule(result["registration"].clone())
                                .map_err(|save| {
                                    ToolError::Execution(format!(
                                        "{error}; registration save failed: {save}"
                                    ))
                                })?;
                        }
                        runtime.invalidate_prediction_pub();
                    }
                    return Err(ToolError::Execution(error.to_string()));
                }
            };
            let mut runtime = self.context.lock().map_err(|_| {
                ToolError::Execution("context lock poisoned after memory commit".into())
            })?;
            runtime.note_memory_written();
            runtime.register_memory_proposal(result["proposal_created"].clone());
            let record = (|| -> Result<(), crate::context::ContextError> {
                if result["registration"].is_object() {
                    runtime.register_memory_rule(result["registration"].clone())?;
                }
                runtime.invalidate_prediction_pub();
                Ok(())
            })();
            if let Err(error) = record {
                return Err(ToolError::Execution(
                    json!({"error":"PersistenceFailed", "source_committed":true,
            "ref":result["ref"],"message":error.to_string()})
                    .to_string(),
                ));
            }
            Ok(result.to_string())
        })
    }
}
