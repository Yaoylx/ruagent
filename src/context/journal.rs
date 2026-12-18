//! Append-only single-file incremental storage for the context state
//! (P4b, plan `context-p4b-production.md` R2).
//!
//! `context.journal` replaces the whole-file `context.json` rewrite: every
//! commit appends one mutation frame plus one commit frame and syncs once.
//! A commit is in effect only when a strictly validated commit frame whose
//! transaction fields match its mutation sequence exactly closes it.
//! Damaged framing is classified deterministically: incomplete tails are
//! recoverable (and quarantined before truncation), every complete bad
//! frame fails closed.

use super::state::ContextState;
use super::{ContextError, ContextMessage};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub(crate) const JOURNAL_NAME: &str = "context.journal";
pub(crate) const LEGACY_NAME: &str = "context.json";
const MAGIC: [u8; 4] = *b"RJ1F";
const HEADER_LEN: usize = 17;
const TYPE_HEADER: u8 = 0x01;
const TYPE_MUTATION: u8 = 0x02;
const TYPE_COMMIT: u8 = 0x03;
const FORMAT_V: u64 = 1;
/// Strings at or above this length leave the message row as content
/// objects, exactly the persisted-V5 projection rule (`content.rs`).
const CONTENT_REF_MIN: usize = 128;

/// The journal of one context anchor path. Storage is per-anchor: the
/// journal of `.../context.json` is `.../context.journal` in the same
/// directory, and every other anchor name derives its own journal the
/// same way, so two independent stores can never share one journal.
pub(crate) fn journal_path(anchor: &Path) -> PathBuf {
    anchor.with_extension("journal")
}
/// The legacy json sibling of the journal of `anchor` — the anchor
/// itself.
pub(crate) fn legacy_path(anchor: &Path) -> PathBuf {
    anchor.to_path_buf()
}
/// The session-directory journal of the canonical anchor, for the
/// format-detection entry points that only know the directory.
pub(crate) fn canonical_journal_path(dir: &Path) -> PathBuf {
    journal_path(&dir.join(LEGACY_NAME))
}
fn lock_path(anchor: &Path) -> PathBuf {
    legacy_path(anchor).with_extension("write.lock")
}

// ---------- typed source token (replaces the bare file hash) ----------

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SourceToken {
    Legacy {
        hash: String,
        schema_version: u32,
    },
    Store {
        store_id: String,
        rev: u64,
        salt: String,
    },
}

impl SourceToken {
    pub(crate) fn wire(&self) -> String {
        match self {
            SourceToken::Legacy { hash, .. } => hash.clone(),
            SourceToken::Store {
                store_id,
                rev,
                salt,
            } => format!("s1:{store_id}:{rev}:{salt}"),
        }
    }
}

fn corrupt(offset: u64, detail: impl std::fmt::Display) -> ContextError {
    ContextError::Serialization(format!("JournalCorrupt: {detail} at offset {offset}"))
}
fn unsupported(detail: impl std::fmt::Display) -> ContextError {
    ContextError::Serialization(format!("JournalUnsupported: {detail}"))
}

/// Whether the error reports a corrupt or foreign-format store — the
/// failures that must fail closed even at permissive boundaries like
/// the open-time opportunistic compaction. Everything else — lock
/// contention, io errors, quarantine conflicts, replace failures —
/// means the store itself is intact and the maintenance may simply be
/// deferred. `JournalVerification` is fail closed too: a replacement
/// candidate that does not replay to its own rows is a defect of the
/// store pipeline, never a reason to open the session over unverified
/// bytes.
pub(crate) fn is_corruption(error: &ContextError) -> bool {
    match error {
        ContextError::Serialization(message) => {
            message.starts_with("JournalCorrupt")
                || message.starts_with("JournalUnsupported")
                || message.starts_with("JournalVerification")
        }
        _ => false,
    }
}
fn io_error(context: &str, error: std::io::Error) -> ContextError {
    ContextError::Persistence(format!("{context}: {error}"))
}

// ---------- frame codec ----------

fn crc32(bytes: &[u8]) -> u32 {
    crc32fast::hash(bytes)
}

