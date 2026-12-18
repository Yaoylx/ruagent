use super::event::HostEvent;
use super::hub::EventHub;
use crate::stop_gate::StopGate;
use crate::worker::runtime::{WorkerControl, WorkerRuntime};
use crate::worker::{WorkerEvent, WorkerEventReceiver};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

pub(crate) struct WorkerEventSource {
    pub(crate) receiver: Mutex<WorkerEventReceiver>,
    pub(crate) runtime: WorkerRuntime,
    pub(crate) stop: StopGate,
    /// The epoch the host currently operates under — mirror of
    /// `BusyState.op_epoch`, updated by claim under `busy` so `drain`'s
    /// late-ControlReady cancel is attributed like a direct send.
    pub(crate) current_epoch: std::sync::atomic::AtomicU64,
    /// The workers a stop cancelled, stamped with the operation epoch the
    /// stop was accepted under. The map serves two purposes: deduplication
    /// (a repeated stop does not resend to the same address) and
    /// per-operation accounting — `unconfirmed_workers` counts only the
    /// LIVE operation's entries, so a deferred stop's send that lands
    /// after its operation ended can never inflate the next one's count.
    /// The claim prunes stale epochs when it takes the host.
    pub(crate) cancelled: Mutex<std::collections::BTreeMap<(String, uuid::Uuid), u64>>,
    /// Worker cancels that failed to send, by operation epoch — same
    /// accounting scope as `cancelled`.
    pub(crate) stop_failures: Mutex<std::collections::BTreeMap<u64, u64>>,
}

impl WorkerEventSource {
    /// Sends `Cancel{cause}` to `address`, recording the send under the
    /// operation epoch the stop was accepted under (`op_epoch` — taken at
    /// accept time, not send time: a deferred stop that finally sends
    /// after its operation ended records against that ended epoch, where
    /// `unconfirmed_workers` of a later operation will never read it).
    /// The `WorkerCancel` report itself is always honest about what was
    /// sent. `epoch` `u64::MAX` marks teardown sends (close/force-exit)
    /// that belong to no operation.
    pub(crate) fn send_cancel(
        &self,
        address: &crate::worker::runtime::WorkerAddress,
        cause: crate::stop_gate::StopCause,
        op_epoch: u64,
    ) -> crate::host::WorkerCancel {
        let key = (address.task_id.clone(), address.generation);
        let mut cancelled = self
            .cancelled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cancelled.contains_key(&key) {
            return crate::host::WorkerCancel::AlreadySent(address.clone());
        }
        match self
            .runtime
            .send(address, WorkerControl::Cancel { cause: Some(cause) })
        {
            Ok(()) => {
                cancelled.insert(key, op_epoch);
                crate::host::WorkerCancel::Sent(address.clone())
            }
            Err(error) => {
                *self
                    .stop_failures
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .entry(op_epoch)
                    .or_insert(0) += 1;
                crate::host::WorkerCancel::Failed {
                    address: address.clone(),
                    error,
                }
            }
        }
    }

    /// Drops bookkeeping of every epoch but `keep` — called by the claim
    /// that takes the host, so an operation starts with no inherited
    /// pending cancels and a deferred earlier send (if any still lands)
    /// records under its own stale epoch, invisible to the new op.
    pub(crate) fn prune_cancel_bookkeeping(&self, keep: u64) {
        self.cancelled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|_, epoch| *epoch == keep);
        self.stop_failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|epoch, _| *epoch == keep);
    }

    /// Moves every queued worker event into the hub, in send order. Draining
    /// under the receiver lock keeps the pump and the turn task from
    /// publishing two batches out of order.
    pub(crate) fn drain(&self, hub: &EventHub) {
        let receiver = self
            .receiver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for sequenced in receiver.drain_sorted() {
            if let WorkerEvent::ControlReady { address } = &sequenced.event
                && self.stop.is_stopped()
            {
                // The worker registered after the user pressed stop; the
                // stop request could not reach it then. Recorded in the
                // same state `stop()` uses: a late send counts toward the
                // turn's unconfirmed workers, a failed send toward its
                // stop failures.
                let notice = match self.send_cancel(
                    address,
                    self.stop
                        .cause()
                        .unwrap_or(crate::stop_gate::StopCause::ManualStop),
                    self.current_epoch.load(Ordering::Acquire),
                ) {
                    crate::host::WorkerCancel::Sent(_)
                    | crate::host::WorkerCancel::AlreadySent(_) => {
                        format!("Stop: cancel sent to {}", address.task_id)
                    }
                    crate::host::WorkerCancel::Failed { error, .. } => {
                        format!("Stop: cannot cancel {}: {error}", address.task_id)
                    }
                    // The daemon never produces Malformed itself — it
                    // exists for remote clients decoding a bad wire
                    // address; treated like a failed send here.
                    crate::host::WorkerCancel::Malformed { .. } => {
                        format!("Stop: cancel of {} was not decodable", address.task_id)
                    }
                };
                hub.publish(HostEvent::Worker(sequenced.event));
                hub.publish(HostEvent::Notice(notice));
                continue;
            }
            hub.publish(HostEvent::Worker(sequenced.event));
        }
    }

    pub(crate) fn take_dropped_activity(&self) -> usize {
        self.receiver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .dropped_activity
            .swap(0, Ordering::Relaxed)
    }
}

/// Wakes on every worker event and drains it into the hub.
pub(crate) fn spawn_pump(
    source: Arc<WorkerEventSource>,
    hub: Arc<EventHub>,
) -> tokio::task::JoinHandle<()> {
    let notify = source
        .receiver
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .notifier();
    tokio::spawn(async move {
        loop {
            notify.notified().await;
            source.drain(&hub);
        }
    })
}
