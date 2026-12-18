use super::project::{PreparedContext, project_visible_messages};
use super::state::ContextState;
use super::{ContextError, ContextMessage};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub(crate) struct ContextRuntime {
    path: PathBuf,
    /// The incremental-store writer cache: committed anchors and bounded
    /// values of the journal this runtime last wrote. `None` for legacy
    /// sessions until their first save migrates them.
    writer: Option<super::journal::WriterState>,
    /// After an `Unknown` commit outcome the disk truth is uncertain:
    /// every further save is refused until the session is reopened.
    save_poisoned: bool,
    source_query: Option<Arc<super::query_service::QueryService>>,
    clock: Arc<dyn crate::context::clock::Clock>,
    state: ContextState,
    capabilities: crate::prompt::Capabilities,
    budget_config: Option<super::request_budget::BudgetConfig>,
    next_preview: Option<super::request_budget::RequestManifest>,
    // The classes and budget of the request `next_preview` was made of, kept
    // while the next one cannot be predicted (tool results pending).
    map_cache: Option<super::map::MapCache>,
    prediction_state: PredictionState,
    known_input_bound: Option<u64>,
    known_visible_messages: usize,
    #[cfg(test)]
    projection_runs: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    prediction_runs: usize,
    #[cfg(test)]
    /// Test-only copy of the newest forecast's fully assembled wire (both
    /// budget-slot passes done): the byte-level evidence that the strip the
    /// prediction applied matches what a real send would carry — for the
    /// waiting state as well, where no preview manifest exists.
    #[cfg(test)]
    test_prediction_wire: Option<(serde_json::Value, crate::config::ApiProtocol)>,
    // Input-only protocol template for read-only forecasts after state changes.
    // The protocol is typed (M2 K6): no string comparison can misspell it.
    // No credentials, endpoint, or provider client is retained here.
    request_template: Option<(serde_json::Value, crate::config::ApiProtocol)>,
    memory_service: Option<crate::memory::MemoryService>,
    /// The read-only multi-project memory the dream session's worker
    /// rules come from (§3.2): the source project's rules — never the
    /// dreaming project's own scope the runtime writes in. `None` in
    /// ordinary sessions, where `memory_service` answers.
    worker_rules_memory: Option<crate::memory::MemoryService>,
    source_project: Option<(
        crate::project::RuagentPaths,
        crate::project::ProjectIdentity,
    )>,
    workspace_root: Option<PathBuf>,
    workspace_tail_note: Option<String>,
    /// This session id, then the sessions its history came from (branch,
    /// import). Task records of these sessions belong to this conversation.
    session_lineage: Vec<String>,
    /// A memory entry was written since the last `take_memory_written`. Not
    /// persisted: it belongs to the running turn.
    memory_written: bool,
    /// The list time the published last-message index carries — the value
    /// on disk, not the in-memory state's: it advances only after the
    /// index itself was renamed into place, so a failed index write can
    /// never hide the change the next successful save publishes.
    last_message: tokio::sync::watch::Sender<Option<String>>,
}

/// The runtime data body of one request. Only `runtime_body` creates it, so
/// both assemblies of a request use the same body.
pub(crate) struct RuntimeBody(String);

#[cfg(test)]
impl RuntimeBody {
    pub(crate) fn text(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, serde::Serialize, PartialEq, Eq)]
pub(crate) struct ContextBlockStatus {
    pub(crate) block_id: String,
    pub(crate) active: bool,
    pub(crate) start_ref: String,
    pub(crate) end_ref: String,
    pub(crate) covered_message_count: usize,
    pub(crate) topic: String,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct ContextMessageRange {
    pub(crate) start_ref: String,
    pub(crate) end_ref: String,
    pub(crate) message_count: usize,
}

#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct ContextStatus {
    pub(crate) raw_messages: usize,
    pub(crate) visible_messages: usize,
    pub(crate) active_blocks: usize,
    pub(crate) inactive_blocks: usize,
    pub(crate) last_message_ref: Option<String>,
    pub(crate) latest_user_ref: Option<String>,
    pub(crate) blocks: Vec<ContextBlockStatus>,
    pub(crate) uncompressed_ranges: Vec<ContextMessageRange>,
}
pub(crate) type SharedContext = Arc<Mutex<ContextRuntime>>;

/// The error travels INSIDE the variant (M2 K3): a Failed state can
/// never exist without its cause, and invalidation clears both at once
/// by construction.
#[derive(Clone, Debug)]
enum PredictionState {
    Dirty,
    Ready,
    WaitingForTools,
    Unavailable,
    Failed(ContextError),
}
impl PredictionState {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Dirty => "dirty",
            Self::Ready => "ready",
            Self::WaitingForTools => "waiting_for_tool_results",
            Self::Unavailable => "unavailable",
            Self::Failed(_) => "failed",
        }
    }
}

/// The configured model's explicit limits; clients decompose the capacity
/// as `min(context_window - max_output_tokens, max_input_tokens)` themselves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ContextLimits {
    pub(crate) context_window: u64,
    pub(crate) max_input_tokens: u64,
    pub(crate) max_output_tokens: u64,
}

/// What the newest sent request's usage reports: that request's complete
/// provider-counted input and its cache parts — never the current context
/// size. `same_config` is the full-configuration identity comparison:
/// `Some(true)` same configuration, `Some(false)` a known mismatch, `None`
/// when either identity is unknown — an older manifest's configuration is
/// unknown, which is not proof of a change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ContextLastSent {
    pub(crate) model: String,
    pub(crate) actual_input: Option<u64>,
    pub(crate) cached_read: Option<u64>,
    pub(crate) cached_created: Option<u64>,
    pub(crate) same_config: Option<bool>,
}

/// Cached current-configuration prediction, never a historical send budget.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ContextStatusSummary {
    pub(crate) occupancy: Option<f64>,
    pub(crate) zone: Option<String>,
    pub(crate) cache_read_ratio: Option<f64>,
    pub(crate) prediction_status: String,
    pub(crate) prediction_error: Option<String>,
    pub(crate) calibration_status: Option<String>,
    pub(crate) budget: Option<super::request_budget::BudgetReport>,
    /// The active model's limits; absent until a model is configured.
    pub(crate) limits: Option<ContextLimits>,
    /// The newest sent request's provider usage; absent before any request.
    pub(crate) last_sent: Option<ContextLastSent>,
}

impl ContextStatusSummary {
    pub(crate) fn line(&self) -> String {
        let occupancy = self
            .occupancy
            .map(|occupancy| format!("{:.1}%", occupancy * 100.0))
            .unwrap_or_else(|| "未知".into());
        let zone = match self.zone.as_deref() {
            Some("normal") => "正常",
            Some("warning") => "预警",
            Some("high") => "需要压缩",
            Some(other) => other,
            None => "未知",
        };
        let cache = self
            .cache_read_ratio
            .map(|ratio| format!("{:.1}%", ratio * 100.0))
            .unwrap_or_else(|| "未知".into());
        format!("上下文占用 {occupancy}（含估算误差） · {zone} · 上次缓存读取 {cache}")
    }
}

pub(crate) fn shared_context(runtime: ContextRuntime) -> SharedContext {
    Arc::new(Mutex::new(runtime))
}

/// The `<runtime>` notice of a restricted (compression-only) request.
pub(crate) const RESTRICTED_REQUEST_NOTICE: &str = "This is a restricted request: the context cannot fit a full normal request, so only compress_context and context_outline are available. Choose complete ranges that are settled and of low marginal value to the current task and compress them; the original goal and constraints are unchanged.";

impl ContextRuntime {
    pub(crate) fn open(path: &Path) -> Result<Self, ContextError> {
        if super::journal::journal_path(path).is_file() || path.is_file() {
            let loaded = super::journal::load_anchor(path)?;
            return Ok(Self::from_loaded_with_writer(
                path,
                loaded.state,
                loaded.writer,
            ));
        }
        Ok(Self::from_loaded(path, ContextState::new()))
    }

    /// The session directory of the context anchor path.
    pub(crate) fn dir_of(path: &Path) -> &Path {
        path.parent().unwrap_or(path)
    }

    /// The session directory this runtime persists into.
    pub(crate) fn session_dir(&self) -> &Path {
        Self::dir_of(&self.path)
    }

    /// The runtime of `state`, already loaded from `path` by the caller.
    pub(crate) fn from_loaded(path: &Path, state: ContextState) -> Self {
        Self::from_loaded_with_writer(path, state, None)
    }

    /// `from_loaded` with the writer cache the load produced.
    pub(crate) fn from_loaded_with_writer(
        path: &Path,
        state: ContextState,
        writer: Option<super::journal::WriterState>,
    ) -> Self {
        let (last_message, _) = tokio::sync::watch::channel(state.last_message_at());
        Self {
            path: path.to_path_buf(),
            writer,
            save_poisoned: false,
            source_query: None,
            clock: Arc::new(crate::context::clock::SystemClock),
            state,
            capabilities: crate::prompt::Capabilities::default(),
            budget_config: None,
            next_preview: None,
            map_cache: None,
            prediction_state: PredictionState::Dirty,
            known_input_bound: None,
            known_visible_messages: 0,
            #[cfg(test)]
            projection_runs: Arc::default(),
            #[cfg(test)]
            prediction_runs: 0,
            #[cfg(test)]
            #[cfg(test)]
            test_prediction_wire: None,
            request_template: None,
            memory_service: None,
            worker_rules_memory: None,
            source_project: None,
            workspace_root: None,
            workspace_tail_note: None,
            session_lineage: Vec::new(),
            memory_written: false,
            last_message,
        }
    }

    /// Adopts the writer cache a bootstrap-time compaction produced.
    /// Safe only because compaction preserves the store identity byte
    /// for byte — the cache's store id, rev and salt still name it.
    pub(crate) fn adopt_writer(&mut self, writer: super::journal::WriterState) {
        self.writer = Some(writer);
    }

    /// The wire form of the typed source token of the context storage
    /// this runtime last loaded or saved: a bare hash for legacy
    /// sessions, `s1:<store>:<rev>:<salt>` for the journal.
    pub(crate) fn source_wire(&self) -> Option<String> {
        self.state
            .source_token()
            .map(super::journal::SourceToken::wire)
    }

    /// Records that `memory_write` put an entry in the memory directory.
    pub(crate) fn note_memory_written(&mut self) {
        self.memory_written = true;
    }

    /// Whether a memory entry was written since the last call.
    pub(crate) fn take_memory_written(&mut self) -> bool {
        std::mem::take(&mut self.memory_written)
    }

    /// Saves `snapshot` (a state this runtime had before a turn) back over
    /// the context file, as `snapshot` would be after the model switches
    /// made since. Fails without changing the runtime if the save fails.
    pub(crate) fn restore_and_persist(
        &mut self,
        snapshot: &ContextState,
    ) -> Result<(), super::SaveFailure> {
        let restored = snapshot.undone_from(&self.state);
        self.persist_candidate(restored)
    }

    fn persist_candidate(&mut self, candidate: ContextState) -> Result<(), super::SaveFailure> {
        self.persist_candidate_impl(candidate, false)
    }

    fn persist_candidate_impl(
        &mut self,
        mut candidate: ContextState,
        force_replace: bool,
    ) -> Result<(), super::SaveFailure> {
        if self.save_poisoned {
            return Err(super::SaveFailure {
                outcome: super::journal::CommitOutcome::NotCommitted,
                index_published: false,
                error: ContextError::Persistence(
                    "SavePoisoned: an earlier commit ended in an unknown outcome; reopen the session before writing again".into(),
                ),
            });
        }
        let saved = super::journal::save_published(
            &self.path.clone(),
            &self.state,
            &mut candidate,
            &mut self.writer,
            force_replace,
        );
        // A commit whose outcome is not NotCommitted IS this candidate —
        // even when its content equals the old state's — so adopt it like
        // a success: no re-read that could fail, and the save error is
        // still reported. NotCommitted failures leave the runtime
        // untouched. An Unknown outcome additionally poisons the writer.
        let adopt = match &saved {
            Ok(_) => true,
            Err(failure) => failure.published(),
        };
        if adopt {
            self.state = candidate;
            self.invalidate_prediction();
        }
        if matches!(
            &saved,
            Err(super::SaveFailure {
                outcome: super::journal::CommitOutcome::Unknown,
                ..
            })
        ) {
            self.save_poisoned = true;
        }
        // The published list time moves only with its index on disk.
        if matches!(
            &saved,
            Ok(_)
                | Err(super::SaveFailure {
                    index_published: true,
                    ..
                })
        ) {
            let published = self.state.last_message_at();
            self.last_message.send_if_modified(|current| {
                if *current == published {
                    return false;
                }
                *current = published;
                true
            });
        }
        saved.map(|_| ())
    }

    /// Changes of the list time the published last-message index carries.
    /// The receiver starts with the current value already seen.
    pub(crate) fn subscribe_last_message(&self) -> tokio::sync::watch::Receiver<Option<String>> {
        self.last_message.subscribe()
    }

    /// Borrows the loaded state — the in-memory truth, equal to the file
    /// after every save. Read-only projections (history paging) use it
    /// instead of paying a full read and parse per page; nothing is
    /// cloned.
    pub(crate) fn loaded_state(&self) -> &ContextState {
        &self.state
    }

    pub(crate) fn prepare_request(
        &self,
        new_messages: &[ContextMessage],
    ) -> Result<PreparedContext, ContextError> {
        super::message::validate_no_orphan_tool_items(self.state.messages())?;
        let mut prepared = self.project_known_messages()?;
        for message in new_messages {
            message.validate_canonical()?;
        }
        prepared.records.extend(new_messages.iter().cloned());
        prepared.visible_message_count = prepared.records.len();
        super::message::validate_no_orphan_tool_items(&prepared.records)?;
        Ok(prepared)
    }

    pub(crate) fn append_and_persist(
        &mut self,
        messages: &[ContextMessage],
    ) -> Result<(), ContextError> {
        let mut candidate = self.state.clone();
        candidate.append_canonical_records(messages)?;
        self.persist_candidate(candidate)?;
        Ok(())
    }

    pub(crate) fn snapshot_state(&self) -> ContextState {
        self.state.clone()
    }

    /// The current view revision without cloning the state.
    pub(crate) fn view_revision(&self) -> u64 {
        self.state.view_revision()
    }

    /// The thinking waterline for Anthropic projections.
    pub(crate) fn thinking_cutoff(&self) -> Option<super::MessageId> {
        self.state.view.thinking_cutoff
    }

    /// The foreign-output waterline for Anthropic projections: the newest
    /// assistant record produced by a non-Anthropic provider. Send and
    /// forecast read the same derivation, so the predicted and real
    /// projections agree after a model switch.
    pub(crate) fn foreign_thinking_cutoff(&self) -> Option<super::MessageId> {
        self.state.foreign_thinking_cutoff()
    }

    /// Test-only: the newest forecast's fully assembled wire (input-bound
    /// measurement complete), set for BOTH the ordinary and the
    /// waiting-for-tools predictions. Read-only evidence for sender-side
    /// regression tests — production never reads it.
    #[cfg(test)]
    pub(crate) fn test_prediction_wire(
        &self,
    ) -> Option<&(serde_json::Value, crate::config::ApiProtocol)> {
        self.test_prediction_wire.as_ref()
    }