fn encode_frame(ftype: u8, payload: &[u8]) -> Vec<u8> {
    let len = payload.len() as u32;
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&len.to_le_bytes());
    out.push(ftype);
    let hcrc = crc32(&out[4..9]);
    out.extend_from_slice(&hcrc.to_le_bytes());
    let mut crc_input = Vec::with_capacity(1 + payload.len());
    crc_input.push(ftype);
    crc_input.extend_from_slice(payload);
    out.extend_from_slice(&crc32(&crc_input).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

pub(crate) struct JournalMeta {
    pub store_id: String,
    pub migrated_from: Option<(u32, String)>,
}

fn parse_header_payload(payload: &[u8], pos: u64) -> Result<JournalMeta, ContextError> {
    let value: Value = serde_json::from_slice(payload)
        .map_err(|e| corrupt(pos, format!("header payload is not valid JSON: {e}")))?;
    let object = value
        .as_object()
        .ok_or_else(|| corrupt(pos, "header is not an object"))?;
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    if keys != ["migrated_from", "store", "v"] {
        return Err(corrupt(
            pos,
            "header keys are not exactly v/store/migrated_from",
        ));
    }
    let v = object["v"]
        .as_u64()
        .ok_or_else(|| corrupt(pos, "header v"))?;
    if v != FORMAT_V {
        return Err(unsupported(format!("header format v{v}")));
    }
    let store_id = object["store"]
        .as_str()
        .ok_or_else(|| corrupt(pos, "header store id"))?
        .to_owned();
    // The store id is a canonical RFC4122-variant UUID v4 — the only
    // shape the writers mint (`Uuid::new_v4` is always RFC4122). A nil
    // uuid, another version or variant (NCS, Microsoft, future), or a
    // non-canonical spelling (uppercase, braces) parses as *a* uuid
    // but is foreign content, never a store identity this format wrote.
    let parsed = uuid::Uuid::parse_str(&store_id)
        .map_err(|_| corrupt(pos, "header store id is not a uuid"))?;
    if parsed.get_version_num() != 4
        || parsed.get_variant() != uuid::Variant::RFC4122
        || parsed.to_string() != store_id
    {
        return Err(corrupt(pos, "header store id is not a canonical uuid v4"));
    }
    let migrated_from = match &object["migrated_from"] {
        Value::Null => None,
        value => {
            let object = value
                .as_object()
                .ok_or_else(|| corrupt(pos, "migrated_from is not an object or null"))?;
            let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
            keys.sort_unstable();
            if keys != ["schema", "sha256"] {
                return Err(corrupt(
                    pos,
                    "migrated_from keys are not exactly schema/sha256",
                ));
            }
            let schema = object["schema"]
                .as_u64()
                .ok_or_else(|| corrupt(pos, "migrated_from schema"))?;
            if schema != 3 && schema != 5 {
                return Err(corrupt(pos, "migrated_from schema is not 3 or 5"));
            }
            let sha256 = object["sha256"]
                .as_str()
                .ok_or_else(|| corrupt(pos, "migrated_from sha256"))?;
            if !is_lower_hex(sha256, 64) {
                return Err(corrupt(
                    pos,
                    "migrated_from sha256 is not a 64-digit lowercase hex sha256",
                ));
            }
            Some((schema as u32, sha256.to_owned()))
        }
    };
    Ok(JournalMeta {
        store_id,
        migrated_from,
    })
}

struct CommitFields {
    rev: u64,
    salt: String,
    mut_count: u64,
    mut_bytes: u64,
    mut_crc: u32,
}

fn parse_commit_payload(payload: &[u8], pos: u64) -> Result<CommitFields, ContextError> {
    let value: Value = serde_json::from_slice(payload)
        .map_err(|e| corrupt(pos, format!("commit payload is not valid JSON: {e}")))?;
    let object = value
        .as_object()
        .ok_or_else(|| corrupt(pos, "commit is not an object"))?;
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    if keys != ["mut_bytes", "mut_count", "mut_crc", "rev", "salt", "v"] {
        return Err(corrupt(pos, "commit keys mismatch"));
    }
    let v = object["v"]
        .as_u64()
        .ok_or_else(|| corrupt(pos, "commit v is not a number"))?;
    if v != FORMAT_V {
        return Err(unsupported(format!("commit format v{v}")));
    }
    let number = |key: &str| -> Result<u64, ContextError> {
        object[key]
            .as_u64()
            .ok_or_else(|| corrupt(pos, format!("commit {key} is not an unsigned integer")))
    };
    let salt = object["salt"]
        .as_str()
        .ok_or_else(|| corrupt(pos, "commit salt"))?;
    if !is_lower_hex(salt, 16) {
        return Err(corrupt(pos, "commit salt is not 16 lowercase hex digits"));
    }
    Ok(CommitFields {
        rev: number("rev")?,
        salt: salt.to_owned(),
        mut_count: number("mut_count")?,
        mut_bytes: number("mut_bytes")?,
        mut_crc: u32::try_from(number("mut_crc")?)
            .map_err(|_| corrupt(pos, "commit mut_crc exceeds u32"))?,
    })
}

/// The exact lowercase-hex shape the writers produce (`sha256_hex`, the
/// commit salt). Validating it keeps byte-shaped junk out of identity
/// fields: the strict schema never accepts a salt or digest it could not
/// have written itself.
fn is_lower_hex(text: &str, digits: usize) -> bool {
    text.len() == digits
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The exact key set of the `scalars` group (plan §4.3). Writers emit
/// exactly these keys in `scalars_of`; a replayed group with any other
/// key — or any missing key — is not the current format.
const SCALAR_KEYS: [&str; 14] = [
    "cache_anchors",
    "counting_method",
    "last_input_tokens",
    "last_input_tokens_method",
    "legacy_last_input_tokens",
    "memory_revision",
    "model_identity",
    "new_memory_rules",
    "next_block_sequence",
    "next_message_sequence",
    "next_ref_sequence",
    "schema_version",
    "thinking_cutoff",
    "view_revision",
];

/// Strict type validation of the scalars group inside a mutation frame.
/// A crc-valid frame whose scalars do not match the current format —
/// unknown keys, wrong types, a foreign schema version — fails closed at
/// scan time, wherever the frame sits: replaying it would silently adopt
/// or silently drop data that is not part of the current format (plan
/// §5.2 case five).
fn validate_scalars_value(value: &Value, pos: u64) -> Result<(), ContextError> {
    let object = value
        .as_object()
        .ok_or_else(|| corrupt(pos, "scalars value is not an object"))?;
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    if keys != SCALAR_KEYS {
        return Err(corrupt(pos, "scalars keys are not the exact current set"));
    }
    let schema = object["schema_version"]
        .as_u64()
        .ok_or_else(|| corrupt(pos, "scalars schema_version is not an unsigned integer"))?;
    if schema != u64::from(super::state::CONTEXT_SCHEMA_VERSION) {
        return Err(unsupported(format!(
            "scalars schema_version {schema} is not the current version"
        )));
    }
    for key in [
        "next_message_sequence",
        "next_block_sequence",
        "next_ref_sequence",
        "view_revision",
        "memory_revision",
    ] {
        if object[key].as_u64().is_none() {
            return Err(corrupt(
                pos,
                format!("scalars {key} is not an unsigned integer"),
            ));
        }
    }
    for key in [
        "last_input_tokens",
        "legacy_last_input_tokens",
        "thinking_cutoff",
    ] {
        if !(object[key].is_null() || object[key].as_u64().is_some()) {
            return Err(corrupt(
                pos,
                format!("scalars {key} is not an unsigned integer or null"),
            ));
        }
    }
    if !(object["model_identity"].is_null() || object["model_identity"].is_string()) {
        return Err(corrupt(
            pos,
            "scalars model_identity is not a string or null",
        ));
    }
    for key in ["last_input_tokens_method", "counting_method"] {
        if !object[key].is_string() {
            return Err(corrupt(pos, format!("scalars {key} is not a string")));
        }
    }
    strict_roundtrip::<super::cache::CacheAnchors>(&object["cache_anchors"], pos, "cache anchors")?;
    if !object["new_memory_rules"].is_array() {
        return Err(corrupt(pos, "scalars new_memory_rules is not an array"));
    }
    Ok(())
}

/// Round-trip strictness of one typed row: the value must decode as `T`
/// and re-encode to EXACTLY the same JSON. Writers emit rows by
/// serializing `T`, so their own output round-trips stably by
/// construction; anything serde would silently drop (unknown keys),
/// coerce (wrong types that happen to fit) or invent (missing defaulted
/// keys) shows up as a mismatch or a decode error. This is how the
/// strict schema rejects foreign rows without denying unknown fields on
/// the shared serde types themselves, which the legacy json reader must
/// keep lenient.
fn strict_roundtrip<T>(value: &Value, pos: u64, what: &str) -> Result<(), ContextError>
where
    T: serde::de::DeserializeOwned + serde::Serialize,
{
    let decoded: T = serde_json::from_value(value.clone())
        .map_err(|e| corrupt(pos, format!("{what} does not decode: {e}")))?;
    let encoded = serde_json::to_value(&decoded)
        .map_err(|e| corrupt(pos, format!("{what} does not re-encode: {e}")))?;
    if &encoded != value {
        return Err(corrupt(
            pos,
            format!("{what} is not the canonical serialization of its type"),
        ));
    }
    Ok(())
}

/// RFC 6901 pointer shape: empty or `/`-prefixed segments, `~` only
/// ever as the escapes `~0`/`~1` — exactly what `capture_json` emits.
fn valid_json_pointer(pointer: &str) -> bool {
    if pointer.is_empty() {
        return true;
    }
    if !pointer.starts_with('/') {
        return false;
    }
    let bytes = pointer.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'~' {
            match bytes.get(index + 1) {
                Some(b'0') | Some(b'1') => index += 2,
                _ => return false,
            }
        } else {
            index += 1;
        }
    }
    true
}

/// Strict shape validation of one projected message row: exact wrapper
/// keys, a canonical message ref, content pointers that exist and carry
/// exactly the interned placeholder object, and a message body that is
/// the canonical serialization of `ContextMessage` once the placeholders
/// are substituted. Unknown keys anywhere — the audit's accepted
/// corruption — break the round-trip and fail closed.
fn validate_message_row(row: &Value, pos: u64) -> Result<(), ContextError> {
    let object = row
        .as_object()
        .ok_or_else(|| corrupt(pos, "message row is not an object"))?;
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    if keys != ["content_refs", "msg", "ref"] {
        return Err(corrupt(
            pos,
            "message row keys are not exactly msg/content_refs/ref",
        ));
    }
    let reference = row["ref"]
        .as_str()
        .ok_or_else(|| corrupt(pos, "message row ref is not a string"))?;
    super::refs::MessageRef::parse(reference)
        .map_err(|_| corrupt(pos, "message row ref is not a canonical message ref"))?;
    let mut msg = row["msg"].clone();
    if !msg.is_object() {
        return Err(corrupt(pos, "message row msg is not an object"));
    }
    let content_refs = row["content_refs"]
        .as_array()
        .ok_or_else(|| corrupt(pos, "message row content_refs is not an array"))?;
    for entry in content_refs {
        let pointer = entry
            .as_str()
            .ok_or_else(|| corrupt(pos, "content_refs entry is not a string"))?;
        if !valid_json_pointer(pointer) {
            return Err(corrupt(
                pos,
                "content_refs entry is not a valid JSON pointer",
            ));
        }
        let slot = msg
            .pointer(pointer)
            .ok_or_else(|| corrupt(pos, "content_refs pointer is unavailable"))?;
        let ref_object = slot
            .as_object()
            .ok_or_else(|| corrupt(pos, "content_refs slot is not a content ref object"))?;
        if ref_object.len() != 1
            || !ref_object
                .get("$ruagent_content_ref")
                .and_then(Value::as_str)
                .is_some_and(|hash| is_lower_hex(hash, 64))
        {
            return Err(corrupt(
                pos,
                "content_refs slot is not exactly a content reference",
            ));
        }
        // The placeholder stands in for a string. Substituting an empty
        // string yields the canonical message shape the strict round-trip
        // validates; the placeholder object itself could never decode as
        // the string field it replaced.
        *msg.pointer_mut(pointer).expect("pointer resolves") = Value::String(String::new());
    }
    // serde cannot distinguish an explicit `"raw_payload":null` from an
    // omitted key when decoding `Option<Value>` — both come back `None`
    // and re-encode to nothing, so the parent writer's legal output
    // (it really emitted the explicit null for `Some(Value::Null)`)
    // could never survive a strict round-trip. Strip exactly this one
    // key when it is an explicit null: a compatibility normalization
    // of serde's null/omitted asymmetry, not a semantic simplification
    // — the strict round-trip still rejects every unknown key, wrong
    // type and non-canonical shape, and `provenance: null` in
    // particular keeps failing closed because no writer ever emitted
    // it (that field is typed, not `Option<Value>`).
    if let Some(object) = msg.as_object_mut()
        && object.get("raw_payload").is_some_and(Value::is_null)
    {
        object.remove("raw_payload");
    }
    strict_roundtrip::<ContextMessage>(&msg, pos, "message row")?;
    Ok(())
}

/// Strict shape validation of one input-item row: exactly a two-element
/// array of the item digest (64-digit lowercase hex sha256, what
/// `query::digest` produces) and its token estimate.
fn validate_input_item_row(row: &Value, pos: u64) -> Result<(), ContextError> {
    let array = row
        .as_array()
        .ok_or_else(|| corrupt(pos, "input item row is not an array"))?;
    if array.len() != 2 {
        return Err(corrupt(pos, "input item row is not a digest/estimate pair"));
    }
    let digest = array[0]
        .as_str()
        .ok_or_else(|| corrupt(pos, "input item digest is not a string"))?;
    if !is_lower_hex(digest, 64) {
        return Err(corrupt(
            pos,
            "input item digest is not a 64-digit lowercase hex sha256",
        ));
    }
    if array[1].as_u64().is_none() {
        return Err(corrupt(
            pos,
            "input item estimate is not an unsigned integer",
        ));
    }
    Ok(())
}

/// Strict shape validation of one growth-collection row.
fn validate_row(collection: &str, row: &Value, pos: u64) -> Result<(), ContextError> {
    match collection {
        "messages" => validate_message_row(row, pos),
        "blocks" => strict_roundtrip::<super::CompressionBlock>(row, pos, "compression block"),
        "usage" => strict_roundtrip::<super::request_budget::UsageRecord>(row, pos, "usage record"),
        "turns" => strict_roundtrip::<super::transaction::ProtocolTurn>(row, pos, "protocol turn"),
        "groups" => {
            strict_roundtrip::<super::transaction::ResponseGroup>(row, pos, "response group")
        }
        "input_items" => validate_input_item_row(row, pos),
        other => Err(corrupt(pos, format!("unknown growth collection `{other}`"))),
    }
}

/// Strict shape validation of one bounded-key value. `manifest_head` is
/// the manifest without its input items: null when no request ever went
/// out, otherwise exactly a `RequestManifest` serialization minus the
/// `input_items` key (the items live as positional rows). Every other
/// key is the canonical serialization of its type.
fn validate_set_value(key: &str, value: &Value, pos: u64) -> Result<(), ContextError> {
    match key {
        "manifest_head" => {
            if value.is_null() {
                return Ok(());
            }
            let head = value
                .as_object()
                .ok_or_else(|| corrupt(pos, "manifest head is not an object or null"))?;
            if head.contains_key("input_items") {
                return Err(corrupt(pos, "manifest head carries input_items"));
            }
            let mut full = value.clone();
            full.as_object_mut()
                .expect("an object")
                .insert("input_items".into(), Value::Array(Vec::new()));
            let decoded: super::request_budget::RequestManifest =
                serde_json::from_value(full.clone())
                    .map_err(|e| corrupt(pos, format!("manifest head does not decode: {e}")))?;
            let encoded = serde_json::to_value(&decoded)
                .map_err(|e| corrupt(pos, format!("manifest head does not re-encode: {e}")))?;
            let mut stripped = encoded;
            if let Some(object) = stripped.as_object_mut() {
                object.remove("input_items");
            }
            if &stripped != value {
                return Err(corrupt(
                    pos,
                    "manifest head is not the canonical serialization of its type",
                ));
            }
            Ok(())
        }
        "working_state" => {
            strict_roundtrip::<super::working_state::WorkingState>(value, pos, "working state")
        }
        "budget_state" => {
            strict_roundtrip::<super::request_budget::BudgetState>(value, pos, "budget state")
        }
        "memory_prefix" => {
            strict_roundtrip::<super::memory_prefix::MemoryPrefix>(value, pos, "memory prefix")
        }
        other => Err(corrupt(pos, format!("unknown bounded key `{other}`"))),
    }
}

/// Strict shape validation of one mutation payload. Ops semantics are
/// verified when applied; here every op must be a known verb with the
/// right arity AND row-level schema so that unknown future content
/// fails closed — a crc-valid frame whose rows are wrong never becomes
/// part of committed history nor a legal uncommitted tail.
fn validate_mutation_payload(payload: &[u8], pos: u64) -> Result<(), ContextError> {
    let value: Value = serde_json::from_slice(payload)
        .map_err(|e| corrupt(pos, format!("mutation payload is not valid JSON: {e}")))?;
    let ops = value
        .as_array()
        .ok_or_else(|| corrupt(pos, "mutation payload is not an array"))?;
    for op in ops {
        let op = op
            .as_array()
            .ok_or_else(|| corrupt(pos, "op is not an array"))?;
        let verb = op
            .first()
            .and_then(Value::as_str)
            .ok_or_else(|| corrupt(pos, "op verb is not a string"))?;
        let growth = op.get(1).and_then(Value::as_str).is_some_and(|c| {
            matches!(
                c,
                "messages" | "blocks" | "usage" | "turns" | "groups" | "input_items"
            )
        });
        let arity_ok = match verb {
            // trunc: [verb, collection, count]; app: [verb, collection,
            // row]; upd: [verb, collection, index, row].
            "trunc" => op.len() == 3 && growth && op[2].as_u64().is_some(),
            "app" => op.len() == 3 && growth,
            "upd" => op.len() == 4 && growth && op[2].as_u64().is_some(),
            "obj" | "bind" => op.len() == 3 && op[1].as_str().is_some() && op[2].as_str().is_some(),
            "obj_del" | "bind_del" => op.len() == 2 && op[1].as_str().is_some(),
            "set" => {
                op.len() == 3
                    && op[1].as_str().is_some_and(|k| {
                        matches!(
                            k,
                            "manifest_head" | "working_state" | "budget_state" | "memory_prefix"
                        )
                    })
            }
            "scalars" => {
                if op.len() != 2 {
                    return Err(corrupt(pos, "op `scalars` has invalid shape"));
                }
                validate_scalars_value(&op[1], pos)?;
                continue;
            }
            other => return Err(unsupported(format!("unknown op `{other}` at offset {pos}"))),
        };
        if !arity_ok {
            return Err(corrupt(pos, format!("op `{verb}` has invalid shape")));
        }
        // Row-level strict schema, applied to committed and uncommitted
        // frames alike: the audit's `["app","input_items",42]` — crc,
        // mut_count, mut_bytes and mut_crc all correct — must fail closed
        // here, never replay into silent loss or become a legal tail.
        match verb {
            "app" => validate_row(op[1].as_str().unwrap_or(""), &op[2], pos)?,
            "upd" => validate_row(op[1].as_str().unwrap_or(""), &op[3], pos)?,
            "obj" => {
                let hash = op[1].as_str().unwrap_or("");
                let text = op[2].as_str().unwrap_or("");
                if !is_lower_hex(hash, 64) {
                    return Err(corrupt(
                        pos,
                        "object hash is not a 64-digit lowercase hex sha256",
                    ));
                }
                if crate::persist::sha256_hex(text.as_bytes()) != hash {
                    return Err(corrupt(pos, "object text does not match its hash"));
                }
            }
            "obj_del" => {
                if !op[1].as_str().is_some_and(|hash| is_lower_hex(hash, 64)) {
                    return Err(corrupt(
                        pos,
                        "object hash is not a 64-digit lowercase hex sha256",
                    ));
                }
            }
            "bind" => {
                // Binding KEYS stay unvalidated shape-wise: legacy stores
                // carry orphan bindings whose keys never followed the
                // ref#pointer shape, and T15 requires them preserved
                // verbatim. The value is always an object digest.
                if !op[2].as_str().is_some_and(|hash| is_lower_hex(hash, 64)) {
                    return Err(corrupt(
                        pos,
                        "binding value is not a 64-digit lowercase hex sha256",
                    ));
                }
            }
            "set" => validate_set_value(op[1].as_str().unwrap_or(""), &op[2], pos)?,
            _ => {}
        }
    }
    Ok(())
}

/// The structural truth of one journal file. `tail_bytes` counts the
/// bytes after `committed_end`: by construction they are only valid
/// uncommitted mutation frames and at most one incomplete suffix, so
/// truncating them loses nothing committed.
pub(crate) struct ScanOutcome {
    pub meta: JournalMeta,
    pub rev: u64,
    pub salt: String,
    pub committed_end: u64,
    pub last_commit: Vec<u8>,
    pub tail_bytes: u64,
}

impl ScanOutcome {
    pub(crate) fn token(&self) -> SourceToken {
        SourceToken::Store {
            store_id: self.meta.store_id.clone(),
            rev: self.rev,
            salt: self.salt.clone(),
        }
    }
}

/// Whether the trailing bytes are a prefix of a frame the writers of
/// this format could actually have been writing when they died: the
/// magic prefix must match for as many bytes as exist, a present type
/// byte must be a frame type this format writes, and every present
/// header-checksum byte must match the checksum of the len/type bytes.
/// Anything else — random bytes, `BAD`, zero pages, a foreign frame
/// type — can never be a torn write of this format, so classifying it
/// as a recoverable tail would silently discard corrupted or unknown
/// data (plan §5.2).
fn valid_frame_prefix(tail: &[u8]) -> bool {
    let magic_bytes = tail.len().min(4);
    if tail[..magic_bytes] != MAGIC[..magic_bytes] {
        return false;
    }
    if tail.len() >= 9 && !matches!(tail[8], TYPE_HEADER | TYPE_MUTATION | TYPE_COMMIT) {
        return false;
    }
    if tail.len() > 9 {
        let expected = crc32(&tail[4..9]).to_le_bytes();
        let have = (tail.len() - 9).min(4);
        if tail[9..9 + have] != expected[..have] {
            return false;
        }
    }
    true
}

/// Scans a complete journal byte image. Any complete bad frame anywhere —
/// bad magic, bad header checksum, bad payload checksum, unknown type,
/// unknown or malformed schema, transaction verification mismatch — fails
/// closed. Scanning stops successfully only at a genuinely incomplete
/// suffix: fewer header bytes than a frame header AND every present byte
/// a verifiable prefix of a frame this format writes, or a frame whose
/// validated length runs past the end of the file. Anything else fails
/// closed; truncation is never an answer to bytes the format cannot
/// account for (plan §5.2).
pub(crate) fn scan_journal(bytes: &[u8]) -> Result<ScanOutcome, ContextError> {
    let total = bytes.len();
    let mut pos = 0usize;
    let mut meta: Option<JournalMeta> = None;
    // No rev is committed yet: the first commit frame ESTABLISHES the
    // revision (a whole-file replacement legitimately continues the
    // store's rev chain above 1), and every commit after it must be its
    // strict successor.
    let mut rev: Option<u64> = None;
    let mut salt = String::new();
    let mut committed_end = 0usize;
    let mut last_commit: Vec<u8> = Vec::new();
    let mut pend_count = 0u64;
    let mut pend_bytes = 0u64;
    let mut pend_crc = crc32fast::Hasher::new();
    loop {
        if pos == total {
            break;
        }
        let base = pos as u64;
        if total - pos < HEADER_LEN {
            // A torn write is a PREFIX of valid frames: the remaining
            // bytes must verify as far as they exist. Garbage short
            // suffixes are corruption, never a recoverable tail.
            if valid_frame_prefix(&bytes[pos..]) {
                break;
            }
            return Err(corrupt(base, "short suffix is not a valid frame prefix"));
        }
        if bytes[pos..pos + 4] != MAGIC {
            return Err(corrupt(base, "bad magic"));
        }
        let len = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let ftype = bytes[pos + 8];
        let hcrc = u32::from_le_bytes(bytes[pos + 9..pos + 13].try_into().unwrap());
        if crc32(&bytes[pos + 4..pos + 9]) != hcrc {
            return Err(corrupt(base, "header checksum mismatch"));
        }
        // The full header is present and hcrc-verified, so the TYPE
        // byte is certain BEFORE the payload is ever consulted: a
        // foreign type can never be a torn write of this format, and
        // the end-runs-past-EOF incomplete-tail break below must never
        // see it. The same verdict the complete-frame match returns
        // for the same bytes, only earlier.
        if !matches!(ftype, TYPE_HEADER | TYPE_MUTATION | TYPE_COMMIT) {
            return Err(unsupported(format!(
                "frame type {ftype:#x} at offset {base}"
            )));
        }
        let frame_len = HEADER_LEN
            .checked_add(len)
            .ok_or_else(|| corrupt(base, "frame length overflow"))?;
        let end = match pos.checked_add(frame_len) {
            Some(end) => end,
            None => {
                return Err(corrupt(base, "frame length overflow"));
            }
        };
        if end > total {
            // len is validated by hcrc: the frame genuinely runs past the
            // end of the file — an incomplete tail.
            break;
        }
        let frame = &bytes[pos..end];
        let payload = &bytes[pos + HEADER_LEN..end];
        let crc = u32::from_le_bytes(bytes[pos + 13..pos + 17].try_into().unwrap());
        let mut crc_input = Vec::with_capacity(1 + payload.len());
        crc_input.push(ftype);
        crc_input.extend_from_slice(payload);
        if crc32(&crc_input) != crc {
            return Err(corrupt(base, "payload checksum mismatch"));
        }
        match ftype {
            TYPE_HEADER => {
                if pos != 0 || meta.is_some() {
                    return Err(corrupt(base, "header frame is not the first frame"));
                }
                meta = Some(parse_header_payload(payload, base)?);
                committed_end = end;
            }
            TYPE_MUTATION => {
                validate_mutation_payload(payload, base)?;
                pend_crc.update(frame);
                pend_count += 1;
                pend_bytes += frame_len as u64;
            }
            TYPE_COMMIT => {
                let fields = parse_commit_payload(payload, base)?;
                if let Some(previous) = rev {
                    let expected = previous
                        .checked_add(1)
                        .ok_or_else(|| corrupt(base, "revision overflow"))?;
                    if fields.rev != expected {
                        return Err(corrupt(
                            base,
                            format!(
                                "commit revision {} is not the successor of {previous}",
                                fields.rev
                            ),
                        ));
                    }
                }
                if fields.mut_count != pend_count
                    || fields.mut_bytes != pend_bytes
                    || fields.mut_crc != pend_crc.clone().finalize()
                {
                    return Err(corrupt(base, "commit transaction verification mismatch"));
                }
                rev = Some(fields.rev);
                salt = fields.salt;
                committed_end = end;
                last_commit = frame.to_vec();
                pend_count = 0;
                pend_bytes = 0;
                pend_crc = crc32fast::Hasher::new();
            }
            other => {
                return Err(unsupported(format!(
                    "frame type {other:#x} at offset {base}"
                )));
            }
        }
        pos = end;
    }
    let meta = meta.ok_or_else(|| corrupt(0, "journal has no header frame"))?;
    let rev = rev.ok_or_else(|| corrupt(0, "journal has no committed revision"))?;
    Ok(ScanOutcome {
        meta,
        rev,
        salt,
        committed_end: committed_end as u64,
        last_commit,
        tail_bytes: total as u64 - committed_end as u64,
    })
}

// ---------- row model ----------

/// The persisted shape as rows. Values are the serialized projections,
/// so `#[serde(skip)]` transient fields never participate.
#[derive(Clone, PartialEq)]
pub(crate) struct Rows {
    pub messages: Vec<Value>,
    pub blocks: Vec<Value>,
    pub usage: Vec<Value>,
    pub turns: Vec<Value>,
    pub groups: Vec<Value>,
    pub input_items: Vec<Value>,
    pub objects: BTreeMap<String, String>,
    pub bindings: BTreeMap<String, String>,
    pub manifest_head: Value,
    pub working_state: Value,
    pub budget_state: Value,
    pub memory_prefix: Value,
    pub scalars: Value,
}

impl Rows {
    fn empty() -> Self {
        Self {
            messages: Vec::new(),
            blocks: Vec::new(),
            usage: Vec::new(),
            turns: Vec::new(),
            groups: Vec::new(),
            input_items: Vec::new(),
            objects: BTreeMap::new(),
            bindings: BTreeMap::new(),
            manifest_head: Value::Null,
            working_state: Value::Null,
            budget_state: Value::Null,
            memory_prefix: Value::Null,
            scalars: Value::Null,
        }
    }
}

fn scalars_of(state: &ContextState) -> Value {
    json!({
        "schema_version": state.schema_version,
        "next_message_sequence": state.next_message_sequence,
        "next_block_sequence": state.next_block_sequence,
        "next_ref_sequence": state.refs.next_ref_sequence_preview(),
        "last_input_tokens": state.last_input_tokens,
        "legacy_last_input_tokens": state.legacy_last_input_tokens,
        "last_input_tokens_method": state.last_input_tokens_method,
        "counting_method": super::budget::METHOD,
        "view_revision": state.view_revision,
        "model_identity": state.view.model_identity.clone(),
        "cache_anchors": serde_json::to_value(&state.view.cache_anchors).expect("cache anchors serialize"),
        "thinking_cutoff": state.view.thinking_cutoff.map(|id| id.value()),
        "memory_revision": state.view.memory_revision,
        "new_memory_rules": state.view.new_memory_rules.clone(),
    })
}

/// The projected row of one message: strings at or above the content-ref
/// threshold are replaced by `{"$ruagent_content_ref": hash}` and their
/// JSON pointers are listed in `content_refs`. Bindings are located by
/// the message's TRUE ref, never by an id-derived prefix, so nonstandard
/// pairings project correctly.
fn message_row(state: &ContextState, index: usize) -> Result<Value, ContextError> {
    let message = &state.messages()[index];
    let reference = state
        .message_ref_for(&message.id)
        .ok_or_else(|| ContextError::InvalidMessage("missing content reference".into()))?;
    let mut value =
        serde_json::to_value(message).map_err(|e| ContextError::Serialization(e.to_string()))?;
    let store = &state.view.content_store;
    let prefix = format!("{reference}#");
    let mut content_refs = Vec::new();
    for (binding, hash) in store.bindings.range(prefix.clone()..) {
        let Some(pointer) = binding.strip_prefix(&prefix) else {
            break;
        };
        let text = store
            .objects
            .get(hash)
            .ok_or_else(|| ContextError::InvalidMessage("dangling content object".into()))?;
        if text.len() < CONTENT_REF_MIN {
            continue;
        }
        let slot = value.pointer_mut(pointer).ok_or_else(|| {
            ContextError::InvalidMessage("content binding pointer is unavailable".into())
        })?;
        if slot.as_str() != Some(text.as_str()) {
            return Err(ContextError::InvalidMessage(
                "content binding does not match original bytes".into(),
            ));
        }
        *slot = json!({"$ruagent_content_ref": hash});
        content_refs.push(pointer.to_owned());
    }
    Ok(json!({
        "msg": value,
        "content_refs": content_refs,
        "ref": reference,
    }))
}

fn input_items_of(state: &ContextState) -> Vec<Value> {
    state
        .view
        .last_sent_request_manifest
        .as_ref()
        .map(|manifest| {
            manifest
                .input_items
                .iter()
                .map(|item| serde_json::to_value(item).expect("input item serializes"))
                .collect()
        })
        .unwrap_or_default()
}

fn manifest_head_of(state: &ContextState) -> Value {
    match &state.view.last_sent_request_manifest {
        None => Value::Null,
        Some(manifest) => {
            let mut value = serde_json::to_value(manifest).expect("manifest serializes");
            if let Some(object) = value.as_object_mut() {
                object.remove("input_items");
            }
            value
        }
    }
}

/// The full row extraction of a state, used for materialization and for
/// canonical comparison.
pub(crate) fn rows_from_state(state: &ContextState) -> Result<Rows, ContextError> {
    let mut messages = Vec::with_capacity(state.messages().len());
    for index in 0..state.messages().len() {
        messages.push(message_row(state, index)?);
    }
    let blocks = state
        .blocks
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| ContextError::Serialization(e.to_string()))?;
    let usage = state
        .view
        .usage_records
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| ContextError::Serialization(e.to_string()))?;
    let turns = state
        .view
        .protocol_turns
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| ContextError::Serialization(e.to_string()))?;
    let groups = state
        .view
        .response_groups
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| ContextError::Serialization(e.to_string()))?;
    Ok(Rows {
        messages,
        blocks,
        usage,
        turns,
        groups,
        input_items: input_items_of(state),
        objects: state.view.content_store.objects.clone(),
        bindings: state.view.content_store.bindings.clone(),
        manifest_head: manifest_head_of(state),
        working_state: serde_json::to_value(&state.working_state)
            .map_err(|e| ContextError::Serialization(e.to_string()))?,
        budget_state: serde_json::to_value(&state.view.budget_state)
            .map_err(|e| ContextError::Serialization(e.to_string()))?,
        memory_prefix: serde_json::to_value(&state.view.memory_prefix)
            .map_err(|e| ContextError::Serialization(e.to_string()))?,
        scalars: scalars_of(state),
    })
}

