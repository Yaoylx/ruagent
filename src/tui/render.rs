use super::hitmap::{HitTarget, Pane};
use super::state::{Focus, ScrollPosition, Ui, sanitize};
use super::transcript::RowRef;
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::Style,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Width-aware truncation with an ellipsis — the status bar error
/// truncates, never drops (plan §5.3.6).
fn truncate_cells(text: &str, width: usize) -> String {
    if UnicodeWidthStr::width(text) <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    // The result NEVER exceeds `width` cells — the ellipsis is part of
    // the budget, not extra. Width decreases monotonically with the
    // target so iterative shrinkers always make progress.
    let mut out = String::new();
    for c in text.chars() {
        let cw = UnicodeWidthChar::width(c).unwrap_or(0);
        if UnicodeWidthStr::width(out.as_str()) + cw + 1 > width {
            break;
        }
        out.push(c);
    }
    out.push('…');
    out
}

fn clamp(position: &mut ScrollPosition, total: usize, visible: u16) {
    if let ScrollPosition::Offset(n) = position {
        *n = (*n).min(total.saturating_sub(visible as usize));
    }
}

pub(super) fn format_worker_elapsed(seconds: u64) -> String {
    const SECONDS_PER_MINUTE: u64 = 60;
    const SECONDS_PER_HOUR: u64 = 60 * SECONDS_PER_MINUTE;

    if seconds < SECONDS_PER_MINUTE {
        return format!("{seconds}秒");
    }

    let hours = seconds / SECONDS_PER_HOUR;
    let minutes = (seconds % SECONDS_PER_HOUR) / SECONDS_PER_MINUTE;
    let seconds = seconds % SECONDS_PER_MINUTE;
    let mut parts = Vec::with_capacity(3);

    if hours > 0 {
        parts.push(format!("{hours}时"));
    }
    if minutes > 0 {
        parts.push(format!("{minutes}分"));
    }
    if hours == 0 && seconds > 0 {
        parts.push(format!("{seconds}秒"));
    }

    parts.join("")
}

impl Ui {
    pub fn draw(&mut self, f: &mut Frame) {
        let area = f.area();
        if area.width == 0 || area.height == 0 {
            return;
        }
        // EVERY frame invalidates the previous painted-visibility
        // credential before anything draws (review round-3 blocker 2):
        // a skipped drawer, a tiny frame, a resize or a layout change
        // must never let a stale credential authorize a confirm — only
        // a recognizably painted row of THIS frame re-earns it.
        self.painted_selection = None;
        self.painted_rows.clear();
        self.painted_scope = None;
        self.frame_entry_rows.clear();
        self.frame_occlusions.clear();
        self.frame_geo_occlusions.clear();
        self.painted_worker_rows.clear();
        let mut hitmap = std::mem::replace(&mut self.hitmap, super::hitmap::HitMap::new());
        hitmap.clear();
        // Narrow/wide contract (plan §5.3.1): side-by-side needs width
        // ≥ 100, height ≥ 17 and something to show; narrower screens
        // page between the conversation and the workers view.
        let compact = area.width < 100 || area.height < 17;
        self.narrow = compact;
        let has_sidebar_content = !self.worker_pane.workers.is_empty() || !self.todos.is_empty();
        // ---------------- bottom structure: the pure row budget (§2.2)
        //
        // Priority (the ONLY authority, design §1.1): status row on the
        // last screen row → drawer (target 3 rows) → input → history.
        // All subtraction saturates; the numeric table of §2.2 is the
        // test oracle.
        let h = area.height;
        let drawer_open = self.questions.open && !self.questions.is_empty();
        // Three tiers (§2.1): roomy H≥36 (padding 2 + canvas row 1),
        // standard 24≤H<36 (padding 2), compact H<24 or drawer open.
        let mut padding: u16 = if h >= 24 && !drawer_open { 2 } else { 0 };
        let mut canvas_gap: u16 = if h >= 36 && !drawer_open { 1 } else { 0 };
        let n_cap: u16 = if h < 24 || drawer_open {
            3
        } else if h >= 36 {
            8
        } else {
            5
        };
        // Input content rows: the draft soft-wrapped at the surface's
        // text width W-6 (§2.2 last paragraph — layout and drawing use
        // the SAME width). Rows hidden by the n_cap clamp scroll inside
        // the surface (existing behavior).
        let text_w = area.width.saturating_sub(6).max(1) as usize;
        let visual_lines = self.cached_composer_layout(text_w).lines.len() as u16;
        let avail = h.saturating_sub(1);
        let drawer_h = if drawer_open {
            let target = (h / 3).clamp(5, 12);
            target.min((avail.min(3)).max(avail.saturating_sub(1)))
        } else {
            0
        };
        // n_cap = draft rows clamped to the tier maximum; n fits the
        // budget after the drawer (spec §2.2 line `n = min(n_cap, …)`).
        let n_cap = n_cap.min(visual_lines.max(1));
        let n = n_cap.min(avail.saturating_sub(drawer_h));
        // Compromise order (§2.2): the canvas gap yields first, then
        // the padding. Signed math — saturating subtraction cannot
        // express the deficit.
        let deficit =
            avail as i32 - drawer_h as i32 - padding as i32 - canvas_gap as i32 - n as i32;
        if deficit < 0 {
            canvas_gap = 0;
        }
        let deficit =
            avail as i32 - drawer_h as i32 - padding as i32 - canvas_gap as i32 - n as i32;
        if deficit < 0 {
            padding = 0;
        }
        let history_h = avail
            .saturating_sub(drawer_h)
            .saturating_sub(padding)
            .saturating_sub(canvas_gap)
            .saturating_sub(n);
        // Concrete vertical geometry, bottom-up (status is ALWAYS the
        // last row). Above the drawer, history takes what remains.
        let mut y = area.y + h; // one past the bottom
        let status = if h > 0 {
            y = y.saturating_sub(1);
            Rect {
                x: area.x,
                y,
                width: area.width,
                height: 1,
            }
        } else {
            Rect::default()
        };
        // The input surface spans pad_bottom + n + pad_top rows.
        let pad_bottom = padding.min(1);
        let pad_top = padding.saturating_sub(1).min(1);
        y = y.saturating_sub(pad_bottom);
        y = y.saturating_sub(n);
        let input_top = y;
        y = y.saturating_sub(pad_top);
        let input = Rect {
            x: area.x,
            y,
            width: area.width,
            height: pad_top + n + pad_bottom,
        };
        // The canvas gap row (roomy tier) sits above the surface.
        y = y.saturating_sub(canvas_gap);
        let canvas_gap_row = if canvas_gap > 0 {
            Some(Rect {
                x: area.x,
                y,
                width: area.width,
                height: canvas_gap,
            })
        } else {
            None
        };
        // The drawer sits directly above the canvas gap/input surface.
        y = y.saturating_sub(drawer_h);
        let drawer = if drawer_h > 0 {
            Some(Rect {
                x: area.x,
                y,
                width: area.width,
                height: drawer_h,
            })
        } else {
            None
        };
        // The conversation occupies everything above the drawer.
        let main = Rect {
            x: area.x,
            y: area.y,
            width: area.width,
            height: history_h.min(y.saturating_sub(area.y)),
        };
        // The paper canvas paints itself (§3.2 invariant 1): every cell
        // of the frame starts as canvas color with fg_primary — the
        // terminal's unknown default background never shows through.
        // ratatui's cell diff keeps unchanged bytes off the wire, so
        // idle frames still emit nothing.
        let buffer = f.buffer_mut();
        if self.palette.self_painted() {
            let canvas_style = Style::default()
                .fg(self.palette.fg_primary)
                .bg(self.palette.bg_canvas);
            for row in area.y..(area.y + area.height) {
                for col in area.x..(area.x + area.width) {
                    if let Some(cell) = buffer.cell_mut((col, row)) {
                        cell.set_style(canvas_style);
                    }
                }
            }
        }
        // The input surface's padding rows are PURE vacuum rows: whole
        // rows of spaces on bg_input, full width (§2.1/§11.1-2). The
        // content rows paint inside render_input.
        if self.palette.self_painted() {
            let input_style = Style::default()
                .fg(self.palette.fg_primary)
                .bg(self.palette.bg_input);
            for row in input.y..(input.y + input.height) {
                for col in input.x..(input.x + input.width) {
                    if let Some(cell) = buffer.cell_mut((col, row)) {
                        cell.set_style(input_style);
                    }
                }
            }
        }
        let input_content = Rect {
            x: input.x,
            y: input_top,
            width: input.width,
            height: n,
        };
        // (canvas_gap_row is pure canvas — already painted above.)
        let _ = canvas_gap_row;
        // Side-by-side: the sidebar column clamps to [32, 48] cells at
        // 32% of the width; Ctrl+B hides it and the conversation fills.
        let side_by_side = !compact && has_sidebar_content && !self.sidebar_hidden;
        self.side_by_side_frame = side_by_side;
        let (conversation, workers) = if side_by_side {
            let sidebar_w =
                Self::sidebar_width(area.width).min(main.width.saturating_sub(20).max(16));
            let s = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Min(20), Constraint::Length(sidebar_w)])
                .split(main);
            (s[0], Some(s[1]))
        } else {
            (main, None)
        };
        // Compact paging: the workers view replaces the conversation
        // only when the user paged to it; Ctrl+B pages back. Ctrl+B
        // itself must page in ONE press — input.rs force-sets
        // `show_workers` when unhiding in a compact frame, so this
        // single flag decides the page (review: the first narrow
        // Ctrl+B either did nothing or — with a naive fix — hid the
        // conversation entirely).
        // Compact worker page: the sidebar renders with the same
        // margins the grid uses (origin O = 2, two right columns
        // reserved — the last one is the detail scrollbar seat).
        let mut conversation_thumb: Option<(u16, u16)> = None;
        if compact && self.show_workers && !self.sidebar_hidden && has_sidebar_content {
            let page = Rect {
                x: main.x + 2,
                y: main.y,
                width: main.width.saturating_sub(4),
                height: main.height,
            };
            self.render_sidebar(f, page, &mut hitmap);
        } else {
            conversation_thumb = self.render_conversation(f, conversation, &mut hitmap);
        }
        if let Some(a) = workers {
            // The seam column: the ONLY vertical line of the interface.
            // It doubles as the conversation scrollbar — thumb rows
            // paint heavy `┃` in muted, the rest the plain hairline.
            let buffer = f.buffer_mut();
            let line_x = a.x;
            for row in a.y..(a.y + a.height) {
                let ly = row - a.y;
                let on_thumb =
                    conversation_thumb.is_some_and(|(top, len)| ly >= top && ly < top + len);
                let (glyph, style) = if on_thumb {
                    ("┃", Style::default().fg(self.palette.muted))
                } else {
                    ("│", Style::default().fg(self.palette.border))
                };
                buffer.set_stringn(line_x, row, glyph, 1, style);
            }
            if conversation_thumb.is_some() {
                hitmap.push(
                    Rect {
                        x: line_x,
                        y: a.y,
                        width: 1,
                        height: a.height,
                    },
                    HitTarget::Scrollbar(Pane::Conversation),
                );
            }
            let sidebar_inner = Rect {
                // One canvas column each side of the seam; the two
                // rightmost screen columns are the canvas gap plus
                // the detail scrollbar seat.
                x: a.x + 2,
                y: a.y,
                width: a.width.saturating_sub(4),
                height: a.height,
            };
            self.render_sidebar(f, sidebar_inner, &mut hitmap);
        }
        if let Some(a) = drawer {
            self.render_drawer(f, a, &mut hitmap);
        }
        if input.height > 0 {
            self.render_input(f, input, input_content, &mut hitmap)
        }
        if status.height > 0 {
            hitmap.push(status, HitTarget::Pane(Pane::StatusBar));
            self.render_status(f, status);
        }
        match self.modal.clone() {
            Some(crate::tui::state::Modal::ModelSelection(selection)) => {
                self.render_model_selection(f, area, &selection, None);
            }
            Some(crate::tui::state::Modal::Confirm(selection, arm)) => {
                self.render_model_selection(f, area, &selection, Some(&arm));
            }
            Some(crate::tui::state::Modal::EffortSelection(selection)) => {
                self.render_effort_selection(f, area, &selection);
            }
            None => {}
        }
        // Selectors and overlays cover arbitrary conversation content:
        // while any of them exists the whole frame is evidence of
        // NOTHING underneath (conservative — the exit report would
        // rather re-print a verdict than pretend it was read).
        if self.modal.is_some() || self.overlay.is_some() {
            self.frame_occlusions.push(area);
        }
        self.render_overlay(f, area, &mut hitmap);
        self.hitmap = hitmap;
    }

    /// The status row (§7): canvas-colored, ALWAYS the screen's last
    /// row, one padding column on each side. Left group (never dropped,
    /// only truncated): state · mode (+ mouse-off note) · pending
    /// questions · error. Right group (right-aligned, droppable in
    /// order hints → toast → drops → model → context last): the context
    /// meter · model · effort · drops/toast · key hints. The canvas is
    /// paper, so pending-question and error slots use semantic colors
    /// as TEXT — allowed on the canvas per §1.5 (contrast-verified).
    fn render_status(&self, f: &mut Frame, a: Rect) {
        use crate::tui::theme::{BUSY_HINT, IDLE_HINT, stop_hint};
        let width = a.width as usize;
        if width == 0 {
            return;
        }
        let paper = self.palette.self_painted();
        let canvas = self.palette.bg_canvas;
        let fg_on_canvas = |color: ratatui::style::Color| {
            let s = Style::default().fg(color);
            if paper { s.bg(canvas) } else { s }
        };
        let muted = fg_on_canvas(self.palette.muted);
        let secondary = fg_on_canvas(self.palette.fg_secondary);

        // One slot is a sequence of (text, style) parts painted without
        // separators between them; slots are joined by a separator.
        struct LSlot {
            parts: Vec<(String, Style)>,
        }
        impl LSlot {
            fn text(&self) -> String {
                self.parts.iter().map(|(t, _)| t.clone()).collect()
            }
        }

        // ---------------- left group (never dropped) ----------------
        // 1. state — real elapsed time via the INJECTED clock.
        let state_slot: LSlot = if self.exit_requested {
            // A graceful `exit`/`/exit` in flight is NOT a Ctrl+C stop
            // sequence — report it honestly (blocking review fix 2).
            let text = if self.quit_after_turn && !self.ctrl_c_armed && !self.stop_command_sent {
                "任务结束后退出，Ctrl+C 立即停止".to_owned()
            } else {
                stop_hint(self.client_mode).to_owned()
            };
            LSlot {
                parts: vec![(text, fg_on_canvas(self.palette.warning))],
            }
        } else if self.client_detach {
            LSlot {
                parts: vec![("已分离".into(), muted)],
            }
        } else if self.busy {
            let elapsed = self
                .clock
                .now()
                .saturating_duration_since(self.activity_started)
                .as_secs();
            LSlot {
                parts: vec![
                    ("运行中".to_owned(), secondary),
                    (format!(" {}", format_worker_elapsed(elapsed)), muted),
                ],
            }
        } else {
            LSlot {
                parts: vec![("就绪".into(), muted)],
            }
        };
        // 2. mode — never dropped; mouse-off appends its note here.
        let mut mode = if self.client_mode {
            "客户端".to_owned()
        } else {
            "独立".to_owned()
        };
        if !self.mouse {
            mode.push_str("  鼠标已关");
        }
        // 3. pending questions.
        let pending = self.questions.order.len();
        // 4. error — never dropped, truncates with an ellipsis.
        let error = self.turn_error.clone().unwrap_or_default();

        // ---------------- right group (droppable) ----------------
        struct RSlot {
            display_order: usize,
            drop_order: usize,
            parts: Vec<(String, Style)>,
        }
        impl RSlot {
            fn width(&self) -> usize {
                self.parts
                    .iter()
                    .map(|(t, _)| UnicodeWidthStr::width(t.as_str()))
                    .sum()
            }
        }
        let mut candidates: Vec<RSlot> = Vec::new();
        // Display order: volatile information on the LEFT, stable facts
        // rightmost — toasts come and go without pushing the model name.
        if !self.status_line.status.is_empty() && self.status_line.status != error {
            candidates.push(RSlot {
                display_order: 1,
                drop_order: 2,
                parts: vec![(self.status_line.status.clone(), muted)],
            });
        }
        let drops = self.dropped_activity + self.dropped_deltas;
        if drops > 0 {
            candidates.push(RSlot {
                display_order: 2,
                drop_order: 3,
                parts: vec![(format!("丢弃 {drops}"), fg_on_canvas(self.palette.warning))],
            });
        }
        // Key hints: busy always; browse focus offers the way home;
        // idle only with a non-empty draft. While exiting, the stop
        // hint lives ONLY in the left group's state slot (no dup).
        let browse_focus = matches!(
            self.focus,
            Focus::Conversation | Focus::WorkerList | Focus::WorkerDetails
        );
        let hint = if self.exit_requested {
            String::new()
        } else if self.busy {
            BUSY_HINT.into()
        } else if browse_focus {
            "Esc 回到输入框".into()
        } else if !self.input.composer.is_empty() {
            IDLE_HINT.into()
        } else {
            String::new()
        };
        if !hint.is_empty() {
            candidates.push(RSlot {
                display_order: 3,
                drop_order: 1,
                parts: vec![(hint, muted)],
            });
        }
        if !self.status_line.current_model.is_empty() {
            candidates.push(RSlot {
                display_order: 4,
                drop_order: 4,
                parts: vec![(self.status_line.current_model.clone(), secondary)],
            });
        }
        if !self.status_line.context_status_line.is_empty()
            && let Some(occupancy) = self.status_line.context_occupancy
        {
            let pct = occupancy.max(0.0);
            let filled = (pct.min(1.0) * 8.0).round() as usize;
            let zone_color = match self.status_line.context_zone.as_deref() {
                Some("normal") => self.palette.success,
                Some("warning") => self.palette.warning,
                Some("high") => self.palette.danger,
                _ => self.palette.muted,
            };
            let filled_bar: String = (0..filled).map(|_| '▰').collect();
            let empty_bar: String = (filled..8).map(|_| '▱').collect();
            candidates.push(RSlot {
                display_order: 5,
                drop_order: 5,
                parts: vec![
                    (filled_bar, fg_on_canvas(zone_color)),
                    (empty_bar, fg_on_canvas(self.palette.border)),
                    (format!(" {:.0}%", pct * 100.0), secondary),
                ],
            });
        }

        // ---------------- geometry (redesign §2.7 final values) --------
        // Symbol slot at a.x+2 (busy `●` only), left-group text from
        // a.x+4, the right group ends before a.x+width-2 — columns
        // W-2 and W-1 stay blank canvas.
        let sep = "  ";
        let sep_w = UnicodeWidthStr::width(sep);
        let inner_width = width.saturating_sub(6);

        let mut left: Vec<LSlot> = vec![state_slot];
        left.push(LSlot {
            parts: vec![(mode.clone(), muted)],
        });
        if pending > 0 {
            left.push(LSlot {
                parts: vec![
                    (
                        format!("{pending} 个提问待回答"),
                        fg_on_canvas(self.palette.warning),
                    ),
                    ("  Ctrl+Q".to_owned(), muted),
                ],
            });
        }
        if !error.is_empty() {
            left.push(LSlot {
                parts: vec![(error.clone(), fg_on_canvas(self.palette.danger))],
            });
        }

        // The left group NEVER drops a slot — at crushing widths every
        // slot truncates toward its recognizable floor. Sacrifice order
        // before any content character is lost: (1) the mouse note,
        // (2) the busy elapsed digits, (3) the pending key hint part,
        // (4) the separator padding. Then slot texts toward floors.
        let mut left_sep = sep;
        let slot_width = |slots: &[LSlot], s: &str| -> usize {
            slots
                .iter()
                .map(|slot| UnicodeWidthStr::width(slot.text().as_str()))
                .sum::<usize>()
                + UnicodeWidthStr::width(s) * slots.len().saturating_sub(1)
        };
        if slot_width(&left, left_sep) > inner_width && mode.contains("鼠标已关") {
            left[1] = LSlot {
                parts: vec![(
                    if self.client_mode {
                        "客户端".into()
                    } else {
                        "独立".into()
                    },
                    muted,
                )],
            };
        }
        if slot_width(&left, left_sep) > inner_width
            && self.busy
            && !self.exit_requested
            && !self.client_detach
        {
            left[0] = LSlot {
                parts: vec![("运行中".to_owned(), secondary)],
            };
        }
        if slot_width(&left, left_sep) > inner_width && pending > 0 {
            left[2] = LSlot {
                parts: vec![(format!("? {pending}"), fg_on_canvas(self.palette.warning))],
            };
        }
        if slot_width(&left, left_sep) > inner_width {
            left_sep = " ";
        }
        // Floor widths in display cells (final values, redesign §2.7):
        //   state 6 (`运行中`), mode 4, pending 3 (`? N`), error 6.
        let floor = |index: usize| -> usize {
            match index {
                0 => 6,
                1 => 4,
                2 => 3,
                _ => 6,
            }
        };
        let originals: Vec<String> = left.iter().map(|slot| slot.text()).collect();
        let mut targets: Vec<usize> = originals
            .iter()
            .map(|t| UnicodeWidthStr::width(t.as_str()))
            .collect();
        let lsep_w = UnicodeWidthStr::width(left_sep);
        let target_total = |targets: &[usize]| {
            targets.iter().sum::<usize>() + lsep_w * targets.len().saturating_sub(1)
        };
        for _ in 0..256 {
            if target_total(&targets) <= inner_width {
                break;
            }
            let order: Vec<usize> = {
                let mut v: Vec<usize> = Vec::new();
                if !error.is_empty() {
                    v.push(left.len() - 1);
                }
                v.push(0);
                if pending > 0 {
                    v.push(2);
                }
                v.push(1);
                v
            };
            let mut shrank = false;
            for idx in order {
                if idx >= targets.len() {
                    continue;
                }
                if targets[idx] > floor(idx) {
                    targets[idx] -= 1;
                    shrank = true;
                    break;
                }
            }
            if !shrank {
                break;
            }
        }
        // Truncation clips part by part in order, inside the slot's
        // budget — every surviving part KEEPS its own style: "运行中"
        // stays fg_secondary while its " 5秒" stays muted, and the
        // pending slot's "Ctrl+Q" keeps muted next to warning
        // (redesign §2.7). Earlier parts win the budget, trailing
        // parts lose their tail first.
        let clip_styled_parts =
            |parts: &[(String, Style)], budget: usize| -> Vec<(String, Style)> {
                let mut out: Vec<(String, Style)> = Vec::new();
                let mut left_budget = budget;
                for (text, style) in parts {
                    if left_budget == 0 {
                        break;
                    }
                    let w = UnicodeWidthStr::width(text.as_str());
                    if w <= left_budget {
                        out.push((text.clone(), *style));
                        left_budget -= w;
                    } else {
                        let clipped = truncate_cells(text, left_budget);
                        if !clipped.is_empty() {
                            out.push((clipped, *style));
                        }
                        break;
                    }
                }
                out
            };
        let mut left_texts: Vec<Vec<(String, Style)>> = Vec::new();
        for (idx, slot) in left.iter().enumerate() {
            left_texts.push(clip_styled_parts(&slot.parts, targets[idx]));
        }
        let left_w = left_texts
            .iter()
            .map(|parts| {
                parts
                    .iter()
                    .map(|(t, _)| UnicodeWidthStr::width(t.as_str()))
                    .sum::<usize>()
            })
            .sum::<usize>()
            + lsep_w * left_texts.len().saturating_sub(1);

        let mut survivors: Vec<&RSlot> = candidates.iter().collect();
        loop {
            let right_w = if survivors.is_empty() {
                0
            } else {
                survivors.iter().map(|slot| slot.width()).sum::<usize>()
                    + sep_w * survivors.len().saturating_sub(1)
                    + if left_w > 0 { sep_w + 1 } else { 0 }
            };
            if left_w + right_w <= inner_width || survivors.is_empty() {
                break;
            }
            let drop_index = survivors
                .iter()
                .enumerate()
                .min_by_key(|(_, slot)| slot.drop_order)
                .map(|(index, _)| index)
                .unwrap_or(0);
            survivors.remove(drop_index);
        }
        survivors.sort_by_key(|slot| slot.display_order);

        // Paint: canvas-colored row, the busy dot in the symbol slot,
        // the left group from a.x+4, the right group right-aligned
        // ending before W-2.
        let buffer = f.buffer_mut();
        let row_style = fg_on_canvas(self.palette.fg_primary);
        if paper {
            for col in a.x..(a.x + a.width) {
                if let Some(cell) = buffer.cell_mut((col, a.y)) {
                    cell.set_style(row_style);
                }
            }
        }
        if width > 5 && self.busy && !self.exit_requested && !self.client_detach {
            buffer.set_stringn(a.x + 2, a.y, "●", 1, fg_on_canvas(self.palette.accent));
        }
        let mut x = a.x + 4;
        let right_x = a.x + a.width.saturating_sub(2);
        let mut first = true;
        for parts in &left_texts {
            if x >= right_x {
                break;
            }
            if !first {
                let (next, _) =
                    buffer.set_stringn(x, a.y, left_sep, right_x.saturating_sub(x) as usize, muted);
                x = next;
            }
            for (text, style) in parts {
                if x >= right_x {
                    break;
                }
                let (next, _) = buffer.set_stringn(
                    x,
                    a.y,
                    sanitize(text),
                    right_x.saturating_sub(x) as usize,
                    *style,
                );
                x = next;
            }
            first = false;
        }
        if !survivors.is_empty() {
            let right_w: usize = survivors.iter().map(|slot| slot.width()).sum::<usize>()
                + sep_w * (survivors.len() - 1);
            let mut x = right_x.saturating_sub(right_w as u16).max(x + 1);
            let mut first = true;
            for slot in survivors {
                if !first {
                    let (next, _) = buffer.set_stringn(x, a.y, sep, sep_w, muted);
                    x = next;
                }
                for (text, style) in &slot.parts {
                    if x >= right_x {
                        break;
                    }
                    let (next, _) = buffer.set_stringn(
                        x,
                        a.y,
                        sanitize(text),
                        right_x.saturating_sub(x) as usize,
                        *style,
                    );
                    x = next;
                }
                first = false;
            }
        }
    }

    /// The conversation pane: rows are the ONLY text source — drawing,    /// The conversation pane: rows are the ONLY text source — drawing,
    /// measuring and scrolling all read the same layout (plan §3.1).
    /// The rightmost column is reserved for the scrollbar, so wrapping
    /// never depends on its visibility.
    /// Returns this frame's scrollbar thumb `(top, len)` — the single
    /// source of truth the seam painting and hit registration use.
    fn render_conversation(
        &mut self,
        f: &mut Frame,
        a: Rect,
        hitmap: &mut super::hitmap::HitMap,
    ) -> Option<(u16, u16)> {
        if a.width == 0 || a.height == 0 {
            return None;
        }
        hitmap.push(a, HitTarget::Pane(Pane::Conversation));
        // No top rule, no title row: the model name appears exactly
        // once, in the status row. The pane is the bare canvas.
        let pane = a;
        // The unified column grid (redesign §2.1): one canvas column,
        // the symbol slot at relative col 2, the text axis at col 4.
        // `content_w` EXCLUDES the scrollbar column entirely — the
        // scrollbar lives outside `inner` (the seam column when
        // side-by-side, the screen edge otherwise).
        let sidebar_alongside = self.side_by_side_frame;
        let inner_width = if sidebar_alongside {
            pane.width.saturating_sub(2)
        } else {
            pane.width.saturating_sub(3)
        };
        let inner = Rect {
            x: pane.x + 1,
            y: pane.y,
            width: inner_width,
            height: pane.height,
        };
        if inner.width == 0 || inner.height == 0 {
            return None;
        }
        let content_w = inner.width.max(1);
        let generation_bumped = self.ensure_layout(content_w);
        if generation_bumped {
            if let Some((_, _, generation)) = &self.selecting.selection
                && *generation != self.transcript.row_index.generation
            {
                self.selecting.selection = None;
            }
        }
        let visible = inner.height;
        let total = self.transcript.row_index.total;
        self.transcript.conversation_max = total.saturating_sub(visible as usize);
        clamp(&mut self.transcript.conversation_scroll, total, visible);
        let start = match self.transcript.conversation_scroll {
            ScrollPosition::Tail => {
                self.transcript.new_since_scroll = false;
                self.transcript.conversation_max
            }
            ScrollPosition::Offset(n) => n.min(self.transcript.conversation_max),
        };
        let end = start.saturating_add(visible as usize).min(total);
        // The pane geometry of THIS frame: selection coordinates,
        // scrollbar math and drag clamping all resolve through it
        // (plan §5.4.3).
        let max = self.transcript.conversation_max;
        let thumb = if max > 0 && visible > 0 && total > 0 {
            let len = ((visible as usize * visible as usize) / total.max(1))
                .max(1)
                .min(visible as usize) as u16;
            let travel = visible.saturating_sub(len);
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
            Pane::Conversation,
            super::hitmap::PaneGeom {
                rect: inner,
                first_row: start,
                content_w,
                thumb,
            },
        );
        let buffer = f.buffer_mut();
        for global in start..end {
            let y = inner.y + (global - start) as u16;
            match self
                .transcript
                .row_index
                .row_at(&self.transcript.history, global)
            {
                Some(RowRef::Separator(_)) => {}
                Some(RowRef::Row(id, local)) => {
                    let Some(&ei) = self.transcript.row_index.ids.get(&id) else {
                        continue;
                    };
                    let Some(layout) = self.transcript.history[ei].layout.as_ref() else {
                        continue;
                    };
                    let Some(row) = layout.rows.get(local) else {
                        continue;
                    };
                    let fold_marked = self.transcript.fold_highlight == Some(id)
                        && row.target == Some(super::transcript::RowTarget::ToggleFold);
                    // Raised rows (user band, code well) fill their
                    // heart width with their background BEFORE the
                    // spans — the trailing padding is part of the
                    // surface (§5.2/§11.1-5/7).
                    if let Some(bg) = row.bg {
                        // The fill starts `bg_bleed` columns LEFT of
                        // the decor end: the user band covers its
                        // marker column, the code well keeps one
                        // padding column before the text.
                        let fill = Style::default().fg(self.palette.fg_primary).bg(bg);
                        let fill_start = inner
                            .x
                            .saturating_add(row.decor_width)
                            .saturating_sub(row.bg_bleed);
                        for col in fill_start..(inner.x + content_w) {
                            if let Some(cell) = buffer.cell_mut((col, y)) {
                                cell.set_style(fill);
                            }
                        }
                    }
                    let x_start = inner.x;
                    let mut x = inner.x;
                    for span in &row.decor {
                        let (next, _) = buffer.set_stringn(
                            x,
                            y,
                            span.content.as_ref(),
                            (inner.x + content_w).saturating_sub(x) as usize,
                            span.style,
                        );
                        x = next;
                    }
                    for span in &row.spans {
                        if x >= inner.x + content_w {
                            break;
                        }
                        // The n/p fold highlight shows as a reversed
                        // head row — the keyboard twin of a hovered
                        // click target (plan §5.4.6).
                        let mut style = span.span.style;
                        // Spans on a raised row that did not set their
                        // own background inherit the row's — every
                        // printed cell is an explicit fg+bg pair (§3.2).
                        if let Some(bg) = row.bg {
                            if span.span.style.bg.is_none() {
                                style = style.bg(bg);
                            }
                            if span.span.style.fg.is_none() {
                                style = style.fg(self.palette.fg_primary);
                            }
                        }
                        let style = if fold_marked {
                            style.add_modifier(ratatui::style::Modifier::REVERSED)
                        } else {
                            style
                        };
                        let (next, _) = buffer.set_stringn(
                            x,
                            y,
                            span.span.content.as_ref(),
                            (inner.x + content_w).saturating_sub(x) as usize,
                            style,
                        );
                        x = next;
                    }
                    // Per-row presentation evidence (review round-7):
                    // the exact screen row and painted x-extent of this
                    // layout row — the only credential the exit report
                    // trusts for "the user could see this verdict".
                    self.frame_entry_rows.entry(id).or_default().push((
                        local,
                        y,
                        x_start,
                        x.max(inner.x),
                    ));
                    // Interactive rows register their targets — by
                    // ENTRY ID, never by position (plan §5.4.2).
                    if let Some(target) = row.target {
                        hitmap.push(
                            Rect {
                                x: inner.x,
                                y,
                                width: content_w,
                                height: 1,
                            },
                            match target {
                                super::transcript::RowTarget::ToggleFold => HitTarget::Toggle(id),
                                super::transcript::RowTarget::ShowMore => HitTarget::ShowMore(id),
                            },
                        );
                    }
                }
                None => {}
            }
        }
        // The selection highlight: REVERSED only, never a background
        // color (plan §4.2). Keyboard-selection cursors render the same
        // way on their single cell.
        apply_selection_overlay(
            self,
            buffer,
            inner,
            content_w,
            start,
            end,
            Pane::Conversation,
        );
        // The scrollbar (no-sidebar layout): ONLY the thumb `┃` at
        // the pane's rightmost column — no track. Side-by-side the
        // thumb rides the seam column instead (drawn by draw() from
        // the returned thumb, the single source of truth).
        if let Some((top, len)) = thumb
            && !sidebar_alongside
        {
            let sx = pane.x + pane.width.saturating_sub(1);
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
                HitTarget::Scrollbar(Pane::Conversation),
            );
        }
        // The jump-to-bottom hint: never part of any Row, never copied.
        if matches!(
            self.transcript.conversation_scroll,
            ScrollPosition::Offset(_)
        ) && inner.width >= 12
        {
            let hint = if self.transcript.new_since_scroll {
                "↓ 有新内容"
            } else {
                "↓ 回到底部"
            };
            let w = unicode_width::UnicodeWidthStr::width(hint) as u16;
            if inner.width > w + 2 {
                let hx = inner.x + content_w.saturating_sub(w + 1);
                let hy = inner.y + inner.height - 1;
                buffer.set_stringn(
                    hx,
                    hy,
                    hint,
                    w as usize + 1,
                    Style::default().fg(if self.transcript.new_since_scroll {
                        self.palette.accent
                    } else {
                        self.palette.muted
                    }),
                );
                hitmap.push(
                    Rect {
                        x: hx,
                        y: hy,
                        width: w + 1,
                        height: 1,
                    },
                    HitTarget::JumpToBottom,
                );
                // The hint paints over the bottom conversation row —
                // whatever sits beneath it is not actually visible.
                let hint_rect = Rect {
                    x: hx,
                    y: hy,
                    width: w + 1,
                    height: 1,
                };
                self.frame_occlusions.push(hint_rect);
                self.frame_geo_occlusions.push(hint_rect);
            }
        }
        // The empty state (redesign §2.9): a quiet invitation at the
        // pane's bottom while the transcript is empty. Pure
        // decoration — no hit targets, no row-index entries, nothing
        // the copy extraction can see.
        if self.transcript.row_index.total == 0 && self.transcript.history_stream.is_none() {
            let text_x = inner.x.saturating_add(3);
            let mut lines: Vec<Vec<(String, Style)>> = Vec::new();
            if let Some(Some(root)) = &self.input.workspace_root {
                lines.push(vec![(
                    root.path.display().to_string(),
                    Style::default().fg(self.palette.fg_primary),
                )]);
            }
            lines.push(vec![(
                "直接输入问题开始".to_owned(),
                Style::default().fg(self.palette.fg_secondary),
            )]);
            lines.push(vec![
                (
                    "/ ".to_owned(),
                    Style::default().fg(self.palette.fg_secondary),
                ),
                (
                    "命令   ".to_owned(),
                    Style::default().fg(self.palette.muted),
                ),
                (
                    "@ ".to_owned(),
                    Style::default().fg(self.palette.fg_secondary),
                ),
                (
                    "引用文件   ".to_owned(),
                    Style::default().fg(self.palette.muted),
                ),
                (
                    "Ctrl+G ".to_owned(),
                    Style::default().fg(self.palette.fg_secondary),
                ),
                (
                    "用编辑器写长消息   ".to_owned(),
                    Style::default().fg(self.palette.muted),
                ),
                (
                    "/help ".to_owned(),
                    Style::default().fg(self.palette.fg_secondary),
                ),
                (
                    "全部按键".to_owned(),
                    Style::default().fg(self.palette.muted),
                ),
            ]);
            // Bottom-anchored: rows paint upward from the pane's last
            // row. Cramped heights drop lines by priority — the lead
            // line wins over the key hints, the path line goes first.
            let available = inner.height as usize;
            if available > 0 && text_x < inner.x + content_w {
                let path_line = if lines.len() == 3 {
                    Some(lines.remove(0))
                } else {
                    None
                };
                let mut kept: Vec<Vec<(String, Style)>> = Vec::new();
                for line in lines.into_iter() {
                    if kept.len() < available {
                        kept.push(line);
                    }
                }
                if kept.len() < available
                    && let Some(path_line) = path_line
                {
                    kept.insert(0, path_line);
                }
                let keep = kept.len();
                for (n, line) in kept.iter().enumerate() {
                    let y = inner.y + inner.height - keep as u16 + n as u16;
                    let mut x = text_x;
                    for (text, style) in line {
                        if x >= inner.x + content_w {
                            break;
                        }
                        let (next, _) = buffer.set_stringn(
                            x,
                            y,
                            sanitize(text),
                            (inner.x + content_w).saturating_sub(x) as usize,
                            *style,
                        );
                        x = next;
                    }
                }
            }
        }
        thumb
    }

    /// The input surface (§2.3, first-round D): a full-width white
    /// plane — no borders, no top rule. The prompt `›` sits at x+2,
    /// text starts at x+4, the right padding is 2 columns, so the soft
    /// wrap width is W−6 everywhere (layout budget AND drawing use the
    /// same width). The plane covers the padding rows above/below the
    /// content rows; clicking ANY row of it focuses the input.
    fn render_input(
        &mut self,
        f: &mut Frame,
        surface: Rect,
        content: Rect,
        hitmap: &mut super::hitmap::HitMap,
    ) {
        if surface.width == 0 || surface.height == 0 {
            return;
        }
        hitmap.push(surface, HitTarget::Pane(Pane::Input));
        let focused = self.focus == Focus::Input;
        if content.width == 0 || content.height == 0 {
            return;
        }
        let paper = self.palette.self_painted();
        let face = self.palette.bg_input;
        let face_style = |style: Style| {
            if paper { style.bg(face) } else { style }
        };
        // Text geometry (§2.3): prompt at x+2, text at x+4, right
        // padding 2 — the wrap width W−6 matches the layout budget's
        // width exactly.
        let text_x = content.x + 4;
        let content_w = content.width.saturating_sub(6).max(1) as usize;
        self.input.input_width = content_w;
        // Clone the cached layout once — the Ref borrow must end
        // before mutable paint work begins.
        let layout = (*self.cached_composer_layout(content_w)).clone();
        // Internal scroll: the cursor's visual row must be visible.
        let visible = content.height as usize;
        let mut scroll = self.input.composer.scroll as usize;
        if layout.cursor_y < scroll {
            scroll = layout.cursor_y;
        }
        if layout.cursor_y >= scroll + visible {
            scroll = layout.cursor_y + 1 - visible;
        }
        let max_scroll = layout.lines.len().saturating_sub(visible);
        scroll = scroll.min(max_scroll);
        self.input.composer.scroll = scroll as u16;

        let buffer = f.buffer_mut();
        // The prompt: idle `›`, quit_after_turn `▪`; busy keeps the
        // same STATIC prompt (no animation anywhere, §8). Accent when
        // focused, fg_secondary when not (§2.3).
        let prompt = if self.quit_after_turn { "▪" } else { "›" };
        let prompt_color = if focused {
            self.palette.accent
        } else {
            self.palette.fg_secondary
        };
        if content.height > 0 {
            buffer.set_stringn(
                content.x + 2,
                content.y,
                prompt,
                1,
                face_style(Style::default().fg(prompt_color)),
            );
        }
        if self.input.composer.is_empty() {
            // Empty draft: the long key hints live HERE (the status row
            // drops them, §7). fg_secondary on bg_input per §1.5.
            buffer.set_stringn(
                text_x,
                content.y,
                crate::tui::theme::INPUT_PLACEHOLDER,
                content_w,
                face_style(Style::default().fg(self.palette.fg_secondary)),
            );
        }
        for (row, line) in layout.lines.iter().enumerate().skip(scroll).take(visible) {
            let y = content.y + (row - scroll) as u16;
            let mut x = text_x;
            for unit in line {
                // Every input cell carries the face pair explicitly:
                // fg (role) + bg (input surface), §3.2 invariant 2.
                let style = face_style(if unit.atom {
                    Style::default().fg(self.palette.accent)
                } else {
                    Style::default().fg(self.palette.fg_primary)
                });
                let (next, _) = buffer.set_stringn(
                    x,
                    y,
                    sanitize(&unit.text),
                    (content.x + content.width.saturating_sub(2)).saturating_sub(x) as usize,
                    style,
                );
                x = next;
            }
        }
        // The cursor lands on its grapheme's cell — never inside a
        // wide character or an atom — clamped to [x+4, x+W−3] so it
        // never enters the right padding (§2.3).
        if self.modal.is_none() && focused {
            let cursor_row = layout.cursor_y.saturating_sub(scroll);
            if cursor_row < visible {
                let x = (text_x + layout.cursor_x as u16).clamp(
                    content.x + 4,
                    content.x + content.width.saturating_sub(3).max(4),
                );
                f.set_cursor_position((x, content.y + cursor_row as u16));
            }
        }
        // The completion popup sits directly ABOVE the input surface.
        if let Some(view) = self.input.completion.clone() {
            self.render_completion(f, surface, &view);
        }
    }

    /// The completion popup above the input surface: a raised white
    /// plane on bg_input with no border (§6.4), 1-cell padding on all
    /// sides, the current item on bg_selected with fg_primary text,
    /// descriptions in fg_secondary; at most 8 rows. Clear is followed
    /// by an explicit repaint of the plane (§3.2 invariant 3).
    fn render_completion(
        &mut self,
        f: &mut Frame,
        input_area: Rect,
        view: &super::composer::CompletionView,
    ) {
        // Two-column layout: the command in fg_primary, its
        // description in fg_secondary aligned one column past the
        // longest command in this popup. Rows carry the description
        // as a separate field so each half keeps its own color.
        let mut rows: Vec<(String, bool, Option<String>)> = Vec::new();
        if let Some(command) = &view.exact_command {
            let description = super::composer::slash_description(command).unwrap_or("");
            rows.push((
                command.clone(),
                false,
                if description.is_empty() {
                    None
                } else {
                    Some(description.to_owned())
                },
            ));
        }
        for (index, candidate) in view.candidates.iter().enumerate() {
            let description = if matches!(view.kind, super::composer::CompletionKind::Slash) {
                super::composer::slash_description(candidate).map(str::to_owned)
            } else {
                None
            };
            rows.push((
                candidate.clone(),
                index == self.input.completion_selected,
                description,
            ));
        }
        if matches!(view.kind, super::composer::CompletionKind::At) && rows.is_empty() {
            let message = self
                .input
                .file_index
                .notice
                .clone()
                .unwrap_or_else(|| "工作目录未知，请先用绝对路径".to_owned());
            rows.push((message, false, None));
        }
        if let Some(notice) = self.input.file_index.truncation_notice()
            && matches!(view.kind, super::composer::CompletionKind::At)
        {
            rows.push((notice.to_owned(), false, None));
        }
        if rows.is_empty() {
            return;
        }
        let screen = f.area();
        let paper = self.palette.self_painted();
        let face = if paper {
            self.palette.bg_input
        } else {
            ratatui::style::Color::Reset
        };
        let popup_x = input_area.x + 3;
        // The widest command plus two columns of gap plus the widest
        // description — the full two-column row drives the width.
        let max_cmd = rows
            .iter()
            .map(|(text, _, _)| unicode_width::UnicodeWidthStr::width(text.as_str()))
            .max()
            .unwrap_or(10);
        let max_row = rows
            .iter()
            .map(|(text, _, desc)| {
                unicode_width::UnicodeWidthStr::width(text.as_str())
                    + desc
                        .as_ref()
                        .map_or(0, |d| 2 + unicode_width::UnicodeWidthStr::width(d.as_str()))
            })
            .max()
            .unwrap_or(10);
        let width = max_row.clamp(12, screen.width.saturating_sub(4).max(12) as usize) as u16 + 2;
        let height = rows.len().min(8) as u16 + 2;
        // The shifted origin must not clip the right edge (M4).
        let width = width.min(screen.width.saturating_sub(popup_x + 1));
        // Widths 0/1/2 leave no room for even one text column after
        // the one-cell padding — paint nothing rather than underflow
        // `popup.width - 2` into a panic (Codex rereview defect ④
        // repro: typing `/` in a 3-column terminal). Editing itself
        // is unaffected; the popup is decoration.
        if width <= 2 || input_area.y < height {
            return;
        }
        let popup = Rect {
            x: popup_x,
            y: input_area.y - height,
            width,
            height,
        };
        // Everything under the popup is covered, not shown.
        self.frame_occlusions.push(popup);
        self.frame_geo_occlusions.push(popup);
        f.render_widget(ratatui::widgets::Clear, popup);
        let buffer = f.buffer_mut();
        // After Clear, the plane repaints EVERY one of its cells — the
        // terminal's default background may never show through (§3.2).
        for row in popup.y..(popup.y + popup.height) {
            for col in popup.x..(popup.x + popup.width) {
                if let Some(cell) = buffer.cell_mut((col, row)) {
                    cell.set_style(Style::default().fg(self.palette.fg_secondary).bg(face));
                }
            }
        }
        for (n, (text, selected, description)) in rows.iter().take(8).enumerate() {
            let y = popup.y + 1 + n as u16;
            let style = if *selected {
                Style::default()
                    .fg(self.palette.fg_primary)
                    .bg(if paper {
                        self.palette.bg_selected
                    } else {
                        face
                    })
                    .add_modifier(if paper {
                        ratatui::style::Modifier::empty()
                    } else {
                        ratatui::style::Modifier::REVERSED
                    })
            } else {
                Style::default().fg(self.palette.fg_primary).bg(face)
            };
            // The selected row fills bg_selected across the popup's
            // WHOLE inner width BEFORE any text — the gap between the
            // command and its description column is part of the fill,
            // never a hole (completion_fill_exact_extent).
            if *selected {
                for col in (popup.x + 1)..(popup.x + popup.width.saturating_sub(1)) {
                    if let Some(cell) = buffer.cell_mut((col, y)) {
                        cell.set_style(style);
                    }
                }
            }
            let start_x = popup.x + 1;
            let (end_x, _) = buffer.set_stringn(
                start_x,
                y,
                sanitize(text),
                popup.width.saturating_sub(2) as usize,
                style,
            );
            // The description column: fg_secondary, aligned one column
            // past the longest command, clipped to the popup's inner
            // width; the selected row keeps its own background.
            if let Some(description) = description {
                let desc_x = start_x + max_cmd as u16 + 2;
                if desc_x < popup.x + popup.width.saturating_sub(1) {
                    let desc_style =
                        Style::default()
                            .fg(self.palette.fg_secondary)
                            .bg(if *selected && paper {
                                self.palette.bg_selected
                            } else {
                                face
                            });
                    buffer.set_stringn(
                        desc_x,
                        y,
                        sanitize(description),
                        (popup.x + popup.width.saturating_sub(1)).saturating_sub(desc_x) as usize,
                        desc_style,
                    );
                }
            }
            // The selected row's fill runs to the row's LAST cell —
            // a partially-painted row reads as a highlight bug and
            // mismatches the hit region (Codex A6).
            if *selected && paper {
                for cx in end_x..(popup.x + popup.width) {
                    if let Some(cell) = buffer.cell_mut((cx, y)) {
                        cell.set_bg(self.palette.bg_selected);
                    }
                }
            }
        }
    }
}

