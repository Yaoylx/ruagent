//! The ordering point between a stop request and work a stopped turn must
//! not start: model request attempts.
//!
//! `StopGate` is one `Mutex<GateState>` plus a `watch` wake channel. The
//! mutex is the only ordering point; it is held for a few instructions
//! only, never across an await or I/O. A stop has two states, unstopped
//! and stopped — there is no withdrawable level.

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Why a stop was requested.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StopCause {
    /// Stop button, `/stop`, first Ctrl+C during a turn.
    ManualStop,
    /// Graceful application or session exit (close, stdin EOF, `/exit`,
    /// terminal failure).
    GracefulExit,
}

impl StopCause {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::ManualStop => "manual_stop",
            Self::GracefulExit => "graceful_exit",
        }
    }
}

/// How the previous opening of a session ended, decided at open time from
/// persisted facts only; never guessed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExitCause {
    /// A complete `forced_exit` marker event exists.
    ForcedExit,
    /// The process died without a marker (killed, crashed, power loss).
    UncleanExit,
    /// Neither evidence is present.
    Unknown,
}

impl ExitCause {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::ForcedExit => "forced_exit",
            Self::UncleanExit => "unclean_exit",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Default)]
struct GateState {
    stopped: bool,
    cause: Option<StopCause>,
    attempts_begun: u32,
    dispatches_begun: u32,
}

#[allow(dead_code)] // fields are the snapshot API; readers added as callers need them
#[derive(Clone, Copy, Debug)]
pub(crate) struct GateSnapshot {
    pub(crate) stopped: bool,
    pub(crate) cause: Option<StopCause>,
    pub(crate) attempts_begun: u32,
    pub(crate) dispatches_begun: u32,
}

/// `begin_attempt` after a stop was accepted: the nth attempt does not
/// exist — no attempt record, no HTTP request.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StoppedBeforeAttempt {
    pub(crate) cause: StopCause,
}

#[derive(Clone)]
pub(crate) struct StopGate {
    state: Arc<Mutex<GateState>>,
    wake: tokio::sync::watch::Sender<bool>,
}

impl StopGate {
    pub(crate) fn new() -> Self {
        let (wake, _) = tokio::sync::watch::channel(false);
        Self {
            state: Arc::new(Mutex::new(GateState::default())),
            wake,
        }
    }

    /// Called under the host's `busy` lock when a turn or operation is
    /// claimed, and under the same lock when it ends, so a stop can never
    /// be lost to or leak past the registration of a turn.
    pub(crate) fn reset(&self) {
        *crate::locked(&self.state) = GateState::default();
        // Late subscribers must not observe a stale `true`. `send_replace`
        // writes unconditionally: with zero live receivers `send` would
        // silently drop the write and leave a stale `true` behind.
        self.wake.send_replace(false);
    }

    /// Accepts a stop. The first cause wins; a later request only confirms.
    /// Returns the state after the request was recorded.
    pub(crate) fn request_stop(&self, cause: StopCause) -> GateSnapshot {
        let snapshot = {
            let mut state = crate::locked(&self.state);
            state.stopped = true;
            state.cause.get_or_insert(cause);
            GateSnapshot {
                stopped: state.stopped,
                cause: state.cause,
                attempts_begun: state.attempts_begun,
                dispatches_begun: state.dispatches_begun,
            }
        };
        self.wake.send_replace(true);
        snapshot
    }

    /// Resolves when a stop was accepted; returns immediately if one was.
    pub(crate) async fn wait_stopped(&self) {
        if self.is_stopped() {
            return;
        }
        let mut receiver = self.wake.subscribe();
        let _ = receiver.wait_for(|stopped| *stopped).await;
    }

    /// Authorizes the nth model request attempt. Rejected after a stop:
    /// no attempt record and no HTTP request exist for n. Between this
    /// call and `record_generation_attempt` there is no await, so an
    /// admitted attempt writes exactly one record.
    pub(crate) fn begin_attempt(&self) -> Result<u32, StoppedBeforeAttempt> {
        let mut state = crate::locked(&self.state);
        if state.stopped {
            let cause = state.cause.unwrap_or(StopCause::ManualStop);
            drop(state);
            return Err(StoppedBeforeAttempt { cause });
        }
        state.attempts_begun = state.attempts_begun.saturating_add(1);
        let n = state.attempts_begun;
        drop(state);
        Ok(n)
    }