    pub(crate) fn cache_anchors(&mut self) -> &mut super::cache::CacheAnchors {
        &mut self.state.view.cache_anchors
    }

    pub(crate) fn available_result_tokens(&mut self) -> Result<u64, ContextError> {
        self.ensure_context_prediction()?;
        let base = self.known_input_bound.ok_or_else(|| {
            ContextError::InvalidMessage(
                "BudgetUnavailable: current input template is unavailable".into(),
            )
        })?;
        let config = self.budget_config.as_ref().ok_or_else(|| {
            ContextError::InvalidMessage(
                "BudgetUnavailable: current model limits are unavailable".into(),
            )
        })?;
        self.state
            .view
            .budget_state
            .available_local_input(config, base)
            .map_err(ContextError::InvalidMessage)
    }

    /// What one worker result may take of the remaining result budget: the
    /// budget divided by the calls of the latest response still without a
    /// result, so the results of calls that ran together split it evenly.
    pub(crate) fn result_share_tokens(&mut self) -> Result<u64, ContextError> {
        let available = self.available_result_tokens()?;
        Ok(result_share(
            available,
            unanswered_tool_calls(self.state.messages()),
        ))
    }

    /// `shared` distinguishes the caller's guarantee: a query that ran as
    /// one of several reads of the SAME group must fit inside its share
    /// of the remaining budget (the results of calls still unanswered in
    /// this reply split it evenly, exactly like the file tools' byte
    /// caps); a lone read or a direct call may take the whole of it —
    /// the serial behavior, unchanged bit for bit.
    pub(crate) fn check_result_budget(
        &mut self,
        result: &serde_json::Value,
        shared: bool,
    ) -> Result<(), ContextError> {
        let result_tokens = super::budget::estimate(result)
            .map_err(|e| ContextError::Serialization(e.to_string()))?;
        if shared {
            let available = self.available_result_tokens()?;
            let unanswered = unanswered_tool_calls(self.state.messages());
            let share = result_share(available, unanswered);
            if result_tokens > share {
                return Err(ContextError::InvalidMessage(format!(
                    "BudgetExceeded: requested page needs {result_tokens} local tokens; this call's share is {share} of {available} available across {unanswered} unanswered calls; page was not silently shortened or tool rerun"
                )));
            }
            return Ok(());
        }
        let available = self.available_result_tokens()?;
        if result_tokens > available {
            return Err(ContextError::InvalidMessage(format!(
                "BudgetExceeded: requested page needs {result_tokens} local tokens; available {available}; page was not silently shortened or tool rerun"
            )));
        }
        Ok(())
    }

