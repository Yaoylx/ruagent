use super::error::HostError;
use super::event::{HostEvent, TurnEnd, TurnOrigin};
use super::hub::HostSink;
use super::session::{Busy, Idle, SessionHost};
use super::undo::UndoPoint;
use crate::agent::AgentError;
use crate::context::exchange::Role;
use std::sync::Arc;

impl SessionHost {
    /// Starts a main agent turn and returns its turn id. Fails at once if a
    /// turn or worker operation is already running or the host is fenced.
    pub(crate) fn start_turn(&self, text: String) -> Result<u64, HostError> {
        self.start_turn_origin(text, TurnOrigin::UserInput)
    }

    /// `start_turn` with an explicit attribution (§3.2): a scheduled
    /// daemon turn passes `RuntimeContinuation`, whose input commits as
    /// that origin — user-rule quote validation refuses it, and the
    /// attribution survives in history and the turn events.
    pub(crate) fn start_turn_origin(
        &self,
        text: String,
        origin: TurnOrigin,
    ) -> Result<u64, HostError> {
        self.start_turn_rebind(text, origin, |_| {})
    }

    /// The dreaming runner's entry (§3.2): claim the host, rebind the
    /// idle tools/runtime to this run's material while still inside the
    /// same claim, then open the turn. `rebind` runs once, after the
    /// claim succeeded and before `TurnStarted` is published — a user
    /// turn can never interleave between the rebind and the start.
    pub(crate) fn start_turn_rebind(
        &self,
        text: String,
        origin: TurnOrigin,
        rebind: impl FnOnce(&mut Idle),
    ) -> Result<u64, HostError> {
        let pending = self.claim_turn_rebind(origin, rebind)?;
        Ok(pending.start(text))
    }

    /// The two-phase form of `start_turn_rebind` (§3.2): the claim and
    /// the rebind happen together — nothing interleaves — but the turn
    /// itself (undo point, `TurnStarted`, the model loop) only opens
    /// when the caller calls `PendingTurn::start`. The dreaming runner
    /// persists the run into the daemon state in between: a persistence
    /// failure aborts by dropping the pending turn, which releases the
    /// claim and restores the pre-rebind tool registry — the model
    /// never sees a run whose state was never written, and the session
    /// never keeps a half-bound tool set.
    pub(crate) fn claim_turn_rebind(
        &self,
        origin: TurnOrigin,
        rebind: impl FnOnce(&mut Idle),
    ) -> Result<PendingTurn, HostError> {
        let turn_id = crate::event::next_turn_id();
        // The clock is read BEFORE the claim (M2 K7): a failed clock
        // leaves nothing claimed, nothing to release. The stamp belongs
        // to the claim moment — between claim and `start` only
        // synchronous work runs, so the published start time is at
        // most milliseconds stale and never zero, never clamped.
        let started_at_ms = crate::persist::now_ms()
            .map_err(|error| HostError::Other(format!("system clock: {error}")))?;
        self.claim_turn(turn_id)?;
        let Some(mut idle) = crate::locked(&self.0.idle).take() else {
            self.set_busy(Busy::Failed);
            return Err(HostError::Failed);
        };
        // The pre-turn registry moves aside behind an empty
        // placeholder while the closure runs: the rebind REPLACES the
        // tool set wholesale — whatever it leaves behind is either the
        // complete replacement or the untouched placeholder, never half
        // a binding. `start` resolves a leftover placeholder back to
        // the original registry (a no-op rebind is a no-op); the
        // drop-abort restores the original wholesale.
        let saved_tools = std::mem::replace(&mut idle.tools, crate::tool::ToolRegistry::new());
        rebind(&mut idle);
        Ok(PendingTurn {
            host: self.clone(),
            turn_id,
            origin,
            started_at_ms,
            idle: Some(idle),
            saved_tools,
        })
    }
}

/// A claimed, rebound turn that has not started yet (§3.2). The host
/// stays `Busy::Turn` until `start` opens the turn or the value drops.
/// Dropping aborts: the pre-rebind tool registry is restored and the
/// claim released — no `TurnStarted` was ever published, so no event
/// pair is owed.
pub(crate) struct PendingTurn {
    host: SessionHost,
    turn_id: u64,
    origin: TurnOrigin,
    /// Read at claim time (M2 K7): publishing it at `start` keeps the
    /// honest "this turn was admitted then" meaning without re-reading
    /// — or silently zeroing — the clock.
    started_at_ms: u64,
    idle: Option<Idle>,
    saved_tools: crate::tool::ToolRegistry,
}

impl PendingTurn {
    pub(crate) fn turn_id(&self) -> u64 {
        self.turn_id
    }

