//! Undoing the latest turn: the state a turn began from is kept in memory,
//! and `undo_last_turn` writes it back over context.json.

use super::error::HostError;
use super::event::{HostEvent, TurnEnd, TurnFacts};
use super::hub::publish_context_facts;
use super::session::{Busy, SessionHost};
use crate::context::ContextState;
use crate::event::TurnOutcome;
use crate::locked;
use std::collections::BTreeSet;

/// Why the latest turn cannot be undone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UndoRefusal {
    NothingToUndo,
    /// The model answered without the user stopping it.
    Completed,
    /// A worker received a task message during the turn; its work is not
    /// part of the context file.
    WorkerWorked(Vec<String>),
    /// An entry was written to the memory directory during the turn, and it
    /// cites messages by id; undoing would reuse those ids.
    MemoryWritten,
    /// context.json was rewritten after the turn ended.
    ContextChanged,
    /// The client's pinned target is not the turn the undo point belongs
    /// to: another turn started or finished since the offer was read.
    /// Refused before any side effect.
    TurnChanged,
}

impl std::fmt::Display for UndoRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NothingToUndo => formatter.write_str("没有可撤回的回合"),
            Self::Completed => formatter.write_str("回合已正常完成，不能撤回"),
            Self::WorkerWorked(tasks) => write!(
                formatter,
                "回合里 worker 已经收到任务并工作过，不能撤回（任务：{}）",
                tasks.join("、")
            ),
            Self::MemoryWritten => {
                formatter.write_str("回合里已经写入了记忆条目，条目引用了这些消息，不能撤回")
            }
            Self::ContextChanged => formatter
                .write_str("回合结束后上下文又被改写过（例如 /clear 或 worker 操作），不能撤回"),
            Self::TurnChanged => formatter.write_str(
                "撤回目标已不是当前可撤回的回合（期间有新的回合开始或完成），没有撤回任何内容",
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UndoVerdict {
    Available,
    Refused(UndoRefusal),
}

/// The verdict on the turn `turn_id`, as clients show it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UndoOffer {
    pub(crate) turn_id: u64,
    pub(crate) verdict: UndoVerdict,
}

/// What the latest turn began from, and what its end decided.
pub(super) struct UndoPoint {
    turn_id: u64,
    text: String,
    state: ContextState,
    history_len: usize,
    /// Task ids that had received a task message before the turn.
    prompted_before: BTreeSet<String>,
    /// Set when the turn ends; `None` while it runs.
    ended: Option<UndoEnded>,
}

struct UndoEnded {
    verdict: UndoVerdict,
    source_wire: Option<String>,
    messages: Option<(u64, u64)>,
}

/// What `undo_last_turn` undid.
pub(crate) struct UndoReport {
    pub(crate) turn_id: u64,
    pub(crate) text: String,
    pub(crate) messages: Option<(u64, u64)>,
}

/// Whether a turn that ended as `end` can be undone. A turn the model
/// answered in full is only undoable if the user had asked to stop it (the
/// stop does not interrupt a request in flight); a refusal, a failure and a
/// stop always are. Workers and memory writes outlive the context file, so
/// they rule it out.
pub(super) fn decide(
    end: &TurnEnd,
    facts: Option<&TurnFacts>,
    stop_requested: bool,
    worked: Vec<String>,
    memory_written: bool,
) -> UndoVerdict {
    let refused_by_model = facts.is_some_and(|facts| matches!(facts.outcome, TurnOutcome::Refused));
    if matches!(end, TurnEnd::Completed) && !refused_by_model && !stop_requested {
        UndoVerdict::Refused(UndoRefusal::Completed)
    } else if !worked.is_empty() {
        UndoVerdict::Refused(UndoRefusal::WorkerWorked(worked))
    } else if memory_written {
        UndoVerdict::Refused(UndoRefusal::MemoryWritten)
    } else {
        UndoVerdict::Available
    }
}