    /// Authorizes one tool execution to start, with the same arbitration
    /// as `begin_attempt`: the stop check and the admission counter move
    /// under the one mutex, first-come-first-served. A stop accepted
    /// before this call refuses the dispatch — the tool never starts; a
    /// stop accepted after it cannot revoke the admission, so an atomic
    /// tool once admitted runs to completion (the original semantics of
    /// atomic tools: started work is not rolled back).
    pub(crate) fn begin_dispatch(&self) -> Result<u32, StoppedBeforeAttempt> {
        let mut state = crate::locked(&self.state);
        if state.stopped {
            let cause = state.cause.unwrap_or(StopCause::ManualStop);
            drop(state);
            return Err(StoppedBeforeAttempt { cause });
        }
        state.dispatches_begun = state.dispatches_begun.saturating_add(1);
        let n = state.dispatches_begun;
        drop(state);
        Ok(n)
    }

    #[allow(dead_code)] // test evidence + debugging surface
    pub(crate) fn dispatches_begun(&self) -> u32 {
        crate::locked(&self.state).dispatches_begun
    }

    pub(crate) fn is_stopped(&self) -> bool {
        crate::locked(&self.state).stopped
    }

    pub(crate) fn cause(&self) -> Option<StopCause> {
        crate::locked(&self.state).cause
    }

    pub(crate) fn attempts_begun(&self) -> u32 {
        crate::locked(&self.state).attempts_begun
    }

    #[allow(dead_code)]
    pub(crate) fn snapshot(&self) -> GateSnapshot {
        let state = crate::locked(&self.state);
        GateSnapshot {
            stopped: state.stopped,
            cause: state.cause,
            attempts_begun: state.attempts_begun,
            dispatches_begun: state.dispatches_begun,
        }
    }
}

/// The single ownership claim of one abandoned (or still finishing)
/// read-only call. `cancel` asks the blocking task to stop at its next
/// cooperative checkpoint; the claim itself being dropped — however the
/// path ended: early return, error, panic, a future that was never
/// polled, or the blocking thread finally exiting — is the ONLY way the
/// slot's done flag is set. Not `Clone`: nothing may outlive the work.
pub(crate) struct AbandonClaim {
    pub(crate) cancel: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    /// Set by the dispatch when the claim's group actually runs more than
    /// one read: the query tools then budget against their share of the
    /// reply's remaining result budget instead of the whole of it. Direct
    /// `execute` has no claim at all, so it always budgets whole.
    pub(crate) shared_budget: bool,
}

impl Drop for AbandonClaim {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
    }
}

/// One tool group's admission ticket: claims of the same batch coexist;
/// a live claim of any other batch refuses this one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AbandonBatch(u64);

struct SlotState {
    /// Last batch id handed out; ids come from the slot itself, so a
    /// re-hosted session can never reuse the id of a batch still running.
    last_batch: u64,
    /// The batch whose claims are tracked and their done flags. Only one
    /// batch is ever live: another is refused until every flag is set.
    holder: Option<(u64, Vec<Arc<AtomicBool>>)>,
}

/// Per-session slot shared by every abandonable tool call: while an
/// abandoned (or still finishing) call of an earlier batch is in flight,
/// the next batch's abandonable calls are refused so background work
/// cannot pile up. Calls of ONE batch coexist — the batch is one tool
/// group, whose members start together by construction. The slot lives in
/// a process-level registry keyed by (project, session), so closing and
/// re-hosting the session cannot bypass it.
pub(crate) struct AbandonSlot {
    state: Mutex<SlotState>,
}

impl AbandonSlot {
    fn new() -> Self {
        Self {
            state: Mutex::new(SlotState {
                last_batch: 0,
                holder: None,
            }),
        }
    }

    /// Hands out a fresh batch id. Ids count monotonically per slot, so
    /// across a re-hosting the same process can never issue the id of a
    /// batch that is still running.
    pub(crate) fn open_batch(&self) -> AbandonBatch {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.last_batch = state.last_batch.saturating_add(1);
        AbandonBatch(state.last_batch)
    }

    /// Claims the slot for one abandonable call of `batch`, or refuses
    /// while a live claim of any other batch occupies it. Settled done
    /// flags are pruned on every admission; the returned claim is the
    /// single ownership token whose drop — the work REALLY ending — is
    /// the only way its flag is set.
    pub(crate) fn begin(&self, batch: AbandonBatch) -> Result<AbandonClaim, ()> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((holder, flags)) = &mut state.holder {
            flags.retain(|done| !done.load(Ordering::Acquire));
            if *holder != batch.0 && !flags.is_empty() {
                return Err(());
            }
            if flags.is_empty() && *holder != batch.0 {
                state.holder = Some((batch.0, Vec::new()));
            }
        } else {
            state.holder = Some((batch.0, Vec::new()));
        }
        let done = Arc::new(AtomicBool::new(false));
        let claim = AbandonClaim {
            cancel: Arc::new(AtomicBool::new(false)),
            done: Arc::clone(&done),
            shared_budget: false,
        };
        state
            .holder
            .as_mut()
            .expect("the holder was just set")
            .1
            .push(done);
        Ok(claim)
    }
}

