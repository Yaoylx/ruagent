//! Terminal-state notifications (plan stop-notifications): every turn end,
//! every `worker/run` delivery result and every worker question of a
//! user-facing hosted session becomes exactly one notification, fanned out
//! to the macOS banner channel (the desktop bundle's own one-shot poster)
//! and to paired phones over APNs. There is no inbox, no watermark, no
//! debounce: the kernel event stream is the only source and each terminal
//! fact maps to at most one notice.
//!
//! The tap is mounted inside `EventHub::publish` and is strictly
//! non-blocking (an unbounded queue push); the ordered host events never
//! wait on notification delivery. Mid-turn sub-workers are exempt — only
//! `worker/run`-associated worker terminals produce a notice.

pub(crate) mod apns;
pub(crate) mod deliver;
pub(crate) mod macos;
pub(crate) mod state;

use crate::host::{AdminEnd, HostEvent, TurnEnd};
use crate::worker::WorkerEvent;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

impl Notice {
    /// The generic body text. No titles, no user or model content, no
    /// paths — the notification carries meaning, not data (plan §3).
    pub(crate) fn body(&self) -> &'static str {
        match self.kind {
            NoticeKind::TurnCompleted => "一个会话的工作已完成",
            NoticeKind::TurnStopped => "一个会话的工作已停止",
            NoticeKind::TurnFailed => "一个会话的工作失败了",
            NoticeKind::TurnRefused => "一个会话的请求被模型拒绝",
            NoticeKind::TurnFatal => "一个会话发生严重错误，已不能继续",
            NoticeKind::WorkerRunCompleted => "一个独立 worker 运行已完成",
            NoticeKind::WorkerRunFailed => "一个独立 worker 运行失败",
            NoticeKind::WorkerRunNeedsReview => "一个独立 worker 运行结束，需要你检查",
            NoticeKind::InputRequested => "一个 worker 需要你的输入或批准",
            NoticeKind::Recovered => {
                "检测到一次之前的异常退出，会话已在本次打开时修复（此为迟到的补告，非即时事件）"
            }
        }
    }
}

/// The minimum the tap copies out of one published event. Everything the
/// classifier needs, nothing else; cloning is cheap and allocation-free
/// except for the small ids.
#[derive(Clone, Debug)]
pub(crate) enum TapFact {
    TurnEnded {
        outcome: Option<crate::event::TurnOutcome>,
        end: TurnEndClass,
        cause: Option<crate::stop_gate::StopCause>,
    },
    InputRequested {
        task_id: String,
        request_id: String,
    },
    InputResolved {
        task_id: String,
        request_id: String,
    },
    WorkerFinished {
        task_id: String,
        status: crate::worker::WorkStatus,
        /// The backend's own outcome proves a manual cancel ended THIS
        /// invocation — the only condition under which a worker/run
        /// terminal is silent.
        manual_cancel_confirmed: bool,
    },
    WorkerFailed {
        task_id: String,
    },
    AdminStarted {
        op_id: String,
    },
    AdminFinished {
        failure: Option<String>,
    },
    /// The host itself died (turn task panic outside a turn-end event).
    HostFailed,
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TurnEndClass {
    Completed,
    StoppedByUser,
    Failed,
    Fatal,
}

impl TapFact {
    /// Copies the classifying fields out of a host event; `None` for
    /// events the notification pipeline never acts on.
    pub(crate) fn of(event: &HostEvent) -> Option<Self> {
        match event {
            HostEvent::TurnEnded {
                end, facts, cause, ..
            } => Some(Self::TurnEnded {
                outcome: facts.as_ref().map(|facts| facts.outcome.clone()),
                end: match end {
                    TurnEnd::Completed => TurnEndClass::Completed,
                    TurnEnd::StoppedByUser => TurnEndClass::StoppedByUser,
                    TurnEnd::Failed(_) => TurnEndClass::Failed,
                    TurnEnd::Fatal(_) => TurnEndClass::Fatal,
                },
                cause: *cause,
            }),
            HostEvent::Worker(WorkerEvent::InputRequested { address, question }) => {
                Some(Self::InputRequested {
                    task_id: address.task_id.clone(),
                    request_id: question.request_id.clone(),
                })
            }
            HostEvent::Worker(WorkerEvent::InputResolved {
                address,
                request_id,
            }) => Some(Self::InputResolved {
                task_id: address.task_id.clone(),
                request_id: request_id.clone(),
            }),
            HostEvent::Worker(WorkerEvent::Finished {
                task_id,
                result,
                manual_cancel_confirmed,
                ..
            }) => Some(Self::WorkerFinished {
                task_id: task_id.clone(),
                status: result.status,
                manual_cancel_confirmed: *manual_cancel_confirmed,
            }),
            HostEvent::Worker(WorkerEvent::Failed { task_id, .. }) => Some(Self::WorkerFailed {
                task_id: task_id.clone(),
            }),
            HostEvent::AdminStarted { op_id, .. } => Some(Self::AdminStarted {
                op_id: op_id.clone(),
            }),
            HostEvent::AdminFinished(end) => Some(Self::AdminFinished {
                failure: match end {
                    AdminEnd::Ok(_) => None,
                    AdminEnd::Err(error) | AdminEnd::Panicked(error) => Some(error.clone()),
                },
            }),
            HostEvent::Closed => Some(Self::Closed),
            HostEvent::Failed(_) => Some(Self::HostFailed),
            _ => None,
        }
    }
}

/// One hosted session's classification state. `run_tasks` are the task ids
/// a `worker/run` operation admitted; their worker terminals are the only
/// worker events that notify (mid-turn sub-workers are exempt). The
/// one-admin-at-a-time host invariant (`claim_admin`, host/session.rs)
/// makes a single `pending_run` slot exact.
#[derive(Debug)]
struct RunOpState {
    task_id: String,
    /// The worker terminal already reported this op's outcome — the
    /// admin end must not duplicate it.
    terminal_notified: bool,
}

struct SessionWatch {
    session_id: String,
    project_key: String,
    run_id: String,
    /// op_id → per-operation run state. Tracking is per OP, not per
    /// task id: re-launching the same task id is a new operation whose
    /// outcome notifies independently, while one op never double-reports
    /// when both the worker terminal and the admin end carry the same
    /// failure.
    run_ops: HashMap<String, RunOpState>,
    /// task_id → op_id of the currently LIVE run operation. A worker
    /// terminal belongs to at most one op; entries die with the op's
    /// resolution (worker terminal or admin end, whichever settles it).
    run_tasks: HashMap<String, String>,
    /// The admin op currently occupying the host, when it is a run.
    pending_run_op: Option<String>,
    /// (task, request) → notice id of open questions, for retraction.
    pending_inputs: HashMap<(String, String), String>,
    /// Sequence of the last durable event seen by this watch's tap. The
    /// notice id needs an ordered, run-scoped ordinal even for events
    /// that carry no durable sequence of their own (input requests are
    /// not durable): it is `last_durable_seq` + one small epsilon, which
    /// is unique and monotonic because the tap runs inside the publish
    /// lock in event order.
    last_durable_seq: u64,
    /// Non-durable events seen since the last durable one (≤ a handful).
    ephemera: u64,
    /// A turn already ended Fatal: the host's `Failed` event that
    /// follows the turn task's death must NOT produce a second notice.
    fatal_turn_seen: bool,
}

/// A retract instruction for the channels: the delivered notification with
/// this id should be withdrawn where the platform allows it (macOS yes,
/// APNs no).
#[derive(Clone, Debug)]
pub(crate) struct Retract {
    pub(crate) notice_id: String,
}

/// The daemon's routing decision for the live foreground channel of one
/// notice (M2 K2): either every connected device except a suppression
/// list (APNs is carrying for them, or the user opted out — never double,
/// never surface against the user's switch), or exactly one device — the
/// whitelist of the targeted fallback a provably failed APNs carrier
/// earns. Nothing else is expressible: a whitelist can never be mistaken
/// for an empty suppression list.
#[derive(Clone, Debug)]
pub(crate) enum LiveRoute {
    AllExcept(Vec<String>),
    OnlyDevice(String),
}

impl LiveRoute {
    /// Whether this route delivers to `device_id`.
    pub(crate) fn allows(&self, device_id: &str) -> bool {
        match self {
            LiveRoute::AllExcept(suppress) => !suppress.iter().any(|id| id == device_id),
            LiveRoute::OnlyDevice(device) => device == device_id,
        }
    }
}

#[derive(Debug)]
pub(crate) enum NotifyWork {
    Deliver(Notice),
    Retract(Retract),
    /// A notice that could not even be stamped — the system clock
    /// failed at the moment of classification (M2 K7). The fan-out
    /// writes the line to the daemon log; nothing is delivered and
    /// nothing is invented. Never carries user or model content.
    Undeliverable(String),
    /// FIFO drain marker: enqueued after producers close, completed when
    /// every preceding work item has been consumed by the fan-out. The
    /// normal shutdown path waits on this BEFORE counting in-flight
    /// deliveries — otherwise the flush can observe an empty pipeline
    /// while terminal facts still sit in the classifier queue (Codex
    /// errata round 4).
    Barrier(tokio::sync::oneshot::Sender<()>),
}

struct Inner {
    queue: tokio::sync::mpsc::UnboundedSender<NotifyWork>,
    watches: Mutex<HashMap<String, Arc<Mutex<SessionWatch>>>>,
}

/// The daemon-wide notifier. Cheap to clone; the fan-out task is started
/// once at daemon startup.
#[derive(Clone)]
pub(crate) struct Notifier {
    inner: Arc<Inner>,
}

impl Notifier {
    /// Creates the classifier core. `start` spawns the fan-out task with
    /// the concrete channels; the two steps are separate so tests can
    /// classify without any delivery side effect.
    pub(crate) fn new() -> (Self, tokio::sync::mpsc::UnboundedReceiver<NotifyWork>) {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        (
            Self {
                inner: Arc::new(Inner {
                    queue: sender,
                    watches: Mutex::new(HashMap::new()),
                }),
            },
            receiver,
        )
    }

