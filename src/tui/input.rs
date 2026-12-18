use super::composer::{CompletionKind, completion_trigger, rank_at_candidates, slash_candidates};
use super::hitmap::Pane;
use super::state::{Focus, ScrollPosition, Ui, WorkerTab};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// What the key layer decided. `CtrlC` reports the press to the run
/// loop — the stop/exit semantics live there and there alone, so the
/// input layer can never swallow or fabricate an interrupt (plan §5.6).
pub(super) enum InputOutcome {
    Ignored,
    Command(String),
    CtrlC,
    /// Ctrl+G: the run loop decides against the live host/lane state
    /// (editor_allowed) and drives suspend/spawn/resume.
    Editor,
    /// The drawer built an answer for ITS OWN key — the run loop
    /// revalidates and sends it on the control lane (plan §5.3.4).
    AnswerQuestion(
        super::hitmap::QuestionKey,
        crate::worker::runtime::WorkerAnswer,
    ),
    /// Ctrl+D: cancel the focused question — never blocked by an
    /// inflight answer, and never proof of anything by itself.
    CancelQuestion(super::hitmap::QuestionKey),
    /// The overlay copy key (`c`): the run loop emits OSC 52.
    OverlayCopy,
    /// Keyboard selection copied (`y`/Enter inside `v` mode): the run
    /// loop extracts the selection text and emits OSC 52.
    CopySelection(super::mouse::Selection),
}

/// Commands that are purely LOCAL UI actions — they never reach the
/// model and stay available while a turn runs (plan §6.1 invariant 7).
fn local_ui_command(text: &str) -> bool {
    let trimmed = text.trim();
    matches!(
        trimmed,
        "/help"
            | "/context"
            | "/memory"
            | "/stop"
            | "/copy"
            | "/theme"
            | "/mouse"
            | "exit"
            | "/exit"
    ) || trimmed.starts_with("/memory ")
        || trimmed.starts_with("/theme ")
        || trimmed.starts_with("/mouse ")
        || trimmed.starts_with("/copy ")
}

impl Ui {
    /// Recomputes the completion view from the current draft — called
    /// by the run loop after input events and on every pass so a
    /// finished index build surfaces without another keystroke.
    /// Returns whether anything visible changed (a repaint is due).
    pub fn refresh_completion(&mut self) -> bool {
        let was_building = self.input.file_index.building;
        let had_notice = self.input.file_index.notice.clone();
        let before = self
            .input
            .completion
            .as_ref()
            .map(|v| (v.kind, v.trigger_byte, v.filter.clone(), v.candidates.len()));
        self.input.file_index.poll();
        if self.focus != Focus::Input {
            let changed = self.input.completion.is_some();
            self.input.completion = None;
            return changed;
        }
        let text = self.input.composer.text();
        let cursor_byte = self.input.composer.cursor_byte();
        let trigger = completion_trigger(&text, cursor_byte);
        let dismissed = self.input.completion_dismissed.clone();
        let view = trigger.and_then(|(kind, trigger_byte, filter)| {
            // A dismissed popup stays closed while the exact trigger and
            // filter are unchanged (any edit clears the dismissal).
            if dismissed.as_ref() == Some(&(kind, trigger_byte, filter.clone())) {
                return None;
            }
            match kind {
                CompletionKind::Slash => {
                    let (candidates, exact) = slash_candidates(&filter);
                    if candidates.is_empty() && exact.is_none() {
                        return None;
                    }
                    Some(super::composer::CompletionView {
                        kind,
                        trigger_byte,
                        filter,
                        candidates,
                        exact_command: exact,
                    })
                }
                CompletionKind::At => {
                    // The index must exist: resolve the root once per
                    // session attach, rebuild on staleness.
                    let root = self.input.workspace_root.clone().flatten();
                    match root {
                        None => {
                            // Unknown root: never insert relative paths —
                            // the popup says so honestly.
                            Some(super::composer::CompletionView {
                                kind,
                                trigger_byte,
                                filter,
                                candidates: Vec::new(),
                                exact_command: None,
                            })
                        }
                        Some(root) => {
                            if self.input.file_index.stale && !self.input.file_index.building {
                                self.input.file_index.rebuild(&root);
                            }
                            if self.input.file_index.missing_root {
                                Some(super::composer::CompletionView {
                                    kind,
                                    trigger_byte,
                                    filter,
                                    candidates: Vec::new(),
                                    exact_command: None,
                                })
                            } else {
                                let candidates =
                                    rank_at_candidates(&filter, &self.input.file_index.entries);
                                if candidates.is_empty() {
                                    None
                                } else {
                                    Some(super::composer::CompletionView {
                                        kind,
                                        trigger_byte,
                                        filter,
                                        candidates,
                                        exact_command: None,
                                    })
                                }
                            }
                        }
                    }
                }
            }
        });
        if view
            .as_ref()
            .map(|v| (v.kind, v.trigger_byte, v.filter.clone()))
            != self
                .input
                .completion
                .as_ref()
                .map(|v| (v.kind, v.trigger_byte, v.filter.clone()))
        {
            self.input.completion_selected = 0;
        } else if let Some(view) = &view
            && self.input.completion_selected >= view.candidates.len()
        {
            self.input.completion_selected = view.candidates.len().saturating_sub(1);
        }
        let after = view
            .as_ref()
            .map(|v| (v.kind, v.trigger_byte, v.filter.clone(), v.candidates.len()));
        self.input.completion = view;
        before != after
            || was_building != self.input.file_index.building
            || had_notice != self.input.file_index.notice
    }

    /// Accepts the highlighted completion candidate: replaces the
    /// trigger token with the candidate and a trailing space.
    fn accept_completion(&mut self) -> bool {
        let Some(view) = self.input.completion.clone() else {
            return false;
        };
        let Some(candidate) = view.candidates.get(self.input.completion_selected).cloned() else {
            return false;
        };
        let inserted = match view.kind {
            CompletionKind::Slash => format!("{candidate} "),
            CompletionKind::At => {
                // Only the path text is inserted (plan §5.2.7).
                format!("@{}", candidate.trim_end_matches('/'))
                    + if candidate.ends_with('/') { "/" } else { "" }
                    + " "
            }
        };
        let cursor_byte = self.input.composer.cursor_byte();
        self.input
            .composer
            .replace_bytes(view.trigger_byte, cursor_byte, &inserted);
        self.input.completion = None;
        self.input.completion_dismissed = None;
        true
    }

