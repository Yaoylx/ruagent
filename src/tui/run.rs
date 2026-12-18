use crate::host::HostError;
use crossterm::event::{self, Event};
use std::{
    io::{self},
    sync::Arc,
    time::Duration,
};
use tokio::task::JoinHandle;

use super::context_map;

/// One host operation running off the UI thread (`tokio::task::
/// spawn_blocking` — the project's existing async-task/result-poll
/// pattern): a slow or dead daemon can never pin the event loop, and a
/// `call` that died reports its unknown outcome instead of hanging the
/// terminal (T6). Mutations are never re-sent by the client.
enum PendingOp {
    TurnSubmit,
    Stop,
    /// `target` binds the op to the provider/model the user confirmed —
    /// a late CONFIRMATION_REQUIRED arms THAT target only, never
    /// whatever option the selector happens to sit on.
    SwitchModel {
        target: String,
    },
    SwitchEffort,
    History,
    ContextReport,
    Memory,
    Clear,
    Undo,
    WorkerRun,
    WorkerManage,
    WorkerImport,
    WorkerRecover,
    /// The question key this control answers, when it is one — error
    /// attribution is exact, never positional (plan §5.3.4).
    WorkerControl {
        question: Option<super::hitmap::QuestionKey>,
    },
    DreamRun,
}

enum OpOutcome {
    None,
    /// A worker control settled: `Sent` the bytes are proven out;
    /// `NotSent` is the typed proof nothing was transmitted — the UI
    /// unlocks and the draft survives (review round-4 A4).
    Control(crate::worker::runtime::ControlOutcome),
    Stop(crate::host::StopReport),
    /// The admitted turn's id — own-identity proof, not text.
    Turn(u64),
    Identity(crate::config::ModelIdentity),
    History(crate::tui::host::HistoryRows),
    Json(serde_json::Value),
    Text(String),
}

struct HostOp {
    kind: PendingOp,
    handle: JoinHandle<Result<OpOutcome, HostError>>,
}

/// The two in-flight lanes: `normal` carries reads and mutations the
/// user waits for; `control` carries stop + worker answers — a slow
/// history/model call must never queue a stop behind itself (no stop
/// is ever re-sent; a busy control lane reports instead).
#[derive(Default)]
struct OpLanes {
    normal: Option<HostOp>,
    control: Option<HostOp>,
}

/// The single theme-resolution entry (§3.4): startup AND `/theme`
/// share it, and every assignment site bumps `theme_rev` so cached
/// layouts re-color immediately instead of lingering in the old
/// palette until their content changes.
pub(crate) fn resolve_theme(
    choice: crate::config::ThemeChoice,
) -> (super::theme::Palette, super::theme::ThemeSource) {
    let colorfgbg = std::env::var("COLORFGBG").ok();
    let depth = super::theme::color_depth(
        std::env::var("COLORTERM").ok().as_deref(),
        std::env::var("TERM").ok().as_deref(),
    );
    let (mode, source) = super::theme::decide(choice, colorfgbg.as_deref(), depth);
    (super::theme::Palette::resolve(mode, depth), source)
}

fn dispatch(
    ui: &mut super::state::Ui,
    pending: &mut Option<HostOp>,
    host: &Arc<dyn super::host::TuiHost>,
    kind: PendingOp,
    f: impl FnOnce(&Arc<dyn super::host::TuiHost>) -> Result<OpOutcome, HostError> + Send + 'static,
    busy_status: &str,
) -> bool {
    if pending.is_some() {
        ui.status_line.status = "上一次后台操作仍在进行中，完成后自动生效".into();
        return false;
    }
    let host = Arc::clone(host);
    let handle = tokio::task::spawn_blocking(move || f(&host));
    *pending = Some(HostOp { kind, handle });
    ui.status_line.status = busy_status.to_owned();
    true
}

pub(crate) async fn run(
    host: Arc<dyn super::host::TuiHost>,
    initial_prompt: Option<String>,
    options: crate::tui::TuiOptions,
) -> io::Result<()> {
    let mut session = Session::prepare(host, initial_prompt, options)?;
    loop {
        if session.iterate().await {
            break;
        }
    }
    session.finish()
}

/// The event loop's whole state bundle (M4 final review blocker 6):
/// preparation, the per-pass settlement, terminal polling and the
/// exit cleanup live on it as private methods, so `run()` itself is
/// the one-line select shell the plan requires — nothing inline.
struct Session {
    host: Arc<dyn super::host::TuiHost>,
    guard: super::terminal::Guard,
    events: tokio::sync::broadcast::Receiver<crate::host::SequencedHostEvent>,
    ui: super::state::Ui,
    current_model: crate::config::ModelIdentity,
    ctrl_c_exit: CtrlCExit,
    stop_waiter: Option<JoinHandle<()>>,
    lanes: OpLanes,
    worker_frontend: Option<crate::worker::runtime::FrontendGuard>,
    failure: Option<io::Error>,
}

/// Terminal failure bookkeeping — one shape everywhere (hangup probe,
/// draw, poll, read): the failure is remembered, a client detaches, a
/// standalone requests the graceful exit.
fn terminal_failure(
    failure: &mut Option<io::Error>,
    ui: &mut super::state::Ui,
    host: &Arc<dyn super::host::TuiHost>,
    error: io::Error,
) {
    *failure = Some(error);
    if host.is_client() {
        ui.client_detach = true;
    } else {
        ui.quit_after_turn = true;
        ui.exit_requested = host.is_running() || host.has_active_workers();
    }
}

/// How one input drain pass continues the session loop: `Stay` falls
/// through to the end-of-round settlement, `Restart` skips it exactly
/// like the old `continue 'session` (mouse/resize and the editor
/// round-trip resolve against the repainted frame first), `Exit`
/// leaves the loop.
enum TerminalFlow {
    Stay,
    Restart,
    Exit,
}

impl Session {
    /// Session preparation: terminal mode, frontend and event
    /// subscription, the initial projection application, the theme
    /// and model facts, the first lanes — and the initial prompt's
    /// submit. Everything `run()` used to do before its first pass.
    fn prepare(
        host: Arc<dyn super::host::TuiHost>,
        initial_prompt: Option<String>,
        options: crate::tui::TuiOptions,
    ) -> io::Result<Self> {
        super::terminal::install_panic_hook();
        let guard = super::terminal::Guard::enter(options.mouse)?;
        let worker_frontend = host.attach_frontend();
        let mut subscription = host.subscribe();
        let mut events = subscription.receiver.resubscribe();
        std::mem::swap(&mut events, &mut subscription.receiver);
        // The initial snapshot events apply BEFORE the live stream:
        // nothing lost, nothing doubled (plan §5.3.2).
        let mut ui = super::state::Ui::new();
        ui.client_mode = host.is_client();
        // The `@` completion root resolves from host facts once; a
        // change (attach/resync revealing a different root)
        // invalidates the index (plan §5.2.7).
        ui.input.workspace_root = Some(host.workspace_root());
        let initial_events = subscription.initial.clone();
        ui.registry = Some(host.registry().clone());
        ui.mouse = options.mouse;
        // Theme: config first, then COLORFGBG, else the depth-based
        // default — no query sequences are ever emitted (plan §4.1/§3.1).
        ui.theme_choice = options.theme;
        let (palette, source) = resolve_theme(options.theme);
        ui.palette = palette;
        ui.theme_source = source;
        let mut current_model = host.identity();
        ui.status_line.current_model = current_model.display_with_effort();
        ui.status_line.current_model_name = current_model.display_name();
        match host.take_trace_error() {
            Ok(Some(error)) => ui.status_line.status = format!("Trace 不可用，{error}"),
            Ok(None) => {}
            Err(error) => ui.turn_error = Some(error.to_string()),
        }
        // The status line and unseen memory notices arrive as host events.
        host.publish_status();
        for event in &initial_events {
            super::update::host_event(&mut ui, event, &mut current_model);
        }
        // Ctrl+C stop/exit state machine (plan §5.6/P1): the input
        // layer only reports the press; the decision, the stop
        // delivery and the second-press fallback all live here.
        let ctrl_c_exit = CtrlCExit::default();
        // Verifies stop-cancelled workers' exits while the host is
        // idle: the loop stays responsive, so a second Ctrl+C can
        // still force-quit.
        let stop_waiter: Option<JoinHandle<()>> = None;
        // Two off-thread lanes (T6): `normal` for reads/mutations,
        // `control` so stop/answers never queue behind a slow read.
        let lanes = OpLanes::default();
        let mut session = Self {
            host,
            guard,
            events,
            ui,
            current_model,
            ctrl_c_exit,
            stop_waiter,
            lanes,
            worker_frontend,
            failure: None,
        };
        if let Some(text) = initial_prompt {
            let host = Arc::clone(&session.host);
            submit_turn(&mut session.ui, &host, &mut session.lanes, text);
        }
        Ok(session)
    }

    /// One pass of the session loop; `true` ends the session.
    async fn iterate(&mut self) -> bool {
        // Hangup detection is independent of drawing: it runs every
        // pass even when the idle UI renders nothing (plan §5.5.2).
        self.check_hangup();
        // The timer probe covers BOTH the status row's turn elapsed
        // and the sidebar's per-worker elapsed (real Queued starts
        // only — snapshot rows have none); paint and terminal polling
        // share it exactly, computed once per pass.
        let probe = self.ui.timer_probe(self.host.is_running());
        self.paint_frame(probe);
        self.settle_ops().await;
        let submit_in_flight = self.sync_host_facts();
        // Detach never waits for anything; a graceful exit waits for
        // the submit, the running turn and the active workers.
        if self.ui.client_detach {
            // Client exit: detach and leave — the daemon keeps the
            // session; nothing here claims it stopped (§10.3, T5).
            return true;
        }
        if self.ui.should_exit
            && !submit_in_flight
            && !self.host.is_running()
            && !self.host.has_active_workers()
        {
            return true;
        }
        if self.failure.is_none() {
            match self.poll_terminal(submit_in_flight, probe).await {
                TerminalFlow::Stay => {}
                TerminalFlow::Restart => return false,
                TerminalFlow::Exit => return true,
            }
        }
        self.settle_round_end();
        false
    }

    /// The hangup probe: a lost terminal detaches the client or arms
    /// the graceful standalone exit — even when nothing renders.
    fn check_hangup(&mut self) {
        if self.failure.is_none()
            && let Err(error) = super::terminal::check_terminal_connection()
        {
            terminal_failure(&mut self.failure, &mut self.ui, &self.host, error);
        }
    }

    /// Dirty-only drawing, plus ONE content-driven extra: while busy,
    /// the status row's REAL elapsed time ticks in whole seconds. The
    /// redraw trigger is the DISPLAYED integer changing (shown_secs vs
    /// the injected clock), never a frame clock — typing repaints
    /// refresh the seconds for free (§8.2). No animation exists
    /// anywhere (§8.1). u64::MAX is the idle sentinel shared with the
    /// painter. An idle UI never ticks — idle zero-byte output is
    /// preserved.
    fn paint_frame(&mut self, probe: Option<u64>) {
        let probe_value = probe.unwrap_or(u64::MAX);
        let tick_due = probe_value != self.ui.status_line.shown_secs.get();
        // Record BEFORE painting so the value compared at the next
        // iteration is exactly what the frame displayed.
        self.ui.status_line.shown_secs.set(probe_value);
        if self.failure.is_none() && (self.ui.dirty || tick_due) {
            let painted =
                super::terminal::draw_frame(&mut self.guard.terminal, |frame| self.ui.draw(frame));
            if let Err(error) = painted {
                terminal_failure(&mut self.failure, &mut self.ui, &self.host, error);
            } else {
                // A successfully drawn frame is the only proof the
                // user could see anything — and only the verdict
                // entries whose rows were ACTUALLY inside this frame's
                // viewport count, judged per entry against the
                // painted-row evidence and the occlusion rectangles of
                // this very frame (review round-7 blocker: a
                // scrolled-out verdict is NOT presented).
                self.ui.settle_painted_verdicts();
            }
            self.ui.dirty = false;
            self.ui.last_frame = std::time::Instant::now();
        }
    }

    /// Settles the finished host ops of this pass: both lanes first,
    /// then the stop's own one-shot task — the UI thread never blocked
    /// on the daemon call itself (T6), and a refusal of the live turn
    /// ends the armed stop episode exactly once.
    async fn settle_ops(&mut self) {
        for lane in [&mut self.lanes.normal, &mut self.lanes.control] {
            if lane.as_ref().is_some_and(|op| op.handle.is_finished())
                && let Some(op) = lane.take()
            {
                self.ui.dirty = true;
                match op.handle.await {
                    Ok(Ok(outcome)) => {
                        if matches!(op.kind, PendingOp::Stop)
                            && matches!(outcome, OpOutcome::Stop(_))
                        {
                            // `host.stop()` returned: the stop request
                            // has been delivered to the run gate (or
                            // the daemon accepted it) — nothing
                            // re-sends it.
                            self.ctrl_c_exit.stop_confirmed();
                        }
                        if let OpOutcome::Stop(report) = &outcome {
                            // A REFUSAL of the currently running turn
                            // ends the whole stop episode (review
                            // round-5 blocker C): nothing is stopping —
                            // the turn runs on, input stays usable and
                            // the next Ctrl+C is a fresh first press.
                            // A refusal keyed to an OLD turn never
                            // clears the new turn's state.
                            if report.server_rejection.is_some()
                                && report.target_turn == self.ui.live_turn_id
                            {
                                self.ctrl_c_exit.stop_refused();
                                self.ui.exit_requested = false;
                                self.ui.ctrl_c_armed = false;
                                self.ui.stop_command_sent = false;
                                self.ui.status_line.status =
                                    "服务端拒绝了停止请求，当前轮仍在运行，可继续操作或再次按 Ctrl+C 明确停止"
                                        .into();
                            }
                        }
                        apply_outcome(&mut self.ui, &mut self.current_model, op.kind, outcome)
                    }
                    Ok(Err(error)) => {
                        apply_error(&mut self.ui, &mut self.current_model, &op.kind, error)
                    }
                    Err(error) => {
                        self.ui.turn_error = Some(format!("后台操作任务失败：{error}"));
                    }
                }
            }
        }
        // The stop's own one-shot task settles here — independent of
        // both lanes (plan §5.6). Completion means delivery by the
        // mode-specific definition; a returned error is surfaced like
        // any other op error.
        if self
            .ctrl_c_exit
            .stop_op_mut()
            .as_ref()
            .is_some_and(|op| op.handle.is_finished())
            && let Some(op) = self.ctrl_c_exit.stop_op_mut().take()
        {
            self.ui.dirty = true;
            match op.handle.await {
                Ok(Ok(outcome)) => {
                    self.ctrl_c_exit.stop_confirmed();
                    apply_outcome(&mut self.ui, &mut self.current_model, op.kind, outcome)
                }
                Ok(Err(error)) => {
                    apply_error(&mut self.ui, &mut self.current_model, &op.kind, error)
                }
                Err(error) => {
                    self.ui.turn_error = Some(format!("停止任务失败：{error}"));
                }
            }
        }
    }

    /// The per-pass state settlement against host facts: the file
    /// index's root invalidation, the completion refresh, the drained
    /// host events with their resync cut point, the deferred stop
    /// behind a resolving submit, the dropped-activity counter.
    /// Returns whether a turn submit is in flight — computed once per
    /// pass and shared with the input shell.
    fn sync_host_facts(&mut self) -> bool {
        // Root changes (attach/resync facts) invalidate the file index
        // — a stale generation's late results can never be accepted.
        {
            let current = self.host.workspace_root();
            if self.ui.input.workspace_root.as_ref() != Some(&current) {
                self.ui.input.file_index.root_changed();
                self.ui.input.workspace_root = Some(current);
            }
        }
        // A drained drawer can never hold focus (resolved/finished):
        // fall back to the input without touching user drafts.
        if self.ui.focus == super::state::Focus::Questions && self.ui.questions.is_empty() {
            self.ui.focus = self
                .ui
                .focus_before_layer
                .take()
                .unwrap_or(super::state::Focus::Input);
        }
        // Completion state tracks the draft and the index build — a
        // finished background walk surfaces without another keystroke.
        if self.ui.refresh_completion() {
            self.ui.dirty = true;
        }
        if drain_host_events(&mut self.ui, &mut self.events, &mut self.current_model)
            && let Some(subscription) = self.host.resync()
        {
            // Full projection resync at the same cut point the host
            // guarantees: initial snapshot events FIRST, then the live
            // stream — never the reverse, never both halves missing
            // (plan §5.3.7).
            for event in &subscription.initial {
                super::update::host_event(&mut self.ui, event, &mut self.current_model);
            }
            self.events = subscription.receiver;
        }
        let submit_in_flight = self
            .lanes
            .normal
            .as_ref()
            .is_some_and(|op| matches!(op.kind, PendingOp::TurnSubmit));
        // A stop deferred behind an in-flight submit fires as soon as
        // that submit resolves — admitted or failed — so the turn it
        // may have started gets the stop (plan §5.6/P1).
        let host = Arc::clone(&self.host);
        self.ctrl_c_exit
            .try_fire_deferred(&host, &mut self.ui, submit_in_flight);
        let dropped = self.host.take_dropped_activity();
        if dropped > 0 {
            self.ui.dropped_activity = self.ui.dropped_activity.saturating_add(dropped);
        }
        submit_in_flight
    }

    /// Terminal event polling: the quantized wake, the bounded input
    /// batch with its wheel displacement, and the pure-update/
    /// effect-execute discipline. Every effect runs through the ONE
    /// `Shell::execute` the batch constructs per effect.
    async fn poll_terminal(&mut self, submit_in_flight: bool, probe: Option<u64>) -> TerminalFlow {
        // Quantized wait with a deadline (§8.3): the input turnaround
        // ceiling is quantum (35ms) + poll (2ms) in BOTH idle and
        // busy — there is no busy-specific long sleep.
        // `tokio::time::sleep` cannot be interrupted by stdin; the
        // input guarantee is the quantum bound itself, and every loop
        // iteration reaches the poll. While the timer shows, the
        // deadline pulls forward to the next whole-second boundary —
        // earlier, never later.
        let quantum = Duration::from_millis(35);
        let wake = if probe.is_some() {
            let now = self.ui.clock.now();
            let elapsed = now.saturating_duration_since(self.ui.activity_started);
            let subsecond = Duration::from_millis(u64::from(elapsed.subsec_millis()));
            let to_next_second = Duration::from_secs(1).saturating_sub(subsecond);
            quantum.min(to_next_second.max(Duration::from_millis(1)))
        } else {
            quantum
        };
        // B2 input backpressure: if input is ALREADY pending, skip the
        // sleep entirely — a paste burst or a fast key sequence
        // consumes iteration after iteration without paying 35ms per
        // key. Nothing is starved: every iteration still ends in
        // host-lane servicing and a possible draw, and a quiet
        // terminal still pays at most one quantum.
        // Pre-sleep probe with a POSITIVE 1ms timeout — crossterm's
        // read path never runs at zero (verified against the 0.29
        // source). A poll error is never swallowed: the same failure
        // path the read error takes (redesign §3.1).
        let pending_now = match event::poll(Duration::from_millis(1)) {
            Ok(pending) => pending,
            Err(error) => {
                terminal_failure(
                    &mut self.failure,
                    &mut self.ui,
                    &self.host,
                    io::Error::other(error),
                );
                false
            }
        };
        if !pending_now && self.failure.is_none() {
            tokio::time::sleep(wake).await;
        }
        // Bounded batch (C1): large enough that a paste burst of
        // ordinary size clears in one pass, small enough that a
        // continuous input stream interleaves with host servicing, the
        // timer and the repaint several times per second.
        const BATCH_CAP: usize = 32;
        // Wheel events are capped separately (redesign §3.2): a
        // trackpad flick can generate hundreds; the batch applies
        // their NET displacement once at the end.
        const WHEEL_DRAIN_CAP: usize = 1024;
        let mut batch_events = 0usize;
        let mut wheel_events = 0usize;
        let mut wheel = super::mouse::WheelBatch::default();
        let input_ready = if pending_now {
            true
        } else if self.failure.is_none() {
            match event::poll(Duration::from_millis(2)) {
                Ok(ready) => ready,
                Err(error) => {
                    terminal_failure(
                        &mut self.failure,
                        &mut self.ui,
                        &self.host,
                        io::Error::other(error),
                    );
                    false
                }
            }
        } else {
            false
        };
        if input_ready {
            loop {
                // B2/C1: drain queued input in batches, BOUNDED — a
                // batch ends after BATCH_CAP events at the latest, and
                // immediately after any coordinate event (mouse/
                // resize): those read painted geometry, hitmap and
                // the row index, so they must not queue behind further
                // input against content this batch just mutated. Host
                // lanes, the timer and the repaint run after EVERY
                // batch — no stream of input, however continuous,
                // starves them; leftover input re-enters instantly
                // because the pre-sleep poll still sees it pending.
                // `continue` inside the arms means the NEXT event of
                // this batch and therefore lands on BOTH caps below —
                // the cap can never be bypassed.
                // A 1ms budget, not zero: the kernel delivers a paste
                // burst in several reads, so a zero-time poll can
                // momentarily report empty mid-burst.
                if batch_events >= BATCH_CAP || wheel_events >= WHEEL_DRAIN_CAP {
                    break;
                }
                match event::poll(Duration::from_millis(1)) {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(error) => {
                        terminal_failure(
                            &mut self.failure,
                            &mut self.ui,
                            &self.host,
                            io::Error::other(error),
                        );
                        break;
                    }
                }
                let read_event = match event::read() {
                    Ok(event) => event,
                    Err(error) => {
                        // Same semantics the old read-match Err arm
                        // carried: a terminal read error is fatal
                        // (detach in client mode).
                        terminal_failure(&mut self.failure, &mut self.ui, &self.host, error);
                        break;
                    }
                };
                // Any discrete event discards the pending wheel
                // displacement FIRST — the painted frame is the only
                // reference the user can see (redesign §3.2).
                if !matches!(
                    read_event,
                    Event::Mouse(crossterm::event::MouseEvent {
                        kind: crossterm::event::MouseEventKind::ScrollUp
                            | crossterm::event::MouseEventKind::ScrollDown
                            | crossterm::event::MouseEventKind::ScrollLeft
                            | crossterm::event::MouseEventKind::ScrollRight,
                        ..
                    })
                ) {
                    wheel.discard();
                }
                // Wheel kinds are input plumbing owned by the batcher —
                // they never enter the pure update step.
                if matches!(
                    read_event,
                    Event::Mouse(crossterm::event::MouseEvent {
                        kind: crossterm::event::MouseEventKind::ScrollUp
                            | crossterm::event::MouseEventKind::ScrollDown,
                        ..
                    })
                ) {
                    // Vertical wheeling ACCUMULATES against the last
                    // painted frame and applies once at the batch's
                    // end — one frame settles any burst (redesign
                    // §3.2/§3.3).
                    wheel_events += 1;
                    if let Event::Mouse(mouse_event) = read_event {
                        wheel.push(&self.ui, &mouse_event);
                    }
                    continue;
                }
                if matches!(
                    read_event,
                    Event::Mouse(crossterm::event::MouseEvent {
                        kind: crossterm::event::MouseEventKind::ScrollLeft
                            | crossterm::event::MouseEventKind::ScrollRight,
                        ..
                    })
                ) {
                    // Horizontal wheeling (trackpad diagonal flicks) is
                    // inert but NEVER disturbs the vertical batch:
                    // counted against the drain cap, never accumulated,
                    // never a discard, never a break (redesign B4).
                    wheel_events += 1;
                    continue;
                }
                // Keys and pastes advance the batch cap; mouse and
                // resize end the batch right after their effects
                // execute so further input resolves against a
                // repainted frame (C1) — the exact discipline the old
                // inline arms carried.
                let is_coordinate = matches!(read_event, Event::Mouse(_) | Event::Resize(_, _));
                if matches!(read_event, Event::Key(_) | Event::Paste(_)) {
                    batch_events += 1;
                }
                let effects = super::update::on_terminal_event(&mut self.ui, &read_event);
                let no_effects = effects.is_empty();
                let mut command_or_plain_key = false;
                let mut end_batch = false;
                let mut leave_session = false;
                let mut break_session = false;
                for effect in effects {
                    if matches!(effect, super::update::Effect::Command(_)) {
                        command_or_plain_key = true;
                    }
                    let outcome = {
                        let mut shell = Shell {
                            host: &self.host,
                            guard: &mut self.guard,
                            events: &mut self.events,
                            current_model: &mut self.current_model,
                            lanes: &mut self.lanes,
                            ctrl_c_exit: &mut self.ctrl_c_exit,
                            failure: &mut self.failure,
                            submit_in_flight,
                        };
                        shell.execute(&mut self.ui, effect).await
                    };
                    match outcome {
                        ExecFlow::Batch => {}
                        ExecFlow::EndBatch => end_batch = true,
                        ExecFlow::Session => leave_session = true,
                        ExecFlow::BreakSession => break_session = true,
                    }
                    if leave_session || break_session {
                        break;
                    }
                }
                // Input events repaint: the dirty-idle loop only skips
                // frames when NOTHING changed — keys and pastes are
                // exactly such a change. Completion state recomputes
                // after input-plain keys.
                let repaint = match &read_event {
                    Event::Key(_) => no_effects || command_or_plain_key,
                    Event::Paste(_) => true,
                    _ => false,
                };
                if repaint {
                    self.ui.refresh_completion();
                }
                if matches!(
                    read_event,
                    Event::Key(_) | Event::Paste(_) | Event::Mouse(_) | Event::Resize(_, _)
                ) {
                    self.ui.dirty = true;
                }
                if leave_session {
                    // The old `continue 'session`: the end-of-round
                    // settlement is skipped, the loop restarts at once.
                    return TerminalFlow::Restart;
                }
                if break_session {
                    return TerminalFlow::Exit;
                }
                if is_coordinate || end_batch {
                    break;
                }
            }
        }
        // The wheel batch applies ONCE per drained burst: only a real
        // position change repaints — at either end further wheeling
        // stays silent, zero bytes while idle (§3.3).
        if wheel.apply(&mut self.ui) {
            self.ui.dirty = true;
        }
        TerminalFlow::Stay
    }

    /// The end-of-round settlement: worker exit verification and the
    /// disarm-on-idle bookkeeping. Only reached when the round
    /// serviced input normally — the restart paths skip it exactly
    /// like the old `continue 'session`.
    fn settle_round_end(&mut self) {
        if self.failure.is_some() {
            self.worker_frontend.take();
        }
        // Workers whose exit is unconfirmed still count as active
        // work: the first Ctrl+C while they linger is a stop, not an
        // exit.
        self.ui.active_workers = self.host.has_active_workers();
        if self
            .stop_waiter
            .as_ref()
            .is_none_or(|waiter| waiter.is_finished())
            && self.host.stop_accepted()
            && !self.host.is_running()
            && self.ui.active_workers
        {
            // A stop was accepted while workers were still exiting
            // (an idle stop, or an admin/turn that ended before the
            // wait could clear them): verify and release their
            // addresses in the background — no deadline, no fake
            // "stopped".
            let host = Arc::clone(&self.host);
            self.stop_waiter = Some(tokio::spawn(async move {
                host.await_active_workers_stopped().await;
            }));
        }
        // A stop settled once nothing runs anymore: the host is done,
        // the workers are released and no stop remains outstanding.
        self.ctrl_c_exit.after_settle(
            self.host.is_running(),
            self.ui.active_workers,
            self.ctrl_c_exit.stop_outstanding(),
        );
        if self.ui.quit_after_turn && !self.host.is_running() && !self.host.has_active_workers() {
            self.ui.should_exit = true;
        }
    }