impl UndoPoint {
    pub(super) fn begin(
        turn_id: u64,
        text: String,
        state: ContextState,
        history_len: usize,
        prompted_before: BTreeSet<String>,
    ) -> Self {
        Self {
            turn_id,
            text,
            state,
            history_len,
            prompted_before,
            ended: None,
        }
    }
}

impl SessionHost {
    /// Keeps the latest turn's starting point, replacing the previous one.
    pub(super) fn begin_undo_point(&self, point: UndoPoint) {
        *locked(&self.0.undo) = Some(point);
    }

    /// Decides whether the turn that just ended can be undone. `stop_requested`
    /// is the stop flag as the turn left it.
    pub(super) fn end_undo_point(
        &self,
        turn_id: u64,
        end: &TurnEnd,
        facts: Option<&TurnFacts>,
        stop_requested: bool,
        messages: Option<(u64, u64)>,
    ) -> UndoVerdict {
        let mut slot = locked(&self.0.undo);
        let Some(point) = slot.as_mut().filter(|point| point.turn_id == turn_id) else {
            return UndoVerdict::Refused(UndoRefusal::NothingToUndo);
        };
        let prompted: Vec<String> = self
            .0
            .hub
            .prompted_tasks()
            .difference(&point.prompted_before)
            .cloned()
            .collect();
        let (memory_written, source_wire) = {
            let mut context = locked(&self.0.context);
            (context.take_memory_written(), context.source_wire())
        };
        let verdict = decide(end, facts, stop_requested, prompted, memory_written);
        point.ended = Some(UndoEnded {
            verdict: verdict.clone(),
            source_wire,
            messages,
        });
        verdict
    }

    /// The turn task failed: nothing to go back to.
    pub(super) fn drop_undo_point(&self) {
        *locked(&self.0.undo) = None;
    }

    /// Forgets the starting point (the conversation was cleared) and tells
    /// clients there is nothing to undo.
    pub(super) fn forget_undo_point(&self) {
        if locked(&self.0.undo).take().is_some() {
            self.0.hub.publish(HostEvent::UndoChanged(None));
        }
    }

    /// After an operation that may have rewritten context.json: an offer
    /// that was available becomes `ContextChanged`.
    pub(super) fn reassess_undo_point(&self) {
        let changed = {
            let mut slot = locked(&self.0.undo);
            let Some(ended) = slot.as_mut().and_then(|point| {
                let turn_id = point.turn_id;
                point.ended.as_mut().map(|ended| (turn_id, ended))
            }) else {
                return;
            };
            let (turn_id, ended) = ended;
            if ended.verdict != UndoVerdict::Available
                || ended.source_wire == locked(&self.0.context).source_wire()
            {
                return;
            }
            ended.verdict = UndoVerdict::Refused(UndoRefusal::ContextChanged);
            UndoOffer {
                turn_id,
                verdict: ended.verdict.clone(),
            }
        };
        self.0.hub.publish(HostEvent::UndoChanged(Some(changed)));
    }

    /// Goes back to before the latest turn: context.json is rewritten from
    /// the state the turn began with, the in-memory history is cut to its
    /// length then, and clients are told. A refused or failed undo changes
    /// nothing. A save whose rename already published the restore but
    /// failed to sync its directory (`SaveFailure.published`) is completed
    /// in memory too, because the file is already rewritten, and clients
    /// get a `Notice` with the error.
    pub(crate) fn undo_last_turn(&self) -> Result<UndoReport, HostError> {
        self.undo_turn(None)
    }

    /// `undo_last_turn` with an optional pinned target: when `target` is
    /// given, it must be the exact turn the current undo point belongs to,
    /// verified inside the undo lock before anything is rewritten. A
    /// mismatch refuses with `TurnChanged` and changes nothing — the
    /// desktop pins the undo to the exact offer it confirmed so a turn
    /// that started or finished on any device in the confirm window is
    /// never silently undone in its place.
    pub(crate) fn undo_turn(&self, target: Option<u64>) -> Result<UndoReport, HostError> {
        self.claim_admin()?;
        let result = self.undo_claimed(target);
        self.end_busy(Busy::Idle);
        result
    }

