//! What the next request is made of, class by class and item by item, for the
//! desktop's context map and the terminal's `/context`. It is computed in the
//! same pass that measures the request's partitions (`preview_request`), so it
//! always describes the request the budget numbers are about, and it is kept
//! only in memory: nothing here is saved in context.json.

use crate::protocol::{ContextMapView, LastSent, MapClass, MapClassKey, MapItem};

use super::request_budget::{BudgetReport, COMPRESSION_PERCENT, Partition, WARNING_PERCENT};
use serde_json::Value;
use std::collections::HashMap;

/// Items kept per class; the rest are summed in one.
const MAX_ITEMS: usize = 24;
/// Requests the session line keeps, the latest.
const SERIES_POINTS: usize = 60;

/// What `preview_request` leaves behind, beside `next_preview`.
impl MapClassKey {
    const ALL: [Self; 7] = [
        Self::Policy,
        Self::Tools,
        Self::Memory,
        Self::History,
        Self::Conversation,
        Self::Results,
        Self::Runtime,
    ];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Policy => "系统与规则",
            Self::Tools => "工具定义",
            Self::Memory => "记忆",
            Self::History => "历史与摘要",
            Self::Conversation => "对话",
            Self::Results => "工具结果",
            Self::Runtime => "运行时与封装",
        }
    }

    /// The partition names are the ones `preview_request` writes.
    fn of_partition(name: &str) -> Self {
        match name {
            "core_policy" | "capability" => Self::Policy,
            "tools" => Self::Tools,
            "memory_snapshot" | "user_rules" | "accepted_lessons" | "global_wiki"
            | "project_wiki" | "global_index" | "project_index" => Self::Memory,
            "history" | "summaries" => Self::History,
            "recent_records" => Self::Conversation,
            "tool_results" => Self::Results,
            "tail" | "protocol_wrapping" => Self::Runtime,
            other => unreachable!("unknown partition {other}"),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct MapCache {
    pub(crate) budget: BudgetReport,
    pub(crate) classes: Vec<MapClass>,
    pub(crate) maintenance: bool,
}

/// Where a piece of the request's history goes: its partition bucket, its
/// class and the item it is counted in.
pub(super) struct Piece {
    pub(super) bucket: &'static str,
    pub(super) class: MapClassKey,
    pub(super) name: String,
}

/// The class of one canonical content block of a persisted or projected
/// history message, for the context projection page (NOT the request
/// partitions): the model's view is history only, so `policy` and `tools`
/// never occur. Summary records (synthetic or canonical) are history;
/// tagged program text keeps the class the request map would give it.
pub(crate) fn history_class(
    message: &super::ContextMessage,
    block: &super::CanonicalBlock,
) -> MapClassKey {
    use super::CanonicalBlock;
    if super::memory_prefix::is_memory_change_notice(message)
        || message.origin == super::Origin::MemorySnapshot
    {
        return MapClassKey::Memory;
    }
    if message
        .metadata
        .get("block_id")
        .and_then(serde_json::Value::as_str)
        .is_some()
        || matches!(block, CanonicalBlock::Summary { .. })
    {
        return MapClassKey::History;
    }
    if matches!(block, CanonicalBlock::ToolResult { .. }) {
        return MapClassKey::Results;
    }
    if let CanonicalBlock::Text { text } = block
        && let Some(piece) = tagged(text)
    {
        return piece.class;
    }
    if message.origin == super::Origin::RuntimeData {
        return MapClassKey::Runtime;
    }
    // User and model text, calls and opaque thinking are conversation.
    MapClassKey::Conversation
}

/// Program-attached data is recognized by its tag, not by role.
pub(super) fn tagged(text: &str) -> Option<Piece> {
    let (bucket, class, name) =
        if text.starts_with("<memory_snapshot>") || text.starts_with("[会话记忆快照") {
            // Both frozen eras: the modern wrapper and the d9715f8-era
            // raw header — frozen legacy bytes are memory bytes too.
            (
                "memory_snapshot",
                MapClassKey::Memory,
                "记忆载体".to_owned(),
            )
        } else if text.starts_with("<runtime>") {
            ("tail", MapClassKey::Runtime, "运行时尾部".to_owned())
        } else if let Some(rest) = text.strip_prefix("<history block_id=") {
            let id = rest.split(' ').next().expect("split yields one item");
            ("summaries", MapClassKey::History, id.to_owned())
        } else if text.starts_with("<history>") {
            ("history", MapClassKey::History, "历史载体".to_owned())
        } else {
            return None;
        };
    Some(Piece {
        bucket,
        class,
        name,
    })
}

/// The tool each call id belongs to, in the same request: a result is counted
/// under the name of its call.
pub(super) fn call_names(history: &Value) -> HashMap<String, String> {
    let mut names = HashMap::new();
    for message in history.as_array().into_iter().flatten() {
        let calls = std::iter::once(message)
            .filter(|item| item["type"] == "function_call")
            .map(|item| (&item["call_id"], &item["name"]))
            .chain(
                message["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|block| block["type"] == "tool_use")
                    .map(|block| (&block["id"], &block["name"])),
            );
        for (id, name) in calls {
            if let (Some(id), Some(name)) = (id.as_str(), name.as_str()) {
                names.insert(id.to_owned(), name.to_owned());
            }
        }
    }
    names
}

fn result_piece(id: &str, names: &HashMap<String, String>) -> Piece {
    Piece {
        bucket: "tool_results",
        class: MapClassKey::Results,
        name: names
            .get(id)
            .cloned()
            .unwrap_or_else(|| format!("未匹配调用的结果（{id}）")),
    }
}

/// `tool`: the name in a call's block (`tool_use`, `function_call`).
fn conversation_piece(role: &str, kind: &str, tool: Option<&str>) -> Piece {
    let name = match kind {
        "thinking" | "redacted_thinking" | "reasoning" => "思考".to_owned(),
        "tool_use" | "function_call" => {
            tool.map_or_else(|| "工具调用".to_owned(), |tool| format!("调用 {tool}"))
        }
        "text" | "input_text" | "output_text" | "refusal" | "message" | "" => match role {
            "user" => "用户文字".to_owned(),
            "assistant" => "模型文字".to_owned(),
            other => other.to_owned(),
        },
        other => other.to_owned(),
    };
    Piece {
        bucket: "recent_records",
        class: MapClassKey::Conversation,
        name,
    }
}

/// A content block of a message (both protocols' array content).
pub(super) fn classify_block(role: &str, block: &Value, names: &HashMap<String, String>) -> Piece {
    if let Some(piece) = tagged(block["text"].as_str().unwrap_or("")) {
        return piece;
    }
    let kind = block["type"].as_str().unwrap_or("");
    if kind == "tool_result" {
        return result_piece(block["tool_use_id"].as_str().unwrap_or(""), names);
    }
    // `time::user_marker`: a line the program puts before each user message
    let text = block["text"].as_str().unwrap_or("");
    if role == "user" && text.starts_with('〔') && text.ends_with('〕') && !text.contains('\n') {
        return Piece {
            bucket: "recent_records",
            class: MapClassKey::Conversation,
            name: "时间标记".to_owned(),
        };
    }
    conversation_piece(role, kind, block["name"].as_str())
}

/// A message or input item whose content is not an array of blocks.
pub(super) fn classify_message(message: &Value, names: &HashMap<String, String>) -> Piece {
    if let Some(piece) = tagged(message["content"].as_str().unwrap_or("")) {
        return piece;
    }
    if message["type"] == "function_call_output" {
        return result_piece(message["call_id"].as_str().unwrap_or(""), names);
    }
    conversation_piece(
        message["role"].as_str().unwrap_or(""),
        message["type"].as_str().unwrap_or(""),
        message["name"].as_str(),
    )
}

fn section_label(name: &str) -> &'static str {
    match name {
        "user_rules" => "用户规则",
        "accepted_lessons" => "已接受的经验",
        "global_wiki" => "全局记忆 wiki",
        "project_wiki" => "项目记忆 wiki",
        // Frozen pre-wiki eras carry index sections; a budget view
        // must describe every era it can meet, never panic on one.
        "global_index" => "全局记忆索引",
        "project_index" => "项目记忆索引",
        _ => "记忆其他",
    }
}

/// Bytes of the request by item, as `preview_request` meets them.
#[derive(Default)]
pub(super) struct RawItems(Vec<(MapClassKey, String, u32, usize)>);

impl RawItems {
    pub(super) fn add(&mut self, class: MapClassKey, name: &str, bytes: usize) {
        if bytes == 0 {
            return;
        }
        if let Some(item) = self
            .0
            .iter_mut()
            .find(|item| item.0 == class && item.1 == name)
        {
            item.2 += 1;
            item.3 += bytes;
        } else {
            self.0.push((class, name.to_owned(), 1, bytes));
        }
    }

    /// The memory sections are cut out of the memory carrier, as the
    /// partitions do: only when the carrier holds them all.
    pub(super) fn cut_memory_sections(&mut self, assigned: usize, sections: &[(&str, usize)]) {
        let Some(at) = self
            .0
            .iter()
            .position(|item| item.0 == MapClassKey::Memory && item.1 == "记忆载体")
        else {
            return;
        };
        if self.0[at].3 < assigned {
            return;
        }
        self.0[at].3 -= assigned;
        if self.0[at].3 == 0 {
            self.0.remove(at);
        }
        for (name, bytes) in sections {
            self.add(MapClassKey::Memory, section_label(name), *bytes);
        }
    }
}

/// `total` shared out by `weights` in whole numbers that add up to it: each
/// gets its floor, and the ones with the biggest remainders one more.
/// `weights` must not all be zero.
fn apportion(weights: &[u64], total: u64) -> Vec<u64> {
    let sum: u128 = weights.iter().map(|w| u128::from(*w)).sum();
    let mut shares: Vec<u64> = weights
        .iter()
        .map(|w| (u128::from(*w) * u128::from(total) / sum) as u64)
        .collect();
    let mut order: Vec<(u128, usize)> = weights
        .iter()
        .enumerate()
        .map(|(i, w)| (u128::from(*w) * u128::from(total) % sum, i))
        .collect();
    order.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let left = total - shares.iter().sum::<u64>();
    for (_, i) in order.into_iter().take(left as usize) {
        shares[i] += 1;
    }
    shares
}

/// The classes of a request whose predicted input is `estimate`. The classes'
/// tokens are the partitions' (local estimates) scaled to `estimate`, and an
/// item's are its class's, shared out by bytes; the sums are exact.
pub(super) fn build_classes(
    raw: &RawItems,
    partitions: &[Partition],
    estimate: u64,
) -> Vec<MapClass> {
    let local: Vec<u64> = MapClassKey::ALL
        .iter()
        .map(|key| {
            partitions
                .iter()
                .filter(|p| MapClassKey::of_partition(&p.name) == *key)
                .map(|p| p.estimated_tokens)
                .sum()
        })
        .collect();
    let scaled = apportion(&local, estimate);
    let mut classes = Vec::new();
    for (key, tokens) in MapClassKey::ALL.into_iter().zip(scaled) {
        if tokens == 0 {
            continue;
        }
        let items: Vec<(String, u32, u64)> = raw
            .0
            .iter()
            .filter(|item| item.0 == key)
            .map(|item| (item.1.clone(), item.2, item.3 as u64))
            .collect();
        let weights: Vec<u64> = items.iter().map(|item| item.2).collect();
        let shares = apportion(&weights, tokens);
        // an item that got no token is not shown
        let mut items: Vec<MapItem> = items
            .into_iter()
            .zip(shares)
            .filter(|(_, tokens)| *tokens > 0)
            .map(|((name, count, _), tokens)| MapItem {
                name,
                count,
                tokens,
            })
            .collect();
        items.sort_by(|a, b| b.tokens.cmp(&a.tokens).then(a.name.cmp(&b.name)));
        if items.len() > MAX_ITEMS {
            let rest = items.split_off(MAX_ITEMS - 1);
            items.push(MapItem {
                name: format!("另外 {} 项", rest.len()),
                count: 1,
                tokens: rest.iter().map(|item| item.tokens).sum(),
            });
        }
        classes.push(MapClass {
            key,
            label: key.label().to_owned(),
            tokens,
            items,
        });
    }
    classes
}

/// How many more requests fit before the compression line, at the pace the
/// inputs grew: the median of their growths.
fn headroom(series: &[u64], estimate: u64, compress_at: u64) -> Option<u64> {
    let mut steps: Vec<u64> = series
        .windows(2)
        .filter(|pair| pair[1] > pair[0])
        .map(|pair| pair[1] - pair[0])
        .collect();
    steps.sort_unstable();
    let growth = *steps.get(steps.len() / 2)?;
    (estimate < compress_at).then(|| (compress_at - estimate) / growth)
}

/// `local_estimates`: each request attempt's local estimate, oldest first.
pub(super) fn view(
    cache: &MapCache,
    stale: bool,
    last: Option<LastSent>,
    local_estimates: &[u64],
) -> ContextMapView {
    let budget = &cache.budget;
    let local = budget.local_estimate;
    let skip = local_estimates.len().saturating_sub(SERIES_POINTS);
    let series: Vec<u64> = local_estimates[skip..]
        .iter()
        .map(|l| {
            ((u128::from(*l) * u128::from(budget.estimate) + u128::from(local) / 2)
                / u128::from(local)) as u64
        })
        .collect();
    let line = (u128::from(budget.capacity) * u128::from(COMPRESSION_PERCENT) / 100) as u64;
    let compress_at = line.saturating_sub(budget.safety_margin);
    ContextMapView {
        capacity: budget.capacity,
        estimate: budget.estimate,
        local_estimate: local,
        calibration: budget.calibration_status.clone(),
        safety_margin: budget.safety_margin,
        tool_reserve: budget.tool_reserve,
        occupancy: budget.occupancy,
        zone: budget.zone.clone(),
        warning_occupancy: WARNING_PERCENT as f64 / 100.0,
        compression_occupancy: COMPRESSION_PERCENT as f64 / 100.0,
        stale,
        maintenance: cache.maintenance,
        classes: cache.classes.clone(),
        last,
        headroom_requests: headroom(&series, budget.estimate, compress_at),
        series,
        compress_at,
    }
}
