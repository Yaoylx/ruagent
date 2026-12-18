//! Explicit conversions from internal types to wire types.

use crate::config::ModelIdentity;
use crate::context::ContextStatusSummary;
use crate::host::{HistoryPage, HistoryRow, Snapshot};
use crate::model::ModelTextKind;
use crate::protocol as wire;
use crate::worker::activity::{ActivityEntry, ToolActivity};
use crate::worker::runtime::{WorkerAddress, WorkerQuestion};
use crate::worker::task::{WorkTaskRecord, WorkTaskStatus};

pub(crate) fn address(address: &WorkerAddress) -> wire::WorkerAddress {
    wire::WorkerAddress {
        task_id: address.task_id.clone(),
        generation: address.generation.to_string(),
    }
}

pub(crate) fn question(question: &WorkerQuestion) -> wire::WorkerQuestion {
    wire::WorkerQuestion {
        request_id: question.request_id.clone(),
        method: question.method.clone(),
        title: question.title.clone(),
        details: question.details.clone(),
    }
}

/// The domain worker phase onto its wire shape — a pure structural
/// mapping; the transition rules never live here.
pub(crate) fn worker_phase(phase: &crate::worker::activity::WorkerPhase) -> wire::WorkerPhase {
    use crate::worker::activity::WorkerPhase as Domain;
    match phase {
        Domain::Queued => wire::WorkerPhase::Queued,
        Domain::Running => wire::WorkerPhase::Running,
        Domain::Working => wire::WorkerPhase::Working,
        Domain::Finished(status) => wire::WorkerPhase::Finished {
            status: match status {
                crate::worker::WorkStatus::Completed => wire::WorkStatus::Completed,
                crate::worker::WorkStatus::Failed => wire::WorkStatus::Failed,
                crate::worker::WorkStatus::NeedsReview => wire::WorkStatus::NeedsReview,
            },
        },
        Domain::Error => wire::WorkerPhase::Error,
    }
}

/// The wire phase back into the domain — the TUI's client mode decodes
/// snapshots itself.
pub(crate) fn worker_phase_to_domain(
    phase: &wire::WorkerPhase,
) -> crate::worker::activity::WorkerPhase {
    use crate::worker::activity::WorkerPhase as Domain;
    match phase {
        wire::WorkerPhase::Queued => Domain::Queued,
        wire::WorkerPhase::Running => Domain::Running,
        wire::WorkerPhase::Working => Domain::Working,
        wire::WorkerPhase::Finished { status } => Domain::Finished(match status {
            wire::WorkStatus::Completed => crate::worker::WorkStatus::Completed,
            wire::WorkStatus::Failed => crate::worker::WorkStatus::Failed,
            wire::WorkStatus::NeedsReview => crate::worker::WorkStatus::NeedsReview,
        }),
        wire::WorkerPhase::Error => Domain::Error,
    }
}

pub(crate) fn worker_tool(tool: &ToolActivity) -> wire::WorkerTool {
    wire::WorkerTool {
        id: tool.id.clone(),
        title: tool.title.clone(),
        status: tool.status,
        read_only: tool.read_only,
    }
}

pub(crate) fn activity_entry(entry: &ActivityEntry) -> wire::WorkerActivityEntry {
    match entry {
        ActivityEntry::Text(text) => wire::WorkerActivityEntry::Text { text: text.clone() },
        ActivityEntry::Thinking(text) => wire::WorkerActivityEntry::Thinking { text: text.clone() },
        ActivityEntry::Tool(tool) => wire::WorkerActivityEntry::Tool {
            tool: worker_tool(tool),
        },
        ActivityEntry::Notice(text) => wire::WorkerActivityEntry::Notice { text: text.clone() },
    }
}

/// The domain report partition onto the wire shape — identical keys.
pub(crate) fn report_partition(
    partition: &crate::context::report::ManifestPartition,
) -> wire::ReportPartition {
    wire::ReportPartition {
        name: partition.name.clone(),
        estimated_tokens: partition.estimated_tokens,
        bytes: partition.bytes,
        reference: partition.reference.clone(),
    }
}

