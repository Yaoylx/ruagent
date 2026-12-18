//! The read-only projection of one session's canonical history behind the
//! desktop's context page: the raw track (every persisted message), the
//! projected track (what the next request carries, from
//! `project_visible_messages`) and the compression blocks that connect
//! them. Everything is derived in one pass over one consistent state;
//! nothing here predicts, publishes or writes.
//!
//! Sizes are the local estimate `ceil(JSON bytes / 3)` of the message's
//! canonical blocks; classes are BYTE weights per content block, never
//! independently rounded tokens, so the parts always sum exactly to the
//! whole. Tool pairing and compression commit evidence come from the
//! persisted records themselves: a block's committer, batch and direct
//! replacements are read out of the successful `compress_context` result
//! receipt, never guessed from member sets.

use super::message::{ContextMessage, MessageId, tool_pair_index};
use super::project::project_visible_messages;
use super::state::ContextState;
use super::transaction::parse_receipt;
use super::{CanonicalBlock, CompressionBlock, ContextError, ContextRole, Origin, budget};
use crate::protocol::MapClassKey;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use ts_rs::TS;

// ---------- wire DTOs (exported to TypeScript through the protocol) ----------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ClassLabel {
    pub(crate) key: MapClassKey,
    pub(crate) label: String,
}

/// Byte weight of one class inside a piece or message. Bytes, never
/// tokens: the frontend colors by proportion and the sum is exact.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ClassBytes {
    pub(crate) key: MapClassKey,
    pub(crate) bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProtectedRef {
    pub(crate) message_id: u64,
    pub(crate) message_ref: String,
    pub(crate) reasons: Vec<String>,
}

/// One maximal run of canonical messages with the same covering block
/// (`None` = uncompressed). A block can own several non-adjacent pieces;
/// only the piece holding its FIRST member carries the summary.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectionPiece {
    pub(crate) start_id: u64,
    pub(crate) end_id: u64,
    pub(crate) start_ref: String,
    pub(crate) end_ref: String,
    pub(crate) messages: u32,
    pub(crate) block_id: Option<String>,
    pub(crate) has_summary: bool,
    pub(crate) raw_tokens: u64,
    pub(crate) projected_tokens: u64,
    pub(crate) raw_classes: Vec<ClassBytes>,
    pub(crate) projected_classes: Vec<ClassBytes>,
    pub(crate) protected: Vec<ProtectedRef>,
    pub(crate) pending_calls: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BlockMark {
    pub(crate) block_id: String,
    pub(crate) topic: String,
    pub(crate) active: bool,
}

/// The commit evidence of one block, parsed out of the successful
/// `compress_context` result receipt: the committing call, every block
/// the same call committed (`batch`) and the blocks this commit directly
/// replaced (`directReplaced` — the receipt's own `replaced`, empty
/// meaning known-empty, never a guess from member sets).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BlockCommit {
    pub(crate) call_id: String,
    pub(crate) call_message_id: u64,
    pub(crate) result_message_id: u64,
    pub(crate) batch: Vec<BlockMark>,
    pub(crate) direct_replaced: Vec<BlockMark>,
}

/// One compression block entity, shared by every piece it covers. Only
/// ACTIVE blocks appear here; replaced ones survive as marks inside
/// commits and stay readable through the `Summary` items request.
/// `pieces` indexes into `ContextProjection.pieces`, ascending. `commit`
/// is `null` when no successful receipt names this block: a legacy
/// pre-receipt block, a failed or proposal-only answer, or a commit
/// whose result has not been written yet — without the receipt there is
/// no evidence of WHO committed the block, because a failed or
/// never-executed call commits nothing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectionBlock {
    pub(crate) block_id: String,
    pub(crate) topic: String,
    pub(crate) messages: u32,
    pub(crate) pieces: Vec<u32>,
    pub(crate) raw_tokens: u64,
    pub(crate) summary_tokens: u64,
    pub(crate) kept_messages: u32,
    pub(crate) kept_tokens: u64,
    pub(crate) archives_user_originals: bool,
    pub(crate) commit: Option<BlockCommit>,
}