    /// Enqueues a FIFO barrier behind everything published so far and
    /// returns its completion future. The fan-out answers it in queue
    /// order, so a resolved barrier proves every notice classified
    /// before it has been consumed (delivery itself is then counted by
    /// the fan-out flush).
    pub(crate) fn barrier(&self) -> tokio::sync::oneshot::Receiver<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.enqueue(NotifyWork::Barrier(tx));
        rx
    }

    fn enqueue(&self, work: NotifyWork) {
        // Unbounded send fails only if the fan-out task died — a daemon
        // defect, not a runtime condition. It is reported, never silent.
        if self.inner.queue.send(work).is_err() {
            eprintln!("[notify] fan-out task is gone; notification dropped");
        }
    }

    /// Registers one hosted user-facing session: installs the non-blocking
    /// tap on its hub and records the watch. Dream/maintenance sessions
    /// never reach here (the caller gates on `hosted.dream`).
    pub(crate) fn watch_session(
        &self,
        host: &crate::host::SessionHost,
        project_key: &str,
        recovery_nontrivial: bool,
    ) {
        let session_id = host.session_id().to_owned();
        let run_id = host.run_id().to_owned();
        let watch = Arc::new(Mutex::new(SessionWatch {
            session_id: session_id.clone(),
            project_key: project_key.to_owned(),
            run_id: run_id.clone(),
            run_ops: HashMap::new(),
            run_tasks: HashMap::new(),
            pending_run_op: None,
            pending_inputs: HashMap::new(),
            last_durable_seq: 0,
            ephemera: 0,
            fatal_turn_seen: false,
        }));
        self.inner
            .watches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(session_id.clone(), Arc::clone(&watch));
        let notifier = self.clone();
        let tap_watch = Arc::clone(&watch);
        host.hub().add_tap(Box::new(move |seq, _after_seq, event| {
            let Some(fact) = TapFact::of(event) else {
                return;
            };
            notifier.classify(&tap_watch, fact, seq);
        }));
        // The recovery report never travels the event stream in time (it
        // is published before anyone can subscribe, and the snapshot
        // ignores it): the registration path is its only honest source.
        // Its notice id uses sequence 0 of this run — the facts it reports
        // predate every event of the run.
        if recovery_nontrivial {
            self.classify_recovery(&watch);
        }
    }

    /// The one place a Notice gets its wall-clock stamp (M2 K7). On
    /// clock failure the notice is honestly undeliverable — the
    /// fan-out logs the drop — and `None` tells the caller there is
    /// nothing to enqueue, so a never-sent notice is also never
    /// registered for retraction.
    fn stamp(&self, watch: &SessionWatch, kind: NoticeKind, ordinal: u64) -> Option<Notice> {
        match notify_clock() {
            Ok(created_at_ms) => Some(Notice {
                id: notice_id(&watch.run_id, ordinal),
                kind,
                session_id: watch.session_id.clone(),
                project_key: watch.project_key.clone(),
                created_at_ms,
            }),
            Err(error) => {
                self.enqueue(NotifyWork::Undeliverable(format!(
                    "[notify] {kind:?} notice for session {} dropped: system clock: {error}",
                    watch.session_id
                )));
                None
            }
        }
    }

