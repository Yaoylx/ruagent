use super::event::{HostEvent, MessageId, SequencedHostEvent, TurnFacts};
use super::projection::Snapshot;
use super::worker_events::WorkerEventSource;
use crate::context::SharedContext;
use crate::event::{AgentEvent, AgentEventKind, EventSink, JsonlEventSink};
use crate::model::{ModelProgress, ModelTextKind, TextBlockId};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use uuid::Uuid;

/// Room for a client that is briefly busy; a client that falls further
/// behind gets `Lagged` and must re-attach.
pub(crate) const HUB_CAPACITY: usize = 4096;

struct HubState {
    seq: u64,
    snapshot: Snapshot,
    /// Tasks that received a task message since the host started.
    prompted: BTreeSet<String>,
}

/// A tap must never block: the notification implementation copies the few
/// classifying fields into an unbounded queue and returns. It runs inside
/// the hub state lock, in publish order. Taps are the non-blocking
/// ordered egress for terminal-state notifications (plan
/// stop-notifications) — unlike a broadcast subscription they can never
/// lag behind and drop events. The arguments are the event's durable
/// sequence (when durable), the preceding sequence, and the event itself,
/// borrowed: nothing is cloned on the hot path.
pub(crate) type HubTap = Box<dyn Fn(Option<u64>, u64, &HostEvent) + Send + Sync>;

/// One event as a tap sees it, kept for tests that record tap invocations.
#[derive(Clone, Debug)]
pub(crate) struct TapEvent {
    pub(crate) seq: Option<u64>,
    pub(crate) after_seq: u64,
    pub(crate) event: HostEvent,
}

/// Sequences every event of one session and fans it out. Sending never
/// blocks, so a slow client cannot hold up a turn.
pub(crate) struct EventHub {
    epoch: Uuid,
    state: Mutex<HubState>,
    pub(crate) sender: broadcast::Sender<SequencedHostEvent>,
    taps: Mutex<Vec<HubTap>>,
}

/// The terminal only uses `receiver`; `session/attach` also returns epoch,
/// seq and snapshot.
pub(crate) struct HostSubscription {
    pub(crate) epoch: Uuid,
    pub(crate) seq: u64,
    pub(crate) snapshot: Snapshot,
    pub(crate) receiver: broadcast::Receiver<SequencedHostEvent>,
}

impl EventHub {
    pub(crate) fn new() -> Self {
        let (sender, _) = broadcast::channel(HUB_CAPACITY);
        Self {
            epoch: Uuid::new_v4(),
            state: Mutex::new(HubState {
                seq: 0,
                snapshot: Snapshot::default(),
                prompted: BTreeSet::new(),
            }),
            sender,
            taps: Mutex::new(Vec::new()),
        }
    }

    /// The hub epoch, read-only; taps scope their ids by it.
    pub(crate) fn epoch(&self) -> Uuid {
        self.epoch
    }

    /// Registers a tap invoked synchronously inside `publish`, in event
    /// order. There is no removal: the tap dies with the hub, which dies
    /// with the session.
    pub(crate) fn add_tap(&self, tap: HubTap) {
        self.taps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(tap);
    }

    pub(crate) fn publish(&self, event: HostEvent) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (seq, after_seq) = if event.durable() {
            state.seq += 1;
            (Some(state.seq), state.seq - 1)
        } else {
            (None, state.seq)
        };
        if let HostEvent::Worker(crate::worker::WorkerEvent::Prompt { task_id, .. }) = &event {
            state.prompted.insert(task_id.clone());
        }
        state.snapshot.apply(&event);
        // Taps run under the same lock, in publish order, BEFORE the
        // broadcast: they see every event exactly once with its final
        // sequence. The TapEvent clone is the only allocation; the tap
        // itself must not block.
        {
            let taps = self
                .taps
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for tap in taps.iter() {
                tap(seq, after_seq, &event);
            }
        }
        // Sending under the state lock keeps broadcast order equal to
        // sequence order across publishing threads. An error only means
        // that nobody is subscribed right now, which is not a failure.
        let _no_subscribers = self.sender.send(SequencedHostEvent {
            seq,
            after_seq,
            event: Arc::new(event),
        });
    }

    /// Task ids of every worker queued since the host started.
    pub(crate) fn worker_task_ids(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot
            .workers
            .iter()
            .map(|worker| worker.track.task_id.clone())
            .collect()
    }

    /// Task ids that have received a task message since the host started.
    pub(crate) fn prompted_tasks(&self) -> BTreeSet<String> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .prompted
            .clone()
    }

    /// Unanswered worker questions of the session.
    pub(crate) fn pending_questions(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot
            .workers
            .iter()
            .map(|worker| worker.track.pending_questions.len())
            .sum()
    }

    /// Snapshot and subscription under the same lock: every event after the
    /// snapshot's `seq` reaches the receiver, none before it does.
    pub(crate) fn attach(&self) -> HostSubscription {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        HostSubscription {
            epoch: self.epoch,
            seq: state.seq,
            snapshot: state.snapshot.clone(),
            receiver: self.sender.subscribe(),
        }
    }
}