/// `revision` is the content version: the SHA-256 `loaded_hash()` of the
/// context file this projection was derived from, `"empty"` before the
/// first save. `pending_calls` counts calls still waiting for their
/// result over the whole history; `method` is the local counting method
/// of every token figure; `classes` are the classes that actually occur,
/// in the canonical map order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContextProjection {
    pub(crate) revision: String,
    pub(crate) view_revision: u64,
    pub(crate) last_sent_view_revision: Option<u64>,
    pub(crate) raw_messages: u32,
    pub(crate) projected_records: u32,
    pub(crate) raw_tokens: u64,
    pub(crate) projected_tokens: u64,
    pub(crate) pending_calls: u32,
    pub(crate) method: String,
    pub(crate) classes: Vec<ClassLabel>,
    pub(crate) pieces: Vec<ProjectionPiece>,
    pub(crate) blocks: Vec<ProjectionBlock>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum ItemState {
    /// Not covered by any active block: the raw message is projected.
    Visible,
    /// Covered by an active block: only the block's summary represents it.
    Hidden,
    /// Covered by a legacy block that keeps its user originals verbatim.
    Kept,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum CallResult {
    Pending,
    Returned { message_id: u64, is_error: bool },
}

/// `input_omitted` is true when the projection replaced exactly this
/// call's input with the stateless placeholder — proof of a successful
/// compress commit. Other calls of the same message keep their input.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ItemCall {
    pub(crate) call_id: String,
    pub(crate) name: String,
    pub(crate) input_omitted: bool,
    pub(crate) result: CallResult,
}

/// A result carried by this message; `callMessageId` is the paired call's
/// message when one exists in this history.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ItemResult {
    pub(crate) call_id: String,
    pub(crate) call_message_id: Option<u64>,
    pub(crate) is_error: bool,
}

/// One message-level entry of a page: classification and pairing facts,
/// no bodies (those load through the `Message`/`Call` detail requests).
/// `summary_before` marks the projection's summary record preceding this
/// message (this message is the first member of its block); `preview` is
/// one display line of at most 80 characters, where opaque payloads
/// (thinking, encrypted reasoning) only contribute their type tag.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectionItem {
    pub(crate) message_id: u64,
    pub(crate) message_ref: String,
    pub(crate) role: ContextRole,
    pub(crate) origin: Origin,
    pub(crate) block_id: Option<String>,
    pub(crate) summary_before: bool,
    pub(crate) state: ItemState,
    pub(crate) raw_tokens: u64,
    pub(crate) projected_tokens: u64,
    pub(crate) raw_classes: Vec<ClassBytes>,
    pub(crate) projected_classes: Vec<ClassBytes>,
    pub(crate) calls: Vec<ItemCall>,
    pub(crate) results: Vec<ItemResult>,
    pub(crate) protection: Vec<String>,
    pub(crate) preview: String,
}

// ---------- internal analysis ----------

/// Errors of the items requests: target/scope/cursor validation failures
/// are the caller's `invalid_params`; everything else is an internal
/// kernel failure. The two never mix at the type level.
#[derive(Debug)]
pub(crate) enum ItemsError {
    InvalidTarget(String),
    Internal(ContextError),
}

impl From<ContextError> for ItemsError {
    fn from(error: ContextError) -> Self {
        Self::Internal(error)
    }
}

impl std::fmt::Display for ItemsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidTarget(message) => write!(formatter, "{message}"),
            Self::Internal(error) => write!(formatter, "{error}"),
        }
    }
}

fn serialization(error: serde_json::Error) -> ContextError {
    ContextError::Serialization(error.to_string())
}

/// Tokens and per-class byte weights of one canonical block list, in the
/// origin/provenance context of `message` (the classification reads both).
fn metrics(
    message: &ContextMessage,
    blocks: &[CanonicalBlock],
) -> Result<(u64, Vec<(MapClassKey, u64)>), ContextError> {
    let tokens = budget::estimate_bytes(serde_json::to_vec(blocks).map_err(serialization)?.len());
    let mut classes: Vec<(MapClassKey, u64)> = Vec::new();
    for block in blocks {
        let bytes = serde_json::to_vec(block).map_err(serialization)?.len() as u64;
        let key = super::map::history_class(message, block);
        if let Some(entry) = classes.iter_mut().find(|entry| entry.0 == key) {
            entry.1 += bytes;
        } else {
            classes.push((key, bytes));
        }
    }
    Ok((tokens, classes))
}

fn class_bytes(classes: &[(MapClassKey, u64)]) -> Vec<ClassBytes> {
    let mut ordered: Vec<ClassBytes> = classes
        .iter()
        .map(|(key, bytes)| ClassBytes {
            key: *key,
            bytes: *bytes,
        })
        .collect();
    ordered.sort_by_key(|entry| {
        [
            MapClassKey::Policy,
            MapClassKey::Tools,
            MapClassKey::Memory,
            MapClassKey::History,
            MapClassKey::Conversation,
            MapClassKey::Results,
            MapClassKey::Runtime,
        ]
        .iter()
        .position(|key| *key == entry.key)
        .unwrap_or(usize::MAX)
    });
    ordered
}

fn merge_classes(into: &mut Vec<(MapClassKey, u64)>, classes: &[(MapClassKey, u64)]) {
    for (key, bytes) in classes {
        if let Some(entry) = into.iter_mut().find(|entry| entry.0 == *key) {
            entry.1 += bytes;
        } else {
            into.push((*key, *bytes));
        }
    }
}

