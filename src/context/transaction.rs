//! Protocol turn bookkeeping and the single-step range compression commit.
//! Compressing validates every range first, then applies atomically; there
//! is no pending state.
use super::state::ContextState;
use super::{
    CanonicalBlock, CompressionBlock, ContextError, ContextMessage, ContextRole, MessageId, Origin,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct ProtocolTurn {
    pub id: u64,
    pub start_ref: String,
    pub start_origin: Origin,
    pub closed_by: Option<String>,
    pub legacy_boundary: bool,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct ResponseGroup {
    pub id: String,
    pub message_refs: Vec<String>,
    pub protocol: String,
    pub turn_id: Option<u64>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct ViewState {
    pub response_groups: Vec<ResponseGroup>,
    pub protocol_turns: Vec<ProtocolTurn>,
    pub model_identity: Option<String>,
    pub cache_anchors: super::cache::CacheAnchors,
    /// Calibration samples are read back; `configure_model` keeps them only
    /// for the same identity. Identities from before 2026-11-04 were plain
    /// strings, never equal to today's digests, so those samples are dropped.
    #[serde(default)]
    pub budget_state: super::request_budget::BudgetState,
    pub last_sent_request_manifest: Option<super::request_budget::RequestManifest>,
    #[serde(default)]
    pub usage_records: Vec<super::request_budget::UsageRecord>,
    /// The frozen memory prefix (§2): human input, reopening, partial
    /// compression and undo never re-render it; changes travel as
    /// persistent tail notices committed atomically with the sent
    /// request. Files written before the prefix carry the old
    /// `memory_snapshot` object and are converted in `load`.
    #[serde(default)]
    pub memory_prefix: super::memory_prefix::MemoryPrefix,
    /// Count of prefix freezes of this session — the manifest's
    /// `memory_snapshot_revision` slot reuses it. Informational only.
    #[serde(default)]
    pub memory_revision: u64,
    pub content_store: super::content::ContentStore,
    /// The task_returned reminder machinery was removed: nothing new
    /// writes this key. Old files carry it as a sibling of working_state;
    /// `load` validates and drops it in the legacy conversion (§2.5).
    /// `context/report` keeps emitting an empty `intent_reminders` for
    /// clients that render that block.
    #[serde(default)]
    pub new_memory_rules: Vec<Value>,
    #[serde(skip)]
    pub created_memory_proposals: Vec<Value>,
    /// Anthropic thinking waterline: assistant records with id at or below
    /// this id are projected without their thinking/redacted_thinking
    /// blocks (a continuous strip from the front, which is legal). Absent
    /// in files written before single-step compression; `load` initializes
    /// it to the last message id once, because the projection changes of
    /// the new protocol already invalidate every older prefix.
    #[serde(default)]
    pub thinking_cutoff: Option<MessageId>,
}
fn invalid(message: impl Into<String>) -> ContextError {
    ContextError::InvalidMessage(message.into())
}

/// Range-validation failures are the model's argument errors, distinct
/// from internal invalid-state failures at the type level.
fn invalid_range(message: impl Into<String>) -> ContextError {
    ContextError::InvalidRange(message.into())
}
pub(super) fn ref_for(state: &ContextState, id: &MessageId) -> Result<String, ContextError> {
    state
        .message_ref_for(id)
        .ok_or_else(|| invalid("UnknownRef: message identity"))
}
pub(super) fn real_user(message: &ContextMessage) -> bool {
    message.origin == Origin::UserInput
        || (message.origin == Origin::Legacy && message.role == ContextRole::User)
}

/// Responses strict mode requires every property key but expresses
/// optionality as `anyOf: [T, null]` — a model obeying the strict schema
/// legitimately returns `"decisions": null`. Accept missing and null alike,
/// while wrong types (numbers, objects, non-string items) still fail.
fn nullable_string_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<Vec<String>>::deserialize(deserializer)?.unwrap_or_default())
}

/// One requested compression range, the only primitive of `compress_context`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RangeSpec {
    pub start_ref: String,
    pub end_ref: String,
    pub topic: String,
    pub state: Vec<String>,
    #[serde(default, deserialize_with = "nullable_string_vec")]
    pub decisions: Vec<String>,
    #[serde(default, deserialize_with = "nullable_string_vec")]
    pub constraints: Vec<String>,
    #[serde(default, deserialize_with = "nullable_string_vec")]
    pub refs: Vec<String>,
}

