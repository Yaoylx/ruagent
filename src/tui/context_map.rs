//! The text picture `/context` ends with: the next request's classes and
//! items, the budget, the cache and the session line. The conversation is one
//! colour per entry, so classes are told apart by row, not by shade; the
//! lines stay within 60 columns.

use crate::context::request_budget::WARNING_PERCENT;
use crate::protocol::ContextMapView;
use unicode_width::UnicodeWidthStr;

const BAR: usize = 12;
const NAME: usize = 25;
const SPARK: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
const SPARK_POINTS: usize = 30;
const ITEMS_PER_CLASS: usize = 3;

fn number(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn fit(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    let mut out = String::new();
    for c in text.chars() {
        if (out.clone() + &c.to_string()).width() + 1 > width {
            break;
        }
        out.push(c);
    }
    out.push('…');
    out
}

fn left(text: &str, width: usize) -> String {
    let text = fit(text, width);
    let pad = width - text.width();
    text + &" ".repeat(pad)
}

fn right(text: &str, width: usize) -> String {
    " ".repeat(width.saturating_sub(text.width())) + text
}

fn percent(part: u64, whole: u64) -> String {
    format!("{:.1}%", part as f64 * 100.0 / whole as f64)
}

fn calibration_text(view: &ContextMapView) -> String {
    match view.calibration.as_deref() {
        Some("disabled") => "本地估算，校准已关闭".into(),
        Some("pending") => "本地估算，等待有效用量".into(),
        Some("fixed") => format!(
            "按协议默认比例估算（仍为预测），本地对照 {}",
            number(view.local_estimate)
        ),
        Some("calibrated") => format!(
            "已按上次有效输入校准（仍为预测），本地对照 {}",
            number(view.local_estimate)
        ),
        _ => "估算来源未知".into(),
    }
}

/// The estimate at which occupancy reaches `percent`, at the current margin.
fn input_at(view: &ContextMapView, percent: u64) -> u64 {
    ((u128::from(view.capacity) * u128::from(percent) / 100) as u64)
        .saturating_sub(view.safety_margin)
}

fn zone_word(zone: &str) -> &str {
    match zone {
        "normal" => "正常",
        "warning" => "预警",
        "high" => "需要压缩",
        other => other,
    }
}

/// `status`: the report's `next_preview_status`, told when there is no map.
pub(super) fn render(view: Option<&ContextMapView>, status: &str) -> String {
    let Some(view) = view else {
        let why = match status {
            "waiting_for_tool_results" => "等待工具结果，暂不能预测完整发送",
            "unavailable" => "暂无可预测请求",
            other => other,
        };
        return format!("上下文预测：{why}");
    };
    let mut lines = vec![format!(
        "上下文  输入 {} / 容量 {}  占用 {:.1}%  {}",
        number(view.estimate),
        number(view.capacity),
        view.occupancy * 100.0,
        zone_word(&view.zone)
    )];
    if view.stale {
        lines.push("（等待工具结果：这是上一次的预测）".into());
    }
    if view.maintenance {
        lines.push("（压缩请求，工具较少）".into());
    }
    let most = view.classes.iter().map(|c| c.tokens).max().unwrap_or(1);
    for class in &view.classes {
        let filled = ((class.tokens * BAR as u64).div_ceil(most) as usize).clamp(1, BAR);
        lines.push(format!(
            "{} {}{} {} {}",
            left(&class.label, 14),
            "█".repeat(filled),
            "░".repeat(BAR - filled),
            right(&number(class.tokens), 9),
            right(&percent(class.tokens, view.estimate), 6),
        ));
        for item in class.items.iter().take(ITEMS_PER_CLASS) {
            // a long name is cut, not its count
            let count = if item.count > 1 {
                format!(" ×{}", item.count)
            } else {
                String::new()
            };
            let name = format!("{}{count}", fit(&item.name, NAME - count.width()));
            lines.push(format!(
                "  {} {}",
                left(&name, NAME),
                right(&number(item.tokens), 9)
            ));
        }
    }
    let reserved = view.estimate + view.safety_margin + view.tool_reserve;
    let room = if reserved <= view.capacity {
        format!("空闲 {}", number(view.capacity - reserved))
    } else if view.estimate < view.capacity {
        "不足预留".to_owned()
    } else {
        format!("已超出容量 {}", number(view.estimate - view.capacity))
    };
    lines.push(format!(
        "预算  估算误差 {}，工具预留 {}（只用于发送检查）",
        number(view.safety_margin),
        number(view.tool_reserve)
    ));
    lines.push(format!("      {room}"));
    for (line, at) in [
        ("80% 占用线", input_at(view, WARNING_PERCENT)),
        ("90% 占用线（需要压缩）", view.compress_at),
    ] {
        lines.push(format!(
            "      {line}在输入 {}{}",
            number(at),
            if view.estimate > at {
                "（已超过）"
            } else {
                ""
            }
        ));
    }
    lines.push(format!("来源  {}", calibration_text(view)));
    match &view.last {
        None => lines.push("缓存  尚无上次请求数据".into()),
        Some(last) => {
            let known = |n: Option<u64>| n.map_or("—".to_owned(), number);
            lines.push(match last.actual_input {
                None => "缓存  服务商未提供完整输入用量".to_owned(),
                Some(0) => "缓存  服务商返回 0（未用于校准）".to_owned(),
                Some(actual) => format!(
                    "缓存  上次实际输入 {}（已含缓存，不含输出）",
                    number(actual)
                ),
            });
            let hit = match (last.actual_input, last.cached_read) {
                (Some(actual), Some(read)) if actual > 0 => percent(read, actual),
                _ => "未知".to_owned(),
            };
            lines.push(format!(
                "      缓存读 {}，缓存写 {}，命中 {hit}",
                known(last.cached_read),
                known(last.cached_created)
            ));
            lines.push(format!("      上次模型 {}", fit(&last.model, 40)));
        }
    }
    if view.series.len() >= 2 {
        let shown = &view.series[view.series.len().saturating_sub(SPARK_POINTS)..];
        let top = shown.iter().copied().max().unwrap_or(1).max(1);
        let spark: String = shown
            .iter()
            .map(|v| SPARK[((v * 7 + top / 2) / top) as usize])
            .collect();
        lines.push(format!("折线  {spark}"));
        lines.push(format!(
            "      最近 {} 次请求，最后一点是上次请求的输入预测",
            shown.len()
        ));
    }
    if let Some(n) = view.headroom_requests {
        lines.push(if n == 0 {
            "余量  下一次请求就可能让占用超过 90%".to_owned()
        } else {
            format!("余量  约 {n} 次请求后占用超过 90%")
        });
    }
    for note in [
        "各类按本地估算比例分摊到预测总量。",
        "占用 =（输入预测 + 估算误差）/ 有效输入容量。",
        "估算误差：未校准按预测的 20%，校准后按",
        "上次实测之后新增部分的 20%，至少 1,024。",
    ] {
        lines.push(note.into());
    }
    lines.join("\n")
}
