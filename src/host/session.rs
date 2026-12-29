use super::bootstrap::SessionRuntime;
use super::error::HostError;
use super::event::{AdminEnd, HostEvent};
use super::hub::{EventHub, HostSubscription, SeenNotices, publish_context_facts};
use super::undo::UndoPoint;
use super::worker_events::{WorkerEventSource, spawn_pump};
use crate::config::{ModelIdentity, ModelRegistry};
use crate::context::SharedContext;
use crate::context::exchange::Message;
use crate::event::JsonlEventSink;
use crate::model::{Model, ModelBackend};

use crate::project::{ProjectIdentity, RuagentPaths};
use crate::session::SessionGuard;
use crate::tool::{ToolRegistry, WorkAgentRunner};
use crate::worker::runtime::{WorkerAddress, WorkerRuntime};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What a turn borrows from the host while it runs.
pub(crate) struct Idle {
    pub(crate) model: ModelBackend,
    pub(crate) tools: ToolRegistry,
    pub(crate) history: Vec<Message>,
    pub(crate) trace: JsonlEventSink,
}

/// The operation id travels INSIDE the variant (M2 K4): a Turn or
/// Admin claim can never exist without the id the targeted-stop check
/// verifies against, and releasing the host clears both at once by
/// construction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Busy {
    Idle,
    Turn {
        id: String,
    },
    Admin {
        id: String,
    },
    /// A turn task failed; the model and tools are gone with it.
    Failed,
    /// `close` began; nothing new starts.
    Closing,
}