fn report_budget(budget: &crate::context::report::ManifestBudget) -> wire::ReportBudget {
    wire::ReportBudget {
        method: budget.method.clone(),
        local_estimate: budget.local_estimate,
        calibrated: budget.calibrated,
        calibration_note: budget.calibration_note.clone(),
        calibration_status: budget.calibration_status.clone(),
        estimate: budget.estimate,
        capacity: budget.capacity,
        safety_margin: budget.safety_margin,
        tool_reserve: budget.tool_reserve,
        occupancy: budget.occupancy,
        zone: budget.zone.clone(),
        remaining: budget.remaining,
        allowed: budget.allowed,
    }
}

fn report_manifest(view: &crate::context::report::ManifestView) -> wire::ReportManifestOrStub {
    let content = &view.content;
    wire::ReportManifestOrStub::Full(Box::new(wire::ReportManifest {
        request_id: content.request_id.clone(),
        model: content.model.clone(),
        protocol: content.protocol.clone(),
        policy_version: content.policy_version.clone(),
        capability_version: content.capability_version.clone(),
        view_revision: content.view_revision,
        memory_snapshot_revision: content.memory_snapshot_revision,
        partitions: content.partitions.iter().map(report_partition).collect(),
        total_estimate: content.total_estimate,
        budget: Some(report_budget(&content.budget)),
        request_hash: content.request_hash.clone(),
        raw_usage: content.raw_usage.clone().unwrap_or(serde_json::Value::Null),
        actual_input: content.actual_input,
        cached_read: content.cached_read,
        cached_created: content.cached_created,
        maintenance: content.maintenance,
        first_changed_position: content.first_changed_position,
        estimated_reprocess_tokens: content.estimated_reprocess_tokens,
        largest: content.largest.iter().map(report_partition).collect(),
        model_identity: content.model_identity.clone(),
    }))
}

/// The domain context report plus the map the report itself never
/// carries — the complete local `context/report` answer, field by
/// field, without any deserialization round trip.
pub(crate) fn context_report_result(
    report: &crate::context::report::ContextReport,
    context_map: Option<wire::ContextMapView>,
) -> wire::ContextReportResult {
    wire::ContextReportResult {
        snapshot_revision: report.snapshot_revision,
        // A missing manifest answers as the degenerate stub — the same
        // shape the model-facing document emits, never a bare null.
        last_sent: report
            .last_sent
            .as_ref()
            .map(report_manifest)
            .unwrap_or(wire::ReportManifestOrStub::Stub { budget: None }),
        next_preview: report
            .next_preview
            .as_ref()
            .map(report_manifest)
            .unwrap_or(wire::ReportManifestOrStub::Stub { budget: None }),
        calibration_status: report.calibration_status.clone(),
        next_preview_status: report.next_preview_status.clone(),
        pending_tool_results: report.pending_tool_results,
        message_counts: wire::CountPair {
            raw: report.message_counts.raw,
            visible: report.message_counts.visible,
        },
        block_counts: wire::BlockCounts {
            active: report.block_counts.active,
            inactive: report.block_counts.inactive,
        },
        last_ref: report.last_ref.clone(),
        latest_real_user_ref: report.latest_real_user_ref.clone(),
        active_ranges: report
            .active_ranges
            .iter()
            .map(|range| wire::BlockRangeView {
                block_id: range.block_id.clone(),
                active: range.active,
                start_ref: range.start_ref.clone(),
                end_ref: range.end_ref.clone(),
                covered_message_count: range.covered_message_count as u64,
                topic: range.topic.clone(),
            })
            .collect(),
        uncompressed_ranges: report
            .uncompressed_ranges
            .iter()
            .map(|range| wire::MessageRangeView {
                start_ref: range.start_ref.clone(),
                end_ref: range.end_ref.clone(),
                message_count: range.message_count as u64,
            })
            .collect(),
        protected_records: report
            .protected_records
            .iter()
            .map(|record| wire::ProtectedRecord {
                reference: record.reference.clone(),
                protection_reasons: record.protection_reasons.clone(),
            })
            .collect(),
        largest: report.largest.iter().map(report_partition).collect(),
        actual_minus_estimate: report.actual_minus_estimate,
        cache_read_ratio: report.cache_read_ratio,
        partition_denominator: report.partition_denominator.clone(),
        warning_occupancy: report.warning_occupancy,
        compression_occupancy: report.compression_occupancy,
        before_delivery_intents: report.before_delivery_intents.clone(),
        intent_reminders: report.intent_reminders.clone(),
        warnings: report.warnings.clone(),
        new_long_term_rules: report.new_long_term_rules.clone(),
        context_map,
    }
}