// ---------- op application ----------

fn growth_mut<'a>(
    rows: &'a mut Rows,
    collection: &str,
) -> Result<&'a mut Vec<Value>, ContextError> {
    match collection {
        "messages" => Ok(&mut rows.messages),
        "blocks" => Ok(&mut rows.blocks),
        "usage" => Ok(&mut rows.usage),
        "turns" => Ok(&mut rows.turns),
        "groups" => Ok(&mut rows.groups),
        "input_items" => Ok(&mut rows.input_items),
        other => Err(corrupt(0, format!("unknown growth collection `{other}`"))),
    }
}

pub(crate) fn apply_ops(rows: &mut Rows, ops: &[Value]) -> Result<(), ContextError> {
    for op in ops {
        let op = op
            .as_array()
            .ok_or_else(|| corrupt(0, "op is not an array"))?;
        let verb = op[0].as_str().unwrap_or("");
        match verb {
            "trunc" => {
                let collection = growth_mut(rows, op[1].as_str().unwrap_or(""))?;
                let count = op[2].as_u64().unwrap_or(0) as usize;
                if count > collection.len() {
                    return Err(corrupt(0, "trunc exceeds collection length"));
                }
                collection.truncate(collection.len() - count);
            }
            "app" => {
                let collection = growth_mut(rows, op[1].as_str().unwrap_or(""))?;
                collection.push(op[2].clone());
            }
            "upd" => {
                let collection = growth_mut(rows, op[1].as_str().unwrap_or(""))?;
                let index = op[2].as_u64().unwrap_or(0) as usize;
                if index >= collection.len() {
                    return Err(corrupt(0, "upd index out of range"));
                }
                collection[index] = op[3].clone();
            }
            "obj" => {
                let hash = op[1].as_str().unwrap_or("");
                let text = op[2].as_str().unwrap_or("").to_owned();
                if crate::persist::sha256_hex(text.as_bytes()) != hash {
                    return Err(corrupt(0, "object text does not match its hash"));
                }
                if let Some(existing) = rows.objects.get(hash)
                    && existing != &text
                {
                    return Err(corrupt(0, "content digest collision"));
                }
                rows.objects.insert(hash.to_owned(), text);
            }
            "obj_del" => {
                let hash = op[1].as_str().unwrap_or("");
                rows.objects.remove(hash);
            }
            "bind" => {
                rows.bindings.insert(
                    op[1].as_str().unwrap_or("").to_owned(),
                    op[2].as_str().unwrap_or("").to_owned(),
                );
            }
            "bind_del" => {
                rows.bindings.remove(op[1].as_str().unwrap_or(""));
            }
            "set" => match op[1].as_str().unwrap_or("") {
                "manifest_head" => rows.manifest_head = op[2].clone(),
                "working_state" => rows.working_state = op[2].clone(),
                "budget_state" => rows.budget_state = op[2].clone(),
                "memory_prefix" => rows.memory_prefix = op[2].clone(),
                other => return Err(corrupt(0, format!("unknown bounded key `{other}`"))),
            },
            "scalars" => rows.scalars = op[1].clone(),
            other => return Err(unsupported(format!("unknown op `{other}`"))),
        }
    }
    Ok(())
}