    fn classify_recovery(&self, watch: &Arc<Mutex<SessionWatch>>) {
        let notice = {
            let watch = watch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.stamp(&watch, NoticeKind::Recovered, 0)
        };
        // The recovery report has no watch state of its own: a clock
        // failure simply drops this one notice.
        if let Some(notice) = notice {
            self.enqueue(NotifyWork::Deliver(notice));
        }
    }

    /// `worker/run` admission: the admin op id ↔ task id association the
    /// classifier needs. Called by the `worker/run` handler right after
    /// the op is admitted.
    pub(crate) fn register_worker_run(&self, session_id: &str, op_id: &str, task_id: &str) {
        let watch = {
            self.inner
                .watches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(session_id)
                .cloned()
        };
        if let Some(watch) = watch {
            let mut watch = watch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            watch.run_ops.insert(
                op_id.to_owned(),
                RunOpState {
                    task_id: task_id.to_owned(),
                    terminal_notified: false,
                },
            );
            watch.run_tasks.insert(task_id.to_owned(), op_id.to_owned());
        }
    }

    /// Test seam of `register_worker_run`: associates op and task on a
    /// watch the test constructed itself.
    #[cfg(test)]
    fn register_worker_run_at(&self, watch: &Arc<Mutex<SessionWatch>>, op_id: &str, task_id: &str) {
        let mut watch = watch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        watch.run_ops.insert(
            op_id.to_owned(),
            RunOpState {
                task_id: task_id.to_owned(),
                terminal_notified: false,
            },
        );
        watch.run_tasks.insert(task_id.to_owned(), op_id.to_owned());
    }

    /// The classifier: pure event→notice mapping plus watch bookkeeping.
    /// Runs inside the hub publish lock, so it must stay allocation-light
    /// and never block — queue pushes are the only effect.
    fn classify(&self, watch: &Arc<Mutex<SessionWatch>>, fact: TapFact, seq: Option<u64>) {
        let mut watch = watch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // The run-scoped notice ordinal: durable events advance the base;
        // non-durable ones get `base + small epsilon` which is unique and
        // monotonic because the tap runs inside the publish lock in
        // event order (between two durable events at most a handful of
        // ephemeral ones pass, well under any collision risk).
        let ordinal = match seq {
            Some(seq) => {
                watch.last_durable_seq = seq;
                watch.ephemera = 0;
                seq
            }
            None => {
                watch.ephemera += 1;
                // High bits carry the ephemeral index, low bits the
                // durable base: unique against every future durable
                // seq, monotonic within one batch of ephemerals.
                (watch.ephemera << 40) | watch.last_durable_seq
            }
        };
        // State bookkeeping ALWAYS runs — regardless of the clock
        // (M2 K7): the ordinal advanced above, and every branch does
        // its accounting; only the stamping of an actual notice can
        // fail, in which case the notice is honestly dropped and
        // never registered as delivered state.
        match fact {
            TapFact::TurnEnded {
                outcome,
                end,
                cause,
            } => {
                let kind = match (end, outcome) {
                    (TurnEndClass::Fatal, _) => NoticeKind::TurnFatal,
                    (TurnEndClass::Failed, _) => NoticeKind::TurnFailed,
                    (TurnEndClass::StoppedByUser, _) => NoticeKind::TurnStopped,
                    (_, Some(crate::event::TurnOutcome::Refused)) => NoticeKind::TurnRefused,
                    (_, Some(crate::event::TurnOutcome::ModelFailed))
                    | (_, Some(crate::event::TurnOutcome::ContextFailed))
                    | (_, Some(crate::event::TurnOutcome::StepLimitExceeded)) => {
                        NoticeKind::TurnFailed
                    }
                    _ => NoticeKind::TurnCompleted,
                };
                if kind == NoticeKind::TurnFatal {
                    watch.fatal_turn_seen = true;
                }
                // The user's own stop is not news: the user pressed it.
                // Only a turn whose ACTUAL end is the manual stop is
                // silent — a failure or fatal error that merely happened
                // while a stop was requested still reports its true
                // state, and a graceful drain stop (or a stop whose
                // cause is not manual) notifies exactly as before. The
                // cause is this turn's own: the gate resets inside the
                // same busy hold that publishes the end, so a late or
                // missed stop can never silence an independent later
                // turn.
                let manual_end = kind == NoticeKind::TurnStopped
                    && cause == Some(crate::stop_gate::StopCause::ManualStop);
                if !manual_end && let Some(notice) = self.stamp(&watch, kind, ordinal) {
                    self.enqueue(NotifyWork::Deliver(notice));
                }
            }
            TapFact::HostFailed => {
                // A Fatal turn already notified this exact death — the
                // `Failed` that follows it must not duplicate the notice.
                // The rare host death WITHOUT a turn end is exactly what
                // this covers.
                if !watch.fatal_turn_seen
                    && let Some(notice) = self.stamp(&watch, NoticeKind::TurnFatal, ordinal)
                {
                    self.enqueue(NotifyWork::Deliver(notice));
                }
            }
            TapFact::InputRequested {
                task_id,
                request_id,
            } => {
                // Only a notice that was ACTUALLY stamped and sent is
                // registered for retraction (M2 K7): with a failed
                // clock nothing went out, so a later InputResolved,
                // worker terminal or Closed has nothing to withdraw —
                // the same semantics `pending_inputs` always had.
                if let Some(notice) = self.stamp(&watch, NoticeKind::InputRequested, ordinal) {
                    watch
                        .pending_inputs
                        .insert((task_id, request_id), notice.id.clone());
                    self.enqueue(NotifyWork::Deliver(notice));
                }
            }
            TapFact::InputResolved {
                task_id,
                request_id,
            } => {
                if let Some(id) = watch.pending_inputs.remove(&(task_id, request_id)) {
                    self.enqueue(NotifyWork::Retract(Retract { notice_id: id }));
                }
            }
            TapFact::WorkerFinished {
                task_id,
                status,
                manual_cancel_confirmed,
            } => {
                if let Some(op_id) = watch.run_tasks.get(&task_id).cloned()
                    && let Some(op) = watch.run_ops.get_mut(&op_id)
                    && !op.terminal_notified
                {
                    op.terminal_notified = true;
                    let kind = match status {
                        crate::worker::WorkStatus::Completed => NoticeKind::WorkerRunCompleted,
                        crate::worker::WorkStatus::Failed => NoticeKind::WorkerRunFailed,
                        crate::worker::WorkStatus::NeedsReview => NoticeKind::WorkerRunNeedsReview,
                    };
                    // Silence ONLY when the backend's own outcome
                    // proves the manual cancel ended this invocation.
                    // Everything else notifies its true state: a
                    // completed or failed run even with a cancel in
                    // flight, a needs-review verdict (the real one —
                    // uncertainty must be looked at), timeouts,
                    // interrupted or unknown endings. The fact is
                    // invocation-scoped upstream: it can never bleed
                    // across re-runs or turn terminals.
                    if !manual_cancel_confirmed
                        && let Some(notice) = self.stamp(&watch, kind, ordinal)
                    {
                        self.enqueue(NotifyWork::Deliver(notice));
                    }
                }
                // A worker terminal also ends every open question of it.
                let retract: Vec<(String, String)> = watch
                    .pending_inputs
                    .keys()
                    .filter(|(task, _)| task == &task_id)
                    .cloned()
                    .collect();
                for key in retract {
                    if let Some(id) = watch.pending_inputs.remove(&key) {
                        self.enqueue(NotifyWork::Retract(Retract { notice_id: id }));
                    }
                }
            }
            TapFact::WorkerFailed { task_id } => {
                if let Some(op_id) = watch.run_tasks.get(&task_id).cloned()
                    && let Some(op) = watch.run_ops.get_mut(&op_id)
                    && !op.terminal_notified
                {
                    op.terminal_notified = true;
                    if let Some(notice) = self.stamp(&watch, NoticeKind::WorkerRunFailed, ordinal) {
                        self.enqueue(NotifyWork::Deliver(notice));
                    }
                }
                let retract: Vec<(String, String)> = watch
                    .pending_inputs
                    .keys()
                    .filter(|(task, _)| task == &task_id)
                    .cloned()
                    .collect();
                for key in retract {
                    if let Some(id) = watch.pending_inputs.remove(&key) {
                        self.enqueue(NotifyWork::Retract(Retract { notice_id: id }));
                    }
                }
            }
            TapFact::AdminStarted { op_id } => {
                if watch.run_ops.contains_key(&op_id) {
                    watch.pending_run_op = Some(op_id);
                }
            }
            TapFact::AdminFinished { failure } => {
                // One admin op occupies the host at a time, so the finish
                // belongs to the pending run op when one is recorded.
                if let Some(op_id) = watch.pending_run_op.take()
                    && let Some(op) = watch.run_ops.remove(&op_id)
                {
                    watch.run_tasks.remove(&op.task_id);
                    if failure.is_some()
                        && !op.terminal_notified
                        && let Some(notice) =
                            self.stamp(&watch, NoticeKind::WorkerRunFailed, ordinal)
                    {
                        // The operation failed without the worker ever
                        // reporting a terminal — this is the delivery
                        // result's only honest source (admission failure,
                        // spawn failure, panicked admin task).
                        self.enqueue(NotifyWork::Deliver(notice));
                    }
                }
            }
            TapFact::Closed => {
                // Retract everything still open; the session is gone.
                let inputs: Vec<String> = watch.pending_inputs.drain().map(|(_, id)| id).collect();
                for id in inputs {
                    self.enqueue(NotifyWork::Retract(Retract { notice_id: id }));
                }
                self.inner
                    .watches
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&watch.session_id);
            }
        }
    }
}