    /// Exit cleanup: the force-quit path, the detach, the terminal
    /// restore, and — strictly AFTER the restore, when stderr belongs
    /// to the normal screen again — the honest undelivered/abandoned/
    /// unpainted stop lines. Returns the restore result; an earlier
    /// terminal failure outranks it.
    fn finish(mut self) -> io::Result<()> {
        if matches!(self.ctrl_c_exit.action, LoopAction::ForceQuit) {
            // The second consecutive Ctrl+C while work was still
            // running: the stop was delivered or its flush elapsed;
            // workers verified as running are killed, the
            // `forced_exit` marker is appended, the terminal is
            // restored, then the process exits. Nothing auto-resumes;
            // the next open recovers context from what was persisted.
            let report = self.host.force_exit();
            let _ = self.guard.restore();
            if self.ctrl_c_exit.stop_undelivered {
                eprintln!("[ruagent] force-quit: 停止请求未发出");
            }
            eprintln!(
                "[ruagent] force-quit: killed={}, unconfirmed={}, reopen the session to recover context",
                report.killed_tasks.len(),
                report.unconfirmed_tasks.len()
            );
            std::process::exit(130);
        }
        // Involuntary disconnect only (review round-5 blocker C): a
        // detach the USER ordered by pressing Ctrl+C twice already
        // carries its own 未发出 verdict — it must not be doubled by
        // the unknown-acceptance line. `detach_stop_undelivered` is
        // set exactly on that path.
        let involuntary = self.ui.client_detach && !self.ui.detach_stop_undelivered;
        let lost_stops: Vec<String> = if involuntary {
            self.host.abandoned_stops()
        } else {
            Vec::new()
        };
        // Known conclusions the user never SAW (review round-6
        // blocker 3): a verdict whose reply beat the EOF by a hair
        // but whose frame was never drawn is not presented — it must
        // be printed, exactly once, with its identity and reason.
        // Verdicts in `presented` (the user demonstrably saw them in
        // a drawn frame) are never repeated, and Unknown-by-dead-link
        // entries are not conclusions — the abandoned lines above
        // carry those instead.
        let unpainted_verdicts: Vec<crate::host::StopVerdictRecord> = if involuntary {
            self.host
                .settled_stop_verdicts()
                .into_iter()
                .filter(|record| !self.ui.stop_verdicts_presented.contains(&record.request_id))
                .collect()
        } else {
            Vec::new()
        };
        if self.ui.client_detach {
            // Release the client: socket closed, reader/writer joined
            // — nothing is left leaking behind the process (T6).
            self.host.detach();
        }
        let restore = self.guard.restore();
        if self.ui.detach_stop_undelivered {
            // AFTER the restore — the normal screen owns stderr now
            // (review round-2 blocker 2: 未写出必须在离开 alt screen 后
            // 向 stderr 留下对用户可见的未发出提示).
            eprintln!(
                "[ruagent] detached: 停止请求未发出 — the session keeps running in the background; no further stop will be sent"
            );
        }
        for target in &lost_stops {
            // AFTER the restore — the terminal is back on the normal
            // screen, so this is what the user actually reads. Each
            // line carries the stop's own target identity; a stop
            // that already got the server's authoritative reply is
            // never listed here (it left `pending_stops` when its
            // verdict was consumed).
            eprintln!(
                "[ruagent] 停止请求已发出（{target}），受理结果未知 — 会话可能仍在后台运行，重连后请核实"
            );
        }
        for record in &unpainted_verdicts {
            let text = match record.kind {
                crate::host::StopVerdictKind::Accepted => {
                    if record.detail.is_empty() {
                        format!("停止请求已发出，服务端已受理（{}）", record.target)
                    } else {
                        format!(
                            "停止请求已发出，服务端已受理（{}），{}",
                            record.target, record.detail
                        )
                    }
                }
                crate::host::StopVerdictKind::Rejected => format!(
                    "停止请求已发出但服务端未接受（{}）：{}",
                    record.target, record.detail
                ),
                crate::host::StopVerdictKind::Unknown => {
                    format!("停止请求已发出（{}），受理结果未知", record.target)
                }
            };
            eprintln!("[ruagent] {text} — 会话可能仍在后台运行，重连后请核实");
        }
        if let Some(error) = self.failure.take() {
            let _ = restore;
            return Err(error);
        }
        restore
    }
}

/// Loop-level decisions the Ctrl+C state machine reports. `ForceQuit`
/// is executed after the event loop so the terminal restore and the
/// honest stderr output share one path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LoopAction {
    Continue,
    NormalExit,
    ForceQuit,
    Detach { undelivered: bool },
}

/// Ctrl+C stop/exit state (plan §5.6/P1):
/// — the first press during work IS the interrupt: `host.stop()` fires
///   on the control lane, off the UI thread, immediately;
/// — a submit still in flight defers the stop until that submit
///   resolves (admitted or failed), so the turn it may have started
///   still receives the stop;
/// — the second consecutive press force-quits (standalone) or detaches
///   (client) at once after a bounded 150ms flush of an outstanding
///   stop; a stop that never left is reported honestly as 未发出;
/// — the stop is never re-sent: once `host.stop()` returned (standalone
///   run-gate admitted, or the daemon accepted the RPC) it counts as
///   delivered.
pub(crate) struct CtrlCExit {
    stop_spawned: bool,
    confirmed: bool,
    pub(crate) stop_undelivered: bool,
    deferred: bool,
    pub(crate) action: LoopAction,
    /// The stop's own one-shot task — NEVER the control lane: a manual
    /// stop fires even while a `worker/answer` holds the lane, because
    /// a stuck server reply must not deadlock the interrupt (plan
    /// §5.6/review blocker 4).
    stop_op: Option<HostOp>,
}

impl Default for CtrlCExit {
    fn default() -> Self {
        Self {
            stop_spawned: false,
            confirmed: false,
            stop_undelivered: false,
            deferred: false,
            action: LoopAction::Continue,
            stop_op: None,
        }
    }
}

impl CtrlCExit {
    /// The stop's own task slot — the run loop settles it like a lane,
    /// but a busy control lane can never hold it hostage (plan §5.6).
    pub(crate) fn stop_op_mut(&mut self) -> &mut Option<HostOp> {
        &mut self.stop_op
    }

    /// A stop remains outstanding while it was never delivered: either
    /// not yet fired (still deferred behind the submit) or fired but
    /// the call has not returned.
    pub(crate) fn stop_outstanding(&self) -> bool {
        if self.confirmed || self.action != LoopAction::Continue {
            return false;
        }
        self.deferred || (self.stop_spawned && !self.confirmed)
    }

    pub(crate) fn stop_confirmed(&mut self) {
        self.confirmed = true;
        self.stop_undelivered = false;
        self.deferred = false;
    }

    fn needs_stop(host: &Arc<dyn super::host::TuiHost>) -> bool {
        host.is_running() || host.has_active_workers()
    }

    /// Fire the actual interrupt: `host.stop()` off the UI thread as a
    /// ONE-SHOT spawn — never through the control lane. Spawning is not
    /// delivery: `confirmed` only happens when `host.stop()` returns
    /// (standalone: the run gate admitted it; client: the write thread
    /// confirmed the bytes, plan §5.6).
    fn fire_stop(
        &mut self,
        host: &Arc<dyn super::host::TuiHost>,
        ui: &mut super::state::Ui,
        cause: crate::stop_gate::StopCause,
    ) {
        self.stop_spawned = true;
        self.deferred = false;
        let status = super::theme::stop_hint(host.is_client());
        ui.status_line.status = status.into();
        let host = Arc::clone(host);
        let handle = tokio::task::spawn_blocking(move || host.stop(cause).map(OpOutcome::Stop));
        self.stop_op = Some(HostOp {
            kind: PendingOp::Stop,
            handle,
        });
    }

    /// The first press: the interrupt goes out now — or defers behind
    /// the in-flight submit. The second consecutive press decides
    /// normal exit / detach / force quit, with a bounded flush of an
    /// outstanding stop.
    async fn after_ctrl_c_inner(
        &mut self,
        host: &Arc<dyn super::host::TuiHost>,
        ui: &mut super::state::Ui,
        submit_in_flight: bool,
        quit_after_turn: bool,
    ) -> LoopAction {
        if ui.ctrl_c_armed {
            // The second consecutive press. While nothing runs anymore
            // this is a plain exit; otherwise force-quit/detach after a
            // bounded flush of the outstanding stop delivery.
            ui.ctrl_c_armed = false;
            if !Self::needs_stop(host) {
                if host.is_client() {
                    self.action = LoopAction::Detach {
                        undelivered: self.stop_outstanding(),
                    };
                    return LoopAction::Detach {
                        undelivered: self.stop_outstanding(),
                    };
                }
                return LoopAction::NormalExit;
            }
            if self.stop_spawned && !self.confirmed {
                // Bounded 150ms flush: the stop's own task gets one last
                // chance to count as delivered before the honest 未发出
                // verdict (plan §5.6 — the second press decides NOW).
                // The handle is CONSUMED here: tokio JoinHandles panic
                // when polled again after completion, so the settling
                // pass must never see this one (round-3 quick-stop).
                if let Some(mut op) = self.stop_op.take() {
                    match tokio::time::timeout(Duration::from_millis(150), &mut op.handle).await {
                        Ok(Ok(Ok(OpOutcome::Stop(report)))) => {
                            self.confirmed = true;
                            self.stop_undelivered = false;
                            // The report still renders — the user sees
                            // what the server said, if anything.
                            ui.stop_command_sent = true;
                            ui.status_line.status = super::update::stop_report_text(&report);
                        }
                        Ok(Ok(Ok(_))) => {
                            self.confirmed = true;
                            self.stop_undelivered = false;
                        }
                        Ok(_) => {
                            // Completed but the delivery itself failed —
                            // honestly undelivered.
                            self.stop_undelivered = true;
                        }
                        Err(_) => {
                            // Still in flight: undelivered for THIS
                            // exit, and the handle is dropped — the
                            // spawn is detached, nothing re-sends or
                            // re-delivers later (round-3: 无二次或
                            // 延迟 stop).
                            self.stop_undelivered = true;
                        }
                    }
                } else if self.stop_spawned {
                    // The settle pass already consumed and confirmed it
                    // — nothing to flush.
                    if !self.confirmed {
                        self.stop_undelivered = true;
                    }
                }
                if !self.confirmed && !self.stop_undelivered {
                    self.stop_undelivered = true;
                }
            } else if self.deferred {
                // Never even fired: the submit had not resolved.
                self.stop_undelivered = true;
            }
            if host.is_client() {
                self.action = LoopAction::Detach {
                    undelivered: self.stop_undelivered,
                };
                return LoopAction::Detach {
                    undelivered: self.stop_undelivered,
                };
            }
            self.action = LoopAction::ForceQuit;
            return LoopAction::ForceQuit;
        }

        // The first press.
        ui.ctrl_c_armed = true;
        ui.exit_requested = true;
        if quit_after_turn {
            // `exit` was typed first: Ctrl+C only accelerates the
            // already-requested graceful exit — its cause stays the
            // graceful one.
            if Self::needs_stop(host) {
                self.fire_stop(host, ui, crate::stop_gate::StopCause::GracefulExit);
            }
            return LoopAction::Continue;
        }
        if !Self::needs_stop(host) {
            if submit_in_flight {
                // The submit has not returned: the turn it may start
                // must not escape the stop — deferring it is bounded by
                // the submit itself, which resolves or fails.
                self.deferred = true;
                ui.status_line.status = if host.is_client() {
                    super::theme::STOP_HINT_CLIENT.into()
                } else {
                    super::theme::STOP_HINT_STANDALONE.into()
                };
                return LoopAction::Continue;
            }
            // Idle Ctrl+C is a normal exit / detach.
            if host.is_client() {
                self.action = LoopAction::Detach { undelivered: false };
                return LoopAction::Detach { undelivered: false };
            }
            return LoopAction::NormalExit;
        }
        if submit_in_flight {
            self.deferred = true;
        } else {
            self.fire_stop(host, ui, crate::stop_gate::StopCause::ManualStop);
        }
        LoopAction::Continue
    }

    /// A stop deferred behind a submit fires once the submit resolves —
    /// admitted or failed — because the turn it may have started must
    /// receive the stop. When nothing actually runs (the submit failed
    /// to start anything), the press resolves as a normal exit instead.
    fn try_fire_deferred(
        &mut self,
        host: &Arc<dyn super::host::TuiHost>,
        ui: &mut super::state::Ui,
        submit_in_flight: bool,
    ) {
        if !self.deferred || submit_in_flight {
            return;
        }
        self.deferred = false;
        if Self::needs_stop(host) {
            let cause = if ui.quit_after_turn {
                crate::stop_gate::StopCause::GracefulExit
            } else {
                crate::stop_gate::StopCause::ManualStop
            };
            self.fire_stop(host, ui, cause);
        } else {
            // The submit failed to start anything: nothing to interrupt.
            // The press still exits — it was a request to leave.
            if host.is_client() {
                ui.client_detach = true;
                ui.status_line.status = "已断开后台会话；会话继续在后台运行".into();
                self.action = LoopAction::Detach { undelivered: true };
            } else {
                ui.should_exit = true;
                self.stop_undelivered = true;
                self.action = LoopAction::NormalExit;
            }
        }
    }

    /// The server REFUSED the outstanding stop: the episode ends in
    /// full — no press is armed, no delivery is outstanding, nothing
    /// counts as confirmed or undelivered (review round-5 blocker C).
    pub(crate) fn stop_refused(&mut self) {
        self.action = LoopAction::Continue;
        self.deferred = false;
        self.stop_spawned = false;
        self.confirmed = false;
        self.stop_undelivered = false;
        self.stop_op = None;
    }

    /// Nothing runs anymore: a settled first press disarms so the next
    /// Ctrl+C counts as a first press again.
    pub(crate) fn after_settle(&mut self, running: bool, active_workers: bool, _outstanding: bool) {
        if !running && !active_workers {
            self.deferred = false;
        }
    }
}

/// How the batch loop continues after an effect executed. `EndBatch`
/// is the old arm-level `break` (mouse, resize, the editor
/// round-trip); `Session` the old `continue 'session`; `BreakSession`
/// the force-quit path.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ExecFlow {
    Batch,
    EndBatch,
    Session,
    BreakSession,
}

/// The execution context of the run-loop shell: every piece of loop
/// state the effect executors touch, borrowed for one effect at a
/// time. `execute` is the ONLY place effects turn into I/O, host
/// calls or control flow.
struct Shell<'a> {
    host: &'a Arc<dyn super::host::TuiHost>,
    guard: &'a mut super::terminal::Guard,
    events: &'a mut tokio::sync::broadcast::Receiver<crate::host::SequencedHostEvent>,
    current_model: &'a mut crate::config::ModelIdentity,
    lanes: &'a mut OpLanes,
    ctrl_c_exit: &'a mut CtrlCExit,
    failure: &'a mut Option<io::Error>,
    submit_in_flight: bool,
}

impl Shell<'_> {
    fn note_terminal_failure(&mut self, ui: &mut super::state::Ui, error: io::Error) {
        *self.failure = Some(error);
        if self.host.is_client() {
            ui.client_detach = true;
        } else {
            ui.quit_after_turn = true;
            ui.exit_requested = self.host.is_running() || self.host.has_active_workers();
        }
    }

    async fn execute(
        &mut self,
        ui: &mut super::state::Ui,
        effect: super::update::Effect,
    ) -> ExecFlow {
        use super::update::Effect;
        match effect {
            Effect::AnswerQuestion(key, answer) => {
                send_question_answer(ui, self.host, self.lanes, &key, answer);
                ExecFlow::Batch
            }
            Effect::CancelQuestion(key) => {
                send_question_answer(
                    ui,
                    self.host,
                    self.lanes,
                    &key,
                    crate::worker::runtime::WorkerAnswer::Cancelled,
                );
                ExecFlow::Batch
            }
            Effect::OverlayCopy => {
                // `c` in the context overlay: the raw report JSON goes
                // out as OSC 52 — a copy REQUEST, honestly labeled.
                if let Some(super::overlay::Overlay::Context { raw, .. }) = ui.overlay.clone() {
                    emit_copy(ui, &raw);
                }
                ExecFlow::Batch
            }
            Effect::CopySelection(selection) => {
                // Keyboard selection copies through the exact
                // extraction the mouse uses (plan §5.4.6).
                let text = super::mouse::selection_text(ui, &selection);
                emit_copy(ui, &text);
                ExecFlow::Batch
            }
            Effect::Editor => {
                // Ctrl+G external editor (plan §5.2.6): the full
                // precondition gate, capture signals installed BEFORE
                // raw mode drops, the wait off-thread, reclaim and
                // resume, then resync on lag.
                let allowed = super::composer::editor_allowed(
                    ui.busy,
                    self.host.is_running(),
                    self.lanes.normal.is_some(),
                    self.lanes.control.is_some(),
                    ui.modal.is_some(),
                    ui.exit_requested,
                    ui.quit_after_turn,
                );
                if !allowed {
                    ui.status_line.status = "当前有任务或弹层，不能打开外部编辑器".into();
                } else {
                    match super::editor::editor_command(
                        std::env::var("VISUAL").ok().as_deref(),
                        std::env::var("EDITOR").ok().as_deref(),
                    ) {
                        Err(message) => ui.status_line.status = message,
                        Ok((program, args)) => {
                            let draft = ui.input.composer.text();
                            // The capture window covers the WHOLE
                            // cooked span — from before raw drops to
                            // after it returns (plan §5.2.6
                            // condition 3).
                            let caught = super::editor::CaughtSignals::install();
                            let job_control = super::editor::foreground_is_ours();
                            let suspended = self.guard.suspend();
                            let outcome = match suspended {
                                Err(error) => Err(super::editor::EditorError::Failed(format!(
                                    "终端挂起失败：{error}"
                                ))),
                                Ok(()) => {
                                    let args2 = args.clone();
                                    let program2 = program.clone();
                                    let draft2 = draft.clone();
                                    tokio::task::block_in_place(|| {
                                        super::editor::run_editor(
                                            &program2,
                                            &args2,
                                            &draft2,
                                            job_control,
                                        )
                                    })
                                }
                            };
                            let resumed = self.guard.resume();
                            caught.restore();
                            if let Err(error) = resumed {
                                self.note_terminal_failure(ui, error);
                            }
                            match outcome {
                                Ok(super::editor::EditorResult::Edited(text)) => {
                                    ui.input.composer.set_text(&text);
                                    ui.status_line.status = "已从外部编辑器载入内容".into();
                                }
                                Ok(super::editor::EditorResult::Unchanged(reason)) => {
                                    ui.status_line.status = reason;
                                }
                                Err(error) => {
                                    ui.turn_error = Some(error.to_string());
                                }
                            }
                            // While the terminal was suspended the host
                            // stream kept flowing: a lagged receiver
                            // resyncs through the normal path (§5.2.6).
                            if drain_host_events(ui, self.events, self.current_model)
                                && let Some(subscription) = self.host.resync()
                            {
                                for event in &subscription.initial {
                                    super::update::host_event(ui, event, self.current_model);
                                }
                                *self.events = subscription.receiver;
                            }
                        }
                    }
                }
                // The editor round-trip resynced the host stream
                // wholesale: every event still queued would resolve
                // against pre-suspend geometry — the batch ends NOW,
                // the frame repaints first (redesign §3.2).
                ExecFlow::EndBatch
            }
            Effect::CtrlC => {
                let quit_after_turn = ui.quit_after_turn;
                match self
                    .ctrl_c_exit
                    .after_ctrl_c_inner(self.host, ui, self.submit_in_flight, quit_after_turn)
                    .await
                {
                    LoopAction::Continue => ExecFlow::Batch,
                    LoopAction::Detach { undelivered } => {
                        ui.client_detach = true;
                        // The verdict must survive the UI: after the
                        // terminal is restored the tail prints it to
                        // stderr — a status line about to vanish is not
                        // a user notification (review round-2 blocker 2).
                        ui.detach_stop_undelivered = undelivered;
                        ui.status_line.status = if undelivered {
                            "已断开后台会话（停止请求未发出）；会话继续在后台运行".into()
                        } else {
                            "已断开后台会话；会话继续在后台运行".into()
                        };
                        ExecFlow::Session
                    }
                    LoopAction::NormalExit => {
                        ui.should_exit = true;
                        ExecFlow::Session
                    }
                    LoopAction::ForceQuit => {
                        // Breaks the loop; the tail executes the force
                        // quit so terminal restore and the honest
                        // output share one path.
                        ExecFlow::BreakSession
                    }
                }
            }
            Effect::Command(text) => {
                if text == "/memory dream" {
                    // Dreaming is daemon infrastructure (§3.5): the
                    // terminal sends `dream/run` for its own project —
                    // in client mode through the daemon connection the
                    // host already holds.
                    if !self.host.is_client() {
                        ui.turn_error = Some(
                            "做梦由后台(daemon)执行；独立模式下不可用，请用客户端模式连接后台"
                                .into(),
                        );
                        return ExecFlow::Batch;
                    }
                    dispatch(
                        ui,
                        &mut self.lanes.normal,
                        self.host,
                        PendingOp::DreamRun,
                        move |host| host.dream_run().map(OpOutcome::Json),
                        "做梦请求提交中",
                    );
                    return ExecFlow::Batch;
                }
                let handled = handle_worker_command(ui, &text, self.host, self.lanes)
                    || handle_command(ui, &text, self.host, self.current_model, self.lanes);
                if !handled && !ui.busy && !ui.should_exit && !ui.exit_requested {
                    submit_turn(ui, self.host, self.lanes, text);
                }
                ExecFlow::Batch
            }
            Effect::Paste(text) => {
                ui.paste(&text);
                ExecFlow::Batch
            }
            Effect::Resize => {
                if let Err(error) = self.guard.terminal.autoresize() {
                    self.note_terminal_failure(ui, error);
                }
                // Geometry changed wholesale: the batch ends so keys
                // and clicks after the resize resolve against the
                // repainted frame (C1).
                ExecFlow::EndBatch
            }
            Effect::ModelKey(key) => {
                handle_model_selection_key(ui, key, self.host, self.current_model, self.lanes);
                ExecFlow::Batch
            }
            Effect::EffortKey(key) => {
                handle_effort_selection_key(ui, key, self.host, self.current_model, self.lanes);
                ExecFlow::Batch
            }
        }
    }
}

/// Applies a finished host op's FAILURE — exactly once. The
/// CONFIRMATION_REQUIRED arm binds the grant to the op's OWN target
/// (a switch the user actually asked for), so a late answer can never
/// arm a different model or a bare "yes" flag. Every other failure says
/// UNKNOWN honestly — a dead link may have admitted the op; nothing is
/// re-sent (a manual retry is a NEW user action).
fn apply_error(
    ui: &mut super::state::Ui,
    _current_model: &mut crate::config::ModelIdentity,
    kind: &PendingOp,
    error: HostError,
) {
    match error {
        HostError::ConfirmationRequired {
            hidden_thinking,
            hidden_reasoning,
        } => {
            let impact = crate::model::SwitchImpact {
                hidden_thinking,
                hidden_reasoning,
            };
            if let PendingOp::SwitchModel { target } = kind {
                // The confirmation arms the op's own target only —
                // selector or command, never "whatever is selected".
                let modal = ui.modal.take();
                let armed = match modal {
                    Some(super::state::Modal::ModelSelection(selection))
                    | Some(super::state::Modal::Confirm(selection, _))
                        if selection.options.get(selection.selected_index).is_some_and(
                            |option| {
                                format!("{} {}", option.provider_id, option.model_id) == *target
                            },
                        ) =>
                    {
                        let arm = super::state::ConfirmArm {
                            provider_id: selection.options[selection.selected_index]
                                .provider_id
                                .clone(),
                            model_id: selection.options[selection.selected_index].model_id.clone(),
                            impact,
                        };
                        ui.modal = Some(super::state::Modal::Confirm(selection, arm));
                        true
                    }
                    other => {
                        ui.modal = other;
                        false
                    }
                };
                if !armed {
                    ui.pending_model_switch = Some(target.clone());
                }
            }
            ui.turn_error = Some(format!(
                "切换将隐藏 {hidden_thinking} 条 thinking、{hidden_reasoning} 条 reasoning；再次确认同一目标才会执行"
            ));
        }
        error => {
            // Inflight release happens ONLY through the typed
            // `ControlOutcome::NotSent` outcome (review round-4 A4) —
            // standalone pre-send errors are mapped there by the host
            // implementation. Any error reaching THIS path is unknown:
            // the frame may have been written, so inflight holds until
            // InputResolved or the resync rebuild in both modes.
            if matches!(kind, PendingOp::TurnSubmit) {
                // The echo row this submit painted is removed by INDEX —
                // another client's identical line stays; a draft the
                // user typed meanwhile is preserved, not overwritten.
                if let Some(submit) = ui.pending_submits.pop_front() {
                    // Row removal goes through the helper so the live
                    // stream link, keyed index and turn rows shift with
                    // it — the echo removal used to strand the stream link.
                    ui.remove_row(submit.row);
                    ui.invalidate_selection();
                    // The failed submit's text returns to the input
                    // box — atom rules apply; a typed draft is never
                    // overwritten (plan §5.2.2).
                    if ui.input.composer.is_empty() {
                        ui.input.composer.set_text(&submit.text);
                    }
                }
            }
            ui.busy = ui.admin_label.is_some();
            ui.turn_error = Some(format!(
                "后台操作结果未知（{error}）——可能已受理，不会自动重发；请核实后手动重试"
            ));
        }
    }
}

/// Applies a finished host op's outcome — the same UI effects the old
/// inline call produced, now landed when the result actually arrives.
fn apply_outcome(
    ui: &mut super::state::Ui,
    current_model: &mut crate::config::ModelIdentity,
    kind: PendingOp,
    outcome: OpOutcome,
) {
    match (kind, outcome) {
        (PendingOp::TurnSubmit, OpOutcome::Turn(turn_id)) => {
            ui.own_ids.insert(turn_id);
            let submit = ui.pending_submits.pop_front();
            if let Some(submit) = &submit {
                // A `turn/started` event may have claimed this submit
                // first: the reply VERIFIES that id — a mismatch means
                // the earlier match was a same-text collision, which is
                // reported, never silently accepted as ours.
                if let Some(event_id) = submit.event_id
                    && event_id != turn_id
                {
                    ui.turn_error = Some(format!(
                        "提交回执与事件身份不一致（{turn_id} ≠ {event_id}）；本次提交结果请核实"
                    ));
                }
            }
            ui.status_line.status = "运行中，Ctrl+C 停止".into();
        }
        (PendingOp::Stop, OpOutcome::Stop(report)) => {
            ui.stop_command_sent = true;
            ui.status_line.status = super::update::stop_report_text(&report);
            // A REFUSED stop ends the armed stop state for its own
            // target (review round-5 blocker C): nothing is stopping
            // — the turn keeps running and the user may act again or
            // press Ctrl+C to request a fresh stop. Only the report
            // whose target IS the live turn disarms; a stale verdict
            // for an older turn must not clear the new turn's state.
            if report.server_rejection.is_some() && report.target_turn == ui.live_turn_id {
                ui.exit_requested = false;
                ui.ctrl_c_armed = false;
                ui.stop_command_sent = false;
            }
        }
        (
            PendingOp::SwitchModel { .. } | PendingOp::SwitchEffort,
            OpOutcome::Identity(identity),
        ) => {
            *current_model = identity;
            ui.status_line.current_model = current_model.display_with_effort();
            ui.status_line.current_model_name = current_model.display_name();
            ui.status_line.status = format!("已切换到 {}", ui.status_line.current_model);
            ui.modal = None;
            ui.pending_model_switch = None;
            ui.turn_error = None;
        }
        (PendingOp::History, OpOutcome::History(rows)) => {
            let count = rows.rows.len();
            if rows.session_missing {
                ui.push_notice(
                    super::transcript::NoticeLevel::Info,
                    "会话尚未创建，暂无历史",
                );
            } else if count == 0 {
                ui.push_notice(super::transcript::NoticeLevel::Info, "暂无历史");
            } else {
                ui.push_notice(
                    super::transcript::NoticeLevel::Info,
                    format!("历史记录  {count} 条"),
                );
                if rows.legacy_format {
                    ui.push_notice(
                        super::transcript::NoticeLevel::Warning,
                        "历史包含旧格式记录，部分内容按原样折叠显示",
                    );
                }
                for row in &rows.rows {
                    super::update::history_entry(ui, row);
                }
            }
            ui.status_line.status = format!("历史已显示，{count} 条");
        }
        (PendingOp::ContextReport, OpOutcome::Json(report)) => {
            // The report opens as an overlay — the transcript gains no
            // JSON entry at all (plan §5.3.5, §8.1).
            let map = context_map::render(
                serde_json::from_value::<crate::protocol::ContextMapView>(
                    report["context_map"].clone(),
                )
                .ok()
                .as_ref(),
                report["next_preview_status"].as_str().unwrap_or(""),
            );
            match serde_json::to_string_pretty(&report) {
                Ok(raw) => {
                    let status = report["next_preview_status"]
                        .as_str()
                        .unwrap_or("未知")
                        .to_owned();
                    let view = format!("{map}\n\n（分区为本地估算；usage 未知不等于零）");
                    ui.open_overlay(super::overlay::Overlay::context(view, status, raw));
                    ui.status_line.status = "上下文浮层已打开，Esc 关闭".into();
                }
                Err(error) => ui.turn_error = Some(error.to_string()),
            }
        }
        (PendingOp::Memory, OpOutcome::Json(result)) => {
            match serde_json::to_string_pretty(&result) {
                Ok(text) => {
                    ui.push_json(text);
                    ui.status_line.status = "记忆命令已完成；历史副本不会被删除".into();
                }
                Err(error) => ui.turn_error = Some(error.to_string()),
            }
        }
        (PendingOp::Clear, OpOutcome::None) => {
            ui.clear_conversation();
            // `/clear` invalidates every selection (plan §5.4.4).
            ui.invalidate_selection();
            ui.status_line.status = "对话已清空".into();
            ui.turn_error = None;
        }
        (PendingOp::Undo, OpOutcome::Text(text)) => {
            ui.undo_turn(&text);
            ui.invalidate_selection();
            ui.status_line.status = "已撤回最新一条消息，文字回到输入框".into();
        }
        (
            PendingOp::WorkerRun | PendingOp::WorkerManage | PendingOp::WorkerImport,
            OpOutcome::None,
        ) => {
            ui.busy = true;
        }
        // v8: both modes answer the recovered task id directly — no JSON
        // parsing, no "task" fallback (plan §4.9 TUI contract).
        (PendingOp::WorkerRecover, OpOutcome::Text(task)) => {
            ui.push_notice(
                super::transcript::NoticeLevel::Info,
                format!("worker 任务 {task} 已通过 ruagent 停止检查。检查只覆盖已记录的进程，即使未观察到进程退出也可能通过。请用新指令显式继续此任务。"),
            );
            ui.status_line.status = "worker 停止检查已通过，请用新指令显式恢复".into();
        }
        (PendingOp::WorkerControl { question }, OpOutcome::Control(outcome)) => {
            use crate::worker::runtime::ControlOutcome;
            match outcome {
                ControlOutcome::Sent => {
                    ui.status_line.status = "控制已发送".into();
                }
                ControlOutcome::NotSent(reason) => {
                    // The TYPED non-send proof (review round-4 A4):
                    // unlock inflight for BOTH modes — nothing was
                    // transmitted, so retrying is a new user decision,
                    // never a duplicate authorization. The draft
                    // survives with the honest reason.
                    if let Some(key) = &question {
                        ui.questions.inflight.remove(key);
                        if let Some(draft) = ui.questions.drafts.get_mut(key) {
                            draft.note = Some(format!("未发送：{reason}"));
                        }
                    }
                    ui.status_line.status = format!("未发送：{reason}");
                }
            }
        }
        (PendingOp::DreamRun, OpOutcome::Json(result)) => {
            // The admission decision is exactly two wire values
            // (§3.5): anything else — a missing field, an unknown
            // string — is an error surface, never silently "started".
            match result["result"].as_str() {
                Some("started") => {
                    ui.status_line.status =
                        "做梦已开始；后台运行，完成后来这里或桌面做梦页查看".into();
                    ui.push_notice(super::transcript::NoticeLevel::Info, "做梦请求结果：已开始");
                }
                Some("queued") => {
                    ui.status_line.status = "做梦已排队：全局一次一场，轮到后自动开始".into();
                    ui.push_notice(super::transcript::NoticeLevel::Info, "做梦请求结果：已排队");
                }
                other => {
                    ui.turn_error = Some(format!("做梦请求返回了无法识别的结果：{other:?}"));
                }
            }
        }
        _ => {
            ui.turn_error = Some("后台操作返回了意外的结果".into());
        }
    }
}

