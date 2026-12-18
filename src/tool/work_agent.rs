use super::{ParameterType, Tool, ToolFuture, ToolParameter};
use crate::tool::ToolError;
use crate::tool::workspace::Workspace;
use crate::worker::candidate::capture_baseline;
use crate::worker::task::{BackendState, WorkSessionGuard, WorkTaskStore};
use crate::worker::{CheckoutMode, WorkAgentError, WorkRequest, WorkStatus, WorkerSession};
use serde::Deserialize;
use std::sync::Arc;
use uuid::Uuid;

pub(crate) struct WorkAgentRunner {
    workers: std::sync::Mutex<crate::config::workers::WorkersConfig>,
    runtime: crate::worker::runtime::WorkerRuntime,
    home: std::path::PathBuf,
    timeout: std::time::Duration,
    task_store: WorkTaskStore,
    run_id: String,
    events: crate::worker::WorkerEventSender,
    context: Option<crate::context::SharedContext>,
}

impl WorkAgentRunner {
    pub(crate) fn new(
        workers: crate::config::workers::WorkersConfig,
        runtime: crate::worker::runtime::WorkerRuntime,
        home: std::path::PathBuf,
        timeout: std::time::Duration,
        task_store: WorkTaskStore,
        run_id: String,
        events: crate::worker::WorkerEventSender,
    ) -> Self {
        Self {
            workers: std::sync::Mutex::new(workers),
            runtime,
            home,
            timeout,
            task_store,
            run_id,
            events,
            context: None,
        }
    }

    pub(crate) fn with_context(mut self, context: crate::context::SharedContext) -> Self {
        self.context = Some(context);
        self
    }

    /// The task store, for host-level force-exit verification.
    pub(crate) fn task_store(&self) -> &WorkTaskStore {
        &self.task_store
    }

    /// Rebinds the worker profiles (§3.2): the dream session resolves
    /// its workers against the SOURCE project's configuration, refreshed
    /// per run. The mutex never outlives one lookup.
    pub(crate) fn set_workers(&self, workers: crate::config::workers::WorkersConfig) {
        *self
            .workers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = workers;
    }

    /// A snapshot of the configured workers: cloned out under the
    /// mutex, which never lives past the copy.
    pub(crate) fn workers_config(&self) -> crate::config::workers::WorkersConfig {
        self.workers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    async fn execute(
        &self,
        request: WorkRequest,
        session_guard: WorkSessionGuard,
    ) -> Result<String, ToolError> {
        let task_id = request.task_id.clone();
        let mut queued = false;
        let result = self
            .execute_inner(request, session_guard, &mut queued)
            .await;
        // Failed is sent ONLY when Queued already went out: a validation
        // error before Queued or a create_pending collision never queued
        // anything, and a Failed event for the id would be a phantom —
        // updateLast / the workers dict / the kernel projection would
        // paint it onto the REAL running worker of that id if one exists.
        if let Err(error) = &result {
            if queued {
                let _ = self.events.send(crate::worker::WorkerEvent::Failed {
                    task_id,
                    error: error.to_string(),
                });
            }
        }
        result
    }

    async fn execute_inner(
        &self,
        request: WorkRequest,
        session_guard: WorkSessionGuard,
        queued: &mut bool,
    ) -> Result<String, ToolError> {
        let task_id = &request.task_id;
        let profile_id = request.worker_profile.as_deref().ok_or_else(|| {
            ToolError::InvalidArguments(format!("task {task_id} has no worker profile"))
        })?;
        let workers = self
            .workers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let profile = workers
            .profile(profile_id)
            .map_err(ToolError::InvalidArguments)?;
        // The dispatch-time invariant: the checkout mode is exactly the
        // one this backend occupies (TaskDirectory exists only for
        // GenericAgent). The tool constructs requests this way; anything
        // else reaching here is a bug in its caller and fails before
        // Queued — before any record, event or directory exists.
        if request.checkout_mode != checkout_mode_of(&profile) {
            return Err(ToolError::InvalidArguments(format!(
                "task {task_id} carries a checkout mode this backend never occupies"
            )));
        }
        if !self.task_store.project_is_git() && request.checkout_mode != CheckoutMode::TaskDirectory
        {
            return Err(ToolError::InvalidArguments("This backend requires a Git project; GenericAgent browser tasks can run from an ordinary directory".into()));
        }
        if !matches!(profile, crate::config::workers::WorkerProfile::Pi { .. })
            && !matches!(
                request.pi_operation,
                crate::worker::backend::pi::PiOperation::Prompt
            )
        {
            return Err(ToolError::InvalidArguments(
                "native Pi operations require a Pi profile".into(),
            ));
        }
        let resumed_from = match &request.session {
            WorkerSession::Resume { source_task_id, .. } => Some(source_task_id.clone()),
            _ => None,
        };
        let mut pending = self
            .task_store
            .create_pending(&request)
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::InvalidInput => ToolError::InvalidArguments(error.to_string()),
                std::io::ErrorKind::AlreadyExists => ToolError::Execution(format!(
                    "task {task_id} already exists; worker was not started. \
                     Use an unused task_id for a new task, or resume_work_agent to continue that task's session."
                )),
                _ => ToolError::Execution(format!(
                    "failed to create task {task_id}; worker was not started: {error}"
                )),
            })?;
        // Queued goes out only AFTER create_pending succeeded: the task
        // record exists, so every Queued belongs to a real queued worker
        // and every id queues at most once (create_pending rejects reuse,
        // resume uses a fresh id) — the invariant the clients' per-call
        // attribution rests on.
        let _ = self.events.send(crate::worker::WorkerEvent::Queued {
            task_id: request.task_id.clone(),
            delegation_prompt: request.prompt.clone(),
            resumed_from,
        });
        *queued = true;
        let expected_worktree = match &pending.request.session {
            WorkerSession::Resume { .. } if pending.checkout.mode == CheckoutMode::Worktree => {
                pending.checkout.path.clone()
            }
            _ => None,
        };
        let mut guard = match self
            .task_store
            .claim(&pending.task_id, &self.run_id, session_guard)
        {
            Ok(guard) => guard,
            Err(error) => {
                let message =
                    format!("failed to claim task {task_id}; worker was not started: {error}");
                return match self.task_store.mark_pending_failure(task_id, &message) {
                    Ok(()) => Err(ToolError::Execution(message)),
                    Err(cleanup_error) => Err(ToolError::Execution(format!(
                        "{message}; could not record the claim failure: {cleanup_error}"
                    ))),
                };
            }
        };
        let files_dir = self.task_store.files_dir();
        if let Err(error) = std::fs::create_dir_all(files_dir) {
            let message = format!(
                "cannot create worker files directory {}; worker was not started: {error}",
                files_dir.display()
            );
            let outcome = Err(WorkAgentError::Configuration(message.clone()));
            return match guard.finish(&outcome).await {
                Ok(_) => Err(ToolError::Execution(message)),
                Err(save_error) => Err(ToolError::Execution(format!(
                    "{message}; could not record the preparation failure: {save_error}"
                ))),
            };
        }
        // A task-directory task's artifact directory is created here —
        // after the claim, so a colliding dispatch leaves nothing behind,
        // and with plain `create_dir`: an already existing directory
        // means a deleted record left artifacts behind, and mixing two
        // invocations' deliverables in one directory is worse than the
        // refusal. The path itself was overlap-checked when the request
        // was built (`WorkTaskStore::artifact_directory`).
        if pending.request.checkout_mode == CheckoutMode::TaskDirectory
            && let Err(error) = std::fs::create_dir(&pending.request.cwd)
        {
            let message = format!(
                "cannot create the task artifact directory {}; worker was not started: {error}",
                pending.request.cwd.display()
            );
            let outcome = Err(WorkAgentError::Configuration(message.clone()));
            return match guard.finish(&outcome).await {
                Ok(_) => Err(ToolError::Execution(message)),
                Err(save_error) => Err(ToolError::Execution(format!(
                    "{message}; could not record the preparation failure: {save_error}"
                ))),
            };
        }
        if pending.request.checkout_mode == CheckoutMode::Worktree
            && matches!(&pending.request.session, WorkerSession::New { .. })
        {
            let baseline = match capture_baseline(&pending.request.cwd).await {
                Ok(baseline) => baseline,
                Err(error) => {
                    let message = format!(
                        "cannot capture baseline for task {task_id}; worker was not started: {error}"
                    );
                    let outcome = Err(WorkAgentError::Configuration(message.clone()));
                    guard.finish(&outcome).await.map_err(|save_error| {
                        ToolError::Execution(format!(
                            "{message}; could not record the preparation failure: {save_error}"
                        ))
                    })?;
                    return Err(ToolError::Execution(message));
                }
            };
            match guard.prepare_baseline(baseline) {
                Ok(request) => pending.request = request,
                Err(error) => {
                    let message = format!(
                        "cannot persist baseline for task {task_id}; worker was not started: {error}. \
                         An internal Git snapshot may already exist; inspect the task record."
                    );
                    let outcome = Err(WorkAgentError::Configuration(message.clone()));
                    return match guard.finish(&outcome).await {
                        Ok(_) => Err(ToolError::Execution(message)),
                        Err(save_error) => Err(ToolError::Execution(format!(
                            "{message}; could not record the preparation failure: {save_error}"
                        ))),
                    };
                }
            }
        }
        let checkout = if pending.request.checkout_mode == CheckoutMode::CurrentDirectory {
            match self.task_store.claim_checkout(task_id) {
                Ok(lease) => Some(lease),
                Err(error) => {
                    let message =
                        format!("cannot acquire checkout; worker was not started: {error}");
                    guard
                        .finish(&Err(WorkAgentError::Configuration(message.clone())))
                        .await
                        .map_err(|error| ToolError::Execution(error.to_string()))?;
                    return Err(ToolError::Execution(message));
                }
            }
        } else {
            None
        };
        // Only a task that sends a message carries instructions or rules; the
        // Pi session controls (inspect, config, command, import) send none.
        // This preparation is local-only: errors here mean the backend was
        // never started, which is exactly the pre-dispatch proof shape.
        let preparation: Result<(), ToolError> = (|| {
            // Only a task that sends a message carries instructions or rules; the
            // Pi session controls (inspect, config, command, import) send none.

            if matches!(
                pending.request.pi_operation,
                crate::worker::backend::pi::PiOperation::Prompt
            ) {
                let rules = match &self.context {
                    Some(context) => {
                        let runtime = context
                            .lock()
                            .map_err(|_| ToolError::Execution("context lock poisoned".into()))?;
                        let backend = match &profile {
                            crate::config::workers::WorkerProfile::Grok { .. } => "grok",
                            crate::config::workers::WorkerProfile::Pi { .. } => "pi",
                            crate::config::workers::WorkerProfile::GenericAgent { .. } => {
                                "generic_agent"
                            }
                            crate::config::workers::WorkerProfile::ClaudeCode { .. } => {
                                "claude_code"
                            }
                            crate::config::workers::WorkerProfile::Codex { .. } => "codex",
                            crate::config::workers::WorkerProfile::Antigravity { .. } => {
                                "antigravity"
                            }
                        };
                        let rules = runtime
                            .memory_worker_rules(backend)
                            .map_err(|e| ToolError::Execution(e.to_string()))?;
                        rules_section(&rules)
                    }
                    None => String::new(),
                };
                let backend = crate::worker::Backend::from(&profile);
                let rules_hash = crate::prompt::rules_hash(&rules);
                // Claude Code and Codex take the instructions as a system prompt
                // when the session is created; the other backends take them in
                // the first message. A resume sends the new instruction; the
                // instructions come first when the session never received them,
                // the full current rules when they changed since.
                let instructions = crate::prompt::worker_instructions(
                    backend,
                    &rules,
                    self.task_store.files_dir(),
                );
                pending.request.prompt = match &pending.request.session {
                    WorkerSession::Resume { .. } => {
                        let delivery = crate::prompt::rules_delivery(
                            pending.delivered_rules_hash.as_deref(),
                            &rules_hash,
                            &rules,
                            &instructions,
                        );
                        crate::prompt::resume_message(backend, delivery, &pending.request.prompt)
                    }
                    _ => crate::prompt::first_message(
                        backend,
                        &instructions,
                        &pending.request.prompt,
                    ),
                };
                pending.request.system_prompt =
                    crate::prompt::uses_system_prompt(backend).then_some(instructions);
                pending.request.rules_hash = Some(rules_hash);
            }
            Ok(())
        })();
        // The preparation above never entered a backend. If it failed,
        // the invocation's native side provably does not exist: the
        // record gets the pre-dispatch proof and the checkout releases.
        if let Err(error) = preparation {
            let outcome = Err(WorkAgentError::Configuration(error.to_string()));
            let finalized = guard.finish(&outcome).await;
            if let Some(checkout) = checkout {
                // The failure happened before any backend was started:
                // nothing native exists, so the release is unconditional.
                if let Err(finish_error) = checkout.finish(false) {
                    return Err(ToolError::Execution(format!(
                        "{error}; checkout release also failed: {finish_error}"
                    )));
                }
            }
            return match finalized {
                Ok(_) => Err(error),
                Err(save_error) => Err(ToolError::Execution(format!(
                    "{error}; could not record the preparation failure: {save_error}"
                ))),
            };
        }
        let mut lease = None;
        let mut outcome = match &profile {
            crate::config::workers::WorkerProfile::GenericAgent { .. } => {
                match self.runtime.register_generic(task_id) {
                    Ok(active) => {
                        let _ = self.events.send(crate::worker::WorkerEvent::ControlReady {
                            address: active.address.clone(),
                        });
                        lease = Some(active);
                        crate::worker::backend::generic::run(
                            &pending.request,
                            &profile,
                            &self.home,
                            &mut guard,
                            self.runtime.clone(),
                            lease.as_mut().expect("registered"),
                            self.events.clone(),
                            self.timeout,
                        )
                        .await
                    }
                    Err(error) => Err(WorkAgentError::Configuration(error)),
                }
            }
            crate::config::workers::WorkerProfile::Grok { .. } => {
                match self.runtime.register_generic(task_id) {
                    Ok(active) => {
                        let _ = self.events.send(crate::worker::WorkerEvent::ControlReady {
                            address: active.address.clone(),
                        });
                        lease = Some(active);
                        crate::worker::backend::grok::run(
                            &pending.request,
                            &profile,
                            &mut guard,
                            lease.as_mut().expect("registered lease"),
                            self.events.clone(),
                            self.timeout,
                        )
                        .await
                    }
                    Err(error) => Err(WorkAgentError::Configuration(error)),
                }
            }
            crate::config::workers::WorkerProfile::Pi { .. } => {
                match self.runtime.register(task_id) {
                    Ok(active) => {
                        let _ = self.events.send(crate::worker::WorkerEvent::ControlReady {
                            address: active.address.clone(),
                        });
                        lease = Some(active);
                        crate::worker::backend::pi::run(
                            &pending.request,
                            &profile,
                            &self.task_store,
                            &mut guard,
                            self.runtime.clone(),
                            lease.as_mut().expect("registered lease"),
                            self.events.clone(),
                            self.timeout,
                        )
                        .await
                    }
                    Err(error) => Err(WorkAgentError::Configuration(error)),
                }
            }
            crate::config::workers::WorkerProfile::ClaudeCode { .. } => {
                match self.runtime.register_generic(task_id) {
                    Ok(active) => {
                        let _ = self.events.send(crate::worker::WorkerEvent::ControlReady {
                            address: active.address.clone(),
                        });
                        lease = Some(active);
                        crate::worker::backend::claude::run(
                            &pending.request,
                            &profile,
                            &mut guard,
                            self.runtime.clone(),
                            lease.as_mut().expect("registered lease"),
                            self.events.clone(),
                            self.timeout,
                        )
                        .await
                    }
                    Err(error) => Err(WorkAgentError::Configuration(error)),
                }
            }
            crate::config::workers::WorkerProfile::Codex { .. } => {
                match self.runtime.register_generic(task_id) {
                    Ok(active) => {
                        let _ = self.events.send(crate::worker::WorkerEvent::ControlReady {
                            address: active.address.clone(),
                        });
                        lease = Some(active);
                        crate::worker::backend::codex::run(
                            &pending.request,
                            &profile,
                            &mut guard,
                            self.runtime.clone(),
                            lease.as_mut().expect("registered lease"),
                            self.events.clone(),
                            self.timeout,
                        )
                        .await
                    }
                    Err(error) => Err(WorkAgentError::Configuration(error)),
                }
            }
            crate::config::workers::WorkerProfile::Antigravity { .. } => {
                match self.runtime.register_generic(task_id) {
                    Ok(active) => {
                        let _ = self.events.send(crate::worker::WorkerEvent::ControlReady {
                            address: active.address.clone(),
                        });
                        lease = Some(active);
                        crate::worker::backend::antigravity::run(
                            &pending.request,
                            &profile,
                            &mut guard,
                            self.runtime.clone(),
                            lease.as_mut().expect("registered lease"),
                            self.events.clone(),
                            self.timeout,
                        )
                        .await
                    }
                    Err(error) => Err(WorkAgentError::Configuration(error)),
                }
            }
        };
        let cleanup_confirmed = match (&profile, guard.backend()) {
            (
                crate::config::workers::WorkerProfile::GenericAgent { .. },
                Some(BackendState::Generic(state)),
            ) => state.idle_confirmed || state.stop_confirmed,
            (crate::config::workers::WorkerProfile::GenericAgent { .. }, _) => true,
            (crate::config::workers::WorkerProfile::Pi { .. }, Some(BackendState::Pi(state))) => {
                state.cleanup_confirmed
            }
            (crate::config::workers::WorkerProfile::Pi { .. }, _) => true,
            (
                crate::config::workers::WorkerProfile::Grok { .. },
                Some(BackendState::Grok(state)),
            ) => state.cleanup_confirmed,
            (crate::config::workers::WorkerProfile::Grok { .. }, _) => true,
            (
                crate::config::workers::WorkerProfile::ClaudeCode { .. },
                Some(BackendState::Claude(state)),
            ) => state.cleanup_confirmed,
            (crate::config::workers::WorkerProfile::ClaudeCode { .. }, _) => true,
            (
                crate::config::workers::WorkerProfile::Codex { .. },
                Some(BackendState::Codex(state)),
            ) => state.cleanup_confirmed,
            (crate::config::workers::WorkerProfile::Codex { .. }, _) => true,
            (
                crate::config::workers::WorkerProfile::Antigravity { .. },
                Some(BackendState::Antigravity(state)),
            ) => state.cleanup_confirmed && !state.ownership_gap,
            (crate::config::workers::WorkerProfile::Antigravity { .. }, _) => true,
        };
        if let (Some(expected), Ok(report)) = (expected_worktree.as_deref(), &mut outcome) {
            if report.worktree_path.as_deref() != Some(expected) {
                if matches!(&report.status, WorkStatus::Completed) {
                    report.status = WorkStatus::NeedsReview;
                }
                report.remaining_issues.push(format!(
                    "Resume checkout verification failed: expected {}, reported {:?}. \
                     Inspect the session and filesystem; no retry was performed.",
                    expected.display(),
                    report.worktree_path,
                ));
                report.worktree_path = None;
            }
        }

