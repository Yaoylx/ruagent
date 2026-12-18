//! The pure update step of the TUI loop (M4 §5.1): terminal events
//! and host events mutate `Ui` and describe their side effects as
//! data. Nothing in this module performs I/O, touches the host or the
//! terminal, or spawns work — the shell in `run.rs` executes the
//! returned `Effect`s. `host_event`, `model_progress` and
//! `agent_event` were already zero-I/O pure functions in `run.rs`;
//! they live here unchanged.

use crate::model::ModelProgress;
use crossterm::event::Event;

use super::state::Ui;

/// One side effect the shell executes after `on_terminal_event`. The
/// variants correspond exactly to the branches the old `run()` match
/// executed inline.
pub(super) enum Effect {
    /// The drawer or a mouse click built an answer for THIS question
    /// key — the shell revalidates and sends it on the control lane.
    AnswerQuestion(
        super::hitmap::QuestionKey,
        crate::worker::runtime::WorkerAnswer,
    ),
    /// Ctrl+D: cancel the focused question.
    CancelQuestion(super::hitmap::QuestionKey),
    /// The overlay copy key (`c`): the shell emits OSC 52.
    OverlayCopy,
    /// A selection copy (`y`/Enter inside `v` mode, or a mouse copy):
    /// the shell extracts the text and emits OSC 52.
    CopySelection(super::mouse::Selection),
    /// Ctrl+G: the shell decides against live host/lane state and
    /// drives suspend/spawn/resume.
    Editor,
    /// Ctrl+C: the shell's stop/exit state machine decides.
    CtrlC,
    /// A command line or turn text: the shell runs the command table
    /// or submits the turn.
    Command(String),
    /// Bracketed paste: the shell feeds the composer.
    Paste(String),
    /// Terminal resize: the shell autoresizes the terminal after the
    /// pure invalidations above already ran.
    Resize,
    /// A key pressed while the model selector modal is open: the
    /// selector handler needs host facts, so it is execution.
    ModelKey(crossterm::event::KeyEvent),
    /// Same for the effort selector.
    EffortKey(crossterm::event::KeyEvent),
}

/// The pure update step: one terminal event mutates `Ui` and returns
/// the effects the shell must execute, in order. Wheel mouse events
/// never reach this function — batching them is input plumbing owned
/// by the shell.
pub(super) fn on_terminal_event(ui: &mut Ui, event: &Event) -> Vec<Effect> {
    match event {
        Event::Key(key) => {
            // Selector modals own the keys while open; their handlers
            // dispatch host operations, so the decision data is an
            // effect, not an inline call.
            match &ui.modal {
                Some(super::state::Modal::ModelSelection(_))
                | Some(super::state::Modal::Confirm(..)) => {
                    return vec![Effect::ModelKey(*key)];
                }
                Some(super::state::Modal::EffortSelection(_)) => {
                    return vec![Effect::EffortKey(*key)];
                }
                None => {}
            }
            match ui.key(*key) {
                super::input::InputOutcome::Ignored => Vec::new(),
                super::input::InputOutcome::AnswerQuestion(key, answer) => {
                    vec![Effect::AnswerQuestion(key, answer)]
                }
                super::input::InputOutcome::CancelQuestion(key) => {
                    vec![Effect::CancelQuestion(key)]
                }
                super::input::InputOutcome::OverlayCopy => vec![Effect::OverlayCopy],
                super::input::InputOutcome::CopySelection(selection) => {
                    vec![Effect::CopySelection(selection)]
                }
                super::input::InputOutcome::Editor => vec![Effect::Editor],
                super::input::InputOutcome::CtrlC => vec![Effect::CtrlC],
                super::input::InputOutcome::Command(text) => vec![Effect::Command(text)],
            }
        }
        Event::Paste(text) => vec![Effect::Paste(text.clone())],
        Event::Mouse(mouse_event) => match ui.mouse(*mouse_event) {
            super::mouse::MouseOutcome::Ignored => Vec::new(),
            super::mouse::MouseOutcome::Copy(selection) => vec![Effect::CopySelection(selection)],
            super::mouse::MouseOutcome::AnswerOption { key, option_id } => {
                vec![Effect::AnswerQuestion(
                    key,
                    crate::worker::runtime::WorkerAnswer::Selected { option_id },
                )]
            }
        },
        Event::Resize(_, _) => {
            // Resize clears selections, drag state and the keyboard
            // selection (plan §5.4.4) — and the painted-visibility
            // credential NOW, not at the next frame: same-batch keys
            // must not authorize against the pre-resize frame (review
            // round-3 blocker 2).
            ui.painted_selection = None;
            ui.painted_rows.clear();
            ui.painted_scope = None;
            ui.invalidate_selection();
            vec![Effect::Resize]
        }
        _ => Vec::new(),
    }
}