pub(crate) fn identity(identity: &ModelIdentity) -> wire::ModelIdentity {
    wire::ModelIdentity {
        provider_id: identity.provider_id.clone(),
        model_id: identity.model_id.clone(),
        effort: identity.effort.clone(),
    }
}

pub(crate) fn message_kind(kind: ModelTextKind) -> wire::MessageKind {
    match kind {
        ModelTextKind::Answer => wire::MessageKind::Answer,
        ModelTextKind::Reasoning => wire::MessageKind::Reasoning,
        ModelTextKind::Commentary => wire::MessageKind::Commentary,
        ModelTextKind::Refusal => wire::MessageKind::Refusal,
    }
}

pub(crate) fn context_status(status: &ContextStatusSummary) -> wire::ContextStatus {
    wire::ContextStatus {
        occupancy: status.occupancy,
        zone: status.zone.clone(),
        cache_read_ratio: status.cache_read_ratio,
        prediction_status: Some(status.prediction_status.clone()),
        prediction_error: status.prediction_error.clone(),
        calibration_status: status.calibration_status.clone(),
        budget: status.budget.as_ref().map(|budget| wire::ContextBudget {
            local_estimate: budget.local_estimate,
            estimate: budget.estimate,
            capacity: budget.capacity,
            safety_margin: budget.safety_margin,
            tool_reserve: budget.tool_reserve,
        }),
        limits: status.limits.map(|limits| wire::ContextLimits {
            context_window: limits.context_window,
            max_input_tokens: limits.max_input_tokens,
            max_output_tokens: limits.max_output_tokens,
        }),
        last_sent: status.last_sent.as_ref().map(|sent| wire::ContextLastSent {
            model: sent.model.clone(),
            actual_input: sent.actual_input,
            cached_read: sent.cached_read,
            cached_created: sent.cached_created,
            same_config: sent.same_config,
        }),
    }
}

pub(crate) fn working_state(
    state: &crate::context::working_state::WorkingState,
) -> wire::WorkingState {
    use crate::context::working_state::TodoStatus;
    wire::WorkingState {
        revision: state.revision,
        todos: state
            .todos
            .iter()
            .map(|todo| wire::Todo {
                id: todo.id.clone(),
                body: todo.body.clone(),
                status: match todo.status {
                    TodoStatus::Open => wire::TodoStatus::Open,
                    TodoStatus::Done => wire::TodoStatus::Done,
                    TodoStatus::Dropped => wire::TodoStatus::Dropped,
                },
                when: todo
                    .before_delivery
                    .then_some(wire::TodoWhen::BeforeDelivery),
            })
            .collect(),
    }
}

pub(crate) fn session_status(status: &crate::session::SessionStatus) -> wire::SessionStatus {
    match status {
        crate::session::SessionStatus::Active => wire::SessionStatus::Active,
        crate::session::SessionStatus::Stopped => wire::SessionStatus::Stopped,
        crate::session::SessionStatus::Archived => wire::SessionStatus::Archived,
    }
}

pub(crate) fn owner(owner: crate::session::SessionOwner) -> wire::SessionOwner {
    use crate::session::SessionOwner;
    match owner {
        SessionOwner::None => wire::SessionOwner::None,
        SessionOwner::ThisProcess => wire::SessionOwner::ThisServer,
        SessionOwner::Process { pid } => wire::SessionOwner::Process { pid },
        SessionOwner::Stale { pid } => wire::SessionOwner::Stale { pid: Some(pid) },
        SessionOwner::OtherHost { hostname } => wire::SessionOwner::OtherHost { hostname },
    }
}

/// `<runId>:<turnId>` as a structured reference: turn ids are process
/// counters, the run id makes them unique across sessions and processes.
pub(crate) fn turn_id(run_id: &str, turn_id: u64) -> crate::protocol::ids::TurnRef {
    crate::protocol::ids::TurnRef {
        run_id: run_id.to_owned(),
        turn: turn_id,
    }
}

/// The structured wire identity of one host message.
impl From<&crate::host::MessageId> for crate::protocol::ids::MessageRef {
    fn from(id: &crate::host::MessageId) -> Self {
        Self {
            run_id: id.run_id.clone(),
            turn: id.turn_id,
            step: id.step as u64,
            index: id.index as u64,
        }
    }
}