struct BusyState {
    mode: Busy,
    next_admin_seq: u64,
    /// Incremented every successful claim: the scope worker-cancel
    /// bookkeeping is attributed to. A stop records the epoch it was
    /// ACCEPTED under; sends that land after the operation ended count
    /// against that stale epoch — never the operation that claimed next.
    op_epoch: u64,
    closing: bool,
    inflight_idle: u32,
    inflight_live: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TicketKind {
    Idle,
    Live,
}

/// RAII admission ticket tracking an accepted in-flight host operation so
/// `close` waits for it to finish after setting the closing fence.
#[must_use = "keep the host ticket alive for the full operation"]
pub(crate) struct HostTicket {
    host: SessionHost,
    kind: TicketKind,
}

impl Drop for HostTicket {
    fn drop(&mut self) {
        {
            let mut busy = crate::locked(&self.host.0.busy);
            match self.kind {
                TicketKind::Idle => {
                    busy.inflight_idle = busy.inflight_idle.saturating_sub(1);
                }
                TicketKind::Live => {
                    busy.inflight_live = busy.inflight_live.saturating_sub(1);
                }
            }
        }
        self.host.0.busy_changed.notify_waiters();
    }
}

/// The claimed operation ids as the variants carry them — None outside
/// a Turn/Admin mode, exactly what the separate slots held after a
/// release (M2 K4).
fn busy_ids(busy: &BusyState) -> (Option<String>, Option<String>) {
    (
        match &busy.mode {
            Busy::Turn { id } => Some(id.clone()),
            _ => None,
        },
        match &busy.mode {
            Busy::Admin { id } => Some(id.clone()),
            _ => None,
        },
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StopTarget {
    TurnId(String),
    AdminOpId(String),
}

pub(crate) enum HostCloseOutcome {
    Clean,
    GuardStopWarning(String),
}

pub(super) struct Inner {
    pub(super) hub: Arc<EventHub>,
    pub(super) idle: Mutex<Option<Idle>>,
    /// What the latest turn began from, for `undo_last_turn`.
    pub(super) undo: Mutex<Option<UndoPoint>>,
    busy: Mutex<BusyState>,
    /// Signalled whenever `busy` (or `inflight_*`) changes.
    busy_changed: tokio::sync::Notify,
    /// Process-level / server-level draining flag (SIGTERM or daemon/forceExit).
    draining: Arc<AtomicBool>,
    /// The ordering point between a stop request and work a stopped turn
    /// must not start; reset under `busy` at every claim and release.
    pub(super) stop: StopGate,
    identity: Mutex<ModelIdentity>,
    pub(super) seen: SeenNotices,
    pub(super) workers: Arc<WorkerEventSource>,
    pump: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Taken by `close` to stop the session lock; held by `force_exit`
    /// for its whole run so a clean close can never precede its marker.
    pub(super) guard: Mutex<Option<SessionGuard>>,
    pub(super) context: SharedContext,
    pub(super) runner: Arc<WorkAgentRunner>,
    pub(super) worker_runtime: WorkerRuntime,
    /// The session's slot for abandoned read-only calls.
    pub(super) abandon: Arc<crate::stop_gate::AbandonSlot>,
    registry: ModelRegistry,
    pub(super) paths: RuagentPaths,
    pub(super) project: ProjectIdentity,
    pub(super) session_id: String,
    /// The worker-activity lookback entries this host uses (design §6):
    /// one per task, admitted on first use, dropped with `close`. The
    /// entry anchors its successful generation — this table is what
    /// keeps a generation incremental across the host's requests; the
    /// server registry itself holds entries only weakly.
    pub(super) lookback_entries:
        Mutex<std::collections::HashMap<String, Arc<crate::worker::lookback::cache::Entry>>>,
    cwd: PathBuf,
    pub(super) run_id: String,
    trace_file_path: String,
    pub(super) max_steps: usize,
    model_timeout: Duration,
    worker_timeout: Duration,
    /// A nontrivial crash-recovery report was published at host start:
    /// the notification pipeline re-reports it as a late notice (the
    /// event itself precedes every possible subscriber).
    recovery_nontrivial: bool,
    /// The one-shot compaction-maintenance hint: stored at start when
    /// this open's opportunistic compaction was deferred, published as
    /// a `HostEvent::Notice` exactly once — after the FIRST successful
    /// local (non-remote) frontend attach has created its receiver
    /// (`subscribe_frontend`). Never replayed for late subscribers,
    /// never re-published when the first consumer drops: a single
    /// best-effort hint whose complete diagnostics live in the
    /// `session_recovered` events record.
    pending_compaction_notice: Mutex<Option<String>>,
}

/// The fixed compaction-maintenance hint. Static by design — no error
/// text, no path, nothing session-specific: remote devices receive the
/// broadcast verbatim, so the fixed text is also the data-minimization
/// guarantee, and the complete error only ever lives in the
/// `session_recovered` events record.
pub(crate) const COMPACTION_NOTICE_TEXT: &str =
    "本次打开时的上下文压缩维护未完成，不影响使用，将在下次打开时重试";

/// The single owner of one open session's runtime. Clients call it and
/// render its `HostEvent`s; the model, tools and history never leave it
/// except into the turn task it spawns.
#[derive(Clone)]
pub(crate) struct SessionHost(pub(super) Arc<Inner>);

use crate::stop_gate::{StopCause, StopGate};

#[derive(Debug, Clone)]
pub(crate) enum WorkerCancel {
    Sent(WorkerAddress),
    AlreadySent(WorkerAddress),
    Failed {
        address: WorkerAddress,
        error: String,
    },
    /// The daemon's own cancel report carried an address this client
    /// could not re-serialize; displayed as-is, never re-sent.
    Malformed {
        task_id: String,
    },
}

#[derive(Debug)]
pub(crate) struct StopReport {
    /// The cause of the accepted request (the first cause wins).
    #[allow(dead_code)]
    // reported for clients; the cause already flows through `StopRequested`
    pub(crate) cause: StopCause,
    /// One entry per active worker; empty when none was running.
    pub(crate) worker_cancels: Vec<WorkerCancel>,
    /// The stop WAS written but the server refused it: "sent, not
    /// accepted" — neither undelivered nor a success. Only the client
    /// path can produce this; standalone stops are locally accepted.
    pub(crate) server_rejection: Option<String>,
    /// The wire turn id of the turn-targeted stop (ui-scale tail),
    /// `None` for admin-targeted or worker-only stops. Lets the UI
    /// match a rejection against the CURRENTLY running turn instead of
    /// guessing (review round-5 blocker C).
    pub(crate) target_turn: Option<u64>,
}

impl SessionHost {
    /// Leak regression probe: a weak count of this host's strong
    /// owners, captured now and readable after close/removal — turns
    /// that settle must not retain one (audit round-2 fix 6).
    #[cfg(test)]
    pub(crate) fn audit_remaining_owners(&self) -> impl Fn() -> usize + use<> {
        let weak = Arc::downgrade(&self.0);
        move || weak.strong_count()
    }

    /// Takes ownership of the runtime. Must run inside a Tokio runtime: it
    /// spawns the worker event pump.
    pub(crate) fn start(runtime: SessionRuntime) -> Self {
        Self::start_with_draining(runtime, Arc::new(AtomicBool::new(false)))
    }

    pub(crate) fn start_with_draining(runtime: SessionRuntime, draining: Arc<AtomicBool>) -> Self {
        let SessionRuntime {
            paths,
            project,
            session_id,
            guard,
            cwd,
            registry,
            identity,
            model,
            tools,
            history,
            trace,
            trace_file_path,
            context,
            runner,
            worker_runtime,
            worker_events,
            recovery,
            abandon,
            run_id,
            max_steps,
            model_timeout,
            worker_timeout,
        } = runtime;
        let hub = Arc::new(EventHub::new());
        let stop = StopGate::new();
        let workers = Arc::new(WorkerEventSource {
            receiver: Mutex::new(worker_events),
            runtime: worker_runtime.clone(),
            stop: stop.clone(),
            current_epoch: std::sync::atomic::AtomicU64::new(0),
            cancelled: Mutex::new(std::collections::BTreeMap::new()),
            stop_failures: Mutex::new(std::collections::BTreeMap::new()),
        });
        // The notification gate is crash recovery facts only: leftover
        // temp files are only ever LISTED and they persist (session.rs
        // documents exactly this), so they alone must not re-report a
        // "recovery" on every reopen — and a compaction maintenance
        // failure is not crash evidence at all. Only an actual repair
        // or an unclean-exit detection is a late-notice fact.
        let recovery_nontrivial = recovery
            .as_ref()
            .is_some_and(crate::session::SessionRecovery::crash_facts);
        // The compaction-maintenance hint rides the one-shot pending
        // mechanism: published once a real local frontend can actually
        // receive it, never into the void before clients attach.
        let pending_compaction_notice = recovery
            .as_ref()
            .and_then(|recovery| recovery.compaction_error.as_ref())
            .map(|_| COMPACTION_NOTICE_TEXT.to_owned());
        let pump = spawn_pump(Arc::clone(&workers), Arc::clone(&hub));
        let host = Self(Arc::new(Inner {
            hub,
            idle: Mutex::new(Some(Idle {
                model,
                tools,
                history,
                trace,
            })),
            undo: Mutex::new(None),
            busy: Mutex::new(BusyState {
                mode: Busy::Idle,
                next_admin_seq: 0,
                op_epoch: 0,
                closing: false,
                inflight_idle: 0,
                inflight_live: 0,
            }),
            busy_changed: tokio::sync::Notify::new(),
            draining,
            stop,
            identity: Mutex::new(identity.clone()),
            seen: SeenNotices::default(),
            workers,
            pump: Mutex::new(Some(pump)),
            guard: Mutex::new(Some(guard)),
            context,
            runner,
            worker_runtime,
            abandon,
            registry,
            paths,
            project,
            session_id,
            lookback_entries: Mutex::new(std::collections::HashMap::new()),
            cwd,
            run_id,
            trace_file_path,
            max_steps,
            model_timeout,
            worker_timeout,
            recovery_nontrivial,
            pending_compaction_notice: Mutex::new(pending_compaction_notice),
        }));
        host.seed(identity);
        // The durable recovery report: published after the seed so it is
        // not the snapshot, but before clients attach.
        if let Some(recovery) = &recovery
            && recovery.nontrivial()
        {
            let unclean = matches!(
                recovery.exit_cause,
                Some(crate::stop_gate::ExitCause::UncleanExit)
            );
            host.0.hub.publish(HostEvent::Recovered(recovery.clone()));
            if unclean {
                host.0.hub.publish(HostEvent::Notice(
                    "上次未正常退出，可能存在未确认的孤儿 worker 进程".into(),
                ));
            }
        }
        host
    }

    /// Publishes the facts a snapshot carries before any event changes them,
    /// so an attach right after start sees the model, context, working
    /// state and unknown actions. Memory notices are left to
    /// `publish_status`, which the client calls once it listens.
    fn seed(&self, identity: ModelIdentity) {
        self.0.hub.publish(HostEvent::ModelChanged(identity));
        let facts = self
            .0
            .context
            .lock()
            .map(|runtime| (runtime.context_status(), runtime.working_state().clone()));
        match facts {
            Ok((status, working)) => {
                if let Some(error) = &status.prediction_error {
                    self.0.hub.publish(HostEvent::Notice(format!(
                        "context status unavailable: {error}"
                    )));
                }
                self.0.hub.publish(HostEvent::ContextStatus(status));
                self.0.hub.publish(HostEvent::WorkingStateChanged(working));
            }
            Err(_) => self
                .0
                .hub
                .publish(HostEvent::Notice("context lock poisoned".into())),
        }
    }

    pub(crate) fn subscribe(&self) -> HostSubscription {
        self.0.hub.attach()
    }

    /// The real-frontend subscription: like `subscribe`, plus the
    /// one-shot consumption of the pending compaction-maintenance
    /// notice. The receiver is created FIRST (`attach` builds it inside
    /// the hub lock); only then is the notice taken and published —
    /// publish assigns sequence under the same hub lock, strictly
    /// after this receiver exists, so the broadcast necessarily
    /// reaches it. Reversing the order would lose the notice entirely.
    /// The pending mutex guard is released before `publish` — the hub
    /// publish runs its tap chain under the hub state lock and there is
    /// no reason to nest that inside the pending lock. Remote attaches
    /// and internal subscriptions (catalog pump, dream runner) never
    /// come through here: the notice is reserved for a real local
    /// frontend. Consumed means consumed — no retry, no replay, no
    /// snapshot entry, whatever happens to the consumer afterwards.
    pub(crate) fn subscribe_frontend(&self) -> HostSubscription {
        let subscription = self.subscribe();
        let pending = { crate::locked(&self.0.pending_compaction_notice).take() };
        if let Some(text) = pending {
            self.0.hub.publish(HostEvent::Notice(text));
        }
        subscription
    }

    fn is_draining(&self) -> bool {
        self.0.draining.load(Ordering::Acquire)
    }

    pub(crate) fn is_closing(&self) -> bool {
        let busy = crate::locked(&self.0.busy);
        busy.closing || matches!(busy.mode, Busy::Closing)
    }

    fn busy(&self) -> Busy {
        crate::locked(&self.0.busy).mode.clone()
    }

    pub(super) fn set_busy(&self, next: Busy) {
        {
            let mut busy = crate::locked(&self.0.busy);
            busy.mode = next;
        }
        self.0.busy_changed.notify_waiters();
    }

    /// Ends a claimed turn or operation: records the accepted stop's cause
    /// (if any) under `busy`, resets the gate, and frees the host. Keeping
    /// the reset inside the `busy` lock is what stops a stop from leaking
    /// into — or being lost to — the next operation. Production callers
    /// go through `finish_operation` (which also publishes the terminal
    /// event); this is the bare release for ops that publish their own
    /// events (undo).
    pub(super) fn end_busy(&self, next: Busy) {
        {
            let mut busy = crate::locked(&self.0.busy);
            self.0.stop.reset();
            busy.mode = next;
        }
        self.0.busy_changed.notify_waiters();
    }

    fn claim_under_lock(&self, busy: &mut BusyState, next: Busy) -> Result<(), HostError> {
        match busy.mode {
            Busy::Idle => {
                // An exclusive idle op still in flight must finish
                // before a new claim — the model/context it mutates is
                // the one a turn would reuse.
                if busy.inflight_idle > 0 {
                    return Err(HostError::Busy);
                }
                if self.0.stop.is_stopped() && self.has_active_workers() {
                    // The accepted stop's cancels still own the host
                    // until the workers are verifiably gone (§3.4).
                    return Err(HostError::Busy);
                }
                self.0.stop.reset();
                // The new operation owns the bookkeeping: stale-epoch
                // cancel records (a deferred stop of an op that already
                // ended) are dropped here — dedup within one operation,
                // attribution by epoch across operations.
                busy.op_epoch += 1;
                self.0
                    .workers
                    .current_epoch
                    .store(busy.op_epoch, Ordering::Release);
                self.0.workers.prune_cancel_bookkeeping(busy.op_epoch);
                busy.mode = next;
                Ok(())
            }
            Busy::Turn { .. } | Busy::Admin { .. } => Err(HostError::Busy),
            Busy::Closing => Err(HostError::Closing),
            Busy::Failed => Err(HostError::Failed),
        }
    }

    /// Claims the host for a turn under `busy`: the variant itself
    /// records the turn id the targeted-stop check verifies against —
    /// written in the SAME hold as the mode, never in a second step —
    /// and publishes nothing yet: `TurnStarted` follows once the claim
    /// is durable.
    pub(super) fn claim_turn(&self, turn_id: u64) -> Result<String, HostError> {
        let external = format!("{}:{turn_id}", self.0.run_id);
        let mut busy = crate::locked(&self.0.busy);
        if busy.closing || self.is_draining() {
            return Err(HostError::Closing);
        }
        self.claim_under_lock(
            &mut busy,
            Busy::Turn {
                id: external.clone(),
            },
        )?;
        Ok(external)
    }

    /// Claims the host for a worker-management op; the op id is what
    /// targeted stops match (plan §4.2).
    pub(super) fn claim_admin(&self) -> Result<String, HostError> {
        let mut busy = crate::locked(&self.0.busy);
        if busy.closing || self.is_draining() {
            return Err(HostError::Closing);
        }
        let op_id = format!("{}:admin-{}", self.0.run_id, busy.next_admin_seq);
        busy.next_admin_seq += 1;
        self.claim_under_lock(&mut busy, Busy::Admin { id: op_id.clone() })?;
        Ok(op_id)
    }

    /// An idle-exclusive operation ticket (`model/switch`, `clear`,
    /// `undo`, context/memory reads): taken while `busy` is Idle/Failed,
    /// keeps `close` waiting until it drops and blocks the next claim
    /// while it lives (plan §9.3). Operations that must also run while a
    /// turn is live (`rename`, worker controls) take `begin_live_op`.
    pub(crate) fn begin_idle_op(&self) -> Result<HostTicket, HostError> {
        let mut busy = crate::locked(&self.0.busy);
        if busy.closing || self.is_draining() {
            return Err(HostError::Closing);
        }
        match busy.mode {
            Busy::Idle | Busy::Failed => {}
            Busy::Turn { .. } | Busy::Admin { .. } => return Err(HostError::Busy),
            Busy::Closing => return Err(HostError::Closing),
        }
        busy.inflight_idle = busy.inflight_idle.saturating_add(1);
        Ok(HostTicket {
            host: self.clone(),
            kind: TicketKind::Idle,
        })
    }

    /// A live-op ticket: admitted any time the host isn't fenced —
    /// including while a turn runs (memory/control sends belong to the
    /// running turn's lifetime; `close` waits for them through
    /// `wait_inflight_zero`, plan §9.3).
    pub(crate) fn begin_live_op(&self) -> Result<HostTicket, HostError> {
        let mut busy = crate::locked(&self.0.busy);
        if busy.closing || self.is_draining() || matches!(busy.mode, Busy::Closing) {
            return Err(HostError::Closing);
        }
        busy.inflight_live = busy.inflight_live.saturating_add(1);
        Ok(HostTicket {
            host: self.clone(),
            kind: TicketKind::Live,
        })
    }

    /// `consume_startup_notice` selects the real-frontend subscription
    /// (consuming the pending compaction notice) for local clients;
    /// remote attaches subscribe like any internal consumer — they
    /// receive the broadcast when a local frontend consumes, but never
    /// consume it themselves. A failed admission consumes nothing:
    /// `begin_live_op` runs before any subscription exists.
    pub(crate) fn begin_attach(
        &self,
        consume_startup_notice: bool,
    ) -> Result<(HostTicket, HostSubscription), HostError> {
        let ticket = self.begin_live_op()?;
        let subscription = if consume_startup_notice {
            self.subscribe_frontend()
        } else {
            self.subscribe()
        };
        Ok((ticket, subscription))
    }

    /// Waits until all accepted idle-exclusive and live tickets have dropped.
    pub(crate) async fn wait_inflight_zero(&self) {
        loop {
            let notified = self.0.busy_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let busy = crate::locked(&self.0.busy);
                if busy.inflight_idle == 0 && busy.inflight_live == 0 {
                    return;
                }
            }
            notified.await;
        }
    }

    pub(super) fn unconfirmed_workers(&self) -> u64 {
        // Only THIS operation's epoch counts: cancels a deferred earlier
        // stop sent under its own epoch never leak into this op's report.
        let epoch = crate::locked(&self.0.busy).op_epoch;
        let cancelled = crate::locked(&self.0.workers.cancelled);
        let pending = self
            .0
            .worker_runtime
            .active()
            .iter()
            .filter(|address| {
                cancelled
                    .get(&(address.task_id.clone(), address.generation))
                    .is_some_and(|stamped| *stamped == epoch)
            })
            .count() as u64;
        pending
            + crate::locked(&self.0.workers.stop_failures)
                .get(&epoch)
                .copied()
                .unwrap_or(0)
    }

    /// The single ordered completion of a turn/admin claim (plan §4.2):
    /// inside ONE busy hold it (1) records the accepted stop's cause,
    /// (2) flushes a still-pending stop-finish for THIS operation
    ///    (publish + cause; worker cancels are flushed right after by the
    ///    caller — I/O never runs under `busy`),
    /// (3) publishes the terminal event — so it can never arrive after a
    ///    next-turn Started, and `catalog/status` read right after the
    ///    event already sees the released mode —
    /// (4) resets the gate/cancel bookkeeping and frees the host.
    /// `event` is built by the caller with the cause that was live for
    /// THIS operation (the gate is read and reset inside the same hold —
    /// no empty cause, no next-turn bleed).
    pub(super) fn finish_operation(
        &self,
        next: Busy,
        event: impl FnOnce(Option<StopCause>) -> HostEvent,
    ) {
        {
            let mut busy = crate::locked(&self.0.busy);
            let cause = self.0.stop.cause();
            self.0.hub.publish(event(cause));
            self.0.stop.reset();
            // Cancel bookkeeping is pruned by the NEXT claim (epoch
            // bump), not here: a deferred stop's send must still dedup
            // against this operation's records after it ended.
            busy.mode = next;
        }
        self.0.busy_changed.notify_waiters();
    }

    pub(crate) fn close_admission<R>(
        &self,
        cancel_workers: bool,
        f: impl FnOnce() -> R,
    ) -> Result<R, HostError> {
        // `active()` is read before `busy` — the worker runtime's own
        // lock never nests under `busy` (the B1 ordering rule).
        let has_workers = self.has_active_workers();
        let mut busy = crate::locked(&self.0.busy);
        if !busy.closing && !cancel_workers {
            // Original close semantics: ANY live work — a running
            // turn/admin OR tracked workers still exiting in Idle —
            // refuses an unconfirmed close. `cancelWorkers: true` is the
            // caller's explicit confirmation to cancel them.
            if matches!(busy.mode, Busy::Turn { .. } | Busy::Admin { .. }) || has_workers {
                return Err(HostError::TurnRunning);
            }
        }
        busy.closing = true;
        Ok(f())
    }

    pub(crate) fn under_busy_lock<R>(&self, f: impl FnOnce() -> R) -> R {
        let _busy = crate::locked(&self.0.busy);
        f()
    }

    /// Whether any worker process is still tracked, including ones whose
    /// exit is not yet confirmed — decides the second Ctrl+C's exit kind.
    pub(crate) fn has_active_workers(&self) -> bool {
        !self.0.worker_runtime.active().is_empty()
    }

    /// Waits until every tracked worker's exit is confirmed. There is no
    /// deadline (design §3.4): a worker whose stop cannot be proven stays
    /// `active` — it is never declared stopped on a timeout. Confirmed
    /// stops go through `record_stop` (which marks the task Interrupted)
    /// and `clear_recovered` (which releases the runtime address). The
    /// escape is `force_exit`, not this path.
    pub(crate) async fn await_active_workers_stopped(&self) {
        loop {
            let active = self.0.worker_runtime.active();
            if active.is_empty() {
                return;
            }
            let paths = self.0.paths.clone();
            let project = self.0.project.clone();
            let runtime = self.0.worker_runtime.clone();
            // `confirm_stopped` reads task locks and runs process queries:
            // synchronous I/O that belongs off the async worker.
            tokio::task::spawn_blocking(move || {
                for address in active {
                    match verify_worker_exit(&paths, project.clone(), &address.task_id) {
                        WorkerExit::Proven => {
                            let _ = runtime.clear_recovered(&address.task_id);
                        }
                        WorkerExit::Pending => {}
                    }
                }
            })
            .await
            .expect("worker exit verification task panicked");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Test-facing count of mounted tool definitions — proves rebind
    /// replacement and abort restoration without touching internals.
    #[cfg(test)]
    pub(crate) fn tools_snapshot_len(&self) -> usize {
        crate::locked(&self.0.idle)
            .as_ref()
            .map(|idle| idle.tools.definitions().len())
            .unwrap_or(0)
    }

    pub(crate) fn is_running(&self) -> bool {
        matches!(self.busy(), Busy::Turn { .. } | Busy::Admin { .. })
    }

    /// A main agent turn (not a worker operation) is in progress.
    pub(crate) fn turn_running(&self) -> bool {
        matches!(self.busy(), Busy::Turn { .. })
    }

    /// A stop request was accepted for the current — or, with workers
    /// still exiting, the previous — operation.
    pub(crate) fn stop_accepted(&self) -> bool {
        self.0.stop.is_stopped()
    }

    /// Returns once no turn or worker operation is running.
    pub(crate) async fn wait_idle(&self) {
        loop {
            let notified = self.0.busy_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.is_running() {
                return;
            }
            notified.await;
        }
    }

    pub(crate) fn identity(&self) -> ModelIdentity {
        crate::locked(&self.0.identity).clone()
    }

    fn set_identity(&self, identity: &ModelIdentity) {
        *crate::locked(&self.0.identity) = identity.clone();
        self.0
            .hub
            .publish(HostEvent::ModelChanged(identity.clone()));
    }

    pub(crate) fn registry(&self) -> &ModelRegistry {
        &self.0.registry
    }

    pub(crate) fn context(&self) -> &SharedContext {
        &self.0.context
    }

    /// Whether this host still holds the session lock. Checked BEFORE the
    /// context lock (never nested, like `fork_source_blocking`): a host
    /// whose close already released the guard must not serve its memory
    /// as the live file.
    pub(crate) fn holds_session_lock(&self) -> bool {
        crate::locked(&self.0.guard).is_some()
    }

    pub(crate) fn runner(&self) -> &Arc<WorkAgentRunner> {
        &self.0.runner
    }

    pub(crate) fn worker_runtime(&self) -> &WorkerRuntime {
        &self.0.worker_runtime
    }

    pub(crate) fn paths(&self) -> &RuagentPaths {
        &self.0.paths
    }

    /// This host's lookback entry of one task: admitted on first use
    /// (the canonical server-wide entry), dropped with `close`. Pure
    /// memory — the membership decision that gates it happens in the
    /// caller before this is invoked.
    pub(crate) fn lookback_entry(
        &self,
        registry: &Arc<crate::worker::lookback::cache::ActivityRegistry>,
        task_id: &str,
    ) -> Arc<crate::worker::lookback::cache::Entry> {
        crate::worker::lookback::cache::anchor_entry(
            &self.0.lookback_entries,
            registry,
            &self.0.project.key,
            task_id,
        )
    }

    pub(crate) fn project(&self) -> &ProjectIdentity {
        &self.0.project
    }

    pub(crate) fn session_id(&self) -> &str {
        &self.0.session_id
    }

    /// The session's working directory (`last_cwd`), used instead of the
    /// process working directory.
    pub(crate) fn cwd(&self) -> &Path {
        &self.0.cwd
    }

    pub(crate) fn run_id(&self) -> &str {
        &self.0.run_id
    }

    /// The session's event hub: the notification pipeline mounts its
    /// non-blocking tap here (plan stop-notifications).
    pub(crate) fn hub(&self) -> &Arc<super::hub::EventHub> {
        &self.0.hub
    }

    /// Whether the open published a nontrivial crash-recovery report;
    /// the notifier turns it into the (late) recovery notice.
    pub(crate) fn recovery_nontrivial(&self) -> bool {
        self.0.recovery_nontrivial
    }

    pub(crate) fn trace_file_path(&self) -> &str {
        &self.0.trace_file_path
    }

    pub(crate) fn matches_overrides(
        &self,
        max_steps: Option<u64>,
        request_timeout_secs: Option<u64>,
        worker_timeout_secs: Option<u64>,
        trace_file_path: Option<&str>,
    ) -> bool {
        if let Some(steps) = max_steps
            && steps as usize != self.0.max_steps
        {
            return false;
        }
        if let Some(secs) = request_timeout_secs
            && secs != self.0.model_timeout.as_secs()
        {
            return false;
        }
        if let Some(secs) = worker_timeout_secs
            && secs != self.0.worker_timeout.as_secs()
        {
            return false;
        }
        if let Some(trace) = trace_file_path {
            let resolved = if Path::new(trace).is_absolute() {
                trace.to_owned()
            } else {
                self.0.cwd.join(trace).to_string_lossy().into_owned()
            };
            if resolved != self.0.trace_file_path {
                return false;
            }
        }
        true
    }

    /// Tail fork of this hosted session (§2.3): claims the host for an
    /// admin op, takes the read-only snapshot with the host's own guard
    /// — comparing the in-memory context hash with the disk file — and
    /// RELEASES the admin claim as soon as the independent snapshot
    /// exists. The publish (its Git worktree operations can take real
    /// time on a large repository) then runs without the claim, so the
    /// host is not needlessly Busy for other operations. Runs
    /// synchronously; callers put it on the blocking pool.
    pub(crate) fn fork_source_blocking(
        &self,
        title: Option<&str>,
        target: crate::session::ForkTarget,
    ) -> Result<crate::session::ForkedSession, HostError> {
        self.claim_admin()?;
        let snapshot = self.fork_claimed(target);
        self.end_busy(Busy::Idle);
        let fork = snapshot?;
        crate::session::fork_publish(&self.0.paths, &self.0.project, fork, title, target)
            .map_err(|error| HostError::Other(error.to_string()))
    }

    fn fork_claimed(
        &self,
        target: crate::session::ForkTarget,
    ) -> Result<crate::session::ForkSource, HostError> {
        let kernel = |error: std::io::Error| HostError::Other(error.to_string());
        let live_token = {
            let context = crate::locked(&self.0.context);
            context.source_wire()
        };
        let fork = {
            let guard = crate::locked(&self.0.guard);
            let guard = guard.as_ref().ok_or(HostError::Closing)?;
            crate::session::fork_source(
                &self.0.paths,
                &self.0.project,
                guard,
                &self.0.session_id,
                live_token.as_deref(),
                target,
            )
            .map_err(kernel)?
        };
        Ok(fork)
    }

    pub(crate) fn take_dropped_activity(&self) -> usize {
        self.0.workers.take_dropped_activity()
    }

    pub(crate) fn pending_questions(&self) -> usize {
        self.0.hub.pending_questions()
    }

    /// Task ids of every worker queued since this host started, including
    /// tasks started without a model call.
    pub(crate) fn worker_task_ids(&self) -> Vec<String> {
        self.0.hub.worker_task_ids()
    }

    /// Publishes the current context status and unseen memory notices.
    pub(crate) fn publish_status(&self) {
        self.publish_status_if(true);
    }

    /// `publish_status` with `predict` controlling whether a forecast may
    /// start; after a stopped turn ends it publishes the status as read.
    pub(super) fn publish_status_if(&self, predict: bool) {
        if let Err(error) = publish_context_facts(
            &self.0.hub,
            &self.0.context,
            &self.0.seen,
            true,
            false,
            predict,
        ) {
            self.0.hub.publish(HostEvent::Notice(format!(
                "context status unavailable: {error}"
            )));
        }
    }

    fn with_idle<T>(
        &self,
        use_idle: impl FnOnce(&mut Idle) -> Result<T, String>,
    ) -> Result<T, HostError> {
        match self.busy() {
            Busy::Turn { .. } | Busy::Admin { .. } => return Err(HostError::Busy),
            Busy::Closing => return Err(HostError::Closing),
            Busy::Idle | Busy::Failed => {}
        }
        let mut idle = crate::locked(&self.0.idle);
        let idle = idle.as_mut().ok_or(HostError::Failed)?;
        use_idle(idle).map_err(HostError::Other)
    }

    /// Trace write error from the last turn, if any.
    pub(crate) fn take_trace_error(&self) -> Result<Option<String>, HostError> {
        self.with_idle(|idle| Ok(idle.trace.take_error()))
    }

    pub(crate) fn history(&self) -> Result<Vec<Message>, HostError> {
        self.with_idle(|idle| Ok(idle.history.clone()))
    }

    pub(crate) fn clear(&self) -> Result<(), HostError> {
        let _ticket = self.begin_idle_op()?;
        self.with_idle(|idle| {
            idle.model
                .clear_context()
                .map(|()| idle.history.clear())
                .map_err(|error| error.to_string())
        })?;
        self.forget_undo_point();
        // Same facts `/undo` publishes: `/clear` empties the working
        // state too, so clients see the todos clear (plan §5.3.2).
        if let Err(error) =
            publish_context_facts(&self.0.hub, &self.0.context, &self.0.seen, true, true, true)
        {
            self.0.hub.publish(HostEvent::Notice(format!(
                "context status unavailable: {error}"
            )));
        }
        Ok(())
    }

    pub(crate) fn switch_model(
        &self,
        provider: &str,
        model: &str,
    ) -> Result<ModelIdentity, HostError> {
        let _ticket = self.begin_idle_op()?;
        let context = self.0.context.clone();
        let timeout = self.0.model_timeout;
        let registry = &self.0.registry;
        let identity = self.with_idle(|idle| {
            crate::model::switch_model(&mut idle.model, registry, provider, model, context, timeout)
                .map(|(identity, _)| identity)
                .map_err(|error| error.to_string())
        })?;
        self.set_identity(&identity);
        self.publish_reconfigured_prediction();
        Ok(identity)
    }

    pub(crate) fn switch_effort(&self, effort: Option<String>) -> Result<ModelIdentity, HostError> {
        let _ticket = self.begin_idle_op()?;
        let context = self.0.context.clone();
        let timeout = self.0.model_timeout;
        let registry = &self.0.registry;
        let current = self.identity();
        let identity = self.with_idle(|idle| {
            crate::model::switch_effort(
                &mut idle.model,
                registry,
                &current,
                effort,
                context,
                timeout,
            )
            .map_err(|error| error.to_string())
        })?;
        self.set_identity(&identity);
        self.publish_reconfigured_prediction();
        Ok(identity)
    }

    fn publish_reconfigured_prediction(&self) {
        if let Err(error) = self.with_idle(|idle| {
            idle.model
                .preview(&idle.tools.definitions())
                .map_err(|error| error.to_string())
        }) {
            crate::locked(&self.0.context).fail_context_prediction(
                crate::context::ContextError::InvalidMessage(error.to_string()),
            );
        }
        // Publishes the failed status and an explicit Notice, while leaving
        // the successfully changed identity/model available for recovery.
        self.publish_status();
    }

    pub(super) fn last_message_id(&self) -> Option<u64> {
        crate::locked(&self.0.context).last_message_id()
    }

    /// Changes of this session's published list time (the last
    /// conversation message), for catalog notifications.
    pub(crate) fn last_message_changes(&self) -> tokio::sync::watch::Receiver<Option<String>> {
        crate::locked(&self.0.context).subscribe_last_message()
    }

    /// First and last id of the messages persisted after message `before`
    /// (all messages if `None`), if any.
    pub(super) fn messages_after(&self, before: Option<u64>) -> Option<(u64, u64)> {
        let runtime = crate::locked(&self.0.context);
        let first = runtime.first_message_after(before)?;
        Some((first, runtime.last_message_id()?))
    }

    /// Stops the running turn: the request is accepted at once — the turn
    /// ends after the step that is already running, not before it — and
    /// every active worker is cancelled with the stop's cause. A worker
    /// that registers later is cancelled when its `ControlReady` arrives.
    /// A stop is never withdrawable; a repeated request only confirms.
    ///
    /// The status check and the acceptance linearize under the same
    /// `busy` lock that `claim`/`end_busy` use (order: busy -> gate), so
    /// a late stop can never hit the next operation — and `finish_stop`
    /// re-verifies the captured operation ids under the same lock before
    /// it publishes `StopRequested` or cancels a single worker: a stop
    /// accepted while turn A ran can never label or cancel turn B even
    /// if A ended and B started while the request was deferred. The
    /// pending checkpoint is left to `finish_stopped`/the commit claim —
    /// `stop` touches no context lock and no disk, so it always returns
    /// at once.
    pub(crate) fn stop(&self, cause: StopCause) -> Result<StopReport, HostError> {
        // Worker addresses are snapshotted BEFORE `busy` is taken
        // (worker_runtime.active() locks its own state — it must never
        // run under `busy`, which is the constraint the previous round
        // broke). Reading first only widens the snapshot toward
        // already-active workers; workers that register between the
        // snapshot and the accepted gate see the stopped gate at
        // `drain` and get their cancel there.
        let addresses = self.0.worker_runtime.active();
        let (snapshot, expected, op_epoch) = {
            let busy = crate::locked(&self.0.busy);
            match busy.mode {
                // Idle with workers still exiting still accepts the
                // stop: cancelling them is exactly what it means. Idle
                // with nothing left reports NotRunning.
                Busy::Idle if !addresses.is_empty() => {}
                Busy::Idle => return Err(HostError::NotRunning),
                Busy::Failed => return Err(HostError::Failed),
                Busy::Closing => return Err(HostError::Closing),
                Busy::Turn { .. } | Busy::Admin { .. } => {}
            }
            (
                self.0.stop.request_stop(cause),
                busy_ids(&busy),
                busy.op_epoch,
            )
        };
        self.finish_stop(cause, snapshot, expected, op_epoch, addresses)
    }

    /// Publishes an event on the session's own hub — the path daemon
    /// tasks and tests use so attached clients see the same
    /// `session/event`s the local host emits.
    #[allow(dead_code)] // test evidence path: connection_stage4_tests drives worker events through it
    pub(crate) fn publish_host_event(&self, event: HostEvent) {
        self.0.hub.publish(event);
    }

    /// Targeted stop for RPC `turn/stop`: verifies `target` under the `busy`
    /// lock so a late stop never hits a subsequent turn or admin operation,
    /// and never cancels unrelated exiting workers in Idle state. The
    /// publish/cancel side re-verifies the same ids before acting.
    pub(crate) fn stop_targeted(
        &self,
        cause: StopCause,
        target: StopTarget,
    ) -> Result<StopReport, HostError> {
        // Same ordering as `stop`: the worker snapshot precedes `busy`
        // so `active()`'s own lock never nests under it.
        let addresses = self.0.worker_runtime.active();
        let (snapshot, expected, op_epoch) = {
            let busy = crate::locked(&self.0.busy);
            match &busy.mode {
                Busy::Closing => return Err(HostError::Closing),
                Busy::Failed => return Err(HostError::Failed),
                // A targeted stop on an idle host is still a mismatch
                // against the recorded last operation — the client asked
                // about a specific turn, not "whatever is running"
                // (plan §4.2: TURN_MISMATCH, not NOT_RUNNING).
                Busy::Idle => {
                    return Err(HostError::TurnMismatch {
                        current_turn_id: None,
                        current_admin_op_id: None,
                    });
                }
                Busy::Turn { id: current } => match &target {
                    StopTarget::TurnId(id) if id == current => {}
                    _ => {
                        return Err(HostError::TurnMismatch {
                            current_turn_id: Some(current.clone()),
                            current_admin_op_id: None,
                        });
                    }
                },
                Busy::Admin { id: current } => match &target {
                    StopTarget::AdminOpId(id) if id == current => {}
                    _ => {
                        return Err(HostError::TurnMismatch {
                            current_turn_id: None,
                            current_admin_op_id: Some(current.clone()),
                        });
                    }
                },
            }
            (
                self.0.stop.request_stop(cause),
                busy_ids(&busy),
                busy.op_epoch,
            )
        };
        self.finish_stop(cause, snapshot, expected, op_epoch, addresses)
    }

    /// Test-only interleave point: parks between accept and finish under
    /// the two-phase gate (`STOP_FINISH_GATE`); production never pauses.
    #[cfg(test)]
    fn pause_finish_barrier() {
        let gate = STOP_FINISH_GATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (arrived, proceed) = match gate.as_ref() {
            Some(gate) => (gate.arrived.clone(), gate.proceed.clone()),
            None => return,
        };
        drop(gate);
        arrived.wait();
        proceed.wait();
    }

    /// Re-verify + publish + target use happen under ONE busy hold:
    /// the window "verified for A → A ended → B claimed → the old stop
    /// still publishes/cancels into B" cannot exist — no claim can
    /// interleave inside the hold, and the only workers the delayed
    /// `send_cancel` (I/O, outside `busy`) may reach are the addresses
    /// snapshotted at accept time, so B's workers registered after
    /// accept are never targets (plan §4.2).
    fn finish_stop(
        &self,
        cause: StopCause,
        snapshot: crate::stop_gate::GateSnapshot,
        expected: (Option<String>, Option<String>),
        op_epoch: u64,
        addresses: Vec<crate::worker::runtime::WorkerAddress>,
    ) -> Result<StopReport, HostError> {
        #[cfg(test)]
        Self::pause_finish_barrier();
        // The first cause wins: a manual stop followed by a graceful exit
        // is still reported — and recorded — as manual_stop.
        let cause = snapshot.cause.unwrap_or(cause);
        {
            let busy = crate::locked(&self.0.busy);
            let still_live = if expected.0.is_none() && expected.1.is_none() {
                // Untargeted idle-with-exiting-workers accept: applies
                // only while no new operation was claimed since.
                matches!(busy.mode, Busy::Idle)
            } else {
                let (current_turn, current_admin) = busy_ids(&busy);
                current_turn == expected.0
                    && current_admin == expected.1
                    && matches!(
                        busy.mode,
                        Busy::Turn { .. } | Busy::Admin { .. } | Busy::Idle
                    )
            };
            if still_live {
                // Publish INSIDE the same hold: a next claim cannot
                // slip between the check and the event — a Started can
                // never precede this StopRequested while the stop's own
                // operation is what Busy still records.
                self.0.hub.publish(HostEvent::StopRequested { cause });
            }
        }
        // The accepted stop's sends ALWAYS complete — against the
        // addresses snapshotted at accept time (only its own operation's
        // workers are in it: B's workers registered later can never be
        // targets). Without `still_live` the publish is suppressed so B
        // is never labelled, but the stop's own work still finishes:
        // its cancels are recorded under the epoch they were ACCEPTED
        // under (`op_epoch`), which the next claim already pruned from
        // the live scope — the sends finish, the bookkeeping can never
        // inflate a later operation's unconfirmed count.
        let worker_cancels = addresses
            .into_iter()
            .map(|address| self.0.workers.send_cancel(&address, cause, op_epoch))
            .collect();
        Ok(StopReport {
            cause,
            target_turn: None,
            worker_cancels,
            server_rejection: None,
        })
    }

    /// Runs a worker management operation (`/worker run`, inspect, import,
    /// resolve, close). It occupies the host like a turn does. `label` names
    /// it for clients.
    pub(crate) fn run_admin<F>(&self, label: &str, operation: F) -> Result<(), HostError>
    where
        F: Future<Output = Result<String, String>> + Send + 'static,
    {
        self.run_admin_op(label, operation).map(|_| ())
    }

    pub(crate) fn run_admin_op<F>(&self, label: &str, operation: F) -> Result<String, HostError>
    where
        F: Future<Output = Result<String, String>> + Send + 'static,
    {
        self.run_admin_op_hooked(label, |_| {}, operation)
    }

    /// `run_admin_op` plus a hook that runs after the claim but BEFORE
    /// `AdminStarted` is published: observers of the ordered event stream
    /// (the notification classifier) can rely on the hook's bookkeeping
    /// being in place when the started event arrives.
    pub(crate) fn run_admin_op_hooked<F>(
        &self,
        label: &str,
        pre_publish: impl FnOnce(&str),
        operation: F,
    ) -> Result<String, HostError>
    where
        F: Future<Output = Result<String, String>> + Send + 'static,
    {
        let op_id = self.claim_admin()?;
        pre_publish(&op_id);
        self.0.hub.publish(HostEvent::AdminStarted {
            op_id: op_id.clone(),
            label: label.to_owned(),
        });
        let host = self.clone();
        tokio::spawn(async move {
            let joined = tokio::spawn(operation).await;
            host.0.workers.drain(&host.0.hub);
            let end = match joined {
                Ok(Ok(output)) => AdminEnd::Ok(output),
                Ok(Err(error)) => AdminEnd::Err(error),
                Err(error) => AdminEnd::Panicked(error.to_string()),
            };
            // Read before `end_busy` resets the gate: if a stop was
            // accepted while the operation ran, publish the read state
            // without starting a new prediction.
            let stop_requested = host.0.stop.is_stopped();
            // A stopped operation that left cancelled workers does not
            // release the host until their exit is confirmed — no
            // deadline; `force_exit` is the escape (§3.4/§3.5).
            if stop_requested && host.has_active_workers() {
                host.await_active_workers_stopped().await;
            }
            // Same ordered completion as turn end: AdminFinished is
            // published inside the busy hold that frees the claim — no
            // later Started can precede it, and post-release status/undo
            // work never makes a new op report Busy.
            host.finish_operation(Busy::Idle, |_| HostEvent::AdminFinished(end));
            host.publish_status_if(!stop_requested);
            host.reassess_undo_point();
        });
        Ok(op_id)
    }

    /// Renames the session with the lock this host holds.
    pub(crate) fn rename(&self, title: &str) -> Result<(), HostError> {
        let _ticket = self.begin_live_op()?;
        let guard = crate::locked(&self.0.guard);
        let guard = guard.as_ref().ok_or(HostError::Closing)?;
        crate::session::rename_locked(
            &self.0.paths,
            &self.0.project,
            &self.0.session_id,
            guard,
            title,
        )
        .map_err(|error| HostError::Other(error.to_string()))
    }

    /// Releases the session: shuts the worker runner down and stops the
    /// session lock, in the order the terminal used before the split. The
    /// caller makes sure no turn or operation is running; a failed host is
    /// closed too. A second call returns at once.
    pub(crate) async fn close(&self) -> std::io::Result<()> {
        match self.close_with_outcome().await? {
            HostCloseOutcome::Clean => Ok(()),
            HostCloseOutcome::GuardStopWarning(warning) => Err(std::io::Error::other(warning)),
        }
    }

    pub(crate) async fn close_with_outcome(&self) -> std::io::Result<HostCloseOutcome> {
        {
            let mut busy = crate::locked(&self.0.busy);
            match busy.mode {
                Busy::Turn { .. } | Busy::Admin { .. } => {
                    return Err(std::io::Error::other(
                        "cannot close the session while a turn or worker operation is running",
                    ));
                }
                Busy::Closing => return Ok(HostCloseOutcome::Clean),
                Busy::Idle | Busy::Failed => {
                    if busy.inflight_idle > 0 || busy.inflight_live > 0 {
                        debug_assert!(
                            false,
                            "close_with_outcome called while inflight tickets remain"
                        );
                        return Err(std::io::Error::other(
                            "cannot close the session while admitted operations are still in flight",
                        ));
                    }
                    busy.closing = true;
                    busy.mode = Busy::Closing;
                }
            }
        }
        // A graceful close first cancels every tracked worker — a
        // running worker will not end on its own — then waits for their
        // verifiable exit before the session lock is released. There is
        // no deadline: `force_exit` is the path that does not wait.
        for address in self.0.worker_runtime.active() {
            let _ = self.0.workers.send_cancel(
                &address,
                crate::stop_gate::StopCause::GracefulExit,
                u64::MAX, // teardown: attributed to no operation
            );
        }
        self.await_active_workers_stopped().await;
        self.0.busy_changed.notify_waiters();
        self.0.hub.publish(HostEvent::Closing);
        if let Some(pump) = crate::locked(&self.0.pump).take() {
            pump.abort();
        }
        // The host's lookback entries die with the close (design §6):
        // the server registry holds them only weakly, so generations
        // without another host or in-flight work end here — the OS
        // reclaims the unlinked files. In-flight builds and pages were
        // waited out through the inflight tickets before close ran.
        // The entries are TAKEN inside the lock and dropped outside
        // it: if this close releases the last strong reference of a
        // generation, its file and projection destructors run here on
        // this async task, never inside the table lock.
        let lookback_entries = std::mem::take(&mut *crate::locked(&self.0.lookback_entries));
        drop(lookback_entries);
        let guard = crate::locked(&self.0.guard).take();
        let stopped = guard.map_or(Ok(()), SessionGuard::stop);
        self.0.hub.publish(HostEvent::Closed);
        match stopped {
            Ok(()) => Ok(HostCloseOutcome::Clean),
            Err(error) => Ok(HostCloseOutcome::GuardStopWarning(format!(
                "guard stop failed ({error}); lock released via Drop — lock file may still hold current daemon pid, so same-process reopen may report SESSION_OWNED until daemon restart and explicit session/open"
            ))),
        }
    }
}

/// Whether one tracked worker's exit is verifiably over.
enum WorkerExit {
    /// A positive stop proof (cleanup flags, dead process group, a
    /// reboot): the address may be cleared.
    Proven,
    /// Nothing proved the exit — a held task lock, a missing/unreadable
    /// record, live or unverifiable processes, a query error. The worker
    /// stays `active`; it is never declared stopped without evidence.
    Pending,
}

/// Proves one active worker address dead — off the async thread, since
/// `confirm_stopped` reads task locks and queries processes. An address
/// still in `active` was never finalized by its lease, so a terminal
/// record status alone is NOT proof its processes exited — `finish()`
/// writes Completed/Failed/NeedsReview even when cleanup failed. Only a
/// positive `confirm_stopped` proof (cleanup flags, dead process group,
/// a reboot) clears the address; everything else — Unconfirmed, a held
/// task lock, a missing/unreadable record, a query error — stays
/// `Pending` and active, never guessed stopped. A proven stop is written
/// back through `record_stop` while its task lock is held, so the record
/// shows `Interrupted`, not `Running`, for the next open.
fn verify_worker_exit(paths: &RuagentPaths, project: ProjectIdentity, task_id: &str) -> WorkerExit {
    let tasks = crate::worker::task::WorkTaskStore::read_only(paths, project);
    let Ok(Some(record)) = tasks.load(task_id) else {
        return WorkerExit::Pending;
    };
    // Same `claimed_at` `repair_unanswered_calls` uses: the record's own
    // last update, so a reboot after it counts as proof.
    let claimed_at = std::time::UNIX_EPOCH + Duration::from_millis(record.updated_at_ms);
    match crate::worker::stop::confirm_stopped(&tasks, task_id, claimed_at) {
        Ok(crate::worker::stop::StopEvidence::Confirmed(proof)) => {
            match tasks.record_stop(task_id, &proof) {
                Ok(Some(_)) | Ok(None) => WorkerExit::Proven,
                Err(_) => WorkerExit::Pending,
            }
        }
        _ => WorkerExit::Pending,
    }
}

/// Test-only interleave point: a two-phase gate parks `finish_stop`
/// between accept and the atomic verify/publish phase. Phase 1
/// (`arrived`) confirms the stop thread is parked INSIDE the finish;
/// phase 2 (`proceed`) is released by the test only AFTER it finished the
/// operation and claimed the next one — the exact interleave a deferred
/// stop must survive.
#[cfg(test)]
struct StopFinishGate {
    arrived: Arc<std::sync::Barrier>,
    proceed: Arc<std::sync::Barrier>,
}

#[cfg(test)]
static STOP_FINISH_GATE: Mutex<Option<StopFinishGate>> = Mutex::new(None);

#[cfg(test)]
fn arm_stop_finish_gate() -> StopFinishGate {
    let gate = StopFinishGate {
        arrived: Arc::new(std::sync::Barrier::new(2)),
        proceed: Arc::new(std::sync::Barrier::new(2)),
    };
    *STOP_FINISH_GATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(StopFinishGate {
        arrived: gate.arrived.clone(),
        proceed: gate.proceed.clone(),
    });
    gate
}

#[cfg(test)]
fn disarm_stop_finish_gate() {
    *STOP_FINISH_GATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::host::{HostEvent, OpenSession};
    use crate::worker::runtime::WorkerControl;
    use std::path::PathBuf;

    /// A real SessionHost built the production way (open_session_runtime
    /// on a session the real `session::create` made) — only the model
    /// endpoint is a never-answering stub: nothing is faked. The home is
    /// mode-0700 under /private/tmp and removed on drop.
    pub(crate) struct TestFixture {
        root: PathBuf,
        pub(crate) host: SessionHost,
        pub(crate) subscription: HostSubscription,
        pub(crate) paths: crate::project::RuagentPaths,
        pub(crate) project_root: PathBuf,
    }

    impl Drop for TestFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// A fully real host fixture for unit tests across the crate —
    /// production-opened session, 0700 temp home, cleaned on drop.
    pub(crate) fn test_host() -> TestFixture {
        test_host_in(std::env::temp_dir().join(format!("ruagent-ut-{}", uuid::Uuid::new_v4())))
    }

    /// `test_host` at a caller-chosen root — tests that need the root
    /// path itself to carry meaning (e.g. a marker substring in the
    /// context file's parent) pick it; everything else uses `test_host`.
    pub(crate) fn test_host_in(root: PathBuf) -> TestFixture {
        test_host_at(root, false)
    }

    /// `test_host_in` with the project's Git flag chosen: the identity
    /// is recorded as a Git project without running Git, the same shape
    /// `ProjectIdentity::from_recorded_root` gives a resumed session.
    fn test_host_at(root: PathBuf, is_git: bool) -> TestFixture {
        use std::os::unix::fs::PermissionsExt;
        let home = root.join("home");
        let project_root = root.join("project");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project_root).unwrap();
        // Canonicalized like the production discovery path (ProjectIdentity::
        // discover canonicalizes): Workspace::new canonicalizes the same root,
        // and an uncanonicalized /tmp-symlinked fixture root would make every
        // delegation die at the cwd-vs-project-root equality check before the
        // validation the tests target.
        let project_root = std::fs::canonicalize(&project_root).unwrap();
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(
            home.join("config.toml"),
            "defaultProvider = \"local\"\ndefaultModel = \"first\"\n\
             [providers.local]\nbaseUrl = \"http://127.0.0.1:1/v1\"\n\
             api = \"responses\"\napiKey = \"ut-no-network\"\n\
             [[providers.local.models]]\nid = \"first\"\nname = \"First\"\n\
             contextWindow = 110000\nmaxInputTokens = 100000\nmaxOutputTokens = 10000\n",
        )
        .unwrap();
        let paths = crate::project::RuagentPaths::from_root_for_test(home.clone());
        let fixture_paths = paths.clone();
        let project =
            crate::project::ProjectIdentity::from_recorded_root(&project_root, is_git).unwrap();
        let config = crate::config::AppConfig::load(
            &home.join("config.toml"),
            &project_root.join(".ruagent/config.toml"),
            &[],
        )
        .unwrap();
        let (model_config, identity) = config.registry.resolve_model("local", "first").unwrap();
        let (metadata, guard) = crate::session::create(
            &paths,
            &project,
            &project_root,
            "local/first",
            "stop-order test",
            &uuid::Uuid::new_v4().to_string(),
            None,
        )
        .unwrap();
        let runtime = crate::host::open_session_runtime(
            OpenSession {
                paths,
                project,
                config,
                model_config,
                identity,
                metadata,
                guard,
                context: None,
                context_writer: None,
                recovery: None,
            },
            &project_root,
            false,
        )
        .unwrap();
        let host = SessionHost::start(runtime);
        let subscription = host.subscribe();
        TestFixture {
            root,
            host,
            subscription,
            paths: fixture_paths,
            project_root,
        }
    }

    /// A main-directory session of a Git project carries no merge
    /// instruction in its `<runtime>` tail, and opening it writes no
    /// session merge guide into the home: merging an isolated branch is
    /// an ordinary user request, never a standing instruction.
    #[tokio::test]
    async fn main_directory_git_session_carries_no_merge_instruction() {
        let fixture = test_host_at(
            std::env::temp_dir().join(format!("ruagent-ut-{}", uuid::Uuid::new_v4())),
            true,
        );
        let tail = fixture
            .host
            .context()
            .lock()
            .unwrap()
            .runtime_body(&crate::context::clock::SystemClock)
            .unwrap()
            .text()
            .to_owned();
        // A fresh session's tail is the clock line and the Workspace line,
        // nothing appended after it.
        let lines = tail.lines().collect::<Vec<_>>();
        assert_eq!(
            lines.get(1..),
            Some(&[format!("Workspace: {}", fixture.project_root.display()).as_str()][..]),
            "no extra line after the workspace in a main-directory session: {tail}"
        );
        assert!(
            !fixture.paths.root().join("session-merge.md").exists(),
            "no session merge guide is written"
        );
    }

    /// K7: the turn stamp is read at CLAIM time through the fallible
    /// clock — nonzero, never clamped, and never earlier than the
    /// clock reading taken immediately before the claim.
    #[tokio::test]
    async fn turn_started_stamp_comes_from_the_claim_time_clock() {
        let mut fixture = test_host();
        let before = crate::persist::now_ms().expect("the real clock");
        let pending = fixture
            .host
            .claim_turn_rebind(crate::host::TurnOrigin::UserInput, |_| {})
            .expect("claim");
        let after = crate::persist::now_ms().expect("the real clock");
        pending.start("stamp probe".to_owned());
        let mut stamped = None;
        while let Ok(event) = fixture.subscription.receiver.try_recv() {
            if let HostEvent::TurnStarted { started_at_ms, .. } = &*event.event {
                stamped = Some(*started_at_ms);
                break;
            }
        }
        let stamped = stamped.expect("TurnStarted is published synchronously inside start");
        assert!(stamped != 0, "never zeroed");
        assert!(
            stamped >= before && stamped <= after,
            "the stamp is the claim-moment clock reading: {before} <= {stamped} <= {after}"
        );
    }

    /// stage1 review P2 (item 6): once the read-only fork snapshot is
    /// taken, the publish runs WITHOUT the host's admin claim — while
    /// the publish is parked inside the test gate, the host is Idle and
    /// other operations complete. The gate is one-way (entry reported,
    /// release owned by the test): no sleeps, no mutual waiting, and a
    /// publish that still held the claim would fail the Idle assertion.
    #[tokio::test]
    async fn fork_publish_does_not_hold_the_admin_claim() {
        let fixture = test_host();
        let host = fixture.host.clone();
        // The probe is keyed by THIS fixture's canonical project root —
        // no other parallel test's fork can consume it. It runs once,
        // synchronously, inside the REAL publish entry: a non-blocking
        // claim probe (idle op) plus the busy state, sent one-way to
        // the observer. The publish never waits for the test.
        let (tx, rx) = std::sync::mpsc::channel();
        let host_probe = host.clone();
        crate::session::install_publish_probe(
            &fixture.project_root,
            Box::new(move || {
                let idle = matches!(host_probe.busy(), Busy::Idle);
                let claim_free = host_probe.begin_idle_op().is_ok();
                let _ = tx.send((idle, claim_free));
            }),
        );
        let host_fork = host.clone();
        let fork = tokio::task::spawn_blocking(move || {
            host_fork.fork_source_blocking(None, crate::session::ForkTarget::MainDirectory)
        });
        // The observer waits on ONE total deadline; a timeout is the
        // failure itself — no join, no waiting on the fork first.
        let observed = tokio::task::spawn_blocking(move || {
            rx.recv_timeout(std::time::Duration::from_secs(15))
        })
        .await
        .unwrap()
        .expect("the publish probe never ran — the publish never entered");
        assert!(
            observed.0 && observed.1,
            "the publish must not hold the admin claim (idle {}, idle-op started {}): {:?}",
            observed.0,
            observed.1,
            host.busy()
        );
        // The fork completed on its own — nothing was ever released.
        let forked = fork.await.unwrap().expect("the fork itself succeeds");
        assert_ne!(forked.metadata.id, host.session_id());
        let _ = fixture;
    }

    /// The interleave that used to cancel the NEXT operation: accept a
    /// stop against op A, park inside finish, end A, claim B — THEN let
    /// the deferred finish run. A's own workers get their cancels (the
    /// accepted stop's sends always complete); B's workers never do, B
    /// is never labelled, and B's bookkeeping stays clean.
    #[tokio::test]
    async fn deferred_stop_cancels_only_its_own_operations_workers() {
        let gate = arm_stop_finish_gate();
        let mut fixture = test_host();
        let host = fixture.host.clone();
        let subscription = &mut fixture.subscription;
        // A real worker lease per operation — generation-checked, on the
        // host's own WorkerRuntime. No model, no process.
        let lease_a = host
            .0
            .worker_runtime
            .register_generic("task-a")
            .expect("register A worker");
        let address_a = lease_a.address.clone();
        let _op_a = host.claim_admin().unwrap();
        let host_stop = host.clone();
        let stopper = tokio::task::spawn_blocking(move || host_stop.stop(StopCause::ManualStop));
        // Phase 1: wait until the stop is parked INSIDE finish_stop.
        tokio::task::spawn_blocking({
            let arrived = gate.arrived.clone();
            move || arrived.wait()
        })
        .await
        .unwrap();
        // End A, close A's worker out of the runtime, and claim B with
        // its own worker — all BEFORE the deferred finish resumes.
        host.finish_operation(Busy::Idle, |cause| {
            assert_eq!(cause, Some(StopCause::ManualStop));
            HostEvent::AdminFinished(crate::host::AdminEnd::Ok("a".into()))
        });
        // A's worker is STILL EXITING (the real deferred-stop case: the
        // op ended but its cancelled worker lingers — the claim no longer
        // blocks because the gate was reset by A's finish).
        let lease_b = host
            .0
            .worker_runtime
            .register_generic("task-b")
            .expect("register B worker");
        let address_b = lease_b.address.clone();
        let _op_b = host.claim_admin().unwrap();
        host.0.hub.publish(HostEvent::AdminStarted {
            op_id: "b".into(),
            label: "b".into(),
        });
        // Phase 2: release the deferred finish — B is already claimed.
        tokio::task::spawn_blocking({
            let proceed = gate.proceed.clone();
            move || proceed.wait()
        })
        .await
        .unwrap();
        let report = stopper.await.unwrap().unwrap();
        disarm_stop_finish_gate();

        // The report is honest about A's snapshot: task-a got a real
        // send; task-b is not in it at all.
        assert_eq!(
            report.worker_cancels.len(),
            1,
            "{:?}",
            report.worker_cancels
        );
        assert!(
            matches!(
                &report.worker_cancels[0],
                crate::host::WorkerCancel::Sent(address) if address == &address_a
            ),
            "{:?}",
            report.worker_cancels
        );
        // The send really happened: task-a's live control queue holds
        // exactly its Cancel; task-b's queue holds nothing — real
        // WorkerLease channels, no mocks.
        let mut lease_a = lease_a;
        match lease_a.receiver.try_recv() {
            Ok(WorkerControl::Cancel { cause }) => {
                assert_eq!(cause, Some(StopCause::ManualStop));
            }
            other => panic!("A's worker must receive its Cancel: {other:?}"),
        }
        let mut lease_b = lease_b;
        let _ = address_b;
        assert!(
            lease_b.receiver.try_recv().is_err(),
            "B's worker received a control it must not get"
        );
        // B is clean: gate cleared, no inherited stop, zero bookkeeping
        // from A's epoch in B's unconfirmed count.
        assert!(!host.stop_accepted(), "B inherited A's stop gate");
        assert_eq!(
            host.unconfirmed_workers(),
            0,
            "A's deferred sends leaked into B's bookkeeping"
        );
        // Event order under one subscription: no StopRequested after A's
        // finish — the deferred finish did not label B.
        let mut saw_finished_a = false;
        let mut stop_after_finish = false;
        while let Ok(sequenced) = subscription.receiver.try_recv() {
            match sequenced.event.as_ref() {
                HostEvent::AdminFinished(_) => saw_finished_a = true,
                HostEvent::StopRequested { .. } if saw_finished_a => {
                    stop_after_finish = true;
                }
                _ => {}
            }
        }
        assert!(saw_finished_a);
        assert!(
            !stop_after_finish,
            "a deferred stop published after A ended — it would mark B"
        );
        // B's op ends, its worker exits, then the fixture host closes.
        host.finish_operation(Busy::Idle, |_| {
            HostEvent::AdminFinished(crate::host::AdminEnd::Ok("b".into()))
        });
        lease_b.finish();
        lease_a.finish();
        host.close().await.unwrap();
    }

    /// The ordered completion itself: AdminFinished is published inside
    /// the same busy hold that frees the claim — a reader that observes
    /// Finished already sees Idle and can claim at once, and the new
    /// Started never precedes the previous Finished.
    #[tokio::test]
    async fn finish_operation_publishes_ended_before_release() {
        let mut fixture = test_host();
        let host = fixture.host.clone();
        let subscription = &mut fixture.subscription;
        let op_a = host.claim_admin().unwrap();
        host.0.hub.publish(HostEvent::AdminStarted {
            op_id: op_a.clone(),
            label: "a".into(),
        });
        host.finish_operation(Busy::Idle, |cause| {
            assert!(cause.is_none(), "no stop was accepted");
            HostEvent::AdminFinished(crate::host::AdminEnd::Ok("a".into()))
        });
        let mut saw_finished = false;
        let mut saw_started_next = false;
        let _ = op_a;
        let op_b = host.claim_admin().expect("claim right after finish");
        host.0.hub.publish(HostEvent::AdminStarted {
            op_id: op_b,
            label: "b".into(),
        });
        while let Ok(sequenced) = subscription.receiver.try_recv() {
            match sequenced.event.as_ref() {
                HostEvent::AdminFinished(_) => {
                    saw_finished = true;
                    assert!(!saw_started_next, "next Started preceded previous Finished");
                }
                HostEvent::AdminStarted { label, .. } if label == "b" => {
                    saw_started_next = true;
                }
                _ => {}
            }
        }
        assert!(saw_finished && saw_started_next);
        assert!(host.is_running(), "B is still claimed before its finish");
        host.finish_operation(Busy::Idle, |_| {
            HostEvent::AdminFinished(crate::host::AdminEnd::Ok("b".into()))
        });
        assert!(!host.is_running(), "busy was not released by finish");
        host.close().await.unwrap();
    }
}

#[cfg(test)]
mod fork_host_tests {
    use super::tests::test_host;
    use crate::session::ForkTarget;

    /// Plan §4.2 "托管空闲源的分叉": a HOSTED idle source forks through the
    /// admin path — the Active metadata of a live host is its normal state,
    /// not staleness. The child appears on disk as a stopped session.
    #[tokio::test]
    async fn hosted_idle_source_forks() {
        let fixture = test_host();
        let host = fixture.host.clone();
        let forked = tokio::task::spawn_blocking(move || {
            host.fork_source_blocking(None, ForkTarget::MainDirectory)
        })
        .await
        .unwrap()
        .unwrap_or_else(|error| panic!("hosted idle fork must succeed: {error}"));
        // The child is a fresh stopped session whose lineage starts at the
        // hosted source.
        let projects = fixture.paths.root().join("projects");
        let mut found = None;
        for entry in std::fs::read_dir(&projects).unwrap().flatten() {
            let dir = entry.path().join("sessions").join(&forked.metadata.id);
            if dir.join("metadata.json").exists() {
                found = Some(dir);
            }
        }
        let dir = found.expect("forked child must exist on disk");
        let fork_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("fork.json")).unwrap()).unwrap();
        assert_eq!(
            fork_json["ancestors"][0].as_str().unwrap(),
            fixture.host.session_id(),
            "the lineage starts at the hosted source"
        );
    }

    /// Plan §4.2: a source whose turn is claimed is Busy — the admin claim
    /// fails, no fork happens, and the failure does not wedge the host.
    #[tokio::test]
    async fn hosted_busy_source_is_refused_and_host_recovers() {
        let fixture = test_host();
        let host = fixture.host.clone();
        let _op = host.claim_turn(1).expect("claim a turn");
        let busy_host = host.clone();
        let result = tokio::task::spawn_blocking(move || {
            busy_host.fork_source_blocking(None, ForkTarget::MainDirectory)
        })
        .await
        .unwrap();
        assert!(result.is_err(), "a busy host must refuse the fork");
        // The claim releases through end_busy, as a finished turn would.
        host.end_busy(super::Busy::Idle);
        // After the turn releases, the host is usable again — the failed
        // fork left no admin state behind.
        let idle_host = host.clone();
        let forked = tokio::task::spawn_blocking(move || {
            idle_host.fork_source_blocking(None, ForkTarget::MainDirectory)
        })
        .await
        .unwrap();
        assert!(
            forked.is_ok(),
            "fork after the busy period must succeed: {}",
            forked.err().map(|e| e.to_string()).unwrap_or_default()
        );
    }

    /// Plan §4.2: when the fork itself errors (this fixture is not a git
    /// project, so an isolated fork cannot prepare a checkout), the admin
    /// claim is STILL released — a second attempt reaches the same honest
    /// error instead of a wedged host.
    #[tokio::test]
    async fn fork_error_releases_admin() {
        let fixture = test_host();
        let host = fixture.host.clone();
        let first = {
            let host = host.clone();
            tokio::task::spawn_blocking(move || {
                host.fork_source_blocking(None, ForkTarget::Worktree)
            })
            .await
            .unwrap()
        };
        assert!(first.is_err(), "a non-git project cannot fork isolated");
        let second = tokio::task::spawn_blocking(move || {
            host.fork_source_blocking(None, ForkTarget::Worktree)
        })
        .await
        .unwrap();
        assert!(
            second.is_err(),
            "the second attempt must fail the same way — not with a wedged admin claim"
        );
        // Neither failure is "busy": the claim was released both times.
        for result in [first, second] {
            let message = result
                .err()
                .map(|e| e.to_string())
                .unwrap_or_else(|| "ok".into());
            assert!(
                !message.to_lowercase().contains("busy"),
                "the admin claim must be released after a fork error: {message}"
            );
        }
    }
}

#[cfg(test)]
mod fork_request_layer_tests {
    //! §4.2 分叉的请求层验收: a real persisted source with signature-
    //! bearing thinking is forked; the child's runtime — opened through
    //! open_session_runtime with the real MemoryService mounted — strips
    //! the inherited thinking at the fork waterline while post-fork
    //! thinking survives, and its memory snapshot is re-captured from
    //! FILES (the entry written before the fork appears), never carried
    //! over from the source's ephemeral snapshot. No HTTP is sent: the
    //! fixture endpoint is unreachable by construction.
    use super::tests::test_host;
    use crate::context::{
        CanonicalBlock, ContextMessage, ContextProvenance, ContextRole, MessageId, Origin,
    };
    use crate::session::ForkTarget;
    use serde_json::json;