/// `ntf-<run-id>-<seq>`: opaque and stable; unique within one session run
/// because the run-scoped notice sequence is gapless, and across runs
/// because the full run id is part of it (a reopened session starts a
/// fresh run, so a stale delivered notification can never collide with
/// the new run's events). UN identifiers accept arbitrary strings and
/// APNs never inspects `userInfo`, so the length is safe.
fn notice_id(run_id: &str, seq: u64) -> String {
    format!("ntf-{run_id}-{seq}")
}

/// The notification clock (M2 K7): the crate's one fallible clock,
/// plus the deterministic failure injection the classifier/NotifyState
/// tests use. A failed clock is never zeroed: every notice stamp is
/// then honestly undeliverable, and every persisted timestamp write
/// fails the operation instead of persisting garbage.
pub(crate) fn notify_clock() -> std::io::Result<u64> {
    #[cfg(test)]
    if test_clock::failing() {
        return Err(std::io::Error::other("test clock failure"));
    }
    crate::persist::now_ms()
}

/// Deterministic clock failure for the classifier and NotifyState
/// tests (M2 K7). Thread-local because the classifier runs
/// synchronously on the publishing thread (the tap is inside
/// `EventHub::publish`) and the NotifyState methods are synchronous —
/// parallel tests on other threads keep their working clock.
/// `fail()` returns the guard; dropping it restores the clock.
#[cfg(test)]
pub(crate) mod test_clock {
    use std::cell::Cell;

    thread_local! {
        static FAILING: Cell<bool> = const { Cell::new(false) };
    }

    pub(crate) struct FailGuard {
        previous: bool,
    }

    impl Drop for FailGuard {
        fn drop(&mut self) {
            let previous = self.previous;
            FAILING.with(|flag| flag.set(previous));
        }
    }

    pub(crate) fn fail() -> FailGuard {
        let previous = FAILING.with(|flag| flag.replace(true));
        FailGuard { previous }
    }