pub(super) fn host_event(
    ui: &mut super::state::Ui,
    event: &crate::host::HostEvent,
    current_model: &mut crate::config::ModelIdentity,
) {
    use crate::host::{AdminEnd, HostEvent};
    match event {
        HostEvent::Progress {
            message_id,
            progress,
        } => model_progress(ui, message_id.clone(), progress.clone()),
        HostEvent::Agent { event, .. } => agent_event(ui, event),
        HostEvent::Worker(event) => ui.event(event.clone()),
        // Multi-client reality: a TurnStarted that is not one of ours is
        // another client's message — shown like our own echo (T4). Our
        // own submissions are consumed from `own_turns` so the transcript
        // never double-echoes them.
        HostEvent::TurnStarted { turn_id, text, .. } => {
            ui.live_turn_id = Some(*turn_id);
            // Identity, not text: a turn id this client's submit reply
            // returned is ours (suppress the echo). Text matches only
            // ARM the pending submit — the reply verifies the id; an
            // identical line from another client still echoes.
            let ours = ui.own_ids.contains(turn_id);
            if ours {
                // The event matched a pending submit before its reply
                // arrived: record the id so the reply can verify it.
                if let Some(submit) = ui
                    .pending_submits
                    .iter_mut()
                    .find(|submit| submit.event_id.is_none() && submit.text == *text)
                {
                    submit.event_id = Some(*turn_id);
                }
            } else if ui.seen_turn_starts.insert(*turn_id) {
                // First time this turn id echoes. A resync replay of an
                // already-echoed turn re-marks busy but the transcript
                // never doubles (plan §5.3.7).
                ui.push_user(&text);
            }
            if !ui.busy {
                // A turn started by ANOTHER client: the elapsed timer
                // starts when busy flips (plan §5.3.6).
                ui.activity_started = std::time::Instant::now();
            }
            ui.busy = true;
            ui.status_line.status = "运行中，Ctrl+C 停止".into();
        }
        HostEvent::ModelChanged(identity) => {
            // A switch made by another client (or the daemon side)
            // updates the model — identity AND display, so `/effort`
            // and submits track the FACT, not a stale string.
            *current_model = identity.clone();
            ui.status_line.current_model = identity.display_with_effort();
            ui.status_line.current_model_name = identity.display_name();
            ui.status_line.status = format!("模型已切换为 {}", ui.status_line.current_model);
        }
        HostEvent::AdminStarted { label, .. } => {
            // Another client's admin op renders as busy with its real
            // label; the finish renderer keys on this label (T7).
            ui.admin_label = Some(label.clone());
            ui.busy = true;
            ui.status_line.status = format!("{label}  running");
        }
        HostEvent::Closing => {
            ui.push_notice(
                super::transcript::NoticeLevel::Info,
                "host，session is closing",
            );
        }
        HostEvent::Failed(message) => {
            ui.push_notice(
                super::transcript::NoticeLevel::Error,
                format!("host failed，{message}"),
            );
            ui.turn_error = Some(message.clone());
            ui.client_detach = ui.client_mode;
        }
        HostEvent::StopRequested { .. } => {
            ui.status_line.status = if ui.client_mode {
                "已停止：等当前步骤和 worker 收尾，再按 Ctrl+C 断开连接（会话继续在后台运行）"
                    .to_owned()
            } else {
                "已停止：等当前步骤和 worker 收尾，再按 Ctrl+C 立即强制退出（会结束 worker）"
                    .to_owned()
            };
        }
        HostEvent::Resync { running, covered } => {
            // The projection was rebuilt from the snapshot: every
            // transient fact resets BEFORE the rebuilt facts land —
            // stream, busy, admin label, turn outcome, stop state
            // (plan §5.3.7). `pending_submits`/`own_ids`/drafts stay:
            // they are the user's own unconfirmed input.
            ui.reset_stream(covered);
            ui.invalidate_selection();
            ui.busy = *running;
            ui.admin_label = None;
            ui.turn_outcome = None;
            ui.stop_command_sent = false;
            // The live turn identity is part of the rebuilt truth:
            // cleared here, re-established by the replayed TurnStarted
            // when the snapshot still has one (review round-6 blocker 2).
            ui.live_turn_id = None;
            ui.exit_requested = false;
            ui.ctrl_c_armed = false;
            // The whole drawer queue incl. inflight flags: the snapshot
            // rebuild right after re-adds still-pending questions in
            // non-inflight state (plan §5.3.4). The drawer FOCUS is
            // intentionally kept: when the rebuild still has questions,
            // keys must keep routing to the drawer — resetting to Input
            // here silently fed question digits into the prompt (review
            // blocker 4). When the rebuild comes back empty, the focus
            // drops in `rebuild`/`post_input_hooks` instead.
            ui.questions.clear();
            // The rebuilt frame must re-prove visibility: credentials
            // from before the resync never carry over (review round-4 B).
            ui.painted_selection = None;
            ui.painted_rows.clear();
            ui.painted_scope = None;
        }
        HostEvent::Recovered(recovery) => {
            let mut parts = Vec::new();
            if let Some(cause) = recovery.exit_cause {
                parts.push(format!("上次的退出原因：{}", cause.as_str()));
            }
            if !recovery.repaired_calls.is_empty() {
                parts.push(format!(
                    "修复了 {} 个被中断的工具调用",
                    recovery.repaired_calls.len()
                ));
            }
            if !recovery.interrupted_tasks.is_empty() {
                parts.push(format!(
                    "{} 个被中断的任务已确认停止",
                    recovery.interrupted_tasks.len()
                ));
            }
            if !recovery.unconfirmed_exits.is_empty() {
                parts.push(format!(
                    "{} 个任务未能确认退出，未自动续跑",
                    recovery.unconfirmed_exits.len()
                ));
            }
            if !recovery.left_files.is_empty() {
                parts.push(format!(
                    "{} 个遗留的未完成写入临时文件（已列出，未采用）",
                    recovery.left_files.len()
                ));
            }
            let text = if parts.is_empty() {
                "已检测到上次退出后的恢复证据".into()
            } else {
                format!("会话恢复：{}", parts.join("  "))
            };
            ui.push_notice(
                super::transcript::NoticeLevel::Info,
                format!("recovery  {text}"),
            );
            ui.status_line.status = text;
        }
        HostEvent::Closed => {}
        HostEvent::WorkingStateChanged(state) => {
            // The ONLY todo source: worker snapshots never touch this
            // (plan §5.3.2).
            ui.todos.clone_from(&state.todos);
        }
        // `/undo` shows its own result; the verdicts are for the desktop.
        HostEvent::UndoChanged(_) | HostEvent::TurnUndone { .. } => {}
        HostEvent::TurnEnded {
            end, trace_error, ..
        } => {
            // The turn the armed stop episode belonged to is over
            // (review round-6 blocker 2): live identity, arm flags and
            // the stop-sent marker clear even while workers are still
            // active — leftover state must never swallow the next
            // turn's paste or prompt another stop of a finished turn.
            ui.live_turn_id = None;
            ui.exit_requested = false;
            ui.ctrl_c_armed = false;
            ui.stop_command_sent = false;
            // A finished turn may have changed files: the `@` index is
            // stale — generation bump, rebuild on next use (plan §5.2.7).
            ui.input.file_index.invalidate();
            turn_ended(ui, end, trace_error.as_deref());
            if let Some((_, end_row)) = ui.transcript.turn_rows.as_mut() {
                *end_row = Some(ui.transcript.history.len());
            }
        }
        HostEvent::AdminFinished(end) => {
            ui.input.file_index.invalidate();
            ui.admin_label = None;
            match end {
                AdminEnd::Ok(output) => {
                    ui.push_notice(
                        super::transcript::NoticeLevel::Info,
                        format_worker_management(output),
                    );
                    ui.status_line.status = "worker 控制已完成".into();
                }
                AdminEnd::Err(error) => {
                    ui.push_notice(super::transcript::NoticeLevel::Error, error.clone());
                    ui.status_line.status = error.clone();
                }
                AdminEnd::Panicked(error) => {
                    ui.status_line.status = format!("worker 控制任务失败：{error}")
                }
            }
            ui.busy = false;
            ui.stop_command_sent = false;
            if ui.quit_after_turn {
                ui.should_exit = true;
            }
        }
        HostEvent::ContextStatus(status) => {
            ui.status_line.context_zone = status.zone.clone();
            ui.status_line.context_occupancy = status.occupancy;
            ui.status_line.context_status_line = status.line();
        }
        HostEvent::MemoryNotice { proposals, rules } => {
            for proposal in proposals {
                let notification = proposal.to_string();
                if ui
                    .status_line
                    .memory_notifications
                    .insert(notification.clone())
                {
                    ui.push_notice(
                        super::transcript::NoticeLevel::Info,
                        format!("新的经验提案（尚未生效）：{notification}"),
                    );
                }
            }
            for rule in rules {
                let notification = rule.to_string();
                if ui
                    .status_line
                    .memory_notifications
                    .insert(notification.clone())
                {
                    ui.push_notice(
                        super::transcript::NoticeLevel::Info,
                        format!("新登记的长期规则：{notification}"),
                    );
                }
            }
        }
        HostEvent::Notice(text) => {
            // Notices are history, never current state (review round-4
            // C3): a late stop verdict must not overwrite the live
            // status line or glue "正在停止" onto a finished/new turn.
            ui.push_notice(
                super::transcript::NoticeLevel::Info,
                format!("host，{text}"),
            );
        }
        HostEvent::StopVerdict {
            request_id,
            turn_id,
            target,
            kind,
            detail,
        } => {
            use crate::host::StopVerdictKind;
            // The verdict is always a transcript fact with its target
            // identity — exactly once, immediate or late (review
            // round-5 blocker C).
            let text = match kind {
                StopVerdictKind::Accepted => {
                    if detail.is_empty() {
                        format!("停止请求已发出，服务端已受理（{target}）")
                    } else {
                        format!("停止请求已发出，服务端已受理（{target}），{detail}")
                    }
                }
                StopVerdictKind::Rejected => {
                    format!("停止请求已发出但服务端未接受（{target}）：{detail}")
                }
                StopVerdictKind::Unknown => {
                    format!("停止请求已发出（{target}），受理结果未知：{detail}")
                }
            };
            let entry_index = ui.push_notice(
                super::transcript::NoticeLevel::Info,
                format!("host，{text}"),
            );
            // The verdict is not yet VISIBLE: it enters the transcript
            // here but only becomes presented once a frame actually
            // DISPLAYS it — the bookkeeping binds the rpc id to the
            // stable EntryId of the real notice entry, so presentation
            // is judged from that entry's own layout rows, per frame
            // (review round-7 blocker: scrolled-out verdicts).
            if let Some(entry) = ui.transcript.history.get(entry_index) {
                ui.stop_verdicts_unpainted.insert(*request_id, entry.id);
            }
            // A REFUSAL of the currently running turn clears the armed
            // stop state — the turn runs on, nothing is stopping; a
            // verdict for any other (older) target changes no state.
            if matches!(kind, StopVerdictKind::Rejected) && *turn_id == ui.live_turn_id {
                ui.exit_requested = false;
                ui.ctrl_c_armed = false;
                ui.stop_command_sent = false;
                ui.status_line.status =
                    "服务端拒绝了停止请求，当前轮仍在运行，可继续操作或再次按 Ctrl+C 明确停止"
                        .into();
            }
        }
    }
}

