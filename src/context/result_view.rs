use super::budget::Usage;
use serde_json::{Value, json};

pub(crate) fn worker_result(
    task: &str,
    mut raw: Value,
    received: &Value,
    available_tokens: Option<u64>,
) -> Result<Value, String> {
    let mut remaining = available_tokens.unwrap_or(u64::MAX).saturating_sub(2048);
    let summary = raw["worker"]["summary"].as_str();
    let summary_copies_final = summary.is_some()
        && (summary
            == raw
                .pointer("/native/outcome/final_message")
                .and_then(Value::as_str)
            || summary
                == raw
                    .pointer("/generic/final_message")
                    .and_then(Value::as_str)
            || summary
                == raw
                    .pointer("/claude/outcome/final_message")
                    .and_then(Value::as_str)
            || summary
                == raw
                    .pointer("/codex/outcome/final_message")
                    .and_then(Value::as_str)
            || summary
                == raw
                    .pointer("/antigravity/outcome/final_message")
                    .and_then(Value::as_str)
            || summary
                == raw
                    .pointer("/grok/outcome/final_message")
                    .and_then(Value::as_str));
    let summary_copies_delivery = summary.is_some()
        && (summary
            == raw
                .pointer("/native/outcome/delivery")
                .and_then(Value::as_str)
            || summary == raw.pointer("/generic/delivery").and_then(Value::as_str)
            || summary
                == raw
                    .pointer("/claude/outcome/delivery")
                    .and_then(Value::as_str)
            || summary
                == raw
                    .pointer("/codex/outcome/delivery")
                    .and_then(Value::as_str)
            || summary
                == raw
                    .pointer("/antigravity/outcome/delivery")
                    .and_then(Value::as_str));
    // An Antigravity record whose event persistence or bounded outcome
    // was truncated keeps partial copies in both stores; the blanket
    // received overwrite must not write a shorter prefix over the
    // outcome before the surviving copies are compared below.
    let antigravity_incomplete = raw
        .pointer("/antigravity/events_truncated")
        .and_then(Value::as_bool)
        == Some(true)
        || raw
            .pointer("/antigravity/outcome/truncated")
            .and_then(Value::as_bool)
            == Some(true);
    if let Some(final_text) = received["final_message"].as_str() {
        if summary_copies_final {
            raw["worker"]["summary"] = json!(final_text);
        }
        if !raw["native"].is_null() {
            raw["native"]["outcome"]["final_message"] = json!(final_text);
        }
        if !raw["generic"].is_null() {
            raw["generic"]["final_message"] = json!(final_text);
        }
        if !raw["claude"]["outcome"].is_null() {
            raw["claude"]["outcome"]["final_message"] = json!(final_text);
        }
        if !raw["codex"]["outcome"].is_null() {
            raw["codex"]["outcome"]["final_message"] = json!(final_text);
        }
        if !antigravity_incomplete && !raw["antigravity"]["outcome"].is_null() {
            raw["antigravity"]["outcome"]["final_message"] = json!(final_text);
        }
        if !raw["grok"]["outcome"].is_null() {
            raw["grok"]["outcome"]["final_message"] = json!(final_text);
        }
    }
    if let Some(delivery) = received["delivery"]
        .as_str()
        .filter(|text| !text.is_empty())
    {
        if summary_copies_delivery && !summary_copies_final {
            raw["worker"]["summary"] = json!(delivery);
        }
        if !raw["native"].is_null() {
            raw["native"]["outcome"]["delivery"] = json!(delivery);
        }
        if !raw["generic"].is_null() {
            raw["generic"]["delivery"] = json!(delivery);
        }
        if !raw["claude"]["outcome"].is_null() {
            raw["claude"]["outcome"]["delivery"] = json!(delivery);
        }
        if !raw["codex"]["outcome"].is_null() {
            raw["codex"]["outcome"]["delivery"] = json!(delivery);
        }
        if !antigravity_incomplete && !raw["antigravity"]["outcome"].is_null() {
            raw["antigravity"]["outcome"]["delivery"] = json!(delivery);
        }
    }
    // An Antigravity task with partial copies in both stores may have a
    // received prefix shorter than its kept outcome, or a received text
    // longer than the bounded outcome; whichever text is longer is the
    // more complete copy and wins both fields.
    if antigravity_incomplete {
        for (received_field, outcome_pointer) in [
            ("final_message", "/antigravity/outcome/final_message"),
            ("delivery", "/antigravity/outcome/delivery"),
        ] {
            let candidates = [
                received[received_field].as_str().map(str::to_owned),
                raw.pointer(outcome_pointer)
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            ];
            if let Some(best) = candidates
                .into_iter()
                .flatten()
                .filter(|text| !text.is_empty())
                .max_by_key(|text| text.len())
            {
                if !raw["antigravity"]["outcome"].is_null() {
                    raw["antigravity"]["outcome"][received_field] = json!(best);
                }
                if summary_copies_final && received_field == "final_message"
                    || summary_copies_delivery
                        && !summary_copies_final
                        && received_field == "delivery"
                {
                    raw["worker"]["summary"] = json!(best);
                }
            }
        }
    }
    // Measurements for the end_facts hidden-delivery trigger, taken after
    // the Antigravity longest-copy selection above and before the dedup
    // below rewrites the copies: an incomplete Antigravity record measures
    // the same longest surviving copy the selection wrote into the
    // outcome — never the shorter received prefix — while every other
    // backend's non-empty received copy wins where it exists (the
    // overwrite makes it the outcome copy), otherwise the outcome slot
    // speaks. The delivery's source pointer follows the exact algorithm
    // the dedup pass applies, so read_with names the same location the
    // fold objects point at.
    let backend_key = [
        "native",
        "generic",
        "claude",
        "codex",
        "antigravity",
        "grok",
    ]
    .into_iter()
    .find(|key| !raw[*key].is_null());
    let slot_of = |key: &str, field: &str| -> String {
        match key {
            "native" => format!("/native/outcome/{field}"),
            "generic" => format!("/generic/{field}"),
            other => format!("/{other}/outcome/{field}"),
        }
    };
    let delivery_view_pointer = backend_key.map(|key| slot_of(key, "delivery"));
    let final_view_pointer = backend_key.map(|key| slot_of(key, "final_message"));
    let received_delivery = received["delivery"]
        .as_str()
        .filter(|text| !text.is_empty());
    let received_final = received["final_message"]
        .as_str()
        .filter(|text| !text.is_empty());
    let slot_delivery_text = delivery_view_pointer
        .as_deref()
        .and_then(|pointer| raw.pointer(pointer))
        .and_then(Value::as_str);
    let slot_final_text = final_view_pointer
        .as_deref()
        .and_then(|pointer| raw.pointer(pointer))
        .and_then(Value::as_str);
    fn pick_copy<'a>(
        antigravity_incomplete: bool,
        received_copy: Option<&'a str>,
        slot_copy: Option<&'a str>,
    ) -> Option<&'a str> {
        if antigravity_incomplete {
            [received_copy, slot_copy]
                .into_iter()
                .flatten()
                .filter(|text| !text.is_empty())
                .max_by_key(|text| text.len())
        } else {
            received_copy.or(slot_copy)
        }
    }
    let delivery_text = pick_copy(
        antigravity_incomplete,
        received_delivery,
        slot_delivery_text,
    );
    let final_text = pick_copy(antigravity_incomplete, received_final, slot_final_text);
    let delivery_bytes = delivery_text.map_or(0, str::len);
    let final_message_bytes = final_text.map_or(0, str::len);
    let summary_bytes = raw["worker"]["summary"].as_str().map_or(0, str::len);
    let delivery_source_pointer = delivery_text.filter(|text| !text.is_empty()).map(|text| {
        if received["delivery"].as_str() == Some(text) {
            "/received/delivery".to_owned()
        } else if received["final_message"].as_str() == Some(text) {
            "/received/final_message".to_owned()
        } else {
            delivery_view_pointer
                .as_deref()
                .unwrap_or_default()
                .replacen("/native/", "/pi/", 1)
        }
    });
    // Body-text copies dedup in one pass, in a fixed order: the summary is
    // first so the final report stays the inline copy. Real streamed
    // deliveries end with the final message (progress plus report), so a
    // delivery folds into the copy it ends with — the report bytes appear
    // in the view exactly once, and the fold carries the extra streamed
    // byte count for audit.
    let mut kept: Vec<(String, String)> = Vec::new();
    for pointer in [
        "/worker/summary",
        "/native/outcome/final_message",
        "/native/outcome/delivery",
        "/generic/final_message",
        "/generic/delivery",
        "/claude/outcome/final_message",
        "/claude/outcome/delivery",
        "/codex/outcome/final_message",
        "/codex/outcome/delivery",
        "/antigravity/outcome/final_message",
        "/antigravity/outcome/delivery",
        "/grok/outcome/final_message",
    ] {
        let Some(text) = raw
            .pointer(pointer)
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            continue;
        };
        if text.is_empty() {
            continue;
        }
        let source_pointer = if received["delivery"].as_str() == Some(text.as_str()) {
            "/received/delivery".to_owned()
        } else if received["final_message"].as_str() == Some(text.as_str()) {
            "/received/final_message".to_owned()
        } else {
            pointer
                .replacen("/worker/", "/last_result/", 1)
                .replacen("/native/", "/pi/", 1)
        };
        let duplicate = kept.iter().find(|(_, previous)| previous == &text);
        // Exact copies fold first; otherwise the text folds into the
        // LONGEST kept copy it ends with — the tightest container, so
        // extra_bytes counts only what that copy does not already say.
        let container = kept
            .iter()
            .filter(|(_, previous)| {
                text.len() > previous.len() && text.ends_with(previous.as_str())
            })
            .max_by_key(|(_, previous)| previous.len());
        let value = if let Some((previous_path, _)) = duplicate {
            json!({
                "same_content_as": previous_path,
                "original_ref": format!("t{task}/delivery"),
                "pointer": source_pointer,
                "total_bytes": text.len(),
                "total_chars": text.chars().count()})
        } else if let Some((previous_path, previous)) = container {
            json!({
                "ends_with": previous_path,
                "extra_bytes": text.len() - previous.len(),
                "original_ref": format!("t{task}/delivery"),
                "pointer": source_pointer,
                "total_bytes": text.len(),
                "total_chars": text.chars().count()})
        } else {
            kept.push((pointer.to_owned(), text.clone()));
            let usage = Usage::measure(&text, 32768.min(remaining), 128 * 1024)
                .map_err(|e| e.to_string())?;
            if usage.exceeded() {
                json!({
                    "original_ref": format!("t{task}/delivery"),
                    "pointer": source_pointer,
                    "total_bytes": text.len(),
                    "total_chars": text.chars().count(),
                    "read_with": "read_delivery",
                    "inline": false})
            } else {
                remaining = remaining.saturating_sub(usage.estimated_tokens);
                json!(text)
            }
        };
        *raw.pointer_mut(pointer).ok_or("result pointer changed")? = value;
    }
    if let Some(observations) = received["observations"]
        .as_array()
        .filter(|v| !v.is_empty())
        .or_else(|| raw["generic"]["observations"].as_array())
    {
        let observation_source = if received["observations"]
            .as_array()
            .is_some_and(|values| !values.is_empty())
        {
            "/received/observations"
        } else {
            "/generic/observations"
        };
        let mut shown = Vec::new();
        let mut references = Vec::new();
        for (index, observation) in observations.iter().enumerate() {
            shown.push(observation.clone());
            if Usage::measure(&shown, 8192.min(remaining), 64 * 1024)
                .map_err(|e| e.to_string())?
                .exceeded()
            {
                shown.pop();
                references.push(json!({
                    "ref": format!("t{task}/delivery"),
                    "pointer": format!("{observation_source}/{index}")}));
            }
        }
        raw["generic"]["observations"] = json!(shown);
        raw["generic"]["observation_refs"] = json!(references);
    }
    for pointer in [
        "/native/binding",
        "/native/process",
        "/native/event_log",
        "/native/control_result",
        "/generic/binding",
        "/generic/agent_info",
        "/generic/capabilities",
        "/generic/browser_journal",
        "/generic/event_log",
        "/generic/native_result",
        "/claude/binding",
        "/claude/agent_info",
        "/claude/event_log",
        "/codex/binding",
        "/codex/agent_info",
        "/codex/event_log",
        "/antigravity/binding",
        "/antigravity/agent_info",
        "/antigravity/event_log",
        "/antigravity/session_options",
    ] {
        if let Some(value) = raw.pointer_mut(pointer).filter(|value| !value.is_null()) {
            let source = pointer.replacen("/native/", "/pi/", 1);
            *value = json!({"original_ref":format!("t{task}/delivery"),"pointer":source});
        }
    }
    fold_large_metadata(task, &mut raw)?;
    if let Some(end_facts) = build_end_facts(
        task,
        &raw,
        EndFactsInput {
            backend_key,
            delivery_bytes,
            summary_bytes,
            final_message_bytes,
            delivery_view_pointer: delivery_view_pointer.as_deref(),
            delivery_source_pointer: delivery_source_pointer.as_deref(),
        },
    ) {
        raw["end_facts"] = end_facts;
    }
    Ok(raw)
}