/// Applies the REVERSED selection highlight over already-painted
/// rows: mouse selections render between their endpoints, keyboard
/// selections between anchor and cursor plus the cursor cell
/// itself. Only cells whose row/col fall inside the inclusive
/// endpoint range light up — exactly the cells the copy would
/// extract (plan §5.4.5).
pub(super) fn apply_selection_overlay(
    ui: &Ui,
    buffer: &mut ratatui::buffer::Buffer,
    inner: Rect,
    content_w: u16,
    start: usize,
    end: usize,
    pane: Pane,
) {
    // Detail-pane selections key on generation 0 (invalidation is
    // their guard); conversation selections key on the row-index
    // generation so equal-height replacements clear them.
    let live_generation = |generation: u64| {
        if pane == Pane::Conversation {
            generation == ui.transcript.row_index.generation
        } else {
            true
        }
    };
    let range = if ui.selecting.selection_pane == pane
        && let Some((anchor, head, generation)) = ui.selecting.selection
        && live_generation(generation)
    {
        let (lo, hi) = if anchor <= head {
            (anchor, head)
        } else {
            (head, anchor)
        };
        Some((lo, hi, None))
    } else if let Some(kbd) = ui.selecting.kbd_select
        && kbd.pane == pane
        && live_generation(kbd.generation)
    {
        kbd.anchor.map(|anchor| {
            let (lo, hi) = if anchor <= kbd.cursor {
                (anchor, kbd.cursor)
            } else {
                (kbd.cursor, anchor)
            };
            (lo, hi, Some(kbd.cursor))
        })
    } else {
        None
    };
    let Some((lo, hi, cursor)) = range.or_else(|| {
        // A cursor WITHOUT an anchor still blinks its cell.
        if let Some(kbd) = ui.selecting.kbd_select
            && kbd.pane == pane
            && live_generation(kbd.generation)
        {
            Some((kbd.cursor, kbd.cursor, Some(kbd.cursor)))
        } else {
            None
        }
    }) else {
        return;
    };
    let reverse = |buffer: &mut ratatui::buffer::Buffer, x: u16, y: u16| {
        if let Some(cell) = buffer.cell_mut((x, y)) {
            let style = cell
                .style()
                .add_modifier(ratatui::style::Modifier::REVERSED);
            cell.set_style(style);
        }
    };
    for global in lo.0.max(start)..=hi.0.min(end.saturating_sub(1)) {
        // Per-row content width: the copy extraction never crosses
        // the row's own cells, so the highlight must end there too
        // — release and debug must agree exactly, and no `u16::MAX`
        // arithmetic may ever overflow (plan §5.4.3).
        let row_info = match pane {
            Pane::Conversation => match ui
                .transcript
                .row_index
                .row_at(&ui.transcript.history, global)
            {
                Some(RowRef::Row(id, local)) => ui
                    .transcript
                    .row_index
                    .ids
                    .get(&id)
                    .and_then(|&ei| ui.transcript.history[ei].layout.as_ref())
                    .and_then(|layout| layout.rows.get(local))
                    .map(|row| {
                        (
                            row.decor_width,
                            row.spans.iter().map(|span| span.width).sum::<u16>(),
                        )
                    }),
                Some(RowRef::Separator(_)) => None,
                None => None,
            },
            Pane::WorkerDetails => ui.worker_pane.detail_cache.rows.get(global).map(|row| {
                (
                    row.decor_width,
                    row.spans.iter().map(|span| span.width).sum::<u16>(),
                )
            }),
            _ => None,
        };
        let Some((decor, row_cells)) = row_info else {
            continue;
        };
        let mut col_a = if global == lo.0 { lo.1 } else { 0 };
        // Non-final rows extend to the row's own content end —
        // the same cells the copy extraction covers.
        let mut col_b = if global == hi.0 {
            hi.1
        } else {
            row_cells.saturating_sub(1)
        };
        // Wide-grapheme boundary parity with the copy extraction:
        // copying takes a double-width grapheme WHOLE when either
        // of its cells is inside the range, so the highlight must
        // paint BOTH cells — otherwise the visible selection and
        // the copied text disagree (review round-2: 宽字右半格
        // 跨行的反显和复制共同字素边界).
        {
            let spans: &[crate::tui::transcript::RowSpan] = match pane {
                Pane::Conversation => match ui
                    .transcript
                    .row_index
                    .row_at(&ui.transcript.history, global)
                {
                    Some(RowRef::Row(id, local)) => ui
                        .transcript
                        .row_index
                        .ids
                        .get(&id)
                        .and_then(|&ei| ui.transcript.history[ei].layout.as_ref())
                        .and_then(|layout| layout.rows.get(local))
                        .map(|row| row.spans.as_slice())
                        .unwrap_or(&[]),
                    _ => &[],
                },
                Pane::WorkerDetails => ui
                    .worker_pane
                    .detail_cache
                    .rows
                    .get(global)
                    .map(|row| row.spans.as_slice())
                    .unwrap_or(&[]),
                _ => &[],
            };
            // Per-GRAPHEME cells: the copy extraction takes a
            // double-width grapheme whole when either of its cells
            // is inside the selection. Spans that copy atomically
            // (expanded tabs) behave as one unit, matching the
            // copy's SpanCopy::As handling.
            let mut x = 0u16;
            let mut units: Vec<(u16, u16)> = Vec::new();
            for span in spans {
                if matches!(span.copy, crate::tui::transcript::SpanCopy::As(_)) {
                    let w = span.width.max(1);
                    units.push((x, w));
                    x = x.saturating_add(w);
                    continue;
                }
                for grapheme in unicode_segmentation::UnicodeSegmentation::graphemes(
                    span.span.content.as_ref(),
                    true,
                ) {
                    let w = (unicode_width::UnicodeWidthStr::width(grapheme) as u16).max(1);
                    units.push((x, w));
                    x = x.saturating_add(w);
                }
            }
            for (start, width) in units {
                if width <= 1 {
                    continue;
                }
                let end = start.saturating_add(width);
                if start < col_a && end > col_a {
                    col_a = start;
                }
                if start <= col_b && end > col_b.saturating_add(1) {
                    col_b = end.saturating_sub(1);
                }
            }
        }
        if col_a > col_b && cursor.is_none() {
            continue;
        }
        let y = inner.y + (global - start) as u16;
        // saturating arithmetic: no pane width ever overflows here,
        // whatever the selection columns say.
        let x0 = inner.x.saturating_add(decor).saturating_add(col_a);
        let x1 = inner
            .x
            .saturating_add(decor)
            .saturating_add(col_b)
            .min(inner.x + content_w.saturating_sub(1));
        if x0 > x1 {
            continue;
        }
        for x in x0..=x1 {
            reverse(buffer, x, y);
        }
    }
    if let Some((row, col)) = cursor
        && row >= start
        && row < end
    {
        let decor = match pane {
            Pane::Conversation => match ui.transcript.row_index.row_at(&ui.transcript.history, row)
            {
                Some(RowRef::Row(id, local)) => ui
                    .transcript
                    .row_index
                    .ids
                    .get(&id)
                    .and_then(|&ei| ui.transcript.history[ei].layout.as_ref())
                    .and_then(|layout| layout.rows.get(local))
                    .map_or(0, |r| r.decor_width),
                _ => 0,
            },
            _ => 0,
        };
        let x = (inner.x + decor + col).min(inner.x + content_w.saturating_sub(1));
        let y = inner.y + (row - start) as u16;
        reverse(buffer, x, y);
    }
}