    pub fn key(&mut self, k: KeyEvent) -> InputOutcome {
        if k.kind != KeyEventKind::Press {
            return InputOutcome::Ignored;
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        let shift = k.modifiers.contains(KeyModifiers::SHIFT);
        // ---- 位置 1-2：问题抽屉进入键（redesign §4.2，先于一切）——
        // 队列非空、抽屉收起、焦点在输入框且草稿为空时，Enter 与
        // 数字键打开抽屉——它们优先于补全浮窗（空草稿时不可能有
        // 浮窗），也优先于提交路径。Ctrl+Q 的打开分支沿用全局键。
        if !self.questions.is_empty()
            && !self.questions.open
            && self.focus == Focus::Input
            && self.input.composer.is_empty()
            && (k.code == KeyCode::Enter
                || matches!(k.code, KeyCode::Char(c) if c.is_ascii_digit() && !ctrl && !alt))
        {
            self.questions.open = true;
            self.focus_before_layer = Some(self.focus);
            self.focus = Focus::Questions;
            return InputOutcome::Ignored;
        }
        if ctrl && k.code == KeyCode::Char('c') {
            // Baseline cascade, in order, never skipping the draft step:
            // active history recall → non-empty draft → report the press
            // for the stop/exit decision. Clearing is local; it never
            // produces a stop by itself.
            if self.input.composer.cancel_recall() {
                self.status_line.status = "已取消历史召回".into();
                return InputOutcome::Ignored;
            }
            if !self.input.composer.is_empty() {
                // Same protection as Esc layer ⑨: the draft enters
                // the recall stack before it clears — Ctrl+C never
                // loses typed text either (redesign §4.4 同步条款).
                let draft = self.input.composer.text();
                if !draft.trim().is_empty() {
                    self.input.composer.push_history(draft);
                }
                self.input.composer.clear();
                self.input.completion = None;
                self.status_line.status = "已清空草稿，↑ 可找回".into();
                return InputOutcome::Ignored;
            }
            return InputOutcome::CtrlC;
        }
        // Any other key resets the two-press sequence: a later Ctrl+C
        // counts as a first press again.
        self.ctrl_c_armed = false;
        // Ctrl+G: external editor — the run loop owns the gate and the
        // suspend/spawn/resume; this layer only reports the request.
        if ctrl && k.code == KeyCode::Char('g') {
            return InputOutcome::Editor;
        }
        // Global keys run BEFORE the non-input swallow (plan §5.6).
        if ctrl && k.code == KeyCode::Char('b') {
            // Compact frames have no side-by-side room: Ctrl+B is the
            // conversation ↔ workers PAGE toggle, one press one page
            // (review: hiding the sidebar invisible-ized the first
            // press; forcing the page wholesale swallowed the
            // conversation instead).
            if self.narrow && (!self.worker_pane.workers.is_empty() || !self.todos.is_empty()) {
                self.show_workers = !self.show_workers;
                // The compact pager owns the screen — a `sidebar_hidden`
                // left over from a WIDE frame (hidden before the
                // terminal shrank) must not veto the workers page
                // (review round-2: 宽屏收起后变窄 Ctrl+B 无法进入).
                self.sidebar_hidden = false;
                return InputOutcome::Ignored;
            }
            self.sidebar_hidden = !self.sidebar_hidden;
            if self.sidebar_hidden {
                self.show_workers = false;
            } else if !self.worker_pane.workers.is_empty() || !self.todos.is_empty() {
                self.show_workers = true;
            }
            return InputOutcome::Ignored;
        }
        if ctrl && k.code == KeyCode::Char('o') {
            self.expand_all(true);
            self.status_line.status = if self.transcript.tools_expanded_all {
                "已展开全部工具输出".into()
            } else {
                "已收起工具输出".into()
            };
            return InputOutcome::Ignored;
        }
        if ctrl && k.code == KeyCode::Char('t') {
            self.expand_all(false);
            self.status_line.status = if self.transcript.thinking_expanded_all {
                "已展开全部思考".into()
            } else {
                "已收起思考".into()
            };
            return InputOutcome::Ignored;
        }
        if ctrl && k.code == KeyCode::Char('l') {
            // Back to the bottom AND the input focus — the mouse twin
            // is the jump-to-bottom hint (plan §5.6).
            self.jump_to_latest();
            self.worker_pane.detail_scroll = ScrollPosition::Tail;
            self.focus = Focus::Input;
            self.show_workers = false;
            return InputOutcome::Ignored;
        }
        if ctrl && k.code == KeyCode::Char('q') {
            if !self.questions.is_empty() {
                self.questions.open = true;
                if self.focus != Focus::Questions {
                    self.focus_before_layer = Some(self.focus);
                    self.focus = Focus::Questions;
                }
            }
            return InputOutcome::Ignored;
        }
        if ctrl && k.code == KeyCode::Char('d') {
            // Ctrl+D dispatch (redesign §4.5): the focused question
            // first — cancel never counts as a re-send; then the
            // input box: non-empty draft deletes forward, an EMPTY
            // idle draft with nothing pending anywhere exits the
            // application through the `exit` command path (the run
            // layer revalidates `host.is_running()`). Everywhere else
            // it is strictly inert.
            if self.questions.focus.is_some()
                && matches!(self.focus, Focus::Questions)
                && let Some(key) = self.questions.focus.clone()
            {
                return InputOutcome::CancelQuestion(key);
            }
            // An active keyboard selection exits FIRST (redesign
            // §4.3): without this the early return below left the
            // selection swallowing every subsequent movement key.
            // The focus does not move — the rest of the Ctrl+D logic
            // then applies at the current focus.
            if self.selecting.kbd_select.is_some() {
                self.selecting.kbd_select = None;
                self.selecting.selection = None;
            }
            if self.focus == Focus::Input {
                if !self.input.composer.is_empty() {
                    self.input.composer.delete_forward();
                    return InputOutcome::Ignored;
                }
                let idle_unblocked = !self.busy
                    && !self.active_workers
                    && !self.exit_requested
                    && !self.quit_after_turn
                    && self.questions.is_empty()
                    && self.overlay.is_none()
                    && self.modal.is_none();
                if idle_unblocked {
                    return InputOutcome::Command("exit".into());
                }
            }
            return InputOutcome::Ignored;
        }
        // The overlay eats its keys: Esc closes it (restoring the
        // pre-layer focus), j toggles the raw JSON, c copies it,
        // scrolling keys scroll (plan §5.3.5).
        if self.overlay.is_some() {
            match k.code {
                KeyCode::Esc => {
                    self.close_overlay();
                    return InputOutcome::Ignored;
                }
                KeyCode::Char('j') if !ctrl && !alt => {
                    if let Some(super::overlay::Overlay::Context {
                        show_raw, scroll, ..
                    }) = self.overlay.as_mut()
                    {
                        *show_raw = !*show_raw;
                        *scroll = 0;
                    }
                    return InputOutcome::Ignored;
                }
                KeyCode::Char('c') if !ctrl && !alt => {
                    if matches!(self.overlay, Some(super::overlay::Overlay::Context { .. })) {
                        return InputOutcome::OverlayCopy;
                    }
                    return InputOutcome::Ignored;
                }
                KeyCode::Up => {
                    self.scroll_overlay(-1);
                    return InputOutcome::Ignored;
                }
                KeyCode::Down => {
                    self.scroll_overlay(1);
                    return InputOutcome::Ignored;
                }
                KeyCode::PageUp => {
                    let page = self
                        .hitmap
                        .rect_of(&super::hitmap::HitTarget::Pane(Pane::Overlay))
                        .map(|rect| rect.height.saturating_sub(2).max(1))
                        .unwrap_or(1);
                    self.scroll_overlay(-(page as isize));
                    return InputOutcome::Ignored;
                }
                KeyCode::PageDown => {
                    let page = self
                        .hitmap
                        .rect_of(&super::hitmap::HitTarget::Pane(Pane::Overlay))
                        .map(|rect| rect.height.saturating_sub(2).max(1))
                        .unwrap_or(1);
                    self.scroll_overlay(page as isize);
                    return InputOutcome::Ignored;
                }
                // Modal: anything else is swallowed while open.
                _ => return InputOutcome::Ignored,
            }
        }
        // The focused question drawer eats editing and selection keys
        // before the completion popup and the pane keys (plan §5.6).
        if self.focus == Focus::Questions {
            match self.drawer_key(k) {
                Some(outcome) => return outcome,
                None => {}
            }
        }
        // Keyboard selection owns movement keys while active (plan
        // §5.6 dispatch order: after the drawer, before the panes).
        // Its copy resolves through the same extraction the mouse uses.
        // An UNBOUND key exits the selection: editing keys fall through
        // AT THE INPUT focus (typing always lands in the composer),
        // every other key redispatches at the current focus (redesign
        // §4.3). Keys consumed or redispatched NEVER reach the
        // selection the same tick.
        if self.selecting.kbd_select.is_some() {
            if let Some(outcome) = self.kbd_select_key(k) {
                if let super::mouse::MouseOutcome::Copy(selection) = outcome {
                    return InputOutcome::CopySelection(selection);
                }
                if let super::mouse::MouseOutcome::AnswerOption { key, option_id } = outcome {
                    return InputOutcome::AnswerQuestion(
                        key,
                        crate::worker::runtime::WorkerAnswer::Selected { option_id },
                    );
                }
                return InputOutcome::Ignored;
            }
            self.selecting.kbd_select = None;
            self.selecting.selection = None;
            // Editing keys reflow to the input box; every other key
            // redispatches at the CURRENT focus (redesign §4.3).
            let editing_key =
                !ctrl && !alt && matches!(k.code, KeyCode::Char(c) if !c.is_control())
                    || (!ctrl && !alt && matches!(k.code, KeyCode::Backspace | KeyCode::Delete));
            if editing_key {
                self.focus = Focus::Input;
            }
        }
        // The completion popup eats its own keys first (plan §5.2.7):
        // Up/Down select, Tab/Enter accept, Esc closes ONE layer.
        if self.focus == Focus::Input
            && let Some(view) = self.input.completion.clone()
        {
            match k.code {
                KeyCode::Up if !ctrl && !alt => {
                    if !view.candidates.is_empty() {
                        self.input.completion_selected = self
                            .input
                            .completion_selected
                            .saturating_sub(1)
                            .min(view.candidates.len().saturating_sub(1));
                    }
                    return InputOutcome::Ignored;
                }
                KeyCode::Down if !ctrl && !alt => {
                    if !view.candidates.is_empty() {
                        self.input.completion_selected = (self.input.completion_selected + 1)
                            .min(view.candidates.len().saturating_sub(1));
                    }
                    return InputOutcome::Ignored;
                }
                KeyCode::Tab if !ctrl && !alt => {
                    if view.replaceable() {
                        self.accept_completion();
                    }
                    return InputOutcome::Ignored;
                }
                // The exact-command row must never swallow Enter even
                // when the candidate list is empty (redesign §4.1).
                KeyCode::Enter
                    if !ctrl
                        && !alt
                        && !shift
                        && (view.replaceable() || view.exact_command.is_some()) =>
                {
                    // Slash completions ONLY: a fully-typed command
                    // line (exact command, or command + space-separated
                    // arguments) submits on Enter even while the popup
                    // is up — otherwise `/mouse on`⏎ or `/theme`⏎
                    // can never fire. The completion trigger for slash
                    // ends at whitespace, so a popup surviving into
                    // the argument area can only be an `@` file
                    // completion — and for those Enter must ACCEPT the
                    // candidate, never submit a half-finished mention
                    // (review blocker 4: `/worker @reviewnee`⏎ ran
                    // `/worker` bare and ate the candidate).
                    let slash_complete = view.kind == super::composer::CompletionKind::Slash && {
                        let text = self.input.composer.text();
                        text.starts_with('/')
                            && (text.contains(' ')
                                || super::composer::SLASH_COMMANDS
                                    .iter()
                                    .any(|(name, _)| *name == text.trim_end()))
                    };
                    if slash_complete {
                        self.input.completion = None;
                        // Fall through to the normal submit path.
                    } else {
                        self.accept_completion();
                        return InputOutcome::Ignored;
                    }
                }
                KeyCode::Esc => {
                    self.input.completion_dismissed =
                        Some((view.kind, view.trigger_byte, view.filter.clone()));
                    self.input.completion = None;
                    return InputOutcome::Ignored;
                }
                _ => {}
            }
        }
        if self.focus != Focus::Input {
            let worker_tab_key = self.focus == Focus::WorkerDetails
                && alt
                && matches!(k.code, KeyCode::Char('[' | ']'));
            // Pane-local keys run BEFORE the non-input swallow (plan
            // §5.6): `v` keyboard selection, `n`/`p` fold navigation,
            // Enter toggles the highlighted fold item, `y` is inert
            // outside keyboard selection.
            let scrollable = matches!(self.focus, Focus::Conversation | Focus::WorkerDetails);
            if scrollable && !ctrl && !alt {
                match k.code {
                    KeyCode::Char('v') => {
                        self.enter_kbd_select();
                        return InputOutcome::Ignored;
                    }
                    KeyCode::Char('n') => {
                        self.fold_navigate(1);
                        return InputOutcome::Ignored;
                    }
                    KeyCode::Char('p') => {
                        self.fold_navigate(-1);
                        return InputOutcome::Ignored;
                    }
                    KeyCode::Enter => {
                        if self.transcript.fold_highlight.is_some() {
                            self.fold_toggle_highlighted();
                        }
                        return InputOutcome::Ignored;
                    }
                    _ => {}
                }
            }
            // Browse-focus key reflow (redesign §4.2): pane bindings
            // consumed theirs above; Enter ONLY toggles folds and
            // never reflows. Printable characters without ctrl/alt,
            // Backspace and Delete return the focus to the input box
            // and FALL THROUGH to the normal editing dispatch — the
            // same keystroke lands in the composer. Everything else
            // (ctrl/alt chords, function keys) stays inert at browse
            // focus.
            if !worker_tab_key && self.focus != Focus::Questions {
                let reflow = !ctrl
                    && !alt
                    && matches!(
                        k.code,
                        KeyCode::Char(c) if !c.is_control()
                    )
                    || (!ctrl && !alt && matches!(k.code, KeyCode::Backspace | KeyCode::Delete));
                if reflow {
                    self.focus = Focus::Input;
                } else if matches!(
                    k.code,
                    KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete | KeyCode::Enter
                ) {
                    return InputOutcome::Ignored;
                }
            }
        }
        match k.code {
            KeyCode::Enter if ctrl || alt => self.insert_newline(),
            KeyCode::Enter if shift => self.insert_newline(),
            KeyCode::Enter => {
                let s = self.input.composer.text();
                let worker_control = matches!(s.trim(), "/worker" | "/worker help")
                    || s.trim_start().starts_with("/worker ")
                        && self
                            .worker_pane
                            .workers
                            .iter()
                            .any(|worker| worker.active && worker.track.address.is_some());
                let local_context = local_ui_command(&s);
                // Enter only submits while the input box has focus.
                if self.focus == Focus::Input
                    && (!self.busy || worker_control || local_context)
                    && !self.quit_after_turn
                {
                    if !s.trim().is_empty() {
                        self.input.composer.push_history(s.clone());
                        self.input.composer.clear();
                        self.input.completion = None;
                        self.input.completion_dismissed = None;
                        return InputOutcome::Command(s);
                    }
                }
            }
            KeyCode::Char(c) if ctrl && c == 'j' => self.insert_newline(),
            KeyCode::Char('u') if ctrl => {
                // Ctrl+U clears the WHOLE input box (unchanged baseline).
                self.input.composer.clear();
                self.input.completion_dismissed = None;
            }
            KeyCode::Char('k') if ctrl => self.input.composer.delete_to_line_end(),
            KeyCode::Char('w') if ctrl => self.input.composer.delete_word_back(),
            KeyCode::Char('a') if ctrl => self.input.composer.move_line_edge(false),
            KeyCode::Char('e') if ctrl => self.input.composer.move_line_edge(true),
            KeyCode::Char('b') if alt => self.input.composer.move_word_left(),
            KeyCode::Char('f') if alt => self.input.composer.move_word_right(),
            KeyCode::Backspace if alt => self.input.composer.delete_word_back(),
            KeyCode::Left if (ctrl || alt) && self.focus == Focus::Input => {
                self.input.composer.move_word_left()
            }
            KeyCode::Right if (ctrl || alt) && self.focus == Focus::Input => {
                self.input.composer.move_word_right()
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                if self.focus == Focus::Input {
                    self.input.composer.insert_char(c);
                    self.input.completion_dismissed = None;
                }
            }
            KeyCode::Backspace if self.focus == Focus::Input => {
                self.input.composer.backspace();
                self.input.completion_dismissed = None;
            }
            KeyCode::Delete if self.focus == Focus::Input => {
                self.input.composer.delete_forward();
                self.input.completion_dismissed = None;
            }
            KeyCode::Left if self.focus == Focus::WorkerDetails => self.change_tab(-1),
            KeyCode::Right if self.focus == Focus::WorkerDetails => self.change_tab(1),
            KeyCode::Left if self.focus == Focus::Input => self.input.composer.move_left(),
            KeyCode::Right if self.focus == Focus::Input => self.input.composer.move_right(),
            KeyCode::Up if self.focus == Focus::WorkerList => self.select_worker(-1),
            KeyCode::Down if self.focus == Focus::WorkerList => self.select_worker(1),
            KeyCode::Up if self.focus == Focus::WorkerDetails => self.scroll_detail_pub(-1),
            KeyCode::Down if self.focus == Focus::WorkerDetails => self.scroll_detail_pub(1),
            KeyCode::Up if self.focus == Focus::Conversation => self.scroll_by(-1),
            KeyCode::Down if self.focus == Focus::Conversation => self.scroll_by(1),
            // Inside the input box bare Up/Down move between VISUAL rows;
            // past the first/last row they walk the input history —
            // the draft is saved when recall starts and restored when
            // it walks past the newest entry again (plan §5.2.4).
            KeyCode::Up if self.focus == Focus::Input => {
                let width = self.input.input_width.max(1);
                if self.input.composer.move_visual(width, -1).is_none() {
                    self.input.composer.recall_step(-1);
                }
            }
            KeyCode::Down if self.focus == Focus::Input => {
                let width = self.input.input_width.max(1);
                if self.input.composer.move_visual(width, 1).is_none() {
                    self.input.composer.recall_step(1);
                }
            }
            KeyCode::Up if self.focus == Focus::Conversation && shift => self.scroll_by(-1),
            KeyCode::Down if self.focus == Focus::Conversation && shift => self.scroll_by(1),
            KeyCode::Home if self.focus == Focus::Conversation => {
                self.transcript.conversation_scroll = ScrollPosition::Offset(0)
            }
            KeyCode::End if self.focus == Focus::Conversation => {
                self.transcript.conversation_scroll = ScrollPosition::Tail
            }
            KeyCode::Home if self.focus == Focus::WorkerDetails => {
                self.worker_pane.detail_scroll = ScrollPosition::Offset(0)
            }
            KeyCode::End if self.focus == Focus::WorkerDetails => {
                self.worker_pane.detail_scroll = ScrollPosition::Tail
            }
            KeyCode::Home if self.focus == Focus::Input => {
                self.input.composer.move_line_edge(false)
            }
            KeyCode::End if self.focus == Focus::Input => self.input.composer.move_line_edge(true),
            KeyCode::Tab => {
                // Tab cycles panes; an open question drawer joins the
                // cycle after the input box (plan §5.3.4: Tab 进入).
                let drawer_next = !self.questions.is_empty() && self.questions.open;
                self.focus = match self.focus {
                    Focus::Input if drawer_next => Focus::Questions,
                    Focus::Input => Focus::Conversation,
                    Focus::Questions => Focus::Conversation,
                    Focus::Conversation if !self.worker_pane.workers.is_empty() => {
                        Focus::WorkerList
                    }
                    Focus::Conversation => Focus::Input,
                    Focus::WorkerList => Focus::WorkerDetails,
                    Focus::WorkerDetails => Focus::Input,
                };
                self.show_workers = matches!(self.focus, Focus::WorkerList | Focus::WorkerDetails);
                if self.show_workers {
                    self.sidebar_hidden = false;
                }
            }
            KeyCode::BackTab => {
                let drawer_next = !self.questions.is_empty() && self.questions.open;
                self.focus = match self.focus {
                    Focus::Input => {
                        if self.worker_pane.workers.is_empty() {
                            Focus::Conversation
                        } else {
                            Focus::WorkerDetails
                        }
                    }
                    Focus::Questions => Focus::Input,
                    Focus::Conversation if drawer_next => Focus::Questions,
                    Focus::Conversation => Focus::Input,
                    Focus::WorkerList => Focus::Conversation,
                    Focus::WorkerDetails => {
                        if self.worker_pane.workers.is_empty() {
                            Focus::Conversation
                        } else {
                            Focus::WorkerList
                        }
                    }
                };
                self.show_workers = matches!(self.focus, Focus::WorkerList | Focus::WorkerDetails);
                if self.show_workers {
                    self.sidebar_hidden = false;
                }
            }
            // PgUp/PgDn move one PAGE of the last painted frame —
            // max(visible - 2, 1), never a hardcoded 10 (redesign §4.6).
            KeyCode::PageUp if self.focus == Focus::WorkerDetails => {
                let page = self.page_len(Pane::WorkerDetails) as isize;
                self.scroll_detail_pub(-page);
            }
            KeyCode::PageDown if self.focus == Focus::WorkerDetails => {
                let page = self.page_len(Pane::WorkerDetails) as isize;
                self.scroll_detail_pub(page);
            }
            // Input focus: PgUp/PgDn scroll the conversation WITHOUT
            // migrating the focus (redesign §4.1) — typing stays in
            // the composer. The compact workers page yields to the
            // conversation first, without scrolling.
            KeyCode::PageUp | KeyCode::PageDown
                if self.focus == Focus::Input && self.narrow && self.show_workers =>
            {
                self.show_workers = false;
            }
            KeyCode::PageUp if self.focus == Focus::Input => {
                let page = self.page_len(Pane::Conversation) as isize;
                self.scroll_by(-page);
            }
            KeyCode::PageDown if self.focus == Focus::Input => {
                let page = self.page_len(Pane::Conversation) as isize;
                self.scroll_by(page);
            }
            KeyCode::PageUp if self.focus == Focus::Conversation => {
                let page = self.page_len(Pane::Conversation) as isize;
                self.scroll_by(-page);
            }
            KeyCode::PageDown if self.focus == Focus::Conversation => {
                let page = self.page_len(Pane::Conversation) as isize;
                self.scroll_by(page);
            }
            KeyCode::Char('[') if alt => self.change_tab(-1),
            KeyCode::Char(']') if alt => self.change_tab(1),
            KeyCode::Esc => {
                // The ten-layer cascade, exact order of redesign §4.4 —
                // Esc NEVER exits the application, NEVER stops a
                // running task, NEVER discards an unsubmitted answer.
                // Selectors are intercepted by the run loop (layer 1),
                // the overlay (2), the completion (3) and the drawer
                // (4) consumed their layers above. What remains:
                if self.selecting.kbd_select.is_some() {
                    // ⑤ keyboard selection
                    self.selecting.kbd_select = None;
                } else if self.selecting.selection.is_some() {
                    // ⑥ mouse selection highlight
                    self.selecting.selection = None;
                } else if self.focus != Focus::Input {
                    // ⑦ browse focus
                    self.focus = self.focus_before_layer.take().unwrap_or(Focus::Input);
                } else if self.narrow && self.show_workers {
                    // ⑧ the compact workers page
                    self.show_workers = false;
                } else if self.focus == Focus::Input && !self.input.composer.is_empty() {
                    // ⑨ a non-empty draft: recall is restored, never
                    // pushed again; a live draft enters the recall
                    // stack BEFORE it clears — Esc never loses text.
                    if self.input.composer.cancel_recall() {
                        self.status_line.status = "已取消历史召回".into();
                        return InputOutcome::Ignored;
                    }
                    let draft = self.input.composer.text();
                    if !draft.trim().is_empty() {
                        self.input.composer.push_history(draft);
                    }
                    self.input.composer.clear();
                    self.input.completion_dismissed = None;
                    self.status_line.status = "已清空草稿，↑ 可找回".into();
                } else {
                    // ⑩ nothing: silent; busy only HINTS, never acts.
                    if self.busy {
                        self.status_line.status = "运行中，Ctrl+C 停止".into();
                    }
                }
            }
            _ => {}
        }
        InputOutcome::Ignored
    }

    pub fn paste(&mut self, text: &str) {
        self.ctrl_c_armed = false;
        // Any paste exits both selection modes — pasted text must
        // never land inside a selection interaction (redesign §4.3).
        self.selecting.kbd_select = None;
        self.selecting.selection = None;
        if self.focus == Focus::Questions {
            // Only text-input question pages own a composer a paste can
            // land in; permission pages answer by option selection alone,
            // so a paste there would vanish into a draft nothing ever
            // reads. Falling through reflows to the input box exactly
            // like any browse focus (redesign §4.2: pasted text lands in
            // the composer, never nowhere) — `/worker select <q-id>
            // <optionId>` stays pasteable while the drawer holds focus.
            let text_page = self
                .questions
                .focused()
                .is_some_and(|(_, question)| {
                    matches!(question.method.as_str(), "_pi/input" | "_ga/input")
                });
            if text_page {
                if let Some(draft) = self.question_draft_mut() {
                    draft.composer.paste(text);
                    draft.note = None;
                }
                return;
            }
        }
        self.input.composer.cancel_recall();
        if self.exit_requested || self.modal.is_some() {
            return;
        }
        // Pasting at a browse focus returns home first — the text
        // lands in the composer, never nowhere (redesign §4.2).
        if self.focus != Focus::Input {
            self.focus = Focus::Input;
        }
        self.input.composer.paste(text);
        self.input.completion_dismissed = None;
    }

    /// The question drawer's keys (plan §5.3.4 按键). Returns `Some`
    /// when the key was consumed. Selection keys apply to option pages
    /// (permission, generic); the pi text page edits its composer.
    /// `Enter` never submits on a permission page before the user
    /// explicitly selected an option — nothing is auto-accepted.
    fn drawer_key(&mut self, k: KeyEvent) -> Option<InputOutcome> {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        let shift = k.modifiers.contains(KeyModifiers::SHIFT);
        let (key, method) = {
            let (key, question) = self.questions.focused()?;
            (key.clone(), question.method.clone())
        };
        let option_count = match method.as_str() {
            "session/request_permission" => {
                let question = self.questions.questions.get(&key)?;
                super::sidebar::permission_options(&question.details).len()
            }
            "_ga/input" => {
                let question = self.questions.questions.get(&key)?;
                super::sidebar::generic_choices(&question.details).len()
            }
            _ => 0,
        };
        let is_pi_text = method == "_pi/input";
        match k.code {
            KeyCode::Esc => {
                // Collapse only: the question stays queued, the list
                // icon keeps the `?` marker (plan §5.3.4).
                self.questions.open = false;
                self.focus = self.focus_before_layer.take().unwrap_or(Focus::Input);
                Some(InputOutcome::Ignored)
            }
            KeyCode::PageUp => {
                self.questions.step_focus(-1);
                Some(InputOutcome::Ignored)
            }
            KeyCode::PageDown => {
                self.questions.step_focus(1);
                Some(InputOutcome::Ignored)
            }
            KeyCode::Char('x') if !ctrl && !alt && method == "session/request_permission" => {
                if let Some(draft) = self.question_draft_mut() {
                    draft.raw_expanded = !draft.raw_expanded;
                }
                Some(InputOutcome::Ignored)
            }
            KeyCode::Up if !ctrl && !alt && !is_pi_text => {
                if option_count > 0
                    && let Some(draft) = self.question_draft_mut()
                {
                    draft.selected = Some(match draft.selected {
                        None => 0,
                        Some(n) => n.saturating_sub(1),
                    });
                    draft.note = None;
                }
                Some(InputOutcome::Ignored)
            }
            KeyCode::Down if !ctrl && !alt && !is_pi_text => {
                if option_count > 0
                    && let Some(draft) = self.question_draft_mut()
                {
                    draft.selected = Some(match draft.selected {
                        None => 0,
                        Some(n) => (n + 1).min(option_count - 1),
                    });
                    draft.note = None;
                }
                Some(InputOutcome::Ignored)
            }
            KeyCode::Char(c) if c.is_ascii_digit() && !ctrl && !alt && !is_pi_text => {
                let digit = c.to_digit(10).unwrap_or(0) as usize;
                if digit >= 1 && digit <= option_count.min(9) {
                    if let Some(draft) = self.question_draft_mut() {
                        draft.selected = Some(digit - 1);
                        draft.note = None;
                    }
                    Some(InputOutcome::Ignored)
                } else if digit >= 1 && method == "session/request_permission" {
                    Some(InputOutcome::Ignored)
                } else {
                    // Generic page: digits not matching a choice fall
                    // through to the single-line text editor.
                    if method == "_ga/input" {
                        if let Some(draft) = self.question_draft_mut() {
                            draft.composer.insert_char(c);
                            draft.note = None;
                        }
                        Some(InputOutcome::Ignored)
                    } else {
                        Some(InputOutcome::Ignored)
                    }
                }
            }
            KeyCode::Enter if is_pi_text && (shift || alt || ctrl) => {
                if let Some(draft) = self.question_draft_mut() {
                    draft.composer.insert_char('\n');
                }
                Some(InputOutcome::Ignored)
            }
            KeyCode::Char('j') if is_pi_text && ctrl => {
                if let Some(draft) = self.question_draft_mut() {
                    draft.composer.insert_char('\n');
                }
                Some(InputOutcome::Ignored)
            }
            KeyCode::Enter => {
                let answer = match method.as_str() {
                    "session/request_permission" => {
                        // Permission NEVER auto-selects: no highlight
                        // means Enter does nothing at all (plan §5.3.4).
                        let selected = self
                            .questions
                            .drafts
                            .get(&key)
                            .and_then(|draft| draft.selected);
                        let Some(index) = selected else {
                            if let Some(draft) = self.question_draft_mut() {
                                draft.note = Some("先用 ↑↓ 或数字键选择一个选项".into());
                            }
                            return Some(InputOutcome::Ignored);
                        };
                        let question = self.questions.questions.get(&key)?;
                        let options = super::sidebar::permission_options(&question.details);
                        let Some((id, _, kind)) = options.get(index) else {
                            return Some(InputOutcome::Ignored);
                        };
                        // Never confirm what the user cannot see: the
                        // last painted frame must show THIS OPTION's
                        // row — compared by option id, never the array
                        // index, so a reordered or replaced list never
                        // inherits the proof (review round-4 B).
                        if self.painted_selection.as_ref() != Some(&(key.clone(), id.clone())) {
                            if let Some(draft) = self.question_draft_mut() {
                                draft.note = Some(
                                    "选中项或其范围说明当前不可见（窗口太小或内容过长）；调整窗口或收起输入后再确认"
                                        .into(),
                                );
                            }
                            return Some(InputOutcome::Ignored);
                        }
                        // Long-term options additionally require THIS
                        // question's scope warning complete this frame
                        // (review round-5 blocker B): the row alone is
                        // not the authorization proof — keyboard,
                        // mouse and commands share this one standard.
                        let long_term = kind.as_deref() == Some("allow_always");
                        if long_term && self.painted_scope.as_ref() != Some(&key) {
                            if let Some(draft) = self.question_draft_mut() {
                                draft.note = Some(
                                    "范围提示当前不可见或未完整显示，未确认长期授权；调整窗口后再试"
                                        .into(),
                                );
                            }
                            return Some(InputOutcome::Ignored);
                        }
                        crate::worker::runtime::WorkerAnswer::Selected {
                            option_id: id.clone(),
                        }
                    }
                    "_pi/input" => {
                        let text = self
                            .questions
                            .drafts
                            .get(&key)
                            .map(|draft| draft.composer.text())
                            .unwrap_or_default();
                        crate::worker::runtime::WorkerAnswer::Text { value: text }
                    }
                    "_ga/input" => {
                        let draft_selected = self
                            .questions
                            .drafts
                            .get(&key)
                            .and_then(|draft| draft.selected);
                        if let Some(index) = draft_selected {
                            let question = self.questions.questions.get(&key)?;
                            let choices = super::sidebar::generic_choices(&question.details);
                            match choices.get(index) {
                                Some((id, _)) => crate::worker::runtime::WorkerAnswer::Selected {
                                    option_id: id.clone(),
                                },
                                None => return Some(InputOutcome::Ignored),
                            }
                        } else {
                            let text = self
                                .questions
                                .drafts
                                .get(&key)
                                .map(|draft| draft.composer.text())
                                .unwrap_or_default();
                            crate::worker::runtime::WorkerAnswer::Text { value: text }
                        }
                    }
                    // Info pages answer nothing — Enter is inert.
                    _ => return Some(InputOutcome::Ignored),
                };
                Some(InputOutcome::AnswerQuestion(key, answer))
            }
            // Text editing for pi/generic pages.
            KeyCode::Char(c) if !ctrl && !alt && (is_pi_text || method == "_ga/input") => {
                if let Some(draft) = self.question_draft_mut() {
                    draft.composer.insert_char(c);
                    draft.note = None;
                }
                Some(InputOutcome::Ignored)
            }
            KeyCode::Backspace if is_pi_text || method == "_ga/input" => {
                if let Some(draft) = self.question_draft_mut() {
                    draft.composer.backspace();
                    draft.note = None;
                }
                Some(InputOutcome::Ignored)
            }
            KeyCode::Delete if is_pi_text || method == "_ga/input" => {
                if let Some(draft) = self.question_draft_mut() {
                    draft.composer.delete_forward();
                }
                Some(InputOutcome::Ignored)
            }
            KeyCode::Left if is_pi_text || method == "_ga/input" => {
                if let Some(draft) = self.question_draft_mut() {
                    draft.composer.move_left();
                }
                Some(InputOutcome::Ignored)
            }
            KeyCode::Right if is_pi_text || method == "_ga/input" => {
                if let Some(draft) = self.question_draft_mut() {
                    draft.composer.move_right();
                }
                Some(InputOutcome::Ignored)
            }
            _ => Some(InputOutcome::Ignored),
        }
    }

    fn insert_newline(&mut self) {
        self.input.composer.insert_char('\n');
    }

    fn select_worker(&mut self, delta: isize) {
        if self.worker_pane.workers.is_empty() {
            return;
        }
        let n = self.worker_pane.workers.len() as isize;
        self.worker_pane.selected_worker =
            (self.worker_pane.selected_worker as isize + delta).rem_euclid(n) as usize;
        self.focus = Focus::WorkerList;
        self.worker_pane.worker_tab = WorkerTab::Delegation;
        self.worker_pane.detail_scroll = ScrollPosition::Offset(0);
        // A worker switch clears selections (plan §5.4.4).
        self.invalidate_selection();
    }
    fn change_tab(&mut self, delta: isize) {
        let n = 4isize;
        let i = match self.worker_pane.worker_tab {
            WorkerTab::Delegation => 0,
            WorkerTab::Execution => 1,
            WorkerTab::Activity => 2,
            WorkerTab::Result => 3,
        };
        self.worker_pane.worker_tab = match (i + delta).rem_euclid(n) {
            0 => WorkerTab::Delegation,
            1 => WorkerTab::Execution,
            2 => WorkerTab::Activity,
            _ => WorkerTab::Result,
        };
        self.worker_pane.detail_scroll = ScrollPosition::Offset(0);
        self.focus = Focus::WorkerDetails;
        // A tab switch clears selections (plan §5.4.4).
        self.invalidate_selection();
    }
    pub(super) fn scroll_detail_pub(&mut self, delta: isize) {
        let current = match self.worker_pane.detail_scroll {
            ScrollPosition::Tail => self.worker_pane.detail_max,
            ScrollPosition::Offset(n) => n.min(self.worker_pane.detail_max),
        };
        let next = if delta < 0 {
            current.saturating_sub(delta.unsigned_abs())
        } else {
            current
                .saturating_add(delta as usize)
                .min(self.worker_pane.detail_max)
        };
        self.worker_pane.detail_scroll = if next == self.worker_pane.detail_max {
            ScrollPosition::Tail
        } else {
            ScrollPosition::Offset(next)
        };
    }
    pub(super) fn scroll_by(&mut self, delta: isize) {
        let current = match self.transcript.conversation_scroll {
            ScrollPosition::Tail => self.transcript.conversation_max,
            ScrollPosition::Offset(n) => n.min(self.transcript.conversation_max),
        };
        let next = if delta < 0 {
            current.saturating_sub(delta.unsigned_abs())
        } else {
            current
                .saturating_add(delta as usize)
                .min(self.transcript.conversation_max)
        };
        self.transcript.conversation_scroll = if next == self.transcript.conversation_max {
            ScrollPosition::Tail
        } else {
            ScrollPosition::Offset(next)
        };
        // Positive movement consumes the growth the hint announced —
        // reset AFTER the position update, never when the user is
        // already at the bottom with nothing new (redesign §2.3).
        if delta > 0 {
            self.transcript.new_since_scroll = false;
        }
    }

    /// The jump-to-bottom hint / Ctrl+L: land at the tail AND clear
    /// the new-content hint — both in one visible frame, never one
    /// without the other (redesign §2.3).
    pub(super) fn jump_to_latest(&mut self) {
        self.transcript.conversation_scroll = ScrollPosition::Tail;
        self.transcript.new_since_scroll = false;
    }
}

#[cfg(test)]
mod worker_control_tests {
    use super::*;
    use crate::worker::WorkerEvent;
    use crate::worker::runtime::WorkerAddress;
    #[test]
    fn busy_ui_submits_worker_controls_but_retains_ordinary_drafts() {
        let mut ui = Ui::new();
        ui.busy = true;
        ui.event(WorkerEvent::Queued {
            task_id: "task".into(),
            delegation_prompt: "task".into(),
            resumed_from: None,
        });
        ui.event(WorkerEvent::ControlReady {
            address: WorkerAddress {
                task_id: "task".into(),
                generation: uuid::Uuid::new_v4(),
            },
        });
        ui.focus = Focus::Input;
        ui.paste("ordinary prompt");
        assert!(matches!(
            ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            InputOutcome::Ignored
        ));
        assert!(!ui.input.composer.is_empty());
        ui.input.composer.clear();
        ui.paste("/worker answer q1 multiline\nvalue");
        assert!(matches!(
            ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            InputOutcome::Command(command) if command == "/worker answer q1 multiline\nvalue"
        ));
    }