/// Parses the op list of one journal (all mutation payloads in commit
/// order) and applies them, returning the rows. Used by replay.
fn rows_from_frames(bytes: &[u8]) -> Result<Rows, ContextError> {
    let mut rows = Rows::empty();
    let total = bytes.len();
    let mut pos = 0usize;
    let mut committed_ops: Vec<Value> = Vec::new();
    let mut pending_ops: Vec<Value> = Vec::new();
    while pos < total {
        if total - pos < HEADER_LEN {
            break;
        }
        let len = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let ftype = bytes[pos + 8];
        let frame_len = HEADER_LEN + len;
        let end = pos + frame_len;
        if end > total {
            break;
        }
        let payload = &bytes[pos + HEADER_LEN..end];
        match ftype {
            TYPE_MUTATION => {
                let ops: Vec<Value> = serde_json::from_slice(payload)
                    .map_err(|e| corrupt(pos as u64, format!("mutation JSON: {e}")))?;
                pending_ops.extend(ops);
            }
            TYPE_COMMIT => {
                committed_ops.append(&mut pending_ops);
            }
            _ => {}
        }
        pos = end;
    }
    apply_ops(&mut rows, &committed_ops)?;
    Ok(rows)
}

// ---------- state rebuild ----------

fn decode_rows<T: serde::de::DeserializeOwned>(
    value: &Value,
    what: &str,
) -> Result<T, ContextError> {
    serde_json::from_value(value.clone())
        .map_err(|e| corrupt(0, format!("{what} does not decode: {e}")))
}

/// Rebuilds a `ContextState` from rows. Content references are restored
/// exactly at the pointers the row lists, never by shape matching: a
/// literal `{"$ruagent_content_ref": ...}` object inside tool input or a
/// raw payload survives untouched.
pub(crate) fn state_from_rows(rows: &Rows) -> Result<ContextState, ContextError> {
    let mut messages: Vec<ContextMessage> = Vec::with_capacity(rows.messages.len());
    let mut ref_bindings = Vec::with_capacity(rows.messages.len());
    for row in &rows.messages {
        let mut value = row["msg"].clone();
        let content_refs = row["content_refs"]
            .as_array()
            .ok_or_else(|| corrupt(0, "message row content_refs is not an array"))?;
        let reference = row["ref"]
            .as_str()
            .ok_or_else(|| corrupt(0, "message row ref missing"))?;
        for pointer in content_refs {
            let pointer = pointer
                .as_str()
                .ok_or_else(|| corrupt(0, "content_refs entry is not a string"))?;
            let slot = value
                .pointer_mut(pointer)
                .ok_or_else(|| corrupt(0, "content_refs pointer is unavailable"))?;
            let hash = slot["$ruagent_content_ref"]
                .as_str()
                .ok_or_else(|| corrupt(0, "content_refs slot is not a content ref"))?
                .to_owned();
            let binding_key = format!("{reference}#{pointer}");
            if rows.bindings.get(&binding_key) != Some(&hash) {
                return Err(corrupt(
                    0,
                    "content_refs pointer has no matching binding row",
                ));
            }
            let text = rows
                .objects
                .get(&hash)
                .ok_or_else(|| corrupt(0, "content object missing for restore"))?;
            *slot = Value::String(text.clone());
        }
        let message: ContextMessage = serde_json::from_value(value)
            .map_err(|e| corrupt(0, format!("message row does not decode: {e}")))?;
        let message_ref = super::refs::MessageRef::parse(reference)
            .map_err(|_| corrupt(0, "message row ref is invalid"))?;
        ref_bindings.push(super::refs::PersistedRefBindingV1 {
            message_id: message.id,
            message_ref: message_ref.to_string(),
        });
        messages.push(message);
    }
    let scalars = &rows.scalars;
    let scalar_u64 = |key: &str| -> Result<u64, ContextError> {
        scalars[key]
            .as_u64()
            .ok_or_else(|| corrupt(0, format!("scalars {key} missing")))
    };
    let opt_u64 = |key: &str| -> Option<u64> { scalars.get(key).and_then(Value::as_u64) };
    let refs = super::refs::RefMap::from_persisted_v1(super::refs::PersistedRefMapV1 {
        next_ref_sequence: scalar_u64("next_ref_sequence")?,
        bindings: ref_bindings,
    })?;
    let content_store = super::content::ContentStore {
        objects: rows.objects.clone(),
        bindings: rows.bindings.clone(),
    };

    let blocks: Vec<super::CompressionBlock> = rows
        .blocks
        .iter()
        .map(|row| decode_rows(row, "compression block"))
        .collect::<Result<_, _>>()?;
    let usage: Vec<super::request_budget::UsageRecord> = rows
        .usage
        .iter()
        .map(|row| decode_rows(row, "usage record"))
        .collect::<Result<_, _>>()?;
    let turns: Vec<super::transaction::ProtocolTurn> = rows
        .turns
        .iter()
        .map(|row| decode_rows(row, "protocol turn"))
        .collect::<Result<_, _>>()?;
    let groups: Vec<super::transaction::ResponseGroup> = rows
        .groups
        .iter()
        .map(|row| decode_rows(row, "response group"))
        .collect::<Result<_, _>>()?;
    let manifest = if rows.manifest_head.is_null() {
        None
    } else {
        let mut head = rows.manifest_head.clone();
        if let Some(object) = head.as_object_mut() {
            object.insert("input_items".into(), Value::Array(rows.input_items.clone()));
        }
        let mut manifest: super::request_budget::RequestManifest = decode_rows(&head, "manifest")?;
        if let Some(raw) = manifest.raw_usage.as_mut() {
            *raw = crate::model::typed_usage(raw);
        }
        Some(manifest)
    };
    let mut usage_records = usage;
    for record in &mut usage_records {
        if let Some(raw) = record.raw_usage.as_mut() {
            *raw = crate::model::typed_usage(raw);
        }
    }
    let view = super::transaction::ViewState {
        response_groups: groups,
        protocol_turns: turns,
        model_identity: scalars
            .get("model_identity")
            .and_then(Value::as_str)
            .map(str::to_owned),
        cache_anchors: decode_rows(&scalars["cache_anchors"], "cache anchors")?,
        budget_state: decode_rows(&rows.budget_state, "budget state")?,
        last_sent_request_manifest: manifest,
        usage_records,
        memory_prefix: decode_rows(&rows.memory_prefix, "memory prefix")?,
        memory_revision: scalar_u64("memory_revision")?,
        content_store,
        new_memory_rules: scalars["new_memory_rules"]
            .as_array()
            .cloned()
            .unwrap_or_default(),
        created_memory_proposals: Vec::new(),
        thinking_cutoff: opt_u64("thinking_cutoff").map(super::MessageId::new),
    };
    let state = ContextState {
        schema_version: scalar_u64("schema_version")? as u32,
        next_message_sequence: scalar_u64("next_message_sequence")?,
        next_block_sequence: scalar_u64("next_block_sequence")?,
        messages,
        blocks,
        refs,
        last_input_tokens: opt_u64("last_input_tokens"),
        working_state: decode_rows(&rows.working_state, "working state")?,
        view_revision: scalar_u64("view_revision")?,
        view,
        source: None,
        legacy_last_input_tokens: opt_u64("legacy_last_input_tokens"),
        last_input_tokens_method: scalars["last_input_tokens_method"]
            .as_str()
            .unwrap_or("unknown")
            .to_owned(),
    };
    state.validate_structure()?;
    Ok(state)
}

// ---------- diff ----------

/// The writer's memory of what the disk holds. Bounded keys are compared
/// against these committed values, never against the live state, because
/// bounded view fields are legitimately mutated outside commits
/// (cache anchors on every request assembly, model identity on
/// `configure_model`).
#[derive(Clone)]
pub(crate) struct CommittedCache {
    pub manifest_head: Value,
    pub working_state: Value,
    pub budget_state: Value,
    pub memory_prefix: Value,
    pub scalars: Value,
}

impl CommittedCache {
    fn from_rows(rows: &Rows) -> Self {
        Self {
            manifest_head: rows.manifest_head.clone(),
            working_state: rows.working_state.clone(),
            budget_state: rows.budget_state.clone(),
            memory_prefix: rows.memory_prefix.clone(),
            scalars: rows.scalars.clone(),
        }
    }
}

fn diff_positional(
    ops: &mut Vec<Value>,
    collection: &str,
    base_len: usize,
    candidate_len: usize,
    changed: impl Iterator<Item = usize>,
    row: impl Fn(usize) -> Result<Value, ContextError>,
) -> Result<(), ContextError> {
    if candidate_len < base_len {
        ops.push(json!(["trunc", collection, base_len - candidate_len]));
    }
    for index in changed {
        ops.push(json!(["upd", collection, index, row(index)?]));
    }
    for index in base_len..candidate_len {
        ops.push(json!(["app", collection, row(index)?]));
    }
    Ok(())
}

fn diff_growth<T: PartialEq + serde::Serialize>(
    ops: &mut Vec<Value>,
    collection: &str,
    base: &[T],
    candidate: &[T],
) -> Result<(), ContextError> {
    let common = base.len().min(candidate.len());
    let changed = (0..common).filter(|&index| base[index] != candidate[index]);
    diff_positional(
        ops,
        collection,
        base.len(),
        candidate.len(),
        changed,
        |index| {
            serde_json::to_value(&candidate[index])
                .map_err(|e| ContextError::Serialization(e.to_string()))
        },
    )
}

