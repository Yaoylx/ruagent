use super::event::{HostEvent, MessageId};
use super::undo::UndoOffer;
use crate::config::ModelIdentity;
use crate::context::ContextStatusSummary;
use crate::context::working_state::WorkingState;
use crate::event::AgentEventKind;
use crate::model::{ModelProgress, ModelTextKind};
use crate::worker::WorkerEvent;
use crate::worker::activity::WorkerActivity;

#[derive(Clone, Debug)]
pub(crate) struct PartialMessage {
    pub(crate) message_id: MessageId,
    pub(crate) kind: ModelTextKind,
    pub(crate) text: String,
    /// Completed in place: the message stays where it first appeared,
    /// only its state changes.
    pub(crate) completed: bool,
    /// The persisted record this completion is the display of (from the
    /// producer's post-commit completion). Clients dedupe the history
    /// row of the SAME record against this row by id, never by text.
    pub(crate) source_message_id: Option<u64>,
}

#[derive(Clone, Debug)]
pub(crate) struct ActiveTurn {
    pub(crate) turn_id: u64,
    pub(crate) text: String,
    pub(crate) started_at_ms: u64,
    /// Who the input is attributed to (§3.2); reconnecting clients see
    /// the same attribution as the live events carried.
    pub(crate) origin: super::event::TurnOrigin,
    /// `last_message_id` captured when the turn started: the turn's own
    /// input — committed before its first request — is the very next
    /// persisted message id. Clients verify a history user row at
    /// `before + 1` before dropping the live prompt row, never matching
    /// by text (same-text consecutive turns stay distinct).
    pub(crate) before_message_id: Option<u64>,
    pub(crate) step: Option<usize>,
    pub(crate) stop_requested: bool,
    pub(crate) partial: Vec<PartialMessage>,
    /// The retry wait in effect: set by `RetryScheduled`, cleared by any
    /// other model progress or the turn's end.
    pub(crate) retry: Option<RetryProjection>,
}

#[derive(Clone, Debug)]
pub(crate) struct RetryProjection {
    pub(crate) attempt: u32,
    pub(crate) max_attempts: u32,
    pub(crate) delay_ms: u64,
    pub(crate) deadline_ms: u64,
    pub(crate) reason: crate::model::RetryReason,
}