    use crossterm::event::KeyEvent;

    /// §8.1 busy invariance: `/help`, `/theme dark`, `/mouse off`,
    /// `/copy` submit while a turn runs; plain text does not.
    #[test]
    fn busy_ui_allows_local_ui_commands() {
        for command in [
            "/help",
            "/theme dark",
            "/mouse off",
            "/copy",
            "exit",
            "/exit",
        ] {
            let mut ui = Ui::new();
            ui.busy = true;
            ui.focus = Focus::Input;
            ui.input.composer.set_text(command);
            assert!(
                matches!(
                    ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                    InputOutcome::Command(_)
                ),
                "{command} must submit while busy"
            );
        }
        let mut ui = Ui::new();
        ui.busy = true;
        ui.focus = Focus::Input;
        ui.input.composer.set_text("plain prompt");
        assert!(
            matches!(
                ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                InputOutcome::Ignored
            ),
            "plain text never submits while busy"
        );
        assert!(!ui.input.composer.is_empty());
    }

    /// P1: outside the input focus no character is inserted, no
    /// backspace deletes, no enter submits, and bare Up/Down recall
    /// §4.2 browse-focus reflow: printable characters, Backspace and
    /// Delete without ctrl/alt return the focus to the input box AND
    /// land in the composer on the same keystroke. Enter NEVER
    /// reflows (it only toggles folds); ctrl/alt chords stay inert.
    #[test]
    fn keys_outside_input_refocus_and_insert() {
        // A printable character at browse focus reflows and inserts.
        let mut ui = Ui::new();
        ui.focus = Focus::Conversation;
        ui.key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
        assert_eq!(ui.focus, Focus::Input, "printable reflows to input");
        assert_eq!(ui.input.composer.text(), "h", "the same keystroke lands");
        // Backspace at browse focus reflows (and deletes nothing in an
        // empty draft, but must NOT be swallowed silently).
        let mut ui = Ui::new();
        ui.focus = Focus::Conversation;
        ui.input.composer.set_text("ab");
        ui.key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(ui.focus, Focus::Input);
        assert_eq!(
            ui.input.composer.text(),
            "a",
            "backspace edits after reflow"
        );
        // Enter never reflows: at browse focus it only toggles folds.
        let mut ui = Ui::new();
        ui.focus = Focus::Conversation;
        ui.input.composer.set_text("draft");
        ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(ui.focus, Focus::Conversation, "Enter never reflows");
        assert!(
            !matches!(
                ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                InputOutcome::Command(_)
            ),
            "Enter at browse focus never submits"
        );
        // Ctrl chords stay inert at browse focus: no reflow, no edit.
        let mut ui = Ui::new();
        ui.focus = Focus::Conversation;
        ui.input.composer.set_text("ab");
        ui.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(ui.focus, Focus::Conversation, "ctrl chord never reflows");
        assert_eq!(ui.input.composer.text(), "ab", "ctrl chord never edits");
    }