/// The incremental diff from `base` (the live state the candidate was
/// cloned from, whose growth collections by design match the disk) to
/// `candidate`. Bounded keys compare against the committed cache.
pub(crate) fn diff_states(
    base: &ContextState,
    candidate: &ContextState,
    cache: &CommittedCache,
) -> Result<Vec<Value>, ContextError> {
    let mut ops = Vec::new();
    // messages: struct equality (immutable rows), rows serialized only
    // for actual differences. refs travel inside the message row.
    let base_messages = base.messages();
    let candidate_messages = candidate.messages();
    let common = base_messages.len().min(candidate_messages.len());
    let changed = (0..common).filter(|&index| {
        base_messages[index] != candidate_messages[index]
            || base.message_ref_for(&base_messages[index].id)
                != candidate.message_ref_for(&candidate_messages[index].id)
    });
    diff_positional(
        &mut ops,
        "messages",
        base_messages.len(),
        candidate_messages.len(),
        changed,
        |index| message_row(candidate, index),
    )?;
    diff_growth(&mut ops, "blocks", &base.blocks, &candidate.blocks)?;
    diff_growth(
        &mut ops,
        "usage",
        &base.view.usage_records,
        &candidate.view.usage_records,
    )?;
    diff_growth(
        &mut ops,
        "turns",
        &base.view.protocol_turns,
        &candidate.view.protocol_turns,
    )?;
    diff_growth(
        &mut ops,
        "groups",
        &base.view.response_groups,
        &candidate.view.response_groups,
    )?;
    // input_items live inside the manifest; absent manifests are empty.
    let empty_items: Vec<(String, u64)> = Vec::new();
    let base_items: &[(String, u64)] = base
        .view
        .last_sent_request_manifest
        .as_ref()
        .map(|m| m.input_items.as_slice())
        .unwrap_or(&empty_items);
    let candidate_items: &[(String, u64)] = candidate
        .view
        .last_sent_request_manifest
        .as_ref()
        .map(|m| m.input_items.as_slice())
        .unwrap_or(&empty_items);
    diff_growth(&mut ops, "input_items", base_items, candidate_items)?;
    // content objects and bindings: keyed diff against the live base.
    let base_store = &base.view.content_store;
    let candidate_store = &candidate.view.content_store;
    for (hash, text) in &candidate_store.objects {
        match base_store.objects.get(hash) {
            None => ops.push(json!(["obj", hash, text])),
            Some(existing) if existing != text => {
                return Err(ContextError::InvalidMessage(
                    "immutable content object changed".into(),
                ));
            }
            _ => {}
        }
    }
    for hash in base_store.objects.keys() {
        if !candidate_store.objects.contains_key(hash) {
            ops.push(json!(["obj_del", hash]));
        }
    }
    for (binding, hash) in &candidate_store.bindings {
        match base_store.bindings.get(binding) {
            None => ops.push(json!(["bind", binding, hash])),
            Some(existing) if existing != hash => {
                return Err(ContextError::InvalidMessage(
                    "immutable content binding changed".into(),
                ));
            }
            _ => {}
        }
    }
    for binding in base_store.bindings.keys() {
        if !candidate_store.bindings.contains_key(binding) {
            ops.push(json!(["bind_del", binding]));
        }
    }
    // bounded keys and scalars compare against the committed cache.
    let pairs: [(&str, Value, &Value); 4] = [
        (
            "manifest_head",
            manifest_head_of(candidate),
            &cache.manifest_head,
        ),
        (
            "working_state",
            serde_json::to_value(&candidate.working_state)
                .map_err(|e| ContextError::Serialization(e.to_string()))?,
            &cache.working_state,
        ),
        (
            "budget_state",
            serde_json::to_value(&candidate.view.budget_state)
                .map_err(|e| ContextError::Serialization(e.to_string()))?,
            &cache.budget_state,
        ),
        (
            "memory_prefix",
            serde_json::to_value(&candidate.view.memory_prefix)
                .map_err(|e| ContextError::Serialization(e.to_string()))?,
            &cache.memory_prefix,
        ),
    ];
    for (key, value, committed) in pairs {
        if &value != committed {
            ops.push(json!(["set", key, value]));
        }
    }
    let scalars = scalars_of(candidate);
    if scalars != cache.scalars {
        ops.push(json!(["scalars", scalars]));
    }
    Ok(ops)
}

// ---------- test-only fault injection (never in shipped binary) ----------

#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) enum JournalFault {
    /// `write` fails after `after_bytes` bytes of this commit's payload.
    WriteFail {
        after_bytes: usize,
    },
    SyncFail,
    RenameFail,
    DirSyncFail,
    UnlinkFail,
}

#[cfg(test)]
static JOURNAL_FAULTS: std::sync::Mutex<
    std::collections::BTreeMap<PathBuf, std::collections::VecDeque<JournalFault>>,
> = std::sync::Mutex::new(std::collections::BTreeMap::new());

#[cfg(test)]
pub(crate) fn arm_journal_fault(dir: &Path, fault: JournalFault) {
    JOURNAL_FAULTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(dir.to_path_buf())
        .or_default()
        .push_back(fault);
}

#[cfg(test)]
fn take_journal_fault(dir: &Path, kind: &str) -> Option<JournalFault> {
    let mut faults = JOURNAL_FAULTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let queue = faults.get_mut(dir)?;
    let head = queue.front()?;
    let matches = match (head, kind) {
        (JournalFault::WriteFail { .. }, "write") => true,
        (JournalFault::SyncFail, "sync") => true,
        (JournalFault::RenameFail, "rename") => true,
        (JournalFault::DirSyncFail, "dirsync") => true,
        (JournalFault::UnlinkFail, "unlink") => true,
        _ => false,
    };
    if matches { queue.pop_front() } else { None }
}

#[cfg(not(test))]
fn take_journal_fault(_dir: &Path, _kind: &str) -> Option<()> {
    None
}

fn injected_write(file: &mut fs::File, bytes: &[u8], dir: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if let Some(JournalFault::WriteFail { after_bytes }) = take_journal_fault(dir, "write") {
        let head = after_bytes.min(bytes.len());
        if head > 0 {
            file.write_all(&bytes[..head])?;
        }
        return Err(std::io::Error::other("injected write failure"));
    }
    let _ = dir;
    file.write_all(bytes)
}

fn injected_sync(file: &fs::File, dir: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if let Some(JournalFault::SyncFail) = take_journal_fault(dir, "sync") {
        return Err(std::io::Error::other("injected sync failure"));
    }
    let _ = dir;
    file.sync_all()
}

fn injected_rename(from: &Path, to: &Path, dir: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if let Some(JournalFault::RenameFail) = take_journal_fault(dir, "rename") {
        return Err(std::io::Error::other("injected rename failure"));
    }
    let _ = dir;
    fs::rename(from, to)
}

fn injected_dirsync(dir: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if let Some(JournalFault::DirSyncFail) = take_journal_fault(dir, "dirsync") {
        return Err(std::io::Error::other("injected directory sync failure"));
    }
    fs::File::open(dir)?.sync_all()
}

#[allow(unused_variables)]
fn injected_unlink(path: &Path, dir: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if let Some(JournalFault::UnlinkFail) = take_journal_fault(dir, "unlink") {
        let _ = path;
        return Err(std::io::Error::other("injected unlink failure"));
    }
    fs::remove_file(path)
}

// ---------- commit frames ----------

fn salt() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..16].to_owned()
}

fn commit_frame_bytes(
    rev: u64,
    salt: &str,
    mut_count: u64,
    mut_bytes: u64,
    mut_crc: u32,
) -> Vec<u8> {
    let payload = serde_json::to_vec(&json!({
        "v": FORMAT_V,
        "rev": rev,
        "salt": salt,
        "mut_count": mut_count,
        "mut_bytes": mut_bytes,
        "mut_crc": mut_crc,
    }))
    .expect("commit payload serializes");
    encode_frame(TYPE_COMMIT, &payload)
}

fn mutation_frame_bytes(ops: &[Value]) -> Result<Vec<u8>, ContextError> {
    let payload =
        serde_json::to_vec(ops).map_err(|e| ContextError::Serialization(e.to_string()))?;
    validate_mutation_payload(&payload, 0)?;
    Ok(encode_frame(TYPE_MUTATION, &payload))
}

fn header_frame_bytes(meta: &JournalMeta) -> Vec<u8> {
    let migrated_from = match &meta.migrated_from {
        None => Value::Null,
        Some((schema, hash)) => json!({"schema": schema, "sha256": hash}),
    };
    let payload = serde_json::to_vec(&json!({
        "v": FORMAT_V,
        "store": meta.store_id,
        "migrated_from": migrated_from,
    }))
    .expect("header payload serializes");
    encode_frame(TYPE_HEADER, &payload)
}

fn temp_journal_path(dir: &Path) -> PathBuf {
    dir.join(format!(
        ".context.journal.agent-tmp-{}",
        uuid::Uuid::new_v4()
    ))
}

// ---------- shared write primitives ----------

/// The typed publication truth of a whole-file replacement, mirroring
/// `persist.rs`: `committed` false means the rename never happened (the
/// old file is intact), true means the new file occupies the target and
/// only the directory sync failed.
pub(crate) struct ReplaceError {
    pub committed: bool,
    pub error: std::io::Error,
}

fn replace_error(error: std::io::Error, committed: bool) -> ReplaceError {
    ReplaceError { committed, error }
}

/// Writes the whole file replacement: temp file, sync, rename, directory
/// sync. The rename is the publication point.
fn write_replace_file(dir: &Path, target: &Path, bytes: &[u8]) -> Result<(), ReplaceError> {
    let temp = temp_journal_path(dir);
    let written = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = written {
        let _ = fs::remove_file(&temp);
        return Err(replace_error(error, false));
    }
    if let Err(error) = injected_rename(&temp, target, dir) {
        let _ = fs::remove_file(&temp);
        return Err(replace_error(error, false));
    }
    if let Err(error) = injected_dirsync(dir) {
        return Err(replace_error(error, true));
    }
    Ok(())
}

// ---------- writer state and outcomes ----------

/// What a runtime remembers about the journal between commits. Every
/// commit re-opens the file by path inside the write lock; this cache
/// only accelerates the no-intervention check.
#[derive(Clone)]
pub(crate) struct WriterState {
    pub dev: u64,
    pub ino: u64,
    pub committed_end: u64,
    pub rev: u64,
    pub salt: String,
    pub store_id: String,
    pub last_commit: Vec<u8>,
    pub cache: CommittedCache,
    pub migrated_from: Option<(u32, String)>,
}

impl WriterState {
    /// The writer cache of a freshly scanned journal, with the diff
    /// baseline seeded from the replayed rows: one scan serves both the
    /// load and the first incremental commit.
    pub(crate) fn from_scan(scan: ScanOutcome, rows: &Rows, ids: (u64, u64)) -> WriterState {
        WriterState {
            dev: ids.0,
            ino: ids.1,
            committed_end: scan.committed_end,
            rev: scan.rev,
            salt: scan.salt.clone(),
            store_id: scan.meta.store_id.clone(),
            last_commit: scan.last_commit.clone(),
            cache: CommittedCache::from_rows(rows),
            migrated_from: scan.meta.migrated_from.clone(),
        }
    }

