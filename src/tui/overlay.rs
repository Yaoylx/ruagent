//! The overlays (plan §5.3.5): `/help` and `/context` content panels
//! plus the model/effort selection popups moved out of `render.rs`.
//! An overlay is modal for its own keys, closes on Esc, and the focus
//! returns to wherever it was before it opened.

use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Clear, Paragraph},
};

use super::hitmap::{HitMap, HitTarget, Pane};
use super::state::{EffortSelectionState, ModelSelectionState, Ui, sanitize};

/// The overlay panel kinds. `/context` keeps the rendered view, the
/// raw report JSON and the map text; `show_raw` toggles between the
/// human view and the exact JSON.
#[derive(Clone)]
pub(crate) enum Overlay {
    Help {
        scroll: usize,
    },
    Context {
        view: String,
        status: String,
        raw: String,
        show_raw: bool,
        scroll: usize,
    },
}

/// The help text: every command of §6.2 plus the key table of §5.6 —
/// `help_overlay_lists_every_command` greps this exact content.
pub(super) fn help_text() -> String {
    "\
命令
  exit、/exit           退出（client 只断开，后台会话继续）
  /stop                 停止当前任务
  /memory [sub]         记忆命令（/memory dream 发起做梦）
  /context              上下文占用浮层（j 切换视图，c 复制）
  /effort               思考强度选择（/effort <x> 只提示用法）
  /help                 本帮助
  /model [provider id]  切换模型（隐藏记录需二次确认）
  /clear                清空对话与待办
  /undo                 撤回上一轮，文字回到输入框
  /history              按持久化上下文重放历史
  /trace <turn_id>      读取轮次事件（或 /trace <run_id> <turn_id>）
  /worker …             worker 管理（help/run/inspect/command/config/import/recover）
                        运行中：cancel，steer，follow-up，answer，select，dismiss
  /theme [auto|light|dark|terminal]  主题；terminal 保留终端原生背景
                        与透明度（ANSI 自适应）；手动写 [tui] theme 持久化
  /mouse [on|off]       鼠标开关；关闭后立即恢复终端原生选择
  /copy [code|N]        复制最近答案原文（code 复制最后一个代码块，N 倒数第 N 条）

鼠标
  滚轮滚动光标所在面板；拖选高亮，松开即复制（tmux 需 set-clipboard on）
  单击折叠工具/思考卡、『还有 N 行』、worker 行、标签、详情条目、提问选项
  点击底部『↓ 有新内容』跳回末尾；选择内容变化或滚动后自动失效
  浏览焦点下 v 进入键盘选区、再按 v 落锚：方向键扩选，y/Enter 复制，Esc 退出
  拖选越界时面板自动滚动；选区不跨越面板边界

按键
  Enter 发送   Shift/Alt/Ctrl+Enter、Ctrl+J 换行   ↑↓ 移动/翻历史
  Ctrl+A/E/K/U/W   Alt+B/F   Ctrl+G 外部编辑器（取 $VISUAL 再 $EDITOR，
    按 POSIX 引号拆分、不经 shell；管道和变量展开不支持）
  Tab/Shift+Tab 循环焦点   PgUp/PgDn 翻页滚动（焦点不动）   Home/End 两端
  Ctrl+B 侧栏开关（tmux 默认前缀同为 Ctrl+B）
  Ctrl+Q 提问抽屉   Ctrl+D 取消提问/删除/空闲退出   Esc 逐层收起
  Ctrl+O 展开全部工具输出   Ctrl+T 展开全部思考   Ctrl+L 回到底部
  ←/→、Alt+[/] 切换详情标签；Enter 折叠高亮条目，n/p 移动高亮
  可打印字符在浏览焦点下直接落回输入框
  提问抽屉内：↑↓/数字 选择选项   Enter 提交   PgUp/PgDn 切换问题
    权限页不预选任何选项；Pi 文本页 Enter 提交、Shift+Enter 换行

Esc 与 Ctrl+C
  Esc 永不退出、永不停止任务：逐层收起抽屉/浮层/补全/选区/焦点/草稿
  Ctrl+C 第一次停止当前任务，第二次强制退出（client 为断开连接，
    会话在后台继续）；空闲时第一次即退出
  选择可用终端原生选择：鼠标开启时按住 Shift（macOS 部分终端为 Option/Fn）拖选

主题自动判定
  优先 [tui] theme 配置；auto 时读 COLORFGBG 判断明暗；无线索且颜色
  深度 ≥256 时默认浅色（画布自绘底色，无需猜终端背景），仅 16 色
  终端走 ANSI 自适应回退；不做任何主动查询"
        .to_owned()
}

