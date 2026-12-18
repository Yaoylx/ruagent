//! The time of a context's last conversation message. Every save publishes
//! it next to `context.json` as `context.last_message.json`, so session
//! lists read one small file instead of parsing the context.
//!
//! Only conversation counts: user input, model output, runtime
//! continuations and legacy user/assistant records. Tool results never do
//! — the interrupted results crash recovery appends while a session is
//! being opened would otherwise pass the open off as a message — and
//! neither do runtime notices or memory snapshots.
use super::{ContextRole, Origin};
use crate::persist::AtomicCommitError;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const INDEX_VERSION: u32 = 1;

/// The list-format time (UTC, milliseconds, `Z`) of one message, when the
/// message is conversation and carries a valid RFC 3339 timestamp.
pub(crate) fn conversation_time(
    origin: Origin,
    role: ContextRole,
    timestamp: Option<&serde_json::Value>,
) -> Option<String> {
    let conversation = matches!(
        origin,
        Origin::UserInput | Origin::ModelOutput | Origin::RuntimeContinuation | Origin::Legacy
    ) && matches!(role, ContextRole::User | ContextRole::Assistant);
    if !conversation {
        return None;
    }
    normalize(timestamp?.as_str()?).ok()
}

/// One fixed-width spelling for every list time, so string order is time
/// order: message stamps are microsecond `+00:00`, metadata stamps
/// millisecond `Z`.
pub(crate) fn normalize(stamp: &str) -> Result<String, chrono::ParseError> {
    Ok(DateTime::parse_from_rfc3339(stamp)?
        .with_timezone(&Utc)
        .to_rfc3339_opts(SecondsFormat::Millis, true))
}

/// `context.json` -> `context.last_message.json`. The path arithmetic
/// does not require the anchor file to exist: journal sessions derive
/// the same index location from the anchor name.
pub(crate) fn index_path(context_path: &Path) -> PathBuf {
    context_path.with_extension("last_message.json")
}

/// The index path of a session directory, storage-format agnostic.
pub(crate) fn index_path_in(dir: &Path) -> PathBuf {
    index_path(&dir.join(super::journal::LEGACY_NAME))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IndexFile {
    version: u32,
    last_message_at: Option<String>,
}

/// A read index: `None` means the context has no conversation message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LastMessageIndex {
    pub(crate) last_message_at: Option<String>,
}

/// The index bytes for `last_message_at`.
pub(crate) fn encode(last_message_at: Option<&str>) -> String {
    serde_json::to_string(&IndexFile {
        version: INDEX_VERSION,
        last_message_at: last_message_at.map(str::to_owned),
    })
    .expect("the index record always serializes")
}

/// Overwrites the index of `context_path`. Only writers that own the
/// context — the session lock holder or an invisible staging directory —
/// may call this; the commit outcome tells a rename that happened from one
/// that did not.
pub(crate) fn write_index(
    dir: &Path,
    last_message_at: Option<&str>,
) -> Result<(), AtomicCommitError> {
    crate::persist::atomic_write_commit(&index_path_in(dir), &encode(last_message_at))
}

/// The index of `context_path`; `Ok(None)` when no index was published
/// yet. A malformed index is `InvalidData` — it is written atomically, so
/// damage is reported, never read as "no message".
pub(crate) fn read_index(dir: &Path) -> io::Result<Option<LastMessageIndex>> {
    let path = index_path_in(dir);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let invalid = |message: String| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {message}", path.display()),
        )
    };
    let file: IndexFile =
        serde_json::from_slice(&bytes).map_err(|error| invalid(error.to_string()))?;
    if file.version != INDEX_VERSION {
        return Err(invalid(format!(
            "unsupported last-message index version {}",
            file.version
        )));
    }
    let last_message_at = file
        .last_message_at
        .map(|stamp| {
            normalize(&stamp)
                .map_err(|error| invalid(format!("invalid last_message_at `{stamp}`: {error}")))
        })
        .transpose()?;
    Ok(Some(LastMessageIndex { last_message_at }))
}

#[derive(Deserialize)]
struct ScanContext {
    schema_version: u64,
    messages: Vec<ScanMessage>,
}