/// What one committed range produced.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct CommittedRange {
    pub block_id: String,
    pub start_ref: String,
    pub end_ref: String,
    pub replaced: Vec<String>,
    pub archived_user_refs: Vec<String>,
}

/// The receipt the tool result carries: one entry per committed range.
/// It is the canonical evidence of who committed a block, which blocks
/// the same call committed and which blocks a commit directly replaced;
/// the projection page parses it back with `parse_receipt`. snake_case
/// is the tool-result format (not the RPC wire), unchanged since the
/// first single-step commit.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct ReceiptEntry {
    pub(crate) block_id: String,
    pub(crate) start_ref: String,
    pub(crate) end_ref: String,
    #[serde(default)]
    pub(crate) replaced: Vec<String>,
    #[serde(default)]
    pub(crate) archived_user_refs: Vec<String>,
}

/// The JSON body of a successful `compress_context` result, built from
/// the ranges one call committed. The tool serializes exactly this value.
pub(crate) fn receipt_value(committed: &[CommittedRange]) -> Value {
    json!({
        "committed": committed.iter().map(|range| json!({
            "block_id": range.block_id,
            "start_ref": range.start_ref,
            "end_ref": range.end_ref,
            "replaced": range.replaced,
            "archived_user_refs": range.archived_user_refs,
        })).collect::<Vec<_>>(),
    })
}

/// Parses a persisted successful result back into its receipt. Anything
/// that is not the receipt shape — a legacy proposal-only answer, plain
/// text, malformed JSON — yields `None`: the commit record is unknown,
/// never guessed from member sets.
pub(crate) fn parse_receipt(content: &str) -> Option<Vec<ReceiptEntry>> {
    #[derive(Deserialize)]
    struct Receipt {
        committed: Vec<ReceiptEntry>,
    }
    serde_json::from_str::<Receipt>(content)
        .ok()
        .map(|receipt| receipt.committed)
}

/// Renders the structured sections of one range into the Markdown stored
/// as the block summary. The trailing archive/delegation lines are
/// mechanical facts, not model text.
pub(crate) fn render_summary(
    spec: &RangeSpec,
    archived_user_refs: &[String],
    delegated_tasks: &[String],
) -> String {
    let mut out = String::new();
    let section = |out: &mut String, title: &str, items: &[String]| {
        let items: Vec<&String> = items.iter().filter(|i| !i.trim().is_empty()).collect();
        if items.is_empty() {
            return;
        }
        out.push_str(title);
        out.push('\n');
        for item in items {
            out.push_str("- ");
            out.push_str(item.trim_end());
            out.push('\n');
        }
    };
    // Validation guarantees at least one nonempty state item, so the
    // heading always appears; empty items never emit bare bullets.
    section(&mut out, "### Current State", &spec.state);
    section(&mut out, "### Key Decisions", &spec.decisions);
    section(&mut out, "### Active Constraints", &spec.constraints);
    section(&mut out, "### Anchors", &spec.refs);
    if !archived_user_refs.is_empty() {
        out.push_str(&format!(
            "Archived user messages: {}\n",
            archived_user_refs.join(", ")
        ));
    }
    if !delegated_tasks.is_empty() {
        out.push_str(&format!(
            "Delegated tasks in range: {}\n",
            delegated_tasks.join(", ")
        ));
    }
    while out.ends_with('\n') {
        out.pop();
    }
    out
}