struct PieceBuild {
    start_id: u64,
    end_id: u64,
    start_ref: String,
    end_ref: String,
    messages: u32,
    block_id: Option<String>,
    raw_tokens: u64,
    projected_tokens: u64,
    raw_classes: Vec<(MapClassKey, u64)>,
    projected_classes: Vec<(MapClassKey, u64)>,
    protected: Vec<ProtectedRef>,
    pending_calls: u32,
}

pub(crate) struct Analysis {
    pub(crate) items: Vec<ProjectionItem>,
    /// Member ids of each active block (sorted as stored), so paging a
    /// block scope never touches the state again.
    block_members: HashMap<String, Vec<u64>>,
    pieces: Vec<PieceBuild>,
    /// Piece index holding each block's first member (the summary seat).
    summary_piece: HashMap<String, usize>,
    /// Tokens and class bytes of each active block's summary record.
    summaries: HashMap<String, (u64, Vec<(MapClassKey, u64)>)>,
    pub(crate) projected_records: u32,
}

/// Whitespace-collapse of `text` into `out`, stopping as soon as `out`
/// would exceed `cap` characters. Returns true when content was cut —
/// the cap counts OUTPUT characters, and because collapsing only ever
/// shrinks, stopping early never changes what the first `cap` output
/// characters are. `out` starts empty and never exceeds the cap, so a
/// megabyte of input costs at most `cap` characters of work.
fn collapse_into(text: &str, out: &mut String, cap: usize) -> bool {
    let mut pending_space = false;
    let mut chars = 0usize;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if chars >= cap {
            return true;
        }
        if pending_space {
            out.push(' ');
            chars += 1;
            pending_space = false;
        }
        out.push(ch);
        chars += 1;
    }
    false
}

/// Flattened one-line preview: the meaningful segments of every block,
/// whitespace-collapsed, joined by ` · ` and capped at 80 characters.
/// Collapsing streams into the capped output, so a megabyte-sized tool
/// result contributes its first characters only — never a full copy.
/// Opaque payloads contribute only their type tag: encrypted reasoning
/// has no readable body and never fakes one.
fn preview_of(message: &ContextMessage) -> String {
    const CAP: usize = 80;
    let mut out = String::new();
    let mut truncated = false;
    // Appends one non-empty segment, ` · `-joined; returns false when the
    // cap is already reached and nothing more may join.
    let mut push_segment = |out: &mut String, segment: &str, first: &mut bool| {
        if segment.is_empty() {
            return;
        }
        if !*first && out.chars().count() < CAP {
            out.push_str(" · ");
        }
        *first = false;
        out.push_str(segment);
    };
    let mut first_segment = true;
    for block in &message.blocks {
        if truncated {
            break;
        }
        // A text-ish segment: collapse into a small capped buffer first,
        // so whitespace-only segments contribute nothing — exactly like a
        // full collapse would — and the cap counts the JOINED output.
        let mut emit_text = |out: &mut String, prefix: &str, text: &str, truncated: &mut bool| {
            let mut segment = String::new();
            segment.push_str(prefix);
            // The remaining budget: the separator and prefix are already
            // spent against CAP, so the collapse may add at most what is
            // left (plus one to detect truncation at the boundary).
            let budget = CAP + 1;
            if collapse_into(text, &mut segment, budget) {
                *truncated = true;
            }
            if segment.len() > prefix.len() {
                push_segment(out, &segment, &mut first_segment);
            }
        };
        match block {
            CanonicalBlock::Text { text } => emit_text(&mut out, "", text, &mut truncated),
            CanonicalBlock::ToolUse { name, .. } => {
                let tag = format!("调用 {name}");
                push_segment(&mut out, &tag, &mut first_segment);
            }
            CanonicalBlock::ToolResult { content, .. } => match content {
                serde_json::Value::String(text) => {
                    emit_text(&mut out, "结果 ", text, &mut truncated)
                }
                other => {
                    let body = other.to_string();
                    emit_text(&mut out, "结果 ", &body, &mut truncated);
                }
            },
            CanonicalBlock::Summary { topic, .. } => {
                let tag = format!("摘要：{topic}");
                push_segment(&mut out, &tag, &mut first_segment);
            }
            CanonicalBlock::Opaque { kind, .. } => {
                let tag = format!("[{kind}]");
                push_segment(&mut out, &tag, &mut first_segment);
            }
        }
    }
    // The cap is on the COLLAPSED text; truncation means the collapsed
    // form continues beyond it. (Long segments are detected inside
    // collapse_into; a long TAIL of short segments hits the same cap.)
    let mut capped: String = out.chars().take(CAP).collect();
    if truncated || capped.len() < out.len() {
        capped.push('…');
    }
    capped
}