    /// Opens the turn exactly the way `start_turn_rebind` did: undo
    /// point, `TurnStarted`, the model loop — but only now, after the
    /// caller's between-claim-and-start persistence succeeded.
    /// Infallible by construction: every failure mode of the model
    /// loop itself is already a `TurnEnd` variant.
    pub(crate) fn start(mut self, text: String) -> u64 {
        let host = self.host.clone();
        let turn_id = self.turn_id;
        let origin = self.origin;
        // Take the idle spec out and let the pending-turn shell drop
        // normally: `Drop` only acts while an idle spec is still
        // inside, so a started turn keeps no extra host reference and
        // leaks nothing.
        let mut idle = self.idle.take().expect("pending turn idle");
        if idle.tools.definitions().is_empty() {
            // The rebind left the placeholder in place (a no-op
            // rebind): restore the registry the claim captured.
            idle.tools = std::mem::replace(&mut self.saved_tools, crate::tool::ToolRegistry::new());
        }
        let before = host.last_message_id();
        let point = {
            let mut context = crate::locked(&host.0.context);
            // A write from before this turn is not this turn's.
            context.take_memory_written();
            UndoPoint::begin(
                turn_id,
                text.clone(),
                context.snapshot_state(),
                idle.history.len(),
                host.0.hub.prompted_tasks(),
            )
        };
        host.begin_undo_point(point);
        host.0.hub.publish(HostEvent::TurnStarted {
            turn_id,
            text: text.clone(),
            started_at_ms: self.started_at_ms,
            // Ids start at 1: an empty context's boundary is 0, so the
            // client-side input identity `before + 1` is well-defined
            // for the very first turn of a fresh session too.
            before_message_id: Some(before.unwrap_or(0)),
            origin,
        });
        let host2 = host.clone();
        tokio::spawn(async move {
            let host = host2;
            let Idle {
                model,
                tools,
                history,
                trace,
            } = idle;
            let sink = HostSink::new(
                Arc::clone(&host.0.hub),
                Arc::clone(&host.0.workers),
                trace,
                host.0.context.clone(),
                Arc::clone(&host.0.seen),
                host.0.run_id.clone(),
            );
            let run_id = host.0.run_id.clone();
            let max_steps = host.0.max_steps;
            let stop = host.0.stop.clone();
            let abandon = Arc::clone(&host.0.abandon);
            let turn = tokio::spawn(async move {
                let (mut model, mut history, mut sink) = (model, history, sink);
                let result = crate::agent::run_agent(
                    &mut model,
                    &tools,
                    &mut sink,
                    &run_id,
                    crate::agent::create_text_message(Role::User, &text),
                    &mut history,
                    crate::agent::TurnControl {
                        turn_id,
                        max_steps,
                        stop: &stop,
                        abandon: &abandon,
                        input_origin: origin.context_origin(),
                    },
                )
                .await;
                (model, tools, history, sink, result)
            })
            .await;
            // Worker events of this turn reach clients before its end.
            host.0.workers.drain(&host.0.hub);
            match turn {
                Ok((model, tools, history, sink, result)) => {
                    let (mut trace, facts) = sink.into_parts();
                    let trace_error = trace.take_error();
                    let end = match result {
                        Ok(()) => TurnEnd::Completed,
                        Err(AgentError::StoppedByUser) => TurnEnd::StoppedByUser,
                        Err(error) => TurnEnd::Failed(error.to_string()),
                    };
                    // Decided before the host is idle again, so the next turn
                    // cannot replace the starting point first. The gate is
                    // read before `end_busy` resets it: a stop that came too
                    // late for the model to honour still makes the turn
                    // undoable.
                    let messages = host.messages_after(before);
                    let stop_requested = host.0.stop.is_stopped();
                    let undo = host.end_undo_point(
                        turn_id,
                        &end,
                        facts.as_ref(),
                        stop_requested,
                        messages,
                    );
                    *crate::locked(&host.0.idle) = Some(Idle {
                        model,
                        tools,
                        history,
                        trace,
                    });
                    // A stopped turn whose worker cancellations left
                    // active addresses does not release the host until
                    // their exit is confirmed — no deadline; `force_exit`
                    // is the escape (design §3.4/§3.5).
                    if stop_requested && host.has_active_workers() {
                        host.await_active_workers_stopped().await;
                    }
                    let unconfirmed = host.unconfirmed_workers();
                    // One ordered completion (plan §4.2): record the
                    // stop cause, publish TurnEnded and release the
                    // claim inside a single busy hold — a next Started
                    // can never precede this Ended, a catalog read right
                    // after the event already sees Idle, and the cause
                    // is this turn's own (not empty, not the next
                    // turn's). Post-release work never gates a new
                    // claim, so a client that reacts to Finished never
                    // hits Busy because of it.
                    host.finish_operation(Busy::Idle, |cause| HostEvent::TurnEnded {
                        turn_id,
                        end,
                        cause,
                        unconfirmed: (unconfirmed > 0).then_some(unconfirmed),
                        facts,
                        trace_error,
                        messages,
                        undo: Some(undo),
                    });
                    // A stopped turn must not start new prediction after
                    // its end; it publishes the status as read (A6).
                    host.publish_status_if(!stop_requested);
                }
                Err(error) => {
                    host.drop_undo_point();
                    host.finish_operation(Busy::Failed, |cause| HostEvent::TurnEnded {
                        turn_id,
                        end: TurnEnd::Fatal(error.to_string()),
                        cause,
                        unconfirmed: None,
                        facts: None,
                        trace_error: None,
                        messages: None,
                        undo: None,
                    });
                    host.0.hub.publish(HostEvent::Failed(error.to_string()));
                }
            }
        });
        turn_id
    }
}

impl Drop for PendingTurn {
    fn drop(&mut self) {
        // Aborted between claim and start: restore the pre-rebind
        // tools, put the idle spec back and release the claim. No
        // events were ever published for this turn — the release is
        // silent, exactly like an idle admin operation's.
        if let Some(mut idle) = self.idle.take() {
            // Whatever the rebind installed belongs to the aborted run:
            // the session keeps its pre-claim tools, never half of the
            // run's binding.
            idle.tools = std::mem::replace(&mut self.saved_tools, crate::tool::ToolRegistry::new());
            *crate::locked(&self.host.0.idle) = Some(idle);
            self.host.end_busy(Busy::Idle);
        }
        // A started turn (`start` took the idle spec) owns the claim
        // through the spawned turn itself: the shell dropping releases
        // nothing and holds no extra host reference.
    }
}