#[cfg(test)]
mod paper_spec_tests {
    //! §11.1 screen-cell assertions for the first-round D paper theme.
    //! Each test names its spec item; failures point at the design
    //! section, never at an invented tolerance.

    use crate::tui::state::{Focus, Ui};
    use crate::tui::theme::{ColorDepth, Palette, ThemeMode};
    use ratatui::{Terminal, backend::TestBackend};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    fn frame(ui: &mut Ui, width: u16, height: u16) -> TestBackend {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| ui.draw(frame)).unwrap();
        terminal.backend().clone()
    }

    fn row_text(buffer: &TestBackend, width: u16, y: u16) -> String {
        (0..width)
            .map(|x| buffer.buffer().cell((x, y)).unwrap().symbol().to_owned())
            .collect()
    }

    fn dense(buffer: &TestBackend, width: u16, y: u16) -> String {
        row_text(buffer, width, y)
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect()
    }

    fn buffer_cell(
        buffer: &TestBackend,
        x: u16,
        y: u16,
    ) -> (ratatui::style::Color, ratatui::style::Color) {
        let c = buffer.buffer().cell((x, y)).unwrap();
        (c.fg, c.bg)
    }

    fn paper_ui() -> Ui {
        let mut ui = Ui::new();
        ui.palette = Palette::resolve(ThemeMode::Light, ColorDepth::TrueColor);
        ui.focus = Focus::Input;
        ui
    }

    /// A manually-advanced fake clock: the tick trigger must be
    /// deterministic — never a wall-clock wait (§11.1-17/18).
    fn fake_clock(start: Instant) -> (Arc<Mutex<Instant>>, impl Fn(&mut Ui, Instant)) {
        let shared = Arc::new(Mutex::new(start));
        let clock = shared.clone();
        let install = move |ui: &mut Ui, _at: Instant| {
            let clock = clock.clone();
            ui.clock = crate::tui::state::Clock(Box::new(move || *clock.lock().unwrap()));
        };
        (shared, install)
    }

    fn find_row(buffer: &TestBackend, width: u16, height: u16, needle: &str) -> Option<u16> {
        (0..height).find(|y| dense(buffer, width, *y).contains(needle))
    }

    /// §11.1-4 the 96-column measure: centered without the sidebar at
    /// width 160 (margin 32), left-aligned WITH the sidebar, and never
    /// §11.1-5 the user band: bg_surface fills the measure's heart
    /// width BEYOND the text.
    #[test]
    fn user_band_fills_heart_width() {
        let mut ui = paper_ui();
        ui.push_user("用户消息");
        let buffer = frame(&mut ui, 80, 24);
        let y = find_row(&buffer, 80, 24, "用户消息").expect("user echo renders");
        // Cells after the text and before the scrollbar column carry
        // the surface color.
        let trailing = buffer.buffer().cell((60, y)).unwrap();
        assert_eq!(
            trailing.bg, ui.palette.bg_surface,
            "the band fills the heart width: {trailing:?}"
        );
        // The accent › decor marks the row start.
        assert!(
            dense(&buffer, 80, y).starts_with('›'),
            "user echo starts with ›"
        );
    }

    /// §11.1-6 parsed headings: `## 改动思路` gets a hairline exactly
    /// as wide as the widest visible heading row, in border color,
    /// absent from copy — while a bold body line and a quoted heading
    /// get NO rule.
    #[test]
    fn heading_hairline_follows_the_text_width() {
        let mut ui = paper_ui();
        ui.push_answer("## 改动思路\n\n正文**整行加粗**混排\n\n> ## 引用内标题\n");
        let buffer = frame(&mut ui, 80, 24);
        let head_y = find_row(&buffer, 80, 24, "改动思路").expect("heading renders");
        let rule_row = row_text(&buffer, 80, head_y + 1);
        let rule_cells: String = rule_row.chars().take(30).collect();
        assert!(
            rule_cells.trim_start().starts_with('─'),
            "the hairline follows the heading: {rule_cells:?}"
        );
        // The line is exactly as wide as the widest visible heading
        // row: 4 CJK glyphs = 8 cells, starting at the text column.
        let rule_width = rule_row.chars().filter(|c| *c == '─').count();
        assert_eq!(
            rule_width, 8,
            "rule width == widest heading row width (4 CJK = 8 cells)"
        );
        let start = rule_row.find('─').expect("rule present") as u16;
        let cell = buffer.buffer().cell((start, head_y + 1)).unwrap();
        assert_eq!(cell.fg, ui.palette.border, "rule in border_subtle");
        // A bold body line gets NO rule anywhere beneath it.
        let body_y = find_row(&buffer, 80, 24, "整行加粗").expect("body renders");
        assert!(
            !row_text(&buffer, 80, body_y + 1).contains('─'),
            "bold body text never earns a rule"
        );
        // The quoted heading gets no depth-0 segment and no rule.
        let quote_y = find_row(&buffer, 80, 24, "引用内标题").expect("quote renders");
        assert!(
            !row_text(&buffer, 80, quote_y + 1).contains('─'),
            "nested-in-quote headings never earn a rule"
        );
    }

    /// §11.1-7 the code well: bg_code rows, no `│` gutter, the
    /// language label at the well's LEFT end of its first row.
    #[test]
    fn code_well_indents_without_bar() {
        let mut ui = paper_ui();
        ui.push_answer("```rust\nfn main() {}\n```\n");
        let buffer = frame(&mut ui, 80, 24);
        let label_y = find_row(&buffer, 80, 24, "rust").expect("language label renders");
        let code_y = find_row(&buffer, 80, 24, "fnmain").expect("code body renders");
        // No │ gutter anywhere in the well rows.
        assert!(
            !row_text(&buffer, 80, code_y).contains('│'),
            "no gutter bar in the well"
        );
        // The well background covers the row.
        assert_eq!(
            buffer.buffer().cell((10, code_y)).unwrap().bg,
            ui.palette.bg_code,
            "code rows sit on the well background"
        );
        assert_eq!(
            buffer.buffer().cell((10, label_y)).unwrap().bg,
            ui.palette.bg_code,
            "the label row is inside the well too"
        );
        // The label sits at the well's left end (padding column 1).
        let label_row = row_text(&buffer, 80, label_y);
        let rust_x = label_row.find('r').expect("label present") as u16;
        let body_row = row_text(&buffer, 80, code_y);
        let fn_x = body_row.find('f').expect("body present") as u16;
        assert_eq!(
            rust_x, fn_x,
            "label and body share the well's left padding column"
        );
    }

    /// §11.1-8 tool row phases: finished rows carry `输出`/`秒`;
    /// running rows a STATIC `●` with `运行中` and NO duration digits;
    /// fold marks and the task suffix survive.
    #[test]
    fn tool_row_phases_composition() {
        use crate::tui::transcript::ToolPhase;
        let mut ui = paper_ui();
        // A running tool.
        let mut card = crate::tui::transcript::ToolCard {
            live: None,
            call_id: "c1".into(),
            name: "file_read".into(),
            args_preview: "src/main.rs".into(),
            args_truncated: false,
            task_id: None,
            phase: ToolPhase::Running,
        };
        ui.push_tool(card.clone());
        card.phase = ToolPhase::Finished {
            outcome: crate::event::ToolOutcome::Succeeded,
            elapsed_ms: 230,
            output_chars: 3100,
            output: Some(crate::event::ToolOutputPreview {
                text: "first line\nsecond".into(),
                truncated: false,
            }),
        };
        card.task_id = Some("task-9".into());
        ui.push_tool(card);
        let buffer = frame(&mut ui, 100, 30);
        let run_y = find_row(&buffer, 100, 30, "运行中").expect("running row renders");
        let run_row = dense(&buffer, 100, run_y);
        assert!(run_row.contains('●'), "static accent dot: {run_row}");
        assert!(run_row.contains("读取"), "category label: {run_row}");
        assert!(
            !run_row
                .chars()
                .any(|c| c.is_ascii_digit() && run_row.contains("秒")),
            "running shows no duration"
        );
        let fin_y = find_row(&buffer, 100, 30, "task-9").expect("finished row renders");
        let fin_row = dense(&buffer, 100, fin_y);
        assert!(
            fin_row.contains("输出"),
            "finished shows the output size: {fin_row}"
        );
        assert!(fin_row.contains("3.1k字"), "k-format: {fin_row}");
        assert!(fin_row.contains("秒"), "finished shows elapsed: {fin_row}");
        assert!(fin_row.contains("task-9"), "task suffix survives");
        assert!(
            fin_row.contains('▸') || fin_row.contains('▾'),
            "fold mark survives"
        );
    }

    /// §11.1-9 the status row: `就绪` is never success-green; the
    /// left-group order holds; at 60 columns the error survives while
    /// the key hints drop.
    #[test]
    fn status_row_order_and_drop_rules() {
        let mut ui = paper_ui();
        let buffer = frame(&mut ui, 100, 24);
        let status_y = 23u16;
        // Find 就 — its fg must NOT be the success role.
        for x in 0..100u16 {
            let cell = buffer.buffer().cell((x, status_y)).unwrap();
            if cell.symbol() == "就" {
                assert_ne!(cell.fg, ui.palette.success, "idle state is not green");
                break;
            }
        }
        let line = dense(&buffer, 100, status_y);
        let state_at = line.find("就绪").expect("state first");
        let mode_at = line.find("独立").expect("mode follows");
        assert!(state_at < mode_at, "left group order: state then mode");
        // Narrow: error survives, hints drop.
        let mut ui = paper_ui();
        ui.turn_error = Some("出错了".into());
        ui.input.composer.insert_str("draft");
        ui.status_line.current_model = "fake/fake-model (unspecified)".into();
        let buffer = frame(&mut ui, 60, 24);
        let line = dense(&buffer, 60, 23);
        assert!(
            line.contains("出错"),
            "the error survives at 60 cols: {line}"
        );
        assert!(
            !line.contains("发送"),
            "key hints drop first at 60 cols: {line}"
        );
    }

    /// §11.1-10 selection fills: a selected worker row is bg_selected
    /// with NO REVERSED on paper.
    #[test]
    fn worker_selection_fill_not_inverted() {
        let mut ui = paper_ui();
        ui.event(crate::worker::WorkerEvent::Queued {
            task_id: "task-a".into(),
            delegation_prompt: "do".into(),
            resumed_from: None,
        });
        let buffer = frame(&mut ui, 140, 30);
        let y = find_row(&buffer, 140, 30, "task-a").expect("worker row renders");
        let x = row_text(&buffer, 140, y).find('t').expect("text present") as u16;
        let cell = buffer.buffer().cell((x, y)).unwrap();
        assert_eq!(
            cell.bg, ui.palette.bg_selected,
            "selected worker row fills bg_selected"
        );
        assert!(
            !cell.modifier.contains(ratatui::style::Modifier::REVERSED),
            "no inversion on the paper canvas"
        );
    }

    /// §11.1-12 placeholder: new copy at x+4 in fg_secondary.
    /// (Covered by input_render_tests::empty_placeholder_and_atom_label_render.)

    /// §11.1-14 theme hot-switch: after `/theme` the cached rows
    /// re-color — the SAME entry's spans carry the new palette.
    #[test]
    fn theme_switch_recaches_colors() {
        let mut ui = paper_ui();
        ui.push_answer("## 标题\n");
        let _ = frame(&mut ui, 80, 24);
        // Switch to dark: the layout cache must invalidate.
        ui.palette = Palette::resolve(ThemeMode::Dark, ColorDepth::TrueColor);
        ui.transcript.theme_rev = ui.transcript.theme_rev.wrapping_add(1);
        let buffer = frame(&mut ui, 80, 24);
        // Dark never paints backgrounds: the paper canvas byte is gone.
        let mut canvas_cells = 0;
        for y in 0..24u16 {
            for x in 0..80u16 {
                let cell = buffer.buffer().cell((x, y)).unwrap();
                if cell.bg == ratatui::style::Color::Rgb(0xf6, 0xf1, 0xe6) {
                    canvas_cells += 1;
                }
            }
        }
        assert_eq!(canvas_cells, 0, "no paper canvas survives the dark switch");
    }

    /// §11.1-15 three-tier invariants: dark frames have Reset
    /// backgrounds everywhere; the 16-color frame uses ONLY ANSI
    /// Depth-tier color invariants (redesign §6.1 rewrite): the
    /// self-painted tiers (Light/Dark × TrueColor/Ansi256) paint an
    /// explicit bg AND fg on every content cell — continuation cells
    /// of wide glyphs are exempt (ratatui's diff layer skips them
    /// wholesale, spec 0.2); the 256 tiers never emit Rgb and never
    /// use the terminal's first 16 indexed colors for surfaces; the
    /// 16-color fallback uses named colors or Reset only.
    #[test]
    fn depth_tier_color_invariants() {
        for (mode, depth) in [
            (ThemeMode::Dark, ColorDepth::TrueColor),
            (ThemeMode::Adaptive, ColorDepth::Ansi16),
            (ThemeMode::Light, ColorDepth::Ansi256),
            (ThemeMode::Dark, ColorDepth::Ansi256),
        ] {
            let mut ui = Ui::new();
            ui.palette = Palette::resolve(mode, depth);
            ui.focus = Focus::Input;
            ui.push_answer("文本 text");
            ui.input.composer.insert_str("draft");
            let buffer = frame(&mut ui, 80, 24);
            let mut bad = Vec::new();
            for y in 0..24u16 {
                for x in 0..80u16 {
                    let cell = buffer.buffer().cell((x, y)).unwrap();
                    use ratatui::style::Color as C;
                    let prev_wide = x > 0 && {
                        let prev = buffer.buffer().cell((x - 1, y)).unwrap();
                        unicode_width::UnicodeWidthStr::width(prev.symbol()) == 2
                    };
                    if prev_wide {
                        // Continuation cells belong to the wide glyph:
                        // ratatui's terminal diff skips them, so their
                        // style is irrelevant on a real terminal.
                        continue;
                    }
                    match depth {
                        ColorDepth::TrueColor => {
                            // BOTH self-painted tiers (light AND dark)
                            // paint explicit fg+bg everywhere — Reset
                            // never leaks into the canvas.
                            if cell.bg == C::Reset {
                                bad.push((x, y, format!("self-painted bg reset: {:?}", cell.fg)));
                            }
                            if cell.fg == C::Reset {
                                bad.push((x, y, format!("self-painted fg reset: {:?}", cell.bg)));
                            }
                        }
                        ColorDepth::Ansi16 => {
                            for color in [cell.fg, cell.bg] {
                                if matches!(color, C::Rgb(..) | C::Indexed(_)) {
                                    bad.push((x, y, format!("ansi16 truecolor leak: {color:?}")));
                                }
                            }
                        }
                        ColorDepth::Ansi256 => {
                            for color in [cell.fg, cell.bg] {
                                if matches!(color, C::Rgb(..)) {
                                    bad.push((x, y, format!("256 rgb leak: {color:?}")));
                                }
                                // The self-painted 256 palettes stay
                                // out of the terminal's first 16
                                // indexed colors entirely.
                                if let C::Indexed(n) = color
                                    && n < 16
                                {
                                    bad.push((x, y, format!("256 low index leak: {color:?}")));
                                }
                            }
                            // The 256 self-painted tiers also never
                            // Reset the background.
                            if cell.bg == C::Reset {
                                bad.push((x, y, format!("256 self-painted bg reset at {x},{y}")));
                            }
                        }
                    }
                }
            }
            assert!(bad.is_empty(), "{mode:?}/{depth:?}: {bad:?}");
        }

        // 256-color positive coverage: the key FOREGROUND/background
        // roles actually resolve to indexed values ≥16 — the leak
        // checks above only police violations, these assert the
        // self-painted roles are real indexed paint, never Reset.
        use ratatui::style::Color as C;
        for (theme, name) in [(ThemeMode::Light, "light"), (ThemeMode::Dark, "dark")] {
            let palette = Palette::resolve(theme, ColorDepth::Ansi256);
            for (color, role) in [
                (palette.fg_primary, "fg_primary"),
                (palette.fg_secondary, "fg_secondary"),
                (palette.muted, "muted"),
                (palette.accent, "accent"),
                (palette.bg_canvas, "bg_canvas"),
                (palette.bg_surface, "bg_surface"),
            ] {
                match color {
                    C::Indexed(n) => assert!(
                        n >= 16,
                        "{name} {role}: indexed colors never enter the terminal's 16-color identity zone"
                    ),
                    other => panic!(
                        "{name} {role}: 256-color self-painting must resolve to Indexed, got {other:?}"
                    ),
                }
            }
        }
    }

    /// §11.1-16 the extreme-short numeric table (§2.2): H=8 drawer
    /// open → drawer 5, input 1, history 1; H=5 → drawer 3, input 1,
    /// history 0; H=4 → input 0 rows, no panic; H=1 status only.
    fn open_drawer_always(ui: &mut Ui) {
        use crate::worker::runtime::WorkerQuestion;
        ui.questions.enqueue(
            crate::tui::hitmap::QuestionKey {
                address: crate::worker::runtime::WorkerAddress {
                    task_id: "task-a".into(),
                    generation: uuid::Uuid::new_v4(),
                },
                request_id: "req-a".into(),
            },
            WorkerQuestion {
                request_id: "req-a".into(),
                method: "session/request_permission".into(),
                title: "write?".into(),
                details: serde_json::json!({
                    "options": [
                        {"optionId": "allow", "name": "允许一次", "kind": "allow_once"},
                        {"optionId": "always", "name": "总是允许", "kind": "allow_always"}
                    ]
                }),
                instance: 1,
            },
        );
        ui.questions.open = true;
        ui.focus = Focus::Questions;
    }

    fn warning() -> ratatui::style::Color {
        Palette::resolve(ThemeMode::Light, ColorDepth::TrueColor).warning
    }

    fn secondary() -> ratatui::style::Color {
        Palette::resolve(ThemeMode::Light, ColorDepth::TrueColor).fg_secondary
    }

    fn border() -> ratatui::style::Color {
        Palette::resolve(ThemeMode::Light, ColorDepth::TrueColor).border
    }

    fn open_drawer(ui: &mut Ui) {
        use crate::worker::runtime::{WorkerAnswer, WorkerQuestion};
        let _ = WorkerAnswer::Cancelled;
        ui.questions.enqueue(
            crate::tui::hitmap::QuestionKey {
                address: crate::worker::runtime::WorkerAddress {
                    task_id: "task-q".into(),
                    generation: uuid::Uuid::new_v4(),
                },
                request_id: "req-1".into(),
            },
            WorkerQuestion {
                request_id: "req-1".into(),
                method: "session/request_permission".into(),
                title: "allow?".into(),
                details: serde_json::json!({
                    "options": [
                        {"optionId": "allow", "name": "允许一次", "kind": "allow_once"},
                        {"optionId": "deny", "name": "拒绝一次", "kind": "reject_once"}
                    ]
                }),
                instance: 1,
            },
        );
        ui.questions.open = true;
    }

    #[test]
    fn extreme_short_allocation_table() {
        // H=8 drawer open: drawer 5, input 1, history 1, status last.
        let mut ui = paper_ui();
        open_drawer(&mut ui);
        ui.input.composer.insert_str("x");
        let buffer = frame(&mut ui, 80, 8);
        let dense_rows: Vec<String> = (0..8u16).map(|y| dense(&buffer, 80, y)).collect();
        // Status row is the last row.
        assert!(
            dense_rows[7].contains("就绪"),
            "status on the last row: {:?}",
            dense_rows[7]
        );
        // The drawer is 5 rows: the question title lands in rows 0..5;
        // history gets row 5; input content row 6.
        let drawer_rows: Vec<&String> = dense_rows[..5]
            .iter()
            .filter(|r| {
                r.contains("提问")
                    || r.contains("allow")
                    || r.contains("允许")
                    || r.contains("输入")
                    || r.contains("种类")
            })
            .collect();
        assert!(
            !drawer_rows.is_empty() || dense_rows[..5].iter().any(|r| !r.is_empty()),
            "the drawer owns the first 5 rows: {dense_rows:?}"
        );
        // Input content at row 6: the typed x is there.
        assert!(
            dense_rows[6].contains('x') || dense_rows[6].contains('›'),
            "input row at 6: {:?}",
            dense_rows[6]
        );
        // H=5 drawer open: drawer 3, input 1, history 0 — the input
        // row sits directly above the status row.
        let mut ui = paper_ui();
        open_drawer(&mut ui);
        ui.input.composer.insert_str("x");
        let buffer = frame(&mut ui, 80, 5);
        let dense_rows: Vec<String> = (0..5u16).map(|y| dense(&buffer, 80, y)).collect();
        assert!(dense_rows[4].contains("就绪"), "status last at H=5");
        assert!(
            dense_rows[3].contains('x') || dense_rows[3].contains('›'),
            "input row directly above status at H=5: {dense_rows:?}"
        );
        // H=4 drawer open: input 0 rows — no panic, status last.
        let mut ui = paper_ui();
        open_drawer(&mut ui);
        ui.input.composer.insert_str("x");
        let buffer = frame(&mut ui, 80, 4);
        let dense_rows: Vec<String> = (0..4u16).map(|y| dense(&buffer, 80, y)).collect();
        assert!(
            dense_rows[3].contains("就绪"),
            "status on the last row at H=4"
        );
        // H=1: only the status row, no panic.
        let mut ui = paper_ui();
        open_drawer(&mut ui);
        let buffer = frame(&mut ui, 80, 1);
        assert!(
            dense(&buffer, 80, 0).contains("就绪"),
            "H=1 paints the status row only"
        );
    }

    /// B3: at crush widths the pending slot keeps its warning color
    /// and the error its danger color — recognizability is chromatic,
    /// not just textual.
    #[test]
    fn narrow_status_slots_keep_semantic_colors() {
        let palette = Palette::resolve(ThemeMode::Light, ColorDepth::TrueColor);
        for width in [30u16, 34, 40] {
            let mut ui = paper_ui();
            ui.client_mode = true;
            ui.mouse = false;
            ui.turn_error = Some("连接失败，正在重试".into());
            ui.busy = true;
            open_drawer(&mut ui);
            let buffer = frame(&mut ui, width, 12);
            let y = 11u16;
            let row = row_text(&buffer, width, y);
            // pending: the `?` glyph carries warning
            let qpos = row.find('?').expect("pending marker survives");
            let qx = row[..qpos].chars().count() as u16;
            assert_eq!(
                buffer.buffer().cell((qx, y)).unwrap().fg,
                palette.warning,
                "pending slot keeps warning at W={width}"
            );
            // the count digit right after it also warning-colored
            let digit = buffer.buffer().cell((qx + 2, y)).unwrap();
            assert_eq!(digit.fg, palette.warning, "pending count is warning");
            // error: its first CJK glyph carries danger
            let epos = row.find('连').expect("error head survives");
            let ex = row[..epos].chars().count() as u16;
            assert_eq!(
                buffer.buffer().cell((ex, y)).unwrap().fg,
                palette.danger,
                "error slot keeps danger at W={width}"
            );
        }
    }

    /// B3: the selected completion row's fill reaches the last content
    /// cell but never bleeds into the row padding outside the popup.
    #[test]
    fn completion_fill_exact_extent() {
        let mut ui = paper_ui();
        ui.input.composer.insert_str("/th");
        ui.refresh_completion();
        let buffer = frame(&mut ui, 80, 20);
        let palette = Palette::resolve(ThemeMode::Light, ColorDepth::TrueColor);
        for y in 0..19u16 {
            let row = row_text(&buffer, 80, y);
            if row.contains("/theme") {
                // walk the row: find the popup surface span (bg_input or bg_selected)
                let cells: Vec<_> = (0..80u16)
                    .map(|x| (x, buffer.buffer().cell((x, y)).unwrap().clone()))
                    .collect();
                let sel_cells: Vec<u16> = cells
                    .iter()
                    .filter(|(_, c)| c.bg == palette.bg_selected)
                    .map(|(x, _)| *x)
                    .collect();
                assert!(!sel_cells.is_empty(), "selected row has fill");
                // Contiguous fill — no hole inside. Wide-character
                // CONTINUATION cells are exempt: the TestBackend
                // materializes them as Reset blanks while the glyph's
                // first cell carries the fill (ratatui's terminal diff
                // skips continuations wholesale — they are not holes).
                let is_continuation = |x: u16| {
                    x > 0 && {
                        let prev = buffer.buffer().cell((x - 1, y)).unwrap();
                        unicode_width::UnicodeWidthStr::width(prev.symbol()) == 2
                    }
                };
                let (first, last) = (sel_cells[0], *sel_cells.last().unwrap());
                for x in first..=last {
                    if is_continuation(x) {
                        continue;
                    }
                    assert!(sel_cells.contains(&x), "hole in selected fill at {x}");
                }
                // the popup's other rows share the same right edge: the
                // selected row's fill reaches it — compare with a
                // non-selected row's surface extent
                let other_y = if y > 0 { y - 1 } else { y + 1 };
                let other_extent: Vec<u16> = (0..80u16)
                    .filter(|x| {
                        let c = buffer.buffer().cell((*x, other_y)).unwrap();
                        c.bg == palette.bg_input || c.bg == palette.bg_selected
                    })
                    .collect();
                if !other_extent.is_empty() {
                    let other_last = *other_extent.last().unwrap();
                    assert_eq!(
                        last, other_last,
                        "selected fill reaches the popup edge: {last} vs {other_last}"
                    );
                }
                // outside the popup: canvas-colored, never selected
                if last + 1 < 80 {
                    let outside = buffer.buffer().cell((last + 1, y)).unwrap();
                    assert_ne!(outside.bg, palette.bg_selected, "no bleed past the edge");
                }
                return;
            }
        }
        panic!("no /theme row found");
    }

    /// B3: after a mouse selection is released, the highlight is the
    /// ONLY deviation — once cleared, fg AND bg return to exactly the
    /// surface style they had before (canvas / user band / code well).
    #[test]
    fn cleared_selection_restores_exact_face_styles() {
        let mut ui = paper_ui();
        ui.push_user("带面的用户消息");
        ui.push_answer("```rust\nfn main() {}\n```\n");
        let palette = ui.palette;
        // Paint first so the hitmap exists for the mouse press.
        let before = frame(&mut ui, 80, 20);
        // snapshot some cells: canvas row 0 col 0 area, user band, code well
        let probe = |buffer: &ratatui::backend::TestBackend, x: u16, y: u16| {
            let c = buffer.buffer().cell((x, y)).unwrap();
            (c.fg, c.bg)
        };
        let mut band_xy = None;
        let mut well_xy = None;
        for y in 0..19u16 {
            for x in 0..79u16 {
                let c = buffer_cell(&before, x, y);
                if c.1 == palette.bg_surface
                    && band_xy.is_none()
                    && !buffer_cell(&before, x, y).0.eq(&palette.bg_surface)
                {
                    band_xy = Some((x, y));
                }
                if c.1 == palette.bg_code && well_xy.is_none() {
                    well_xy = Some((x, y));
                }
            }
        }
        let canvas_xy = (0u16, 19u16);
        let before_canvas = probe(&before, canvas_xy.0, canvas_xy.1);
        // Select across the band through the same state the mouse
        // release leaves behind (the drag choreography itself is
        // covered end-to-end by the PTY wide-grapheme test).
        ui.selecting.selection = Some((
            (0usize, 0u16),
            (0usize, 4u16),
            ui.transcript.row_index.generation,
        ));
        let during = frame(&mut ui, 80, 20);
        // The selection highlight is a REVERSED modifier in ANY depth
        // tier — fg/bg tuples stay face-exact during it; the test
        // asserts presence here and absence after clearing.
        let mut any_reversed = false;
        for y in 0..19u16 {
            for x in 0..79u16 {
                if during
                    .buffer()
                    .cell((x, y))
                    .unwrap()
                    .modifier
                    .contains(ratatui::style::Modifier::REVERSED)
                {
                    any_reversed = true;
                    break;
                }
            }
            if any_reversed {
                break;
            }
        }
        assert!(any_reversed, "the selection visibly highlights");
        // clear via Esc
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        ui.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        let after = frame(&mut ui, 80, 20);
        for y in 0..19u16 {
            for x in 0..79u16 {
                assert!(
                    !after
                        .buffer()
                        .cell((x, y))
                        .unwrap()
                        .modifier
                        .contains(ratatui::style::Modifier::REVERSED),
                    "reversed residue at {x},{y} after clearing"
                );
            }
        }
        assert_eq!(
            probe(&after, canvas_xy.0, canvas_xy.1),
            before_canvas,
            "canvas fg+bg fully restored"
        );
        if let Some((x, y)) = band_xy {
            assert_eq!(
                probe(&after, x, y),
                probe(&before, x, y),
                "user band fg+bg fully restored"
            );
        }
        if let Some((x, y)) = well_xy {
            assert_eq!(
                probe(&after, x, y),
                probe(&before, x, y),
                "code well fg+bg fully restored"
            );
        }
    }

    /// B3: a copied tool head row carries its fields space-separated,
    /// no fold glyph, no icon, no decoration — byte-exact.
    #[test]
    fn tool_head_copy_is_clean_text() {
        use crate::event::ToolOutcome;
        use crate::tui::transcript::{Entry, EntryId, EntryKind, RowCopy, ToolPhase, layout_entry};
        let card = crate::tui::transcript::ToolCard {
            live: None,
            call_id: "c1".into(),
            name: "file_read".into(),
            args_preview: "src/main.rs".into(),
            args_truncated: false,
            task_id: None,
            phase: ToolPhase::Finished {
                output: Some(crate::event::ToolOutputPreview {
                    text: "fn main() {}".into(),
                    truncated: false,
                }),
                outcome: ToolOutcome::Succeeded,
                output_chars: 1024,
                elapsed_ms: 230,
            },
        };
        let mut entry = Entry::new(EntryId(1), EntryKind::Tool(card), String::new());
        entry.text = String::new();
        let palette = Palette::resolve(ThemeMode::Light, ColorDepth::TrueColor);
        let rows = layout_entry(&entry, 80, &palette);
        let head = &rows[0];
        // Copy through the REAL extraction path every selection uses —
        // `select_rows` is what mouse and keyboard copies both funnel
        // into; hand-joining spans here would test a parallel fantasy.
        let copied =
            crate::tui::transcript::select_rows(std::slice::from_ref(head), (0, 0), (0, u16::MAX));
        let copied = copied.trim();
        assert!(copied.contains("读取"), "category present: {copied:?}");
        assert!(copied.contains("src/main.rs"), "args present: {copied:?}");
        assert!(copied.contains("1.0k"), "output count present: {copied:?}");
        assert!(
            !copied.contains('▸') && !copied.contains('▾'),
            "no fold glyph: {copied:?}"
        );
        assert!(
            !copied.contains('✓') && !copied.contains('●'),
            "no icon: {copied:?}"
        );
        // fields are separated by real spaces, never fused
        assert!(
            copied.contains("读取 src/main.rs") || copied.contains("读取  src/main.rs"),
            "fields separated: {copied:?}"
        );
        let _ = RowCopy::Spans;
    }

    /// B1: heading inline markup is what pulldown resolved — trailing
    /// closing # never renders, reference-style links resolve, inline
    /// code keeps its own color, the hairline copies nothing.
    #[test]
    fn heading_uses_resolved_inline_semantics() {
        let mut ui = paper_ui();
        ui.push_answer("# 标题 with `code` and [ref] ##\n\n[ref]: https://example.com\n");
        let buffer = frame(&mut ui, 80, 30);
        let all: String = (0..30u16)
            .map(|y| dense(&buffer, 80, y))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !all.contains("标题with`code`and[ref]##"),
            "raw fragment never shows"
        );
        // the closing ## must be GONE — pulldown strips it
        // Wide chars interleave continuation spaces in row_text —
        // compare on the dense projection.
        let heading_row = (0..6u16)
            .map(|y| dense(&buffer, 80, y))
            .find(|row| row.contains("标题"))
            .expect("heading row");
        assert!(
            !heading_row.contains('#'),
            "closing # is syntax, not text: {heading_row:?}"
        );
        assert!(
            heading_row.contains("ref") && !heading_row.contains('['),
            "reference link resolved to its text: {heading_row:?}"
        );
        // inline code keeps palette.code fg even inside the bold heading
        for y in 0..6u16 {
            let row = row_text(&buffer, 80, y);
            if let Some(pos) = row.find("code") {
                let x = row[..pos].chars().count() as u16;
                let cell = buffer.buffer().cell((x, y)).unwrap();
                assert_eq!(
                    cell.fg,
                    Palette::resolve(ThemeMode::Light, ColorDepth::TrueColor).code,
                    "inline code keeps its own color inside a heading: {:?}",
                    cell.fg
                );
                // and the hairline row below copies nothing
                let hairline_row = dense(&buffer, 80, y + 1);
                assert!(hairline_row.chars().all(|c| c == '─'));
                return;
            }
        }
        panic!("no code span in the heading");
    }

    /// B1: a heading nested in a blockquote renders bold text but NO
    /// hairline and no standalone re-parse artifacts.
    #[test]
    fn quote_nested_heading_has_no_hairline() {
        let mut ui = paper_ui();
        ui.push_answer("> ## 引用内标题\n> 正文\n");
        let buffer = frame(&mut ui, 80, 30);
        let all: String = (0..30u16)
            .map(|y| dense(&buffer, 80, y))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all.contains("引用内标题"), "nested heading text present");
        assert!(!all.contains('─'), "no hairline inside a quote: {all:?}");
    }

    /// B1: fence highlighting is continuous across lines — a block
    /// comment spanning multiple lines colors every line inside it
    /// and stops coloring after the closer.
    #[test]
    fn fence_block_comment_lexical_state_is_continuous() {
        use crate::tui::markdown::highlight_lines;
        let palette = Palette::resolve(ThemeMode::Light, ColorDepth::TrueColor);
        let code = "int a;\n/* start\nmiddle\nend */\nint b;";
        let Some(lines) = highlight_lines("c", code, &palette) else {
            panic!("c syntax exists");
        };
        assert_eq!(lines.len(), 5, "five logical lines");
        // the comment middle line must wear the comment color
        // (paper maps comment scopes to a distinct muted-green role)
        let comment_color = lines[2]
            .iter()
            .find(|(span, _)| !span.content.trim().is_empty())
            .map(|(span, _)| span.style.fg);
        let code_color = lines[0]
            .iter()
            .find(|(span, _)| span.content.contains("int"))
            .map(|(span, _)| span.style.fg);
        assert_ne!(
            comment_color, code_color,
            "comment middle line is comment-colored, not code-colored: {comment_color:?} vs {code_color:?}"
        );
        // after the closer, `int b;` is code-colored again
        let after = lines[4]
            .iter()
            .find(|(span, _)| span.content.contains("int"))
            .map(|(span, _)| span.style.fg);
        assert_eq!(
            after, code_color,
            "lexical state exits the comment: {after:?} vs {code_color:?}"
        );
        // a line WITHOUT any comment is not comment-colored (sanity)
        let plain = lines[0]
            .iter()
            .map(|(span, _)| span.style.fg)
            .collect::<Vec<_>>();
        let middle = lines[2]
            .iter()
            .map(|(span, _)| span.style.fg)
            .collect::<Vec<_>>();
        assert_ne!(plain, middle, "line 3 differs from line 1 colors");
    }

    /// A1: overlays never exceed the screen — H=1/2 must not panic
    /// (Codex tiny.raw repro) and input must survive a tall→tiny→tall
    /// resize round trip.
    #[test]
    fn overlay_never_exceeds_tiny_screens() {
        for height in [1u16, 2, 3] {
            for overlay in [
                crate::tui::overlay::Overlay::Help { scroll: 0 },
                crate::tui::overlay::Overlay::Context {
                    view: "上下文".into(),
                    status: String::new(),
                    raw: "{}".into(),
                    show_raw: false,
                    scroll: 0,
                },
            ] {
                let mut ui = paper_ui();
                ui.overlay = Some(overlay);
                // must not panic — this is the whole assertion
                let _ = frame(&mut ui, 60, height);
            }
        }
        // resize round trip: tall → H=1 → tall keeps accepting input
        let mut ui = paper_ui();
        ui.overlay = Some(crate::tui::overlay::Overlay::Help { scroll: 0 });
        let _ = frame(&mut ui, 80, 30);
        let _ = frame(&mut ui, 80, 1);
        let _ = frame(&mut ui, 80, 2);
        ui.overlay = None;
        let buffer = frame(&mut ui, 80, 30);
        assert!(dense(&buffer, 80, 29).contains("就绪"), "recovered");
    }

    /// A3: the drawer keeps its title, the SELECTED option and the key
    /// hints visible at extreme heights (H=8/5/4).
    #[test]
    fn drawer_extreme_heights_keep_operable_essentials() {
        for height in [8u16, 5, 4] {
            let mut ui = paper_ui();
            open_drawer(&mut ui);
            if let Some(draft) = ui.questions.drafts.values_mut().next() {
                draft.selected = Some(0);
            }
            let buffer = frame(&mut ui, 60, height);
            let rows: Vec<String> = (0..height).map(|y| dense(&buffer, 60, y)).collect();
            let all = rows.join("\n");
            assert!(
                all.contains('?'),
                "title marker visible at H={height}: {rows:?}"
            );
            assert!(
                all.contains("允许一次") || all.contains("允许"),
                "selected option visible at H={height}: {rows:?}"
            );
            assert!(
                all.contains("Enter"),
                "key hints visible at H={height}: {rows:?}"
            );
        }
    }

    /// B4: wide screens — the sidebar never widens past its cap and
    /// the main pane keeps its geometry; nothing overlaps or blanks.
    #[test]
    fn wide_screens_keep_sidebar_capped_and_main_intact() {
        for width in [140u16, 160, 200] {
            let mut ui = paper_ui();
            open_drawer(&mut ui);
            ui.todos.push(crate::context::working_state::Todo {
                id: "t1".into(),
                body: "待办事项".into(),
                status: crate::context::working_state::TodoStatus::Open,
                before_delivery: false,
            });
            ui.push_answer("答案正文");
            let buffer = frame(&mut ui, width, 24);
            // Sidebar geometry: capped at 48 cells.
            let sbw = Ui::sidebar_width(width);
            assert!(sbw <= 48, "sidebar capped at W={width}: {sbw}");
            let rows: Vec<String> = (0..24).map(|y| dense(&buffer, width, y)).collect();
            let all = rows.join("\n");
            assert!(
                all.contains("待办事项") || all.contains("Todos") || all.contains("待办"),
                "sidebar content present at W={width}"
            );
            // The conversation content is intact on the left.
            assert!(all.contains("答案正文"), "main content intact at W={width}");
        }
    }

    /// B4: a snapshot-restored worker (no real start proof) shows NO
    /// elapsed in the sidebar list — no fabricated seconds.
    #[test]
    fn snapshot_worker_without_start_shows_no_elapsed_in_list() {
        let mut ui = paper_ui();
        ui.worker_pane.workers.push(crate::tui::state::WorkerView {
            track: crate::worker::activity::WorkerTrack {
                task_id: "q-snap".into(),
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
            started: None, // snapshot-restored: no real start proof
            finished_at: None,
            active: true,
            revision: 0,
        });
        let buffer = frame(&mut ui, 140, 24);
        let rows: Vec<String> = (0..24).map(|y| dense(&buffer, 140, y)).collect();
        let all = rows.join("\n");
        // No elapsed digits next to the worker id: a snapshot row has
        // nothing real to count.
        let worker_row = rows
            .iter()
            .find(|r| r.contains("q-snap"))
            .expect("worker row visible");
        assert!(
            !worker_row.contains("秒") && !worker_row.contains('分'),
            "no fabricated elapsed on a snapshot row: {worker_row}"
        );
        // The detail header for the same worker shows the em dash.
        let detail = crate::tui::sidebar::detail_rows(
            ui.worker_pane.workers.first().unwrap(),
            crate::tui::state::WorkerTab::Delegation,
            40,
            &ui.palette,
            &ui.worker_pane.detail_folds,
            std::time::Instant::now(),
        )
        .rows;
        let text: String = detail
            .iter()
            .flat_map(|r| r.spans.iter())
            .map(|s| s.span.content.as_ref())
            .collect();
        // The redesign headline is `{id}  {state}  {elapsed}` — no
        // 耗时 label; an unstarted worker shows the bare em dash.
        assert!(text.contains("working  —"), "em dash for unstarted: {text}");
    }

    /// A3/A6: the scope hint's marker alone is warning-colored; the
    /// sentence itself is ordinary surface text.
    #[test]
    fn drawer_scope_hint_marker_is_warning_but_text_is_surface_text() {
        let mut ui = paper_ui();
        open_drawer_always(&mut ui);
        let buffer = frame(&mut ui, 120, 20);
        let mut found = false;
        for y in 1..19u16 {
            let row = row_text(&buffer, 120, y);
            if let Some(mx) = row.find('⚠') {
                found = true;
                let cell = buffer.buffer().cell((mx as u16, y)).unwrap();
                assert_eq!(cell.fg, warning(), "marker wears warning: {:?}", cell.fg);
                let text_cell = buffer.buffer().cell((mx as u16 + 2, y)).unwrap();
                assert_eq!(
                    text_cell.fg,
                    secondary(),
                    "scope sentence is surface text, not warning"
                );
                break;
            }
        }
        assert!(found, "scope hint painted");
    }

    /// A4: at 30–40 columns busy + client + pending + error stay
    /// recognizable, and the row still meets §7.
    #[test]
    fn narrow_status_keeps_state_and_error_recognizable() {
        for width in [30u16, 34, 40] {
            let mut ui = paper_ui();
            ui.busy = true;
            // The full worst case: busy + client + mouse off + a
            // pending question + an error — both core semantics must
            // survive (Codex A4).
            ui.client_mode = true;
            ui.mouse = false;
            ui.turn_error = Some("连接失败，正在重试".into());
            ui.status_line.shown_secs.set(5);
            open_drawer(&mut ui);
            let buffer = frame(&mut ui, width, 12);
            let status = dense(&buffer, width, 11);
            // Both semantics stay RECOGNIZABLE even when truncated:
            // the state slot keeps 运行中 (or its head 运行) and the
            // error slot keeps enough of its text to read as the error
            // (spec: left group never drops, narrow truncates only).
            assert!(
                status.contains("运行"),
                "busy state survives at W={width}: {status:?}"
            );
            assert!(
                status.contains("连接"),
                "error survives at W={width}: {status:?}"
            );
        }
    }

    /// A6: meter parts wear distinct colors; >100% shows the real
    /// number while the bar stays inside its eight cells.
    #[test]
    fn meter_colors_split_and_never_overflow() {
        let mut ui = paper_ui();
        ui.status_line.context_status_line = "x".into();
        ui.status_line.context_occupancy = Some(1.05);
        ui.status_line.context_zone = Some("warning".into());
        let buffer = frame(&mut ui, 160, 20);
        let row_y = 19u16;
        let blocks: Vec<_> = (0..160u16)
            .map(|x| (x, buffer.buffer().cell((x, row_y)).unwrap().clone()))
            .filter(|(_, c)| c.symbol() == "\u{25b0}")
            .collect();
        assert_eq!(blocks.len(), 8, "bar full but not overflowing: {blocks:?}");
        assert!(blocks.iter().all(|(_, c)| c.fg == warning()));
        let row = row_text(&buffer, 160, row_y);
        assert!(row.contains("105%"), "real number shows: {row:?}");
        // find() is a BYTE index — cells index by CHAR count.
        let digit_x = row[..row.find('1').expect("digit present")].chars().count() as u16;
        assert_eq!(
            buffer.buffer().cell((digit_x, row_y)).unwrap().fg,
            secondary()
        );
        let mut ui = paper_ui();
        ui.status_line.context_status_line = "x".into();
        ui.status_line.context_occupancy = Some(0.5);
        ui.status_line.context_zone = Some("normal".into());
        let buffer = frame(&mut ui, 160, 20);
        let empty_fg = (0..160u16)
            .map(|x| buffer.buffer().cell((x, row_y)).unwrap().clone())
            .find(|c| c.symbol() == "\u{25b1}")
            .map(|c| c.fg);
        assert_eq!(empty_fg, Some(border()), "empty blocks wear border_subtle");
    }

    /// A2: user echo wraps inside decor width — no glyph lost at the
    /// content edge (30-column repro input).
    #[test]
    fn user_echo_wraps_without_losing_glyphs() {
        let mut ui = paper_ui();
        ui.push_user("abcdefghijklmnopqrstuv界12345XYZ");
        let buffer = frame(&mut ui, 30, 14);
        let rows: Vec<String> = (0..8).map(|y| dense(&buffer, 30, y)).collect();
        let all: String = rows.concat().replace(' ', "");
        for needle in ["abcdef", "界", "45", "XYZ"] {
            assert!(all.contains(needle), "lost {needle} at 30 cols: {rows:?}");
        }
    }

    /// A2: composer cursor never lands on a continuation cell — a row
    /// filled EXACTLY to the width pushes the cursor to the next row.
    #[test]
    fn composer_cursor_never_on_continuation_cell() {
        use crate::tui::composer::Composer;
        let mut composer = Composer::default();
        composer.insert_str("界界界界");
        let layout = composer.layout(8);
        assert!(
            layout.cursor_x < 8,
            "cursor inside the text area: x={} y={}",
            layout.cursor_x,
            layout.cursor_y
        );
        assert_eq!((layout.cursor_y, layout.cursor_x), (1, 0));
        let mut composer = Composer::default();
        composer.insert_str("abcdefgh");
        let layout = composer.layout(8);
        assert_eq!((layout.cursor_y, layout.cursor_x), (1, 0));
    }

    /// §11.1-17 the timer display (fake clock): busy with
    /// activity_started = now−68s shows 1分8秒; advancing the clock
    /// 1.2s and repainting shows 1分9秒; a frozen clock never changes
    /// the digits.
    #[test]
    fn timer_display_follows_whole_seconds() {
        let base = Instant::now();
        let (shared, install) = fake_clock(base);
        let mut ui = paper_ui();
        install(&mut ui, base);
        ui.busy = true;
        ui.activity_started = base - Duration::from_secs(68);
        let buffer = frame(&mut ui, 100, 24);
        let line = dense(&buffer, 100, 23);
        assert!(line.contains("1分8秒"), "elapsed renders: {line}");
        // Advance the fake clock 1.2s: the NEXT frame shows 1分9秒.
        *shared.lock().unwrap() += Duration::from_millis(1200);
        let buffer = frame(&mut ui, 100, 24);
        let line = dense(&buffer, 100, 23);
        assert!(
            line.contains("1分9秒"),
            "the tick advanced deterministically: {line}"
        );
        // Frozen clock: two more frames — same digits, no drift.
        let buffer = frame(&mut ui, 100, 24);
        let first = dense(&buffer, 100, 23);
        let buffer = frame(&mut ui, 100, 24);
        let second = dense(&buffer, 100, 23);
        assert_eq!(first, second, "a frozen clock never moves the digits");
    }

    /// §11.1-18 input-driven frames refresh the seconds too: a key
    /// event's repaint picks up the current injected time — no
    /// timer-specific frame is required.
    #[test]
    fn input_frames_refresh_the_timer() {
        let base = Instant::now();
        let (shared, install) = fake_clock(base);
        let mut ui = paper_ui();
        install(&mut ui, base);
        ui.busy = true;
        ui.activity_started = base - Duration::from_secs(5);
        let buffer = frame(&mut ui, 100, 24);
        assert!(dense(&buffer, 100, 23).contains("运行中5秒"));
        // The user types 3 seconds later: the SAME input-driven frame
        // carries both the new draft char and the new second count.
        *shared.lock().unwrap() += Duration::from_secs(3);
        ui.input.composer.insert_str("a");
        let buffer = frame(&mut ui, 100, 24);
        let line = dense(&buffer, 100, 23);
        assert!(
            line.contains("运行中8秒"),
            "input frames carry the current time: {line}"
        );
    }

    /// §11.1-11 the drawer surface: bg_surface fills its rows; the `?`
    /// is warning-colored as a MARKER while the title text is
    /// fg_primary — semantic colors never typeset on a raised surface.
    #[test]
    fn drawer_surface_and_marker_colors() {
        let mut ui = paper_ui();
        open_drawer(&mut ui);
        let buffer = frame(&mut ui, 100, 30);
        // The title reads `? {label}  {task}  {n/m}` — the method
        // label is the title text (redesign §2.6).
        let title_y = find_row(&buffer, 100, 30, "权限请求").expect("drawer title renders");
        // The surface fill reaches across the row.
        let cell = buffer.buffer().cell((60, title_y)).unwrap();
        assert_eq!(
            cell.bg, ui.palette.bg_surface,
            "the drawer rows sit on bg_surface"
        );
        // `?` is the warning MARKER; the title text itself is fg_primary.
        let title_row = row_text(&buffer, 100, title_y);
        let q_x = title_row.find('?').expect("marker present") as u16;
        assert_eq!(
            buffer.buffer().cell((q_x, title_y)).unwrap().fg,
            ui.palette.warning,
            "? is the warning marker"
        );
        let text_x = title_row.find('权').expect("title text present") as u16;
        assert_eq!(
            buffer.buffer().cell((text_x, title_y)).unwrap().fg,
            ui.palette.fg_primary,
            "the title text is fg_primary, never warning"
        );
    }

    /// §6.3 the drawer's selected option row fills bg_selected —
    /// inversion is never the paper mechanism.
    #[test]
    fn drawer_selected_option_fills() {
        let mut ui = paper_ui();
        open_drawer(&mut ui);
        // Arm a selection on the first option.
        if let Some(draft) = ui.questions.drafts.values_mut().next() {
            draft.selected = Some(0);
        }
        let buffer = frame(&mut ui, 100, 30);
        let y = find_row(&buffer, 100, 30, "允许一次").expect("option row renders");
        let x = row_text(&buffer, 100, y).find('允').expect("label present") as u16;
        let cell = buffer.buffer().cell((x, y)).unwrap();
        assert_eq!(
            cell.bg, ui.palette.bg_selected,
            "the current option row fills bg_selected"
        );
        assert!(
            !cell.modifier.contains(ratatui::style::Modifier::REVERSED),
            "no inversion in the drawer on paper"
        );
    }

    /// §11.1-15b raised surfaces repaint after Clear: open the help
    /// overlay twice — the SECOND frame's overlay region still carries
    /// explicit non-Reset backgrounds on every covered cell.
    #[test]
    fn overlay_repaints_after_clear_every_time() {
        use crate::tui::overlay::Overlay;
        let mut ui = paper_ui();
        ui.push_answer("body text");
        ui.overlay = Some(Overlay::Help { scroll: 0 });
        let first = frame(&mut ui, 100, 30);
        ui.overlay = None;
        let _ = frame(&mut ui, 100, 30);
        ui.overlay = Some(Overlay::Help { scroll: 0 });
        let buffer = frame(&mut ui, 100, 30);
        // The overlay is centered: its rows are explicitly painted on
        // both occasions. Compare the center cells.
        let check = |buffer: &TestBackend| -> usize {
            let mut reset = 0;
            for y in 10..16u16 {
                for x in 20..70u16 {
                    let cell = buffer.buffer().cell((x, y)).unwrap();
                    if cell.bg == ratatui::style::Color::Reset {
                        let prev_wide = x > 0 && {
                            let prev = buffer.buffer().cell((x - 1, y)).unwrap();
                            unicode_width::UnicodeWidthStr::width(prev.symbol()) == 2
                        };
                        if !prev_wide {
                            reset += 1;
                        }
                    }
                }
            }
            reset
        };
        assert_eq!(check(&first), 0, "first overlay frame fully painted");
        assert_eq!(check(&buffer), 0, "re-opened overlay frame fully painted");
    }

    /// §11.1-10b completion current item: bg_selected fill with
    /// fg_primary text on the raised white plane.
    #[test]
    fn completion_selection_fill() {
        let mut ui = paper_ui();
        ui.focus = Focus::Input;
        ui.input.composer.insert_str("/th");
        assert!(
            ui.refresh_completion() || ui.input.completion.is_some(),
            "completion opens"
        );
        let buffer = frame(&mut ui, 100, 30);
        // Find a completion row: the selected candidate fills
        // bg_selected, the plane bg_input — both non-Reset.
        let mut found_selected = false;
        'outer: for y in 0..30u16 {
            for x in 0..100u16 {
                let cell = buffer.buffer().cell((x, y)).unwrap();
                if cell.bg == ui.palette.bg_selected {
                    assert_ne!(
                        cell.fg,
                        ratatui::style::Color::Reset,
                        "selected completion row has an explicit fg"
                    );
                    found_selected = true;
                    break 'outer;
                }
            }
        }
        assert!(
            found_selected,
            "the selected completion row fills bg_selected"
        );
    }

    /// §11.1-19b dark-mode selection restore: REVERSED is the dark
    /// selection mechanism — clearing it returns cells to Reset bg.
    #[test]
    fn dark_selection_clears_back_to_reset() {
        let mut ui = Ui::new();
        ui.palette = Palette::resolve(ThemeMode::Dark, ColorDepth::TrueColor);
        ui.focus = Focus::Input;
        ui.push_answer("selectable text here");
        let _ = frame(&mut ui, 80, 24);
        ui.selecting.selection = Some((
            (0usize, 0u16),
            (0usize, 5u16),
            ui.transcript.row_index.generation,
        ));
        let _ = frame(&mut ui, 80, 24);
        ui.selecting.selection = None;
        let buffer = frame(&mut ui, 80, 24);
        for y in 0..24u16 {
            for x in 0..80u16 {
                let cell = buffer.buffer().cell((x, y)).unwrap();
                assert!(
                    !cell.modifier.contains(ratatui::style::Modifier::REVERSED),
                    "reversed residue at {x},{y} after clearing"
                );
            }
        }
    }

    /// §11.1-1c H=36 roomy boundary: the canvas gap row appears only
    /// at the roomy tier.
    #[test]
    fn roomy_canvas_gap_only_at_h36() {
        let mut ui = paper_ui();
        ui.input.composer.insert_str("x");
        // H=36: rows — content at 33 (n=1), pads 32/34, canvas gap 31,
        // status 35.
        let buffer = frame(&mut ui, 80, 36);
        assert!(dense(&buffer, 80, 35).contains("就绪"), "status last");
        let gap = row_text(&buffer, 80, 31);
        assert!(gap.chars().all(|c| c == ' '), "canvas gap row is blank");
        assert_eq!(
            buffer.buffer().cell((0, 31)).unwrap().bg,
            ui.palette.bg_canvas,
            "the gap row is CANVAS, not the input surface"
        );
        assert_eq!(
            buffer.buffer().cell((0, 32)).unwrap().bg,
            ui.palette.bg_input,
            "the padding row below the gap is the input surface"
        );
        // H=24: no canvas gap — the surface's top padding touches the
        // conversation directly.
        let mut ui = paper_ui();
        ui.input.composer.insert_str("x");
        let buffer = frame(&mut ui, 80, 24);
        assert_eq!(
            buffer.buffer().cell((0, 20)).unwrap().bg,
            ui.palette.bg_input,
            "standard tier: the row above content is surface padding, not canvas"
        );
    }

    /// §11.1-2x worker elapsed: a live Queued worker shows its real
    /// elapsed seconds; a snapshot-restored worker shows NO invented
    /// seconds.
    #[test]
    fn worker_elapsed_real_only() {
        let base = Instant::now();
        let (shared, install) = fake_clock(base);
        let _ = &shared;
        let mut ui = paper_ui();
        install(&mut ui, base);
        // The snapshot REPLACES the whole worker table — apply it
        // first, then the live Queued event.
        ui.event(crate::worker::WorkerEvent::Snapshot(vec![
            crate::worker::WorkerSnapshotEntry {
                task_id: "task-snap".into(),
                phase: crate::worker::activity::WorkerPhase::parse_display("working")
                    .unwrap_or(crate::worker::activity::WorkerPhase::Working),
                activity: crate::worker::activity::WorkerActivity::default(),
                address: None,
                pending_questions: Vec::new(),
            },
        ]));
        ui.event(crate::worker::WorkerEvent::Queued {
            task_id: "task-live".into(),
            delegation_prompt: "do".into(),
            resumed_from: None,
        });
        // Rewind the worker's real start 65 seconds — the live row
        // must show the elapsed, the snapshot row must not.
        if let Some(worker) = ui
            .worker_pane
            .workers
            .iter_mut()
            .find(|w| w.track.task_id == "task-live")
        {
            worker.started = Some(base - Duration::from_secs(65));
        }
        let buffer = frame(&mut ui, 140, 30);
        let live_y = find_row(&buffer, 140, 30, "task-live").expect("live worker row");
        let live_row = dense(&buffer, 140, live_y);
        assert!(
            live_row.contains("1分5秒"),
            "live worker shows real elapsed: {live_row}"
        );
        let snap_y = find_row(&buffer, 140, 30, "task-snap").expect("snapshot worker row");
        let snap_row = dense(&buffer, 140, snap_y);
        assert!(
            !snap_row.contains("秒") && !snap_row.contains("分"),
            "snapshot rows invent no seconds: {snap_row}"
        );
    }

    /// §11.1-19 selection reversal restores: after clearing a mouse
    /// selection the cells return to their paper roles — no inverted
    /// residue.
    #[test]
    fn cleared_selection_leaves_no_reversed_cells() {
        let mut ui = paper_ui();
        ui.push_answer("selectable text here");
        // Paint once so the layout exists, select across the answer.
        let _ = frame(&mut ui, 80, 24);
        ui.selecting.selection = Some((
            (0usize, 0u16),
            (0usize, 5u16),
            ui.transcript.row_index.generation,
        ));
        let buffer = frame(&mut ui, 80, 24);
        let mut reversed = 0;
        for y in 0..24u16 {
            for x in 0..80u16 {
                if buffer
                    .buffer()
                    .cell((x, y))
                    .unwrap()
                    .modifier
                    .contains(ratatui::style::Modifier::REVERSED)
                {
                    reversed += 1;
                }
            }
        }
        assert!(reversed > 0, "the selection actually inverted cells");
        // Clear and repaint: NO reversed cells survive.
        ui.selecting.selection = None;
        let buffer = frame(&mut ui, 80, 24);
        for y in 0..24u16 {
            for x in 0..80u16 {
                let cell = buffer.buffer().cell((x, y)).unwrap();
                assert!(
                    !cell.modifier.contains(ratatui::style::Modifier::REVERSED),
                    "reversed residue at {x},{y}"
                );
            }
        }
    }

    /// Rereview ③: the cached composer layout keys on the CURSOR —
    /// cursor-only moves repaint the terminal cursor at the new cell,
    /// and an insert after the move lands at the moved position. The
    /// exact repro: `abcd` + Left + Left at 80×24 — the terminal
    /// cursor must move 2 cells left, and inserting X yields `abXcd`.
    #[test]
    fn cursor_moves_repaint_terminal_cursor_and_insert_position() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut ui = paper_ui();
        ui.focus = Focus::Input;
        ui.input.composer.insert_str("abcd");
        // End of draft: cursor x = 4(text x+4) + 4 chars = 8.
        let backend = frame(&mut ui, 80, 24);
        let pos = backend.cursor_position();
        assert_eq!(pos.x, 8, "end-of-draft cursor at text end: {pos:?}");
        let y_end = pos.y;
        // Two Left presses: TWO cells left — the stale-cache bug kept
        // the terminal cursor at 8 while the insertion point moved.
        ui.key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        ui.key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        let backend = frame(&mut ui, 80, 24);
        let pos = backend.cursor_position();
        assert_eq!(
            pos.x, 6,
            "two Lefts move the terminal cursor two cells: {pos:?}"
        );
        assert_eq!(pos.y, y_end, "same visual row");
        // Insert at the moved position: the text inserts between b and c.
        ui.key(KeyEvent::new(KeyCode::Char('X'), KeyModifiers::NONE));
        assert_eq!(ui.input.composer.text(), "abXcd");
        let backend = frame(&mut ui, 80, 24);
        let pos = backend.cursor_position();
        assert_eq!(
            pos.x, 7,
            "after inserting X the cursor advances one: {pos:?}"
        );
        // Home lands at the text start x+4; Right moves one cell.
        ui.key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        let backend = frame(&mut ui, 80, 24);
        assert_eq!(backend.cursor_position().x, 4, "Home at the text start");
        ui.key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        let backend = frame(&mut ui, 80, 24);
        assert_eq!(backend.cursor_position().x, 5, "Right moves one cell");
    }

    /// Rereview ③ wrap/wide cases: a cursor move across the soft-wrap
    /// boundary lands on the NEXT row's first cell; a cursor before a
    /// wide grapheme never lands on the continuation cell; vertical
    /// visibility keeps the cursor row inside the input surface.
    #[test]
    fn cursor_wrap_wide_and_vertical_visibility() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut ui = paper_ui();
        ui.focus = Focus::Input;
        // 30 columns: content_w = 30−6 = 24. Fill exactly 24 cells.
        ui.input.composer.insert_str("abcdefghijklmnopqrstuvwx");
        let backend = frame(&mut ui, 30, 24);
        let pos = backend.cursor_position();
        // 24 chars fill the first visual row exactly; the cursor sits
        // at the START of the second visual row of the input surface.
        let first_row: String = (0..30u16)
            .map(|x| {
                backend
                    .buffer()
                    .cell((x, pos.y))
                    .unwrap()
                    .symbol()
                    .to_owned()
            })
            .collect();
        assert_eq!(
            pos.x, 4,
            "exactly-full row: cursor wraps to x+4: {pos:?} row {first_row:?}"
        );
        assert!(
            first_row.contains('x') || first_row.trim().is_empty(),
            "cursor row is the continuation row or the tail row"
        );
        // Wide grapheme straddle: 23 ascii + 界 (2 cells) — the
        // grapheme cannot split, the cursor after it is at a cell
        // boundary on the NEXT row.
        let mut ui = paper_ui();
        ui.focus = Focus::Input;
        ui.input.composer.insert_str("abcdefghijklmnopqrstuvw界12");
        let backend = frame(&mut ui, 30, 24);
        let pos = backend.cursor_position();
        // Move Home then Right past the wide char: cursor positions
        // must always be cell boundaries — even x-offsets never odd
        // mid-grapheme positions. Verify by stepping Right and checking
        // the cursor never sits on a continuation cell.
        ui.key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        for _ in 0..10 {
            ui.key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
            let backend = frame(&mut ui, 30, 24);
            let pos = backend.cursor_position();
            let cell = backend.buffer().cell((pos.x, pos.y)).unwrap();
            // A continuation cell of a wide char is always blank with
            // no content of its own — the cursor must never rest on
            // the second half of 界. Direct check: the cell at the
            // cursor is not empty-after-wide.
            let prev = pos.x.checked_sub(1).and_then(|px| {
                backend
                    .buffer()
                    .cell((px, pos.y))
                    .map(|c| c.symbol().to_owned())
            });
            if prev.as_deref() == Some("界") {
                panic!("cursor rests on the continuation cell of 界: {pos:?}");
            }
            let _ = cell;
        }
    }

    /// Rereview ⑦: the 80×2 `/help` overlay NEVER covers the status
    /// row — the last screen row keeps the status text even with the
    /// overlay open.
    #[test]
    fn tiny_overlay_never_covers_status_row() {
        let mut ui = paper_ui();
        ui.open_overlay(crate::tui::overlay::Overlay::Help { scroll: 0 });
        let buffer = frame(&mut ui, 80, 2);
        let last: String = (0..80u16)
            .map(|x| buffer.buffer().cell((x, 1)).unwrap().symbol().to_owned())
            .collect();
        let dense_last: String = last.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(
            dense_last.contains("就绪")
                || dense_last.contains("运行中")
                || dense_last.contains("独立"),
            "the status row survives under the overlay at 80×2: {dense_last:?}"
        );
        // And the overlay title still paints on the row above.
        let first: String = (0..80u16)
            .map(|x| buffer.buffer().cell((x, 0)).unwrap().symbol().to_owned())
            .collect();
        let dense_first: String = first.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(
            dense_first.contains("帮助"),
            "the overlay still opens: {dense_first:?}"
        );
    }

    /// Rereview ⑧: the sidebar content keeps ONE padding cell after
    /// the hairline — the section title never touches the vertical
    //  line.
    #[test]
    fn sidebar_content_has_padding_after_hairline() {
        let mut ui = paper_ui();
        ui.event(crate::worker::WorkerEvent::Queued {
            task_id: "task-a".into(),
            delegation_prompt: "do".into(),
            resumed_from: None,
        });
        let buffer = frame(&mut ui, 140, 30);
        // Find the hairline column.
        let mut line_x = None;
        for x in 90..140u16 {
            if buffer.buffer().cell((x, 0)).unwrap().symbol() == "│" {
                line_x = Some(x);
                break;
            }
        }
        let lx = line_x.expect("hairline painted");
        // The cell right after the line is blank padding; content
        // starts at lx+2.
        assert_eq!(
            buffer.buffer().cell((lx + 1, 0)).unwrap().symbol(),
            " ",
            "one padding cell after the hairline"
        );
        let y = find_row(&buffer, 140, 30, "Workers").expect("section title");
        let row = row_text(&buffer, 140, y);
        let w_x = row.find('W').expect("title text") as u16;
        assert!(
            w_x >= lx + 2,
            "section title starts at least one cell after the padding: lx={lx} W at {w_x}"
        );
    }

    /// Rereview ⑧: the model selector's selected row fills
    /// bg_selected across the whole inner width INCLUDING the last
    /// cell.
    #[test]
    fn model_selector_selected_row_fills_full_width() {
        let mut ui = paper_ui();
        ui.modal = Some(crate::tui::state::Modal::ModelSelection(
            crate::tui::state::ModelSelectionState {
                options: vec![
                    crate::config::ModelOption {
                        provider_id: "fake".into(),
                        model_id: "fake-model".into(),
                        name: "Fake".into(),
                        context_window: 100000,
                        max_output_tokens: 8000,
                        thinking_budget_tokens: None,
                        default_effort: None,
                    },
                    crate::config::ModelOption {
                        provider_id: "fake".into(),
                        model_id: "other".into(),
                        name: "Other".into(),
                        context_window: 100000,
                        max_output_tokens: 8000,
                        thinking_budget_tokens: None,
                        default_effort: None,
                    },
                ],
                selected_index: 0,
            },
        ));
        let buffer = frame(&mut ui, 100, 30);
        // Find the selected row by its marker.
        let mut found = false;
        for y in 0..30u16 {
            let row = row_text(&buffer, 100, y);
            if row.contains("› fake/fake-model") {
                // Walk the row: contiguous bg_selected cells span a
                // wide range, and the LAST cell of the popup inner
                // area is selected too.
                let sel: Vec<u16> = (0..100u16)
                    .filter(|x| buffer.buffer().cell((*x, y)).unwrap().bg == ui.palette.bg_selected)
                    .collect();
                assert!(
                    sel.len() > 20,
                    "the selection spans the popup width, not just the text: {} cells",
                    sel.len()
                );
                // The cells to the right of the text (padding) carry
                // the fill — the old bug left them on bg_surface.
                let text_end = row.find("fake/fake-model").unwrap() + "fake/fake-model".len() + 2;
                let probe_x = (text_end + 4).min(98) as u16;
                assert_eq!(
                    buffer.buffer().cell((probe_x, y)).unwrap().bg,
                    ui.palette.bg_selected,
                    "padding after the text is selected too (probe x={probe_x})"
                );
                found = true;
                break;
            }
        }
        assert!(found, "selected model row painted");
    }

    /// Rereview ⑤: selector text roles meet 4.5 on their actual
    /// surfaces — footer included. Cell-level scan of the effort
    /// selector frame: any non-space glyph on bg_surface/bg_selected
    //  must reach 4.5 in BOTH depth tiers.
    #[test]
    fn effort_selector_text_meets_contrast_on_surface() {
        fn luminance(color: ratatui::style::Color) -> Option<(u8, u8, u8)> {
            use ratatui::style::Color as C;
            match color {
                C::Rgb(r, g, b) => Some((r, g, b)),
                C::Indexed(i) => {
                    // xterm 256 standard table — the same conversion
                    // the palette contrast tests use.
                    let table: [(u8, u8, u8); 16] = [
                        (0, 0, 0),
                        (128, 0, 0),
                        (0, 128, 0),
                        (128, 128, 0),
                        (0, 0, 128),
                        (128, 0, 128),
                        (0, 128, 128),
                        (192, 192, 192),
                        (128, 128, 128),
                        (255, 0, 0),
                        (0, 255, 0),
                        (255, 255, 0),
                        (0, 0, 255),
                        (255, 0, 255),
                        (0, 255, 255),
                        (255, 255, 255),
                    ];
                    Some(match i {
                        0..=15 => table[i as usize],
                        16..=231 => {
                            let n = i - 16;
                            let step = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
                            (step(n / 36), step((n % 36) / 6), step(n % 6))
                        }
                        232..=255 => {
                            let v = 8 + (i - 232) * 10;
                            (v, v, v)
                        }
                    })
                }
                _ => None,
            }
        }
        fn rel_lum((r, g, b): (u8, u8, u8)) -> f64 {
            let f = |v: u8| {
                let c = v as f64 / 255.0;
                if c <= 0.04045 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * f(r) + 0.7152 * f(g) + 0.0722 * f(b)
        }
        fn contrast(a: (u8, u8, u8), b: (u8, u8, u8)) -> f64 {
            let (l1, l2) = (rel_lum(a).max(rel_lum(b)), rel_lum(a).min(rel_lum(b)));
            (l1 + 0.05) / (l2 + 0.05)
        }
        for depth in [ColorDepth::TrueColor, ColorDepth::Ansi256] {
            let mut ui = Ui::new();
            ui.palette = Palette::resolve(ThemeMode::Light, depth);
            ui.focus = Focus::Input;
            ui.modal = Some(crate::tui::state::Modal::EffortSelection(
                crate::tui::state::EffortSelectionState {
                    options: vec![None, Some("low".into()), Some("high".into())],
                    selected_index: 1,
                    current_effort: None,
                    default_effort: None,
                },
            ));
            let buffer = frame(&mut ui, 100, 24);
            let surface = ui.palette.bg_surface;
            let selected_bg = ui.palette.bg_selected;
            let mut worst = (f64::MAX, String::new());
            for y in 0..24u16 {
                for x in 0..100u16 {
                    let cell = buffer.buffer().cell((x, y)).unwrap();
                    if cell.symbol().trim().is_empty() {
                        continue;
                    }
                    if cell.bg == surface || cell.bg == selected_bg {
                        if let (Some(fg), Some(bg)) = (luminance(cell.fg), luminance(cell.bg)) {
                            let ratio = contrast(fg, bg);
                            if ratio < worst.0 {
                                worst = (
                                    ratio,
                                    format!(
                                        "{depth:?} ({x},{y}) {:?} fg={:?} bg={:?}",
                                        cell.symbol(),
                                        cell.fg,
                                        cell.bg
                                    ),
                                );
                            }
                        }
                    }
                }
            }
            assert!(
                worst.0 >= 4.5,
                "every text cell on the raised surfaces meets 4.5; worst {worst:?}"
            );
        }
    }

    /// Rereview ① width ladder: the scope credential exists exactly
    /// when the COMPLETE warning (prefix + CJK text) fits the actual
    /// drawer width — checked at the fit boundary ±1 column with real
    /// screen-cell evidence.
    #[test]
    fn scope_credential_tracks_exact_painted_width() {
        // The ladder walks the measured boundary: the warning needs
        // `⚠ ` (2 cells) + the 54-cell CJK hint = 56 cells of drawer
        // text width; each step asserts credential ⟺ complete
        // visibility and the ladder as a whole asserts a boundary
        // exists (no hard-coded pixel guess — the geometry derives
        // from padding columns the renderer owns).
        let mut visibilities = Vec::new();
        for cols in [56u16, 61, 62, 63, 100] {
            let mut ui = paper_ui();
            ui.questions.enqueue(
                crate::tui::hitmap::QuestionKey {
                    address: crate::worker::runtime::WorkerAddress {
                        task_id: "task-a".into(),
                        generation: uuid::Uuid::new_v4(),
                    },
                    request_id: "q1".into(),
                },
                crate::worker::runtime::WorkerQuestion {
                    request_id: "q1".into(),
                    method: "session/request_permission".into(),
                    title: "allow?".into(),
                    details: serde_json::json!({
                        "options": [
                            {"optionId": "once", "name": "允许一次", "kind": "allow_once"},
                            {"optionId": "always", "name": "总是允许", "kind": "allow_always"}
                        ]
                    }),
                    instance: 1,
                },
            );
            ui.questions.open = true;
            ui.focus = Focus::Questions;
            let buffer = frame(&mut ui, cols, 20);
            // Screen-cell evidence: the warning's LAST glyph 作 either
            // paints complete or not at all.
            let mut tail_visible = false;
            let mut head_visible = false;
            for y in 0..20u16 {
                let dense_row = dense(&buffer, cols, y);
                if dense_row.contains("⚠") {
                    head_visible = true;
                    if dense_row.contains("操作") {
                        tail_visible = true;
                    }
                }
            }
            // The REAL invariant (rereview ①): the credential exists
            // EXACTLY when the complete sentence — tail glyph 作
            // included — is visible on screen. A truncated warning may
            // paint partially; it just never counts.
            assert_eq!(
                ui.painted_scope.is_some(),
                tail_visible,
                "W={cols}: credential ⟺ complete warning visible (head={head_visible} tail={tail_visible})"
            );
            visibilities.push((cols, tail_visible));
        }
        // The ladder must cross the boundary somewhere: small widths
        // truncate, wide ones fit — and once it fits it stays fit.
        let first_fit = visibilities.iter().position(|(_, v)| *v);
        assert!(
            first_fit.is_some(),
            "the warning fits at some width: {visibilities:?}"
        );
        assert!(
            visibilities[..first_fit.unwrap()].iter().all(|(_, v)| !*v),
            "below the boundary nothing fits: {visibilities:?}"
        );
        assert!(
            visibilities[first_fit.unwrap()..].iter().all(|(_, v)| *v),
            "at and above the boundary everything fits: {visibilities:?}"
        );
        // And the boundary is the DERIVED one under the redesign's
        // drawer grid (§2.6): the credential width is
        // inner.width − 1 = (W − 5) − 1, the complete warning needs
        // 56 cells ⇒ fits exactly at cols ≥ 62.
        assert_eq!(
            visibilities.iter().map(|(c, _)| *c).collect::<Vec<_>>()[first_fit.unwrap()],
            62,
            "the measured boundary matches the derivation: {visibilities:?}"
        );
    }

    /// Rereview ②: 80×4/5 drawer with normal+long-term options — the
    /// selected option row and the key hints paint, the warning does
    /// not, and the long-term credential stays absent. The option
    /// NAME must be complete on screen, not just present.
    #[test]
    fn tiny_drawer_shows_selection_and_hints_without_scope() {
        for height in [4u16, 5] {
            let mut ui = paper_ui();
            ui.questions.enqueue(
                crate::tui::hitmap::QuestionKey {
                    address: crate::worker::runtime::WorkerAddress {
                        task_id: "task-a".into(),
                        generation: uuid::Uuid::new_v4(),
                    },
                    request_id: "q1".into(),
                },
                crate::worker::runtime::WorkerQuestion {
                    request_id: "q1".into(),
                    method: "session/request_permission".into(),
                    title: "allow?".into(),
                    details: serde_json::json!({
                        "toolCall": {"title": "Read project note", "kind": "read"},
                        "options": [
                            {"optionId": "once", "name": "允许一次", "kind": "allow_once"},
                            {"optionId": "always", "name": "总是允许", "kind": "allow_always"}
                        ]
                    }),
                    instance: 1,
                },
            );
            ui.questions.open = true;
            ui.focus = Focus::Questions;
            // Select the long-term option — the row the user would confirm.
            ui.questions.drafts.values_mut().next().unwrap().selected = Some(1);
            let buffer = frame(&mut ui, 80, height);
            // The complete option name is on screen.
            let mut option_row = None;
            for y in 0..height {
                let dense_row = dense(&buffer, 80, y);
                if dense_row.contains("总是允许") {
                    option_row = Some((y, dense_row));
                }
            }
            let (_, row) = option_row
                .unwrap_or_else(|| panic!("H={height}: the selected option's full name paints"));
            assert!(
                row.contains('2'),
                "H={height}: the option number paints: {row:?}"
            );
            // The key-hint footer survives on its reserved row —
            // scan every row (the drawer height varies with H).
            let footer_found = (0..height).any(|y| {
                let d = dense(&buffer, 80, y);
                d.contains("Enter提交") || d.contains("Ctrl+D")
            });
            assert!(
                footer_found,
                "H={height}: the key hints paint somewhere in the drawer"
            );
            // No warning, no scope credential — the long-term option
            // is unconfirmable in this frame.
            assert!(
                ui.painted_scope.is_none(),
                "H={height}: no warning row fits"
            );
            // And the credential for the selection DOES exist (the row
            // painted complete).
            assert!(
                ui.painted_rows.iter().any(|(_, id)| id == "always"),
                "H={height}: the long-term row is visible proof"
            );
        }
    }

    /// Rereview ②/H8 invariant: at 60×8 the warning AND the selected
    /// long-term row both paint completely — the confirm path exists
    /// (order: title, warning, option, hints).
    #[test]
    fn h8_drawer_paints_warning_then_selection() {
        let mut ui = paper_ui();
        ui.questions.enqueue(
            crate::tui::hitmap::QuestionKey {
                address: crate::worker::runtime::WorkerAddress {
                    task_id: "task-a".into(),
                    generation: uuid::Uuid::new_v4(),
                },
                request_id: "q1".into(),
            },
            crate::worker::runtime::WorkerQuestion {
                request_id: "q1".into(),
                method: "session/request_permission".into(),
                title: "allow?".into(),
                details: serde_json::json!({
                    "toolCall": {"title": "bash ls", "kind": "execute"},
                    "options": [
                        {"optionId": "first", "kind": "allow_once", "name": "Allow once"},
                        {"optionId": "fourth", "kind": "allow_always", "name": "ScopeChoice"}
                    ]
                }),
                instance: 1,
            },
        );
        ui.questions.open = true;
        ui.focus = Focus::Questions;
        // Width 70: the redesign's drawer grid (title axis col 4,
        // one credential column) narrows the content by ~6 columns —
        // SCOPE_HINT cannot fit 60 columns anymore; this test's
        // invariant is the HEIGHT allocation order, not the width.
        ui.questions.drafts.values_mut().next().unwrap().selected = Some(1);
        let buffer = frame(&mut ui, 70, 8);
        let mut warning_y = None;
        let mut option_y = None;
        for y in 0..8u16 {
            let dense_row = dense(&buffer, 70, y);
            if dense_row.contains("操作") {
                warning_y = Some(y);
            }
            if dense_row.contains("ScopeChoice") {
                option_y = Some(y);
            }
        }
        assert!(
            warning_y.is_some(),
            "H8: the complete warning paints (tail glyph 作 included)"
        );
        assert!(option_y.is_some(), "H8: the selected option paints");
        assert!(
            warning_y < option_y,
            "H8 order: warning above the option rows: {warning_y:?} vs {option_y:?}"
        );
        assert!(ui.painted_scope.is_some(), "H8: the credential exists");
    }

    /// Rereview ⑧ user band padding: the `›` marker sits one cell
    /// inside the band — and copy of the user row never includes the
    /// padding, the marker, or loses text to the wider decor.
    #[test]
    fn user_band_marker_padded_and_copy_clean() {
        let mut ui = paper_ui();
        ui.push_user("甲乙丙丁甲乙丙丁甲乙丙丁甲乙丙丁甲乙丙丁甲乙丙丁甲乙丙丁甲乙丙丁尾");
        let buffer = frame(&mut ui, 80, 24);
        let y = find_row(&buffer, 80, 24, "甲乙丙丁").expect("user echo");
        let row = row_text(&buffer, 80, y);
        let marker = row.find('›').expect("marker") as u16;
        // The padding cell before the marker is blank and carries the band bg.
        let pad = buffer.buffer().cell((marker - 1, y)).unwrap();
        assert_eq!(pad.symbol(), " ", "padding cell before the marker");
        assert_eq!(pad.bg, ui.palette.bg_surface, "padding is part of the band");
        // The first glyph follows the marker+space: no clipping of
        // the tail glyph 尾 anywhere in the echo rows.
        let all: String = (0..24u16).map(|yy| row_text(&buffer, 80, yy)).collect();
        assert!(
            all.contains('尾'),
            "the tail glyph survives the wider decor"
        );
        let _ = y;
    }

    /// Rereview ① paint-driven worker timer visibility. THE repro:
    /// 160×44, two workers — the FIRST selected and finished, the
    /// SECOND running with a real Queued start. The frame visibly
    /// paints the second worker's elapsed; the probe must tick with
    /// the injected clock. The old hand-computed window
    /// (list_rows−1 = 1 row visible) put the second worker outside
    /// and froze the probe at None while the screen showed 10s→11s —
    /// this test was RED before the fix.
    #[test]
    fn worker_timer_ticks_exactly_when_painted() {
        let base = Instant::now();
        let (shared, install) = fake_clock(base);
        let mut ui = paper_ui();
        install(&mut ui, base);
        // Two workers: first selected+finished, second RUNNING with
        // a real start 10 seconds ago.
        for (id, active) in [("task-a", false), ("task-b", true)] {
            ui.event(crate::worker::WorkerEvent::Queued {
                task_id: id.into(),
                delegation_prompt: "work".into(),
                resumed_from: None,
            });
            ui.event(crate::worker::WorkerEvent::Started {
                task_id: id.into(),
                session_id: format!("sess-{id}"),
            });
        }
        if let Some(w) = ui
            .worker_pane
            .workers
            .iter_mut()
            .find(|w| w.track.task_id == "task-a")
        {
            w.active = false;
            w.finished_at = Some(base);
        }
        if let Some(w) = ui
            .worker_pane
            .workers
            .iter_mut()
            .find(|w| w.track.task_id == "task-b")
        {
            w.started = Some(base - Duration::from_secs(10));
        }
        ui.worker_pane.selected_worker = 0;
        // Paint the real frame: the second worker's row is visible
        // with its 10-second elapsed.
        let backend = frame(&mut ui, 160, 44);
        let y = find_row(&backend, 160, 44, "task-b").expect("task-b paints");
        assert!(
            dense(&backend, 160, y).contains("10秒"),
            "the painted frame shows the second worker's elapsed: {}",
            dense(&backend, 160, y)
        );
        // The probe now reflects the painted rows: it ticks, and it
        // ADVANCES with the injected clock without any repaint.
        let probe_before = ui.timer_probe(false);
        assert!(probe_before.is_some(), "painted worker ticks the probe");
        *shared.lock().unwrap() = base + Duration::from_secs(2);
        let probe_after = ui.timer_probe(false);
        assert_ne!(
            probe_before, probe_after,
            "the probe advances 10s→12s with the clock"
        );
    }

    /// Rereview ① the same worker must NOT tick when hidden,
    /// scrolled off, or geometrically occluded — and MUST keep
    /// ticking behind a small popup that misses its rows.
    #[test]
    fn worker_timer_visibility_follows_paint_not_state_estimates() {
        let base = Instant::now();
        let (shared, install) = fake_clock(base);
        let _ = &shared;
        let mut ui = paper_ui();
        install(&mut ui, base);
        for i in 0..7 {
            let id = format!("task-{i}");
            ui.event(crate::worker::WorkerEvent::Queued {
                task_id: id.clone(),
                delegation_prompt: "work".into(),
                resumed_from: None,
            });
            ui.event(crate::worker::WorkerEvent::Started {
                task_id: id,
                session_id: "sess".into(),
            });
        }
        for w in ui.worker_pane.workers.iter_mut() {
            w.started = Some(base - Duration::from_secs(30));
        }
        // Case 1: Ctrl+B hidden sidebar — nothing paints, nothing ticks.
        ui.sidebar_hidden = true;
        let _ = frame(&mut ui, 160, 44);
        assert_eq!(
            ui.timer_probe(false),
            None,
            "hidden sidebar: no painted rows, no tick"
        );
        // Case 2: visible sidebar — painted rows tick.
        ui.sidebar_hidden = false;
        let _ = frame(&mut ui, 160, 44);
        assert!(
            ui.timer_probe(false).is_some(),
            "visible sidebar: painted rows tick"
        );
        // Case 3: narrow terminal on the CONVERSATION page — the
        // sidebar page is not painted, so no tick.
        ui.narrow = true;
        ui.show_workers = false;
        let _ = frame(&mut ui, 96, 22);
        assert_eq!(
            ui.timer_probe(false),
            None,
            "narrow conversation page: workers unpainted, no tick"
        );
        // Case 4: narrow terminal on the WORKERS page — painted again.
        ui.show_workers = true;
        let _ = frame(&mut ui, 96, 22);
        assert!(
            ui.timer_probe(false).is_some(),
            "narrow workers page: painted rows tick"
        );
        ui.narrow = false;
        // Case 5: scrolled-off workers — select the LAST of seven so
        // the window shows only the tail; the probe folds the painted
        // window rows exactly (not all seven).
        ui.worker_pane.selected_worker = 6;
        let _ = frame(&mut ui, 160, 44);
        let probe_full_window = ui.timer_probe(false);
        assert!(probe_full_window.is_some());
        // Compare: selecting the FIRST worker paints a different
        // window — the probe value must differ because the folded
        // rows differ (same seconds here, but the row COUNT in the
        // window differs: 5 visible rows vs fewer when the window
        // clamps at the end).
        ui.worker_pane.selected_worker = 0;
        let _ = frame(&mut ui, 160, 44);
        let probe_top_window = ui.timer_probe(false);
        assert!(probe_top_window.is_some(), "window at the top still ticks");
        // Case 6: a small centered help overlay that does NOT cover
        // the sidebar rows — the tick survives geometric filtering.
        ui.open_overlay(crate::tui::overlay::Overlay::Help { scroll: 0 });
        let _ = frame(&mut ui, 160, 44);
        // Case 6a: the big help overlay at 160×44 covers only the row
        // HEADS — the elapsed cells sit at the tail of the sidebar
        // rows beyond the overlay's right edge and stay genuinely
        // visible, so the tick SURVIVES (rereview ① per-cell
        // visibility; this was the live repro: the uncovered 4秒 kept
        // being repainted while the overlay was open).
        assert!(
            ui.timer_probe(false).is_some(),
            "the help overlay misses the elapsed cells: visible seconds keep ticking"
        );
        // Case 6b: a small completion popup at the input area — the
        // sidebar rows are outside its rectangle and the tick SURVIVES
        // (the requirement that an un-covered second is never treated
        // as invisible).
        ui.overlay = None;
        ui.input.composer.insert_str("/th");
        ui.refresh_completion();
        ui.focus = crate::tui::state::Focus::Input;
        let _ = frame(&mut ui, 160, 44);
        assert!(
            ui.timer_probe(false).is_some(),
            "a small popup missing the sidebar rows leaves the tick visible"
        );
        // Case 6c: force-cover EVERY elapsed cell — the tick stops.
        // (Geometric full coverage, not a state flag.)
        ui.overlay = None;
        let _ = frame(&mut ui, 160, 44);
        let rows_snapshot = ui.painted_worker_rows.clone();
        assert!(!rows_snapshot.is_empty());
        for (_, y, x0, x1) in &rows_snapshot {
            ui.frame_geo_occlusions.push(ratatui::layout::Rect {
                x: *x0,
                y: *y,
                width: x1 - x0,
                height: 1,
            });
        }
        assert_eq!(
            ui.timer_probe(false),
            None,
            "fully covered elapsed cells never tick"
        );
    }

    /// Reads the screen cells the timer probe tracked this frame —
    /// skipping wide-char continuation cells (they read as "") — and
    /// joins them. The assertion helper for "the tracked cells really
    /// show the digits" (round-3: never trust positions alone).
    /// Reads the screen cells of each timer-probe-tracked interval
    /// this frame, whitespace/continuation padding stripped (the
    /// TestBackend materializes wide-char continuation cells as
    /// blanks). Each tracked interval yields one dense string — the
    /// assertion helper for "the tracked cells really show the
    /// digits" (round-3: never trust positions alone).
    fn tracked_cells_texts(ui: &Ui, backend: &TestBackend, width: u16) -> Vec<String> {
        ui.painted_worker_rows
            .iter()
            .map(|(_, y, x0, x1)| {
                (*x0..*x1)
                    .filter_map(|x| {
                        if x >= width {
                            return None;
                        }
                        backend
                            .buffer()
                            .cell((x, *y))
                            .map(|c| c.symbol().to_owned())
                    })
                    .collect::<String>()
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .collect()
            })
            .collect()
    }

    /// Round-3 regression: the 65-char-id detail headline WRAPS — the
    /// 耗时 label ends one visual row and the digits paint on the
    /// NEXT. The tracked cells must be the digits wherever the layout
    /// puts them: tick continues through the 9→10 transition (and
    /// beyond) without any input, the digits on screen are exactly
    /// the clock's seconds, scrolling the headline out stops the tick,
    /// scrolling back resumes it, and body text that happens to
    /// mention seconds never mints a false tick.
    #[test]
    fn worker_timer_detail_wrap_tracks_digits_across_rows() {
        let base = Instant::now();
        let (shared, install) = fake_clock(base);
        let mut ui = paper_ui();
        install(&mut ui, base);
        let long_id = "x".repeat(65);
        ui.event(crate::worker::WorkerEvent::Queued {
            task_id: "first".into(),
            delegation_prompt: "w".into(),
            resumed_from: None,
        });
        ui.event(crate::worker::WorkerEvent::Started {
            task_id: "first".into(),
            session_id: "s1".into(),
        });
        if let Some(w) = ui
            .worker_pane
            .workers
            .iter_mut()
            .find(|w| w.track.task_id == "first")
        {
            w.active = false;
            w.finished_at = Some(base);
        }
        ui.event(crate::worker::WorkerEvent::Queued {
            task_id: long_id.clone(),
            delegation_prompt: "word ".repeat(600),
            resumed_from: None,
        });
        ui.event(crate::worker::WorkerEvent::Started {
            task_id: long_id.clone(),
            session_id: "s2".into(),
        });
        if let Some(w) = ui
            .worker_pane
            .workers
            .iter_mut()
            .find(|w| w.track.task_id == long_id)
        {
            w.started = Some(base - Duration::from_secs(9));
        }
        ui.worker_pane.selected_worker = 1; // the long-id worker: detail shows it.
        // The wrap repro (redesign headline `{id}  {state}  {elapsed}`):
        // the headline wraps so the digits land on a DIFFERENT row than
        // the id's start — the tracked cells must follow the layout.
        let backend = frame(&mut ui, 160, 44);
        let id_row =
            find_row(&backend, 160, 44, &long_id[..40]).expect("the headline's first row paints");
        let first_line = dense(&backend, 160, id_row);
        assert!(
            !first_line.contains("9秒"),
            "the repro layout: digits are NOT on the first headline row: {first_line}"
        );
        // The digits paint on a following row, and the probe ticks —
        // tracked cells show exactly 9秒.
        assert!(ui.timer_probe(false).is_some(), "wrapped digits still tick");
        assert_eq!(
            tracked_cells_texts(&ui, &backend, 160),
            vec!["9秒".to_string()],
            "the single tracked interval is exactly the painted seconds digits"
        );
        // The 9→10 transition with NO INPUT: digits change width? —
        // no: 9秒→10秒 grows by one cell, the layout recomputes
        // (cache key ticks per second) and the tracked cells follow.
        *shared.lock().unwrap() = base + Duration::from_secs(1);
        let backend = frame(&mut ui, 160, 44);
        assert!(ui.timer_probe(false).is_some(), "10s still ticks");
        assert_eq!(
            tracked_cells_texts(&ui, &backend, 160),
            vec!["10秒".to_string()]
        );
        // 11/12 keep ticking without input.
        *shared.lock().unwrap() = base + Duration::from_secs(2);
        let backend = frame(&mut ui, 160, 44);
        assert_eq!(
            tracked_cells_texts(&ui, &backend, 160),
            vec!["11秒".to_string()]
        );
        *shared.lock().unwrap() = base + Duration::from_secs(3);
        let backend = frame(&mut ui, 160, 44);
        assert_eq!(
            tracked_cells_texts(&ui, &backend, 160),
            vec!["12秒".to_string()]
        );
        assert!(ui.timer_probe(false).is_some());
        // Minute boundary: the value WIDENS and gains the wide 分 —
        // tracked cells show all of it.
        if let Some(w) = ui
            .worker_pane
            .workers
            .iter_mut()
            .find(|w| w.track.task_id == long_id)
        {
            w.started = Some(base + Duration::from_secs(3) - Duration::from_secs(65));
        }
        let backend = frame(&mut ui, 160, 44);
        assert_eq!(
            tracked_cells_texts(&ui, &backend, 160),
            vec!["1分5秒".to_string()],
            "the minute form tracks digits AND the wide minute glyph"
        );
        assert!(ui.timer_probe(false).is_some());
        // Scroll the detail pane so the digits rows leave the window:
        // the tick stops — rows, not state, drive it. The scroll
        // amount is derived from the ACTUAL tracked rows, never a
        // guess.
        let digits_rows: Vec<u16> = ui
            .painted_worker_rows
            .iter()
            .map(|(_, y, _, _)| *y)
            .collect();
        assert!(!digits_rows.is_empty());
        // Detail rows start below the tab header; scrolling past the
        // headline means the deepest tracked row scrolls out too.
        ui.worker_pane.detail_scroll = crate::tui::state::ScrollPosition::Tail;
        let _backend = frame(&mut ui, 160, 44);
        let still = tracked_cells_texts(&ui, &_backend, 160);
        assert!(
            still.is_empty(),
            "scrolled-out digits paint nothing: {still:?} (rows were {digits_rows:?})"
        );
        assert_eq!(
            ui.timer_probe(false),
            None,
            "scrolled-out digits never tick"
        );
        // Scrolling back resumes the tick at the same digits.
        ui.worker_pane.detail_scroll = crate::tui::state::ScrollPosition::Offset(0);
        let backend = frame(&mut ui, 160, 44);
        assert!(
            ui.timer_probe(false).is_some(),
            "scrolled back: tick resumes"
        );
        assert_eq!(
            tracked_cells_texts(&ui, &backend, 160),
            vec!["1分5秒".to_string()]
        );
    }

    /// Round-3 regression: body text that mentions seconds never
    /// mints a false tick — an id containing "耗时 99秒" is payload,
    /// not layout; only the headline's OWN elapsed positions count.
    #[test]
    fn worker_timer_detail_never_tracks_body_or_id_digits() {
        let base = Instant::now();
        let (_shared, install) = fake_clock(base);
        let mut ui = paper_ui();
        install(&mut ui, base);
        let tricky = "id 含 耗时 99秒 字样";
        ui.event(crate::worker::WorkerEvent::Queued {
            task_id: tricky.into(),
            delegation_prompt: "w".into(),
            resumed_from: None,
        });
        ui.event(crate::worker::WorkerEvent::Started {
            task_id: tricky.into(),
            session_id: "s".into(),
        });
        if let Some(w) = ui
            .worker_pane
            .workers
            .iter_mut()
            .find(|w| w.track.task_id == tricky)
        {
            w.started = Some(base - Duration::from_secs(10));
        }
        ui.worker_pane.selected_worker = 0;
        let backend = frame(&mut ui, 160, 44);
        assert!(ui.timer_probe(false).is_some());
        let tracked = tracked_cells_texts(&ui, &backend, 160);
        // Strict: after the grid fix the full "10秒" is no longer
        // truncated to "1" — every tracked interval IS the complete
        // genuine elapsed, and the id's own embedded 99秒 is never
        // tracked (round-3 regression).
        assert!(
            !tracked.is_empty() && tracked.iter().all(|t| t == "10秒"),
            "tracked intervals are exactly the genuine 10秒, never the id's own 99秒: {tracked:?}"
        );
    }

    /// Round-3 same-source list fix as a DETERMINISTIC boundary test:
    /// scan every id length, measure whether the elapsed digits are
    /// visible on the row, and prove (a) a monotone truncation
    /// boundary exists — short ids show digits, long ids never do
    /// again — and (b) at every length beyond that boundary the
    /// tracked cells carry nothing and the probe stays silent. No
    /// sample is ever skipped: every length contributes evidence.
    #[test]
    fn worker_timer_list_separator_only_never_ticks() {
        let base = Instant::now();
        let (_shared, install) = fake_clock(base);
        // (len, id_visible, digits_visible, tracked_empty, probe_idle)
        let mut ladder: Vec<(usize, bool, bool, bool, bool)> = Vec::new();
        for len in 10..60usize {
            let mut ui = paper_ui();
            install(&mut ui, base);
            let id = "x".repeat(len);
            ui.event(crate::worker::WorkerEvent::Queued {
                task_id: "first".into(),
                delegation_prompt: "w".into(),
                resumed_from: None,
            });
            ui.event(crate::worker::WorkerEvent::Started {
                task_id: "first".into(),
                session_id: "sess-a".into(),
            });
            if let Some(w) = ui
                .worker_pane
                .workers
                .iter_mut()
                .find(|w| w.track.task_id == "first")
            {
                w.active = false;
                w.finished_at = Some(base);
            }
            ui.event(crate::worker::WorkerEvent::Queued {
                task_id: id.clone(),
                delegation_prompt: "w".into(),
                resumed_from: None,
            });
            ui.event(crate::worker::WorkerEvent::Started {
                task_id: id.clone(),
                session_id: "sess-b".into(),
            });
            if let Some(w) = ui
                .worker_pane
                .workers
                .iter_mut()
                .find(|w| w.track.task_id == id)
            {
                w.started = Some(base - Duration::from_secs(10));
            }
            ui.worker_pane.selected_worker = 0; // the FINISHED worker: detail never ticks.
            let backend = frame(&mut ui, 160, 44);
            // The running worker is the SECOND row of the list —
            // identified by its bullet position, not the (possibly
            // truncated) id text.
            let row_y = (0..44u16).find(|y| dense(&backend, 160, *y).contains("sess-b"));
            let Some(row_y) = row_y else {
                // The row text truncated even the session marker —
                // the deepest truncation, trivially digit-free.
                ladder.push((len, false, false, true, true));
                continue;
            };
            let row = row_text(&backend, 160, row_y);
            let digits_visible = row.chars().any(|c| c.is_ascii_digit());
            let id_visible = row.contains(&id);
            let tracked = tracked_cells_texts(&ui, &backend, 160);
            let tracked_empty = tracked.is_empty();
            let probe_idle = ui.timer_probe(false).is_none();
            ladder.push((len, id_visible, digits_visible, tracked_empty, probe_idle));
        }
        // The invariant per length: digits on the row ⟺ the probe
        // ticks. Visible digits MUST tick (never a frozen timer);
        // invisible digits MUST NOT tick (never a phantom timer).
        for (len, _id_vis, digits, tracked_empty, probe_idle) in &ladder {
            if *digits {
                assert!(
                    !probe_idle,
                    "len {len}: visible digits must tick — never frozen"
                );
            } else {
                assert!(
                    *probe_idle,
                    "len {len}: no digits visible anywhere — the probe must stay idle"
                );
                assert!(
                    *tracked_empty,
                    "len {len}: nothing elapsed-shaped is tracked when digits are gone"
                );
            }
        }
        // The boundary exists and is monotone: once truncation eats
        // the digits they never come back at longer ids.
        let digits_flags: Vec<bool> = ladder.iter().map(|(_, _, d, _, _)| *d).collect();
        assert!(
            digits_flags.iter().any(|d| *d),
            "short ids show their elapsed: {ladder:?}"
        );
        assert!(
            digits_flags.iter().any(|d| !*d),
            "long ids lose their elapsed entirely: {ladder:?}"
        );
        let first_silent = digits_flags.iter().position(|d| !*d).unwrap();
        assert!(
            digits_flags[..first_silent].iter().all(|d| *d),
            "below the boundary every row ticks: {digits_flags:?}"
        );
        assert!(
            digits_flags[first_silent..].iter().all(|d| !*d),
            "at and beyond the boundary nothing ticks: {digits_flags:?}"
        );
    }

    /// §5.2 user band end padding (rereview ③): the band carries ONE
    /// padding cell at its right edge, so text wraps at width −3
    /// (left decor) −1 (right padding). At 30 columns: an ASCII line
    /// exactly filling the text width never overflows into the
    /// padding cell, a mixed CJK/ASCII line wraps cleanly at the
    /// boundary, the FULL text survives in the echo, and copy carries
    /// the complete message without decor.
    #[test]
    fn user_band_right_padding_cell_exact() {
        // Discover the text width from a probe frame: the longest run
        // of 'a' on the first content row tells the wrap budget.
        fn measure_text_width(width: u16) -> usize {
            let mut ui = paper_ui();
            ui.push_user(&"a".repeat(200));
            let buffer = frame(&mut ui, width, 24);
            let y = find_row(&buffer, width, 24, "aaa").expect("echo paints");
            row_text(&buffer, width, y)
                .chars()
                .filter(|c| *c == 'a')
                .count()
        }
        let text_w = measure_text_width(30);

        // Case 1: ASCII exactly filling the text width — every glyph
        // paints, and the cell AFTER the text end inside the heart is
        // the empty band-padding cell, never another glyph.
        let exact: String = "x".repeat(text_w);
        let mut ui = paper_ui();
        ui.push_user(&exact);
        let buffer = frame(&mut ui, 30, 24);
        let y = find_row(&buffer, 30, 24, "xxx").expect("echo row");
        let row: Vec<(u16, String, ratatui::style::Color)> = (0..30u16)
            .map(|x| {
                let cell = buffer.buffer().cell((x, y)).unwrap();
                (x, cell.symbol().to_owned(), cell.bg)
            })
            .collect();
        let last_text = row
            .iter()
            .filter(|(_, sym, _)| sym == "x")
            .map(|(x, _, _)| *x)
            .max()
            .expect("text glyphs present");
        // Exactly text_w glyphs on ONE row — nothing wrapped.
        assert_eq!(
            row.iter().filter(|(_, sym, _)| sym == "x").count(),
            text_w,
            "the exact-fit line paints completely on one row"
        );
        let pad = &row[(last_text + 1) as usize];
        assert_eq!(
            pad.1.trim(),
            "",
            "the cell after the text end is empty padding, not a glyph: {row:?}"
        );
        assert_eq!(
            pad.2, ui.palette.bg_surface,
            "the padding cell is part of the band surface"
        );
        // No x beyond the padding cell: the right edge is clean.
        assert!(
            !row[(last_text + 2) as usize..]
                .iter()
                .any(|(_, sym, _)| sym == "x"),
            "nothing leaks past the padding cell"
        );

        // Case 2: mixed CJK/ASCII wrapping — the full text survives
        // across rows, wide chars never straddle the padding column,
        // and copy carries the complete message.
        let mixed = format!("{}界end", "ab".repeat(8));
        let mut ui = paper_ui();
        ui.push_user(&mixed);
        let buffer = frame(&mut ui, 30, 24);
        let all: String = (0..24u16)
            .map(|yy| row_text(&buffer, 30, yy))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            all.contains('界') && all.contains("end"),
            "the wide char and the ASCII tail both survive the wrap: {all:?}"
        );
        // Copy: the user entry copies complete, without the decor.
        let copied: String = ui
            .transcript
            .history
            .iter()
            .filter(|e| matches!(e.kind, crate::tui::transcript::EntryKind::User))
            .map(|e| e.text.clone())
            .collect();
        assert!(copied.contains(&mixed), "copy is the complete message");
        assert!(!copied.contains('›'), "copy never carries the decor");
    }

    /// Rereview ① truncation: a worker id long enough to squeeze the
    /// elapsed OFF the truncated row shows no time — the probe must
    /// not tick for it (Codex audit `long-unselected`: probe ticked
    /// while visible=None). The detail pane shows the wrapped
    /// headline instead — its elapsed cells tick independently.
    #[test]
    fn worker_timer_truncated_elapsed_never_ticks() {
        let base = Instant::now();
        let (shared, install) = fake_clock(base);
        let _ = &shared;
        let mut ui = paper_ui();
        install(&mut ui, base);
        // One short worker (selected, finished) and one with an id so
        // long the truncated list row cannot show its elapsed.
        for id in ["task-a", "audit-0123456789abcdef0123456789abcdef0123456789"] {
            ui.event(crate::worker::WorkerEvent::Queued {
                task_id: id.into(),
                delegation_prompt: "work".into(),
                resumed_from: None,
            });
            ui.event(crate::worker::WorkerEvent::Started {
                task_id: id.into(),
                session_id: "sess".into(),
            });
        }
        if let Some(w) = ui
            .worker_pane
            .workers
            .iter_mut()
            .find(|w| w.track.task_id == "task-a")
        {
            w.active = false;
            w.finished_at = Some(base);
        }
        let long_id = "audit-0123456789abcdef0123456789abcdef0123456789";
        if let Some(w) = ui
            .worker_pane
            .workers
            .iter_mut()
            .find(|w| w.track.task_id == long_id)
        {
            w.started = Some(base - Duration::from_secs(10));
        }
        // Select the SHORT worker: the detail pane is task-a's
        // (finished — no tick); only the truncated list row of the
        // long worker could tick, and it must NOT.
        ui.worker_pane.selected_worker = 0;
        let backend = frame(&mut ui, 160, 44);
        // Sanity: the list row is truncated before the elapsed.
        let row_y = find_row(&backend, 160, 44, "audit-0123456789").expect("long row paints");
        let row = dense(&backend, 160, row_y);
        assert!(
            !row.contains("10秒"),
            "the truncated row shows no elapsed: {row}"
        );
        assert_eq!(
            ui.timer_probe(false),
            None,
            "no visible elapsed anywhere: the probe stays idle"
        );
        // Now select the LONG worker: its detail headline wraps and
        // the elapsed paints there — the tick comes back through the
        // DETAIL cells even though the list row stays truncated.
        ui.worker_pane.selected_worker = 1;
        let backend = frame(&mut ui, 160, 44);
        // The redesign's headline is `{id}  {state}  {elapsed}` —
        // no 耗时 label; the elapsed digits themselves are the proof.
        let detail_visible = (0..44u16).any(|yy| dense(&backend, 160, yy).contains("10秒"));
        assert!(detail_visible, "the detail headline paints its elapsed");
        assert!(
            ui.timer_probe(false).is_some(),
            "the detail headline's elapsed cells tick"
        );
    }

    /// Rereview ① wide-char truncation: CJK worker ids consume two
    /// cells each — the elapsed is squeezed off earlier, and the
    /// recorded range must follow the DISPLAY widths, not chars.
    #[test]
    fn worker_timer_widechar_truncation_uses_display_width() {
        let base = Instant::now();
        let (_shared, install) = fake_clock(base);
        let mut ui = paper_ui();
        install(&mut ui, base);
        let cjk_id = "甲乙丙丁甲乙丙丁甲乙丙丁甲乙丙丁甲乙丙丁甲乙丙丁甲乙丙丁";
        ui.event(crate::worker::WorkerEvent::Queued {
            task_id: cjk_id.into(),
            delegation_prompt: "work".into(),
            resumed_from: None,
        });
        ui.event(crate::worker::WorkerEvent::Started {
            task_id: cjk_id.into(),
            session_id: "sess".into(),
        });
        if let Some(w) = ui
            .worker_pane
            .workers
            .iter_mut()
            .find(|w| w.track.task_id == cjk_id)
        {
            w.started = Some(base - Duration::from_secs(10));
        }
        ui.worker_pane.selected_worker = 0;
        let backend = frame(&mut ui, 160, 44);
        let row_y = find_row(&backend, 160, 44, "甲乙丙丁").expect("cjk row paints");
        let row = dense(&backend, 160, row_y);
        let elapsed_visible = row.contains("10秒");
        let probe = ui.timer_probe(false);
        // The invariant is cell-truthful either way: tick ⟺ elapsed
        // visible on the row OR in the detail pane.
        let detail_visible = (0..44u16).any(|yy| dense(&backend, 160, yy).contains("10秒"));
        assert_eq!(
            probe.is_some(),
            elapsed_visible || detail_visible,
            "wide-char: tick ⟺ elapsed actually visible (row={elapsed_visible} detail={detail_visible})"
        );
    }

    // ================= redesign §6.2-A: grid & layout =================

    /// Display-cell column of the first occurrence of `needle` in a
    /// row string — `str::find` returns BYTE offsets, which lie once
    /// wide glyphs precede the needle.
    fn cell_col(row: &str, needle: &str) -> Option<usize> {
        row.find(needle)
            .map(|byte| unicode_width::UnicodeWidthStr::width(&row[..byte]))
    }

    /// §6.2-A1 grid_alignment_no_sidebar (W=160): every role lands on
    /// its grid column — user `›`/user-band text, answer text, tool
    /// icons, thinking fold, the status row, and the input prompt.
    #[test]
    fn grid_alignment_no_sidebar() {
        let mut ui = paper_ui();
        ui.push_user("hello grid");
        ui.push_answer("answer text");
        let buffer = frame(&mut ui, 160, 40);
        // User echo: the text starts at the text axis col 4.
        let y = find_row(&buffer, 160, 40, "hellogrid").expect("user echo paints");
        let row = row_text(&buffer, 160, y);
        assert_eq!(
            cell_col(&row, "h"),
            Some(4),
            "user text at the text axis col 4: {row:?}"
        );
        // Answer text at col 4 as well.
        let y = find_row(&buffer, 160, 40, "answertext").expect("answer paints");
        let row = row_text(&buffer, 160, y);
        assert_eq!(
            cell_col(&row, "a"),
            Some(4),
            "answer text at the text axis col 4: {row:?}"
        );
        // The input prompt `›` sits in the symbol slot col 2.
        let input_y = find_row(&buffer, 160, 40, "输入消息").expect("placeholder paints");
        let row = row_text(&buffer, 160, input_y);
        assert_eq!(
            cell_col(&row, "›"),
            Some(2),
            "the input prompt sits in the symbol slot: {row:?}"
        );
        // The status row's text starts EXACTLY at col 4.
        let status = row_text(&buffer, 160, 39);
        assert_eq!(
            cell_col(&status, "就"),
            Some(4),
            "the status text starts at col 4: {status:?}"
        );

        // ---- code block + language label at col 4 ----
        let mut ui = paper_ui();
        ui.push_answer("```rust\nfn main() {}\n```\n");
        let buffer = frame(&mut ui, 160, 40);
        let y = find_row(&buffer, 160, 40, "fnmain").expect("code paints");
        let row = row_text(&buffer, 160, y);
        assert_eq!(
            cell_col(&row, "f"),
            Some(4),
            "code body text at col 4: {row:?}"
        );
        let y = find_row(&buffer, 160, 40, "rust").expect("language label paints");
        let row = row_text(&buffer, 160, y);
        assert_eq!(
            cell_col(&row, "r"),
            Some(4),
            "language label at col 4: {row:?}"
        );

        // ---- tool card: ▸ col 2, icon col 4, category col 6 ----
        use crate::tui::transcript::{ToolCard, ToolPhase};
        let mut ui = paper_ui();
        ui.push_tool(ToolCard {
            live: None,
            call_id: "c1".into(),
            name: "file_read".into(),
            args_preview: "src/main.rs".into(),
            args_truncated: false,
            task_id: None,
            phase: ToolPhase::Running,
        });
        let buffer = frame(&mut ui, 160, 40);
        let y = find_row(&buffer, 160, 40, "读取").expect("tool category paints");
        let row = row_text(&buffer, 160, y);
        assert_eq!(
            cell_col(&row, "▸"),
            Some(2),
            "tool fold ▸ at col 2: {row:?}"
        );
        assert_eq!(
            cell_col(&row, "✓")
                .or(cell_col(&row, "◌"))
                .or(cell_col(&row, "✗")),
            None,
            "sanity: no unexpected icon assertion here"
        );
        assert_eq!(
            cell_col(&row, "读"),
            Some(6),
            "tool category at col 6: {row:?}"
        );
        // The tool icon sits at col 4 — the cell two before the category.
        let icon_x = 4u16;
        let icon_sym = buffer.buffer().cell((icon_x, y)).unwrap().symbol();
        assert!(
            !icon_sym.trim().is_empty(),
            "a tool icon paints at col 4: {icon_sym:?}"
        );

        // ---- thinking fold: ▸ at col 2 ----
        let mut ui = paper_ui();
        ui.push_thinking("thinking text", false, false);
        let buffer = frame(&mut ui, 160, 40);
        let y = find_row(&buffer, 160, 40, "思考").expect("thinking fold paints");
        let row = row_text(&buffer, 160, y);
        assert_eq!(
            cell_col(&row, "▸"),
            Some(2),
            "thinking fold ▸ at col 2: {row:?}"
        );

        // ---- status multi-part colors survive: busy "运行中" is
        // fg_secondary while its elapsed is muted (fix ④) ----
        let mut ui = paper_ui();
        ui.busy = true;
        ui.activity_started = std::time::Instant::now();
        let buffer = frame(&mut ui, 160, 40);
        let status_y = 39u16;
        let row = row_text(&buffer, 160, status_y);
        let run_x = cell_col(&row, "运").expect("busy state paints") as u16;
        assert_eq!(
            buffer.buffer().cell((run_x, status_y)).unwrap().fg,
            ui.palette.fg_secondary,
            "运行中 stays fg_secondary"
        );
        // The busy dot sits in the symbol slot col 2.
        assert_eq!(
            buffer.buffer().cell((2, status_y)).unwrap().symbol(),
            "●",
            "the busy dot occupies the symbol slot"
        );
        assert_eq!(
            buffer.buffer().cell((2, status_y)).unwrap().fg,
            ui.palette.accent,
            "the busy dot is accent"
        );
        // The elapsed digits after "运行中" are muted, not secondary.
        let sec_x = cell_col(&row, "秒").map(|c| c as u16);
        if let Some(sec_x) = sec_x {
            assert_eq!(
                buffer.buffer().cell((sec_x, status_y)).unwrap().fg,
                ui.palette.muted,
                "the elapsed seconds stay muted"
            );
        }

        // ---- completion exact row: description column fg_secondary ----
        let mut ui = paper_ui();
        ui.focus = Focus::Input;
        ui.input.composer.insert_str("/theme");
        ui.refresh_completion();
        let buffer = frame(&mut ui, 80, 20);
        let mut found_desc = false;
        for yy in 0..19u16 {
            let row = row_text(&buffer, 80, yy);
            // The popup row — not the input echo line: it carries the
            // description's parenthesis.
            if row.contains("/theme") && row.contains('（') {
                let cmd_x = cell_col(&row, "/theme").expect("command") as u16;
                assert_eq!(
                    buffer.buffer().cell((cmd_x, yy)).unwrap().fg,
                    ui.palette.fg_primary,
                    "the exact command text is fg_primary"
                );
                let desc_x = cell_col(&row, "明").expect("description") as u16;
                assert_eq!(
                    buffer.buffer().cell((desc_x, yy)).unwrap().fg,
                    ui.palette.fg_secondary,
                    "the exact command description is fg_secondary (fix ⑤)"
                );
                found_desc = true;
            }
        }
        assert!(
            found_desc,
            "the exact completion row with its description painted"
        );

        // ---- drawer: ? in the symbol slot, title at the text axis,
        // QuestionFocus hit width == the credential width (fix ⑦) ----
        let mut ui = paper_ui();
        open_drawer(&mut ui);
        let buffer = frame(&mut ui, 100, 30);
        let y = find_row(&buffer, 100, 30, "权限请求").expect("drawer title paints");
        let row = row_text(&buffer, 100, y);
        assert_eq!(
            cell_col(&row, "?"),
            Some(2),
            "the drawer ? marker sits in the symbol slot: {row:?}"
        );
        assert_eq!(
            cell_col(&row, "权"),
            Some(4),
            "the drawer title starts at the text axis: {row:?}"
        );
        // The focus-row hit rect width is the credential width
        // (inner.width − 1), never the full inner width.
        let hit = ui
            .hitmap
            .entries()
            .iter()
            .find(|(_, t)| matches!(t, crate::tui::hitmap::HitTarget::QuestionFocus(_)));
        if let Some((rect, _)) = hit {
            // Drawer area is full width: inner.x = 4, inner.width =
            // W − 5, credential width = inner.width − 1 = W − 6.
            assert_eq!(rect.x, 4, "drawer focus hit x");
            assert_eq!(
                rect.width,
                100u16.saturating_sub(6),
                "the QuestionFocus hit width is the credential width W−6, not inner.width"
            );
        } else {
            panic!("QuestionFocus hit target registered");
        }
    }

    /// §6.2-A2 no_centering_any_width: at every width the answer text
    /// starts at the SAME column (no centering anywhere), and a long
    /// line wraps exactly at the grid's text width T = W − 7.
    #[test]
    fn no_centering_any_width() {
        for width in [80u16, 112, 160, 240] {
            let mut ui = paper_ui();
            ui.push_answer("anchor text");
            let buffer = frame(&mut ui, width, 40);
            let y = find_row(&buffer, width, 40, "anchortext").expect("answer paints");
            let row = row_text(&buffer, width, y);
            assert_eq!(
                cell_col(&row, "a"),
                Some(4),
                "W={width}: text axis is always col 4 — never centered"
            );
        }
        // Wrapping: a long ASCII run breaks exactly at the grid's
        // text width. Answer markdown body width = content_w − 4
        // (decor) and content_w = W − 3 (no sidebar) ⇒ wrap at
        // T = W − 7 cells of body text per visual row.
        for width in [80u16, 112, 160] {
            let mut ui = paper_ui();
            ui.push_answer(&"a".repeat(400));
            let buffer = frame(&mut ui, width, 40);
            let y = find_row(&buffer, width, 40, "aaaa").expect("answer paints");
            let row = row_text(&buffer, width, y);
            let run = row.chars().filter(|c| *c == 'a').count();
            let t = width as usize - 7;
            assert_eq!(
                run, t,
                "W={width}: the first visual row carries exactly T = W−7 body cells"
            );
        }
    }

    /// §6.2-A4 sidebar_right_margin: the sidebar's two rightmost
    /// columns are canvas — W−2 always blank, W−1 carrying only the
    /// detail scrollbar thumb — plus the worker list's exact grid
    /// columns at both tiers.
    #[test]
    fn sidebar_right_margin() {
        // ---- wide: 160×30, side-by-side — seam P=112, sidebar
        // origin O=114: marker 114, icon 116, id 118 ----
        let mut ui = paper_ui();
        ui.event(crate::worker::WorkerEvent::Queued {
            task_id: "w1".into(),
            delegation_prompt: "work".into(),
            resumed_from: None,
        });
        let buffer = frame(&mut ui, 160, 30);
        // W−2 (x=158) is blank everywhere; W−1 (x=159) carries only
        // blanks or the thumb glyph.
        for y in 0..30u16 {
            assert_eq!(
                buffer.buffer().cell((158, y)).unwrap().symbol(),
                " ",
                "W−2 is always blank canvas: y={y}"
            );
            let sym = buffer.buffer().cell((159, y)).unwrap().symbol();
            assert!(
                sym == " " || sym == "┃",
                "W−1 carries only blanks or the scrollbar thumb: {sym:?} at y={y}"
            );
        }
        let wy = find_row(&buffer, 160, 30, "w1").expect("worker row paints");
        let row = row_text(&buffer, 160, wy);
        assert_eq!(
            cell_col(&row, "›"),
            Some(114),
            "wide worker marker at O=114: {row:?}"
        );
        let icon_x = cell_col(&row, "›").unwrap() + 2;
        let icon_sym = buffer.buffer().cell((icon_x as u16, wy)).unwrap().symbol();
        assert_eq!(icon_x, 116, "wide worker icon at O+2=116");
        assert!(!icon_sym.trim().is_empty(), "an icon paints at 116");
        assert_eq!(
            cell_col(&row, "w1"),
            Some(118),
            "wide worker id at O+4=118: {row:?}"
        );

        // ---- narrow: 80×24 worker page — origin O=2: marker 2,
        // icon 4, id 6 ----
        let mut ui = paper_ui();
        ui.event(crate::worker::WorkerEvent::Queued {
            task_id: "w1".into(),
            delegation_prompt: "work".into(),
            resumed_from: None,
        });
        ui.narrow = true;
        ui.show_workers = true;
        ui.sidebar_hidden = false;
        let buffer = frame(&mut ui, 80, 24);
        let wy = find_row(&buffer, 80, 24, "w1").expect("worker row paints");
        let row = row_text(&buffer, 80, wy);
        assert_eq!(
            cell_col(&row, "›"),
            Some(2),
            "narrow worker marker at O=2: {row:?}"
        );
        assert_eq!(
            cell_col(&row, "w1"),
            Some(6),
            "narrow worker id at O+4=6: {row:?}"
        );
    }

    /// §6.2-A3 seam_doubles_as_scrollbar (side-by-side with scrollable
    /// conversation): the seam column is the ONLY vertical line, its
    /// neighbors are blank canvas, the thumb paints `┃` while the rest
    /// paints `│`, and the column hits Scrollbar(Conversation).
    #[test]
    fn seam_doubles_as_scrollbar() {
        let mut ui = paper_ui();
        for n in 0..60 {
            ui.push_answer(format!("content row number {n}").as_str());
        }
        ui.event(crate::worker::WorkerEvent::Queued {
            task_id: "w1".into(),
            delegation_prompt: "work".into(),
            resumed_from: None,
        });
        let buffer = frame(&mut ui, 160, 30);
        // Find the seam: the column with the most vertical-line glyphs.
        let mut seam_x = None;
        for x in 0..160u16 {
            let pipes = (0..30u16)
                .filter(|&y| {
                    let sym = buffer.buffer().cell((x, y)).unwrap().symbol();
                    sym == "│" || sym == "┃"
                })
                .count();
            if pipes >= 5 {
                seam_x = Some(x);
                break;
            }
        }
        let seam = seam_x.expect("the seam column exists");
        // The seam's neighbors are blank canvas.
        for y in 0..20u16 {
            for x in [seam - 1, seam + 1] {
                let sym = buffer.buffer().cell((x, y)).unwrap().symbol();
                assert!(
                    sym != "│" && sym != "┃",
                    "no second vertical line next to the seam at ({x},{y})"
                );
            }
        }
        // Thumb rows paint the heavy glyph, non-thumb rows the plain one.
        let mut heavy = 0;
        let mut plain = 0;
        for y in 0..28u16 {
            match buffer.buffer().cell((seam, y)).unwrap().symbol() {
                "┃" => heavy += 1,
                "│" => plain += 1,
                _ => {}
            }
        }
        assert!(heavy > 0, "the thumb paints heavy rows on the seam");
        assert!(plain > 0, "non-thumb rows keep the plain hairline");
        // The seam column hits the conversation scrollbar.
        assert_eq!(
            ui.hitmap.hit(seam, 5),
            Some(&crate::tui::hitmap::HitTarget::Scrollbar(
                crate::tui::hitmap::Pane::Conversation
            )),
            "the seam is the conversation scrollbar"
        );
        // The immediate neighbors stay blank canvas on every row.
        for y in 0..28u16 {
            for x in [seam - 1, seam + 1] {
                let sym = buffer.buffer().cell((x, y)).unwrap().symbol();
                assert!(
                    sym != "│" && sym != "┃",
                    "no vertical line next to the seam at ({x},{y})"
                );
            }
        }

        // Dragging the seam scrollbar scrolls the conversation:
        // press inside the thumb, drag downward — the position moves.
        use crate::tui::state::ScrollPosition;
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let mut ui = paper_ui();
        for n in 0..60 {
            ui.push_answer(format!("content row number {n}").as_str());
        }
        ui.event(crate::worker::WorkerEvent::Queued {
            task_id: "w1".into(),
            delegation_prompt: "work".into(),
            resumed_from: None,
        });
        let buffer = frame(&mut ui, 160, 30);
        let mut seam = None;
        for x in 0..160u16 {
            let pipes = (0..30u16)
                .filter(|&y| {
                    let sym = buffer.buffer().cell((x, y)).unwrap().symbol();
                    sym == "│" || sym == "┃"
                })
                .count();
            if pipes >= 5 {
                seam = Some(x);
                break;
            }
        }
        let seam = seam.expect("seam exists");
        // The thumb's painted heavy rows locate the press point.
        let thumb_y = (0..28u16)
            .find(|&y| buffer.buffer().cell((seam, y)).unwrap().symbol() == "┃")
            .expect("thumb rows visible");
        let mouse = |ui: &mut Ui, kind, x, y| {
            ui.mouse(MouseEvent {
                kind,
                column: x,
                row: y,
                modifiers: crossterm::event::KeyModifiers::NONE,
            })
        };
        mouse(
            &mut ui,
            MouseEventKind::Down(MouseButton::Left),
            seam,
            thumb_y,
        );
        mouse(
            &mut ui,
            MouseEventKind::Drag(MouseButton::Left),
            seam,
            thumb_y.saturating_sub(6),
        );
        mouse(
            &mut ui,
            MouseEventKind::Up(MouseButton::Left),
            seam,
            thumb_y.saturating_sub(6),
        );
        assert!(
            matches!(ui.transcript.conversation_scroll, ScrollPosition::Offset(_)),
            "dragging the seam scrollbar upward scrolls the conversation: {:?}",
            ui.transcript.conversation_scroll
        );
    }

    /// §6.2-A6 empty state: the invitation paints while the transcript
    /// is empty, disappears after the first entry, and registers no
    /// hit targets over its rows.
    #[test]
    fn empty_state_paints_and_vanishes() {
        let mut ui = paper_ui();
        let buffer = frame(&mut ui, 100, 30);
        let y = find_row(&buffer, 100, 30, "直接输入问题开始");
        assert!(y.is_some(), "the empty-state invitation paints");
        // No hit targets over the invitation rows (pure decoration):
        // the conversation pane target is fine, but nothing else.
        if let Some(y) = y {
            let hit = ui.hitmap.hit(6, y);
            assert!(
                matches!(
                    hit,
                    None | Some(crate::tui::hitmap::HitTarget::Pane(
                        crate::tui::hitmap::Pane::Conversation
                    ))
                ),
                "the empty state registers no targets of its own: {hit:?}"
            );
        }
        // It sits at the text axis and is bottom-anchored.
        let mut ui = paper_ui();
        let buffer = frame(&mut ui, 100, 30);
        let y = find_row(&buffer, 100, 30, "直接输入问题开始").expect("invitation paints");
        let row = row_text(&buffer, 100, y);
        assert_eq!(
            cell_col(&row, "直"),
            Some(4),
            "the invitation starts at the text axis: {row:?}"
        );
        // Bottom-anchored: the invitation row is in the lower half of
        // the conversation pane, near the input surface.
        assert!(y >= 20, "bottom-anchored near the pane bottom: y={y}");
        // Copy extraction never sees it: it is not part of any row.
        assert!(
            ui.transcript.row_index.total == 0,
            "the empty state contributes no transcript rows"
        );
        // Extreme heights never panic.
        for h in [1u16, 2, 4, 5] {
            let mut ui = paper_ui();
            let _ = frame(&mut ui, 100, h);
        }
        // After the first entry it is gone.
        let mut ui = paper_ui();
        ui.push_answer("first answer");
        let buffer = frame(&mut ui, 100, 30);
        assert!(
            find_row(&buffer, 100, 30, "直接输入问题开始").is_none(),
            "the invitation vanishes once content exists"
        );
    }

    /// §6.2-A7 new-content hint: free-reading users see the accent
    /// variant after growth; tail followers never do; scrolling back
    /// to the bottom or jumping clears it in one frame.
    #[test]
    fn new_content_hint_semantics() {
        use crate::tui::state::ScrollPosition;
        let mut ui = paper_ui();
        for n in 0..40 {
            ui.push_answer(format!("row {n}").as_str());
        }
        let _ = frame(&mut ui, 100, 30);
        // Scroll up: free reading. New growth sets the hint.
        ui.scroll_by(-5);
        ui.push_answer("fresh");
        let buffer = frame(&mut ui, 100, 30);
        let y = find_row(&buffer, 100, 30, "↓有新内容");
        assert!(y.is_some(), "new content shows the accent hint");
        if let Some(y) = y {
            let row = row_text(&buffer, 100, y);
            let x = cell_col(&row, "↓").expect("arrow present") as u16;
            assert_eq!(
                buffer.buffer().cell((x, y)).unwrap().fg,
                ui.palette.accent,
                "new content wears the accent"
            );
        }
        // A tail follower never sees the hint.
        let mut ui = paper_ui();
        for n in 0..40 {
            ui.push_answer(format!("row {n}").as_str());
        }
        ui.push_answer("fresh");
        let buffer = frame(&mut ui, 100, 30);
        assert!(
            find_row(&buffer, 100, 30, "↓有新内容").is_none(),
            "tail followers never see the hint"
        );
        // Offset WITHOUT new growth: the muted variant.
        let mut ui = paper_ui();
        for n in 0..40 {
            ui.push_answer(format!("row {n}").as_str());
        }
        let _ = frame(&mut ui, 100, 30);
        ui.scroll_by(-5);
        let buffer = frame(&mut ui, 100, 30);
        let y = find_row(&buffer, 100, 30, "↓回到底部");
        assert!(y.is_some(), "no new content shows the muted hint");
        if let Some(y) = y {
            let row = row_text(&buffer, 100, y);
            let x = cell_col(&row, "↓").expect("arrow present") as u16;
            assert_eq!(
                buffer.buffer().cell((x, y)).unwrap().fg,
                ui.palette.muted,
                "the no-news hint is muted"
            );
        }
        // Positive scrolling consumes the growth note.
        ui.transcript.new_since_scroll = true;
        ui.scroll_by(2);
        assert!(
            !ui.transcript.new_since_scroll,
            "scrolling down consumes the hint"
        );
        // The jump clears both atomically.
        ui.transcript.new_since_scroll = true;
        ui.jump_to_latest();
        assert!(!ui.transcript.new_since_scroll);
        assert!(matches!(
            ui.transcript.conversation_scroll,
            ScrollPosition::Tail
        ));
    }

    /// §6.2-A5 focus_does_not_shift_text: the workers title, the tabs
    /// and the drawer title keep EXACTLY their columns whether or not
    /// the sidebar is focused.
    #[test]
    fn focus_does_not_shift_text() {
        fn positions(ui: &mut Ui) -> (usize, usize) {
            let buffer = frame(ui, 160, 40);
            let wy = find_row(&buffer, 160, 40, "Workers").expect("title paints");
            let wx = cell_col(&row_text(&buffer, 160, wy), "W").expect("W present");
            let ty = find_row(&buffer, 160, 40, "委派").expect("tab paints");
            let tx = cell_col(&row_text(&buffer, 160, ty), "委").expect("委 present");
            (wx, tx)
        }
        let mut ui = paper_ui();
        ui.event(crate::worker::WorkerEvent::Queued {
            task_id: "w1".into(),
            delegation_prompt: "work".into(),
            resumed_from: None,
        });
        ui.focus = Focus::Input;
        let unfocused = positions(&mut ui);
        ui.focus = Focus::WorkerDetails;
        let focused = positions(&mut ui);
        assert_eq!(unfocused, focused, "focus never moves any text");

        // The drawer title keeps its column too — focus only recolors.
        fn drawer_title_x(ui: &mut Ui) -> usize {
            let buffer = frame(ui, 100, 30);
            let y = find_row(&buffer, 100, 30, "权限请求").expect("drawer title");
            cell_col(&row_text(&buffer, 100, y), "权").expect("title text")
        }
        let mut ui = paper_ui();
        open_drawer(&mut ui);
        ui.focus = Focus::Input;
        let before = drawer_title_x(&mut ui);
        ui.focus = Focus::Questions;
        let after = drawer_title_x(&mut ui);
        assert_eq!(before, after, "drawer focus never shifts the title");
        assert_eq!(before, 4, "the drawer title axis is col 4");
    }
}