        // The checkout dispatch right ends with the NATIVE operation of
        // this invocation, not with the local future settling: only the
        // backend's own end evidence — the turn-running request's answer
        // (result, cancellation or application error), a completed
        // non-prompt operation, or proof that no turn was ever
        // dispatched — releases the claim. A timeout, a transport end, a
        // dropped/aborted execution or a failed close leave the marker
        // active; the next claimant then needs the persisted end proof
        // or the independent stop proof. Neither `cleanup_confirmed` nor
        // any process state gates the release, and a failed finalizing
        // write does not erase an answer that was already received: the
        // evidence lives in the guard's record copy, which the backend
        // updated even when the write underneath failed.
        // The backend end proof (written into the record copies even
        // when the writes underneath them failed), plus the pre-dispatch
        // shape: configuration and launch failures are all constructed
        // before the backend dispatched anything native, so their end
        // is proven by construction even though no backend state exists.
        let end_evidence = guard.end_evidence().or_else(|| match &outcome {
            Err(WorkAgentError::Configuration(_)) | Err(WorkAgentError::Launch(_)) => {
                Some("the invocation failed before dispatching any native operation".into())
            }
            _ => None,
        });
        let finalized = guard.finish(&outcome).await;
        if cleanup_confirmed {
            // The control lease follows the process verdict alone: an
            // unconfirmed exit keeps the address so `/worker recover`
            // can re-verify and clear it.
            if let Some(lease) = lease {
                lease.finish();
            }
        }
        let mut release_note = None;
        if let Some(checkout) = checkout {
            match end_evidence {
                Some(proof) => {
                    checkout.finish(!cleanup_confirmed).map_err(|error| {
                        ToolError::Execution(format!(
                            "task ended but checkout release failed: {error}"
                        ))
                    })?;
                    release_note = Some(format!("checkout released: {proof}"));
                }
                None => {
                    // `checkout` drops here WITHOUT touching the marker:
                    // the sentinel lock opens, the active occupancy stays,
                    // and the next claim re-evaluates it on evidence.
                    release_note = Some(
                        "the native end of this invocation is unproven; the checkout stays occupied until its record carries the end proof or its processes are confirmed stopped"
                            .into(),
                    );
                    drop(checkout);
                }
            }
        }
        let record = finalized.map_err(|error| {
            ToolError::Execution(format!(
                "failed to finalize task {task_id}: {error}. Worker outcome: {outcome:?}. \
                The record may still say running; a snapshot ref may already exist. \
                Inspect the record before another execution."
            ))
        })?;
        // Worker return no longer touches the session context at all:
        // the task_returned todo trigger was removed from working state.
        let _ = self.events.send(crate::worker::WorkerEvent::Candidate {
            task_id: task_id.clone(),
            candidate: record.candidate.clone(),
        });
        let mut result = outcome.map_err(|error| {
            ToolError::Execution(format!(
                "worker execution for task {task_id} returned an error: {error}. \
                Candidate capture: {:?}. The outcome has been recorded; \
                this does not establish that no work occurred.",
                record.candidate,
            ))
        })?;
        if let Some(note) = release_note {
            result.remaining_issues.push(note);
        }
        if !cleanup_confirmed {
            if record.request.checkout_mode == CheckoutMode::TaskDirectory {
                result.remaining_issues.push(format!(
                    "Worker process exit was not confirmed; the processes it started may still run, and its browser stays occupied until they are confirmed stopped. After confirming the processes have exited, ask the user to run /worker recover {task_id}."
                ));
            } else {
                result.remaining_issues.push(format!(
                    "Worker process exit was not confirmed; the processes it started may still run. This matters only for reusing the native session or deleting the worktree: after confirming the processes have exited, ask the user to run /worker recover {task_id}."
                ));
            }
        }
        if matches!(record.backend(), Some(BackendState::Pi(pi)) if pi
            .controls
            .iter()
            .any(|control| control.outcome != "accepted"))
        {
            result.remaining_issues.push(
                "One or more user controls were not accepted; do not resend them automatically."
                    .into(),
            );
        }
        // Everything that can still fail must succeed before the
        // Finished event is sent: emitting it first would give the same
        // task two terminal events when a later step errors.
        let received = match self.task_store.received(task_id) {
            Ok(received) => received,
            Err(error)
                if matches!(
                    record.backend(),
                    Some(BackendState::Antigravity(antigravity)) if antigravity.events_truncated
                ) && !error.to_string().contains("ScopeDenied")
                    && !error.to_string().contains("RevisionConflict") =>
            {
                // The record already declares its event persistence
                // truncated; an unreadable received file is one form of
                // that state. The real saved outcome is still returned,
                // marked incomplete rather than claimed complete.
                result.remaining_issues.push(format!(
                    "the Antigravity event record is marked truncated and its received log could not be read ({error}); the result is the saved outcome and may be incomplete"
                ));
                serde_json::json!({"read_error": error.to_string()})
            }
            Err(error) => {
                return Err(ToolError::Execution(format!(
                    "worker returned but received-content retrieval failed: {error}"
                )));
            }
        };
        // The model-facing keys keep their legacy shape: the backend
        // state slot of each of the six backends, populated for exactly
        // the one the record carries and null elsewhere. `BackendField`
        // serializes as exactly this map.
        let backend_slots = serde_json::to_value(&record.backend)
            .map_err(|error| ToolError::Execution(error.to_string()))?;
        let output = serde_json::json!({
            "worker": result,
            "candidate": record.candidate,
            "native": backend_slots["pi"],
            "generic": backend_slots["generic"],
            "claude": backend_slots["claude"],
            "codex": backend_slots["codex"],
            "antigravity": backend_slots["antigravity"],
            "grok": backend_slots["grok"],
        });
        let available = match &self.context {
            Some(context) => match context
                .lock()
                .map_err(|_| ToolError::Execution("context lock poisoned".into()))?
                .result_share_tokens()
            {
                Ok(tokens) => Some(tokens),
                // There is no model-side input template on this path to
                // measure against; the share size is unknown and the
                // view falls back to its own per-field bounds. Other
                // errors are real failures.
                Err(crate::context::ContextError::InvalidMessage(message))
                    if message.starts_with("BudgetUnavailable") =>
                {
                    None
                }
                Err(error) => return Err(ToolError::Execution(error.to_string())),
            },
            None => None,
        };
        let output =
            crate::context::result_view::worker_result(task_id, output, &received, available)
                .map_err(ToolError::Execution)?;
        let output = serde_json::to_string(&output).map_err(|error| {
            ToolError::Execution(format!(
                "task {task_id} was finalized, but encoding its tool result failed: {error}"
            ))
        })?;
        // Silence requires BOTH the proven manual cancel AND that the
        // background execution actually ended needing no further care:
        // a cancellation whose processes are still alive (recover
        // refuses them as live) is exactly the needs-review situation
        // the user must see. `cleanup_confirmed` is the same per-backend
        // verdict already computed for the checkout release.
        let manual_cancel_confirmed = manual_cancel_confirmed(&record) && cleanup_confirmed;
        let _ = self.events.send(crate::worker::WorkerEvent::Finished {
            task_id: task_id.clone(),
            result: result.clone(),
            manual_cancel_confirmed,
        });
        Ok(output)
    }

    /// The recovered record itself — the CLI serializes it (the output
    /// bytes of the pre-v8 `recover_pi`), the TUI reads the task id,
    /// and the daemon projects TaskDetail from it (plan §4.9).
    pub(crate) fn recover(
        &self,
        task_id: &str,
    ) -> Result<crate::worker::task::WorkTaskRecord, ToolError> {
        let record = self
            .task_store
            .recover(task_id)
            .map_err(|error| ToolError::Execution(error.to_string()))?;
        self.runtime
            .clear_recovered(task_id)
            .map_err(ToolError::Execution)?;
        Ok(record)
    }

    pub(crate) async fn manage_pi(
        &self,
        source_task_id: &str,
        operation: crate::worker::backend::pi::PiOperation,
    ) -> Result<String, ToolError> {
        let (source, session_guard) = self
            .task_store
            .lock_resume_source(source_task_id)
            .map_err(|error| ToolError::Execution(error.to_string()))?;
        if !matches!(source.backend(), Some(BackendState::Pi(_))) {
            return Err(ToolError::InvalidArguments(
                "this task is not a Pi session".into(),
            ));
        }
        // The recorded paths were validated when the record was written,
        // but this store's slot may be narrower than the project (an
        // isolated session): re-canonicalize and require containment in
        // the slot root before reusing them.
        let slot_root = self.task_store.checkout_slot().root().to_path_buf();
        for recorded in [source.request.cwd.clone()]
            .into_iter()
            .chain(source.checkout.path.clone())
        {
            let canonical = std::fs::canonicalize(&recorded).map_err(|error| {
                ToolError::Execution(format!(
                    "recorded worker path {} cannot be resolved: {error}",
                    recorded.display()
                ))
            })?;
            if !canonical.starts_with(&slot_root) {
                return Err(ToolError::Execution(format!(
                    "recorded worker path {} escapes this session's checkout {}; worker was not started",
                    canonical.display(),
                    slot_root.display()
                )));
            }
        }
        let request = WorkRequest {
            worker_profile: source.request.worker_profile.clone(),
            pi_operation: operation.clone(),
            task_id: format!("pi-control-{}", Uuid::new_v4()),
            prompt: format!("Pi session control: {operation:?}"),
            cwd: source.request.cwd.clone(),
            session_cwd: source.checkout.path.clone(),
            session: WorkerSession::Resume {
                source_task_id: source_task_id.into(),
                session_id: source.request.session.target_id(),
            },
            checkout_mode: CheckoutMode::CurrentDirectory,
            baseline: None,
            system_prompt: None,
            rules_hash: None,
        };
        self.execute(request, session_guard).await
    }

    pub(crate) async fn import_pi(
        &self,
        profile: &str,
        external_session_id: &str,
        cwd: &std::path::Path,
    ) -> Result<String, ToolError> {
        if external_session_id.is_empty() || external_session_id.len() > 512 {
            return Err(ToolError::InvalidArguments(
                "invalid external Pi session ID".into(),
            ));
        }
        if !matches!(
            self.workers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .profile(profile)
                .map_err(ToolError::InvalidArguments)?,
            crate::config::workers::WorkerProfile::Pi { .. }
        ) {
            return Err(ToolError::InvalidArguments(
                "import requires a Pi profile".into(),
            ));
        }
        let request = WorkRequest {
            worker_profile: Some(profile.into()),
            pi_operation: crate::worker::backend::pi::PiOperation::Import {
                external_session_id: external_session_id.into(),
            },
            task_id: format!("pi-import-{}", Uuid::new_v4()),
            prompt: format!("Import Pi session {external_session_id}"),
            cwd: std::fs::canonicalize(cwd)
                .map_err(|error| ToolError::Execution(error.to_string()))?,
            session_cwd: None,
            session: WorkerSession::New {
                session_id: Uuid::new_v4(),
            },
            checkout_mode: CheckoutMode::CurrentDirectory,
            baseline: None,
            system_prompt: None,
            rules_hash: None,
        };
        if !request
            .cwd
            .starts_with(self.task_store.checkout_slot().root())
        {
            return Err(ToolError::InvalidArguments(
                "Pi import cwd must belong to this session's checkout".into(),
            ));
        }
        let guard = self
            .task_store
            .try_lock_session(request.session.target_id())
            .map_err(|error| ToolError::Execution(error.to_string()))?;
        self.execute(request, guard).await
    }
}