#[derive(Clone, Debug)]
pub(crate) struct WorkerSnapshot {
    /// The shared transition-table row: id, address, phase and pending
    /// questions are one fact, updated by one function.
    pub(crate) track: crate::worker::activity::WorkerTrack,
    /// Bounded by `ACTIVITY_BYTES`; the full record is the task's event log.
    pub(crate) activity: WorkerActivity,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum HostStatus {
    #[default]
    Running,
    Closing,
    Closed,
    Failed(String),
}

/// The live state a client needs when it attaches mid-session. Every field
/// is derived from published events, so a snapshot equals what a client
/// accumulates from the same events. History is read separately from
/// context.json.
#[derive(Clone, Debug, Default)]
pub(crate) struct Snapshot {
    pub(crate) active_turn: Option<ActiveTurn>,
    pub(crate) workers: Vec<WorkerSnapshot>,
    pub(crate) context: Option<ContextStatusSummary>,
    pub(crate) working_state: Option<WorkingState>,
    pub(crate) model: Option<ModelIdentity>,
    /// Label of the running worker management operation.
    pub(crate) admin: Option<String>,
    /// Identity of the running worker management operation.
    pub(crate) admin_op_id: Option<String>,
    pub(crate) status: HostStatus,
    /// Whether the latest finished turn can be undone.
    pub(crate) undo: Option<UndoOffer>,
}

impl Snapshot {
    pub(crate) fn apply(&mut self, event: &HostEvent) {
        match event {
            HostEvent::TurnStarted {
                turn_id,
                text,
                started_at_ms,
                before_message_id,
                origin,
            } => {
                self.active_turn = Some(ActiveTurn {
                    turn_id: *turn_id,
                    text: text.clone(),
                    started_at_ms: *started_at_ms,
                    before_message_id: *before_message_id,
                    origin: *origin,
                    step: None,
                    stop_requested: false,
                    partial: Vec::new(),
                    retry: None,
                });
                self.undo = None;
            }
            HostEvent::StopRequested { .. } => {
                if let Some(turn) = self.active_turn.as_mut() {
                    turn.stop_requested = true;
                }
            }
            HostEvent::TurnEnded { turn_id, undo, .. } => {
                self.active_turn = None;
                self.undo = undo.as_ref().map(|verdict| UndoOffer {
                    turn_id: *turn_id,
                    verdict: verdict.clone(),
                });
            }
            HostEvent::UndoChanged(offer) => self.undo = offer.clone(),
            HostEvent::TurnUndone { .. } => self.undo = None,
            HostEvent::Agent { event, .. } => {
                if let Some(turn) = self.active_turn.as_mut()
                    && matches!(event.kind, AgentEventKind::StepStarted)
                {
                    turn.step = event.step;
                }
            }
            HostEvent::Progress {
                message_id: Some(message_id),
                progress,
            } => self.apply_progress(message_id, progress),
            HostEvent::Progress {
                message_id: None,
                progress:
                    ModelProgress::RetryScheduled {
                        attempt,
                        max_attempts,
                        delay_ms,
                        deadline_ms,
                        reason,
                        discard_ids,
                    },
            } => {
                // Atomic with the announcement: the failed attempt's
                // uncommitted rows leave the projection, so a snapshot
                // taken from here never resurrects them.
                if let Some(turn) = self.active_turn.as_mut() {
                    turn.partial.retain(|partial| {
                        !discard_ids
                            .iter()
                            .any(|id| *id == partial.message_id.to_string())
                    });
                    turn.retry = Some(RetryProjection {
                        attempt: *attempt,
                        max_attempts: *max_attempts,
                        delay_ms: *delay_ms,
                        deadline_ms: *deadline_ms,
                        reason: *reason,
                    });
                }
            }
            HostEvent::Progress {
                message_id: None,
                progress,
            } => {
                // Any other model progress — the redispatch's `Waiting`,
                // a new response's `Started`, the terminal failure — ends
                // the retry wait; it never lingers.
                if !matches!(progress, ModelProgress::RetryScheduled { .. })
                    && let Some(turn) = self.active_turn.as_mut()
                {
                    turn.retry = None;
                }
            }
            HostEvent::Worker(worker) => self.apply_worker(worker),
            HostEvent::ContextStatus(status) => self.context = Some(status.clone()),
            HostEvent::WorkingStateChanged(state) => self.working_state = Some(state.clone()),
            HostEvent::ModelChanged(identity) => self.model = Some(identity.clone()),
            HostEvent::AdminStarted { op_id, label } => {
                self.admin = Some(label.clone());
                self.admin_op_id = Some(op_id.clone());
            }
            HostEvent::AdminFinished(_) => {
                self.admin = None;
                self.admin_op_id = None;
            }
            HostEvent::Closing => self.status = HostStatus::Closing,
            HostEvent::Closed => {
                self.active_turn = None;
                self.admin = None;
                self.admin_op_id = None;
                self.status = HostStatus::Closed;
            }
            HostEvent::Failed(message) => self.status = HostStatus::Failed(message.clone()),
            HostEvent::MemoryNotice { .. }
            | HostEvent::Notice(_)
            | HostEvent::StopVerdict { .. }
            | HostEvent::Recovered(_)
            | HostEvent::Resync { .. } => {}
        }
    }

    fn apply_progress(&mut self, message_id: &MessageId, progress: &ModelProgress) {
        let Some(turn) = self.active_turn.as_mut() else {
            return;
        };
        match progress {
            ModelProgress::TextDelta { kind, delta, .. } => {
                match turn
                    .partial
                    .iter_mut()
                    .find(|partial| &partial.message_id == message_id)
                {
                    Some(partial) => partial.text.push_str(delta),
                    None => turn.partial.push(PartialMessage {
                        message_id: message_id.clone(),
                        kind: *kind,
                        text: delta.clone(),
                        completed: false,
                        source_message_id: None,
                    }),
                }
            }
            ModelProgress::MessageCompleted {
                kind,
                text,
                source_message_id,
            } => {
                // In-place upsert: a completion never moves the row to
                // the tail — first appearance sets the position.
                match turn
                    .partial
                    .iter_mut()
                    .find(|partial| &partial.message_id == message_id)
                {
                    Some(partial) => {
                        partial.kind = *kind;
                        partial.text = text.clone();
                        partial.completed = true;
                        partial.source_message_id = *source_message_id;
                    }
                    None => turn.partial.push(PartialMessage {
                        message_id: message_id.clone(),
                        kind: *kind,
                        text: text.clone(),
                        completed: true,
                        source_message_id: *source_message_id,
                    }),
                }
            }
            _ => {}
        }
    }