struct EndFactsInput<'a> {
    backend_key: Option<&'a str>,
    delivery_bytes: usize,
    summary_bytes: usize,
    final_message_bytes: usize,
    delivery_view_pointer: Option<&'a str>,
    delivery_source_pointer: Option<&'a str>,
}

fn non_empty(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.trim().is_empty())
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() > max {
        text.chars().take(max).collect()
    } else {
        text.to_owned()
    }
}

/// Assembles the `end_facts` object when either trigger fires, in one
/// pass over the folded view. Trigger one is explicit abnormality: a
/// failed worker, a non-returned termination, a non-empty error or
/// protocol_error, a known abnormal ACP stop reason, or a Pi report
/// error. Trigger two is a large hidden intermediate delivery: the
/// measured delivery exceeds the longer of summary/final by at least one
/// kilobyte AND its dedup slot no longer carries the full inline text
/// (`same_content_as`, `ends_with`, an inline:false object, or a missing
/// slot). The report never fabricates failure prose: `reason` only
/// carries a real error text or a known abnormal stop reason — `end_turn`
/// and other normal endings never qualify, unknown stop reasons are never
/// guessed, and nothing is scraped out of natural-language text.
fn build_end_facts(task: &str, raw: &Value, input: EndFactsInput) -> Option<Value> {
    let backend_key = input.backend_key;
    let outcome = |field: &str| -> Value {
        match backend_key {
            Some("native") => raw.pointer(&format!("/native/outcome/{field}")).cloned(),
            Some("generic") => raw["generic"].get(field).cloned(),
            Some(key) => raw.pointer(&format!("/{key}/outcome/{field}")).cloned(),
            None => None,
        }
        .unwrap_or(Value::Null)
    };
    let error_text = non_empty(&outcome("error")).map(str::to_owned);
    let protocol_error = outcome("protocol_error");
    let protocol_error_message = non_empty(&protocol_error["message"]).map(str::to_owned);
    let stop_reason = outcome("stop_reason").as_str().map(str::to_owned);
    let termination = outcome("termination").as_str().map(str::to_owned);
    let abnormal_stop = stop_reason.as_deref().filter(|reason| {
        matches!(
            *reason,
            "max_tokens" | "max_turn_requests" | "refusal" | "cancelled"
        )
    });
    let report_error = if backend_key == Some("native") {
        non_empty(&outcome("report_error")).map(str::to_owned)
    } else {
        None
    };
    let abnormal_native_stop = if backend_key == Some("native") {
        outcome("native_stop_reason")
            .as_str()
            .filter(|reason| !reason.is_empty() && !matches!(*reason, "stop" | "end_turn"))
            .map(str::to_owned)
    } else {
        None
    };
    let abnormal = raw["worker"]["status"].as_str() == Some("failed")
        || termination
            .as_deref()
            .is_some_and(|value| value != "returned")
        || error_text.is_some()
        || !protocol_error.is_null()
        || abnormal_stop.is_some()
        || report_error.is_some();
    let delivery_inline = input
        .delivery_view_pointer
        .and_then(|pointer| raw.pointer(pointer))
        .is_some_and(Value::is_string);
    let hidden = input
        .delivery_bytes
        .saturating_sub(input.summary_bytes.max(input.final_message_bytes))
        >= 1024
        && !delivery_inline;
    if !abnormal && !hidden {
        return None;
    }
    let mut facts = json!({});
    if let Some(key) = backend_key {
        let name = match key {
            "native" => "pi",
            "generic" => "generic_agent",
            "claude" => "claude_code",
            other => other,
        };
        facts["backend"] = json!(name);
    }
    if let Some(status) = non_empty(&raw["worker"]["status"]) {
        facts["status"] = json!(status);
    }
    if let Some(value) = termination.as_deref().filter(|value| !value.is_empty()) {
        facts["termination"] = json!(value);
    }
    if let Some(value) = stop_reason.as_deref().filter(|value| !value.is_empty()) {
        facts["stop_reason"] = json!(value);
    }
    let reason = error_text
        .or(protocol_error_message)
        .or_else(|| abnormal_stop.map(str::to_owned))
        .or(abnormal_native_stop)
        .or(report_error)
        .map(|text| truncate_chars(&text, 300));
    if let Some(reason) = reason {
        facts["reason"] = json!(reason);
    }
    if input.delivery_bytes > 0 || input.summary_bytes > 0 || input.final_message_bytes > 0 {
        let mut delivery = json!({
            "delivery_bytes": input.delivery_bytes,
            "summary_bytes": input.summary_bytes,
            "final_message_bytes": input.final_message_bytes,
        });
        if input.delivery_bytes > 0 {
            const READ_DELIVERY_POINTERS: &[&str] = &[
                "/received/delivery",
                "/pi/outcome/delivery",
                "/generic/delivery",
                "/claude/outcome/delivery",
                "/codex/outcome/delivery",
                "/antigravity/outcome/delivery",
            ];
            delivery["read_with"] = if input
                .delivery_source_pointer
                .is_none_or(|pointer| READ_DELIVERY_POINTERS.contains(&pointer))
            {
                json!({"tool": "read_delivery", "arguments": {"task_id": task, "field": "delivery"}})
            } else {
                json!({
                    "tool": "read_context",
                    "arguments": {
                        "scope": "tasks",
                        "target": {"kind": "object", "ref": format!("t{task}/delivery")},
                        "pointer": input.delivery_source_pointer,
                    }
                })
            };
        }
        facts["delivery"] = delivery;
    }
    // Workspace facts read the already folded before/after summaries —
    // backends without git observations (generic, grok) have neither and
    // carry no workspace key at all.
    if let Some(key) = backend_key {
        let before_summary = &raw[key]["before"]["summary"];
        let after_summary = &raw[key]["after"]["summary"];
        if before_summary.is_object() || after_summary.is_object() {
            let summary_or = |summary: &Value, field: &str| -> Value {
                if summary.is_object() {
                    summary.get(field).cloned().unwrap_or(Value::Null)
                } else {
                    Value::Null
                }
            };
            let errors_empty = |summary: &Value| {
                !summary.is_object()
                    || summary
                        .get("errors")
                        .and_then(Value::as_array)
                        .is_none_or(Vec::is_empty)
            };
            let before_head = before_summary["head"].as_str();
            let after_head = after_summary["head"].as_str();
            let head_changed: Value = match (before_head, after_head) {
                (Some(before), Some(after))
                    if errors_empty(before_summary) && errors_empty(after_summary) =>
                {
                    json!(before != after)
                }
                _ => json!("unknown"),
            };
            let truncated = summary_or(before_summary, "truncated").as_bool() == Some(true)
                || summary_or(after_summary, "truncated").as_bool() == Some(true);
            let mut workspace = json!({
                "head_changed": head_changed,
                "status_lines": {
                    "before": summary_or(before_summary, "status_lines"),
                    "after": summary_or(after_summary, "status_lines"),
                },
                "truncated": truncated,
            });
            let mut errors: Vec<Value> = Vec::new();
            for summary in [before_summary, after_summary] {
                if let Some(list) = summary.get("errors").and_then(Value::as_array) {
                    errors.extend(list.iter().cloned());
                }
            }
            if !errors.is_empty() {
                workspace["errors"] = json!(errors);
            }
            facts["workspace"] = workspace;
        }
    }
    Some(facts)
}

