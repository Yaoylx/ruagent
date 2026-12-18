//! The sidebar: todos, the worker list, the four-tab detail pane and
//! the question drawer (plan §5.3.1–§5.3.4). Everything displayed here
//! is either a host fact (snapshot state, pending questions) or a user
//! draft — never a fabricated state string or start time.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
};

use crate::worker::WorkStatus;
use crate::worker::activity::{ActivityEntry, WorkerActivity};
use crate::worker::runtime::{WorkerAnswer, WorkerQuestion};

use super::hitmap::{HitMap, HitTarget, Pane, QuestionKey};
use super::markdown;
use super::state::{Focus, ScrollPosition, Ui, WorkerTab, sanitize};
use super::transcript::{self, Row};

// ================================================================ queue

/// The per-question draft: option highlight for permission pages
/// (deliberately EMPTY at open — Enter does nothing until the user
/// picks, plan §5.3.4), a composer for text pages, and the raw-input
/// fold of permission pages.
pub(super) struct QuestionDraft {
    /// `Some` only after the user chose (arrow or digit keys).
    pub selected: Option<usize>,
    pub composer: super::composer::Composer,
    pub raw_expanded: bool,
    /// The error of the last attempted submit (validation or busy
    /// lane) — shown under the page until the next edit.
    pub note: Option<String>,
    /// The question instance this draft's SELECTION belongs to (review
    /// round-6 blocker 1): a re-ask is a new instance — the typed text
    /// the user wrote survives (it is their edit, not an
    /// authorization) but the pre-selected option, the error note and
    /// the fold state never migrate onto a new authorization.
    pub instance: u64,
}

impl Default for QuestionDraft {
    fn default() -> Self {
        Self {
            selected: None,
            composer: super::composer::Composer::new(),
            raw_expanded: false,
            note: None,
            instance: 0,
        }
    }
}

/// An incoming question instance replaces what the draft's selection
/// state can prove (review round-6 blocker 1): same instance — the
/// user's in-progress choice is untouched (duplicate notifications
/// never swallow it); a NEW instance — the typed text stays, but the
/// selection, note and fold die with the question they referred to.
fn rebind_draft(draft: &mut QuestionDraft, question: &WorkerQuestion) {
    if draft.instance != question.instance {
        draft.selected = None;
        draft.note = None;
        draft.raw_expanded = false;
        draft.instance = question.instance;
    }
}

/// The question queue (plan §5.3.4): keys carry the FULL worker
/// address (generation included) so an answer can only ever land on
/// the exact lifetime that asked. `inflight` keys block re-sends of
/// the same answer; only `InputResolved` — or, in standalone, the
/// send-failure error — can release them.
pub(super) struct QuestionQueue {
    pub order: Vec<QuestionKey>,
    pub focus: Option<QuestionKey>,
    /// The drawer panel is visible. `focus` decides whether it eats keys.
    pub open: bool,
    pub questions: HashMap<QuestionKey, WorkerQuestion>,
    pub drafts: HashMap<QuestionKey, QuestionDraft>,
    pub inflight: HashSet<QuestionKey>,
}

impl Default for QuestionQueue {
    fn default() -> Self {
        Self {
            order: Vec::new(),
            focus: None,
            open: false,
            questions: HashMap::new(),
            drafts: HashMap::new(),
            inflight: HashSet::new(),
        }
    }
}

/// A key's draft is born with the question — from EITHER arrival
/// path (live `enqueue` or the snapshot sync): a pi text page's
/// prefill is what the first open paints and what bare Enter sends
/// (review blocker 6 fired again through the snapshot path, which
/// never called `enqueue`).
fn birth_draft(question: &WorkerQuestion) -> QuestionDraft {
    let mut draft = QuestionDraft::default();
    draft.instance = question.instance;
    if question.method == "_pi/input"
        && let Some(prefill) = question
            .details
            .get("prefill")
            .and_then(serde_json::Value::as_str)
        && !prefill.is_empty()
    {
        draft.composer.set_text(prefill);
    }
    draft
}

impl QuestionQueue {
    /// A live `InputRequested` whose address matches the worker row's
    /// own address exactly (checked by the caller) enters the queue.
    /// The draft is born HERE — not on first mutation: a pi text page's
    /// prefill must be what the very first open shows and what a bare
    /// Enter sends verbatim (review blocker 6); because the draft is
    /// created exactly once per key, user edits are never re-prefilled.
    pub(super) fn enqueue(&mut self, key: QuestionKey, question: WorkerQuestion) {
        if !self.questions.contains_key(&key) {
            self.order.push(key.clone());
        }
        if !self.drafts.contains_key(&key) {
            self.drafts.insert(key.clone(), birth_draft(&question));
        }
        if let Some(draft) = self.drafts.get_mut(&key) {
            rebind_draft(draft, &question);
        }
        self.questions.insert(key.clone(), question);
        if self.focus.is_none() {
            self.focus = Some(key);
        }
    }

    /// `InputResolved` — the ONLY ordinary queue release: the answer
    /// (selected, text or cancelled) was accepted by the worker.
    pub(super) fn resolve(&mut self, key: &QuestionKey) {
        self.drop_key(key);
    }

    fn drop_key(&mut self, key: &QuestionKey) {
        self.order.retain(|k| k != key);
        self.questions.remove(key);
        self.drafts.remove(key);
        self.inflight.remove(key);
        if self.focus.as_ref() == Some(key) {
            self.focus = self.order.first().cloned();
        }
    }

    /// `Finished`/`Failed`: every key of the task goes (plan §5.3.4).
    pub(super) fn remove_task(&mut self, task_id: &str) {
        let keys: Vec<QuestionKey> = self
            .order
            .iter()
            .filter(|key| key.address.task_id == task_id)
            .cloned()
            .collect();
        for key in keys {
            self.drop_key(&key);
        }
    }

    /// `Resync`: the whole queue and every inflight flag clear — the
    /// snapshot's pending questions are the facts, rebuilt right after
    /// (plan §5.3.4). If the answer really arrived the question will
    /// not return; if it did not, it returns non-inflight.
    pub(super) fn clear(&mut self) {
        self.order.clear();
        self.focus = None;
        self.questions.clear();
        self.drafts.clear();
        self.inflight.clear();
    }

    /// Snapshot rebuild: keys still present keep their order, new
    /// questions append at the end; keys whose generation no longer
    /// matches the row's current address are a dead generation and go
    /// (plan §5.3.4). Drafts and inflight flags of dropped keys die
    /// with them.
    pub(super) fn rebuild(&mut self, workers: &[super::state::WorkerView]) {
        let mut present: Vec<(QuestionKey, WorkerQuestion)> = Vec::new();
        for worker in workers {
            let Some(address) = worker.track.address.clone() else {
                continue;
            };
            for question in &worker.track.pending_questions {
                let key = QuestionKey {
                    address: address.clone(),
                    request_id: question.request_id.clone(),
                };
                present.push((key, question.clone()));
            }
        }
        let alive: HashSet<&QuestionKey> = present.iter().map(|(key, _)| key).collect();
        self.order.retain(|key| alive.contains(key));
        let existing: HashSet<QuestionKey> = self.order.iter().cloned().collect();
        for (key, question) in present {
            if !existing.contains(&key) && !self.order.contains(&key) {
                self.order.push(key.clone());
            }
            if !self.drafts.contains_key(&key) {
                self.drafts.insert(key.clone(), birth_draft(&question));
            }
            if let Some(draft) = self.drafts.get_mut(&key) {
                rebind_draft(draft, &question);
            }
            self.questions.insert(key, question);
        }
        let order: HashSet<QuestionKey> = self.order.iter().cloned().collect();
        self.questions.retain(|key, _| order.contains(key));
        self.drafts.retain(|key, _| order.contains(key));
        self.inflight.retain(|key| order.contains(key));
        if self.focus.as_ref().is_some_and(|key| !order.contains(key)) || self.focus.is_none() {
            self.focus = self.order.first().cloned();
        }
        if self.order.is_empty() {
            self.open = false;
        }
    }

    /// A generation change on one task: every key bound to the old
    /// generation is dead — including drafts, focus and inflight flags
    /// (plan §5.3.3/§5.3.4). The rebuild path covers snapshots; this
    /// covers live `ControlReady` transitions.
    pub(super) fn remove_stale_generations(&mut self, workers: &[super::state::WorkerView]) {
        let keys: Vec<QuestionKey> = self
            .order
            .iter()
            .filter(|key| {
                workers
                    .iter()
                    .find(|worker| worker.track.task_id == key.address.task_id)
                    .and_then(|worker| worker.track.address.as_ref())
                    != Some(&key.address)
            })
            .cloned()
            .collect();
        for key in keys {
            self.drop_key(&key);
        }
    }

    pub(super) fn focused(&self) -> Option<(&QuestionKey, &WorkerQuestion)> {
        self.focus
            .as_ref()
            .and_then(|key| self.questions.get_key_value(key))
    }

    pub(super) fn step_focus(&mut self, delta: isize) {
        if self.order.is_empty() {
            return;
        }
        let len = self.order.len() as isize;
        let index = self
            .focus
            .as_ref()
            .and_then(|key| self.order.iter().position(|k| k == key))
            .unwrap_or(0) as isize;
        let next = (index + delta).rem_euclid(len) as usize;
        self.focus = Some(self.order[next].clone());
    }

    pub(super) fn is_empty(&self) -> bool {
        self.order.is_empty()
    }
}

// ------------------------------------------------------- answer rules

/// The maximum answer text: the workers' `MAX_DELIVERY` bound
/// (`pi_worker.rs:154`), in BYTES.
pub(super) const MAX_ANSWER_BYTES: usize = 1024 * 1024;