    fn undo_claimed(&self, target: Option<u64>) -> Result<UndoReport, HostError> {
        let mut slot = locked(&self.0.undo);
        let point = slot
            .as_ref()
            .ok_or(HostError::UndoRefused(UndoRefusal::NothingToUndo))?;
        let ended = point
            .ended
            .as_ref()
            .ok_or(HostError::UndoRefused(UndoRefusal::NothingToUndo))?;
        if target.is_some_and(|target| target != point.turn_id) {
            return Err(HostError::UndoRefused(UndoRefusal::TurnChanged));
        }
        if let UndoVerdict::Refused(refusal) = &ended.verdict {
            return Err(HostError::UndoRefused(refusal.clone()));
        }
        let mut idle = locked(&self.0.idle);
        let idle = idle.as_mut().ok_or(HostError::Failed)?;
        let restored = {
            let mut context = locked(&self.0.context);
            if context.source_wire() != ended.source_wire {
                return Err(HostError::UndoRefused(UndoRefusal::ContextChanged));
            }
            context.restore_and_persist(&point.state)
        };
        // Decided by the typed `published` flag, never by error text or
        // hashes: a published file already holds the restored bytes (even
        // byte-identical ones), so the undo completes in memory with a
        // Notice; an unpublished failure refuses the undo and keeps the
        // point for a retry.
        let failure = match restored {
            Ok(()) => None,
            Err(failure) if failure.published() => Some(failure.error.clone()),
            Err(failure) => {
                return Err(HostError::Other(failure.error.to_string()));
            }
        };
        idle.history.truncate(point.history_len);
        let report = UndoReport {
            turn_id: point.turn_id,
            text: point.text.clone(),
            messages: ended.messages,
        };
        *slot = None;
        drop(slot);
        if let Err(error) =
            publish_context_facts(&self.0.hub, &self.0.context, &self.0.seen, true, true, true)
        {
            self.0.hub.publish(HostEvent::Notice(format!(
                "context status unavailable: {error}"
            )));
        }
        self.0.hub.publish(HostEvent::TurnUndone {
            turn_id: report.turn_id,
            text: report.text.clone(),
            messages: report.messages,
        });
        if let Some(error) = failure {
            self.0.hub.publish(HostEvent::Notice(format!(
                "undo: {error}; the context file was already rewritten, so the turn is undone"
            )));
        }
        Ok(report)
    }
}

impl SessionHost {
    /// Test-only undo bookkeeping exactly as `start_turn` performs it:
    /// the point opens on the current state, so tests can drive a real
    /// dispatch through the host's shared context and then undo.
    #[cfg(test)]
    pub(crate) fn test_begin_undo_point(&self, turn_id: u64) -> bool {
        let point = {
            let context = locked(&self.0.context);
            let history_len = locked(&self.0.idle)
                .as_ref()
                .map_or(0, |idle| idle.history.len());
            UndoPoint::begin(
                turn_id,
                format!("text of turn {turn_id}"),
                context.snapshot_state(),
                history_len,
                self.0.hub.prompted_tasks(),
            )
        };
        self.begin_undo_point(point);
        true
    }

    /// Test-only: ends the open point as a stopped (undoable) turn.
    #[cfg(test)]
    pub(crate) fn test_end_undo_point_stopped(&self, turn_id: u64) {
        let verdict = self.end_undo_point(turn_id, &TurnEnd::StoppedByUser, None, true, None);
        assert_eq!(verdict, UndoVerdict::Available);
    }

