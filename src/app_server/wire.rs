//! Host events as protocol events. Every durable host event maps to exactly
//! one durable `session/event`, so a client's `seq` gap check sees every
//! durable event; ephemeral host events map to ephemeral events or none.

use super::convert;
use crate::event::{AgentEventKind, ToolOutcome, TurnOutcome};
use crate::host::{AdminEnd, HostEvent, SequencedHostEvent, TurnEnd, TurnFacts};
use crate::model::ModelProgress;
use crate::protocol::{self as wire, SessionEvent};
use crate::worker::WorkerEvent;

pub(crate) fn notification(
    session_id: &str,
    epoch: &uuid::Uuid,
    run_id: &str,
    sequenced: &SequencedHostEvent,
) -> Option<wire::SessionEventNotification> {
    let event = session_event(run_id, &sequenced.event)?;
    Some(wire::SessionEventNotification {
        session_id: session_id.to_owned(),
        epoch: epoch.to_string(),
        seq: sequenced.seq,
        after_seq: sequenced.seq.is_none().then_some(sequenced.after_seq),
        event,
    })
}

pub(crate) fn session_event(run_id: &str, event: &HostEvent) -> Option<SessionEvent> {
    let turn = |turn_id: u64| convert::turn_id(run_id, turn_id);
    Some(match event {
        HostEvent::Agent { event, task_id } => {
            let task_id = task_id.clone();
            match &event.kind {
                AgentEventKind::StepStarted => SessionEvent::TurnStep {
                    turn_id: turn(event.turn_id),
                    step: event.step.unwrap_or(0) as u32,
                },
                AgentEventKind::ToolProposed {
                    call_id,
                    tool_name,
                    arguments_preview,
                    arguments_truncated,
                    ..
                } => SessionEvent::ToolProposed {
                    turn_id: turn(event.turn_id),
                    step: event.step.unwrap_or(0) as u32,
                    call_id: call_id.clone(),
                    tool_name: tool_name.clone(),
                    arguments_preview: arguments_preview.clone(),
                    arguments_truncated: *arguments_truncated,
                    task_id,
                },
                AgentEventKind::ToolStarted { call_id, tool_name } => SessionEvent::ToolStarted {
                    turn_id: turn(event.turn_id),
                    call_id: call_id.clone(),
                    tool_name: tool_name.clone(),
                    task_id,
                },
                AgentEventKind::ToolFinished {
                    call_id,
                    tool_name,
                    outcome,
                    elapsed_ms,
                    output_chars,
                    output_preview,
                } => SessionEvent::ToolFinished {
                    turn_id: turn(event.turn_id),
                    call_id: call_id.clone(),
                    tool_name: tool_name.clone(),
                    outcome: tool_outcome(outcome),
                    elapsed_ms: *elapsed_ms,
                    output_chars: *output_chars as u64,
                    task_id,
                    output_preview: output_preview.as_ref().map(|preview| {
                        wire::ToolOutputPreview {
                            text: preview.text.clone(),
                            truncated: preview.truncated,
                        }
                    }),
                },
                // Trace and terminal only: the turn's start and end arrive as
                // `turn/started` and `turn/finished`, the model's progress as
                // `model/status`, the context as `context/status`.
                _ => return None,
            }
        }
        HostEvent::Progress {
            message_id,
            progress,
        } => progress_event(message_id.as_ref(), progress)?,
        HostEvent::Worker(worker) => worker_event(worker),
        HostEvent::TurnStarted {
            turn_id,
            text,
            started_at_ms,
            before_message_id,
            origin,
        } => SessionEvent::TurnStarted {
            turn_id: turn(*turn_id),
            text: text.clone(),
            started_at_ms: *started_at_ms,
            before_message_id: *before_message_id,
            origin: Some(origin.wire().to_owned()),
        },
        HostEvent::TurnEnded {
            turn_id,
            end,
            cause,
            unconfirmed,
            facts,
            trace_error,
            messages,
            undo,
        } => {
            let (outcome, error) = turn_outcome(end, facts.as_ref());
            SessionEvent::TurnFinished {
                turn_id: turn(*turn_id),
                outcome,
                steps_used: facts.as_ref().map(|facts| facts.steps_used as u32),
                elapsed_ms: facts.as_ref().map(|facts| facts.elapsed_ms),
                message_ids: messages.map(|(from, to)| wire::MessageRange { from, to }),
                error,
                trace_error: trace_error.clone(),
                stop_cause: cause.map(stop_cause),
                unconfirmed_workers: *unconfirmed,
                undo: undo.as_ref().map(convert::undo_verdict),
            }
        }
        HostEvent::UndoChanged(offer) => SessionEvent::UndoChanged {
            undo: offer
                .as_ref()
                .map(|offer| convert::undo_offer(run_id, offer)),
        },
        HostEvent::TurnUndone {
            turn_id,
            text,
            messages,
        } => SessionEvent::TurnUndone {
            turn_id: turn(*turn_id),
            text: text.clone(),
            message_ids: messages.map(|(from, to)| wire::MessageRange { from, to }),
        },
        HostEvent::StopRequested { cause } => SessionEvent::TurnStopRequested {
            cause: stop_cause(*cause),
        },
        HostEvent::Recovered(recovery) => SessionEvent::SessionRecovered {
            recovery: session_recovery(recovery),
        },
        HostEvent::ContextStatus(status) => SessionEvent::ContextStatus {
            status: convert::context_status(status),
        },
        HostEvent::MemoryNotice { proposals, rules } => SessionEvent::MemoryNotice {
            proposals: proposals.clone(),
            rules: rules.clone(),
        },
        HostEvent::WorkingStateChanged(state) => SessionEvent::WorkingStateChanged {
            state: convert::working_state(state),
        },
        HostEvent::ModelChanged(identity) => SessionEvent::ModelChanged {
            identity: convert::identity(identity),
        },
        HostEvent::AdminStarted { op_id, label } => SessionEvent::AdminStarted {
            admin_op_id: op_id.clone(),
            label: label.clone(),
        },
        HostEvent::AdminFinished(end) => SessionEvent::AdminFinished {
            outcome: match end {
                AdminEnd::Ok(output) => wire::AdminOutcome::Ok {
                    output: output.clone(),
                },
                AdminEnd::Err(message) => wire::AdminOutcome::Error {
                    message: message.clone(),
                },
                AdminEnd::Panicked(message) => wire::AdminOutcome::Panicked {
                    message: message.clone(),
                },
            },
        },
        HostEvent::Resync { .. } => return None,
        HostEvent::Notice(text) => SessionEvent::HostNotice { text: text.clone() },
        // Client-local verdict event: other clients learn the same fact
        // through the host notice text — the protocol itself is
        // unchanged (review round-5: 无协议改动).
        HostEvent::StopVerdict { target, detail, .. } => SessionEvent::HostNotice {
            text: format!("{target} · {detail}"),
        },
        HostEvent::Closing => SessionEvent::HostStatus {
            status: wire::HostStatus::Closing,
        },
        HostEvent::Closed => SessionEvent::HostStatus {
            status: wire::HostStatus::Closed,
        },
        HostEvent::Failed(message) => SessionEvent::HostStatus {
            status: wire::HostStatus::Failed {
                message: message.clone(),
            },
        },
    })
}

