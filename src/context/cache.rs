use serde_json::{Value, json};
use std::collections::BTreeSet;

/// Remember the previous stable history endpoint by content identity, not index.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct CacheAnchors {
    pub previous_history_hash: Option<String>,
}
fn hash(value: &Value) -> String {
    crate::persist::sha256_hex(value.to_string().as_bytes())
}
fn text_block(block: &Value) -> bool {
    block["type"] == "text" || block["type"] == "tool_result"
}
pub(crate) fn anthropic_breakpoints(
    tools: &mut [Value],
    system: &mut [Value],
    messages: &mut [Value],
    anchors: &mut CacheAnchors,
) -> Result<(), String> {
    let control = json!({"type":"ephemeral","ttl":"5m"});
    if let Some(tool) = tools.last_mut() {
        tool["cache_control"] = control.clone();
    }
    if let Some(block) = system.last_mut() {
        block["cache_control"] = control.clone();
    }
    let candidates = messages
        .iter()
        .enumerate()
        .flat_map(|(message, value)| {
            value["content"]
                .as_array()
                .into_iter()
                .flat_map(move |blocks| {
                    blocks
                        .iter()
                        .enumerate()
                        .filter(|(_, block)| text_block(block))
                        .map(move |(block, value)| (message, block, hash(value)))
                })
        })
        .collect::<Vec<_>>();
    let previous = anchors
        .previous_history_hash
        .as_ref()
        .and_then(|old| candidates.iter().rev().find(|(_, _, hash)| hash == old));
    let last = candidates.last();
    let mut positions = BTreeSet::new();
    if let Some((message, block, _)) = previous {
        positions.insert((*message, *block));
    }
    if let Some((message, block, hash)) = last {
        positions.insert((*message, *block));
        anchors.previous_history_hash = Some(hash.clone());
    }
    for (message, block) in positions {
        messages[message]["content"][block]["cache_control"] = control.clone();
    }
    Ok(())
}