pub(super) fn turn_ended(
    ui: &mut super::state::Ui,
    end: &crate::host::TurnEnd,
    trace_error: Option<&str>,
) {
    use crate::host::TurnEnd;
    if let Some(error) = trace_error {
        ui.turn_error = Some(error.to_owned());
    }
    match end {
        TurnEnd::Completed | TurnEnd::StoppedByUser => {
            ui.seal_in_flight_rows("uncommitted response");
            // The turn outcome is a typed field — display logic never
            // parses status text (plan §4.6).
            if !ui.quit_after_turn && ui.turn_error.is_none() && ui.turn_outcome.is_none() {
                ui.status_line.status = "就绪".into()
            }
            // A natural completion voids the in-flight stop (review
            // round-4 C3): the press never interrupted anything — the
            // daemon's TURN_MISMATCH is its own late notice — so the
            // exit state disarms. The next Ctrl+C counts as a first
            // press again (idle: exit/detach), and the finished turn
            // is never glued to "正在停止". Workers still exiting keep
            // the armed state: stopping THEM is still meaningful.
            if matches!(end, TurnEnd::Completed) && !ui.quit_after_turn && !ui.active_workers {
                ui.exit_requested = false;
                ui.ctrl_c_armed = false;
            }
        }
        TurnEnd::Failed(error) => {
            ui.seal_in_flight_rows("partial response");
            let message = format!("轮次失败：{error}");
            ui.push_notice(
                super::transcript::NoticeLevel::Error,
                format!("turn error  {message}"),
            );
            ui.turn_error = Some(message);
            ui.status_line.status = "轮次失败，错误已保留".into();
        }
        TurnEnd::Fatal(error) => {
            ui.seal_in_flight_rows("partial response");
            ui.busy = false;
            ui.turn_error = Some(format!("代理任务失败：{error}"));
            ui.should_exit = true;
            return;
        }
    }
    ui.busy = false;
    ui.stop_command_sent = false;
    if ui.quit_after_turn {
        ui.should_exit = true;
    }
}