#[cfg(test)]
mod input_render_tests {
    use crate::tui::state::{Focus, Ui};
    use ratatui::{Terminal, backend::TestBackend};

    fn frame(ui: &mut Ui, width: u16, height: u16) -> ratatui::backend::TestBackend {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| ui.draw(frame)).unwrap();
        terminal.backend().clone()
    }

    fn row_text(buffer: &TestBackend, width: u16, y: u16) -> String {
        (0..width)
            .map(|x| buffer.buffer().cell((x, y)).unwrap().symbol().to_owned())
            .collect()
    }

    /// §11.1-1/2/3 the bottom structure: at H=40 (roomy tier) the
    /// status row is the LAST screen row, the input surface is full
    /// width with vacuum rows above and below the content, and the
    /// geometry is x+2 prompt / x+4 text.
    #[test]
    fn roomy_tier_input_surface_geometry() {
        let mut ui = Ui::new();
        ui.focus = Focus::Input;
        ui.input.composer.insert_str("hello");
        let buffer = frame(&mut ui, 80, 40);
        // The status row is the last row — always.
        let status = row_text(&buffer, 80, 39);
        let dense: String = status.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(dense.contains("就绪"), "status on the last row: {status:?}");
        // Content: `hello` one row above the input surface's bottom
        // padding. The surface is n+pad rows: roomy padding=2 (one
        // above, one below) — content at y=37, pad at y=36/38.
        let content = row_text(&buffer, 80, 37);
        assert!(content.contains("hello"), "content row: {content:?}");
        // The prompt `›` sits at x+2; the text starts at x+4.
        assert_eq!(
            buffer.buffer().cell((2, 37)).unwrap().symbol(),
            "›",
            "prompt at x+2"
        );
        assert_eq!(
            buffer.buffer().cell((4, 37)).unwrap().symbol(),
            "h",
            "text starts at x+4"
        );
        // The vacuum rows are pure spaces across the FULL width.
        for y in [36u16, 38] {
            let row = row_text(&buffer, 80, y);
            assert!(
                row.chars().all(|c| c == ' '),
                "vacuum row {y} is pure spaces: {row:?}"
            );
        }
        // The roomy canvas gap row sits above the surface's top padding.
        let gap = row_text(&buffer, 80, 35);
        assert!(gap.chars().all(|c| c == ' '), "canvas gap: {gap:?}");
        // The input surface is full width: its background reaches the
        // screen edges on the content row (paper tier paints itself).
        let bg = buffer.buffer().cell((0, 37)).unwrap().bg;
        assert_eq!(
            bg, ui.palette.bg_input,
            "x=0 carries the input surface color"
        );
        let bg = buffer.buffer().cell((79, 37)).unwrap().bg;
        assert_eq!(
            bg, ui.palette.bg_input,
            "x=W-1 carries the input surface color"
        );
    }

    /// §11.1-1 the three tiers: standard (H=24..35) drops the canvas
    /// gap; compact (H<24) drops all padding.
    #[test]
    fn tier_padding_differences() {
        let mut ui = Ui::new();
        ui.focus = Focus::Input;
        // H=24 standard: padding above AND below, no canvas gap row.
        let buffer = frame(&mut ui, 80, 24);
        let pad_below = row_text(&buffer, 80, 22);
        assert!(
            pad_below.chars().all(|c| c == ' '),
            "standard bottom padding: {pad_below:?}"
        );
        // The status row is the last row in every tier (wide chars
        // interleave spaces in raw row text).
        let last: String = row_text(&buffer, 80, 23)
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(last.contains("就绪"), "{last}");
        // H=20 compact: NO padding — the input content sits directly
        // above the status row.
        let buffer = frame(&mut ui, 80, 20);
        let content = row_text(&buffer, 80, 18);
        assert!(
            !content.chars().all(|c| c == ' ') || row_text(&buffer, 80, 18).contains('›'),
            "compact has no bottom padding row"
        );
        let last: String = row_text(&buffer, 80, 19)
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(last.contains("就绪"), "status last: {last}");
    }

    /// §2.2 line-count clamping: the tier cap (8/5/3) bounds the
    /// content rows and the cursor row scrolls into view.
    #[test]
    fn input_height_clamps_and_cursor_stays_visible() {
        // Twenty hard lines at H=40 (roomy cap 8): the cursor is at
        // the END of the draft — its row must be visible.
        let mut ui = Ui::new();
        ui.focus = Focus::Input;
        ui.input.composer.insert_str(
            &(0..20)
                .map(|n| format!("line{n}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let buffer = frame(&mut ui, 80, 40);
        let last_visible = (0..40u16).any(|y| row_text(&buffer, 80, y).contains("line19"));
        assert!(last_visible, "the cursor row scrolls into view");
        // The roomy cap: at most 8 content rows — the surface's total
        // height (content + 2 padding + status) is at most 11 rows.
        let content_rows = (0..40u16)
            .filter(|y| row_text(&buffer, 80, *y).contains("line"))
            .count();
        assert!(
            content_rows <= 8,
            "roomy caps at 8 content rows, saw {content_rows}"
        );
    }

    /// §11.1-12: an empty draft shows the new placeholder in
    /// fg_secondary at x+4; paste atoms render as their label.
    #[test]
    fn empty_placeholder_and_atom_label_render() {
        let mut ui = Ui::new();
        ui.focus = Focus::Input;
        let buffer = frame(&mut ui, 80, 20);
        // H=20 compact: content row directly above the status row.
        let row = row_text(&buffer, 80, 18);
        let dense: String = row.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(dense.contains("输入消息"), "placeholder: {row:?}");
        // x+4 start and fg_secondary color.
        assert_eq!(buffer.buffer().cell((4, 18)).unwrap().symbol(), "输");
        assert_eq!(
            buffer.buffer().cell((4, 18)).unwrap().fg,
            ui.palette.fg_secondary,
            "placeholder in fg_secondary"
        );
        let mut ui = Ui::new();
        ui.focus = Focus::Input;
        let six = (1..=6)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        ui.input.composer.paste(&six);
        let buffer = frame(&mut ui, 80, 20);
        let row = row_text(&buffer, 80, 18);
        let dense: String = row.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(dense.contains("[粘贴6行]"), "atom label: {row:?}");
        assert!(
            !row.contains("1\n2"),
            "the content stays hidden behind the atom"
        );
    }

    /// §11.1-15 the explicit fg+bg invariant: in the paper canvas
    /// every cell of a frame carries a non-Reset background; dark
    /// frames invert the rule (bg Reset everywhere).
    #[test]
    fn paper_frame_has_no_reset_backgrounds() {
        use crate::tui::theme::{ColorDepth, Palette, ThemeMode};
        let mut ui = Ui::new();
        ui.focus = Focus::Input;
        ui.palette = Palette::resolve(ThemeMode::Light, ColorDepth::TrueColor);
        ui.push_answer("回答文本");
        ui.input.composer.insert_str("draft");
        let buffer = frame(&mut ui, 80, 24);
        let mut reset_cells = 0;
        for y in 0..24u16 {
            for x in 0..80u16 {
                let cell = buffer.buffer().cell((x, y)).unwrap();
                if cell.bg == ratatui::style::Color::Reset {
                    // Continuation cells of double-width characters are
                    // the ONLY exemption (§3.2-4): the cell before them
                    // must hold the wide glyph.
                    let prev_wide = x > 0 && {
                        let prev = buffer.buffer().cell((x - 1, y)).unwrap();
                        unicode_width::UnicodeWidthStr::width(prev.symbol()) == 2
                    };
                    if !prev_wide {
                        reset_cells += 1;
                    }
                }
            }
        }
        assert_eq!(reset_cells, 0, "paper frame must paint every cell's bg");
    }
}

#[cfg(test)]
mod selection_cell_tests {
    //! Review round-2 precise assertions: wide-grapheme half-cell drag
    //! endpoints must highlight exactly the cells the copy extraction
    //! takes — whole graphemes at both ends — and the copied string
    //! must be those graphemes verbatim.
    use crate::tui::mouse::{MouseOutcome, selection_text};
    use crate::tui::state::{Focus, Ui};
    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn frame(ui: &mut Ui, width: u16, height: u16) -> TestBackend {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| ui.draw(frame)).unwrap();
        terminal.backend().clone()
    }

    fn mouse(ui: &mut Ui, kind: MouseEventKind, x: u16, y: u16) -> MouseOutcome {
        ui.mouse(MouseEvent {
            kind,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        })
    }

    /// Rows of the rendered buffer containing `needle`, as `(y, x)`.
    fn find_row(backend: &TestBackend, needle: &str) -> Option<(u16, u16)> {
        let area = backend.buffer().area().clone();
        for y in area.y..area.y + area.height {
            let mut line = String::new();
            for x in area.x..area.x + area.width {
                if let Some(cell) = backend.buffer().cell((x, y)) {
                    line.push_str(cell.symbol());
                }
            }
            if let Some(byte) = line.find(needle) {
                let col = line[..byte].chars().count() as u16;
                return Some((y, area.x + col));
            }
        }
        None
    }

    fn reversed(backend: &TestBackend, x: u16, y: u16) -> bool {
        backend
            .buffer()
            .cell((x, y))
            .is_some_and(|c| c.modifier.contains(ratatui::style::Modifier::REVERSED))
    }

    /// Press inside the RIGHT half of the leading wide grapheme, drag
    /// within the same row: the highlight paints the grapheme's FIRST
    /// cell too, and the copy carries the whole grapheme — highlight
    /// and copy describe the same grapheme set (review round-2).
    #[test]
    fn wide_grapheme_half_cell_drag_matches_copy_exactly() {
        let mut ui = Ui::new();
        ui.focus = Focus::Conversation;
        ui.push_answer("甲乙丙丁甲乙丙丁");
        let width = 60u16;
        let height = 20u16;
        let backend = frame(&mut ui, width, height);
        let (row_y, first_x) = find_row(&backend, "甲").expect("the CJK row is on screen");
        // `first_x` is the first cell of 甲; its right half is +1.
        mouse(
            &mut ui,
            MouseEventKind::Down(MouseButton::Left),
            first_x + 1,
            row_y,
        );
        mouse(
            &mut ui,
            MouseEventKind::Drag(MouseButton::Left),
            first_x + 3,
            row_y,
        );
        let backend = frame(&mut ui, width, height);
        assert!(
            reversed(&backend, first_x, row_y),
            "the FIRST cell of the wide grapheme highlights when the press is in its right half —              the terminal renders the whole glyph with this cell's SGR, so reversing it IS the              visible whole-grapheme highlight (continuation cells are reset implementation detail)"
        );
        // The NEXT grapheme's first cell also highlights: the drag end
        // at +3 lands inside 乙, whose whole glyph must join.
        assert!(
            reversed(&backend, first_x + 2, row_y),
            "the grapheme the drag ends inside is fully highlighted"
        );
        let outcome = mouse(
            &mut ui,
            MouseEventKind::Up(MouseButton::Left),
            first_x + 3,
            row_y,
        );
        if let MouseOutcome::Copy(selection) = outcome {
            let copied = selection_text(&ui, &selection);
            assert!(
                copied.starts_with('甲'),
                "copy carries the whole first grapheme, got {copied:?}"
            );
        } else {
            panic!("the drag copies a selection");
        }
    }

    /// Cross-row drag over soft-wrapped CJK: the copy joins rows and
    /// contains only whole graphemes — never a torn fragment.
    #[test]
    fn cross_softwrap_wide_copy_has_no_torn_graphemes() {
        let mut ui = Ui::new();
        ui.focus = Focus::Conversation;
        ui.push_answer("甲乙丙丁甲乙丙丁甲乙丙丁甲乙丙丁甲乙丙丁");
        let width = 30u16;
        let height = 24u16;
        let backend = frame(&mut ui, width, height);
        let (row_y, first_x) = find_row(&backend, "甲").expect("the CJK row is on screen");
        mouse(
            &mut ui,
            MouseEventKind::Down(MouseButton::Left),
            first_x + 1,
            row_y,
        );
        // Replicate the PTY sequence exactly: intermediate drags along
        // row0, the final drag and release land on row1 at content
        // column 0 — screen x = inner.x + decor 3 = 4 (the redesign's
        // three-cell answer decor).
        for step in 1..=3u16 {
            mouse(
                &mut ui,
                MouseEventKind::Drag(MouseButton::Left),
                first_x + 1 + step,
                row_y,
            );
        }
        mouse(
            &mut ui,
            MouseEventKind::Drag(MouseButton::Left),
            2,
            row_y + 1,
        );
        let backend = frame(&mut ui, width, height);
        let row0_reversed = (0..width).filter(|&x| reversed(&backend, x, row_y)).count();
        let row1_reversed = (0..width)
            .filter(|&x| reversed(&backend, x, row_y + 1))
            .count();
        assert!(
            row0_reversed >= 2,
            "first row highlight covers whole cells: {row0_reversed}"
        );
        assert!(
            row1_reversed >= 1,
            "second row highlighted: {row1_reversed}"
        );
        // The first wide grapheme's first cell is part of the highlight.
        assert!(
            reversed(&backend, first_x, row_y),
            "leading wide grapheme fully highlighted"
        );
        let outcome = mouse(&mut ui, MouseEventKind::Up(MouseButton::Left), 2, row_y + 1);
        if let MouseOutcome::Copy(selection) = outcome {
            let copied = selection_text(&ui, &selection);
            // EXACT expectation re-derived from the redesign grid at
            // width 30: the text axis is col 4 and the markdown body
            // wraps at content_w − 4 − decor — measured 11 wide
            // graphemes on row 0. Pressing in 甲's right half copies
            // all 11 row-0 graphemes whole; the release at content
            // column 0 of row 1 adds the first row-1 grapheme.
            // Exact copy: 12 graphemes.
            let expected = "甲乙丙丁甲乙丙丁甲乙丙丁";
            assert_eq!(
                copied, expected,
                "cell-exact copy at width 30 — no tolerance, exact grapheme string"
            );
        } else {
            panic!("the cross-row drag copies");
        }
    }
}

#[cfg(test)]
mod verdict_presentation_tests {
    //! Round-7 blocker regression: a stop verdict counts as presented
    //! ONLY when its own notice entry was actually inside the painted
    //! viewport — complete and uncovered. The settlement never guesses
    //! "at bottom", never moves the user's scroll and is per request:
    //! a visible verdict settles while a scrolled-out one stays
    //! unpainted for the disconnect report.
    use crate::tui::state::{ScrollPosition, Ui};
    use crate::tui::transcript::NoticeLevel;
    use ratatui::{Terminal, backend::TestBackend};

    fn draw(ui: &mut Ui, width: u16, height: u16) {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| ui.draw(frame)).unwrap();
    }

    fn fill_screen(ui: &mut Ui, rows: usize) {
        for n in 0..rows {
            ui.push_answer(&format!("Paragraph {n} filler line of conversation"));
        }
    }

    /// A verdict at the very bottom of a tall screen is fully visible
    /// in the drawn frame — it settles and is never re-reported.
    #[test]
    fn verdict_visible_at_bottom_settles() {
        let mut ui = Ui::new();
        fill_screen(&mut ui, 8);
        let index = ui.push_notice(
            NoticeLevel::Info,
            "host，停止请求被服务端拒绝（轮次 r:1）：NOPE",
        );
        let entry_id = ui.transcript.history[index].id;
        ui.stop_verdicts_unpainted.insert(42, entry_id);
        draw(&mut ui, 120, 30);
        ui.settle_painted_verdicts();
        assert!(
            ui.stop_verdicts_unpainted.is_empty(),
            "a fully visible verdict settles"
        );
        assert!(ui.stop_verdicts_presented.contains(&42));
    }

    /// The same verdict scrolled out of the viewport (the user reads
    /// old messages) is NOT presented — it stays unpainted for the
    /// exit report. The old buggy full-drain would have settled it on
    /// any successful frame.
    #[test]
    fn verdict_scrolled_out_of_viewport_never_settles() {
        let mut ui = Ui::new();
        fill_screen(&mut ui, 40);
        let index = ui.push_notice(
            NoticeLevel::Info,
            "host，停止请求被服务端拒绝（轮次 r:1）：NOPE",
        );
        let entry_id = ui.transcript.history[index].id;
        ui.stop_verdicts_unpainted.insert(42, entry_id);
        // The user pages up several screens and stays there.
        ui.transcript.conversation_scroll = ScrollPosition::Offset(2);
        draw(&mut ui, 120, 30);
        ui.settle_painted_verdicts();
        assert!(
            ui.stop_verdicts_unpainted.contains_key(&42),
            "a scrolled-out verdict must NOT count as presented"
        );
        assert!(ui.stop_verdicts_presented.is_empty());
    }

    /// Two pending verdicts settle independently: the one still inside
    /// the viewport counts as presented, the scrolled-out one stays
    /// unpainted — the mixed known/unknown disconnect combination.
    #[test]
    fn multiple_verdicts_settle_independently() {
        let mut ui = Ui::new();
        fill_screen(&mut ui, 8);
        // r:1's verdict lands high up in the transcript…
        let first = ui.push_notice(
            NoticeLevel::Info,
            "host，停止请求已发出，服务端已受理（轮次 r:1）",
        );
        // …then a screenful of newer content pushes it out…
        fill_screen(&mut ui, 40);
        // …and r:2's verdict lands at the bottom.
        let second = ui.push_notice(
            NoticeLevel::Info,
            "host，停止请求被服务端拒绝（轮次 r:2）：REFUSED",
        );
        ui.stop_verdicts_unpainted
            .insert(7, ui.transcript.history[first].id);
        ui.stop_verdicts_unpainted
            .insert(8, ui.transcript.history[second].id);
        // The user reads the TOP of the transcript: the old verdict is
        // visible, the newest one below the fold.
        ui.transcript.conversation_scroll = ScrollPosition::Offset(0);
        draw(&mut ui, 120, 30);
        ui.settle_painted_verdicts();
        assert!(
            ui.stop_verdicts_presented.contains(&7),
            "the visible old verdict settles"
        );
        assert!(
            ui.stop_verdicts_unpainted.contains_key(&8),
            "the below-the-fold verdict stays unpainted"
        );
        assert!(!ui.stop_verdicts_presented.contains(&8));
    }

    /// A soft-wrapped verdict whose last row is below the fold is only
    /// HALF visible — uncertainty means it is never presented, even
    /// though part of it demonstrably painted.
    #[test]
    fn partially_visible_wrapped_verdict_stays_unpainted() {
        let mut ui = Ui::new();
        fill_screen(&mut ui, 20);
        // A notice long enough to soft-wrap over several rows at 120
        // columns, pushed so that only its first rows fit the viewport.
        let long = format!(
            "host，停止请求已发出，服务端已受理（轮次 r:1）：{}",
            "worker Alpha 取消失败：".repeat(12)
        );
        let index = ui.push_notice(NoticeLevel::Info, long);
        ui.stop_verdicts_unpainted
            .insert(9, ui.transcript.history[index].id);
        let entry_id = ui.transcript.history[index].id;
        // Find the scroll offset where the notice is PARTLY inside the
        // viewport: some layout rows painted, at least one missing.
        let mut partial = false;
        for offset in 0..20 {
            ui.transcript.conversation_scroll = ScrollPosition::Offset(offset);
            draw(&mut ui, 120, 30);
            let painted = ui.frame_entry_rows.get(&entry_id);
            let rows = ui.transcript.row_index.ids.get(&entry_id).and_then(|&i| {
                ui.transcript.history[i]
                    .layout
                    .as_ref()
                    .map(|l| l.rows.len())
            });
            if let (Some(painted), Some(total)) = (painted, rows)
                && !painted.is_empty()
                && painted.len() < total
            {
                partial = true;
                break;
            }
        }
        assert!(partial, "the scenario found a partly-visible frame");
        ui.settle_painted_verdicts();
        assert!(
            ui.stop_verdicts_unpainted.contains_key(&9),
            "a half-visible verdict is never presented"
        );
    }

    /// The jump-to-bottom hint paints over the bottom conversation
    /// row: a verdict whose rows intersect it is not evidence of
    /// reading — it stays unpainted even though every row painted.
    #[test]
    fn verdict_under_jump_hint_stays_unpainted() {
        let mut ui = Ui::new();
        fill_screen(&mut ui, 26);
        // A verdict line wide enough to reach the hint's columns.
        let wide = format!(
            "host，停止请求被服务端拒绝（轮次 r:1）：{}",
            "理由详尽说明".repeat(15)
        );
        let index = ui.push_notice(NoticeLevel::Info, wide);
        // Newer content after the verdict lets it sit at the bottom
        // row of the viewport while the user is still scrolled up.
        fill_screen(&mut ui, 4);
        ui.stop_verdicts_unpainted
            .insert(10, ui.transcript.history[index].id);
        // Find the scroll offset where a painted verdict row intersects
        // the jump-to-bottom hint's own rectangle.
        let entry_id = ui.transcript.history[index].id;
        let mut covered = false;
        for offset in 0..38 {
            ui.transcript.conversation_scroll = ScrollPosition::Offset(offset);
            draw(&mut ui, 120, 30);
            let Some(painted) = ui.frame_entry_rows.get(&entry_id) else {
                continue;
            };
            let hit = painted.iter().any(|(_, y, xs, xe)| {
                ui.frame_occlusions
                    .iter()
                    .any(|rect| rect.y == *y && rect.x < *xe && rect.x + rect.width > *xs)
            });
            if hit {
                covered = true;
                break;
            }
        }
        assert!(covered, "the scenario found a hint-covered frame");
        ui.settle_painted_verdicts();
        assert!(
            ui.stop_verdicts_unpainted.contains_key(&10),
            "a hint-covered verdict is never presented"
        );
    }
}