    fn token(&self) -> SourceToken {
        SourceToken::Store {
            store_id: self.store_id.clone(),
            rev: self.rev,
            salt: self.salt.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommitOutcome {
    NotCommitted,
    Committed,
    Unknown,
}

/// The result of a save that did not complete cleanly. `outcome` is the
/// physical truth of the MAIN commit. `NotCommitted` means the disk
/// still holds the previous state and the candidate must not be adopted.
/// `Unknown` means the commit frames were fully written but the sync
/// failed: the bytes may become effective, so the runtime adopts the
/// candidate and refuses every further save until reopen.
#[derive(Debug)]
pub(crate) struct SaveFailure {
    pub outcome: CommitOutcome,
    pub index_published: bool,
    pub error: ContextError,
}

impl SaveFailure {
    pub(crate) fn published(&self) -> bool {
        self.outcome != CommitOutcome::NotCommitted
    }
}

impl From<SaveFailure> for ContextError {
    fn from(failure: SaveFailure) -> Self {
        failure.error
    }
}

fn not_committed(error: ContextError) -> SaveFailure {
    SaveFailure {
        outcome: CommitOutcome::NotCommitted,
        index_published: false,
        error,
    }
}

fn revision_conflict() -> SaveFailure {
    not_committed(ContextError::Persistence(
        "RevisionConflict: context source changed since load".into(),
    ))
}

// ---------- file reading ----------

fn read_dev_ino(metadata: &fs::Metadata) -> (u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (metadata.dev(), metadata.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        (0, 0)
    }
}

fn lock_write_lock(anchor: &Path) -> Result<crate::persist::WriteLock, SaveFailure> {
    // Non-blocking lock, exactly the pre-journal semantics: a cross-
    // process writer holding the lock fails this save immediately —
    // never blocks it. The in-process runtime lock already sequences a
    // session's own saves, so contention here always means a foreign
    // writer. WouldBlock reaches the caller as the same "context write
    // lock" Persistence error the legacy save produced; io errors are
    // converted back before formatting, because TryLockError's Display
    // drops the underlying error message. The guard unlocks explicitly
    // before closing — without that, children forked by ANY thread
    // while the save holds the lock inherit the locked file description
    // (macOS shares flock descriptions across fork) and the save's own
    // next lock acquisition WouldBlocks against the child.
    crate::persist::WriteLock::acquire(&lock_path(anchor)).map_err(|e| {
        not_committed(match e {
            // The open failing is the operating system's own io
            // failure — a missing directory, permissions, a directory
            // squatting on the path — reported under its own "open"
            // context exactly as the pre-WriteLock save did, never
            // flattened into lock contention.
            crate::persist::WriteLockError::Open(error) => {
                io_error("context write lock open", error)
            }
            crate::persist::WriteLockError::TryLock(error) => {
                io_error("context write lock", std::io::Error::from(error))
            }
        })
    })
}

/// Reads the journal and scans it. A scan failure is fail-closed for
/// readers and writers alike.
fn scan_journal_file(path: &Path) -> Result<(Vec<u8>, ScanOutcome, (u64, u64)), ContextError> {
    #[cfg(test)]
    crate::testing::read_hook::fire(path);
    let bytes = fs::read(path).map_err(|e| io_error("read context journal", e))?;
    let metadata = fs::metadata(path).map_err(|e| io_error("stat context journal", e))?;
    let scan = scan_journal(&bytes)?;
    Ok((bytes, scan, read_dev_ino(&metadata)))
}

// ---------- legacy cleanup gate ----------

/// What the legacy json next to an authoritative journal is.
enum LegacyJsonState {
    /// Nothing to clean up.
    Absent,
    /// The exact bytes the journal was migrated from: the legal cleanup
    /// window, unlinking is safe.
    MigratedSource,
    /// Any other json — hash mismatch, or a journal that never migrated.
    /// Never deleted, never overwritten: writers fail closed (the
    /// §8.1 truth table).
    Foreign,
}

/// Classifies the legacy json inside the write lock, reading it once.
fn legacy_json_state(
    anchor: &Path,
    migrated_from: &Option<(u32, String)>,
) -> Result<LegacyJsonState, SaveFailure> {
    let legacy = legacy_path(anchor);
    let json_bytes = match fs::read(&legacy) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(LegacyJsonState::Absent),
        Err(e) => return Err(not_committed(io_error("legacy cleanup read", e))),
    };
    let hash = crate::persist::sha256_hex(&json_bytes);
    let matches = matches!(migrated_from, Some((_, expected)) if *expected == hash);
    if matches {
        Ok(LegacyJsonState::MigratedSource)
    } else {
        Ok(LegacyJsonState::Foreign)
    }
}

fn foreign_legacy_failure(anchor: &Path) -> SaveFailure {
    not_committed(ContextError::Persistence(format!(
        "JournalConflict: {} exists alongside the journal but is not the migrated source; refusing to delete or overwrite it",
        legacy_path(anchor).display()
    )))
}

/// Unlinks the legacy json whose bytes ARE the migrated source, then
/// syncs the directory. Only ever called after classification proved
/// the hash match; the unlink failure is a secondary error of an
/// already-valid scene, never a reason to abort the write.
fn unlink_migrated_legacy(anchor: &Path) -> Option<ContextError> {
    let dir = anchor.parent().unwrap_or(anchor);
    let legacy = legacy_path(anchor);
    match injected_unlink(&legacy, dir).and_then(|()| injected_dirsync(dir)) {
        Ok(()) => None,
        Err(error) => Some(io_error("legacy cleanup unlink", error)),
    }
}

/// Inside the write lock: when the journal is authoritative and the
/// legacy json still exists with matching migrated_from hash, unlink it
/// and sync the directory (the migration cleanup window). A hash
/// mismatch — or any json next to a journal that never migrated — fails
/// closed: the old file is never deleted when it is not the exact bytes
/// the journal was built from.
/// Returns Ok(None) when nothing needed doing or cleanup succeeded,
/// Ok(Some) with the secondary error when the unlink failed, Err on
/// fail-closed scenes.
fn legacy_cleanup_gate(
    anchor: &Path,
    migrated_from: &Option<(u32, String)>,
) -> Result<Option<ContextError>, SaveFailure> {
    match legacy_json_state(anchor, migrated_from)? {
        LegacyJsonState::Absent => Ok(None),
        LegacyJsonState::Foreign => Err(foreign_legacy_failure(anchor)),
        LegacyJsonState::MigratedSource => Ok(unlink_migrated_legacy(anchor)),
    }
}

// ---------- scan with fast path ----------

enum DiskScan {
    /// The scanned token and the physical anchors of the current file.
    Clean {
        scan: ScanOutcome,
        dev: u64,
        ino: u64,
    },
}

/// Scans the journal for the CAS, using the writer cache to avoid
/// re-reading history when nothing intervened. The fast path requires
/// all three: same inode, size == committed_end, and the cached last
/// commit frame bytes still sitting exactly at the tail. This only ever
/// proves that cooperative writers left the layout untouched — it is not
/// a defense against in-place tampering, which is outside the threat
/// model (content objects remain hash-verified on apply).
fn scan_for_writer(
    file: &mut fs::File,
    writer: Option<&WriterState>,
) -> Result<DiskScan, ContextError> {
    let metadata = file
        .metadata()
        .map_err(|e| io_error("stat context journal", e))?;
    let (dev, ino) = read_dev_ino(&metadata);
    let size = metadata.len();
    if let Some(writer) = writer
        && (dev, ino) == (writer.dev, writer.ino)
        && size == writer.committed_end
    {
        let len = writer.last_commit.len() as u64;
        if writer.committed_end >= len {
            let mut tail = vec![0u8; len as usize];
            file.seek(SeekFrom::Start(writer.committed_end - len))
                .and_then(|_| file.read_exact(&mut tail))
                .map_err(|e| io_error("read commit anchor", e))?;
            if tail == writer.last_commit {
                return Ok(DiskScan::Clean {
                    scan: ScanOutcome {
                        meta: JournalMeta {
                            store_id: writer.store_id.clone(),
                            migrated_from: writer.migrated_from.clone(),
                        },
                        rev: writer.rev,
                        salt: writer.salt.clone(),
                        committed_end: writer.committed_end,
                        last_commit: writer.last_commit.clone(),
                        tail_bytes: 0,
                    },
                    dev,
                    ino,
                });
            }
        }
    }
    // Anything intervened (or a cold writer): full scan. This is rare —
    // it means another writer touched the file, which almost always ends
    // in a conflict anyway — and it is never the per-commit steady path.
    file.seek(SeekFrom::Start(0))
        .map_err(|e| io_error("seek context journal", e))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| io_error("read context journal", e))?;
    let scan = scan_journal(&bytes)?;
    Ok(DiskScan::Clean { scan, dev, ino })
}

// ---------- quarantine and truncation ----------

/// Copies the uncommitted tail bytes aside before truncation: the copy
/// is synced and the directory synced BEFORE the file is shortened, so
/// the evidence is durable no matter what happens next. The copy is
/// never overwritten with different content and never adopted.
fn quarantine_tail(
    anchor: &Path,
    file: &mut fs::File,
    committed_end: u64,
) -> Result<(), ContextError> {
    let dir = anchor.parent().unwrap_or(anchor);
    let size = file
        .metadata()
        .map_err(|e| io_error("stat before quarantine", e))?
        .len();
    if size <= committed_end {
        return Ok(());
    }
    let mut tail = Vec::new();
    file.seek(SeekFrom::Start(committed_end))
        .and_then(|_| file.read_to_end(&mut tail))
        .map_err(|e| io_error("read tail for quarantine", e))?;
    if tail.is_empty() {
        return Ok(());
    }
    quarantine_tail_bytes(anchor, committed_end, &tail)
}

/// Publishes `tail` — the uncommitted bytes after `committed_end` — as
/// durable quarantine evidence before they are truncated or replaced
/// away. The evidence copy is synced and the directory synced inside
/// `publish_bytes_in_place`, so the evidence is durable before the
/// caller ever destroys the original bytes.
fn quarantine_tail_bytes(
    anchor: &Path,
    committed_end: u64,
    tail: &[u8],
) -> Result<(), ContextError> {
    let dir = anchor.parent().unwrap_or(anchor);
    let name = format!(
        "context.journal.torn-{}-{}",
        committed_end,
        &crate::persist::sha256_hex(tail)[..8]
    );
    let target = dir.join(&name);
    let published = crate::persist::publish_bytes_in_place(&target, tail)
        .map_err(|e| io_error("quarantine torn tail", e))?;
    if !published {
        // The name already exists. The name binds offset and the first
        // eight hex digits of the tail's sha256, so an identical file is
        // this same evidence already quarantined (a torn retry of the
        // same tail) and is reusable. DIFFERENT bytes under this name
        // mean the evidence slot cannot be trusted — a 32-bit prefix
        // collision or outside tampering — and truncating the tail would
        // destroy it without durable evidence. Fail closed before the
        // file is ever shortened: the journal keeps every byte and the
        // existing evidence is never touched.
        let existing = fs::read(&target).map_err(|e| io_error("read quarantine evidence", e))?;
        if existing != tail {
            return Err(ContextError::Persistence(format!(
                "JournalQuarantineConflict: {} exists with different content; refusing to truncate the uncommitted tail of {}",
                target.display(),
                journal_path(anchor).display()
            )));
        }
    }
    Ok(())
}

/// Quarantines the uncommitted tail of an in-memory byte image, for the
/// whole-file replacement paths that never open the file for appending
/// (compaction). `bytes` must be the bytes `scan` was computed from.
fn quarantine_tail_image(
    anchor: &Path,
    bytes: &[u8],
    scan: &ScanOutcome,
) -> Result<(), ContextError> {
    let start = scan.committed_end as usize;
    if bytes.len() <= start {
        return Ok(());
    }
    quarantine_tail_bytes(anchor, scan.committed_end, &bytes[start..])
}

// ---------- the commit paths ----------

struct PreparedCommit {
    bytes: Vec<u8>,
    mut_len: usize,
    rev: u64,
    salt: String,
}

fn prepare_frames(ops: &[Value], rev: u64) -> Result<PreparedCommit, ContextError> {
    let salt = salt();
    let mut bytes = mutation_frame_bytes(ops)?;
    let mut_len = bytes.len();
    let mut crc = crc32fast::Hasher::new();
    crc.update(&bytes);
    let commit = commit_frame_bytes(rev, &salt, 1, mut_len as u64, crc.finalize());
    bytes.extend_from_slice(&commit);
    Ok(PreparedCommit {
        bytes,
        mut_len,
        rev,
        salt,
    })
}

fn materialize_bytes(
    rows: &Rows,
    meta: &JournalMeta,
    rev: u64,
    salt_override: Option<&str>,
) -> Result<(Vec<u8>, String), ContextError> {
    let mut ops = Vec::new();
    for (collection, rows) in [
        ("messages", &rows.messages),
        ("blocks", &rows.blocks),
        ("usage", &rows.usage),
        ("turns", &rows.turns),
        ("groups", &rows.groups),
        ("input_items", &rows.input_items),
    ] {
        for row in rows {
            ops.push(json!(["app", collection, row]));
        }
    }
    for (hash, text) in &rows.objects {
        ops.push(json!(["obj", hash, text]));
    }
    for (binding, hash) in &rows.bindings {
        ops.push(json!(["bind", binding, hash]));
    }
    for (key, value) in [
        ("manifest_head", &rows.manifest_head),
        ("working_state", &rows.working_state),
        ("budget_state", &rows.budget_state),
        ("memory_prefix", &rows.memory_prefix),
    ] {
        ops.push(json!(["set", key, value]));
    }
    ops.push(json!(["scalars", rows.scalars]));
    let mut bytes = header_frame_bytes(meta);
    let mut_bytes = mutation_frame_bytes(&ops)?;
    let mut_len = mut_bytes.len();
    let mut crc = crc32fast::Hasher::new();
    crc.update(&mut_bytes);
    bytes.extend_from_slice(&mut_bytes);
    let salt = salt_override.map(str::to_owned).unwrap_or_else(salt);
    let commit = commit_frame_bytes(rev, &salt, 1, mut_len as u64, crc.finalize());
    bytes.extend_from_slice(&commit);
    Ok((bytes, salt))
}

/// Verifies a freshly materialized journal byte image by replaying it:
/// the replayed rows must equal the rows it was built from. Runs before
/// publication so a bad materialization can never be published.
fn verify_materialization(bytes: &[u8], expected: &Rows) -> Result<(), ContextError> {
    scan_journal(bytes)?;
    let replayed = rows_from_frames(bytes)?;
    if &replayed != expected {
        return Err(ContextError::Serialization(
            "JournalVerification: materialized journal does not replay to the candidate".into(),
        ));
    }
    state_from_rows(&replayed)?;
    Ok(())
}

pub(crate) struct SaveOk {
    pub index_published: bool,
}

/// The one save entry. `base` is the state the candidate was cloned from
/// (the runtime's live state on the hot path); `writer` carries the
/// runtime's cache across saves and is filled in on first migration.
/// `force_replace` is set by the clear path: clear is always a
/// whole-file replacement, never an incremental diff.
pub(crate) fn save_published(
    anchor: &Path,
    base: &ContextState,
    candidate: &mut ContextState,
    writer: &mut Option<WriterState>,
    force_replace: bool,
) -> Result<SaveOk, SaveFailure> {
    candidate.validate().map_err(not_committed)?;
    let expected_parent = candidate.source_token().cloned();
    match &expected_parent {
        Some(SourceToken::Legacy { .. }) => save_migration(anchor, candidate, writer),
        _ if force_replace => save_clear(anchor, base, candidate, writer),
        _ => save_store(anchor, base, candidate, writer),
    }
}

fn finish_index(
    dir: &Path,
    candidate: &ContextState,
    outcome: CommitOutcome,
) -> Result<SaveOk, SaveFailure> {
    match super::last_message::write_index(dir, candidate.last_message_at().as_deref()) {
        Ok(()) => Ok(SaveOk {
            index_published: true,
        }),
        Err(index_error) => Err(SaveFailure {
            outcome,
            index_published: index_error.committed,
            error: ContextError::Persistence(format!(
                "context saved but its last-message index failed: {}",
                std::io::Error::from(index_error)
            )),
        }),
    }
}

fn cache_from_candidate(candidate: &ContextState) -> Result<CommittedCache, ContextError> {
    Ok(CommittedCache {
        manifest_head: manifest_head_of(candidate),
        working_state: serde_json::to_value(&candidate.working_state)
            .map_err(|e| ContextError::Serialization(e.to_string()))?,
        budget_state: serde_json::to_value(&candidate.view.budget_state)
            .map_err(|e| ContextError::Serialization(e.to_string()))?,
        memory_prefix: serde_json::to_value(&candidate.view.memory_prefix)
            .map_err(|e| ContextError::Serialization(e.to_string()))?,
        scalars: scalars_of(candidate),
    })
}

/// The incremental hot path.
fn save_store(
    anchor: &Path,
    base: &ContextState,
    candidate: &mut ContextState,
    writer_slot: &mut Option<WriterState>,
) -> Result<SaveOk, SaveFailure> {
    let dir = anchor.parent().unwrap_or(anchor);
    let _lock = lock_write_lock(anchor)?;
    let journal = journal_path(anchor);
    if !journal.exists() {
        // Birth or birth-conflict: a candidate without a parent token is
        // a fresh materialization; any legacy json still present makes it
        // a conflict (today: hash mismatch with a missing source).
        if legacy_path(anchor).exists() {
            return Err(revision_conflict());
        }
        if candidate.source_token().is_some() {
            return Err(revision_conflict());
        }
        return birth_store(anchor, candidate, writer_slot);
    }
    let mut file = fs::OpenOptions::new()
        .read(true)
        .append(true)
        .open(&journal)
        .map_err(|e| not_committed(io_error("open context journal", e)))?;
    let scan = scan_for_writer(&mut file, writer_slot.as_ref()).map_err(not_committed)?;
    let DiskScan::Clean { scan, dev, ino } = scan;
    // cleanup gate: a leftover legacy json next to a migrated journal is
    // unlinked here, never when its bytes are not the migrated source.
    let mut deferred_error = legacy_cleanup_gate(anchor, &scan.meta.migrated_from)?;
    // CAS: the disk token must equal the candidate's parent token.
    let disk_token = scan.token();
    if candidate.source_token() != Some(&disk_token) {
        return Err(revision_conflict());
    }
    let cache = match writer_slot.as_ref() {
        Some(writer) => writer.cache.clone(),
        None => {
            // standalone writer: the committed values come from replay.
            let bytes = fs::read(&journal)
                .map_err(|e| not_committed(io_error("read context journal", e)))?;
            let rows = rows_from_frames(&bytes).map_err(not_committed)?;
            CommittedCache::from_rows(&rows)
        }
    };
    let ops = diff_states(base, candidate, &cache).map_err(not_committed)?;
    let outcome = CommitOutcome::Committed;
    let mut new_end = scan.committed_end;
    let mut last_commit = scan.last_commit.clone();
    let mut rev = scan.rev;
    let mut salt = scan.salt.clone();
    if !ops.is_empty() {
        // Quarantine and truncate the uncommitted tail before appending.
        if scan.tail_bytes > 0 {
            quarantine_tail(anchor, &mut file, scan.committed_end).map_err(not_committed)?;
            file.set_len(scan.committed_end)
                .map_err(|e| not_committed(io_error("truncate torn tail", e)))?;
            injected_sync(&file, dir).map_err(|e| {
                // The truncation itself is not the commit: nothing of the
                // candidate was written yet.
                SaveFailure {
                    outcome: CommitOutcome::NotCommitted,
                    index_published: false,
                    error: io_error("sync after truncate", e),
                }
            })?;
        }
        rev = scan.rev + 1;
        let frames = prepare_frames(&ops, rev).map_err(not_committed)?;
        salt = frames.salt.clone();
        // Write frame bytes with a full-write loop. Only when the commit
        // frame's last byte is durably written can this commit exist.
        if let Err(error) = injected_write(&mut file, &frames.bytes, dir) {
            return Err(not_committed(io_error("append commit frames", error)));
        }
        // The commit bytes are fully written. Whatever the sync outcome,
        // the candidate may become the disk truth — so its token advances
        // NOW, before the sync is even attempted. An Unknown outcome then
        // still carries THIS commit's unique (rev, salt): the old token
        // names different content, and letting the adopted candidate keep
        // it would let token-keyed caches (the projection analysis cache)
        // serve the old content for the new state.
        candidate.set_source_token(SourceToken::Store {
            store_id: scan.meta.store_id.clone(),
            rev,
            salt: salt.clone(),
        });
        if let Err(error) = injected_sync(&file, dir) {
            return Err(SaveFailure {
                outcome: CommitOutcome::Unknown,
                index_published: false,
                error: io_error("sync context journal", error),
            });
        }
        new_end = scan.committed_end + frames.bytes.len() as u64;
        last_commit = frames.bytes[frames.mut_len..].to_vec();
    }
    let token = SourceToken::Store {
        store_id: scan.meta.store_id.clone(),
        rev,
        salt: salt.clone(),
    };
    candidate.set_source_token(token.clone());
    if let Some(writer) = writer_slot.as_mut() {
        writer.dev = dev;
        writer.ino = ino;
        writer.committed_end = new_end;
        writer.rev = rev;
        writer.salt = salt;
        writer.store_id = scan.meta.store_id.clone();
        writer.last_commit = last_commit;
        writer.migrated_from = scan.meta.migrated_from.clone();
        writer.cache = cache_from_candidate(candidate).map_err(not_committed)?;
    } else {
        *writer_slot = Some(WriterState {
            dev,
            ino,
            committed_end: new_end,
            rev,
            salt,
            store_id: scan.meta.store_id.clone(),
            last_commit,
            cache: cache_from_candidate(candidate).map_err(not_committed)?,
            migrated_from: scan.meta.migrated_from.clone(),
        });
    }
    match finish_index(dir, candidate, outcome) {
        Ok(ok) => {
            if let Some(error) = deferred_error.take() {
                return Err(SaveFailure {
                    outcome,
                    index_published: true,
                    error,
                });
            }
            Ok(ok)
        }
        Err(failure) => Err(failure),
    }
}

/// The first store of a session directory: whole-file materialization.
fn birth_store(
    anchor: &Path,
    candidate: &mut ContextState,
    writer_slot: &mut Option<WriterState>,
) -> Result<SaveOk, SaveFailure> {
    let meta = JournalMeta {
        store_id: uuid::Uuid::new_v4().to_string(),
        migrated_from: None,
    };
    let rows = rows_from_state(candidate).map_err(not_committed)?;
    let (bytes, salt) = materialize_bytes(&rows, &meta, 1, None).map_err(not_committed)?;
    verify_materialization(&bytes, &rows).map_err(not_committed)?;
    let dir = anchor.parent().unwrap_or(anchor);
    let target = journal_path(anchor);
    // A rename that committed IS the published journal: the candidate's
    // token must advance before the error is ever reported, or the next
    // save would conflict against a disk truth it actually owns.
    let publish_error = match write_replace_file(dir, &target, &bytes) {
        Ok(()) => None,
        Err(replace) if replace.committed => Some(replace.error),
        Err(replace) => {
            return Err(SaveFailure {
                outcome: CommitOutcome::NotCommitted,
                index_published: false,
                error: io_error("publish context journal", replace.error),
            });
        }
    };
    let adopted = finish_replace_adoption(
        anchor,
        candidate,
        writer_slot,
        &meta,
        1,
        &salt,
        &rows,
        &bytes,
    );
    match (adopted, publish_error) {
        (Ok(ok), None) => Ok(ok),
        (Ok(_), Some(error)) => Err(SaveFailure {
            outcome: CommitOutcome::Committed,
            index_published: true,
            error: io_error("publish context journal", error),
        }),
        (Err(failure), _) => Err(failure),
    }
}

/// Shared adoption after a whole-file replacement committed.
fn finish_replace_adoption(
    anchor: &Path,
    candidate: &mut ContextState,
    writer_slot: &mut Option<WriterState>,
    meta: &JournalMeta,
    rev: u64,
    salt: &str,
    rows: &Rows,
    bytes: &[u8],
) -> Result<SaveOk, SaveFailure> {
    let scan = scan_journal(bytes).map_err(not_committed)?;
    let dir = anchor.parent().unwrap_or(anchor);
    let metadata = fs::metadata(journal_path(anchor))
        .map_err(|e| not_committed(io_error("stat context journal", e)))?;
    let (dev, ino) = read_dev_ino(&metadata);
    candidate.set_source_token(SourceToken::Store {
        store_id: meta.store_id.clone(),
        rev,
        salt: salt.to_owned(),
    });
    *writer_slot = Some(WriterState {
        dev,
        ino,
        committed_end: scan.committed_end,
        rev,
        salt: salt.to_owned(),
        store_id: meta.store_id.clone(),
        last_commit: scan.last_commit.clone(),
        cache: CommittedCache::from_rows(rows),
        migrated_from: meta.migrated_from.clone(),
    });
    finish_index(dir, candidate, CommitOutcome::Committed)
}

/// clear: CAS then a whole-file replacement with the cleared candidate.
/// The migration cleanup window is closed in the same lock (plan
/// §8.2/§8.3): a legacy json whose hash matches migrated_from is
/// unlinked once the replacement has committed, its failure reported as
/// a secondary error; a json that is NOT the migrated source fails the
/// clear closed before anything is written and is never deleted.
fn save_clear(
    anchor: &Path,
    base: &ContextState,
    candidate: &mut ContextState,
    writer_slot: &mut Option<WriterState>,
) -> Result<SaveOk, SaveFailure> {
    let _ = base;
    let dir = anchor.parent().unwrap_or(anchor);
    let _lock = lock_write_lock(anchor)?;
    let journal = journal_path(anchor);
    if !journal.exists() {
        // A clear on a session never yet stored is just a birth; a
        // foreign json next to it is a conflict exactly as in save_store.
        if legacy_path(anchor).exists() || candidate.source_token().is_some() {
            return Err(revision_conflict());
        }
        return birth_store(anchor, candidate, writer_slot);
    }
    let (bytes, scan, _) = scan_journal_file(&journal).map_err(not_committed)?;
    let _ = bytes;
    // Classify the legacy json BEFORE writing anything: a foreign json
    // fails the whole clear closed, the journal untouched.
    let cleanup_pending = match legacy_json_state(anchor, &scan.meta.migrated_from)? {
        LegacyJsonState::Absent => false,
        LegacyJsonState::Foreign => return Err(foreign_legacy_failure(anchor)),
        LegacyJsonState::MigratedSource => true,
    };
    let disk_token = scan.token();
    if candidate.source_token() != Some(&disk_token) {
        return Err(revision_conflict());
    }
    let rows = rows_from_state(candidate).map_err(not_committed)?;
    let rev = scan.rev + 1;
    let meta = JournalMeta {
        store_id: scan.meta.store_id.clone(),
        migrated_from: scan.meta.migrated_from.clone(),
    };
    let (image, salt) = materialize_bytes(&rows, &meta, rev, None).map_err(not_committed)?;
    verify_materialization(&image, &rows).map_err(not_committed)?;
    let publish_error = match write_replace_file(dir, &journal, &image) {
        Ok(()) => None,
        Err(replace) if replace.committed => Some(replace.error),
        Err(replace) => {
            return Err(SaveFailure {
                outcome: CommitOutcome::NotCommitted,
                index_published: false,
                error: io_error("publish cleared journal", replace.error),
            });
        }
    };
    // The replacement committed. Clear completes the migration cleanup
    // window in the same lock; an unlink failure is a secondary error of
    // the committed clear, and the next write completes it idempotently.
    let cleanup_error = if cleanup_pending {
        unlink_migrated_legacy(anchor)
    } else {
        None
    };
    let adopted = finish_replace_adoption(
        anchor,
        candidate,
        writer_slot,
        &meta,
        rev,
        &salt,
        &rows,
        &image,
    );
    let secondary =
        cleanup_error.or_else(|| publish_error.map(|e| io_error("publish cleared journal", e)));
    match (adopted, secondary) {
        (Ok(ok), None) => Ok(ok),
        (Ok(_), Some(error)) => Err(SaveFailure {
            outcome: CommitOutcome::Committed,
            index_published: true,
            error,
        }),
        (Err(failure), _) => Err(failure),
    }
}

/// The first save of a legacy (V3/V5 json) session: migration fused into
/// this commit.
fn save_migration(
    anchor: &Path,
    candidate: &mut ContextState,
    writer_slot: &mut Option<WriterState>,
) -> Result<SaveOk, SaveFailure> {
    let Some(SourceToken::Legacy {
        hash: expected_hash,
        schema_version,
    }) = candidate.source_token().cloned()
    else {
        return Err(not_committed(ContextError::Persistence(
            "migration requires a legacy source token".into(),
        )));
    };
    let dir = anchor.parent().unwrap_or(anchor);
    let _lock = lock_write_lock(anchor)?;
    let journal = journal_path(anchor);
    if journal.exists() {
        // Another writer migrated already; this runtime's legacy parent
        // can never commit again.
        return Err(revision_conflict());
    }
    let legacy = legacy_path(anchor);
    let json_bytes =
        fs::read(&legacy).map_err(|e| not_committed(io_error("read legacy context", e)))?;
    let hash = crate::persist::sha256_hex(&json_bytes);
    if hash != expected_hash {
        return Err(revision_conflict());
    }
    // V3 backup: same rules as the legacy save — content-addressed name,
    // byte comparison on collision, never overwrite different content.
    if schema_version == 3 {
        let backup = legacy.with_file_name(format!(
            "{}.v3.{hash}.bak",
            legacy
                .file_stem()
                .and_then(std::ffi::OsStr::to_str)
                .unwrap_or("context")
        ));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&backup)
        {
            Ok(mut file) => {
                file.write_all(&json_bytes)
                    .and_then(|()| file.sync_all())
                    .map_err(|e| not_committed(io_error("V3 backup", e)))?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let existing =
                    fs::read(&backup).map_err(|e| not_committed(io_error("V3 backup read", e)))?;
                if existing != json_bytes {
                    return Err(not_committed(ContextError::Persistence(
                        "existing V3 backup differs from source".into(),
                    )));
                }
            }
            Err(e) => return Err(not_committed(io_error("V3 backup", e))),
        }
    }
    let meta = JournalMeta {
        store_id: uuid::Uuid::new_v4().to_string(),
        migrated_from: Some((schema_version, hash)),
    };
    let rows = rows_from_state(candidate).map_err(not_committed)?;
    let (image, salt) = materialize_bytes(&rows, &meta, 1, None).map_err(not_committed)?;
    verify_materialization(&image, &rows).map_err(not_committed)?;
    let publish_error = match write_replace_file(dir, &journal, &image) {
        Ok(()) => None,
        Err(replace) if replace.committed => Some(replace.error),
        Err(replace) => {
            return Err(SaveFailure {
                outcome: CommitOutcome::NotCommitted,
                index_published: false,
                error: io_error("publish migrated journal", replace.error),
            });
        }
    };
    // The journal is published and verified. Removing the legacy json is
    // the cleanup step; its failure leaves a legal window the next write
    // completes under the same lock.
    let cleanup_error = unlink_migrated_legacy(anchor);
    let adopted = finish_replace_adoption(
        anchor,
        candidate,
        writer_slot,
        &meta,
        1,
        &salt,
        &rows,
        &image,
    );
    let secondary =
        cleanup_error.or_else(|| publish_error.map(|e| io_error("publish migrated journal", e)));
    match (adopted, secondary) {
        (Ok(ok), None) => Ok(ok),
        (Ok(_), Some(error)) => Err(SaveFailure {
            outcome: CommitOutcome::Committed,
            index_published: true,
            error,
        }),
        (Err(failure), _) => Err(failure),
    }
}