pub(super) fn model_progress(
    ui: &mut super::state::Ui,
    message_id: Option<crate::host::MessageId>,
    progress: ModelProgress,
) {
    match progress {
        ModelProgress::CompressionRequired { occupancy } => {
            ui.status_line.status = format!(
                "上下文占用 {:.1}%，超过 90%，先压缩上下文",
                occupancy * 100.0
            );
        }
        ModelProgress::ResponseBlocks { .. } => {
            // Display-only projection record for hub clients; the TUI
            // consumes deltas and completions and stays unchanged.
        }
        ModelProgress::Notice { text } => {
            ui.push_thinking(&text, true, false);
        }
        ModelProgress::ResponseStarted { step } => {
            ui.seal_in_flight_rows("uncommitted response");
            ui.status_line.status = format!("模型响应，步骤 {step}");
        }
        ModelProgress::ResponseFailed { message } => {
            ui.seal_in_flight_rows("partial response");
            ui.turn_error = Some(format!("模型响应失败：{message}"));
        }
        ModelProgress::RetryScheduled {
            attempt,
            max_attempts,
            delay_ms,
            reason,
            discard_ids,
            ..
        } => {
            // The failed attempt's rows archive as UNCOMMITTED — never
            // dropped, never as history answers. The router's
            // `discard_ids` names exactly the unconfirmed rows of the
            // failed attempt; completed and already-archived rows are
            // never touched.
            if discard_ids.is_empty() {
                ui.seal_in_flight_rows("uncommitted response (retry)");
            } else {
                ui.seal_keyed_rows(&discard_ids, "uncommitted response (retry)");
                if ui.stream_message_id().is_some() {
                    ui.seal_in_flight_rows("uncommitted response (retry)");
                }
            }
            let reason = match reason {
                crate::model::RetryReason::Transport => "传输错误",
                crate::model::RetryReason::ServerError => "服务端错误",
                crate::model::RetryReason::RateLimited => "限流",
                crate::model::RetryReason::Overloaded => "过载",
            };
            ui.status_line.status = format!(
                "模型第 {attempt}/{max_attempts} 次尝试，{:.1} 秒后，{reason}",
                delay_ms as f64 / 1000.0
            );
        }
        ModelProgress::MessageCompleted { kind, text, .. } => {
            // Text events always carry the host's display id on every
            // real path (router, wire conversion, both snapshot replays)
            // — there is no anonymous text producer to support. The
            // completion text is authoritative and UNSANITIZED here: the
            // entry pipeline sanitizes for display; `/copy` reads the
            // original (plan §3.3).
            if let Some(id) = message_id {
                ui.complete_keyed_row(kind, text.as_str(), id);
            }
        }
        ModelProgress::ResponseCompleted => {
            ui.status_line.status = "模型响应已完成".into();
        }
        ModelProgress::Started { .. } => {
            ui.status_line.status = "模型响应已开始".into();
        }
        ModelProgress::Waiting { elapsed_secs } => {
            ui.status_line.status = format!("等待模型  {elapsed_secs} 秒");
        }
        ModelProgress::Reasoning => ui.status_line.status = "模型推理中".into(),
        ModelProgress::ToolCall { name, .. } => {
            ui.status_line.status = format!("准备工具  {name}");
        }
        ModelProgress::PartialSync { kind, text } => {
            // Keyed resync partial: REPLACES the block's own row in place
            // and makes it the live stream — re-attach never appends a
            // second copy. An empty partial for an unknown id creates
            // nothing: empty blocks stay invisible.
            if let Some(id) = message_id {
                if let Some(index) = ui.row_for_message(&id) {
                    ui.resync_keyed_stream(kind, text.as_str(), index);
                } else if !text.is_empty() {
                    ui.detach_keyed_stream("streamed message");
                    ui.transcript.stream_kind = Some(kind);
                    ui.open_keyed_stream(kind, id);
                    ui.transcript.stream = text.clone();
                    ui.transcript.stream_mirror_len = 0;
                    ui.note_transcript_growth();
                    ui.transcript.stream_cache = None;
                }
            }
        }
        ModelProgress::TextDelta { kind, delta, .. } => {
            if let Some(id) = message_id {
                // An empty delta never opens a placeholder — a block that
                // stays empty never completes (the record filters it), so
                // its row would be a wrong-kind leftover. Its FIRST real
                // content inserts the row in id order, so an empty-opened
                // block still lands before later blocks.
                if delta.is_empty() {
                    return;
                }
                if ui.stream_message_id() == Some(&id) {
                    ui.append_stream(delta.as_str());
                } else if let Some(index) = ui.row_for_message(&id) {
                    // A switch-BACK to an earlier block: the current
                    // stream detaches (its text is never lost) and the
                    // original row resumes as the live stream, in place.
                    ui.detach_keyed_stream("streamed message");
                    ui.attach_stream_row(index, kind);
                    ui.append_stream(delta.as_str());
                } else {
                    ui.detach_keyed_stream("streamed message");
                    ui.transcript.stream_kind = Some(kind);
                    ui.open_keyed_stream(kind, id);
                    // The stream text stays raw: sanitizing happens per-entry
                    // for display, `/copy` reads the original (plan §3.3).
                    ui.append_stream(delta.as_str());
                }
            }
        }
    }
}

