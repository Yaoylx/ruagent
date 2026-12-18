use super::{AgentEvent, AgentEventKind, TraceReadIssue, TraceReadIssueKind};
use std::collections::{HashMap, HashSet};

#[derive(Debug)]
struct ToolProposalIdentity {
    tool_name: String,
    step: Option<usize>,
}

#[derive(Debug, Default)]
pub(super) struct TurnValidationState {
    turn_started: bool,
    turn_finished: bool,

    model_in_flight: bool,

    proposed_tools: HashMap<String, ToolProposalIdentity>,
    approval_requested: HashSet<String>,
    approval_resolved: HashSet<String>,

    started_tools: HashSet<String>,
    finished_tools: HashSet<String>,
}

pub(super) fn validate_event_sequence(
    event: &AgentEvent,
    line_number: usize,
    last_sequence: &mut Option<u64>,
    issues: &mut Vec<TraceReadIssue>,
) {
    if event.sequence == 0 {
        return;
    }

    match *last_sequence {
        None => {
            // The sequence allocator is process-global across runs, so a
            // run-filtered view almost never starts at 1 and legitimately
            // contains gaps where other runs consumed numbers. Only the
            // first observation seeds the cursor; no gap is inferred.
            *last_sequence = Some(event.sequence);
        }

        Some(previous) if event.sequence == previous => {
            issues.push(TraceReadIssue {
                line_number,
                kind: TraceReadIssueKind::DuplicateSequence {
                    sequence: event.sequence,
                },
            });
        }

        Some(previous) if event.sequence < previous => {
            issues.push(TraceReadIssue {
                line_number,
                kind: TraceReadIssueKind::OutOfOrderSequence {
                    previous,
                    found: event.sequence,
                },
            });
        }

        Some(previous) => {
            // Monotonic increase is still tracked so duplicate and
            // out-of-order detection keep working, but a forward jump is
            // not reported: it is the normal signature of a shared
            // process-global allocator, not evidence of a missing line.
            *last_sequence = Some(event.sequence);
        }
    }
}

pub(super) fn validate_turn_lifecycle(
    event: &AgentEvent,
    line_number: usize,
    state: &mut TurnValidationState,
    issues: &mut Vec<TraceReadIssue>,
) {
    if state.turn_finished {
        issues.push(TraceReadIssue {
            line_number,
            kind: TraceReadIssueKind::EventAfterTurnFinished,
        });

        return;
    }
    match &event.kind {
        AgentEventKind::TurnStarted { .. } => {
            if state.turn_started {
                issues.push(TraceReadIssue {
                    line_number,
                    kind: TraceReadIssueKind::DuplicateTurnStarted,
                });
            } else {
                state.turn_started = true;
            }
        }

        AgentEventKind::TurnFinished { .. } => {
            state.turn_finished = true;
        }

        _ => {}
    }
}

pub(super) fn validate_model_lifecycle(
    event: &AgentEvent,
    line_number: usize,
    state: &mut TurnValidationState,
    issues: &mut Vec<TraceReadIssue>,
) {
    if state.turn_finished {
        return;
    }

    match &event.kind {
        AgentEventKind::ModelStarted { .. } => {
            if state.model_in_flight {
                issues.push(TraceReadIssue {
                    line_number,
                    kind: TraceReadIssueKind::DuplicateModelStarted,
                });
            } else {
                state.model_in_flight = true;
            }
        }
        AgentEventKind::ModelFinished { .. } => {
            if state.model_in_flight {
                state.model_in_flight = false;
            } else {
                issues.push(TraceReadIssue {
                    line_number,
                    kind: TraceReadIssueKind::ModelFinishedWithoutStart,
                });
            }
        }
        AgentEventKind::ModelFailed { .. } => {
            if state.model_in_flight {
                state.model_in_flight = false;
            } else {
                issues.push(TraceReadIssue {
                    line_number,
                    kind: TraceReadIssueKind::ModelFailedWithoutStart,
                });
            }
        }
        AgentEventKind::TurnFinished { .. } if state.model_in_flight => {
            issues.push(TraceReadIssue {
                line_number,
                kind: TraceReadIssueKind::ModelStillInFlightAtTurnFinished,
            });
        }

        _ => {}
    }
}