/// The host message id a wire reference names. The usize conversion of
/// the step/index halves failing means the frame is corrupt: callers
/// treat it as a bad frame, never a zeroed id.
impl TryFrom<&crate::protocol::ids::MessageRef> for crate::host::MessageId {
    type Error = ();
    fn try_from(reference: &crate::protocol::ids::MessageRef) -> Result<Self, Self::Error> {
        Ok(Self {
            run_id: reference.run_id.clone(),
            turn_id: reference.turn,
            step: usize::try_from(reference.step).map_err(|_| ())?,
            index: usize::try_from(reference.index).map_err(|_| ())?,
        })
    }
}

pub(crate) fn undo_verdict(verdict: &crate::host::UndoVerdict) -> wire::UndoVerdict {
    use crate::host::{UndoRefusal, UndoVerdict};
    match verdict {
        UndoVerdict::Available => wire::UndoVerdict::Available,
        UndoVerdict::Refused(refusal) => wire::UndoVerdict::Refused {
            reason: match refusal {
                UndoRefusal::NothingToUndo => wire::UndoRefusalKind::NothingToUndo,
                UndoRefusal::Completed => wire::UndoRefusalKind::Completed,
                UndoRefusal::WorkerWorked(_) => wire::UndoRefusalKind::WorkerWorked,
                UndoRefusal::MemoryWritten => wire::UndoRefusalKind::MemoryWritten,
                UndoRefusal::ContextChanged => wire::UndoRefusalKind::ContextChanged,
                UndoRefusal::TurnChanged => wire::UndoRefusalKind::TurnChanged,
            },
            message: refusal.to_string(),
        },
    }
}

pub(crate) fn undo_offer(run_id: &str, offer: &crate::host::UndoOffer) -> wire::UndoOffer {
    wire::UndoOffer {
        turn_id: turn_id(run_id, offer.turn_id),
        verdict: undo_verdict(&offer.verdict),
    }
}

pub(crate) fn host_status(status: &crate::host::HostStatus) -> wire::HostStatus {
    use crate::host::HostStatus;
    match status {
        HostStatus::Running => wire::HostStatus::Running,
        HostStatus::Closing => wire::HostStatus::Closing,
        HostStatus::Closed => wire::HostStatus::Closed,
        HostStatus::Failed(message) => wire::HostStatus::Failed {
            message: message.clone(),
        },
    }
}

pub(crate) struct SnapshotSource<'a> {
    pub(crate) metadata: &'a crate::session::SessionMetadata,
    pub(crate) project: &'a crate::project::ProjectIdentity,
    pub(crate) run_id: &'a str,
    /// The hosted session's own trace path (after overrides).
    pub(crate) trace_file: &'a str,
    pub(crate) fallback_model: &'a ModelIdentity,
    pub(crate) epoch: uuid::Uuid,
    pub(crate) seq: u64,
}