/// Replaces the already located slot with its short audit summary plus a
/// readable pointer; the persisted record keeps the full value.
fn fold_slot(task: &str, slot: &mut Value, view_pointer: &str, summary: Value, total_bytes: usize) {
    let source = view_pointer.replacen("/native/", "/pi/", 1);
    *slot = json!({
        "original_ref": format!("t{task}/delivery"),
        "pointer": source,
        "total_bytes": total_bytes,
        "summary": summary,
    });
}

fn fold_large_metadata(task: &str, raw: &mut Value) -> Result<(), String> {
    if let Some(grok) = raw.pointer_mut("/grok").and_then(Value::as_object_mut) {
        let dropped = grok.get("activity_dropped").and_then(Value::as_u64);
        let unparsed = grok.get("activity_unparsed").and_then(Value::as_u64);
        if let Some(slot) = grok.get_mut("activity").filter(|value| !value.is_null()) {
            let dropped =
                dropped.ok_or("/grok/activity_dropped is missing or not an unsigned integer")?;
            let unparsed =
                unparsed.ok_or("/grok/activity_unparsed is missing or not an unsigned integer")?;
            let value = std::mem::take(slot);
            let total_bytes = serde_json::to_vec(&value).map_err(|e| e.to_string())?.len();
            let entries: Vec<crate::worker::backend::grok::GrokActivity> =
                serde_json::from_value(value).map_err(|error| {
                    format!("grok activity does not match its recorded structure: {error}")
                })?;
            let summary =
                crate::worker::backend::grok::activity_summary(&entries, dropped, unparsed);
            fold_slot(task, slot, "/grok/activity", summary, total_bytes);
        }
    }
    for pointer in [
        "/native/before",
        "/native/after",
        "/claude/before",
        "/claude/after",
        "/codex/before",
        "/codex/after",
        "/antigravity/before",
        "/antigravity/after",
    ] {
        if let Some(slot) = raw.pointer_mut(pointer).filter(|value| !value.is_null()) {
            let value = std::mem::take(slot);
            let total_bytes = serde_json::to_vec(&value).map_err(|e| e.to_string())?.len();
            let observation: crate::worker::observation::GitObservation = serde_json::from_value(
                value,
            )
            .map_err(|error| {
                format!(
                    "git observation at {pointer} does not match its recorded structure: {error}"
                )
            })?;
            fold_slot(
                task,
                slot,
                pointer,
                git_observation_summary(&observation),
                total_bytes,
            );
        }
    }
    if let Some(slot) = raw
        .pointer_mut("/native/ownership_receipt")
        .filter(|value| !value.is_null())
    {
        let value = std::mem::take(slot);
        let total_bytes = serde_json::to_vec(&value).map_err(|e| e.to_string())?.len();
        let receipt: crate::process::OwnershipReceipt =
            serde_json::from_value(value).map_err(|error| {
                format!("ownership_receipt does not match its recorded structure: {error}")
            })?;
        fold_slot(
            task,
            slot,
            "/native/ownership_receipt",
            ownership_receipt_summary(&receipt),
            total_bytes,
        );
    }
    if let Some(slot) = raw
        .pointer_mut("/generic/owned_processes")
        .filter(|value| !value.is_null())
    {
        let value = std::mem::take(slot);
        let total_bytes = serde_json::to_vec(&value).map_err(|e| e.to_string())?.len();
        let processes: Vec<crate::process::OwnedProcess> =
            serde_json::from_value(value).map_err(|error| {
                format!("owned_processes does not match its recorded structure: {error}")
            })?;
        fold_slot(
            task,
            slot,
            "/generic/owned_processes",
            owned_processes_summary(&processes),
            total_bytes,
        );
    }
    Ok(())
}