#[cfg(test)]
mod overlay_occlusion_tests {
    //! Round-8 blocker regression: a MULTI-ROW overlay (the `/help`
    //! page) covers conversation rows far below its first row. The
    //! settlement must treat occlusion as a true rectangle
    //! intersection, so a verdict hidden behind the help page is never
    //! presented — and once the page closes, the same verdict settles.
    use crate::tui::overlay::Overlay;
    use crate::tui::state::Ui;
    use crate::tui::transcript::NoticeLevel;
    use ratatui::{Terminal, backend::TestBackend};

    fn draw(ui: &mut Ui, width: u16, height: u16) {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| ui.draw(frame)).unwrap();
    }

    #[test]
    fn verdict_beneath_multiline_help_overlay_stays_unpainted_until_closed() {
        let mut ui = Ui::new();
        for n in 0..8 {
            ui.push_answer(&format!("Paragraph {n} filler"));
        }
        let index = ui.push_notice(
            NoticeLevel::Info,
            "host，停止请求被服务端拒绝（轮次 r:1）：DENIED-VIEW",
        );
        let entry_id = ui.transcript.history[index].id;
        ui.stop_verdicts_unpainted.insert(42, entry_id);

        // Fully visible with no overlay: settles, as the baseline.
        draw(&mut ui, 80, 20);
        ui.settle_painted_verdicts();
        assert!(
            ui.stop_verdicts_presented.contains(&42),
            "uncovered verdict settles"
        );

        // Reset the bookkeeping to replay the exact same verdict with
        // the help page open — the regression scenario.
        ui.stop_verdicts_presented.clear();
        ui.stop_verdicts_unpainted.insert(42, entry_id);
        ui.open_overlay(Overlay::Help { scroll: 0 });
        draw(&mut ui, 80, 20);
        // The help page is a MULTI-ROW overlay: its registered
        // occlusion spans more than one screen row, and the verdict's
        // rows painted inside it.
        let occlusion_height = ui
            .frame_occlusions
            .iter()
            .map(|rect| rect.height)
            .max()
            .unwrap_or(0);
        assert!(
            occlusion_height > 5,
            "the help overlay occlusion is multi-row, got height {occlusion_height}"
        );
        let painted = ui
            .frame_entry_rows
            .get(&entry_id)
            .expect("the verdict entry painted beneath the overlay");
        let deepest = painted
            .iter()
            .map(|(_, y, _, _)| *y)
            .max()
            .expect("rows recorded");
        let covering = ui
            .frame_occlusions
            .iter()
            .find(|rect| rect.height > 5)
            .expect("the overlay occlusion");
        assert!(
            deepest > covering.y,
            "the verdict rows extend BELOW the occlusion's first row — the exact regression branch"
        );
        ui.settle_painted_verdicts();
        assert!(
            ui.stop_verdicts_unpainted.contains_key(&42),
            "a verdict behind the help page is NOT presented"
        );
        assert!(!ui.stop_verdicts_presented.contains(&42));

        // Close the help page: the same verdict becomes fully visible
        // and settles — the user genuinely saw it.
        ui.overlay = None;
        draw(&mut ui, 80, 20);
        ui.settle_painted_verdicts();
        assert!(
            ui.stop_verdicts_presented.contains(&42),
            "after closing the overlay the visible verdict settles"
        );
    }
}