pub(super) fn agent_event(ui: &mut super::state::Ui, event: &crate::event::AgentEvent) {
    use super::transcript::{LiveKey, ToolCard, ToolPhase};
    match &event.kind {
        crate::event::AgentEventKind::TurnFinished { outcome, .. } => {
            // Idempotent: an already-recorded outcome never re-applies
            // (the client double-synthesis and standalone agree, and a
            // duplicate event changes nothing — plan §5.1.3).
            let key_turn = event.turn_id;
            let run_id = event.run_id.clone();
            for index in 0..ui.transcript.history.len() {
                let unfinished = matches!(
                    &ui.transcript.history[index].kind,
                    super::transcript::EntryKind::Tool(card)
                        if card.live.as_ref().is_some_and(|live| {
                            live.turn_id == key_turn && live.run_id == run_id
                        }) && matches!(card.phase, ToolPhase::Proposed | ToolPhase::Running)
                );
                if unfinished {
                    if let Some(card) = ui.tool_card_mut(index) {
                        card.phase = ToolPhase::Unfinished;
                    }
                    ui.bump_entry(index);
                }
            }
            ui.running_tools.clear();
            ui.turn_outcome = Some(outcome.clone());
            ui.status_line.status = format!("轮次 {outcome:?}");
            if !matches!(
                outcome,
                crate::event::TurnOutcome::Completed
                    | crate::event::TurnOutcome::Refused
                    | crate::event::TurnOutcome::StoppedByUser
            ) {
                ui.turn_error = Some(ui.status_line.status.clone());
            }
        }
        crate::event::AgentEventKind::ToolProposed {
            call_id,
            tool_name,
            arguments_preview,
            arguments_truncated,
            ..
        } => {
            ui.status_line.status = format!("已提议工具  {tool_name}");
            ui.push_tool(ToolCard {
                live: Some(LiveKey {
                    run_id: event.run_id.clone(),
                    turn_id: event.turn_id,
                    call_id: call_id.clone(),
                }),
                call_id: call_id.clone(),
                name: tool_name.clone(),
                args_preview: arguments_preview.clone(),
                args_truncated: *arguments_truncated,
                task_id: None,
                phase: ToolPhase::Proposed,
            });
        }
        crate::event::AgentEventKind::ToolStarted { call_id, tool_name } => {
            ui.running_tools.insert(call_id.clone(), tool_name.clone());
            ui.status_line.status = running_tools_status(ui, None);
            let key = LiveKey {
                run_id: event.run_id.clone(),
                turn_id: event.turn_id,
                call_id: call_id.clone(),
            };
            if let Some(index) = ui.find_live_tool(&key) {
                let updatable = matches!(
                    ui.tool_card_mut(index).map(|card| &card.phase),
                    Some(ToolPhase::Proposed | ToolPhase::Running)
                );
                if updatable {
                    if let Some(card) = ui.tool_card_mut(index) {
                        card.phase = ToolPhase::Running;
                    }
                    ui.bump_entry(index);
                }
            } else {
                // No proposal seen (resync window, other client): the
                // card appears where the event lands.
                ui.push_tool(ToolCard {
                    live: Some(key),
                    call_id: call_id.clone(),
                    name: tool_name.clone(),
                    args_preview: String::new(),
                    args_truncated: false,
                    task_id: None,
                    phase: ToolPhase::Running,
                });
            }
        }
        crate::event::AgentEventKind::ToolFinished {
            call_id,
            tool_name,
            outcome,
            elapsed_ms,
            output_chars,
            output_preview,
        } => {
            ui.running_tools.remove(call_id);
            ui.status_line.status =
                running_tools_status(ui, Some(format!("{tool_name}  {outcome:?}")));
            let key = LiveKey {
                run_id: event.run_id.clone(),
                turn_id: event.turn_id,
                call_id: call_id.clone(),
            };
            let phase = ToolPhase::Finished {
                outcome: outcome.clone(),
                elapsed_ms: *elapsed_ms,
                output_chars: *output_chars,
                output: output_preview.clone(),
            };
            if let Some(index) = ui.find_live_tool(&key) {
                let updatable = matches!(
                    ui.tool_card_mut(index).map(|card| &card.phase),
                    Some(ToolPhase::Proposed | ToolPhase::Running)
                );
                if updatable {
                    if let Some(card) = ui.tool_card_mut(index) {
                        card.phase = phase;
                    }
                    ui.bump_entry(index);
                }
            } else {
                ui.push_tool(ToolCard {
                    live: Some(key),
                    call_id: call_id.clone(),
                    name: tool_name.clone(),
                    args_preview: String::new(),
                    args_truncated: false,
                    task_id: None,
                    phase,
                });
            }
        }
        _ => {}
    }
}