/// Memory notifications already published, shared by the turn sink and the
/// host so each proposal or rule is announced once.
pub(crate) type SeenNotices = Arc<Mutex<BTreeSet<String>>>;

/// Publishes the context status and any new memory notices. `wait` decides
/// whether to block on the context lock; mid-turn callers skip when it is
/// busy and the next event refreshes the status. `predict` decides whether
/// a forecast may start here — a turn that ended stopped must not start
/// new prediction work after its end.
pub(crate) fn publish_context_facts(
    hub: &EventHub,
    context: &SharedContext,
    seen: &SeenNotices,
    wait: bool,
    working_state: bool,
    predict: bool,
) -> Result<(), String> {
    let mut runtime = if wait {
        context
            .lock()
            .map_err(|_| "context lock poisoned".to_owned())?
    } else {
        match context.try_lock() {
            Ok(runtime) => runtime,
            Err(std::sync::TryLockError::WouldBlock) => return Ok(()),
            Err(std::sync::TryLockError::Poisoned(_)) => {
                return Err("context lock poisoned".to_owned());
            }
        }
    };
    let prediction_error = if predict {
        runtime.ensure_context_prediction().err()
    } else {
        None
    };
    let status = runtime.context_status();
    let proposals = runtime.created_memory_proposals().to_vec();
    let rules = runtime.new_memory_rules().to_vec();
    let working = working_state.then(|| runtime.working_state().clone());
    drop(runtime);
    hub.publish(HostEvent::ContextStatus(status));
    if let Some(state) = working {
        hub.publish(HostEvent::WorkingStateChanged(state));
    }
    let mut seen = seen.lock().map_err(|_| "notice set poisoned".to_owned())?;
    let fresh = |items: Vec<serde_json::Value>, seen: &mut BTreeSet<String>| {
        items
            .into_iter()
            .filter(|item| seen.insert(item.to_string()))
            .collect::<Vec<_>>()
    };
    let proposals = fresh(proposals, &mut seen);
    let rules = fresh(rules, &mut seen);
    drop(seen);
    if !proposals.is_empty() || !rules.is_empty() {
        hub.publish(HostEvent::MemoryNotice { proposals, rules });
    }
    // Prediction is independent of committed working state and memory facts.
    // Publish those first, then let callers surface the display error.
    if let Some(error) = prediction_error {
        return Err(error.to_string());
    }
    Ok(())
}

/// The event sink of a turn: writes the trace (and the session's events.jsonl
/// mirror) exactly as before, and publishes the same events to the hub.
pub(crate) struct HostSink {
    hub: Arc<EventHub>,
    /// Drained before every agent event: a worker event sent before a tool
    /// returned (its `Finished`) reaches clients before that tool's
    /// `ToolFinished`.
    workers: Arc<WorkerEventSource>,
    trace: JsonlEventSink,
    context: SharedContext,
    seen: SeenNotices,
    router: MessageRouter,
    /// `task_id` of each work_agent/resume_work_agent call of this turn.
    task_ids: HashMap<String, Option<String>>,
    finished: Option<TurnFacts>,
}

/// The display identity state machine of streamed text. Independent of
/// the host plumbing so tests can feed it progress sequences directly.
pub(crate) struct MessageRouter {
    pub(crate) run_id: String,
    pub(crate) turn_id: u64,
    step: usize,
    next_index: usize,
    /// Display identity state of the current provider response,
    /// opened by `ResponseStarted`, closed by `ResponseFailed` or the
    /// next `ResponseStarted`. `None` before the first response.
    range: Option<ResponseRange>,
}

fn alloc_id(run_id: &str, turn_id: u64, step: usize, next_index: &mut usize) -> MessageId {
    let id = MessageId {
        run_id: run_id.to_owned(),
        turn_id,
        step,
        index: *next_index,
    };
    *next_index += 1;
    id
}

/// Display identity of streamed text within one provider response.
/// Keyed deltas address their own content block; the authoritative
/// final record (`ResponseBlocks`) completes each block in place, so
/// one logical message has exactly one completion and interleaved or
/// repeated same-kind blocks never merge. Legacy producers without
/// block identity keep the old single-current behavior.
struct ResponseRange {
    /// Message id and text kind of each keyed block (streamed or
    /// record-only).
    keyed: HashMap<TextBlockId, (ModelTextKind, MessageId)>,
    /// Keyed blocks that streamed but are not completed yet, in
    /// first-appearance order.
    unconfirmed_keyed: Vec<TextBlockId>,
    /// Whether the authoritative final block record has landed.
    record: bool,
    /// Keyed blocks the record confirmed, in first-appearance order
    /// (record-only blocks appended at the end).
    record_order: Vec<TextBlockId>,
    /// Responses API response id seen on this stream, if any; a new id
    /// means a retry started a fresh response range.
    response_id: Option<String>,
    /// Last unkeyed message, for producers without block identity.
    unkeyed_current: Option<(ModelTextKind, MessageId)>,
    /// Unkeyed streamed messages not completed yet, in order.
    unkeyed_unconfirmed: Vec<(ModelTextKind, MessageId)>,
    /// Aggregate completions already displayed per kind: a repeated
    /// aggregate of the same kind is a producer duplicate and drops.
    aggregate_done: BTreeSet<ModelTextKind>,
}