    fn thinking_answer(signature: &str) -> ContextMessage {
        ContextMessage {
            origin: Origin::ModelOutput,
            id: MessageId::new(0),
            role: ContextRole::Assistant,
            blocks: vec![
                CanonicalBlock::Opaque {
                    kind: "thinking".into(),
                    payload: json!({"type":"thinking","thinking":"plan","signature":signature}),
                },
                CanonicalBlock::Text {
                    text: "answer".into(),
                },
            ],
            provenance: Some(ContextProvenance {
                provider: "anthropic_messages".into(),
                item_type: Some("message".into()),
            }),
            raw_payload: None,
            metadata: Default::default(),
        }
    }

    fn user_input(text: &str) -> ContextMessage {
        ContextMessage {
            origin: Origin::UserInput,
            id: MessageId::new(0),
            role: ContextRole::User,
            blocks: vec![CanonicalBlock::Text { text: text.into() }],
            provenance: None,
            raw_payload: None,
            metadata: Default::default(),
        }
    }

    #[tokio::test]
    async fn forked_child_assembly_strips_pre_fork_thinking_and_recaptures_memory() {
        let fixture = test_host();
        // 1. A memory entry exists BEFORE the fork, in the project files.
        let service = crate::memory::MemoryService::new(&fixture.paths, fixture.host.project());
        service
            .write(
                crate::memory::WriteRequest {
                    scope: crate::memory::Scope::Project,
                    project_id: None,
                    op: crate::memory::Operation::Create,
                    id: None,
                    expected_hash: None,
                    // A user_rule: rules are the entries the memory
                    // prefix still carries — notes deliberately never
                    // enter it, and facts/procedures are archived.
                    entry: Some(crate::memory::EntryDraft {
                        kind: crate::memory::Kind::UserRule,
                        title: "pre-fork fact".into(),
                        applies: None,
                        indexed: false,
                        status: crate::memory::Status::Active,
                        sources: vec!["user told me".into()],
                        body: "fork memory acceptance body".into(),
                        quote: Some("the user said it".into()),
                        quote_ref: Some("user told me".into()),
                        why_long_term: Some("test long-term".into()),
                        audience: Some(crate::memory::Audience::Both),
                        backends: None,
                        evidence: None,
                    }),
                    reason: "seed".into(),
                },
                |_| {
                    Ok(crate::memory::SourceText {
                        text: "the user said it".into(),
                        user_input: true,
                    })
                },
            )
            .expect("memory write succeeds");

        // 2. The hosted source accumulates real persisted context:
        //    thinking-bearing assistant output plus user input.
        {
            let mut runtime = fixture.host.0.context.lock().unwrap();
            runtime
                .append_and_persist(&[user_input("before fork"), thinking_answer("sig-pre-fork")])
                .unwrap();
        }

        // 3. Fork the hosted source through the admin path.
        let host = fixture.host.clone();
        let forked = tokio::task::spawn_blocking(move || {
            host.fork_source_blocking(None, ForkTarget::MainDirectory)
        })
        .await
        .unwrap()
        .expect("fork succeeds");
        let child_id = forked.metadata.id.clone();

        // 4. Open the child through the production bootstrap path.
        let project = fixture.host.project().clone();
        let project_root = project.root.clone();
        let paths = fixture.paths.clone();
        let child_dir = paths.session_dir(&project, &child_id);
        let config = crate::config::AppConfig::load(
            &paths.root().join("config.toml"),
            &project_root.join(".ruagent/config.toml"),
            &[],
        )
        .unwrap();
        let (model_config, identity) = config.registry.resolve_model("local", "first").unwrap();
        let (acquired_guard, acquired_recovery) =
            crate::session::acquire(&paths, &project, &child_id).unwrap();
        let child_metadata = crate::session::load(&paths, &project, &child_id).unwrap();
        let resumed = crate::session::mark_resumed(
            &paths,
            &project,
            child_metadata,
            &acquired_guard,
            &acquired_recovery,
            &project_root,
        )
        .unwrap_or_else(|error| panic!("child resume must succeed: {error}"));
        let runtime = crate::host::open_session_runtime(
            crate::host::OpenSession {
                paths: paths.clone(),
                project: project.clone(),
                config,
                model_config,
                identity,
                metadata: resumed.metadata,
                guard: acquired_guard,
                context: Some(resumed.context),
                context_writer: resumed.context_writer,
                recovery: None,
            },
            &project_root,
            false,
        )
        .expect("child opens through the production bootstrap");
        assert!(child_dir.join("context.journal").exists());

        // 5. The child's own runtime: refresh memory and assemble the
        //    projection exactly the anthropic adapter would.
        let shared = runtime.context.clone();
        let (signatures, snapshot_body) = {
            let mut rt = shared.lock().unwrap();
            let snapshot_body = rt.memory_prefix_text().unwrap();
            // The child continues after the fork: post-fork thinking must
            // survive the waterline.
            drop(rt);
            let mut rt = shared.lock().unwrap();
            rt.append_and_persist(&[user_input("after fork"), thinking_answer("sig-post-fork")])
                .unwrap();
            // The same seam the adapter uses: the runtime's own
            // production projection.
            let prepared = rt.prepare_request(&[]).unwrap();
            let strip = crate::model::wire::anthropic::ThinkingStrip {
                cutoff: rt.thinking_cutoff(),
                strip_all: false,
                keep_enabled: false,
                foreign_cutoff: None,
            };
            let (_, wire) = crate::model::wire::anthropic::anthropic_context_with_clock(
                &prepared.records,
                &crate::context::clock::SystemClock,
                &strip,
            )
            .unwrap();
            let signatures: Vec<String> = wire
                .iter()
                .flat_map(|m| m["content"].as_array().into_iter().flatten())
                .filter(|b| b["type"] == "thinking" || b["type"] == "redacted_thinking")
                .filter_map(|b| b["signature"].as_str().map(str::to_owned))
                .collect();
            (signatures, snapshot_body)
        };
        assert!(
            !signatures.iter().any(|s| s == "sig-pre-fork"),
            "inherited thinking is stripped at the fork waterline: {signatures:?}"
        );
        assert!(
            signatures.iter().any(|s| s == "sig-post-fork"),
            "post-fork thinking survives: {signatures:?}"
        );
        assert!(
            snapshot_body
                .as_deref()
                .is_some_and(|body| body.contains("the user said it")),
            "the child re-captures memory from files — the pre-fork rule is resident: {snapshot_body:?}"
        );

        // 6. Reopening the child does not regress the cutoff.
        let child_path = child_dir.join("context.json");
        let reopened = crate::context::ContextRuntime::open(&child_path).unwrap();
        assert!(
            reopened.thinking_cutoff().is_some(),
            "the persisted cutoff survives reopening"
        );
        drop(shared);
        drop(runtime);
        drop(fixture);
    }

    /// §8.1/P2: `/clear` publishes the empty working state, undo=None
    /// and the context status — a client resyncing or listening sees
    /// the facts clear, never a stale todo list.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn clear_publishes_working_state() {
        let mut fixture = test_host();
        fixture.host.clear().expect("clear succeeds");
        let mut saw_working_state = false;
        loop {
            match fixture.subscription.receiver.try_recv() {
                Ok(sequenced) => match &*sequenced.event {
                    crate::host::HostEvent::WorkingStateChanged(state) => {
                        assert!(state.todos.is_empty(), "clear empties the todo facts");
                        saw_working_state = true;
                    }
                    _ => {}
                },
                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
                Err(_) => break,
            }
        }
        assert!(saw_working_state, "clear must publish the working state");
        // A fresh subscribe after the clear: the SNAPSHOT working state
        // is empty too — persisted fact, not just the transient event.
        let fresh = fixture.host.subscribe();
        let snapshot_todos_empty = fresh
            .snapshot
            .working_state
            .as_ref()
            .is_none_or(|state| state.todos.is_empty());
        assert!(
            snapshot_todos_empty,
            "the resync snapshot carries the cleared working state"
        );
    }
}