/// One pass over the state: the projection is built once, the member and
/// pairing indexes once, and every per-message, per-piece and per-block
/// fact derives from them.
fn analyze(state: &ContextState) -> Result<Analysis, ContextError> {
    let prepared = project_visible_messages(state)?;
    let pairs = tool_pair_index(state.messages())?;
    let protection = super::policy::protection_reasons(state)?;
    let active: Vec<&CompressionBlock> = state
        .compression_blocks()
        .iter()
        .filter(|block| block.active)
        .collect();
    // message id (value) -> covering active block id
    let mut member_of: HashMap<u64, &str> = HashMap::new();
    for block in &active {
        for id in &block.message_ids {
            member_of.insert(id.value(), block.id.as_str());
        }
    }
    // Index the projection once: summary records carry the block id in
    // their metadata, regular records keep their message id. A legacy
    // kept first member shares its id with the summary record — the
    // block-id metadata is what tells them apart, never the id.
    let mut summary_records: HashMap<&str, &ContextMessage> = HashMap::new();
    let mut projected_by_id: HashMap<u64, &ContextMessage> = HashMap::new();
    for record in &prepared.records {
        if let Some(block_id) = record
            .metadata
            .get("block_id")
            .and_then(serde_json::Value::as_str)
        {
            summary_records.insert(block_id, record);
        } else {
            projected_by_id.insert(record.id.value(), record);
        }
    }
    let placeholder = json!({"input_omitted": true});
    let real_user = |message: &ContextMessage| {
        message.origin == Origin::UserInput
            || (message.origin == Origin::Legacy && message.role == ContextRole::User)
    };

    let mut items: Vec<ProjectionItem> = Vec::with_capacity(state.messages().len());
    let mut pieces: Vec<PieceBuild> = Vec::new();
    let mut summary_piece: HashMap<String, usize> = HashMap::new();

    for message in state.messages() {
        let id = message.id.value();
        let covering = member_of
            .get(&id)
            .and_then(|block_id| active.iter().find(|block| block.id.as_str() == *block_id));
        let block_id = covering.map(|block| block.id.clone());
        let keeps_originals =
            covering.is_some_and(|block| !block.archives_user_originals && real_user(message));
        let item_state = match (covering, keeps_originals) {
            (None, _) => ItemState::Visible,
            (Some(_), true) => ItemState::Kept,
            (Some(_), false) => ItemState::Hidden,
        };
        let projected = if matches!(item_state, ItemState::Hidden) {
            None
        } else {
            Some(projected_by_id.get(&id).copied().ok_or_else(|| {
                ContextError::InvalidMessage(format!(
                    "projection is missing visible message id {id}"
                ))
            })?)
        };
        let (raw_tokens, raw_class_list) = metrics(message, &message.blocks)?;
        let (projected_tokens, projected_class_list) = match projected {
            Some(record) => metrics(record, &record.blocks)?,
            None => (0, Vec::new()),
        };

        let mut calls = Vec::new();
        let mut results = Vec::new();
        let mut pending_here = 0_u32;
        for block in &message.blocks {
            match block {
                CanonicalBlock::ToolUse {
                    name,
                    call_id,
                    input,
                } => {
                    let result_message = pairs.get(call_id).and_then(|(_, result)| *result);
                    if result_message.is_none() {
                        pending_here += 1;
                    }
                    let result = match result_message {
                        Some(result_id) => {
                            let is_error = state
                                .messages()
                                .iter()
                                .find(|message| message.id == result_id)
                                .map(|message| {
                                    message.blocks.iter().any(|block| {
                                        matches!(
                                            block,
                                            CanonicalBlock::ToolResult {
                                                call_id: result_call,
                                                is_error: Some(true),
                                                ..
                                            } if result_call == call_id
                                        )
                                    })
                                })
                                .unwrap_or(false);
                            CallResult::Returned {
                                message_id: result_id.value(),
                                is_error,
                            }
                        }
                        None => CallResult::Pending,
                    };
                    let input_omitted = input != &placeholder
                        && projected.is_some_and(|record| {
                            record.blocks.iter().any(|block| {
                            matches!(
                                block,
                                CanonicalBlock::ToolUse {
                                    call_id: projected_call,
                                    input: projected_input,
                                    ..
                                } if projected_call == call_id && projected_input == &placeholder
                            )
                        })
                        });
                    calls.push(ItemCall {
                        call_id: call_id.clone(),
                        name: name.clone(),
                        input_omitted,
                        result,
                    });
                }
                CanonicalBlock::ToolResult {
                    call_id, is_error, ..
                } => {
                    results.push(ItemResult {
                        call_id: call_id.clone(),
                        call_message_id: pairs.get(call_id).and_then(|(call, _)| {
                            call.filter(|call_id| *call_id != message.id)
                                .map(|id| id.value())
                        }),
                        is_error: is_error.unwrap_or(false),
                    });
                }
                _ => {}
            }
        }
        let message_ref = state.message_ref_for(&message.id).ok_or_else(|| {
            ContextError::InvalidMessage(format!("message id {id} is missing stable ref"))
        })?;
        let reasons = protection.get(&message.id).cloned().unwrap_or_default();
        let summary_before =
            covering.is_some_and(|block| block.message_ids.first() == Some(&message.id));
        if summary_before && let Some(block) = covering {
            // The piece this message opens (or continues) carries the
            // block's summary: pieces never straddle a block boundary,
            // so the piece of the first member is the summary's seat.
            summary_piece.insert(block.id.clone(), pieces.len());
        }

        // Piece segmentation: maximal canonical runs of equal block id.
        let piece_index = match pieces.last_mut() {
            Some(piece) if piece.block_id == block_id && piece.end_id + 1 == id => {
                piece.end_id = id;
                piece.end_ref = message_ref.clone();
                piece.messages += 1;
                piece.raw_tokens += raw_tokens;
                piece.projected_tokens += projected_tokens;
                merge_classes(&mut piece.raw_classes, &raw_class_list);
                merge_classes(&mut piece.projected_classes, &projected_class_list);
                piece.pending_calls += pending_here;
                if !reasons.is_empty() {
                    piece.protected.push(ProtectedRef {
                        message_id: id,
                        message_ref: message_ref.clone(),
                        reasons: reasons.clone(),
                    });
                }
                pieces.len() - 1
            }
            _ => {
                pieces.push(PieceBuild {
                    start_id: id,
                    end_id: id,
                    start_ref: message_ref.clone(),
                    end_ref: message_ref.clone(),
                    messages: 1,
                    block_id: block_id.clone(),
                    raw_tokens,
                    projected_tokens,
                    raw_classes: raw_class_list.clone(),
                    projected_classes: projected_class_list.clone(),
                    protected: if reasons.is_empty() {
                        Vec::new()
                    } else {
                        vec![ProtectedRef {
                            message_id: id,
                            message_ref: message_ref.clone(),
                            reasons: reasons.clone(),
                        }]
                    },
                    pending_calls: pending_here,
                });
                pieces.len() - 1
            }
        };
        debug_assert!(piece_index < pieces.len());

        items.push(ProjectionItem {
            message_id: id,
            message_ref,
            role: message.role,
            origin: message.origin,
            block_id,
            summary_before,
            state: item_state,
            raw_tokens,
            projected_tokens,
            raw_classes: class_bytes(&raw_class_list),
            projected_classes: class_bytes(&projected_class_list),
            calls,
            results,
            protection: reasons,
            preview: preview_of(message),
        });
    }

    // Summary records: tokens and class bytes of the synthetic record,
    // counted once in the piece that holds the block's first member.
    let mut summaries: HashMap<String, (u64, Vec<(MapClassKey, u64)>)> = HashMap::new();
    for block in &active {
        if let Some(record) = summary_records.get(block.id.as_str()) {
            let (tokens, classes) = metrics(record, &record.blocks)?;
            summaries.insert(block.id.clone(), (tokens, classes.clone()));
            if let Some(piece_index) = summary_piece.get(&block.id).copied() {
                let piece = &mut pieces[piece_index];
                piece.projected_tokens += tokens;
                merge_classes(&mut piece.projected_classes, &classes);
            }
        }
    }

    let block_members: HashMap<String, Vec<u64>> = active
        .iter()
        .map(|block| {
            (
                block.id.clone(),
                block.message_ids.iter().map(|id| id.value()).collect(),
            )
        })
        .collect();

    Ok(Analysis {
        items,
        block_members,
        pieces,
        summary_piece,
        summaries,
        projected_records: prepared.records.len() as u32,
    })
}