/// Fills a rect with an explicit fg+bg pair — the shared raised-surface
/// primitive (§3.2/§6.4). Outside the paper canvas `face` is Reset and
/// the fill leaves cells untouched (dark never self-paints).
pub(super) fn fill_surface(
    buffer: &mut ratatui::buffer::Buffer,
    rect: Rect,
    fg: ratatui::style::Color,
    bg: ratatui::style::Color,
    paper: bool,
) {
    if !paper {
        return;
    }
    let fill = Style::default().fg(fg).bg(bg);
    for row in rect.y..(rect.y + rect.height) {
        for col in rect.x..(rect.x + rect.width) {
            if let Some(cell) = buffer.cell_mut((col, row)) {
                cell.set_style(fill);
            }
        }
    }
}

impl Overlay {
    /// `/help` names every command of §6.2 — the test asserts each.
    pub(crate) fn help() -> Self {
        Self::Help { scroll: 0 }
    }

    pub(crate) fn context(view: String, status: String, raw: String) -> Self {
        Self::Context {
            view,
            status,
            raw,
            show_raw: false,
            scroll: 0,
        }
    }

    pub(crate) fn lines(&self) -> Vec<String> {
        match self {
            Overlay::Help { .. } => help_text().lines().map(str::to_owned).collect(),
            Overlay::Context {
                view,
                status,
                raw,
                show_raw,
                ..
            } => {
                if *show_raw {
                    raw.lines().map(str::to_owned).collect()
                } else {
                    let mut lines = Vec::new();
                    lines.push(format!("状态：{status}"));
                    lines.push(String::new());
                    lines.extend(view.lines().map(str::to_owned));
                    lines
                }
            }
        }
    }

    fn total(&self) -> usize {
        self.lines().len()
    }

    pub(crate) fn scroll_mut(&mut self) -> &mut usize {
        match self {
            Overlay::Help { scroll } => scroll,
            Overlay::Context { scroll, .. } => scroll,
        }
    }
}

impl Ui {
    /// Scrolls the open overlay; a no-op when none is open.
    pub(super) fn scroll_overlay(&mut self, delta: isize) {
        let Some(overlay) = self.overlay.as_mut() else {
            return;
        };
        let total = overlay.total();
        let scroll = overlay.scroll_mut();
        let max = total.saturating_sub(4);
        if delta < 0 {
            *scroll = scroll.saturating_sub(delta.unsigned_abs());
        } else {
            *scroll = (*scroll + delta as usize).min(max);
        }
    }

    /// Closes the overlay and restores the pre-layer focus (plan
    /// §5.3.5). Returns whether one was open.
    pub(super) fn close_overlay(&mut self) -> bool {
        if self.overlay.take().is_some() {
            if let Some(focus) = self.focus_before_layer.take() {
                self.focus = focus;
            }
            true
        } else {
            false
        }
    }

    /// Opens an overlay, remembering the focus it borrowed.
    pub(super) fn open_overlay(&mut self, overlay: Overlay) {
        if self.overlay.is_none() {
            self.focus_before_layer = Some(self.focus);
        }
        self.overlay = Some(overlay);
    }