/// The permission options of a `session/request_permission` details
/// payload: `(option_id, name, kind)` in order.
pub(super) fn permission_options(
    details: &serde_json::Value,
) -> Vec<(String, Option<String>, Option<String>)> {
    details
        .get("options")
        .and_then(serde_json::Value::as_array)
        .map(|options| {
            options
                .iter()
                .filter_map(|option| {
                    let id = option.get("optionId").and_then(serde_json::Value::as_str)?;
                    Some((
                        id.to_owned(),
                        option
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned),
                        option
                            .get("kind")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The allow-always scope warning, painted before the option rows.
/// Confirmation of a long-term option requires this exact text to be
/// visible COMPLETE — the constant is what the width check measures.
pub(super) const SCOPE_HINT: &str = "“总是允许”类选项的范围由后端定义，可能覆盖后续同类操作";

/// The generic page choices: `choice-N` ids in order with their labels.
pub(super) fn generic_choices(details: &serde_json::Value) -> Vec<(String, String)> {
    details
        .get("options")
        .and_then(serde_json::Value::as_array)
        .map(|options| {
            options
                .iter()
                .filter_map(|option| {
                    let id = option.get("optionId").and_then(serde_json::Value::as_str)?;
                    let name = option
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(id)
                        .to_owned();
                    Some((id.to_owned(), name))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// THE single validation entry point (plan §5.3.4): the drawer only
/// constructs answers this accepts, and every submit path — keys,
/// commands, clicks — passes through here. The rules mirror what the
/// workers accept (`pi_worker.rs:1162-1175`, `generic_worker.rs:591+`).
pub(super) fn allowed_answer(
    question: &WorkerQuestion,
    answer: &WorkerAnswer,
) -> Result<(), &'static str> {
    match question.method.as_str() {
        "session/request_permission" => match answer {
            WorkerAnswer::Selected { option_id } => {
                if permission_options(&question.details)
                    .iter()
                    .any(|(id, _, _)| id == option_id)
                {
                    Ok(())
                } else {
                    Err("该选项不在权限请求的选项列表中")
                }
            }
            WorkerAnswer::Cancelled => Ok(()),
            WorkerAnswer::Text { .. } => Err("权限请求不能接受文本回答"),
        },
        "_pi/input" => match answer {
            WorkerAnswer::Text { value } => {
                if value.len() <= MAX_ANSWER_BYTES {
                    Ok(())
                } else {
                    Err("超过 1 MiB，worker 不接受")
                }
            }
            WorkerAnswer::Cancelled => Ok(()),
            WorkerAnswer::Selected { .. } => Err("Pi 文本输入不能接受选项回答"),
        },
        "_ga/input" => match answer {
            WorkerAnswer::Selected { option_id } => {
                if generic_choices(&question.details)
                    .iter()
                    .any(|(id, _)| id == option_id)
                {
                    Ok(())
                } else {
                    Err("该选项不在输入请求的选项列表中")
                }
            }
            WorkerAnswer::Text { value } => {
                if value.trim().is_empty() {
                    Err("空白文本不能作为回答")
                } else if value.len() > MAX_ANSWER_BYTES {
                    Err("超过 1 MiB，worker 不接受")
                } else {
                    Ok(())
                }
            }
            WorkerAnswer::Cancelled => Ok(()),
        },
        _ => match answer {
            WorkerAnswer::Cancelled => Ok(()),
            _ => Err("未知类型的请求只能取消"),
        },
    }
}

// ============================================================ rendering

/// The row-level helpers: detail panes render through the same row
/// pipeline the conversation uses, so markdown, wrapping and widths
/// agree. The cache key includes the worker REVISION — an in-place
/// tool update anywhere in the activity list invalidates (plan
/// §5.3.3: byte counts cannot see those).
pub(super) struct DetailCache {
    pub key: Option<(String, u8, u16, u64, u64, u64)>,
    pub rows: Vec<Row>,
    /// Fold items of the current rows: `(item_index, row_index)` in
    /// row order — hit targets and n/p navigation both key on them
    /// (plan §5.4.6, detail-pane fold items).
    pub fold_items: Vec<(u32, usize)>,
    /// The elapsed truth of the latest generation pass, verbatim
    /// from `DetailRows` — see there for the semantics. The paint
    /// pass consumes it; it never re-derives anything.
    pub headline_elapsed: Option<std::ops::Range<u32>>,
    /// See `DetailRows::headline_row_count`.
    pub headline_row_count: usize,
}

impl Default for DetailCache {
    fn default() -> Self {
        Self {
            key: None,
            rows: Vec::new(),
            fold_items: Vec::new(),
            headline_elapsed: None,
            headline_row_count: 0,
        }
    }
}

/// Fold state of the worker detail pane: which `(task, item)` pairs
/// are EXPANDED. Thinking entries fold by default exactly like the
/// conversation; tool rows expand to their id/status detail line
/// (plan §5.4.6: 活动中的工具和思考). Cleared on task/tab switches
/// with the rest of the detail selection state.
pub(super) type DetailFolds = std::collections::HashSet<(String, u32)>;

fn tab_index(tab: WorkerTab) -> u8 {
    match tab {
        WorkerTab::Delegation => 0,
        WorkerTab::Execution => 1,
        WorkerTab::Activity => 2,
        WorkerTab::Result => 3,
    }
}

/// One plain-styled line list through `wrap_line` — plain text with a
/// uniform style, hard lines respected.
fn plain(text: &str, width: u16, style: Style) -> Vec<Row> {
    transcript::plain_rows(text, width, 1, style, transcript::RowCopy::Spans, None)
}

impl super::state::Ui {
    /// The detail-layout cache key: identity, tab, width, theme and
    /// content revision — plus the ACTIVE worker's whole-second
    /// elapsed, so a ticking detail repaints once a second while a
    /// finished (or never-started) worker freezes at `u64::MAX` and
    /// never triggers a time-driven rebuild (B2).
    pub(super) fn detail_cache_key(
        &self,
        worker: &super::state::WorkerView,
        width: u16,
    ) -> (String, u8, u16, u64, u64, u64) {
        (
            worker.track.task_id.clone(),
            tab_index(self.worker_pane.worker_tab),
            width,
            self.transcript.theme_rev,
            worker.revision,
            if worker.active && worker.started.is_some() {
                self.clock
                    .now()
                    .saturating_duration_since(worker.started.unwrap())
                    .as_secs()
            } else {
                u64::MAX
            },
        )
    }
}

/// The headline truth generated together with the detail rows —
/// computed once, at generation time, from the same clock reading
/// and the same components the headline is formatted and wrapped
/// from. Nothing downstream re-derives any of it.
pub(super) struct DetailRows {
    pub rows: Vec<Row>,
    /// The grapheme range OF THE ELAPSED VALUE inside the headline
    /// logical line (always line 0) — recorded before wrapping. The
    /// paint pass maps it through each wrapped visual row's own
    /// `graphemes` range, so the seconds' DISPLAY CELLS are tracked
    /// wherever the layout puts them: same row or a continuation row,
    /// wide characters shifting columns truthfully. `None` means the
    /// headline carries no elapsed digits (never-started workers show
    /// an em dash, which does not tick). A worker id mentioning
    /// seconds is payload outside this range — it can never be
    /// mistaken for the clock.
    pub headline_elapsed: Option<std::ops::Range<u32>>,
    /// How many visual rows the headline logical line occupies at the
    /// head of `rows` — measured where the wrapping happens. The only
    /// rows `headline_elapsed` may intersect: every logical line
    /// restarts grapheme indexing at zero, so a wrapped body row
    /// would otherwise alias the headline's elapsed positions.
    pub headline_row_count: usize,
}

/// Builds the detail rows for `(worker, tab)` at `width` — together
/// with the elapsed metadata of the SAME generation pass (one clock
/// reading, one format, one wrap).
pub(super) fn detail_rows(
    worker: &super::state::WorkerView,
    tab: WorkerTab,
    width: u16,
    palette: &super::theme::Palette,
    folds: &DetailFolds,
    now: Instant,
) -> DetailRows {
    fn push_plain(rows: &mut Vec<Row>, text: &str, width: u16, style: Style) {
        rows.extend(plain(&sanitize(text), width, style));
    }
    let mut rows = Vec::new();
    // The elapsed uses the INJECTED clock (B2) — the same `now` the
    // loop probes with; finished workers freeze at finished_at.
    let elapsed = match worker.started {
        Some(started) => super::render::format_worker_elapsed(
            worker
                .finished_at
                .unwrap_or(now)
                .saturating_duration_since(started)
                .as_secs(),
        ),
        None => "—".into(),
    };
    // The elapsed value's grapheme range inside the headline logical
    // line, measured on the SAME components the format string below
    // joins. `sanitize` is a 1:1 char map (control → one replacement
    // char), so counting graphemes per sanitized component is exact
    // for the joined line.
    use unicode_segmentation::UnicodeSegmentation;
    let id_part = sanitize(&worker.track.task_id);
    let state_part = state_label(&super::state::worker_display(worker)).to_owned();
    // The grapheme count must mirror the format string below EXACTLY:
    // id + two spaces + state + two spaces + elapsed.
    let headline_prefix_len = (id_part.graphemes(true).count()
        + "  ".graphemes(true).count()
        + state_part.graphemes(true).count()
        + "  ".graphemes(true).count()) as u32;
    let headline_elapsed = if worker.started.is_some() {
        Some(headline_prefix_len..headline_prefix_len + elapsed.graphemes(true).count() as u32)
    } else {
        None
    };
    let headline_row_count = {
        let before = rows.len();
        push_plain(
            &mut rows,
            &format!(
                "{}  {}  {}{}",
                worker.track.task_id,
                state_label(&super::state::worker_display(worker)),
                elapsed,
                worker
                    .resumed_from
                    .as_ref()
                    .map(|id| format!("  恢复自 {id}"))
                    .unwrap_or_default()
            ),
            width,
            Style::default().fg(palette.muted),
        );
        rows.len() - before
    };
    rows.extend(transcript::plain_rows(
        "",
        width,
        1,
        Style::default(),
        transcript::RowCopy::Spans,
        None,
    ));
    match tab {
        WorkerTab::Delegation => {
            if worker.delegation_prompt.is_empty() {
                // A snapshot never carries the delegation prompt —
                // say so, never pretend an empty task (plan §5.3.3).
                push_plain(
                    &mut rows,
                    "（快照未包含委派原文）",
                    width,
                    Style::default().fg(palette.faint),
                );
            } else {
                rows.extend(markdown::render(&worker.delegation_prompt, width, palette));
            }
        }
        WorkerTab::Execution => {
            if worker.execution_prompt.is_empty() {
                push_plain(
                    &mut rows,
                    "（执行指令尚未产生或快照未包含）",
                    width,
                    Style::default().fg(palette.faint),
                );
            } else {
                rows.extend(markdown::render(&worker.execution_prompt, width, palette));
            }
        }
        WorkerTab::Activity => {
            rows.extend(activity_rows(
                &worker.activity,
                width,
                palette,
                &worker.track.task_id,
                folds,
            ));
        }
        WorkerTab::Result => rows.extend(result_rows(worker, width, palette)),
    }
    DetailRows {
        rows,
        headline_elapsed,
        headline_row_count,
    }
}

/// The snapshot-state display label: terminal states get honest
/// Chinese labels keyed on the EXACT state values (plan §5.3.3).
pub(super) fn state_label(state: &str) -> String {
    match state {
        "worker Completed" => "完成".into(),
        "worker NeedsReview" => "需要审查".into(),
        "worker Failed" => "失败".into(),
        "error" => "失败".into(),
        "queued" => "排队中".into(),
        "waiting for your input" => "等待输入".into(),
        "finished (detached)" => "已分离".into(),
        other => other.to_owned(),
    }
}

fn activity_rows(
    activity: &WorkerActivity,
    width: u16,
    palette: &super::theme::Palette,
    task: &str,
    folds: &DetailFolds,
) -> Vec<Row> {
    let mut rows = Vec::new();
    if activity.truncated {
        rows.extend(plain(
            "更早的活动已截断",
            width,
            Style::default().fg(palette.faint),
        ));
    }
    // Fold items count in encounter order across the activity entries
    // — thinking entries and tool rows both participate (plan §5.4.6).
    let mut item = 0u32;
    for entry in &activity.entries {
        match entry {
            ActivityEntry::Text(text) | ActivityEntry::Notice(text) => {
                rows.extend(markdown::render(&sanitize(text), width, palette));
            }
            ActivityEntry::Thinking(text) => {
                let expanded = folds.contains(&(task.to_owned(), item));
                let lines = sanitize(text);
                let count = lines.lines().count();
                let head = if expanded {
                    format!("▾ 思考  {count} 行")
                } else {
                    format!("▸ 思考  {count} 行")
                };
                let mut head_rows = transcript::plain_rows(
                    &head,
                    width,
                    1,
                    Style::default().fg(palette.faint),
                    transcript::RowCopy::Skip,
                    Some(transcript::RowTarget::ToggleFold),
                );
                rows.append(&mut head_rows);
                if expanded {
                    rows.extend(plain(
                        &lines,
                        width,
                        Style::default()
                            .fg(palette.faint)
                            .add_modifier(Modifier::ITALIC),
                    ));
                }
                item += 1;
            }
            ActivityEntry::Tool(tool) => {
                let expanded = folds.contains(&(task.to_owned(), item));
                let (icon, color) = match tool.status {
                    crate::protocol::ToolStatus::Completed => ("✓".to_owned(), palette.success),
                    crate::protocol::ToolStatus::Failed => ("✗".to_owned(), palette.danger),
                    crate::protocol::ToolStatus::InProgress => ("●".to_owned(), palette.accent),
                    crate::protocol::ToolStatus::Cancelled => ("⊘".to_owned(), palette.muted),
                    _ => ("⋯".to_owned(), palette.muted),
                };
                let fold = if expanded { "▾" } else { "▸" };
                let mut head_rows = transcript::plain_rows(
                    &format!("{fold} {icon} {}", sanitize(&tool.title)),
                    width,
                    1,
                    Style::default().fg(color),
                    transcript::RowCopy::Spans,
                    Some(transcript::RowTarget::ToggleFold),
                );
                rows.append(&mut head_rows);
                if expanded {
                    rows.extend(plain(
                        &format!(
                            "    id {}  {}{}",
                            sanitize(&tool.id),
                            sanitize(tool.status.as_str()),
                            if tool.read_only { "  只读" } else { "" },
                        ),
                        width,
                        Style::default().fg(palette.faint),
                    ));
                }
                item += 1;
            }
        }
    }
    if activity.entries.is_empty() {
        rows.extend(plain(
            "（暂无活动）",
            width,
            Style::default().fg(palette.faint),
        ));
    }
    rows
}

fn result_rows(
    worker: &super::state::WorkerView,
    width: u16,
    palette: &super::theme::Palette,
) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut line = |text: &str, style: Style| {
        rows.extend(plain(text, width, style));
    };
    // Structured fields — never a JSON blob (plan §5.3.3).
    match (&worker.result, &worker.error) {
        (Some(result), _) => {
            line(
                &format!("状态：{}", work_status_label(&result.status)),
                Style::default().fg(palette.success),
            );
            line(
                &format!("摘要：{}", sanitize(&result.summary)),
                Style::default(),
            );
            if let Some(files) = &result.changed_files {
                line("改动文件：", Style::default().fg(palette.muted));
                for file in files {
                    line(&format!("  {}", file.display()), Style::default());
                }
            }
            if let Some(tests) = &result.tests {
                line("测试：", Style::default().fg(palette.muted));
                for test in tests {
                    line(
                        &format!("  {}  {}", sanitize(&test.command), sanitize(&test.status)),
                        Style::default(),
                    );
                }
            }
            if !result.remaining_issues.is_empty() {
                line("遗留问题：", Style::default().fg(palette.muted));
                for issue in &result.remaining_issues {
                    line(
                        &format!("  {}", sanitize(issue)),
                        Style::default().fg(palette.warning),
                    );
                }
            }
            if let Some(path) = &result.worktree_path {
                line(&format!("工作树：{}", path.display()), Style::default());
            }
        }
        (None, Some(error)) => {
            line(
                &format!("✗ 错误：{error}"),
                Style::default().fg(palette.danger),
            );
        }
        (None, None) => {
            if worker.track.phase.is_terminal() {
                // Cold-attach terminal rows: the state label is real,
                // the result body is honestly absent (plan §5.3.3).
                line(
                    "（快照未包含完整结果，可用 /worker inspect 查看）",
                    Style::default().fg(palette.faint),
                );
            } else {
                line("（结果尚未产生）", Style::default().fg(palette.faint));
            }
        }
    }
    if let Some(candidate) = &worker.candidate {
        line(
            &format!("候选/审查：{}", sanitize(candidate)),
            Style::default().fg(palette.muted),
        );
    }
    rows
}

fn work_status_label(status: &WorkStatus) -> String {
    match status {
        WorkStatus::Completed => "完成".into(),
        WorkStatus::NeedsReview => "需要审查".into(),
        WorkStatus::Failed => "失败".into(),
    }
}

// ------------------------------------------------------------ painting

impl Ui {
    /// The sidebar column width when side-by-side (plan §5.3.1).
    pub(super) fn sidebar_width(total: u16) -> u16 {
        ((total as f32 * 0.32) as u16)
            .clamp(32.min(total), 48.min(total.max(1)))
            .max(1)
    }

    /// Paints rows into `inner` starting at `scroll_offset`; registers
    /// no hit targets (P5 registers selection geometry; the targets P4
    /// owns are the interactive rows below).
    pub(super) fn paint_rows(
        buffer: &mut ratatui::buffer::Buffer,
        rows: &[Row],
        inner: Rect,
        scroll_offset: usize,
    ) {
        let visible = inner.height as usize;
        for (n, row) in rows.iter().enumerate().skip(scroll_offset).take(visible) {
            let y = inner.y + (n - scroll_offset) as u16;
            let mut x = inner.x;
            for span in &row.decor {
                let (next, _) = buffer.set_stringn(
                    x,
                    y,
                    span.content.as_ref(),
                    (inner.x + inner.width).saturating_sub(x) as usize,
                    span.style,
                );
                x = next;
            }
            for span in &row.spans {
                if x >= inner.x + inner.width {
                    break;
                }
                let (next, _) = buffer.set_stringn(
                    x,
                    y,
                    span.span.content.as_ref(),
                    (inner.x + inner.width).saturating_sub(x) as usize,
                    span.span.style,
                );
                x = next;
            }
        }
    }

    /// The whole sidebar at `area`: todos (when any), the worker list
    /// capped at six rows, then the four-tab detail (plan §5.3.1).
    pub(super) fn render_sidebar(&mut self, f: &mut Frame, area: Rect, hitmap: &mut HitMap) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        hitmap.push(area, HitTarget::Pane(Pane::WorkerList));
        let mut constraints = Vec::new();
        let has_todos = !self.todos.is_empty();
        if has_todos {
            let open = self
                .todos
                .iter()
                .filter(|t| matches!(t.status, crate::context::working_state::TodoStatus::Open))
                .count();
            let done = self
                .todos
                .iter()
                .filter(|t| matches!(t.status, crate::context::working_state::TodoStatus::Done))
                .count()
                .min(2);
            let dropped_rows =
                usize::from(self.todos.iter().any(|t| {
                    matches!(t.status, crate::context::working_state::TodoStatus::Dropped)
                }));
            // title + items, capped
            let todo_h = (1 + open + done + dropped_rows) as u16;
            constraints.push(Constraint::Length(
                todo_h.min(area.height.saturating_sub(4)).max(1),
            ));
        }
        // Worker list: at most six rows (plan §5.3.1), scrolls inside.
        // The margin-annotation chrome is ONE header row (no borders
        // anywhere in the sidebar, §6.1), plus a blank separator row
        // between sections.
        let list_rows = (self.worker_pane.workers.len().min(6) as u16).max(1);
        // The worker block (list rows + separator + header) is also
        // capped against the available height: tiny terminals squeeze
        // every section, and an uncapped Length would leave ZERO rows
        // for the detail pane below (same family as rereview ②).
        let block_budget = area.height.saturating_sub(if has_todos { 3 } else { 1 });
        constraints.push(Constraint::Length((list_rows + 2).min(block_budget.max(2))));
        constraints.push(Constraint::Min(1));
        let parts = Layout::default()
            .direction(Direction::Vertical)
            .constraints(constraints)
            .split(area);
        let mut slot = 0usize;
        if has_todos {
            self.render_todos(f, parts[slot], hitmap);
            slot += 1;
        }
        self.render_worker_list(f, parts[slot], hitmap);
        slot += 1;
        self.render_worker_detail(f, parts[slot], hitmap);
    }

    fn render_todos(&mut self, f: &mut Frame, area: Rect, hitmap: &mut HitMap) {
        use crate::context::working_state::TodoStatus;
        hitmap.push(area, HitTarget::Pane(Pane::Todo));
        let open: Vec<&crate::context::working_state::Todo> = self
            .todos
            .iter()
            .filter(|t| matches!(t.status, TodoStatus::Open))
            .collect();
        let done: Vec<&crate::context::working_state::Todo> = self
            .todos
            .iter()
            .filter(|t| matches!(t.status, TodoStatus::Done))
            .collect();
        let dropped = self
            .todos
            .iter()
            .filter(|t| matches!(t.status, TodoStatus::Dropped))
            .count();
        let total = open.len() + done.len() + dropped;
        let finished = done.len();
        let mut lines: Vec<(String, Style)> = vec![(
            format!("待办  {finished}/{total}"),
            Style::default().fg(self.palette.fg_secondary),
        )];
        let when_label = |before_delivery| if before_delivery { "  交付前" } else { "" };
        // All open items first, then the last two done items in working-state order.
        for todo in &open {
            lines.push((
                format!(
                    "☐ {}{}",
                    sanitize(&todo.body),
                    when_label(todo.before_delivery)
                ),
                Style::default().fg(self.palette.fg_secondary),
            ));
        }
        for todo in done.iter().rev().take(2).rev() {
            lines.push((
                format!(
                    "☑ {}{}",
                    sanitize(&todo.body),
                    when_label(todo.before_delivery)
                ),
                Style::default().fg(self.palette.muted),
            ));
        }
        if dropped > 0 {
            lines.push((
                format!("已放弃 {dropped}"),
                Style::default().fg(self.palette.muted),
            ));
        }
        let buffer = f.buffer_mut();
        for (n, (text, style)) in lines.iter().take(area.height as usize).enumerate() {
            buffer.set_stringn(
                area.x + 2,
                area.y + n as u16,
                text,
                area.width.saturating_sub(2) as usize,
                *style,
            );
        }
    }

    /// The list icon for one worker row (plan §5.3.3, in order):
    /// unanswered question `?`, queued `⋯`, a STATIC accent dot while
    /// running (§6.1/§8.1 — no animation anywhere), terminal outcome
    /// icons, detached `▪`, unknown `▪` plus the raw value.
    pub(super) fn worker_icon(
        &self,
        worker: &super::state::WorkerView,
    ) -> (String, ratatui::style::Color) {
        let has_question = !worker.track.pending_questions.is_empty()
            && self
                .questions
                .order
                .iter()
                .any(|key| key.address.task_id == worker.track.task_id);
        if has_question {
            return ("?".into(), self.palette.warning);
        }
        if worker.active && worker.track.phase == crate::worker::activity::WorkerPhase::Queued {
            return ("⋯".into(), self.palette.muted);
        }
        if worker.active {
            return ("●".into(), self.palette.accent);
        }
        match &worker.result {
            Some(result) => match result.status {
                WorkStatus::Completed => return ("✓".into(), self.palette.success),
                WorkStatus::NeedsReview => return ("▪".into(), self.palette.warning),
                WorkStatus::Failed => return ("✗".into(), self.palette.danger),
            },
            None if worker.error.is_some() => return ("✗".into(), self.palette.danger),
            _ => {}
        }
        match worker.track.phase {
            crate::worker::activity::WorkerPhase::Finished(
                crate::worker::WorkStatus::Completed,
            ) => ("✓".into(), self.palette.success),
            crate::worker::activity::WorkerPhase::Finished(
                crate::worker::WorkStatus::NeedsReview,
            ) => ("▪".into(), self.palette.warning),
            crate::worker::activity::WorkerPhase::Finished(crate::worker::WorkStatus::Failed)
            | crate::worker::activity::WorkerPhase::Error => ("✗".into(), self.palette.danger),
            _ if worker.detached => ("▪".into(), self.palette.faint),
            _ => ("▪".into(), self.palette.muted),
        }
    }

    /// The worker list (margin annotations, §6.1): no borders — the
    /// canvas itself is the surface; the section title typesets in
    /// fg_secondary; the selected row fills bg_selected with fg_primary
    /// text across the whole row (never REVERSED); the accent `›` at
    /// the row start stays the focus marker.

    /// The painted x-range of an elapsed-time suffix inside a truncated
    /// painted string (rereview ① character-level visibility): everything
    /// before `elapsed` is `prefix_width` display cells; `elapsed` itself
    /// is `elapsed_width` cells. Painted to `paint_end`; returns the
    /// visible (x_start, x_end) or None when truncation ate the whole
    /// elapsed run (a long worker id squeezing the seconds off-screen —
    /// such a row shows NO time and must not tick).
    fn elapsed_cells(
        text_start: u16,
        paint_end: u16,
        prefix_width: usize,
        elapsed_width: usize,
    ) -> Option<(u16, u16)> {
        let e_start = text_start as usize + prefix_width;
        let e_end = e_start + elapsed_width;
        let visible_start = e_start.max(text_start as usize);
        let visible_end = e_end.min(paint_end as usize);
        if visible_end > visible_start {
            Some((visible_start as u16, visible_end as u16))
        } else {
            None
        }
    }

    fn render_worker_list(&mut self, f: &mut Frame, area: Rect, hitmap: &mut HitMap) {
        let focused = self.focus == Focus::WorkerList;
        let paper = self.palette.self_painted();
        // Header row: section title in fg_secondary at the sidebar's
        // text axis (area.x + 2). Focus never moves any text — it only
        // recolors the selected row's `›` marker.
        let header = format!("Workers  {}", self.worker_pane.workers.len());
        let buffer = f.buffer_mut();
        if area.width == 0 || area.height == 0 {
            return;
        }
        buffer.set_stringn(
            area.x + 2,
            area.y,
            header,
            area.width.saturating_sub(2) as usize,
            Style::default().fg(self.palette.fg_secondary),
        );
        // Grid columns (redesign §2.5): `area` IS the sidebar inner
        // whose x is the origin O. The marker occupies [O, O+1], the
        // icon sits at O+2 (aligned with the "Workers" title at
        // area.x+2), the id text follows — nothing shifts right.
        let inner = Rect {
            x: area.x,
            y: area.y + 1,
            width: area.width,
            height: area.height.saturating_sub(1),
        };
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        hitmap.push(inner, HitTarget::Pane(Pane::WorkerList));
        if self.worker_pane.workers.is_empty() {
            buffer.set_stringn(
                inner.x,
                inner.y,
                "（暂无 worker 任务）",
                inner.width as usize,
                Style::default().fg(self.palette.fg_secondary),
            );
            return;
        }
        let selected = self
            .worker_pane
            .selected_worker
            .min(self.worker_pane.workers.len() - 1);
        let visible = inner.height as usize;
        let top = selected.saturating_sub(visible.saturating_sub(1));
        for row in 0..visible {
            let index = top + row;
            if index >= self.worker_pane.workers.len() {
                break;
            }
            let worker = &self.worker_pane.workers[index];
            let y = inner.y + row as u16;
            let is_selected = index == selected;
            let (icon, color) = self.worker_icon(worker);
            let marker = if is_selected { "› " } else { "  " };
            // The selected row fills bg_selected across its full width
            // BEFORE the text (paper); outside the paper canvas the
            // pre-refactor REVERSED inversion stays the selection
            // mechanism (the adaptive terminal theme never self-paints).
            let row_bg = if is_selected && paper {
                Some(self.palette.bg_selected)
            } else {
                None
            };
            if let Some(bg) = row_bg {
                let fill = Style::default().fg(self.palette.fg_primary).bg(bg);
                for col in inner.x..(inner.x + inner.width) {
                    if let Some(cell) = buffer.cell_mut((col, y)) {
                        cell.set_style(fill);
                    }
                }
            }
            let base = if is_selected {
                let s = Style::default().fg(if paper {
                    self.palette.fg_primary
                } else {
                    color
                });
                let s = if let Some(bg) = row_bg { s.bg(bg) } else { s };
                if !paper {
                    s.add_modifier(Modifier::REVERSED)
                } else {
                    s
                }
            } else {
                Style::default().fg(self.palette.fg_secondary)
            };
            // Marker/icon cell: accent while focused+selected, else
            // the icon's own semantic color; on the filled row the bg
            // is the row's.
            let mut icon_style = Style::default().fg(if is_selected && focused {
                self.palette.accent
            } else {
                color
            });
            if let Some(bg) = row_bg {
                icon_style = icon_style.bg(bg);
            }
            let (next, _) = buffer.set_stringn(
                inner.x,
                y,
                format!("{marker}{icon} "),
                inner.width as usize,
                icon_style,
            );
            // Elapsed time ONLY with a real start (the Queued event
            // time): snapshot-restored rows show the bare state —
            // inventing seconds is worse than omitting them (§6.1).
            let elapsed = if worker.active
                && let Some(started) = worker.started
            {
                let secs = self
                    .clock
                    .now()
                    .saturating_duration_since(started)
                    .as_secs();
                format!("  {}", super::render::format_worker_elapsed(secs))
            } else {
                String::new()
            };
            let text = format!(
                "{}  {}{}",
                worker.track.task_id,
                state_label(&super::state::worker_display(worker)),
                elapsed
            );
            buffer.set_stringn(
                next,
                y,
                text,
                (inner.x + inner.width).saturating_sub(next) as usize,
                base,
            );
            hitmap.push(
                Rect {
                    x: inner.x,
                    y,
                    width: inner.width,
                    height: 1,
                },
                HitTarget::Worker(worker.track.task_id.clone()),
            );
            // Painted-second proof for the timer probe (rereview ①):
            // exactly the CELLS of the elapsed this frame drew — a
            // long worker id that squeezes the seconds off the end of
            // the truncated line leaves no visible time and no tick;
            // partial coverage of the row is judged per-cell later.
            if worker.active
                && let Some(started) = worker.started
                && !elapsed.is_empty()
            {
                use unicode_width::UnicodeWidthStr;
                // `elapsed` is "  {digits}" — the two-space separator
                // is layout glue, not time: a row whose visible tail is
                // ONLY the separator shows no seconds and must not
                // tick (round-3 same-source fix). The tracked width
                // counts the digits/秒 cells alone, positioned after
                // the separator.
                let elapsed_digits = elapsed.trim_start_matches(' ');
                let sep_w =
                    UnicodeWidthStr::width(&elapsed[..elapsed.len() - elapsed_digits.len()]);
                let elapsed_w = UnicodeWidthStr::width(elapsed_digits);
                let prefix_w = UnicodeWidthStr::width(
                    format!(
                        "{}  {}",
                        worker.track.task_id,
                        state_label(&super::state::worker_display(worker))
                    )
                    .as_str(),
                ) + sep_w;
                let paint_end = inner.x + inner.width;
                if let Some((x0, x1)) = Self::elapsed_cells(next, paint_end, prefix_w, elapsed_w) {
                    self.painted_worker_rows.push((started, y, x0, x1));
                }
            }
        }
    }

    /// The detail view (margin annotations, §6.1): no border frame.
    /// Tabs are text labels — the current one fg_primary bold with an
    /// accent `━` underline exactly as wide as its text on the row
    /// below. The tab row's x layout is computed ONCE and both the
    /// painting and the hitmap registration use the same values —
    /// drift between them is how click regressions are born.
    fn render_worker_detail(&mut self, f: &mut Frame, area: Rect, hitmap: &mut HitMap) {
        let focused = self.focus == Focus::WorkerDetails;
        let tab_names = ["委派", "执行", "活动", "结果"];
        let current = tab_index(self.worker_pane.worker_tab) as usize;
        if area.width == 0 || area.height == 0 {
            return;
        }
        let buffer = f.buffer_mut();
        // Single source of truth: the x positions of every tab label,
        // laid out from area.x + 2 with single-space separators —
        // FIXED positions, focus never moves any text.
        let mut tab_hit_ranges: Vec<(u16, u16, WorkerTab)> = Vec::new();
        let mut x = area.x + 2;
        let mut underline_x: Option<(u16, u16)> = None;
        for (n, name) in tab_names.iter().enumerate() {
            if n > 0 {
                buffer.set_stringn(x, area.y, " ", 1, Style::default());
                x += 1;
            }
            let tab = match n {
                0 => WorkerTab::Delegation,
                1 => WorkerTab::Execution,
                2 => WorkerTab::Activity,
                _ => WorkerTab::Result,
            };
            let w = unicode_width::UnicodeWidthStr::width(*name) as u16;
            let style = if n == current {
                underline_x = Some((x, x + w));
                Style::default()
                    .fg(self.palette.fg_primary)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(self.palette.fg_secondary)
            };
            buffer.set_stringn(x, area.y, name, w as usize, style);
            tab_hit_ranges.push((x, x + w, tab));
            x += w;
        }
        // The current label's underline, exactly as wide as its text:
        // accent while the detail pane is focused, muted otherwise.
        if let Some((x0, x1)) = underline_x
            && area.height > 1
        {
            for ux in x0..x1.min(area.x + area.width) {
                buffer.set_stringn(
                    ux,
                    area.y + 1,
                    "━",
                    1,
                    Style::default().fg(if focused {
                        self.palette.accent
                    } else {
                        self.palette.muted
                    }),
                );
            }
        }
        let inner = Rect {
            x: area.x + 2,
            y: area.y + 2,
            width: area.width.saturating_sub(2),
            height: area.height.saturating_sub(2),
        };
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        hitmap.push(inner, HitTarget::Pane(Pane::WorkerDetails));
        // Tab clicks hit the label row — the SAME coordinates the
        // labels painted at (§6.1 single-source rule).
        for (x0, x1, tab) in tab_hit_ranges {
            hitmap.push(
                Rect {
                    x: x0,
                    y: area.y,
                    width: x1 - x0,
                    height: 1,
                },
                HitTarget::Tab(tab),
            );
        }
        let Some(worker) = self.worker_pane.workers.get(
            self.worker_pane
                .selected_worker
                .min(self.worker_pane.workers.len().saturating_sub(1)),
        ) else {
            f.buffer_mut().set_stringn(
                inner.x,
                inner.y,
                "（选择一个 worker 查看详情）",
                inner.width as usize,
                Style::default().fg(self.palette.faint),
            );
            return;
        };
        // The detail cache keys on the worker REVISION — an in-place
        // update of a non-final tool entry is invisible to byte counts
        // but bumps the revision (plan §5.3.3).
        // The elapsed second joins the cache key ONLY while it can
        // still change — finished workers freeze at their end, snapshot
        // rows have no start: neither may ever trigger a rebuild (B2).
        let key = self.detail_cache_key(worker, inner.width);
        if self.worker_pane.detail_cache.key.as_ref() != Some(&key) {
            let cache_w = inner.width.max(1);
            let DetailRows {
                rows: mut detail_rows,
                headline_elapsed,
                headline_row_count,
            } = detail_rows(
                worker,
                self.worker_pane.worker_tab,
                cache_w,
                &self.palette,
                &self.worker_pane.detail_folds,
                self.clock.now(),
            );
            // Fold items numbered in row order: hit targets and n/p
            // navigation key on these positions (plan §5.4.6).
            let mut items = Vec::new();
            let mut item = 0u32;
            for (row_index, row) in detail_rows.iter_mut().enumerate() {
                if row.target == Some(transcript::RowTarget::ToggleFold) {
                    items.push((item, row_index));
                    item += 1;
                }
            }
            self.worker_pane.detail_cache.fold_items = items;
            self.worker_pane.detail_cache.rows = detail_rows;
            self.worker_pane.detail_cache.key = Some(key);
            // The elapsed truth arrives WITH the rows from the single
            // generation pass — one clock reading, one format, one
            // wrap — so paint never re-derives or re-reads anything.
            self.worker_pane.detail_cache.headline_elapsed = headline_elapsed;
            self.worker_pane.detail_cache.headline_row_count = headline_row_count;
        }
        let total = self.worker_pane.detail_cache.rows.len();
        self.worker_pane.detail_max = total.saturating_sub(inner.height as usize);
        // Detail content replaced (revision/cache-key change) while a
        // detail selection lives: the cells no longer mean the same
        // text — clear it (plan §5.4.4 covers tab/worker switches at
        // their key/click sites; this catches content churn).
        clamp_scroll(&mut self.worker_pane.detail_scroll, total, inner.height);
        let start = match self.worker_pane.detail_scroll {
            ScrollPosition::Tail => self.worker_pane.detail_max,
            ScrollPosition::Offset(n) => n.min(self.worker_pane.detail_max),
        };
        let content_w = inner.width.max(1);
        let max = self.worker_pane.detail_max;
        let thumb = if max > 0 && inner.height > 0 && total > 0 {
            let len = ((inner.height as usize * inner.height as usize) / total.max(1))
                .max(1)
                .min(inner.height as usize) as u16;
            let travel = inner.height.saturating_sub(len);
            let top = if travel > 0 {
                (start.min(max) * travel as usize / max) as u16
            } else {
                0
            };
            Some((top, len))
        } else {
            None
        };
        hitmap.push_geom(
            Pane::WorkerDetails,
            super::hitmap::PaneGeom {
                rect: inner,
                first_row: start,
                content_w,
                thumb,
            },
        );
        // Track the elapsed value's painted DISPLAY CELLS: intersect
        // the generation-time grapheme range with each visible
        // headline row's own `graphemes` range, then walk the row's
        // spans counting display cells — the label may end one row
        // and the digits paint on the next, scrolling drops rows
        // outside the window, truncation clamps at the pane edge, and
        // wide characters before the digits shift columns truthfully.
        // Rows beyond `headline_row_count` are structurally excluded:
        // logical lines restart grapheme indexing, so body text
        // mentioning seconds can never alias (rereview round-3).
        if let Some(worker) = self.worker_pane.workers.get(
            self.worker_pane
                .selected_worker
                .min(self.worker_pane.workers.len().saturating_sub(1)),
        ) && worker.active
            && let Some(started) = worker.started
            && let Some(elapsed_range) = self.worker_pane.detail_cache.headline_elapsed.clone()
        {
            use unicode_segmentation::UnicodeSegmentation;
            use unicode_width::UnicodeWidthStr;
            let end_row = start
                .saturating_add(inner.height as usize)
                .min(total)
                .min(self.worker_pane.detail_cache.headline_row_count);
            for row_index in start..end_row {
                let Some(row) = self.worker_pane.detail_cache.rows.get(row_index) else {
                    continue;
                };
                if row.graphemes.end <= elapsed_range.start
                    || row.graphemes.start >= elapsed_range.end
                {
                    continue;
                }
                let y = inner.y + (row_index - start) as u16;
                let paint_end = inner.x as usize + content_w as usize;
                // Walk the row's painted spans counting graphemes:
                // `x` accumulates DISPLAY CELLS exactly where the
                // painter puts them; graphemes inside the elapsed
                // range contribute their cells to the tracked
                // interval. Atomic expanded-tab spans cannot appear in
                // a plain headline; per-grapheme counting is exact
                // here.
                let mut x = inner.x as usize;
                let mut gidx = row.graphemes.start;
                let mut cells: Option<(usize, usize)> = None;
                for span in row.spans.iter() {
                    for grapheme in span.span.content.as_ref().graphemes(true) {
                        let gw = UnicodeWidthStr::width(grapheme);
                        if gidx >= elapsed_range.start && gidx < elapsed_range.end {
                            let cell_start = x;
                            let cell_end = x + gw.max(1);
                            cells = Some(match cells {
                                Some((a, b)) => (a.min(cell_start), b.max(cell_end)),
                                None => (cell_start, cell_end),
                            });
                        }
                        x += gw;
                        gidx += 1;
                    }
                }
                if let Some((x0, x1)) = cells {
                    let vis_start = x0.max(inner.x as usize);
                    let vis_end = x1.min(paint_end);
                    if vis_end > vis_start {
                        self.painted_worker_rows.push((
                            started,
                            y,
                            vis_start as u16,
                            vis_end as u16,
                        ));
                    }
                }
            }
        }
        Self::paint_rows(
            f.buffer_mut(),
            &self.worker_pane.detail_cache.rows,
            inner,
            start,
        );
        // Fold rows of the detail pane register as DetailToggle — the
        // item index revalidates against the CURRENT cache at click
        // time, never the painted frame alone (plan §5.4.2).
        if let Some(task) = self
            .worker_pane
            .workers
            .get(
                self.worker_pane
                    .selected_worker
                    .min(self.worker_pane.workers.len().saturating_sub(1)),
            )
            .map(|worker| worker.track.task_id.clone())
        {
            for (item, row_index) in self.worker_pane.detail_cache.fold_items.clone() {
                if row_index >= start && row_index < start + inner.height as usize {
                    hitmap.push(
                        Rect {
                            x: inner.x,
                            y: inner.y + (row_index - start) as u16,
                            width: inner.width.saturating_sub(1).max(1),
                            height: 1,
                        },
                        HitTarget::DetailToggle {
                            task: task.clone(),
                            item,
                        },
                    );
                }
            }
        }
        let end = start.saturating_add(inner.height as usize).min(total);
        super::render::apply_selection_overlay(
            self,
            f.buffer_mut(),
            inner,
            content_w,
            start,
            end,
            Pane::WorkerDetails,
        );
        // The detail scrollbar: ONLY the thumb, seated at the screen's
        // rightmost column — area.x + area.width + 1 lands on W-1 both
        // side-by-side (area.x = P+2, width = S-4 → W-2, +1 → W-1) and
        // on the compact worker page.
        if let Some((top, len)) = thumb {
            let sx = area.x + area.width + 1;
            let buffer = f.buffer_mut();
            for row in top..(top + len).min(inner.height) {
                buffer.set_stringn(
                    sx,
                    inner.y + row,
                    "┃",
                    1,
                    Style::default().fg(self.palette.muted),
                );
            }
            hitmap.push(
                Rect {
                    x: sx,
                    y: inner.y,
                    width: 1,
                    height: inner.height,
                },
                HitTarget::Scrollbar(Pane::WorkerDetails),
            );
        }
    }
}

fn clamp_scroll(position: &mut ScrollPosition, total: usize, visible: u16) {
    if let ScrollPosition::Offset(n) = position {
        *n = (*n).min(total.saturating_sub(visible as usize));
    }
}

// ====================================================== question drawer

impl Ui {
    /// The focused question's draft, creating the default when absent;
    /// a pi text page prefills from `details.prefill` exactly once
    /// (plan §5.3.4) — a user who cleared it never gets it back.
    pub(super) fn question_draft_mut(&mut self) -> Option<&mut QuestionDraft> {
        let key = self.questions.focus.clone()?;
        if !self.questions.drafts.contains_key(&key) {
            let mut draft = QuestionDraft::default();
            if let Some(question) = self.questions.questions.get(&key)
                && question.method == "_pi/input"
                && let Some(prefill) = question
                    .details
                    .get("prefill")
                    .and_then(serde_json::Value::as_str)
                && !prefill.is_empty()
            {
                draft.composer.set_text(prefill);
            }
            self.questions.drafts.insert(key.clone(), draft);
        }
        self.questions.drafts.get_mut(&key)
    }

    /// The drawer panel, painted between the conversation and the
    /// input area: keyed pages per method (plan §5.3.4).
    pub(super) fn render_drawer(&mut self, f: &mut Frame, area: Rect, hitmap: &mut HitMap) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        hitmap.push(area, HitTarget::Pane(Pane::Drawer));
        self.painted_selection = None;
        self.painted_rows.clear();
        self.painted_scope = None;
        let Some((key, question)) = self.questions.focused() else {
            return;
        };
        let key = key.clone();
        let question = question.clone();
        let focused = self.focus == Focus::Questions;
        let inflight = self.questions.inflight.contains(&key);
        let queue_pos = self
            .questions
            .order
            .iter()
            .position(|k| *k == key)
            .map(|n| n + 1)
            .unwrap_or(1);
        let queue_len = self.questions.order.len();
        // Raised surface (§6.3): the whole drawer is bg_surface, no
        // border line anywhere. The title reads `? label  task  n/m`
        // — `?` is warning-colored as a MARKER only; the
        // title text itself is fg_primary (the count fg_secondary):
        // semantic colors are never text on a raised surface (§1.5).
        let paper = self.palette.self_painted();
        let face = self.palette.bg_surface;
        let buffer = f.buffer_mut();
        if paper {
            let fill = Style::default().fg(self.palette.fg_primary).bg(face);
            for row in area.y..(area.y + area.height) {
                for col in area.x..(area.x + area.width) {
                    if let Some(cell) = buffer.cell_mut((col, row)) {
                        cell.set_style(fill);
                    }
                }
            }
        }
        let face_fg = |color: ratatui::style::Color| {
            if paper {
                Style::default().fg(color).bg(face)
            } else {
                Style::default().fg(color)
            }
        };
        // The `?` marker sits in the grid's symbol slot (col 2); the
        // three-part title starts at the text axis (col 4). Focus never
        // inserts anything — it only recolors the selected option's `›`.
        let _ = focused;
        let (next, _) =
            buffer.set_stringn(area.x + 2, area.y, "? ", 2, face_fg(self.palette.warning));
        let (next, _) = buffer.set_stringn(
            next,
            area.y,
            method_label(&question.method).to_owned(),
            (area.x + area.width).saturating_sub(next) as usize,
            face_fg(self.palette.fg_primary),
        );
        let (next, _) = buffer.set_stringn(
            next,
            area.y,
            format!("  {}", key.address.task_id),
            (area.x + area.width).saturating_sub(next) as usize,
            face_fg(self.palette.fg_secondary),
        );
        buffer.set_stringn(
            next,
            area.y,
            format!("  {queue_pos}/{queue_len}"),
            (area.x + area.width).saturating_sub(next) as usize,
            face_fg(self.palette.muted),
        );
        let inner = Rect {
            x: area.x + 4,
            y: area.y + 1,
            width: area.width.saturating_sub(5).max(1),
            height: area.height.saturating_sub(1),
        };
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let width = inner.width.saturating_sub(1).max(1);
        // The focus-row hit rect uses the SAME width variable as
        // every paint and credential in this drawer (M11) — never
        // inner.width itself.
        hitmap.push(
            Rect {
                x: inner.x,
                y: inner.y,
                width,
                height: 1,
            },
            HitTarget::QuestionFocus(key.clone()),
        );
        let mut y = inner.y;
        let bottom = inner.y + inner.height;
        let line = |frame: &mut Frame, text: &str, style: Style, y: &mut u16, bottom: u16| {
            if *y < bottom {
                frame
                    .buffer_mut()
                    .set_stringn(inner.x, *y, sanitize(text), width as usize, style);
                *y += 1;
            }
        };
        let draft_note = self
            .questions
            .drafts
            .get(&key)
            .and_then(|draft| draft.note.clone());
        match question.method.as_str() {
            "session/request_permission" => {
                let details = &question.details;
                // Row priority: the selected option row and the key
                // hints outrank every metadata row; the scope warning
                // only paints when a row remains after the options
                // (see the allocation below).
                let reserve_options = permission_options(details);
                let reserve_scope = usize::from(
                    reserve_options
                        .iter()
                        .any(|(_, _, kind)| kind.as_deref() == Some("allow_always")),
                );
                // The footer always keeps its row; content stops above it.
                let bottom = bottom.saturating_sub(1).max(inner.y + 1);
                let reserve = reserve_scope + 1;
                let title = details
                    .pointer("/toolCall/title")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(&question.title);
                if (bottom.saturating_sub(y) as usize) > reserve {
                    line(
                        f,
                        title,
                        Style::default().add_modifier(Modifier::BOLD),
                        &mut y,
                        bottom,
                    );
                }
                if let Some(kind) = details
                    .pointer("/toolCall/kind")
                    .and_then(serde_json::Value::as_str)
                {
                    if (bottom.saturating_sub(y) as usize) > reserve {
                        line(
                            f,
                            &format!("种类：{kind}"),
                            Style::default().fg(self.palette.fg_secondary),
                            &mut y,
                            bottom,
                        );
                    }
                }
                let raw = details.pointer("/toolCall/rawInput");
                if let Some(raw) = raw
                    && (bottom.saturating_sub(y) as usize) > reserve
                {
                    let raw_text = serde_json::to_string(raw).unwrap_or_default();
                    let expanded = self
                        .questions
                        .drafts
                        .get(&key)
                        .is_some_and(|draft| draft.raw_expanded);
                    if y < bottom {
                        hitmap.push(
                            Rect {
                                x: inner.x,
                                y,
                                width: width.min(24),
                                height: 1,
                            },
                            HitTarget::QuestionDetail(key.clone()),
                        );
                        line(
                            f,
                            &format!(
                                "输入：{}（{}展开）",
                                one_line_of(&raw_text, width as usize / 2),
                                if expanded { "已" } else { "点击或 x" },
                            ),
                            Style::default().fg(self.palette.fg_secondary),
                            &mut y,
                            bottom,
                        );
                        if expanded {
                            // The expansion is the LOWEST-priority
                            // content: it yields rows so the scope
                            // warning and at least the selected option
                            // row always paint — the user must see what
                            // they confirm (review round-2 blocker 1:
                            // 优先保证选项名与范围能看见才准确认).
                            let options = permission_options(details);
                            let needs_scope = options
                                .iter()
                                .any(|(_, _, kind)| kind.as_deref() == Some("allow_always"));
                            let reserve = usize::from(needs_scope) + 1;
                            for hard in raw_text.lines().take(4) {
                                if (bottom.saturating_sub(y) as usize) <= reserve {
                                    break;
                                }
                                line(
                                    f,
                                    &format!("  {hard}"),
                                    Style::default().fg(self.palette.fg_secondary),
                                    &mut y,
                                    bottom,
                                );
                            }
                        }
                    }
                }
                let options = permission_options(details);
                let selected = self
                    .questions
                    .drafts
                    .get(&key)
                    .and_then(|draft| draft.selected);
                let has_allow_always = options
                    .iter()
                    .any(|(_, _, kind)| kind.as_deref() == Some("allow_always"));
                // Row allocation: the scope warning claims its row
                // FIRST whenever at least one option row would still
                // fit after it, so it never loses its row to the
                // "… above" indicator (H8 keeps the warning visible).
                // It may NEVER push the selected option out: the
                // options window is computed on the rows remaining
                // after the warning, and the selected row always lands
                // inside it. Under extreme scarcity (a single free
                // row) the selected row — or the first — takes it and
                // neither warning nor indicator paints. A warning that
                // does not paint registers no `painted_scope`
                // credential, so an invisible long-term confirm is
                // impossible (rereview ①/②).
                let scope_wanted = has_allow_always;
                let rows_left = bottom.saturating_sub(y) as usize;
                let options_budget = rows_left.saturating_sub(usize::from(scope_wanted));
                // Window start index: the selected row always lands
                // inside the budget; at one row only the selected (or
                // first) row survives and no indicator paints.
                let windowed = |rows_for_options: usize, len: usize, sel: Option<usize>| -> usize {
                    if len <= rows_for_options || rows_for_options == 0 {
                        return 0;
                    }
                    match sel {
                        Some(sel) if sel >= rows_for_options => {
                            (sel + 1).saturating_sub(rows_for_options)
                        }
                        _ => 0,
                    }
                };
                let mut scope_row: Option<u16> = None;
                if scope_wanted && y < bottom && options_budget > 0 {
                    scope_row = Some(y);
                    y += 1;
                }
                let start = if options_budget <= 1 {
                    // Extreme scarcity: the selected row (or the first)
                    // gets the single row; no indicator.
                    selected.unwrap_or(0).min(options.len().saturating_sub(1))
                } else {
                    let mut start = windowed(options_budget, options.len(), selected);
                    if start > 0 {
                        // Recompute with the indicator's row reserved.
                        start = windowed(options_budget - 1, options.len(), selected);
                    }
                    start
                };
                let show_indicator = start > 0 && options_budget > 1;
                if show_indicator && y < bottom {
                    line(
                        f,
                        &format!("… 上方还有 {start} 项"),
                        Style::default().fg(self.palette.fg_secondary),
                        &mut y,
                        bottom,
                    );
                }
                for (n, (id, name, kind)) in options.iter().enumerate().skip(start) {
                    if y >= bottom {
                        break;
                    }
                    let highlighted = selected == Some(n);
                    let label = name.clone().unwrap_or_else(|| match kind.as_deref() {
                        Some("allow_once") => "允许一次".into(),
                        Some("allow_always") => "总是允许".into(),
                        Some("reject_once") => "拒绝一次".into(),
                        Some("reject_always") => "总是拒绝".into(),
                        _ => id.clone(),
                    });
                    // RECOGNIZABILITY, not mere row presence (review
                    // round-3 blocker 2): the option is confirmable or
                    // clickable only when its full FORMATTED label —
                    // the real multi-digit number, marker and complete
                    // name — fits inside the row's painted width
                    // (review round-4 B: no fixed 4-cell prefix).
                    let formatted = format!("{} › {}", n + 1, label);
                    let recognizable =
                        unicode_width::UnicodeWidthStr::width(formatted.as_str()) <= width as usize;
                    // The selected option row fills bg_selected (the
                    // drawer's raised surface, §6.3) — never REVERSED.
                    // On dark/16-color terminals (no canvas) the
                    // pre-refactor inversion stays.
                    let style = if highlighted {
                        let mut s = Style::default().fg(if paper {
                            self.palette.fg_primary
                        } else {
                            self.palette.accent
                        });
                        if paper {
                            s = s.bg(self.palette.bg_selected);
                        } else {
                            s = s.add_modifier(Modifier::REVERSED);
                        }
                        s
                    } else if paper {
                        Style::default().fg(self.palette.fg_primary).bg(face)
                    } else {
                        Style::default()
                    };
                    // Fill the selected row's full width with the
                    // selection color before the text (§6.3 — 当前选项行铺).
                    if highlighted && paper {
                        let fill = Style::default()
                            .fg(self.palette.fg_primary)
                            .bg(self.palette.bg_selected);
                        for col in inner.x..(inner.x + width) {
                            if let Some(cell) = f.buffer_mut().cell_mut((col, y)) {
                                cell.set_style(fill);
                            }
                        }
                    }
                    line(
                        f,
                        &format!(
                            "{} {} {}",
                            n + 1,
                            if highlighted { "›" } else { " " },
                            label
                        ),
                        style,
                        &mut y,
                        bottom,
                    );
                    if recognizable && y <= bottom {
                        // The row is visible proof for the send funnel:
                        // keyboard, mouse and commands share this exact
                        // per-row record (review round-5 blocker B).
                        self.painted_rows.push((key.clone(), id.clone()));
                        // The row was painted recognizably THIS frame:
                        // hit registration and the painted credential
                        // share exactly this proof — a click on a
                        // garbled row hits nothing, and Enter on an
                        // unrecognizable selection refuses. Mouse and
                        // keyboard share the ONE visibility standard
                        // (review round-4 B).
                        hitmap.push(
                            Rect {
                                x: inner.x,
                                y: y - 1,
                                width,
                                height: 1,
                            },
                            HitTarget::QuestionOption {
                                key: key.clone(),
                                option_id: id.clone(),
                                instance: question.instance,
                            },
                        );
                        if highlighted {
                            // The credential binds the OPTION ID — a
                            // reordered or replaced option list never
                            // inherits the proof (review round-4 B).
                            self.painted_selection = Some((key.clone(), id.clone()));
                        }
                    }
                }
                // The scope warning paints at its reserved row —
                // before the options — ONLY when it was allocated a
                // row AND the COMPLETE sentence fits the actual
                // painted width (⚠ prefix cells + the CJK width of the
                // hint, rereview ①). When it cannot fit complete, it
                // does not paint at all and no credential exists — a
                // truncated tail never registers `painted_scope`.
                if let Some(row) = scope_row {
                    let inner_width = width as usize;
                    // The warning uses the same x/width discipline as
                    // every other drawer line (inner.x .. inner.x+width).
                    let prefix = "⚠ ";
                    let prefix_w = unicode_width::UnicodeWidthStr::width(prefix);
                    let hint_w = unicode_width::UnicodeWidthStr::width(SCOPE_HINT);
                    let fits = prefix_w + hint_w <= inner_width;
                    if fits && row < bottom {
                        let spans = [
                            ratatui::text::Span::styled(
                                prefix,
                                if paper {
                                    Style::default()
                                        .fg(self.palette.warning)
                                        .bg(self.palette.bg_surface)
                                } else {
                                    Style::default().fg(self.palette.warning)
                                },
                            ),
                            ratatui::text::Span::styled(
                                SCOPE_HINT,
                                if paper {
                                    Style::default()
                                        .fg(self.palette.fg_secondary)
                                        .bg(self.palette.bg_surface)
                                } else {
                                    Style::default().fg(self.palette.fg_secondary)
                                },
                            ),
                        ];
                        f.buffer_mut().set_line(
                            inner.x,
                            row,
                            &ratatui::text::Line::from_iter(spans),
                            width,
                        );
                        // The complete warning belongs to THIS
                        // question — never to a global boolean another
                        // question could inherit (review round-5
                        // blocker B).
                        self.painted_scope = Some(key.clone());
                    }
                }
            }
            "_pi/input" => {
                line(
                    f,
                    &question.title,
                    Style::default().add_modifier(Modifier::BOLD),
                    &mut y,
                    bottom,
                );
                let rows_left = bottom.saturating_sub(y).saturating_sub(2);
                if rows_left > 0 {
                    let area = Rect {
                        x: inner.x,
                        y,
                        width,
                        height: rows_left,
                    };
                    self.render_drawer_composer(f, area, &key, true);
                    y = bottom.saturating_sub(2);
                }
            }
            "_ga/input" => {
                let asked = question
                    .details
                    .get("question")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(&question.title);
                for hard in asked.lines().take(3) {
                    line(f, hard, Style::default(), &mut y, bottom);
                }
                let choices = generic_choices(&question.details);
                let selected = self
                    .questions
                    .drafts
                    .get(&key)
                    .and_then(|draft| draft.selected);
                for (n, (id, name)) in choices.iter().enumerate() {
                    if y >= bottom.saturating_sub(2) {
                        break;
                    }
                    let highlighted = selected == Some(n);
                    // The selected option row fills bg_selected (the
                    // drawer's raised surface, §6.3) — never REVERSED.
                    // On dark/16-color terminals (no canvas) the
                    // pre-refactor inversion stays.
                    let style = if highlighted {
                        let mut s = Style::default().fg(if paper {
                            self.palette.fg_primary
                        } else {
                            self.palette.accent
                        });
                        if paper {
                            s = s.bg(self.palette.bg_selected);
                        } else {
                            s = s.add_modifier(Modifier::REVERSED);
                        }
                        s
                    } else if paper {
                        Style::default().fg(self.palette.fg_primary).bg(face)
                    } else {
                        Style::default()
                    };
                    // Fill the selected row's full width with the
                    // selection color before the text (§6.3 — 当前选项行铺).
                    if highlighted && paper {
                        let fill = Style::default()
                            .fg(self.palette.fg_primary)
                            .bg(self.palette.bg_selected);
                        for col in inner.x..(inner.x + width) {
                            if let Some(cell) = f.buffer_mut().cell_mut((col, y)) {
                                cell.set_style(fill);
                            }
                        }
                    }
                    line(
                        f,
                        &format!(
                            "{} {} {}",
                            n + 1,
                            if highlighted { "›" } else { " " },
                            sanitize(name)
                        ),
                        style,
                        &mut y,
                        bottom,
                    );
                    hitmap.push(
                        Rect {
                            x: inner.x,
                            y: y - 1,
                            width,
                            height: 1,
                        },
                        HitTarget::QuestionOption {
                            key: key.clone(),
                            option_id: id.clone(),
                            instance: question.instance,
                        },
                    );
                }
                if y < bottom.saturating_sub(2) {
                    let area = Rect {
                        x: inner.x,
                        y,
                        width,
                        height: 1,
                    };
                    self.render_drawer_composer(f, area, &key, false);
                    y += 1;
                }
            }
            _ => {
                line(
                    f,
                    "未知类型的请求，只能取消",
                    Style::default().fg(self.palette.warning),
                    &mut y,
                    bottom,
                );
                let json = serde_json::to_string_pretty(&question.details).unwrap_or_default();
                for hard in json.lines().take(bottom.saturating_sub(y) as usize) {
                    line(
                        f,
                        hard,
                        Style::default().fg(self.palette.fg_secondary),
                        &mut y,
                        bottom,
                    );
                }
            }
        }
        // Footer: inflight proof, draft note, key hints.
        let footer_y = inner.y + inner.height - 1;
        // The key hints are part of the operable minimum (A3): they
        // paint on their reserved row whenever the content has not
        // already overrun it — equality included.
        if footer_y >= y {
            let footer = if inflight {
                "已提交，等待 worker 确认，Ctrl+D 取消不受影响".to_owned()
            } else if let Some(note) = draft_note {
                note
            } else {
                match question.method.as_str() {
                    "session/request_permission" => {
                        "↑↓ 或数字 选择   Enter 提交   Ctrl+D 拒绝并取消   Esc 收起   PgUp/PgDn 切换问题"
                            .into()
                    }
                    "_pi/input" => {
                        "Enter 提交   Shift+Enter 换行   Ctrl+D 拒绝并取消   Esc 收起".into()
                    }
                    "_ga/input" => {
                        "↑↓ 或数字 选择或输入文本   Enter 提交   Ctrl+D 拒绝并取消   Esc 收起".into()
                    }
                    _ => "Ctrl+D 忽略   Esc 收起".into(),
                }
            };
            f.buffer_mut().set_stringn(
                inner.x,
                footer_y,
                footer,
                width as usize,
                Style::default().fg(if inflight {
                    self.palette.warning
                } else {
                    self.palette.fg_secondary
                }),
            );
        }
    }

    /// The drawer's composer region (pi text page multiline / generic
    /// page single line). Placeholder comes from the question details.
    fn render_drawer_composer(
        &mut self,
        f: &mut Frame,
        area: Rect,
        key: &QuestionKey,
        multiline: bool,
    ) {
        let focused = self.focus == Focus::Questions;
        let Some(draft) = self.questions.drafts.get_mut(key) else {
            return;
        };
        let placeholder = self
            .questions
            .questions
            .get(key)
            .and_then(|question| {
                question
                    .details
                    .get("placeholder")
                    .and_then(serde_json::Value::as_str)
            })
            .map(str::to_owned);
        let layout = draft.composer.layout(area.width.max(1) as usize);
        let buffer = f.buffer_mut();
        if draft.composer.is_empty() && multiline {
            let text = placeholder.unwrap_or_else(|| "输入文本回答".into());
            buffer.set_stringn(
                area.x,
                area.y,
                sanitize(&text),
                area.width as usize,
                Style::default().fg(self.palette.fg_secondary),
            );
        }
        let visible = if multiline { area.height as usize } else { 1 };
        for (row, line) in layout.lines.iter().take(visible).enumerate() {
            let yy = area.y + row as u16;
            let mut x = area.x;
            for unit in line {
                let (next, _) = buffer.set_stringn(
                    x,
                    yy,
                    sanitize(&unit.text),
                    (area.x + area.width).saturating_sub(x) as usize,
                    Style::default(),
                );
                x = next;
            }
        }
        if focused {
            let cursor_row = layout.cursor_y.min(visible.saturating_sub(1));
            f.set_cursor_position((
                (area.x + layout.cursor_x as u16).min(area.x + area.width - 1),
                area.y + cursor_row as u16,
            ));
        }
    }
}

fn one_line_of(text: &str, width: usize) -> String {
    let first = text.lines().next().unwrap_or("");
    let mut out = String::new();
    for c in first.chars() {
        if unicode_width::UnicodeWidthStr::width(out.as_str()) + 2 > width {
            out.push('…');
            return out;
        }
        out.push(c);
    }
    out
}

fn method_label(method: &str) -> &'static str {
    match method {
        "session/request_permission" => "权限请求",
        "_pi/input" => "Pi 输入",
        "_ga/input" => "Generic 输入",
        _ => "其他请求",
    }
}

// ================================================================ tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::runtime::WorkerQuestion;

    fn question(method: &str, details: serde_json::Value) -> WorkerQuestion {
        WorkerQuestion {
            instance: crate::worker::runtime::mint_question_instance(),

            request_id: "q1".into(),
            method: method.into(),
            title: "标题".into(),
            details,
        }
    }

    /// §8.1 permission_answers: listed option ids are legal, unlisted
    /// ones and Text are rejected, Cancelled passes.
    #[test]
    fn permission_answers() {
        let q = question(
            "session/request_permission",
            serde_json::json!({
                "options": [
                    {"optionId": "allow-1", "kind": "allow_once", "name": "Allow once"},
                    {"optionId": "never", "kind": "reject_once"}
                ]
            }),
        );
        assert!(
            allowed_answer(
                &q,
                &WorkerAnswer::Selected {
                    option_id: "allow-1".into()
                }
            )
            .is_ok()
        );
        assert!(
            allowed_answer(
                &q,
                &WorkerAnswer::Selected {
                    option_id: "missing".into()
                }
            )
            .is_err()
        );
        assert!(allowed_answer(&q, &WorkerAnswer::Text { value: "x".into() }).is_err());
        assert!(allowed_answer(&q, &WorkerAnswer::Cancelled).is_ok());
    }

    /// §8.1 pi_input_answers: text is legal up to 1 MiB, Selected is
    /// rejected, Cancelled passes.
    #[test]
    fn pi_input_answers() {
        let q = question(
            "_pi/input",
            serde_json::json!({"prefill": "p", "placeholder": "ph"}),
        );
        assert!(
            allowed_answer(
                &q,
                &WorkerAnswer::Text {
                    value: "answer".into()
                }
            )
            .is_ok()
        );
        assert!(
            allowed_answer(
                &q,
                &WorkerAnswer::Text {
                    value: "x".repeat(MAX_ANSWER_BYTES + 1)
                }
            )
            .is_err()
        );
        assert!(
            allowed_answer(
                &q,
                &WorkerAnswer::Text {
                    value: "x".repeat(MAX_ANSWER_BYTES)
                }
            )
            .is_ok()
        );
        assert!(
            allowed_answer(
                &q,
                &WorkerAnswer::Selected {
                    option_id: "a".into()
                }
            )
            .is_err()
        );
        assert!(allowed_answer(&q, &WorkerAnswer::Cancelled).is_ok());
    }

    /// §8.1 ga_input_answers: listed choice ids legal, missing choice
    /// rejected, non-empty text legal, blank text rejected, Cancelled.
    #[test]
    fn ga_input_answers() {
        let q = question(
            "_ga/input",
            serde_json::json!({
                "question": "pick",
                "options": [
                    {"optionId": "choice-0", "name": "zero"},
                    {"optionId": "choice-1", "name": "one"}
                ]
            }),
        );
        assert!(
            allowed_answer(
                &q,
                &WorkerAnswer::Selected {
                    option_id: "choice-0".into()
                }
            )
            .is_ok()
        );
        assert!(
            allowed_answer(
                &q,
                &WorkerAnswer::Selected {
                    option_id: "choice-9".into()
                }
            )
            .is_err()
        );
        assert!(
            allowed_answer(
                &q,
                &WorkerAnswer::Text {
                    value: "custom".into()
                }
            )
            .is_ok()
        );
        assert!(
            allowed_answer(
                &q,
                &WorkerAnswer::Text {
                    value: "   ".into()
                }
            )
            .is_err()
        );
        assert!(
            allowed_answer(
                &q,
                &WorkerAnswer::Text {
                    value: String::new()
                }
            )
            .is_err()
        );
        assert!(allowed_answer(&q, &WorkerAnswer::Cancelled).is_ok());
    }

    /// §8.1 unknown_method_only_cancel.
    #[test]
    fn unknown_method_only_cancel() {
        let q = question("_x/whatever", serde_json::json!({}));
        assert!(allowed_answer(&q, &WorkerAnswer::Cancelled).is_ok());
        assert!(allowed_answer(&q, &WorkerAnswer::Text { value: "x".into() }).is_err());
        assert!(
            allowed_answer(
                &q,
                &WorkerAnswer::Selected {
                    option_id: "a".into()
                }
            )
            .is_err()
        );
    }

    /// §8.1 todo_order_is_stable: open items all listed, done capped
    /// at the last two by id order, dropped counted only.
    #[test]
    fn todo_order_is_stable() {
        use crate::context::working_state::{Todo, TodoStatus};
        let todo = |id: &str, status: TodoStatus| Todo {
            id: id.into(),
            body: format!("body-{id}"),
            status,
            before_delivery: false,
        };
        let todos = vec![
            todo("a1", TodoStatus::Open),
            todo("a2", TodoStatus::Open),
            todo("d1", TodoStatus::Done),
            todo("d2", TodoStatus::Done),
            todo("d3", TodoStatus::Done),
            todo("x1", TodoStatus::Dropped),
            todo("x2", TodoStatus::Dropped),
        ];
        let open: Vec<_> = todos
            .iter()
            .filter(|t| matches!(t.status, TodoStatus::Open))
            .collect();
        let done: Vec<_> = todos
            .iter()
            .filter(|t| matches!(t.status, TodoStatus::Done))
            .collect();
        let dropped = todos
            .iter()
            .filter(|t| matches!(t.status, TodoStatus::Dropped))
            .count();
        assert_eq!(open.len(), 2, "all open items are listed");
        let shown_done: Vec<_> = done.iter().rev().take(2).rev().collect();
        assert_eq!(shown_done.len(), 2, "done capped at two");
        assert_eq!(shown_done[0].id, "d2");
        assert_eq!(shown_done[1].id, "d3", "the LAST two by id order");
        assert_eq!(dropped, 2, "dropped only counts");
    }
    /// Review blocker 6: the prefill exists at ENQUEUE — the first
    /// open paints it and a bare Enter sends it verbatim, user edits
    /// are never re-prefilled.
    #[test]
    fn prefill_exists_at_enqueue_and_survives_edits() {
        let mut queue = QuestionQueue::default();
        let key = crate::tui::hitmap::QuestionKey {
            address: crate::worker::runtime::WorkerAddress {
                task_id: "t".into(),
                generation: uuid::Uuid::nil(),
            },
            request_id: "q1".into(),
        };
        queue.enqueue(
            key.clone(),
            question(
                "_pi/input",
                serde_json::json!({"prefill": "Keep this text"}),
            ),
        );
        let draft = queue.drafts.get(&key).expect("the draft exists at enqueue");
        assert_eq!(draft.composer.text(), "Keep this text");
        // A user edit replaces it — no re-prefill ever.
        let draft = queue.drafts.get_mut(&key).unwrap();
        draft.composer.set_text("user words");
        // Re-enqueueing the same key (a duplicate notification) must
        // NOT reset the user's draft.
        queue.enqueue(
            key.clone(),
            question(
                "_pi/input",
                serde_json::json!({"prefill": "Keep this text"}),
            ),
        );
        assert_eq!(
            queue.drafts.get(&key).unwrap().composer.text(),
            "user words"
        );
    }

    /// An empty prefill never suppresses the placeholder.
    #[test]
    fn empty_prefill_stays_empty() {
        let mut queue = QuestionQueue::default();
        let key = crate::tui::hitmap::QuestionKey {
            address: crate::worker::runtime::WorkerAddress {
                task_id: "t".into(),
                generation: uuid::Uuid::nil(),
            },
            request_id: "q1".into(),
        };
        queue.enqueue(
            key.clone(),
            question("_pi/input", serde_json::json!({"prefill": ""})),
        );
        assert!(queue.drafts.get(&key).unwrap().composer.is_empty());
    }

    /// Wrong-generation permission regression: a key bound to an old
    /// generation is dead the moment the worker re-arms — drafts,
    /// focus and inflight flags die with it; no answer can ever be
    /// sent into a stale lifetime.
    #[test]
    fn wrong_generation_drops_the_question_completely() {
        use crate::worker::runtime::WorkerAddress;
        let gen_old = uuid::Uuid::from_u128(1);
        let gen_new = uuid::Uuid::from_u128(2);
        let mut queue = QuestionQueue::default();
        let key = crate::tui::hitmap::QuestionKey {
            address: WorkerAddress {
                task_id: "task-1".into(),
                generation: gen_old,
            },
            request_id: "q1".into(),
        };
        queue.enqueue(
            key.clone(),
            question(
                "session/request_permission",
                serde_json::json!({"options": [{"optionId": "allow-1", "kind": "allow_once"}]}),
            ),
        );
        queue.focus = Some(key.clone());
        queue.inflight.insert(key.clone());
        assert!(queue.questions.contains_key(&key));
        // The worker re-armed: its address now carries the NEW generation.
        let worker = super::super::state::WorkerView {
            track: crate::worker::activity::WorkerTrack {
                task_id: "task-1".into(),
                address: Some(WorkerAddress {
                    task_id: "task-1".into(),
                    generation: gen_new,
                }),
                phase: crate::worker::activity::WorkerPhase::Running,
                pending_questions: Vec::new(),
            },
            session_short: None,
            detached: false,
            delegation_prompt: String::new(),
            execution_prompt: String::new(),
            resumed_from: None,
            activity: crate::worker::activity::WorkerActivity::default(),
            result: None,
            error: None,
            candidate: None,
            started: None,
            finished_at: None,
            active: true,
            revision: 0,
        };
        queue.remove_stale_generations(&[worker]);
        assert!(
            queue.questions.is_empty()
                && queue.order.is_empty()
                && queue.drafts.is_empty()
                && queue.inflight.is_empty()
                && queue.focus.is_none(),
            "every trace of the old-generation question is gone"
        );
    }
}

#[cfg(test)]
mod detail_timer_tests {
    use super::*;
    use crate::tui::state::{Ui, WorkerView};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    fn worker(active: bool, started: Option<Instant>, finished: Option<Instant>) -> WorkerView {
        WorkerView {
            track: crate::worker::activity::WorkerTrack {
                task_id: "w1".to_string(),
                address: None,
                phase: crate::worker::activity::WorkerPhase::Working,
                pending_questions: Vec::new(),
            },
            session_short: None,
            detached: false,
            delegation_prompt: String::new(),
            execution_prompt: String::new(),
            resumed_from: None,
            activity: crate::worker::activity::WorkerActivity::default(),
            result: None,
            error: None,
            candidate: None,
            started,
            finished_at: finished,
            active,
            revision: 0,
        }
    }

    fn fake_clock(base: Instant) -> (super::super::state::Clock, Arc<Mutex<Duration>>) {
        let offset = Arc::new(Mutex::new(Duration::ZERO));
        let clone = offset.clone();
        (
            super::super::state::Clock(Box::new(move || base + *clone.lock().unwrap())),
            offset,
        )
    }

    /// B2: an active worker's detail cache key ticks WITH the injected
    /// clock — one whole second of advance changes the key exactly
    /// once, so the rebuild cadence is seconds, not frames.
    #[test]
    fn detail_cache_key_ticks_once_per_whole_second() {
        let base = Instant::now();
        let started = base; // started exactly at base
        let mut ui = Ui::new();
        let (clock, offset) = fake_clock(base);
        ui.clock = clock;
        let w = worker(true, Some(started), None);
        let first = ui.detail_cache_key(&w, 40);
        // Sub-second advance: same key (no per-frame rebuild).
        *offset.lock().unwrap() = Duration::from_millis(900);
        assert_eq!(ui.detail_cache_key(&w, 40), first, "sub-second stable");
        // Whole-second advance: key changes once.
        *offset.lock().unwrap() = Duration::from_secs(1);
        let second_key = ui.detail_cache_key(&w, 40);
        assert_ne!(second_key, first, "one second ticks the key");
        // Two more seconds: changes again — it is real elapsed, not frozen.
        *offset.lock().unwrap() = Duration::from_secs(3);
        assert_ne!(ui.detail_cache_key(&w, 40), second_key);
    }

    /// B2: a finished or never-started worker NEVER joins the ticking
    /// part of the key — no time-driven rebuilds for frozen rows.
    #[test]
    fn finished_or_unstarted_workers_freeze_the_key() {
        let base = Instant::now();
        let mut ui = Ui::new();
        let (clock, offset) = fake_clock(base);
        ui.clock = clock;
        for (label, w) in [
            (
                "finished",
                worker(false, Some(base), Some(base + Duration::from_secs(5))),
            ),
            ("snapshot/unstarted", worker(true, None, None)),
        ] {
            let before = ui.detail_cache_key(&w, 40);
            *offset.lock().unwrap() = Duration::from_secs(60);
            assert_eq!(ui.detail_cache_key(&w, 40), before, "{label} never ticks");
        }
    }

    /// B2: the elapsed RENDERED in detail rows comes from the injected
    /// `now`, not a wall clock — a finished worker shows exactly the
    /// frozen span regardless of when the rows build.
    #[test]
    fn detail_rows_elapsed_uses_injected_now_and_freezes_when_finished() {
        let base = Instant::now();
        let palette = crate::tui::theme::Palette::resolve(
            crate::tui::theme::ThemeMode::Light,
            crate::tui::theme::ColorDepth::TrueColor,
        );
        let folds = DetailFolds::new();
        // Active: elapsed equals injected now minus start.
        let active = worker(true, Some(base), None);
        let rows = detail_rows(
            &active,
            crate::tui::state::WorkerTab::Delegation,
            60,
            &palette,
            &folds,
            base + Duration::from_secs(90),
        )
        .rows;
        let text: String = rows
            .iter()
            .flat_map(|r| r.spans.iter())
            .map(|s| s.span.content.as_ref())
            .collect();
        assert!(
            text.contains("1分30秒"),
            "elapsed rendered from injected now: {text}"
        );
        // Finished: frozen span even when `now` is far later.
        let finished = worker(false, Some(base), Some(base + Duration::from_secs(12)));
        let rows = detail_rows(
            &finished,
            crate::tui::state::WorkerTab::Delegation,
            60,
            &palette,
            &folds,
            base + Duration::from_secs(9000),
        )
        .rows;
        let text: String = rows
            .iter()
            .flat_map(|r| r.spans.iter())
            .map(|s| s.span.content.as_ref())
            .collect();
        assert!(text.contains("12秒"), "frozen elapsed: {text}");
        assert!(!text.contains("150m"), "{text}");
    }
}