pub(super) fn running_tools_status(ui: &super::state::Ui, finished: Option<String>) -> String {
    let running = match ui.running_tools.len() {
        0 => None,
        1 => ui
            .running_tools
            .values()
            .next()
            .map(|name| format!("运行中工具  {name}")),
        count => Some(format!("运行中 {count} 个工具")),
    };
    match (running, finished) {
        (Some(running), Some(finished)) => format!("{running}  finished {finished}"),
        (Some(running), None) => running,
        (None, Some(finished)) => format!("工具完成  {finished}"),
        (None, None) => String::new(),
    }
}

pub(super) fn stop_report_text(report: &crate::host::StopReport) -> String {
    use crate::host::WorkerCancel;
    // Sent-but-refused is its own honest verdict: the bytes demonstrably
    // left the box (the daemon answered!), the server declined — never
    // report it as undelivered and never as plain success (round-3
    // blocker 3).
    if let Some(rejection) = &report.server_rejection {
        return format!("停止请求已发出但服务端未接受：{rejection}，目标仍在运行");
    }
    let stopping = "正在停止：等待当前模型响应或工具结束";
    if report.worker_cancels.is_empty() {
        return stopping.into();
    }
    let workers = report
        .worker_cancels
        .iter()
        .map(|cancel| match cancel {
            WorkerCancel::Sent(address) | WorkerCancel::AlreadySent(address) => {
                format!("worker {} 已发送取消", address.task_id)
            }
            WorkerCancel::Failed { address, error } => {
                format!("worker {} 取消失败：{error}", address.task_id)
            }
            WorkerCancel::Malformed { task_id } => {
                format!("worker {task_id} 取消地址无法解码")
            }
        })
        .collect::<Vec<_>>()
        .join("  ");
    format!("{stopping}，{workers}")
}