pub(crate) fn snapshot(source: SnapshotSource<'_>, snapshot: &Snapshot) -> wire::Snapshot {
    let run_id = source.run_id;
    wire::Snapshot {
        session: wire::SessionInfo {
            id: source.metadata.id.clone(),
            title: source.metadata.title.clone(),
            status: session_status(&source.metadata.status),
            project_key: source.project.key.clone(),
            root: Some(source.project.root.to_string_lossy().into_owned()),
            checkout: source
                .metadata
                .checkout
                .as_ref()
                .map(|checkout| wire::SessionCheckoutInfo {
                    branch: checkout.branch.clone(),
                    base: checkout.base.clone(),
                    path: Some(checkout.path.clone()),
                }),
        },
        host: Some(wire::HostInfo {
            pid: std::process::id(),
            run_id: source.run_id.to_owned(),
            trace_file: source.trace_file.to_owned(),
        }),
        status: host_status(&snapshot.status),
        model: identity(snapshot.model.as_ref().unwrap_or(source.fallback_model)),
        active_turn: snapshot.active_turn.as_ref().map(|turn| wire::ActiveTurn {
            turn_id: turn_id(run_id, turn.turn_id),
            text: turn.text.clone(),
            started_at_ms: turn.started_at_ms,
            origin: Some(turn.origin.wire().to_owned()),
            step: turn.step.map(|step| step as u32),
            stop_requested: turn.stop_requested,
            partial_messages: turn
                .partial
                .iter()
                .map(|partial| wire::PartialMessage {
                    message_id: crate::protocol::ids::MessageRef::from(&partial.message_id),
                    kind: message_kind(partial.kind),
                    text: partial.text.clone(),
                    completed: Some(partial.completed),
                    source_message_id: partial.source_message_id,
                })
                .collect(),
            before_message_id: turn.before_message_id,
            retry: turn.retry.as_ref().map(|retry| wire::RetryState {
                attempt: retry.attempt,
                max_attempts: retry.max_attempts,
                delay_ms: retry.delay_ms,
                deadline_ms: retry.deadline_ms,
                reason: match retry.reason {
                    crate::model::RetryReason::Transport => wire::RetryReason::Transport,
                    crate::model::RetryReason::ServerError => wire::RetryReason::ServerError,
                    crate::model::RetryReason::RateLimited => wire::RetryReason::RateLimited,
                    crate::model::RetryReason::Overloaded => wire::RetryReason::Overloaded,
                },
            }),
        }),
        admin_running: snapshot.admin.clone(),
        admin_op_id: snapshot.admin_op_id.clone(),
        workers: snapshot
            .workers
            .iter()
            .map(|worker| wire::WorkerView {
                task_id: worker.track.task_id.clone(),
                address: worker.track.address.as_ref().map(address),
                phase: worker_phase(&worker.track.phase),
                activity: worker.activity.entries.iter().map(activity_entry).collect(),
                activity_truncated: worker.activity.truncated,
                pending_questions: worker
                    .track
                    .pending_questions
                    .iter()
                    .map(question)
                    .collect(),
            })
            .collect(),
        undo: snapshot
            .undo
            .as_ref()
            .map(|offer| undo_offer(run_id, offer)),
        context: snapshot.context.as_ref().map(context_status),
        working_state: snapshot
            .working_state
            .as_ref()
            .map(working_state)
            .unwrap_or(wire::WorkingState {
                revision: 0,
                todos: Vec::new(),
            }),
        epoch: source.epoch.to_string(),
        seq: source.seq,
    }
}

pub(crate) fn history_page(page: HistoryPage) -> wire::SessionHistoryResult {
    wire::SessionHistoryResult {
        rows: page.rows.into_iter().map(history_row).collect(),
        first_message_id: page.first_message_id,
        last_message_id: page.last_message_id,
        has_more_before: page.has_more_before,
        legacy_format: page.legacy_format,
    }
}

pub(crate) fn history_row(row: HistoryRow) -> wire::HistoryRow {
    match row {
        HistoryRow::User { message_id, text } => wire::HistoryRow::User { message_id, text },
        HistoryRow::AssistantText { message_id, text } => {
            wire::HistoryRow::AssistantText { message_id, text }
        }
        HistoryRow::Thinking { message_id, text } => {
            wire::HistoryRow::Thinking { message_id, text }
        }
        HistoryRow::HiddenReasoning { message_id } => {
            wire::HistoryRow::HiddenReasoning { message_id }
        }
        HistoryRow::ToolCall {
            message_id,
            call_id,
            name,
            input,
            task_id,
            result,
        } => wire::HistoryRow::ToolCall {
            message_id,
            call_id,
            name,
            input,
            task_id,
            result: result.map(|result| wire::ToolResultView {
                message_id: result.message_id,
                preview: result.preview,
                truncated: result.truncated,
                is_error: result.is_error,
            }),
        },
        HistoryRow::RuntimeContinuation { message_id, text } => {
            wire::HistoryRow::RuntimeContinuation { message_id, text }
        }
        HistoryRow::Summary {
            message_id,
            topic,
            summary,
        } => wire::HistoryRow::Summary {
            message_id,
            topic,
            summary,
        },
        HistoryRow::CompressionPoint {
            block_id,
            topic,
            summary,
            covered_messages,
        } => wire::HistoryRow::CompressionPoint {
            block_id,
            topic,
            summary,
            covered_messages: covered_messages as u32,
        },
        HistoryRow::Other {
            message_id,
            label,
            content,
        } => wire::HistoryRow::Other {
            message_id,
            label,
            content,
        },
    }
}

fn path_text(path: &std::path::Path) -> String {
    path.to_string_lossy().into_owned()
}

