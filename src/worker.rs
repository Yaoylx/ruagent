//! Types shared by every worker backend: the request and result of one task,
//! the worker events the host and clients consume, and the event channel.
pub(crate) mod acp;
pub(crate) mod activity;
pub(crate) mod backend;
pub(crate) mod candidate;
pub(crate) mod checkout;
pub(crate) mod lookback;
pub(crate) mod membership;
pub(crate) mod observation;
pub(crate) mod runtime;
pub(crate) mod stop;
pub(crate) mod task;
#[cfg(test)]
pub(crate) mod tests;

use crate::worker::candidate::WorkBaseline;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use uuid::Uuid;

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CheckoutMode {
    CurrentDirectory,
    Worktree,
    /// Occupies no checkout: the worker runs outside the project, in its
    /// own task directory (`tasks/<task_id>.artifacts`). GenericAgent.
    ///
    /// COMPATIBILITY: binaries predating this variant cannot parse
    /// records carrying it — their `records()` fails wholesale on the
    /// unknown enum value, and their browser-lease verification of such
    /// an occupant fails the same way (the browser stays occupied until
    /// the binary is upgraded again or the machine reboots). There is no
    /// forward-compat shim; this boundary is accepted deliberately.
    TaskDirectory,
}

/// The worker backends, one identity shared by the task record's
/// backend state, the capability set and the per-backend log suffixes.
/// This is a domain type, never serialized: the wire and the disk keep
/// their own per-backend shapes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum Backend {
    Claude,
    Codex,
    Antigravity,
    Grok,
    Pi,
    Generic,
}

impl Backend {
    /// The task record key of this backend's state slot — the suffix of
    /// its event log as well.
    pub(crate) fn slot_name(self) -> &'static str {
        match self {
            Self::Pi => "pi",
            Self::Generic => "generic",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
            Self::Grok => "grok",
        }
    }
}