    /// §5.2.4: bare Up recalls history once the caret is on the first
    /// visual row; the pre-recall draft returns when walking back down.
    #[test]
    fn up_at_first_row_recalls_history() {
        let mut ui = Ui::new();
        ui.focus = Focus::Input;
        ui.input.input_width = 80;
        ui.input.composer.push_history("first".into());
        ui.input.composer.push_history("second".into());
        ui.input.composer.set_text("draft");
        // A single-line draft: the caret is already on the first row.
        ui.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(ui.input.composer.text(), "second");
        ui.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(ui.input.composer.text(), "first");
        ui.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(ui.input.composer.text(), "second");
        ui.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(ui.input.composer.text(), "draft", "the saved draft returns");
        // A manual edit ends the recall.
        ui.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        ui.key(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE));
        assert!(!ui.input.composer.recalling());
    }

    /// P1/§5.2.4: inside a multi-line draft bare Up/Down move the caret
    /// between visual rows before touching history.
    #[test]
    fn bare_arrows_move_caret_not_history() {
        let mut ui = Ui::new();
        ui.focus = Focus::Input;
        ui.input.input_width = 80;
        ui.input.composer.push_history("earlier".into());
        ui.input.composer.set_text("line one\nline two");
        let before = ui.input.composer.cursor();
        ui.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert!(
            ui.input.composer.cursor() != before,
            "the caret moved within the draft"
        );
        assert_eq!(
            ui.input.composer.text(),
            "line one\nline two",
            "the draft is untouched"
        );
    }

