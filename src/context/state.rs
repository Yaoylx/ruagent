use super::message::{tool_pair_index, validate_tool_results_have_prior_calls};
use super::refs::{MessageRef, PersistedRefMapV1, RefMap};
use super::working_state::{UpdateReport, WorkingState, WorkingStateUpdate};
use super::{CompressionBlock, ContextMessage};
use crate::context::{ContextError, MessageId};
use crate::memory::SourceText;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
pub(crate) const CONTEXT_SCHEMA_VERSION: u32 = 5;

#[derive(Clone)]
pub(crate) struct ContextState {
    pub(super) schema_version: u32,
    pub(super) next_message_sequence: u64,
    pub(super) next_block_sequence: u64,
    pub(super) messages: Vec<ContextMessage>,
    pub(super) blocks: Vec<CompressionBlock>,
    pub(super) refs: RefMap,
    pub(super) last_input_tokens: Option<u64>,
    pub(super) working_state: WorkingState,
    pub(super) view_revision: u64,
    pub(super) view: super::transaction::ViewState,
    pub(super) source: Option<super::journal::SourceToken>,
    pub(super) legacy_last_input_tokens: Option<u64>,
    pub(super) last_input_tokens_method: String,
}

impl ContextState {
    pub(crate) fn new() -> Self {
        Self {
            schema_version: CONTEXT_SCHEMA_VERSION,
            next_message_sequence: 1,
            next_block_sequence: 1,
            messages: Vec::new(),
            blocks: Vec::new(),
            refs: RefMap::new(),
            last_input_tokens: None,
            working_state: WorkingState::default(),
            view_revision: 0,
            source: None,
            view: super::transaction::ViewState::default(),
            legacy_last_input_tokens: None,
            last_input_tokens_method: "unknown".into(),
        }
    }
    pub(crate) fn validate_view(&self) -> Result<(), ContextError> {
        let mut previous_start = 0;
        for (index, turn) in self.view.protocol_turns.iter().enumerate() {
            if turn.id != index as u64 + 1 {
                return Err(ContextError::InvalidMessage(
                    "nonsequential protocol turn ID".into(),
                ));
            }
            let start = self.message_by_ref(&turn.start_ref)?;
            if !(matches!(
                start.origin,
                super::Origin::UserInput
                    | super::Origin::RuntimeContinuation
                    | super::Origin::Legacy
            ) && start.role == super::ContextRole::User)
            {
                return Err(ContextError::InvalidMessage(
                    "invalid protocol turn start provenance".into(),
                ));
            }
            if start.id.value() <= previous_start {
                return Err(ContextError::InvalidMessage(
                    "protocol turns are out of source order".into(),
                ));
            }
            previous_start = start.id.value();
            if let Some(end) = &turn.closed_by
                && self.message_by_ref(end)?.id.value() < start.id.value()
            {
                return Err(ContextError::InvalidMessage(
                    "closed turn ends before its start".into(),
                ));
            }
        }
        let mut group_ids = HashSet::new();
        for group in &self.view.response_groups {
            if !group_ids.insert(&group.id) || group.message_refs.is_empty() {
                return Err(ContextError::InvalidMessage(
                    "invalid response group identity".into(),
                ));
            }
            for reference in &group.message_refs {
                if self.message_by_ref(reference)?.role != super::ContextRole::Assistant {
                    return Err(ContextError::InvalidMessage(
                        "response group contains non-assistant record".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    /// The export projection (§2.2): a copy of this state with global
    /// memory content stripped — the frozen prefix dropped to unfrozen,
    /// memory-change notices redacted, global registrations removed
    /// from the display list — and the content store rebuilt so its
    /// bindings match the redacted bytes exactly, unreferenced objects
    /// dropped. Global rule content a remote project-level connection
    /// must never see leaves the machine in neither projection.
    fn export_redacted(&self) -> Result<Self, ContextError> {
        let mut redacted = self.clone();
        redacted.view.memory_prefix = super::memory_prefix::MemoryPrefix::Unfrozen;
        redacted
            .view
            .new_memory_rules
            .retain(|registration| registration["scope"] != "global");
        let mut touched = false;
        for message in &mut redacted.messages {
            if !super::memory_prefix::is_memory_change_notice(message) {
                continue;
            }
            // The redacted text is rebuilt from the trusted structured
            // metadata — never parsed out of the rendered text — and
            // the memory_change metadata itself is removed: it carries
            // the unredacted global content. The message (and its id
            // and message_ref) stays visible.
            super::memory_prefix::redact_notice_message(message);
            touched = true;
        }
        // Rebuild the content store from the redacted messages: strings
        // a notice redaction rewrote hash differently, and objects only
        // the original text referenced are dropped — otherwise the
        // export would still carry the global rule body in `objects`
        // and the import's binding restore would fail.
        if touched {
            redacted.view.content_store = super::content::ContentStore::default();
        }
        let mut store = redacted.view.content_store.clone();
        if touched {
            for index in 0..redacted.messages.len() {
                let reference = redacted
                    .message_ref_for(&redacted.messages[index].id)
                    .ok_or_else(|| {
                        ContextError::InvalidMessage("missing content reference".into())
                    })?;
                let value = serde_json::to_value(&redacted.messages[index])
                    .map_err(|e| ContextError::Serialization(e.to_string()))?;
                store
                    .capture_json(&reference, &value)
                    .map_err(ContextError::InvalidMessage)?;
            }
            redacted.view.content_store = store;
        }
        redacted.validate_structure()?;
        Ok(redacted)
    }

    pub(crate) fn export_value(&self) -> Result<serde_json::Value, ContextError> {
        self.validate()?;
        let redacted = self.export_redacted()?;
        serde_json::to_value(PersistedContextV5 {
            base: PersistedContextV3::from(&redacted),
            working_state: redacted.working_state.clone(),
            view_revision: redacted.view_revision,
            view: redacted.view.clone(),
            counting_method: super::budget::METHOD.into(),
            legacy_last_input_tokens: redacted.legacy_last_input_tokens,
            last_input_tokens_method: redacted.last_input_tokens_method.clone(),
        })
        .map_err(|e| ContextError::Serialization(e.to_string()))
    }

    /// The fork boundary state (§2.3): messages, refs, compression
    /// blocks, working state, protocol turns, response groups, content
    /// store, intent reminders and memory rules carry over unchanged;
    /// everything bound to the source's sending history is reset. The
    /// thinking waterline advances to the last inherited record because
    /// the child's first request is built with a freshly captured memory
    /// snapshot — a prefix the source's signed thinking is not compatible
    /// with, so the legal continuous front strip applies — and the cache
    /// anchors reset with it (the first child request is a cache miss).
    pub(crate) fn forked(&self) -> Result<Self, ContextError> {
        self.validate()?;
        super::message::validate_no_orphan_tool_items(&self.messages).map_err(|error| {
            let trailing_orphan = self.messages.last().is_some_and(|message| {
                message.role == super::ContextRole::Assistant
                    && message
                        .blocks
                        .iter()
                        .any(|block| matches!(block, super::CanonicalBlock::ToolUse { .. }))
            });
            if trailing_orphan {
                ContextError::InvalidMessage(format!(
                    "{error}; 先打开源会话，让 repair_unanswered_calls 补上结果，再分叉"
                ))
            } else {
                error
            }
        })?;
        let mut fork = self.clone();
        fork.source = None;
        fork.last_input_tokens = None;
        fork.last_input_tokens_method = "unknown".into();
        fork.legacy_last_input_tokens = None;
        fork.view.usage_records = Vec::new();
        fork.view.last_sent_request_manifest = None;
        // The fork freezes its own prefix at its first sent request;
        // notices inherited from the source never fold against it
        // (their content predates the fresh capture and a mismatch
        // simply re-notifies once).
        fork.view.memory_prefix = super::memory_prefix::MemoryPrefix::Unfrozen;
        fork.view.created_memory_proposals = Vec::new();
        fork.view.thinking_cutoff = fork.messages.last().map(|message| message.id);
        fork.view.cache_anchors = super::cache::CacheAnchors::default();
        Ok(fork)
    }

    /// One runtime notice the model can read: a `RuntimeData` user record
    /// with a single text block. Chosen over the alternatives because it
    /// opens no protocol turn (unlike `RuntimeContinuation`), triggers no
    /// memory refresh (unlike `UserInput`) and is visible in history —
    /// the notice text must not contain any machine-absolute path.
    pub(crate) fn append_runtime_notice(&mut self, text: &str) -> Result<(), ContextError> {
        self.append_runtime_notice_typed(text, "checkout_switch")
    }

    /// `append_runtime_notice` with the provenance item type explicit:
    /// memory-change notices carry `memory_change` so the fold can find
    /// them and remote/export projections can redact them.
    pub(crate) fn append_runtime_notice_typed(
        &mut self,
        text: &str,
        item_type: &str,
    ) -> Result<(), ContextError> {
        let notice = super::ContextMessage {
            origin: super::Origin::RuntimeData,
            id: super::MessageId::new(0),
            role: super::ContextRole::User,
            blocks: vec![super::CanonicalBlock::Text {
                text: text.to_owned(),
            }],
            provenance: Some(super::message::ContextProvenance {
                provider: "ruagent_context".into(),
                item_type: Some(item_type.to_owned()),
            }),
            raw_payload: None,
            metadata: serde_json::Map::new(),
        };
        self.append_canonical_records(&[notice])
    }

    /// `/clear` drops the conversation.
    pub(super) fn cleared(&self) -> Self {
        let mut state = Self::new();
        state.source = self.source.clone();
        state
    }

    /// The typed source token of the context storage this state was
    /// loaded from or last saved to: `Legacy` for a not-yet-migrated
    /// context.json, `Store` for the journal.
    pub(crate) fn source_token(&self) -> Option<&super::journal::SourceToken> {
        self.source.as_ref()
    }

    /// The wire form of the source token, for the comparison chain
    /// (undo points, memory candidates, fork tear detection).
    pub(crate) fn source_wire(&self) -> Option<String> {
        self.source_token().map(super::journal::SourceToken::wire)
    }

    pub(crate) fn set_source_token(&mut self, token: super::journal::SourceToken) {
        self.source = Some(token);
    }

    /// Makes `identity` the model this state is for: calibration restarts
    /// when it changes. True when the cached prediction no longer holds.
    pub(super) fn apply_model_identity(
        &mut self,
        identity: String,
        usage_calibration: bool,
        estimate_percent: Option<u64>,
    ) -> bool {
        let calibration_changed =
            self.view
                .budget_state
                .configure(identity.clone(), usage_calibration, estimate_percent);
        let identity_changed = self.view.model_identity.as_ref() != Some(&identity);
        self.view.model_identity = Some(identity);
        calibration_changed || identity_changed
    }

    /// The state `live` goes back to when the turn that began from `self`
    /// is undone: `self` as it was, saved over the file `live` is on, with
    /// the model switch `live` went through since replayed on it, so the
    /// result equals switching models on `self` directly.
    pub(super) fn undone_from(&self, live: &Self) -> Self {
        let mut restored = self.clone();
        restored.source = live.source.clone();
        // The frozen prefix survives the undo (§2.1): the first turn's
        // freeze commits before the first request goes out, so the
        // pre-turn snapshot this restore is built from never carries
        // it. The turn's own notices roll back with its messages —
        // they are simply gone from the history the fold reads.
        restored.view.memory_prefix = live.view.memory_prefix.clone();
        if let Some(identity) = &live.view.model_identity {
            restored.apply_model_identity(
                identity.clone(),
                live.view.budget_state.calibration_enabled(),
                live.view.budget_state.estimate_percent,
            );
        }
        restored
    }

    pub(crate) fn last_input_tokens(&self) -> Option<u64> {
        self.last_input_tokens
    }

    pub(super) fn set_last_input_tokens(&mut self, input_tokens: Option<u64>) {
        self.last_input_tokens = input_tokens;
        self.last_input_tokens_method = if input_tokens.is_some() {
            "normalized_provider_input_v1"
        } else {
            "unknown"
        }
        .into();
    }
    pub(crate) fn view_revision(&self) -> u64 {
        self.view_revision
    }

    pub(crate) fn messages(&self) -> &[ContextMessage] {
        &self.messages
    }

    /// The list time of this state: the newest conversation message's
    /// timestamp (UTC, milliseconds, `Z`), `None` without one.
    pub(crate) fn last_message_at(&self) -> Option<String> {
        self.messages.iter().rev().find_map(|message| {
            super::last_message::conversation_time(
                message.origin,
                message.role,
                message.metadata.get("timestamp"),
            )
        })
    }

    /// The id of the newest model-output assistant record produced by a
    /// non-Anthropic provider — the waterline above which a switched-back
    /// Anthropic projection strips every older thinking block. Purely
    /// derived from the full history: undo/fork truncation and `clear`
    /// recompute it naturally. Legacy records (`provenance: None`) never
    /// count; the scan runs backwards and stops at the first hit.
    pub(crate) fn foreign_thinking_cutoff(&self) -> Option<MessageId> {
        self.messages
            .iter()
            .rev()
            .find(|message| {
                message.role == super::ContextRole::Assistant
                    && message.origin == super::Origin::ModelOutput
                    && message
                        .provenance
                        .as_ref()
                        .is_some_and(|p| p.provider != "anthropic_messages")
            })
            .map(|message| message.id)
    }

    /// Compression blocks, for read-only history display.
    pub(crate) fn compression_blocks(&self) -> &[CompressionBlock] {
        &self.blocks
    }

    pub(super) fn blocks(&self) -> &[CompressionBlock] {
        &self.blocks
    }
    pub(crate) fn message_ref_for(&self, message_id: &MessageId) -> Option<String> {
        self.refs
            .ref_for(message_id)
            .map(|message_ref| message_ref.to_string())
    }

    pub(super) fn message_by_ref(
        &self,
        message_ref: &str,
    ) -> Result<&ContextMessage, ContextError> {
        let message_ref = MessageRef::parse(message_ref)?;
        let message_id = self.refs.message_id_for(&message_ref).ok_or_else(|| {
            ContextError::InvalidMessage(format!("unknown message ref `{}`", message_ref))
        })?;
        self.messages
            .iter()
            .find(|message| message.id == message_id)
            .ok_or_else(|| {
                ContextError::InvalidMessage(format!(
                    "message {:?} is not present in context",
                    message_id
                ))
            })
    }

    pub(crate) fn append_canonical_records(
        &mut self,
        incoming: &[ContextMessage],
    ) -> Result<(), ContextError> {
        let added_message_count = u64::try_from(incoming.len())
            .map_err(|_| ContextError::InvalidMessage(String::from("message count exceeds u64")))?;
        let next_message_sequence = self
            .next_message_sequence
            .checked_add(added_message_count)
            .ok_or_else(|| {
                ContextError::InvalidMessage(String::from("next message sequence overflow"))
            })?;

        let mut messages = Vec::with_capacity(incoming.len());
        for (index, message) in incoming.iter().cloned().enumerate() {
            let offset = u64::try_from(index).map_err(|_| {
                ContextError::InvalidMessage(String::from("message index exceeds u64"))
            })?;
            let id = MessageId::new(self.next_message_sequence.checked_add(offset).ok_or_else(
                || ContextError::InvalidMessage(String::from("message sequence overflow")),
            )?);
            let mut message = message;
            message.id = id;
            message.metadata.insert(
                "timestamp".into(),
                serde_json::json!(chrono::Utc::now().to_rfc3339()),
            );
            message.metadata.insert(
                "raw_form".into(),
                serde_json::json!(if message.raw_payload.is_some() {
                    "normalized_json"
                } else {
                    "original_text"
                }),
            );
            self.refs.assign(&message.id);
            messages.push(message);
        }
        let first_new = self.messages.len();
        self.messages.extend(messages);
        self.next_message_sequence = next_message_sequence;
        self.note_appended_records(first_new)?;
        for index in first_new..self.messages.len() {
            let reference = self
                .message_ref_for(&self.messages[index].id)
                .ok_or_else(|| ContextError::InvalidMessage("missing content reference".into()))?;
            let value = serde_json::to_value(&self.messages[index])
                .map_err(|e| ContextError::Serialization(e.to_string()))?;
            self.view
                .content_store
                .capture_json(&reference, &value)
                .map_err(ContextError::InvalidMessage)?;
        }
        Ok(())
    }
    /// Standalone save outside a live runtime (session creation, fork
    /// and import staging, tests): the diff base is derived from disk.
    /// `path` is the session directory anchor — its parent directory is
    /// the session directory regardless of the storage format.
    pub(crate) fn save_published(
        &mut self,
        path: &Path,
    ) -> Result<(), super::journal::SaveFailure> {
        let base = if super::journal::journal_path(path).is_file() || path.is_file() {
            super::journal::load_anchor(path)
                .map_err(|error| super::journal::SaveFailure {
                    outcome: super::journal::CommitOutcome::NotCommitted,
                    index_published: false,
                    error,
                })?
                .state
        } else {
            ContextState::new()
        };
        let mut writer = None;
        super::journal::save_published(path, &base, self, &mut writer, false).map(|_| ())
    }

    pub(crate) fn save_atomic(&mut self, path: &Path) -> Result<(), ContextError> {
        self.save_published(path).map_err(ContextError::from)
    }

    /// The serialized persisted-V5 projection text of this state: the
    /// exact bytes a legacy `context.json` save would write. Session
    /// search renders journal sessions through this so substring
    /// semantics match the legacy format.
    pub(crate) fn persisted_projection_text(&self) -> Result<String, ContextError> {
        self.validate()?;
        let persisted = PersistedContextV5 {
            base: PersistedContextV3::from(&*self),
            working_state: self.working_state.clone(),
            view_revision: self.view_revision,
            view: self.view.clone(),
            counting_method: super::budget::METHOD.into(),
            legacy_last_input_tokens: self.legacy_last_input_tokens,
            last_input_tokens_method: self.last_input_tokens_method.clone(),
        };
        let mut encoded = serde_json::to_value(&persisted)
            .map_err(|e| ContextError::Serialization(e.to_string()))?;
        self.view
            .content_store
            .project_persisted_messages(&mut encoded, false)
            .map_err(ContextError::InvalidMessage)?;
        serde_json::to_string_pretty(&encoded)
            .map_err(|e| ContextError::Serialization(e.to_string()))
    }

    /// The structured load of a context anchor path. When the session
    /// directory holds a journal it is the authoritative store (the
    /// migration truth table applies); otherwise the legacy json at
    /// `path` parses exactly as before. Read-only never creates or
    /// modifies anything.
    pub(crate) fn load(path: &Path) -> Result<Self, ContextError> {
        let dir = path.parent().unwrap_or(path);
        // Journal awareness applies to the canonical anchor name only:
        // session storage is per-directory and every production caller
        // passes `<session>/context.json`. Other file names are read as
        // the legacy bytes they are, so fixture files never share one
        // directory's journal.
        let _ = dir;
        if super::journal::journal_path(path).is_file() {
            return Ok(super::journal::load_anchor(path)?.state);
        }
        Self::load_legacy_json(path)
    }

    /// The legacy context.json parser, unchanged. Journal sessions never
    /// reach here.
    pub(crate) fn load_legacy_json(path: &Path) -> Result<Self, ContextError> {
        #[cfg(test)]
        crate::testing::read_hook::fire(path);
        let json = fs::read_to_string(path).map_err(|error| {
            ContextError::Persistence(format!(
                "failed to read context state from {}: {}",
                path.display(),
                error
            ))
        })?;
        let envelope = serde_json::from_str::<serde_json::Value>(&json).map_err(|error| {
            ContextError::Serialization(format!(
                "failed to decode context state from {}: {}",
                path.display(),
                error
            ))
        })?;
        let (mut state, version) = Self::from_json_value(envelope, &path.display().to_string())?;
        state.source = Some(super::journal::SourceToken::Legacy {
            hash: crate::persist::sha256_hex(json.as_bytes()),
            schema_version: u32::try_from(version).expect("checked schema version"),
        });
        Ok(state)
    }

    /// Parses and validates one already-parsed legacy context envelope
    /// (V3 or V5) into the in-memory state, with the schema-version
    /// acceptance, removed-key rejection, legacy working-state conversion,
    /// frozen-prefix conversion and structural validation of the file
    /// loader — the same Value→ContextState kernel, shared with session
    /// import, which holds the archive's context as a Value already. The
    /// result carries NO source token: a file load assigns its legacy
    /// token afterwards from the file bytes, an import is born with no
    /// parent. Returns the state and its envelope schema version.
    /// `label` names the source in diagnostics.
    pub(crate) fn from_json_value(
        mut envelope: serde_json::Value,
        label: &str,
    ) -> Result<(Self, u64), ContextError> {
        let version = envelope
            .get("schema_version")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| {
                ContextError::Serialization(format!(
                    "context state from {label} is missing numeric schema_version"
                ))
            })?;
        if version == 4 {
            return Err(ContextError::Serialization(
                "UnsupportedDevelopmentFormat: unpublished V4 context is not migrated; source unchanged".into(),
            ));
        }
        if version != 3 && version != u64::from(CONTEXT_SCHEMA_VERSION) {
            return Err(ContextError::UnsupportedVersion(
                u32::try_from(version).unwrap_or(u32::MAX),
            ));
        }
        if version == 5 {
            for removed in [
                "situational_policies",
                "protected_spans",
                "protection_changes",
                "retained_spans",
                "consolidation",
            ] {
                if envelope.get(removed).is_some() {
                    return Err(ContextError::Serialization(format!(
                        "UnsupportedDevelopmentFormat: removed {removed} field"
                    )));
                }
            }
        }
        // A v5 file written by this protocol carries the waterline key
        // even when it is null: null means "no strip" and must not be
        // mistaken for the legacy shape. Only a MISSING key means the
        // file predates the waterline.
        let cutoff_key_missing = envelope.get("thinking_cutoff").is_none();
        let mut state = if version == 3 {
            let persisted: PersistedContextV3 = serde_json::from_value(envelope)
                .map_err(|e| ContextError::Serialization(e.to_string()))?;
            let mut state = Self::try_from(persisted)?;
            for message in &mut state.messages {
                message.origin = super::Origin::Legacy;
            }
            state.note_appended_records(0)?;
            // V3 has no trustworthy protocol boundary metadata. Preserve the
            // legacy view without inventing a native completion; future trusted
            // input establishes the first enforceable protocol boundary.
            for turn in &mut state.view.protocol_turns {
                turn.legacy_boundary = true;
            }
            for message in &state.messages {
                let reference = state
                    .message_ref_for(&message.id)
                    .ok_or_else(|| ContextError::InvalidMessage("missing legacy ref".into()))?;
                let value = serde_json::to_value(message)
                    .map_err(|e| ContextError::Serialization(e.to_string()))?;
                state
                    .view
                    .content_store
                    .capture_json(&reference, &value)
                    .map_err(ContextError::InvalidMessage)?;
            }
            state
        } else {
            // Legacy working state conversion (§2.5): a v5 envelope whose
            // working_state object still carries `model_state` predates the
            // slim shape. Validate it by the OLD rules in full — including
            // the sibling `intent_reminders` key, which old programs always
            // wrote and could not open without — then convert and drop the
            // reminders. The file is never touched: load is read-only, so a
            // failing case leaves the source byte-identical.
            let legacy = envelope
                .get("working_state")
                .and_then(serde_json::Value::as_object)
                .is_some_and(|working_state| working_state.contains_key("model_state"));
            if legacy {
                let parsed: super::working_state::legacy::LegacyWorkingState =
                    serde_json::from_value(envelope["working_state"].clone()).map_err(|e| {
                        ContextError::Serialization(format!("legacy working state: {e}"))
                    })?;
                super::working_state::legacy::validate_legacy(&parsed).map_err(|e| {
                    ContextError::Serialization(format!("legacy working state: {e}"))
                })?;
                if !envelope
                    .get("intent_reminders")
                    .is_some_and(serde_json::Value::is_array)
                {
                    return Err(ContextError::Serialization(
                        "legacy working state envelope lacks the intent_reminders array; source unchanged".into(),
                    ));
                }
                let converted = super::working_state::legacy::convert(parsed);
                if let Some(envelope) = envelope.as_object_mut() {
                    envelope.remove("intent_reminders");
                    envelope.insert(
                        "working_state".into(),
                        serde_json::to_value(converted)
                            .map_err(|e| ContextError::Serialization(e.to_string()))?,
                    );
                }
            }
            let content: super::content::ContentStore =
                serde_json::from_value(envelope["content_store"].clone()).map_err(|e| {
                    ContextError::Serialization(format!("complete V5 content store required: {e}"))
                })?;
            content.validate().map_err(ContextError::InvalidMessage)?;
            content
                .project_persisted_messages(&mut envelope, true)
                .map_err(ContextError::InvalidMessage)?;
            // The frozen-prefix conversion (§2.1): files written before
            // the prefix carry `memory_snapshot` (+ a legacy refresh
            // flag). Known formats freeze the exact bytes they sent;
            // a format too old to reconstruct becomes Unfrozen and
            // freezes at the next send; genuinely corrupted content
            // fails the load. The leftover refresh flag never unfreezes
            // anything — it is simply dropped.
            if let Some(object) = envelope.as_object_mut() {
                object.remove("memory_snapshot_refresh_pending");
                let legacy = object.remove("memory_snapshot");
                if legacy.is_some() {
                    if object.contains_key("memory_prefix") {
                        return Err(ContextError::Serialization(
                            "context file carries both memory_prefix and memory_snapshot".into(),
                        ));
                    }
                    match super::memory_prefix::convert_legacy_snapshot(legacy.as_ref()) {
                        Ok(Some(prefix)) => {
                            let value = serde_json::to_value(&prefix)
                                .map_err(|e| ContextError::Serialization(e.to_string()))?;
                            object.insert("memory_prefix".into(), value);
                        }
                        Ok(None) => {}
                        Err(error) => {
                            return Err(ContextError::Serialization(format!(
                                "corrupted legacy memory snapshot: {error}"
                            )));
                        }
                    }
                }
            }
            let persisted: PersistedContextV5 = serde_json::from_value(envelope)
                .map_err(|e| ContextError::Serialization(e.to_string()))?;
            let mut state = Self::try_from(persisted.base)?;
            state.working_state = persisted.working_state;
            state.view_revision = persisted.view_revision;
            state.view = persisted.view;
            // Files written before usage was reduced to typed fields still
            // carry provider extras; the next save writes them out.
            for record in &mut state.view.usage_records {
                if let Some(raw) = record.raw_usage.as_mut() {
                    *raw = crate::model::typed_usage(raw);
                }
            }
            if let Some(raw) = state
                .view
                .last_sent_request_manifest
                .as_mut()
                .and_then(|manifest| manifest.raw_usage.as_mut())
            {
                *raw = crate::model::typed_usage(raw);
            }
            state.legacy_last_input_tokens = persisted.legacy_last_input_tokens;
            state.last_input_tokens_method = persisted.last_input_tokens_method;
            state
        };
        if state.view.thinking_cutoff.is_none() && (version == 3 || cutoff_key_missing) {
            // Files written before single-step compression carry no waterline
            // key at all. The projection rules of this build (summary role,
            // placeholders, removed overrides) already change every older
            // prefix, so strip the historical thinking once, which is the
            // legal continuous front strip. A v5 file with an explicit null
            // is a state this protocol wrote — stripping again would erase
            // thinking that was never compressed away.
            state.view.thinking_cutoff = state.messages().last().map(|m| m.id);
        }
        state.validate_structure()?;
        Ok((state, version))
    }
    /// The check before every save: `validate_structure` plus every content
    /// object hashed again.
    pub(crate) fn validate(&self) -> Result<(), ContextError> {
        self.validate_structure()?;
        self.view
            .content_store
            .validate_digests()
            .map_err(ContextError::InvalidMessage)
    }

    /// Everything `validate` checks except rehashing content objects, for
    /// callers that do not write the file: objects only enter through
    /// `ContentStore::intern` or a load that verified their digests, and a
    /// save checks them again.
    pub(crate) fn validate_structure(&self) -> Result<(), ContextError> {
        let mut seen_message_ids = HashSet::new();
        let mut expected_message_sequence = 1_u64;
        for message in &self.messages {
            message.validate_canonical()?;
            if !seen_message_ids.insert(message.id) {
                return Err(ContextError::InvalidMessage(format!(
                    "duplicate message id {:?}",
                    message.id
                )));
            }
            let expected_message_id = MessageId::new(expected_message_sequence);
            if message.id != expected_message_id {
                return Err(ContextError::InvalidMessage(format!(
                    "non-sequential message id {:?}: expected {:?}",
                    message.id, expected_message_id
                )));
            }
            if self.refs.ref_for(&message.id).is_none() {
                return Err(ContextError::InvalidMessage(format!(
                    "message {:?} is missing stable ref",
                    message.id
                )));
            }
            expected_message_sequence =
                expected_message_sequence.checked_add(1).ok_or_else(|| {
                    ContextError::InvalidMessage(String::from("expected message sequence overflow"))
                })?;
        }
        tool_pair_index(&self.messages)?;
        validate_tool_results_have_prior_calls(&self.messages)?;
        if self.refs.binding_count() != self.messages.len() {
            return Err(ContextError::InvalidMessage(format!(
                "dangling ref binding: {} ref binding(s) for {} message(s)",
                self.refs.binding_count(),
                self.messages.len()
            )));
        }
        self.refs.validate_next_sequence()?;
        let mut expected_block_sequence = 1_u64;
        let mut active_covered_message_ids = HashSet::new();
        for block in &self.blocks {
            let expected_block_id = format!("b{:05}", expected_block_sequence);
            if block.id != expected_block_id {
                return Err(ContextError::InvalidMessage(format!(
                    "non-sequential block id `{}`: expected `{}`",
                    block.id, expected_block_id
                )));
            }
            if block.message_ids.is_empty() {
                return Err(ContextError::InvalidMessage(format!(
                    "compression block `{}` coverage must not be empty",
                    block.id
                )));
            }
            let mut block_message_ids = HashSet::new();
            for (field_name, value) in [
                ("topic", block.topic.as_str()),
                ("summary", block.summary.as_str()),
            ] {
                if value.trim().is_empty() {
                    return Err(ContextError::InvalidMessage(format!(
                        "compression block `{}` {} must not be empty",
                        block.id, field_name
                    )));
                }
            }
            for message_id in &block.message_ids {
                if !seen_message_ids.contains(message_id) {
                    return Err(ContextError::InvalidMessage(format!(
                        "compression block `{}` references unknown message id {:?}",
                        block.id, message_id
                    )));
                }
                if !block_message_ids.insert(*message_id) {
                    return Err(ContextError::InvalidMessage(format!(
                        "compression block `{}` contains duplicate message id {:?}",
                        block.id, message_id
                    )));
                }
                if block.active && !active_covered_message_ids.insert(*message_id) {
                    return Err(ContextError::InvalidMessage(format!(
                        "overlaps active compression block at message id {:?}",
                        message_id
                    )));
                }
            }
            expected_block_sequence = expected_block_sequence.checked_add(1).ok_or_else(|| {
                ContextError::InvalidMessage(String::from("expected block sequence overflow"))
            })?;
        }

        if self.next_block_sequence != expected_block_sequence {
            return Err(ContextError::InvalidMessage(format!(
                "invalid next block sequence {}: expected {}",
                self.next_block_sequence, expected_block_sequence
            )));
        }

        if self.next_message_sequence != expected_message_sequence {
            return Err(ContextError::InvalidMessage(format!(
                "invalid next message sequence {}: expected {}",
                self.next_message_sequence, expected_message_sequence
            )));
        }
        self.validate_view()?;
        self.view
            .content_store
            .validate_refs()
            .map_err(ContextError::InvalidMessage)?;
        self.working_state
            .validate()
            .map_err(ContextError::InvalidMessage)?;
        Ok(())
    }

    pub(crate) fn resolve_range(
        &self,
        start_ref: &str,
        end_ref: &str,
    ) -> Result<Vec<MessageId>, ContextError> {
        let start_ref = MessageRef::parse(start_ref)?;
        let end_ref = MessageRef::parse(end_ref)?;
        let start_message_id = self.refs.message_id_for(&start_ref).ok_or_else(|| {
            ContextError::InvalidMessage(format!("unknown start message ref `{}`", start_ref))
        })?;
        let end_message_id = self.refs.message_id_for(&end_ref).ok_or_else(|| {
            ContextError::InvalidMessage(format!("unknown end message ref `{}`", end_ref))
        })?;
        let start_index = self
            .messages
            .iter()
            .position(|message| message.id == start_message_id)
            .ok_or_else(|| {
                ContextError::InvalidMessage(format!(
                    "start message {:?} is not present in context",
                    start_message_id
                ))
            })?;
        let end_index = self
            .messages
            .iter()
            .position(|message| message.id == end_message_id)
            .ok_or_else(|| {
                ContextError::InvalidMessage(format!(
                    "end message {:?} is not present in context",
                    end_message_id
                ))
            })?;
        if start_index > end_index {
            return Err(ContextError::InvalidMessage(String::from(
                "reversed message range",
            )));
        }
        Ok(self.messages[start_index..=end_index]
            .iter()
            .map(|message| message.id)
            .collect())
    }

    /// Read-only access to the working state (tests).
    #[cfg(test)]
    pub(crate) fn working_state_public(&self) -> &WorkingState {
        &self.working_state
    }

    /// The stored memory prefix (tests and the atomic commit).
    #[allow(dead_code)] // test inspection surface; production reads go through the runtime
    pub(crate) fn memory_prefix(&self) -> &super::memory_prefix::MemoryPrefix {
        &self.view.memory_prefix
    }

    /// The id and ref the next appended message will receive — used
    /// to preassign identities to candidate notices so the wire the
    /// model sees already names the refs the atomic commit persists.
    pub(crate) fn next_append_identity(&self) -> (MessageId, String) {
        (
            MessageId::new(self.next_message_sequence),
            format!("m{:05}", self.refs.next_ref_sequence_preview()),
        )
    }

    pub(super) fn source_text(&self, reference: &str) -> Result<SourceText, String> {
        // The source-resolution surface classifies honestly and never
        // echoes the reference: malformed shapes are invalid input,
        // well-formed references to absent messages are UnknownRef.
        // The shared message_by_ref diagnostics keep their echoing
        // detail for internal validation callers instead.
        let parsed = super::refs::MessageRef::parse(reference)
            .map_err(|_| "InvalidArguments: invalid message reference".to_owned())?;
        if self.refs.message_id_for(&parsed).is_none() {
            return Err("UnknownRef: message not found in the session".to_owned());
        }
        let message = self.message_by_ref(reference).map_err(|e| e.to_string())?;
        let text = message
            .blocks
            .iter()
            .filter_map(|block| match block {
                super::CanonicalBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        Ok(SourceText {
            text,
            // Conservative V3 protection eligibility; this does not change the
            // persisted origin or promote historical text to new authorization.
            user_input: message.origin == super::Origin::UserInput
                || (message.origin == super::Origin::Legacy
                    && message.role == super::ContextRole::User),
        })
    }

    /// Applies one working-state update. `None` means nothing changed:
    /// the caller must neither clone the state nor persist, and the
    /// report's revision equals the loaded one (§2.2).
    pub(super) fn update_working_state_with(
        &self,
        update: WorkingStateUpdate,
    ) -> Result<(Option<Self>, UpdateReport), ContextError> {
        let (working_state, report) = self
            .working_state
            .update(update)
            .map_err(ContextError::InvalidMessage)?;
        if !report.changed {
            return Ok((None, report));
        }
        let mut candidate = self.clone();
        candidate.working_state = working_state;
        Ok((Some(candidate), report))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedContextV5 {
    #[serde(flatten)]
    base: PersistedContextV3,
    working_state: WorkingState,
    view_revision: u64,
    #[serde(flatten)]
    view: super::transaction::ViewState,
    counting_method: String,
    legacy_last_input_tokens: Option<u64>,
    last_input_tokens_method: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PersistedContextV3 {
    schema_version: u32,
    next_message_sequence: u64,
    next_block_sequence: u64,
    messages: Vec<ContextMessage>,
    blocks: Vec<CompressionBlock>,
    refs: PersistedRefMapV1,
    last_input_tokens: Option<u64>,
}

impl From<&ContextState> for PersistedContextV3 {
    fn from(state: &ContextState) -> Self {
        Self {
            schema_version: state.schema_version,
            next_message_sequence: state.next_message_sequence,
            next_block_sequence: state.next_block_sequence,
            messages: state.messages.clone(),
            blocks: state.blocks.clone(),
            refs: state.refs.to_persisted_v1(),
            last_input_tokens: state.last_input_tokens,
        }
    }
}
impl TryFrom<PersistedContextV3> for ContextState {
    type Error = ContextError;
    fn try_from(persisted: PersistedContextV3) -> Result<Self, Self::Error> {
        if persisted.schema_version != 3 && persisted.schema_version != CONTEXT_SCHEMA_VERSION {
            return Err(ContextError::UnsupportedVersion(persisted.schema_version));
        }
        let refs = RefMap::from_persisted_v1(persisted.refs)?;
        let candidate = Self {
            schema_version: CONTEXT_SCHEMA_VERSION,
            next_message_sequence: persisted.next_message_sequence,
            next_block_sequence: persisted.next_block_sequence,
            messages: persisted.messages,
            blocks: persisted.blocks,
            refs,
            last_input_tokens: persisted.last_input_tokens,
            working_state: WorkingState::default(),
            view_revision: 0,
            source: None,
            view: super::transaction::ViewState::default(),
            legacy_last_input_tokens: if persisted.schema_version == 3 {
                persisted.last_input_tokens
            } else {
                None
            },
            last_input_tokens_method: "unknown".into(),
        };
        candidate.validate_structure()?;
        Ok(candidate)
    }
}

#[cfg(test)]
mod fork_tests {
    use crate::context::{
        CanonicalBlock, ContextMessage, ContextRole, ContextState, MessageId, Origin,
    };
    use serde_json::json;

    fn msg(origin: Origin, role: ContextRole, blocks: Vec<CanonicalBlock>) -> ContextMessage {
        ContextMessage {
            origin,
            id: MessageId::new(0),
            role,
            blocks,
            provenance: None,
            raw_payload: None,
            metadata: Default::default(),
        }
    }

    fn user(text: &str) -> ContextMessage {
        msg(
            Origin::UserInput,
            ContextRole::User,
            vec![CanonicalBlock::Text { text: text.into() }],
        )
    }

    fn answer(text: &str) -> ContextMessage {
        msg(
            Origin::ModelOutput,
            ContextRole::Assistant,
            vec![CanonicalBlock::Text { text: text.into() }],
        )
    }

    fn tool_call(call_id: &str) -> ContextMessage {
        msg(
            Origin::ModelOutput,
            ContextRole::Assistant,
            vec![CanonicalBlock::ToolUse {
                name: "read_file".into(),
                call_id: call_id.into(),
                input: json!({}),
            }],
        )
    }

    fn tool_answer(call_id: &str) -> ContextMessage {
        msg(
            Origin::ToolOutput,
            ContextRole::Tool,
            vec![CanonicalBlock::ToolResult {
                call_id: call_id.into(),
                content: json!("ok"),
                is_error: None,
            }],
        )
    }

    fn fixture() -> ContextState {
        let mut state = ContextState::new();
        state
            .append_canonical_records(&[
                user("问"),
                answer("想"),
                tool_call("c1"),
                tool_answer("c1"),
                answer("答"),
            ])
            .unwrap();
        state
    }

    #[test]
    fn forked_resets_sending_state_and_advances_waterline() {
        let state = fixture();
        let last_id = state.messages().last().unwrap().id;
        let fork = state.forked().unwrap();
        // Cleared.
        assert!(fork.source_token().is_none(), "source is detached");
        assert!(fork.view.last_sent_request_manifest.is_none());
        assert!(fork.view.usage_records.is_empty());
        assert!(
            matches!(
                fork.view.memory_prefix,
                crate::context::memory_prefix::MemoryPrefix::Unfrozen
            ),
            "the child freezes its own prefix at its first sent request"
        );
        assert_eq!(fork.view.thinking_cutoff, Some(last_id));
        assert_eq!(
            serde_json::to_value(&fork.view.cache_anchors).unwrap(),
            serde_json::to_value(crate::context::cache::CacheAnchors::default()).unwrap()
        );
        // Kept.
        assert_eq!(fork.messages().len(), state.messages().len());
        assert_eq!(
            fork.view.protocol_turns.len(),
            state.view.protocol_turns.len()
        );
        assert_eq!(
            fork.view.response_groups.len(),
            state.view.response_groups.len()
        );
        for (before, after) in state.messages().iter().zip(fork.messages()) {
            assert_eq!(before.blocks, after.blocks);
        }
    }

    #[test]
    fn forked_empty_source_has_no_cutoff() {
        let state = ContextState::new();
        let fork = state.forked().unwrap();
        assert!(fork.messages().is_empty());
        assert_eq!(fork.view.thinking_cutoff, None);
    }

    #[test]
    fn forked_rejects_trailing_orphan_with_repair_hint() {
        let mut state = ContextState::new();
        state
            .append_canonical_records(&[user("问"), tool_call("c1")])
            .unwrap();
        let error = state.forked().err().expect("orphan must refuse");
        assert!(
            error.to_string().contains("repair_unanswered_calls"),
            "{error}"
        );
    }

    #[test]
    fn forked_rejects_mid_orphan_without_hint() {
        // An orphan in the middle: no trailing-call hint.
        let mut state = ContextState::new();
        state
            .append_canonical_records(&[user("问"), tool_call("c1"), answer("继续")])
            .unwrap();
        let error = state.forked().err().expect("orphan must refuse");
        assert!(
            !error.to_string().contains("repair_unanswered_calls"),
            "{error}"
        );
    }

    #[test]
    fn runtime_notice_appends_one_user_record_without_turn() {
        let mut state = fixture();
        let turns_before = state.view.protocol_turns.len();
        let count_before = state.messages().len();
        state
            .append_runtime_notice("[Checkout Switched] test")
            .unwrap();
        assert_eq!(state.messages().len(), count_before + 1);
        assert_eq!(state.view.protocol_turns.len(), turns_before);
        let notice = state.messages().last().unwrap();
        assert_eq!(notice.origin, Origin::RuntimeData);
        assert_eq!(notice.role, ContextRole::User);
        assert_eq!(
            notice.provenance.as_ref().unwrap().item_type.as_deref(),
            Some("checkout_switch")
        );
    }
}

#[cfg(test)]
mod notice_wire_tests {
    //! §4.2 wire rows of `append_runtime_notice` on the checkout switch:
    //! for sources ending in a user record, a paired tool result, an
    //! assistant record, an empty source and a compressed source, the
    //! notice never rewrites the inherited wire content — the pre-notice
    //! projection is preserved verbatim — and the notice lands in the
    //! shape the plan fixes: Anthropic keeps one user carrier whose
    //! content starts with the tool_result (when one is pending) and
    //! appends the notice text after it; Responses keeps the
    //! function_call_output in place and opens a fresh user message.
    use super::*;
    use crate::context::{CanonicalBlock, ContextMessage, ContextProvenance, ContextRole, Origin};
    use serde_json::{Value, json};

    fn msg(origin: Origin, role: ContextRole, blocks: Vec<CanonicalBlock>) -> ContextMessage {
        ContextMessage {
            origin,
            id: MessageId::new(0),
            role,
            blocks,
            provenance: None,
            raw_payload: None,
            metadata: Default::default(),
        }
    }

    fn user_input(text: &str) -> ContextMessage {
        msg(
            Origin::UserInput,
            ContextRole::User,
            vec![CanonicalBlock::Text { text: text.into() }],
        )
    }

    fn signed_answer(text: &str, signature: &str) -> ContextMessage {
        let mut message = msg(
            Origin::ModelOutput,
            ContextRole::Assistant,
            vec![
                CanonicalBlock::Opaque {
                    kind: "thinking".into(),
                    payload: json!({"type":"thinking","thinking":"plan","signature":signature}),
                },
                CanonicalBlock::Text { text: text.into() },
            ],
        );
        message.provenance = Some(ContextProvenance {
            provider: "anthropic_messages".into(),
            item_type: Some("message".into()),
        });
        message
    }

    fn call(call_id: &str) -> ContextMessage {
        let mut message = msg(
            Origin::ModelOutput,
            ContextRole::Assistant,
            vec![CanonicalBlock::ToolUse {
                name: "read_file".into(),
                call_id: call_id.into(),
                input: json!({}),
            }],
        );
        message.provenance = Some(ContextProvenance {
            provider: "anthropic_messages".into(),
            item_type: Some("message".into()),
        });
        message
    }

    fn result(call_id: &str) -> ContextMessage {
        msg(
            Origin::ToolOutput,
            ContextRole::Tool,
            vec![CanonicalBlock::ToolResult {
                call_id: call_id.into(),
                content: json!("ok"),
                is_error: None,
            }],
        )
    }

    const NOTICE: &str = "[Checkout Switched] test notice";

    /// Project the state's visible messages the way the runtime does,
    /// then through both wire adapters (no thinking strip: the point is
    /// the inherited content's verbatim shape).
    fn wires(state: &ContextState) -> (Vec<Value>, Vec<Value>) {
        let prepared =
            crate::context::project::project_visible_messages(state).expect("projection");
        let anthropic = crate::model::wire::anthropic::anthropic_messages_with_clock(
            &prepared.records,
            &crate::context::clock::SystemClock,
            &crate::model::wire::anthropic::ThinkingStrip::NONE,
        )
        .expect("anthropic projection");
        let responses =
            crate::model::wire::responses::responses_input_from_canonical(&prepared.records)
                .expect("responses projection");
        (anthropic, responses)
    }

    fn json_text(value: &Value) -> String {
        serde_json::to_string(value).unwrap()
    }

    /// The shared invariant of every source shape: appending the notice
    /// changes only where the notice lands — everything before it is
    /// byte-identical in both projections, signatures included.
    fn assert_inherited_content_unchanged(
        label: &str,
        before: &(Vec<Value>, Vec<Value>),
        after: &(Vec<Value>, Vec<Value>),
    ) {
        if before.0.is_empty() {
            // The empty source: nothing inherited to preserve — the
            // case test asserts the sole notice message itself.
            return;
        }
        // Anthropic strict alternation: the notice either merges into
        // the trailing user carrier (same message count) or — when the
        // source ends on the assistant side — opens exactly one new
        // user message after it. Nothing else may change.
        assert!(
            after.0.len() == before.0.len() || after.0.len() == before.0.len() + 1,
            "{label}: the anthropic wire grows by at most the one notice message\nbefore: {}\nafter: {}",
            json_text(&json!(before.0)),
            json_text(&json!(after.0))
        );
        // Every message before the last pre-notice one is byte-identical.
        if before.0.len() > 1 {
            assert_eq!(
                &before.0[..before.0.len() - 1],
                &after.0[..before.0.len() - 1],
                "{label}: earlier anthropic messages are byte-identical"
            );
        }
        // The last pre-notice message keeps all of its content in
        // order: either byte-identical (when the notice opened a new
        // message after it) or a strict prefix of the merged carrier
        // (the notice appended its text at the end).
        let aligned = &after.0[before.0.len() - 1];
        let before_last = before.0.last().unwrap();
        let before_blocks = content_blocks(before_last);
        let after_blocks = content_blocks(aligned);
        if after.0.len() == before.0.len() + 1 {
            assert_eq!(
                aligned, before_last,
                "{label}: a new notice message must not touch the trailing record"
            );
        } else {
            assert!(
                after_blocks.len() >= before_blocks.len(),
                "{label}: anthropic content only grows at the end"
            );
            assert_eq!(
                &after_blocks[..before_blocks.len()],
                &before_blocks[..],
                "{label}: pre-notice anthropic blocks keep content, order and signatures\nbefore: {}\nafter: {}",
                json_text(&json!(before_blocks)),
                json_text(&json!(after_blocks))
            );
        }
        // Responses: same invariants, except the final item may be the
        // unchanged trailing record while the notice opens a NEW user
        // message after it (assistant-ending sources).
        assert!(
            after.1.len() >= before.1.len(),
            "{label}: responses items only grow"
        );
        let shared = before.1.len().saturating_sub(1);
        assert_eq!(
            &before.1[..shared],
            &after.1[..shared],
            "{label}: earlier responses items are byte-identical"
        );
        let before_last_item = &before.1[before.1.len() - 1];
        let after_same = &after.1[shared];
        if before_last_item["type"] == "function_call_output" {
            // The trailing user-carried output absorbs the notice in
            // the anthropic shape only; in Responses it is preserved
            // verbatim and the notice opens a new user message.
            assert_eq!(
                after_same, before_last_item,
                "{label}: the function_call_output is preserved verbatim"
            );
        }
    }

    fn content_blocks(message: &Value) -> Vec<Value> {
        match &message["content"] {
            Value::Array(blocks) => blocks.clone(),
            Value::String(text) => vec![json!({"type":"text","text":text})],
            other => panic!("unexpected anthropic content shape: {other}"),
        }
    }

    fn assert_notice_lands_after_tool_result_in_anthropic(anthropic: &[Value], label: &str) {
        let last = anthropic.last().unwrap();
        assert_eq!(last["role"], "user", "{label}: merged carrier");
        let blocks = content_blocks(last);
        let result_at = blocks
            .iter()
            .position(|block| block["type"] == "tool_result")
            .unwrap_or_else(|| {
                panic!(
                    "{label}: tool_result present: {}",
                    json_text(&json!(blocks))
                )
            });
        let notice_at = blocks
            .iter()
            .position(|block| {
                block["type"] == "text" && block["text"].as_str().unwrap_or("").contains(NOTICE)
            })
            .unwrap_or_else(|| {
                panic!(
                    "{label}: the notice text is present: {}",
                    json_text(&json!(blocks))
                )
            });
        assert!(
            notice_at > result_at,
            "{label}: tool_result first, notice text after it (positions {result_at} < {notice_at})"
        );
    }

    fn responses_positions(items: &[Value]) -> (Option<usize>, Option<usize>) {
        let output = items
            .iter()
            .position(|item| item["type"] == "function_call_output");
        let notice = items.iter().position(|item| {
            item["type"] == "message"
                && item["role"] == "user"
                && json_text(&item["content"]).contains(NOTICE)
        });
        (output, notice)
    }

    fn notice_in_new_user_message(items: &[Value], label: &str) {
        let (_, notice) = responses_positions(items);
        let notice = notice.unwrap_or_else(|| {
            panic!(
                "{label}: the notice is projected: {}",
                json_text(&json!(items))
            )
        });
        let item = &items[notice];
        assert_eq!(item["type"], "message", "{label}");
        assert_eq!(
            item["role"], "user",
            "{label}: the notice is a user message"
        );
        assert!(
            json_text(&item["content"]).contains(NOTICE),
            "{label}: the notice text is in the user message"
        );
    }

    fn source(label: &str, messages: Vec<ContextMessage>) -> ContextState {
        let mut state = ContextState::new();
        if !messages.is_empty() {
            state
                .append_canonical_records(&messages)
                .unwrap_or_else(|error| panic!("{label}: fixture is valid: {error}"));
        }
        state
    }

    fn run_case(label: &str, mut state: ContextState) -> (Vec<Value>, Vec<Value>) {
        let before = wires(&state);
        // Snapshots of the inherited records, for the order/content
        // assertions below.
        let inherited: Vec<(Vec<CanonicalBlock>, ContextRole)> = state
            .messages()
            .iter()
            .map(|message| (message.blocks.clone(), message.role))
            .collect();
        state.append_runtime_notice(NOTICE).unwrap();
        assert_eq!(
            state.messages().len(),
            inherited.len() + 1,
            "{label}: exactly one record is appended"
        );
        for (index, (blocks, role)) in inherited.iter().enumerate() {
            assert_eq!(
                &state.messages()[index].blocks,
                blocks,
                "{label}: inherited record {index} blocks unchanged"
            );
            assert_eq!(
                state.messages()[index].role,
                *role,
                "{label}: inherited record {index} order unchanged"
            );
        }
        let after = wires(&state);
        assert_inherited_content_unchanged(label, &before, &after);
        // The notice must actually be visible in both wires.
        assert!(
            json_text(&json!(after.0)).contains(NOTICE),
            "{label}: the notice reaches the anthropic wire"
        );
        assert!(
            json_text(&json!(after.1)).contains(NOTICE),
            "{label}: the notice reaches the responses wire"
        );
        after
    }

    #[test]
    fn notice_after_user_record_merges_into_the_user_carrier() {
        let after = run_case(
            "user-ending",
            source(
                "user-ending",
                vec![
                    user_input("第一个问题"),
                    signed_answer("回答", "sig-user-end"),
                    user_input("追加确认"),
                ],
            ),
        );
        // Anthropic: one user carrier; the earlier text precedes the
        // notice inside it, and the assistant thinking keeps its
        // signature.
        let last = after.0.last().unwrap();
        assert_eq!(last["role"], "user");
        let texts: Vec<String> = content_blocks(last)
            .iter()
            .filter_map(|block| block["text"].as_str().map(str::to_owned))
            .collect();
        let joined = texts.join("\n");
        let earlier = joined.find("追加确认").expect("earlier text present");
        let notice = joined.find(NOTICE).expect("notice present");
        assert!(earlier < notice, "the notice follows the earlier user text");
        assert!(
            json_text(&json!(after.0)).contains("sig-user-end"),
            "the signed thinking survives byte-identically"
        );
        // Responses: the notice joins the OPEN user message (adjacent
        // user records merge); no fresh message is opened here because
        // nothing intervened.
        let (_, notice) = responses_positions(&after.1);
        assert!(notice.is_some());
        let last_items: Vec<&Value> = after
            .1
            .iter()
            .filter(|item| item["type"] == "message")
            .collect();
        assert!(
            last_items
                .iter()
                .any(|item| json_text(&item["content"]).contains("追加确认")
                    && json_text(&item["content"]).contains(NOTICE)),
            "the notice joins the open responses user message"
        );
    }

    #[test]
    fn notice_after_tool_result_keeps_tool_result_first() {
        let after = run_case(
            "tool-result-ending",
            source(
                "tool-result-ending",
                vec![user_input("读一下"), call("c1"), result("c1")],
            ),
        );
        // Anthropic: the single merged user carrier starts with the
        // tool_result; the notice text comes after it.
        assert_notice_lands_after_tool_result_in_anthropic(&after.0, "tool-result-ending");
        // Responses: the function_call_output is preserved verbatim and
        // the notice opens a FRESH user message after it.
        let (output, notice) = responses_positions(&after.1);
        let output = output.expect("function_call_output present");
        assert_eq!(after.1[output]["call_id"], "c1");
        assert_eq!(after.1[output]["output"], json!("ok"));
        let notice = notice.expect("the notice is projected");
        assert!(notice > output, "the notice message follows the output");
        assert_eq!(after.1[notice]["type"], "message");
        assert_eq!(after.1[notice]["role"], "user");
    }

    #[test]
    fn notice_after_assistant_opens_a_fresh_user_message() {
        let after = run_case(
            "assistant-ending",
            source(
                "assistant-ending",
                vec![user_input("问"), signed_answer("答", "sig-assistant-end")],
            ),
        );
        // Anthropic strict alternation: the notice is a new user
        // message after the assistant answer.
        let last = after.0.last().unwrap();
        assert_eq!(last["role"], "user");
        assert!(json_text(&last["content"]).contains(NOTICE));
        assert!(
            !json_text(&last["content"]).contains("答"),
            "the assistant answer is not rewritten"
        );
        assert!(json_text(&json!(after.0)).contains("sig-assistant-end"));
        // Responses: the assistant message stands, then a fresh user
        // message carries the notice.
        notice_in_new_user_message(&after.1, "assistant-ending");
        let (_, notice) = responses_positions(&after.1);
        let before_notice: String = after.1[..notice.unwrap()].iter().map(json_text).collect();
        assert!(before_notice.contains("答"));
        assert!(!before_notice.contains(NOTICE));
    }

    #[test]
    fn notice_on_empty_source_is_the_only_content() {
        let after = run_case("empty", source("empty", vec![]));
        assert_eq!(after.0.len(), 1, "one anthropic user message");
        assert_eq!(after.0[0]["role"], "user");
        assert!(json_text(&after.0[0]["content"]).contains(NOTICE));
        let (_, notice) = responses_positions(&after.1);
        assert!(notice.is_some(), "the responses wire carries the notice");
        assert_eq!(
            after
                .1
                .iter()
                .filter(|item| item["type"] == "message" && item["role"] == "user")
                .count(),
            1,
            "exactly one user message on the responses wire"
        );
    }

    #[test]
    fn notice_after_compression_preserves_summary_shape() {
        // A compressed source in the production shape: user input, one
        // exchange, then the compress call and its successful result.
        // The exchange (m2..m4) is covered by an active archiving block,
        // so the wire carries the summary carrier and the notice must
        // not disturb it.
        let mut state = ContextState::new();
        state
            .append_canonical_records(&[user_input("整理导出")])
            .unwrap();
        state
            .append_canonical_records(&[
                call("c1"),
                result("c1"),
                signed_answer("已读", "sig-compressed"),
            ])
            .unwrap();
        let compress_call = msg(
            Origin::ModelOutput,
            ContextRole::Assistant,
            vec![CanonicalBlock::ToolUse {
                name: "compress_context".into(),
                call_id: "c5".into(),
                input: json!({}),
            }],
        );
        state.append_canonical_records(&[compress_call]).unwrap();
        let compress_result = msg(
            Origin::ToolOutput,
            ContextRole::Tool,
            vec![CanonicalBlock::ToolResult {
                call_id: "c5".into(),
                content: json!("compressed"),
                is_error: None,
            }],
        );
        state.append_canonical_records(&[compress_result]).unwrap();
        let refs: Vec<String> = state
            .messages()
            .iter()
            .map(|message| state.message_ref_for(&message.id).unwrap())
            .collect();
        let (candidate, _) = crate::context::transaction::apply_ranges(
            &state,
            &[crate::context::transaction::RangeSpec {
                start_ref: refs[1].clone(),
                end_ref: refs[3].clone(),
                topic: "导出整理".into(),
                state: vec!["已读导出实现".into()],
                decisions: vec![],
                constraints: vec![],
                refs: vec![],
            }],
        )
        .unwrap();
        let after = run_case("compressed", candidate);
        // The summary is projected in both wires, byte-identical
        // content, with the covered assistant thinking archived away.
        let anthropic_text = json_text(&json!(after.0));
        assert!(
            anthropic_text.contains("<history"),
            "the summary carrier is on the anthropic wire: {anthropic_text}"
        );
        assert!(anthropic_text.contains("导出整理"));
        assert!(
            !anthropic_text.contains("sig-compressed"),
            "covered assistant thinking is archived with its record"
        );
        let responses_text = json_text(&json!(after.1));
        assert!(responses_text.contains("<history"));
        assert!(responses_text.contains("导出整理"));
        // The notice lands behind the tool_result of the compress call
        // in the merged anthropic carrier; Responses keeps the output
        // verbatim and opens a fresh user message.
        assert_notice_lands_after_tool_result_in_anthropic(&after.0, "compressed");
        assert!(json_text(&json!(after.1)).contains(NOTICE));
    }
}