/// Process-level registry of per-session abandonable slots.
#[derive(Default)]
pub(crate) struct AbandonRegistry {
    slots: Mutex<std::collections::BTreeMap<(String, String), Arc<AbandonSlot>>>,
}

impl AbandonRegistry {
    /// The one registry of the process: re-hosting a session reuses its
    /// slot, so an abandoned call still finishing in the background keeps
    /// refusing new abandonable calls.
    pub(crate) fn global() -> &'static Self {
        static REGISTRY: std::sync::OnceLock<AbandonRegistry> = std::sync::OnceLock::new();
        REGISTRY.get_or_init(AbandonRegistry::default)
    }

    pub(crate) fn slot(&self, project_key: &str, session_id: &str) -> Arc<AbandonSlot> {
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry((project_key.to_owned(), session_id.to_owned()))
            .or_insert_with(|| Arc::new(AbandonSlot::new()))
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    fn unique_dir(label: &str) -> std::path::PathBuf {
        let root =
            std::env::temp_dir().join(format!("ruagent-ut-{label}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// The stale-`true` regression, observed at the CHANNEL level: a
    /// subscription was live when the stop was written, all receivers
    /// dropped before reset, and a NEW subscription must read `false` —
    /// before the `send_replace` fix the zero-receiver write was silently
    /// dropped and the channel kept `true`.
    #[test]
    fn reset_after_dropped_receivers_leaves_no_stale_true() {
        let gate = StopGate::new();
        let receiver = gate.wake.subscribe();
        gate.request_stop(StopCause::ManualStop);
        drop(receiver);
        gate.reset();
        let fresh = gate.wake.subscribe();
        assert!(
            !*fresh.borrow(),
            "a new subscription after reset must read false from the channel"
        );
    }

    /// Stop written while NO receiver is live must still be stored. The
    /// assertion reads the channel value of a brand new subscription
    /// directly — not `wait_stopped`, whose `is_stopped` fast path would
    /// pass even if the channel never stored anything.
    #[test]
    fn stop_with_zero_receivers_is_visible_to_new_subscriber() {
        let gate = StopGate::new();
        gate.request_stop(StopCause::ManualStop);
        let fresh = gate.wake.subscribe();
        assert!(
            *fresh.borrow(),
            "a stop accepted before any subscription must be stored in the channel"
        );
    }

    /// Reset written with zero receivers must likewise be stored.
    #[test]
    fn reset_with_zero_receivers_is_visible_to_new_subscriber() {
        let gate = StopGate::new();
        gate.request_stop(StopCause::ManualStop);
        gate.reset();
        let fresh = gate.wake.subscribe();
        assert!(!*fresh.borrow());
        assert!(!gate.is_stopped());
    }

    /// A real `file_read` cancellable future that is dropped WITHOUT EVER
    /// BEING POLLED releases the session slot: the claim rides the
    /// future's capture frame. Before the ownership rework the slot
    /// leaked here — the done flag was only created inside the future's
    /// body, so drop-without-poll never set it.
    #[test]
    fn unpolled_file_read_future_releases_the_slot() {
        use crate::tool::Tool;
        let root = unique_dir("unpolled");
        std::fs::write(root.join("a.txt"), "hello\n").unwrap();
        let workspace = crate::tool::workspace::Workspace::new(&root).expect("workspace");
        let tool = crate::tool::ReadFileTool::new(workspace);
        let slot = AbandonRegistry::global().slot("night1127-ut", "unpolled");
        let batch = slot.open_batch();
        let claim = slot.begin(batch).expect("first claim");
        let tool_call = crate::context::exchange::ToolCall {
            id: "c1".into(),
            name: "file_read".into(),
            arguments: "{\"path\":\"a.txt\"}".into(),
        };
        let future = tool.execute_cancellable(&tool_call, claim);
        assert!(
            slot.begin(slot.open_batch()).is_err(),
            "the live claim must occupy the slot before any poll"
        );
        drop(future);
        assert!(
            slot.begin(slot.open_batch()).is_ok(),
            "dropping the unpolled future must release the slot"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A parse failure of `file_read` never spawns a thread: the claim
    /// dies with the future frame on its first (synchronous) poll and the
    /// slot is free. `now_or_never` is a synchronous evaluation — no
    /// runtime, no waiting. Before the rework this leaked, because the
    /// done token was only taken after parsing succeeded.
    #[test]
    fn parse_failed_file_read_does_not_occupy_the_slot() {
        use crate::tool::Tool;
        let root = unique_dir("parse-fail");
        let workspace = crate::tool::workspace::Workspace::new(&root).expect("workspace");
        let tool = crate::tool::ReadFileTool::new(workspace);
        let slot = AbandonRegistry::global().slot("night1127-ut", "parse-fail");
        let batch = slot.open_batch();
        let claim = slot.begin(batch).expect("first claim");
        let tool_call = crate::context::exchange::ToolCall {
            id: "c2".into(),
            name: "file_read".into(),
            arguments: "{ not valid json".into(),
        };
        let future = tool.execute_cancellable(&tool_call, claim);
        let result = future
            .now_or_never()
            .expect("a parse failure is decided on the first poll");
        assert!(result.is_err(), "invalid arguments must error");
        assert!(
            slot.begin(slot.open_batch()).is_ok(),
            "a call that never started a thread must free the slot"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// S1: the batch contract of the slot itself, no threads anywhere.
    /// Claims of one batch coexist; a NEW batch is refused while any of
    /// them is alive, no matter how many have already finished; once the
    /// last one is dropped the slot admits again.
    #[test]
    fn same_batch_coexists_and_later_batches_wait_for_every_claim() {
        let slot = AbandonRegistry::global().slot("stage3-ut", "batch-semantics");
        let batch = slot.open_batch();
        let first = slot.begin(batch).expect("the first claim of a batch");
        let second = slot.begin(batch).expect("claims of one batch coexist");
        assert!(
            slot.begin(slot.open_batch()).is_err(),
            "a newer batch is refused while two claims are alive"
        );
        drop(first);
        assert!(
            slot.begin(slot.open_batch()).is_err(),
            "a newer batch is refused while one claim is still alive"
        );
        drop(second);
        assert!(
            slot.begin(slot.open_batch()).is_ok(),
            "once every claim of the earlier batch is done the slot admits"
        );
    }

    /// The exact capture shape every abandonable tool uses — the whole
    /// claim moved into the `spawn_blocking` closure. The rejection of a
    /// second claim is asserted INSIDE the running closure itself; the
    /// release is asserted after its exit. The closure parks on a
    /// one-directional release signal the test fully controls; the test
    /// never waits on the closure before sending it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn running_closure_holds_the_slot_and_exit_releases_it() {
        let slot = AbandonRegistry::global().slot("night1127-ut", "closure-exit");
        let batch = slot.open_batch();
        let claim = slot.begin(batch).expect("first claim");
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let closure_batch = slot.open_batch();
        let closure_slot = slot.clone();
        let handle = tokio::task::spawn_blocking(move || {
            let _claim = claim;
            // Inside the genuinely running closure: the slot is occupied.
            assert!(
                closure_slot.begin(closure_batch).is_err(),
                "a claim of a later batch must be rejected while this closure runs"
            );
            release_rx.recv().expect("release signal");
        });
        // No wait for startup is needed for the occupancy claim: the slot
        // was taken by `begin` itself and only the closure's exit may
        // release it. Sending the release is unconditional.
        release_tx
            .send(())
            .expect("closure is alive or already exited");
        handle.await.expect("closure completes");
        assert!(
            slot.begin(slot.open_batch()).is_ok(),
            "the closure's exit must release the slot"
        );
    }
}

#[cfg(test)]
mod dispatch_tests {
    use super::*;

    /// The arbitration: once a stop is accepted, `begin_dispatch` refuses
    /// every later start; admissions granted BEFORE the stop were already
    /// counted and cannot be revoked — an atomic tool once admitted runs.
    /// First-come-first-served is the mutex order itself.
    #[test]
    fn stop_before_dispatch_refuses_and_admissions_before_stop_are_final() {
        let gate = StopGate::new();
        let first = gate
            .begin_dispatch()
            .expect("the first dispatch is admitted");
        assert_eq!(first, 1);
        gate.request_stop(StopCause::ManualStop);
        // Everything after the stop is refused — no new execution starts.
        let err = gate
            .begin_dispatch()
            .expect_err("after the stop no dispatch is admitted");
        assert_eq!(err.cause, StopCause::ManualStop);
        // The admission counter proves nothing new started: it still says 1.
        assert_eq!(gate.dispatches_begun(), 1);
        assert!(gate.begin_dispatch().is_err(), "the refusal is persistent");
        assert_eq!(gate.dispatches_begun(), 1);
    }

    /// Independent of attempts: model-request attempts and tool dispatches
    /// are separate counters, both arbitrated by the same stop fact.
    #[test]
    fn dispatch_and_attempt_counters_are_independent() {
        let gate = StopGate::new();
        gate.begin_attempt().unwrap();
        gate.begin_attempt().unwrap();
        gate.begin_dispatch().unwrap();
        assert_eq!(gate.attempts_begun(), 2);
        assert_eq!(gate.dispatches_begun(), 1);
    }
}