    fn worker(&mut self, task_id: &str) -> Option<&mut WorkerSnapshot> {
        self.workers
            .iter_mut()
            .rev()
            .find(|worker| worker.track.task_id == task_id)
    }

    fn apply_worker(&mut self, event: &WorkerEvent) {
        match event {
            WorkerEvent::Queued { task_id, .. } => self.workers.push(WorkerSnapshot {
                track: crate::worker::activity::WorkerTrack::new(task_id.clone()),
                activity: WorkerActivity::default(),
            }),
            WorkerEvent::Snapshot(entries) => {
                // A client-side rebuild event — never produced by a live
                // host; if one arrived it is the table's authoritative
                // replacement.
                self.workers = entries
                    .iter()
                    .map(|entry| WorkerSnapshot {
                        track: crate::worker::activity::WorkerTrack {
                            task_id: entry.task_id.clone(),
                            address: entry.address.clone(),
                            phase: entry.phase,
                            pending_questions: entry.pending_questions.clone(),
                        },
                        activity: entry.activity.clone(),
                    })
                    .collect();
            }
            _ => {
                let task_id = event_task_id(event);
                let Some(task_id) = task_id else { return };
                if let Some(worker) = self.worker(task_id) {
                    worker.track.apply(event);
                }
                // Activity accumulates per worker regardless of the
                // phase answer — a late frame still extends the record.
                if matches!(
                    event,
                    WorkerEvent::ActivityDelta { .. }
                        | WorkerEvent::ThinkingDelta { .. }
                        | WorkerEvent::Tool { .. }
                        | WorkerEvent::Activity { .. }
                ) && let Some(worker) = self.worker(task_id)
                {
                    worker.activity.apply(event);
                }
            }
        }
    }
}

/// The task id a worker event addresses, for every event that carries
/// one directly or through its address.
fn event_task_id(event: &WorkerEvent) -> Option<&str> {
    match event {
        WorkerEvent::ControlReady { address } => Some(&address.task_id),
        WorkerEvent::InputRequested { address, .. }
        | WorkerEvent::InputResolved { address, .. } => Some(&address.task_id),
        WorkerEvent::Started { task_id, .. }
        | WorkerEvent::ActivityDelta { task_id, .. }
        | WorkerEvent::ThinkingDelta { task_id, .. }
        | WorkerEvent::Tool { task_id, .. }
        | WorkerEvent::Activity { task_id, .. }
        | WorkerEvent::Finished { task_id, .. }
        | WorkerEvent::Failed { task_id, .. } => Some(task_id),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::MessageId;
    use crate::model::RetryReason;

    fn id(index: usize) -> MessageId {
        MessageId {
            run_id: "run".into(),
            turn_id: 1,
            step: 1,
            index,
        }
    }

    fn delta(message_id: &MessageId, text: &str) -> HostEvent {
        HostEvent::Progress {
            message_id: Some(message_id.clone()),
            progress: ModelProgress::TextDelta {
                kind: ModelTextKind::Answer,
                delta: text.into(),
                block: None,
            },
        }
    }

    fn turn_started() -> HostEvent {
        HostEvent::TurnStarted {
            turn_id: 1,
            text: "hi".into(),
            started_at_ms: 0,
            before_message_id: None,
            origin: crate::host::TurnOrigin::UserInput,
        }
    }

    /// T10 (kernel side): the retry announcement atomically drops exactly
    /// the failed attempt's uncommitted rows; committed rows of earlier
    /// steps stay; any later progress clears the wait so a snapshot never
    /// shows a stale retrying state.
    #[test]
    fn t10_retry_discards_uncommitted_rows_and_the_wait_clears() {
        let mut snapshot = Snapshot::default();
        snapshot.apply(&turn_started());
        // Row 0: a COMPLETED row of the previous step (committed, carries
        // its source) — never discardable. Rows 1 and 2: the current
        // attempt's unconfirmed partials.
        snapshot.apply(&HostEvent::Progress {
            message_id: Some(id(0)),
            progress: ModelProgress::MessageCompleted {
                kind: ModelTextKind::Answer,
                text: "earlier committed step".into(),
                source_message_id: Some(3),
            },
        });
        snapshot.apply(&delta(&id(1), "half"));
        snapshot.apply(&delta(&id(2), "frag"));
        snapshot.apply(&HostEvent::Progress {
            message_id: None,
            progress: ModelProgress::RetryScheduled {
                attempt: 2,
                max_attempts: 8,
                delay_ms: 5,
                deadline_ms: 1_000,
                reason: RetryReason::Transport,
                discard_ids: vec![id(1).to_string(), id(2).to_string()],
            },
        });
        let turn = snapshot.active_turn.as_ref().expect("turn active");
        let remaining: Vec<usize> = turn
            .partial
            .iter()
            .map(|row| row.message_id.index)
            .collect();
        assert_eq!(remaining, vec![0], "only the committed row survives");
        assert!(turn.partial[0].completed);
        assert_eq!(turn.partial[0].source_message_id, Some(3));
        let retry = turn.retry.as_ref().expect("the wait is in the projection");
        assert_eq!((retry.attempt, retry.max_attempts), (2, 8));
        // The redispatch's Waiting (message_id None) ends the retry state.
        snapshot.apply(&HostEvent::Progress {
            message_id: None,
            progress: ModelProgress::Waiting { elapsed_secs: 0 },
        });
        assert!(
            snapshot.active_turn.as_ref().unwrap().retry.is_none(),
            "any later progress clears the wait"
        );
    }

    /// Q&A state machine (stage-3 recheck): requested question waits,
    /// activity during the wait does not end it, the last answer returns
    /// the worker to working, and terminal states never resurrect.
    #[test]
    fn worker_qa_state_machine_is_exact() {
        use crate::worker::WorkerEvent;
        use crate::worker::runtime::{WorkerAddress, WorkerQuestion};

        let address = WorkerAddress {
            task_id: "t".into(),
            generation: uuid::Uuid::new_v4(),
        };
        let question = WorkerQuestion {
            instance: crate::worker::runtime::mint_question_instance(),
            request_id: "q1".into(),
            method: "_pi/input".into(),
            title: "input?".into(),
            details: serde_json::json!({}),
        };
        let worker_event = |event: WorkerEvent| HostEvent::Worker(event);
        let activity = || {
            worker_event(WorkerEvent::ActivityDelta {
                task_id: "t".into(),
                text: "working on it".into(),
            })
        };

        let mut snapshot = Snapshot::default();
        snapshot.apply(&worker_event(WorkerEvent::Queued {
            task_id: "t".into(),
            delegation_prompt: "do it".into(),
            resumed_from: None,
        }));
        snapshot.apply(&worker_event(WorkerEvent::ControlReady {
            address: address.clone(),
        }));
        snapshot.apply(&worker_event(WorkerEvent::Started {
            task_id: "t".into(),
            session_id: "s".into(),
        }));
        use crate::worker::activity::WorkerPhase;
        let track_of = |snapshot: &Snapshot| {
            snapshot
                .workers
                .iter()
                .find(|worker| worker.track.task_id == "t")
                .map(|worker| worker.track.clone())
        };
        assert_eq!(track_of(&snapshot).unwrap().phase, WorkerPhase::Running);
        snapshot.apply(&activity());
        assert_eq!(track_of(&snapshot).unwrap().phase, WorkerPhase::Working);

        snapshot.apply(&worker_event(WorkerEvent::InputRequested {
            address: address.clone(),
            question: question.clone(),
        }));
        assert!(
            track_of(&snapshot).unwrap().waiting(),
            "the open question marks the worker waiting"
        );
        // Activity while the question is open does NOT end the wait.
        snapshot.apply(&activity());
        assert!(
            track_of(&snapshot).unwrap().waiting(),
            "an unanswered question keeps the worker waiting"
        );
        snapshot.apply(&worker_event(WorkerEvent::InputResolved {
            address: address.clone(),
            request_id: "q1".into(),
        }));
        let resolved = track_of(&snapshot).unwrap();
        assert!(
            !resolved.waiting() && resolved.phase == WorkerPhase::Working,
            "the last answer returns the worker to work"
        );

        // Terminal states never resurrect on later activity.
        let mut failed = Snapshot::default();
        failed.apply(&worker_event(WorkerEvent::Queued {
            task_id: "t".into(),
            delegation_prompt: "do it".into(),
            resumed_from: None,
        }));
        failed.apply(&worker_event(WorkerEvent::Failed {
            task_id: "t".into(),
            error: "boom".into(),
        }));
        let failed_phase = |snapshot: &Snapshot| {
            snapshot
                .workers
                .iter()
                .find(|worker| worker.track.task_id == "t")
                .map(|worker| worker.track.phase)
        };
        failed.apply(&activity());
        assert_eq!(
            failed_phase(&failed),
            Some(crate::worker::activity::WorkerPhase::Error),
            "a failed worker never comes back to working"
        );
    }
}