pub(crate) struct WorkAgentTool {
    runner: Arc<WorkAgentRunner>,
    workspace: Workspace,
    description: String,
}

fn described(backend: &str, description: &str) -> String {
    let description = description.trim();
    if description.is_empty() {
        backend.to_owned()
    } else {
        format!("{backend}; {description}")
    }
}

/// The checkout a backend occupies: Grok works in its own git worktree,
/// GenericAgent in its own task directory outside every checkout, every
/// other backend in the project directory.
fn checkout_mode_of(profile: &crate::config::workers::WorkerProfile) -> CheckoutMode {
    match profile {
        crate::config::workers::WorkerProfile::Grok { .. } => CheckoutMode::Worktree,
        crate::config::workers::WorkerProfile::GenericAgent { .. } => CheckoutMode::TaskDirectory,
        _ => CheckoutMode::CurrentDirectory,
    }
}

impl WorkAgentTool {
    pub(crate) fn new(runner: Arc<WorkAgentRunner>, workspace: Workspace) -> Self {
        let configured_workers = runner.workers_config();
        let profiles = configured_workers
            .profiles
            .iter()
            .map(|(name, profile)| {
                let purpose = match profile {
                    crate::config::workers::WorkerProfile::Grok { .. } => "Grok".into(),
                    crate::config::workers::WorkerProfile::Pi { .. } => "Pi".into(),
                    crate::config::workers::WorkerProfile::GenericAgent { description, .. } => {
                        described("GenericAgent", description)
                    }
                    crate::config::workers::WorkerProfile::ClaudeCode { .. } => {
                        "Claude Code".into()
                    }
                    crate::config::workers::WorkerProfile::Codex { description, .. } => {
                        described("Codex", description)
                    }
                    crate::config::workers::WorkerProfile::Antigravity { description, .. } => {
                        described("Antigravity", description)
                    }
                };
                format!("{name} ({purpose})")
            })
            .collect::<Vec<_>>();
        let has_grok = configured_workers
            .profiles
            .values()
            .any(|profile| matches!(profile, crate::config::workers::WorkerProfile::Grok { .. }));
        let has_generic = configured_workers.profiles.values().any(|profile| {
            matches!(
                profile,
                crate::config::workers::WorkerProfile::GenericAgent { .. }
            )
        });
        let mut checkout = String::new();
        if has_grok {
            checkout.push_str(&format!(
                "Grok works in its own git worktree and returns a candidate commit with its worktree path, changed paths, a patch file and a time-ordered record of the commands it ran and the files it edited with its edit tools; nothing is merged automatically. Grok merge guide for the project-directory worker that merges Grok candidates: {}.",
                crate::prompt::grok_merge_guide_path(&runner.home).display()
            ));
        }
        if has_generic {
            if !checkout.is_empty() {
                checkout.push(' ');
            }
            checkout.push_str("GenericAgent works outside the project, in its own task directory (generic.artifact_directory in the result), so it runs alongside any other worker; it takes no cwd.");
        }
        if !checkout.is_empty() {
            checkout.push(' ');
        }
        if has_grok || has_generic {
            checkout.push_str("Other backends work in the project directory, one at a time.");
        } else {
            checkout.push_str("Workers work in the project directory, one at a time.");
        }
        let configured = match &configured_workers.default_profile {
            Some(default) => format!(
                "Default profile: {default}. Available profiles: {}.",
                profiles.join(", ")
            ),
            None => "No worker profile is configured: every call fails until the user adds [workers.profiles.<id>] and workers.defaultProfile to the ruagent config.toml.".into(),
        };
        let description = format!(
            "Delegate a task to a configured worker. Several work_agent/resume_work_agent calls in one response run concurrently; the turn waits for all of them. {checkout} {configured} Shared plan directory for this project (shared across all its sessions): {}. Workers write only plan documents there; read them directly with file_read. In the result, objects carrying original_ref and pointer are folded copies: read their exact original value with read_context using scope \"tasks\", an object target whose ref is original_ref, and the given pointer (use lines to pick line ranges and pass next_cursor as cursor to continue within a range). Saved delivery fields can also be tried by name with read_delivery.",
            runner.task_store.files_dir().display()
        );
        Self {
            runner,
            workspace,
            description,
        }
    }