pub(crate) fn work_result(result: &crate::worker::WorkResult) -> wire::WorkResult {
    use crate::worker::WorkStatus;
    wire::WorkResult {
        task_id: result.task_id.clone(),
        status: match result.status {
            WorkStatus::Completed => wire::WorkStatus::Completed,
            WorkStatus::Failed => wire::WorkStatus::Failed,
            WorkStatus::NeedsReview => wire::WorkStatus::NeedsReview,
        },
        summary: result.summary.clone(),
        session_id: result.session_id.to_string(),
        usage: result.usage.as_ref().map(|usage| wire::WorkerUsage {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cached_read_tokens: usage.cache_read_input_tokens,
            cache_creation_tokens: usage.cache_creation_input_tokens,
            reasoning_tokens: usage.reasoning_tokens,
            total_tokens: usage.total_tokens,
        }),
        changed_files: result
            .changed_files
            .as_ref()
            .map(|files| files.iter().map(|path| path_text(path)).collect()),
        tests: result.tests.as_ref().map(|tests| {
            tests
                .iter()
                .map(|test| wire::WorkerTest {
                    command: test.command.clone(),
                    status: test.status.clone(),
                })
                .collect()
        }),
        remaining_issues: result.remaining_issues.clone(),
        worktree_path: result.worktree_path.as_deref().map(path_text),
    }
}

fn task_status(status: &WorkTaskStatus) -> wire::TaskStatus {
    match status {
        WorkTaskStatus::Pending => wire::TaskStatus::Pending,
        WorkTaskStatus::Running => wire::TaskStatus::Running,
        WorkTaskStatus::Completed => wire::TaskStatus::Completed,
        WorkTaskStatus::Failed => wire::TaskStatus::Failed,
        WorkTaskStatus::NeedsReview => wire::TaskStatus::NeedsReview,
        WorkTaskStatus::Interrupted => wire::TaskStatus::Interrupted,
        WorkTaskStatus::Unknown => wire::TaskStatus::Unknown,
        WorkTaskStatus::Abandoned => wire::TaskStatus::Abandoned,
    }
}

/// The wire candidate shape back into the domain — the reverse of
/// `candidate` for the TUI's client mode, which decodes events itself.
/// Ready candidates decode their commits; the patch path is a daemon
/// local detail the remote projection omits and the domain shape
/// tolerates as an empty record.
/// The domain reconstruction of a wire candidate. Display-only, so the
/// local-only filesystem facts (paths, references, tree ids) arrive
/// empty — they never crossed the wire and nothing downstream may read
/// them as facts. The candidate id parses strictly: a malformed one is
/// a corrupt frame, answered as None, never a nil uuid.
pub(crate) fn candidate_to_domain(
    state: &wire::CandidateState,
) -> Option<crate::worker::candidate::CandidateState> {
    use crate::worker::candidate::{CandidateState, GitSnapshot, WorkBaseline, WorkCandidate};
    Some(match state {
        wire::CandidateState::NotApplicable => CandidateState::NotApplicable,
        wire::CandidateState::Pending => CandidateState::Pending,
        wire::CandidateState::Ready {
            candidate_id,
            baseline_commit,
            candidate_commit,
            captured_at_ms,
            changed_paths,
            patch_path,
        } => CandidateState::Ready {
            candidate: WorkCandidate {
                candidate_id: candidate_id.0,
                baseline: WorkBaseline {
                    target_root: std::path::PathBuf::new(),
                    snapshot: GitSnapshot {
                        commit_id: baseline_commit.clone(),
                        reference: String::new(),
                    },
                },
                worktree_root: std::path::PathBuf::new(),
                snapshot: GitSnapshot {
                    commit_id: candidate_commit.clone(),
                    reference: String::new(),
                },
                captured_at_ms: *captured_at_ms,
                changed_paths: changed_paths.clone(),
                patch_path: patch_path
                    .as_ref()
                    .map(std::path::PathBuf::from)
                    .unwrap_or_default(),
            },
        },
        wire::CandidateState::NoChanges { baseline_commit } => CandidateState::NoChanges {
            baseline_commit_id: baseline_commit.clone(),
            tree_id: String::new(),
            captured_at_ms: 0,
        },
        wire::CandidateState::Failed { error } => CandidateState::Failed {
            error: error.clone(),
        },
    })
}