fn progress_event(
    message_id: Option<&crate::host::MessageId>,
    progress: &ModelProgress,
) -> Option<SessionEvent> {
    let status = |status| Some(SessionEvent::ModelStatus { status });
    match progress {
        // Client-side resync marker — never produced by the host itself.
        ModelProgress::PartialSync { .. } => None,
        // Display-only internals: the host expands the record into
        // per-block completions and emits notices as completions, so
        // neither ever reaches a client.
        ModelProgress::ResponseBlocks { .. } | ModelProgress::Notice { .. } => None,
        ModelProgress::TextDelta { kind, delta, .. } => Some(SessionEvent::MessageDelta {
            message_id: crate::protocol::ids::MessageRef::from(message_id?),
            kind: convert::message_kind(*kind),
            delta: delta.clone(),
        }),
        ModelProgress::MessageCompleted {
            kind,
            text,
            source_message_id,
        } => Some(SessionEvent::MessageCompleted {
            message_id: crate::protocol::ids::MessageRef::from(message_id?),
            kind: convert::message_kind(*kind),
            text: text.clone(),
            source_message_id: *source_message_id,
        }),
        ModelProgress::ResponseStarted { step } => {
            status(wire::ModelState::ResponseStarted { step: *step as u32 })
        }
        ModelProgress::Started { response_id } => status(wire::ModelState::Started {
            response_id: response_id.clone(),
        }),
        ModelProgress::Waiting { elapsed_secs } => status(wire::ModelState::Waiting {
            elapsed_secs: *elapsed_secs,
        }),
        ModelProgress::Reasoning => status(wire::ModelState::Reasoning),
        ModelProgress::ToolCall { name, call_id } => status(wire::ModelState::ToolCall {
            name: name.clone(),
            call_id: call_id.clone(),
        }),
        ModelProgress::ResponseCompleted => status(wire::ModelState::ResponseCompleted),
        ModelProgress::ResponseFailed { message } => status(wire::ModelState::ResponseFailed {
            message: message.clone(),
        }),
        ModelProgress::CompressionRequired { occupancy } => {
            status(wire::ModelState::CompressionRequired {
                occupancy: *occupancy,
            })
        }
        ModelProgress::RetryScheduled {
            attempt,
            max_attempts,
            delay_ms,
            deadline_ms,
            reason,
            discard_ids,
        } => status(wire::ModelState::Retrying {
            attempt: *attempt,
            max_attempts: *max_attempts,
            delay_ms: *delay_ms,
            deadline_ms: *deadline_ms,
            reason: match reason {
                crate::model::RetryReason::Transport => wire::RetryReason::Transport,
                crate::model::RetryReason::ServerError => wire::RetryReason::ServerError,
                crate::model::RetryReason::RateLimited => wire::RetryReason::RateLimited,
                crate::model::RetryReason::Overloaded => wire::RetryReason::Overloaded,
            },
            discard_ids: discard_ids.clone(),
        }),
    }
}