    /// P1: Ctrl+C clears a non-empty draft without emitting the
    /// interrupt; with an empty draft it reports the press.
    #[test]
    fn ctrl_c_clears_draft_before_interrupt() {
        let mut ui = Ui::new();
        ui.focus = Focus::Input;
        ui.input.composer.set_text("draft");
        assert!(
            matches!(
                ui.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
                InputOutcome::Ignored
            ),
            "the draft-clearing press stays local"
        );
        assert!(ui.input.composer.is_empty());
        assert!(
            matches!(
                ui.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
                InputOutcome::CtrlC
            ),
            "an empty-draft Ctrl+C reports the press for the stop decision"
        );
    }

    /// §5.2.4: Ctrl+U clears the whole input, exactly as the baseline.
    #[test]
    fn ctrl_u_clears_whole_input() {
        let mut ui = Ui::new();
        ui.focus = Focus::Input;
        ui.input.composer.set_text("multi\nline\ndraft");
        ui.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert!(ui.input.composer.is_empty());
    }

    /// §5.2.4: Shift+Enter / Alt+Enter / Ctrl+J insert newlines and
    /// never submit.
    #[test]
    fn shift_enter_inserts_newline() {
        for key in [
            KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
        ] {
            let mut ui = Ui::new();
            ui.focus = Focus::Input;
            ui.input.composer.set_text("a");
            assert!(matches!(ui.key(key), InputOutcome::Ignored));
            assert_eq!(
                ui.input.composer.text(),
                "a\n",
                "newline inserted, nothing submitted"
            );
        }
    }