    pub(crate) fn failing() -> bool {
        FAILING.with(|flag| flag.get())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watch() -> Arc<Mutex<SessionWatch>> {
        Arc::new(Mutex::new(SessionWatch {
            session_id: "sess-1".into(),
            project_key: "pk-1".into(),
            run_id: "runid-abcdef0123456789".into(),
            run_ops: HashMap::new(),
            run_tasks: HashMap::new(),
            pending_run_op: None,
            pending_inputs: HashMap::new(),
            last_durable_seq: 0,
            ephemera: 0,
            fatal_turn_seen: false,
        }))
    }

    fn drain(rx: &mut tokio::sync::mpsc::UnboundedReceiver<NotifyWork>) -> Vec<NotifyWork> {
        let mut out = Vec::new();
        while let Ok(work) = rx.try_recv() {
            out.push(work);
        }
        out
    }

    fn kinds(work: &[NotifyWork]) -> Vec<NoticeKind> {
        work.iter()
            .filter_map(|w| match w {
                NotifyWork::Deliver(notice) => Some(notice.kind),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn turn_end_classification_matrix() {
        // Completed / StoppedByUser / Failed / Fatal / Refused each map
        // to exactly one honest kind (plan decision 1).
        let cases: Vec<(TurnEndClass, Option<crate::event::TurnOutcome>, NoticeKind)> = vec![
            (TurnEndClass::Completed, None, NoticeKind::TurnCompleted),
            (TurnEndClass::StoppedByUser, None, NoticeKind::TurnStopped),
            (TurnEndClass::Failed, None, NoticeKind::TurnFailed),
            (TurnEndClass::Fatal, None, NoticeKind::TurnFatal),
            (
                TurnEndClass::Completed,
                Some(crate::event::TurnOutcome::Refused),
                NoticeKind::TurnRefused,
            ),
            (
                TurnEndClass::Completed,
                Some(crate::event::TurnOutcome::ModelFailed),
                NoticeKind::TurnFailed,
            ),
            (
                TurnEndClass::Completed,
                Some(crate::event::TurnOutcome::ContextFailed),
                NoticeKind::TurnFailed,
            ),
            (
                TurnEndClass::Completed,
                Some(crate::event::TurnOutcome::StepLimitExceeded),
                NoticeKind::TurnFailed,
            ),
        ];
        for (end, outcome, want) in cases {
            let (notifier, mut rx) = Notifier::new();
            let watch = watch();
            notifier.classify(
                &watch,
                TapFact::TurnEnded {
                    outcome: outcome.clone(),
                    end,
                    cause: None,
                },
                Some(7),
            );
            let work = drain(&mut rx);
            assert_eq!(kinds(&work), vec![want], "{end:?}/{outcome:?}");
        }
    }

    #[test]
    fn manual_stop_is_silent_but_other_stops_and_failures_notify() {
        use crate::stop_gate::StopCause;
        fn watch_new() -> Arc<Mutex<SessionWatch>> {
            watch()
        }
        // The user's own manual stop produces no notice — the user
        // pressed it; the session/turn state is unchanged otherwise.
        let (notifier, mut rx) = Notifier::new();
        let watch = watch_new();
        notifier.classify(
            &watch,
            TapFact::TurnEnded {
                outcome: None,
                end: TurnEndClass::StoppedByUser,
                cause: Some(StopCause::ManualStop),
            },
            Some(7),
        );
        assert!(drain(&mut rx).is_empty(), "a manual stop must be silent");

        // A graceful drain stop (service close/shutdown) is NOT a user
        // action: it notifies as before.
        let (notifier, mut rx) = Notifier::new();
        let watch = watch_new();
        notifier.classify(
            &watch,
            TapFact::TurnEnded {
                outcome: None,
                end: TurnEndClass::StoppedByUser,
                cause: Some(StopCause::GracefulExit),
            },
            Some(7),
        );
        assert_eq!(kinds(&drain(&mut rx)), vec![NoticeKind::TurnStopped]);

        // A real failure that merely overlapped a manual stop request
        // reports its true state — never masked.
        let (notifier, mut rx) = Notifier::new();
        let watch = watch_new();
        notifier.classify(
            &watch,
            TapFact::TurnEnded {
                outcome: None,
                end: TurnEndClass::Failed,
                cause: Some(StopCause::ManualStop),
            },
            Some(7),
        );
        assert_eq!(kinds(&drain(&mut rx)), vec![NoticeKind::TurnFailed]);

        // A missed/late stop suppresses nothing of the NEXT turn: a
        // completed turn that even carried a manual-stop cause (the
        // stop arrived after the work finished) still notifies.
        let (notifier, mut rx) = Notifier::new();
        let watch = watch_new();
        notifier.classify(
            &watch,
            TapFact::TurnEnded {
                outcome: None,
                end: TurnEndClass::Completed,
                cause: Some(StopCause::ManualStop),
            },
            Some(7),
        );
        assert_eq!(kinds(&drain(&mut rx)), vec![NoticeKind::TurnCompleted]);
    }

    #[test]
    fn manually_cancelled_worker_run_is_silent_but_real_results_notify() {
        fn watch_new() -> Arc<Mutex<SessionWatch>> {
            watch()
        }
        // Evidence-based silence: only when the backend's own outcome
        // proves the manual cancel ended THIS invocation
        // (manual_cancel_confirmed — computed upstream where the result
        // and the invocation record coexist) is a worker/run terminal
        // silent. The same terminal WITHOUT that proof — a real
        // needs-review verdict, a cancel that landed after completion,
        // an uncertain or failed end — always notifies its true state.
        let (notifier, mut rx) = Notifier::new();
        let watch = watch_new();
        notifier.register_worker_run_at(&watch, "op-1", "task-1");
        notifier.classify(
            &watch,
            TapFact::AdminStarted {
                op_id: "op-1".into(),
            },
            Some(1),
        );
        notifier.classify(
            &watch,
            TapFact::WorkerFinished {
                task_id: "task-1".into(),
                status: crate::worker::WorkStatus::NeedsReview,
                manual_cancel_confirmed: true,
            },
            Some(2),
        );
        assert!(
            drain(&mut rx)
                .iter()
                .all(|w| !matches!(w, NotifyWork::Deliver(_))),
            "a proven manual cancel must be silent"
        );

        // Positive neighbors: real outcomes never masked. (A confirmed
        // cancel can only coexist with the cancelled terminal shape —
        // NeedsReview — by construction upstream; Completed/Failed are
        // always unconfirmed evidence.)
        for (status, confirmed) in [
            (crate::worker::WorkStatus::NeedsReview, false),
            (crate::worker::WorkStatus::Completed, false),
            (crate::worker::WorkStatus::Failed, false),
        ] {
            let (notifier, mut rx) = Notifier::new();
            let watch = watch_new();
            notifier.register_worker_run_at(&watch, "op-1", "task-1");
            notifier.classify(
                &watch,
                TapFact::AdminStarted {
                    op_id: "op-1".into(),
                },
                Some(1),
            );
            notifier.classify(
                &watch,
                TapFact::WorkerFinished {
                    task_id: "task-1".into(),
                    status,
                    manual_cancel_confirmed: confirmed,
                },
                Some(2),
            );
            assert!(
                drain(&mut rx)
                    .iter()
                    .any(|w| matches!(w, NotifyWork::Deliver(_))),
                "{status:?}/confirmed={confirmed} must notify its true state"
            );
        }
    }

    #[test]
    fn notice_ids_are_ordered_unique_and_run_scoped() {
        let (notifier, mut rx) = Notifier::new();
        let watch = watch();
        notifier.classify(
            &watch,
            TapFact::TurnEnded {
                outcome: None,
                end: TurnEndClass::Completed,
                cause: None,
            },
            Some(3),
        );
        notifier.classify(
            &watch,
            TapFact::InputRequested {
                task_id: "t1".into(),
                request_id: "r1".into(),
            },
            None,
        );
        notifier.classify(
            &watch,
            TapFact::TurnEnded {
                outcome: None,
                end: TurnEndClass::Completed,
                cause: None,
            },
            Some(4),
        );
        let work = drain(&mut rx);
        let ids: Vec<String> = work
            .iter()
            .filter_map(|w| match w {
                NotifyWork::Deliver(notice) => Some(notice.id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(ids.len(), 3);
        // Full run id is part of every id; all unique; durable events
        // use their own seq, the ephemeral input slots after seq 3.
        for id in &ids {
            assert!(id.starts_with("ntf-runid-abcdef0123456789-"), "{id}");
        }
        assert!(ids[0].ends_with("-3"));
        assert!(ids[2].ends_with("-4"));
        assert!(ids[1] != ids[0] && ids[1] != ids[2]);
        assert!(ids[1].ends_with("-3") == false);
    }

    #[test]
    fn input_resolved_retracts_exactly_its_notice() {
        let (notifier, mut rx) = Notifier::new();
        let watch = watch();
        notifier.classify(
            &watch,
            TapFact::InputRequested {
                task_id: "t1".into(),
                request_id: "r1".into(),
            },
            None,
        );
        notifier.classify(
            &watch,
            TapFact::InputResolved {
                task_id: "t1".into(),
                request_id: "r1".into(),
            },
            Some(9),
        );
        let work = drain(&mut rx);
        let delivered = match &work[0] {
            NotifyWork::Deliver(notice) => notice.id.clone(),
            other => panic!("expected deliver, got {other:?}"),
        };
        match &work[1] {
            NotifyWork::Retract(retract) => assert_eq!(retract.notice_id, delivered),
            other => panic!("expected retract, got {other:?}"),
        }
    }

    #[test]
    fn close_retracts_every_open_question() {
        let (notifier, mut rx) = Notifier::new();
        let watch = watch();
        for (task, req) in [("t1", "r1"), ("t2", "r2")] {
            notifier.classify(
                &watch,
                TapFact::InputRequested {
                    task_id: task.into(),
                    request_id: req.into(),
                },
                None,
            );
        }
        notifier.classify(&watch, TapFact::Closed, Some(20));
        let work = drain(&mut rx);
        let retracts = work
            .iter()
            .filter(|w| matches!(w, NotifyWork::Retract(_)))
            .count();
        assert_eq!(retracts, 2);
    }

    #[test]
    fn worker_run_terminal_notifies_once_despite_admin_finish() {
        // The run operation waits for its worker: a failed worker
        // reports BOTH the worker terminal AND the admin end. Exactly
        // one notice must come out (plan decision 1: 每个终态一条).
        let (notifier, mut rx) = Notifier::new();
        let watch = watch();
        notifier.register_worker_run_at(&watch, "op-1", "task-1");
        notifier.classify(
            &watch,
            TapFact::AdminStarted {
                op_id: "op-1".into(),
            },
            Some(2),
        );
        notifier.classify(
            &watch,
            TapFact::WorkerFinished {
                task_id: "task-1".into(),
                status: crate::worker::WorkStatus::Failed,
                manual_cancel_confirmed: false,
            },
            Some(5),
        );
        notifier.classify(
            &watch,
            TapFact::AdminFinished {
                failure: Some("worker failed".into()),
            },
            Some(6),
        );
        let work = drain(&mut rx);
        assert_eq!(kinds(&work), vec![NoticeKind::WorkerRunFailed]);
    }

    #[test]
    fn worker_run_admin_failure_without_terminal_notifies() {
        // Admission/spawn failure: the worker never terminates, the
        // admin end is the only source of the delivery result.
        let (notifier, mut rx) = Notifier::new();
        let watch = watch();
        notifier.register_worker_run_at(&watch, "op-1", "task-1");
        notifier.classify(
            &watch,
            TapFact::AdminStarted {
                op_id: "op-1".into(),
            },
            Some(2),
        );
        notifier.classify(
            &watch,
            TapFact::AdminFinished {
                failure: Some("spawn failed".into()),
            },
            Some(3),
        );
        let work = drain(&mut rx);
        assert_eq!(kinds(&work), vec![NoticeKind::WorkerRunFailed]);
    }

    #[test]
    fn worker_run_success_reports_its_real_status() {
        for (status, want) in [
            (
                crate::worker::WorkStatus::Completed,
                NoticeKind::WorkerRunCompleted,
            ),
            (
                crate::worker::WorkStatus::NeedsReview,
                NoticeKind::WorkerRunNeedsReview,
            ),
        ] {
            let (notifier, mut rx) = Notifier::new();
            let watch = watch();
            notifier.register_worker_run_at(&watch, "op-1", "task-1");
            notifier.classify(
                &watch,
                TapFact::AdminStarted {
                    op_id: "op-1".into(),
                },
                Some(2),
            );
            notifier.classify(
                &watch,
                TapFact::WorkerFinished {
                    task_id: "task-1".into(),
                    status,
                    manual_cancel_confirmed: false,
                },
                Some(5),
            );
            notifier.classify(&watch, TapFact::AdminFinished { failure: None }, Some(6));
            let work = drain(&mut rx);
            assert_eq!(kinds(&work), vec![want]);
        }
    }

    #[test]
    fn mid_turn_worker_terminal_is_exempt() {
        // A worker terminal WITHOUT a worker/run association never
        // notifies its result (plan decision 1: 豁免 mid-turn 子 worker).
        let (notifier, mut rx) = Notifier::new();
        let watch = watch();
        notifier.classify(
            &watch,
            TapFact::WorkerFinished {
                task_id: "midturn-task".into(),
                status: crate::worker::WorkStatus::Completed,
                manual_cancel_confirmed: false,
            },
            Some(4),
        );
        assert!(drain(&mut rx).is_empty());
    }

    #[test]
    fn host_failure_after_fatal_turn_does_not_duplicate() {
        let (notifier, mut rx) = Notifier::new();
        let watch = watch();
        notifier.classify(
            &watch,
            TapFact::TurnEnded {
                outcome: None,
                end: TurnEndClass::Fatal,
                cause: None,
            },
            Some(5),
        );
        notifier.classify(&watch, TapFact::HostFailed, Some(6));
        let work = drain(&mut rx);
        assert_eq!(kinds(&work), vec![NoticeKind::TurnFatal]);
    }

    #[test]
    fn host_failure_without_turn_end_notifies() {
        let (notifier, mut rx) = Notifier::new();
        let watch = watch();
        notifier.classify(&watch, TapFact::HostFailed, Some(6));
        let work = drain(&mut rx);
        assert_eq!(kinds(&work), vec![NoticeKind::TurnFatal]);
    }

    #[test]
    fn worker_terminal_retracts_its_open_questions() {
        let (notifier, mut rx) = Notifier::new();
        let watch = watch();
        notifier.register_worker_run_at(&watch, "op-1", "task-1");
        notifier.classify(
            &watch,
            TapFact::AdminStarted {
                op_id: "op-1".into(),
            },
            Some(2),
        );
        notifier.classify(
            &watch,
            TapFact::InputRequested {
                task_id: "task-1".into(),
                request_id: "r1".into(),
            },
            None,
        );
        notifier.classify(
            &watch,
            TapFact::WorkerFinished {
                task_id: "task-1".into(),
                status: crate::worker::WorkStatus::Completed,
                manual_cancel_confirmed: false,
            },
            Some(5),
        );
        let work = drain(&mut rx);
        assert!(work.iter().any(|w| matches!(w, NotifyWork::Retract(_))));
        assert_eq!(
            kinds(&work),
            vec![NoticeKind::InputRequested, NoticeKind::WorkerRunCompleted]
        );
    }

    #[test]
    fn relaunched_same_task_id_reports_each_run_independently() {
        // Codex review: 成功同 task id 再次独立发起冲突仍是一次失败 —
        // a failed run reports once; re-launching the SAME task id is a
        // new operation whose outcome reports independently (no global
        // task-id dedupe suppressing it).
        let (notifier, mut rx) = Notifier::new();
        let watch = watch();
        // First run: worker fails, op fails — exactly one notice.
        notifier.register_worker_run_at(&watch, "op-1", "task-x");
        notifier.classify(
            &watch,
            TapFact::AdminStarted {
                op_id: "op-1".into(),
            },
            Some(2),
        );
        notifier.classify(
            &watch,
            TapFact::WorkerFailed {
                task_id: "task-x".into(),
            },
            Some(4),
        );
        notifier.classify(
            &watch,
            TapFact::AdminFinished {
                failure: Some("worker failed".into()),
            },
            Some(5),
        );
        // Second independent launch of the same task id succeeds.
        notifier.register_worker_run_at(&watch, "op-2", "task-x");
        notifier.classify(
            &watch,
            TapFact::AdminStarted {
                op_id: "op-2".into(),
            },
            Some(7),
        );
        notifier.classify(
            &watch,
            TapFact::WorkerFinished {
                task_id: "task-x".into(),
                status: crate::worker::WorkStatus::Completed,
                manual_cancel_confirmed: false,
            },
            Some(9),
        );
        notifier.classify(&watch, TapFact::AdminFinished { failure: None }, Some(10));
        let work = drain(&mut rx);
        assert_eq!(
            kinds(&work),
            vec![NoticeKind::WorkerRunFailed, NoticeKind::WorkerRunCompleted]
        );
    }

    // ----- M2 K7: the fallible clock never skips bookkeeping -----

    fn undeliverables(work: &[NotifyWork]) -> Vec<String> {
        work.iter()
            .filter_map(|w| match w {
                NotifyWork::Undeliverable(line) => Some(line.clone()),
                _ => None,
            })
            .collect()
    }

    fn retracts(work: &[NotifyWork]) -> usize {
        work.iter()
            .filter(|w| matches!(w, NotifyWork::Retract(_)))
            .count()
    }

    /// K7 (1): with a failed clock InputRequested enqueues exactly one
    /// Undeliverable, no Deliver, and registers NOTHING — so a later
    /// InputResolved has no notice to retract.
    #[test]
    fn clock_failure_input_requested_registers_nothing() {
        let (notifier, mut rx) = Notifier::new();
        let watch = watch();
        {
            let _fail = test_clock::fail();
            notifier.classify(
                &watch,
                TapFact::InputRequested {
                    task_id: "t1".into(),
                    request_id: "r1".into(),
                },
                None,
            );
            let work = drain(&mut rx);
            assert_eq!(undeliverables(&work).len(), 1);
            assert!(work.iter().all(|w| !matches!(w, NotifyWork::Deliver(_))));
            assert!(
                watch.lock().unwrap().pending_inputs.is_empty(),
                "a notice that never went out must not be registered for retraction"
            );
        }
        // The clock recovers: the resolve finds no open question.
        notifier.classify(
            &watch,
            TapFact::InputResolved {
                task_id: "t1".into(),
                request_id: "r1".into(),
            },
            Some(9),
        );
        assert_eq!(retracts(&drain(&mut rx)), 0);
    }

    /// K7 (2): retraction needs no clock at all — a question registered
    /// under a healthy clock is still retracted when the resolve
    /// arrives while the clock is broken.
    #[test]
    fn clock_failure_input_resolved_still_retracts() {
        let (notifier, mut rx) = Notifier::new();
        let watch = watch();
        notifier.classify(
            &watch,
            TapFact::InputRequested {
                task_id: "t1".into(),
                request_id: "r1".into(),
            },
            None,
        );
        assert_eq!(kinds(&drain(&mut rx)), vec![NoticeKind::InputRequested]);
        {
            let _fail = test_clock::fail();
            notifier.classify(
                &watch,
                TapFact::InputResolved {
                    task_id: "t1".into(),
                    request_id: "r1".into(),
                },
                Some(9),
            );
        }
        assert_eq!(retracts(&drain(&mut rx)), 1);
    }

    /// K7 (3): a Fatal turn end with a failed clock is undeliverable —
    /// but fatal_turn_seen is still recorded, so the trailing host
    /// failure does not produce a duplicate once the clock recovers.
    #[test]
    fn clock_failure_fatal_turn_still_marks_fatal_seen() {
        let (notifier, mut rx) = Notifier::new();
        let watch = watch();
        {
            let _fail = test_clock::fail();
            notifier.classify(
                &watch,
                TapFact::TurnEnded {
                    outcome: None,
                    end: TurnEndClass::Fatal,
                    cause: None,
                },
                Some(5),
            );
            assert_eq!(undeliverables(&drain(&mut rx)).len(), 1);
            assert!(
                watch.lock().unwrap().fatal_turn_seen,
                "bookkeeping runs regardless of the clock"
            );
        }
        notifier.classify(&watch, TapFact::HostFailed, Some(6));
        assert!(
            drain(&mut rx).is_empty(),
            "the host failure after a fatal turn must not duplicate — even when the turn's notice was dropped"
        );
    }

    /// K7 (4): a failed-clock worker terminal drops the notice but
    /// still records terminal_notified and retracts the task's open
    /// questions; the trailing admin failure then notifies NOTHING
    /// and the run bookkeeping is fully cleaned.
    #[test]
    fn clock_failure_worker_terminal_still_settles_the_run() {
        let (notifier, mut rx) = Notifier::new();
        let watch = watch();
        notifier.register_worker_run_at(&watch, "op-1", "task-1");
        notifier.classify(
            &watch,
            TapFact::AdminStarted {
                op_id: "op-1".into(),
            },
            Some(2),
        );
        notifier.classify(
            &watch,
            TapFact::InputRequested {
                task_id: "task-1".into(),
                request_id: "r1".into(),
            },
            None,
        );
        drain(&mut rx);
        {
            let _fail = test_clock::fail();
            notifier.classify(
                &watch,
                TapFact::WorkerFinished {
                    task_id: "task-1".into(),
                    status: crate::worker::WorkStatus::Completed,
                    manual_cancel_confirmed: false,
                },
                Some(5),
            );
            let work = drain(&mut rx);
            assert_eq!(undeliverables(&work).len(), 1);
            assert!(work.iter().all(|w| !matches!(w, NotifyWork::Deliver(_))));
            assert_eq!(
                retracts(&work),
                1,
                "the open question is retracted regardless"
            );
            let watch_locked = watch.lock().unwrap();
            assert!(
                watch_locked
                    .run_ops
                    .get("op-1")
                    .is_some_and(|op| op.terminal_notified),
                "terminal_notified is bookkeeping — clock-independent"
            );
            assert!(watch_locked.pending_inputs.is_empty());
        }
        notifier.classify(
            &watch,
            TapFact::AdminFinished {
                failure: Some("worker failed".into()),
            },
            Some(6),
        );
        assert!(
            drain(&mut rx)
                .iter()
                .all(|w| !matches!(w, NotifyWork::Deliver(_))),
            "terminal_notified survived the clock failure — no duplicate"
        );
        let watch = watch.lock().unwrap();
        assert!(watch.run_ops.is_empty());
        assert!(watch.run_tasks.is_empty());
        assert!(watch.pending_run_op.is_none());
    }

    /// K7 (5): a failed-clock admin failure without any worker terminal
    /// is one Undeliverable — the three-way cleanup still completes.
    #[test]
    fn clock_failure_admin_finish_still_cleans_up() {
        let (notifier, mut rx) = Notifier::new();
        let watch = watch();
        notifier.register_worker_run_at(&watch, "op-1", "task-1");
        notifier.classify(
            &watch,
            TapFact::AdminStarted {
                op_id: "op-1".into(),
            },
            Some(2),
        );
        drain(&mut rx);
        {
            let _fail = test_clock::fail();
            notifier.classify(
                &watch,
                TapFact::AdminFinished {
                    failure: Some("spawn failed".into()),
                },
                Some(3),
            );
            let work = drain(&mut rx);
            assert_eq!(undeliverables(&work).len(), 1);
            assert!(work.iter().all(|w| !matches!(w, NotifyWork::Deliver(_))));
        }
        let watch = watch.lock().unwrap();
        assert!(watch.run_ops.is_empty());
        assert!(watch.run_tasks.is_empty());
        assert!(watch.pending_run_op.is_none());
    }

    /// K7 (6): Closed needs no clock — every open question retracts and
    /// the watch is removed even with the clock broken.
    #[test]
    fn clock_failure_closed_still_retracts_and_unwatches() {
        let (notifier, mut rx) = Notifier::new();
        let watch = watch();
        for (task, req) in [("t1", "r1"), ("t2", "r2")] {
            notifier.classify(
                &watch,
                TapFact::InputRequested {
                    task_id: task.into(),
                    request_id: req.into(),
                },
                None,
            );
        }
        drain(&mut rx);
        // The watch is registered as a real session watch would be, so
        // the removal is observable.
        notifier
            .inner
            .watches
            .lock()
            .unwrap()
            .insert("sess-1".into(), std::sync::Arc::clone(&watch));
        {
            let _fail = test_clock::fail();
            notifier.classify(&watch, TapFact::Closed, Some(20));
        }
        let work = drain(&mut rx);
        assert_eq!(retracts(&work), 2);
        assert!(
            !notifier
                .inner
                .watches
                .lock()
                .unwrap()
                .contains_key("sess-1"),
            "Closed removes the watch regardless of the clock"
        );
    }

    /// K7 (7): ordinals advance whether or not the clock works —
    /// proven on events whose delivery is never suppressed, so the
    /// sequence the baseline ordinal rules predict is observable.
    #[test]
    fn ordinals_advance_independent_of_the_clock() {
        let (notifier, mut rx) = Notifier::new();
        let watch = watch();
        {
            let _fail = test_clock::fail();
            // An ephemeral input request (ephemera 1 on base 0) and a
            // durable seq-3 turn end, both consumed under a broken
            // clock — both undeliverable, both still advancing state.
            notifier.classify(
                &watch,
                TapFact::InputRequested {
                    task_id: "t9".into(),
                    request_id: "rq".into(),
                },
                None,
            );
            notifier.classify(
                &watch,
                TapFact::TurnEnded {
                    outcome: None,
                    end: TurnEndClass::Completed,
                    cause: None,
                },
                Some(3),
            );
        }
        // The bookkeeping proof: the failed-clock stretch advanced the
        // durable base and the ephemeral counter exactly as if the
        // notices had been sent.
        {
            let watch = watch.lock().unwrap();
            assert_eq!(watch.last_durable_seq, 3);
            assert_eq!(
                watch.ephemera, 0,
                "a durable event resets the ephemeral count"
            );
        }
        drain(&mut rx);
        // A healthy completed turn at durable seq 4 stamps exactly -4.
        notifier.classify(
            &watch,
            TapFact::TurnEnded {
                outcome: None,
                end: TurnEndClass::Completed,
                cause: None,
            },
            Some(4),
        );
        let work = drain(&mut rx);
        let ids: Vec<String> = work
            .iter()
            .filter_map(|w| match w {
                NotifyWork::Deliver(notice) => Some(notice.id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(ids.len(), 1);
        assert!(
            ids[0].ends_with("-4"),
            "the durable sequence rules never consult the clock: {ids:?}"
        );
    }

    #[test]
    fn body_templates_carry_no_content() {
        // The generic-template guarantee (plan decision: 不含标题与
        // 输入/模型/问题内容): no body text interpolates anything, and
        // none contains path separators or session-id material.
        for kind in [
            NoticeKind::TurnCompleted,
            NoticeKind::TurnStopped,
            NoticeKind::TurnFailed,
            NoticeKind::TurnRefused,
            NoticeKind::TurnFatal,
            NoticeKind::WorkerRunCompleted,
            NoticeKind::WorkerRunFailed,
            NoticeKind::WorkerRunNeedsReview,
            NoticeKind::InputRequested,
            NoticeKind::Recovered,
        ] {
            let notice = Notice {
                id: "x".into(),
                kind,
                session_id: "secret-session".into(),
                project_key: "secret-project".into(),
                created_at_ms: 0,
            };
            let body = notice.body();
            assert!(!body.contains('/'), "{body}");
            assert!(!body.contains("secret"), "{body}");
        }
    }
}

use crate::protocol::{Notice, NoticeKind};