fn worker_event(event: &WorkerEvent) -> SessionEvent {
    match event {
        // Client-side rebuild event — never emitted by the host itself;
        // map it to a notice so an accidental publish stays visible.
        WorkerEvent::Snapshot(entries) => SessionEvent::HostNotice {
            text: format!("worker table resynced · {} task(s)", entries.len()),
        },
        WorkerEvent::Queued {
            task_id,
            delegation_prompt,
            resumed_from,
        } => SessionEvent::WorkerQueued {
            task_id: task_id.clone(),
            delegation_prompt: delegation_prompt.clone(),
            resumed_from: resumed_from.clone(),
        },
        WorkerEvent::Prompt { task_id, prompt } => SessionEvent::WorkerPrompt {
            task_id: task_id.clone(),
            prompt: prompt.clone(),
        },
        WorkerEvent::Started {
            task_id,
            session_id,
        } => SessionEvent::WorkerStarted {
            task_id: task_id.clone(),
            session_id: session_id.clone(),
        },
        WorkerEvent::Candidate { task_id, candidate } => SessionEvent::WorkerCandidate {
            task_id: task_id.clone(),
            candidate: convert::candidate(candidate),
        },
        WorkerEvent::Finished {
            task_id, result, ..
        } => SessionEvent::WorkerFinished {
            task_id: task_id.clone(),
            result: convert::work_result(result),
        },
        WorkerEvent::Failed { task_id, error } => SessionEvent::WorkerFailed {
            task_id: task_id.clone(),
            error: error.clone(),
        },
        WorkerEvent::ControlResult { task_id, text } => SessionEvent::WorkerControlResult {
            task_id: task_id.clone(),
            text: text.clone(),
        },
        WorkerEvent::ControlReady { address } => SessionEvent::WorkerControlReady {
            address: convert::address(address),
        },
        WorkerEvent::ActivityDelta { task_id, text } => SessionEvent::WorkerActivityDelta {
            task_id: task_id.clone(),
            text: text.clone(),
        },
        WorkerEvent::ThinkingDelta { task_id, text } => SessionEvent::WorkerThinkingDelta {
            task_id: task_id.clone(),
            text: text.clone(),
        },
        WorkerEvent::Tool { task_id, tool } => SessionEvent::WorkerTool {
            task_id: task_id.clone(),
            tool: convert::worker_tool(tool),
        },
        WorkerEvent::Activity { task_id, text } => SessionEvent::WorkerActivity {
            task_id: task_id.clone(),
            text: text.clone(),
        },
        WorkerEvent::InputRequested { address, question } => SessionEvent::WorkerInputRequested {
            address: convert::address(address),
            question: convert::question(question),
        },
        WorkerEvent::InputResolved {
            address,
            request_id,
        } => SessionEvent::WorkerInputResolved {
            address: convert::address(address),
            request_id: request_id.clone(),
        },
    }
}

