pub(crate) mod error;
pub(crate) mod tool_group;

pub(crate) use error::AgentError;

use crate::context::exchange::{
    Message, MessageContent, ModelResponse, Role, ToolCall, ToolResult,
};
use crate::event::{
    AgentEvent, AgentEventKind, EventSink, ModelCallPurpose, ModelResponseKind, ToolOutcome,
    TurnOutcome,
};
use crate::model::ModelError;
use crate::model::{Model, ModelOutput, ModelProgressDisplay};
use crate::stop_gate::{AbandonSlot, StopGate};
use crate::tool::ToolError;
use crate::tool::{ConcurrencyGroup, MAX_READ_GROUP, StopClass, ToolRegistry};
use crate::worker::activity::preview_tool_arguments;
use std::io;
use std::time::Instant;
/// Restricted-request display suppression: streamed deltas,
/// aggregated completions AND the display-only final block record of a
/// restricted request never reach the sink or the terminal — suppressed
/// text must not create rows in the host projection either. Everything
/// else (tool facts, response lifecycle, notices the agent itself
/// emits) stays visible.
pub(crate) fn display_suppressed(
    maintenance: bool,
    progress: &crate::model::ModelProgress,
) -> bool {
    maintenance
        && matches!(
            progress,
            crate::model::ModelProgress::TextDelta { .. }
                | crate::model::ModelProgress::MessageCompleted { .. }
                | crate::model::ModelProgress::ResponseBlocks { .. }
        )
}