impl ResponseRange {
    fn new() -> Self {
        Self {
            keyed: HashMap::new(),
            unconfirmed_keyed: Vec::new(),
            record: false,
            record_order: Vec::new(),
            response_id: None,
            unkeyed_current: None,
            unkeyed_unconfirmed: Vec::new(),
            aggregate_done: BTreeSet::new(),
        }
    }
}

impl HostSink {
    pub(crate) fn new(
        hub: Arc<EventHub>,
        workers: Arc<WorkerEventSource>,
        trace: JsonlEventSink,
        context: SharedContext,
        seen: SeenNotices,
        run_id: String,
    ) -> Self {
        Self {
            hub,
            workers,
            trace,
            context,
            seen,
            router: MessageRouter {
                run_id,
                turn_id: 0,
                step: 0,
                next_index: 0,
                range: None,
            },
            task_ids: HashMap::new(),
            finished: None,
        }
    }

    /// The trace sink, and what the turn's `TurnFinished` reported.
    pub(crate) fn into_parts(self) -> (JsonlEventSink, Option<TurnFacts>) {
        (self.trace, self.finished)
    }

    /// Reads the task id from the persisted tool call: the response holding
    /// it is committed before its tools are proposed. The preview in
    /// `ToolProposed` is truncated and cannot be decoded.
    fn task_id(&mut self, event: &AgentEvent) -> Option<String> {
        let (call_id, tool_name) = match &event.kind {
            AgentEventKind::ToolProposed {
                call_id, tool_name, ..
            }
            | AgentEventKind::ToolStarted { call_id, tool_name }
            | AgentEventKind::ToolFinished {
                call_id, tool_name, ..
            } => (call_id, tool_name),
            _ => return None,
        };
        if tool_name != "work_agent" && tool_name != "resume_work_agent" {
            return None;
        }
        if let Some(known) = self.task_ids.get(call_id) {
            return known.clone();
        }
        let found = match self.context.lock() {
            Ok(runtime) => runtime.tool_call_task_id(call_id),
            Err(_) => {
                self.hub.publish(HostEvent::Notice(
                    "context lock poisoned; task id unavailable".into(),
                ));
                None
            }
        };
        self.task_ids.insert(call_id.clone(), found.clone());
        found
    }
}

impl MessageRouter {
    fn new_id(&mut self) -> MessageId {
        alloc_id(&self.run_id, self.turn_id, self.step, &mut self.next_index)
    }