/// The single `wire::HistoryRow` → entry mapping for BOTH modes (plan
/// §5.1.5): all nine variants land, replayed tool cards never carry a
/// live key, a missing result is "无结果", never "finished".
pub(super) fn history_entry(ui: &mut super::state::Ui, row: &crate::protocol::HistoryRow) {
    use super::transcript::{NoticeLevel, ReplayResult, ToolCard, ToolPhase};
    use crate::protocol::HistoryRow as R;
    match row {
        R::User { text, .. } => {
            ui.push_user(text);
        }
        R::AssistantText { text, .. } => {
            ui.push_answer(text);
        }
        R::Thinking { text, .. } => {
            ui.push_thinking(text, false, false);
        }
        R::HiddenReasoning { .. } => {
            ui.push_thinking("[加密的思考内容，不可显示]", false, true);
        }
        R::ToolCall {
            call_id,
            name,
            input,
            task_id,
            result,
            ..
        } => {
            let (args_preview, args_truncated) =
                crate::worker::activity::preview_tool_arguments(&input.to_string());
            ui.push_tool(ToolCard {
                live: None,
                call_id: call_id.clone(),
                name: name.clone(),
                args_preview,
                args_truncated,
                task_id: task_id.clone(),
                phase: ToolPhase::Replayed {
                    result: result.as_ref().map(|r| ReplayResult {
                        preview: r.preview.clone(),
                        truncated: r.truncated,
                        is_error: r.is_error,
                    }),
                },
            });
        }
        R::RuntimeContinuation { text, .. } => {
            ui.push_notice(NoticeLevel::Info, format!("运行时续写  {text}"));
        }
        R::Summary { topic, summary, .. } => {
            ui.push_notice(NoticeLevel::Info, format!("摘要  {topic}  {summary}"));
        }
        R::CompressionPoint {
            topic,
            covered_messages,
            ..
        } => {
            ui.push_notice(
                NoticeLevel::Info,
                format!("压缩点  {topic}  覆盖 {covered_messages} 条消息"),
            );
        }
        R::Other { label, content, .. } => {
            ui.push_notice(NoticeLevel::Info, format!("其他  {label}"));
            match serde_json::to_string_pretty(content) {
                Ok(json) => {
                    ui.push_json(json);
                }
                Err(_) => {}
            }
        }
    }
}

pub(super) fn format_worker_management(output: &str) -> String {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(output) else {
        return "worker 控制返回了无法读取的结果；请检查保存的任务".into();
    };
    if let Some(message) = value.get("message").and_then(serde_json::Value::as_str) {
        return message.to_owned();
    }
    let id = value
        .pointer("/worker/task_id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown");
    let backend = if value
        .get("generic")
        .is_some_and(serde_json::Value::is_object)
    {
        "GenericAgent"
    } else {
        "Pi"
    };
    let mut lines = vec![format!("{backend} session  task {id}")];
    if let Some(binding) = value.pointer("/native/binding") {
        if let Some(id) = binding
            .get("external_session_id")
            .and_then(serde_json::Value::as_str)
        {
            lines.push(format!("Native session: {id}"));
        }
        if let Some(path) = binding
            .get("session_file")
            .and_then(serde_json::Value::as_str)
        {
            lines.push(format!("Pi session file: {path}"));
        }
    }
    let control = value.pointer("/native/control_result");
    let options = control
        .and_then(|value| {
            value
                .pointer("/configuration/configOptions")
                .or_else(|| value.get("configOptions"))
        })
        .and_then(serde_json::Value::as_array);
    if let Some(options) = options {
        for option in options {
            let name = option
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("Option");
            let key = option
                .get("id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let current = option
                .get("currentValue")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            lines.push(format!("{name}: {current}，/worker config {key} <value>"));
            if let Some(values) = option.get("options").and_then(serde_json::Value::as_array) {
                lines.push(
                    values
                        .iter()
                        .filter_map(|value| value.get("value").and_then(serde_json::Value::as_str))
                        .collect::<Vec<_>>()
                        .join("  "),
                );
            }
        }
        if let Some(commands) = control
            .and_then(|value| value.pointer("/commands/commands"))
            .and_then(serde_json::Value::as_array)
        {
            lines.push(format!(
                "Native commands: {}",
                commands
                    .iter()
                    .filter_map(|command| command.get("name").and_then(serde_json::Value::as_str))
                    .map(|name| format!("/{name}"))
                    .collect::<Vec<_>>()
                    .join("  ")
            ));
        }
    } else {
        lines.push(
            value
                .pointer("/worker/summary")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("Control ended")
                .to_owned(),
        );
    }
    if options.is_some() {
        lines.push("Pi uses this checkout directly. Fork/tree editing, terminal widgets, uploads and client MCP injection are unavailable in this frontend.".into());
    }
    if let Some(error) = value
        .pointer("/native/outcome/error")
        .and_then(serde_json::Value::as_str)
    {
        lines.push(format!("Diagnostic: {error}"));
    }
    lines.join("\n")
}

impl std::fmt::Debug for Effect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Effect::AnswerQuestion(..) => write!(f, "AnswerQuestion"),
            Effect::CancelQuestion(..) => write!(f, "CancelQuestion"),
            Effect::OverlayCopy => write!(f, "OverlayCopy"),
            Effect::CopySelection(..) => write!(f, "CopySelection"),
            Effect::Editor => write!(f, "Editor"),
            Effect::CtrlC => write!(f, "CtrlC"),
            Effect::Command(text) => write!(f, "Command({text:?})"),
            Effect::Paste(text) => write!(f, "Paste({text:?})"),
            Effect::Resize => write!(f, "Resize"),
            Effect::ModelKey(..) => write!(f, "ModelKey"),
            Effect::EffortKey(..) => write!(f, "EffortKey"),
        }
    }
}