    /// Test-only: ends the open point and returns the verdict the real
    /// decision produced — tests that deliberately make a turn
    /// un-undoable (memory writes, worker edits) assert on it.
    #[cfg(test)]
    pub(crate) fn test_end_undo_point(&self, turn_id: u64) -> UndoVerdict {
        self.end_undo_point(turn_id, &TurnEnd::StoppedByUser, None, true, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locked;

    /// Builds a real undo point the way `start_turn` does, then ends it
    /// as a stopped turn — undoable — without any model or network.
    fn prepare_undoable_point(host: &SessionHost, turn_id: u64) {
        let point = {
            let context = locked(&host.0.context);
            let history_len = locked(&host.0.idle)
                .as_ref()
                .map_or(0, |idle| idle.history.len());
            UndoPoint::begin(
                turn_id,
                format!("text of turn {turn_id}"),
                context.snapshot_state(),
                history_len,
                host.0.hub.prompted_tasks(),
            )
        };
        host.begin_undo_point(point);
        let verdict = host.end_undo_point(turn_id, &TurnEnd::StoppedByUser, None, true, None);
        assert_eq!(verdict, UndoVerdict::Available);
    }

    /// The split form of `prepare_undoable_point`: the point begins,
    /// `write` appends the turn's real messages, then the point ends as
    /// a stopped (undoable) turn — exactly what a real turn does to the
    /// undo bookkeeping.
    fn prepare_with_messages(host: &SessionHost, turn_id: u64, write: impl FnOnce(&SessionHost)) {
        let point = {
            let context = locked(&host.0.context);
            let history_len = locked(&host.0.idle)
                .as_ref()
                .map_or(0, |idle| idle.history.len());
            UndoPoint::begin(
                turn_id,
                format!("text of turn {turn_id}"),
                context.snapshot_state(),
                history_len,
                host.0.hub.prompted_tasks(),
            )
        };
        host.begin_undo_point(point);
        write(host);
        let verdict = host.end_undo_point(turn_id, &TurnEnd::StoppedByUser, None, true, None);
        assert_eq!(verdict, UndoVerdict::Available);
    }

    /// A real user message appended through the host's context, like the
    /// turn's own input.
    fn append_user(host: &SessionHost, text: &str) {
        let canonical = crate::context::exchange::canonical_from_messages(
            &[crate::context::exchange::Message {
                role: crate::context::exchange::Role::User,
                content: crate::context::exchange::MessageContent::Text(text.into()),
            }],
            0,
        )
        .unwrap();
        locked(&host.0.context)
            .append_output(&canonical, None)
            .unwrap();
    }

    fn context_json(host: &SessionHost) -> std::path::PathBuf {
        host.0
            .paths
            .session_dir(&host.0.project, host.session_id())
            .join("context.json")
    }

    fn message_count(host: &SessionHost) -> usize {
        locked(&host.0.context).loaded_state().messages().len()
    }

    /// C3a: the restore write publishes but its directory sync fails —
    /// the undo still completes (the file already holds the restored
    /// bytes), memory and file agree, and the point is consumed: a
    /// second undo refuses with NothingToUndo.
    #[tokio::test]
    async fn published_restore_completes_the_undo_and_consumes_the_point() {
        let fixture = crate::host::session::tests::test_host();
        let host = fixture.host.clone();
        prepare_with_messages(&host, 3, |host| append_user(host, "turn input"));
        let before = message_count(&host) - 1;
        crate::persist::arm_atomic_fail(&context_json(&host), false, true);
        host.undo_last_turn()
            .expect("a published restore still completes the undo");
        assert_eq!(
            message_count(&host),
            before,
            "memory must be the pre-turn state"
        );
        let file = crate::context::ContextState::load(&context_json(&host)).unwrap();
        assert_eq!(file.messages().len(), before, "the file holds the restore");
        assert_eq!(
            crate::host::project_history(locked(&host.0.context).loaded_state(), None, 100),
            crate::host::project_history(&file, None, 100),
            "memory and file diverge after the published restore"
        );
        let second = match host.undo_last_turn() {
            Err(error) => error,
            Ok(_) => panic!("the point is consumed: a second undo must refuse"),
        };
        assert!(matches!(
            second,
            HostError::UndoRefused(UndoRefusal::NothingToUndo)
        ));
    }

    /// C3b: the restored bytes are IDENTICAL to the file's — same-bytes
    /// publication is still publication. The typed flag decides: the
    /// undo completes and the point is consumed, where a hash comparison
    /// would misjudge this as unpublished.
    #[tokio::test]
    async fn same_bytes_published_restore_still_consumes_the_point() {
        let fixture = crate::host::session::tests::test_host();
        let host = fixture.host.clone();
        // Persist real content first: the restore must write bytes
        // IDENTICAL to an existing file — with an empty session there is
        // no file at all and the same-bytes case cannot exist.
        append_user(&host, "pre-turn content");
        prepare_undoable_point(&host, 4);
        // The committed-with-secondary-error shape: the journal commit
        // itself is durable; the index rename succeeded but its
        // directory sync failed — the restore is published either way
        // and the point is consumed exactly once.
        crate::persist::arm_atomic_fail(
            &crate::context::last_message::index_path(&context_json(&host)),
            false,
            true,
        );
        host.undo_last_turn()
            .expect("same bytes or not, the restore was published");
        let second = match host.undo_last_turn() {
            Err(error) => error,
            Ok(_) => panic!("the point is consumed: a second undo must refuse"),
        };
        assert!(matches!(
            second,
            HostError::UndoRefused(UndoRefusal::NothingToUndo)
        ));
    }

    /// C3c: the rename itself fails on a marker-carrying path — nothing
    /// was published, so the undo is refused with HostError::Other, memory
    /// and file are unchanged, and the point SURVIVES: a retry without
    /// the fault succeeds. Error-text matching would misjudge this path
    /// as published and wrongly consume the point.
    #[tokio::test]
    async fn unpublished_restore_on_marker_path_keeps_the_point() {
        let root =
            std::env::temp_dir().join(format!("source_committed=true-{}", uuid::Uuid::new_v4()));
        let fixture = crate::host::session::tests::test_host_in(root);
        let host = fixture.host.clone();
        prepare_with_messages(&host, 6, |host| append_user(host, "turn input"));
        let count = message_count(&host);
        let journal = context_json(&host).with_extension("journal");
        let bytes_before = std::fs::read(&journal).unwrap();
        // The commit write itself fails before the commit frame can
        // exist: the textbook NotCommitted outcome of the journal.
        crate::context::journal::arm_journal_fault(
            context_json(&host).parent().unwrap(),
            crate::context::journal::JournalFault::WriteFail { after_bytes: 0 },
        );
        let first = match host.undo_last_turn() {
            Err(error) => error,
            Ok(_) => panic!("an unpublished restore must refuse the undo"),
        };
        assert!(matches!(first, HostError::Other(_)), "{first:?}");
        assert_eq!(message_count(&host), count, "memory must not move");
        assert_eq!(
            std::fs::read(&journal).unwrap(),
            bytes_before,
            "the file must not move"
        );
        host.undo_last_turn()
            .expect("the undo point survives the failed first attempt");
    }

    /// U1 (stage5): working-state changes made inside the turn are gone
    /// after the undo — memory and the reloaded file both hold the
    /// pre-turn state.
    #[tokio::test]
    async fn undo_restores_the_working_state_in_memory_and_on_disk() {
        use crate::context::working_state::{TodoUpdate, WorkingStateUpdate};
        let fixture = crate::host::session::tests::test_host();
        let host = fixture.host.clone();
        // A real pre-turn working state so the restore is meaningful.
        {
            let mut context = locked(&host.0.context);
            context
                .update_working_state(WorkingStateUpdate {
                    goal: Some("pre-turn goal".into()),
                    notes: None,
                    todos: Some(vec![TodoUpdate {
                        id: Some("pre-turn-todo".into()),
                        body: Some("pre-turn body".into()),
                        status: None,
                        before_delivery: None,
                    }]),
                })
                .unwrap();
        }
        let before = locked(&host.0.context).working_state().clone();
        // The turn: prepare the point, then change goal and todos.
        let point = {
            let context = locked(&host.0.context);
            let history_len = locked(&host.0.idle)
                .as_ref()
                .map_or(0, |idle| idle.history.len());
            UndoPoint::begin(
                11,
                "text of turn 11".into(),
                context.snapshot_state(),
                history_len,
                host.0.hub.prompted_tasks(),
            )
        };
        host.begin_undo_point(point);
        {
            let mut context = locked(&host.0.context);
            context
                .update_working_state(WorkingStateUpdate {
                    goal: Some("turn goal".into()),
                    notes: Some("turn notes".into()),
                    todos: Some(vec![
                        TodoUpdate {
                            id: Some("pre-turn-todo".into()),
                            body: None,
                            status: Some(crate::context::working_state::TodoStatus::Done),
                            before_delivery: None,
                        },
                        TodoUpdate {
                            id: Some("turn-todo".into()),
                            body: Some("created in the turn".into()),
                            status: None,
                            before_delivery: None,
                        },
                    ]),
                })
                .unwrap();
        }
        let verdict = host.end_undo_point(11, &TurnEnd::StoppedByUser, None, true, None);
        assert_eq!(verdict, UndoVerdict::Available);
        host.undo_last_turn().expect("the undo runs");
        let restored_memory = locked(&host.0.context).working_state().clone();
        assert_eq!(
            serde_json::to_value(&restored_memory).unwrap(),
            serde_json::to_value(&before).unwrap(),
            "memory is back at the pre-turn working state"
        );
        let file = crate::context::ContextState::load(&context_json(&host)).unwrap();
        assert_eq!(
            serde_json::to_value(file.working_state_public()).unwrap(),
            serde_json::to_value(&before).unwrap(),
            "context.json is back at the pre-turn working state"
        );
    }

    /// Exact target: the pinned turn id is the point's own — the undo
    /// runs and reports that turn.
    #[tokio::test]
    async fn undo_with_exact_target_succeeds() {
        let fixture = crate::host::session::tests::test_host();
        prepare_undoable_point(&fixture.host, 5);
        let report = fixture
            .host
            .undo_turn(Some(5))
            .expect("exact target undoes");
        assert_eq!(report.turn_id, 5);
        assert_eq!(report.text, "text of turn 5");
    }

    /// No target at all (the terminal path) undoes the latest turn.
    #[tokio::test]
    async fn undo_without_target_succeeds() {
        let fixture = crate::host::session::tests::test_host();
        prepare_undoable_point(&fixture.host, 7);
        let report = fixture.host.undo_turn(None).expect("untargeted undo");
        assert_eq!(report.turn_id, 7);
    }

    /// A stale target refuses with `TurnChanged` and — the whole point of
    /// the pin — leaves the undo point intact: the real turn is still
    /// undoable afterwards, so the refusal provably had no side effect.
    /// One-sided assertions only; nothing waits on anything.
    #[tokio::test]
    async fn undo_with_mismatched_target_is_refused_and_side_effect_free() {
        let fixture = crate::host::session::tests::test_host();
        prepare_undoable_point(&fixture.host, 9);
        let error = match fixture.host.undo_turn(Some(8)) {
            Err(error) => error,
            Ok(_) => panic!("a stale target must be refused"),
        };
        assert!(matches!(
            error,
            HostError::UndoRefused(UndoRefusal::TurnChanged)
        ));
        let report = fixture
            .host
            .undo_turn(Some(9))
            .expect("the real turn is still undoable: nothing was rewritten");
        assert_eq!(report.turn_id, 9);
    }
}