pub(crate) fn elapsed_ms(started_at: &Instant) -> u64 {
    u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn tool_error_outcome(error: &ToolError) -> ToolOutcome {
    match error {
        ToolError::UnknownTool => ToolOutcome::UnknownTool,
        ToolError::InvalidArguments(_) => ToolOutcome::InvalidArguments,
        ToolError::Execution(_) => ToolOutcome::ExecutionFailed,
        ToolError::Denied => ToolOutcome::Denied,
        ToolError::StoppedByUser(_) | ToolError::AbandonedBusy => ToolOutcome::Stopped,
        ToolError::Abandoned(_) => ToolOutcome::Abandoned,
    }
}

/// Ends a turn the user stopped. Every tool use already has a result, so
/// the next request is well formed; the protocol turn stays open.
fn finish_stopped(
    events: &mut impl EventSink,
    run_id: &str,
    turn_id: u64,
    steps_used: usize,
    turn_started_at: &Instant,
) -> Result<(), AgentError> {
    events.emit(AgentEvent::new(
        run_id,
        turn_id,
        Some(steps_used),
        AgentEventKind::TurnFinished {
            outcome: TurnOutcome::StoppedByUser,
            steps_used,
            elapsed_ms: elapsed_ms(turn_started_at),
        },
    ));
    Err(AgentError::StoppedByUser)
}

/// The `ModelError` a turn sees when its wait on the request ends because
/// a stop was accepted. Whether THIS request ever reached the network is
/// decided by comparing the gate's attempt count against the baseline
/// captured when its dispatch began — earlier steps may already have
/// counted attempts of their own.
fn stop_model_error(stop: &StopGate, attempts_before_dispatch: u32) -> ModelError {
    let cause = stop
        .cause()
        .map_or("unknown", crate::stop_gate::StopCause::as_str);
    if stop.attempts_begun() > attempts_before_dispatch {
        ModelError::stopped(format!(
            "request interrupted in flight by a stop request (cause={cause}); the request had already started, its result was not persisted"
        ))
    } else {
        ModelError::stopped(format!(
            "turn stopped before the model request was sent (cause={cause}); no request was sent, nothing was persisted"
        ))
    }
}

fn role_name(role: &Role) -> &str {
    match role {
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

pub(crate) fn print_message(message: &Message) {
    match &message.content {
        MessageContent::Text(content) => {
            println!("[{}] {}", role_name(&message.role), content);
        }
        MessageContent::ToolCall(tool_call) => {
            println!(
                "[assistant tool_call id={}] {}({})",
                tool_call.id, tool_call.name, tool_call.arguments
            );
        }
        MessageContent::ToolResult(tool_result) => {
            println!(
                "[tool call_id={} error={}] {}",
                tool_result.call_id, tool_result.is_error, tool_result.output
            );
        }
    }
}

pub(crate) fn print_history(history: &[Message]) {
    for (index, message) in history.iter().enumerate() {
        print!("{}. ", index + 1);
        print_message(message);
    }
}

pub(crate) fn create_text_message(role: Role, content: &str) -> Message {
    Message {
        role,
        content: MessageContent::Text(content.to_string()),
    }
}

pub(crate) fn create_tool_call_message(tool_call: ToolCall) -> Message {
    Message {
        role: Role::Assistant,
        content: MessageContent::ToolCall(tool_call),
    }
}

pub(crate) fn create_tool_result_message(tool_result: ToolResult) -> Message {
    Message {
        role: Role::Tool,
        content: MessageContent::ToolResult(tool_result),
    }
}

/// Runs the calls of one group at once: `ToolStarted` for every call before
/// any runs, `ToolFinished` as each completes, results in call order.
///
/// Stop races here: an `Atomic` call that already started runs to
/// completion; an `Abandonable` call is raced against the gate. If the stop
/// wins, its blocking task is left in the background (at its next
/// cooperative checkpoint it exits on its own), the call's result is
/// `Abandoned` — never persisted as output — and the session's abandon slot
/// stays occupied until the task really returns.
pub(crate) async fn execute_tool_group(
    tools: &ToolRegistry,
    events: &mut impl EventSink,
    run_id: &str,
    turn_id: u64,
    step_number: usize,
    calls: &[&ToolCall],
    gate: &StopGate,
    abandon: &AbandonSlot,
) -> Vec<Result<String, ToolError>> {
    use futures_util::stream::{FuturesUnordered, StreamExt};
    for tool_call in calls {
        events.emit(AgentEvent::new(
            run_id,
            turn_id,
            Some(step_number),
            AgentEventKind::ToolStarted {
                call_id: tool_call.id.clone(),
                tool_name: tool_call.name.clone(),
            },
        ));
    }
    let started_at = Instant::now();
    type CallFuture<'a> = std::pin::Pin<
        Box<dyn std::future::Future<Output = (usize, Result<String, ToolError>)> + Send + 'a>,
    >;
    let mut running: FuturesUnordered<CallFuture> = FuturesUnordered::new();
    let mut results: Vec<Option<Result<String, ToolError>>> = calls.iter().map(|_| None).collect();
    // Admission happens in two phases. The first is the existing
    // synchronous per-call arbitration — gate, then abandon slot —
    // collecting claims; the second counts the admitted reads and marks
    // their shared-budget flag BEFORE any future exists. `push` does not
    // poll, so splitting the loop changes neither the stop race nor the
    // admission order, and no query can observe its budget flag unset.
    let batch = abandon.open_batch();
    let mut admissions: Vec<Option<Result<crate::stop_gate::AbandonClaim, ()>>> =
        calls.iter().map(|_| None).collect();
    for (index, tool_call) in calls.iter().enumerate() {
        // First-come-first-served arbitration at the gate's mutex: a stop
        // accepted before this instant refuses the start; an admission
        // granted before the stop cannot be revoked — atomic tools run
        // once started, never rolled back.
        if let Err(stopped) = gate.begin_dispatch() {
            let mut slot = None;
            record_call_result(
                events,
                run_id,
                turn_id,
                step_number,
                tool_call,
                &started_at,
                &mut slot,
                Err(ToolError::StoppedByUser(Some(stopped.cause))),
            );
            results[index] = slot;
            continue;
        }
        if tools.stop_class(tool_call) == StopClass::Abandonable {
            match abandon.begin(batch) {
                Ok(claim) => admissions[index] = Some(Ok(claim)),
                Err(()) => {
                    record_call_result(
                        events,
                        run_id,
                        turn_id,
                        step_number,
                        tool_call,
                        &started_at,
                        &mut results[index],
                        Err(ToolError::AbandonedBusy),
                    );
                }
            }
        } else {
            admissions[index] = Some(Err(()));
        }
    }
    // A read counts as executed for the budget rule once the slot admitted
    // it: it passed the gate, the permission screen (before this function)
    // and the batch check. Two or more admitted reads share the budget.
    let admitted_reads = admissions
        .iter()
        .filter(|admission| matches!(admission, Some(Ok(_))))
        .count();
    if admitted_reads > 1 {
        for claim in admissions
            .iter_mut()
            .flatten()
            .filter_map(|admission| admission.as_mut().ok())
        {
            claim.shared_budget = true;
        }
    }
    for (index, tool_call) in calls.iter().enumerate() {
        let Some(admission) = admissions[index].take() else {
            continue;
        };
        match admission {
            Ok(claim) => {
                // The call races the stop gate inside its own future:
                // if the stop was accepted first, the blocking task is
                // left in the background (its cancel flag lets it exit
                // at the next checkpoint) and the result is
                // `Abandoned` — never persisted as output. Only the
                // cancel handle is shared; the claim itself moves
                // straight into `execute_cancellable` so the slot is
                // released exactly when the work really ends.
                running.push(Box::pin(async move {
                    let cancel = claim.cancel.clone();
                    let call = tools.execute_cancellable(tool_call, claim);
                    let stopped = gate.wait_stopped();
                    futures_util::pin_mut!(call, stopped);
                    let result = match futures_util::future::select(call, stopped).await {
                        futures_util::future::Either::Left((result, _)) => result,
                        futures_util::future::Either::Right(((), _)) => {
                            cancel.store(true, std::sync::atomic::Ordering::Release);
                            Err(ToolError::Abandoned(
                                gate.cause()
                                    .unwrap_or(crate::stop_gate::StopCause::ManualStop),
                            ))
                        }
                    };
                    (index, result)
                }));
            }
            Err(()) => {
                running.push(Box::pin(
                    async move { (index, tools.execute(tool_call).await) },
                ));
            }
        }
    }
    while let Some((index, result)) = running.next().await {
        record_call_result(
            events,
            run_id,
            turn_id,
            step_number,
            calls[index],
            &started_at,
            &mut results[index],
            result,
        );
    }
    results
        .into_iter()
        .map(|result| result.expect("every started call completes"))
        .collect()
}

fn record_call_result(
    events: &mut impl EventSink,
    run_id: &str,
    turn_id: u64,
    step_number: usize,
    tool_call: &ToolCall,
    started_at: &Instant,
    slot: &mut Option<Result<String, ToolError>>,
    result: Result<String, ToolError>,
) {
    let (outcome, output_chars, output_preview) = match &result {
        Ok(output) => (
            ToolOutcome::Succeeded,
            output.chars().count(),
            crate::event::preview_tool_output(output),
        ),
        // A failed call's live display is the error itself (the same
        // `error: …` line the outcome counting already used); the
        // persisted truth — the materialized payload — is written by
        // the result writer later and stays history's business.
        Err(error) => {
            let text = format!("error: {}", error);
            (
                tool_error_outcome(error),
                text.chars().count(),
                crate::event::preview_tool_output(&text),
            )
        }
    };
    events.emit(AgentEvent::new(
        run_id,
        turn_id,
        Some(step_number),
        AgentEventKind::ToolFinished {
            call_id: tool_call.id.clone(),
            tool_name: tool_call.name.clone(),
            outcome,
            elapsed_ms: elapsed_ms(started_at),
            output_chars,
            output_preview: Some(output_preview),
        },
    ));
    *slot = Some(result);
}

pub(crate) fn finish_tool_without_execution(
    events: &mut impl EventSink,
    run_id: &str,
    turn_id: u64,
    step_number: usize,
    tool_call: &ToolCall,
    error: ToolError,
) -> Result<String, ToolError> {
    let outcome = tool_error_outcome(&error);
    let output = format!("error: {}", error);

    events.emit(AgentEvent::new(
        run_id,
        turn_id,
        Some(step_number),
        AgentEventKind::ToolFinished {
            call_id: tool_call.id.clone(),
            tool_name: tool_call.name.clone(),
            outcome,
            elapsed_ms: 0,
            output_chars: output.chars().count(),
            output_preview: Some(crate::event::preview_tool_output(&output)),
        },
    ));

    Err(error)
}

/// Turns an execution result into the `(output, is_error)` pair that is
/// persisted for a call — the same error payload and runtime-notification
/// wrapping the dispatch path writes for every result.
pub(crate) fn materialize_tool_output(
    model: &mut impl Model,
    execution_result: Result<String, ToolError>,
) -> Result<(String, bool), ModelError> {
    let (tool_output, is_error) = match execution_result {
        Ok(output) => (output, false),
        Err(error) => {
            let message = error.to_string();
            let code = [
                "StoppedByUser",
                "InvalidArguments",
                "UnknownRef",
                "ScopeDenied",
                "RevisionConflict",
                "Conflict",
                "ValidationFailed",
                "CursorExpired",
                "InvalidPointer",
                "BudgetExceeded",
                "PersistenceFailed",
            ]
            .into_iter()
            .find(|code| message.contains(code))
            .unwrap_or(match error {
                ToolError::InvalidArguments(_) => "InvalidArguments",
                ToolError::Denied => "ScopeDenied",
                ToolError::UnknownTool => "UnknownRef",
                ToolError::Execution(_) => "ExecutionFailed",
                ToolError::StoppedByUser(_) | ToolError::AbandonedBusy => "StoppedByUser",
                ToolError::Abandoned(_) => "StoppedByUser",
            });
            let revision = model
                .context()
                .lock()
                .map_err(|_| ModelError::Persistence("context lock poisoned".into()))?
                .view_revision();
            let embedded = message.find('{').and_then(|index| {
                serde_json::from_str::<serde_json::Value>(&message[index..]).ok()
            });
            let payload = embedded
                .filter(|value| value.get("error").is_some())
                .unwrap_or_else(|| {
                    serde_json::json!({
                        "error": code,
                        "message": message,
                        "current_revision": revision,
                        "committed": false
                    })
                });
            (payload.to_string(), true)
        }
    };
    Ok((tool_output, is_error))
}

/// A persisted `ModelResponse::ToolCalls` whose dispatch a stop
/// pre-empted: the output is already committed and may not be replayed,
/// so every call gets the same `StoppedByUser` result the dispatch path
/// writes, in call order — the other half of the output/stop race's
/// invariant (§3.2). A persistence failure ends the turn as a failure,
/// never as a silent orphan.
fn finish_unexecuted_tool_calls(
    model: &mut impl Model,
    events: &mut impl EventSink,
    run_id: &str,
    turn_id: u64,
    step_number: usize,
    tool_calls: &[ToolCall],
    stop: &StopGate,
    history: &mut Vec<Message>,
    is_ui: bool,
    turn_started_at: &Instant,
) -> Result<(), AgentError> {
    for tool_call in tool_calls {
        let (arguments_preview, arguments_truncated) = preview_tool_arguments(&tool_call.arguments);
        events.emit(AgentEvent::new(
            run_id,
            turn_id,
            Some(step_number),
            AgentEventKind::ToolProposed {
                call_id: tool_call.id.clone(),
                tool_name: tool_call.name.clone(),
                arguments_chars: tool_call.arguments.chars().count(),
                arguments_preview,
                arguments_truncated,
            },
        ));
        let error = finish_tool_without_execution(
            events,
            run_id,
            turn_id,
            step_number,
            tool_call,
            ToolError::StoppedByUser(stop.cause()),
        )
        .expect_err("a call that never ran always errors");
        let (tool_output, is_error) = materialize_tool_output(model, Err(error))?;
        let tool_result = ToolResult {
            call_id: tool_call.id.clone(),
            output: tool_output,
            is_error,
        };
        let commit_result = model.append_tool_result(&tool_result).map_err(|error| {
            ModelError::Persistence(format!(
                "failed to persist result for tool call `{}`: {}; stopping without retrying the tool",
                tool_result.call_id, error
            ))
        });
        let assistant_tool_call = create_tool_call_message(tool_call.clone());
        if !is_ui {
            print_message(&assistant_tool_call);
        }
        history.push(assistant_tool_call);
        let tool_result_message = create_tool_result_message(tool_result);
        if !is_ui {
            print_message(&tool_result_message);
        }
        history.push(tool_result_message);
        if let Err(error) = commit_result {
            events.emit(AgentEvent::new(
                run_id,
                turn_id,
                Some(step_number),
                AgentEventKind::TurnFinished {
                    outcome: TurnOutcome::ContextFailed,
                    steps_used: step_number,
                    elapsed_ms: elapsed_ms(turn_started_at),
                },
            ));
            return Err(error.into());
        }
    }
    Ok(())
}

pub(crate) fn request_tool_approval(
    tools: &ToolRegistry,
    events: &mut impl EventSink,
    run_id: &str,
    turn_id: u64,
    step_number: usize,
    tool_call: &ToolCall,
) -> Result<bool, ToolError> {
    if events.is_ui() {
        return Err(ToolError::Execution(String::from(
            "interactive approval is unavailable in the TUI; this tool call was denied",
        )));
    }
    let preview = tools.approval_preview(tool_call)?;

    events.emit(AgentEvent::new(
        run_id,
        turn_id,
        Some(step_number),
        AgentEventKind::ApprovalRequested {
            call_id: tool_call.id.clone(),
            tool_name: tool_call.name.clone(),
        },
    ));

    println!("[approval required] tool={}", tool_call.name);
    println!("[preview]\n{}", preview);
    println!("Approve this tool call? [y/N]");

    let mut answer = String::new();
    let bytes_read = match io::stdin().read_line(&mut answer) {
        Ok(bytes_read) => bytes_read,
        Err(error) => {
            return Err(ToolError::Execution(format!(
                "failed to read approval: {}",
                error
            )));
        }
    };
    let approved = if bytes_read == 0 {
        false
    } else {
        let answer = answer.trim().to_ascii_lowercase();
        matches!(answer.as_str(), "y" | "yes")
    };

    events.emit(AgentEvent::new(
        run_id,
        turn_id,
        Some(step_number),
        AgentEventKind::ApprovalResolved {
            call_id: tool_call.id.clone(),
            tool_name: tool_call.name.clone(),
            approved,
        },
    ));

    Ok(approved)
}

/// One turn's identity and limits: the caller allocates `turn_id`
/// (`next_turn_id`) so it can report the id before the turn runs; the step
/// budget; and the gate that orders an accepted stop against new model
/// attempts and tool calls.
pub(crate) struct TurnControl<'a> {
    pub(crate) turn_id: u64,
    pub(crate) max_steps: usize,
    pub(crate) stop: &'a StopGate,
    pub(crate) abandon: &'a AbandonSlot,
    /// The origin user-role input of this turn commits as (§3.2):
    /// `UserInput` for real users, `RuntimeContinuation` for scheduled
    /// daemon turns.
    pub(crate) input_origin: crate::context::Origin,
}

/// Consecutive calls of one concurrency group form a group, read-only
/// groups at most MAX_READ_GROUP long; a call without a group (writes,
/// unknown tools) runs alone. Pure: the grouping of a whole response is
/// the iteration of this prefix rule — `[R×6, D, D, R, write, R, R,
/// unknown, D]` becomes `[R×4] [R×2] [D,D] [R] [write] [R,R] [unknown]
/// [D]`.
fn leading_group_len(groups: impl IntoIterator<Item = Option<ConcurrencyGroup>>) -> usize {
    let mut length = 0;
    let mut group = None;
    for next in groups {
        match (group, next) {
            (None, None) => return length.max(1),
            (None, Some(kind)) => {
                group = Some(kind);
                length = 1;
            }
            (Some(kind), Some(next_kind)) if kind == next_kind => {
                length += 1;
                if kind == ConcurrencyGroup::ReadOnly && length == MAX_READ_GROUP {
                    return length;
                }
            }
            (Some(_), _) => return length,
        }
    }
    length
}

pub(crate) async fn run_agent(
    model: &mut impl Model,
    tools: &ToolRegistry,
    events: &mut impl EventSink,
    run_id: &str,
    initial_message: Message,
    history: &mut Vec<Message>,
    control: TurnControl<'_>,
) -> Result<(), AgentError> {
    let TurnControl {
        turn_id,
        max_steps,
        stop,
        abandon,
        input_origin,
    } = control;
    let turn_started_at = Instant::now();
    let is_ui = events.is_ui();

    events.emit(AgentEvent::new(
        run_id,
        turn_id,
        None,
        AgentEventKind::TurnStarted { max_steps },
    ));
    if !is_ui {
        print_message(&initial_message);
    }
    let mut pending_model_inputs = vec![initial_message.clone()];
    history.push(initial_message);

    let tool_definitions = tools.definitions();

    for step in 0..max_steps {
        let step_number = step + 1;
        // The first request always goes out: the user input is only committed
        // to the context by the model request itself.
        if step > 0 && stop.is_stopped() {
            return finish_stopped(events, run_id, turn_id, step, &turn_started_at);
        }
        events.emit(AgentEvent::new(
            run_id,
            turn_id,
            Some(step_number),
            AgentEventKind::StepStarted,
        ));

        if !is_ui {
            println!("[agent step {}/{}]", step_number, max_steps);
        }
        events.progress(crate::model::ModelProgress::ResponseStarted { step: step_number });
        let model_started_at = Instant::now();
        events.emit(AgentEvent::new(
            run_id,
            turn_id,
            Some(step_number),
            AgentEventKind::ModelStarted {
                purpose: ModelCallPurpose::AgentResponse,
            },
        ));
        let model_inputs = std::mem::take(&mut pending_model_inputs);
        let writer: Box<dyn io::Write + Send> = if is_ui {
            Box::new(io::sink())
        } else {
            Box::new(io::stdout())
        };
        let mut display = ModelProgressDisplay::new(writer);
        let progress_context = model.context();
        let result = {
            let mut on_progress = |progress: crate::model::ModelProgress| {
                let compression_only = progress_context
                    .lock()
                    .is_ok_and(|runtime| runtime.restricted());
                if display_suppressed(compression_only, &progress) {
                    return;
                }
                events.progress(progress.clone());
                display.show(progress);
            };

            match model.prepare_response(
                model_inputs.as_slice(),
                tool_definitions.as_slice(),
                &mut on_progress,
                stop,
                input_origin,
            ) {
                // Preparation finished synchronously through its own
                // P-step boundary checks: only the network wait below is
                // raced against the stop.
                Ok(prepared) => {
                    // Baseline for "did THIS dispatch start an attempt":
                    // attempts earlier steps began are counted in the
                    // gate's total but say nothing about this request.
                    let attempts_before_dispatch = stop.attempts_begun();
                    let dispatch = std::pin::pin!(model.dispatch(prepared, &mut on_progress, stop));
                    // A stop accepted while the request is in flight does not kill
                    // the HTTP exchange — an in-flight request must end, not die —
                    // but it ends the turn's wait so the turn can close out.
                    let stopped = std::pin::pin!(stop.wait_stopped());
                    match futures_util::future::select(dispatch, stopped).await {
                        futures_util::future::Either::Left((result, _)) => result,
                        futures_util::future::Either::Right(((), _)) => {
                            Err(stop_model_error(stop, attempts_before_dispatch))
                        }
                    }
                }
                // A stop seen at a P-step boundary is a stopped turn,
                // never a model failure; context writes already done.
                Err(error) => Err(error),
            }
        };
        if !progress_context
            .lock()
            .is_ok_and(|runtime| runtime.restricted())
        {
            display.finish(&result);
        }
        let (model_response, native_closed, response_source) = match result {
            Ok(ModelOutput {
                response,
                native_closed,
                elapsed_ms: response_elapsed_ms,
                usage,
                source_message_id,
            }) => {
                // The model saved this usage together with its output.
                let response_kind = match &response {
                    ModelResponse::FinalAnswer(_) => ModelResponseKind::FinalAnswer,
                    ModelResponse::Commentary(_) => ModelResponseKind::Commentary,
                    ModelResponse::Refusal(_) => ModelResponseKind::Refusal,
                    ModelResponse::ToolCalls(_) => ModelResponseKind::ToolCall,
                };

                events.emit(AgentEvent::new(
                    run_id,
                    turn_id,
                    Some(step_number),
                    AgentEventKind::ModelFinished {
                        purpose: ModelCallPurpose::AgentResponse,
                        response_kind,
                        elapsed_ms: response_elapsed_ms,
                        usage,
                    },
                ));
                // Producer evidence only: the id the provider captured
                // inside its own commit lock. No evidence, no dedup —
                // never a later high-water guess.
                (response, native_closed, source_message_id)
            }

            Err(error) => {
                // A request rejected while it was being prepared, or
                // dropped because a stop won the race, ends the turn as
                // StoppedByUser — never as a model failure. The error text
                // distinguishes "no request was sent" from "interrupted in
                // flight" via `attempts_begun`.
                if error.is_stopped() {
                    events.emit(AgentEvent::new(
                        run_id,
                        turn_id,
                        Some(step_number),
                        AgentEventKind::ModelFailed {
                            purpose: ModelCallPurpose::AgentResponse,
                            elapsed_ms: elapsed_ms(&model_started_at),
                            error: Some(error.to_string()),
                            response: None,
                        },
                    ));
                    return finish_stopped(events, run_id, turn_id, step_number, &turn_started_at);
                }
                if let Some(usage) = error
                    .diagnostic()
                    .and_then(|diagnostic| diagnostic.usage.as_ref())
                {
                    model.context().lock()
                        .map_err(|_| ModelError::Persistence("context lock poisoned".into()))?
                        .record_usage(usage)
                        .map_err(|save_error| ModelError::Persistence(format!(
                            "model failed: {error}; also failed to preserve its usage: {save_error}"
                        )))?;
                }
                if error.to_string().contains("BudgetBlocked") {
                    events.emit(AgentEvent::new(
                        run_id,
                        turn_id,
                        Some(step_number),
                        AgentEventKind::BudgetBlocked {
                            message: error.to_string(),
                        },
                    ));
                }
                events.progress(crate::model::ModelProgress::ResponseFailed {
                    message: error.to_string(),
                });
                events.emit(AgentEvent::new(
                    run_id,
                    turn_id,
                    Some(step_number),
                    AgentEventKind::ModelFailed {
                        purpose: ModelCallPurpose::AgentResponse,
                        elapsed_ms: elapsed_ms(&model_started_at),
                        error: Some(error.to_string()),
                        response: error.diagnostic().cloned().map(Box::new),
                    },
                ));

                events.emit(AgentEvent::new(
                    run_id,
                    turn_id,
                    Some(step_number),
                    AgentEventKind::TurnFinished {
                        outcome: TurnOutcome::ModelFailed,
                        steps_used: step_number,
                        elapsed_ms: elapsed_ms(&turn_started_at),
                    },
                ));

                return Err(error.into());
            }
        };

        // A stop accepted while the response raced back skips the report
        // and the preview it feeds: no new forecast may start after it.
        if stop.is_stopped() {
            // The response was already persisted; kept tool calls need
            // their "not executed" results or the context orphans them.
            if let ModelResponse::ToolCalls(tool_calls) = &model_response {
                finish_unexecuted_tool_calls(
                    model,
                    events,
                    run_id,
                    turn_id,
                    step_number,
                    tool_calls,
                    stop,
                    history,
                    is_ui,
                    &turn_started_at,
                )?;
            }
            return finish_stopped(events, run_id, turn_id, step_number, &turn_started_at);
        }
        // The step event carries the serialized report document —
        // byte-for-byte the untyped report's value, keys sorted by the
        // JSON object as always.
        let report = serde_json::to_value(
            model
                .context()
                .lock()
                .map_err(|_| ModelError::Persistence("context lock poisoned".into()))?
                .context_report()
                .map_err(|e| ModelError::Persistence(e.to_string()))?,
        )
        .map_err(|e| ModelError::Persistence(e.to_string()))?;
        events.emit(AgentEvent::new(
            run_id,
            turn_id,
            Some(step_number),
            AgentEventKind::ContextStatusUpdated { report },
        ));
        // A restricted (compression-only) response that closes without
        // tool calls cannot recover the budget; the turn ends here.
        if !matches!(&model_response, ModelResponse::ToolCalls(_))
            && model
                .context()
                .lock()
                .map_err(|_| ModelError::Persistence("context lock poisoned".into()))?
                .restricted()
        {
            let message = String::from(
                "BudgetBlocked: the restricted compression response closed without tool calls; the context still does not fit",
            );
            events.emit(AgentEvent::new(
                run_id,
                turn_id,
                Some(step_number),
                AgentEventKind::BudgetBlocked {
                    message: message.clone(),
                },
            ));
            events.emit(AgentEvent::new(
                run_id,
                turn_id,
                Some(step_number),
                AgentEventKind::TurnFinished {
                    outcome: TurnOutcome::ContextFailed,
                    steps_used: step_number,
                    elapsed_ms: elapsed_ms(&turn_started_at),
                },
            ));
            return Err(ModelError::Configuration(message).into());
        }
        if native_closed && matches!(&model_response, ModelResponse::FinalAnswer(_)) {
            // Compression already committed in its own tool step, so the
            // final answer only closes the protocol turn. A stop accepted
            // before this write does not replay it: the turn ends stopped
            // with the turn still open, which the projection handles.
            if stop.is_stopped() {
                return finish_stopped(events, run_id, turn_id, step_number, &turn_started_at);
            }
            if let Err(error) = model
                .context()
                .lock()
                .map_err(|_| ModelError::Persistence("context lock poisoned".into()))?
                .close_protocol_turn()
            {
                events.emit(AgentEvent::new(
                    run_id,
                    turn_id,
                    Some(step_number),
                    AgentEventKind::TurnFinished {
                        outcome: TurnOutcome::ContextFailed,
                        steps_used: step_number,
                        elapsed_ms: elapsed_ms(&turn_started_at),
                    },
                ));
                return Err(
                    ModelError::Persistence(format!("turn close save failed: {error}")).into(),
                );
            }
        }
        match model_response {
            ModelResponse::Commentary(content) => {
                events.progress(crate::model::ModelProgress::ResponseCompleted);
                events.progress(crate::model::ModelProgress::MessageCompleted {
                    kind: crate::model::ModelTextKind::Commentary,
                    text: content.clone(),
                    source_message_id: response_source,
                });
                let message = create_text_message(Role::Assistant, &content);
                history.push(message);
            }
            ModelResponse::Refusal(content) => {
                events.progress(crate::model::ModelProgress::ResponseCompleted);
                events.progress(crate::model::ModelProgress::MessageCompleted {
                    kind: crate::model::ModelTextKind::Refusal,
                    text: content.clone(),
                    source_message_id: response_source,
                });
                let message = create_text_message(Role::Assistant, &content);
                history.push(message);
                events.emit(AgentEvent::new(
                    run_id,
                    turn_id,
                    Some(step_number),
                    AgentEventKind::TurnFinished {
                        outcome: TurnOutcome::Refused,
                        steps_used: step_number,
                        elapsed_ms: elapsed_ms(&turn_started_at),
                    },
                ));
                return Ok(());
            }
            ModelResponse::FinalAnswer(content) => {
                // A stop accepted while the answer/report was being
                // finished ends the turn before any new prediction.
                if stop.is_stopped() {
                    return finish_stopped(events, run_id, turn_id, step_number, &turn_started_at);
                }
                model.preview(tool_definitions.as_slice())?;
                let pending = model
                    .context()
                    .lock()
                    .map_err(|_| ModelError::Persistence("context lock poisoned".into()))?
                    .pending_delivery_intents()
                    .map_err(|e| ModelError::Persistence(e.to_string()))?;
                if !pending.is_empty() {
                    events.progress(crate::model::ModelProgress::Notice {
                        text: format!(
                            "仍待处理（未自动履行，不增加模型步骤）：{}",
                            serde_json::to_string(&pending)
                                .map_err(|e| ModelError::Serialization(e.to_string()))?
                        ),
                    });
                }
                events.progress(crate::model::ModelProgress::ResponseCompleted);
                events.progress(crate::model::ModelProgress::MessageCompleted {
                    kind: crate::model::ModelTextKind::Answer,
                    text: content.clone(),
                    source_message_id: response_source,
                });
                let assistant_message = create_text_message(Role::Assistant, &content);

                history.push(assistant_message);

                events.emit(AgentEvent::new(
                    run_id,
                    turn_id,
                    Some(step_number),
                    AgentEventKind::TurnFinished {
                        outcome: TurnOutcome::Completed,
                        steps_used: step_number,
                        elapsed_ms: elapsed_ms(&turn_started_at),
                    },
                ));
                return Ok(());
            }

            ModelResponse::ToolCalls(tool_calls) => {
                events.progress(crate::model::ModelProgress::ResponseCompleted);
                // Consecutive calls of one concurrency group form a group,
                // read-only groups at most MAX_READ_GROUP long; a call
                // without a group (writes, unknown tools) runs alone. A
                // group's results are written back in call order once all
                // are done.
                let mut remaining = tool_calls.as_slice();
                while !remaining.is_empty() {
                    let size = leading_group_len(
                        remaining.iter().map(|call| tools.concurrency_group(call)),
                    );
                    let (group, rest) = remaining.split_at(size);
                    remaining = rest;
                    let group_context = crate::agent::tool_group::ToolGroupContext {
                        tools,
                        run_id,
                        turn_id,
                        step_number,
                        stop,
                        abandon,
                        is_ui,
                        turn_started_at: &turn_started_at,
                    };
                    let group_finished = crate::agent::tool_group::run_tool_group(
                        model,
                        events,
                        &group_context,
                        group,
                        history,
                    )
                    .await;
                    if let Some(failure) = group_finished {
                        return Err(failure);
                    }
                }
            }
        }
        // A stop accepted while the tool calls and their results were
        // being finished ends the turn here — no forecast for a next
        // step that will not run.
        if stop.is_stopped() {
            return finish_stopped(events, run_id, turn_id, step_number, &turn_started_at);
        }
        model.preview(tool_definitions.as_slice())?;
    }

    if stop.is_stopped() {
        return finish_stopped(events, run_id, turn_id, max_steps, &turn_started_at);
    }
    events.emit(AgentEvent::new(
        run_id,
        turn_id,
        Some(max_steps),
        AgentEventKind::TurnFinished {
            outcome: TurnOutcome::StepLimitExceeded,
            steps_used: max_steps,
            elapsed_ms: elapsed_ms(&turn_started_at),
        },
    ));
    Err(AgentError::StepLimitExceeded)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod group_tests;