    /// §5.2.7: completion accept and Enter-never-submits behavior.
    #[test]
    fn completion_accepts_and_enter_does_not_submit() {
        let mut ui = Ui::new();
        ui.focus = Focus::Input;
        ui.input.composer.set_text("/mo");
        ui.refresh_completion();
        let view = ui.input.completion.clone().expect("slash completion opens");
        assert_eq!(view.candidates.first().map(String::as_str), Some("/model"));
        // Enter while candidates exist: accepts, does NOT submit.
        assert!(matches!(
            ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            InputOutcome::Ignored
        ));
        assert_eq!(ui.input.composer.text(), "/model ");
        // Exact command name: no candidates — Enter submits normally.
        let mut ui = Ui::new();
        ui.focus = Focus::Input;
        ui.input.composer.set_text("/theme");
        ui.refresh_completion();
        let view = ui
            .input
            .completion
            .clone()
            .expect("exact command still shows its description");
        assert!(!view.replaceable(), "an exact name has nothing to replace");
        assert_eq!(view.exact_command.as_deref(), Some("/theme"));
        assert!(matches!(
            ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            InputOutcome::Command(command) if command == "/theme"
        ));
    }

    /// §5.2.7: Esc closes exactly one layer — the completion — and the
    /// draft survives.
    #[test]
    fn esc_closes_completion_layer_first() {
        let mut ui = Ui::new();
        ui.focus = Focus::Input;
        ui.input.composer.set_text("/mo");
        ui.refresh_completion();
        assert!(ui.input.completion.is_some());
        ui.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(ui.input.completion.is_none(), "the popup closed");
        assert_eq!(ui.input.composer.text(), "/mo", "the draft survives");
        assert!(!ui.should_exit, "Esc consumed exactly one layer");
    }