fn stop_cause(cause: crate::stop_gate::StopCause) -> wire::StopCause {
    match cause {
        crate::stop_gate::StopCause::ManualStop => wire::StopCause::ManualStop,
        crate::stop_gate::StopCause::GracefulExit => wire::StopCause::GracefulExit,
    }
}

fn session_recovery(recovery: &crate::session::SessionRecovery) -> wire::SessionRecovery {
    wire::SessionRecovery {
        exit_cause: recovery.exit_cause.map(|cause| match cause {
            crate::stop_gate::ExitCause::ForcedExit => wire::ExitCause::ForcedExit,
            crate::stop_gate::ExitCause::UncleanExit => wire::ExitCause::UncleanExit,
            crate::stop_gate::ExitCause::Unknown => wire::ExitCause::Unknown,
        }),
        lock_disposition: recovery.lock_disposition.clone(),
        recovered_bytes: recovery.recovered_bytes,
        torn_events_bytes: recovery.torn_events_bytes,
        torn_lock_copy: recovery.torn_lock_copy.clone(),
        torn_events_copy: recovery.torn_events_copy.clone(),
        repaired_calls: recovery.repaired_calls.clone(),
        left_files: recovery.left_files.clone(),
        interrupted_tasks: recovery.interrupted_tasks.clone(),
        unconfirmed_exits: recovery.unconfirmed_exits.clone(),
    }
}

fn tool_outcome(outcome: &ToolOutcome) -> wire::ToolOutcome {
    match outcome {
        ToolOutcome::Succeeded => wire::ToolOutcome::Succeeded,
        ToolOutcome::InvalidArguments => wire::ToolOutcome::InvalidArguments,
        ToolOutcome::ExecutionFailed => wire::ToolOutcome::ExecutionFailed,
        ToolOutcome::UnknownTool => wire::ToolOutcome::UnknownTool,
        ToolOutcome::Denied => wire::ToolOutcome::Denied,
        ToolOutcome::Stopped => wire::ToolOutcome::Stopped,
        ToolOutcome::Abandoned => wire::ToolOutcome::Abandoned,
    }
}