pub(crate) fn candidate(state: &crate::worker::candidate::CandidateState) -> wire::CandidateState {
    use crate::worker::candidate::CandidateState;
    match state {
        CandidateState::NotApplicable => wire::CandidateState::NotApplicable,
        CandidateState::Pending => wire::CandidateState::Pending,
        CandidateState::Ready { candidate } => wire::CandidateState::Ready {
            candidate_id: crate::protocol::ids::CandidateId(candidate.candidate_id),
            baseline_commit: candidate.baseline.snapshot.commit_id.clone(),
            candidate_commit: candidate.snapshot.commit_id.clone(),
            captured_at_ms: candidate.captured_at_ms,
            changed_paths: candidate.changed_paths.clone(),
            patch_path: Some(path_text(&candidate.patch_path)),
        },
        CandidateState::NoChanges {
            baseline_commit_id, ..
        } => wire::CandidateState::NoChanges {
            baseline_commit: baseline_commit_id.clone(),
        },
        CandidateState::Failed { error } => wire::CandidateState::Failed {
            error: error.clone(),
        },
    }
}

/// Characters of the prompt or terminal result/error a list row may
/// carry; the bound is in CHARACTERS so a cut can never split UTF-8.
pub(crate) const ROW_PREVIEW_CHARS: usize = 160;

fn preview(text: &str) -> String {
    text.chars().take(ROW_PREVIEW_CHARS).collect()
}

/// The remote error preview of a daemon-generated launch failure whose
/// message embeds the daemon's private directories
/// (`tool/work_agent.rs`): the fixed operation reason — the variable
/// path and operating-system detail never cross.
const LAUNCH_FAILURE_REASON: &str = "cannot create worker files directory; worker was not started";

/// The preview standing in for a diagnostic that cannot be shown
/// verbatim: a trustworthy failure reason naming where the unchanged
/// full text lives — never a piece of the original.
const GENERIC_FAILURE_REASON: &str =
    "the worker run failed — open the task detail for the full error";

/// Deterministic display classification of a terminal error preview for
/// REMOTE rows — never a redaction scanner over the original text
/// (a token-guessing scanner cannot recognize paths with spaces or
/// punctuation; §8.4b review). Three classes only:
///
/// 1. The known launch failures of the daemon's own run preparation
///    (`tool/work_agent.rs` "… worker was not started") collapse to
///    fixed operation reasons. The directory-bearing one collapses to
///    its exact constant; every other member keeps only its head and
///    only when the head is proven path-free.
/// 2. The exact user-facing notes today's supported task records
///    carry — the stop note of `record_stop`, its older-schema
///    persisted wording, and the Pi binding-mismatch configuration
///    note — pass verbatim, punctuation and all: they are fixed
///    strings, recognized exactly rather than scanned. Short terminal
///    errors provably free of any path or host detail also pass: no
///    `/` or `\` (no path of any shape, spaces included — the one
///    check that is exact, not guessing) and no `.`, `@` or `:`
///    (no host, host:port or detail separator).
/// 3. Anything else is a diagnostic that cannot be shown safely: the
///    preview is `GENERIC_FAILURE_REASON` plus the full-text entry.
///
/// The LOCAL row never goes through here — the operator keeps the full
/// diagnostic, paths and all.
fn remote_error_preview(error: &str) -> String {
    if error.starts_with("cannot create worker files directory ") {
        return LAUNCH_FAILURE_REASON.to_owned();
    }
    // Other launch-preparation failures of the same family: the head is
    // fixed daemon text with at most a validated task id in it, the
    // variable io/git detail after the colon stays local.
    if let Some((head, _)) = error.split_once("; worker was not started")
        && !head.is_empty()
        && path_free_prose(head)
    {
        return format!("{head}; worker was not started");
    }
    // The fixed user-facing notes of today's supported task records:
    // the exact strings their own writers produce (or, for the legacy
    // stop note, persisted) — recognized by equality, so their
    // punctuation needs no rules of its own.
    if matches!(
        error,
        crate::worker::task::INTERRUPTED_STOP_NOTE
            | crate::worker::task::INTERRUPTED_STOP_NOTE_LEGACY
            | crate::worker::backend::pi::PI_BINDING_MISMATCH_NOTE
    ) {
        return error.to_owned();
    }
    if !error.is_empty() && path_free_prose(error) {
        return error.to_owned();
    }
    GENERIC_FAILURE_REASON.to_owned()
}