#[cfg(test)]
mod popup_occlusion_tests {
    //! A completion popup occludes only the rows it covers: verdicts
    //! outside its rectangle still settle, covered ones never do.
    use crate::tui::state::Ui;
    use crate::tui::transcript::NoticeLevel;
    use ratatui::{Terminal, backend::TestBackend};

    fn draw(ui: &mut Ui, width: u16, height: u16) -> ratatui::backend::TestBackend {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| ui.draw(frame)).unwrap();
        terminal.backend().clone()
    }

    #[test]
    fn popup_only_blocks_rows_it_covers() {
        let mut ui = Ui::new();
        for n in 0..4 {
            ui.push_answer(&format!("Paragraph {n} filler"));
        }
        let index = ui.push_notice(
            NoticeLevel::Info,
            "host，停止请求已发出但服务端未接受（轮次 r:1）：DENIED-VIEW",
        );
        let entry_id = ui.transcript.history[index].id;
        ui.stop_verdicts_unpainted.insert(42, entry_id);
        // Completion popup open (like typing `/`)
        ui.input.completion = Some(crate::tui::composer::CompletionView {
            kind: crate::tui::composer::CompletionKind::Slash,
            trigger_byte: 0,
            filter: String::new(),
            candidates: vec!["/help".into(), "/stop".into()],
            exact_command: None,
        });
        draw(&mut ui, 80, 20);
        ui.settle_painted_verdicts();
        assert!(
            ui.stop_verdicts_presented.contains(&42),
            "verdict rows ending above the popup still settle — a popup only blocks rows it covers"
        );

        // Cover the verdict row manually: partial coverage means
        // uncertainty — the verdict stays unpainted for the exit report.
        ui.stop_verdicts_presented.clear();
        ui.stop_verdicts_unpainted.insert(42, entry_id);
        draw(&mut ui, 80, 20);
        let row_y = ui.frame_entry_rows[&entry_id][0].1;
        ui.frame_occlusions.push(ratatui::layout::Rect {
            x: 0,
            y: row_y,
            width: 8,
            height: 1,
        });
        ui.settle_painted_verdicts();
        assert!(
            ui.stop_verdicts_unpainted.contains_key(&42),
            "a covered verdict row is never presented"
        );
    }
}