/// The outcome `run_agent` reported, or the failure that kept it from
/// reporting one.
fn turn_outcome(end: &TurnEnd, facts: Option<&TurnFacts>) -> (wire::TurnOutcome, Option<String>) {
    let error = match end {
        TurnEnd::Failed(error) | TurnEnd::Fatal(error) => Some(error.clone()),
        TurnEnd::Completed | TurnEnd::StoppedByUser => None,
    };
    if let TurnEnd::Fatal(_) = end {
        return (wire::TurnOutcome::Fatal, error);
    }
    let outcome = match facts.map(|facts| &facts.outcome) {
        Some(TurnOutcome::Completed) => wire::TurnOutcome::Completed,
        Some(TurnOutcome::Refused) => wire::TurnOutcome::Refused,
        Some(TurnOutcome::ModelFailed) => wire::TurnOutcome::ModelFailed,
        Some(TurnOutcome::ContextFailed) => wire::TurnOutcome::ContextFailed,
        Some(TurnOutcome::StepLimitExceeded) => wire::TurnOutcome::StepLimitExceeded,
        Some(TurnOutcome::StoppedByUser) => wire::TurnOutcome::StoppedByUser,
        None => match end {
            TurnEnd::Completed => wire::TurnOutcome::Completed,
            TurnEnd::StoppedByUser => wire::TurnOutcome::StoppedByUser,
            TurnEnd::Failed(_) | TurnEnd::Fatal(_) => wire::TurnOutcome::Failed,
        },
    };
    (outcome, error)
}

#[cfg(test)]
mod tests {
    use super::session_event;
    use crate::event::{AgentEvent, AgentEventKind, ToolOutcome, preview_tool_output};
    use crate::host::HostEvent;
    use crate::protocol::{SessionEvent, ToolOutcome as WireOutcome};

    fn finish_event(preview: Option<crate::event::ToolOutputPreview>) -> HostEvent {
        HostEvent::Agent {
            task_id: None,
            event: AgentEvent::new(
                "run-wire",
                3,
                Some(1),
                AgentEventKind::ToolFinished {
                    call_id: "c1".into(),
                    tool_name: "file_read".into(),
                    outcome: ToolOutcome::Succeeded,
                    elapsed_ms: 5,
                    output_chars: 11,
                    output_preview: preview,
                },
            ),
        }
    }

    #[test]
    fn wire_conversion_carries_the_output_preview() {
        let event = session_event(
            "run-wire",
            &finish_event(Some(preview_tool_output("wire-output"))),
        )
        .expect("tool/finished maps");
        // The serialized notification actually carries the text.
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("wire-output"), "the wire JSON: {json}");
        let SessionEvent::ToolFinished { output_preview, .. } = event else {
            panic!("not a finish event");
        };
        let preview = output_preview.expect("the preview survives the wire conversion");
        assert_eq!(preview.text, "wire-output");
        assert!(!preview.truncated);
    }

    #[test]
    fn wire_preview_absent_means_no_preview_not_empty_output() {
        let event = session_event("run-wire", &finish_event(None)).expect("tool/finished maps");
        let SessionEvent::ToolFinished {
            ref output_preview, ..
        } = event
        else {
            panic!("not a finish event");
        };
        assert_eq!(output_preview, &None);
        // Absent serializes to NO key — never an empty-string preview.
        let json = serde_json::to_string(&event).unwrap();
        assert!(
            !json.contains("outputPreview"),
            "no key when absent: {json}"
        );

        // An empty output is present-and-empty, which serializes with
        // empty text — distinguishable on the wire from absence.
        let event = session_event("run-wire", &finish_event(Some(preview_tool_output(""))))
            .expect("tool/finished maps");
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"outputPreview\""), "present key: {json}");
        assert!(json.contains("\"text\":\"\""), "empty text: {json}");
    }

    #[test]
    fn old_wire_json_without_preview_deserializes() {
        let raw = r#"{"kind":"tool/finished","payload":{"turnId":"run:1","callId":"c1","toolName":"file_read","outcome":"succeeded","elapsedMs":3,"outputChars":10}}"#;
        let event: SessionEvent = serde_json::from_str(raw).unwrap();
        let SessionEvent::ToolFinished {
            output_preview,
            outcome,
            ..
        } = event
        else {
            panic!("not a finish event");
        };
        assert!(matches!(outcome, WireOutcome::Succeeded));
        assert_eq!(output_preview, None);
    }
}
