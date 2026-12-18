//! Read-only source snapshots, readable rendering, deterministic search and
//! revision-bound pagination. Queries never create files or acquire write locks.
use super::budget::{Usage, estimate};
use super::{CanonicalBlock, ContextMessage, ContextRole, Origin};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub(crate) const RENDERER_VERSION: u32 = 4;

pub(crate) fn digest<T: Serialize + ?Sized>(value: &T) -> Result<String, String> {
    serde_json::to_vec(value)
        .map(crate::persist::sha256_hex)
        .map_err(|e| e.to_string())
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Identity {
    pub r#ref: String,
    pub scope: String,
    pub object_revision: String,
    pub record_type: String,
    pub origin: Origin,
    pub trust_class: String,
    pub evidence_status: String,
    pub tool_name: Option<String>,
    pub call_id: Option<String>,
    pub paired_refs: Vec<String>,
    pub task_id: Option<String>,
    pub timestamp: Option<String>,
    pub estimated_tokens: u64,
    pub visibility: String,
    pub covered_by: Option<String>,
    pub protection_reasons: Vec<String>,
    pub completeness: String,
    pub raw_form: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Part {
    pub text: String,
    pub decoded: Option<Value>,
    pub unreadable: bool,
    pub raw: Value,
    /// The owning tool call of a ToolUse part — the per-part attribution
    /// parallel calls of one assistant message need. Absent on every
    /// other part kind: text, tool results and opaque blocks carry no
    /// tool identity of their own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Record {
    pub identity: Identity,
    pub parts: Vec<Part>,
    pub raw: Value,
    pub query_activity: bool,
    pub call_ids: Vec<String>,
    pub tool_names: Vec<String>,
}
#[derive(Clone, Debug)]
pub(crate) struct Snapshot {
    pub revision: String,
    pub records: Vec<Record>,
    pub warnings: Vec<String>,
}
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Scope {
    #[default]
    Session,
    ProjectSessions,
    Tasks,
    Memory,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Selector {
    pub session_ids: Option<Vec<String>>,
    pub task_ids: Option<Vec<String>>,
    pub memory_scope: Option<String>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Filters {
    pub range: Option<Range>,
    pub record_types: Option<Vec<String>>,
    pub tool_names: Option<Vec<String>>,
    pub task_ids: Option<Vec<String>>,
    pub call_ids: Option<Vec<String>>,
    pub block_ids: Option<Vec<String>>,
    pub visibility: Option<Vec<String>>,
    pub protected: Option<bool>,
    pub time_from: Option<String>,
    pub time_to: Option<String>,
    /// Origin classes of the context records themselves — the typed
    /// `Origin` enum, snake_case. Misspelled values fail the argument
    /// parse instead of silently matching nothing.
    pub origins: Option<Vec<Origin>>,
}
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Range {
    pub start_ref: String,
    pub end_ref: String,
}
/// Lenient field parsing with a precise error: a range object that is
/// present at all must carry both endpoints as non-null strings — it is
/// never normalized away like the all-optional objects are. The
/// location prefix (`selector.range`/`filters.range`) is added by the
/// query tool, which knows which object the range sits in.
impl<'de> Deserialize<'de> for Range {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            start_ref: Option<String>,
            end_ref: Option<String>,
        }
        let raw = Raw::deserialize(deserializer)?;
        match (raw.start_ref, raw.end_ref) {
            (Some(start_ref), Some(end_ref)) => Ok(Self { start_ref, end_ref }),
            _ => Err(serde::de::Error::custom(
                "range requires start_ref and end_ref",
            )),
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SearchArgs {
    pub project_id: Option<String>,
    pub scope: Option<Scope>,
    pub selector: Option<Selector>,
    pub terms: Option<Vec<String>>,
    pub r#match: Option<String>,
    pub regex: Option<String>,
    pub filters: Option<Filters>,
    pub fields: Option<String>,
    pub include_unreadable: Option<bool>,
    pub include_raw_envelope: Option<bool>,
    pub case_sensitive: Option<bool>,
    pub sort: Option<String>,
    pub cursor: Option<String>,
    pub limit: Option<usize>,
}
impl SearchArgs {
    /// Sparse/strict-null normalization: `selector` and `filters` are
    /// all-optional, so objects carrying only nulls are exactly the
    /// omitted case — for behavior, validation and the pagination
    /// signature alike. A present `filters.range` object can never be
    /// all-null: it either failed to parse or carries both refs.
    pub(crate) fn normalize(&mut self) {
        if self.selector.as_ref().is_some_and(|selector| {
            selector.session_ids.is_none()
                && selector.task_ids.is_none()
                && selector.memory_scope.is_none()
        }) {
            self.selector = None;
        }
        if self.filters.as_ref().is_some_and(|filters| {
            filters.range.is_none()
                && filters.record_types.is_none()
                && filters.tool_names.is_none()
                && filters.task_ids.is_none()
                && filters.call_ids.is_none()
                && filters.block_ids.is_none()
                && filters.visibility.is_none()
                && filters.protected.is_none()
                && filters.time_from.is_none()
                && filters.time_to.is_none()
                && filters.origins.is_none()
        }) {
            self.filters = None;
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", try_from = "ReadTargetArgs")]
pub(crate) enum ReadTarget {
    Message {
        r#ref: String,
    },
    Range {
        start_ref: String,
        end_ref: String,
        per_record_lines: Option<usize>,
    },
    Block {
        block_id: String,
    },
    CallPair {
        call_id: String,
        session_id: Option<String>,
    },
    Object {
        r#ref: String,
    },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReadTargetKind {
    Message,
    Object,
    Range,
    Block,
    CallPair,
}
impl ReadTargetKind {
    fn name(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::Object => "object",
            Self::Range => "range",
            Self::Block => "block",
            Self::CallPair => "call_pair",
        }
    }
}
/// The flat wire shape of a read target: `kind` is required and non-null,
/// every other field is optional with null meaning absent. Required-field
/// and foreign-field errors name the exact kind and field.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReadTargetArgs {
    pub kind: ReadTargetKind,
    pub r#ref: Option<String>,
    pub start_ref: Option<String>,
    pub end_ref: Option<String>,
    pub per_record_lines: Option<usize>,
    pub block_id: Option<String>,
    pub call_id: Option<String>,
    pub session_id: Option<String>,
}
impl TryFrom<ReadTargetArgs> for ReadTarget {
    type Error = String;
    fn try_from(args: ReadTargetArgs) -> Result<Self, String> {
        let kind = args.kind.name();
        // Field names in declaration order: the first foreign non-null
        // field is reported; required-field checks report all missing.
        let set: Vec<&str> = [
            ("ref", args.r#ref.is_some()),
            ("start_ref", args.start_ref.is_some()),
            ("end_ref", args.end_ref.is_some()),
            ("per_record_lines", args.per_record_lines.is_some()),
            ("block_id", args.block_id.is_some()),
            ("call_id", args.call_id.is_some()),
            ("session_id", args.session_id.is_some()),
        ]
        .into_iter()
        .filter_map(|(name, is_set)| is_set.then_some(name))
        .collect();
        let foreign = |allowed: &[&str]| {
            set.iter()
                .find(|name| !allowed.contains(name))
                .map(|name| format!("target.kind={kind} does not take {name}"))
        };
        match args.kind {
            ReadTargetKind::Message | ReadTargetKind::Object => {
                if let Some(error) = foreign(&["ref"]) {
                    return Err(error);
                }
                let reference = args
                    .r#ref
                    .ok_or_else(|| format!("target.kind={kind} requires ref"))?;
                Ok(if args.kind == ReadTargetKind::Message {
                    Self::Message { r#ref: reference }
                } else {
                    Self::Object { r#ref: reference }
                })
            }
            ReadTargetKind::Range => {
                if args.start_ref.is_none() || args.end_ref.is_none() {
                    return Err("target.kind=range requires start_ref and end_ref".into());
                }
                if let Some(error) = foreign(&["start_ref", "end_ref", "per_record_lines"]) {
                    return Err(error);
                }
                Ok(Self::Range {
                    start_ref: args.start_ref.expect("checked"),
                    end_ref: args.end_ref.expect("checked"),
                    per_record_lines: args.per_record_lines,
                })
            }
            ReadTargetKind::Block => {
                if let Some(error) = foreign(&["block_id"]) {
                    return Err(error);
                }
                Ok(Self::Block {
                    block_id: args
                        .block_id
                        .ok_or_else(|| format!("target.kind={kind} requires block_id"))?,
                })
            }
            ReadTargetKind::CallPair => {
                if args.call_id.is_none() {
                    return Err("target.kind=call_pair requires call_id".into());
                }
                if let Some(error) = foreign(&["call_id", "session_id"]) {
                    return Err(error);
                }
                Ok(Self::CallPair {
                    call_id: args.call_id.expect("checked"),
                    session_id: args.session_id,
                })
            }
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Lines {
    pub start: Option<usize>,
    pub count: Option<usize>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReadArgs {
    pub project_id: Option<String>,
    pub scope: Option<Scope>,
    pub target: ReadTarget,
    pub view: Option<String>,
    pub part: Option<usize>,
    pub pointer: Option<String>,
    pub lines: Option<Lines>,
    pub cursor: Option<String>,
}
impl ReadArgs {
    /// Sparse/strict-null normalization: `lines` is all-optional, so an
    /// object carrying only nulls is exactly the omitted case — for both
    /// behavior and the pagination signature.
    pub(crate) fn normalize(&mut self) {
        if self
            .lines
            .as_ref()
            .is_some_and(|lines| lines.start.is_none() && lines.count.is_none())
        {
            self.lines = None;
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OutlineSelector {
    pub range: Option<Range>,
    pub block_id: Option<String>,
    pub user_turn_id: Option<String>,
    pub session_id: Option<String>,
    pub task_ids: Option<Vec<String>>,
    pub memory_scope: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OutlineArgs {
    pub project_id: Option<String>,
    pub scope: Option<Scope>,
    pub selector: Option<OutlineSelector>,
    pub group_by: Option<String>,
    pub cursor: Option<String>,
    pub limit: Option<usize>,
}
impl OutlineArgs {
    /// Sparse/strict-null normalization: every selector field is
    /// optional, so a selector carrying only nulls is exactly the
    /// omitted case — for behavior, validation and the pagination
    /// signature alike. A present `range` object can never be
    /// all-null: it either failed to parse or carries both refs.
    pub(crate) fn normalize(&mut self) {
        if self.selector.as_ref().is_some_and(|selector| {
            selector.range.is_none()
                && selector.block_id.is_none()
                && selector.user_turn_id.is_none()
                && selector.session_id.is_none()
                && selector.task_ids.is_none()
                && selector.memory_scope.is_none()
        }) {
            self.selector = None;
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Cursor {
    version: u32,
    revision: String,
    query: String,
    position: usize,
    offset: usize,
}
fn cursor(value: &Option<String>, revision: &str, query: &str) -> Result<(usize, usize), String> {
    let Some(value) = value else {
        return Ok((0, 0));
    };
    let cursor: Cursor =
        serde_json::from_str(value).map_err(|_| "InvalidArguments: invalid cursor".to_owned())?;
    if cursor.version != RENDERER_VERSION || cursor.revision != revision || cursor.query != query {
        return Err("CursorExpired: source, query, sort or renderer changed".into());
    }
    Ok((cursor.position, cursor.offset))
}
fn encode_cursor(
    revision: &str,
    query: &str,
    position: usize,
    offset: usize,
) -> Result<String, String> {
    serde_json::to_string(&Cursor {
        version: RENDERER_VERSION,
        revision: revision.into(),
        query: query.into(),
        position,
        offset,
    })
    .map_err(|e| e.to_string())
}
pub(crate) fn validate_selector(scope: Scope, selector: &Selector) -> Result<(), String> {
    let valid = match scope {
        Scope::Session => {
            selector.session_ids.is_none()
                && selector.task_ids.is_none()
                && selector.memory_scope.is_none()
        }
        Scope::ProjectSessions => selector.task_ids.is_none() && selector.memory_scope.is_none(),
        Scope::Tasks => selector.session_ids.is_none() && selector.memory_scope.is_none(),
        Scope::Memory => selector.session_ids.is_none() && selector.task_ids.is_none(),
    };
    if !valid {
        return Err("InvalidArguments: selector contradicts scope".into());
    }
    if selector
        .memory_scope
        .as_deref()
        .is_some_and(|s| !matches!(s, "global" | "project"))
    {
        return Err("InvalidArguments: memory_scope".into());
    }
    if let Some(ids) = &selector.task_ids {
        for id in ids {
            if id.is_empty()
                || id.len() > 64
                || !id.bytes().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || matches!(byte, b'-' | b'_')
                })
            {
                return Err("InvalidArguments: task IDs must use their canonical 1..64 lowercase ASCII encoding".into());
            }
        }
    }
    if let Some(ids) = &selector.session_ids {
        for id in ids {
            let parsed = uuid::Uuid::parse_str(id)
                .map_err(|_| "InvalidArguments: full session UUID required")?;
            if parsed.to_string() != *id {
                return Err("InvalidArguments: canonical session UUID required".into());
            }
        }
    }
    Ok(())
}
/// The structural self-reading tools: their RESULTS are invisible to
/// search (the query_activity rule), their calls are not. Shared by the
/// record builder and the search filter so both judge the same set.
pub(crate) fn is_query_tool(name: &str) -> bool {
    matches!(
        name,
        "context_status" | "context_outline" | "search_context" | "read_context" | "read_delivery"
    )
}

pub(crate) fn readable_parts(
    message: &ContextMessage,
    call_tools: &std::collections::BTreeMap<String, String>,
) -> Result<Vec<Part>, String> {
    message
        .blocks
        .iter()
        .map(|block| {
            let raw = serde_json::to_value(block).map_err(|e| e.to_string())?;
            match block {
                CanonicalBlock::Text { text } => Ok(Part {
                    text: text.clone(),
                    decoded: None,
                    unreadable: false,
                    raw: Value::String(text.clone()),
                    tool_name: None,
                    call_id: None,
                }),
                CanonicalBlock::Summary { topic, summary } => Ok(Part {
                    text: format!("{topic}\n{summary}"),
                    decoded: Some(raw.clone()),
                    unreadable: false,
                    raw,
                    tool_name: None,
                    call_id: None,
                }),
                CanonicalBlock::ToolUse {
                    name,
                    input,
                    call_id,
                } => Ok(Part {
                    text: format!(
                        "{name}\n{}",
                        serde_json::to_string_pretty(input).map_err(|e| e.to_string())?
                    ),
                    decoded: Some(input.clone()),
                    unreadable: false,
                    raw: input.clone(),
                    tool_name: Some(name.clone()),
                    call_id: Some(call_id.clone()),
                }),
                CanonicalBlock::ToolResult {
                    content, call_id, ..
                } => {
                    let decoded = if let Some(text) = content.as_str() {
                        serde_json::from_str::<Value>(text).ok()
                    } else {
                        Some(content.clone())
                    };
                    let text = match &decoded {
                        Some(json) => {
                            serde_json::to_string_pretty(json).map_err(|e| e.to_string())?
                        }
                        None => content.as_str().unwrap_or_default().into(),
                    };
                    // Every ToolResult — not only the first one of its
                    // message — attributes to the ToolUse block carrying
                    // ITS OWN call id in the invoking assistant message.
                    Ok(Part {
                        text,
                        decoded,
                        unreadable: false,
                        raw: content.clone(),
                        tool_name: call_tools.get(call_id).cloned(),
                        call_id: Some(call_id.clone()),
                    })
                }
                CanonicalBlock::Opaque { kind, payload } => {
                    let bytes = serde_json::to_vec(payload)
                        .map_err(|e| e.to_string())?
                        .len();
                    Ok(Part {
                        text: format!("[{kind}, {bytes} bytes, unreadable; read the original structure with the raw view]"),
                        decoded: Some(payload.clone()),
                        unreadable: true,
                        raw: payload.clone(),
                        tool_name: None,
                        call_id: None,
                    })
                }
            }
        })
        .collect()
}
pub(crate) fn message_record(
    message: &ContextMessage,
    reference: String,
    scope: &str,
    covered_by: Option<String>,
    protected: Vec<String>,
    paired: Vec<String>,
    call_tools: &std::collections::BTreeMap<String, String>,
) -> Result<Record, String> {
    let parts = readable_parts(message, call_tools)?;
    let raw = message.rendered_json().map_err(|e| e.to_string())?;
    // Per-result attribution of a Tool message: EVERY ToolResult block
    // resolves its own tool through the call-id map — a single message
    // legally carries several results of several tools. Only when all
    // results resolve to one and the same tool does the whole record
    // attribute to it; anything mixed or unresolvable attributes to no
    // tool rather than to an arbitrary first one.
    let result_names: Vec<Option<String>> = message
        .blocks
        .iter()
        .filter_map(|block| match block {
            CanonicalBlock::ToolResult { call_id, .. } => Some(call_tools.get(call_id).cloned()),
            _ => None,
        })
        .collect();
    let single_result_tool = if !result_names.is_empty()
        && result_names.iter().all(Option::is_some)
        && result_names
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            == 1
    {
        result_names[0].clone()
    } else {
        None
    };
    let record_type = match message.origin {
        Origin::UserInput => "user_input",
        Origin::RuntimeContinuation => "runtime_continuation",
        _ => match message.role {
            ContextRole::User => "user_input",
            ContextRole::Assistant => {
                if message.primary_tool_call().is_some() {
                    "tool_call"
                } else {
                    "model_text"
                }
            }
            ContextRole::Tool => "tool_result",
            ContextRole::System => "model_text",
        },
    };
    let identity = Identity {
        r#ref: reference,
        scope: scope.into(),
        object_revision: digest(message)?,
        record_type: record_type.into(),
        origin: message.origin,
        trust_class: if message.origin == Origin::UserInput {
            "user_expression"
        } else {
            "historical_data"
        }
        .into(),
        evidence_status: if message.origin == Origin::UserInput {
            "user_stated"
        } else {
            "unknown"
        }
        .into(),
        tool_name: if message.role == ContextRole::Tool {
            single_result_tool.clone()
        } else {
            message.primary_tool_call().map(|(name, _)| name.into())
        },
        call_id: message.primary_tool_call_id().map(str::to_owned),
        paired_refs: paired,
        task_id: message
            .metadata
            .get("task_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        timestamp: message
            .metadata
            .get("timestamp")
            .and_then(Value::as_str)
            .map(str::to_owned),
        estimated_tokens: estimate(&parts).map_err(|e| e.to_string())?,
        visibility: if covered_by.is_some() {
            "covered"
        } else if scope != "session" {
            "not_in_current_session"
        } else {
            "visible"
        }
        .into(),
        covered_by,
        protection_reasons: protected,
        completeness: "complete_received".into(),
        raw_form: if message.raw_payload.is_none()
            && matches!(
                message.blocks.as_slice(),
                [CanonicalBlock::Text { .. }]
                    | [CanonicalBlock::ToolResult {
                        content: Value::String(_),
                        ..
                    }]
            ) {
            "original_text"
        } else {
            "normalized_json"
        }
        .into(),
    };
    let call_ids = message
        .blocks
        .iter()
        .filter_map(|block| match block {
            CanonicalBlock::ToolUse { call_id, .. }
            | CanonicalBlock::ToolResult { call_id, .. } => Some(call_id.clone()),
            _ => None,
        })
        .collect();
    // Deduped in first-appearance order: ToolUse names of the message
    // plus every RESOLVED ToolResult name — a mixed multi-result message
    // answers for each of its tools in record-level filtering.
    let mut tool_names: Vec<String> = Vec::new();
    for name in message
        .blocks
        .iter()
        .filter_map(|block| match block {
            CanonicalBlock::ToolUse { name, .. } => Some(name.clone()),
            _ => None,
        })
        .chain(result_names.iter().flatten().cloned())
    {
        if !tool_names.contains(&name) {
            tool_names.push(name);
        }
    }
    // Query activity hides the RESULTS of the structural self-reading
    // tools. A multi-result message is hidden as a whole only when every
    // one of its results is a query tool's — a mixed message stays
    // visible so its ordinary results remain searchable (search excludes
    // the query-tool parts themselves). Without any per-result
    // attribution the legacy record-level judgement stands.
    let query_activity = if message.role != ContextRole::Tool {
        false
    } else if result_names.is_empty() {
        tool_names.iter().any(|name| is_query_tool(name))
    } else if result_names.iter().all(Option::is_some) {
        result_names
            .iter()
            .flatten()
            .all(|name| is_query_tool(name))
    } else if result_names.iter().any(Option::is_some) {
        false
    } else {
        tool_names.iter().any(|name| is_query_tool(name))
    };
    Ok(Record {
        identity,
        parts,
        raw,
        call_ids,
        tool_names,
        query_activity,
    })
}
/// True only for a memory entry reference — `global:` + id or
/// `project:<key>:` + id where the id is exactly what memory::Store
/// accepts (`valid_memory_id`). Task object refs like
/// `project:<key>:t<task>/delivery` fail the id check, so delivery
/// reads never pass as memory.
fn memory_entry_ref(reference: &str) -> bool {
    let id = if let Some(rest) = reference.strip_prefix("global:") {
        rest
    } else if let Some(rest) = reference.strip_prefix("project:") {
        match rest.rsplit_once(':') {
            Some((_, id)) => id,
            None => return false,
        }
    } else {
        return false;
    };
    crate::memory::valid_memory_id(id)
}

fn compact_identity(identity: &mut Value) {
    if let Some(fields) = identity.as_object_mut() {
        let protected = fields
            .remove("protection_reasons")
            .unwrap_or_else(|| json!([]));
        fields.retain(|key, _| {
            matches!(
                key.as_str(),
                "ref"
                    | "record_type"
                    | "origin"
                    | "tool_name"
                    | "task_id"
                    | "timestamp"
                    | "visibility"
                    | "covered_by"
                    | "protected"
            )
        });
        fields.entry("protected".to_owned()).or_insert(protected);
    }
}

/// HEAD's compaction plus exactly one carve-out: a part whose reference
/// is a memory entry keeps object_revision — the memory_write retry
/// handshake — through both compaction passes (limited runs a second
/// time inside check_result). Everything else loses it here, exactly
/// like HEAD: after the fit loop and the cursor are final.
fn compact_page_identities(value: &mut Value) {
    if let Some(identity) = value.get_mut("identity") {
        compact_identity(identity);
    }
    for key in ["items", "parts"] {
        if let Some(items) = value.get_mut(key).and_then(Value::as_array_mut) {
            for item in items {
                let keep = key == "parts"
                    && item
                        .get("identity")
                        .and_then(|identity| identity.get("ref"))
                        .and_then(Value::as_str)
                        .is_some_and(memory_entry_ref);
                let revision = keep.then(|| {
                    item.get("identity")
                        .and_then(|identity| identity.get("object_revision"))
                        .cloned()
                });
                if let Some(identity) = item.get_mut("identity") {
                    compact_identity(identity);
                }
                if let (Some(Some(revision)), Some(identity)) = (
                    revision,
                    item.get_mut("identity").and_then(Value::as_object_mut),
                ) {
                    identity.insert("object_revision".to_owned(), revision);
                }
            }
        }
    }
}

/// Test-only re-export of the compaction+fit pipeline the tools and
/// check_result share — the q15 regression drives the second pass
/// through it exactly the way check_result does.
#[cfg(test)]
pub(crate) fn limited_for_test(value: Value, tokens: u64, bytes: usize) -> Result<Value, String> {
    limited(value, tokens, bytes)
}

pub(crate) fn limited(mut value: Value, tokens: u64, bytes: usize) -> Result<Value, String> {
    // Keep richer metadata in the in-process renderer for explicit metadata
    // searches and raw inspection; do not repeat it on every result identity.
    compact_page_identities(&mut value);
    let mut budget = Usage::measure(&value, tokens, bytes).map_err(|e| e.to_string())?;
    value["budget"] = serde_json::to_value(budget).map_err(|e| e.to_string())?;
    for _ in 0..8 {
        let measured = Usage::measure(&value, tokens, bytes).map_err(|e| e.to_string())?;
        if measured.bytes == budget.bytes {
            if measured.exceeded() {
                return Err(format!(
                    "BudgetExceeded: {} tokens / {} bytes",
                    measured.estimated_tokens, measured.bytes
                ));
            }
            return Ok(value);
        }
        budget = measured;
        value["budget"] = serde_json::to_value(budget).map_err(|e| e.to_string())?;
    }
    Err("BudgetExceeded: result accounting did not converge".into())
}
fn base(snapshot: &Snapshot, total: usize) -> Value {
    json!({
        "snapshot_revision": snapshot.revision,
        "total": total,
        "items": [],
        "next_cursor": null,
        "warnings": snapshot.warnings
    })
}
fn within(value: &Value, tokens: u64, bytes: usize) -> bool {
    Usage::measure(value, tokens.saturating_sub(100), bytes.saturating_sub(400))
        .is_ok_and(|u| !u.exceeded())
}
fn message_order(reference: &str) -> Option<(&str, u64)> {
    let (scope, message) = reference.rsplit_once('/').unwrap_or(("", reference));
    let parsed = super::refs::MessageRef::parse(message).ok()?;
    Some((scope, parsed.sequence()))
}

fn filter(record: &Record, filters: &Filters) -> bool {
    let id = &record.identity;
    let member = |list: &Option<Vec<String>>, value: &str| {
        list.as_ref()
            .is_none_or(|list| list.iter().any(|v| v == value))
    };
    member(&filters.record_types, &id.record_type)
        && filters
            .origins
            .as_ref()
            .is_none_or(|origins| origins.contains(&id.origin))
        && filters
            .tool_names
            .as_ref()
            .is_none_or(|names| record.tool_names.iter().any(|name| names.contains(name)))
        && member(&filters.task_ids, id.task_id.as_deref().unwrap_or(""))
        && filters
            .call_ids
            .as_ref()
            .is_none_or(|ids| record.call_ids.iter().any(|id| ids.contains(id)))
        && member(
            &filters.block_ids,
            id.covered_by.as_deref().unwrap_or(&id.r#ref),
        )
        && member(&filters.visibility, &id.visibility)
        && filters
            .protected
            .is_none_or(|p| p != id.protection_reasons.is_empty())
        && filters.range.as_ref().is_none_or(|range| {
            match (
                message_order(&id.r#ref),
                message_order(&range.start_ref),
                message_order(&range.end_ref),
            ) {
                (Some((scope, value)), Some((start_scope, start)), Some((end_scope, end))) => {
                    scope == start_scope && scope == end_scope && value >= start && value <= end
                }
                _ => false,
            }
        })
        && filters.time_from.as_ref().is_none_or(|from| {
            id.timestamp
                .as_ref()
                .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
                .zip(chrono::DateTime::parse_from_rfc3339(from).ok())
                .is_some_and(|(time, from)| time >= from)
        })
        && filters.time_to.as_ref().is_none_or(|to| {
            id.timestamp
                .as_ref()
                .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
                .zip(chrono::DateTime::parse_from_rfc3339(to).ok())
                .is_some_and(|(time, to)| time <= to)
        })
}
pub(crate) fn search(
    snapshot: &Snapshot,
    args: &SearchArgs,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Value, String> {
    let terms = args.terms.as_ref();
    if terms.is_some() == args.regex.is_some() {
        return Err("InvalidArguments: exactly one of terms or regex required".into());
    }
    if terms
        .is_some_and(|terms| terms.is_empty() || terms.iter().any(|term| term.trim().is_empty()))
    {
        return Err("InvalidArguments: terms and individual terms must be nonempty".into());
    }
    let all = match args.r#match.as_deref().unwrap_or("all") {
        "all" => true,
        "any" => false,
        _ => return Err("InvalidArguments: match".into()),
    };
    if args
        .fields
        .as_deref()
        .is_some_and(|f| !matches!(f, "readable" | "readable_and_metadata"))
    {
        return Err("InvalidArguments: fields".into());
    }
    let sort = args.sort.as_deref().unwrap_or("relevance");
    if !matches!(sort, "relevance" | "oldest" | "newest") {
        return Err("InvalidArguments: sort".into());
    }
    let limit = args.limit.unwrap_or(20);
    if !(1..=100).contains(&limit) {
        return Err("InvalidArguments: limit 1..100".into());
    }
    let mut patterns = Vec::new();
    for pattern in terms
        .map(|t| t.iter().map(|t| regex::escape(t)).collect::<Vec<_>>())
        .unwrap_or_else(|| vec![args.regex.clone().expect("regex present")])
    {
        if args.regex.is_some() && pattern.len() > 4096 {
            return Err("InvalidArguments: regex exceeds 4 KiB".into());
        }
        patterns.push(
            regex::RegexBuilder::new(&pattern)
                .case_insensitive(!args.case_sensitive.unwrap_or(false))
                .size_limit(10 * 1024 * 1024)
                .build()
                .map_err(|e| format!("InvalidArguments: regex: {e}"))?,
        );
    }
    let mut signature = serde_json::to_value(args).map_err(|e| e.to_string())?;
    signature["cursor"] = Value::Null;
    let signature = digest(&signature)?;
    let source_revision = snapshot.revision.clone();
    let (start, offset) = cursor(&args.cursor, &source_revision, &signature)?;
    if offset != 0 {
        return Err("CursorExpired: invalid search position".into());
    }
    let filters = args.filters.clone().unwrap_or_default();
    for time in [&filters.time_from, &filters.time_to].into_iter().flatten() {
        chrono::DateTime::parse_from_rfc3339(time)
            .map_err(|_| "InvalidArguments: time filters require RFC3339 timestamps")?;
    }
    if let Some(range) = &filters.range {
        match (message_order(&range.start_ref),message_order(&range.end_ref)) {
            (Some((a,start)),Some((b,end))) if a==b&&start<=end=>{},
            _ => return Err(
                "InvalidArguments: range must contain ordered canonical message references in one session".into(),
            ),
        }
    }
    let mut hits = Vec::new();
    for record in &snapshot.records {
        // Cooperative checkpoint: between scanned records.
        if cancel.is_some_and(|cancel| cancel.load(std::sync::atomic::Ordering::Acquire)) {
            return Err("abandoned".into());
        }
        if !filter(record, &filters) || record.query_activity {
            continue;
        }
        // Parallel tool calls share one assistant message, so tool
        // filtering is a PART decision, not a record decision: a ToolUse
        // part participates only when every given tool filter lands on
        // ITS OWN call — `tool_names` and `call_ids` together must hit
        // the same call — and explanatory text (which belongs to no
        // call) never participates once any tool filter is active.
        // Records without tool parts (results, user input, memory,
        // tasks) are unaffected here; their record-level filters apply.
        // A mixed multi-result message additionally turns part filtering
        // on by itself: its query-tool RESULT parts never participate —
        // regardless of any user filter — while its ordinary results
        // stay searchable.
        let tool_filtering = filters.tool_names.is_some() || filters.call_ids.is_some();
        let has_tool_parts = record.parts.iter().any(|part| part.tool_name.is_some());
        let is_query_result_part = |part: &Part| {
            record.identity.record_type == "tool_result"
                && part
                    .tool_name
                    .as_ref()
                    .is_some_and(|name| is_query_tool(name))
        };
        let part_filtering =
            (tool_filtering && has_tool_parts) || record.parts.iter().any(&is_query_result_part);
        let part_allowed = |part: &Part| {
            if !part_filtering {
                return true;
            }
            if is_query_result_part(part) {
                return false;
            }
            if part.tool_name.is_none() {
                return false;
            }
            // Both filters must land on the SAME call — and a missing
            // per-part attribution never counts as a match (the old
            // `.zip().is_none_or()` read a missing call_id as a pass).
            let name_ok = filters.tool_names.as_ref().is_none_or(|names| {
                part.tool_name
                    .as_ref()
                    .is_some_and(|name| names.contains(name))
            });
            let call_ok = filters.call_ids.as_ref().is_none_or(|ids| {
                part.call_id
                    .as_ref()
                    .is_some_and(|call_id| ids.contains(call_id))
            });
            name_ok && call_ok
        };
        // No allowed part at all: the whole record is out. Without this
        // early exit the metadata identity and the (empty) raw envelope
        // would still contribute hits for a record the user filtered
        // away entirely.
        if part_filtering && !record.parts.iter().any(&part_allowed) {
            continue;
        }
        // The scrubbed identity this search answers with: under part
        // filtering it reflects only the ALLOWED parts — a single
        // uniform tool keeps its name, several distinct tools answer
        // none (call ids are tracked separately so two calls of one
        // tool still keep the tool name). Without filtering, a record
        // mixing several distinct tools across its parts no longer
        // claims the first one; single-tool records are untouched.
        let mut effective_identity = record.identity.clone();
        if part_filtering {
            let mut allowed_names: std::collections::BTreeSet<&str> =
                std::collections::BTreeSet::new();
            let mut allowed_calls: std::collections::BTreeSet<&str> =
                std::collections::BTreeSet::new();
            for part in record.parts.iter().filter(|part| part_allowed(part)) {
                if let Some(name) = &part.tool_name {
                    allowed_names.insert(name.as_str());
                }
                if let Some(call_id) = &part.call_id {
                    allowed_calls.insert(call_id.as_str());
                }
            }
            effective_identity.tool_name = if allowed_names.len() == 1 {
                allowed_names.iter().next().map(|name| (*name).to_owned())
            } else {
                None
            };
            effective_identity.call_id = if allowed_calls.len() == 1 {
                allowed_calls.iter().next().map(|call| (*call).to_owned())
            } else {
                None
            };
        } else {
            let distinct_tools: std::collections::BTreeSet<&str> = record
                .parts
                .iter()
                .filter_map(|part| part.tool_name.as_deref())
                .collect();
            // A Text + ToolUse mixture cannot attribute a metadata/raw
            // hit to its one tool either: the explanatory text belongs
            // to no call, so the scrubbed baseline answers no tool.
            if distinct_tools.len() > 1
                || (has_tool_parts && record.parts.iter().any(|part| part.tool_name.is_none()))
            {
                effective_identity.tool_name = None;
                effective_identity.call_id = None;
            }
        }
        let mut texts = record
            .parts
            .iter()
            .enumerate()
            .filter(|(_, part)| {
                part_allowed(part)
                    && part.decoded.is_none()
                    && (!part.unreadable || args.include_unreadable.unwrap_or(false))
            })
            .map(|(part, value)| (part, value.text.clone()))
            .collect::<Vec<_>>();
        // Search literal JSON string leaves as readable body, not only their
        // pretty-printed escaping. Retain the part and pointer for exact reads.
        fn leaves(value: &Value, pointer: String, output: &mut Vec<(String, String)>) {
            match value {
                Value::String(text) => output.push((pointer, text.clone())),
                Value::Array(items) => {
                    for (index, item) in items.iter().enumerate() {
                        leaves(item, format!("{pointer}/{index}"), output);
                    }
                }
                Value::Object(fields) => {
                    for (key, value) in fields {
                        leaves(
                            value,
                            format!("{pointer}/{}", key.replace('~', "~0").replace('/', "~1")),
                            output,
                        );
                    }
                }
                other => output.push((pointer, other.to_string())),
            }
        }
        // Every allowed ToolUse part contributes its tool name as
        // searchable text keyed to its own index — the name of a
        // disallowed sibling call can never pull this record into a
        // filtered result, and a hit on the name attributes to the part
        // whose call it actually is.
        for (index, part) in record.parts.iter().enumerate() {
            if part_allowed(part)
                && let Some(name) = &part.tool_name
            {
                texts.push((index, name.clone()));
            }
        }
        let mut leaf_pointers = std::collections::HashMap::new();
        for (part, body) in record.parts.iter().enumerate().filter(|(_, p)| {
            part_allowed(p) && (!p.unreadable || args.include_unreadable.unwrap_or(false))
        }) {
            if let Some(decoded) = &body.decoded {
                let mut values = Vec::new();
                if record.identity.record_type == "memory" {
                    for key in [
                        "title",
                        "body",
                        "summary",
                        "applies",
                        "quote",
                        "why_long_term",
                    ] {
                        if let Some(value) = decoded.get(key) {
                            leaves(value, format!("/{key}"), &mut values);
                        }
                    }
                } else if record.identity.scope == "tasks"
                    && record.identity.record_type == "tool_result"
                {
                    for pointer in [
                        "/last_result/summary",
                        "/last_result/remaining_issues",
                        "/received/final_message",
                        "/received/delivery",
                        "/received/observations",
                    ] {
                        if let Some(value) = decoded.pointer(pointer) {
                            leaves(value, pointer.into(), &mut values);
                        }
                    }
                } else {
                    leaves(decoded, String::new(), &mut values);
                }
                for (pointer, text) in values {
                    let synthetic = record.parts.len() + texts.len();
                    leaf_pointers.insert(synthetic, (part, pointer));
                    texts.push((synthetic, text));
                }
            }
        }
        if args.fields.as_deref() == Some("readable_and_metadata") {
            // The metadata view is scrubbed of the disallowed calls'
            // identity: tool_name and call_id answer only for the
            // allowed parts or not at all — an unrelated call can never
            // bypass the filter by contributing a hit through the
            // identity text.
            texts.push((
                usize::MAX,
                serde_json::to_string(&effective_identity).map_err(|e| e.to_string())?,
            ));
        }
        if args.include_raw_envelope.unwrap_or(false) {
            let raw = if part_filtering {
                // Only the allowed parts' raw values join the raw
                // envelope: sibling calls stay unsearchable end to end.
                let parts_raw = record
                    .parts
                    .iter()
                    .filter(|part| part_allowed(part))
                    .map(|part| part.raw.clone())
                    .collect::<Vec<_>>();
                serde_json::to_string(&parts_raw).map_err(|e| e.to_string())?
            } else {
                serde_json::to_string(&record.raw).map_err(|e| e.to_string())?
            };
            texts.push((usize::MAX - 1, raw));
        }
        let mut matched = BTreeSet::new();
        let mut count = 0;
        let mut snippets = Vec::new();
        for (part, text) in texts {
            let mut ranges = Vec::new();
            for (term, pattern) in patterns.iter().enumerate() {
                for found in pattern.find_iter(&text) {
                    matched.insert(term);
                    count += 1;
                    ranges.push((found.start(), found.end()));
                }
            }
            ranges.sort();
            let chars = text
                .char_indices()
                .map(|(i, _)| i)
                .chain(std::iter::once(text.len()))
                .collect::<Vec<_>>();
            let mut windows: Vec<(usize, usize)> = Vec::new();
            for (start, end) in &ranges {
                let a = chars.partition_point(|p| p < start).saturating_sub(160);
                let b = (chars.partition_point(|p| p < end) + 160).min(chars.len() - 1);
                let window = (chars[a], chars[b]);
                if let Some(last) = windows.last_mut().filter(|last| last.1 >= window.0) {
                    last.1 = last.1.max(window.1);
                } else {
                    windows.push(window);
                }
            }
            for (a, b) in windows
                .into_iter()
                .take(3usize.saturating_sub(snippets.len()))
            {
                let max_end = text[a..b]
                    .char_indices()
                    .nth(480)
                    .map(|(n, _)| a + n)
                    .unwrap_or(b);
                let match_ranges = ranges
                    .iter()
                    .filter(|(start, end)| *start < max_end && *end > a)
                    .map(|(start, end)| {
                        json!({
                            "start": start.saturating_sub(a), "end": end.min(&max_end) - a
                        })
                    })
                    .collect::<Vec<_>>();
                // Synthetic leaf indexes map back through leaf_pointers
                // to the REAL part index before any part lookup — the
                // synthetic position never indexes `parts` directly.
                let real_part = leaf_pointers.get(&part).map(|p| p.0).unwrap_or(part);
                let mut snippet = json!({
                    "text": &text[a..max_end],
                    "part": real_part,
                    "pointer": leaf_pointers.get(&part).map(|p| &p.1),
                    "line_start": text[..a].bytes().filter(|b| *b == b'\n').count() + 1,
                    "line_end": text[..max_end].bytes().filter(|b| *b == b'\n').count() + 1,
                    "partial": max_end < b,
                    "match_ranges": match_ranges
                });
                let (tool_name, call_id) = record
                    .parts
                    .get(real_part)
                    .map(|part| (part.tool_name.clone(), part.call_id.clone()))
                    .unwrap_or((None, None));
                if let Some(tool_name) = tool_name {
                    snippet["tool_name"] = json!(tool_name);
                }
                if let Some(call_id) = call_id {
                    snippet["call_id"] = json!(call_id);
                }
                snippets.push(snippet);
            }
        }
        if !matched.is_empty() && (!all || matched.len() == patterns.len()) {
            let timestamp = record
                .identity
                .timestamp
                .as_ref()
                .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
                .map(|time| time.timestamp_millis());
            // The hit's identity derives from the ALREADY-SCRUBBED
            // effective identity — it never falls back to the raw
            // record identity of an excluded sibling tool. Real
            // non-tool text parts (part index inside `parts`, no tool
            // name) mix differently from synthetic metadata/raw
            // snippets (index outside `parts`, same owner as some
            // allowed part): a hit mixing tool parts with real
            // non-tool text or spanning several distinct tools answers
            // no tool name; a hit of one tool's snippets — even with
            // metadata/raw snippets alongside — answers that tool; a
            // hit of only metadata/raw snippets keeps the scrubbed
            // attribution verbatim.
            let mut identity = effective_identity.clone();
            let mut hit_tools: std::collections::BTreeSet<String> =
                std::collections::BTreeSet::new();
            let mut hit_calls: std::collections::BTreeSet<String> =
                std::collections::BTreeSet::new();
            let mut saw_real_non_tool = false;
            for snippet in &snippets {
                if let Some(name) = snippet["tool_name"].as_str() {
                    hit_tools.insert(name.to_owned());
                }
                if let Some(call) = snippet["call_id"].as_str() {
                    hit_calls.insert(call.to_owned());
                }
                let part_index = snippet["part"].as_u64().unwrap_or(u64::MAX) as usize;
                if part_index < record.parts.len() && record.parts[part_index].tool_name.is_none() {
                    saw_real_non_tool = true;
                }
            }
            // Records carrying tool parts attribute strictly by the hit:
            // real non-tool text belongs to no call, so a text-only hit
            // — like a multi-tool hit — answers no tool at all; one
            // tool's snippets (metadata/raw alongside included) answer
            // that tool and, when uniform, its call; metadata/raw-only
            // hits keep the scrubbed effective identity untouched.
            // Records without any tool part keep their original
            // attribution verbatim.
            if has_tool_parts {
                if hit_tools.len() >= 2 || saw_real_non_tool {
                    identity.tool_name = None;
                    identity.call_id = None;
                } else if hit_tools.len() == 1 {
                    identity.tool_name = hit_tools.iter().next().cloned();
                    identity.call_id = if hit_calls.len() == 1 {
                        hit_calls.iter().next().cloned()
                    } else {
                        None
                    };
                }
            }
            hits.push((
                matched.len(),
                count,
                timestamp,
                record.identity.r#ref.clone(),
                json!({
                    "identity": identity,
                    "matched_term_count": matched.len(),
                    "match_count": count,
                    "snippets": snippets
                }),
            ));
        }
    }
    hits.sort_by(|a, b| {
        let order = match sort {
            "oldest" => a.2.cmp(&b.2),
            "newest" => b.2.cmp(&a.2),
            _ => b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(b.2.cmp(&a.2)),
        };
        order.then(a.3.cmp(&b.3))
    });
    if start > hits.len() {
        return Err("CursorExpired: search position".into());
    }
    let mut output = base(snapshot, hits.len());
    output["snapshot_revision"] = json!(source_revision);
    let mut next = start;
    for hit in hits.iter().skip(start).take(limit) {
        output["items"]
            .as_array_mut()
            .expect("items")
            .push(hit.4.clone());
        if !within(&output, 4000, 16384) {
            output["items"].as_array_mut().expect("items").pop();
            break;
        }
        next += 1;
    }
    if next < hits.len() {
        if next == start {
            return Err("BudgetExceeded: one search identity/snippet cannot fit page".into());
        }
        output["next_cursor"] = json!(encode_cursor(&source_revision, &signature, next, 0)?);
    }
    limited(output, 4000, 16384)
}
pub(crate) fn outline(snapshot: &Snapshot, args: &OutlineArgs) -> Result<Value, String> {
    let limit = args.limit.unwrap_or(50);
    if !(1..=200).contains(&limit) {
        return Err("InvalidArguments: outline limit 1..200".into());
    }
    if args
        .group_by
        .as_deref()
        .is_some_and(|g| !matches!(g, "none" | "user_turn"))
    {
        return Err("InvalidArguments: group_by".into());
    }
    let mut signature = serde_json::to_value(args).map_err(|e| e.to_string())?;
    signature["cursor"] = Value::Null;
    let signature = digest(&signature)?;
    let source_revision = digest(&(
        &snapshot.revision,
        snapshot
            .records
            .iter()
            .map(|record| {
                (
                    &record.identity.r#ref,
                    &record.identity.object_revision,
                    &record.identity.visibility,
                )
            })
            .collect::<Vec<_>>(),
    ))?;
    let (start, offset) = cursor(&args.cursor, &source_revision, &signature)?;
    if offset != 0 || start > snapshot.records.len() {
        return Err("CursorExpired: outline position".into());
    }
    let mut output = base(snapshot, snapshot.records.len());
    output["snapshot_revision"] = json!(source_revision);
    let mut next = start;
    let mut user_turn = None;
    for (index, record) in snapshot.records.iter().enumerate() {
        if record.identity.record_type == "user_input" {
            user_turn = Some(record.identity.r#ref.clone());
        }
        if index < start {
            continue;
        }
        if next - start >= limit {
            break;
        }
        let preview = record
            .parts
            .iter()
            .filter(|p| !p.unreadable)
            .map(|p| p.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
            .chars()
            .take(120)
            .collect::<String>();
        let user_turn_id = if args.group_by.as_deref() == Some("user_turn") {
            user_turn.clone()
        } else {
            None
        };
        output["items"].as_array_mut().expect("items").push(json!({
            "identity": record.identity, "preview": preview, "user_turn_id": user_turn_id
        }));
        if !within(&output, 4000, 16384) {
            output["items"].as_array_mut().expect("items").pop();
            break;
        }
        next += 1;
    }
    if next < snapshot.records.len() {
        if next == start {
            return Err("BudgetExceeded: outline identity cannot fit page".into());
        }
        output["next_cursor"] = json!(encode_cursor(&source_revision, &signature, next, 0)?);
    }
    limited(output, 4000, 16384)
}

pub(crate) fn read(snapshot: &Snapshot, args: &ReadArgs, delivery: bool) -> Result<Value, String> {
    read_rendered(snapshot, args, delivery, |value| value)
}

/// `read` with an extra revision input folded into the page cursor's
/// source revision. `None` is byte-for-byte the historical behavior —
/// every ordinary session, task and delivery pagination digest the
/// same tuple they always did. Exact memory object reads pass the
/// record-set digest: the effective-status line and the changed-source
/// notices live in the record text and raw but NOT in the file hash
/// `identity.object_revision` carries, so a wiki publication or a
/// source-note edit would otherwise leave a continuation cursor valid
/// while the page contents moved under it.
pub(crate) fn read_with_revision(
    snapshot: &Snapshot,
    args: &ReadArgs,
    delivery: bool,
    extra_revision: Option<&str>,
) -> Result<Value, String> {
    read_rendered_impl(snapshot, args, delivery, extra_revision, |value| value)
}

pub(crate) fn read_rendered(
    snapshot: &Snapshot,
    args: &ReadArgs,
    delivery: bool,
    render: impl Fn(Value) -> Value,
) -> Result<Value, String> {
    read_rendered_impl(snapshot, args, delivery, None, render)
}

fn read_rendered_impl(
    snapshot: &Snapshot,
    args: &ReadArgs,
    delivery: bool,
    extra_revision: Option<&str>,
    render: impl Fn(Value) -> Value,
) -> Result<Value, String> {
    let raw = match args.view.as_deref().unwrap_or("text") {
        "text" => false,
        "raw" => true,
        _ => return Err("InvalidArguments: view".into()),
    };
    let mut records = Vec::new();
    match &args.target {
        ReadTarget::Message { r#ref } | ReadTarget::Object { r#ref } => records.extend(
            snapshot
                .records
                .iter()
                .filter(|r| &r.identity.r#ref == r#ref),
        ),
        ReadTarget::Block { block_id } => records.extend(
            snapshot
                .records
                .iter()
                .filter(|r| &r.identity.r#ref == block_id && r.identity.record_type == "summary"),
        ),
        ReadTarget::Range {
            start_ref, end_ref, ..
        } => {
            let start = snapshot
                .records
                .iter()
                .position(|r| &r.identity.r#ref == start_ref)
                .ok_or("UnknownRef: range start")?;
            let end = snapshot
                .records
                .iter()
                .position(|r| &r.identity.r#ref == end_ref)
                .ok_or("UnknownRef: range end")?;
            if start > end {
                return Err("InvalidArguments: reversed range".into());
            }
            records.extend(snapshot.records[start..=end].iter());
        }
        ReadTarget::CallPair {
            call_id,
            session_id,
        } => {
            records.extend(snapshot.records.iter().filter(|r| {
                r.call_ids.contains(call_id)
                    && session_id
                        .as_ref()
                        .is_none_or(|id| r.identity.r#ref.starts_with(&format!("s{id}/")))
            }));
        }
    }
    if records.is_empty() {
        return Err("UnknownRef: no matching original object".into());
    }
    let (start_line, count) = args
        .lines
        .as_ref()
        .map(|l| (l.start.unwrap_or(1), l.count.unwrap_or(200)))
        .unwrap_or((1, 200));
    if start_line == 0 || count == 0 {
        return Err("InvalidArguments: lines are 1-based and count must be positive".into());
    }
    let mut selections = Vec::new();
    for record in records {
        let per_record = match &args.target {
            ReadTarget::Range {
                per_record_lines, ..
            } => per_record_lines.unwrap_or(100),
            _ => count,
        };
        if per_record == 0 {
            return Err("InvalidArguments: per_record_lines must be positive".into());
        }
        let selected_parts =
            if raw && args.part.is_none() && record.identity.raw_form == "normalized_json" {
                vec![Part {
                    text: String::new(),
                    decoded: Some(record.raw.clone()),
                    unreadable: false,
                    raw: record.raw.clone(),
                    tool_name: None,
                    call_id: None,
                }]
            } else {
                record.parts.clone()
            };
        for (index, part) in selected_parts.iter().enumerate() {
            if args.part.is_some_and(|p| p != index) {
                continue;
            }
            let text = if let Some(pointer) = &args.pointer {
                let decoded = part
                    .decoded
                    .as_ref()
                    .ok_or("InvalidPointer: selected part has no JSON structure")?;
                let selected = decoded
                    .pointer(pointer)
                    .ok_or("InvalidPointer: RFC6901 pointer not found")?;
                if !raw && selected.is_string() {
                    selected.as_str().expect("string").into()
                } else {
                    serde_json::to_string_pretty(selected).map_err(|e| e.to_string())?
                }
            } else if raw {
                match &part.raw {
                    Value::String(text) => text.clone(),
                    value => serde_json::to_string_pretty(value).map_err(|e| e.to_string())?,
                }
            } else {
                part.text.clone()
            };
            let mut starts = vec![0];
            for (offset, ch) in text.char_indices() {
                if ch == '\n' {
                    starts.push(offset + 1);
                }
            }
            if start_line > starts.len() {
                return Err("InvalidArguments: line start exceeds selected part".into());
            }
            let a = starts[start_line - 1];
            let b = starts
                .get((start_line - 1).saturating_add(count.min(per_record)))
                .copied()
                .unwrap_or(text.len());
            selections.push((
                record.identity.clone(),
                index,
                text[a..b].to_owned(),
                start_line,
            ));
        }
    }
    if selections.is_empty() {
        return Err("InvalidArguments: part index out of bounds".into());
    }
    let mut signature = serde_json::to_value(args).map_err(|e| e.to_string())?;
    signature["cursor"] = Value::Null;
    let signature = digest(&(signature, delivery))?;
    let source_revision = match extra_revision {
        None => digest(
            &selections
                .iter()
                .map(|(identity, part, _, _)| (&identity.r#ref, &identity.object_revision, part))
                .collect::<Vec<_>>(),
        )?,
        Some(extra) => digest(&(
            selections
                .iter()
                .map(|(identity, part, _, _)| (&identity.r#ref, &identity.object_revision, part))
                .collect::<Vec<_>>(),
            extra,
        ))?,
    };
    let (mut position, mut offset) = cursor(&args.cursor, &source_revision, &signature)?;
    // Exact memory object reads are the one surface carrying
    // identity.object_revision — the hash the memory_write conflict
    // recovery is told to read back. Every other read, enumeration and
    // search surface drops it: it is wire weight with no consumer.
    let (tokens, bytes) = if delivery {
        (32768, 131072)
    } else {
        (8000, 32768)
    };
    let mut output = json!({
        "snapshot_revision": source_revision, "parts": [],
        "next_cursor": null, "warnings": snapshot.warnings
    });
    while let Some((identity, part, text, start)) = selections.get(position) {
        if !text.is_char_boundary(offset) {
            return Err("CursorExpired: invalid Unicode inline position".into());
        }
        let line_start = start + text[..offset].bytes().filter(|b| *b == b'\n').count();
        let boundaries = text[offset..]
            .char_indices()
            .map(|(p, _)| p + offset)
            .chain(std::iter::once(text.len()))
            .collect::<Vec<_>>();
        let mut low = 0;
        let mut high = boundaries.len();
        while low + 1 < high {
            let mid = (low + high) / 2;
            let end = boundaries[mid];
            let mut candidate = output.clone();
            let partial_line = (offset > 0 && !text[..offset].ends_with('\n'))
                || (end < text.len() && !text[..end].ends_with('\n'));
            candidate["parts"].as_array_mut().expect("parts").push(json!({
                "identity": identity, "part": part, "pointer": args.pointer,
                "line_start": line_start,
                "line_end": line_start + text[offset..end].bytes().filter(|b| *b == b'\n').count(),
                "text": &text[offset..end], "partial_line": partial_line,
                "raw_form": identity.raw_form, "next_position": {"byte_offset": end}
            }));
            if within(&render(candidate), tokens, bytes) {
                low = mid;
            } else {
                high = mid;
            }
        }
        let end = boundaries[low];
        if end == offset && !text.is_empty() {
            if output["parts"].as_array().expect("parts").is_empty() {
                return Err(
                    "BudgetExceeded: identity leaves no room for a Unicode character".into(),
                );
            }
            break;
        }
        let partial_line = (offset > 0 && !text[..offset].ends_with('\n'))
            || (end < text.len() && !text[..end].ends_with('\n'));
        let next_position = if end < text.len() {
            Some(json!({"byte_offset": end}))
        } else {
            None
        };
        output["parts"].as_array_mut().expect("parts").push(json!({
            "identity": identity, "part": part, "pointer": args.pointer,
            "line_start": line_start,
            "line_end": line_start + text[offset..end].bytes().filter(|b| *b == b'\n').count(),
            "text": &text[offset..end], "partial_line": partial_line,
            "raw_form": identity.raw_form, "next_position": next_position
        }));
        if end < text.len() {
            offset = end;
            break;
        }
        position += 1;
        offset = 0;
    }
    if position < selections.len() {
        output["next_cursor"] = json!(encode_cursor(
            &source_revision,
            &signature,
            position,
            offset
        )?);
    }
    limited(render(output), tokens, bytes)
}