    /// Events the response range produces on its own: the record
    /// expansion and suppressed aggregates. Returns the event to publish
    /// for `progress` itself (`None` = suppressed), plus follow-up
    /// events to publish after it.
    pub(crate) fn route(
        &mut self,
        progress: &ModelProgress,
    ) -> (
        Option<ModelProgress>,
        Option<MessageId>,
        Vec<(ModelProgress, MessageId)>,
    ) {
        match progress {
            ModelProgress::ResponseStarted { step } => {
                self.step = *step;
                self.range = Some(ResponseRange::new());
                (Some(progress.clone()), None, Vec::new())
            }
            ModelProgress::ResponseFailed { .. } => {
                self.range = None;
                (Some(progress.clone()), None, Vec::new())
            }
            ModelProgress::RetryScheduled {
                attempt,
                max_attempts,
                delay_ms,
                deadline_ms,
                reason,
                ..
            } => {
                // The router is the only display-id authority: the failed
                // attempt's unconfirmed rows — keyed blocks not confirmed
                // by the authoritative record and unkeyed open messages —
                // are discarded atomically with the retry announcement,
                // and the range closes (a retried stream with the SAME
                // response id still opens a fresh range). Rows of earlier
                // steps or already-completed blocks are outside the range
                // and never touched.
                let mut discard_ids: Vec<String> = Vec::new();
                if let Some(range) = self.range.take() {
                    for key in &range.unconfirmed_keyed {
                        if let Some((_, id)) = range.keyed.get(key) {
                            discard_ids.push(id.to_string());
                        }
                    }
                    for (_, id) in &range.unkeyed_unconfirmed {
                        discard_ids.push(id.to_string());
                    }
                }
                (
                    Some(ModelProgress::RetryScheduled {
                        attempt: *attempt,
                        max_attempts: *max_attempts,
                        delay_ms: *delay_ms,
                        deadline_ms: *deadline_ms,
                        reason: *reason,
                        discard_ids,
                    }),
                    None,
                    Vec::new(),
                )
            }
            ModelProgress::Started { response_id } => {
                match self.range.as_mut() {
                    Some(range) if range.response_id.as_deref() == Some(response_id) => {}
                    Some(range) if range.response_id.is_none() => {
                        range.response_id = Some(response_id.clone());
                    }
                    _ => {
                        self.range = Some(ResponseRange::new());
                        if let Some(range) = self.range.as_mut() {
                            range.response_id = Some(response_id.clone());
                        }
                    }
                }
                (Some(progress.clone()), None, Vec::new())
            }
            ModelProgress::TextDelta { kind, delta, block } => {
                let id = match block {
                    Some(key) => {
                        let range = self.range.get_or_insert_with(ResponseRange::new);
                        if let Some((_, id)) = range.keyed.get(key) {
                            id.clone()
                        } else {
                            let id = alloc_id(
                                &self.run_id,
                                self.turn_id,
                                self.step,
                                &mut self.next_index,
                            );
                            range.keyed.insert(*key, (*kind, id.clone()));
                            if !range.record_order.contains(key) {
                                range.unconfirmed_keyed.push(*key);
                            }
                            id
                        }
                    }
                    None => {
                        let range = self.range.get_or_insert_with(ResponseRange::new);
                        match &range.unkeyed_current {
                            Some((current, id)) if current == kind => id.clone(),
                            _ => {
                                let id = alloc_id(
                                    &self.run_id,
                                    self.turn_id,
                                    self.step,
                                    &mut self.next_index,
                                );
                                range.unkeyed_current = Some((*kind, id.clone()));
                                range.unkeyed_unconfirmed.push((*kind, id.clone()));
                                id
                            }
                        }
                    }
                };
                (
                    Some(ModelProgress::TextDelta {
                        kind: *kind,
                        delta: delta.clone(),
                        block: *block,
                    }),
                    Some(id),
                    Vec::new(),
                )
            }
            ModelProgress::ResponseBlocks {
                blocks,
                source_message_id,
            } => {
                // Display-only: never published as-is — the host expands it
                // into `MessageCompleted` events with stable per-block ids.
                let mut out = Vec::new();
                let Some(range) = self.range.as_mut() else {
                    // A record outside any response range is a producer
                    // inconsistency; dropping it loses display text only,
                    // never persisted content.
                    return (None, None, Vec::new());
                };
                range.record = true;
                for (key, kind, text) in blocks {
                    let (id, created) = if let Some((_, id)) = range.keyed.get(key) {
                        (id.clone(), false)
                    } else {
                        let id =
                            alloc_id(&self.run_id, self.turn_id, self.step, &mut self.next_index);
                        range.keyed.insert(*key, (*kind, id.clone()));
                        (id, true)
                    };
                    range.unconfirmed_keyed.retain(|k| k != key);
                    if !range.record_order.contains(key) {
                        range.record_order.push(*key);
                    }
                    if created {
                        // No-delta blocks appear after the blocks already
                        // displayed of this response; their position in the
                        // history blocks order is authoritative later.
                        out.push((
                            ModelProgress::TextDelta {
                                kind: *kind,
                                delta: text.clone(),
                                block: Some(*key),
                            },
                            id.clone(),
                        ));
                    }
                    out.push((
                        ModelProgress::MessageCompleted {
                            kind: *kind,
                            text: text.clone(),
                            source_message_id: *source_message_id,
                        },
                        id,
                    ));
                }
                (None, None, out)
            }
            ModelProgress::MessageCompleted { kind, .. } => {
                let range = match self.range.as_mut() {
                    Some(range) => range,
                    // Completions outside a response range (manual agent
                    // completions can arrive after `ResponseCompleted`):
                    // the range is still logically open until the next
                    // response starts, so keep them displayable.
                    None => return (Some(progress.clone()), Some(self.new_id()), Vec::new()),
                };
                if range.record {
                    // The authoritative record already completed every
                    // visible block of this response; aggregate completions
                    // duplicate it. (Notices are a separate variant and are
                    // never suppressed.)
                    return (None, None, Vec::new());
                }
                // Conservative mapping without block identity: count the
                // still-unconfirmed streamed blocks of this kind.
                let keyed_count = range
                    .unconfirmed_keyed
                    .iter()
                    .filter(|key| range.keyed.get(*key).is_some_and(|(k, _)| k == kind))
                    .count();
                let unkeyed_count = range
                    .unkeyed_unconfirmed
                    .iter()
                    .filter(|(k, _)| k == kind)
                    .count();
                let total = keyed_count + unkeyed_count;
                if !range.aggregate_done.insert(*kind) {
                    // A repeated aggregate completion of the same kind in
                    // one response is a producer duplicate: it can never
                    // be told apart from the first, so it drops. Distinct
                    // messages never share one identity.
                    return (None, None, Vec::new());
                }
                match total {
                    0 => (Some(progress.clone()), Some(self.new_id()), Vec::new()),
                    1 => {
                        let id = if keyed_count == 1 {
                            let position = range
                                .unconfirmed_keyed
                                .iter()
                                .position(|key| {
                                    range.keyed.get(key).is_some_and(|(k, _)| k == kind)
                                })
                                .expect("counted");
                            let key = range.unconfirmed_keyed.remove(position);
                            range.keyed.get(&key).expect("keyed block").1.clone()
                        } else {
                            let position = range
                                .unkeyed_unconfirmed
                                .iter()
                                .position(|(k, _)| k == kind)
                                .expect("counted");
                            let (_, id) = range.unkeyed_unconfirmed.remove(position);
                            if range
                                .unkeyed_current
                                .as_ref()
                                .is_some_and(|(_, current)| current == &id)
                            {
                                range.unkeyed_current = None;
                            }
                            id
                        };
                        (Some(progress.clone()), Some(id), Vec::new())
                    }
                    _ => {
                        // Multiple unconfirmed blocks of the kind: none can
                        // be proven to be this completion — they stay
                        // unconfirmed and the authoritative text lands on a
                        // new line. History converges the overlap later.
                        (Some(progress.clone()), Some(self.new_id()), Vec::new())
                    }
                }
            }
            ModelProgress::Notice { .. } => {
                // Independent line: never merged into block identity,
                // never suppressed.
                (Some(progress.clone()), Some(self.new_id()), Vec::new())
            }
            _ => (Some(progress.clone()), None, Vec::new()),
        }
    }
}

