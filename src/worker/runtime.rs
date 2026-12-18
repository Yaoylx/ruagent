use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub(crate) struct WorkerAddress {
    pub(crate) task_id: String,
    pub(crate) generation: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct WorkerQuestion {
    pub(crate) request_id: String,
    pub(crate) method: String,
    pub(crate) title: String,
    pub(crate) details: serde_json::Value,
    /// The local identity of THIS question instance (review round-5
    /// blocker A): monotone and unique per establishment, minted by
    /// the host that publishes the question — never derived from the
    /// content, so two textually identical questions are always
    /// distinguishable and an answer composed for one can never be
    /// re-stamped onto the other. Client-local: never on the wire.
    #[serde(skip, default)]
    pub(crate) instance: u64,
}

/// The monotone source of question-instance identities. Every host —
/// remote or standalone — mints from this one counter: uniqueness
/// is the only requirement, collisions never happen.
pub(crate) fn mint_question_instance() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum WorkerAnswer {
    Selected { option_id: String },
    Text { value: String },
    Cancelled,
}

/// How a worker control send settled (review round-4 A4): `NotSent` is
/// the TYPED proof nothing was transmitted — a local validation refusal
/// or the writer dropping a stale answer before a single byte went out.
/// Anything after the write verdict is `Err`/unknown, never NotSent.
#[derive(Debug)]
pub(crate) enum ControlOutcome {
    Sent,
    NotSent(String),
}

#[derive(Debug)]
pub(crate) enum WorkerControl {
    /// A cancel with the cause of the stop that requested it; `None` only
    /// for callers that cannot name one.
    Cancel {
        cause: Option<crate::stop_gate::StopCause>,
    },
    Answer {
        request_id: String,
        answer: WorkerAnswer,
    },
    Steer(String),
    FollowUp(String),
    FrontendGone,
}

struct ActiveWorker {
    address: WorkerAddress,
    sender: mpsc::Sender<WorkerControl>,
    accepting: bool,
    control_count: usize,
    control_bytes: usize,
    native_queues: bool,
}

/// Active workers by task id. Several run at once when the main agent
/// dispatches them in one response.
#[derive(Default)]
struct State {
    active: BTreeMap<String, ActiveWorker>,
    frontends: usize,
}

/// The synchronous tool owns execution; the UI only owns a control sender.
#[derive(Clone, Default)]
pub(crate) struct WorkerRuntime(Arc<Mutex<State>>);

impl WorkerRuntime {
    /// Test support: whether the task's control lease already stopped
    /// accepting controls — the observable point at which the invocation
    /// has taken its prompt's response into finalization.
    #[cfg(test)]
    #[allow(dead_code)] // exercised by the external acceptance probes
    pub(crate) fn fixture_has_closed_controls(&self, id: &str) -> bool {
        self.0
            .lock()
            .unwrap()
            .active
            .get(id)
            .is_some_and(|worker| !worker.accepting)
    }

    pub(crate) fn register(&self, task_id: &str) -> Result<WorkerLease, String> {
        self.register_with_queues(task_id, true)
    }

    pub(crate) fn register_generic(&self, task_id: &str) -> Result<WorkerLease, String> {
        self.register_with_queues(task_id, false)
    }

    fn register_with_queues(
        &self,
        task_id: &str,
        native_queues: bool,
    ) -> Result<WorkerLease, String> {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.active.contains_key(task_id) {
            return Err(format!(
                "worker {task_id} is still active; if it has already stopped, ask the user to run /worker recover {task_id}"
            ));
        }
        let address = WorkerAddress {
            task_id: task_id.into(),
            generation: Uuid::new_v4(),
        };
        let (sender, receiver) = mpsc::channel(32);
        state.active.insert(
            task_id.to_owned(),
            ActiveWorker {
                address: address.clone(),
                sender,
                accepting: true,
                control_count: 0,
                control_bytes: 0,
                native_queues,
            },
        );
        Ok(WorkerLease {
            runtime: self.clone(),
            address,
            receiver,
            finalized: false,
        })
    }

    /// Addresses of all active workers, ordered by task id.
    pub(crate) fn active(&self) -> Vec<WorkerAddress> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .values()
            .map(|active| active.address.clone())
            .collect()
    }

    pub(crate) fn clear_recovered(&self, task_id: &str) -> Result<(), String> {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(active) = state.active.get(task_id) {
            if !active.sender.is_closed() {
                return Err("worker execution is still active".into());
            }
            state.active.remove(task_id);
        }
        Ok(())
    }

    pub(crate) fn send(
        &self,
        address: &WorkerAddress,
        control: WorkerControl,
    ) -> Result<(), String> {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let active = state
            .active
            .get_mut(&address.task_id)
            .ok_or("worker is no longer active")?;
        if !active.accepting {
            return Err("worker is finalizing; controls are closed".into());
        }
        if active.address != *address {
            return Err("worker generation changed; refresh before sending control".into());
        }
        if !active.native_queues
            && matches!(
                control,
                WorkerControl::Steer(_) | WorkerControl::FollowUp(_)
            )
        {
            return Err(
                "This backend has not advertised reliable steering/follow-up queues".into(),
            );
        }
        let text_length = match &control {
            WorkerControl::Steer(text) | WorkerControl::FollowUp(text) => text.len(),
            WorkerControl::Answer {
                answer: WorkerAnswer::Text { value },
                ..
            } => value.len(),
            _ => 0,
        };
        if text_length > 1024 * 1024 {
            return Err("worker control text exceeds 1 MiB".into());
        }
        let journalled = matches!(
            &control,
            WorkerControl::Steer(_) | WorkerControl::FollowUp(_)
        );
        if journalled
            && (active.control_count >= 128 || active.control_bytes + text_length > 1024 * 1024)
        {
            return Err("native control history limit reached; this input was not sent".into());
        }
        active
            .sender
            .try_send(control)
            .map_err(|error| format!("worker control unavailable: {error}"))?;
        if journalled {
            active.control_count += 1;
            active.control_bytes += text_length;
        }
        Ok(())
    }

    pub(crate) fn has_frontend(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .frontends
            > 0
    }

    pub(crate) fn attach_frontend(&self) -> FrontendGuard {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .frontends += 1;
        FrontendGuard(self.clone())
    }
}

#[must_use = "retain until processes and task records have been finalized"]
pub(crate) struct WorkerLease {
    runtime: WorkerRuntime,
    pub(crate) address: WorkerAddress,
    pub(crate) receiver: mpsc::Receiver<WorkerControl>,
    finalized: bool,
}

impl WorkerLease {
    pub(crate) fn close_controls(&self) {
        let mut state = self
            .runtime
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(active) = state.active.get_mut(&self.address.task_id)
            && active.address == self.address
        {
            active.accepting = false;
        }
    }
    pub(crate) fn finish(mut self) {
        self.finalized = true;
    }
}

impl Drop for WorkerLease {
    fn drop(&mut self) {
        let mut state = self
            .runtime
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.finalized
            && state
                .active
                .get(&self.address.task_id)
                .is_some_and(|active| active.address == self.address)
        {
            state.active.remove(&self.address.task_id);
        }
    }
}

pub(crate) struct FrontendGuard(WorkerRuntime);

impl Drop for FrontendGuard {
    fn drop(&mut self) {
        let mut state = self
            .0
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.frontends = state.frontends.saturating_sub(1);
        if state.frontends == 0 {
            // Each task also checks has_frontend before opening or continuing a dialog.
            for active in state.active.values() {
                let _ = active.sender.try_send(WorkerControl::FrontendGone);
            }
        }
    }
}