    /// §8.1: `@` completion inserts the path with a trailing space.
    #[test]
    fn at_completion_ranks_and_inserts() {
        let mut ui = Ui::new();
        ui.focus = Focus::Input;
        let root = super::super::composer::WorkspaceRoot {
            path: std::path::PathBuf::from("/nonexistent-test-root"),
            relative: true,
        };
        ui.input.workspace_root = Some(Some(root.clone()));
        // Pre-seed the index as ready (the build itself is covered by
        // the file_walk tests).
        ui.input.file_index.entries =
            vec!["src/tui/render.rs".into(), "src/render_helper.rs".into()];
        ui.input.file_index.stale = false;
        ui.input.composer.set_text("@rend");
        ui.refresh_completion();
        let view = ui.input.completion.clone().expect("@ completion opens");
        assert_eq!(
            view.candidates.first().map(String::as_str),
            Some("src/tui/render.rs"),
            "{:?}",
            view.candidates
        );
        ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(ui.input.composer.text(), "@src/tui/render.rs ");
    }

    /// Esc 级联（重设计 §4.4）：任何状态、连按多少次，Esc 都绝不
    /// 退出程序。红测第一刀：空闲、空草稿、输入焦点时按 Esc，
    /// 旧代码会置 `should_exit = true`。
    #[test]
    fn esc_never_exits_and_cascades() {
        // 空闲 + 空草稿 + 输入焦点：Esc 不退出。
        let mut ui = Ui::new();
        ui.focus = Focus::Input;
        ui.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!ui.should_exit, "idle empty-draft Esc must never exit");
        // 浏览焦点：Esc 回输入框而不是退出。
        let mut ui = Ui::new();
        ui.focus = Focus::Conversation;
        ui.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!ui.should_exit, "browse-focus Esc must never exit");
        assert_eq!(ui.focus, Focus::Input, "browse-focus Esc returns home");
        // 连按 10 次：任何组合下 should_exit 恒 false。
        for busy in [false, true] {
            for draft in ["", "x"] {
                for focus in [Focus::Input, Focus::Conversation] {
                    let mut ui = Ui::new();
                    ui.busy = busy;
                    ui.focus = focus;
                    if !draft.is_empty() {
                        ui.input.composer.set_text(draft);
                    }
                    for _ in 0..10 {
                        ui.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
                        assert!(
                            !ui.should_exit,
                            "Esc never exits (busy={busy} draft={draft:?} focus={focus:?})"
                        );
                    }
                }
            }
        }

        // ---- full cascade, layer by layer ----
        // Draft with recall active: Esc restores the ORIGINAL draft
        // via cancel_recall — never pushes the recalled text again.
        let mut ui = Ui::new();
        ui.focus = Focus::Input;
        ui.input.composer.set_text("live draft");
        ui.input.composer.push_history("older input".to_owned());
        // Walk history: the composer now shows the recalled entry.
        ui.input.composer.recall_step(-1);
        assert_eq!(ui.input.composer.text(), "older input");
        assert!(ui.input.composer.recalling());
        ui.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!ui.should_exit);
        assert!(
            !ui.input.composer.recalling(),
            "Esc during recall ends the recall first"
        );
        assert_eq!(
            ui.input.composer.text(),
            "live draft",
            "the original draft is restored, never cleared"
        );
        // Second Esc with a non-empty live draft: pushes to history
        // and clears — text is never lost.
        ui.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(ui.input.composer.is_empty(), "second Esc clears the draft");
        assert!(
            ui.input.composer.history.iter().any(|h| h == "live draft"),
            "the cleared draft entered the recall stack"
        );
        assert!(!ui.should_exit);
        // Keyboard selection layer: Esc drops it before anything else.
        let mut ui = Ui::new();
        ui.push_answer("body");
        ui.ensure_layout(40);
        ui.focus = Focus::Conversation;
        ui.enter_kbd_select();
        ui.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(
            ui.selecting.kbd_select.is_none(),
            "Esc exits the keyboard selection"
        );
        assert!(!ui.should_exit);
        assert_eq!(
            ui.focus,
            Focus::Conversation,
            "the selection layer consumed the press — focus unmoved"
        );
        // …and the NEXT Esc takes the focus layer.
        ui.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(ui.focus, Focus::Input, "next Esc strips the focus layer");
        // Mouse selection layer: same one-layer-at-a-time discipline.
        let mut ui = Ui::new();
        ui.push_answer("body");
        ui.ensure_layout(40);
        ui.focus = Focus::Conversation;
        ui.selecting.selection = Some(((0, 0), (0, 1), 0));
        ui.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(
            ui.selecting.selection.is_none(),
            "Esc clears the mouse selection"
        );
        assert!(!ui.should_exit);
        assert_eq!(ui.focus, Focus::Conversation, "one layer per press");
    }

    /// §8.1: turn end invalidates the file index generation.
    #[test]
    fn index_invalidated_on_turn_end_marker() {
        let mut index = super::super::composer::FileIndex::default();
        index.stale = false;
        let generation = index.generation;
        index.invalidate();
        assert_eq!(index.generation, generation + 1);
        assert!(index.stale);
    }

    // ================= redesign §6.2-C: focus & keys =================

    /// Input-focus PgUp scrolls the conversation WITHOUT migrating the
    /// focus, by exactly one page of the last painted frame.
    #[test]
    fn input_focus_pageup_scrolls_without_refocusing() {
        let mut ui = Ui::new();
        for n in 0..40 {
            ui.push_answer(format!("row-{n}").as_str());
        }
        ui.ensure_layout(40);
        ui.transcript.conversation_max = 30;
        let rect = super::super::hitmap::PaneGeom {
            rect: ratatui::layout::Rect {
                x: 0,
                y: 0,
                width: 30,
                height: 22,
            },
            first_row: 0,
            content_w: 28,
            thumb: None,
        };
        ui.hitmap.push_geom(Pane::Conversation, rect);
        ui.focus = Focus::Input;
        ui.key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        assert_eq!(ui.focus, Focus::Input, "PgUp never migrates the focus");
        assert_eq!(
            ui.transcript.conversation_scroll,
            ScrollPosition::Offset(30 - 20),
            "one page = visible-2 = 20 rows"
        );
    }

    /// An unmoved click on conversation content, a worker row or a
    /// detail tab never moves the focus away from the input box —
    /// while the click's own SEMANTIC effect still lands (redesign
    /// §4.6). All three targets dispatch through real `ui.mouse(...)`
    /// press/release pairs.
    #[test]
    fn clicks_never_steal_input_focus() {
        use crate::tui::hitmap::HitTarget;
        use crate::tui::state::WorkerTab;
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let click = |ui: &mut Ui, x: u16, y: u16| {
            for kind in [
                MouseEventKind::Down(MouseButton::Left),
                MouseEventKind::Up(MouseButton::Left),
            ] {
                ui.mouse(MouseEvent {
                    kind,
                    column: x,
                    row: y,
                    modifiers: KeyModifiers::NONE,
                });
            }
        };
        let target_rect = ratatui::layout::Rect {
            x: 0,
            y: 0,
            width: 30,
            height: 10,
        };

        // ---- Pane::Conversation ----
        let mut ui = Ui::new();
        ui.push_answer("body");
        ui.ensure_layout(40);
        ui.focus = Focus::Input;
        ui.hitmap
            .push(target_rect, HitTarget::Pane(Pane::Conversation));
        click(&mut ui, 5, 2);
        assert_eq!(ui.focus, Focus::Input, "pane clicks never steal focus");

        // ---- HitTarget::Worker: the row SELECTS its worker ----
        let mut ui = Ui::new();
        for id in ["w1", "w2"] {
            ui.event(crate::worker::WorkerEvent::Queued {
                task_id: id.into(),
                delegation_prompt: "task".into(),
                resumed_from: None,
            });
        }
        ui.worker_pane.selected_worker = 0;
        ui.focus = Focus::Input;
        ui.hitmap.push(target_rect, HitTarget::Worker("w2".into()));
        click(&mut ui, 5, 2);
        assert_eq!(
            ui.worker_pane
                .workers
                .get(ui.worker_pane.selected_worker)
                .map(|w| w.track.task_id.as_str()),
            Some("w2"),
            "clicking the worker row selects that worker"
        );
        assert_eq!(ui.focus, Focus::Input, "worker clicks never steal focus");

        // ---- HitTarget::Tab: the click SWITCHES the detail tab ----
        let mut ui = Ui::new();
        ui.focus = Focus::Input;
        ui.worker_pane.worker_tab = WorkerTab::Delegation;
        ui.hitmap
            .push(target_rect, HitTarget::Tab(WorkerTab::Execution));
        click(&mut ui, 5, 2);
        assert_eq!(
            ui.worker_pane.worker_tab,
            WorkerTab::Execution,
            "clicking a tab switches the detail tab"
        );
        assert_eq!(ui.focus, Focus::Input, "tab clicks never steal focus");
    }

    /// `v` at a browse focus enters the keyboard selection through
    /// the REAL key dispatch — never a direct `enter_kbd_select()`
    /// shortcut (redesign §5.4.6). Both scrollable panes are covered.
    #[test]
    fn v_key_enters_keyboard_selection_at_browse_focus() {
        for focus in [Focus::Conversation, Focus::WorkerDetails] {
            let mut ui = Ui::new();
            ui.push_answer("body");
            ui.ensure_layout(40);
            ui.focus = focus;
            assert!(ui.selecting.kbd_select.is_none());
            ui.key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE));
            let sel = ui
                .selecting
                .kbd_select
                .as_ref()
                .unwrap_or_else(|| panic!("v at {focus:?} enters the keyboard selection"));
            let pane = match focus {
                Focus::Conversation => Pane::Conversation,
                Focus::WorkerDetails => Pane::WorkerDetails,
                _ => unreachable!(),
            };
            assert_eq!(sel.pane, pane, "the selection opens in the focused pane");
        }
        // At the input focus the same key is just a draft character —
        // keyboard selection is a browse-focus facility.
        let mut ui = Ui::new();
        ui.focus = Focus::Input;
        ui.key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE));
        assert!(
            ui.selecting.kbd_select.is_none(),
            "no selection at the input focus"
        );
        assert_eq!(ui.input.composer.text(), "v", "the key lands in the draft");
    }

    /// Keyboard selection: an unbound editing key exits the selection
    /// and lands in the composer on the same keystroke; an unbound
    /// non-editing key exits and redispatches WITHOUT changing focus.
    #[test]
    fn kbd_select_unbound_keys_exit_and_split() {
        let mut ui = Ui::new();
        ui.push_answer("body text");
        ui.ensure_layout(40);
        ui.focus = Focus::Conversation;
        ui.enter_kbd_select();
        assert!(ui.selecting.kbd_select.is_some());
        // `e` is printable: selection exits, focus returns home, the
        // same keystroke lands in the draft.
        ui.key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
        assert!(
            ui.selecting.kbd_select.is_none(),
            "unbound key exits selection"
        );
        assert_eq!(ui.focus, Focus::Input);
        assert_eq!(
            ui.input.composer.text(),
            "e",
            "editing keys land in the draft"
        );
        // Tab: exits the selection and redispatches at the CURRENT
        // focus — no forced refocus.
        let mut ui = Ui::new();
        ui.push_answer("body text");
        ui.ensure_layout(40);
        ui.focus = Focus::Conversation;
        ui.enter_kbd_select();
        ui.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert!(ui.selecting.kbd_select.is_none());
        // Tab redispatched at the CURRENT focus: Conversation with no
        // workers cycles onward to Input — a normal cycle outcome, not
        // a forced refocus before the key. Proof it redispatched:
        // without the fall-through the focus would still be the
        // selection's pane with no change at all.
        assert_eq!(
            ui.focus,
            Focus::Input,
            "Tab cycles onward from Conversation (no workers) — proof of redispatch"
        );
    }

    /// Pasting at a browse focus reflows into the composer and clears
    /// both selection modes.
    #[test]
    fn paste_at_browse_focus_reflows_and_clears_selection() {
        let mut ui = Ui::new();
        ui.push_answer("body");
        ui.focus = Focus::Conversation;
        ui.enter_kbd_select();
        ui.paste("pasted");
        assert_eq!(ui.focus, Focus::Input);
        assert!(
            ui.selecting.kbd_select.is_none(),
            "paste clears keyboard selection"
        );
        assert_eq!(ui.input.composer.text(), "pasted");
        // The mouse selection highlight clears as well.
        let mut ui = Ui::new();
        ui.push_answer("body");
        ui.ensure_layout(40);
        ui.focus = Focus::Conversation;
        ui.selecting.selection = Some(((0, 0), (0, 1), 0));
        ui.paste("pasted");
        assert!(
            ui.selecting.selection.is_none(),
            "paste clears the mouse selection"
        );
        assert_eq!(ui.focus, Focus::Input);
        assert_eq!(ui.input.composer.text(), "pasted");
    }

    /// Ctrl+D's three cases (redesign §4.5): focused question cancels;
    /// a non-empty draft deletes forward; a truly idle empty draft
    /// exits through the `exit` command path. Everywhere else: inert.
    #[test]
    fn ctrl_d_three_cases() {
        // Case 3: busy input focus — strictly inert.
        let mut ui = Ui::new();
        ui.busy = true;
        ui.focus = Focus::Input;
        let outcome = ui.key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert!(matches!(outcome, InputOutcome::Ignored));
        assert!(!ui.should_exit);
        // Case 2a: non-empty draft deletes forward, never exits.
        let mut ui = Ui::new();
        ui.focus = Focus::Input;
        ui.input.composer.set_text("ab");
        let outcome = ui.key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert!(matches!(outcome, InputOutcome::Ignored));
        assert!(!ui.should_exit, "Ctrl+D never exits with a live draft");
        // Case 2b: idle + empty + nothing pending → Command("exit").
        let mut ui = Ui::new();
        ui.focus = Focus::Input;
        let outcome = ui.key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert!(
            matches!(outcome, InputOutcome::Command(ref c) if c == "exit"),
            "idle empty Ctrl+D exits through the exit command"
        );
        // Browse focus: strictly inert, no reflow.
        let mut ui = Ui::new();
        ui.focus = Focus::Conversation;
        let outcome = ui.key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert!(matches!(outcome, InputOutcome::Ignored));
        assert_eq!(ui.focus, Focus::Conversation, "browse Ctrl+D never reflows");
        // Case 2a precise: the cursor mid-draft deletes FORWARD one
        // grapheme — never the whole draft, never backward.
        let mut ui = Ui::new();
        ui.focus = Focus::Input;
        ui.input.composer.set_text("abc");
        // Cursor starts at the end; move it home so a forward delete
        // removes 'a'.
        ui.input.composer.move_line_edge(false);
        let outcome = ui.key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert!(matches!(outcome, InputOutcome::Ignored));
        assert_eq!(
            ui.input.composer.text(),
            "bc",
            "mid-draft Ctrl+D deletes forward"
        );
        // Case 1: a focused question at Questions focus cancels.
        let mut ui = Ui::new();
        ui.questions.enqueue(
            crate::tui::hitmap::QuestionKey {
                address: crate::worker::runtime::WorkerAddress {
                    task_id: "task-a".into(),
                    generation: uuid::Uuid::new_v4(),
                },
                request_id: "req-a".into(),
            },
            crate::worker::runtime::WorkerQuestion {
                request_id: "req-a".into(),
                method: "_pi/input".into(),
                title: "input?".into(),
                details: serde_json::json!({}),
                instance: 1,
            },
        );
        ui.questions.open = true;
        ui.focus = Focus::Questions;
        let outcome = ui.key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert!(
            matches!(outcome, InputOutcome::CancelQuestion(_)),
            "Ctrl+D on a focused question cancels it"
        );
        // kbd_select active at browse focus: Ctrl+D exits the
        // selection FIRST — movement keys are free afterwards.
        let mut ui = Ui::new();
        ui.push_answer("body");
        ui.ensure_layout(40);
        ui.focus = Focus::Conversation;
        ui.enter_kbd_select();
        let outcome = ui.key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert!(matches!(outcome, InputOutcome::Ignored));
        assert!(
            ui.selecting.kbd_select.is_none(),
            "Ctrl+D exits the selection"
        );
        assert!(
            ui.selecting.selection.is_none(),
            "the mouse highlight clears too"
        );
        assert_eq!(ui.focus, Focus::Conversation, "focus never moved");
    }
}