/// The memoized analysis of one immutable content version. `revision` is
/// the file hash, so a hit is byte-identical content — undo-and-rewrite
/// collisions can never alias different histories. Entries are bounded;
/// evicting a still-referenced one is harmless because callers hold
/// `Arc`s, never borrows.
struct AnalysisCache {
    entries: std::collections::VecDeque<(String, std::sync::Arc<Analysis>)>,
}

impl AnalysisCache {
    fn instance() -> &'static std::sync::Mutex<AnalysisCache> {
        static CACHE: std::sync::OnceLock<std::sync::Mutex<AnalysisCache>> =
            std::sync::OnceLock::new();
        CACHE.get_or_init(|| {
            std::sync::Mutex::new(AnalysisCache {
                entries: std::collections::VecDeque::new(),
            })
        })
    }

    fn get(revision: &str) -> Option<std::sync::Arc<Analysis>> {
        let cache = Self::instance().lock().ok()?;
        cache
            .entries
            .iter()
            .find(|(key, _)| key == revision)
            .map(|(_, analysis)| analysis.clone())
    }

    fn insert(revision: String, analysis: std::sync::Arc<Analysis>) {
        const CAP: usize = 8;
        if let Ok(mut cache) = Self::instance().lock() {
            cache.entries.retain(|(key, _)| key != &revision);
            cache.entries.push_back((revision, analysis));
            while cache.entries.len() > CAP {
                cache.entries.pop_front();
            }
        }
    }
}