#[cfg(test)]
mod tests {
    //! The pure update step: every test is one input plus one
    //! assertion — no waiting, no I/O, no host.
    use super::*;

    fn key(code: crossterm::event::KeyCode) -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(code, crossterm::event::KeyModifiers::NONE)
    }

    fn model_modal() -> super::super::state::Modal {
        super::super::state::Modal::ModelSelection(super::super::state::ModelSelectionState {
            options: vec![crate::config::ModelOption {
                provider_id: "prov".into(),
                model_id: "m1".into(),
                name: "M1".into(),
                context_window: 100,
                max_output_tokens: 10,
                thinking_budget_tokens: None,
                default_effort: None,
            }],
            selected_index: 0,
        })
    }

    /// A plain character is a pure composer mutation: no effect, and
    /// the draft carries the text afterwards.
    #[test]
    fn plain_key_edits_the_draft_without_effects() {
        let mut ui = Ui::new();
        let effects = on_terminal_event(
            &mut ui,
            &Event::Key(key(crossterm::event::KeyCode::Char('x'))),
        );
        assert!(effects.is_empty());
        assert_eq!(ui.input.composer.text(), "x");
    }

    /// An open model selector owns every key: the key becomes an
    /// effect for the execution side, never a composer edit.
    #[test]
    fn modal_keys_become_effects_without_touching_the_draft() {
        let mut ui = Ui::new();
        ui.modal = Some(model_modal());
        let effects = on_terminal_event(
            &mut ui,
            &Event::Key(key(crossterm::event::KeyCode::Char('x'))),
        );
        assert!(
            matches!(effects.as_slice(), [Effect::ModelKey(_)]),
            "the modal owns the key: {effects:?}"
        );
        assert!(ui.input.composer.is_empty());
        ui.modal = Some(super::super::state::Modal::EffortSelection(
            super::super::state::EffortSelectionState {
                options: vec![None],
                selected_index: 0,
                current_effort: None,
                default_effort: None,
            },
        ));
        let effects = on_terminal_event(&mut ui, &Event::Key(key(crossterm::event::KeyCode::Down)));
        assert!(matches!(effects.as_slice(), [Effect::EffortKey(_)]));
    }

    /// Bracketed paste is an effect carrying the exact text; the
    /// composer is untouched until the shell executes it.
    #[test]
    fn paste_is_an_effect() {
        let mut ui = Ui::new();
        let effects = on_terminal_event(&mut ui, &Event::Paste("hello".into()));
        assert!(
            matches!(effects.as_slice(), [Effect::Paste(text)] if text == "hello"),
            "paste carries its text: {effects:?}"
        );
        assert!(ui.input.composer.is_empty());
    }

    /// Resize clears the painted-visibility credentials and the
    /// selection in the pure step, then defers the terminal autoresize
    /// to the shell.
    #[test]
    fn resize_invalidates_visibility_credentials() {
        let mut ui = Ui::new();
        ui.painted_rows.push((
            super::super::hitmap::QuestionKey {
                address: crate::worker::runtime::WorkerAddress {
                    task_id: "t".into(),
                    generation: uuid::Uuid::nil(),
                },
                request_id: "r".into(),
            },
            "o".into(),
        ));
        ui.selecting.selection = Some(((0, 0), (0, 1), 0));
        let effects = on_terminal_event(&mut ui, &Event::Resize(80, 24));
        assert!(matches!(effects.as_slice(), [Effect::Resize]));
        assert!(ui.painted_rows.is_empty());
        assert!(ui.selecting.selection.is_none());
    }

    /// Wheel events never reach the update step — but a button press
    /// goes through the mouse path and yields no command effect.
    #[test]
    fn plain_mouse_press_yields_no_effect() {
        let mut ui = Ui::new();
        let press = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 3,
            row: 3,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        let effects = on_terminal_event(&mut ui, &Event::Mouse(press));
        assert!(effects.is_empty());
    }
}