#[derive(Deserialize)]
struct ScanMessage {
    #[serde(default)]
    origin: Origin,
    role: ContextRole,
    #[serde(default)]
    metadata: ScanMetadata,
}

#[derive(Default, Deserialize)]
struct ScanMetadata {
    #[serde(default)]
    timestamp: Option<serde_json::Value>,
}

/// The last conversation time of the context file at `context_path`,
/// streamed through a minimal shape: only `schema_version` and each
/// message's origin, role and timestamp are deserialized, everything else
/// is skipped — a large context is never held as a value tree. The
/// version gate is the one `ContextState::load` applies, and V3 records
/// count as `Legacy` exactly as the load converts them.
pub(crate) fn scan(context_path: &Path) -> io::Result<Option<String>> {
    let file = fs::File::open(context_path)?;
    scan_json_reader(file, context_path)
}

/// Format-aware scan of a session directory: journal sessions replay the
/// journal, legacy sessions stream the json as before. Backfill uses
/// this so both formats are covered.
pub(crate) fn scan_dir(dir: &Path) -> io::Result<Option<String>> {
    if super::journal::canonical_journal_path(dir).is_file() {
        let state = super::journal::load_session(dir)
            .map_err(io::Error::other)?
            .state;
        return Ok(state.last_message_at());
    }
    scan(&dir.join(super::journal::LEGACY_NAME))
}