fn first_line_trimmed(text: &str, max_chars: usize) -> Option<String> {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    Some(line.chars().take(max_chars).collect())
}

fn git_observation_summary(observation: &crate::worker::observation::GitObservation) -> Value {
    let status_lines = observation
        .status
        .text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count();
    let untracked = observation
        .status
        .text
        .lines()
        .filter(|line| line.starts_with("??"))
        .count();
    let diff_stat_tail =
        if !observation.diff_stat.truncated && observation.diff_stat.error.is_none() {
            observation
                .diff_stat
                .text
                .lines()
                .rev()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(|line| line.chars().take(160).collect::<String>())
        } else {
            None
        };
    let diff_stat_tail = diff_stat_tail.map(Value::String).unwrap_or(Value::Null);
    let errors = [
        &observation.head.error,
        &observation.status.error,
        &observation.diff_stat.error,
    ]
    .into_iter()
    .flatten()
    .filter(|error| !error.trim().is_empty())
    .map(|error| {
        json!(
            error
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(200)
                .collect::<String>()
        )
    })
    .collect::<Vec<_>>();
    json!({
        "head": first_line_trimmed(&observation.head.text, 80),
        "status_lines": status_lines,
        "untracked": untracked,
        "diff_stat_tail": diff_stat_tail,
        "truncated": observation.head.truncated
            || observation.status.truncated
            || observation.diff_stat.truncated,
        "errors": errors,
    })
}