pub(super) fn validate_tool_lifecycle(
    event: &AgentEvent,
    line_number: usize,
    state: &mut TurnValidationState,
    issues: &mut Vec<TraceReadIssue>,
) {
    if state.turn_finished {
        return;
    }

    match &event.kind {
        AgentEventKind::ToolProposed {
            call_id, tool_name, ..
        } => {
            if state.proposed_tools.contains_key(call_id) {
                issues.push(TraceReadIssue {
                    line_number,
                    kind: TraceReadIssueKind::DuplicateToolProposed {
                        call_id: call_id.clone(),
                    },
                });
                validate_tool_identity(call_id, tool_name, event.step, line_number, state, issues);
            } else {
                state.proposed_tools.insert(
                    call_id.clone(),
                    ToolProposalIdentity {
                        tool_name: tool_name.clone(),
                        step: event.step,
                    },
                );
            }
        }

        AgentEventKind::ApprovalRequested { call_id, tool_name } => {
            validate_tool_identity(call_id, tool_name, event.step, line_number, state, issues);
            if !state.proposed_tools.contains_key(call_id) {
                issues.push(TraceReadIssue {
                    line_number,
                    kind: TraceReadIssueKind::ApprovalRequestedWithoutProposal {
                        call_id: call_id.clone(),
                    },
                });
            }

            if !state.approval_requested.insert(call_id.clone()) {
                issues.push(TraceReadIssue {
                    line_number,
                    kind: TraceReadIssueKind::DuplicateApprovalRequested {
                        call_id: call_id.clone(),
                    },
                });
            }
        }

        AgentEventKind::ApprovalResolved {
            call_id, tool_name, ..
        } => {
            validate_tool_identity(call_id, tool_name, event.step, line_number, state, issues);
            if !state.approval_requested.contains(call_id) {
                issues.push(TraceReadIssue {
                    line_number,
                    kind: TraceReadIssueKind::ApprovalResolvedWithoutRequest {
                        call_id: call_id.clone(),
                    },
                });
            }

            if !state.approval_resolved.insert(call_id.clone()) {
                issues.push(TraceReadIssue {
                    line_number,
                    kind: TraceReadIssueKind::DuplicateApprovalResolved {
                        call_id: call_id.clone(),
                    },
                });
            }
        }

        AgentEventKind::ToolStarted { call_id, tool_name } => {
            validate_tool_identity(call_id, tool_name, event.step, line_number, state, issues);
            if !state.proposed_tools.contains_key(call_id) {
                issues.push(TraceReadIssue {
                    line_number,
                    kind: TraceReadIssueKind::ToolStartedWithoutProposal {
                        call_id: call_id.clone(),
                    },
                });
            }

            if !state.started_tools.insert(call_id.clone()) {
                issues.push(TraceReadIssue {
                    line_number,
                    kind: TraceReadIssueKind::DuplicateToolStarted {
                        call_id: call_id.clone(),
                    },
                });
            }
        }

        AgentEventKind::ToolFinished {
            call_id, tool_name, ..
        } => {
            validate_tool_identity(call_id, tool_name, event.step, line_number, state, issues);
            if !state.proposed_tools.contains_key(call_id) {
                issues.push(TraceReadIssue {
                    line_number,
                    kind: TraceReadIssueKind::ToolFinishedWithoutProposal {
                        call_id: call_id.clone(),
                    },
                });
            }

            if !state.finished_tools.insert(call_id.clone()) {
                issues.push(TraceReadIssue {
                    line_number,
                    kind: TraceReadIssueKind::DuplicateToolFinished {
                        call_id: call_id.clone(),
                    },
                });
            }
        }

        AgentEventKind::TurnFinished { .. } => {
            let mut in_flight_tools: Vec<&String> = state
                .started_tools
                .difference(&state.finished_tools)
                .collect();

            in_flight_tools.sort();

            for call_id in in_flight_tools {
                issues.push(TraceReadIssue {
                    line_number,
                    kind: TraceReadIssueKind::ToolStillInFlightAtTurnFinished {
                        call_id: call_id.clone(),
                    },
                });
            }
        }

        _ => {}
    }
}

fn validate_tool_identity(
    call_id: &str,
    tool_name: &str,
    step: Option<usize>,
    line_number: usize,
    state: &TurnValidationState,
    issues: &mut Vec<TraceReadIssue>,
) {
    if let Some(identity) = state.proposed_tools.get(call_id) {
        if identity.tool_name != tool_name {
            issues.push(TraceReadIssue {
                line_number,
                kind: TraceReadIssueKind::ToolNameMismatch {
                    call_id: call_id.to_string(),
                    expected: identity.tool_name.clone(),
                    found: tool_name.to_string(),
                },
            });
        }

        if identity.step != step {
            issues.push(TraceReadIssue {
                line_number,
                kind: TraceReadIssueKind::ToolStepMismatch {
                    call_id: call_id.to_string(),
                    expected: identity.step,
                    found: step,
                },
            });
        }
    }
}