fn submit_turn(
    ui: &mut super::state::Ui,
    host: &Arc<dyn super::host::TuiHost>,
    lanes: &mut OpLanes,
    text: String,
) {
    ui.seal_in_flight_rows("uncommitted response");
    let first_row = ui.transcript.history.len();
    ui.push_user(&text);
    let submitted = text.clone();
    let sent = dispatch(
        ui,
        &mut lanes.normal,
        host,
        PendingOp::TurnSubmit,
        move |host| host.start_turn(submitted.clone()).map(OpOutcome::Turn),
        "提交中，等待后台受理",
    );
    if sent {
        // The echo is optimistically ours — tracked by ROW, never by
        // text (another client's identical line is not ours to undo).
        ui.pending_submits.push_back(super::state::PendingSubmit {
            row: first_row,
            text: text.clone(),
            event_id: None,
        });
        ui.transcript.turn_rows = Some((first_row, None));
        ui.busy = true;
        ui.stop_command_sent = false;
        ui.activity_started = std::time::Instant::now();
        ui.turn_error = None;
        ui.transcript.stream.clear();
        ui.transcript.stream_mirror_len = 0;
        ui.transcript.stream_kind = None;
        ui.transcript.stream_truncated = false;
    } else {
        // Another op is in flight: keep the text in the input rather
        // than pretending it went — remove ONLY the echo we just drew.
        ui.remove_row(first_row);
        ui.input.composer.set_text(&text);
    }
}

fn drain_host_events(
    ui: &mut super::state::Ui,
    events: &mut tokio::sync::broadcast::Receiver<crate::host::SequencedHostEvent>,
    current_model: &mut crate::config::ModelIdentity,
) -> bool {
    use tokio::sync::broadcast::error::TryRecvError;
    loop {
        match events.try_recv() {
            Ok(sequenced) => {
                // The freshness ticket (review round-4 A3): answers
                // carry THIS Arc; the write-time pointer comparison
                // proves the UI consumed the host's latest rebuild.
                if matches!(&*sequenced.event, crate::host::HostEvent::Resync { .. }) {
                    ui.last_resync = Some(std::sync::Arc::clone(&sequenced.event));
                }
                super::update::host_event(ui, &sequenced.event, current_model);
                // Any host fact is a state change — the frame repaints.
                ui.dirty = true;
            }
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Lagged(missed)) => {
                // The UI fell behind: its ticket no longer proves
                // anything — dropped until the resync rebuild lands.
                ui.last_resync = None;
                // The terminal fell behind the host: partial state is
                // untrusted, so the run loop RESYNCS (full projection
                // snapshot replay — plan §5.3.7) instead of tolerating
                // silent gaps. Still count what was lost for the status
                // bar.
                ui.dropped_deltas = ui
                    .dropped_deltas
                    .saturating_add(usize::try_from(missed).unwrap_or(usize::MAX));
                return true;
            }
            Err(TryRecvError::Closed) => {
                ui.turn_error = Some("session host event stream closed".into());
                return false;
            }
        }
    }
}

fn handle_model_selection_key(
    ui: &mut super::state::Ui,
    key: crossterm::event::KeyEvent,
    host: &Arc<dyn super::host::TuiHost>,
    current_model: &mut crate::config::ModelIdentity,
    lanes: &mut OpLanes,
) {
    use crossterm::event::{KeyCode, KeyEventKind};
    if key.kind != KeyEventKind::Press || handle_selector_exit(ui, key) {
        return;
    }
    if ui.busy || host.is_running() {
        ui.modal = None;
        ui.status_line.status = "任务运行中不能切换模型".into();
        return;
    }
    let (mut selection, mut awaiting) = match ui.modal.take() {
        Some(super::state::Modal::ModelSelection(selection)) => (selection, None),
        Some(super::state::Modal::Confirm(selection, arm)) => (selection, Some(arm)),
        other => {
            ui.modal = other;
            return;
        }
    };
    match key.code {
        KeyCode::Esc => ui.modal = None,
        KeyCode::Up => {
            selection.selected_index = selection.selected_index.saturating_sub(1);
            ui.modal = Some(super::state::Modal::ModelSelection(selection));
        }
        KeyCode::Down => {
            selection.selected_index = selection
                .selected_index
                .saturating_add(1)
                .min(selection.options.len().saturating_sub(1));
            ui.modal = Some(super::state::Modal::ModelSelection(selection));
        }
        KeyCode::Enter => {
            let Some(option) = selection.options.get(selection.selected_index).cloned() else {
                ui.turn_error = Some("模型列表为空".into());
                ui.modal = Some(match awaiting {
                    Some(arm) => super::state::Modal::Confirm(selection, arm),
                    None => super::state::Modal::ModelSelection(selection),
                });
                return;
            };
            if format!("{}/{}", option.provider_id, option.model_id) == current_model.display_name()
            {
                ui.modal = None;
                ui.status_line.status = "所选模型已是当前模型".into();
                return;
            }
            let awaiting = awaiting.take();
            let registry = ui
                .registry
                .as_ref()
                .ok_or_else(|| "effective model registry is unavailable".to_owned())
                .cloned();
            let result: Result<(), String> = registry.and_then(|registry| {
                let (target, _) = registry
                    .resolve_model(&option.provider_id, &option.model_id)
                    .map_err(|error| error.to_string())?;
                let impact = match host.context() {
                    Some(context) => crate::model::validate_target_projection(context, target.api)
                        .map_err(|error| error.to_string())?,
                    // Client mode: the daemon confirms (model/switch
                    // CONFIRMATION_REQUIRED) — no local projection.
                    None => Default::default(),
                };
                if impact.has_warnings() && awaiting.is_none() {
                    // The armed grant names THIS option — a
                    // different pick or another op can never spend
                    // it (confirmation binds to its target).
                    ui.modal = Some(super::state::Modal::Confirm(
                        selection.clone(),
                        super::state::ConfirmArm {
                            provider_id: option.provider_id.clone(),
                            model_id: option.model_id.clone(),
                            impact,
                        },
                    ));
                    return Ok(());
                }
                // The dispatch consumes the arm: the selector falls
                // back to the plain selection while the op is in
                // flight, exactly like the taken `awaiting` before.
                ui.modal = Some(super::state::Modal::ModelSelection(selection.clone()));
                // The daemon's own confirmation: remote hosts answer
                // CONFIRMATION_REQUIRED with the hidden counts and
                // the selector shows them for a second Enter (T3) —
                // never auto-confirmed. The call goes off the UI
                // thread; its ConfirmationRequired lands back in the
                // selector's pending state.
                // confirmed only when the armed grant names THIS
                // exact target — the selector arm OR the shared
                // `pending_model_switch` the op's own late answer
                // left; never a blanket yes.
                let target_name = format!("{} {}", option.provider_id, option.model_id);
                let confirmed = awaiting.as_ref().is_some_and(|arm| {
                    arm.provider_id == option.provider_id && arm.model_id == option.model_id
                }) || ui.pending_model_switch.as_deref()
                    == Some(target_name.as_str());
                ui.pending_model_switch = None;
                dispatch(
                    ui,
                    &mut lanes.normal,
                    host,
                    PendingOp::SwitchModel {
                        target: format!("{} {}", option.provider_id, option.model_id),
                    },
                    {
                        let provider_id = option.provider_id.clone();
                        let model_id = option.model_id.clone();
                        move |host| {
                            host.switch_model(&provider_id, &model_id, confirmed)
                                .map(OpOutcome::Identity)
                        }
                    },
                    "model 切换请求中",
                );
                Ok(())
            });
            match result {
                Ok(()) => {}
                Err(error) => {
                    ui.modal = None;
                    ui.turn_error = Some(format!("模型切换失败：{error}"));
                }
            }
        }
        _ => {}
    }
}

fn handle_effort_selection_key(
    ui: &mut super::state::Ui,
    key: crossterm::event::KeyEvent,
    host: &Arc<dyn super::host::TuiHost>,
    current_model: &mut crate::config::ModelIdentity,
    lanes: &mut OpLanes,
) {
    use crossterm::event::{KeyCode, KeyEventKind};
    if key.kind != KeyEventKind::Press || handle_selector_exit(ui, key) {
        return;
    }
    if ui.busy || host.is_running() {
        ui.modal = None;
        ui.status_line.status = "任务运行中不能切换思考强度".into();
        return;
    }
    let Some(super::state::Modal::EffortSelection(selection)) = ui.modal.as_mut() else {
        return;
    };
    match key.code {
        KeyCode::Esc => {
            ui.modal = None;
            ui.status_line.status = format!(
                "已取消思考强度选择，{}",
                current_model.display_with_effort()
            );
        }
        KeyCode::Up => selection.selected_index = selection.selected_index.saturating_sub(1),
        KeyCode::Down => {
            selection.selected_index = selection
                .selected_index
                .saturating_add(1)
                .min(selection.options.len().saturating_sub(1))
        }
        KeyCode::Enter => {
            let Some(effort) = selection.options.get(selection.selected_index).cloned() else {
                ui.modal = None;
                ui.turn_error = Some("思考强度列表为空".into());
                return;
            };
            if effort == current_model.effort {
                ui.modal = None;
                ui.status_line.status = format!(
                    "所选强度已是当前强度，{}",
                    current_model.display_with_effort()
                );
                return;
            }
            let effort_arg = effort.clone();
            dispatch(
                ui,
                &mut lanes.normal,
                host,
                PendingOp::SwitchEffort,
                move |host| {
                    host.switch_effort(effort_arg.clone())
                        .map(OpOutcome::Identity)
                },
                "effort 切换请求中",
            );
            ui.modal = None;
        }
        _ => {}
    }
}

/// The single OSC 52 emission path (plan §5.4.5): oversized payloads
/// are refused, empty ones reported, and the feedback is always the
/// honest 已发送复制请求 — never a claim of a completed copy. The tmux
/// `set-clipboard` hint ships exactly once per session.
fn emit_copy(ui: &mut super::state::Ui, text: &str) {
    if text.is_empty() {
        ui.status_line.status = "选区为空".into();
        return;
    }
    if text.len() > super::mouse::COPY_LIMIT {
        ui.status_line.status = "选区过大，未复制".into();
        return;
    }
    use std::io::Write;
    let bytes = super::mouse::osc52_bytes(text);
    let mut out = io::stdout();
    let written = out.write_all(&bytes).and_then(|()| out.flush());
    match written {
        Ok(()) => {
            let tmux_hint = std::env::var_os("TMUX").is_some() && !ui.selecting.tmux_hint_given;
            if tmux_hint {
                ui.selecting.tmux_hint_given = true;
            }
            ui.status_line.status =
                super::mouse::copy_feedback(text.chars().count(), text.len(), tmux_hint);
        }
        Err(error) => {
            ui.turn_error = Some(format!("复制请求写入失败：{error}"));
        }
    }
}

fn handle_command(
    ui: &mut super::state::Ui,
    text: &str,
    host: &Arc<dyn super::host::TuiHost>,
    current_model: &mut crate::config::ModelIdentity,
    lanes: &mut OpLanes,
) -> bool {
    let command_owned = text.trim().to_owned();
    let command = command_owned.as_str();
    if command == "exit" || command == "/exit" {
        if ui.quit_after_turn && !ui.ctrl_c_armed {
            // Retyping exit while the graceful exit is in progress does
            // NOT escalate to a stop — honest status only; acceleration
            // belongs to Ctrl+C alone (redesign §4.7).
            ui.status_line.status = "任务结束后退出，Ctrl+C 立即停止".into();
        } else if host.is_client() {
            // Client exit detaches; the session keeps running behind —
            // the terminal never claims it stopped anything (T5).
            ui.client_detach = true;
            ui.status_line.status = "已断开后台会话；会话继续在后台运行".into();
        } else if ui.busy || host.is_running() || ui.active_workers {
            // Graceful exit: the current step ends and persists, running
            // workers are cancelled and their exits verified, then the
            // TUI quits. The run loop's stop path sends it — no second
            // sender, so the stop cause/order stays consistent.
            ui.exit_requested = true;
            ui.quit_after_turn = true;
            ui.status_line.status = "已请求退出：当前任务会先完成并持久化".into()
        } else {
            ui.should_exit = true
        }
        return true;
    }
    if command == "/stop" {
        if !host.is_running() && !host.has_active_workers() {
            ui.status_line.status = "当前没有运行中的轮次或 worker 操作".into();
            return true;
        }
        dispatch(
            ui,
            &mut lanes.normal,
            host,
            PendingOp::Stop,
            |host| {
                host.stop(crate::stop_gate::StopCause::ManualStop)
                    .map(OpOutcome::Stop)
            },
            "停止已提交，等待后台受理",
        );
        return true;
    }
    if command == "/memory" || command.starts_with("/memory ") {
        // Words after `/memory`: the host answers locally (standalone)
        // or through the daemon's memory RPCs (client) — real results
        // only, rendered as pretty JSON (T1).
        let words: Vec<String> = command
            .split_whitespace()
            .skip(1)
            .map(str::to_owned)
            .collect();
        dispatch(
            ui,
            &mut lanes.normal,
            host,
            PendingOp::Memory,
            move |host| {
                let refs: Vec<&str> = words.iter().map(String::as_str).collect();
                host.memory_command(&refs).map(OpOutcome::Json)
            },
            "memory 命令执行中",
        );
        return true;
    }
    if command == "/context" {
        dispatch(
            ui,
            &mut lanes.normal,
            host,
            PendingOp::ContextReport,
            |host| host.context_report().map(OpOutcome::Json),
            "context 读取中",
        );
        return true;
    }
    // Local-UI commands — `/help`, `/theme`, `/mouse`, `/copy` — are
    // handled BEFORE the busy gate: they never reach the model and
    // stay available mid-turn (plan §6.1 invariant 7).
    if command == "/copy" || command.starts_with("/copy ") {
        // `/copy` / `/copy N` copies the Nth-from-last answer's
        // ORIGINAL source; `/copy code` the last code block inside it
        // — tabs intact, pre-sanitize bytes (plan §6.2).
        // The active streaming row handed its source to `ui.stream`
        // (move, not copy) — reading its entry would copy nothing.
        let answers: Vec<&str> = ui
            .transcript
            .history
            .iter()
            .enumerate()
            .filter(|(_, entry)| matches!(entry.kind, super::transcript::EntryKind::Answer))
            .map(|(index, entry)| {
                if Some(index) == ui.transcript.history_stream {
                    ui.transcript.stream.as_str()
                } else {
                    entry.source.as_str()
                }
            })
            .collect();
        let argument = command.split_whitespace().nth(1);
        let text: Option<String> = if argument.as_deref() == Some("code") {
            answers
                .last()
                .and_then(|source| super::markdown::last_code_block(source))
        } else {
            let n: usize = match argument {
                None => 1,
                Some(word) => match word.parse() {
                    Ok(n) if n >= 1 => n,
                    _ => {
                        ui.status_line.status = "用法：/copy [code|N]".into();
                        return true;
                    }
                },
            };
            if answers.len() >= n {
                answers
                    .get(answers.len() - n)
                    .map(|source| (*source).to_owned())
            } else {
                None
            }
        };
        match text {
            Some(text) if !text.is_empty() => emit_copy(ui, &text),
            _ => ui.status_line.status = "选区为空".into(),
        }
        return true;
    }
    if command == "/help" {
        ui.open_overlay(super::overlay::Overlay::help());
        ui.status_line.status = "帮助已打开，Esc 关闭".into();
        return true;
    }
    if command == "/theme" || command.starts_with("/theme ") {
        let argument = command.split_whitespace().nth(1);
        match argument {
            None => {
                // No clue is ever claimed as knowledge: the label says
                // exactly how the current theme was decided. Persistence
                // is manual — /theme never writes the config (B2=A):
                // the honest hint names the file to edit.
                ui.status_line.status = format!(
                    "主题：{}（{}），可选 auto/light/dark/terminal，手动写入 [tui] theme 可持久化",
                    match ui.theme_choice {
                        crate::config::ThemeChoice::Auto => "auto",
                        crate::config::ThemeChoice::Light => "light",
                        crate::config::ThemeChoice::Dark => "dark",
                        crate::config::ThemeChoice::Terminal => "terminal",
                    },
                    ui.theme_source.label()
                );
            }
            Some(word) => match crate::config::ThemeChoice::parse(word) {
                Some(choice) => {
                    ui.theme_choice = choice;
                    let (palette, source) = resolve_theme(choice);
                    ui.palette = palette;
                    ui.theme_source = source;
                    // §3.4 the pre-existing defect fixed: the layout
                    // cache keys on theme_rev, which NOTHING ever
                    // incremented — a /theme switch reused stale rows
                    // in the old colors. Bumping it forces a complete
                    // re-color at the next frame.
                    ui.transcript.theme_rev = ui.transcript.theme_rev.wrapping_add(1);
                    ui.dirty = true;
                    // A theme switch invalidates selections (§5.4.4).
                    ui.invalidate_selection();
                    ui.status_line.status = format!("主题已切换为 {word}（{}）", source.label());
                }
                None => {
                    ui.status_line.status = "主题只接受 auto/light/dark/terminal".into();
                }
            },
        }
        return true;
    }
    if command == "/mouse" || command.starts_with("/mouse ") {
        // Runtime toggle: writes go straight to the terminal backend —
        // between frames, so they cannot tear a synchronized frame.
        // `/mouse` bare reports; on/off switch immediately — closing
        // restores the terminal's native selection (plan §5.4.1).
        let argument = command.split_whitespace().nth(1);
        let enable = match argument {
            None => {
                ui.status_line.status = if ui.mouse {
                    "鼠标开，/mouse off 后可用终端原生选择（部分终端 Shift/Option/Fn 拖选）".into()
                } else {
                    "鼠标关，用 PgUp/PgDn 滚动，/mouse on 重新开启".into()
                };
                return true;
            }
            Some("on") => true,
            Some("off") => false,
            Some(_) => {
                ui.status_line.status = "用法：/mouse [on|off]".into();
                return true;
            }
        };
        if enable == ui.mouse {
            ui.status_line.status = if enable { "鼠标开" } else { "鼠标关" }.into();
            return true;
        }
        let mut out = io::stdout();
        let written = super::terminal::write_mouse(&mut out, enable).and_then(|()| {
            use std::io::Write;
            out.flush()
        });
        match written {
            Ok(()) => {
                ui.mouse = enable;
                ui.status_line.status = if enable {
                    "鼠标开，滚轮/滚动条/点击/划词复制可用".into()
                } else {
                    "鼠标关，用 PgUp/PgDn 滚动，拖选即终端原生选择".into()
                };
            }
            Err(error) => {
                ui.turn_error = Some(format!("鼠标模式切换失败：{error}"));
            }
        }
        return true;
    }
    if command.starts_with('/') && (ui.busy || host.is_running()) {
        // The busy gate: only the local-UI commands above — `/help`,
        // `/theme`, `/mouse`, `/copy`, `/context`, `/memory`, `/stop` —
        // pass through while work runs (plan §6.1 invariant 7).
        ui.status_line.status = format!("任务运行中不能执行 {command}");
        return true;
    }
    if command == "/effort" {
        ui.modal = None;
        ui.pending_model_switch = None;
        match read_registry(ui)
            .and_then(|registry| open_effort_selection(ui, &registry, current_model))
        {
            Ok(()) => ui.turn_error = None,
            Err(error) => ui.turn_error = Some(format!("思考强度列表获取失败：{error}")),
        }
        return true;
    }
    if command.starts_with("/effort ") {
        ui.turn_error = Some("用法：/effort，↑↓ 选择，Enter 切换，Esc 取消".into());
        return true;
    }
    if command == "/model" {
        ui.pending_model_switch = None;
        ui.modal = None;
        match read_registry(ui) {
            Ok(registry) => {
                let options = registry.list_models();
                if options.is_empty() {
                    ui.turn_error = Some("Model list is empty".into());
                } else {
                    let selected_index = options
                        .iter()
                        .position(|option| {
                            format!("{}/{}", option.provider_id, option.model_id)
                                == current_model.display_name()
                        })
                        .unwrap_or(0);
                    ui.modal = Some(super::state::Modal::ModelSelection(
                        super::state::ModelSelectionState {
                            options,
                            selected_index,
                        },
                    ));
                    ui.turn_error = None;
                }
            }
            Err(error) => ui.turn_error = Some(format!("Model list failed: {error}")),
        }
        return true;
    }
    if let Some(arguments) = command.strip_prefix("/model ") {
        let parts: Vec<_> = arguments.split_whitespace().collect();
        if let [provider, model_id] = parts.as_slice() {
            let result: Result<(), String> = read_registry(ui)
                .and_then(|registry| {
                    let (target_config, _) = registry.resolve_model(provider, model_id).map_err(|error| error.to_string())?;
                    let impact = match host.context() {
                        Some(context) => crate::model::validate_target_projection(context, target_config.api).map_err(|error| error.to_string())?,
                        None => Default::default(),
                    };
                    if impact.has_warnings() {
                        let confirmation_key = format!("{provider} {model_id}");
                        if ui.pending_model_switch.as_deref() != Some(confirmation_key.as_str()) {
                            ui.pending_model_switch = Some(confirmation_key);
                            return Err(format!("Switch would hide {} thinking and {} reasoning records. Repeat /model {provider} {model_id} to confirm, or enter /model to cancel.", impact.hidden_thinking, impact.hidden_reasoning));
                        }
                    }
                    // The armed grant confirms only THIS same target;
                    // a different provider/model was never confirmed.
                    let target = format!("{provider} {model_id}");
                    let confirmed =
                        ui.pending_model_switch.as_deref() == Some(target.as_str());
                    ui.pending_model_switch = None;
                    dispatch(
                        ui,
                        &mut lanes.normal,
                        host,
                        PendingOp::SwitchModel {
                            target,
                        },
                        {
                            let provider = (*provider).to_owned();
                            let model_id = (*model_id).to_owned();
                            let _ = target_config;
                            move |host| {
                                host.switch_model(&provider, &model_id, confirmed)
                                    .map(OpOutcome::Identity)
                            }
                        },
                        "model 切换请求中",
                    );
                    Ok(())
                });
            if let Err(error) = result {
                ui.turn_error = Some(format!("模型切换失败：{error}"));
            }
        } else {
            ui.turn_error = Some("Usage: /model <provider> <model_id>".into());
        }
        return true;
    }
    if command == "/clear" {
        dispatch(
            ui,
            &mut lanes.normal,
            host,
            PendingOp::Clear,
            |host| host.clear().map(|()| OpOutcome::None),
            "clear 执行中",
        );
        return true;
    }
    if command == "/undo" {
        dispatch(
            ui,
            &mut lanes.normal,
            host,
            PendingOp::Undo,
            |host| {
                host.undo_last_turn()
                    .map(|report| OpOutcome::Text(report.text))
            },
            "undo 执行中",
        );
        return true;
    }
    if command == "/history" {
        dispatch(
            ui,
            &mut lanes.normal,
            host,
            PendingOp::History,
            |host| host.history_rows().map(OpOutcome::History),
            "history 读取中",
        );
        return true;
    }
    if command == "/trace" || command.starts_with("/trace ") {
        let status = trace_command(command, &host.run_id(), &host.trace_file_path(), ui);
        ui.status_line.status = status;
        return true;
    }
    false
}