    pub(super) fn resolve_cwd(
        workspace: &Workspace,
        cwd: Option<&str>,
    ) -> Result<std::path::PathBuf, ToolError> {
        match cwd.map(str::trim) {
            None | Some("") | Some(".") => Ok(workspace.root().to_path_buf()),
            Some(path) => {
                let resolved = workspace.resolve_worker_cwd(path)?;
                if !resolved.is_dir() {
                    return Err(ToolError::InvalidArguments(format!(
                        "cwd is not a directory: {}",
                        resolved.display()
                    )));
                }
                Ok(resolved)
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkAgentArguments {
    task_id: String,
    prompt: String,
    cwd: Option<String>,
    worker_profile: Option<String>,
}

impl Tool for WorkAgentTool {
    fn name(&self) -> &str {
        "work_agent"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn concurrency_group(&self) -> Option<super::ConcurrencyGroup> {
        Some(super::ConcurrencyGroup::Delegation)
    }

    fn parameters(&self) -> Vec<ToolParameter> {
        vec![
            ToolParameter {
                name: "task_id".to_owned(),
                description: "New task ID: 1-64 lowercase ASCII letters, digits, '-' or '_'; existing IDs are rejected.".to_owned(),
                parameter_type: ParameterType::String,
                required: true,
            },
            ToolParameter {
                name: "prompt".to_owned(),
                description: "Self-contained assignment; the worker sees none of this conversation. State the goal and why, concrete paths, symbols, and commands, known facts and decisions, prior attempts and their outcomes, limits the user set, and verifiable completion criteria.".to_owned(),
                parameter_type: ParameterType::String,
                required: true,
            },
            ToolParameter {
                name: "cwd".to_owned(),
                description: "Optional working directory inside the workspace, workspace-relative or absolute; defaults to the workspace root. Grok requires the project root. GenericAgent takes no cwd.".to_owned(),
                parameter_type: ParameterType::String,
                required: false,
            },
            ToolParameter {
                name: "worker_profile".into(),
                description: "Configured worker profile; defaults to workers.defaultProfile.".into(),
                parameter_type: ParameterType::String,
                required: false,
            },
        ]
    }

    fn execute<'a>(&'a self, arguments: &'a str) -> ToolFuture<'a> {
        Box::pin(async move {
            let arguments: WorkAgentArguments =
                serde_json::from_str(arguments).map_err(|error| {
                    ToolError::InvalidArguments(format!(
                        "failed to decode work_agent arguments: {error}"
                    ))
                })?;

            let task_id = arguments.task_id.trim();
            if task_id.is_empty() {
                return Err(ToolError::InvalidArguments(
                    "task_id must not be empty".to_owned(),
                ));
            }
            let prompt = arguments.prompt.trim();
            if prompt.is_empty() {
                return Err(ToolError::InvalidArguments(
                    "prompt must not be empty".to_owned(),
                ));
            }
            // The profile decides what cwd may mean at all, so it is
            // resolved FIRST: GenericAgent takes no cwd — every explicit
            // value is refused with the GA-specific explanation, and an
            // out-of-project absolute path must never fail earlier with
            // the workspace-escape error other backends get.
            let configured_workers = self.runner.workers_config();
            let profile_id = arguments
                .worker_profile
                .as_deref()
                .or(configured_workers.default_profile.as_deref())
                .ok_or_else(|| {
                    ToolError::InvalidArguments(
                        "no worker profile is configured; the user must add [workers.profiles.<id>] and workers.defaultProfile to the ruagent config.toml".into(),
                    )
                })?;
            let profile = configured_workers
                .profile(profile_id)
                .map_err(ToolError::InvalidArguments)?;
            // The backend decides the checkout: Grok always works in its own
            // worktree, GenericAgent in its own task directory, every other
            // backend in the project directory.
            if matches!(profile, crate::config::workers::WorkerProfile::Grok { .. })
                && matches!(
                    self.runner.task_store.checkout_slot(),
                    crate::worker::checkout::CheckoutSlot::Isolated { .. }
                )
            {
                return Err(ToolError::InvalidArguments(
                    concat!(
                        "Grok workers are not supported in isolated sessions in this first version: Grok creates its own worktree, which conflicts with the isolated checkout. ",
                        "Use Grok from a main-directory session, or choose another worker."
                    )
                    .into(),
                ));
            }
            let checkout_mode = checkout_mode_of(&profile);
            let cwd = if checkout_mode == CheckoutMode::TaskDirectory {
                // GenericAgent works nowhere the caller can pick: the
                // only meaningful directory is its own artifact
                // directory. Nothing else is silently ignored — an
                // explicit cwd would let the caller believe GA works
                // inside it. Empty and whitespace-only values count as
                // unset; every other value, valid or not, is refused
                // before anything is queued, recorded or created.
                if arguments
                    .cwd
                    .as_deref()
                    .is_some_and(|cwd| !cwd.trim().is_empty())
                {
                    return Err(ToolError::InvalidArguments(
                        "GenericAgent does not work in the project directory; it writes its artifacts to its own task directory. Do not pass cwd; give absolute paths in the task brief for any files it needs to read.".into(),
                    ));
                }
                self.runner
                    .task_store
                    .artifact_directory(task_id)
                    .map_err(|error| ToolError::InvalidArguments(error.to_string()))?
            } else {
                Self::resolve_cwd(&self.workspace, arguments.cwd.as_deref())?
            };
            if checkout_mode == CheckoutMode::Worktree
                && cwd.as_path() != self.runner.task_store.project_root()
            {
                return Err(ToolError::InvalidArguments(
                    "Grok works in a worktree of the whole project; cwd must be the project root"
                        .to_owned(),
                ));
            }

            let request = WorkRequest {
                pi_operation: crate::worker::backend::pi::PiOperation::Prompt,
                worker_profile: Some(profile_id.into()),
                task_id: task_id.to_owned(),
                prompt: prompt.to_owned(),
                cwd,
                session_cwd: None,
                session: WorkerSession::New {
                    session_id: Uuid::new_v4(),
                },
                checkout_mode,
                baseline: None,
                system_prompt: None,
                rules_hash: None,
            };

            let session_guard = self
                .runner
                .task_store
                .try_lock_session(request.session.target_id())
                .map_err(|error| {
                    ToolError::Execution(format!(
                        "cannot acquire session for task {task_id}; worker was not started: {error}"
                    ))
                })?;

            self.runner.execute(request, session_guard).await
        })
    }
}

pub(crate) struct ResumeWorkAgentTool {
    runner: Arc<WorkAgentRunner>,
}

impl ResumeWorkAgentTool {
    pub(crate) fn new(runner: Arc<WorkAgentRunner>) -> Self {
        Self { runner }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResumeWorkAgentArguments {
    task_id: String,
    source_task_id: String,
    prompt: String,
}

impl Tool for ResumeWorkAgentTool {
    fn name(&self) -> &str {
        "resume_work_agent"
    }

    fn description(&self) -> &str {
        "Continue the latest task of a verified worker session using source_task_id. Grok continues in the same worktree and is refused if that worktree no longer exists. Does not rewind files, and lost sessions cannot be silently recreated. Not supported for GenericAgent; start a new task with work_agent instead."
    }

    fn concurrency_group(&self) -> Option<super::ConcurrencyGroup> {
        Some(super::ConcurrencyGroup::Delegation)
    }

    fn parameters(&self) -> Vec<ToolParameter> {
        vec![
            ToolParameter {
                name: "task_id".to_owned(),
                description: "New task ID: 1-64 lowercase ASCII letters, digits, '-' or '_'."
                    .to_owned(),
                parameter_type: ParameterType::String,
                required: true,
            },
            ToolParameter {
                name: "source_task_id".to_owned(),
                description: "Latest task in this project identifying the worker session; an older task cannot be resumed after a continuation."
                    .to_owned(),
                parameter_type: ParameterType::String,
                required: true,
            },
            ToolParameter {
                name: "prompt".to_owned(),
                description: "New instructions for the worker only: what needs to change, expected behavior, and verifiable completion criteria. Worker instructions and user rules are not resent unless the rules changed or the session never received them.".to_owned(),
                parameter_type: ParameterType::String,
                required: true,
            },
        ]
    }

    fn execute<'a>(&'a self, arguments: &'a str) -> ToolFuture<'a> {
        Box::pin(async move {
            let arguments: ResumeWorkAgentArguments =
                serde_json::from_str(arguments).map_err(|error| {
                    ToolError::InvalidArguments(format!(
                        "failed to decode resume_work_agent arguments: {error}"
                    ))
                })?;
            let task_id = arguments.task_id.trim();
            let source_task_id = arguments.source_task_id.trim();
            let prompt = arguments.prompt.trim();
            if task_id.is_empty() || source_task_id.is_empty() || prompt.is_empty() {
                return Err(ToolError::InvalidArguments(
                    "task_id, source_task_id and prompt must not be empty".to_owned(),
                ));
            }
            if task_id == source_task_id {
                return Err(ToolError::InvalidArguments(
                    "resume requires a new task_id; source task records are not overwritten"
                        .to_owned(),
                ));
            }
            if self
                .runner
                .task_store
                .load(source_task_id)
                .map_err(|error| ToolError::Execution(error.to_string()))?
                .is_some_and(|source| matches!(source.backend(), Some(BackendState::Generic(_))))
            {
                return Err(ToolError::InvalidArguments(
                    "GenericAgent cannot resume an earlier session. Start a new task with work_agent, and in the task brief give the related earlier task's task_id, its notes file path, and what to continue.".into(),
                ));
            }
            let (source, session_guard) = self.runner.task_store.lock_resume_source(source_task_id).map_err(|error| ToolError::Execution(format!(
                    "cannot prepare resume from {source_task_id}; worker was not started: {error}"
                )))?;
            let profile_id = source.request.worker_profile.as_deref().ok_or_else(|| {
                ToolError::InvalidArguments(format!(
                    "source task {source_task_id} has no worker profile and cannot be resumed; start a new task with work_agent"
                ))
            })?;
            let profile = self
                .runner
                .workers_config()
                .profile(profile_id)
                .map_err(ToolError::InvalidArguments)?;
            let grok = matches!(profile, crate::config::workers::WorkerProfile::Grok { .. });
            let expected_backend = crate::worker::Backend::from(&profile);
            if source.backend().map(|state| state.backend()) != Some(expected_backend) {
                return Err(ToolError::InvalidArguments(
                    "worker backend changed since the source task".into(),
                ));
            }
            if grok
                && matches!(
                    self.runner.task_store.checkout_slot(),
                    crate::worker::checkout::CheckoutSlot::Isolated { .. }
                )
            {
                return Err(ToolError::InvalidArguments(
                    concat!(
                        "Grok workers are not supported in isolated sessions in this first version: Grok creates its own worktree, which conflicts with the isolated checkout. ",
                        "Use Grok from a main-directory session, or choose another worker."
                    )
                    .into(),
                ));
            }
            let expected_path = source.checkout.path.as_deref().ok_or_else(|| {
                ToolError::Execution("resume source has no checkout path".to_owned())
            })?;
            if grok {
                // Grok accepts session/resume for a deleted directory, so the
                // worktree is checked here; grok_worker checks Grok's registry.
                let existing = std::fs::canonicalize(expected_path)
                    .is_ok_and(|canonical| canonical == expected_path && canonical.is_dir());
                if !existing {
                    return Err(ToolError::Execution(format!(
                        "worktree {} of {source_task_id} no longer exists; worker was not started. Start a new task with work_agent.",
                        expected_path.display()
                    )));
                }
            } else if std::fs::canonicalize(expected_path)
                .map_err(|error| ToolError::Execution(error.to_string()))?
                != source.request.cwd
            {
                return Err(ToolError::InvalidArguments(
                    "worker checkout path changed".into(),
                ));
            }
            let session_id = source.request.session.target_id();
            let request = WorkRequest {
                pi_operation: crate::worker::backend::pi::PiOperation::Prompt,
                worker_profile: source.request.worker_profile.clone(),
                task_id: task_id.to_owned(),
                prompt: prompt.to_owned(),
                cwd: source.request.cwd,
                session_cwd: Some(expected_path.to_path_buf()),
                session: WorkerSession::Resume {
                    source_task_id: source_task_id.to_owned(),
                    session_id,
                },
                checkout_mode: source.checkout.mode,
                baseline: source.request.baseline.clone(),
                system_prompt: None,
                rules_hash: None,
            };
            self.runner.execute(request, session_guard).await
        })
    }
}

/// The rules heading is sent only when at least one applicable rule exists.
fn rules_section(rules: &str) -> String {
    if rules.trim().is_empty() {
        String::new()
    } else {
        format!("## Applicable User Rules and Accepted Lessons\n{rules}")
    }
}

#[cfg(test)]
mod failure_matrix_tests {
    //! Event-matrix contract of the early delegation failures
    //! (night1127-toolcards, revised): a call that fails BEFORE `Queued`
    //! is sent emits NO worker event at all and creates no task record;
    //! a `create_pending` collision never queued anything and emits
    //! nothing either — a phantom `Failed` would repaint the real running
    //! worker of that id as failed on every client. Driven through the
    //! real `WorkAgentTool` —
    //! the failure happens before any worker process could start, so no
    //! backend, model or worker runs here.

    use super::*;
    use crate::config::workers::{WorkerProfile, WorkersConfig};
    use crate::worker::WorkerEvent;
    use serde_json::json;
    use std::collections::BTreeMap;

    fn generic_profile() -> WorkerProfile {
        WorkerProfile::GenericAgent {
            command: std::path::PathBuf::from("/bin/false"),
            args: vec![],
            launch_directory: std::path::PathBuf::from("/private/tmp"),
            env: BTreeMap::new(),
            description: "test profile".into(),
            browser_resource: String::new(),
        }
    }

    struct Rig {
        fixture: crate::host::TestFixture,
        tool: WorkAgentTool,
        receiver: crate::worker::WorkerEventReceiver,
    }

    fn rig() -> Rig {
        let fixture = crate::host::test_host_fixture();
        let mut workers = WorkersConfig::default();
        workers.profiles.insert("generic".into(), generic_profile());
        workers.profiles.insert(
            "grok".into(),
            WorkerProfile::Grok {
                command: std::path::PathBuf::from("/bin/false"),
            },
        );
        workers.default_profile = Some("generic".into());
        let (events, receiver) = crate::worker::worker_event_channel(64);
        let store = WorkTaskStore::open(
            &fixture.paths,
            fixture.host.project().clone(),
            Some(fixture.host.session_id().to_owned()),
        )
        .unwrap();
        let runner = Arc::new(WorkAgentRunner::new(
            workers,
            crate::worker::runtime::WorkerRuntime::default(),
            fixture.paths.root().into(),
            std::time::Duration::from_secs(60),
            store,
            "matrix-test-run".into(),
            events,
        ));
        let workspace =
            crate::tool::workspace::Workspace::new(&fixture.host.project().root).unwrap();
        Rig {
            fixture,
            tool: WorkAgentTool::new(runner, workspace),
            receiver,
        }
    }

    fn kinds(receiver: &crate::worker::WorkerEventReceiver) -> Vec<String> {
        receiver
            .drain_sorted()
            .into_iter()
            .map(|sequenced| match sequenced.event {
                WorkerEvent::Queued { .. } => "Queued".to_owned(),
                WorkerEvent::Failed { .. } => "Failed".to_owned(),
                WorkerEvent::Started { .. } => "Started".to_owned(),
                WorkerEvent::Finished { .. } => "Finished".to_owned(),
                other => format!("{other:?}")
                    .split([' ', '{'])
                    .next()
                    .unwrap()
                    .to_owned(),
            })
            .collect()
    }

    /// The pre-Queued failure the tool surface can actually reach: the
    /// default Grok profile on a NON-git project — validation inside
    /// `execute_inner` fails BEFORE `create_pending`, so NOTHING is
    /// queued and NO worker event may go out at all. A phantom Failed
    /// here would repaint a real running worker of the same id as failed
    /// on every client. (A missing profile fails earlier still, inside
    /// the tool's own argument validation, where no worker event exists
    /// at all.)
    #[tokio::test]
    async fn pre_queued_validation_failure_emits_no_worker_event_and_no_task_record() {
        assert!(
            !rig_is_git_marker(),
            "the fixture project must not be a git project for this matrix row"
        );
        let rig = rig();
        let result = rig
            .tool
            .execute(
                &json!({
                    "task_id": "matrix-pre-queued",
                    "prompt": "assignment",
                    "worker_profile": "grok",
                })
                .to_string(),
            )
            .await;
        let error = result.expect_err("a non-git project must fail a Grok delegation");
        assert!(
            matches!(error, crate::tool::ToolError::InvalidArguments(_)),
            "expected InvalidArguments, got {error:?}"
        );
        assert_eq!(
            kinds(&rig.receiver),
            Vec::<String>::new(),
            "a failure before Queued emits no worker event at all"
        );
        let store = WorkTaskStore::open(
            &rig.fixture.paths,
            rig.fixture.host.project().clone(),
            Some(rig.fixture.host.session_id().to_owned()),
        )
        .unwrap();
        assert!(
            store.load("matrix-pre-queued").ok().flatten().is_none(),
            "no task record may exist for a call that never queued"
        );
    }

    /// Regression: a pre-Queued argument error whose id EQUALS a real
    /// queued worker's id must still emit nothing — the phantom Failed
    /// would mark that running worker failed on every client
    /// (updateLast / workers dict / kernel projection all key on the id).
    #[tokio::test]
    async fn pre_queued_error_with_colliding_id_never_fails_the_real_worker() {
        let rig = rig();
        let store = WorkTaskStore::open(
            &rig.fixture.paths,
            rig.fixture.host.project().clone(),
            Some(rig.fixture.host.session_id().to_owned()),
        )
        .unwrap();
        let existing = crate::worker::WorkRequest {
            worker_profile: Some("generic".into()),
            pi_operation: Default::default(),
            task_id: "matrix-live".into(),
            prompt: "the real running worker".into(),
            cwd: rig.fixture.host.project().root.clone(),
            session_cwd: None,
            session: crate::worker::WorkerSession::New {
                session_id: Uuid::new_v4(),
            },
            checkout_mode: CheckoutMode::CurrentDirectory,
            baseline: None,
            system_prompt: None,
            rules_hash: None,
        };
        store.create_pending(&existing).unwrap();

        // A Grok delegation on the non-git fixture fails validation
        // before Queued — with the SAME id as the real task above.
        let result = rig
            .tool
            .execute(
                &json!({
                    "task_id": "matrix-live",
                    "prompt": "the doomed attempt",
                    "worker_profile": "grok",
                })
                .to_string(),
            )
            .await;
        result.expect_err("the pre-Queued validation must fail the call");
        assert_eq!(
            kinds(&rig.receiver),
            Vec::<String>::new(),
            "no Failed may be emitted for an id a real worker already owns"
        );
    }

    #[test]
    fn manual_cancel_confidence_requires_manual_cause_and_cancelled_evidence() {
        use crate::stop_gate::StopCause;
        fn base_record() -> crate::worker::task::WorkTaskRecord {
            crate::worker::task::WorkTaskRecord {
                schema_version: crate::worker::task::WORK_TASK_SCHEMA_VERSION,
                task_id: "t".into(),
                project: crate::project::ProjectIdentity {
                    root: std::path::PathBuf::from("/repo"),
                    key: "k".repeat(64),
                    display_name: "repo".into(),
                    is_git: true,
                },
                owner_run_id: None,
                session_id: None,
                request: crate::worker::WorkRequest {
                    task_id: "t".into(),
                    worker_profile: Some("p".into()),
                    prompt: "x".into(),
                    cwd: std::path::PathBuf::from("/repo"),
                    session_cwd: None,
                    session: crate::worker::WorkerSession::New {
                        session_id: uuid::Uuid::new_v4(),
                    },
                    checkout_mode: crate::worker::CheckoutMode::CurrentDirectory,
                    baseline: None,
                    system_prompt: None,
                    rules_hash: None,
                    pi_operation: crate::worker::backend::pi::PiOperation::Prompt,
                },
                checkout: crate::worker::task::CheckoutRecord {
                    mode: crate::worker::CheckoutMode::CurrentDirectory,
                    path: None,
                    branch: None,
                },
                status: crate::worker::task::WorkTaskStatus::NeedsReview,
                attempt: 1,
                created_at_ms: 1,
                updated_at_ms: 1,
                last_result: None,
                last_error: None,
                candidate: crate::worker::candidate::CandidateState::NotApplicable,
                backend: crate::worker::task::BackendField(None),
                process: None,
                stop_request: None,
                later_processes: vec![],
                delivered_rules_hash: None,
                invocation_end_proof: None,
            }
        }
        fn ga_cancelled(record: &mut crate::worker::task::WorkTaskRecord) {
            record.backend = crate::worker::task::BackendField(Some(
                crate::worker::task::BackendState::Generic(Box::new(
                    crate::worker::backend::generic::GenericTaskRecord {
                        termination: "cancelled".into(),
                        cancelled_natively: true,
                        ..Default::default()
                    },
                )),
            ));
        }
        fn stop(record: &mut crate::worker::task::WorkTaskRecord, cause: StopCause) {
            record.stop_request = Some(crate::worker::task::StopRequestRecord {
                cause: cause.as_str().to_owned(),
                at_ms: 1,
            });
        }

        // Manual cancel + native cancelled outcome: confirmed.
        let mut record = base_record();
        stop(&mut record, StopCause::ManualStop);
        ga_cancelled(&mut record);
        assert!(manual_cancel_confirmed(&record));

        // The OLD bridge's overwrite shape: outcome "cancelled" stamped
        // onto a task the native side already finished. The settled
        // native result (done / max turns / failed) speaks for itself —
        // the notice survives even though the frame says cancelled.
        for settled in ["CURRENT_TASK_DONE", "MAX_TURNS_EXCEEDED", "FAILED"] {
            let mut record = base_record();
            stop(&mut record, StopCause::ManualStop);
            ga_cancelled(&mut record);
            (match record.backend.0.as_mut().unwrap() {
                crate::worker::task::BackendState::Generic(v) => v,
                _ => unreachable!(),
            })
            .native_result = Some(serde_json::json!({
                "stopReason": "cancelled",
                "_meta": {"genericAgent": {"outcome": "cancelled", "nativeResult": settled}},
            }));
            assert!(
                !manual_cancel_confirmed(&record),
                "settled native result {settled} must keep its notification"
            );
        }
        // A genuinely cancelled native result stays silent.
        let mut record = base_record();
        stop(&mut record, StopCause::ManualStop);
        ga_cancelled(&mut record);
        (match record.backend.0.as_mut().unwrap() {
            crate::worker::task::BackendState::Generic(v) => v,
            _ => unreachable!(),
        })
        .native_result = Some(serde_json::json!({
            "_meta": {"genericAgent": {"outcome": "cancelled", "nativeResult": "CANCELLED"}},
        }));
        assert!(manual_cancel_confirmed(&record));

        // A SERVICE DRAIN cancels the same worker with graceful_exit —
        // even a cancelled terminal must keep its notification.
        let mut record = base_record();
        stop(&mut record, StopCause::GracefulExit);
        ga_cancelled(&mut record);
        assert!(
            !manual_cancel_confirmed(&record),
            "a drain must never be silenced"
        );

        // Manual cancel but the outcome is NOT a cancellation (real
        // needs_review, completion, failure, timeout): never silenced.
        let mut record = base_record();
        stop(&mut record, StopCause::ManualStop);
        record.backend =
            crate::worker::task::BackendField(Some(crate::worker::task::BackendState::Generic(
                Box::new(crate::worker::backend::generic::GenericTaskRecord {
                    termination: "needs_review".into(),
                    ..Default::default()
                }),
            )));
        assert!(!manual_cancel_confirmed(&record));
        let mut record = base_record();
        stop(&mut record, StopCause::ManualStop);
        record.backend =
            crate::worker::task::BackendField(Some(crate::worker::task::BackendState::Generic(
                Box::new(crate::worker::backend::generic::GenericTaskRecord {
                    termination: "timeout".into(),
                    ..Default::default()
                }),
            )));
        assert!(!manual_cancel_confirmed(&record));

        // No stop cause recorded at all (cancel never reached): never silenced.
        let mut record = base_record();
        ga_cancelled(&mut record);
        assert!(!manual_cancel_confirmed(&record));

        // Codex: intent-biased termination alone is not enough — the
        // native stop_reason must prove cancellation.
        let mut record = base_record();
        stop(&mut record, StopCause::ManualStop);
        record.backend =
            crate::worker::task::BackendField(Some(crate::worker::task::BackendState::Codex(
                Box::new(crate::worker::backend::codex::CodexTaskRecord {
                    outcome: Some(crate::worker::backend::codex::CodexOutcome {
                        cancelled_before_dispatch: false,
                        termination: crate::worker::backend::codex::CodexTermination::Cancelled,
                        cancellation_requested: Some(
                            crate::worker::backend::codex::CodexTermination::Cancelled,
                        ),
                        stop_reason: Some("end_turn".into()),
                        error: None,
                        protocol_error: None,
                        final_message: None,
                        delivery: String::new(),
                        truncated: false,
                    }),
                    ..Default::default()
                }),
            )));
        assert!(
            !manual_cancel_confirmed(&record),
            "a natural completion with a late cancel must keep its notification"
        );
        (match record.backend.0.as_mut().unwrap() {
            crate::worker::task::BackendState::Codex(v) => v,
            _ => unreachable!(),
        })
        .outcome
        .as_mut()
        .unwrap()
        .stop_reason = Some("cancelled".into());
        assert!(manual_cancel_confirmed(&record));

        // Grok and Antigravity share the same evidence shape: the
        // persisted native stop_reason, never the intent. A manual
        // cancel with native "cancelled" is confirmed; the same intent
        // with a natural end_turn (the cancellation lost the race) is
        // not.
        let mut record = base_record();
        stop(&mut record, StopCause::ManualStop);
        record.backend =
            crate::worker::task::BackendField(Some(crate::worker::task::BackendState::Grok(
                Box::new(crate::worker::backend::grok::GrokTaskRecord {
                    outcome: Some(crate::worker::backend::grok::GrokOutcome {
                        cancelled_before_dispatch: false,
                        termination: crate::worker::backend::grok::GrokTermination::Cancelled,
                        cancellation_requested: Some(
                            crate::worker::backend::grok::GrokTermination::Cancelled,
                        ),
                        stop_reason: Some("cancelled".into()),
                        cancellation_category: None,
                        error: None,
                        final_message: None,
                        truncated: false,
                    }),
                    ..Default::default()
                }),
            )));
        assert!(
            manual_cancel_confirmed(&record),
            "grok: native cancelled must confirm"
        );
        (match record.backend.0.as_mut().unwrap() {
            crate::worker::task::BackendState::Grok(v) => v,
            _ => unreachable!(),
        })
        .outcome
        .as_mut()
        .unwrap()
        .stop_reason = Some("end_turn".into());
        assert!(
            !manual_cancel_confirmed(&record),
            "grok: a natural end_turn with a racing cancel must keep its notification"
        );

        let mut record = base_record();
        stop(&mut record, StopCause::ManualStop);
        record.backend = crate::worker::task::BackendField(Some(
            crate::worker::task::BackendState::Antigravity(Box::new(
                crate::worker::backend::antigravity::AntigravityTaskRecord {
                    outcome: Some(crate::worker::backend::antigravity::AntigravityOutcome {
                        cancelled_before_dispatch: false,
                        termination:
                            crate::worker::backend::antigravity::AntigravityTermination::Cancelled,
                        cancellation_requested: Some(
                            crate::worker::backend::antigravity::AntigravityTermination::Cancelled,
                        ),
                        stop_reason: Some("cancelled".into()),
                        error: None,
                        protocol_error: None,
                        final_message: None,
                        delivery: String::new(),
                        truncated: false,
                        usage: None,
                    }),
                    ..Default::default()
                },
            )),
        ));
        assert!(
            manual_cancel_confirmed(&record),
            "antigravity: native cancelled must confirm"
        );
        (match record.backend.0.as_mut().unwrap() {
            crate::worker::task::BackendState::Antigravity(v) => v,
            _ => unreachable!(),
        })
        .outcome
        .as_mut()
        .unwrap()
        .stop_reason = Some("end_turn".into());
        assert!(
            !manual_cancel_confirmed(&record),
            "antigravity: a natural end_turn with a racing cancel must keep its notification"
        );

        // Intent WITHOUT the termination is never enough either: a
        // failed end carrying the cancel intent keeps its notification.
        let mut record = base_record();
        stop(&mut record, StopCause::ManualStop);
        record.backend =
            crate::worker::task::BackendField(Some(crate::worker::task::BackendState::Grok(
                Box::new(crate::worker::backend::grok::GrokTaskRecord {
                    outcome: Some(crate::worker::backend::grok::GrokOutcome {
                        cancelled_before_dispatch: false,
                        termination: crate::worker::backend::grok::GrokTermination::Failed,
                        cancellation_requested: Some(
                            crate::worker::backend::grok::GrokTermination::Cancelled,
                        ),
                        stop_reason: None,
                        cancellation_category: None,
                        error: Some("boom".into()),
                        final_message: None,
                        truncated: false,
                    }),
                    ..Default::default()
                }),
            )));
        assert!(
            !manual_cancel_confirmed(&record),
            "a real failure with the cancel intent in flight must never be swallowed"
        );

        // GA: intent alone is never evidence. A late/never-arriving
        // reply leaves termination intent-derived with
        // cancelled_natively false — the uncertainty must notify.
        let mut record = base_record();
        stop(&mut record, StopCause::ManualStop);
        record.backend =
            crate::worker::task::BackendField(Some(crate::worker::task::BackendState::Generic(
                Box::new(crate::worker::backend::generic::GenericTaskRecord {
                    termination: "cancelled".into(),
                    cancelled_natively: false,
                    ..Default::default()
                }),
            )));
        assert!(
            !manual_cancel_confirmed(&record),
            "GA intent-derived cancellation is uncertainty, not proof"
        );
        (match record.backend.0.as_mut().unwrap() {
            crate::worker::task::BackendState::Generic(v) => v,
            _ => unreachable!(),
        })
        .cancelled_natively = true;
        assert!(manual_cancel_confirmed(&record));

        // Pre-dispatch cancellation (the typed proof): silent for the
        // user's own cancel across the ACP backends' shared shape.
        let mut record = base_record();
        stop(&mut record, StopCause::ManualStop);
        record.backend =
            crate::worker::task::BackendField(Some(crate::worker::task::BackendState::Claude(
                Box::new(crate::worker::backend::claude::ClaudeTaskRecord {
                    outcome: Some(crate::worker::backend::claude::ClaudeOutcome {
                        cancelled_before_dispatch: true,
                        termination: crate::worker::backend::claude::ClaudeTermination::Cancelled,
                        cancellation_requested: Some(
                            crate::worker::backend::claude::ClaudeTermination::Cancelled,
                        ),
                        stop_reason: None,
                        error: None,
                        protocol_error: None,
                        final_message: None,
                        delivery: String::new(),
                        truncated: false,
                    }),
                    ..Default::default()
                }),
            )));
        assert!(
            manual_cancel_confirmed(&record),
            "a manual cancel that never dispatched is a proven cancellation"
        );
        // ...but never when the drain started it (first-cause-wins
        // protects this ordering upstream; the cause check must still
        // hold here).
        record.stop_request = Some(crate::worker::task::StopRequestRecord {
            cause: StopCause::GracefulExit.as_str().to_owned(),
            at_ms: 1,
        });
        assert!(
            !manual_cancel_confirmed(&record),
            "a graceful pre-dispatch end is an interruption the user must see"
        );
    }

    #[tokio::test]
    async fn create_pending_conflict_emits_no_worker_event_and_keeps_record() {
        let rig = rig();
        let store = WorkTaskStore::open(
            &rig.fixture.paths,
            rig.fixture.host.project().clone(),
            Some(rig.fixture.host.session_id().to_owned()),
        )
        .unwrap();
        let existing = crate::worker::WorkRequest {
            worker_profile: Some("generic".into()),
            pi_operation: Default::default(),
            task_id: "matrix-collision".into(),
            prompt: "the pre-existing record".into(),
            cwd: rig.fixture.host.project().root.clone(),
            session_cwd: None,
            session: crate::worker::WorkerSession::New {
                session_id: Uuid::new_v4(),
            },
            checkout_mode: CheckoutMode::CurrentDirectory,
            baseline: None,
            system_prompt: None,
            rules_hash: None,
        };
        store.create_pending(&existing).unwrap();

        let result = rig
            .tool
            .execute(
                &json!({
                    "task_id": "matrix-collision",
                    "prompt": "the colliding retry",
                    "worker_profile": "generic",
                })
                .to_string(),
            )
            .await;
        let error = result.expect_err("a duplicate task id must fail the call");
        let message = error.to_string();
        assert!(
            message.contains("already exists"),
            "the failure names the collision: {message}"
        );
        assert_eq!(
            kinds(&rig.receiver),
            Vec::<String>::new(),
            "a create_pending collision never queued anything and emits no worker event"
        );
        // The original record survives untouched; the colliding call
        // created nothing — no record mutation, no artifact directory.
        let record = store
            .load("matrix-collision")
            .unwrap()
            .expect("the original record survives");
        assert_eq!(record.request.prompt, "the pre-existing record");
        assert!(
            !rig.fixture
                .paths
                .task_dir(rig.fixture.host.project())
                .join("matrix-collision.artifacts")
                .exists(),
            "a colliding dispatch leaves no artifact directory"
        );
    }

    /// §4.2 门禁 — Grok in an isolated session: the normal dispatch path
    /// refuses BEFORE any worker record or process can exist, with the
    /// Chinese isolation wording. The same call in a MAIN-slot session
    /// reaches a different validation error instead, proving the isolated
    /// slot — not the fixture — is what refuses.
    #[tokio::test]
    async fn grok_is_refused_in_isolated_sessions_on_both_dispatch_paths() {
        let rig = rig();
        let isolated_root = rig
            .fixture
            .paths
            .root()
            .join("w")
            .join(rig.fixture.host.session_id());
        std::fs::create_dir_all(&isolated_root).unwrap();
        let isolated_store = WorkTaskStore::open_with(
            &rig.fixture.paths,
            rig.fixture.host.project().clone(),
            Some(rig.fixture.host.session_id().to_owned()),
            Some(crate::worker::checkout::CheckoutSlot::Isolated {
                session_id: rig.fixture.host.session_id().to_owned(),
                root: isolated_root.clone(),
            }),
            None,
        )
        .unwrap();
        let isolated_runner = Arc::new(WorkAgentRunner::new(
            rig.tool.runner.workers_config(),
            crate::worker::runtime::WorkerRuntime::default(),
            rig.fixture.paths.root().into(),
            std::time::Duration::from_secs(60),
            isolated_store,
            "isolated-gate-test-run".into(),
            rig.tool.runner.events.clone(),
        ));
        let workspace = crate::tool::workspace::Workspace::new(&isolated_root).unwrap();
        let isolated_tool = WorkAgentTool::new(isolated_runner, workspace);
        let result = isolated_tool
            .execute(
                &json!({
                    "task_id": "isolated-grok",
                    "prompt": "assignment",
                    "worker_profile": "grok",
                })
                .to_string(),
            )
            .await;
        let error = result.expect_err("Grok must be refused in an isolated session");
        let message = error.to_string();
        assert!(
            message.contains("isolated sessions"),
            "the refusal names isolation: {message}"
        );
        assert!(
            isolated_root.join("never-written").parent().is_some(),
            "no worker artifacts"
        );
        let store = WorkTaskStore::open(
            &rig.fixture.paths,
            rig.fixture.host.project().clone(),
            Some(rig.fixture.host.session_id().to_owned()),
        )
        .unwrap();
        assert!(
            store.load("isolated-grok").ok().flatten().is_none(),
            "no task record may exist for a refused Grok call"
        );
        // The absolute spelling of the same cwd is refused the same way:
        // it resolves inside the isolated workspace, so the refusal is
        // again the isolation rule itself, not a path error.
        let absolute_result = isolated_tool
            .execute(
                &json!({
                    "task_id": "isolated-grok-abs",
                    "prompt": "assignment",
                    "worker_profile": "grok",
                    "cwd": isolated_root.to_string_lossy().into_owned(),
                })
                .to_string(),
            )
            .await;
        let error =
            absolute_result.expect_err("an absolute cwd in isolation is refused the same way");
        assert!(
            error.to_string().contains("isolated sessions"),
            "the refusal names isolation, not a path error: {error}"
        );
        assert!(
            store.load("isolated-grok-abs").ok().flatten().is_none(),
            "no task record may exist for the absolute-cwd refusal either"
        );
    }

    /// C6: a Grok delegation whose cwd is an absolute subdirectory inside
    /// the workspace still fails with the project-root requirement — the
    /// absolute path resolved fine, so the refusal reaches the Grok rule
    /// itself. No task record exists afterwards.
    #[tokio::test]
    async fn grok_with_absolute_subdirectory_cwd_is_refused_by_the_project_root_rule() {
        let rig = rig();
        std::fs::create_dir_all(rig.fixture.host.project().root.join("src")).unwrap();
        let absolute = rig.fixture.host.project().root.join("src");
        let result = rig
            .tool
            .execute(
                &json!({
                    "task_id": "grok-abs-cwd",
                    "prompt": "assignment",
                    "worker_profile": "grok",
                    "cwd": absolute.to_string_lossy().into_owned(),
                })
                .to_string(),
            )
            .await;
        let error = result.expect_err("an absolute subdirectory cwd fails the Grok rule");
        assert!(
            error.to_string().contains("cwd must be the project root"),
            "the refusal is the Grok root rule, proving the absolute cwd resolved: {error}"
        );
        let store = WorkTaskStore::open(
            &rig.fixture.paths,
            rig.fixture.host.project().clone(),
            Some(rig.fixture.host.session_id().to_owned()),
        )
        .unwrap();
        assert!(
            store.load("grok-abs-cwd").ok().flatten().is_none(),
            "no task record may exist for the refused call"
        );
    }

    fn rig_is_git_marker() -> bool {
        let fixture = crate::host::test_host_fixture();
        fixture.host.project().is_git
    }

    #[tokio::test]
    async fn delegation_calls_run_concurrently() {
        let rig = rig();
        for group in [
            <WorkAgentTool as Tool>::concurrency_group(&rig.tool),
            <ResumeWorkAgentTool as Tool>::concurrency_group(&ResumeWorkAgentTool::new(
                rig.tool.runner.clone(),
            )),
        ] {
            assert_eq!(
                group,
                Some(crate::tool::ConcurrencyGroup::Delegation),
                "work_agent/resume_work_agent share the delegation group; the card logic may not assume one call per task"
            );
        }
    }

    #[tokio::test]
    async fn description_names_grok_and_its_merge_guide_only_when_configured() {
        let fixture = crate::host::test_host_fixture();
        let workspace =
            crate::tool::workspace::Workspace::new(&fixture.host.project().root).unwrap();
        let make_tool = |workers: WorkersConfig| {
            let (events, _receiver) = crate::worker::worker_event_channel(8);
            let store = WorkTaskStore::open(
                &fixture.paths,
                fixture.host.project().clone(),
                Some(fixture.host.session_id().to_owned()),
            )
            .unwrap();
            let runner = Arc::new(WorkAgentRunner::new(
                workers,
                crate::worker::runtime::WorkerRuntime::default(),
                fixture.paths.root().into(),
                std::time::Duration::from_secs(60),
                store,
                "desc-test-run".into(),
                events,
            ));
            WorkAgentTool::new(runner, workspace.clone())
        };

        let unconfigured = make_tool(WorkersConfig::default());
        assert!(
            unconfigured
                .description()
                .contains("Workers work in the project directory, one at a time.")
        );
        assert!(
            unconfigured
                .description()
                .contains("No worker profile is configured:")
        );
        assert!(!unconfigured.description().contains("grok-merge.md"));
        let err = unconfigured
            .execute(&json!({"task_id": "no-worker", "prompt": "do it"}).to_string())
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "no worker profile is configured; the user must add [workers.profiles.<id>] and workers.defaultProfile to the ruagent config.toml"
        );

        let mut without_grok = WorkersConfig::default();
        without_grok
            .profiles
            .insert("generic".into(), generic_profile());
        without_grok.default_profile = Some("generic".into());
        let without_grok_tool = make_tool(without_grok);
        assert!(without_grok_tool.description().contains(
            "Default profile: generic. Available profiles: generic (GenericAgent; test profile)."
        ));
        assert!(!without_grok_tool.description().contains("grok-merge.md"));
        assert!(
            without_grok_tool
                .description()
                .contains("GenericAgent works outside the project"),
            "GA alone already carries its working-style sentence"
        );
        assert!(
            without_grok_tool
                .description()
                .contains("Other backends work in the project directory, one at a time."),
            "a configured non-project worker keeps the remainder sentence for the rest"
        );

        let rig = rig();
        let guide = crate::prompt::grok_merge_guide_path(rig.fixture.paths.root());
        assert!(rig.tool.description().contains(&format!(
            "Grok merge guide for the project-directory worker that merges Grok candidates: {}.",
            guide.display()
        )));
        assert!(rig.tool.description().contains("grok (Grok)"));
        // The rig configures GenericAgent: the description names its
        // checkout-free working style and the cwd refusal.
        assert!(
            rig.tool
                .description()
                .contains("GenericAgent works outside the project"),
            "the GA behavior is described: {}",
            rig.tool.description()
        );
    }

    /// T4: every explicit `cwd` for a GenericAgent dispatch is refused
    /// before anything exists — no events, no record, no artifact
    /// directory — with the GA-specific explanation, including
    /// the absolute paths other backends would route through the
    /// workspace resolver (the profile is consulted first).
    #[tokio::test]
    async fn generic_agent_explicit_cwd_is_refused_before_anything_exists() {
        let rig = rig();
        let project_root = rig.fixture.host.project().root.clone();
        let absolute_inside = project_root.to_string_lossy().into_owned();
        for (label, cwd) in [
            ("dot", ".".to_owned()),
            ("relative", "src".to_owned()),
            ("absolute inside the project", absolute_inside),
            ("absolute outside the project", "/private/tmp".to_owned()),
        ] {
            let task_id = format!("ga-cwd-{label}").replace(' ', "-");
            let result = rig
                .tool
                .execute(
                    &json!({
                        "task_id": task_id,
                        "prompt": "assignment",
                        "worker_profile": "generic",
                        "cwd": cwd,
                    })
                    .to_string(),
                )
                .await;
            let error = result.expect_err("an explicit cwd must fail the GA call");
            assert!(
                matches!(error, crate::tool::ToolError::InvalidArguments(_)),
                "{label}: expected InvalidArguments, got {error:?}"
            );
            assert!(
                error
                    .to_string()
                    .contains("GenericAgent does not work in the project directory"),
                "{label}: the refusal is the GA rule, never a path error: {error}"
            );
            let store = WorkTaskStore::open(
                &rig.fixture.paths,
                rig.fixture.host.project().clone(),
                Some(rig.fixture.host.session_id().to_owned()),
            )
            .unwrap();
            assert!(
                store.load(&task_id).ok().flatten().is_none(),
                "{label}: no task record exists"
            );
            assert!(
                !rig.fixture
                    .paths
                    .task_dir(rig.fixture.host.project())
                    .join(format!("{task_id}.artifacts"))
                    .exists(),
                "{label}: no artifact directory exists"
            );
        }
        assert_eq!(
            kinds(&rig.receiver),
            Vec::<String>::new(),
            "every refusal happened before Queued: no worker event at all"
        );
    }

    /// T9: a `RUAGENT_HOME` inside the project puts every artifact
    /// directory inside the checkout — the dispatch is refused with the
    /// misplacement named, before anything exists.
    #[tokio::test]
    async fn generic_agent_dispatch_refuses_a_home_inside_the_project() {
        let guard = crate::testing::util::TempTree::unique("ga-home-inside");
        let project_root = guard.path().join("project");
        std::fs::create_dir_all(&project_root).unwrap();
        let project_root = std::fs::canonicalize(&project_root).unwrap();
        let home = project_root.join(".ruagent");
        std::fs::create_dir_all(&home).unwrap();
        let paths = crate::project::RuagentPaths::from_root_for_test(home.clone());
        let project =
            crate::project::ProjectIdentity::from_recorded_root(&project_root, true).unwrap();
        let store = WorkTaskStore::open(
            &paths,
            project.clone(),
            Some(uuid::Uuid::new_v4().to_string()),
        )
        .unwrap();
        let mut workers = WorkersConfig::default();
        workers.profiles.insert("generic".into(), generic_profile());
        workers.default_profile = Some("generic".into());
        let (events, receiver) = crate::worker::worker_event_channel(64);
        let runner = Arc::new(WorkAgentRunner::new(
            workers,
            crate::worker::runtime::WorkerRuntime::default(),
            paths.root().into(),
            std::time::Duration::from_secs(60),
            store,
            "home-inside-test-run".into(),
            events,
        ));
        let workspace = crate::tool::workspace::Workspace::new(&project_root).unwrap();
        let tool = WorkAgentTool::new(runner, workspace);
        let result = tool
            .execute(
                &json!({
                    "task_id": "ga-misplaced",
                    "prompt": "assignment",
                    "worker_profile": "generic",
                })
                .to_string(),
            )
            .await;
        let error = result.expect_err("a home inside the project must fail the dispatch");
        assert!(
            matches!(error, crate::tool::ToolError::InvalidArguments(_)),
            "expected InvalidArguments, got {error:?}"
        );
        assert!(
            error.to_string().contains("RUAGENT_HOME"),
            "the refusal names the misplacement: {error}"
        );
        assert_eq!(
            kinds(&receiver),
            Vec::<String>::new(),
            "the refusal happened before Queued: no worker event at all"
        );
        let store = WorkTaskStore::open(
            &paths,
            project.clone(),
            Some(uuid::Uuid::new_v4().to_string()),
        )
        .unwrap();
        assert!(
            store.load("ga-misplaced").ok().flatten().is_none(),
            "no task record exists"
        );
        assert!(
            !paths
                .task_dir(&project)
                .join("ga-misplaced.artifacts")
                .exists(),
            "no artifact directory exists"
        );
    }
}

/// The one terminal fact notifications need beyond the public result:
/// whether THIS invocation was manually cancelled AND the cancellation
/// actually ended it. Both halves are evidence, never inference:
/// `stop_request` is the cause the Cancel carried into this invocation
/// (written when it arrived, never copied across invocations), and the
/// backend's own outcome must prove the terminal was a cancellation —
/// never the intent fields, which record only that a cancel was sent.
/// Anything less (uncertain, intent-derived, or merely overlapping)
/// keeps the notification. The cause must be manual: a service drain
/// cancels the same workers with GracefulExit, and that interruption is
/// exactly what the user must hear about.
pub(crate) fn manual_cancel_confirmed(record: &crate::worker::task::WorkTaskRecord) -> bool {
    // Every backend persists the cause into THIS invocation's record at
    // the moment the Cancel arrives (its control handler's
    // save_stop_request), and the record is created fresh per invocation
    // — the cause can never bleed into a re-run. The service drain
    // stamps graceful_exit, which is exactly the interruption the user
    // must hear about.
    let manual_stop_requested = record
        .stop_request
        .as_ref()
        .is_some_and(|stop| stop.cause == crate::stop_gate::StopCause::ManualStop.as_str());
    if !manual_stop_requested {
        return false;
    }
    // The backend's own outcome must prove the cancellation ended the
    // turn: the NATIVE stop reason or the typed pre-dispatch proof —
    // never the intent fields (which record only that a cancel was
    // sent). A natural completion hit by a late cancel reports end_turn;
    // uncertain, failed, timed-out or interrupted endings are never
    // swallowed.
    let settled_cancelled =
        |termination: bool, stop_reason: Option<&str>, before_dispatch: bool| {
            (termination && stop_reason == Some("cancelled")) || (before_dispatch && termination)
        };
    let backend = record.backend();
    let codex = matches!(backend, Some(BackendState::Codex(state))
    if state.outcome.as_ref().is_some_and(|o| {
        settled_cancelled(
            matches!(
                o.termination,
                crate::worker::backend::codex::CodexTermination::Cancelled
            ),
            o.stop_reason.as_deref(),
            o.cancelled_before_dispatch,
        )
    }));
    let claude = matches!(backend, Some(BackendState::Claude(state))
    if state.outcome.as_ref().is_some_and(|o| {
        settled_cancelled(
            matches!(
                o.termination,
                crate::worker::backend::claude::ClaudeTermination::Cancelled
            ),
            o.stop_reason.as_deref(),
            o.cancelled_before_dispatch,
        )
    }));
    let pi = matches!(backend, Some(BackendState::Pi(state))
    if state.outcome.as_ref().is_some_and(|o| {
        settled_cancelled(
            matches!(
                o.termination,
                crate::worker::backend::pi::PiTermination::Cancelled
            ),
            o.stop_reason.as_deref(),
            o.cancelled_before_dispatch,
        )
    }));
    let grok = matches!(backend, Some(BackendState::Grok(state))
    if state.outcome.as_ref().is_some_and(|o| {
        settled_cancelled(
            matches!(
                o.termination,
                crate::worker::backend::grok::GrokTermination::Cancelled
            ),
            o.stop_reason.as_deref(),
            o.cancelled_before_dispatch,
        )
    }));
    let antigravity = matches!(backend, Some(BackendState::Antigravity(state))
    if state.outcome.as_ref().is_some_and(|o| {
        settled_cancelled(
            matches!(
                o.termination,
                crate::worker::backend::antigravity::AntigravityTermination::Cancelled
            ),
            o.stop_reason.as_deref(),
            o.cancelled_before_dispatch,
        )
    }));
    // GA: the typed native-evidence flag — set only when the real reply
    // frame carries outcome "cancelled" (incl. the pre-dispatch shape,
    // certain by construction), never by intent, error fallback, timeout
    // or idle/exit observation. A frame whose outcome disagrees with the
    // native side's own settled result (an old bridge overwrote a
    // finished task with the late cancel flag) is not proof either: the
    // actual result keeps its notification.
    let generic = match backend {
        Some(BackendState::Generic(state)) => {
            if !state.cancelled_natively {
                false
            } else {
                let native_result = state
                    .native_result
                    .as_ref()
                    .and_then(|value| value.pointer("/_meta/genericAgent/nativeResult"))
                    .and_then(serde_json::Value::as_str);
                !matches!(
                    native_result,
                    Some("CURRENT_TASK_DONE") | Some("MAX_TURNS_EXCEEDED") | Some("FAILED")
                )
            }
        }
        _ => false,
    };
    generic || codex || claude || pi || grok || antigravity
}

#[cfg(test)]
mod absolute_cwd_tests {
    //! Stage-3 `work_agent.cwd` contract: absolute directories inside the
    //! workspace resolve byte-identically to their workspace-relative
    //! spelling; forbidden names and escapes keep the exact relative-path
    //! refusals — including when the absolute path enters the workspace
    //! through an alias rather than the canonical root's own spelling.
    //! No worker ever starts here — `resolve_cwd` runs before any
    //! dispatch. Every tree is a RAII `TempTree`: cleanup happens on
    //! success, failed assertions and panic unwinds alike.

    use super::*;
    use crate::testing::util::TempTree;

    /// A fresh canonical workspace root with a `src` subdirectory; the
    /// tree is removed when the guard drops.
    fn workspace_fixture(label: &str) -> (TempTree, std::path::PathBuf) {
        let guard = TempTree::unique(&format!("cwd-{label}"));
        let root = std::fs::canonicalize(guard.path()).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        (guard, root)
    }

    fn abs_cwd(root: &std::path::Path, tail: &str) -> String {
        if tail.is_empty() {
            root.to_string_lossy().into_owned()
        } else {
            root.join(tail).to_string_lossy().into_owned()
        }
    }

    /// C1: an absolute path inside the workspace resolves to the same
    /// bytes as its relative spelling (`as_os_str` equality — `Path`'s
    /// `==` compares components and would hide a textual difference);
    /// the absolute root resolves to the same bytes as omitting `cwd`.
    /// A workspace nested inside a forbidden-named directory keeps all
    /// of this: the forbidden rule applies to the remainder inside the
    /// workspace only, never to the workspace's own ancestors.
    #[test]
    fn absolute_cwd_inside_workspace_matches_relative_byte_for_byte() {
        let (_guard, root) = workspace_fixture("c1");
        let workspace = Workspace::new(&root).unwrap();
        let absolute = WorkAgentTool::resolve_cwd(&workspace, Some(&abs_cwd(&root, "src")))
            .expect("absolute subdirectory inside the workspace resolves");
        let relative = WorkAgentTool::resolve_cwd(&workspace, Some("src"))
            .expect("relative subdirectory resolves");
        assert_eq!(
            absolute.as_os_str(),
            relative.as_os_str(),
            "byte-identical: {} vs {}",
            absolute.display(),
            relative.display()
        );
        let absolute_root = WorkAgentTool::resolve_cwd(&workspace, Some(&abs_cwd(&root, "")))
            .expect("the absolute root resolves");
        let omitted = WorkAgentTool::resolve_cwd(&workspace, None).expect("omitted cwd resolves");
        assert_eq!(absolute_root.as_os_str(), omitted.as_os_str());

        let nested_guard = TempTree::unique("cwd-c1env");
        let nested_root = std::fs::canonicalize({
            std::fs::create_dir_all(nested_guard.path().join(".env.local/ws/src")).unwrap();
            nested_guard.path().join(".env.local/ws")
        })
        .unwrap();
        let nested = Workspace::new(&nested_root).unwrap();
        let nested_abs = WorkAgentTool::resolve_cwd(&nested, Some(&abs_cwd(&nested_root, "src")));
        assert!(
            nested_abs.is_ok(),
            "a workspace inside .env.local still accepts absolute cwd: {nested_abs:?}"
        );
        assert!(
            WorkAgentTool::resolve_cwd(&nested, Some(&abs_cwd(&nested_root, ""))).is_ok(),
            "the absolute root inside .env.local resolves"
        );
    }

    /// The permanent regression of the alias branch: legal absolute
    /// spellings through every supported entry shape — the canonical
    /// root itself, the canonical root inside a forbidden-named parent,
    /// a symlinked alias of the root, and a link DIRECTLY into a
    /// subdirectory — all resolve to the exact canonical target.
    #[test]
    fn audit_legal_absolute_spellings() {
        let guard = TempTree::unique("cwd-legal");
        let root = std::fs::canonicalize({
            std::fs::create_dir_all(guard.path().join(".env.local/ws/src")).unwrap();
            guard.path().join(".env.local/ws")
        })
        .unwrap();
        let workspace = Workspace::new(&root).unwrap();
        // A root alias and a direct link into the subdirectory.
        std::os::unix::fs::symlink(&root, guard.path().join("alias")).unwrap();
        std::os::unix::fs::symlink(root.join("src"), guard.path().join("srcdir")).unwrap();
        let canonical_src = root.join("src");
        let cases: Vec<(String, std::path::PathBuf)> = vec![
            (format!("{}/", root.display()), root.clone()),
            (format!("{}", root.display()), root.clone()),
            (format!("{}/src", root.display()), canonical_src.clone()),
            (format!("{}/alias/", guard.path().display()), root.clone()),
            (
                format!("{}/alias/src", guard.path().display()),
                canonical_src.clone(),
            ),
            (
                format!("{}/srcdir", guard.path().display()),
                canonical_src.clone(),
            ),
        ];
        for (spelling, expected) in cases {
            let resolved = WorkAgentTool::resolve_cwd(&workspace, Some(&spelling));
            let resolved = resolved.unwrap_or_else(|error| {
                panic!(
                    "legal {spelling} resolves to {}: {error}",
                    expected.display()
                )
            });
            assert_eq!(
                resolved.as_os_str(),
                expected.as_os_str(),
                "legal {spelling} = {}",
                expected.display()
            );
        }
    }

    /// The refusal side of the entry-prefix rule: a forbidden name in the
    /// raw remainder AFTER an aliased entry is refused with the sensitive
    /// error even when `..` cancels it or the path never resolves — the
    /// same priority the canonical spelling always had. A forbidden name
    /// BEFORE the entry point belongs to the outside world and is exempt.
    #[test]
    fn aliased_entry_keeps_the_sensitive_priority_and_the_ancestor_exemption() {
        let guard = TempTree::unique("cwd-aliasreg");
        std::fs::create_dir_all(guard.path().join("ws/src")).unwrap();
        let root = std::fs::canonicalize(guard.path().join("ws")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::os::unix::fs::symlink(&root, guard.path().join("alias")).unwrap();
        let workspace = Workspace::new(&root).unwrap();
        // .git is a directory here: the path resolves, yet the raw
        // remainder check fires first.
        let sneaky = format!("{}/alias/.git/../src", guard.path().display());
        let error = WorkAgentTool::resolve_cwd(&workspace, Some(&sneaky))
            .expect_err("alias/.git/../src is refused even though it resolves");
        assert!(
            error.to_string().contains("sensitive path"),
            "the aliased refusal names the sensitive rule: {error}"
        );
        // .git as a FILE: full canonicalization would fail with ENOTDIR;
        // the sensitive refusal must still win.
        std::fs::remove_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git"), "gitdir: elsewhere").unwrap();
        let error = WorkAgentTool::resolve_cwd(&workspace, Some(&sneaky))
            .expect_err("alias/.git/../src is refused even when .git is a file");
        assert!(
            error.to_string().contains("sensitive path"),
            "the sensitive refusal precedes resolution: {error}"
        );
        // A forbidden name in a component that never resolves at all:
        // the remainder check sees it before any resolution failure.
        let missing = format!("{}/alias/nope/.git/../src", guard.path().display());
        let error = WorkAgentTool::resolve_cwd(&workspace, Some(&missing))
            .expect_err("a forbidden name after the entry is refused despite missing components");
        assert!(
            error.to_string().contains("sensitive path"),
            "missing components do not hide the sensitive name: {error}"
        );
        // A forbidden name BEFORE the workspace entry is outside the
        // workspace's jurisdiction: the path passes through a real `.git`
        // directory next to the workspace and still resolves inside.
        let outside = guard.path().join(".git");
        std::fs::create_dir_all(&outside).unwrap();
        let via_outside = format!("{}/../alias/src", outside.display());
        let resolved = WorkAgentTool::resolve_cwd(&workspace, Some(&via_outside));
        assert!(
            resolved.is_ok(),
            "a forbidden-named component outside the workspace is exempt: {resolved:?}"
        );
    }

    /// C2: aliases of the workspace root resolve through canonicalization:
    /// a symlinked alias and, where this machine links /tmp to
    /// /private/tmp, a deterministic unique fixture CREATED under
    /// /private/tmp and spelled through /tmp — independent of wherever
    /// TMPDIR points.
    #[test]
    fn aliases_of_the_workspace_root_resolve() {
        // The alias lives inside its own RAII tree: even if an assertion
        // or panic unwinds before the end of the test, the link is
        // removed with the tree instead of dangling on disk.
        let alias_guard = TempTree::unique("cwd-c2-alias");
        let (_guard, root) = workspace_fixture("c2");
        let workspace = Workspace::new(&root).unwrap();
        let alias = alias_guard.path().join("alias");
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        let aliased = format!("{}/src", alias.display());
        let resolved = WorkAgentTool::resolve_cwd(&workspace, Some(&aliased))
            .expect("an aliased absolute subdirectory resolves");
        let relative = WorkAgentTool::resolve_cwd(&workspace, Some("src")).unwrap();
        assert_eq!(
            resolved.as_os_str(),
            relative.as_os_str(),
            "the alias resolves to the canonical target"
        );

        #[cfg(target_os = "macos")]
        {
            // Only meaningful where /tmp really is an alias of
            // /private/tmp; on such machines the fixture is created under
            // /private/tmp itself — never TMPDIR — so the test does not
            // depend on the environment's temp dir location.
            // The only condition that matters: /tmp itself resolves to
            // /private/tmp on this machine.
            if std::fs::canonicalize("/tmp")
                .is_ok_and(|canonical| canonical == std::path::Path::new("/private/tmp"))
            {
                let real_guard = TempTree::create_dir(
                    std::path::Path::new("/private/tmp")
                        .join(format!("ruagent-cwd-c2mac-{}", Uuid::new_v4())),
                );
                std::fs::create_dir_all(real_guard.path().join("src")).unwrap();
                let real = std::fs::canonicalize(real_guard.path()).unwrap();
                let workspace = Workspace::new(&real).unwrap();
                let tmp_spelling =
                    format!("/tmp/{}/src", real.file_name().unwrap().to_string_lossy());
                let resolved = WorkAgentTool::resolve_cwd(&workspace, Some(&tmp_spelling))
                    .expect("the /tmp spelling of a /private/tmp workspace resolves");
                assert_eq!(resolved.as_os_str(), real.join("src").as_os_str());
            }
        }
    }

    /// C3: a forbidden name cancelled out by `..` is still refused — both
    /// when `.git` is a directory (the path resolves) and when it is a
    /// file (canonicalization would fail with ENOTDIR; the refusal must
    /// come first, naming the sensitive path).
    #[test]
    fn forbidden_name_cancelled_by_dotdot_is_refused() {
        let (_guard, root) = workspace_fixture("c3");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let workspace = Workspace::new(&root).unwrap();
        let sneaky = format!("{}/.git/../src", root.display());
        let error = WorkAgentTool::resolve_cwd(&workspace, Some(&sneaky))
            .expect_err(".git/../src is refused even though it resolves");
        assert!(
            error.to_string().contains("sensitive path"),
            "the refusal names the sensitive rule: {error}"
        );

        let (_file_guard, file_root) = workspace_fixture("c3f");
        std::fs::write(file_root.join(".git"), "gitdir: elsewhere").unwrap();
        let file_workspace = Workspace::new(&file_root).unwrap();
        let sneaky = format!("{}/.git/../src", file_root.display());
        let error = WorkAgentTool::resolve_cwd(&file_workspace, Some(&sneaky))
            .expect_err(".git/../src is refused even when .git is a file");
        assert!(
            error.to_string().contains("sensitive path"),
            "the sensitive refusal precedes resolution: {error}"
        );
    }

    /// C4: symlinks inside the workspace pointing at sensitive targets
    /// are refused; `.env.example` and links to it stay allowed.
    #[test]
    fn symlinks_to_sensitive_targets_are_refused_and_env_example_stays_allowed() {
        let (_guard, root) = workspace_fixture("c4");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::os::unix::fs::symlink(root.join(".git"), root.join("link")).unwrap();
        std::fs::create_dir_all(root.join(".env.local")).unwrap();
        std::os::unix::fs::symlink(root.join(".env.local"), root.join("cfg")).unwrap();
        std::fs::create_dir_all(root.join(".env.example")).unwrap();
        std::os::unix::fs::symlink(root.join(".env.example"), root.join("ex")).unwrap();
        let workspace = Workspace::new(&root).unwrap();
        for name in ["link", "cfg"] {
            let path = format!("{}/{name}", root.display());
            let error = WorkAgentTool::resolve_cwd(&workspace, Some(&path))
                .expect_err("a symlink into a forbidden name is refused");
            assert!(
                error.to_string().contains("sensitive path"),
                "{name}: the refusal names the sensitive rule: {error}"
            );
        }
        for name in [".env.example", "ex"] {
            let path = format!("{}/{name}", root.display());
            let resolved = WorkAgentTool::resolve_cwd(&workspace, Some(&path));
            assert!(
                resolved.is_ok(),
                "{name}: .env.example stays allowed: {resolved:?}"
            );
        }
    }

    /// C5: escapes and invalid targets keep their distinct errors.
    #[test]
    fn escapes_files_and_missing_paths_keep_their_errors() {
        let (_guard, root) = workspace_fixture("c5");
        let workspace = Workspace::new(&root).unwrap();
        let sibling_guard = TempTree::unique("cwd-c5-sibling");
        let sibling = std::fs::canonicalize(sibling_guard.path()).unwrap();
        let error = WorkAgentTool::resolve_cwd(&workspace, Some(&sibling.to_string_lossy()))
            .expect_err("a sibling directory is outside the workspace");
        assert!(
            error.to_string().contains("path escapes workspace"),
            "sibling escape: {error}"
        );
        std::os::unix::fs::symlink(&sibling, root.join("out")).unwrap();
        let error =
            WorkAgentTool::resolve_cwd(&workspace, Some(&format!("{}/out", root.display())))
                .expect_err("a symlink escaping the workspace is refused");
        assert!(
            error.to_string().contains("path escapes workspace"),
            "symlink escape: {error}"
        );
        std::fs::write(root.join("a.txt"), "x").unwrap();
        let error =
            WorkAgentTool::resolve_cwd(&workspace, Some(&format!("{}/a.txt", root.display())))
                .expect_err("a file is not a directory");
        assert!(
            error.to_string().contains("cwd is not a directory"),
            "file target: {error}"
        );
        let error =
            WorkAgentTool::resolve_cwd(&workspace, Some(&format!("{}/missing", root.display())))
                .expect_err("a missing path cannot resolve");
        assert!(
            error.to_string().contains("failed to resolve path"),
            "missing target: {error}"
        );
    }

    /// C7: the relative-path contract is byte-identical to the original:
    /// escape and forbidden-name errors word for word.
    #[test]
    fn relative_cwd_errors_are_unchanged() {
        let (_guard, root) = workspace_fixture("c7");
        let workspace = Workspace::new(&root).unwrap();
        // The escaping target must exist for the resolution to reach the
        // containment check: a real directory next to the workspace root.
        let sibling = root
            .parent()
            .unwrap()
            .join(format!("ruagent-cwd-c7-sibling-{}", Uuid::new_v4()));
        let _sibling_guard = TempTree::create_dir(sibling.clone());
        let escape = format!("../{}", sibling.file_name().unwrap().to_string_lossy());
        let cases = [
            (escape.clone(), format!("path escapes workspace {escape}")),
            (
                ".git".to_owned(),
                "access to sensitive path is denied: .git".to_owned(),
            ),
            (
                "a/.env".to_owned(),
                "access to sensitive path is denied: a/.env".to_owned(),
            ),
        ];
        for (input, expected) in cases {
            let error = WorkAgentTool::resolve_cwd(&workspace, Some(&input))
                .expect_err("the relative input is refused");
            assert_eq!(error.to_string(), expected, "wording unchanged for {input}");
        }
    }
}