/// The analysis of a state's current revision, computed once per content
/// version and shared by every read of it (overview, pages, the items
/// detail validation). Analyzing an immutable snapshot never mixes
/// versions: the snapshot was taken under the state lock at the revision
/// the handler validated.
pub(crate) fn analysis_for(state: &ContextState) -> Result<std::sync::Arc<Analysis>, ContextError> {
    let revision = revision(state)?;
    if let Some(analysis) = AnalysisCache::get(&revision) {
        return Ok(analysis);
    }
    let analysis = std::sync::Arc::new(analyze(state)?);
    AnalysisCache::insert(revision, analysis.clone());
    Ok(analysis)
}

/// Commit evidence of every active block, keyed by block id: the
/// successful `compress_context` result whose receipt names it. A result
/// that does not parse as a receipt (a legacy proposal-only answer)
/// commits nothing; a failed result keeps its input and commits nothing.
fn commit_index(
    state: &ContextState,
) -> Result<HashMap<String, (String, u64, u64, Vec<super::transaction::ReceiptEntry>)>, ContextError>
{
    let pairs = tool_pair_index(state.messages())?;
    let mut commits: HashMap<String, (String, u64, u64, Vec<super::transaction::ReceiptEntry>)> =
        HashMap::new();
    for message in state.messages() {
        for block in &message.blocks {
            let CanonicalBlock::ToolUse { name, call_id, .. } = block else {
                continue;
            };
            if name != "compress_context" {
                continue;
            }
            let Some((_, Some(result_id))) = pairs.get(call_id) else {
                continue;
            };
            let Some(result_message) = state
                .messages()
                .iter()
                .find(|message| message.id == *result_id)
            else {
                continue;
            };
            for result_block in &result_message.blocks {
                let CanonicalBlock::ToolResult {
                    call_id: result_call,
                    content,
                    is_error,
                } = result_block
                else {
                    continue;
                };
                if result_call != call_id || *is_error == Some(true) {
                    continue;
                }
                let Some(entries) = content.as_str().and_then(parse_receipt) else {
                    continue;
                };
                for entry in &entries {
                    commits.entry(entry.block_id.clone()).or_insert_with(|| {
                        (
                            call_id.clone(),
                            message.id.value(),
                            result_id.value(),
                            entries.clone(),
                        )
                    });
                }
            }
        }
    }
    Ok(commits)
}

fn block_mark(state: &ContextState, block_id: &str) -> Option<BlockMark> {
    state
        .compression_blocks()
        .iter()
        .find(|block| block.id == block_id)
        .map(|block| BlockMark {
            block_id: block.id.clone(),
            topic: block.topic.clone(),
            active: block.active,
        })
}

/// The content version of the loaded state: the hash of the file it was
/// loaded from or last saved to. Before the first save an empty history
/// reads as the explicit `empty` version; a NON-empty history without a
/// persisted version is an inconsistency, not a version.
pub(crate) fn revision(state: &ContextState) -> Result<String, ContextError> {
    match state.source_token() {
        Some(token) => Ok(token.wire()),
        None if state.messages().is_empty() => Ok("empty".to_owned()),
        None => Err(ContextError::InvalidMessage(
            "context has no persisted version".into(),
        )),
    }
}

