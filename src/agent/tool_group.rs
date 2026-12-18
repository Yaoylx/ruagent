//! One tool group's admission and commit (M4 §5.2), extracted from
//! `run_agent`: every call of the group first becomes a `CallPlan` —
//! approved calls run (in group, concurrently, through the shared
//! executor), refused calls finish in place with their typed error —
//! and the write-back happens strictly in call order. Invariants
//! preserved verbatim: approval before execution; in-group
//! concurrency; a refused call occupies its original position; a
//! commit failure ends the turn immediately without retrying tools;
//! the stop gate's checkpoints do not move.

use crate::agent::{
    create_tool_call_message, create_tool_result_message, elapsed_ms,
    finish_tool_without_execution, materialize_tool_output, print_message, request_tool_approval,
};
use crate::context::exchange::{Message, ToolCall, ToolResult};
use crate::event::{AgentEvent, AgentEventKind, EventSink, TurnOutcome};
use crate::model::{Model, ModelError};
use crate::stop_gate::{AbandonSlot, StopGate};
use crate::tool::{ToolError, ToolPermission, ToolRegistry};
use std::time::Instant;

/// What one call of the group becomes after the admission pass (M4
/// §5.2): either it runs — the executor fills the slot — or it is
/// already finished with its typed error, in place, never executed.
/// The enum replaces the old `Vec<Option<Result<..>>>` plus runnable
/// index bookkeeping: a call is never both, and the commit pass can
/// prove every position was decided.
enum CallPlan {
    Run,
    Finished(Result<String, ToolError>),
}

/// The read-only context one tool group shares with its turn (M4 final
/// review round-2 blocker 6): every input `run_tool_group` only reads —
/// the step's identity, the gates, the presentation facts — borrowed
/// for the group's duration. Keeping them in one struct replaces the
/// `too_many_arguments` exemption with an honest parameter list.
pub(crate) struct ToolGroupContext<'a> {
    pub(crate) tools: &'a ToolRegistry,
    pub(crate) run_id: &'a str,
    pub(crate) turn_id: u64,
    pub(crate) step_number: usize,
    pub(crate) stop: &'a StopGate,
    pub(crate) abandon: &'a AbandonSlot,
    pub(crate) is_ui: bool,
    pub(crate) turn_started_at: &'a Instant,
}

/// Runs one tool group: admission in call order, concurrent execution
/// of the admitted prefix through `execute_tool_group`, then the
/// write-back strictly in call order. Returns `Some(error)` when the
/// turn must end — a commit failure, reported with its `TurnFinished`
/// exactly as the inline version did; `None` means the group is fully
/// committed and the turn continues.
pub(crate) async fn run_tool_group(
    model: &mut impl Model,
    events: &mut impl EventSink,
    ctx: &ToolGroupContext<'_>,
    group: &[ToolCall],
    history: &mut Vec<Message>,
) -> Option<crate::agent::AgentError> {
    let mut plans: Vec<CallPlan> = group.iter().map(|_| CallPlan::Run).collect();
    for (index, tool_call) in group.iter().enumerate() {
        let (arguments_preview, arguments_truncated) =
            crate::worker::activity::preview_tool_arguments(&tool_call.arguments);
        events.emit(AgentEvent::new(
            ctx.run_id,
            ctx.turn_id,
            Some(ctx.step_number),
            AgentEventKind::ToolProposed {
                call_id: tool_call.id.clone(),
                tool_name: tool_call.name.clone(),
                arguments_chars: tool_call.arguments.chars().count(),
                arguments_preview,
                arguments_truncated,
            },
        ));
        let maintenance = match model.context().lock() {
            Ok(context) => context.restricted(),
            // A poisoned context lock ends the turn exactly as the
            // inline version's `?` did — never silently downgraded to
            // a denial.
            Err(_) => {
                return Some(ModelError::Persistence("context lock poisoned".into()).into());
            }
        };
        // Checked before every call: a response that arrives after
        // the user pressed stop must not start its tool calls.
        let permission = if ctx.stop.is_stopped() {
            Err(ToolError::StoppedByUser(ctx.stop.cause()))
        } else if maintenance && !crate::context::request_budget::maintenance_tool(&tool_call.name)
        {
            Err(ToolError::Denied)
        } else {
            ctx.tools.permission(tool_call)
        };
        match permission {
            Ok(ToolPermission::NoNeedApproval) => {}
            Ok(ToolPermission::RequiresApproval) => {
                match request_tool_approval(
                    ctx.tools,
                    events,
                    ctx.run_id,
                    ctx.turn_id,
                    ctx.step_number,
                    tool_call,
                ) {
                    Ok(true) => {}
                    Ok(false) => {
                        plans[index] = CallPlan::Finished(finish_tool_without_execution(
                            events,
                            ctx.run_id,
                            ctx.turn_id,
                            ctx.step_number,
                            tool_call,
                            ToolError::Denied,
                        ))
                    }
                    Err(error) => {
                        plans[index] = CallPlan::Finished(finish_tool_without_execution(
                            events,
                            ctx.run_id,
                            ctx.turn_id,
                            ctx.step_number,
                            tool_call,
                            error,
                        ))
                    }
                }
            }
            Err(error) => {
                plans[index] = CallPlan::Finished(finish_tool_without_execution(
                    events,
                    ctx.run_id,
                    ctx.turn_id,
                    ctx.step_number,
                    tool_call,
                    error,
                ))
            }
        }
    }
    let calls = group
        .iter()
        .zip(plans.iter())
        .filter_map(|(tool_call, plan)| matches!(plan, CallPlan::Run).then_some(tool_call))
        .collect::<Vec<_>>();
    let executed = crate::agent::execute_tool_group(
        ctx.tools,
        events,
        ctx.run_id,
        ctx.turn_id,
        ctx.step_number,
        &calls,
        ctx.stop,
        ctx.abandon,
    )
    .await;
    // The executor returns one result per admitted call, in call
    // order: zipping the Run slots with that iterator fills each slot
    // in a single structured pass — a length mismatch would leave a
    // Run slot unzipped, which the commit pass below surfaces as the
    // invariant violation it is, instead of a positional guess.
    for (plan, result) in plans
        .iter_mut()
        .filter(|plan| matches!(plan, CallPlan::Run))
        .zip(executed)
    {
        *plan = CallPlan::Finished(result);
    }
    for (tool_call, plan) in group.iter().zip(plans) {
        let CallPlan::Finished(execution_result) = plan else {
            unreachable!("every call of a group was admitted or refused in place");
        };
        let (tool_output, is_error) = match materialize_tool_output(model, execution_result) {
            Ok(parts) => parts,
            Err(error) => return Some(error.into()),
        };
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

        if !ctx.is_ui {
            print_message(&assistant_tool_call);
        }
        history.push(assistant_tool_call);

        let tool_result_message = create_tool_result_message(tool_result);

        if !ctx.is_ui {
            print_message(&tool_result_message);
        }
        history.push(tool_result_message);
        if let Err(error) = commit_result {
            events.emit(AgentEvent::new(
                ctx.run_id,
                ctx.turn_id,
                Some(ctx.step_number),
                AgentEventKind::TurnFinished {
                    outcome: TurnOutcome::ContextFailed,
                    steps_used: ctx.step_number,
                    elapsed_ms: elapsed_ms(ctx.turn_started_at),
                },
            ));
            return Some(error.into());
        }
    }
    None
}