    /// Notice line for a restricted (compression-only) request: the model
    /// sees it in the `<runtime>` block of that request.
    pub(crate) fn compression_request_notice(&self) -> &'static str {
        RESTRICTED_REQUEST_NOTICE
    }

    /// Active and superseded compression blocks: a pure state read for
    /// the remote projection, which never triggers a prediction.
    pub(crate) fn block_counts(&self) -> (usize, usize) {
        let active = self.state.blocks().iter().filter(|b| b.active).count();
        (active, self.state.blocks().len() - active)
    }

    /// The hard end boundary every compression range must respect: the
    /// first ref of the current (last) response group — the calling
    /// response itself, its sibling calls and their pending results are
    /// never compressible. `None` when no response group exists yet.
    /// Read-only and cheap: the `context_status` tool reads it inside
    /// the same lock as the report, never triggering a prediction.
    pub(crate) fn compress_end_limit(&self) -> Option<String> {
        self.state
            .view
            .response_groups
            .last()
            .and_then(|group| group.message_refs.first().cloned())
    }

    /// Whether the last sent request was a restricted compression-only
    /// request; the execution layer uses this derived fact, never a
    /// persisted mode flag.
    pub(crate) fn restricted(&self) -> bool {
        self.state
            .view
            .last_sent_request_manifest
            .as_ref()
            .is_some_and(|manifest| manifest.maintenance)
    }

    /// Validate and commit one batch of compression ranges in a single
    /// step: no pending state, no turn closing. Any validation failure
    /// leaves the state unchanged.
    pub(crate) fn compress_ranges(
        &mut self,
        ranges: &[super::transaction::RangeSpec],
    ) -> Result<Vec<super::transaction::CommittedRange>, ContextError> {
        let (candidate, committed) = super::transaction::apply_ranges(&self.state, ranges)?;
        self.persist_candidate(candidate)?;
        Ok(committed)
    }

    pub(crate) fn evaluate_budget(
        &self,
        local: u64,
        maintenance: bool,
    ) -> Result<super::request_budget::BudgetReport, ContextError> {
        let config = self
            .budget_config
            .clone()
            .unwrap_or(super::request_budget::BudgetConfig {
                context_window: 128000,
                max_input_tokens: 120000,
                max_output_tokens: 8000,
            });
        self.state
            .view
            .budget_state
            .evaluate(&config, local, maintenance)
            .map_err(ContextError::InvalidMessage)
    }

    pub(crate) fn preview_request(
        &mut self,
        wire: &serde_json::Value,
        protocol: crate::config::ApiProtocol,
        maintenance: bool,
        memory_sections: Option<&[(String, String)]>,
    ) -> Result<super::request_budget::RequestManifest, ContextError> {
        use super::request_budget::{Partition, RequestManifest};
        let input = if protocol == crate::config::ApiProtocol::Responses {
            serde_json::json!({"instructions":wire["instructions"],"tools":wire["tools"],"input":wire["input"]})
        } else {
            serde_json::json!({"system":wire["system"],"tools":wire["tools"],"messages":wire["messages"]})
        };
        let local =
            super::request_budget::input_estimate(&input).map_err(ContextError::InvalidMessage)?;
        let hash = super::query::digest(&input).map_err(ContextError::Serialization)?;
        let report = self.evaluate_budget(local, maintenance)?;
        let policy = self.agent_policy();
        let mut partitions = Vec::new();
        let serialized_len = |value: &serde_json::Value| {
            serde_json::to_vec(value)
                .map(|v| v.len())
                .map_err(|e| ContextError::Serialization(e.to_string()))
        };
        let core_bytes = serialized_len(&serde_json::json!(policy.core))?.saturating_sub(2);
        let capability_bytes =
            serialized_len(&serde_json::json!(policy.capability))?.saturating_sub(2);
        let tools_bytes = serialized_len(&wire["tools"])?;
        let mut buckets = std::collections::BTreeMap::<&str, usize>::new();
        let history = if protocol == crate::config::ApiProtocol::Responses {
            &wire["input"]
        } else {
            &wire["messages"]
        };
        let names = super::map::call_names(history);
        let mut raw = super::map::RawItems::default();
        if let Some(messages) = history.as_array() {
            for message in messages {
                // Attribute text block bytes separately so a snapshot sharing the
                // first user carrier is not charged to recent original records.
                // Program-attached data is recognized by its tag, not by role.
                if let Some(blocks) = message["content"].as_array() {
                    let role = message["role"].as_str().unwrap_or("");
                    for block in blocks {
                        let piece = super::map::classify_block(role, block, &names);
                        let bytes = serialized_len(block)?;
                        *buckets.entry(piece.bucket).or_default() += bytes;
                        raw.add(piece.class, &piece.name, bytes);
                    }
                } else {
                    let piece = super::map::classify_message(message, &names);
                    let bytes = serialized_len(message)?;
                    *buckets.entry(piece.bucket).or_default() += bytes;
                    raw.add(piece.class, &piece.name, bytes);
                }
            }
        }
        // Attribute the exact escaped substrings rendered into the memory
        // carrier; leave carrier/heading overhead in memory_snapshot.
        // The sections are the ones THIS request carries: the frozen
        // basis sections, or the candidate's own fresh render on the
        // freezing send — so the first send already buckets its rules
        // (§2.2).
        if let Some(sections) = memory_sections {
            let mut assigned = 0usize;
            let mut pieces = Vec::new();
            for (name, text) in sections {
                let bytes = serialized_len(&serde_json::json!(text))?.saturating_sub(2);
                assigned += bytes;
                pieces.push((name.as_str(), bytes));
            }
            if let Some(total) = buckets.get_mut("memory_snapshot")
                && *total >= assigned
            {
                raw.cut_memory_sections(assigned, &pieces);
                *total -= assigned;
                for (name, bytes) in pieces {
                    *buckets.entry(name).or_default() += bytes;
                }
            }
        }
        let mut cumulative = 0usize;
        let mut previous_tokens = 0;
        for (name, bytes) in [
            ("core_policy", core_bytes),
            ("capability", capability_bytes),
            ("tools", tools_bytes),
        ]
        .into_iter()
        .chain(
            [
                "memory_snapshot",
                "user_rules",
                "accepted_lessons",
                "global_wiki",
                "project_wiki",
                "global_index",
                "project_index",
                "history",
                "summaries",
                "recent_records",
                "tool_results",
                "tail",
            ]
            .into_iter()
            .map(|name| (name, buckets.get(name).copied().unwrap_or(0))),
        ) {
            cumulative += bytes;
            let total = super::budget::estimate_bytes(cumulative);
            partitions.push(Partition {
                name: name.into(),
                estimated_tokens: total - previous_tokens,
                bytes,
                reference: None,
            });
            previous_tokens = total;
        }
        let total_bytes = serialized_len(&input)?;
        let wrapper = total_bytes.checked_sub(cumulative).ok_or_else(|| {
            ContextError::InvalidMessage("request partition accounting overlaps".into())
        })?;
        partitions.push(Partition {
            name: "protocol_wrapping".into(),
            estimated_tokens: local - previous_tokens,
            bytes: wrapper,
            reference: None,
        });
        raw.add(crate::protocol::MapClassKey::Runtime, "协议封装", wrapper);
        raw.add(crate::protocol::MapClassKey::Policy, "核心规则", core_bytes);
        raw.add(
            crate::protocol::MapClassKey::Policy,
            "能力说明",
            capability_bytes,
        );
        let mut listed_tool_bytes = 0;
        for tool in wire["tools"].as_array().into_iter().flatten() {
            let bytes = serialized_len(tool)?;
            listed_tool_bytes += bytes;
            raw.add(
                crate::protocol::MapClassKey::Tools,
                tool["name"].as_str().unwrap_or("（无名工具）"),
                bytes,
            );
        }
        raw.add(
            crate::protocol::MapClassKey::Tools,
            "工具列表结构",
            tools_bytes - listed_tool_bytes,
        );
        let map_cache = super::map::MapCache {
            budget: report.clone(),
            classes: super::map::build_classes(&raw, &partitions, report.estimate),
            maintenance,
        };
        let mut input_items = Vec::new();
        let stable = if protocol == crate::config::ApiProtocol::Responses {
            &wire["instructions"]
        } else {
            &wire["system"]
        };
        for value in [&wire["tools"], stable]
            .into_iter()
            .chain(history.as_array().into_iter().flatten())
        {
            input_items.push((
                super::query::digest(value).map_err(ContextError::Serialization)?,
                super::budget::estimate(value)
                    .map_err(|e| ContextError::Serialization(e.to_string()))?,
            ));
        }
        let first_changed_position = self
            .state
            .view
            .last_sent_request_manifest
            .as_ref()
            .and_then(|old| {
                input_items
                    .iter()
                    .zip(&old.input_items)
                    .position(|(new, old)| new.0 != old.0)
                    .or_else(|| {
                        (input_items.len() != old.input_items.len())
                            .then_some(input_items.len().min(old.input_items.len()))
                    })
            });
        let estimated_reprocess_tokens = first_changed_position
            .map(|position| {
                input_items[position..]
                    .iter()
                    .map(|(_, tokens)| *tokens)
                    .sum()
            })
            .unwrap_or(0);
        let prepared = self.project_known_messages()?;
        self.known_visible_messages = prepared.records.len();
        let mut largest = Vec::new();
        let mut start = 0;
        while start < prepared.records.len() {
            let record = &prepared.records[start];
            let mut end = start + 1;
            if protocol != crate::config::ApiProtocol::Responses
                && record.role == super::ContextRole::Assistant
            {
                // Anthropic merges adjacent assistant records and requires all
                // their tool results in the following user carrier. Measure
                // that complete group, never an isolated call or result.
                while end < prepared.records.len()
                    && prepared.records[end].role == super::ContextRole::Assistant
                {
                    end += 1;
                }
                while end < prepared.records.len()
                    && prepared.records[end].role == super::ContextRole::Tool
                {
                    end += 1;
                }
            }
            let group = &prepared.records[start..end];
            let reference = record
                .metadata
                .get("block_id")
                .or_else(|| record.metadata.get("message_ref"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            let value = if protocol == crate::config::ApiProtocol::Responses {
                serde_json::to_value(
                    crate::model::wire::responses::responses_input_from_canonical(group)?,
                )
                .map_err(|e| ContextError::Serialization(e.to_string()))?
            } else {
                let (_, messages) = crate::model::wire::anthropic::anthropic_context(group)
                    .map_err(|e| ContextError::Serialization(e.to_string()))?;
                serde_json::json!(messages)
            };
            let bytes = serialized_len(&value)?;
            largest.push(Partition {
                name: if group.len() > 1 {
                    "projected_protocol_group"
                } else {
                    "projected_record"
                }
                .into(),
                estimated_tokens: super::budget::estimate_bytes(bytes),
                bytes,
                reference,
            });
            start = end;
        }
        largest.sort_by(|a, b| {
            b.estimated_tokens
                .cmp(&a.estimated_tokens)
                .then(a.reference.cmp(&b.reference))
        });
        largest.truncate(5);
        let manifest = RequestManifest {
            largest,
            input_items,
            first_changed_position,
            estimated_reprocess_tokens,
            request_id: uuid::Uuid::new_v4().to_string(),
            model: wire["model"].as_str().unwrap_or("unknown").into(),
            protocol: protocol.wire_name().into(),
            policy_version: policy.policy_version,
            capability_version: policy.capability_version,
            view_revision: self.state.view_revision,
            memory_snapshot_revision: self.state.view.memory_revision,
            partitions,
            total_estimate: local,
            budget: report,
            request_hash: hash,
            raw_usage: None,
            actual_input: None,
            cached_read: None,
            cached_created: None,
            maintenance,
            model_identity: self.state.view.model_identity.clone(),
        };
        if !maintenance || self.request_template.is_none() {
            self.request_template = Some((wire.clone(), protocol));
        }
        self.known_input_bound = Some(local);
        self.prediction_state = PredictionState::Ready;
        self.next_preview = Some(manifest.clone());
        self.map_cache = Some(map_cache);
        Ok(manifest)
    }

    fn invalidate_prediction(&mut self) {
        self.next_preview = None;
        self.known_input_bound = None;
        self.prediction_state = PredictionState::Dirty;
    }

    /// Only model/tools metadata is installed, with no user message or HTTP call.
    pub(crate) fn install_request_template(
        &mut self,
        wire: serde_json::Value,
        protocol: crate::config::ApiProtocol,
    ) {
        let changed = self
            .request_template
            .as_ref()
            .is_none_or(|(old, old_protocol)| {
                *old_protocol != protocol
                    || old["model"] != wire["model"]
                    || old["tools"] != wire["tools"]
                    || old["thinking"] != wire["thinking"]
            });
        if changed {
            self.request_template = Some((wire, protocol));
            self.invalidate_prediction();
        }
    }

    /// Preserve a preview failure as an explicit display state, without undoing
    /// a successfully opened or reconfigured model.
    pub(crate) fn fail_context_prediction(&mut self, error: ContextError) {
        self.next_preview = None;
        self.map_cache = None;
        self.known_input_bound = None;
        self.prediction_state = PredictionState::Failed(error);
    }

    pub(crate) fn retry_failed_prediction(&mut self) {
        if matches!(self.prediction_state, PredictionState::Failed(_)) {
            self.invalidate_prediction();
        }
    }

    /// A dirty state is measured once. Readers never refresh memory or clone history.
    pub(crate) fn ensure_context_prediction(&mut self) -> Result<(), ContextError> {
        if let PredictionState::Failed(error) = &self.prediction_state {
            return Err(error.clone());
        }
        if !matches!(self.prediction_state, PredictionState::Dirty) {
            return Ok(());
        }
        #[cfg(test)]
        {
            self.prediction_runs += 1;
        }
        let result = self.forecast_request();
        if let Err(error) = result {
            self.fail_context_prediction(error.clone());
            return Err(error);
        }
        Ok(())
    }

    fn project_known_messages(&self) -> Result<PreparedContext, ContextError> {
        #[cfg(test)]
        self.projection_runs
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        project_visible_messages(&self.state)
    }

    fn forecast_request(&mut self) -> Result<(), ContextError> {
        let waiting = self.pending_tool_results()? > 0;
        let prepared = self.project_known_messages()?;
        self.known_visible_messages = prepared.records.len();
        let Some((template, protocol)) = self.request_template.clone() else {
            self.map_cache = None;
            self.prediction_state = PredictionState::Unavailable;
            return Ok(());
        };
        if self.state.messages().is_empty() {
            self.map_cache = None;
            self.prediction_state = PredictionState::Unavailable;
            return Ok(());
        }
        let mut wire = template;
        let clock = self.request_clock();
        let policy = self.agent_policy().stable_text();
        // The forecast carries the same memory derivation the real send
        // uses: frozen bytes verbatim, the fresh render while unfrozen —
        // and the pending change notices of the ordinary shape, appended
        // after the tool results exactly where the adapters put them, so
        // the predicted wire shows what the next send would carry. A
        // deferred or suppressed tail simply contributes nothing.
        let memory_candidate =
            self.memory_request_candidate(true, super::memory_prefix::WikiDetail::SummaryOnly)?;
        let memory_prefix = memory_candidate.prefix_text.clone();
        let attribution = memory_candidate.attribution_sections.clone();
        let mut prepared = prepared;
        // While tool results are pending the projection must keep the
        // tool_use/tool_result pairing intact — a user-role notice
        // cannot legally sit between them, so the waiting prediction
        // carries no notice (a restricted waiting prediction never
        // carries one anyway: only ordinary shapes do). The next
        // ordinary request after the results arrive carries it.
        if !waiting {
            prepared
                .records
                .extend(memory_candidate.notices.iter().cloned());
        }
        // While the tools of a restricted step execute, their results will
        // ride the NEXT restricted request — the result budget must be
        // measured against that shape. Once every result is back the send
        // path always tries the ordinary request first, so the non-waiting
        // forecast is always the ordinary shape.
        let restricted = waiting && self.restricted();
        // The restricted shape carries only the maintenance tools, with the
        // same predicate the real restricted send uses.
        if restricted && let Some(tools) = wire["tools"].as_array_mut() {
            tools.retain(|tool| {
                tool["name"]
                    .as_str()
                    .is_some_and(super::request_budget::maintenance_tool)
            });
        }
        let mut messages = if protocol == crate::config::ApiProtocol::Responses {
            wire["instructions"] = serde_json::json!(policy);
            let mut input = crate::model::wire::responses::responses_input_with_clock(
                &prepared.records,
                &clock,
            )?;
            if let Some(snapshot) = memory_prefix.as_deref() {
                input.insert(
                    0,
                    serde_json::json!({"role":"developer", "content":snapshot}),
                );
            }
            input
        } else {
            wire["system"] = serde_json::json!([{"type":"text", "text":policy}]);
            // Same strip decision as the real send: `keep_enabled`
            // (`enabled` thinking) exempts the compression waterline AND
            // the restricted strip-all, while `foreign_cutoff` — the line
            // of the newest cross-upstream (non-Anthropic) model output —
            // is checked BEFORE that exemption inside `ThinkingStrip::
            // strips`, so it strips all thinking at or below it in every
            // mode, `enabled` included (crossing providers or relays can
            // make old signatures fail validation at some upstreams).
            // Only the Anthropic projection computes it: the responses
            // branch never scans this line.
            let strip = crate::model::wire::anthropic::ThinkingStrip {
                cutoff: self.state.view.thinking_cutoff,
                strip_all: restricted,
                keep_enabled: wire["thinking"]["type"].as_str() == Some("enabled"),
                foreign_cutoff: self.foreign_thinking_cutoff(),
            };
            let (historical_system, mut messages) = if waiting {
                crate::model::wire::anthropic::anthropic_pending_context_with_clock(
                    &prepared.records,
                    &clock,
                    &strip,
                )
            } else {
                crate::model::wire::anthropic::anthropic_context_with_clock(
                    &prepared.records,
                    &clock,
                    &strip,
                )
            }
            .map_err(|e| ContextError::Serialization(e.to_string()))?;
            crate::model::wire::anthropic::prepend_front(
                &mut messages,
                &historical_system,
                memory_prefix.as_deref(),
            )
            .map_err(ContextError::InvalidMessage)?;
            let mut tools = wire["tools"].as_array().cloned().unwrap_or_default();
            let mut system = wire["system"].as_array().cloned().unwrap_or_default();
            super::cache::anthropic_breakpoints(
                &mut tools,
                &mut system,
                &mut messages,
                &mut self.state.view.cache_anchors.clone(),
            )
            .map_err(ContextError::Serialization)?;
            wire["tools"] = serde_json::json!(tools);
            wire["system"] = serde_json::json!(system);
            messages
        };
        let history_key = if protocol == crate::config::ApiProtocol::Responses {
            "input"
        } else {
            "messages"
        };
        let stable_messages = messages.clone();
        let body = self.runtime_body(&clock)?;
        let mut bound = None;
        let mut budget: Option<super::request_budget::BudgetReport> = None;
        // Exactly two assemblies: placeholder measurement, then filled check.
        for _ in 0..2 {
            messages = stable_messages.clone();
            let slot = match budget.as_ref() {
                Some(report) => super::request_budget::BudgetSlot::Report(report),
                None => super::request_budget::BudgetSlot::Placeholder,
            };
            let tail = self.runtime_block(&body, slot, restricted)?;
            if protocol == crate::config::ApiProtocol::Responses {
                messages.push(serde_json::json!({"role":"developer", "content":tail}));
            } else {
                crate::model::wire::anthropic::append_runtime_tail(&mut messages, &tail)
                    .map_err(|e| ContextError::Serialization(e.to_string()))?;
            }
            wire[history_key] = serde_json::json!(messages);
            let input = if protocol == crate::config::ApiProtocol::Responses {
                serde_json::json!({"instructions":wire["instructions"],"tools":wire["tools"],"input":wire["input"]})
            } else {
                serde_json::json!({"system":wire["system"],"tools":wire["tools"],"messages":wire["messages"]})
            };
            let bytes = serde_json::to_vec(&input)
                .map_err(|error| ContextError::Serialization(error.to_string()))?
                .len();
            let measured = super::budget::estimate_bytes(bytes);
            if bound.is_some_and(|bound| bytes > bound) {
                return Err(ContextError::Serialization(
                    "fixed budget slot overflow".into(),
                ));
            }
            if bound.is_none() {
                bound = Some(bytes);
                budget = Some(self.evaluate_budget(measured, restricted)?);
            }
        }
        let local_bound =
            super::budget::estimate_bytes(bound.expect("two assemblies measured input"));
        #[cfg(test)]
        {
            self.test_prediction_wire = Some((wire.clone(), protocol));
        }
        if waiting {
            // The known payload is measurable but cannot be sent until all real
            // results arrive. No placeholder tool result is invented.
            self.next_preview = None;
            self.known_input_bound = Some(local_bound);
            self.prediction_state = PredictionState::WaitingForTools;
        } else {
            // The non-waiting forecast is always the ordinary request: the
            // send path tries it first no matter what the last request was.
            let mut manifest =
                self.preview_request(&wire, protocol, false, attribution.as_deref())?;
            manifest.request_id = format!("preview:{}", manifest.request_hash);
            self.next_preview = Some(manifest);
            self.known_input_bound = Some(local_bound);
        }
        Ok(())
    }

    pub(crate) fn record_usage(
        &mut self,
        usage: &crate::model::ModelUsage,
    ) -> Result<(), ContextError> {
        self.record_usage_observation(
            usage.raw_usage.clone(),
            usage.complete_input_tokens,
            usage.cached_tokens,
            usage.cache_write_tokens,
        )
    }

    pub(crate) fn record_http_error_usage(
        &mut self,
        body: &serde_json::Value,
        protocol: crate::config::ApiProtocol,
    ) -> Result<(), ContextError> {
        let Some(raw) = body.get("usage").or_else(|| {
            body.get("response")
                .and_then(|response| response.get("usage"))
        }) else {
            return Ok(());
        };
        let input = raw["input_tokens"].as_u64();
        let (complete, cached, created) = if protocol
            == crate::config::ApiProtocol::AnthropicMessages
        {
            let cached = raw["cache_read_input_tokens"].as_u64();
            let created = raw["cache_creation_input_tokens"].as_u64();
            let complete = input
                .zip(cached)
                .zip(created)
                .and_then(|((input, cached), created)| {
                    input.checked_add(cached)?.checked_add(created)
                });
            (complete, cached, created)
        } else {
            (
                input,
                raw["input_tokens_details"]["cached_tokens"].as_u64(),
                raw["input_tokens_details"]["cache_write_tokens"].as_u64(),
            )
        };
        self.record_usage_observation(Some(raw.clone()), complete, cached, created)
    }

    fn record_usage_observation(
        &mut self,
        raw_usage: Option<serde_json::Value>,
        complete_input: Option<u64>,
        cached: Option<u64>,
        created: Option<u64>,
    ) -> Result<(), ContextError> {
        let mut candidate = self.state.clone();
        apply_usage(&mut candidate, raw_usage, complete_input, cached, created);
        Ok(self.persist_candidate(candidate)?)
    }

    /// Records the request just prepared, before the first HTTP attempt, and
    /// the attempt itself in one save. Retries pass `None`.
    ///
    /// The first attempt of a request carries its memory candidate: the
    /// frozen prefix and the persistent notices commit ATOMICALLY with
    /// the request bookkeeping, in the same save — but only after the
    /// loaded hash proves nothing intervened since preparation. A
    /// fallback to a maintenance request discards the ordinary
    /// candidate wholesale (its notices simply never persist); the
    /// maintenance request commits its own candidate instead.
    pub(crate) fn record_generation_attempt(
        &mut self,
        sent: Option<super::request_budget::PreparedSend>,
    ) -> Result<(), ContextError> {
        let mut candidate = self.state.clone();
        if let Some(prepared) = sent {
            let memory = prepared.memory;
            if memory.source_wire.as_deref() != self.state.source_wire().as_deref() {
                return Err(ContextError::Persistence(
                    "RevisionConflict: context changed since the request was prepared; the memory candidate was not committed".into(),
                ));
            }
            if let Some(basis) = memory.freeze_basis {
                // The freeze watermark: the first message id the commit
                // itself assigns. Only notices at or after it ever fold,
                // which is exactly what a fork needs — inherited notices
                // predate the child's own freeze and never satisfy it.
                let since = memory.next_message_id;
                candidate.view.memory_prefix = match memory.prefix_text {
                    Some(text) => super::memory_prefix::MemoryPrefix::Frozen { text, basis, since },
                    None => super::memory_prefix::MemoryPrefix::FrozenEmpty { basis, since },
                };
                candidate.view.memory_revision = candidate
                    .view
                    .memory_revision
                    .checked_add(1)
                    .ok_or_else(|| {
                        ContextError::InvalidMessage("memory revision overflow".into())
                    })?;
            }
            if !memory.notices.is_empty() {
                let expected_first = memory.notices[0].id;
                candidate.append_canonical_records(&memory.notices)?;
                let committed_first = candidate
                    .messages()
                    .get(candidate.messages().len() - memory.notices.len())
                    .map(|message| message.id);
                if committed_first != Some(expected_first) {
                    return Err(ContextError::InvalidMessage(
                        "memory notice identities diverged at commit".into(),
                    ));
                }
            }
            let manifest = prepared.manifest;
            candidate
                .view
                .budget_state
                .prepare_send(&manifest.request_id);
            candidate.view.last_sent_request_manifest = Some(manifest);
        }
        if let Some(manifest) = candidate.view.last_sent_request_manifest.as_mut() {
            let request_id = uuid::Uuid::new_v4().to_string();
            candidate
                .view
                .budget_state
                .begin_attempt(&manifest.request_id, &request_id);
            manifest.request_id = request_id;
            manifest.raw_usage = None;
            manifest.actual_input = None;
            manifest.cached_read = None;
            manifest.cached_created = None;
            candidate
                .view
                .usage_records
                .push(super::request_budget::UsageRecord {
                    request_id: manifest.request_id.clone(),
                    model: manifest.model.clone(),
                    protocol: manifest.protocol.clone(),
                    method: super::budget::METHOD.into(),
                    local_estimate: manifest.total_estimate,
                    normalized_input: None,
                    raw_usage: None,
                });
        }
        self.persist_candidate(candidate)?;
        Ok(())
    }

    /// Structured status for clients; `context_status_line` formats it.
    pub(crate) fn context_status(&self) -> ContextStatusSummary {
        let manifest = self.next_preview.as_ref();
        let cache_read_ratio = self
            .state
            .view
            .last_sent_request_manifest
            .as_ref()
            .and_then(|m| m.cached_read.zip(m.actual_input))
            .filter(|(_, total)| *total > 0)
            .map(|(read, total)| read as f64 / total as f64);
        let current_identity = self.state.view.model_identity.as_deref();
        // While tool results are pending there is no fresh preview, but the
        // cached budget of the last predictable request is still the best
        // occupancy signal. Only WaitingForTools falls back: Dirty and Failed
        // states mean the cache no longer describes the next request.
        let fallback = (matches!(self.prediction_state, PredictionState::WaitingForTools)
            && manifest.is_none())
        .then(|| self.map_cache.as_ref().map(|cache| &cache.budget))
        .flatten();
        let budget = manifest.map(|m| &m.budget).or(fallback);
        ContextStatusSummary {
            occupancy: budget.map(|b| b.occupancy),
            zone: budget.map(|b| b.zone.clone()),
            cache_read_ratio,
            prediction_status: self.prediction_state.as_str().into(),
            prediction_error: match &self.prediction_state {
                PredictionState::Failed(error) => Some(error.to_string()),
                _ => None,
            },
            calibration_status: self
                .budget_config
                .as_ref()
                .map(|_| self.state.view.budget_state.calibration_status().into()),
            budget: budget.cloned(),
            limits: self.budget_config.as_ref().map(|config| ContextLimits {
                context_window: config.context_window,
                max_input_tokens: config.max_input_tokens,
                max_output_tokens: config.max_output_tokens,
            }),
            last_sent: self
                .state
                .view
                .last_sent_request_manifest
                .as_ref()
                .map(|sent| ContextLastSent {
                    model: sent.model.clone(),
                    actual_input: sent.actual_input,
                    cached_read: sent.cached_read,
                    cached_created: sent.cached_created,
                    same_config: super::request_budget::same_configuration(
                        sent.model_identity.as_deref(),
                        current_identity,
                    ),
                }),
        }
    }

    /// The next request's classes and items for the context map: from the last
    /// request that could be predicted, marked stale while tool results are
    /// pending. None when no request can be shown.
    pub(crate) fn context_map(&self) -> Option<crate::protocol::ContextMapView> {
        let stale = match self.prediction_state {
            PredictionState::Ready => false,
            PredictionState::WaitingForTools => true,
            _ => return None,
        };
        let cache = self.map_cache.as_ref()?;
        let last = self
            .state
            .view
            .last_sent_request_manifest
            .as_ref()
            .map(|manifest| crate::protocol::LastSent {
                model: manifest.model.clone(),
                actual_input: manifest.actual_input,
                cached_read: manifest.cached_read,
                cached_created: manifest.cached_created,
            });
        let attempts: Vec<u64> = self
            .state
            .view
            .usage_records
            .iter()
            .map(|record| record.local_estimate)
            .collect();
        Some(super::map::view(cache, stale, last, &attempts))
    }

    pub(crate) fn working_state(&self) -> &super::working_state::WorkingState {
        &self.state.working_state
    }

    /// Id of the first persisted message after message `before` (the first
    /// message at all if `None`).
    pub(crate) fn first_message_after(&self, before: Option<u64>) -> Option<u64> {
        self.state
            .messages()
            .iter()
            .map(|message| message.id.value())
            .find(|id| before.is_none_or(|before| *id > before))
    }

    /// Id of the newest persisted message, without cloning the state.
    pub(crate) fn last_message_id(&self) -> Option<u64> {
        self.state
            .messages()
            .last()
            .map(|message| message.id.value())
    }

    fn pending_tool_results(&self) -> Result<usize, ContextError> {
        self.state.validate_structure()?;
        Ok(super::message::tool_pair_index(self.state.messages())?
            .values()
            .filter(|(call, result)| call.is_some() && result.is_none())
            .count())
    }

    /// The domain report — typed facts, never a pre-serialized document.
    /// Every consumer (`context_status` tool, the `context/report` RPC,
    /// the TUI overlay) derives its document from this one value, so the
    /// historical key set and its explicit nulls are structurally
    /// impossible to drop.
    pub(crate) fn context_report(&mut self) -> Result<super::report::ContextReport, ContextError> {
        use super::report::{BlockCountPair, CountPair, ManifestView, ProtectedRecord};
        self.ensure_context_prediction()?;
        let status = self.status(self.known_visible_messages)?;
        let mut protected = super::policy::protection_reasons(&self.state)?
            .into_iter()
            .collect::<Vec<_>>();
        protected.sort_by_key(|(id, _)| id.value());
        let protected_records = protected
            .iter()
            .filter_map(|(id, reasons)| {
                self.state
                    .message_ref_for(id)
                    .map(|reference| ProtectedRecord {
                        reference,
                        protection_reasons: reasons.clone(),
                    })
            })
            .collect::<Vec<_>>();
        let next_preview = self.next_preview.as_ref();
        let pending_tool_results = self.pending_tool_results()?;
        let next_preview_status = self.prediction_state.as_str();
        let largest = next_preview
            .map(|manifest| {
                manifest
                    .largest
                    .iter()
                    .map(Into::into)
                    .collect::<Vec<super::report::ManifestPartition>>()
            })
            .unwrap_or_default();
        let last = self.state.view.last_sent_request_manifest.as_ref();
        let difference = last.and_then(|m| {
            m.actual_input
                .map(|actual| i128::from(actual) - i128::from(m.total_estimate))
        });
        let cache_ratio = last
            .and_then(|m| m.actual_input.zip(m.cached_read))
            .filter(|(total, _)| *total > 0)
            .map(|(total, read)| read as f64 / total as f64);
        let mut warnings = crate::context::clock::timestamp_warnings(self.state.messages());
        if let Some(service) = &self.memory_service
            && let Ok(current) = service.resident()
        {
            warnings.extend(
                current["warnings"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str().map(str::to_owned)),
            );
        }
        Ok(super::report::ContextReport {
            snapshot_revision: self.state.view_revision,
            last_sent: self
                .state
                .view
                .last_sent_request_manifest
                .as_ref()
                .map(ManifestView::from),
            next_preview: next_preview.map(ManifestView::from),
            calibration_status: self
                .budget_config
                .as_ref()
                .map(|_| self.state.view.budget_state.calibration_status().to_owned()),
            next_preview_status: next_preview_status.to_owned(),
            pending_tool_results: pending_tool_results as u64,
            message_counts: CountPair {
                raw: status.raw_messages as u64,
                visible: status.visible_messages as u64,
            },
            block_counts: BlockCountPair {
                active: status.active_blocks as u64,
                inactive: status.inactive_blocks as u64,
            },
            last_ref: status.last_message_ref.clone(),
            latest_real_user_ref: status.latest_user_ref.clone(),
            active_ranges: status.blocks.clone(),
            uncompressed_ranges: status.uncompressed_ranges.clone(),
            protected_records,
            largest,
            actual_minus_estimate: difference,
            cache_read_ratio: cache_ratio,
            partition_denominator: "sum_of_local_partition_estimates".into(),
            warning_occupancy: super::request_budget::WARNING_PERCENT as f64 / 100.0,
            compression_occupancy: super::request_budget::COMPRESSION_PERCENT as f64 / 100.0,
            before_delivery_intents: self.pending_delivery_intents()?,
            intent_reminders: Vec::new(),
            warnings,
            new_long_term_rules: self.state.view.new_memory_rules.clone(),
        })
    }

    pub(crate) fn mount_sources(
        &mut self,
        paths: crate::project::RuagentPaths,
        project: crate::project::ProjectIdentity,
    ) {
        self.source_project = Some((paths, project));
    }

    /// The workspace root plus an optional extra tail line (the isolated
    /// checkout notice, or the merge-guide pointer of a main-directory
    /// session). Tool descriptions and the system prompt never carry
    /// paths; the `<runtime>` tail is the one place they appear.
    pub(crate) fn set_workspace(&mut self, root: PathBuf, tail_note: Option<String>) {
        self.workspace_root = Some(root);
        self.workspace_tail_note = tail_note;
        self.invalidate_prediction();
    }

    pub(crate) fn mount_query(&mut self, query: Arc<super::query_service::QueryService>) {
        self.source_query = Some(query);
    }
    fn external_source(&self, reference: &str) -> Result<crate::memory::SourceText, String> {
        use super::identity::ObjectRef;
        if let Some(query) = &self.source_query {
            return query.source(reference, &self.state);
        }
        let text = match ObjectRef::parse(reference)? {
            ObjectRef::Message(_) => return self.state.source_text(reference),
            ObjectRef::SessionMessage {
                session_id,
                message_ref,
            } => {
                self.memory_source(reference).map_err(|e| e.to_string())?;
                let sessions = self
                    .path
                    .parent()
                    .and_then(|p| p.parent())
                    .ok_or("session scope unavailable")?;
                let state = super::journal::load_session(&sessions.join(session_id))
                    .map_err(|e| e.to_string())?
                    .state;
                state.source_text(&message_ref)?.text
            }
            ObjectRef::TaskDelivery(id) => {
                let (paths, project) = self
                    .source_project
                    .as_ref()
                    .ok_or("task source scope unavailable")?;
                let tasks = crate::worker::task::WorkTaskStore::read_only(paths, project.clone());
                let record = tasks
                    .load(&id)
                    .map_err(|e| e.to_string())?
                    .ok_or("UnknownRef: task source unavailable")?;
                serde_json::to_string(
                    &record
                        .last_result
                        .ok_or("UnknownRef: task has no delivery")?,
                )
                .map_err(|e| e.to_string())?
            }
            ObjectRef::TaskEvent { task_id, sequence } => {
                let (paths, project) = self
                    .source_project
                    .as_ref()
                    .ok_or("task source scope unavailable")?;
                let tasks = crate::worker::task::WorkTaskStore::read_only(paths, project.clone());
                let events = tasks.query_events(&task_id).map_err(|e| e.to_string())?;
                events
                    .get(sequence - 1)
                    .ok_or("UnknownRef: task event unavailable")?
                    .to_string()
            }
            ObjectRef::Memory { .. } | ObjectRef::MemoryWiki { .. } => {
                // Exact memory reads bypass the search projection's
                // filtering: archived entries, invalid entries and
                // digested notes still open by reference, resolved off
                // the current file bytes alone.
                let service = self
                    .memory_service
                    .as_ref()
                    .ok_or("memory scope unavailable")?;
                match service.precise_read(reference).map_err(|e| e.to_string())? {
                    crate::memory::PreciseRead::NotMemory | crate::memory::PreciseRead::Missing => {
                        return Err("UnknownRef: memory unavailable".into());
                    }
                    crate::memory::PreciseRead::Failed(error) => {
                        return Err(error.to_string());
                    }
                    crate::memory::PreciseRead::Fresh(object) => {
                        // Source verification stays pure — no
                        // annotation reads on this path either.
                        let record = super::query_service::memory_object_record(
                            &object,
                            reference.to_owned(),
                            None,
                        )?;
                        record
                            .parts
                            .iter()
                            .filter(|part| !part.unreadable)
                            .map(|part| part.text.as_str())
                            .collect()
                    }
                }
            }
            ObjectRef::ProjectTask { project_id, task } => {
                let (_, project) = self
                    .source_project
                    .as_ref()
                    .ok_or("task scope unavailable")?;
                if project.key != project_id {
                    return Err("ScopeDenied: project source outside session".into());
                }
                let local = match *task {
                    ObjectRef::TaskDelivery(id) => format!("t{id}/delivery"),
                    ObjectRef::TaskEvent { task_id, sequence } => {
                        format!("t{task_id}/events#{sequence}")
                    }
                    _ => return Err("invalid task reference".into()),
                };
                return self.external_source(&local);
            }
            ObjectRef::LegacyMemory(_) | ObjectRef::UserEdit(_) => {
                return Err("UnknownRef: old unpublished memory source is unavailable".into());
            }
        };
        Ok(crate::memory::SourceText {
            text,
            user_input: false,
        })
    }

    /// Mounts the memory service. Nothing is captured here: the prefix
    /// candidate is computed per request (§2), frozen only by the first
    /// actually-sent request's atomic commit, so reopening, human input
    /// and partial compression never re-render the prefix.
    pub(crate) fn mount_memory(
        &mut self,
        service: crate::memory::MemoryService,
    ) -> Result<(), ContextError> {
        self.memory_service = Some(service);
        self.invalidate_prediction();
        Ok(())
    }

    /// The memory parts of the next request candidate (§2.1/§2.2):
    /// the prefix text this request must carry — the frozen bytes, or a
    /// fresh render while unfrozen — plus the persistent change notices
    /// computed from the frozen basis, folded with the visible notices
    /// and write receipts, diffed against the current scan. Everything
    /// is preassigned its message identity so the wire already names
    /// the refs the atomic commit persists. Purely read-only: nothing
    /// here persists or mutates.
    pub(crate) fn memory_request_candidate(
        &self,
        notices_allowed: bool,
        detail: super::memory_prefix::WikiDetail,
    ) -> Result<super::memory_prefix::MemoryRequestCandidate, ContextError> {
        // The hash is captured in the same moment the caller's
        // projection was built (both run inside the one adapter lock):
        // a state that moved since can never ride out with the old
        // projection under a fresh hash.
        let source_wire = self.state.source_wire();
        let next_message_id = self.state.next_append_identity().0.value();
        let mut candidate = super::memory_prefix::MemoryRequestCandidate {
            source_wire,
            prefix_text: None,
            freeze_basis: None,
            notices: Vec::new(),
            attribution_sections: None,
            next_message_id,
        };
        let Some(service) = &self.memory_service else {
            return Ok(candidate);
        };
        let (resident, failed_refs) = service
            .scan_resident()
            .map_err(|error| ContextError::Persistence(error.to_string()))?;
        // The prefix: frozen bytes are reused verbatim; an unfrozen
        // session renders the candidate this request would freeze.
        match &self.state.view.memory_prefix {
            super::memory_prefix::MemoryPrefix::Unfrozen => {
                let basis = super::memory_prefix::capture_basis(&resident)
                    .map_err(ContextError::Persistence)?;
                candidate.prefix_text = super::memory_prefix::render_body(&basis.sections);
                candidate.attribution_sections = Some(basis.sections.clone());
                candidate.freeze_basis = Some(basis);
            }
            super::memory_prefix::MemoryPrefix::FrozenEmpty { .. } => {}
            super::memory_prefix::MemoryPrefix::Frozen { text, basis, .. } => {
                candidate.prefix_text = Some(text.clone());
                candidate.attribution_sections = Some(basis.sections.clone());
            }
        }
        // The notices: only a frozen prefix diffs — unfrozen captures
        // everything current, so there is nothing to notify about.
        // A restricted (maintenance) request NEVER carries new notices:
        // they wait for the next ordinary shape.
        let Some(basis) = self.state.view.memory_prefix.basis() else {
            return Ok(candidate);
        };
        if !notices_allowed {
            return Ok(candidate);
        }
        let notified = super::memory_prefix::fold_notified(
            &self.state,
            basis,
            self.state.view.memory_prefix.since().unwrap_or(0),
        );
        let current_rules: std::collections::BTreeMap<String, serde_json::Value> =
            resident["rules"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|rule| {
                    rule["ref"]
                        .as_str()
                        .map(|reference| (reference.to_owned(), rule.clone()))
                })
                .collect();
        let mut current_wikis: std::collections::BTreeMap<String, (Option<u32>, Option<String>)> =
            std::collections::BTreeMap::new();
        for wiki in resident["wikis"].as_array().into_iter().flatten() {
            if let Some(scope_name) = wiki["scope_name"].as_str() {
                current_wikis.insert(
                    scope_name.to_owned(),
                    (
                        wiki["version"].as_u64().map(|v| v as u32),
                        wiki["content_version"].as_str().map(str::to_owned),
                    ),
                );
            }
        }
        let failed: std::collections::BTreeSet<String> = failed_refs.into_iter().collect();
        let changes = super::memory_prefix::compute_changes(
            &notified,
            &current_rules,
            &current_wikis,
            &failed,
        );
        if changes.empty() {
            return Ok(candidate);
        }
        // The tail-shape guard (§2.2): the five supported shapes are
        // user-ending, tool-result-ending, assistant-ending, empty and
        // compressed histories. Anything else — a system record at the
        // tail, or a trailing server-tool continuation whose wire
        // contract forbids non-tool-result user text — defers: this
        // request carries no notice and nothing commits, so the change
        // rides the next ordinary-shape request.
        if !super::memory_prefix::safe_notice_tail(&self.state)
            || self.trailing_server_tool_continuation()
        {
            return Ok(candidate);
        }
        // The human-readable change details attach only now — past the
        // tail-shape guard — so a deferred or suppressed notice never
        // pays for the version reads. Each detail is bound to the exact
        // version number THIS scan produced: a concurrent publication
        // moving CURRENT in between can never pin the summary of one
        // version onto the number of another.
        let mut changes = changes;
        for (scope, version, _) in changes.wiki_updates.clone() {
            let known_content = notified.wikis.get(&scope).cloned().flatten();
            changes.wiki_details.push(wiki_update_detail(
                service,
                &scope,
                version,
                known_content.as_deref(),
                detail,
            ));
        }
        let (id, reference) = self.state.next_append_identity();
        candidate.notices.push(super::memory_prefix::notice_message(
            id, &reference, &changes,
        ));
        Ok(candidate)
    }

    /// Whether the trailing visible records are an in-flight server-tool
    /// continuation: a raw payload carrying `server_tool_use` items whose
    /// results have not arrived. The canonical layer has no type for
    /// these, so the check reads the raw payloads of the trailing
    /// assistant group — the same bytes the projection replays.
    fn trailing_server_tool_continuation(&self) -> bool {
        fn collect(value: &serde_json::Value, uses: &mut Vec<String>, results: &mut Vec<String>) {
            match value {
                serde_json::Value::Object(map) => {
                    if map.get("type").and_then(serde_json::Value::as_str)
                        == Some("server_tool_use")
                        && let Some(id) = map.get("id").and_then(serde_json::Value::as_str)
                    {
                        uses.push(id.to_owned());
                    }
                    if map
                        .get("type")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|kind| kind.ends_with("tool_result"))
                    {
                        for key in ["tool_use_id", "server_tool_use_id"] {
                            if let Some(id) = map.get(key).and_then(serde_json::Value::as_str) {
                                results.push(id.to_owned());
                            }
                        }
                    }
                    for value in map.values() {
                        collect(value, uses, results);
                    }
                }
                serde_json::Value::Array(items) => {
                    for item in items {
                        collect(item, uses, results);
                    }
                }
                _ => {}
            }
        }
        let messages = self.state.messages();
        // Scan backwards across trailing tool results to the last
        // assistant record; everything from there on is the open group.
        let mut start = messages.len();
        while start > 0 {
            let message = &messages[start - 1];
            if message.role == super::ContextRole::Assistant {
                start -= 1;
                break;
            }
            if message.role == super::ContextRole::Tool {
                start -= 1;
                continue;
            }
            break;
        }
        if start >= messages.len() || messages[start].role != super::ContextRole::Assistant {
            return false;
        }
        let mut uses = Vec::new();
        let mut results = Vec::new();
        for message in &messages[start..] {
            if let Some(raw) = &message.raw_payload {
                collect(raw, &mut uses, &mut results);
            }
        }
        uses.iter().any(|id| !results.contains(id))
    }
    pub(crate) fn memory_worker_rules(&self, backend: &str) -> Result<String, ContextError> {
        self.worker_rules_memory
            .as_ref()
            .or(self.memory_service.as_ref())
            .map(|s| s.worker_rules(backend))
            .transpose()
            .map(|text| text.unwrap_or_default())
            .map_err(|e| ContextError::Persistence(e.to_string()))
    }

    /// Rebinds the worker-rules source (§3.2): the dream session reads
    /// its workers' rules from the source project's memory. `None`
    /// restores the session's own memory service.
    pub(crate) fn mount_worker_rules_memory(
        &mut self,
        service: Option<crate::memory::MemoryService>,
    ) {
        self.worker_rules_memory = service;
    }
    pub(crate) fn created_memory_proposals(&self) -> &[serde_json::Value] {
        &self.state.view.created_memory_proposals
    }

    pub(crate) fn register_memory_proposal(&mut self, proposal: serde_json::Value) {
        if proposal.is_object()
            && !self
                .state
                .view
                .created_memory_proposals
                .iter()
                .any(|old| old["ref"] == proposal["ref"])
        {
            self.state.view.created_memory_proposals.push(proposal);
        }
    }

    pub(crate) fn new_memory_rules(&self) -> &[serde_json::Value] {
        &self.state.view.new_memory_rules
    }
    pub(crate) fn register_memory_rule(
        &mut self,
        registration: serde_json::Value,
    ) -> Result<(), ContextError> {
        let mut candidate = self.state.clone();
        candidate.view.new_memory_rules.push(registration);
        Ok(self.persist_candidate(candidate)?)
    }
    /// The prefix bytes the NEXT request carries: the frozen text —
    /// never re-rendered — or, while unfrozen, a fresh render of the
    /// current scan. Read-only; the freeze itself happens only in the
    /// atomic commit of the request that actually goes out.
    #[allow(dead_code)] // test inspection surface; the adapters read the candidate directly
    pub(crate) fn memory_prefix_text(&self) -> Result<Option<String>, ContextError> {
        Ok(self
            .memory_request_candidate(true, super::memory_prefix::WikiDetail::SummaryOnly)?
            .prefix_text)
    }

    /// Invalidates the cached prediction — memory writes use this so
    /// the next forecast re-reads the rules the write changed.
    pub(crate) fn invalidate_prediction_pub(&mut self) {
        self.invalidate_prediction();
    }

    pub(crate) fn memory_service(&self) -> Option<crate::memory::MemoryService> {
        self.memory_service.clone()
    }

    pub(crate) fn configure_workers(
        &mut self,
        workers: &crate::config::workers::WorkersConfig,
        history: &[crate::worker::task::WorkTaskRecord],
    ) {
        let mut capabilities = crate::prompt::Capabilities::configured(workers);
        // The dream role is session-bound, not worker-derived: the
        // wholesale replacement below must not wipe it.
        capabilities.dream = self.capabilities.dream;
        // History joins the configured set: a backend the session used
        // before is one its prompt may reference, regardless of today's
        // configuration.
        capabilities.backends.extend(
            history
                .iter()
                .filter_map(|task| task.backend().map(|state| state.backend())),
        );
        self.capabilities = capabilities;
        self.invalidate_prediction();
    }

    /// The dream role (§3.2): set once at bootstrap for a bound dream
    /// session, again inside the runner's rebind — the capabilities are
    /// part of the policy hash, so the prediction invalidates itself.
    pub(crate) fn set_dream_role(&mut self) {
        if !self.capabilities.dream {
            self.capabilities.dream = true;
            self.invalidate_prediction();
        }
    }

    pub(crate) fn set_session_lineage(&mut self, lineage: Vec<String>) {
        self.session_lineage = lineage;
    }

    /// Task ids of every work_agent/resume_work_agent call in this session's
    /// raw messages. Compression never removes raw messages, so summarized
    /// calls are included.
    fn called_task_ids(&self) -> std::collections::BTreeSet<String> {
        self.state
            .messages()
            .iter()
            .flat_map(|message| &message.blocks)
            .filter_map(|block| match block {
                super::CanonicalBlock::ToolUse { name, input, .. }
                    if name == "work_agent" || name == "resume_work_agent" =>
                {
                    input
                        .get("task_id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|id| !id.is_empty() && crate::protocol::is_valid_task_id(id))
                        .map(str::to_owned)
                }
                _ => None,
            })
            .collect()
    }

    /// `task_id` argument of the persisted work_agent/resume_work_agent call
    /// with this call id.
    pub(crate) fn tool_call_task_id(&self, call_id: &str) -> Option<String> {
        self.state
            .messages()
            .iter()
            .rev()
            .flat_map(|message| &message.blocks)
            .find_map(|block| match block {
                super::CanonicalBlock::ToolUse {
                    name,
                    call_id: id,
                    input,
                } if id == call_id && (name == "work_agent" || name == "resume_work_agent") => {
                    input
                        .get("task_id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned)
                }
                _ => None,
            })
    }

    /// What the session-task ownership rule needs, copied out under the
    /// context lock; the task files are read after the lock is released
    /// through the returned `TaskMembership`, which holds no lock or
    /// runtime reference.
    pub(crate) fn task_membership(
        &self,
        started: Vec<String>,
    ) -> crate::worker::membership::TaskMembership {
        crate::worker::membership::TaskMembership::new(
            self.source_project
                .as_ref()
                .map(|(paths, project)| (paths.clone(), project.clone())),
            self.called_task_ids(),
            started,
            self.session_lineage.clone(),
        )
    }

    pub(crate) fn agent_policy(&self) -> crate::prompt::PolicyBundle {
        crate::prompt::agent_bundle(&self.capabilities)
    }

    pub(crate) fn configure_model(
        &mut self,
        identity: String,
        budget: super::request_budget::BudgetConfig,
        usage_calibration: bool,
        estimate_percent: Option<u64>,
    ) {
        if self
            .state
            .apply_model_identity(identity, usage_calibration, estimate_percent)
        {
            self.invalidate_prediction();
            self.request_template = None;
        }
        self.budget_config = Some(budget);
    }

    /// Closes the current protocol turn at the final answer; nothing else
    /// happens — compression commits in the tool step itself.
    pub(crate) fn close_protocol_turn(&mut self) -> Result<(), ContextError> {
        let candidate = self.state.close_turn()?;
        self.persist_candidate(candidate)?;
        Ok(())
    }

    pub(crate) fn append_input_and_prepare(
        &mut self,
        messages: &[ContextMessage],
    ) -> Result<PreparedContext, ContextError> {
        let mut candidate = self.state.clone();
        candidate.append_canonical_records(messages)?;
        super::message::validate_no_orphan_tool_items(candidate.messages())?;
        let prepared = project_visible_messages(&candidate)?;
        super::message::validate_no_orphan_tool_items(&prepared.records)?;
        self.persist_candidate(candidate)?;
        Ok(prepared)
    }

    /// The model's output and the usage of the response that produced it,
    /// in one save.
    pub(crate) fn append_output(
        &mut self,
        messages: &[ContextMessage],
        usage: Option<&crate::model::ModelUsage>,
    ) -> Result<(), ContextError> {
        let mut candidate = self.state.clone();
        candidate.append_canonical_records(messages)?;
        candidate.set_last_input_tokens(usage.and_then(|usage| usage.complete_input_tokens));
        // The response to a restricted (compression-only) request was
        // generated under different tools; its thinking binds that
        // different prefix, so the waterline advances over it too.
        if candidate
            .view
            .last_sent_request_manifest
            .as_ref()
            .is_some_and(|manifest| manifest.maintenance)
            && !messages.is_empty()
        {
            // Ids are assigned inside the append; the input slice still
            // carries zeros, so read the state's own last record.
            candidate.view.thinking_cutoff = candidate.messages().last().map(|m| m.id);
        }
        if let Some(usage) = usage {
            apply_usage(
                &mut candidate,
                usage.raw_usage.clone(),
                usage.complete_input_tokens,
                usage.cached_tokens,
                usage.cache_write_tokens,
            );
        }
        self.persist_candidate(candidate)?;
        Ok(())
    }

    pub(crate) fn clear_and_persist(&mut self) -> Result<(), ContextError> {
        let candidate = self.state.cleared();
        self.persist_candidate_impl(candidate, true)?;
        Ok(())
    }

    pub(crate) fn memory_source(&self, reference: &str) -> Result<String, ContextError> {
        /// A message lookup failure is classified by what the reference
        /// actually is: a malformed message shape is invalid input, a
        /// well-formed reference to an absent message is UnknownRef —
        /// and neither echoes the reference itself, which reaches
        /// reports only through the caller's own slot diagnostics.
        fn lookup_error(reference: &str, foreign: bool) -> ContextError {
            if super::refs::MessageRef::parse(reference).is_err() {
                return ContextError::InvalidMessage(
                    "InvalidArguments: invalid message reference".into(),
                );
            }
            ContextError::InvalidMessage(
                if foreign {
                    "UnknownRef: message not found in the referenced session"
                } else {
                    "UnknownRef: message not found in the session"
                }
                .into(),
            )
        }
        if matches!(
            super::identity::ObjectRef::parse(reference).map_err(ContextError::InvalidMessage)?,
            super::identity::ObjectRef::Memory { .. }
        ) {
            self.external_source(reference)
                .map_err(ContextError::InvalidMessage)?;
            return Ok(reference.to_owned());
        }
        let session_directory = self
            .path
            .parent()
            .ok_or_else(|| ContextError::InvalidMessage("missing session directory".into()))?;
        if let Some((session, message)) =
            reference.strip_prefix('s').and_then(|r| r.split_once('/'))
        {
            let id = uuid::Uuid::parse_str(session)
                .map_err(|_| ContextError::InvalidMessage("invalid session UUID".into()))?;
            if id.to_string() != session {
                return Err(ContextError::InvalidMessage(
                    "session UUID must be canonical and complete".into(),
                ));
            }
            if session_directory.file_name().and_then(|name| name.to_str()) == Some(session) {
                self.state
                    .message_by_ref(message)
                    .map_err(|_| lookup_error(message, false))?;
            } else {
                let sessions = session_directory.parent().ok_or_else(|| {
                    ContextError::InvalidMessage("missing project sessions directory".into())
                })?;
                let dir = sessions.join(session);
                // The canonicalization targets the anchor file that
                // exists: a journal session no longer carries the legacy
                // json at all, so canonicalizing the legacy name would
                // fail every genuine reference into it.
                let anchor_name = if super::journal::canonical_journal_path(&dir).is_file() {
                    super::journal::JOURNAL_NAME
                } else {
                    super::journal::LEGACY_NAME
                };
                let candidate = dir.join(anchor_name);
                let canonical_root = sessions
                    .canonicalize()
                    .map_err(|e| ContextError::Persistence(e.to_string()))?;
                let canonical_source = candidate
                    .canonicalize()
                    .map_err(|e| ContextError::Persistence(e.to_string()))?;
                if !canonical_source.starts_with(&canonical_root)
                    || canonical_source.strip_prefix(&canonical_root).ok()
                        != Some(std::path::Path::new(session).join(anchor_name).as_path())
                {
                    return Err(ContextError::InvalidMessage(
                        "ScopeDenied: session source resolves outside its project identity".into(),
                    ));
                }
                let state = super::journal::load_session(&dir)?.state;
                state
                    .message_by_ref(message)
                    .map_err(|_| lookup_error(message, true))?;
            }
            Ok(reference.to_owned())
        } else {
            self.state
                .message_by_ref(reference)
                .map_err(|_| lookup_error(reference, false))?;
            let session = session_directory
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| ContextError::InvalidMessage("missing session identity".into()))?;
            uuid::Uuid::parse_str(session)
                .map_err(|_| ContextError::InvalidMessage("session directory lacks UUID".into()))?;
            Ok(format!("s{session}/{reference}"))
        }
    }

    pub(crate) fn pending_delivery_intents(&self) -> Result<Vec<serde_json::Value>, ContextError> {
        Ok(self.state.pending_delivery_intents())
    }

    /// Applies one working-state update. A no-op update never clones
    /// the whole state, never writes context.json and never advances
    /// the revision; a real change is one candidate clone plus one
    /// persist, the same atomic pattern every mutation uses.
    pub(crate) fn update_working_state(
        &mut self,
        update: super::working_state::WorkingStateUpdate,
    ) -> Result<super::working_state::UpdateReport, ContextError> {
        let (candidate, report) = self.state.update_working_state_with(update)?;
        if let Some(candidate) = candidate {
            self.persist_candidate(candidate)?;
        }
        Ok(report)
    }

    pub(crate) fn request_clock(&self) -> crate::context::clock::RequestClock {
        crate::context::clock::RequestClock::capture(self.clock.clone())
    }
    /// The runtime data body of one request. Call it once per request and
    /// pass the result to both `runtime_block` assemblies.
    pub(crate) fn runtime_body(
        &self,
        clock: &dyn crate::context::clock::Clock,
    ) -> Result<RuntimeBody, ContextError> {
        self.working_tail_at(clock).map(RuntimeBody)
    }
    /// The complete `<runtime>` block: body, then the budget line (only at or
    /// above 80% occupancy, or the placeholder), then the compression notice.
    pub(crate) fn runtime_block(
        &self,
        body: &RuntimeBody,
        budget: super::request_budget::BudgetSlot<'_>,
        compression_only: bool,
    ) -> Result<String, ContextError> {
        let mut block = format!("<runtime>\n{}", body.0);
        if let Some(line) =
            super::request_budget::budget_text(budget).map_err(ContextError::Serialization)?
        {
            block.push('\n');
            block.push_str(&line);
        }
        if compression_only {
            block.push('\n');
            block.push_str(self.compression_request_notice());
        }
        block.push_str("\n</runtime>");
        Ok(block)
    }
    fn working_tail_at(
        &self,
        clock: &dyn crate::context::clock::Clock,
    ) -> Result<String, ContextError> {
        let mut tail = crate::context::clock::current_line(clock);
        if let Some(root) = &self.workspace_root {
            tail.push_str(&format!("\nWorkspace: {}", root.display()));
        }
        if let Some(note) = &self.workspace_tail_note {
            tail.push('\n');
            tail.push_str(note);
        }
        let work = &self.state.working_state;
        let mut model = serde_json::Map::new();
        if !work.goal.is_empty() {
            model.insert("goal".into(), serde_json::json!(work.goal));
        }
        if !work.notes.is_empty() {
            model.insert("notes".into(), serde_json::json!(work.notes));
        }
        if !model.is_empty() {
            tail.push_str(&format!(
                "\n[Working State]\n{}",
                serde_json::Value::Object(model)
            ));
        }
        let todos = work
            .todos
            .iter()
            .filter(|todo| todo.status == super::working_state::TodoStatus::Open)
            .map(|todo| {
                let mut entry = serde_json::json!({"id": todo.id, "body": todo.body});
                if todo.before_delivery {
                    entry["before_delivery"] = serde_json::json!(true);
                }
                entry
            })
            .collect::<Vec<_>>();
        if !todos.is_empty() {
            tail.push_str(&format!("\n[Session Todos]\n{}", serde_json::json!(todos)));
        }
        // Memory changes no longer ride the ephemeral tail (§2.2):
        // they are persistent notices committed with the request. Only
        // the memory FILE errors stay here, one line, without the
        // machine-absolute paths the scan reports.
        if let Some(service) = &self.memory_service {
            let current = service
                .resident()
                .map_err(|e| ContextError::Persistence(e.to_string()))?;
            let warnings: Vec<String> = current["warnings"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|warning| warning.as_str())
                .map(|warning| {
                    // "<absolute path>: <error>" → "<file name>: <error>";
                    // the embedded error payload collapses to one line —
                    // the diagnostic is exactly one line inside the
                    // runtime block, with no machine-absolute path.
                    let stripped = match warning.split_once(": ") {
                        Some((path, rest)) => {
                            let file = std::path::Path::new(path)
                                .file_name()
                                .and_then(|name| name.to_str())
                                .unwrap_or(path);
                            format!("{file}: {rest}")
                        }
                        None => warning.to_owned(),
                    };
                    stripped
                        .chars()
                        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
                        .collect()
                })
                .collect();
            if !warnings.is_empty() {
                tail.push_str(&format!("\n[Memory File Errors] {}", warnings.join("; ")));
            }
        }
        let warnings = crate::context::clock::timestamp_warnings(self.state.messages());
        if !warnings.is_empty() {
            tail.push_str(&format!(
                "\n[History Timestamp Warnings]\n{}",
                serde_json::json!(warnings)
            ));
        }
        Ok(tail)
    }

    fn status(&self, visible_messages: usize) -> Result<ContextStatus, ContextError> {
        self.state.validate_structure()?;

        let messages = self.state.messages();
        let raw_messages = self.state.messages().len();
        let mut blocks = Vec::new();
        let mut active_message_ids = HashSet::new();

        for block in self.state.blocks() {
            if !block.active {
                continue;
            }
            let start_ref = block
                .message_ids
                .first()
                .and_then(|id| self.state.message_ref_for(id))
                .ok_or_else(|| {
                    ContextError::InvalidMessage(format!(
                        "compression block `{}` is missing a start ref",
                        block.id
                    ))
                })?;
            let end_ref = block
                .message_ids
                .last()
                .and_then(|id| self.state.message_ref_for(id))
                .ok_or_else(|| {
                    ContextError::InvalidMessage(format!(
                        "compression block `{}` is missing an end ref",
                        block.id
                    ))
                })?;
            let covered_message_count = block.message_ids.len();

            for messgae_id in &block.message_ids {
                active_message_ids.insert(*messgae_id);
            }

            blocks.push(ContextBlockStatus {
                block_id: block.id.clone(),
                active: block.active,
                start_ref,
                end_ref,
                covered_message_count,
                topic: block.topic.clone(),
            });
        }
        let active_blocks = blocks.len();
        let mut uncompressed_ranges = Vec::new();
        let mut range_start = None;
        let mut range_end = None;
        let mut range_count = 0;

        for message in messages {
            if active_message_ids.contains(&message.id) {
                if let (Some(start_id), Some(end_id)) = (range_start, range_end) {
                    let start_ref = self.state.message_ref_for(&start_id).ok_or_else(|| {
                        ContextError::InvalidMessage(format!(
                            "message {:?} is missing a stable ref",
                            start_id
                        ))
                    })?;
                    let end_ref = self.state.message_ref_for(&end_id).ok_or_else(|| {
                        ContextError::InvalidMessage(format!(
                            "message {:?} is missing a stable ref",
                            end_id
                        ))
                    })?;
                    uncompressed_ranges.push(ContextMessageRange {
                        start_ref,
                        end_ref,
                        message_count: range_count,
                    });
                }
                range_start = None;
                range_end = None;
                range_count = 0;
                continue;
            }
            if range_start.is_none() {
                range_start = Some(message.id)
            }
            range_end = Some(message.id);
            range_count += 1;
        }
        if let (Some(start_id), Some(end_id)) = (range_start, range_end) {
            let start_ref = self.state.message_ref_for(&start_id).ok_or_else(|| {
                ContextError::InvalidMessage(format!(
                    "message {:?} is missing a stable ref",
                    start_id
                ))
            })?;

            let end_ref = self.state.message_ref_for(&end_id).ok_or_else(|| {
                ContextError::InvalidMessage(format!(
                    "message {:?} is missing a stable ref",
                    end_id
                ))
            })?;

            uncompressed_ranges.push(ContextMessageRange {
                start_ref,
                end_ref,
                message_count: range_count,
            });
        }
        let inactive_blocks = self.state.blocks().len() - active_blocks;
        let last_message_ref = messages
            .last()
            .and_then(|message| self.state.message_ref_for(&message.id));
        let latest_user_ref = messages
            .iter()
            .rev()
            .find(|message| {
                message.origin == super::Origin::UserInput
                    || (message.origin == super::Origin::Legacy
                        && message.role == super::ContextRole::User)
            })
            .and_then(|message| self.state.message_ref_for(&message.id));

        Ok(ContextStatus {
            raw_messages,
            visible_messages,
            active_blocks,
            inactive_blocks,
            last_message_ref,
            latest_user_ref,
            blocks,
            uncompressed_ranges,
        })
    }
    /// Repair of an interrupted trailing tool batch on open (R6): every
    /// still-unanswered call of the last contiguous tool-use batch gets an
    /// `Interrupted` tool result, appended in one persist. Anything else —
    /// an unanswered call outside the trailing batch, non-tool blocks after
    /// it, or compression coverage over it — is not
    /// safe to repair: the open fails closed with an error. Returns the
    /// repaired call ids, or `None` when there is nothing unanswered.
    pub(crate) fn repair_unanswered_calls(
        &mut self,
        cause: crate::stop_gate::ExitCause,
        tasks: &crate::worker::task::WorkTaskStore,
    ) -> Result<Vec<String>, ContextError> {
        use super::CanonicalBlock;
        let unanswered = collect_unanswered_tool_calls(self.state.messages());
        if unanswered.is_empty() {
            return Ok(Vec::new());
        }
        let messages = self.state.messages();
        let has_tool_use = |message: &ContextMessage| {
            message
                .blocks
                .iter()
                .any(|block| matches!(block, CanonicalBlock::ToolUse { .. }))
        };
        // The trailing batch: the last contiguous run of messages that
        // contain a tool_use block. Results of the calls that did finish
        // may already follow it, so the run is found backwards from the
        // last tool use, not from the end of the history.
        let batch_end = messages
            .iter()
            .rposition(has_tool_use)
            .expect("unanswered calls exist so a tool use does");
        let batch_start = messages[..batch_end]
            .iter()
            .rposition(|message| !has_tool_use(message))
            .map_or(0, |index| index + 1);
        let fail = |detail: &str| {
            ContextError::InvalidMessage(format!(
                "interrupted tool batch is not safe to repair: {detail}"
            ))
        };
        // Every unanswered call must live in the trailing batch.
        let batch_calls: std::collections::BTreeSet<&str> = messages[batch_start..=batch_end]
            .iter()
            .flat_map(|message| &message.blocks)
            .filter_map(|block| match block {
                CanonicalBlock::ToolUse { call_id, .. } => Some(call_id.as_str()),
                _ => None,
            })
            .collect();
        if unanswered
            .iter()
            .any(|id| !batch_calls.contains(id.as_str()))
        {
            return Err(fail(
                "an unanswered tool call exists outside the trailing batch",
            ));
        }
        // After the batch only tool results may exist; anything else was
        // written by a later, coherent step and makes the state ambiguous.
        for message in &messages[batch_end + 1..] {
            for block in &message.blocks {
                if !matches!(block, CanonicalBlock::ToolResult { .. }) {
                    return Err(fail("non-tool-result blocks follow the interrupted batch"));
                }
            }
        }
        // A compression block covering the batch makes the calls invisible
        // to providers already; answering them now would change coverage.
        let covered: std::collections::HashSet<crate::context::MessageId> = self
            .state
            .blocks()
            .iter()
            .filter(|block| block.active)
            .flat_map(|block| block.message_ids.iter().copied())
            .collect();
        if messages[batch_start..=batch_end]
            .iter()
            .any(|message| covered.contains(&message.id))
        {
            return Err(fail("compression coverage includes the interrupted batch"));
        }
        // The tool name each unanswered call belongs to, from the same
        // batch blocks.
        let name_of = |call_id: &str| -> String {
            messages[batch_start..=batch_end]
                .iter()
                .flat_map(|message| &message.blocks)
                .find_map(|block| match block {
                    CanonicalBlock::ToolUse {
                        name, call_id: id, ..
                    } if id == call_id => Some(name.clone()),
                    _ => None,
                })
                .unwrap_or_default()
        };
        let results = unanswered
            .iter()
            .map(|call_id| -> Result<ContextMessage, ContextError> {
                let name = name_of(call_id);
                let task_id = self.tool_call_task_id(call_id);
                let task_label = task_id.as_deref().unwrap_or("unknown").to_owned();
                // Per-class remote status and message (R6): the text
                // never claims the call did not run — `executed` stays
                // `unknown`, what is known is that no result was
                // persisted and nothing is replayed.
                let (remote_status, message) = if name == "work_agent"
                    || name == "resume_work_agent"
                {
                    use crate::worker::task::WorkTaskStatus as S;
                    let record = task_id
                        .as_deref()
                        .and_then(|id| tasks.load(id).ok().flatten());
                    // A saved result points at read_delivery regardless
                    // of how the task ended.
                    if record.as_ref().is_some_and(|r| r.last_result.is_some()) {
                        (
                            "terminal_result_saved".to_owned(),
                            format!(
                                "the worker task {task_label} already saved a result — read it with read_delivery"
                            ),
                        )
                    } else {
                        // `Interrupted` in the record alone is NOT proof
                        // the processes stopped — finish() sets it on a
                        // backend cancel. Only confirm_stopped's verdict
                        // (cleanup flags, dead process groups, a later
                        // reboot) counts.
                        let confirmed = record.as_ref().and_then(|record| {
                            let terminal = matches!(
                                record.status,
                                S::Completed | S::Failed | S::NeedsReview | S::Abandoned
                            );
                            if terminal {
                                return Some(true);
                            }
                            let claimed_at = std::time::UNIX_EPOCH
                                + std::time::Duration::from_millis(record.updated_at_ms);
                            task_id
                                .as_deref()
                                .and_then(|id| {
                                    crate::worker::stop::confirm_stopped(tasks, id, claimed_at)
                                        .ok()
                                })
                                .map(|evidence| {
                                    matches!(
                                        evidence,
                                        crate::worker::stop::StopEvidence::Confirmed(_)
                                    )
                                })
                        });
                        match confirmed {
                            Some(true) => (
                                "confirmed_stopped".to_owned(),
                                format!(
                                    "worker {task_label} is confirmed stopped; how far it ran is unknown — changes may already be in the workspace; do not replay automatically"
                                ),
                            ),
                            _ => (
                                "unconfirmed_exit".to_owned(),
                                format!(
                                    "worker exit for {task_label} could not be confirmed; run /worker recover before relying on it"
                                ),
                            ),
                        }
                    }
                } else {
                    // Read-only by name whitelist — these tools never
                    // change state, so the repair text may say so. Tools
                    // with persistent side effects, and any tool name
                    // that cannot be classified, must not be assumed
                    // read-only: unknown tools fail the repair closed.
                    const READ_ONLY: &[&str] = &[
                        "file_read",
                        "list_files",
                        "search_files",
                        "context_status",
                        "context_outline",
                        "search_context",
                        "read_context",
                        "read_delivery",
                    ];
                    const PERSISTENT: &[&str] = &[
                        "memory_write",
                        "publish_wiki",
                        "working_state_update",
                        "compress_context",
                        "file_edit",
                        "file_write",
                    ];
                    if READ_ONLY.contains(&name.as_str()) {
                        (
                            "not_executed_no_state".to_owned(),
                            "a read-only call changed nothing; re-query if the result is still needed"
                                .to_owned(),
                        )
                    } else if PERSISTENT.contains(&name.as_str()) {
                        (
                            "maybe_committed".to_owned(),
                            "a persistent call may or may not have committed; verify before redoing it"
                                .to_owned(),
                        )
                    } else {
                        return Err(fail(&format!(
                            "unanswered call {call_id} uses tool `{name}` that cannot be classified as read-only, worker or persistent"
                        )));
                    }
                };
                Ok(ContextMessage {
                    origin: super::Origin::ToolOutput,
                    id: crate::context::MessageId::new(0),
                    role: super::ContextRole::Tool,
                    blocks: vec![CanonicalBlock::ToolResult {
                        call_id: call_id.clone(),
                        content: serde_json::json!({
                            "error": "Interrupted",
                            "cause": cause.as_str(),
                            "executed": "unknown",
                            "remote_status": remote_status,
                            "message": message,
                        }),
                        is_error: Some(true),
                    }],
                    provenance: None,
                    raw_payload: None,
                    metadata: Default::default(),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.append_and_persist(&results)?;
        Ok(unanswered)
    }
}

/// Builds the display-ready change detail of one wiki publication for
/// its persistent notice: the notified version's own summary plus —
/// `Full` detail only, and only when the model provably knows some
/// earlier content version — the page-level diff against the nearest
/// ancestor carrying exactly that content.
///
/// The ancestry walk is deliberately cheap and forgiving: at most
/// eight `publish.toml` reads along the base chain (never page
/// bodies), and only the one matched ancestor is fully decoded —
/// through the uncached loader, so the lookback never evicts the hot
/// CURRENT cache slot. A missing, corrupt or skipped ancestry is not
/// an error: `pages` simply stays `None` and the notice renders the
/// summary alone, never a guessed "everything is new" list. Only the
/// NOTIFIED version's own unreadability reports an `error`, and even
/// that rides inside the notice instead of blocking the request — the
/// same tolerance `scan_resident` shows a broken wiki.
fn wiki_update_detail(
    service: &crate::memory::MemoryService,
    scope_name: &str,
    version: u32,
    known_content: Option<&str>,
    detail: super::memory_prefix::WikiDetail,
) -> super::memory_prefix::WikiUpdateDetail {
    use super::memory_prefix::{
        ERROR_CHAR_CAP, SECRET_MASKED_ERROR, SECRET_MASKED_SUMMARY, SUMMARY_CHAR_CAP,
        sanitize_notice_text,
    };
    let mut result = super::memory_prefix::WikiUpdateDetail {
        scope: scope_name.to_owned(),
        version,
        summary: String::new(),
        pages: None,
        error: None,
    };
    let (scope, project_id) = if scope_name == "global" {
        (crate::memory::Scope::Global, None)
    } else if let Some(id) = scope_name.strip_prefix("project:") {
        (crate::memory::Scope::Project, Some(id))
    } else {
        result.error = Some(format!("unknown wiki scope {scope_name}"));
        return result;
    };
    // The version read is bound to THIS scan's version number — never
    // re-resolved through CURRENT — so a concurrent publication cannot
    // pin one version's summary onto another's number.
    let current = match service.read_wiki_version(scope, project_id, version) {
        Ok(Some(version)) => version,
        Ok(None) => {
            result.error = Some(format!("version v{version:04} no longer exists on disk"));
            return result;
        }
        Err(error) => {
            // First line only, length-capped, secret-checked: the
            // notice broadcasts this text into every session.
            let first = error.message.lines().next().unwrap_or("").to_owned();
            result.error = Some(sanitize_notice_text(
                &first,
                ERROR_CHAR_CAP,
                SECRET_MASKED_ERROR,
            ));
            return result;
        }
    };
    result.summary = sanitize_notice_text(
        &current.publish.summary,
        SUMMARY_CHAR_CAP,
        SECRET_MASKED_SUMMARY,
    );
    let Some(known_content) = known_content else {
        return result;
    };
    if detail != super::memory_prefix::WikiDetail::Full {
        return result;
    }
    // The model knows a specific content version: walk the base chain
    // looking for the nearest ancestor whose content IS that version.
    // Each step is one publish.toml read; a broken link (missing or
    // unreadable ancestor metadata) ends the walk without error — the
    // detail just carries no page list. The cursor must strictly
    // decrease at every step: a self-referencing or forward-pointing
    // base is corruption, not a cycle to follow forever.
    let mut base = current.publish.base;
    let mut cursor = version;
    let mut steps = 0;
    let mut matched = None;
    while let Some(ancestor) = base {
        if steps >= 8 {
            break;
        }
        if ancestor >= cursor {
            // A non-decreasing chain (self-reference, forward jump or
            // a cycle through orphans): stop here and degrade rather
            // than walk unboundedly or trust a corrupt chain.
            break;
        }
        steps += 1;
        let meta = match service.read_publish_meta(scope, project_id, ancestor) {
            Ok(Some(meta)) => meta,
            Ok(None) | Err(_) => break,
        };
        if meta.content_version.as_deref() == Some(known_content) {
            matched = Some(ancestor);
            break;
        }
        cursor = ancestor;
        base = meta.base;
    }
    let Some(ancestor) = matched else {
        return result;
    };
    // Exactly one ancestor is fully decoded, off the cache: the page
    // diff is the only consumer of these bodies, and the hot CURRENT
    // slot must survive the lookback.
    let before = match service.load_wiki_version_uncached(scope, project_id, ancestor) {
        Ok(Some(version)) => version,
        Ok(None) | Err(_) => return result,
    };
    // Integrity before diffing: the diff is only truthful when BOTH
    // sides are what they claim to be — the notified version's pages
    // must recompute to its declared content version, and the
    // ancestor's pages must recompute to the exact content the model
    // knows. A deleted or rewritten page file makes either side lie,
    // and a diff against lying bytes would misreport deletions and
    // additions alike — degrade to the summary instead.
    let current_intact = current.actual_content_version == current.publish.content_version;
    let ancestor_is_known = before.actual_content_version.as_deref() == Some(known_content);
    if !current_intact || !ancestor_is_known {
        return result;
    }
    result.pages = Some(super::memory_prefix::cap_page_changes(
        super::memory_prefix::diff_pages(&before.pages, &current.pages),
    ));
    result
}

/// Usage of the response to the last sent request, on `candidate`. Only the
/// typed usage fields are kept (`crate::model::typed_usage`).
fn apply_usage(
    candidate: &mut ContextState,
    raw_usage: Option<serde_json::Value>,
    complete_input: Option<u64>,
    cached: Option<u64>,
    created: Option<u64>,
) {
    let raw_usage = raw_usage.map(|raw| crate::model::typed_usage(&raw));
    if let Some(manifest) = candidate.view.last_sent_request_manifest.as_mut() {
        if let Some(actual) = complete_input {
            candidate.view.budget_state.observe(
                &manifest.request_id,
                manifest.total_estimate,
                manifest.budget.estimate,
                actual,
            );
        }
        manifest.raw_usage = raw_usage.clone().or_else(|| manifest.raw_usage.clone());
        manifest.actual_input = complete_input.or(manifest.actual_input);
        manifest.cached_read = cached;
        manifest.cached_created = created;
        if let Some(record) = candidate
            .view
            .usage_records
            .last_mut()
            .filter(|record| record.request_id == manifest.request_id)
        {
            record.raw_usage = raw_usage.or_else(|| record.raw_usage.clone());
            record.normalized_input = complete_input.or(record.normalized_input);
        }
    }
}

/// Tool call ids without a result anywhere later in the message list.
/// The assistant message is persisted before its calls run, so a crash
/// between the calls' record and their results leaves these unanswered.
fn collect_unanswered_tool_calls(messages: &[ContextMessage]) -> Vec<String> {
    let mut called = Vec::new();
    let mut answered = HashSet::new();
    for message in messages {
        for block in &message.blocks {
            match block {
                super::CanonicalBlock::ToolUse { call_id, .. } => called.push(call_id.clone()),
                super::CanonicalBlock::ToolResult { call_id, .. } => {
                    answered.insert(call_id.clone());
                }
                _ => {}
            }
        }
    }
    called
        .into_iter()
        .filter(|call_id| !answered.contains(call_id))
        .collect()
}

fn unanswered_tool_calls(messages: &[ContextMessage]) -> usize {
    let Some(position) = messages.iter().rposition(|message| {
        message
            .blocks
            .iter()
            .any(|block| matches!(block, super::CanonicalBlock::ToolUse { .. }))
    }) else {
        return 0;
    };
    let answered = messages[position + 1..]
        .iter()
        .flat_map(|message| &message.blocks)
        .filter_map(|block| match block {
            super::CanonicalBlock::ToolResult { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect::<HashSet<_>>();
    messages[position]
        .blocks
        .iter()
        .filter(|block| {
            matches!(block, super::CanonicalBlock::ToolUse { call_id, .. }
                if !answered.contains(call_id.as_str()))
        })
        .count()
}

fn result_share(available: u64, unanswered: usize) -> u64 {
    available / u64::try_from(unanswered.max(1)).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn work_call(call_id: &str, task_id: &str) -> super::super::ContextMessage {
        use super::super::{CanonicalBlock, ContextMessage, ContextRole, MessageId, Origin};
        ContextMessage {
            origin: Origin::ModelOutput,
            id: MessageId::new(0),
            role: ContextRole::Assistant,
            blocks: vec![CanonicalBlock::ToolUse {
                name: "work_agent".into(),
                call_id: call_id.into(),
                input: serde_json::json!({"task_id": task_id, "prompt": "p"}),
            }],
            provenance: None,
            raw_payload: None,
            metadata: Default::default(),
        }
    }

    #[test]
    fn tool_call_task_id_trims_surrounding_whitespace() {
        let mut rt = runtime();
        rt.state
            .append_canonical_records(&[
                work_call("call-padded", "  r1  "),
                work_call("call-plain", "r2"),
            ])
            .expect("canonical records append");
        assert_eq!(
            rt.tool_call_task_id("call-padded").as_deref(),
            Some("r1"),
            "the derivation trims exactly like the server's payload read"
        );
        assert_eq!(rt.tool_call_task_id("call-plain").as_deref(), Some("r2"));
        assert!(
            rt.tool_call_task_id("call-missing").is_none(),
            "no call with this id"
        );
    }

    fn runtime() -> ContextRuntime {
        // The anchor file must live in a directory of its own: the
        // journal is a per-directory store and sharing /tmp with other
        // tests would share one journal.
        let dir = std::env::temp_dir().join(format!(
            "ruagent-context-status-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        ContextRuntime::open(&dir.join("context.json")).expect("fresh runtime opens")
    }

    fn budget_config() -> super::super::request_budget::BudgetConfig {
        super::super::request_budget::BudgetConfig {
            context_window: 262144,
            max_input_tokens: 128000,
            max_output_tokens: 128000,
        }
    }

    fn configure(runtime: &mut ContextRuntime, identity: &str) {
        runtime.configure_model(identity.into(), budget_config(), true, None);
    }

    fn manifest(identity: Option<&str>) -> super::super::request_budget::RequestManifest {
        use super::super::budget::METHOD;
        use super::super::request_budget::{BudgetReport, RequestManifest};
        RequestManifest {
            request_id: "r1".into(),
            model: "local/first".into(),
            protocol: crate::config::ApiProtocol::Responses.wire_name().into(),
            policy_version: "p".into(),
            capability_version: "c".into(),
            view_revision: 0,
            memory_snapshot_revision: 0,
            partitions: Vec::new(),
            total_estimate: 100,
            budget: BudgetReport {
                method: METHOD.into(),
                local_estimate: 100,
                calibrated: false,
                calibration_note: String::new(),
                calibration_status: None,
                estimate: 100,
                capacity: 128000,
                safety_margin: 1024,
                tool_reserve: 1024,
                occupancy: 0.01,
                zone: "normal".into(),
                remaining: 1,
                allowed: true,
            },
            request_hash: "h".into(),
            raw_usage: None,
            actual_input: Some(1000),
            cached_read: Some(600),
            cached_created: Some(100),
            maintenance: false,
            input_items: Vec::new(),
            first_changed_position: None,
            estimated_reprocess_tokens: 0,
            largest: Vec::new(),
            model_identity: identity.map(str::to_owned),
        }
    }

    #[test]
    fn status_reports_limits_and_same_config_last_sent() {
        let mut rt = runtime();
        configure(&mut rt, "cfg-a");
        let status = rt.context_status();
        let limits = status.limits.expect("configured model exposes limits");
        assert_eq!(limits.context_window, 262144);
        assert_eq!(limits.max_input_tokens, 128000);
        assert_eq!(limits.max_output_tokens, 128000);
        assert!(status.last_sent.is_none(), "no request sent yet");

        rt.state.view.last_sent_request_manifest = Some(manifest(Some("cfg-a")));
        let sent = rt
            .context_status()
            .last_sent
            .expect("a sent manifest is reported");
        assert_eq!(sent.model, "local/first");
        // cached read and cached creation are distinct provider usage fields.
        assert_eq!(sent.cached_read, Some(600));
        assert_eq!(sent.cached_created, Some(100));
        assert_eq!(sent.actual_input, Some(1000));
        assert_eq!(
            sent.same_config,
            Some(true),
            "identical full identity compares equal"
        );
    }

    #[test]
    fn waiting_for_tools_status_falls_back_to_cached_budget() {
        let mut rt = runtime();
        configure(&mut rt, "cfg-a");
        let sent = manifest(Some("cfg-a"));
        let cached_budget = sent.budget.clone();
        rt.map_cache = Some(super::super::map::MapCache {
            budget: cached_budget.clone(),
            classes: Vec::new(),
            maintenance: false,
        });
        rt.next_preview = None;
        rt.prediction_state = PredictionState::WaitingForTools;
        let status = rt.context_status();
        assert_eq!(status.prediction_status, "waiting_for_tool_results");
        let budget = status.budget.expect("waiting falls back to cached budget");
        assert_eq!(budget.estimate, cached_budget.estimate);
        assert_eq!(budget.capacity, cached_budget.capacity);
        assert_eq!(status.occupancy, Some(cached_budget.occupancy));
        assert_eq!(status.zone, Some(cached_budget.zone.clone()));
    }

    #[test]
    fn dirty_state_does_not_fall_back_to_cached_budget() {
        let mut rt = runtime();
        configure(&mut rt, "cfg-a");
        rt.map_cache = Some(super::super::map::MapCache {
            budget: manifest(Some("cfg-a")).budget,
            classes: Vec::new(),
            maintenance: false,
        });
        rt.next_preview = None;
        rt.prediction_state = PredictionState::Dirty;
        let status = rt.context_status();
        assert!(
            status.budget.is_none(),
            "dirty means the cache no longer describes the next request"
        );
        assert!(status.occupancy.is_none());
        assert!(status.zone.is_none());
    }

    #[test]
    fn changed_identity_field_makes_same_config_false() {
        let mut rt = runtime();
        configure(&mut rt, "cfg-a");
        rt.state.view.last_sent_request_manifest = Some(manifest(Some("cfg-a")));
        // Any full-identity change (another endpoint, model, limit or option
        // digest component) is a different hash.
        configure(&mut rt, "cfg-a-with-one-changed-field");
        let sent = rt.context_status().last_sent.expect("manifest stays");
        assert_eq!(sent.same_config, Some(false));
        // The token counts are still reported; only the ratio is forbidden.
        assert_eq!(sent.actual_input, Some(1000));
    }

    #[test]
    fn manifest_without_identity_never_matches_configuration() {
        let mut rt = runtime();
        configure(&mut rt, "cfg-a");
        rt.state.view.last_sent_request_manifest = Some(manifest(None));
        let sent = rt.context_status().last_sent.expect("manifest stays");
        assert_eq!(sent.same_config, None, "old manifests carry no identity");
    }

    /// K3: the failure lives inside the Failed variant —
    /// `ensure_context_prediction` returns exactly the error that failed
    /// the forecast, and the status renders it without any separate
    /// slot.
    #[test]
    fn failed_prediction_carries_its_error_in_the_variant() {
        let mut rt = runtime();
        configure(&mut rt, "cfg-a");
        rt.fail_context_prediction(ContextError::InvalidMessage("forecast broke".into()));
        let error = rt
            .ensure_context_prediction()
            .expect_err("a failed state re-serves its error");
        assert_eq!(error.to_string(), "invalid context message: forecast broke");
        let status = rt.context_status();
        assert_eq!(status.prediction_status, "failed");
        assert_eq!(
            status.prediction_error.as_deref(),
            Some("invalid context message: forecast broke"),
            "the rendered error is the variant's own"
        );
    }

    /// K3: the explicit retry resets Failed to Dirty wholesale — the
    /// error goes with the state, so the next `ensure` is a fresh
    /// attempt whose outcome is not the old failure.
    #[test]
    fn retry_failed_prediction_returns_to_dirty() {
        let mut rt = runtime();
        configure(&mut rt, "cfg-a");
        rt.fail_context_prediction(ContextError::InvalidMessage("broke".into()));
        rt.retry_failed_prediction();
        assert!(
            matches!(rt.prediction_state, PredictionState::Dirty),
            "retry leaves the state dirty, ready for a fresh forecast"
        );
        assert_eq!(
            rt.context_status().prediction_error,
            None,
            "no error survives the invalidation"
        );
        // A non-failed state is untouched by the retry.
        rt.invalidate_prediction();
        rt.prediction_state = PredictionState::Ready;
        rt.retry_failed_prediction();
        assert!(matches!(rt.prediction_state, PredictionState::Ready));
    }

    /// K6: the typed protocol names are byte-pinned — the serde rename
    /// AND the wire_name literal must agree, because a manifest written
    /// before this change deserializes to the same string.
    #[test]
    fn api_protocol_names_roundtrip_byte_identically() {
        for (variant, spelled) in [
            (crate::config::ApiProtocol::Responses, "responses"),
            (
                crate::config::ApiProtocol::AnthropicMessages,
                "anthropic_messages",
            ),
        ] {
            assert_eq!(variant.wire_name(), spelled);
            let serialized = serde_json::to_string(&variant).expect("serialize protocol");
            assert_eq!(serialized, format!("\"{spelled}\""));
            let read: crate::config::ApiProtocol =
                serde_json::from_str(&serialized).expect("deserialize protocol");
            assert_eq!(read, variant);
        }
    }

    /// K6: a manifest built through the typed path carries the same
    /// protocol bytes as one written before the change — the wire_name
    /// literal is the single place the string exists.
    #[test]
    fn manifest_protocol_field_serializes_the_wire_name() {
        let manifest = manifest(Some("cfg-a"));
        let json = serde_json::to_value(&manifest).expect("manifest json");
        assert_eq!(json["protocol"], serde_json::json!("responses"));
    }

    /// K3: while tool results are pending the cached map is served
    /// marked STALE — it describes the last predictable request, never
    /// the one that cannot be predicted yet; and a failure inside the
    /// wait is not masked by it.
    #[test]
    fn waiting_for_tools_marks_the_cached_map_stale() {
        let mut rt = runtime();
        configure(&mut rt, "cfg-a");
        rt.map_cache = Some(super::super::map::MapCache {
            budget: manifest(Some("cfg-a")).budget,
            classes: Vec::new(),
            maintenance: false,
        });
        rt.prediction_state = PredictionState::WaitingForTools;
        assert_eq!(
            rt.context_map().map(|view| view.stale),
            Some(true),
            "waiting for tools marks the summary stale"
        );
        rt.prediction_state = PredictionState::Ready;
        assert_eq!(
            rt.context_map().map(|view| view.stale),
            Some(false),
            "a ready prediction is current"
        );
        rt.fail_context_prediction(ContextError::InvalidMessage("broke".into()));
        assert!(
            rt.context_map().is_none(),
            "a failed prediction shows no map at all"
        );
        assert_eq!(
            rt.context_status().prediction_error.as_deref(),
            Some("invalid context message: broke")
        );
    }

    fn conversation(origin: super::super::Origin, text: &str) -> super::super::ContextMessage {
        use super::super::{CanonicalBlock, ContextMessage, ContextRole, MessageId, Origin};
        ContextMessage {
            origin,
            id: MessageId::new(0),
            role: if origin == Origin::ModelOutput {
                ContextRole::Assistant
            } else {
                ContextRole::User
            },
            blocks: vec![CanonicalBlock::Text { text: text.into() }],
            provenance: None,
            raw_payload: None,
            metadata: Default::default(),
        }
    }

    fn published_index(rt: &ContextRuntime) -> Option<Option<String>> {
        crate::context::last_message::read_index(rt.path.parent().unwrap())
            .unwrap()
            .map(|index| index.last_message_at)
    }

    /// Every save publishes the list time next to the context and the
    /// watch follows it: a message moves it, a runtime notice does not,
    /// an undo and a clear move it back. Every transition here is
    /// between "no message" and "a message", so no two wall-clock stamps
    /// are ever compared.
    #[test]
    fn saves_publish_the_list_time_and_announce_its_changes() {
        use super::super::Origin;
        let mut rt = runtime();
        let mut changes = rt.subscribe_last_message();
        let empty = rt.snapshot_state();
        rt.append_and_persist(&[conversation(Origin::RuntimeData, "notice")])
            .unwrap();
        assert_eq!(published_index(&rt), Some(None));
        assert!(!changes.has_changed().unwrap(), "a notice is no message");

        rt.append_and_persist(&[conversation(Origin::UserInput, "question")])
            .unwrap();
        assert!(changes.has_changed().unwrap());
        let published = changes.borrow_and_update().clone();
        assert!(published.is_some());
        assert_eq!(published, rt.loaded_state().last_message_at());
        assert_eq!(published_index(&rt), Some(published.clone()));

        rt.append_and_persist(&[conversation(Origin::RuntimeData, "notice")])
            .unwrap();
        assert!(
            !changes.has_changed().unwrap(),
            "the time stays the input's"
        );
        assert_eq!(published_index(&rt), Some(published));

        rt.restore_and_persist(&empty).unwrap();
        assert!(
            changes.has_changed().unwrap(),
            "the undo moves the time back"
        );
        assert_eq!(*changes.borrow_and_update(), None);
        assert_eq!(published_index(&rt), Some(None));

        rt.append_and_persist(&[conversation(Origin::ModelOutput, "answer")])
            .unwrap();
        assert!(changes.has_changed().unwrap());
        changes.mark_unchanged();
        rt.clear_and_persist().unwrap();
        assert!(
            changes.has_changed().unwrap(),
            "the clear moves the time back"
        );
        assert_eq!(*changes.borrow_and_update(), None);
        assert_eq!(published_index(&rt), Some(None));
    }

    /// The context is published but its index is not: the runtime adopts
    /// the state, yet the announced list time stays the one on disk — and
    /// the next successful save, which rewrites the index, announces it.
    #[test]
    fn an_unpublished_index_holds_the_announced_time_until_the_next_save() {
        use super::super::Origin;
        let mut rt = runtime();
        let mut changes = rt.subscribe_last_message();
        rt.append_and_persist(&[conversation(Origin::RuntimeData, "notice")])
            .unwrap();
        crate::persist::arm_atomic_fail(
            &crate::context::last_message::index_path(&rt.path),
            true,
            false,
        );
        let mut candidate = rt.state.clone();
        candidate
            .append_canonical_records(&[conversation(Origin::UserInput, "question")])
            .unwrap();
        let failure = rt.persist_candidate(candidate).unwrap_err();
        assert!(failure.published(), "the context itself is live");
        assert!(!failure.index_published);
        assert_eq!(
            rt.loaded_state().messages().len(),
            2,
            "the runtime adopted it"
        );
        let on_disk = crate::context::ContextState::load(&rt.path).unwrap();
        assert!(on_disk.last_message_at().is_some(), "the input is on disk");
        assert_eq!(published_index(&rt), Some(None), "the index is the old one");
        assert!(
            !changes.has_changed().unwrap(),
            "nothing announced before the index is published"
        );

        rt.append_and_persist(&[conversation(Origin::RuntimeData, "notice")])
            .unwrap();
        assert!(
            changes.has_changed().unwrap(),
            "the repairing save announces it"
        );
        assert_eq!(*changes.borrow_and_update(), on_disk.last_message_at());
        assert_eq!(published_index(&rt), Some(on_disk.last_message_at()));
    }

    /// An index renamed into place whose directory sync failed is
    /// published: the announced time advances with it.
    #[test]
    fn an_index_whose_sync_failed_is_published() {
        use super::super::Origin;
        let mut rt = runtime();
        let mut changes = rt.subscribe_last_message();
        crate::persist::arm_atomic_fail(
            &crate::context::last_message::index_path(&rt.path),
            false,
            true,
        );
        let mut candidate = rt.state.clone();
        candidate
            .append_canonical_records(&[conversation(Origin::UserInput, "question")])
            .unwrap();
        let failure = rt.persist_candidate(candidate).unwrap_err();
        assert!(failure.published());
        assert!(failure.index_published);
        assert!(changes.has_changed().unwrap());
        assert_eq!(
            *changes.borrow_and_update(),
            rt.loaded_state().last_message_at()
        );
    }

    // ---- cross-session message reference validation ----

    /// Owns one unique scratch root under the system temp directory and
    /// removes it on drop — success or panic — so no cross-session test
    /// can leak its tree. Only the tree this guard created is ever
    /// removed: the root is a fresh UUID path.
    struct ScratchRoot(std::path::PathBuf);

    impl Drop for ScratchRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A two-session project layout under one unique scratch root: the
    /// live runtime's session and the foreign session each sit in their
    /// own UUID directory of `<root>/sessions/`, the shape
    /// `memory_source` resolves cross-session references against.
    /// Callers destructure the tuple left to right, so the guard —
    /// bound first — drops last, after the runtime it outlives.
    fn cross_session_scratch(
        tag: &str,
    ) -> (ScratchRoot, ContextRuntime, std::path::PathBuf, String) {
        let root = std::env::temp_dir().join(format!(
            "ruagent-crossref-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        // Ownership of this test's own UUID root is established BEFORE
        // any directory is created: a panic or failure anywhere in the
        // setup below still drops the guard, and the guard only ever
        // removes the unique tree it owns.
        let root = ScratchRoot(root);
        let source_id = uuid::Uuid::new_v4().to_string();
        let foreign_id = uuid::Uuid::new_v4().to_string();
        let source_dir = root.0.join("sessions").join(&source_id);
        let foreign_dir = root.0.join("sessions").join(&foreign_id);
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&foreign_dir).unwrap();
        let rt = ContextRuntime::open(&source_dir.join(crate::context::journal::LEGACY_NAME))
            .expect("the source runtime opens");
        (root, rt, foreign_dir, foreign_id)
    }

    /// A foreign session state with one real user message; returns the
    /// state and the message reference its ref map assigns.
    fn foreign_state() -> (ContextState, String) {
        use super::super::Origin;
        let mut state = ContextState::new();
        state
            .append_canonical_records(&[conversation(Origin::UserInput, "foreign question")])
            .unwrap();
        let reference = state
            .message_ref_for(&state.messages()[0].id)
            .expect("an appended record carries its reference");
        (state, reference)
    }

    /// Positive regression for the journal-only foreign session: no
    /// legacy context.json exists at all, and the production reference
    /// validation entry still resolves and accepts the real reference.
    /// Negative control in the same fixture: a well-formed reference
    /// naming no message of that session is UnknownRef, so acceptance
    /// is never a tautology.
    #[test]
    fn journal_only_foreign_session_references_validate() {
        let (_root, rt, foreign_dir, foreign_id) = cross_session_scratch("journal");
        let (mut state, reference) = foreign_state();
        state
            .save_atomic(&foreign_dir.join(crate::context::journal::LEGACY_NAME))
            .unwrap();
        assert!(
            super::super::journal::canonical_journal_path(&foreign_dir).is_file(),
            "the foreign session is journalized"
        );
        assert!(
            !foreign_dir
                .join(crate::context::journal::LEGACY_NAME)
                .exists(),
            "the foreign session carries no legacy json"
        );
        let reference_string = format!("s{foreign_id}/{reference}");
        assert_eq!(
            rt.memory_source(&reference_string).as_deref(),
            Ok(reference_string.as_str()),
            "the production validation accepts the journal-only foreign reference"
        );
        let unknown = format!("s{foreign_id}/m99999");
        let error = rt.memory_source(&unknown).unwrap_err().to_string();
        assert!(
            error.contains("UnknownRef"),
            "an absent message ref is refused, not accepted: {error}"
        );
    }

    /// The legacy-format foreign session keeps validating through the
    /// same entry: its state is written as the legacy V5 projection
    /// json of the identical content, with no journal present.
    #[test]
    fn legacy_foreign_session_references_still_validate() {
        let (_root, rt, foreign_dir, foreign_id) = cross_session_scratch("legacy");
        let (state, reference) = foreign_state();
        std::fs::write(
            foreign_dir.join(crate::context::journal::LEGACY_NAME),
            state.persisted_projection_text().unwrap(),
        )
        .unwrap();
        assert!(
            !super::super::journal::canonical_journal_path(&foreign_dir).exists(),
            "the foreign session has no journal"
        );
        let reference_string = format!("s{foreign_id}/{reference}");
        assert_eq!(
            rt.memory_source(&reference_string).as_deref(),
            Ok(reference_string.as_str()),
            "the production validation accepts the legacy foreign reference"
        );
    }
}