/// Short prose provably free of any path or host detail. Rejecting `/`
/// and `\` is the exact part — no path token exists without one, no
/// matter how spaces or punctuation shape it. Rejecting `.`, `@` and
/// `:` removes dotted hosts, host:port forms and the detail separators
/// error chains carry, leaving only plain words and spaces.
fn path_free_prose(text: &str) -> bool {
    !text
        .chars()
        .any(|c| matches!(c, '/' | '\\' | '.' | '@' | ':'))
}

/// The light list row of `worker/window` and `worker/rows`: the exact
/// ordering key, the status and bounded previews — never the full
/// prompt, the `WorkResult` or any path-bearing detail. The terminal
/// preview is the result summary when one exists, else the last error;
/// pending and running tasks carry none.
///
/// The FINAL row for its audience is built here, once, at the single
/// scan read: `remote` selects the display classification of error
/// previews (`remote_error_preview`) instead of a second strip pass
/// after the fact. Prompt previews are the user's own verbatim text
/// and terminal result summaries are the worker's user-facing report —
/// both pass through for either audience exactly like the full
/// `worker/list` already sent them, so a summary's intentional paths
/// survive untouched. Local rows keep the complete error diagnostic,
/// paths and all.
pub(crate) fn worker_row(record: &WorkTaskRecord, remote: bool) -> wire::WorkerRow {
    let terminal = !matches!(
        record.status,
        WorkTaskStatus::Pending | WorkTaskStatus::Running
    );
    let result = terminal
        .then(|| {
            record
                .last_result
                .as_ref()
                .map(|result| preview(&result.summary))
                .or_else(|| {
                    record.last_error.as_deref().map(|error| {
                        if remote {
                            preview(&remote_error_preview(error))
                        } else {
                            preview(error)
                        }
                    })
                })
        })
        .flatten();
    wire::WorkerRow {
        task_id: record.task_id.clone(),
        profile: record.request.worker_profile.clone(),
        status: task_status(&record.status),
        created_at_ms: record.created_at_ms,
        updated_at_ms: record.updated_at_ms,
        prompt_preview: preview(&record.request.prompt),
        result,
    }
}

pub(crate) fn task_summary(record: &WorkTaskRecord) -> wire::TaskSummary {
    wire::TaskSummary {
        task_id: record.task_id.clone(),
        profile: record.request.worker_profile.clone(),
        status: task_status(&record.status),
        attempt: record.attempt,
        created_at_ms: record.created_at_ms,
        updated_at_ms: record.updated_at_ms,
        prompt: record.request.prompt.clone(),
        result: record.last_result.as_ref().map(work_result),
        last_error: record.last_error.clone(),
        candidate: candidate(&record.candidate),
    }
}

fn encode(record: &impl serde::Serialize) -> Result<serde_json::Value, String> {
    serde_json::to_value(record).map_err(|error| error.to_string())
}

pub(crate) fn task_detail(record: &WorkTaskRecord) -> Result<wire::TaskDetail, String> {
    use crate::worker::task::BackendState;
    let (backend, event_log) = match record.backend() {
        Some(BackendState::Pi(pi)) => (
            wire::BackendRecord::Pi {
                record: encode(pi)?,
            },
            pi.event_log.clone(),
        ),
        Some(BackendState::Claude(claude)) => (
            wire::BackendRecord::ClaudeCode {
                record: encode(claude)?,
            },
            claude.event_log.clone(),
        ),
        Some(BackendState::Codex(codex)) => (
            wire::BackendRecord::Codex {
                record: encode(codex)?,
            },
            codex.event_log.clone(),
        ),
        Some(BackendState::Antigravity(antigravity)) => (
            wire::BackendRecord::Antigravity {
                record: encode(antigravity)?,
            },
            antigravity.event_log.clone(),
        ),
        Some(BackendState::Generic(generic)) => (
            wire::BackendRecord::GenericAgent {
                record: encode(generic)?,
            },
            generic.event_log.clone(),
        ),
        Some(BackendState::Grok(grok)) => (
            wire::BackendRecord::Grok {
                record: encode(grok)?,
            },
            grok.event_log.clone(),
        ),
        None => (wire::BackendRecord::None, None),
    };
    Ok(wire::TaskDetail {
        summary: task_summary(record),
        session_id: record.session_id.clone(),
        cwd: Some(path_text(&record.request.cwd)),
        worktree_path: record.checkout.path.as_deref().map(path_text),
        event_log: event_log.as_deref().map(path_text),
        backend,
    })
}