impl EventSink for HostSink {
    fn emit(&mut self, event: AgentEvent) {
        self.trace.emit(event.clone());
        match &event.kind {
            AgentEventKind::TurnStarted { .. } => self.router.turn_id = event.turn_id,
            AgentEventKind::TurnFinished {
                outcome,
                steps_used,
                elapsed_ms,
            } => {
                self.finished = Some(TurnFacts {
                    outcome: outcome.clone(),
                    steps_used: *steps_used,
                    elapsed_ms: *elapsed_ms,
                })
            }
            _ => {}
        }
        let task_id = self.task_id(&event);
        let refresh = matches!(
            event.kind,
            AgentEventKind::StepStarted
                | AgentEventKind::ModelFinished { .. }
                | AgentEventKind::ModelFailed { .. }
                | AgentEventKind::ToolFinished { .. }
                | AgentEventKind::TurnFinished { .. }
        );
        let working_state = matches!(
            &event.kind,
            AgentEventKind::ToolFinished { tool_name, .. } if tool_name == "working_state_update"
        );
        self.workers.drain(&self.hub);
        self.hub.publish(HostEvent::Agent { event, task_id });
        if refresh
            && let Err(error) = publish_context_facts(
                &self.hub,
                &self.context,
                &self.seen,
                false,
                working_state,
                true,
            )
        {
            self.hub.publish(HostEvent::Notice(format!(
                "context status unavailable: {error}"
            )));
        }
    }

    fn progress(&mut self, progress: ModelProgress) {
        self.trace.progress(progress.clone());
        let (forward, message_id, extra) = self.router.route(&progress);
        if let Some(forward) = forward {
            let forward = match forward {
                ModelProgress::Notice { text } => ModelProgress::MessageCompleted {
                    kind: ModelTextKind::Commentary,
                    text,
                    source_message_id: None,
                },
                other => other,
            };
            self.hub.publish(HostEvent::Progress {
                message_id,
                progress: forward,
            });
        }
        // The authoritative block record expands into per-block events
        // that clients consume like any streamed/completed pair.
        for (progress, message_id) in extra {
            self.hub.publish(HostEvent::Progress {
                message_id: Some(message_id),
                progress,
            });
        }
    }