/// Everything one range's validation produced. `validated` is `Some`
/// only when the range is completely clean; `ids` is present whenever
/// the refs resolved, because every resolvable range takes part in the
/// cross-range overlap check even when it already carries other
/// problems. `completion` is the fixpoint completion data of a range
/// whose pair/group/block coverage is partial: the note itself is
/// assembled in `apply_ranges`, where the overlap partners are known.
struct RangeCheck {
    problems: Vec<String>,
    completion: Option<Completion>,
    validated: Option<Validated>,
    ids: Option<Vec<MessageId>>,
}

/// The outward-completion facts of one range: which problem line the
/// note appends to, whether outward completion crosses a hard boundary
/// (only narrowing is safe then), and the completed span otherwise —
/// refs for display, ids for the cross-range overlap check.
struct Completion {
    problem_index: usize,
    crosses_boundary: bool,
    start_ref: String,
    end_ref: String,
    start_id: MessageId,
    end_id: MessageId,
}

struct Validated {
    ids: Vec<MessageId>,
    replaced: Vec<String>,
    archived_user_refs: Vec<String>,
    delegated_tasks: Vec<String>,
}

struct RangeContext<'a> {
    state: &'a ContextState,
    pair_index: &'a super::compress::ToolPairIndex,
    latest_user: Option<MessageId>,
    current_group_start: Option<u64>,
    current_group_first_ref: Option<String>,
}

