use crate::context::{
    ContextState,
    query::{self, OutlineArgs, ReadArgs, ReadTarget, Record, Scope, Selector, Snapshot},
};
use serde_json::{Value, json};

pub(super) fn read_selector(args: &ReadArgs) -> Result<Selector, String> {
    use crate::context::identity::ObjectRef;
    let reference = match &args.target {
        ReadTarget::Message { r#ref } | ReadTarget::Object { r#ref } => Some(r#ref.as_str()),
        ReadTarget::Range { start_ref, .. } => Some(start_ref.as_str()),
        _ => None,
    };
    let scope = args.scope.unwrap_or_default();
    let mut selector = Selector::default();
    if let Some(reference) = reference {
        match ObjectRef::parse(reference)? {
            ObjectRef::Message(_) => {
                if scope != Scope::Session {
                    return Err(
                        "InvalidArguments: external messages require a fully qualified session reference".into()
                    );
                }
            }
            ObjectRef::SessionMessage { session_id, .. } => {
                if scope != Scope::ProjectSessions {
                    return Err(
                        "ScopeDenied: session reference requires project_sessions scope".into(),
                    );
                }
                selector.session_ids = Some(vec![session_id]);
            }
            ObjectRef::TaskDelivery(id) | ObjectRef::TaskEvent { task_id: id, .. } => {
                if scope != Scope::Tasks {
                    return Err("ScopeDenied: task reference requires tasks scope".into());
                }
                selector.task_ids = Some(vec![id]);
            }
            ObjectRef::ProjectTask { task, .. } => {
                if scope != Scope::Tasks {
                    return Err("ScopeDenied: task reference requires tasks scope".into());
                }
                let id = match *task {
                    ObjectRef::TaskDelivery(id) | ObjectRef::TaskEvent { task_id: id, .. } => id,
                    _ => return Err("invalid task ref".into()),
                };
                selector.task_ids = Some(vec![id]);
            }
            ObjectRef::Memory { project_id, .. } | ObjectRef::MemoryWiki { project_id, .. } => {
                selector.memory_scope = Some(
                    if project_id.is_some() {
                        "project"
                    } else {
                        "global"
                    }
                    .into(),
                );
                if scope != Scope::Memory {
                    return Err("ScopeDenied: memory reference requires memory scope".into());
                }
            }
            ObjectRef::LegacyMemory(_) | ObjectRef::UserEdit(_) => {
                return Err(
                    "InvalidArguments: read user_edit through its containing memory entry".into(),
                );
            }
        }
    }
    if let ReadTarget::Range { end_ref, .. } = &args.target {
        match (scope, ObjectRef::parse(end_ref)?) {
            (Scope::Session, ObjectRef::Message(_)) => {}
            (Scope::ProjectSessions, ObjectRef::SessionMessage { session_id, .. })
                if selector
                    .session_ids
                    .as_ref()
                    .is_some_and(|ids| ids.len() == 1 && ids.first() == Some(&session_id)) => {}
            _ => {
                return Err(
                    "InvalidArguments: range endpoints must belong to the same session".into(),
                );
            }
        }
    }
    if let ReadTarget::CallPair {
        session_id: Some(id),
        ..
    } = &args.target
    {
        if scope != Scope::ProjectSessions {
            return Err("InvalidArguments: session_id requires project_sessions".into());
        }
        selector.session_ids = Some(vec![id.clone()]);
    }
    Ok(selector)
}

pub(super) fn outline_selector(args: &OutlineArgs) -> Result<Selector, String> {
    let scope = args.scope.unwrap_or_default();
    let Some(selected) = &args.selector else {
        return if scope == Scope::Session {
            Ok(Selector::default())
        } else {
            Err(requirement(scope))
        };
    };
    let local_count = usize::from(selected.range.is_some())
        + usize::from(selected.block_id.is_some())
        + usize::from(selected.user_turn_id.is_some());
    let valid = match scope {
        Scope::Session => {
            local_count <= 1
                && selected.session_id.is_none()
                && selected.task_ids.is_none()
                && selected.memory_scope.is_none()
        }
        Scope::ProjectSessions => {
            local_count <= 1
                && selected.session_id.is_some()
                && selected.task_ids.is_none()
                && selected.memory_scope.is_none()
        }
        Scope::Tasks => {
            local_count == 0
                && selected.session_id.is_none()
                && selected.memory_scope.is_none()
                && selected.task_ids.is_some()
        }
        Scope::Memory => {
            local_count == 0
                && selected.session_id.is_none()
                && selected.task_ids.is_none()
                && selected.memory_scope.is_some()
        }
    };
    if !valid {
        return Err(if scope == Scope::Session {
            "InvalidArguments: scope=session accepts at most one of selector.range, \
             selector.block_id, selector.user_turn_id and no other selector field"
                .into()
        } else {
            requirement(scope)
        });
    }
    Ok(Selector {
        session_ids: selected.session_id.clone().map(|id| vec![id]),
        task_ids: selected.task_ids.clone(),
        memory_scope: selected.memory_scope.clone(),
    })
}
/// The exact combination rule of one scope, quoted both when the
/// selector is missing and when it mixes forbidden fields.
fn requirement(scope: Scope) -> String {
    match scope {
        Scope::Session => unreachable!("a missing selector is valid in session scope"),
        Scope::ProjectSessions => {
            "InvalidArguments: scope=project_sessions requires selector.session_id, plus at most \
             one of selector.range, selector.block_id, selector.user_turn_id; no other selector field"
                .into()
        }
        Scope::Tasks => {
            "InvalidArguments: scope=tasks requires selector.task_ids and accepts no other selector field"
                .into()
        }
        Scope::Memory => {
            "InvalidArguments: scope=memory requires selector.memory_scope and accepts no other selector field"
                .into()
        }
    }
}

pub(super) fn outline_result(
    _state: &ContextState,
    source: &Snapshot,
    args: &OutlineArgs,
) -> Result<Value, String> {
    // Cropping (at most one of range/block/user_turn applies) builds one
    // narrowed snapshot borrowing all positions from the shared original;
    // the uncropped path passes the shared snapshot through unchanged.
    let mut cropped: Option<Snapshot> = None;
    if let Some(selected) = &args.selector {
        let prefix = selected
            .session_id
            .as_ref()
            .map(|id| format!("s{id}/"))
            .unwrap_or_default();
        if let Some(range) = &selected.range {
            let start = source
                .records
                .iter()
                .position(|record| record.identity.r#ref == format!("{prefix}{}", range.start_ref))
                .ok_or("UnknownRef: outline range start")?;
            let end = source
                .records
                .iter()
                .position(|record| record.identity.r#ref == format!("{prefix}{}", range.end_ref))
                .ok_or("UnknownRef: outline range end")?;
            if start > end {
                return Err("InvalidArguments: reversed outline range".into());
            }
            cropped = Some(Snapshot {
                revision: source.revision.clone(),
                records: source.records[start..=end].to_vec(),
                warnings: source.warnings.clone(),
            });
        }
        if let Some(block) = &selected.block_id {
            let reference = format!("{prefix}{block}");
            let records = source
                .records
                .iter()
                .filter(|record| {
                    record.identity.r#ref == reference
                        || record.identity.covered_by.as_ref() == Some(&reference)
                })
                .cloned()
                .collect::<Vec<_>>();
            if records.is_empty() {
                return Err("UnknownRef: outline block".into());
            }
            cropped = Some(Snapshot {
                revision: source.revision.clone(),
                records,
                warnings: source.warnings.clone(),
            });
        }
        if let Some(turn) = &selected.user_turn_id {
            let reference = format!("{prefix}{turn}");
            let start = source
                .records
                .iter()
                .position(|record| {
                    record.identity.r#ref == reference
                        && record.identity.record_type == "user_input"
                })
                .ok_or("UnknownRef: real user turn")?;
            let end = source.records[start + 1..]
                .iter()
                .position(|record| record.identity.record_type == "user_input")
                .map(|index| start + 1 + index)
                .unwrap_or(source.records.len());
            cropped = Some(Snapshot {
                revision: source.revision.clone(),
                records: source.records[start..end].to_vec(),
                warnings: source.warnings.clone(),
            });
        }
    }
    let source = cropped.as_ref().unwrap_or(source);
    query::outline(source, args)
}

/// Recency ordering for task outlines: groups by the task part of the
/// ref (which carries the project prefix in review mode, so same-named
/// tasks in different projects stay distinct groups). Each task's time
/// key is computed once here, never per comparison; the group order then
/// sorts by that key with a stable sort so delivery-first and the
/// original event order survive inside the group. Times come only from
/// the records present — records the review window already filtered out
/// never contribute, so nothing outside the window leaks into ordering.
pub(super) fn sort_recent_tasks(records: &mut [Record]) {
    use std::collections::BTreeMap;
    type Time = chrono::DateTime<chrono::Utc>;
    let parse_time = |record: &Record| {
        record
            .identity
            .timestamp
            .as_deref()
            .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
            .map(|time| time.with_timezone(&chrono::Utc))
    };
    fn group_of(record: &Record) -> &str {
        record
            .identity
            .r#ref
            .split('/')
            .next()
            .unwrap_or(record.identity.r#ref.as_str())
    }
    // One pass per task group: the delivery record's time (the task's
    // updated_at) outranks event times; without it the latest parseable
    // event time decides. Nothing else is ever consulted.
    let mut keys: BTreeMap<String, (Option<Time>, Option<Time>, String)> = BTreeMap::new();
    for record in records.iter() {
        let group = group_of(record);
        // `t<task>` or `project:<key>:t<task>` — the id follows the final
        // `t` component of the task ref shape.
        let task_part = group.rsplit(':').next().unwrap_or(group);
        let task_id = task_part.strip_prefix('t').unwrap_or(task_part);
        let entry = keys
            .entry(group.to_owned())
            .or_insert_with(|| (None, None, task_id.to_owned()));
        let time = parse_time(record);
        if record.identity.r#ref.ends_with("/delivery") {
            if let Some(time) = time {
                entry.0 = Some(time);
            }
        } else if let Some(time) = time {
            entry.1 = Some(entry.1.map_or(time, |current: Time| current.max(time)));
        }
    }
    let keys: BTreeMap<String, (Option<Time>, String)> = keys
        .into_iter()
        .map(|(group, (delivery, events, task_id))| (group, (delivery.or(events), task_id)))
        .collect();
    records.sort_by(|left, right| {
        let left_key = &keys[group_of(left)];
        let right_key = &keys[group_of(right)];
        // Time descending with unknown last (`Option` orders None before
        // Some, so the reversed comparison ends with the unknowns), then
        // ascending task id and group prefix. The sort is stable: within
        // one group delivery-first and the original event order survive.
        right_key
            .0
            .cmp(&left_key.0)
            .then_with(|| left_key.1.cmp(&right_key.1))
            .then_with(|| group_of(left).cmp(group_of(right)))
    });
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DeliveryArgs {
    pub project_id: Option<String>,
    pub task_id: String,
    pub field: Option<String>,
    pub cursor: Option<String>,
}

pub(super) fn delivery_result(mut source: Snapshot, args: DeliveryArgs) -> Result<Value, String> {
    let field = args.field.as_deref().unwrap_or("summary");
    let mut pointers = match field {
        "summary" => vec!["/last_result/summary"],
        "final_message" => vec![
            "/received/final_message",
            "/pi/outcome/final_message",
            "/generic/final_message",
            "/claude/outcome/final_message",
            "/codex/outcome/final_message",
            "/antigravity/outcome/final_message",
            "/grok/outcome/final_message",
        ],
        "delivery" => vec![
            "/received/delivery",
            "/pi/outcome/delivery",
            "/generic/delivery",
            "/claude/outcome/delivery",
            "/codex/outcome/delivery",
            "/antigravity/outcome/delivery",
        ],
        _ => return Err("InvalidArguments: delivery field".into()),
    };
    let reference = format!("t{}/delivery", args.task_id);
    let record = source
        .records
        .iter_mut()
        .find(|record| {
            record.identity.r#ref == reference
                || record.identity.r#ref.ends_with(&format!(":{reference}"))
        })
        .ok_or("UnknownRef: saved task delivery")?;
    if field == "summary" {
        let summary = record
            .raw
            .pointer("/last_result/summary")
            .and_then(Value::as_str);
        if summary.is_some()
            && [
                "/pi/outcome/final_message",
                "/generic/final_message",
                "/claude/outcome/final_message",
                "/codex/outcome/final_message",
                "/antigravity/outcome/final_message",
                "/grok/outcome/final_message",
            ]
            .into_iter()
            .any(|pointer| summary == record.raw.pointer(pointer).and_then(Value::as_str))
        {
            pointers.insert(0, "/received/final_message");
        } else if summary.is_some()
            && [
                "/pi/outcome/delivery",
                "/generic/delivery",
                "/claude/outcome/delivery",
                "/codex/outcome/delivery",
                "/antigravity/outcome/delivery",
            ]
            .into_iter()
            .any(|pointer| summary == record.raw.pointer(pointer).and_then(Value::as_str))
        {
            pointers.insert(0, "/received/delivery");
        }
    }
    // A run that streamed nothing still parses an empty `/received/…`
    // copy (the received store always materializes "delivery": ""); an
    // empty copy is the ABSENCE of text, so the first non-empty fallback
    // wins. Only when every copy is empty does the first saved string —
    // the legitimately empty field — answer.
    let mut text = pointers
        .iter()
        .find_map(|pointer| {
            record
                .raw
                .pointer(pointer)
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
        })
        .or_else(|| {
            pointers
                .iter()
                .find_map(|pointer| record.raw.pointer(pointer).and_then(Value::as_str))
        })
        .ok_or("UnknownRef: task field was not saved")?
        .to_owned();
    // An Antigravity record with partial copies in both stores can keep
    // the longer text in the other one (bounded outcome vs received
    // prefix); the longer surviving copy wins, matching the delivery
    // view's completeness rule. For `summary` the comparison applies
    // only when the summary was resolved as a copy of assistant output
    // (the pointers above then start with a `/received/` copy): a
    // summary that is not such a copy is the operator's own text and is
    // never replaced by outcome text.
    let antigravity_incomplete = record
        .raw
        .pointer("/antigravity/events_truncated")
        .and_then(Value::as_bool)
        == Some(true)
        || record
            .raw
            .pointer("/antigravity/outcome/truncated")
            .and_then(Value::as_bool)
            == Some(true);
    let summary_is_copy = field == "summary"
        && matches!(
            pointers.first(),
            Some(&"/received/final_message") | Some(&"/received/delivery")
        );
    if antigravity_incomplete
        && (field != "summary" || summary_is_copy)
        && let Some(other) = record
            .raw
            .pointer(match field {
                "final_message" => "/antigravity/outcome/final_message",
                _ => "/antigravity/outcome/delivery",
            })
            .and_then(Value::as_str)
        && other.len() > text.len()
    {
        text = other.to_owned();
    }
    let total_bytes = text.len();
    let total_chars = text.chars().count();
    let content_ref = query::digest(&text)?;
    source.revision = query::digest(&(&source.revision, field, &content_ref))?;
    record.identity.object_revision =
        query::digest(&(&record.identity.object_revision, field, &content_ref))?;
    record.parts = vec![query::Part {
        text: text.clone(),
        decoded: None,
        raw: Value::String(text),
        unreadable: false,
        tool_name: None,
        call_id: None,
    }];
    record.identity.raw_form = "original_text".into();
    let identity = record.identity.clone();
    let read = ReadArgs {
        project_id: args.project_id.clone(),
        scope: Some(Scope::Tasks),
        target: ReadTarget::Object {
            r#ref: identity.r#ref.clone(),
        },
        view: None,
        part: None,
        pointer: None,
        lines: Some(query::Lines {
            start: Some(1),
            count: Some(usize::MAX),
        }),
        cursor: args.cursor,
    };
    // The pager measures the final delivery envelope, not an intermediate read
    // page. There is no second truncation pass or hidden larger page profile.
    query::read_rendered(&source, &read, true, |result| {
        let text = result["parts"]
            .as_array()
            .expect("read page has parts")
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<String>();
        json!({
            "snapshot_revision": result["snapshot_revision"],
            "identity": identity,
            "field": field,
            "content_ref": content_ref,
            "text": text,"total_bytes":total_bytes,"total_chars":total_chars,"completeness":identity.completeness,
            "next_cursor": result["next_cursor"],"warnings":result["warnings"],
        })
    })
}