// ---------- unified loading ----------

pub(crate) struct LoadedContext {
    pub state: ContextState,
    pub writer: Option<WriterState>,
    /// The journal is authoritative and the legacy json is still present
    /// with matching hash: the next write completes the unlink.
    pub legacy_cleanup_pending: bool,
}

fn load_store(anchor: &Path) -> Result<LoadedContext, ContextError> {
    let path = journal_path(anchor);
    let (bytes, scan, _) = scan_journal_file(&path)?;
    let rows = rows_from_frames(&bytes)?;
    let mut state = state_from_rows(&rows)?;
    state.set_source_token(scan.token());
    let metadata = fs::metadata(&path).map_err(|e| io_error("stat context journal", e))?;
    let (dev, ino) = read_dev_ino(&metadata);
    let writer = WriterState {
        dev,
        ino,
        committed_end: scan.committed_end,
        rev: scan.rev,
        salt: scan.salt.clone(),
        store_id: scan.meta.store_id.clone(),
        last_commit: scan.last_commit.clone(),
        cache: CommittedCache::from_rows(&rows),
        migrated_from: scan.meta.migrated_from.clone(),
    };
    Ok(LoadedContext {
        state,
        writer: Some(writer),
        legacy_cleanup_pending: false,
    })
}

/// The single structured load entry (plan §8.1): journal sessions replay,
/// legacy sessions parse as before, mixed directories follow the
/// migration truth table. Read-only never creates or modifies anything.
pub(crate) fn load_session(dir: &Path) -> Result<LoadedContext, ContextError> {
    load_anchor(&dir.join(LEGACY_NAME))
}