/// Validates one range against the state, collecting EVERY problem
/// instead of stopping at the first. `InvalidRange` problems append to
/// `problems`; any other error kind is an internal failure and returns
/// immediately, its type unchanged. The original per-check boundary
/// explanations keep their historical wording verbatim — callers
/// assert them by substring — and the completion data comes back
/// structured for the note assembly.
fn validate_range(
    context: &RangeContext<'_>,
    spec: &RangeSpec,
) -> Result<RangeCheck, ContextError> {
    let state = context.state;
    let mut problems: Vec<String> = Vec::new();
    // Positions of the completion problems: the fixpoint suggestion is
    // meaningful only for the three outward-completable checks.
    let mut completion_problem_indexes: Vec<usize> = Vec::new();
    if spec.topic.trim().is_empty() {
        problems.push("InvalidArguments: topic must not be empty".to_owned());
    }
    if spec.state.is_empty() || spec.state.iter().all(|item| item.trim().is_empty()) {
        problems.push("InvalidArguments: state requires at least one nonempty item".to_owned());
    }
    let ids = match state.resolve_range(&spec.start_ref, &spec.end_ref) {
        Ok(ids) => ids,
        Err(ContextError::InvalidMessage(message)) => {
            // An unknown or reversed ref is the caller's argument error;
            // without ids none of the positional checks can run, but the
            // range still reports its parse-level problem.
            problems.push(message);
            return Ok(RangeCheck {
                problems,
                completion: None,
                validated: None,
                ids: None,
            });
        }
        Err(other) => return Err(other),
    };
    let last = ids.last().expect("resolve_range nonempty");
    if let Some(group_start) = context.current_group_start
        && last.value() >= group_start
    {
        problems.push(format!(
            "range end {} reaches the current response group; it must end before {}",
            spec.end_ref,
            context.current_group_first_ref.clone().unwrap_or_default()
        ));
    }
    if context.latest_user.is_some_and(|id| ids.contains(&id)) {
        problems.push("the latest real user message cannot be compressed".to_string());
    }
    let pair_widened = super::compress::widen_range_for_tool_pairs_with_index(
        state.messages(),
        context.pair_index,
        ids.clone(),
    )
    .map_err(|error| match error {
        ContextError::InvalidMessage(message) => ContextError::InvalidRange(message),
        other => other,
    })?;
    if pair_widened != ids {
        completion_problem_indexes.push(problems.len());
        problems.push(format!(
            "range splits a tool pair; completing all intersecting pairs requires {}..{}",
            pair_widened
                .first()
                .and_then(|id| state.message_ref_for(id))
                .unwrap_or_default(),
            pair_widened
                .last()
                .and_then(|id| state.message_ref_for(id))
                .unwrap_or_default()
        ));
    }
    let id_set: BTreeSet<u64> = ids.iter().map(|id| id.value()).collect();
    // One pass over the state's messages for everything below: the
    // covered messages in range order, collected once.
    let covered: Vec<&super::message::ContextMessage> = ids
        .iter()
        .filter_map(|id| state.messages().iter().find(|m| &m.id == id))
        .collect();
    if let Err(error) = super::message::validate_no_orphan_tool_items(
        &covered.iter().map(|m| (*m).clone()).collect::<Vec<_>>(),
    ) {
        match error {
            ContextError::InvalidMessage(message) => problems.push(message),
            other => return Err(other),
        }
    }
    // A response group is the protocol unit: reasoning and tool items
    // of one model response must be compressed together or not at
    // all. Ranges may end INSIDE no past group either — intersecting
    // a group means covering it completely, never widening silently.
    for group in &state.view.response_groups {
        let group_ids = group
            .message_refs
            .iter()
            .filter_map(|reference| state.message_by_ref(reference).ok().map(|m| m.id))
            .collect::<Vec<_>>();
        if group_ids.is_empty() {
            continue;
        }
        let inside = group_ids
            .iter()
            .filter(|id| id_set.contains(&id.value()))
            .count();
        if inside > 0 && inside < group_ids.len() {
            let start = group.message_refs.first().cloned().unwrap_or_default();
            let end = group.message_refs.last().cloned().unwrap_or_default();
            completion_problem_indexes.push(problems.len());
            problems.push(format!(
                "range splits a response group; covering it completely requires {start}..{end}"
            ));
        }
    }
    let mut replaced = Vec::new();
    for block in state.blocks().iter().filter(|b| b.active) {
        let intersects = block
            .message_ids
            .iter()
            .any(|id| id_set.contains(&id.value()));
        if !intersects {
            continue;
        }
        if block
            .message_ids
            .iter()
            .all(|id| id_set.contains(&id.value()))
        {
            replaced.push(block.id.clone());
        } else {
            let start = block
                .message_ids
                .first()
                .and_then(|id| state.message_ref_for(id))
                .unwrap_or_default();
            let end = block
                .message_ids
                .last()
                .and_then(|id| state.message_ref_for(id))
                .unwrap_or_default();
            completion_problem_indexes.push(problems.len());
            problems.push(format!(
                "active summary {} ({start}..{end}) is only partially covered; cover it completely or exclude it completely",
                block.id
            ));
        }
    }
    // The completion fixpoint: pairs, intersecting groups and partial
    // blocks pull outward until the window is closed under all three.
    // It is only a SUGGESTION input — committing never widens silently.
    let mut completion = None;
    if !completion_problem_indexes.is_empty() {
        let start_position = state
            .messages()
            .iter()
            .position(|message| message.id == ids[0]);
        let end_position = state
            .messages()
            .iter()
            .position(|message| message.id == *ids.last().expect("nonempty"));
        if let (Some(start_position), Some(end_position)) = (start_position, end_position) {
            let (completed_start, completed_end) = super::compress::complete_range(
                state,
                context.pair_index,
                start_position,
                end_position,
            )?;
            let completed_start_id = state.messages()[completed_start].id;
            let completed_end_id = state.messages()[completed_end].id;
            // Outward completion crosses a hard boundary when it reaches
            // the current response group or swallows the latest real
            // user message: no outward suggestion exists then, only
            // narrowing is safe.
            let crosses_group = context
                .current_group_start
                .is_some_and(|boundary| completed_end_id.value() >= boundary);
            let crosses_user = context.latest_user.is_some_and(|latest| {
                (completed_start_id.value()..=completed_end_id.value()).contains(&latest.value())
            });
            completion = Some(Completion {
                problem_index: completion_problem_indexes[0],
                crosses_boundary: crosses_group || crosses_user,
                start_ref: state
                    .message_ref_for(&completed_start_id)
                    .unwrap_or_default(),
                end_ref: state.message_ref_for(&completed_end_id).unwrap_or_default(),
                start_id: completed_start_id,
                end_id: completed_end_id,
            });
        }
    }
    let archived_user_refs = covered
        .iter()
        .filter(|m| real_user(m))
        .map(|m| ref_for(state, &m.id))
        .collect::<Result<Vec<_>, _>>()?;
    let mut delegated_tasks = Vec::new();
    for message in &covered {
        for block in &message.blocks {
            if let CanonicalBlock::ToolUse { name, input, .. } = block
                && (name == "work_agent" || name == "resume_work_agent")
                && let Some(task) = input
                    .get("task_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty() && crate::protocol::is_valid_task_id(id))
                && !delegated_tasks.iter().any(|t: &String| t == task)
            {
                delegated_tasks.push(task.to_owned());
            }
        }
    }
    Ok(RangeCheck {
        validated: if problems.is_empty() {
            Some(Validated {
                ids: ids.clone(),
                replaced,
                archived_user_refs,
                delegated_tasks,
            })
        } else {
            None
        },
        problems,
        completion,
        ids: Some(ids),
    })
}

/// The completion note of one range: a boundary-crossing completion
/// never quotes refs — it explains that only narrowing is safe — and a
/// clean completion overlapping another requested range says so after
/// the suggestion, because adopting it verbatim would trade one
/// invalid batch for another. The overlap here is about the COMPLETED
/// span — the ranges themselves need not overlap at all.
fn completion_note(completion: &Completion, overlap_partners: &[usize]) -> String {
    if completion.crosses_boundary {
        return "; completing outward would cross the compression boundary; narrow the range so it does not intersect the tool pair, response group or active summary".to_owned();
    }
    let mut note = format!(
        "; suggested start_ref={} end_ref={}",
        completion.start_ref, completion.end_ref
    );
    if !overlap_partners.is_empty() {
        let others = overlap_partners
            .iter()
            .map(|index| format!("ranges[{index}]"))
            .collect::<Vec<_>>()
            .join(", ");
        note.push_str(&format!(
            " (the suggestion overlaps {others}; merge the ranges or shrink them)"
        ));
    }
    note
}

/// Validates every range completely before any mutation, then applies the
/// whole batch atomically: active blocks fully covered by a range are
/// deactivated, the new blocks are written in order, and the thinking
/// waterline advances to the last message of this state. Validation
/// collects every invalid range into ONE error — nothing commits unless
/// the whole batch is clean. Every range whose refs resolve participates
/// in the overlap check, even when it already carries other problems.
pub(crate) fn apply_ranges(
    state: &ContextState,
    ranges: &[RangeSpec],
) -> Result<(ContextState, Vec<CommittedRange>), ContextError> {
    if ranges.is_empty() {
        return Err(invalid_range("InvalidArguments: ranges must not be empty"));
    }
    let latest_user = state
        .messages()
        .iter()
        .rev()
        .find(|m| real_user(m))
        .map(|m| m.id);
    // The calling response is already appended when the tool runs: its
    // group is the last response group, and its first record is the
    // boundary nothing may reach or pass. The rule excludes the compress
    // call itself, sibling calls of the same response, and results that
    // have not returned yet.
    let current_group_first_ref = state
        .view
        .response_groups
        .last()
        .map(|group| group.message_refs.first().cloned().unwrap_or_default());
    let current_group_start = match state.view.response_groups.last() {
        Some(group) => {
            let first = group.message_refs.first().ok_or_else(|| {
                invalid("ValidationFailed: empty response group at compression time")
            })?;
            Some(state.message_by_ref(first)?.id.value())
        }
        None => None,
    };
    // The tool-pair index is built exactly once per batch: validation
    // and the completion fixpoint of every range reuse it.
    let pair_index = super::message::tool_pair_index(state.messages())?;
    let context = RangeContext {
        state,
        pair_index: &pair_index,
        latest_user,
        current_group_start,
        current_group_first_ref,
    };
    // First pass: every range validated on its own, all problems
    // collected. Ids are ordered by their sequence value.
    let mut checks = Vec::new();
    for spec in ranges {
        checks.push(validate_range(&context, spec)?);
    }
    // The overlap pass runs over every range whose refs resolved — one
    // with an empty topic or a split pair still reports its overlaps —
    // and each report names both indexes.
    let mut overlap_partners: Vec<Vec<usize>> = vec![Vec::new(); ranges.len()];
    for i in 0..ranges.len() {
        for j in (i + 1)..ranges.len() {
            let overlaps = match (&checks[i].ids, &checks[j].ids) {
                (Some(left), Some(right)) => {
                    let right_set: BTreeSet<u64> = right.iter().map(|id| id.value()).collect();
                    left.iter().any(|id| right_set.contains(&id.value()))
                }
                _ => false,
            };
            if overlaps {
                overlap_partners[i].push(j);
                overlap_partners[j].push(i);
            }
        }
    }
    // Note assembly, now that the partners are known: the completion
    // note appends to the first completion problem of its range, then
    // one overlap line per partner. A completion overlapping another
    // range's OWN ids is flagged on the suggestion — the requested
    // ranges themselves need not overlap for that conflict. The
    // invalid count deduplicates by range index: a range with three
    // problems is ONE invalid range.
    let completion_partners = checks
        .iter()
        .enumerate()
        .map(|(index, check)| {
            let mut partners = Vec::new();
            if let Some(completion) = &check.completion
                && !completion.crosses_boundary
            {
                for (other, other_check) in checks.iter().enumerate() {
                    if other == index {
                        continue;
                    }
                    if other_check.ids.as_ref().is_some_and(|ids| {
                        ids.iter().any(|id| {
                            (completion.start_id.value()..=completion.end_id.value())
                                .contains(&id.value())
                        })
                    }) {
                        partners.push(other);
                    }
                }
            }
            partners
        })
        .collect::<Vec<_>>();
    let mut invalid_indexes = BTreeSet::new();
    let mut lines: Vec<(usize, Vec<String>)> = Vec::new();
    for (index, check) in checks.iter_mut().enumerate() {
        if let Some(completion) = &check.completion {
            check.problems[completion.problem_index]
                .push_str(&completion_note(completion, &completion_partners[index]));
        }
        for partner in &overlap_partners[index] {
            check.problems.push(format!(
                "overlapping ranges[{partner}] — overlapping ranges never commit; merge the ranges or shrink them"
            ));
        }
        if !check.problems.is_empty() {
            invalid_indexes.insert(index);
            lines.push((index, check.problems.clone()));
        }
    }
    if !invalid_indexes.is_empty() {
        let mut message = format!(
            "{} of {} ranges are invalid; nothing was committed",
            invalid_indexes.len(),
            ranges.len()
        );
        for (index, problems) in &lines {
            let spec = &ranges[*index];
            message.push_str(&format!(
                "\n- ranges[{index}] ({}..{}): {}",
                spec.start_ref,
                spec.end_ref,
                problems.join("; ")
            ));
        }
        return Err(invalid_range(message));
    }
    let validated: Vec<Validated> = checks
        .into_iter()
        .map(|check| {
            check
                .validated
                .expect("a clean batch validates every range")
        })
        .collect();

    let mut candidate = state.clone();
    let mut committed = Vec::new();
    for (spec, valid) in ranges.iter().zip(validated) {
        for block_id in &valid.replaced {
            let block = candidate
                .blocks
                .iter_mut()
                .find(|block| &block.id == block_id)
                .ok_or_else(|| {
                    invalid_range(format!("ValidationFailed: replaced block {block_id}"))
                })?;
            block.active = false;
        }
        let block_id = format!("b{:05}", candidate.next_block_sequence);
        let summary = render_summary(spec, &valid.archived_user_refs, &valid.delegated_tasks);
        let block = CompressionBlock::new(
            block_id.clone(),
            spec.topic.clone(),
            summary,
            valid.ids.clone(),
            true,
        )?;
        candidate.next_block_sequence = candidate
            .next_block_sequence
            .checked_add(1)
            .ok_or_else(|| invalid_range("block sequence overflow"))?;
        candidate.blocks.push(block);
        committed.push(CommittedRange {
            block_id,
            start_ref: spec.start_ref.clone(),
            end_ref: spec.end_ref.clone(),
            replaced: valid.replaced,
            archived_user_refs: valid.archived_user_refs,
        });
    }
    candidate.view_revision = state
        .view_revision
        .checked_add(1)
        .ok_or_else(|| invalid_range("view revision overflow"))?;
    candidate.view.thinking_cutoff = candidate.messages().last().map(|m| m.id);
    candidate.validate_structure()?;
    let projected = super::project::project_visible_messages(&candidate)?;
    super::message::validate_tool_results_have_prior_calls(&projected.records)?;
    Ok((candidate, committed))
}

impl ContextState {
    pub(super) fn note_appended_records(&mut self, start: usize) -> Result<(), ContextError> {
        let mut group = Vec::new();
        let mut provider = "unknown".to_owned();
        for index in start..self.messages().len() {
            let message = &self.messages()[index];
            let reference = ref_for(self, &message.id)?;
            if real_user(message) || message.origin == Origin::RuntimeContinuation {
                let origin = message.origin;
                if origin == Origin::UserInput {
                    // Human input never re-renders the frozen prefix;
                    // the display list of freshly registered rules is
                    // cleared for the UI, not for the model.
                    self.view.new_memory_rules.clear();
                }
                self.view.protocol_turns.push(ProtocolTurn {
                    id: self.view.protocol_turns.len() as u64 + 1,
                    start_ref: reference.clone(),
                    start_origin: origin,
                    closed_by: None,
                    legacy_boundary: origin == Origin::Legacy,
                });
            }
            let message = &self.messages()[index];
            if message.origin == Origin::ModelOutput {
                provider = message
                    .provenance
                    .as_ref()
                    .map(|p| p.provider.clone())
                    .unwrap_or_else(|| "unknown".into());
                group.push(reference);
            }
            self.messages[index].metadata.insert(
                "protocol_turn_id".into(),
                json!(self.view.protocol_turns.last().map(|turn| turn.id)),
            );
        }
        if !group.is_empty() {
            let group_id = uuid::Uuid::new_v4().to_string();
            for index in start..self.messages.len() {
                if self.messages[index].origin == Origin::ModelOutput {
                    self.messages[index]
                        .metadata
                        .insert("response_group_id".into(), json!(group_id));
                }
            }
            self.view.response_groups.push(ResponseGroup {
                id: group_id,
                message_refs: group,
                protocol: provider,
                turn_id: self.view.protocol_turns.last().map(|t| t.id),
            });
        }
        Ok(())
    }

    /// Closes the current protocol turn at the last message. Final answers
    /// close turns; nothing else does.
    pub(super) fn close_turn(&self) -> Result<Self, ContextError> {
        let mut candidate = self.clone();
        let last = candidate
            .messages()
            .last()
            .map(|m| ref_for(&candidate, &m.id))
            .transpose()?;
        if let Some(turn) = candidate.view.protocol_turns.last_mut() {
            turn.closed_by = last;
        }
        Ok(candidate)
    }
}