impl From<&crate::config::workers::WorkerProfile> for Backend {
    fn from(profile: &crate::config::workers::WorkerProfile) -> Self {
        use crate::config::workers::WorkerProfile;
        match profile {
            WorkerProfile::ClaudeCode { .. } => Self::Claude,
            WorkerProfile::Codex { .. } => Self::Codex,
            WorkerProfile::Antigravity { .. } => Self::Antigravity,
            WorkerProfile::Grok { .. } => Self::Grok,
            WorkerProfile::Pi { .. } => Self::Pi,
            WorkerProfile::GenericAgent { .. } => Self::Generic,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub(crate) enum WorkerSession {
    New {
        session_id: Uuid,
    },
    Resume {
        source_task_id: String,
        session_id: Uuid,
    },
}

impl WorkerSession {
    pub(crate) fn target_id(&self) -> Uuid {
        match self {
            Self::New { session_id } | Self::Resume { session_id, .. } => *session_id,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WorkStatus {
    Completed,
    Failed,
    NeedsReview,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct WorkRequest {
    #[serde(default)]
    pub(crate) worker_profile: Option<String>,
    #[serde(default)]
    pub(crate) pi_operation: crate::worker::backend::pi::PiOperation,
    pub(crate) task_id: String,
    pub(crate) prompt: String,
    pub(crate) cwd: PathBuf,
    pub(crate) session_cwd: Option<PathBuf>,
    pub(crate) session: WorkerSession,
    pub(crate) checkout_mode: CheckoutMode,
    pub(crate) baseline: Option<WorkBaseline>,
    /// Instructions a Claude Code or Codex session is created with (its system
    /// prompt). Set when the task starts; not part of the task record.
    #[serde(skip)]
    pub(crate) system_prompt: Option<String>,
    /// Hash of the rules section the task message carries. The worker records
    /// it as delivered when it sends that message, not before.
    #[serde(skip)]
    pub(crate) rules_hash: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct WorkResult {
    pub(crate) task_id: String,
    pub(crate) status: WorkStatus,
    pub(crate) summary: String,
    pub(crate) session_id: Uuid,
    pub(crate) usage: Option<WorkerUsage>,
    pub(crate) changed_files: Option<Vec<PathBuf>>,
    pub(crate) tests: Option<Vec<WorkerTest>>,
    pub(crate) remaining_issues: Vec<String>,
    pub(crate) worktree_path: Option<PathBuf>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct WorkerUsage {
    #[serde(rename = "inputTokens")]
    pub(crate) input_tokens: u64,
    #[serde(rename = "outputTokens")]
    pub(crate) output_tokens: u64,
    #[serde(rename = "cachedReadTokens")]
    pub(crate) cache_read_input_tokens: u64,
    #[serde(rename = "cacheCreationTokens")]
    pub(crate) cache_creation_input_tokens: u64,
    #[serde(default, rename = "reasoningTokens")]
    pub(crate) reasoning_tokens: u64,
    #[serde(rename = "totalTokens")]
    pub(crate) total_tokens: u64,
}

#[derive(Debug)]
pub(crate) enum WorkAgentError {
    Configuration(String),
    Launch(String),
    Protocol(String),
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkerTest {
    pub(crate) command: String,
    pub(crate) status: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkerReport {
    pub(crate) status: String,
    pub(crate) summary: String,
    pub(crate) changed_files: Vec<PathBuf>,
    pub(crate) tests: Vec<WorkerTest>,
    pub(crate) remaining_issues: Vec<String>,
}

impl std::fmt::Display for WorkAgentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Configuration(error) | Self::Launch(error) | Self::Protocol(error) => {
                f.write_str(error)
            }
        }
    }
}

impl std::error::Error for WorkAgentError {}

/// A worker row of a session snapshot (`session/attach`): the durable
/// truth a re-attaching client rebuilds its table from — real state,
/// address and activity, not a fabricated `Started`.
#[derive(Debug, Clone)]
pub(crate) struct WorkerSnapshotEntry {
    pub(crate) task_id: String,
    pub(crate) address: Option<crate::worker::runtime::WorkerAddress>,
    pub(crate) phase: crate::worker::activity::WorkerPhase,
    pub(crate) activity: crate::worker::activity::WorkerActivity,
    pub(crate) pending_questions: Vec<crate::worker::runtime::WorkerQuestion>,
}

#[derive(Debug, Clone)]
pub(crate) enum WorkerEvent {
    /// The whole worker table of a resynced session; replaces — never
    /// merges into — what earlier events built.
    Snapshot(Vec<WorkerSnapshotEntry>),
    ControlResult {
        task_id: String,
        text: String,
    },
    ControlReady {
        address: crate::worker::runtime::WorkerAddress,
    },
    InputRequested {
        address: crate::worker::runtime::WorkerAddress,
        question: crate::worker::runtime::WorkerQuestion,
    },
    InputResolved {
        address: crate::worker::runtime::WorkerAddress,
        request_id: String,
    },
    Queued {
        task_id: String,
        delegation_prompt: String,
        resumed_from: Option<String>,
    },
    Prompt {
        task_id: String,
        prompt: String,
    },
    Started {
        task_id: String,
        session_id: String,
    },
    /// Streamed message text.
    ActivityDelta {
        task_id: String,
        text: String,
    },
    /// A streamed thinking chunk; consumers extend the open thinking run.
    ThinkingDelta {
        task_id: String,
        text: String,
    },
    /// A tool call opened or changed; consumers replace the entry of the
    /// same id.
    Tool {
        task_id: String,
        tool: crate::worker::activity::ToolActivity,
    },
    /// A notice line.
    Activity {
        task_id: String,
        text: String,
    },
    Candidate {
        task_id: String,
        candidate: crate::worker::candidate::CandidateState,
    },
    Finished {
        task_id: String,
        result: WorkResult,
        /// Internal-only terminal fact (never on the wire): true only
        /// when the cancel carried into THIS invocation had a manual
        /// cause AND the backend's own native outcome proves the
        /// cancellation ended it. Computed where the WorkResult and the
        /// invocation's persisted record coexist (tool/work_agent.rs).
        manual_cancel_confirmed: bool,
    },
    Failed {
        task_id: String,
        error: String,
    },
}
#[derive(Clone)]
pub(crate) struct WorkerEventSender {
    lifecycle: std::sync::mpsc::Sender<SequencedWorkerEvent>,
    activity: std::sync::mpsc::SyncSender<SequencedWorkerEvent>,
    dropped_activity: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    next_sequence: std::sync::Arc<std::sync::atomic::AtomicU64>,
    send_order: std::sync::Arc<std::sync::Mutex<()>>,
    notify: std::sync::Arc<tokio::sync::Notify>,
}

pub(crate) struct SequencedWorkerEvent {
    pub(crate) sequence: u64,
    pub(crate) event: WorkerEvent,
}

pub(crate) struct WorkerEventReceiver {
    pub(crate) lifecycle: std::sync::mpsc::Receiver<SequencedWorkerEvent>,
    pub(crate) activity: std::sync::mpsc::Receiver<SequencedWorkerEvent>,
    pub(crate) dropped_activity: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    pub(crate) send_order: std::sync::Arc<std::sync::Mutex<()>>,
    notify: std::sync::Arc<tokio::sync::Notify>,
}

impl WorkerEventReceiver {
    /// Signalled after every delivered event. `notified()` stores a permit,
    /// so an event sent before the waiter starts is not missed.
    pub(crate) fn notifier(&self) -> std::sync::Arc<tokio::sync::Notify> {
        std::sync::Arc::clone(&self.notify)
    }

    /// Every queued event of both channels, in send order. Taken under the
    /// senders' ordering lock, so no later event can overtake an earlier one.
    pub(crate) fn drain_sorted(&self) -> Vec<SequencedWorkerEvent> {
        let mut pending = {
            let _order = self
                .send_order
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut pending = Vec::new();
            while let Ok(event) = self.lifecycle.try_recv() {
                pending.push(event);
            }
            while let Ok(event) = self.activity.try_recv() {
                pending.push(event);
            }
            pending
        };
        pending.sort_by_key(|event| event.sequence);
        pending
    }
}

pub(crate) fn worker_event_channel(capacity: usize) -> (WorkerEventSender, WorkerEventReceiver) {
    let (lifecycle_tx, lifecycle) = std::sync::mpsc::channel();
    let (activity_tx, activity) = std::sync::mpsc::sync_channel(capacity.max(1));
    let dropped_activity = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let next_sequence = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let send_order = std::sync::Arc::new(std::sync::Mutex::new(()));
    let notify = std::sync::Arc::new(tokio::sync::Notify::new());
    (
        WorkerEventSender {
            lifecycle: lifecycle_tx,
            activity: activity_tx,
            dropped_activity: std::sync::Arc::clone(&dropped_activity),
            next_sequence,
            send_order: std::sync::Arc::clone(&send_order),
            notify: std::sync::Arc::clone(&notify),
        },
        WorkerEventReceiver {
            lifecycle,
            activity,
            dropped_activity,
            send_order: std::sync::Arc::clone(&send_order),
            notify,
        },
    )
}

impl WorkerEventSender {
    pub(crate) fn send(&self, event: WorkerEvent) -> Result<(), ()> {
        let _order = self
            .send_order
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let event = SequencedWorkerEvent {
            sequence: self
                .next_sequence
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            event,
        };
        let sent = if matches!(
            event.event,
            WorkerEvent::ActivityDelta { .. }
                | WorkerEvent::ThinkingDelta { .. }
                | WorkerEvent::Tool { .. }
                | WorkerEvent::Activity { .. }
        ) {
            match self.activity.try_send(event) {
                Ok(()) => Ok(()),
                Err(std::sync::mpsc::TrySendError::Full(_)) => {
                    self.dropped_activity
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    Err(())
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => Err(()),
            }
        } else {
            self.lifecycle.send(event).map_err(|_| ())
        };
        if sent.is_ok() {
            self.notify.notify_one();
        }
        sent
    }
}