    fn is_ui(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::MessageRouter;
    use crate::model::{ModelProgress, ModelTextKind, TextBlockId};

    fn key(output: u64) -> TextBlockId {
        TextBlockId { output, content: 0 }
    }

    fn delta(kind: ModelTextKind, text: &str, block: Option<u64>) -> ModelProgress {
        ModelProgress::TextDelta {
            kind,
            delta: text.to_owned(),
            block: block.map(key),
        }
    }

    fn completed(kind: ModelTextKind, text: &str) -> ModelProgress {
        ModelProgress::MessageCompleted {
            kind,
            text: text.to_owned(),
            source_message_id: None,
        }
    }

    fn router() -> MessageRouter {
        MessageRouter {
            run_id: "run".into(),
            turn_id: 1,
            step: 0,
            next_index: 0,
            range: None,
        }
    }

    struct Feed {
        router: MessageRouter,
    }

    impl Feed {
        /// Collect every published (kind tag, message index, text-ish) in
        /// publish order — the exact sequence a hub client accumulates.
        fn feed(&mut self, progress: &ModelProgress) -> Vec<String> {
            let mut out = Vec::new();
            let (forward, id, extra) = self.router.route(progress);
            let mut render = |progress: &ModelProgress, id: &Option<crate::host::MessageId>| {
                let idx = id
                    .as_ref()
                    .map(|i| i.index.to_string())
                    .unwrap_or("-".into());
                match progress {
                    ModelProgress::TextDelta { kind, delta, .. } => {
                        out.push(format!("delta {idx} {kind:?} {delta}"));
                    }
                    ModelProgress::MessageCompleted { kind, text, .. } => {
                        out.push(format!("completed {idx} {kind:?} {text}"));
                    }
                    ModelProgress::Notice { text } => {
                        out.push(format!("notice {idx} {text}"));
                    }
                    ModelProgress::ResponseStarted { step } => {
                        out.push(format!("started - step{step}"));
                    }
                    ModelProgress::ResponseFailed { .. } => out.push("failed -".into()),
                    ModelProgress::ResponseCompleted => out.push("responseCompleted -".into()),
                    _ => out.push(format!("other - {progress:?}").chars().take(40).collect()),
                }
            };
            if let Some(forward) = forward {
                render(&forward, &id);
            }
            for (progress, id) in extra {
                render(&progress, &Some(id));
            }
            out
        }
    }

    fn started(step: usize) -> ModelProgress {
        ModelProgress::ResponseStarted { step }
    }

    #[test]
    fn record_completes_streamed_blocks_in_place_without_aggregates() {
        // T2 (a5): reasoning delta, answer delta, then the final record;
        // aggregate completions must be suppressed.
        let mut feed = Feed { router: router() };
        let mut lines = Vec::new();
        for progress in [
            started(1),
            delta(ModelTextKind::Reasoning, "想", Some(0)),
            delta(ModelTextKind::Answer, "我来", Some(1)),
            delta(ModelTextKind::Answer, "委派", Some(1)),
            ModelProgress::ResponseBlocks {
                blocks: vec![
                    (key(0), ModelTextKind::Reasoning, "想清楚了".into()),
                    (key(1), ModelTextKind::Answer, "我来委派。".into()),
                ],
                source_message_id: None,
            },
            completed(ModelTextKind::Reasoning, "想清楚了"),
            completed(ModelTextKind::Answer, "我来委派。"),
        ] {
            lines.extend(feed.feed(&progress));
        }
        assert_eq!(
            lines,
            vec![
                "started - step1",
                "delta 0 Reasoning 想",
                "delta 1 Answer 我来",
                "delta 1 Answer 委派",
                // streamed blocks: completion in place, final text replaces
                "completed 0 Reasoning 想清楚了",
                "completed 1 Answer 我来委派。",
                // the aggregates are suppressed — no duplicates
            ]
        );
    }

    #[test]
    fn record_only_blocks_appear_completed_once() {
        // T2 (a8): items 0/1 stream, item 2 has no delta but still shows.
        let mut feed = Feed { router: router() };
        let mut lines = Vec::new();
        for progress in [
            started(1),
            delta(ModelTextKind::Commentary, "先读", Some(0)),
            delta(ModelTextKind::Commentary, "再委", Some(1)),
            ModelProgress::ResponseBlocks {
                blocks: vec![
                    (key(0), ModelTextKind::Commentary, "先读配置文件。".into()),
                    (
                        key(1),
                        ModelTextKind::Commentary,
                        "再委派给 worker 排查。".into(),
                    ),
                    (key(2), ModelTextKind::Commentary, "完成后汇总。".into()),
                ],
                source_message_id: None,
            },
        ] {
            lines.extend(feed.feed(&progress));
        }
        assert_eq!(
            lines,
            vec![
                "started - step1",
                "delta 0 Commentary 先读",
                "delta 1 Commentary 再委",
                "completed 0 Commentary 先读配置文件。",
                "completed 1 Commentary 再委派给 worker 排查。",
                // no-delta item: text arrives once, then completes in place
                "delta 2 Commentary 完成后汇总。",
                "completed 2 Commentary 完成后汇总。",
            ]
        );
    }

    #[test]
    fn same_kind_blocks_stay_separate() {
        // R4 (a2): two reasoning blocks interleaved with an answer block —
        // never merged, one completion each.
        let mut feed = Feed { router: router() };
        let mut lines = Vec::new();
        for progress in [
            started(1),
            delta(ModelTextKind::Reasoning, "r1", Some(0)),
            delta(ModelTextKind::Answer, "a", Some(1)),
            delta(ModelTextKind::Reasoning, "r2", Some(2)),
            ModelProgress::ResponseBlocks {
                blocks: vec![
                    (key(0), ModelTextKind::Reasoning, "r1full".into()),
                    (key(1), ModelTextKind::Answer, "afull".into()),
                    (key(2), ModelTextKind::Reasoning, "r2full".into()),
                ],
                source_message_id: None,
            },
        ] {
            lines.extend(feed.feed(&progress));
        }
        assert_eq!(
            lines,
            vec![
                "started - step1",
                "delta 0 Reasoning r1",
                "delta 1 Answer a",
                "delta 2 Reasoning r2",
                "completed 0 Reasoning r1full",
                "completed 1 Answer afull",
                "completed 2 Reasoning r2full",
            ]
        );
    }

    #[test]
    fn unkeyed_single_fragment_is_completed_in_place() {
        // T2.4 one block: replace and complete.
        let mut feed = Feed { router: router() };
        let mut lines = Vec::new();
        for progress in [
            started(1),
            delta(ModelTextKind::Answer, "AB", None),
            completed(ModelTextKind::Answer, "AB"),
        ] {
            lines.extend(feed.feed(&progress));
        }
        assert_eq!(
            lines,
            vec![
                "started - step1",
                "delta 0 Answer AB",
                "completed 0 Answer AB"
            ]
        );
    }

    #[test]
    fn unkeyed_two_fragments_stay_unconfirmed_plus_completion_line() {
        // T2 (a9): two same-kind fragments, one aggregate "AB" — fragments
        // never marked complete, separate authoritative line appears.
        let mut feed = Feed { router: router() };
        let mut lines = Vec::new();
        for progress in [
            started(1),
            delta(ModelTextKind::Answer, "A", None),
            delta(ModelTextKind::Commentary, "x", None),
            delta(ModelTextKind::Answer, "B", None),
            completed(ModelTextKind::Answer, "AB"),
        ] {
            lines.extend(feed.feed(&progress));
        }
        assert_eq!(
            lines,
            vec![
                "started - step1",
                "delta 0 Answer A",
                "delta 1 Commentary x",
                "delta 2 Answer B",
                "completed 3 Answer AB",
            ]
        );
    }

    #[test]
    fn duplicate_aggregate_drops() {
        let mut feed = Feed { router: router() };
        let mut lines = Vec::new();
        for progress in [
            started(1),
            completed(ModelTextKind::Answer, "text"),
            completed(ModelTextKind::Answer, "text"),
        ] {
            lines.extend(feed.feed(&progress));
        }
        assert_eq!(lines, vec!["started - step1", "completed 0 Answer text"]);
    }

    #[test]
    fn failed_response_produces_no_record_no_completion() {
        // T2 (a10): incomplete/failed — nothing completes.
        let mut feed = Feed { router: router() };
        let mut lines = Vec::new();
        for progress in [
            started(1),
            delta(ModelTextKind::Answer, "partial", Some(0)),
            ModelProgress::ResponseFailed {
                message: "incomplete".into(),
            },
        ] {
            lines.extend(feed.feed(&progress));
        }
        assert_eq!(
            lines,
            vec!["started - step1", "delta 0 Answer partial", "failed -"]
        );
    }

    #[test]
    fn retry_opens_fresh_range_and_old_fragments_do_not_merge() {
        let mut feed = Feed { router: router() };
        let mut lines = Vec::new();
        for progress in [
            started(1),
            delta(ModelTextKind::Answer, "old", Some(0)),
            ModelProgress::ResponseFailed {
                message: "transport".into(),
            },
            started(1),
            delta(ModelTextKind::Answer, "new", Some(0)),
        ] {
            lines.extend(feed.feed(&progress));
        }
        assert_eq!(
            lines,
            vec![
                "started - step1",
                "delta 0 Answer old",
                "failed -",
                "started - step1",
                // a fresh message id — never the old fragment's
                "delta 1 Answer new",
            ]
        );
    }

    #[test]
    fn notice_is_an_independent_line_not_a_block() {
        // T2.5/a6: notice between commentary blocks neither merges nor
        // resets them.
        let mut feed = Feed { router: router() };
        let mut lines = Vec::new();
        for progress in [
            started(1),
            delta(ModelTextKind::Answer, "ans", Some(0)),
            ModelProgress::Notice {
                text: "仍待处理".into(),
            },
            ModelProgress::ResponseBlocks {
                blocks: vec![(key(0), ModelTextKind::Answer, "ans full".into())],
                source_message_id: None,
            },
            completed(ModelTextKind::Answer, "ans full"),
        ] {
            lines.extend(feed.feed(&progress));
        }
        assert_eq!(
            lines,
            vec![
                "started - step1",
                "delta 0 Answer ans",
                "notice 1 仍待处理",
                "completed 0 Answer ans full",
                // aggregate suppressed by the record
            ]
        );
    }

    /// T9: a retry whose two attempts reuse the SAME response id still
    /// discards exactly the failed attempt's unconfirmed rows — the range
    /// closes on `RetryScheduled`, not on the id changing.
    #[test]
    fn t9_retry_discards_unconfirmed_rows_even_with_the_same_response_id() {
        let mut feed = Feed { router: router() };
        // Attempt 1: keyed answer delta + an unkeyed commentary fragment.
        for progress in [
            started(1),
            ModelProgress::Started {
                response_id: "resp-same".into(),
            },
            delta(ModelTextKind::Answer, "half", Some(0)),
            delta(ModelTextKind::Commentary, "frag", None),
        ] {
            feed.feed(&progress);
        }
        let retry = ModelProgress::RetryScheduled {
            attempt: 2,
            max_attempts: 8,
            delay_ms: 5,
            deadline_ms: 1000,
            reason: crate::model::RetryReason::Transport,
            discard_ids: Vec::new(),
        };
        let (forward, _, _) = feed.router.route(&retry);
        let Some(ModelProgress::RetryScheduled { discard_ids, .. }) = forward else {
            panic!("the retry announcement passes through: {forward:?}");
        };
        // Both unconfirmed rows are named: the keyed answer row and the
        // unkeyed commentary row — exactly two, nothing more.
        assert_eq!(discard_ids.len(), 2, "{discard_ids:?}");
        // Attempt 2 reuses the same response id: a fresh range means the
        // retried stream's deltas get NEW row ids rather than resuming
        // the discarded ones.
        for progress in [
            ModelProgress::Started {
                response_id: "resp-same".into(),
            },
            delta(ModelTextKind::Answer, "complete", Some(0)),
        ] {
            feed.feed(&progress);
        }
        let (forward, id, _) = feed.router.route(&ModelProgress::ResponseBlocks {
            blocks: vec![(key(0), ModelTextKind::Answer, "complete".into())],
            source_message_id: Some(7),
        });
        assert!(
            forward.is_none(),
            "the record expands into per-block events"
        );
        // The retried stream's row id differs from every discarded id.
        let used: Vec<String> = {
            let (_, id2, extra) = feed
                .router
                .route(&delta(ModelTextKind::Answer, "x", Some(0)));
            let mut ids = Vec::new();
            if let Some(id) = id2 {
                ids.push(id.to_string());
            }
            for (_, id) in extra {
                ids.push(id.to_string());
            }
            ids
        };
        for id in used.iter().chain(std::iter::once(
            &id.map(|i| i.to_string()).unwrap_or_default(),
        )) {
            assert!(
                !discard_ids.contains(id),
                "retried rows never reuse discarded ids: {id}"
            );
        }
    }
}

#[cfg(test)]
mod tap_tests {
    //! Notification taps (plan stop-notifications): they see every event
    //! exactly once, in publish order, with the final sequence — and a
    //! slow tap can never block or reorder publication.
    use super::EventHub;
    use crate::host::HostEvent;
    use std::sync::{Arc, Mutex};