/// The overview: both tracks' pieces and the active block entities.
pub(crate) fn overview(state: &ContextState) -> Result<ContextProjection, ContextError> {
    let revision = revision(state)?;
    let analysis = analysis_for(state)?;
    let commits = commit_index(state)?;

    let mut class_keys: Vec<MapClassKey> = Vec::new();
    let mut note = |classes: &[ClassBytes]| {
        for entry in classes {
            if !class_keys.contains(&entry.key) {
                class_keys.push(entry.key);
            }
        }
    };
    let mut pieces = Vec::with_capacity(analysis.pieces.len());
    for piece in &analysis.pieces {
        let raw_classes = class_bytes(&piece.raw_classes);
        let projected_classes = class_bytes(&piece.projected_classes);
        note(&raw_classes);
        note(&projected_classes);
        pieces.push(ProjectionPiece {
            start_id: piece.start_id,
            end_id: piece.end_id,
            start_ref: piece.start_ref.clone(),
            end_ref: piece.end_ref.clone(),
            messages: piece.messages,
            block_id: piece.block_id.clone(),
            has_summary: piece.block_id.as_ref().is_some_and(|block_id| {
                analysis.summary_piece.get(block_id).copied() == Some(pieces.len())
            }),
            raw_tokens: piece.raw_tokens,
            projected_tokens: piece.projected_tokens,
            raw_classes,
            projected_classes,
            protected: piece.protected.clone(),
            pending_calls: piece.pending_calls,
        });
    }

    let mut blocks = Vec::new();
    for block in state
        .compression_blocks()
        .iter()
        .filter(|block| block.active)
    {
        let piece_indexes: Vec<u32> = pieces
            .iter()
            .enumerate()
            .filter(|(_, piece)| piece.block_id.as_deref() == Some(block.id.as_str()))
            .map(|(index, _)| index as u32)
            .collect();
        let member_ids: std::collections::HashSet<u64> =
            block.message_ids.iter().map(|id| id.value()).collect();
        let member_items: Vec<&ProjectionItem> = analysis
            .items
            .iter()
            .filter(|item| member_ids.contains(&item.message_id))
            .collect();
        let raw_tokens = member_items.iter().map(|item| item.raw_tokens).sum();
        let kept: Vec<&&ProjectionItem> = member_items
            .iter()
            .filter(|item| item.state == ItemState::Kept)
            .collect();
        let (summary_tokens, _) = analysis
            .summaries
            .get(&block.id)
            .cloned()
            .unwrap_or((0, Vec::new()));
        let commit =
            commits
                .get(&block.id)
                .map(
                    |(call_id, call_message, result_message, entries)| BlockCommit {
                        call_id: call_id.clone(),
                        call_message_id: *call_message,
                        result_message_id: *result_message,
                        batch: entries
                            .iter()
                            .filter_map(|entry| block_mark(state, &entry.block_id))
                            .collect(),
                        direct_replaced: entries
                            .iter()
                            .find(|entry| entry.block_id == block.id)
                            .map(|entry| {
                                entry
                                    .replaced
                                    .iter()
                                    .filter_map(|replaced| block_mark(state, replaced))
                                    .collect()
                            })
                            .unwrap_or_default(),
                    },
                );
        blocks.push(ProjectionBlock {
            block_id: block.id.clone(),
            topic: block.topic.clone(),
            messages: block.message_ids.len() as u32,
            pieces: piece_indexes,
            raw_tokens,
            summary_tokens,
            kept_messages: kept.len() as u32,
            kept_tokens: kept.iter().map(|item| item.projected_tokens).sum(),
            archives_user_originals: block.archives_user_originals,
            commit,
        });
    }

    class_keys.sort_by_key(|key| {
        [
            MapClassKey::Policy,
            MapClassKey::Tools,
            MapClassKey::Memory,
            MapClassKey::History,
            MapClassKey::Conversation,
            MapClassKey::Results,
            MapClassKey::Runtime,
        ]
        .iter()
        .position(|k| k == key)
        .unwrap_or(usize::MAX)
    });
    let raw_tokens = analysis.items.iter().map(|item| item.raw_tokens).sum();
    let projected_tokens = pieces.iter().map(|piece| piece.projected_tokens).sum();
    Ok(ContextProjection {
        revision,
        view_revision: state.view_revision(),
        last_sent_view_revision: state
            .view
            .last_sent_request_manifest
            .as_ref()
            .map(|manifest| manifest.view_revision),
        raw_messages: state.messages().len() as u32,
        projected_records: analysis.projected_records,
        raw_tokens,
        projected_tokens,
        pending_calls: analysis
            .items
            .iter()
            .flat_map(|item| item.calls.iter())
            .filter(|call| call.result == CallResult::Pending)
            .count() as u32,
        method: budget::METHOD.to_owned(),
        classes: class_keys
            .into_iter()
            .map(|key| ClassLabel {
                key,
                label: key.label().to_owned(),
            })
            .collect(),
        pieces,
        blocks,
    })
}

// ---------- paged items ----------

use crate::protocol::{ItemsCursor, ItemsScope};