/// Process counts plus the unhidden `not_exited` records, shared by the
/// receipt summary and the GenericAgent owned-process list so the two can
/// never drift apart. A process that never exited is a safety signal: its
/// whole record stays in the summary, none are hidden.
fn process_counts(summary: &mut Value, processes: &[crate::process::OwnedProcess]) {
    summary["processes"] = json!(processes.len());
    summary["exited"] = json!(processes.iter().filter(|process| process.exited).count());
    let not_exited = processes
        .iter()
        .filter(|process| !process.exited)
        .collect::<Vec<_>>();
    if !not_exited.is_empty() {
        summary["not_exited"] = json!(not_exited);
    }
}

fn ownership_receipt_summary(receipt: &crate::process::OwnershipReceipt) -> Value {
    let mut summary = json!({
        "adapter_pid": receipt.adapter_pid,
        "phase": receipt.phase,
    });
    process_counts(&mut summary, &receipt.processes);
    match receipt
        .diagnostic
        .as_deref()
        .filter(|diagnostic| !diagnostic.is_empty())
    {
        Some(diagnostic) => {
            if diagnostic.chars().count() > 300 {
                summary["diagnostic"] = json!(diagnostic.chars().take(300).collect::<String>());
                summary["diagnostic_truncated"] = json!(true);
            } else {
                summary["diagnostic"] = json!(diagnostic);
            }
        }
        None => summary["diagnostic"] = Value::Null,
    }
    summary
}

fn owned_processes_summary(processes: &[crate::process::OwnedProcess]) -> Value {
    let mut summary = json!({});
    process_counts(&mut summary, processes);
    summary
}