    /// The centered overlay frame shared by help/context: width
    /// `min(screen − 4, 84)`, vertically centered (plan §5.3.5).
    pub(super) fn render_overlay(&mut self, f: &mut Frame, screen: Rect, hitmap: &mut HitMap) {
        let Some(overlay) = self.overlay.clone() else {
            return;
        };
        // The status row is the screen's last row — ALWAYS, overlay or
        // not (§7). The popup never covers it: at 2 rows it collapses
        // to its title line above the status instead of painting the
        // status over (Codex rereview defect ⑦ repro: the 80×2 help
        // overlay hid the status row entirely).
        let screen = Rect {
            height: screen.height.saturating_sub(1),
            ..screen
        };
        if screen.height == 0 {
            return;
        }
        // A tiny screen can be SMALLER than any of the minimums — the
        // popup must never exceed the screen rect or ratatui panics
        // indexing outside the buffer (Codex A1 repro: 2-row pty).
        let width = screen
            .width
            .saturating_sub(4)
            .min(84)
            .max(10)
            .min(screen.width);
        let lines = overlay.lines();
        let content = lines.len() as u16 + 2;
        let height = content
            .min(screen.height.saturating_sub(2))
            .max(3)
            .min(screen.height);
        let popup = Rect {
            x: screen.x + screen.width.saturating_sub(width) / 2,
            y: screen.y + screen.height.saturating_sub(height) / 2,
            width,
            height,
        };
        if popup.width == 0 || popup.height == 0 {
            return;
        }
        f.render_widget(Clear, popup);
        self.frame_geo_occlusions.push(popup);
        hitmap.push(popup, HitTarget::Pane(Pane::Overlay));
        // Raised surface, no border frame (§6.4): after Clear the
        // plane repaints EVERY one of its cells — the terminal default
        // background may never show through (§3.2 invariant 3).
        let paper = self.palette.self_painted();
        let face = self.palette.bg_surface;
        fill_surface(
            f.buffer_mut(),
            popup,
            self.palette.fg_secondary,
            face,
            paper,
        );
        let title = match &overlay {
            Overlay::Help { .. } => "帮助，Esc 关闭".to_owned(),
            Overlay::Context { show_raw, .. } => {
                if *show_raw {
                    "上下文，j 切换视图，c 复制，Esc 关闭".to_owned()
                } else {
                    "上下文，j 切换视图，c 复制，Esc 关闭".to_owned()
                }
            }
        };
        // One-cell inner padding replaces the frame.
        let inner = Rect {
            x: popup.x + 1,
            y: popup.y,
            width: popup.width.saturating_sub(2),
            height: popup.height,
        };
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        f.buffer_mut().set_stringn(
            inner.x,
            inner.y,
            title,
            inner.width as usize,
            Style::default()
                .fg(self.palette.fg_primary)
                .add_modifier(Modifier::BOLD),
        );
        let inner = Rect {
            y: inner.y + 1,
            height: inner.height.saturating_sub(1),
            ..inner
        };
        if inner.height == 0 {
            return;
        }
        let scroll = match &overlay {
            Overlay::Help { scroll } => *scroll,
            Overlay::Context { scroll, .. } => *scroll,
        };
        let buffer = f.buffer_mut();
        let visible = inner.height as usize;
        for (n, line) in lines.iter().skip(scroll).take(visible).enumerate() {
            let style = if n == 0 && matches!(overlay, Overlay::Context { .. }) {
                Style::default().fg(self.palette.accent)
            } else if line.starts_with("命令")
                || line.starts_with("按键")
                || line.starts_with("两次")
                || line.starts_with("主题")
            {
                Style::default()
                    .fg(self.palette.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            buffer.set_stringn(
                inner.x,
                inner.y + n as u16,
                sanitize(line),
                inner.width as usize,
                style,
            );
        }
    }

    /// The model selection popup (moved from `render.rs`, Chinese
    /// text): pending confirmation shows the REAL hidden counts and
    /// `Enter 确认 · Esc 取消` (plan §5.3.5).
    pub(super) fn render_model_selection(
        &mut self,
        f: &mut Frame,
        area: Rect,
        selection: &ModelSelectionState,
        armed: Option<&super::state::ConfirmArm>,
    ) {
        let width = area.width.min(72).max(1).min(area.width);
        let height = area
            .height
            .min(if armed.is_some() { 11 } else { 15 })
            .max(1)
            .min(area.height);
        let popup = Rect {
            x: area.x + area.width.saturating_sub(width) / 2,
            y: area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        };
        f.render_widget(Clear, popup);
        self.frame_geo_occlusions.push(popup);
        let paper = self.palette.self_painted();
        let face = self.palette.bg_surface;
        fill_surface(
            f.buffer_mut(),
            popup,
            self.palette.fg_secondary,
            face,
            paper,
        );
        let current = &self.status_line.current_model;
        let mut lines = vec![Line::from(format!("当前模型：{current}")), Line::from("")];
        if let Some(impact) = armed {
            if let Some(option) = selection.options.get(selection.selected_index) {
                lines.push(Line::from(format!(
                    "切换到：{}/{}",
                    option.provider_id, option.model_id
                )));
            }
            lines.push(Line::from(""));
            lines.push(Line::styled(
                "警告：",
                Style::default().fg(self.palette.warning),
            ));
            if impact.impact.hidden_thinking > 0 {
                lines.push(Line::from(format!(
                    "  将隐藏 {} 条 thinking 记录",
                    impact.impact.hidden_thinking
                )));
            }
            if impact.impact.hidden_reasoning > 0 {
                lines.push(Line::from(format!(
                    "  将隐藏 {} 条 reasoning 记录",
                    impact.impact.hidden_reasoning
                )));
            }
            lines.push(Line::from("  切回时原始记录仍然可用"));
            lines.push(Line::from("Enter 确认   Esc 取消"));
        } else {
            let visible_options =
                ((height.saturating_sub(2) as usize).saturating_sub(3) / 4).max(1);
            let start = selection
                .selected_index
                .saturating_sub(visible_options.saturating_sub(1));
            for (index, option) in selection
                .options
                .iter()
                .enumerate()
                .skip(start)
                .take(visible_options)
            {
                let active = index == selection.selected_index;
                let marker = if active { "› " } else { "  " };
                let current_mark = if self.status_line.current_model_name
                    == format!("{}/{}", option.provider_id, option.model_id)
                {
                    "（当前）"
                } else {
                    ""
                };
                let style = if active {
                    // Selected row: fg_primary on bg_selected (paper)
                    // — the pre-refactor inversion survives only on
                    // terminals without a canvas.
                    let s = Style::default().fg(self.palette.fg_primary);
                    if paper {
                        s.bg(self.palette.bg_selected)
                    } else {
                        s.add_modifier(Modifier::REVERSED)
                    }
                } else {
                    Style::default().fg(self.palette.fg_secondary)
                };
                lines.push(Line::from(Span::styled(
                    format!(
                        "{marker}{}/{}{current_mark}",
                        option.provider_id, option.model_id
                    ),
                    style,
                )));
                lines.push(Line::from(format!("    {}", option.name)));
                lines.push(Line::from(format!(
                    "    上下文 {}  输出 {}",
                    option.context_window, option.max_output_tokens
                )));
                lines.push(Line::from(""));
            }
            lines.push(Line::from("↑↓ 选择   Enter 切换   Esc 取消"));
        }
        // No border frame: a title row at the popup's top edge, then
        // the lines in the one-cell-padded inner rect (§6.4).
        let title = if armed.is_some() {
            "确认切换模型"
        } else {
            "选择模型"
        };
        f.buffer_mut().set_stringn(
            popup.x + 1,
            popup.y,
            title,
            popup.width.saturating_sub(2) as usize,
            Style::default()
                .fg(self.palette.fg_primary)
                .add_modifier(Modifier::BOLD),
        );
        let inner = Rect {
            x: popup.x + 1,
            y: popup.y + 1,
            width: popup.width.saturating_sub(2),
            height: popup.height.saturating_sub(1),
        };
        if inner.width > 0 && inner.height > 0 {
            // Patch every line's style onto the raised surface — no
            // cell may fall back to the terminal default (§3.2).
            let lines: Vec<Line<'static>> = lines
                .into_iter()
                .map(|line| {
                    line.patch_style(if paper {
                        Style::default().bg(face)
                    } else {
                        Style::default()
                    })
                })
                .collect();
            f.render_widget(
                Paragraph::new(lines).wrap(ratatui::widgets::Wrap { trim: false }),
                inner,
            );
        }
        // The selected option row fills bg_selected across its WHOLE
        // width including the last cell (Codex rereview defect ⑧ —
        // the span style alone stopped at the text end, reading as a
        // broken highlight). Paragraph re-wraps the lines, so the
        // target row is found by its text prefix instead of an index.
        if paper && armed.is_none() {
            // Only the selected row carries the `› ` marker — scanning
            // for it is robust against Paragraph re-wrapping.
            let buffer = f.buffer_mut();
            for row in inner.y..(inner.y + inner.height) {
                let head: String = [inner.x, inner.x + 1]
                    .iter()
                    .filter_map(|x| buffer.cell((*x, row)).map(|c| c.symbol().to_owned()))
                    .collect();
                if head == "› " {
                    for x in inner.x..(inner.x + inner.width) {
                        if let Some(cell) = buffer.cell_mut((x, row)) {
                            cell.set_bg(self.palette.bg_selected);
                        }
                    }
                    break;
                }
            }
        }
    }

    /// The effort selection popup (moved from `render.rs`).
    pub(super) fn render_effort_selection(
        &mut self,
        f: &mut Frame,
        area: Rect,
        selection: &EffortSelectionState,
    ) {
        let width = area.width.min(76).min(area.width);
        let height = area
            .height
            .min(selection.options.len().saturating_add(4).min(18) as u16)
            .min(area.height);
        let popup = Rect {
            x: area.x + area.width.saturating_sub(width) / 2,
            y: area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        };
        f.render_widget(Clear, popup);
        self.frame_geo_occlusions.push(popup);
        // Raised surface, no border (§6.4); Clear is followed by the
        // full repaint of the plane.
        let paper = self.palette.self_painted();
        let face = self.palette.bg_surface;
        fill_surface(
            f.buffer_mut(),
            popup,
            self.palette.fg_secondary,
            face,
            paper,
        );
        let inner = Rect {
            x: popup.x + 1,
            y: popup.y,
            width: popup.width.saturating_sub(2),
            height: popup.height,
        };
        f.buffer_mut().set_stringn(
            inner.x,
            inner.y,
            "选择思考强度",
            inner.width as usize,
            Style::default()
                .fg(self.palette.fg_primary)
                .add_modifier(Modifier::BOLD),
        );
        let inner = Rect {
            y: inner.y + 1,
            height: inner.height.saturating_sub(1),
            ..inner
        };
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let header = u16::from(inner.height >= 3);
        let footer = u16::from(inner.height >= 2);
        let visible = inner.height.saturating_sub(header + footer).max(1) as usize;
        let selected = selection
            .selected_index
            .min(selection.options.len().saturating_sub(1));
        let start = selected.saturating_sub(visible.saturating_sub(1));
        if header > 0 {
            f.render_widget(
                Paragraph::new(sanitize(&format!(
                    "当前模型：{}",
                    self.status_line.current_model
                ))),
                Rect { height: 1, ..inner },
            );
        }
        for (row, index) in (start..selection.options.len()).take(visible).enumerate() {
            let active = index == selected;
            let style = if active {
                let s = Style::default().fg(self.palette.fg_primary);
                if paper {
                    s.bg(self.palette.bg_selected)
                } else {
                    s.add_modifier(Modifier::REVERSED)
                }
            } else if paper {
                Style::default().fg(self.palette.fg_secondary).bg(face)
            } else {
                Style::default()
            };
            let marker = if active { "› " } else { "  " };
            f.render_widget(
                Paragraph::new(sanitize(&format!(
                    "{marker}{}",
                    selection_label(selection, index)
                )))
                .style(style),
                Rect {
                    y: inner.y + header + row as u16,
                    height: 1,
                    ..inner
                },
            );
        }
        if footer > 0 {
            // fg_secondary on the raised surface — `muted` is a
            // canvas-level role whose contrast FAILS on bg_surface
            // (Codex rereview defect ⑤: 4.269 truecolor / 4.130 at
            // 256 colors against the 4.5 floor). The bg pair is
            // explicit per §3.2.
            let footer_style = if paper {
                Style::default().fg(self.palette.fg_secondary).bg(face)
            } else {
                Style::default().fg(self.palette.fg_secondary)
            };
            f.render_widget(
                Paragraph::new(format!(
                    "↑↓ 选择   Enter 切换   Esc 取消   {}/{}",
                    selected + 1,
                    selection.options.len()
                ))
                .style(footer_style),
                Rect {
                    y: inner.y + inner.height - 1,
                    height: 1,
                    ..inner
                },
            );
        }
    }
}

/// The Chinese effort label: the same semantics as the English
/// baseline (unspecified/default/current annotations).
fn selection_label(selection: &EffortSelectionState, index: usize) -> String {
    let effort = &selection.options[index];
    let mut label = effort
        .as_deref()
        .unwrap_or("未指定（服务商默认）")
        .to_owned();
    if effort.is_some() && effort == &selection.default_effort {
        label.push_str("（配置默认）");
    }
    if effort == &selection.current_effort {
        label.push_str("（当前）");
    }
    label
}