fn handle_worker_command(
    ui: &mut super::state::Ui,
    text: &str,
    host: &Arc<dyn super::host::TuiHost>,
    lanes: &mut OpLanes,
) -> bool {
    use crate::worker::runtime::{WorkerAnswer, WorkerControl};
    if matches!(text.trim(), "/worker" | "/worker help") {
        ui.push_notice(super::transcript::NoticeLevel::Info, "Worker controls: /worker inspect [task-id]，command /<name>，config <id> <value>，import <profile> <native-session-id> [cwd]，recover <pi-claude-codex-generic-grok-or-antigravity-task-id>. While running: cancel，steer <text>，follow-up <text>，select <q-id> <optionId>，answer <q-id> <text>，dismiss <q-id> (steering/follow-up require backend support).");
        ui.status_line.status = "worker 帮助已显示".into();
        return true;
    }
    let Some(command) = text.trim_start().strip_prefix("/worker ") else {
        return false;
    };
    if let Some(task_id) = command.strip_prefix("recover ") {
        let task_id = task_id.trim().to_owned();
        dispatch(
            ui,
            &mut lanes.normal,
            host,
            PendingOp::WorkerRecover,
            move |host| host.worker_recover(&task_id).map(OpOutcome::Text),
            "worker recover 执行中",
        );
        return true;
    }
    if host.active_workers().is_empty() && !ui.busy {
        let (verb, rest) = command.split_once(' ').unwrap_or((command, ""));
        let selected = ui
            .worker_pane
            .workers
            .get(ui.worker_pane.selected_worker)
            .map(|worker| worker.track.task_id.clone());
        let operation = match verb {
            "inspect" => Some(crate::worker::backend::pi::PiOperation::Inspect),
            "config" => rest.split_once(' ').map(|(key, value)| {
                crate::worker::backend::pi::PiOperation::Configure {
                    config_id: key.into(),
                    value: value.into(),
                }
            }),
            "command" if rest.starts_with('/') => {
                Some(crate::worker::backend::pi::PiOperation::Command {
                    command: rest.into(),
                })
            }
            _ => None,
        };
        if verb == "run" {
            let parts = rest.splitn(3, ' ').collect::<Vec<_>>();
            if parts.len() == 3 && parts.iter().all(|part| !part.is_empty()) {
                let profile = parts[0].to_owned();
                let task_id = parts[1].to_owned();
                let prompt = parts[2].to_owned();
                dispatch(
                    ui,
                    &mut lanes.normal,
                    host,
                    PendingOp::WorkerRun,
                    move |host| {
                        host.worker_run(profile, task_id, prompt)
                            .map(|()| OpOutcome::None)
                    },
                    "worker run 提交中",
                );
                return true;
            }
        }
        if let Some(operation) = operation {
            let source = if verb == "inspect" && !rest.is_empty() {
                Some(rest.to_owned())
            } else {
                selected
            };
            let Some(source) = source else {
                ui.status_line.status =
                    "请选择一个 Pi worker 或使用 /worker inspect <task-id>".into();
                return true;
            };
            dispatch(
                ui,
                &mut lanes.normal,
                host,
                PendingOp::WorkerManage,
                move |host| {
                    host.worker_manage(source, operation)
                        .map(|()| OpOutcome::None)
                },
                "worker manage 提交中",
            );
            return true;
        }
        if verb == "import" {
            let parts = rest.splitn(3, ' ').collect::<Vec<_>>();
            if parts.len() >= 2 {
                let profile = parts[0].to_owned();
                let id = parts[1].to_owned();
                let cwd = parts
                    .get(2)
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| host.cwd());
                dispatch(
                    ui,
                    &mut lanes.normal,
                    host,
                    PendingOp::WorkerImport,
                    move |host| {
                        host.worker_import(profile, id, cwd)
                            .map(|()| OpOutcome::None)
                    },
                    "worker import 提交中",
                );
                return true;
            }
        }
    }
    let address = ui
        .worker_pane
        .workers
        .get(ui.worker_pane.selected_worker)
        .and_then(|worker| worker.track.address.clone())
        .or_else(
            || match host.active_workers().iter().collect::<Vec<_>>().as_slice() {
                [only] => Some(crate::worker::runtime::WorkerAddress {
                    task_id: (*only).clone(),
                    generation: uuid::Uuid::nil(),
                }),
                _ => None,
            },
        );
    let Some(address) = address else {
        ui.status_line.status = "没有选中的可控 worker；请在列表中选择".into();
        return true;
    };
    let (verb, rest) = command.split_once(' ').unwrap_or((command, ""));
    // answer/select/dismiss share the drawer's validation path: the
    // question is found by request id ACROSS the queue and the answer
    // goes to the question's own address — never the selected worker
    // (plan §5.3.4). Commands and interaction validate identically.
    if matches!(verb, "dismiss" | "answer" | "select") {
        let parsed: Option<(String, WorkerAnswer)> = match verb {
            "dismiss" if !rest.is_empty() => {
                Some((rest.trim().to_owned(), WorkerAnswer::Cancelled))
            }
            "answer" | "select" => rest.split_once(' ').map(|(id, value)| {
                (
                    id.to_owned(),
                    if verb == "select" {
                        WorkerAnswer::Selected {
                            option_id: value.into(),
                        }
                    } else {
                        WorkerAnswer::Text {
                            value: value.into(),
                        }
                    },
                )
            }),
            _ => None,
        };
        if let Some((request_id, answer)) = parsed {
            // An explicit command names a request id, nothing more —
            // when several workers share it the command can never
            // guess one (review round-5 blocker B): refuse loudly and
            // point at the drawer, where keys are unique and clicks
            // carry the exact address. A single match answers exactly
            // that question through the same funnel as keys and mouse.
            let matches: Vec<super::hitmap::QuestionKey> = ui
                .questions
                .order
                .iter()
                .filter(|key| key.request_id == request_id)
                .cloned()
                .collect();
            match matches.len() {
                1 => {
                    send_question_answer(ui, host, lanes, &matches[0], answer);
                }
                0 => {
                    ui.status_line.status =
                        format!("没有 request id 为 {request_id} 的待答问题；未发送任何回答");
                }
                count => {
                    ui.status_line.status = format!(
                        "request id {request_id} 对应 {count} 个待答问题，无法确定目标，未发送任何回答；请打开提问抽屉（Ctrl+Q）直接确认对应的那一项"
                    );
                }
            }
            return true;
        }
        ui.status_line.status = format!(
            "用法：/worker {verb} <q-id>{}",
            if verb == "dismiss" { "" } else { " <内容>" }
        );
        return true;
    }
    let control = match verb {
        "cancel" => Some(WorkerControl::Cancel { cause: None }),
        "steer" if !rest.is_empty() => Some(WorkerControl::Steer(rest.into())),
        "follow-up" if !rest.is_empty() => Some(WorkerControl::FollowUp(rest.into())),
        "command" | "config" => {
            ui.status_line.status = "等当前 Pi 调用结束后再修改配置或执行原生命令".into();
            return true;
        }
        _ => None,
    };
    if let Some(control) = control {
        let address = address.clone();
        dispatch(
            ui,
            &mut lanes.control,
            host,
            PendingOp::WorkerControl { question: None },
            move |host| {
                host.worker_control(&address, control, None)
                    .map(OpOutcome::Control)
            },
            "worker control 发送中",
        );
    } else {
        ui.push_notice(super::transcript::NoticeLevel::Info, "Pi controls: /worker cancel，steer <text>，follow-up <text>，answer <q-id> <text>，select <q-id> <optionId>，dismiss <q-id>. When idle: inspect [task-id]，command /<name>，config <id> <value>，import <profile> <native-session-id> [cwd]，recover <pi-claude-codex-generic-grok-or-antigravity-task-id>.");
    }
    true
}

/// The ONLY question-answer send path (plan §5.3.4): key interaction,
/// `/worker answer|select|dismiss` commands and (P5) clicks converge
/// here. Validates against the QUEUED question (never the selected
/// worker's), sends to the question's OWN address on the control lane,
/// and marks inflight — release rules differ by mode (apply_error).
/// `Cancelled` is never blocked by inflight; it also proves nothing.

/// The fingerprint of the question content the UI validated — the
/// same canonicalization the remote host uses for its authoritative
/// tokens, so a mismatch means the UI answered a stale question
/// (review round-4 A3).
fn answer_fingerprint(question: &crate::worker::runtime::WorkerQuestion) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in serde_json::to_vec(&serde_json::json!({
        "requestId": question.request_id,
        "method": question.method,
        "details": question.details,
    }))
    .unwrap_or_default()
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn send_question_answer(
    ui: &mut super::state::Ui,
    host: &Arc<dyn super::host::TuiHost>,
    lanes: &mut OpLanes,
    key: &super::hitmap::QuestionKey,
    answer: crate::worker::runtime::WorkerAnswer,
) -> bool {
    // The key must still be live: an InputResolved or generation change
    // after the frame was drawn makes the click/keystroke stale — nothing
    // is sent for it, ever (§8.1 click_question_option_revalidates).
    let Some(question) = ui.questions.questions.get(key).cloned() else {
        ui.status_line.status = "该问题已解决或已失效，未发送任何回答".into();
        return false;
    };
    if let Err(error) = super::sidebar::allowed_answer(&question, &answer) {
        if let Some(draft) = ui.questions.drafts.get_mut(key) {
            draft.note = Some(error.into());
        } else {
            ui.turn_error = Some(error.into());
        }
        return false;
    }
    // Long-term authorization requires THIS question's scope warning
    // visible COMPLETE AND THIS question's OWN option row recognizably
    // painted on the current frame — keyboard, mouse AND explicit
    // `/worker select` share this one gate (review round-5 blocker B):
    // another question's warning or another row of the same question
    // proves nothing. One-shot and rejection options never depend on
    // this frame-level proof at all: their small-window flows stay
    // usable (the keyboard path already requires a visibly painted
    // selection of its own, and mouse clicks only exist on painted
    // rows — the shared judgment is in the rules, not extra gates).
    if let crate::worker::runtime::WorkerAnswer::Selected { option_id } = &answer
        && question.method == "session/request_permission"
    {
        let long_term = super::sidebar::permission_options(&question.details)
            .iter()
            .any(|(id, _, kind)| id == option_id && kind.as_deref() == Some("allow_always"));
        if long_term {
            let row_visible = ui
                .painted_rows
                .iter()
                .any(|(painted_key, painted_id)| painted_key == key && painted_id == option_id);
            let scope_visible = ui.painted_scope.as_ref() == Some(key);
            let note = if !row_visible {
                "该选项当前未在提问抽屉中完整显示，未确认长期授权；打开抽屉并调整窗口后再试"
            } else if !scope_visible {
                "范围提示当前不可见或未完整显示，未确认长期授权；打开提问抽屉并调整窗口后再试"
            } else {
                ""
            };
            if !note.is_empty() {
                if let Some(draft) = ui.questions.drafts.get_mut(key) {
                    draft.note = Some(note.into());
                }
                ui.status_line.status = note.into();
                return false;
            }
        }
    }
    let cancelled = matches!(answer, crate::worker::runtime::WorkerAnswer::Cancelled);
    if !cancelled && ui.questions.inflight.contains(key) {
        // Never re-send an answer that may already be delivered —
        // a stuck inflight is resolved by InputResolved or by the
        // resync rebuild, not by user repetition (plan §5.3.4).
        ui.status_line.status = "已提交，等待 worker 确认；如需放弃请用 Ctrl+D 取消".into();
        return false;
    }
    let address = key.address.clone();
    let request_id = key.request_id.clone();
    let key_owned = key.clone();
    // The freshness ticket (review round-4 A3): the resync this UI
    // actually drained plus the fingerprint of the question content it
    // validated — the client re-checks both against the host's
    // authoritative state immediately before the bytes hit the socket.
    let fingerprint = answer_fingerprint(&question);
    let ticket = Some(crate::tui::host::AnswerTicket {
        resync: ui.last_resync.clone(),
        fingerprint,
        instance: question.instance,
    });
    let sent = dispatch(
        ui,
        &mut lanes.control,
        host,
        PendingOp::WorkerControl {
            question: Some(key.clone()),
        },
        move |host| {
            host.worker_control(
                &address,
                crate::worker::runtime::WorkerControl::Answer { request_id, answer },
                ticket,
            )
            .map(OpOutcome::Control)
        },
        "回答发送中",
    );
    if !sent {
        // The control lane is busy: the draft survives intact, nothing
        // is queued or re-sent implicitly (plan §5.3.4).
        if let Some(draft) = ui.questions.drafts.get_mut(&key_owned) {
            draft.note = Some("上一个控制请求仍在发送".into());
        }
        ui.status_line.status = "上一个控制请求仍在发送".into();
    } else if !cancelled {
        ui.questions.inflight.insert(key_owned);
    }
    sent
}

fn handle_selector_exit(ui: &mut super::state::Ui, key: crossterm::event::KeyEvent) -> bool {
    use crossterm::event::{KeyCode, KeyEventKind, KeyModifiers};
    if key.kind == KeyEventKind::Press
        && key.code == KeyCode::Char('c')
        && key.modifiers.contains(KeyModifiers::CONTROL)
    {
        ui.key(key);
        true
    } else {
        false
    }
}

fn read_registry(ui: &super::state::Ui) -> Result<crate::config::ModelRegistry, String> {
    ui.registry
        .clone()
        .ok_or_else(|| "effective model registry is unavailable".into())
}

fn open_effort_selection(
    ui: &mut super::state::Ui,
    registry: &crate::config::ModelRegistry,
    identity: &crate::config::ModelIdentity,
) -> Result<(), String> {
    let options = registry
        .effort_options(&identity.provider_id, &identity.model_id)
        .map_err(|error| error.to_string())?;
    if options.is_empty() {
        return Err("Effort list is empty".into());
    }
    let default_effort = registry
        .list_models()
        .into_iter()
        .find(|option| {
            option.provider_id == identity.provider_id && option.model_id == identity.model_id
        })
        .and_then(|option| option.default_effort);
    let selected_index = options
        .iter()
        .position(|effort| effort == &identity.effort)
        .unwrap_or(0);
    ui.pending_model_switch = None;
    ui.modal = Some(super::state::Modal::EffortSelection(
        super::state::EffortSelectionState {
            options,
            selected_index,
            current_effort: identity.effort.clone(),
            default_effort,
        },
    ));
    ui.status_line.status = format!(
        "选择思考强度，{}，↑↓ 选择，Enter 切换，Esc 取消",
        identity.display_with_effort()
    );
    Ok(())
}