/// One page of message-level entries of a piece or block scope. Cursor
/// positions are message ids inside the scope's own id list; `After` and
/// `Before` are exclusive of the cursor message, `Around` centers it.
pub(crate) fn page(
    state: &ContextState,
    scope: &ItemsScope,
    cursor: &ItemsCursor,
    limit: u32,
) -> Result<(Vec<ProjectionItem>, bool, bool), ItemsError> {
    if limit == 0 || limit > 100 {
        return Err(ItemsError::InvalidTarget("limit must be 1 to 100".into()));
    }
    let analysis = analysis_for(state).map_err(ItemsError::Internal)?;
    let ids: Vec<u64> = match scope {
        ItemsScope::Piece { start_id, end_id } => {
            // The bounds must be EXACTLY one current piece's bounds: a
            // piece scope is defined by the segmentation, so anything
            // inside-outside or straddling is a different scope, and a
            // stale boundary would silently page the wrong messages.
            if !analysis
                .pieces
                .iter()
                .any(|piece| piece.start_id == *start_id && piece.end_id == *end_id)
            {
                return Err(ItemsError::InvalidTarget(format!(
                    "no piece with bounds {start_id}..{end_id}"
                )));
            }
            if end_id < start_id {
                return Err(ItemsError::InvalidTarget("reversed piece bounds".into()));
            }
            (*start_id..=*end_id).collect()
        }
        ItemsScope::Block { block_id } => {
            // Replaced blocks page too: their members are read back from
            // the state, since only ACTIVE blocks are analyzed. (Active
            // membership can never overlap a replaced block's, so the
            // replaced member list is stable inside this revision.)
            match analysis.block_members.get(block_id) {
                Some(ids) => ids.clone(),
                None => {
                    let block = state
                        .compression_blocks()
                        .iter()
                        .find(|block| block.id == *block_id)
                        .ok_or_else(|| {
                            ItemsError::InvalidTarget(format!(
                                "unknown compression block `{block_id}`"
                            ))
                        })?;
                    let mut ids: Vec<u64> = block.message_ids.iter().map(|id| id.value()).collect();
                    ids.sort_unstable();
                    ids
                }
            }
        }
    };
    let item_index: HashMap<u64, usize> = analysis
        .items
        .iter()
        .enumerate()
        .map(|(index, item)| (item.message_id, index))
        .collect();
    let position_of = |id: u64| {
        ids.iter()
            .position(|candidate| *candidate == id)
            .ok_or_else(|| {
                ItemsError::InvalidTarget(format!("cursor message id {id} is outside the scope"))
            })
    };
    let len = ids.len();
    let limit = limit as usize;
    let (lo, hi) = match cursor {
        ItemsCursor::Start => (0, len.min(limit)),
        ItemsCursor::After { id } => {
            let position = position_of(*id)?;
            ((position + 1).min(len), (position + 1 + limit).min(len))
        }
        ItemsCursor::Before { id } => {
            let position = position_of(*id)?;
            (position.saturating_sub(limit), position)
        }
        ItemsCursor::Around { id } => {
            let position = position_of(*id)?;
            let before = (limit - 1) / 2;
            let mut lo = position.saturating_sub(before);
            let hi = (lo + limit).min(len);
            lo = hi.saturating_sub(limit);
            (lo, hi)
        }
    };
    let page_ids = &ids[lo..hi];
    let mut items = Vec::with_capacity(page_ids.len());
    for id in page_ids {
        let index = item_index.get(id).ok_or_else(|| {
            ItemsError::Internal(ContextError::InvalidMessage(format!(
                "scope message id {id} is not present in context"
            )))
        })?;
        items.push(analysis.items[*index].clone());
    }
    Ok((items, lo > 0, hi < len))
}

/// The summary body of one block, active or replaced.
pub(crate) fn summary(
    state: &ContextState,
    block_id: &str,
) -> Result<(String, String, u32, bool), ItemsError> {
    let block = state
        .compression_blocks()
        .iter()
        .find(|block| block.id == block_id)
        .ok_or_else(|| {
            ItemsError::InvalidTarget(format!("unknown compression block `{block_id}`"))
        })?;
    Ok((
        block.topic.clone(),
        block.summary.clone(),
        block.message_ids.len() as u32,
        block.active,
    ))
}

/// The message owning `call_id` and its paired result message — the
/// `Call` detail request's target plus the pairing fact its rows are
/// checked against.
pub(crate) fn call_target(
    state: &ContextState,
    call_id: &str,
) -> Result<(MessageId, Option<MessageId>), ItemsError> {
    let pairs = tool_pair_index(state.messages())?;
    let (call, result) = pairs
        .get(call_id)
        .ok_or_else(|| ItemsError::InvalidTarget(format!("unknown tool call id `{call_id}`")))?;
    let call = call.ok_or_else(|| {
        ItemsError::InvalidTarget(format!("tool call id `{call_id}` has no tool use"))
    })?;
    Ok((call, *result))
}

/// Validates the lone-result fallback of a `Message` detail request:
/// true only when the message's blocks contain exactly one distinct
/// ToolResult call reference, that reference is exactly the hinted
/// `fallback_call_id`, and a paired tool use of that call exists. A
/// message with several results or no pairing is never guessed at —
/// the answer then stays the message's own (possibly empty) rows.
pub(crate) fn fallback_call_valid(
    state: &ContextState,
    message_id: u64,
    fallback_call_id: &str,
) -> Result<bool, ItemsError> {
    let message = state
        .messages()
        .iter()
        .find(|message| message.id.value() == message_id)
        .ok_or_else(|| ItemsError::InvalidTarget(format!("unknown message id {message_id}")))?;
    let mut result_refs: Vec<&str> = Vec::new();
    for block in &message.blocks {
        if let CanonicalBlock::ToolResult { call_id, .. } = block
            && !result_refs.contains(&call_id.as_str())
        {
            result_refs.push(call_id.as_str());
        }
    }
    if result_refs.len() != 1 || result_refs[0] != fallback_call_id {
        return Ok(false);
    }
    let pairs = tool_pair_index(state.messages())?;
    Ok(matches!(pairs.get(fallback_call_id), Some((Some(_), _))))
}