fn scan_json_reader(file: fs::File, context_path: &Path) -> io::Result<Option<String>> {
    let invalid = |message: String| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {message}", context_path.display()),
        )
    };
    let context: ScanContext = serde_json::from_reader(io::BufReader::new(file))
        .map_err(|error| invalid(error.to_string()))?;
    if context.schema_version == 4 {
        return Err(invalid(
            "UnsupportedDevelopmentFormat: unpublished V4 context is not migrated".into(),
        ));
    }
    if context.schema_version != 3
        && context.schema_version != u64::from(super::state::CONTEXT_SCHEMA_VERSION)
    {
        return Err(invalid(format!(
            "unsupported context schema version {}",
            context.schema_version
        )));
    }
    let legacy = context.schema_version == 3;
    Ok(context.messages.iter().rev().find_map(|message| {
        let origin = if legacy {
            Origin::Legacy
        } else {
            message.origin
        };
        conversation_time(origin, message.role, message.metadata.timestamp.as_ref())
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{CanonicalBlock, ContextMessage, ContextState, MessageId};
    use serde_json::json;

    fn message(origin: Origin, role: ContextRole, blocks: Vec<CanonicalBlock>) -> ContextMessage {
        ContextMessage {
            origin,
            id: MessageId::new(0),
            role,
            blocks,
            provenance: None,
            raw_payload: None,
            metadata: Default::default(),
        }
    }

    fn text(origin: Origin, role: ContextRole, text: &str) -> ContextMessage {
        message(
            origin,
            role,
            vec![CanonicalBlock::Text { text: text.into() }],
        )
    }

    fn call(call_id: &str) -> ContextMessage {
        message(
            Origin::ModelOutput,
            ContextRole::Assistant,
            vec![CanonicalBlock::ToolUse {
                name: "file_read".into(),
                call_id: call_id.into(),
                input: json!({"path": "a"}),
            }],
        )
    }

    /// The shape crash recovery (R6) appends while a session is opened.
    fn interrupted(call_id: &str) -> ContextMessage {
        message(
            Origin::ToolOutput,
            ContextRole::Tool,
            vec![CanonicalBlock::ToolResult {
                call_id: call_id.into(),
                content: json!({"error": "Interrupted", "cause": "unknown", "executed": "unknown"}),
                is_error: Some(true),
            }],
        )
    }

    fn scratch_context(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ruagent-last-message-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir.join("context.json")
    }

    #[test]
    fn conversation_time_counts_conversation_only_and_normalizes() {
        let stamp = json!("2026-03-01T10:00:00.123456+08:00");
        let normalized = Some("2026-03-01T02:00:00.123Z".to_owned());
        for (origin, role, expected) in [
            (Origin::UserInput, ContextRole::User, &normalized),
            (Origin::ModelOutput, ContextRole::Assistant, &normalized),
            (Origin::RuntimeContinuation, ContextRole::User, &normalized),
            (Origin::Legacy, ContextRole::User, &normalized),
            (Origin::Legacy, ContextRole::Assistant, &normalized),
            (Origin::Legacy, ContextRole::Tool, &None),
            (Origin::Legacy, ContextRole::System, &None),
            (Origin::ToolOutput, ContextRole::Tool, &None),
            (Origin::RuntimeData, ContextRole::User, &None),
            (Origin::MemorySnapshot, ContextRole::User, &None),
        ] {
            assert_eq!(
                &conversation_time(origin, role, Some(&stamp)),
                expected,
                "{origin:?}/{role:?}"
            );
        }
        for invalid in [json!("yesterday"), json!(42), json!(null)] {
            assert_eq!(
                conversation_time(Origin::UserInput, ContextRole::User, Some(&invalid)),
                None,
                "{invalid}"
            );
        }
        assert_eq!(
            conversation_time(Origin::UserInput, ContextRole::User, None),
            None
        );
        assert_eq!(
            normalize("2026-03-01T02:00:05.5+00:00").unwrap(),
            "2026-03-01T02:00:05.500Z"
        );
    }

    /// The newest counted message wins by position: tool results (R6's
    /// interrupted ones included) and runtime notices after it are
    /// skipped, and so is a counted message whose stamp is unusable.
    #[test]
    fn last_message_at_skips_tool_results_notices_and_bad_stamps() {
        let mut state = ContextState::new();
        assert_eq!(state.last_message_at(), None, "no message, no time");
        state
            .append_canonical_records(&[
                text(Origin::UserInput, ContextRole::User, "question"),
                call("c1"),
                interrupted("c1"),
                text(Origin::RuntimeData, ContextRole::User, "notice"),
            ])
            .unwrap();
        for (index, stamp) in [
            "2026-03-01T10:00:00.123456+08:00",
            "2026-03-01T02:00:05.5+00:00",
            "2026-03-01T03:00:00+00:00",
            "2026-03-01T04:00:00+00:00",
        ]
        .into_iter()
        .enumerate()
        {
            state.messages[index]
                .metadata
                .insert("timestamp".into(), json!(stamp));
        }
        assert_eq!(
            state.last_message_at().as_deref(),
            Some("2026-03-01T02:00:05.500Z"),
            "the model's tool call is the last conversation message"
        );
        state.messages[1]
            .metadata
            .insert("timestamp".into(), json!("yesterday"));
        assert_eq!(
            state.last_message_at().as_deref(),
            Some("2026-03-01T02:00:00.123Z"),
            "an unusable stamp falls back to the previous counted message"
        );
        state.messages[0].metadata.remove("timestamp");
        assert_eq!(state.last_message_at(), None);
    }

    /// The streamed scan answers what the full load answers — content
    /// refs in the persisted blocks are skipped, never decoded.
    #[test]
    fn scan_matches_the_load_for_v5_files() {
        let path = scratch_context("scan-v5");
        let mut state = ContextState::new();
        state
            .append_canonical_records(&[
                text(Origin::UserInput, ContextRole::User, "question"),
                text(
                    Origin::ModelOutput,
                    ContextRole::Assistant,
                    &"long answer ".repeat(20),
                ),
                call("c1"),
                interrupted("c1"),
            ])
            .unwrap();
        state.save_atomic(&path).unwrap();
        // The journal carries the long answer as a content-reference row.
        assert!(
            fs::read(
                path.parent()
                    .unwrap()
                    .join(crate::context::journal::JOURNAL_NAME)
            )
            .unwrap()
            .windows(b"$ruagent_content_ref".len())
            .any(|window| window == b"$ruagent_content_ref"),
            "the long answer is persisted as a content reference"
        );
        let loaded = ContextState::load(&path).unwrap();
        let scanned = scan_dir(path.parent().unwrap()).unwrap();
        assert!(scanned.is_some());
        assert_eq!(scanned, loaded.last_message_at());
    }

    /// A V3 file counts every record as `Legacy`, exactly as the load
    /// converts it: the trailing notice counts there, not in V5.
    #[test]
    fn scan_counts_v3_records_as_legacy_like_the_load() {
        let path = scratch_context("scan-v3");
        let mut state = ContextState::new();
        state
            .append_canonical_records(&[
                text(Origin::UserInput, ContextRole::User, "question"),
                text(Origin::ModelOutput, ContextRole::Assistant, "answer"),
                text(Origin::RuntimeData, ContextRole::User, "notice"),
            ])
            .unwrap();
        state.messages[1]
            .metadata
            .insert("timestamp".into(), json!("2026-03-01T01:00:00+00:00"));
        state.messages[2]
            .metadata
            .insert("timestamp".into(), json!("2026-03-01T02:00:00+00:00"));
        let exported = state.export_value().unwrap();
        let mut value = json!({});
        for key in [
            "next_message_sequence",
            "next_block_sequence",
            "messages",
            "blocks",
            "refs",
            "last_input_tokens",
        ] {
            if let Some(entry) = exported.get(key) {
                value[key] = entry.clone();
            }
        }
        value["schema_version"] = json!(3);
        fs::write(&path, serde_json::to_string(&value).unwrap()).unwrap();
        let loaded = ContextState::load(&path).expect("the V3 file loads");
        assert_eq!(
            loaded.last_message_at().as_deref(),
            Some("2026-03-01T02:00:00.000Z")
        );
        assert_eq!(scan(&path).unwrap(), loaded.last_message_at());
        assert_eq!(
            state.last_message_at().as_deref(),
            Some("2026-03-01T01:00:00.000Z"),
            "control: as V5 the notice does not count"
        );
    }

    #[test]
    fn scan_refuses_the_versions_the_load_refuses() {
        for (label, body) in [
            ("v4", json!({"schema_version": 4, "messages": []})),
            ("missing", json!({"messages": []})),
            ("string", json!({"schema_version": "5", "messages": []})),
            ("v6", json!({"schema_version": 6, "messages": []})),
        ] {
            let path = scratch_context(label);
            fs::write(&path, body.to_string()).unwrap();
            let error = scan(&path).expect_err(label);
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{label}: {error}");
            assert!(
                ContextState::load(&path).is_err(),
                "{label}: the load refuses it too"
            );
        }
        let path = scratch_context("v4-message");
        fs::write(
            &path,
            json!({"schema_version": 4, "messages": []}).to_string(),
        )
        .unwrap();
        assert!(
            scan(&path)
                .unwrap_err()
                .to_string()
                .contains("UnsupportedDevelopmentFormat")
        );
        assert_eq!(
            scan(&scratch_context("absent")).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn read_index_validates_and_normalizes() {
        let path = scratch_context("index");
        assert_eq!(
            read_index(path.parent().unwrap()).unwrap(),
            None,
            "no index published"
        );
        write_index(path.parent().unwrap(), None)
            .map_err(io::Error::from)
            .unwrap();
        assert_eq!(
            read_index(path.parent().unwrap()).unwrap(),
            Some(LastMessageIndex {
                last_message_at: None
            })
        );
        fs::write(
            index_path(&path),
            json!({"version": 1, "last_message_at": "2026-03-01T10:00:00+08:00"}).to_string(),
        )
        .unwrap();
        assert_eq!(
            read_index(path.parent().unwrap()).unwrap(),
            Some(LastMessageIndex {
                last_message_at: Some("2026-03-01T02:00:00.000Z".into())
            })
        );
        for broken in [
            json!({"version": 2, "last_message_at": null}).to_string(),
            json!({"version": 1, "last_message_at": "yesterday"}).to_string(),
            json!({"version": 1, "last_message_at": null, "extra": 1}).to_string(),
            json!({"last_message_at": null}).to_string(),
            "{".to_owned(),
        ] {
            fs::write(index_path(&path), &broken).unwrap();
            assert_eq!(
                read_index(path.parent().unwrap()).unwrap_err().kind(),
                io::ErrorKind::InvalidData,
                "{broken}"
            );
        }
    }
}