/// The structured load of one context anchor: journal sessions replay,
/// legacy sessions parse as before, mixed directories follow the
/// migration truth table. Read-only never creates or modifies anything.
pub(crate) fn load_anchor(anchor: &Path) -> Result<LoadedContext, ContextError> {
    let journal = journal_path(anchor);
    let legacy = legacy_path(anchor);
    let journal_exists = journal.is_file();
    let legacy_exists = legacy.is_file();
    match (journal_exists, legacy_exists) {
        (false, true) => {
            let state = ContextState::load(&legacy)?;
            Ok(LoadedContext {
                state,
                writer: None,
                legacy_cleanup_pending: false,
            })
        }
        (true, false) => load_store(anchor),
        (true, true) => {
            let (_, scan, _) = scan_journal_file(&journal)?;
            let json_bytes = fs::read(&legacy).map_err(|e| io_error("read legacy context", e))?;
            let hash = crate::persist::sha256_hex(&json_bytes);
            let matches =
                matches!(&scan.meta.migrated_from, Some((_, expected)) if *expected == hash);
            if !matches {
                return Err(ContextError::Persistence(format!(
                    "JournalConflict: {} exists alongside the journal but is not the migrated source (sha256 {hash}); manual repair required",
                    legacy.display()
                )));
            }
            let mut loaded = load_store(anchor)?;
            loaded.legacy_cleanup_pending = true;
            Ok(loaded)
        }
        (false, false) => Err(ContextError::Persistence(format!(
            "failed to read context state from {}: no journal or legacy json",
            anchor.display()
        ))),
    }
}

/// Derives the diff base for a standalone save (no live runtime): replay
/// the store, or load the legacy file, or start empty for a birth.
pub(crate) fn standalone_base(
    dir: &Path,
) -> Result<(ContextState, Option<WriterState>), ContextError> {
    let anchor = dir.join(LEGACY_NAME);
    if journal_path(&anchor).is_file() || legacy_path(&anchor).is_file() {
        let loaded = load_session(dir)?;
        Ok((loaded.state, loaded.writer))
    } else {
        Ok((ContextState::new(), None))
    }
}

// ---------- compaction ----------

/// Opportunistic whole-file compaction at session open. Triggered only
/// when retired bytes exceed both the live size and 4 MiB; never on the
/// steady commit path. The token (store id, revision, salt) is preserved
/// so undo, memory and projection caches are unaffected.
pub(crate) fn compact_if_needed(dir: &Path) -> Result<Option<WriterState>, ContextError> {
    let anchor = dir.join(LEGACY_NAME);
    const MIN_RETIRED: u64 = 4 * 1024 * 1024;
    let journal = journal_path(&anchor);
    if !journal.is_file() {
        return Ok(None);
    }
    let file_size = fs::metadata(&journal)
        .map_err(|e| io_error("stat context journal", e))?
        .len();
    // Fast path: `retired` is file minus live and live is never
    // negative, so a file at or below the retired threshold can never
    // hold 4 MiB of retired bytes — the scan itself is skipped and the
    // steady-state open costs exactly one stat. Everything larger is
    // scanned and the real retired/live comparison decides (R2 §6.2:
    // retired strictly above 4 MiB AND above live); the cost of this
    // honesty is that a 4–8 MiB live-dominated store now pays one full
    // scan per open without ever compacting.
    if file_size <= MIN_RETIRED {
        return Ok(None);
    }
    let (bytes, scan, _) = scan_journal_file(&journal)?;
    let rows = rows_from_frames(&bytes)?;
    let meta = JournalMeta {
        store_id: scan.meta.store_id.clone(),
        migrated_from: scan.meta.migrated_from.clone(),
    };
    let (image, _) = materialize_bytes(&rows, &meta, scan.rev, Some(&scan.salt))?;
    let live = image.len() as u64;
    let retired = (bytes.len() as u64).saturating_sub(live);
    if retired <= MIN_RETIRED || retired <= live {
        return Ok(None);
    }
    let _lock = lock_write_lock(&anchor).map_err(|f| f.error)?;
    // Re-scan inside the lock: another writer may have committed since,
    // and compaction must never resurrect retired bytes past it.
    let (bytes, scan, _) = scan_journal_file(&journal)?;
    let rows = rows_from_frames(&bytes)?;
    let meta = JournalMeta {
        store_id: scan.meta.store_id.clone(),
        migrated_from: scan.meta.migrated_from.clone(),
    };
    let (image, salt) = materialize_bytes(&rows, &meta, scan.rev, Some(&scan.salt))?;
    // At THIS callsite — never inside verify_materialization itself —
    // the replayed rows just compared byte-equal to the disk rows, so
    // any structural error the materialization verification still
    // finds (a dangling object reference, a missing message binding or
    // content object, a refs inconsistency) can only be semantic
    // corruption of the committed on-disk data. Errors ALREADY in the
    // corruption family (JournalCorrupt/JournalUnsupported/
    // JournalVerification — the verdicts of the scan and row-restore
    // inside the verification itself) return as they are; everything
    // else is mapped into the family here. Either way compaction fails
    // closed BEFORE quarantine and replacement, so the damaged store
    // keeps every byte. The save-time callsites of the same
    // verification validate in-memory candidates, where the same error
    // means a broken candidate, never disk damage.
    if let Err(error) = verify_materialization(&image, &rows) {
        if is_corruption(&error) {
            return Err(error);
        }
        return Err(corrupt(0, error));
    }
    // The replacement retires the uncommitted tail along with everything
    // else: quarantine it durably before it can vanish, exactly the
    // evidence rule of a truncation (§5.3). Clear is exempt — clear is
    // the user's explicit destruction of the context.
    quarantine_tail_image(&anchor, &bytes, &scan)?;
    write_replace_file(dir, &journal, &image).map_err(|replace| {
        SaveFailure {
            outcome: if replace.committed {
                CommitOutcome::Committed
            } else {
                CommitOutcome::NotCommitted
            },
            index_published: true,
            error: io_error("publish compacted journal", replace.error),
        }
        .error
    })?;
    let (_, scan, ids) = scan_journal_file(&journal)?;
    let _ = salt;
    Ok(Some(WriterState::from_scan(scan, &rows, ids)))
}