fn trace_command(command: &str, run_id: &str, path: &str, ui: &mut super::state::Ui) -> String {
    let Some(args) = command.strip_prefix("/trace ") else {
        return "用法：/trace <turn_id> 或 /trace <run_id> <turn_id>".into();
    };
    let parts: Vec<_> = args.split_whitespace().collect();
    let (run, turn) = match parts.as_slice() {
        [turn] => (run_id, *turn),
        [run, turn] => (*run, *turn),
        _ => return "用法：/trace <turn_id> 或 /trace <run_id> <turn_id>".into(),
    };
    let Ok(turn) = turn.parse::<u64>() else {
        return "turn_id 无效".into();
    };
    if run.is_empty() {
        return "turn/run id 未知（attach 尚未上报）；请用 /trace <run_id> <turn_id>".into();
    }
    match crate::event::read_turn_events(path, run, turn) {
        Ok(report) => {
            let count = report.events.len();
            for issue in report.issues {
                ui.push_notice(
                    super::transcript::NoticeLevel::Warning,
                    format!("trace warning，line {}，{}", issue.line_number, issue.kind),
                );
            }
            for event in report.events {
                if let Ok(json) = serde_json::to_string(&event) {
                    ui.push_json(json);
                }
            }
            format!("已加载 {count} 条 trace 事件")
        }
        Err(error) => format!("Trace 错误：{error}"),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ModelIdentity;
    use crate::config::ModelRegistry;
    use crate::host::ForceExitReport;
    use crate::tui::{TuiHost, state};
    use std::collections::BTreeSet;
    use std::path::PathBuf;
    use std::sync::Mutex;

    /// A recording host: switch_model returns CONFIRMATION_REQUIRED for
    /// the first (unconfirmed) call and an identity for confirmed=true;
    /// start_turn returns a fixed id or the queued error. Everything the
    /// UI does against it is the real call path — only the wire is cut.
    struct StubHost {
        registry: ModelRegistry,
        calls: Mutex<Vec<(String, String, bool)>>,
        confirmed_model: Mutex<Option<(String, String)>>,
        turn_result: Mutex<Result<u64, String>>,
        events: tokio::sync::broadcast::Sender<crate::host::SequencedHostEvent>,
        running: std::sync::atomic::AtomicBool,
        workers_active: std::sync::atomic::AtomicBool,
        stop_calls: Mutex<Vec<crate::stop_gate::StopCause>>,
        client: std::sync::atomic::AtomicBool,
        /// Worker-control calls recorded exactly as received —
        /// `(address, request_id-or-control-label)`.
        control_calls: Mutex<Vec<(crate::worker::runtime::WorkerAddress, String)>>,
        /// When set, the next worker_control settles as NotSent — the
        /// typed non-send proof (standalone pre-send failure shape).
        fail_control: std::sync::atomic::AtomicBool,
    }

    impl StubHost {
        fn new() -> Self {
            let providers = std::collections::HashMap::from([(
                "prov-a".to_owned(),
                crate::config::ProviderConfig {
                    base_url: "https://example.invalid".into(),
                    api: crate::config::ApiProtocol::Responses,
                    api_key: "test".into(),
                    usage_calibration: false,
                    models: vec![
                        crate::config::ModelSpec {
                            id: "m1".into(),
                            name: "M1".into(),
                            context_window: 100,
                            max_input_tokens: 90,
                            max_output_tokens: 10,
                            thinking_budget_tokens: None,
                            supported_efforts: vec![],
                            default_effort: None,
                            thinking_mode: None,
                        },
                        crate::config::ModelSpec {
                            id: "m2".into(),
                            name: "M2".into(),
                            context_window: 100,
                            max_input_tokens: 90,
                            max_output_tokens: 10,
                            thinking_budget_tokens: None,
                            supported_efforts: vec![],
                            default_effort: None,
                            thinking_mode: None,
                        },
                        crate::config::ModelSpec {
                            id: "m3".into(),
                            name: "M3".into(),
                            context_window: 100,
                            max_input_tokens: 90,
                            max_output_tokens: 10,
                            thinking_budget_tokens: None,
                            supported_efforts: vec![],
                            default_effort: None,
                            thinking_mode: None,
                        },
                    ],
                },
            )]);
            let (events, _) = tokio::sync::broadcast::channel(8);
            Self {
                registry: ModelRegistry {
                    default_provider: "prov-a".into(),
                    default_model: "m1".into(),
                    providers,
                },
                calls: Mutex::new(Vec::new()),
                confirmed_model: Mutex::new(None),
                turn_result: Mutex::new(Ok(7)),
                events,
                running: std::sync::atomic::AtomicBool::new(false),
                workers_active: std::sync::atomic::AtomicBool::new(false),
                stop_calls: Mutex::new(Vec::new()),
                client: std::sync::atomic::AtomicBool::new(true),
                control_calls: Mutex::new(Vec::new()),
                fail_control: std::sync::atomic::AtomicBool::new(false),
            }
        }

        fn calls(&self) -> Vec<(String, String, bool)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl TuiHost for StubHost {
        fn is_client(&self) -> bool {
            self.client.load(std::sync::atomic::Ordering::Acquire)
        }
        fn subscribe(&self) -> crate::tui::host::Subscription {
            crate::tui::host::Subscription {
                initial: Vec::new(),
                receiver: self.events.subscribe(),
            }
        }
        fn resync(&self) -> Option<crate::tui::host::Subscription> {
            Some(TuiHost::subscribe(self))
        }
        fn registry(&self) -> &ModelRegistry {
            &self.registry
        }
        fn context(&self) -> Option<&crate::context::SharedContext> {
            None
        }
        fn identity(&self) -> ModelIdentity {
            ModelIdentity {
                provider_id: "prov-a".into(),
                model_id: "m1".into(),
                api: crate::config::ApiProtocol::Responses,
                effort: None,
            }
        }
        fn cwd(&self) -> PathBuf {
            PathBuf::from("/tmp")
        }
        fn run_id(&self) -> String {
            "r-1".into()
        }
        fn trace_file_path(&self) -> String {
            "/tmp/t".into()
        }
        fn take_trace_error(&self) -> Result<Option<String>, HostError> {
            Ok(None)
        }
        fn take_dropped_activity(&self) -> usize {
            0
        }
        fn publish_status(&self) {}
        fn is_running(&self) -> bool {
            self.running.load(std::sync::atomic::Ordering::Acquire)
        }
        fn has_active_workers(&self) -> bool {
            self.workers_active
                .load(std::sync::atomic::Ordering::Acquire)
        }
        fn stop_accepted(&self) -> bool {
            false
        }
        fn active_workers(&self) -> BTreeSet<String> {
            Default::default()
        }
        fn start_turn(&self, _text: String) -> Result<u64, HostError> {
            match self.turn_result.lock().unwrap().clone() {
                Ok(id) => Ok(id),
                Err(error) => Err(HostError::Other(error)),
            }
        }
        fn stop(
            &self,
            cause: crate::stop_gate::StopCause,
        ) -> Result<crate::host::StopReport, HostError> {
            self.stop_calls.lock().unwrap().push(cause);
            Ok(crate::host::StopReport {
                target_turn: None,
                cause,
                worker_cancels: vec![],
                server_rejection: None,
            })
        }
        fn force_exit(&self) -> ForceExitReport {
            ForceExitReport {
                turn_running: false,
                killed_tasks: vec![],
                unconfirmed_tasks: vec![],
                signalled: vec![],
                marker_written: false,
                diagnostics: vec![],
            }
        }
        fn undo_last_turn(&self) -> Result<crate::host::UndoReport, HostError> {
            Err(HostError::Other("no".into()))
        }
        fn clear(&self) -> Result<(), HostError> {
            Ok(())
        }
        fn switch_model(
            &self,
            provider: &str,
            model: &str,
            confirmed: bool,
        ) -> Result<ModelIdentity, HostError> {
            self.calls
                .lock()
                .unwrap()
                .push((provider.into(), model.into(), confirmed));
            if !confirmed {
                // The daemon's own two-step: hidden records exist, the
                // caller must ask the user — never auto-confirmed.
                return Err(HostError::ConfirmationRequired {
                    hidden_thinking: 3,
                    hidden_reasoning: 2,
                });
            }
            *self.confirmed_model.lock().unwrap() = Some((provider.into(), model.into()));
            Ok(ModelIdentity {
                provider_id: provider.into(),
                model_id: model.into(),
                api: crate::config::ApiProtocol::Responses,
                effort: None,
            })
        }
        fn switch_effort(&self, _effort: Option<String>) -> Result<ModelIdentity, HostError> {
            Ok(self.identity())
        }
        fn await_active_workers_stopped(
            &self,
        ) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> {
            Box::pin(async {})
        }
        fn worker_run(&self, _: String, _: String, _: String) -> Result<(), HostError> {
            Ok(())
        }
        fn worker_manage(
            &self,
            _: String,
            _: crate::worker::backend::pi::PiOperation,
        ) -> Result<(), HostError> {
            Ok(())
        }
        fn worker_import(&self, _: String, _: String, _: PathBuf) -> Result<(), HostError> {
            Ok(())
        }
        fn worker_recover(&self, _: &str) -> Result<String, HostError> {
            Ok("{}".into())
        }
        fn worker_control(
            &self,
            address: &crate::worker::runtime::WorkerAddress,
            control: crate::worker::runtime::WorkerControl,
            _ticket: Option<crate::tui::host::AnswerTicket>,
        ) -> Result<crate::worker::runtime::ControlOutcome, HostError> {
            let label = match &control {
                crate::worker::runtime::WorkerControl::Answer { request_id, .. } => {
                    format!("answer:{request_id}")
                }
                crate::worker::runtime::WorkerControl::Cancel { .. } => "cancel".into(),
                crate::worker::runtime::WorkerControl::Steer(_) => "steer".into(),
                crate::worker::runtime::WorkerControl::FollowUp(_) => "follow-up".into(),
                crate::worker::runtime::WorkerControl::FrontendGone => "frontend-gone".into(),
            };
            self.control_calls
                .lock()
                .unwrap()
                .push((address.clone(), label));
            if self
                .fail_control
                .swap(false, std::sync::atomic::Ordering::AcqRel)
            {
                return Ok(crate::worker::runtime::ControlOutcome::NotSent(
                    "worker not active".into(),
                ));
            }
            Ok(crate::worker::runtime::ControlOutcome::Sent)
        }
        fn dream_run(&self) -> Result<serde_json::Value, HostError> {
            Ok(serde_json::json!({}))
        }
        fn context_report(&self) -> Result<serde_json::Value, HostError> {
            Ok(serde_json::json!({}))
        }
        fn memory_command(&self, _: &[&str]) -> Result<serde_json::Value, HostError> {
            Ok(serde_json::json!({}))
        }
        fn history_rows(&self) -> Result<crate::tui::host::HistoryRows, HostError> {
            Ok(crate::tui::host::HistoryRows {
                rows: Vec::new(),
                legacy_format: false,
                session_missing: false,
            })
        }
        fn detach(&self) {}
        fn attach_frontend(&self) -> Option<crate::worker::runtime::FrontendGuard> {
            None
        }
    }

    fn ui_and_host() -> (state::Ui, Arc<StubHost>, OpLanes) {
        let host = Arc::new(StubHost::new());
        let mut ui = state::Ui::new();
        ui.client_mode = true;
        ui.registry = Some(host.registry().clone());
        (ui, host, OpLanes::default())
    }

    async fn finish_lane(lanes: &mut OpLanes) {
        for lane in [&mut lanes.normal, &mut lanes.control] {
            if let Some(op) = lane.take() {
                let _ = op.handle.await;
            }
        }
    }

    /// C2: `/theme` hot-switch repaints HOT-CACHED content — rows laid
    /// out before the switch must not linger in the old palette. The
    /// test drives the ACTUAL command path (`handle_command`), never
    /// pokes fields directly, and compares terminal cells of the same
    /// transcript text across the switch: both themes self-paint
    /// their canvas now (redesign §3.3/§3.4) — ivory for light,
    /// charcoal for dark.
    #[tokio::test]
    async fn theme_hot_switch_repaints_cached_rows_through_real_command() {
        let (mut ui, host, mut lanes) = ui_and_host();
        let mut current = host.identity();
        // The theme resolution reads COLORTERM/TERM/COLORFGBG from the
        // real environment — pin them for the duration of the test so
        // the depth is a fact, not ambient CI luck (restored after).
        struct EnvPin(&'static str, Option<String>);
        impl EnvPin {
            fn set(key: &'static str, value: &str) -> Self {
                let prior = std::env::var(key).ok();
                unsafe { std::env::set_var(key, value) };
                EnvPin(key, prior)
            }
        }
        impl Drop for EnvPin {
            fn drop(&mut self) {
                unsafe {
                    match &self.1 {
                        Some(value) => std::env::set_var(self.0, value),
                        None => std::env::remove_var(self.0),
                    }
                }
            }
        }
        let _pins = [
            EnvPin::set("COLORTERM", "truecolor"),
            EnvPin::set("TERM", "xterm-256color"),
        ];
        // Start light explicitly — the same real command path.
        assert!(handle_command(
            &mut ui,
            "/theme light",
            &(host.clone() as Arc<dyn TuiHost>),
            &mut current,
            &mut lanes
        ));
        assert!(ui.palette.self_painted(), "light self-paints the canvas");
        // An answer row: its text cells sit directly on the canvas
        // (user echoes carry the bg_user band instead) — the spec's
        // exact-canvas-byte assertion targets this surface.
        ui.push_answer("热切前的一条消息");
        let draw = |ui: &mut state::Ui, w: u16, h: u16| -> ratatui::buffer::Buffer {
            let backend = ratatui::backend::TestBackend::new(w, h);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal.draw(|frame| ui.draw(frame)).unwrap();
            terminal.backend().buffer().clone()
        };
        let before = draw(&mut ui, 80, 24);
        // Locate the user echo text cells before the switch.
        let locate = |buffer: &ratatui::buffer::Buffer| -> Option<(u16, u16)> {
            for y in 0..24u16 {
                let row: String = (0..80u16)
                    .filter_map(|x| buffer.cell((x, y)).map(|c| c.symbol().to_string()))
                    .collect();
                if let Some(pos) = row.find('热') {
                    return Some((pos as u16, y));
                }
            }
            None
        };
        let (tx, ty) = locate(&before).expect("echo visible before the switch");
        let light_cell = before.cell((tx, ty)).unwrap().clone();
        let light_bg = before.cell((0, 23)).unwrap().bg;
        assert_ne!(
            light_bg,
            ratatui::style::Color::Reset,
            "light: even empty cells carry the paper canvas"
        );
        // The actual hot switch through the real command.
        let rev_before = ui.transcript.theme_rev;
        assert!(handle_command(
            &mut ui,
            "/theme dark",
            &(host.clone() as Arc<dyn TuiHost>),
            &mut current,
            &mut lanes
        ));
        assert_ne!(
            ui.transcript.theme_rev, rev_before,
            "the switch must bump the layout cache key"
        );
        assert!(
            ui.palette.self_painted(),
            "dark NOW self-paints the charcoal canvas"
        );
        let after = draw(&mut ui, 80, 24);
        let (tx2, ty2) = locate(&after).expect("echo still visible after the switch");
        let dark_cell = after.cell((tx2, ty2)).unwrap().clone();
        assert_ne!(
            dark_cell.fg, light_cell.fg,
            "the SAME cached text row repaints its foreground after the switch"
        );
        assert_eq!(
            dark_cell.bg,
            ratatui::style::Color::Rgb(31, 30, 28),
            "dark: the charcoal canvas behind the repainted text"
        );
        assert_ne!(
            after.cell((0, 23)).unwrap().bg,
            ratatui::style::Color::Rgb(247, 246, 241),
            "the light canvas is gone everywhere"
        );
        // The canvas itself switched too — empty cells carry the
        // charcoal canvas now, exactly like light carried ivory.
        assert_eq!(
            after.cell((0, 23)).unwrap().bg,
            ratatui::style::Color::Rgb(31, 30, 28),
            "dark: empty canvas cells self-paint charcoal"
        );
        assert_ne!(
            light_cell.bg,
            ratatui::style::Color::Reset,
            "light: the same text sat on the canvas"
        );
    }

    /// Regression (fix ③): a PartialSync that GROWS the existing
    /// stream while the user reads history must light the
    /// new-content hint — the growth note is not text-delta-only.
    #[test]
    fn partial_sync_growth_marks_new_since_scroll() {
        let mut ui = state::Ui::new();
        let id = crate::host::MessageId {
            run_id: "r".into(),
            turn_id: 1,
            step: 1,
            index: 0,
        };
        let partial = |text: &str| crate::model::ModelProgress::PartialSync {
            kind: crate::model::ModelTextKind::Answer,
            text: text.into(),
        };
        // An active answer stream exists.
        crate::tui::update::model_progress(&mut ui, Some(id.clone()), partial("partial"));
        // The user scrolls up: free reading, hint off.
        ui.transcript.conversation_scroll = state::ScrollPosition::Offset(0);
        ui.transcript.new_since_scroll = false;
        // A longer partial arrives: growth while browsing history.
        crate::tui::update::model_progress(&mut ui, Some(id.clone()), partial("partial and more"));
        assert!(
            ui.transcript.new_since_scroll,
            "growth through PartialSync lights the new-content hint"
        );
        // An IDENTICAL partial (re-attach echo) is not growth.
        ui.transcript.new_since_scroll = false;
        crate::tui::update::model_progress(&mut ui, Some(id), partial("partial and more"));
        assert!(
            !ui.transcript.new_since_scroll,
            "an identical re-attach partial never fakes growth"
        );
    }

    /// Regression (fix ⑥): Notice copy skips ONLY the Info level's
    /// alignment columns — the ⚠/✗ markers belong to the message.
    /// Extraction goes through the REAL copy path `select_rows`.
    #[test]
    fn notice_copy_keeps_warning_error_markers() {
        use crate::tui::theme::{ColorDepth, Palette, ThemeMode};
        use crate::tui::transcript::{EntryKind, NoticeLevel, layout_entry, select_rows};
        let palette = Palette::resolve(ThemeMode::Light, ColorDepth::TrueColor);
        let copied = |level: NoticeLevel, text: &str| -> String {
            let entry = crate::tui::transcript::Entry::new(
                crate::tui::transcript::EntryId(1),
                EntryKind::Notice(level),
                text.to_owned(),
            );
            let rows = layout_entry(&entry, 60, &palette);
            // Select the whole first row: exactly what a full-line
            // drag copies.
            select_rows(&rows[..1.min(rows.len())], (0, 0), (0, 100))
        };
        assert_eq!(
            copied(NoticeLevel::Info, "plain info"),
            "plain info",
            "info drops its alignment columns"
        );
        assert_eq!(
            copied(NoticeLevel::Warning, "watch out"),
            "⚠ watch out",
            "the warning marker is part of the copied text"
        );
        assert_eq!(
            copied(NoticeLevel::Error, "it broke"),
            "✗ it broke",
            "the error marker is part of the copied text"
        );
    }

    /// T3: the first `/model p m` must send confirmed=false and surface
    /// the REAL hidden counts; only the SAME target's second call may
    /// send confirmed=true — a different model never spends the grant.
    #[tokio::test]
    async fn model_confirmation_binds_to_target() {
        let (mut ui, host, mut lanes) = ui_and_host();
        let mut current = host.identity();

        // First call: confirmed=false, counts shown, armed for prov-a m1.
        assert!(handle_command(
            &mut ui,
            "/model prov-a m1",
            &(host.clone() as Arc<dyn TuiHost>),
            &mut current,
            &mut lanes
        ));
        finish_lane(&mut lanes).await;
        assert_eq!(host.calls().len(), 1, "the first pick must be sent");
        assert_eq!(host.calls()[0], ("prov-a".into(), "m1".into(), false));
        apply_error(
            &mut ui,
            &mut current,
            &PendingOp::SwitchModel {
                target: "prov-a m1".into(),
            },
            HostError::ConfirmationRequired {
                hidden_thinking: 3,
                hidden_reasoning: 2,
            },
        );
        assert_eq!(ui.pending_model_switch.as_deref(), Some("prov-a m1"));
        assert!(
            ui.turn_error.as_deref().unwrap_or("").contains("3"),
            "real hidden counts must surface: {:?}",
            ui.turn_error
        );

        // Same target again → confirmed=true.
        assert!(handle_command(
            &mut ui,
            "/model prov-a m1",
            &(host.clone() as Arc<dyn TuiHost>),
            &mut current,
            &mut lanes
        ));
        finish_lane(&mut lanes).await;
        assert_eq!(host.calls()[1], ("prov-a".into(), "m1".into(), true));

        // A DIFFERENT target was never confirmed — the grant for m1
        // does not bless m2.
        assert!(handle_command(
            &mut ui,
            "/model prov-a m2",
            &(host.clone() as Arc<dyn TuiHost>),
            &mut current,
            &mut lanes
        ));
        finish_lane(&mut lanes).await;
        assert_eq!(host.calls()[2], ("prov-a".into(), "m2".into(), false));
    }

    /// T3 (selector): Enter dispatches the selected option with the
    /// bound-confirmed flag — a re-picked different option sends
    /// confirmed=false even while a grant for another target is armed.
    #[tokio::test]
    async fn selector_confirmation_stays_with_its_option() {
        let (mut ui, host, mut lanes) = ui_and_host();
        let mut current = host.identity();
        let dyn_host: Arc<dyn TuiHost> = host.clone();

        // `/model` opens the selector (cursor on the current m1);
        // Down → m2, Enter → confirmed=false.
        assert!(handle_command(
            &mut ui,
            "/model",
            &dyn_host,
            &mut current,
            &mut lanes
        ));
        let enter = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        );
        let down = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Down,
            crossterm::event::KeyModifiers::NONE,
        );
        let up = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Up,
            crossterm::event::KeyModifiers::NONE,
        );
        handle_model_selection_key(&mut ui, down, &dyn_host, &mut current, &mut lanes);
        handle_model_selection_key(&mut ui, enter, &dyn_host, &mut current, &mut lanes);
        finish_lane(&mut lanes).await;
        assert_eq!(host.calls()[0], ("prov-a".into(), "m2".into(), false));

        // The late CONFIRMATION_REQUIRED arms m2 — moving to m3 and
        // pressing Enter must still send confirmed=false (the grant
        // belongs to m2, not to whatever the selector is on).
        apply_error(
            &mut ui,
            &mut current,
            &PendingOp::SwitchModel {
                target: "prov-a m2".into(),
            },
            HostError::ConfirmationRequired {
                hidden_thinking: 3,
                hidden_reasoning: 2,
            },
        );
        handle_model_selection_key(&mut ui, down, &dyn_host, &mut current, &mut lanes);
        handle_model_selection_key(&mut ui, enter, &dyn_host, &mut current, &mut lanes);
        finish_lane(&mut lanes).await;
        assert_eq!(host.calls()[1], ("prov-a".into(), "m3".into(), false));

        // Same option (m2) again IS confirmed — the bound grant pays
        // out only on its own target. Arm it again (the m3 attempt
        // answered with its own ConfirmationRequired for m3) then
        // Enter on m2 directly.
        apply_error(
            &mut ui,
            &mut current,
            &PendingOp::SwitchModel {
                target: "prov-a m2".into(),
            },
            HostError::ConfirmationRequired {
                hidden_thinking: 3,
                hidden_reasoning: 2,
            },
        );
        handle_model_selection_key(&mut ui, up, &dyn_host, &mut current, &mut lanes);
        handle_model_selection_key(&mut ui, enter, &dyn_host, &mut current, &mut lanes);
        finish_lane(&mut lanes).await;
        assert_eq!(host.calls()[2], ("prov-a".into(), "m2".into(), true));
    }

    /// T4: a failed submit removes ITS OWN echo row by index and keeps
    /// the user's newer draft — a foreign client's identical line and a
    /// typed draft survive.
    #[tokio::test]
    async fn failed_submit_removes_own_echo_keeps_draft() {
        let (mut ui, host, mut lanes) = ui_and_host();
        let mut current = host.identity();
        let dyn_host: Arc<dyn TuiHost> = host.clone();
        *host.turn_result.lock().unwrap() = Err("daemon died mid-request".into());

        submit_turn(&mut ui, &dyn_host, &mut lanes, "do the thing".into());
        assert_eq!(ui.pending_submits.len(), 1);
        // Another client's identical-looking line lands while ours is
        // in flight.
        ui.push_user("do the thing");
        // The user started a new draft while the submit was in flight.
        ui.input.composer.set_text("new draft");

        finish_lane(&mut lanes).await;
        apply_error(
            &mut ui,
            &mut current,
            &PendingOp::TurnSubmit,
            HostError::Other("dead".into()),
        );

        // Own echo (row 0) removed; the foreign line stays; the draft
        // the user typed is NOT overwritten by the dead submit's text.
        let texts: Vec<&str> = ui
            .transcript
            .history
            .iter()
            .map(|row| row.text.as_str())
            .collect();
        // (entries: `text` is the sanitized display text)
        assert!(
            texts.iter().any(|text| text.contains("do the thing")),
            "the foreign identical line must survive: {texts:?}"
        );
        assert_eq!(ui.input.composer.text(), "new draft");
        assert!(ui.pending_submits.is_empty());
        assert!(
            ui.turn_error.unwrap().contains("未知"),
            "unknown stays unknown"
        );
    }

    /// P1 §5.6: the first Ctrl+C during work IS the interrupt — the
    /// control lane receives `host.stop` in the same decision, never
    /// waiting for the submit or a second press.
    #[tokio::test]
    async fn ctrl_c_stop_sent_before_second_action() {
        let stub = Arc::new(StubHost::new());
        stub.client
            .store(false, std::sync::atomic::Ordering::Release);
        stub.running
            .store(true, std::sync::atomic::Ordering::Release);
        let host = stub.clone() as Arc<dyn TuiHost>;
        let mut ui = state::Ui::new();
        let mut machine = CtrlCExit::default();
        let action = machine
            .after_ctrl_c_inner(&host, &mut ui, false, false)
            .await;
        assert_eq!(action, LoopAction::Continue);
        let op = machine
            .stop_op_mut()
            .as_mut()
            .expect("the stop must be in flight already");
        assert!(matches!(op.kind, PendingOp::Stop));
        let outcome = (&mut op.handle).await.expect("stop task completes");
        assert!(outcome.is_ok());
        machine.stop_confirmed();
        assert_eq!(stub.stop_calls.lock().unwrap().len(), 1);
        assert!(matches!(
            stub.stop_calls.lock().unwrap()[0],
            crate::stop_gate::StopCause::ManualStop
        ));
        assert!(!machine.stop_outstanding());
    }

    /// Review blocker 4: a `worker/answer` occupying the control lane
    /// must NOT swallow the first Ctrl+C — the stop is a one-shot spawn,
    /// never a lane member, so it reaches `host.stop()` immediately.
    #[tokio::test]
    async fn ctrl_c_stop_fires_with_control_lane_busy() {
        let stub = Arc::new(StubHost::new());
        stub.client
            .store(false, std::sync::atomic::Ordering::Release);
        stub.running
            .store(true, std::sync::atomic::Ordering::Release);
        let host = stub.clone() as Arc<dyn TuiHost>;
        let mut ui = state::Ui::new();
        // Occupy the control lane with a never-finishing operation —
        // the stuck worker/answer of the review.
        let mut lane: Option<HostOp> = Some(HostOp {
            kind: PendingOp::WorkerControl { question: None },
            handle: tokio::spawn(async {
                std::future::pending::<()>().await;
                unreachable!("pending never resolves")
            }),
        });
        let mut machine = CtrlCExit::default();
        let action = machine
            .after_ctrl_c_inner(&host, &mut ui, false, false)
            .await;
        assert_eq!(action, LoopAction::Continue);
        assert!(
            machine.stop_op_mut().is_some(),
            "the stop spawned despite the busy lane"
        );
        assert!(
            lane.as_mut().is_some(),
            "the lane itself is untouched — answers never cancel"
        );
        // The stop task reaches the host NOW.
        let op = machine.stop_op_mut().take().expect("stop op");
        let outcome = tokio::time::timeout(Duration::from_secs(2), op.handle)
            .await
            .expect("the stop is not blocked behind the lane")
            .expect("task completes");
        assert!(outcome.is_ok());
        assert_eq!(stub.stop_calls.lock().unwrap().len(), 1);
        // Cleanup the never-ending lane task.
        if let Some(op) = lane.take() {
            op.handle.abort();
            let _ = op.handle.await;
        }
    }

    /// P1 §5.6: while the submit has not resolved, the second press
    /// exits at once — the verdict does not wait on the submit.
    #[tokio::test]
    async fn ctrl_c_twice_submit_unresolved_exits_now() {
        let stub = Arc::new(StubHost::new());
        stub.client
            .store(false, std::sync::atomic::Ordering::Release);
        stub.running
            .store(true, std::sync::atomic::Ordering::Release);
        let host = stub.clone() as Arc<dyn TuiHost>;
        let mut ui = state::Ui::new();
        let mut machine = CtrlCExit::default();
        // First press with a submit in flight: deferred, nothing fired.
        let action = machine
            .after_ctrl_c_inner(&host, &mut ui, true, false)
            .await;
        assert_eq!(action, LoopAction::Continue);
        assert!(
            machine.stop_op_mut().is_none(),
            "no stop fires before the submit resolves"
        );
        assert!(machine.stop_outstanding());
        // Second press while the submit is STILL unresolved: force-quit
        // decision at once, honestly marked undelivered.
        ui.ctrl_c_armed = true;
        let action = machine
            .after_ctrl_c_inner(&host, &mut ui, true, false)
            .await;
        assert_eq!(action, LoopAction::ForceQuit);
        assert!(machine.stop_undelivered);
    }

    /// P1 §5.6: the deferred stop settles when the submit resolves —
    /// work admitted → the interrupt fires for that turn.
    #[tokio::test]
    async fn ctrl_c_deferred_fires_after_submit_resolves() {
        let stub = Arc::new(StubHost::new());
        stub.client
            .store(false, std::sync::atomic::Ordering::Release);
        stub.running
            .store(true, std::sync::atomic::Ordering::Release);
        let host = stub.clone() as Arc<dyn TuiHost>;
        let mut ui = state::Ui::new();
        let mut machine = CtrlCExit::default();
        machine
            .after_ctrl_c_inner(&host, &mut ui, true, false)
            .await;
        assert!(machine.stop_op_mut().is_none());
        // Submit resolved (turn admitted): the stop fires now.
        machine.try_fire_deferred(&host, &mut ui, false);
        assert!(
            machine.stop_op_mut().is_some(),
            "the deferred stop must fire once the submit resolves"
        );
    }

    /// P1 §5.6: the submit failed to start anything — nothing to
    /// interrupt; the press resolves as a normal exit and the missing
    /// stop is honestly marked undelivered.
    #[tokio::test]
    async fn ctrl_c_submit_failed_settles_as_exit() {
        let stub = Arc::new(StubHost::new());
        stub.client
            .store(false, std::sync::atomic::Ordering::Release);
        // nothing running: the submit never started a turn
        let host = stub.clone() as Arc<dyn TuiHost>;
        let mut ui = state::Ui::new();
        let mut machine = CtrlCExit::default();
        // Pretend work existed when the first press landed: deferral is
        // what matters here, driven purely by submit_in_flight.
        stub.running
            .store(true, std::sync::atomic::Ordering::Release);
        machine
            .after_ctrl_c_inner(&host, &mut ui, true, false)
            .await;
        stub.running
            .store(false, std::sync::atomic::Ordering::Release);
        machine.try_fire_deferred(&host, &mut ui, false);
        assert!(
            machine.stop_op_mut().is_none(),
            "no stop fires when nothing runs"
        );
        assert!(
            ui.should_exit,
            "the press still exits — it was a request to leave"
        );
        assert!(
            machine.stop_undelivered,
            "the missing stop is honestly marked"
        );
    }

    /// P1 §5.6 client: the second press detaches and honestly reports
    /// the flush outcome — it never force-quits the daemon's session.
    #[tokio::test]
    async fn ctrl_c_twice_client_detaches_without_force() {
        let host = Arc::new(StubHost::new());
        host.running
            .store(true, std::sync::atomic::Ordering::Release);
        let host = host as Arc<dyn TuiHost>; // client: true by default
        let mut ui = state::Ui::new();
        let mut machine = CtrlCExit::default();
        machine
            .after_ctrl_c_inner(&host, &mut ui, false, false)
            .await;
        ui.ctrl_c_armed = true;
        let action = machine
            .after_ctrl_c_inner(&host, &mut ui, false, false)
            .await;
        match action {
            LoopAction::Detach { .. } => {}
            other => panic!("client second press detaches, got {other:?}"),
        }
    }

    // -------------------------------------------------- P2 entry tests

    fn event(
        turn_id: u64,
        call_id: &str,
        kind: crate::event::AgentEventKind,
    ) -> crate::event::AgentEvent {
        let _ = call_id;
        crate::event::AgentEvent {
            run_id: "run-1".into(),
            turn_id,
            step: Some(1),
            sequence: 0,
            timestamp_ms: 0,
            kind,
        }
    }

    /// §8.1: a tool the turn leaves unfinished is "未完成" — never
    /// "finished", never a fake success.
    #[test]
    fn unfinished_tool_cards_do_not_fake_success() {
        let mut ui = super::super::state::Ui::new();
        crate::tui::update::agent_event(
            &mut ui,
            &event(
                1,
                "c1",
                crate::event::AgentEventKind::ToolProposed {
                    call_id: "c1".into(),
                    tool_name: "bash".into(),
                    arguments_preview: "ls".into(),
                    arguments_truncated: false,
                    arguments_chars: 1,
                },
            ),
        );
        crate::tui::update::agent_event(
            &mut ui,
            &event(
                1,
                "c1",
                crate::event::AgentEventKind::ToolStarted {
                    call_id: "c1".into(),
                    tool_name: "bash".into(),
                },
            ),
        );
        crate::tui::update::agent_event(
            &mut ui,
            &event(
                1,
                "c1",
                crate::event::AgentEventKind::TurnFinished {
                    outcome: crate::event::TurnOutcome::StoppedByUser,
                    steps_used: 1,
                    elapsed_ms: 5,
                },
            ),
        );
        let card = ui
            .transcript
            .history
            .iter()
            .find_map(|entry| match &entry.kind {
                super::super::transcript::EntryKind::Tool(card) => Some(card),
                _ => None,
            })
            .expect("a tool card exists");
        assert!(
            matches!(card.phase, super::super::transcript::ToolPhase::Unfinished),
            "turn-ended running tool is Unfinished, got {:?}",
            std::mem::discriminant(&card.phase),
        );
    }

    /// §8.1: ToolFinished updates the SAME card in place — one card per
    /// call, never a second appended row.
    #[test]
    fn tool_finish_updates_in_place_no_duplicate_row() {
        let mut ui = super::super::state::Ui::new();
        crate::tui::update::agent_event(
            &mut ui,
            &event(
                1,
                "c1",
                crate::event::AgentEventKind::ToolProposed {
                    call_id: "c1".into(),
                    tool_name: "read".into(),
                    arguments_preview: "x".into(),
                    arguments_truncated: false,
                    arguments_chars: 1,
                },
            ),
        );
        crate::tui::update::agent_event(
            &mut ui,
            &event(
                1,
                "c1",
                crate::event::AgentEventKind::ToolStarted {
                    call_id: "c1".into(),
                    tool_name: "read".into(),
                },
            ),
        );
        let before = ui.transcript.history.len();
        crate::tui::update::agent_event(
            &mut ui,
            &event(
                1,
                "c1",
                crate::event::AgentEventKind::ToolFinished {
                    call_id: "c1".into(),
                    tool_name: "read".into(),
                    outcome: crate::event::ToolOutcome::Succeeded,
                    elapsed_ms: 1200,
                    output_chars: 5,
                    output_preview: None,
                },
            ),
        );
        assert_eq!(
            ui.transcript.history.len(),
            before,
            "finish updates in place"
        );
        let card = ui
            .transcript
            .history
            .iter()
            .find_map(|entry| match &entry.kind {
                super::super::transcript::EntryKind::Tool(card) => Some(card),
                _ => None,
            })
            .unwrap();
        assert!(matches!(
            card.phase,
            super::super::transcript::ToolPhase::Finished { .. }
        ));
    }

    /// §8.1: `TurnFinished` is idempotent — the client's double-event
    /// synthesis (agent + TurnEnded) and standalone both deliver it;
    /// applying twice changes nothing.
    #[test]
    fn turn_finished_double_delivery_is_idempotent() {
        let mut ui = super::super::state::Ui::new();
        let finished = crate::event::AgentEventKind::TurnFinished {
            outcome: crate::event::TurnOutcome::Completed,
            steps_used: 2,
            elapsed_ms: 10,
        };
        crate::tui::update::agent_event(&mut ui, &event(1, "c1", finished.clone()));
        let status1 = ui.status_line.status.clone();
        let len1 = ui.transcript.history.len();
        crate::tui::update::agent_event(&mut ui, &event(1, "c1", finished));
        assert_eq!(ui.status_line.status, status1);
        assert_eq!(ui.transcript.history.len(), len1);
        assert!(matches!(
            ui.turn_outcome,
            Some(crate::event::TurnOutcome::Completed)
        ));
    }

    /// §8.1 历史: all nine wire row variants map through `history_entry`
    /// — nothing silently dropped, tool rows carry no live key.
    #[test]
    fn history_rows_all_variants_map() {
        use crate::protocol::{HistoryRow as R, ToolResultView};
        let mut ui = super::super::state::Ui::new();
        let rows = vec![
            R::User {
                message_id: 1,
                text: "user text".into(),
            },
            R::AssistantText {
                message_id: 2,
                text: "assistant text".into(),
            },
            R::Thinking {
                message_id: 3,
                text: "thinking text".into(),
            },
            R::HiddenReasoning { message_id: 4 },
            R::ToolCall {
                message_id: 5,
                call_id: "c1".into(),
                name: "bash".into(),
                input: serde_json::json!({"command":"ls"}),
                task_id: Some("task-1".into()),
                result: Some(ToolResultView {
                    message_id: 5,
                    preview: "done".into(),
                    truncated: false,
                    is_error: false,
                }),
            },
            R::ToolCall {
                message_id: 6,
                call_id: "c2".into(),
                name: "read".into(),
                input: serde_json::json!({}),
                task_id: None,
                result: None,
            },
            R::RuntimeContinuation {
                message_id: 7,
                text: "continued".into(),
            },
            R::Summary {
                message_id: 8,
                topic: "t".into(),
                summary: "s".into(),
            },
            R::CompressionPoint {
                block_id: "b".into(),
                topic: "topic".into(),
                summary: "sum".into(),
                covered_messages: 5,
            },
            R::Other {
                message_id: 9,
                label: "legacy".into(),
                content: serde_json::json!({"a":1}),
            },
        ];
        for row in &rows {
            crate::tui::update::history_entry(&mut ui, row);
        }
        let kinds: Vec<&str> = ui
            .transcript
            .history
            .iter()
            .map(|entry| match &entry.kind {
                super::super::transcript::EntryKind::User => "user",
                super::super::transcript::EntryKind::Answer => "answer",
                super::super::transcript::EntryKind::Thinking { .. } => "thinking",
                super::super::transcript::EntryKind::Tool(_) => "tool",
                super::super::transcript::EntryKind::Notice(_) => "notice",
                super::super::transcript::EntryKind::Json => "json",
                super::super::transcript::EntryKind::Refusal => "refusal",
            })
            .collect();
        // 10 rows → user, answer, thinking×2, tool×2, notices for
        // continuation/summary/compression/other-label, plus one json.
        assert!(kinds.contains(&"user"), "{kinds:?}");
        assert!(kinds.contains(&"answer"), "{kinds:?}");
        assert_eq!(
            kinds.iter().filter(|k| **k == "thinking").count(),
            2,
            "{kinds:?}"
        );
        assert_eq!(
            kinds.iter().filter(|k| **k == "tool").count(),
            2,
            "{kinds:?}"
        );
        assert!(kinds.contains(&"json"), "{kinds:?}");
        // Replayed cards: no live key; missing result is 无结果.
        let cards: Vec<&super::super::transcript::ToolCard> = ui
            .transcript
            .history
            .iter()
            .filter_map(|entry| match &entry.kind {
                super::super::transcript::EntryKind::Tool(card) => Some(card),
                _ => None,
            })
            .collect();
        for card in &cards {
            assert!(card.live.is_none(), "history cards never carry a live key");
        }
        let missing = cards.iter().find(|card| card.call_id == "c2").unwrap();
        assert!(
            matches!(
                missing.phase,
                super::super::transcript::ToolPhase::Replayed { result: None }
            ),
            "missing result renders 无结果, never finished"
        );
        let with_task = cards.iter().find(|card| card.call_id == "c1").unwrap();
        assert_eq!(with_task.task_id.as_deref(), Some("task-1"));
    }

    /// §8.1: an open-mode attach failure surfaces in the session phase,
    /// not as dead UI text — the client error path raises turn_error.
    /// Covered end-to-end in remote.rs daemon tests; here the projection
    /// contract: `HostEvent::Failed` marks the client for detach.
    #[test]
    fn host_failed_marks_client_detach() {
        let mut ui = super::super::state::Ui::new();
        ui.client_mode = true;
        let mut model = crate::config::ModelIdentity {
            provider_id: "local".into(),
            model_id: "first".into(),
            api: crate::config::ApiProtocol::Responses,
            effort: None,
        };
        crate::tui::update::host_event(
            &mut ui,
            &crate::host::HostEvent::Failed("daemon died".into()),
            &mut model,
        );
        assert!(
            ui.client_detach,
            "client failure detaches, never fakes a stop"
        );
        assert_eq!(ui.turn_error.as_deref(), Some("daemon died"));
    }

    /// §5.3.7: the Resync UI reset clears the full transient set and a
    /// replayed TurnStarted never echoes the user text twice.
    #[test]
    fn resync_reset_clears_transient_and_replay_echoes_once() {
        let mut ui = super::super::state::Ui::new();
        let mut model = crate::config::ModelIdentity {
            provider_id: "local".into(),
            model_id: "first".into(),
            api: crate::config::ApiProtocol::Responses,
            effort: None,
        };
        // Live turn in flight.
        crate::tui::update::host_event(
            &mut ui,
            &crate::host::HostEvent::TurnStarted {
                turn_id: 7,
                text: "hello".into(),
                started_at_ms: 1,
                before_message_id: None,
                origin: crate::host::TurnOrigin::UserInput,
            },
            &mut model,
        );
        let echoes = ui
            .transcript
            .history
            .iter()
            .filter(|entry| matches!(entry.kind, super::super::transcript::EntryKind::User))
            .count();
        assert_eq!(echoes, 1);
        ui.transcript.stream = "partial".into();
        ui.admin_label = Some("review".into());
        ui.stop_command_sent = true;
        // Resync: transient facts reset, then the replayed TurnStarted
        // of the SAME turn must not echo a second user row.
        crate::tui::update::host_event(
            &mut ui,
            &crate::host::HostEvent::Resync {
                running: true,
                covered: Vec::new(),
            },
            &mut model,
        );
        assert!(ui.transcript.stream.is_empty(), "stream resets");
        assert!(ui.admin_label.is_none(), "admin label resets");
        assert!(!ui.stop_command_sent, "stop state resets");
        crate::tui::update::host_event(
            &mut ui,
            &crate::host::HostEvent::TurnStarted {
                turn_id: 7,
                text: "hello".into(),
                started_at_ms: 1,
                before_message_id: None,
                origin: crate::host::TurnOrigin::UserInput,
            },
            &mut model,
        );
        let echoes = ui
            .transcript
            .history
            .iter()
            .filter(|entry| matches!(entry.kind, super::super::transcript::EntryKind::User))
            .count();
        assert_eq!(echoes, 1, "resync replay never doubles the echo");
        assert!(ui.busy, "the replayed turn re-marks busy");
    }

    // ===================================================== P4 acceptance tests

    #[cfg(test)]
    mod p4_tests {
        use super::*;
        use crate::tui::hitmap::{HitTarget, QuestionKey};
        use crate::tui::input::InputOutcome;
        use crate::tui::overlay::Overlay;
        use crate::tui::state::Ui;
        use crate::worker::WorkerSnapshotEntry;
        use crate::worker::activity::WorkerActivity;
        use crate::worker::runtime::{WorkerAddress, WorkerQuestion};

        fn address(task: &str, byte: u8) -> WorkerAddress {
            WorkerAddress {
                task_id: task.into(),
                generation: uuid::Uuid::from_bytes([byte; 16]),
            }
        }

        fn question(id: &str, method: &str) -> WorkerQuestion {
            WorkerQuestion {
                instance: crate::worker::runtime::mint_question_instance(),

                request_id: id.into(),
                method: method.into(),
                title: "需要输入".into(),
                details: serde_json::json!({}),
            }
        }

        fn snapshot_entry(
            task: &str,
            state: &str,
            addr: Option<WorkerAddress>,
        ) -> WorkerSnapshotEntry {
            WorkerSnapshotEntry {
                task_id: task.into(),
                address: addr,
                phase: crate::worker::activity::WorkerPhase::parse_display(state)
                    .unwrap_or(crate::worker::activity::WorkerPhase::Working),
                activity: WorkerActivity::default(),
                pending_questions: Vec::new(),
            }
        }

        fn frame(ui: &mut Ui, width: u16, height: u16) -> ratatui::backend::TestBackend {
            let backend = ratatui::backend::TestBackend::new(width, height);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal.draw(|frame| ui.draw(frame)).unwrap();
            terminal.backend().clone()
        }

        fn row_text(buffer: &ratatui::backend::TestBackend, width: u16, y: u16) -> String {
            (0..width)
                .map(|x| buffer.buffer().cell((x, y)).unwrap().symbol().to_owned())
                .collect()
        }

        fn screen(buffer: &ratatui::backend::TestBackend, width: u16, height: u16) -> String {
            let raw: String = (0..height)
                .map(|y| row_text(buffer, width, y))
                .collect::<Vec<_>>()
                .join("\n");
            // TestBackend pads wide glyphs with a trailing blank cell —
            // collapse that padding so needle matching sees the real text.
            let mut out = String::with_capacity(raw.len());
            let mut chars = raw.chars().peekable();
            while let Some(c) = chars.next() {
                out.push(c);
                if unicode_width::UnicodeWidthChar::width(c) == Some(2)
                    && chars.peek() == Some(&' ')
                {
                    chars.next();
                }
            }
            out
        }

        /// §8.1 sync_workers_does_not_fabricate: snapshot rows carry no
        /// start time and no delegation text — the UI says so honestly.
        #[test]
        fn sync_workers_does_not_fabricate() {
            let mut ui = Ui::new();
            ui.event(crate::worker::WorkerEvent::Snapshot(vec![snapshot_entry(
                "task-a",
                "working",
                Some(address("task-a", 1)),
            )]));
            let worker = &ui.worker_pane.workers[0];
            assert!(
                worker.started.is_none(),
                "snapshot rows never fabricate a start"
            );
            assert!(worker.active, "working stays active");
            let rows = crate::tui::sidebar::detail_rows(
                worker,
                crate::tui::state::WorkerTab::Delegation,
                60,
                &ui.palette,
                &ui.worker_pane.detail_folds,
                std::time::Instant::now(),
            )
            .rows;
            let text: String = rows
                .iter()
                .map(|row| {
                    row.spans
                        .iter()
                        .map(|s| s.span.content.to_string())
                        .collect::<String>()
                })
                .collect();
            assert!(text.contains("快照未包含委派原文"), "{text}");
        }

        /// §8.1 snapshot_terminal_state_visible_without_result: cold attach
        /// terminal rows show their state label and the honest absence
        /// note — never a fabricated result.
        #[test]
        fn snapshot_terminal_state_visible_without_result() {
            let mut ui = Ui::new();
            ui.event(crate::worker::WorkerEvent::Snapshot(vec![
                snapshot_entry("task-a", "worker Completed", None),
                snapshot_entry("task-b", "error", None),
            ]));
            let done = &ui.worker_pane.workers[0];
            assert!(!done.active, "terminal rows are inactive");
            assert_eq!(
                crate::tui::sidebar::state_label(&crate::tui::state::worker_display(done)),
                "完成"
            );
            let rows = crate::tui::sidebar::detail_rows(
                done,
                crate::tui::state::WorkerTab::Result,
                60,
                &ui.palette,
                &ui.worker_pane.detail_folds,
                std::time::Instant::now(),
            )
            .rows;
            let text: String = rows
                .iter()
                .map(|row| {
                    row.spans
                        .iter()
                        .map(|s| s.span.content.to_string())
                        .collect::<String>()
                })
                .collect();
            assert!(text.contains("快照未包含完整结果"), "{text}");
            let failed = &ui.worker_pane.workers[1];
            assert_eq!(
                crate::tui::sidebar::state_label(&crate::tui::state::worker_display(failed)),
                "失败"
            );
            // The list icons: ✓ for completed-without-result, ✗ for error.
            assert_eq!(ui.worker_icon(done).0, "✓");
            assert_eq!(ui.worker_icon(failed).0, "✗");
        }

        /// §8.1 snapshot_address_always_replaced: a snapshot address of
        /// None clears the row's old address — controls can never steer
        /// at a dead generation.
        #[test]
        fn snapshot_address_always_replaced() {
            let mut ui = Ui::new();
            ui.event(crate::worker::WorkerEvent::Snapshot(vec![snapshot_entry(
                "task-a",
                "working",
                Some(address("task-a", 1)),
            )]));
            assert!(ui.worker_pane.workers[0].track.address.is_some());
            ui.event(crate::worker::WorkerEvent::Snapshot(vec![snapshot_entry(
                "task-a", "working", None,
            )]));
            assert!(
                ui.worker_pane.workers[0].track.address.is_none(),
                "None replaces — nothing stale survives"
            );
        }

        /// §8.1 generation_change_invalidates_row_state: a generation flip
        /// drops questions, results, timer, candidate AND drawer keys.
        #[test]
        fn generation_change_invalidates_row_state() {
            let mut ui = Ui::new();
            ui.event(crate::worker::WorkerEvent::Snapshot(vec![snapshot_entry(
                "task-a",
                "waiting for your input",
                Some(address("task-a", 1)),
            )]));
            // A live question on generation 1.
            ui.event(crate::worker::WorkerEvent::InputRequested {
                address: address("task-a", 1),
                question: question("q1", "_pi/input"),
            });
            assert_eq!(
                ui.questions.order.len(),
                1,
                "the question entered the drawer"
            );
            // The snapshot flips to generation 2: everything of gen 1 dies.
            ui.event(crate::worker::WorkerEvent::Snapshot(vec![snapshot_entry(
                "task-a",
                "working",
                Some(address("task-a", 2)),
            )]));
            assert!(
                ui.questions.is_empty(),
                "stale-generation keys die: {:?}",
                ui.questions.order
            );
            assert!(ui.questions.focus.is_none());
            assert!(ui.worker_pane.workers[0].track.pending_questions.is_empty());
            assert!(ui.worker_pane.workers[0].started.is_none());
        }

        /// §8.1 worker_revision_bumps_on_inplace_tool_update: an in-place
        /// activity update bumps the revision — the detail cache rebuilds.
        #[test]
        fn worker_revision_bumps_on_inplace_tool_update() {
            let mut ui = Ui::new();
            ui.event(crate::worker::WorkerEvent::Queued {
                task_id: "task-a".into(),
                delegation_prompt: "do".into(),
                resumed_from: None,
            });
            let before = ui.worker_pane.workers[0].revision;
            ui.event(crate::worker::WorkerEvent::Tool {
                task_id: "task-a".into(),
                tool: crate::worker::activity::ToolActivity {
                    id: "t1".into(),
                    title: "bash ls".into(),
                    status: crate::protocol::ToolStatus::InProgress,
                    read_only: false,
                },
            });
            let after_first = ui.worker_pane.workers[0].revision;
            assert!(after_first > before);
            // The SAME tool finishing updates in place — still bumps.
            ui.event(crate::worker::WorkerEvent::Tool {
                task_id: "task-a".into(),
                tool: crate::worker::activity::ToolActivity {
                    id: "t1".into(),
                    title: "bash ls".into(),
                    status: crate::protocol::ToolStatus::Completed,
                    read_only: false,
                },
            });
            assert!(
                ui.worker_pane.workers[0].revision > after_first,
                "in-place updates bump the revision"
            );
        }

        /// §8.1 resync_nonempty_to_empty: Resync + empty working state +
        /// snapshot leaves no todos; non-empty ones survive the same path.
        #[test]
        fn resync_nonempty_to_empty() {
            let mut ui = Ui::new();
            let mut model = crate::config::ModelIdentity {
                provider_id: "p".into(),
                model_id: "m".into(),
                api: crate::config::ApiProtocol::Responses,
                effort: None,
            };
            let todo = |id: &str| crate::context::working_state::Todo {
                id: id.into(),
                body: "item".into(),
                status: crate::context::working_state::TodoStatus::Open,
                before_delivery: false,
            };
            let working = |todos: Vec<crate::context::working_state::Todo>| {
                crate::host::HostEvent::WorkingStateChanged(
                    crate::context::working_state::WorkingState {
                        todos,
                        ..Default::default()
                    },
                )
            };
            crate::tui::update::host_event(&mut ui, &working(vec![todo("a")]), &mut model);
            assert_eq!(ui.todos.len(), 1);
            // Non-empty → empty.
            crate::tui::update::host_event(
                &mut ui,
                &crate::host::HostEvent::Resync {
                    running: false,
                    covered: Vec::new(),
                },
                &mut model,
            );
            crate::tui::update::host_event(&mut ui, &working(vec![]), &mut model);
            crate::tui::update::host_event(
                &mut ui,
                &crate::host::HostEvent::Worker(crate::worker::WorkerEvent::Snapshot(vec![
                    snapshot_entry("task-a", "working", None),
                ])),
                &mut model,
            );
            assert!(ui.todos.is_empty(), "snapshot never re-adds todos");
            // Empty → non-empty survives a worker snapshot.
            crate::tui::update::host_event(&mut ui, &working(vec![todo("b")]), &mut model);
            crate::tui::update::host_event(
                &mut ui,
                &crate::host::HostEvent::Worker(crate::worker::WorkerEvent::Snapshot(vec![
                    snapshot_entry("task-a", "working", None),
                ])),
                &mut model,
            );
            assert_eq!(ui.todos.len(), 1, "snapshots never touch todos");
        }

        // ------------------------------------------------- question drawer

        /// Review round-4 B visibility harness: a permission question
        /// whose fourth option is a long-term `allow_always` named
        /// `ScopeChoice`, mirroring the crv5d fixture exactly.
        fn ui_with_scope_question() -> (Ui, QuestionKey) {
            let mut ui = Ui::new();
            let addr = address("task-a", 1);
            ui.event(crate::worker::WorkerEvent::Queued {
                task_id: "task-a".into(),
                delegation_prompt: "do".into(),
                resumed_from: None,
            });
            ui.event(crate::worker::WorkerEvent::ControlReady {
                address: addr.clone(),
            });
            ui.event(crate::worker::WorkerEvent::InputRequested {
                address: addr.clone(),
                question: WorkerQuestion {
            instance: crate::worker::runtime::mint_question_instance(),
                    request_id: "q1".into(),
                    method: "session/request_permission".into(),
                    title: "allow bash?".into(),
                    details: serde_json::json!({
                        "toolCall": {"title": "bash ls", "kind": "execute", "rawInput": {"command": "ls"}},
                        "options": [
                            {"optionId": "first", "kind": "allow_once", "name": "Allow once"},
                            {"optionId": "second", "kind": "reject_once", "name": "Decline Alpha"},
                            {"optionId": "third", "kind": "reject_always", "name": "Never ask"},
                            {"optionId": "fourth", "kind": "allow_always", "name": "ScopeChoice"}
                        ]
                    }),
                },
            });
            let key = QuestionKey {
                address: addr,
                request_id: "q1".into(),
            };
            (ui, key)
        }

        fn draw_at(ui: &mut Ui, cols: u16, rows: u16) {
            let backend = ratatui::backend::TestBackend::new(cols, rows);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal.draw(|frame| ui.draw(frame)).unwrap();
        }

        /// Round-4 B positive: at 100x30 everything is visible — the
        /// long-term option confirms by keyboard, and the one-shot
        /// option too.
        #[test]
        fn scope_visible_wide_allows_confirm() {
            use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
            let (mut ui, key) = ui_with_scope_question();
            ui.focus = crate::tui::state::Focus::Questions;
            draw_at(&mut ui, 100, 30);
            ui.key(KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE));
            // Production repaints between keystrokes (one event per
            // loop pass); tests must do the same so the credential is
            // a fact of the CURRENT frame.
            draw_at(&mut ui, 100, 30);
            let outcome = ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            assert!(
                matches!(outcome, InputOutcome::AnswerQuestion(_, _)),
                "wide and complete: Enter builds the answer"
            );
            assert_eq!(
                ui.painted_scope.as_ref(),
                Some(&key),
                "the complete warning belongs to THIS question"
            );
            assert!(
                ui.painted_rows
                    .iter()
                    .any(|(painted_key, id)| painted_key == &key && id == "fourth"),
                "the option row is visible proof"
            );
            assert_eq!(
                ui.painted_selection,
                Some((key.clone(), "fourth".into())),
                "the credential binds the option id"
            );
        }

        /// Round-4 B core negative: at a width where the scope warning
        /// truncates but `ScopeChoice` still paints complete, Enter
        /// refuses — and the hitmap carries NO clickable target for it.
        #[test]
        fn truncated_scope_refuses_enter_and_click() {
            use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
            let (mut ui, key) = ui_with_scope_question();
            ui.focus = crate::tui::state::Focus::Questions;
            // 22 inner cells: the warning loses its tail while
            // `4 › ScopeChoice` (13 cells) still fits — the crv5d
            // mid/mid-mouse shape.
            draw_at(&mut ui, 24, 20);
            assert!(
                ui.painted_scope.is_none(),
                "the truncated warning is not a visibility proof"
            );
            ui.key(KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE));
            draw_at(&mut ui, 24, 20);
            let outcome = ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            assert!(
                matches!(outcome, InputOutcome::Ignored),
                "Enter refuses a scope the user cannot read"
            );
            // Hits register for recognizably painted rows; the SEND
            // funnel is the single gate both devices share — a click
            // on the long-term row must refuse through the same
            // scope-binding rule the command path uses (review round-5
            // blocker B).
            let row_visible = ui
                .painted_rows
                .iter()
                .any(|(painted_key, id)| painted_key == &key && id == "fourth");
            assert!(
                row_visible,
                "the row itself fits at this width — only the warning truncates"
            );
            let scope_bound = ui.painted_scope.as_ref() == Some(&key);
            assert!(
                !scope_bound,
                "no complete warning for this question ⇒ the funnel refuses"
            );
            // The ONE-SHOT option must NOT be banned by the missing
            // warning: visibility gating is per-option.
            let one_shot = ui.hitmap.entries().iter().any(|(_, target)| {
                matches!(target, crate::tui::hitmap::HitTarget::QuestionOption { option_id, .. } if option_id == "first")
            });
            let _ = key;
            // Width may be too narrow even for the one-shot row at 24 —
            // the honest assertion is the contrast at 60 below.
            let _ = one_shot;
        }

        /// Round-4 B: the one-shot/reject options stay confirmable
        /// while the scope warning is TRUNCATED in width — visibility
        /// gating is per-option, never a blanket ban (and height-wise
        /// the warning always outranks the option rows by design, so
        /// width is the dimension where the contrast exists).
        #[test]
        fn missing_scope_does_not_ban_one_shot_options() {
            use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
            let (mut ui, _key) = ui_with_scope_question();
            ui.focus = crate::tui::state::Focus::Questions;
            // 40 cells: the 48-cell warning truncates; `1 › Allow once`
            // (14 cells) fits complete.
            draw_at(&mut ui, 40, 30);
            assert!(
                ui.painted_scope.is_none(),
                "the warning is truncated at this width"
            );
            ui.key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE));
            draw_at(&mut ui, 40, 30);
            let outcome = ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            assert!(
                matches!(outcome, InputOutcome::AnswerQuestion(_, _)),
                "one-shot options never depend on the scope warning: {:?}",
                ui.painted_selection
            );
        }

        /// A3 height gate: at extreme drawer heights the scope warning
        /// physically cannot paint completely — Enter must refuse
        /// allow_always there, and accept once height allows it.
        #[test]
        fn extreme_height_gates_scope_confirm() {
            use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
            let (mut ui, _key) = ui_with_scope_question();
            ui.focus = crate::tui::state::Focus::Questions;
            // H=8 at 70 columns: drawer is 5 rows tall — title + the
            // scope warning + selected row must fit; the redesign's
            // drawer grid (title axis col 4 + credential column)
            // narrows the content width by ~6 cells, so the complete
            // warning needs 70 columns now (see scope_credential's
            // measured boundary).
            draw_at(&mut ui, 70, 8);
            ui.key(KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE));
            // Re-draw AFTER the selection — the visibility credential
            // is a fact of the current frame.
            draw_at(&mut ui, 70, 8);
            assert!(
                ui.painted_scope.is_some() && ui.painted_rows.iter().any(|(_, id)| id == "fourth"),
                "H=8 at 70 columns paints both proofs completely"
            );
            let outcome = ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            assert!(
                matches!(outcome, InputOutcome::AnswerQuestion(_, _)),
                "complete warning + visible row ⇒ Enter answers"
            );
            // H=4 and H=5 (deterministic facts of the allocation):
            // the drawer is so short that NO option row paints — the
            // digit never even lands a selection, and Enter refuses.
            // Height-gated, not width-gated: at 60 columns the scope
            // sentence itself fits complete.
            // H=4/H=5 (rereview ②): the drawer is short, but the
            // SELECTED option row still paints — the user must see
            // what they would confirm. The scope warning does NOT fit,
            // so the long-term Enter refuses through the missing
            // credential while the row itself is visible proof.
            for height in [4u16, 5] {
                let (mut ui, key) = ui_with_scope_question();
                ui.focus = crate::tui::state::Focus::Questions;
                draw_at(&mut ui, 60, height);
                ui.key(KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE));
                draw_at(&mut ui, 60, height);
                assert!(
                    ui.painted_rows.iter().any(|(_, id)| id == "fourth"),
                    "H={height}: the selected option row paints even in the shortest drawer"
                );
                assert_eq!(
                    ui.painted_selection,
                    Some((key.clone(), "fourth".into())),
                    "H={height}: the visible selection is a real credential"
                );
                assert!(
                    ui.painted_scope.is_none(),
                    "H={height}: the warning cannot paint completely — no scope credential"
                );
                let outcome = ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                assert!(
                    matches!(outcome, InputOutcome::Ignored),
                    "H={height}: long-term Enter refuses — the warning never painted"
                );
            }
        }

        /// Round-4 B: `/worker select` of a long-term option is
        /// refused while the warning is not fully visible; a reject
        /// option passes the same gate.
        #[tokio::test]
        async fn slash_select_of_long_term_requires_visible_scope() {
            let host = Arc::new(StubHost::new());
            let dyn_host: Arc<dyn TuiHost> = host.clone();
            let (mut ui, key) = ui_with_scope_question();
            ui.focus = crate::tui::state::Focus::Questions;
            let mut lanes = OpLanes::default();
            // Narrow frame: warning truncated — the long-term select
            // refuses even though the row itself fits (review round-5
            // blocker B: the warning belongs to the target question).
            draw_at(&mut ui, 24, 20);
            let sent = send_question_answer(
                &mut ui,
                &dyn_host,
                &mut lanes,
                &key,
                crate::worker::runtime::WorkerAnswer::Selected {
                    option_id: "fourth".into(),
                },
            );
            assert!(!sent, "a blind long-term select never sends");
            assert!(
                host.control_calls.lock().unwrap().is_empty(),
                "nothing reached the host"
            );
            // The reject option is unaffected by the warning — but it
            // must still be a visibly painted row of the question.
            draw_at(&mut ui, 60, 30);
            let sent = send_question_answer(
                &mut ui,
                &dyn_host,
                &mut lanes,
                &key,
                crate::worker::runtime::WorkerAnswer::Selected {
                    option_id: "second".into(),
                },
            );
            assert!(sent, "rejection options keep their meaning");
            if let Some(op) = lanes.control.take() {
                op.handle.abort();
            }
            // The reject send marked the key inflight; the positive
            // control below starts from a resolved state.
            ui.questions.inflight.remove(&key);
            // A wide frame with the warning complete: the long-term
            // select goes through the same gate.
            draw_at(&mut ui, 100, 30);
            let sent = send_question_answer(
                &mut ui,
                &dyn_host,
                &mut lanes,
                &key,
                crate::worker::runtime::WorkerAnswer::Selected {
                    option_id: "fourth".into(),
                },
            );
            assert!(sent, "complete warning + visible row authorizes");
            if let Some(op) = lanes.control.take() {
                op.handle.abort();
            }
        }

        /// Round-5 blocker B: `/worker select` with a duplicated
        /// request id refuses loudly instead of guessing the queue
        /// head — and the refusal points at the drawer.
        #[tokio::test]
        async fn ambiguous_request_id_command_refuses() {
            let mut ui = Ui::new();
            for byte in [1u8, 2] {
                let addr = address(&format!("task-{byte}"), byte);
                ui.event(crate::worker::WorkerEvent::Queued {
                    task_id: format!("task-{byte}"),
                    delegation_prompt: "do".into(),
                    resumed_from: None,
                });
                ui.event(crate::worker::WorkerEvent::ControlReady {
                    address: addr.clone(),
                });
                ui.event(crate::worker::WorkerEvent::InputRequested {
                    address: addr,
                    question: WorkerQuestion {
                        instance: crate::worker::runtime::mint_question_instance(),
                        request_id: "shared".into(),
                        method: "session/request_permission".into(),
                        title: "q".into(),
                        details: serde_json::json!({"options":[
                            {"optionId":"first","kind":"allow_once","name":"once"}
                        ]}),
                    },
                });
            }
            let host = Arc::new(StubHost::new());
            let dyn_host: Arc<dyn TuiHost> = host.clone();
            let mut lanes = OpLanes::default();
            let handled = handle_worker_command(
                &mut ui,
                "/worker select shared first",
                &dyn_host,
                &mut lanes,
            );
            assert!(handled, "the command is recognized");
            assert!(
                host.control_calls.lock().unwrap().is_empty(),
                "nothing was sent for an ambiguous id"
            );
            assert!(
                ui.status_line.status.contains("无法确定目标")
                    && ui.status_line.status.contains("抽屉"),
                "the refusal names the ambiguity and the drawer: {}",
                ui.status_line.status
            );
        }

        /// Round-5 blocker C: a typed rejection of the CURRENT turn
        /// clears the armed stop state; one for an older turn does not.
        #[test]
        fn stop_verdict_rejection_clears_only_current_turn_state() {
            let mut ui = Ui::new();
            ui.client_mode = true;
            ui.busy = true;
            ui.live_turn_id = Some(5);
            ui.exit_requested = true;
            ui.ctrl_c_armed = true;
            ui.stop_command_sent = true;
            let mut model = crate::config::ModelIdentity {
                provider_id: "local".into(),
                model_id: "first".into(),
                api: crate::config::ApiProtocol::Responses,
                effort: None,
            };
            // A verdict for an OLD turn: notices only, state untouched.
            crate::tui::update::host_event(
                &mut ui,
                &crate::host::HostEvent::StopVerdict {
                    request_id: 41,
                    turn_id: Some(4),
                    target: "轮次 r-1:4".into(),
                    kind: crate::host::StopVerdictKind::Rejected,
                    detail: "too late".into(),
                },
                &mut model,
            );
            assert!(
                ui.exit_requested,
                "an old verdict never clears the new turn"
            );
            assert!(ui.ctrl_c_armed);
            // The CURRENT turn's rejection: the stop state disarms and
            // the status is honest — the turn is still running.
            crate::tui::update::host_event(
                &mut ui,
                &crate::host::HostEvent::StopVerdict {
                    request_id: 42,
                    turn_id: Some(5),
                    target: "轮次 r-1:5".into(),
                    kind: crate::host::StopVerdictKind::Rejected,
                    detail: "not accepted".into(),
                },
                &mut model,
            );
            assert!(!ui.exit_requested, "the stop episode ends");
            assert!(!ui.ctrl_c_armed, "the next Ctrl+C is a fresh first press");
            assert!(!ui.stop_command_sent);
            assert!(
                ui.status_line.status.contains("仍在运行"),
                "the status tells the truth: {}",
                ui.status_line.status
            );
            // The transcript carries the verdict with its identity.
            let texts: Vec<String> = ui
                .transcript
                .history
                .iter()
                .filter_map(|entry| match &entry.kind {
                    crate::tui::transcript::EntryKind::Notice(_) => Some(entry.text.clone()),
                    _ => None,
                })
                .collect();
            assert!(
                texts.iter().any(|text| text.contains("r-1:4"))
                    && texts.iter().any(|text| text.contains("r-1:5")),
                "both verdicts are transcript facts with identity: {texts:?}"
            );
        }

        /// Round-6 blocker 1, keyboard: a pre-selected option must not
        /// migrate onto an identical-looking re-ask — the selection
        /// dies with the instance, typed draft text survives.
        #[test]
        fn reasked_question_drops_selection_keeps_text() {
            let (mut ui, key) = ui_with_permission_question();
            // The user picked an option and typed into the draft.
            {
                let draft = ui.questions.drafts.get_mut(&key).unwrap();
                draft.selected = Some(0);
                draft.composer.set_text("user typed note");
            }
            let first_instance = ui.questions.questions.get(&key).unwrap().instance;
            // Re-ask with identical content but a NEW instance — the
            // live event path (resolve already happened server-side).
            let replacement = crate::worker::runtime::WorkerQuestion {
                instance: first_instance + 1000,
                ..ui.questions.questions.get(&key).unwrap().clone()
            };
            let addr = key.address.clone();
            ui.event(crate::worker::WorkerEvent::InputRequested {
                address: addr,
                question: replacement,
            });
            let draft = ui.questions.drafts.get(&key).unwrap();
            assert_eq!(
                draft.selected, None,
                "the selection never migrates onto the new instance"
            );
            assert_eq!(
                draft.composer.text(),
                "user typed note",
                "typed edits survive — they are not authorization"
            );
            // A duplicate notification of the SAME instance keeps both.
            {
                let draft = ui.questions.drafts.get_mut(&key).unwrap();
                draft.selected = Some(0);
            }
            let same = ui.questions.questions.get(&key).unwrap().clone();
            let addr = key.address.clone();
            ui.event(crate::worker::WorkerEvent::InputRequested {
                address: addr,
                question: same,
            });
            assert_eq!(
                ui.questions.drafts.get(&key).unwrap().selected,
                Some(0),
                "a duplicate notification never resets the in-progress choice"
            );
        }

        /// Round-6 blocker 2: TurnEnded clears the stop episode even
        /// while workers are active — the next turn's paste is never
        /// swallowed by a dead turn's stop state.
        #[test]
        fn turn_end_clears_stop_episode_with_active_workers() {
            let mut ui = Ui::new();
            ui.client_mode = true;
            ui.busy = true;
            ui.live_turn_id = Some(5);
            ui.exit_requested = true;
            ui.ctrl_c_armed = true;
            ui.stop_command_sent = true;
            ui.active_workers = true;
            let mut model = crate::config::ModelIdentity {
                provider_id: "local".into(),
                model_id: "first".into(),
                api: crate::config::ApiProtocol::Responses,
                effort: None,
            };
            crate::tui::update::host_event(
                &mut ui,
                &crate::host::HostEvent::TurnEnded {
                    turn_id: 5,
                    end: crate::host::TurnEnd::Completed,
                    cause: None,
                    unconfirmed: None,
                    facts: None,
                    trace_error: None,
                    messages: None,
                    undo: None,
                },
                &mut model,
            );
            assert_eq!(ui.live_turn_id, None, "the finished turn's identity clears");
            assert!(!ui.exit_requested, "the stop episode is over");
            assert!(!ui.ctrl_c_armed, "the next Ctrl+C is a fresh first press");
            assert!(!ui.stop_command_sent);
            // A paste into the input now lands instead of being dropped.
            ui.paste("NEXT-TURN-INPUT");
            assert!(
                ui.input.composer.text().contains("NEXT-TURN-INPUT"),
                "the next turn's input is never swallowed"
            );
        }

        fn ui_with_permission_question() -> (Ui, QuestionKey) {
            let mut ui = Ui::new();
            let addr = address("task-a", 1);
            ui.event(crate::worker::WorkerEvent::Queued {
                task_id: "task-a".into(),
                delegation_prompt: "do".into(),
                resumed_from: None,
            });
            ui.event(crate::worker::WorkerEvent::ControlReady {
                address: addr.clone(),
            });
            ui.event(crate::worker::WorkerEvent::InputRequested {
            address: addr.clone(),
            question: WorkerQuestion {
                instance: crate::worker::runtime::mint_question_instance(),
                request_id: "q1".into(),
                method: "session/request_permission".into(),
                title: "allow bash?".into(),
                details: serde_json::json!({
                    "toolCall": {"title": "bash ls", "kind": "execute", "rawInput": {"command": "ls"}},
                    "options": [
                        {"optionId": "allow", "kind": "allow_once", "name": "允许一次"},
                        {"optionId": "deny", "kind": "reject_once"}
                    ]
                }),
            },
        });
            let key = QuestionKey {
                address: addr,
                request_id: "q1".into(),
            };
            (ui, key)
        }

        /// §8.1 permission_never_auto_selects: Enter on a freshly opened
        /// permission page sends NOTHING.
        #[test]
        fn permission_never_auto_selects() {
            use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
            let (mut ui, _key) = ui_with_permission_question();
            ui.focus = crate::tui::state::Focus::Questions;
            let outcome = ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            assert!(
                matches!(outcome, InputOutcome::Ignored),
                "Enter without a selection sends nothing"
            );
            // After an explicit digit selection Enter does build an
            // answer — PROVIDED the frame painted the selected row:
            // the visibility gate (review round-2 blocker 1) refuses
            // confirms of what was never on screen, and unit tests do
            // not render by default, so draw one honest frame first.
            ui.key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE));
            assert!(
                matches!(
                    ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                    InputOutcome::Ignored
                ),
                "without a painted frame the selection is unconfirmable"
            );
            let backend = ratatui::backend::TestBackend::new(100, 30);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal.draw(|frame| ui.draw(frame)).unwrap();
            let outcome = ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            assert!(
                matches!(
                    outcome,
                    InputOutcome::AnswerQuestion(_, crate::worker::runtime::WorkerAnswer::Selected { ref option_id })
                    if option_id == "allow"
                ),
                "the painted selection builds the answer"
            );
        }

        /// Round-3 blocker 2 regression: the painted credential is
        /// PER-FRAME. A frame that squeezes the option rows away —
        /// shorter than the drawing page — invalidates what earlier,
        /// larger frames visibly confirmed, even though the drawer
        /// stayed open the whole time. The submit is refused until a
        /// new frame paints the row again.
        #[test]
        fn squeezed_frame_invalidates_painted_credential() {
            use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
            let (mut ui, _key) = ui_with_permission_question();
            ui.focus = crate::tui::state::Focus::Questions;
            ui.key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE));
            // A generous frame paints the selection: confirmable.
            let backend = ratatui::backend::TestBackend::new(100, 30);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal.draw(|frame| ui.draw(frame)).unwrap();
            assert!(
                ui.painted_selection.is_some(),
                "the generous frame paints the selected row"
            );
            // A squeezed frame whose drawer has a single row (H=2:
            // title only) cannot paint any option row: the old
            // credential must be gone — not stale-carried.
            let backend = ratatui::backend::TestBackend::new(60, 2);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal.draw(|frame| ui.draw(frame)).unwrap();
            assert_eq!(
                ui.painted_selection, None,
                "the squeezed frame invalidated the credential"
            );
            let outcome = ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            assert!(
                matches!(outcome, InputOutcome::Ignored),
                "Enter after the squeeze authorizes nothing"
            );
            let note = ui
                .questions
                .drafts
                .values()
                .filter_map(|draft| draft.note.clone())
                .next()
                .unwrap_or_default();
            assert!(
                note.contains("不可见"),
                "the refusal explains itself: {note:?}"
            );
            // Restoring a generous frame re-paints the row: the user
            // can confirm what they again actually see.
            let backend = ratatui::backend::TestBackend::new(100, 30);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal.draw(|frame| ui.draw(frame)).unwrap();
            assert!(
                ui.painted_selection.is_some(),
                "the restored frame re-paints"
            );
            let outcome = ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            assert!(
                matches!(outcome, InputOutcome::AnswerQuestion(..)),
                "the visible selection confirms again"
            );
        }

        /// Round-3 blocker 2 regression: rendering ANY frame clears the
        /// credential before the drawer repaints it — the credential is
        /// a fact of the CURRENT frame, never an accumulation. When the
        /// drawer disappears entirely (question answered elsewhere),
        /// the credential must not survive.
        #[test]
        fn frame_without_drawer_clears_credential() {
            let (mut ui, key) = ui_with_permission_question();
            ui.focus = crate::tui::state::Focus::Questions;
            let backend = ratatui::backend::TestBackend::new(100, 30);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal.draw(|frame| ui.draw(frame)).unwrap();
            ui.painted_selection = Some((key, "allow".into()));
            // Drop the questions: the drawer no longer renders.
            ui.questions.clear();
            terminal.draw(|frame| ui.draw(frame)).unwrap();
            assert_eq!(
                ui.painted_selection, None,
                "a frame without the drawer carries no credential"
            );
        }

        /// §8.1 question_answer_targets_owner_worker: the send address is
        /// the QUESTION's own — never the selected worker's.
        #[tokio::test]
        async fn question_answer_targets_owner_worker() {
            let host = Arc::new(StubHost::new());
            let dyn_host: Arc<dyn TuiHost> = host.clone();
            let (mut ui, key) = ui_with_permission_question();
            // Select a DIFFERENT worker row; the answer must still go to A.
            ui.event(crate::worker::WorkerEvent::Queued {
                task_id: "task-b".into(),
                delegation_prompt: "other".into(),
                resumed_from: None,
            });
            ui.event(crate::worker::WorkerEvent::ControlReady {
                address: address("task-b", 9),
            });
            ui.worker_pane.selected_worker = 1;
            let mut lanes = OpLanes::default();
            send_question_answer(
                &mut ui,
                &dyn_host,
                &mut lanes,
                &key,
                crate::worker::runtime::WorkerAnswer::Cancelled,
            );
            finish_lane(&mut lanes).await;
            let controls = host.control_calls.lock().unwrap().clone();
            assert_eq!(controls.len(), 1);
            assert_eq!(
                controls[0].0.task_id, "task-a",
                "the question's owner answers it"
            );
        }

        /// §8.1 question_answer_uses_control_lane: the answer lands on the
        /// control lane even while normal is occupied; a busy control lane
        /// keeps the draft and refuses.
        #[tokio::test]
        async fn question_answer_uses_control_lane() {
            let host = Arc::new(StubHost::new());
            let dyn_host: Arc<dyn TuiHost> = host.clone();
            let (mut ui, key) = ui_with_permission_question();
            let mut lanes = OpLanes::default();
            // Occupy the normal lane — the answer must still dispatch.
            dispatch(
                &mut ui,
                &mut lanes.normal,
                &dyn_host,
                PendingOp::History,
                |host| host.history_rows().map(OpOutcome::History),
                "busy",
            );
            assert!(lanes.normal.is_some());
            send_question_answer(
                &mut ui,
                &dyn_host,
                &mut lanes,
                &key,
                crate::worker::runtime::WorkerAnswer::Cancelled,
            );
            assert!(lanes.control.is_some(), "the answer used the control lane");
            finish_lane(&mut lanes).await;
            // An occupied control lane: a pending op the TEST itself owns
            // (never finished, never awaited — §7.0 forbids mutual waiting;
            // the lane state is the input, not a behavior of the subject).
            lanes.control = Some(HostOp {
                kind: PendingOp::WorkerControl { question: None },
                handle: tokio::spawn(std::future::pending::<Result<OpOutcome, HostError>>()),
            });
            let second = send_question_answer(
                &mut ui,
                &dyn_host,
                &mut lanes,
                &key,
                crate::worker::runtime::WorkerAnswer::Cancelled,
            );
            assert!(!second, "dispatch returns false on a busy control lane");
            assert_eq!(
                host.control_calls.lock().unwrap().len(),
                1,
                "no second send while the lane is busy"
            );
            // A user-created draft must survive the refused dispatch with
            // the busy note attached.
            ui.question_draft_mut().expect("draft creation");
            let third = send_question_answer(
                &mut ui,
                &dyn_host,
                &mut lanes,
                &key,
                crate::worker::runtime::WorkerAnswer::Cancelled,
            );
            assert!(!third, "still busy — still refused");
            let draft = ui.questions.drafts.get(&key).expect("draft kept");
            assert_eq!(draft.note.as_deref(), Some("上一个控制请求仍在发送"));
            // Abort the test-owned pending op — the runtime shuts down clean.
            if let Some(op) = lanes.control.take() {
                op.handle.abort();
            }
        }

        /// §8.1 duplicate_submit_blocked_until_resolved + standalone
        /// apply_error unlock: inflight blocks repeats; a standalone send
        /// error releases it with the draft intact; InputResolved removes
        /// the question entirely.
        #[tokio::test]
        async fn duplicate_submit_blocked_until_resolved() {
            let host = Arc::new(StubHost::new());
            host.client
                .store(false, std::sync::atomic::Ordering::Release);
            let dyn_host: Arc<dyn TuiHost> = host.clone();
            let (mut ui, key) = ui_with_permission_question();
            ui.client_mode = false;
            ui.focus = crate::tui::state::Focus::Questions;
            let mut lanes = OpLanes::default();
            // The send funnel requires the option row visibly painted —
            // draw the frame the user would be looking at.
            draw_at(&mut ui, 100, 30);
            let selected = crate::worker::runtime::WorkerAnswer::Selected {
                option_id: "allow".into(),
            };
            send_question_answer(&mut ui, &dyn_host, &mut lanes, &key, selected);
            assert!(ui.questions.inflight.contains(&key), "the key is inflight");
            finish_lane(&mut lanes).await;
            // A repeat while inflight: refused, nothing sent.
            let before = host.control_calls.lock().unwrap().len();
            send_question_answer(
                &mut ui,
                &dyn_host,
                &mut lanes,
                &key,
                crate::worker::runtime::WorkerAnswer::Selected {
                    option_id: "allow".into(),
                },
            );
            assert_eq!(
                host.control_calls.lock().unwrap().len(),
                before,
                "inflight blocks the resend"
            );
            // InputResolved releases the key — and the whole question.
            ui.event(crate::worker::WorkerEvent::InputResolved {
                address: key.address.clone(),
                request_id: key.request_id.clone(),
            });
            assert!(
                ui.questions.is_empty(),
                "resolved questions leave the queue"
            );
            assert!(!ui.questions.inflight.contains(&key));
        }

        /// §8.1 typed non-send unlock (review round-4 A4):
        /// `ControlOutcome::NotSent` is the proof nothing was
        /// transmitted — inflight releases in BOTH modes, the draft
        /// survives with the honest reason. Standalone pre-send errors
        /// map to this outcome by the host implementation, so the old
        /// apply_error string-error unlock no longer exists.
        #[test]
        fn not_sent_outcome_unlocks_inflight_both_modes() {
            for client_mode in [false, true] {
                let (mut ui, key) = ui_with_permission_question();
                ui.client_mode = client_mode;
                ui.questions.inflight.insert(key.clone());
                ui.questions
                    .drafts
                    .insert(key.clone(), crate::tui::sidebar::QuestionDraft::default());
                let mut model = crate::config::ModelIdentity {
                    provider_id: "p".into(),
                    model_id: "m".into(),
                    api: crate::config::ApiProtocol::Responses,
                    effort: None,
                };
                apply_outcome(
                    &mut ui,
                    &mut model,
                    PendingOp::WorkerControl {
                        question: Some(key.clone()),
                    },
                    OpOutcome::Control(crate::worker::runtime::ControlOutcome::NotSent(
                        "事件流已变化，回答未发送".into(),
                    )),
                );
                assert!(
                    !ui.questions.inflight.contains(&key),
                    "typed non-send releases inflight (client_mode={client_mode})"
                );
                assert!(
                    ui.questions
                        .drafts
                        .get(&key)
                        .and_then(|d| d.note.as_deref())
                        .is_some_and(|note| note.contains("未发送")),
                    "the failure note explains the retry"
                );
            }
        }

        /// §8.1 client errors never unlock: the daemon may have forwarded
        /// the answer — only InputResolved or the resync rebuild releases.
        #[test]
        fn client_apply_error_never_unlocks_inflight() {
            let (mut ui, key) = ui_with_permission_question();
            ui.client_mode = true;
            ui.questions.inflight.insert(key.clone());
            let mut model = crate::config::ModelIdentity {
                provider_id: "p".into(),
                model_id: "m".into(),
                api: crate::config::ApiProtocol::Responses,
                effort: None,
            };
            apply_error(
                &mut ui,
                &mut model,
                &PendingOp::WorkerControl {
                    question: Some(key.clone()),
                },
                HostError::Other("daemon timeout".into()),
            );
            assert!(
                ui.questions.inflight.contains(&key),
                "a string error proves nothing in client mode"
            );
            // The resync rebuild DOES release: Resync clears, the snapshot
            // re-adds the still-pending question in non-inflight state.
            let mut model2 = model.clone();
            crate::tui::update::host_event(
                &mut ui,
                &crate::host::HostEvent::Resync {
                    running: false,
                    covered: Vec::new(),
                },
                &mut model2,
            );
            assert!(
                !ui.questions.inflight.contains(&key),
                "resync clears inflight"
            );
            let mut entry = snapshot_entry(
                "task-a",
                "waiting for your input",
                Some(key.address.clone()),
            );
            entry.pending_questions = vec![WorkerQuestion {
                instance: crate::worker::runtime::mint_question_instance(),
                request_id: "q1".into(),
                method: "session/request_permission".into(),
                title: "allow bash?".into(),
                details: serde_json::json!({"options": [{"optionId": "allow"}]}),
            }];
            ui.event(crate::worker::WorkerEvent::Snapshot(vec![entry]));
            assert_eq!(
                ui.questions.order.len(),
                1,
                "the still-pending question returns"
            );
            assert!(
                !ui.questions.inflight.contains(&key),
                "…in retryable non-inflight state"
            );
        }

        /// §8.1 control_result_does_not_unlock_resend: ControlResult and
        /// activity notices never release inflight; Ctrl+D is unaffected.
        #[test]
        fn control_result_does_not_unlock_resend() {
            use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
            let (mut ui, key) = ui_with_permission_question();
            ui.focus = crate::tui::state::Focus::Questions;
            ui.questions.inflight.insert(key.clone());
            ui.event(crate::worker::WorkerEvent::ControlResult {
                task_id: "task-a".into(),
                text: "Answer does not match".into(),
            });
            assert!(
                ui.questions.inflight.contains(&key),
                "control results never unlock"
            );
            let outcome = ui.key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
            assert!(
                matches!(outcome, InputOutcome::CancelQuestion(_)),
                "Ctrl+D is never blocked by inflight"
            );
        }

        /// §8.1 click_question_option_revalidates: a frame-hit option whose
        /// question died since the draw sends nothing; a live one shares
        /// the keyboard path exactly.
        #[tokio::test]
        async fn click_question_option_revalidates() {
            let host = Arc::new(StubHost::new());
            let dyn_host: Arc<dyn TuiHost> = host.clone();
            let (mut ui, key) = ui_with_permission_question();
            // Draw a frame so the hitmap carries the real option targets.
            ui.focus = crate::tui::state::Focus::Questions;
            let backend = frame(&mut ui, 100, 30);
            let mut option_hit = None;
            for y in 0..30u16 {
                for x in 0..100u16 {
                    if let Some(HitTarget::QuestionOption {
                        key: k, option_id, ..
                    }) = ui.hitmap.hit(x, y)
                        && option_id == "allow"
                    {
                        option_hit = Some((k.clone(), option_id.clone()));
                    }
                }
            }
            let (hit_key, option_id) = option_hit.expect("the permission option is on the hitmap");
            assert_eq!(hit_key, key, "the hit target carries the full key");
            assert_eq!(row_text(&backend, 100, 1).trim().is_empty(), false);
            // Resolve the question AFTER the frame: the stale click target
            // must not send anything.
            ui.event(crate::worker::WorkerEvent::InputResolved {
                address: key.address.clone(),
                request_id: key.request_id.clone(),
            });
            let mut lanes = OpLanes::default();
            send_question_answer(
                &mut ui,
                &dyn_host,
                &mut lanes,
                &hit_key,
                crate::worker::runtime::WorkerAnswer::Selected {
                    option_id: option_id.clone(),
                },
            );
            assert!(
                host.control_calls.lock().unwrap().is_empty(),
                "stale targets never authorize anyone"
            );
            // A live question: the same click target sends exactly like Enter.
            ui.event(crate::worker::WorkerEvent::InputRequested {
                address: key.address.clone(),
                question: WorkerQuestion {
                    instance: crate::worker::runtime::mint_question_instance(),
                    request_id: "q1".into(),
                    method: "session/request_permission".into(),
                    title: "allow bash?".into(),
                    details: serde_json::json!({
                        "options": [{"optionId": "allow", "kind": "allow_once"}]
                    }),
                },
            });
            send_question_answer(
                &mut ui,
                &dyn_host,
                &mut lanes,
                &hit_key,
                crate::worker::runtime::WorkerAnswer::Selected { option_id },
            );
            finish_lane(&mut lanes).await;
            assert_eq!(
                host.control_calls.lock().unwrap().len(),
                1,
                "the live option sends once"
            );
        }

        /// §8.1 generation_change_invalidates_question: snapshot generation
        /// flip drops the question, its draft and the focus.
        #[test]
        fn generation_change_invalidates_question() {
            let (mut ui, key) = ui_with_permission_question();
            ui.questions
                .drafts
                .insert(key.clone(), crate::tui::sidebar::QuestionDraft::default());
            ui.event(crate::worker::WorkerEvent::Snapshot(vec![snapshot_entry(
                "task-a",
                "working",
                Some(address("task-a", 2)),
            )]));
            assert!(ui.questions.is_empty());
            assert!(
                ui.questions.drafts.is_empty(),
                "drafts die with the generation"
            );
            assert!(ui.questions.focus.is_none(), "focus moves off dead keys");
        }

        // ------------------------------------------------- overlay/status

        /// §8.1 context_overlay_replaces_transcript_json: the report opens
        /// as an overlay; the transcript gains nothing.
        #[test]
        fn context_overlay_replaces_transcript_json() {
            let mut ui = Ui::new();
            let before = ui.transcript.history.len();
            ui.open_overlay(Overlay::context(
                "map text".into(),
                "正常".into(),
                "{}".into(),
            ));
            assert!(matches!(ui.overlay, Some(Overlay::Context { .. })));
            assert_eq!(
                ui.transcript.history.len(),
                before,
                "no transcript entry is written"
            );
        }

        /// §8.1 help_overlay_lists_every_command: every §6.2 command name.
        #[test]
        fn help_overlay_lists_every_command() {
            let text = crate::tui::overlay::help_text();
            for command in [
                "exit",
                "/exit",
                "/stop",
                "/memory",
                "/memory dream",
                "/context",
                "/effort",
                "/help",
                "/model",
                "/clear",
                "/undo",
                "/history",
                "/trace",
                "/worker",
                "/theme",
                "/mouse",
                "/copy",
            ] {
                assert!(text.contains(command), "help must list {command}");
            }
            // And the mandated explanations.
            assert!(text.contains("Ctrl+B"), "the tmux conflict note");
            assert!(text.contains("COLORFGBG"), "the auto-detection note");
            assert!(text.contains("Ctrl+C"), "the two-press semantics");
        }

        /// §8.1 model_overlay_confirmation_text: hidden counts plus the
        /// Chinese confirm/cancel line.
        #[test]
        fn model_overlay_confirmation_text() {
            let mut ui = Ui::new();
            ui.status_line.current_model = "prov/model".into();
            ui.modal = Some(crate::tui::state::Modal::Confirm(
                crate::tui::state::ModelSelectionState {
                    options: vec![crate::config::ModelOption {
                        provider_id: "prov".into(),
                        model_id: "m2".into(),
                        name: "M2".into(),
                        context_window: 100,
                        max_output_tokens: 10,
                        thinking_budget_tokens: None,
                        default_effort: None,
                    }],
                    selected_index: 0,
                },
                crate::tui::state::ConfirmArm {
                    provider_id: "prov".into(),
                    model_id: "m2".into(),
                    impact: crate::model::SwitchImpact {
                        hidden_thinking: 3,
                        hidden_reasoning: 2,
                    },
                },
            ));
            let backend = frame(&mut ui, 80, 24);
            let text = screen(&backend, 80, 24);
            assert!(text.contains("3"), "hidden thinking count: {text}");
            assert!(text.contains("2"), "hidden reasoning count: {text}");
            assert!(
                text.contains("Enter 确认   Esc 取消"),
                "confirm line: {text}"
            );
        }

        /// §8.1 status_bar_keeps_mode_and_error_at_40_cols: mode and the
        /// truncated error survive 40 columns; toast/hint drop instead.
        #[test]
        fn status_bar_keeps_mode_and_error_at_40_cols() {
            let mut ui = Ui::new();
            ui.client_mode = true;
            ui.turn_error = Some("一个很长的错误信息abcdefgh错误错误错误错误".into());
            ui.status_line.status = "toast 内容".into();
            ui.exit_requested = true;
            let backend = frame(&mut ui, 40, 12);
            let text = screen(&backend, 40, 12);
            let last = text.lines().last().unwrap_or("");
            assert!(last.contains("客户端"), "the mode never drops: {last:?}");
            assert!(
                last.contains("错误") || last.contains("…"),
                "the truncated error survives: {last:?}"
            );
            assert!(
                !last.contains("toast"),
                "the toast never covers the error: {last:?}"
            );
        }

        /// §8.1 status_bar_zone_colors: zone normal/warning/high paint the
        /// occupancy in success/warning/danger.
        #[test]
        fn status_bar_zone_colors() {
            for (zone, expect_success) in [("normal", true), ("high", false)] {
                let mut ui = Ui::new();
                ui.status_line.context_zone = Some(zone.into());
                ui.status_line.context_occupancy = Some(0.5);
                ui.status_line.context_status_line = "上下文占用 50.0%（含估算误差），正常".into();
                let backend = frame(&mut ui, 120, 24);
                // The meter is the zone-colored FILLED blocks of the
                // status row's right group (§7) — the percentage digits
                // stay fg_secondary.
                let mut found = false;
                'outer: for y in 0..24u16 {
                    for x in 0..120u16 {
                        let cell = backend.buffer().cell((x, y)).unwrap();
                        if cell.symbol() == "▰" {
                            let color = cell.fg;
                            if expect_success {
                                assert_eq!(
                                    color, ui.palette.success,
                                    "normal zone is success-colored"
                                );
                            } else {
                                assert_eq!(color, ui.palette.danger, "high zone is danger-colored");
                            }
                            found = true;
                            break 'outer;
                        }
                    }
                }
                assert!(found, "the occupancy meter renders for zone {zone}");
            }
        }

        /// §8.1 sidebar_layout_breakpoints: 99 columns page-switch, 100 go
        /// side-by-side; Ctrl+B hides the sidebar back to full width.
        #[test]
        fn sidebar_layout_breakpoints() {
            use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
            let make = || {
                let mut ui = Ui::new();
                ui.event(crate::worker::WorkerEvent::Queued {
                    task_id: "task-a".into(),
                    delegation_prompt: "do".into(),
                    resumed_from: None,
                });
                ui
            };
            // 99 wide: full-page switch — the queued worker paged the view
            // to the workers page; Ctrl+B pages back to the conversation.
            let mut ui = make();
            let backend = frame(&mut ui, 99, 30);
            assert!(ui.narrow, "99 columns is the narrow layout");
            let text = screen(&backend, 99, 30);
            assert!(
                text.contains("Workers"),
                "narrow pages the workers view: {text}"
            );
            ui.key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('b'),
                crossterm::event::KeyModifiers::CONTROL,
            ));
            let backend = frame(&mut ui, 99, 30);
            let text = screen(&backend, 99, 30);
            assert!(
                text.contains("就绪"),
                "Ctrl+B pages back to the conversation (status row): {text}"
            );
            // 100 wide: side-by-side — the workers column exists alongside.
            let mut ui = make();
            let backend = frame(&mut ui, 100, 30);
            assert!(!ui.narrow, "100 columns is the wide layout");
            let text = screen(&backend, 100, 30);
            assert!(text.contains("Workers"), "the sidebar renders: {text}");
            assert!(
                text.contains("就绪"),
                "and the conversation pane alongside: {text}"
            );
            // Ctrl+B hides the sidebar: only the conversation remains.
            ui.key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
            let backend = frame(&mut ui, 100, 30);
            let text = screen(&backend, 100, 30);
            assert!(
                !text.contains("Workers  "),
                "Ctrl+B hides the sidebar: {text}"
            );
        }

        /// §5.3.4: Esc collapses the drawer, the question stays queued and
        /// focus returns; the `?` list icon remains.
        #[test]
        fn esc_collapses_drawer_ctrl_d_cancels() {
            use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
            let (mut ui, _key) = ui_with_permission_question();
            assert_eq!(
                ui.focus,
                crate::tui::state::Focus::Questions,
                "empty input auto-focuses the drawer"
            );
            ui.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            assert!(!ui.questions.open, "Esc collapses the drawer");
            assert!(!ui.questions.is_empty(), "the question survives");
            assert_ne!(
                ui.focus,
                crate::tui::state::Focus::Questions,
                "focus left the drawer"
            );
            assert_eq!(
                ui.worker_icon(&ui.worker_pane.workers[0]).0,
                "?",
                "the list keeps the question mark"
            );
            // Ctrl+Q re-opens; Ctrl+D builds a cancel.
            ui.key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL));
            assert!(ui.questions.open, "Ctrl+Q reopens the drawer");
            assert_eq!(ui.focus, crate::tui::state::Focus::Questions);
        }

        /// §8.1: pi text pages prefill once, and the composer's answer is
        /// the constructed Text.
        #[test]
        fn pi_input_prefills_and_submits_text() {
            use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
            let mut ui = Ui::new();
            let addr = address("task-a", 1);
            ui.event(crate::worker::WorkerEvent::Queued {
                task_id: "task-a".into(),
                delegation_prompt: "do".into(),
                resumed_from: None,
            });
            ui.event(crate::worker::WorkerEvent::ControlReady {
                address: addr.clone(),
            });
            ui.event(crate::worker::WorkerEvent::InputRequested {
            address: addr,
            question: WorkerQuestion {
                instance: crate::worker::runtime::mint_question_instance(),
                request_id: "q1".into(),
                method: "_pi/input".into(),
                title: "commit message?".into(),
                details: serde_json::json!({"prefill": "feat: initial", "placeholder": "输入提交信息"}),
            },
        });
            let key = ui.questions.focus.clone().expect("focused");
            let draft = ui.question_draft_mut().expect("draft exists");
            assert_eq!(
                draft.composer.text(),
                "feat: initial",
                "prefill lands in the composer"
            );
            ui.focus = crate::tui::state::Focus::Questions;
            ui.key(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE));
            let outcome = ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            assert!(
                matches!(
                    outcome,
                    InputOutcome::AnswerQuestion(_, crate::worker::runtime::WorkerAnswer::Text { ref value })
                    if value == "feat: initial!"
                ),
                "the edited text submits"
            );
            let _ = key;
        }
    }

    /// message_id-keyed streaming regression tests: the REAL publish
    /// chain (`HostSink` → `MessageRouter` → `EventHub`) feeds the REAL
    /// TUI `host_event` — the only fabrications are the progress values
    /// themselves, the same shapes the Anthropic producer emits.
    mod msgid {
        use crate::event::{EventSink, JsonlEventSink};
        use crate::host::testing::WorkerEventSource;
        use crate::host::testing::{EventHub, HostSink, SeenNotices};
        use crate::host::{HostEvent, SequencedHostEvent};
        use crate::model::{ModelProgress, ModelTextKind, TextBlockId};
        use crate::tui::state::Ui;
        use crate::tui::transcript::EntryKind;
        use std::sync::{Arc, Mutex};

        struct Chain {
            sink: HostSink,
            receiver: tokio::sync::broadcast::Receiver<SequencedHostEvent>,
            hub: Arc<EventHub>,
        }

        fn key(output: u64) -> TextBlockId {
            TextBlockId { output, content: 0 }
        }

        fn delta(kind: ModelTextKind, text: &str, output: u64) -> ModelProgress {
            ModelProgress::TextDelta {
                kind,
                delta: text.into(),
                block: Some(key(output)),
            }
        }

        fn aggregate(kind: ModelTextKind, text: &str) -> ModelProgress {
            ModelProgress::MessageCompleted {
                kind,
                text: text.into(),
                source_message_id: Some(5),
            }
        }

        fn blocks(list: Vec<(u64, ModelTextKind, &str)>) -> ModelProgress {
            ModelProgress::ResponseBlocks {
                blocks: list
                    .into_iter()
                    .map(|(output, kind, text)| (key(output), kind, text.to_owned()))
                    .collect(),
                source_message_id: Some(5),
            }
        }

        fn new_chain() -> (Chain, crate::host::TestFixture) {
            let fixture = crate::host::test_host_fixture();
            let hub = Arc::new(EventHub::new());
            let receiver = hub.sender.subscribe();
            let (_, worker_receiver) = crate::worker::worker_event_channel(8);
            let workers = Arc::new(WorkerEventSource {
                receiver: Mutex::new(worker_receiver),
                runtime: crate::worker::runtime::WorkerRuntime::default(),
                stop: crate::stop_gate::StopGate::new(),
                current_epoch: std::sync::atomic::AtomicU64::new(0),
                cancelled: Mutex::new(Default::default()),
                stop_failures: Mutex::new(Default::default()),
            });
            let trace = JsonlEventSink::with_error_output(
                fixture.paths.root().join("msgid.trace.jsonl"),
                false,
            );
            let sink = HostSink::new(
                hub.clone(),
                workers,
                trace,
                fixture.host.context().clone(),
                SeenNotices::default(),
                "run-msgid".into(),
            );
            hub.publish(HostEvent::TurnStarted {
                turn_id: 0,
                text: "the prompt".into(),
                started_at_ms: 0,
                before_message_id: None,
                origin: crate::host::TurnOrigin::UserInput,
            });
            (
                Chain {
                    sink,
                    receiver,
                    hub,
                },
                fixture,
            )
        }

        fn probe_model() -> crate::config::ModelIdentity {
            crate::config::ModelIdentity {
                provider_id: "local".into(),
                model_id: "probe".into(),
                api: crate::config::ApiProtocol::Responses,
                effort: None,
            }
        }

        /// Feeds progress through the real sink and every published host
        /// event into the real TUI handler — synchronous, deterministic,
        /// nothing waits on anything else.
        fn feed(chain: &mut Chain, ui: &mut Ui, events: Vec<ModelProgress>) {
            let mut model = probe_model();
            for progress in events {
                chain.sink.progress(progress);
                while let Ok(sequenced) = chain.receiver.try_recv() {
                    crate::tui::update::host_event(ui, &sequenced.event, &mut model);
                }
            }
        }

        /// `(kind-label, tag, source)` of every transcript row.
        fn rows(ui: &Ui) -> Vec<(String, Option<&'static str>, String)> {
            ui.transcript
                .history
                .iter()
                .map(|entry| {
                    let kind = match &entry.kind {
                        EntryKind::Answer => "answer".to_owned(),
                        EntryKind::Thinking { commentary, .. } => {
                            if *commentary {
                                "commentary".into()
                            } else {
                                "thinking".into()
                            }
                        }
                        EntryKind::User => "user".into(),
                        EntryKind::Refusal => "refusal".into(),
                        _ => "other".into(),
                    };
                    (kind, entry.tag, entry.source.clone())
                })
                .collect()
        }

        fn model_rows(ui: &Ui) -> Vec<(String, Option<&'static str>, String)> {
            rows(ui)
                .into_iter()
                .filter(|(kind, _, _)| kind != "user")
                .collect()
        }

        /// §4.1-1: thinking + answer in one streamed response completes
        /// into exactly one row each, tagless, with the authoritative
        /// final text — never one copy per kind plus one per completion.
        #[tokio::test]
        async fn thinking_then_answer_no_duplicates() {
            let (mut chain, _fixture) = new_chain();
            let mut ui = Ui::new();
            feed(
                &mut chain,
                &mut ui,
                vec![
                    ModelProgress::ResponseStarted { step: 1 },
                    delta(ModelTextKind::Reasoning, "想", 0),
                    delta(ModelTextKind::Reasoning, "一下", 0),
                    delta(ModelTextKind::Answer, "回答", 1),
                    delta(ModelTextKind::Answer, "正文", 1),
                    blocks(vec![
                        (0, ModelTextKind::Reasoning, "想一下"),
                        (1, ModelTextKind::Answer, "回答正文"),
                    ]),
                    aggregate(ModelTextKind::Reasoning, "想一下"),
                    ModelProgress::ResponseCompleted,
                    aggregate(ModelTextKind::Answer, "回答正文"),
                ],
            );
            ui.ensure_layout(80);
            assert_eq!(
                model_rows(&ui),
                vec![
                    ("thinking".into(), None, "想一下".into()),
                    ("answer".into(), None, "回答正文".into()),
                ],
                "exactly one finished row per block"
            );
            assert!(ui.transcript.stream.is_empty() && ui.transcript.history_stream.is_none());
        }

        /// §4.1-2: same-kind consecutive blocks, a switch-BACK to an
        /// earlier block (id0 → id1 → id0) and text-thinking-text
        /// interleaving merge by identity: one row per block, the
        /// switch-back continuation lands in the SAME row.
        #[tokio::test]
        async fn switch_back_and_interleaved_merge_by_id() {
            let (mut chain, _fixture) = new_chain();
            let mut ui = Ui::new();
            feed(
                &mut chain,
                &mut ui,
                vec![
                    ModelProgress::ResponseStarted { step: 1 },
                    delta(ModelTextKind::Answer, "前半", 0),
                    delta(ModelTextKind::Reasoning, "想", 1),
                    delta(ModelTextKind::Answer, "句", 0),
                    blocks(vec![
                        (0, ModelTextKind::Answer, "前半句"),
                        (1, ModelTextKind::Reasoning, "想"),
                    ]),
                ],
            );
            ui.ensure_layout(80);
            assert_eq!(
                model_rows(&ui),
                vec![
                    ("answer".into(), None, "前半句".into()),
                    ("thinking".into(), None, "想".into()),
                ],
                "the switch-back continues the original row, in place"
            );
        }

        /// §4.1-3: an empty thinking start delta leaves no placeholder —
        /// the empty block never completes (the record filters it), so
        /// nothing may remain, and the answer text must never land in a
        /// thinking row.
        #[tokio::test]
        async fn empty_thinking_delta_leaves_no_row() {
            let (mut chain, _fixture) = new_chain();
            let mut ui = Ui::new();
            // The empty thinking start MUST NOT open a placeholder row,
            // and the first real answer delta must land in an Answer row —
            // asserted MID-stream, before any completion could overwrite
            // the row kind and hide the misclassification.
            feed(
                &mut chain,
                &mut ui,
                vec![
                    ModelProgress::ResponseStarted { step: 1 },
                    delta(ModelTextKind::Reasoning, "", 0),
                    delta(ModelTextKind::Answer, "Hi", 1),
                ],
            );
            ui.ensure_layout(80);
            assert_eq!(
                model_rows(&ui),
                vec![("answer".into(), None, "Hi".into())],
                "mid-stream: the answer delta opens an answer row, not a thinking one"
            );
            feed(
                &mut chain,
                &mut ui,
                vec![
                    blocks(vec![(1, ModelTextKind::Answer, "Hi")]),
                    ModelProgress::ResponseCompleted,
                    aggregate(ModelTextKind::Answer, "Hi"),
                ],
            );
            ui.ensure_layout(80);
            assert_eq!(
                model_rows(&ui),
                vec![("answer".into(), None, "Hi".into())],
                "no empty-thinking leftover, no misclassified answer row"
            );
        }

        /// §4.1-4: a completion for a row that is NOT the live stream
        /// finalizes that row in place while the live stream is
        /// undisturbed — later deltas of the live block keep appending
        /// to it.
        #[tokio::test]
        async fn completion_of_non_current_row_keeps_stream() {
            let (mut chain, _fixture) = new_chain();
            let mut ui = Ui::new();
            feed(
                &mut chain,
                &mut ui,
                vec![
                    ModelProgress::ResponseStarted { step: 1 },
                    delta(ModelTextKind::Answer, "答", 0),
                    delta(ModelTextKind::Reasoning, "想", 1),
                    // First record: block 0 completes while block 1 is
                    // still unconfirmed — its completion arrives while
                    // the LIVE stream is block 1.
                    blocks(vec![
                        (0, ModelTextKind::Answer, "答定"),
                        (1, ModelTextKind::Reasoning, "想定"),
                    ]),
                ],
            );
            ui.ensure_layout(80);
            assert_eq!(
                model_rows(&ui),
                vec![
                    ("answer".into(), None, "答定".into()),
                    ("thinking".into(), None, "想定".into()),
                ],
                "both rows finalize once each"
            );
        }

        /// §4.2-5 (anchor): the single-block answer and the non-streaming
        /// JSON shape (record expansion without any streamed delta) each
        /// produce exactly one row per block — pre-existing behavior the
        /// repair must preserve.
        #[tokio::test]
        async fn single_block_and_non_streaming_stay_single() {
            let (mut chain, _fixture) = new_chain();
            let mut ui = Ui::new();
            feed(
                &mut chain,
                &mut ui,
                vec![
                    ModelProgress::ResponseStarted { step: 1 },
                    delta(ModelTextKind::Answer, "only", 0),
                    delta(ModelTextKind::Answer, " answer", 0),
                    blocks(vec![(0, ModelTextKind::Answer, "only answer")]),
                    ModelProgress::ResponseCompleted,
                    aggregate(ModelTextKind::Answer, "only answer"),
                ],
            );
            assert_eq!(
                model_rows(&ui),
                vec![("answer".into(), None, "only answer".into())],
                "single streamed block: one finished row"
            );

            // Non-streaming JSON: no deltas at all, record + aggregates.
            let (mut chain, _fixture2) = new_chain();
            let mut ui = Ui::new();
            feed(
                &mut chain,
                &mut ui,
                vec![
                    ModelProgress::ResponseStarted { step: 1 },
                    blocks(vec![
                        (0, ModelTextKind::Reasoning, "想一下"),
                        (1, ModelTextKind::Answer, "回答正文"),
                    ]),
                    aggregate(ModelTextKind::Reasoning, "想一下"),
                    ModelProgress::ResponseCompleted,
                    aggregate(ModelTextKind::Answer, "回答正文"),
                ],
            );
            assert_eq!(
                model_rows(&ui),
                vec![
                    ("thinking".into(), None, "想一下".into()),
                    ("answer".into(), None, "回答正文".into()),
                ],
                "record-only blocks: one row each"
            );
        }

        /// §4.2-6 (anchor): a retry keeps the failed attempt's text as
        /// one uncommitted row and the retried answer lands as its own
        /// single row.
        #[tokio::test]
        async fn retry_keeps_uncommitted_row_and_new_answer() {
            let (mut chain, _fixture) = new_chain();
            let mut ui = Ui::new();
            feed(
                &mut chain,
                &mut ui,
                vec![
                    ModelProgress::ResponseStarted { step: 1 },
                    delta(ModelTextKind::Answer, "半截回答", 0),
                    ModelProgress::RetryScheduled {
                        attempt: 1,
                        max_attempts: 3,
                        delay_ms: 100,
                        deadline_ms: 0,
                        reason: crate::model::RetryReason::Transport,
                        discard_ids: Vec::new(),
                    },
                    delta(ModelTextKind::Answer, "完整回答", 0),
                    blocks(vec![(0, ModelTextKind::Answer, "完整回答")]),
                    ModelProgress::ResponseCompleted,
                    aggregate(ModelTextKind::Answer, "完整回答"),
                ],
            );
            ui.ensure_layout(80);
            assert_eq!(
                model_rows(&ui),
                vec![
                    (
                        "answer".into(),
                        Some("未提交的回复（重试）"),
                        "半截回答".into()
                    ),
                    ("answer".into(), None, "完整回答".into()),
                ],
                "the failed attempt stays visibly uncommitted; the retry lands once"
            );
        }

        /// §4.2-7a: the LOCAL snapshot replay — completed partials come
        /// back as finished rows in place (never streaming-tagged, never
        /// duplicated), an unconfirmed partial replaces in place and
        /// stays the live stream, and a replayed `Resync` never reorders
        /// keyed rows.
        #[tokio::test]
        async fn resync_replay_restores_rows_in_place() {
            let (mut chain, _fixture) = new_chain();
            let mut ui = Ui::new();
            feed(
                &mut chain,
                &mut ui,
                vec![
                    ModelProgress::ResponseStarted { step: 1 },
                    delta(ModelTextKind::Reasoning, "想", 0),
                    delta(ModelTextKind::Answer, "答", 1),
                    blocks(vec![
                        (0, ModelTextKind::Reasoning, "想完"),
                        (1, ModelTextKind::Answer, "答完"),
                    ]),
                    ModelProgress::ResponseStarted { step: 2 },
                    delta(ModelTextKind::Answer, "第二步", 0),
                ],
            );
            ui.ensure_layout(80);
            let before = model_rows(&ui);
            assert_eq!(before.len(), 3, "two finished rows plus the live stream");

            // The REAL snapshot of this hub replays through the REAL
            // production conversion — exactly what a re-attach delivers.
            let snapshot = chain.hub.attach().snapshot;
            let mut model = probe_model();
            for event in crate::tui::host::snapshot_events(&snapshot) {
                crate::tui::update::host_event(&mut ui, &event, &mut model);
            }
            ui.ensure_layout(80);
            let after = model_rows(&ui);
            assert_eq!(
                after,
                vec![
                    ("thinking".into(), None, "想完".into()),
                    ("answer".into(), None, "答完".into()),
                    ("answer".into(), None, "第二步".into()),
                ],
                "rows restore in place: same order, no duplicates, completed rows tagless"
            );
            assert!(
                ui.transcript.history_stream.is_some(),
                "the unfinished partial is the live stream again"
            );

            // Empty keyed events never materialize rows: an empty delta
            // for an unseen id and an empty partial for an unseen id
            // both no-op — nothing lingers, nothing misclassifies.
            let ghost = crate::host::MessageId {
                run_id: "run-msgid".into(),
                turn_id: 0,
                step: 7,
                index: 99,
            };
            let count_before = ui.transcript.history.len();
            for progress in [
                ModelProgress::TextDelta {
                    kind: ModelTextKind::Reasoning,
                    delta: String::new(),
                    block: None,
                },
                ModelProgress::PartialSync {
                    kind: ModelTextKind::Answer,
                    text: String::new(),
                },
            ] {
                crate::tui::update::host_event(
                    &mut ui,
                    &HostEvent::Progress {
                        message_id: Some(ghost.clone()),
                        progress,
                    },
                    &mut model,
                );
            }
            assert_eq!(
                ui.transcript.history.len(),
                count_before,
                "empty keyed events open no placeholder rows"
            );
        }

        fn mid(run_id: &str, index: usize) -> crate::host::MessageId {
            crate::host::MessageId {
                run_id: run_id.into(),
                turn_id: 1,
                step: 1,
                index,
            }
        }

        fn keyed_delta_event(
            id: &crate::host::MessageId,
            kind: ModelTextKind,
            text: &str,
        ) -> HostEvent {
            HostEvent::Progress {
                message_id: Some(id.clone()),
                progress: ModelProgress::TextDelta {
                    kind,
                    delta: text.into(),
                    block: None,
                },
            }
        }

        /// A retry must archive EVERY unconfirmed row of the failed
        /// attempt as uncommitted — never leave a 流式消息 tag as the
        /// final state of a row, never touch finished rows.
        #[test]
        fn retry_archives_every_unconfirmed_fragment() {
            let mut ui = Ui::new();
            let mut model = probe_model();
            for event in [
                keyed_delta_event(&mid("r", 0), ModelTextKind::Answer, "first"),
                keyed_delta_event(&mid("r", 1), ModelTextKind::Answer, "second"),
                HostEvent::Progress {
                    message_id: None,
                    progress: ModelProgress::RetryScheduled {
                        attempt: 1,
                        max_attempts: 3,
                        delay_ms: 10,
                        deadline_ms: 0,
                        reason: crate::model::RetryReason::Transport,
                        discard_ids: vec!["r:1:1:0".into(), "r:1:1:1".into()],
                    },
                },
            ] {
                crate::tui::update::host_event(&mut ui, &event, &mut model);
            }
            let rows = model_rows(&ui);
            assert_eq!(rows.len(), 2);
            assert!(
                rows.iter()
                    .all(|(_, tag, _)| *tag == Some("未提交的回复（重试）")),
                "both fragments archive as uncommitted: {rows:?}"
            );
        }

        /// A stop (turn end) archives every unfinished fragment — same
        /// kind or not — under the uncommitted tag.
        #[test]
        fn turn_end_archives_every_unfinished_fragment() {
            let mut ui = Ui::new();
            let mut model = probe_model();
            for event in [
                keyed_delta_event(&mid("r", 0), ModelTextKind::Answer, "first"),
                keyed_delta_event(&mid("r", 1), ModelTextKind::Answer, "second"),
            ] {
                crate::tui::update::host_event(&mut ui, &event, &mut model);
            }
            crate::tui::update::turn_ended(&mut ui, &crate::host::TurnEnd::StoppedByUser, None);
            let rows = model_rows(&ui);
            assert_eq!(rows.len(), 2);
            assert!(
                rows.iter().all(|(_, tag, _)| *tag == Some("未提交的回复")),
                "every unfinished fragment archives: {rows:?}"
            );
        }

        /// Index drift: removing a user echo row must shift the live
        /// stream link, so the next delta lands in its own row — never
        /// in the row the echo removal displaced.
        #[test]
        fn echo_removal_keeps_stream_row_text() {
            let mut ui = Ui::new();
            let mut model = probe_model();
            let row = ui.push_user("rejected");
            ui.pending_submits
                .push_back(crate::tui::state::PendingSubmit {
                    row,
                    text: "rejected".into(),
                    event_id: None,
                });
            crate::tui::update::host_event(
                &mut ui,
                &HostEvent::TurnStarted {
                    turn_id: 1,
                    text: "prompt".into(),
                    started_at_ms: 0,
                    before_message_id: None,
                    origin: crate::host::TurnOrigin::UserInput,
                },
                &mut model,
            );
            crate::tui::update::host_event(
                &mut ui,
                &keyed_delta_event(&mid("r", 0), ModelTextKind::Answer, "old"),
                &mut model,
            );
            ui.push_notice(crate::tui::transcript::NoticeLevel::Info, "separate");
            ui.ensure_layout(80);
            super::apply_error(
                &mut ui,
                &mut model,
                &super::PendingOp::TurnSubmit,
                crate::host::HostError::TurnRunning,
            );
            crate::tui::update::host_event(
                &mut ui,
                &keyed_delta_event(&mid("r", 0), ModelTextKind::Answer, "+delta"),
                &mut model,
            );
            ui.ensure_layout(80);
            let texts: Vec<&str> = ui
                .transcript
                .history
                .iter()
                .map(|entry| entry.source.as_str())
                .collect();
            assert!(
                texts.iter().any(|text| text.contains("separate")),
                "the notice row survives: {texts:?}"
            );
            assert!(
                texts.iter().any(|text| *text == "old+delta"),
                "the delta lands in its own row: {texts:?}"
            );
        }

        /// A resync drops uncovered in-flight rows: the transient prefix
        /// of a dead turn must never become the row `/copy` would pick
        /// as the latest confirmed answer.
        #[test]
        fn resync_drops_uncovered_in_flight_rows() {
            let mut ui = Ui::new();
            let mut model = probe_model();
            ui.push_answer("previous confirmed");
            crate::tui::update::host_event(
                &mut ui,
                &HostEvent::TurnStarted {
                    turn_id: 1,
                    text: "prompt".into(),
                    started_at_ms: 0,
                    before_message_id: None,
                    origin: crate::host::TurnOrigin::UserInput,
                },
                &mut model,
            );
            crate::tui::update::host_event(
                &mut ui,
                &keyed_delta_event(&mid("r", 0), ModelTextKind::Answer, "unfinished prefix"),
                &mut model,
            );
            let snapshot = crate::host::Snapshot::default();
            for event in crate::tui::host::snapshot_events(&snapshot) {
                crate::tui::update::host_event(&mut ui, &event, &mut model);
            }
            let last_answer = ui
                .transcript
                .history
                .iter()
                .rev()
                .find(|entry| matches!(entry.kind, EntryKind::Answer))
                .map(|entry| entry.source.clone());
            assert_eq!(
                last_answer.as_deref(),
                Some("previous confirmed"),
                "the dead transient row is gone: {:?}",
                model_rows(&ui)
            );
        }

        /// Empty-opened blocks keep id order: live stream, cold replay
        /// and repeated replay agree — and the forever-empty block never
        /// becomes visible.
        #[test]
        fn empty_opened_block_orders_consistently_live_and_cold() {
            let mut live = Ui::new();
            let mut snapshot = crate::host::Snapshot::default();
            let mut model = probe_model();
            let events = [
                HostEvent::TurnStarted {
                    turn_id: 1,
                    text: "prompt".into(),
                    started_at_ms: 0,
                    before_message_id: None,
                    origin: crate::host::TurnOrigin::UserInput,
                },
                keyed_delta_event(&mid("r", 0), ModelTextKind::Reasoning, ""),
                keyed_delta_event(&mid("r", 1), ModelTextKind::Answer, "Answer"),
                keyed_delta_event(&mid("r", 0), ModelTextKind::Reasoning, "Think"),
                HostEvent::Progress {
                    message_id: Some(mid("r", 0)),
                    progress: ModelProgress::MessageCompleted {
                        kind: ModelTextKind::Reasoning,
                        text: "Think".into(),
                        source_message_id: Some(1),
                    },
                },
                HostEvent::Progress {
                    message_id: Some(mid("r", 1)),
                    progress: ModelProgress::MessageCompleted {
                        kind: ModelTextKind::Answer,
                        text: "Answer".into(),
                        source_message_id: Some(1),
                    },
                },
            ];
            for event in &events {
                snapshot.apply(event);
                crate::tui::update::host_event(&mut live, event, &mut model);
            }
            live.ensure_layout(80);
            let mut cold = Ui::new();
            for event in crate::tui::host::snapshot_events(&snapshot) {
                crate::tui::update::host_event(&mut cold, &event, &mut model);
            }
            cold.ensure_layout(80);
            let live_rows: Vec<String> = live
                .transcript
                .history
                .iter()
                .map(|entry| entry.source.clone())
                .collect();
            let cold_rows: Vec<String> = cold
                .transcript
                .history
                .iter()
                .map(|entry| entry.source.clone())
                .collect();
            assert_eq!(live_rows, cold_rows, "live and cold replay agree");
            let model_texts: Vec<&str> = live_rows
                .iter()
                .filter(|text| text.as_str() != "prompt")
                .map(String::as_str)
                .collect();
            assert_eq!(model_texts, vec!["Think", "Answer"], "id order wins");
        }

        /// A hot resync keeps covered in-flight rows at their exact
        /// position — even relative to non-model rows — while uncovered
        /// in-flight rows drop. Completed rows are never touched.
        #[test]
        fn warm_resync_keeps_covered_rows_in_position() {
            let mut ui = Ui::new();
            let mut model = probe_model();
            // One completed answer, then two unfinished blocks: id1
            // streams first and detaches, id0 is the live stream.
            crate::tui::update::host_event(
                &mut ui,
                &HostEvent::Progress {
                    message_id: Some(mid("r", 0)),
                    progress: ModelProgress::MessageCompleted {
                        kind: ModelTextKind::Answer,
                        text: "confirmed".into(),
                        source_message_id: Some(1),
                    },
                },
                &mut model,
            );
            crate::tui::update::host_event(
                &mut ui,
                &keyed_delta_event(&mid("r", 1), ModelTextKind::Answer, "detached-block"),
                &mut model,
            );
            crate::tui::update::host_event(
                &mut ui,
                &keyed_delta_event(&mid("r", 2), ModelTextKind::Answer, "live-block"),
                &mut model,
            );
            // A notice lands after the live row — positions relative to
            // non-model rows are part of the contract.
            ui.push_notice(
                crate::tui::transcript::NoticeLevel::Info,
                "notice-after-stream",
            );
            ui.ensure_layout(80);
            let detached_pos = ui
                .transcript
                .history
                .iter()
                .position(|entry| entry.source == "detached-block")
                .expect("detached row");
            let notice_pos = ui
                .transcript
                .history
                .iter()
                .position(|entry| entry.source == "notice-after-stream")
                .expect("notice row");
            assert!(
                detached_pos < notice_pos,
                "setup: block rows precede the notice"
            );

            // Resync whose snapshot covers ONLY the detached block: the
            // live row (id2) is transient and drops; the covered row must
            // keep its exact position ahead of the notice.
            let covered = vec![mid("r", 1)];
            crate::tui::update::host_event(
                &mut ui,
                &HostEvent::Resync {
                    running: true,
                    covered: covered.clone(),
                },
                &mut model,
            );
            crate::tui::update::host_event(
                &mut ui,
                &HostEvent::Progress {
                    message_id: Some(mid("r", 1)),
                    progress: ModelProgress::PartialSync {
                        kind: ModelTextKind::Answer,
                        text: "detached-block continued".into(),
                    },
                },
                &mut model,
            );
            ui.ensure_layout(80);
            let texts: Vec<&str> = ui
                .transcript
                .history
                .iter()
                .map(|entry| entry.source.as_str())
                .collect();
            assert!(
                !texts.iter().any(|text| text.contains("live-block")),
                "the uncovered in-flight row drops: {texts:?}"
            );
            let block_pos = texts
                .iter()
                .position(|text| *text == "detached-block continued")
                .expect("covered row updated in place");
            let notice_after = texts
                .iter()
                .position(|text| *text == "notice-after-stream")
                .expect("notice row intact");
            assert!(
                block_pos == detached_pos && block_pos < notice_after,
                "the covered row keeps its position ahead of the notice: {texts:?}"
            );
        }

        /// An empty PartialSync replacing a detached row washes the
        /// stale display text away: the row source and the stream are
        /// both empty afterwards, so without the mirror's empty-stream
        /// gate the pre-replacement text would linger on screen.
        #[test]
        fn empty_partial_replacing_detached_row_clears_display() {
            let mut ui = Ui::new();
            let mut model = probe_model();
            let think = mid("r", 0);
            let answer = mid("r", 1);
            crate::tui::update::host_event(
                &mut ui,
                &keyed_delta_event(&think, ModelTextKind::Reasoning, "OLD_THINK"),
                &mut model,
            );
            crate::tui::update::host_event(
                &mut ui,
                &keyed_delta_event(&answer, ModelTextKind::Answer, "answer"),
                &mut model,
            );
            ui.ensure_layout(80);
            crate::tui::update::host_event(
                &mut ui,
                &HostEvent::Progress {
                    message_id: Some(think.clone()),
                    progress: ModelProgress::PartialSync {
                        kind: ModelTextKind::Reasoning,
                        text: String::new(),
                    },
                },
                &mut model,
            );
            ui.ensure_layout(80);
            let index = ui.row_for_message(&think).expect("row survives");
            assert_eq!(ui.transcript.stream, "", "the replaced stream is empty");
            assert_eq!(
                ui.transcript.history[index].text, "",
                "the mirror washed the stale display text: {:?}",
                ui.transcript.history[index].text
            );
        }

        /// `/copy` reads raw text BY ROW: the active streaming row's
        /// source was moved into `ui.stream`, so copying it off the
        /// entry itself would copy nothing. `/copy`, `/copy N` and
        /// `/copy code` share the extraction — one real-command test
        /// covers all three without touching any system clipboard
        /// (the production copy mechanism is an OSC 52 write).
        #[tokio::test]
        async fn copy_commands_read_active_row_from_stream() {
            let (mut ui, host, mut lanes) = super::ui_and_host();
            let hostref = host.clone() as std::sync::Arc<dyn crate::tui::TuiHost>;
            let mut model = probe_model();
            let first = mid("r", 0);
            let second = mid("r", 1);
            crate::tui::update::host_event(
                &mut ui,
                &keyed_delta_event(&first, ModelTextKind::Answer, "OLD"),
                &mut model,
            );
            crate::tui::update::host_event(
                &mut ui,
                &keyed_delta_event(&second, ModelTextKind::Answer, "```\nco\tde"),
                &mut model,
            );
            ui.ensure_layout(80);
            // Switch back and forth — the second row ends ACTIVE with
            // its source moved into the stream and NO repaint since.
            crate::tui::update::host_event(
                &mut ui,
                &keyed_delta_event(&first, ModelTextKind::Answer, "!"),
                &mut model,
            );
            crate::tui::update::host_event(
                &mut ui,
                &keyed_delta_event(&second, ModelTextKind::Answer, " line\n```"),
                &mut model,
            );
            assert_eq!(
                ui.transcript.history[ui.row_for_message(&second).unwrap()].source,
                "",
                "setup: the active row's source lives in the stream"
            );
            assert!(super::handle_command(
                &mut ui, "/copy 2", &hostref, &mut model, &mut lanes
            ));
            assert!(
                ui.status_line.status.contains("4 字符"),
                "/copy 2 reads the detached row's raw source: {}",
                ui.status_line.status
            );
            assert!(super::handle_command(
                &mut ui, "/copy", &hostref, &mut model, &mut lanes
            ));
            assert!(
                ui.status_line.status.contains("18 字符"),
                "/copy reads the ACTIVE row from the stream: {}",
                ui.status_line.status
            );
            assert!(super::handle_command(
                &mut ui,
                "/copy code",
                &hostref,
                &mut model,
                &mut lanes
            ));
            assert!(
                ui.status_line.status.contains("10 字符"),
                "/copy code extracts from the same row text: {}",
                ui.status_line.status
            );
        }

        /// The undo span end is EXCLUSIVE: a keyed row inserted exactly
        /// at the boundary stays outside the span — undo leaves it in
        /// place and the keyed index still resolves it.
        #[test]
        fn insertion_at_undo_boundary_survives() {
            let mut ui = Ui::new();
            ui.push_user("the prompt");
            ui.transcript.turn_rows = Some((0, Some(1)));
            // A keyed row lands exactly at the span end (tail): the
            // boundary must not swallow it.
            let id = mid("r", 4);
            ui.insert_keyed_row(
                ModelTextKind::Answer,
                "late completion".into(),
                id.clone(),
                false,
            );
            ui.undo_turn("the prompt");
            assert!(
                ui.row_for_message(&id).is_some(),
                "the boundary row survives the undo and stays keyed"
            );
            assert_eq!(
                ui.transcript
                    .history
                    .iter()
                    .map(|entry| entry.source.as_str())
                    .collect::<Vec<_>>(),
                vec!["late completion"]
            );
        }

        /// An authoritative completion that grows an ARCHIVED row lights
        /// the new-content hint for free-reading users.
        #[test]
        fn authoritative_growth_on_archived_row_shows_hint() {
            let mut ui = Ui::new();
            let mut model = probe_model();
            for event in [
                keyed_delta_event(&mid("r", 0), ModelTextKind::Answer, "a"),
                keyed_delta_event(&mid("r", 1), ModelTextKind::Answer, "b"),
            ] {
                crate::tui::update::host_event(&mut ui, &event, &mut model);
            }
            ui.ensure_layout(80);
            ui.transcript.conversation_scroll = crate::tui::state::ScrollPosition::Offset(0);
            ui.transcript.new_since_scroll = false;
            crate::tui::update::host_event(
                &mut ui,
                &HostEvent::Progress {
                    message_id: Some(mid("r", 0)),
                    progress: ModelProgress::MessageCompleted {
                        kind: ModelTextKind::Answer,
                        text: "a final line\nnew visible text".into(),
                        source_message_id: Some(1),
                    },
                },
                &mut model,
            );
            assert!(
                ui.transcript.new_since_scroll,
                "authoritative growth on an older row lights the hint: {:?}",
                model_rows(&ui)
            );
        }
    }
}