    #[test]
    fn tap_sees_events_in_order_with_final_sequences() {
        let hub = EventHub::new();
        let seen = Arc::new(Mutex::new(Vec::<(Option<u64>, u64, String)>::new()));
        let capture = Arc::clone(&seen);
        hub.add_tap(Box::new(move |seq, after_seq, event| {
            capture.lock().unwrap().push((
                seq,
                after_seq,
                format!("{event:?}").chars().take(20).collect(),
            ));
        }));
        hub.publish(HostEvent::Closing);
        hub.publish(HostEvent::Closed);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        // Durable events carry strictly increasing sequences, ordered.
        assert_eq!(seen[0].0, Some(1));
        assert_eq!(seen[1].0, Some(2));
        assert!(seen[0].2.starts_with("Closing"));
        assert!(seen[1].2.starts_with("Closed"));
    }

    #[test]
    fn tap_ordering_matches_broadcast_order() {
        // The subscriber and the tap must never disagree about order:
        // same events, same sequence, on both channels.
        let hub = EventHub::new();
        let mut receiver = hub.sender.subscribe();
        let tapped = Arc::new(Mutex::new(Vec::new()));
        let capture = Arc::clone(&tapped);
        hub.add_tap(Box::new(move |seq, _, _| {
            capture.lock().unwrap().push(seq);
        }));
        for _ in 0..5 {
            hub.publish(HostEvent::Closing);
        }
        let tap_seqs = tapped.lock().unwrap().clone();
        let mut broadcast_seqs = Vec::new();
        for _ in 0..5 {
            if let Ok(event) = receiver.try_recv() {
                broadcast_seqs.push(event.seq);
            }
        }
        assert_eq!(tap_seqs, broadcast_seqs);
    }

    #[test]
    fn tap_registration_after_events_still_sees_new_ones() {
        let hub = EventHub::new();
        hub.publish(HostEvent::Closing);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let capture = Arc::clone(&seen);
        hub.add_tap(Box::new(move |seq, _, _| {
            capture.lock().unwrap().push(seq);
        }));
        hub.publish(HostEvent::Closed);
        // Taps are not retroactive (the recovery path exists precisely
        // because pre-registration events are unreachable) — but every
        // event AFTER registration arrives exactly once.
        assert_eq!(seen.lock().unwrap().len(), 1);
    }
}
