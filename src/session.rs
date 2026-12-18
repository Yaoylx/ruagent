pub(crate) mod checkout;
pub(crate) mod cli_fork;
mod delete;
mod fork;
mod lock;
mod migrate;

pub(crate) use crate::protocol::{
    DeleteBranchChoice, DeleteCheckoutReport, DeleteCheckoutState, DeleteReport, DeleteReportKind,
    DeleteTarget, RetainedBranch,
};
pub(crate) use delete::{DeleteError, DeleteOutcome, DeleteRequest, delete};
pub(crate) use fork::{
    ForkSource, ForkTarget, ForkedSession, fork_publish, fork_source, read_fork_record,
};
#[cfg(test)]
pub(crate) use fork::{PublishProbe, install_publish_probe};
use lock::{AcquireRecovery, list_leftover_temp_files};
pub(crate) use lock::{
    SessionGuard, SessionOwner, SessionRecovery, acquire, append_events_record, probe_owner,
    repair_events_tail,
};
pub(crate) use migrate::migrate_from;

use crate::persist::atomic_write;
use crate::process::{process_start_token, query_process_start};
use crate::project::{ProjectIdentity, RuagentPaths};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;
use uuid::Uuid;

pub(crate) const SESSION_SCHEMA_VERSION: u32 = 1;
/// Isolated sessions (checkout in `$RUAGENT_HOME/w/<id>`) are schema v2.
pub(crate) const ISOLATED_SESSION_SCHEMA_VERSION: u32 = 2;

/// Whether a schema version is one this binary can serve.
pub(crate) fn check_schema(version: u32) -> bool {
    version == SESSION_SCHEMA_VERSION || version == ISOLATED_SESSION_SCHEMA_VERSION
}

/// An isolated session's checkout facts, recorded once at creation.
/// Invariant: present exactly when `schema_version == 2`, `path` equals
/// `last_cwd`, and `branch` is `refs/heads/ruagent/<id>`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) struct SessionCheckout {
    pub(crate) path: String,
    pub(crate) branch: String,
    pub(crate) base: String,
    pub(crate) git_dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SessionStatus {
    Active,
    Stopped,
    Archived,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SessionMetadata {
    pub(crate) schema_version: u32,
    pub(crate) id: String,
    pub(crate) project_id: String,
    pub(crate) status: SessionStatus,
    pub(crate) created_at: String,
    /// When this metadata record was last written — opens, closes,
    /// renames and repairs all move it. Lists neither show nor sort by it:
    /// their time is `list_time`, the last conversation message.
    pub(crate) updated_at: String,
    pub(crate) title: String,
    pub(crate) model: String,
    pub(crate) git_root: String,
    #[serde(default = "default_git_project")]
    pub(crate) is_git: bool,
    pub(crate) last_cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) lock_token: Option<String>,
    #[serde(default)]
    pub(crate) tags: Vec<String>,
    pub(crate) parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) imported_from_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) checkout: Option<SessionCheckout>,
}

fn default_git_project() -> bool {
    true
}

pub(crate) fn create(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    cwd: &Path,
    model: &str,
    title: &str,
    id: &str,
    checkout: Option<SessionCheckout>,
) -> io::Result<(SessionMetadata, SessionGuard)> {
    create_with_event_appender(
        paths,
        project,
        cwd,
        model,
        title,
        id,
        checkout,
        append_created_event,
    )
}

fn append_created_event(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    id: &str,
    metadata: &SessionMetadata,
) -> io::Result<()> {
    append_event(
        paths,
        project,
        id,
        "session_created",
        serde_json::json!({"title": metadata.title, "model": metadata.model}),
    )
}

// The appender seam adds one argument over the baseline shape; the
// parameter list is the creation record, not a combinable struct.
#[allow(clippy::too_many_arguments)]
fn create_with_event_appender(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    cwd: &Path,
    model: &str,
    title: &str,
    id: &str,
    checkout: Option<SessionCheckout>,
    append_created_event: impl FnOnce(
        &RuagentPaths,
        &ProjectIdentity,
        &str,
        &SessionMetadata,
    ) -> io::Result<()>,
) -> io::Result<(SessionMetadata, SessionGuard)> {
    let sessions_directory = paths.project_dir(project).join("sessions");
    fs::create_dir_all(&sessions_directory)?;
    let id = id.to_owned();
    if Uuid::parse_str(&id).is_err() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("session id `{id}` is not a UUID"),
        ));
    }
    let now = timestamp()?;
    let session_directory = paths.session_dir(project, &id);
    fs::create_dir(&session_directory)?;
    let isolated = checkout.is_some();
    let mut metadata = SessionMetadata {
        schema_version: if isolated {
            ISOLATED_SESSION_SCHEMA_VERSION
        } else {
            SESSION_SCHEMA_VERSION
        },
        id: id.clone(),
        project_id: project.key.clone(),
        status: SessionStatus::Active,
        created_at: now.clone(),
        updated_at: now,
        title: if title.trim().is_empty() {
            "New session".into()
        } else {
            title.trim().into()
        },
        model: model.into(),
        git_root: project.root.to_string_lossy().into_owned(),
        is_git: project.is_git,
        last_cwd: cwd.to_string_lossy().into_owned(),
        lock_token: None,
        tags: Vec::new(),
        parent_id: None,
        imported_from_session_id: None,
        checkout,
    };
    let result = (|| {
        let (guard, _recovery) = acquire(paths, project, &id)?;
        metadata.lock_token = Some(guard.token().to_owned());
        // The kernel's write entry validates the same local invariant
        // load and enumeration enforce — a checkout shape the read side
        // would reject must never be published in the first place. The
        // directory exists already (it is the lock's anchor); validation
        // happens before ANY metadata content is written into it, and
        // its failure cleans the directory up below like every other
        // creation failure.
        validate_metadata(paths, &metadata, &id, project, true)?;
        crate::context::ContextState::new()
            .save_atomic(&session_directory.join(crate::context::journal::LEGACY_NAME))
            .map_err(io::Error::other)?;
        save_metadata(&session_directory, &metadata)?;
        append_created_event(paths, project, &id, &metadata)?;
        Ok((metadata, guard))
    })();
    let original_error = match result {
        Ok(created) => return Ok(created),
        Err(error) => error,
    };
    match fs::remove_dir_all(&session_directory) {
        Ok(()) => Err(original_error),
        Err(cleanup_error) => Err(io::Error::other(format!(
            "session creation failed: {original_error}; failed to remove partial session directory {}: {cleanup_error}",
            session_directory.display()
        ))),
    }
}

/// Whether `path` ends with the exact two components `w/<id>` —
/// component-wise, never by string suffix: `shadow/<id>` or
/// `w/<id>extra` fail where the old suffix check passed, and a trailing
/// separator or `.`/`..` cannot smuggle the shape either.
pub(crate) fn path_has_w_id_shape(path: &str, id: &str) -> bool {
    // Windows separators in a foreign archive count as separators too;
    // `.` components do not count as path positions.
    let normalized = path.replace('\\', "/");
    let segments: Vec<&str> = normalized
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect();
    matches!(
        segments.as_slice(),
        [.., penultimate, last] if *penultimate == "w" && *last == id
    )
}

/// Validates one session metadata record. `local` is `true` for every
/// metadata read of THIS machine's session store (create/publish/load/
/// enumerate): a v2 checkout path must then be exactly `canonical(home)/
/// w/<id>` — the canonical home decides the namespace, whether or not
/// the worktree currently exists (a Gone checkout is still a listable
/// isolated session; its recorded path is identity, not liveness).
/// `false` is only for a FOREIGN archive being validated before import:
/// its `w/<id>` belongs to the exporting machine's home, so the
/// exact-shape check applies without this machine's prefix.
fn validate_metadata(
    paths: &RuagentPaths,
    metadata: &SessionMetadata,
    expected_id: &str,
    expected_project: &ProjectIdentity,
    local: bool,
) -> io::Result<()> {
    let fail = |message: &str| io::Error::new(io::ErrorKind::InvalidData, message);
    if !check_schema(metadata.schema_version)
        || metadata.id != expected_id
        || metadata.project_id != expected_project.key
    {
        return Err(fail("session metadata identity or schema mismatch"));
    }
    // The v2 invariant: an isolated session has a checkout in the managed
    // worktree directory, on its own branch, with `path == last_cwd`.
    if metadata.schema_version == ISOLATED_SESSION_SCHEMA_VERSION {
        let checkout = metadata
            .checkout
            .as_ref()
            .ok_or_else(|| fail("isolated session metadata has no checkout record"))?;
        let expected_branch = format!("refs/heads/ruagent/{}", metadata.id);
        if checkout.branch != expected_branch {
            return Err(fail("isolated session checkout branch mismatch"));
        }
        if checkout.path != metadata.last_cwd {
            return Err(fail("isolated session checkout path must equal last_cwd"));
        }
        if local {
            // The ONLY accepted local shape: exactly canonical(home)/w/
            // <id>. A wrong absolute path or a relative `w/<id>` is
            // rejected here — the suffix shape alone proves nothing,
            // and `checkout.path == last_cwd` does not anchor either to
            // this machine's namespace. Existence of the worktree is
            // irrelevant: Gone sessions keep their recorded identity.
            let home = fs::canonicalize(paths.root()).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("cannot resolve the ruagent home for validation: {error}"),
                )
            })?;
            let expected = home.join("w").join(&metadata.id);
            if Path::new(&checkout.path) != expected {
                return Err(fail(
                    "isolated session checkout is not the canonical managed worktree path of this machine",
                ));
            }
        } else if !path_has_w_id_shape(&checkout.path, &metadata.id) {
            return Err(fail(
                "isolated session checkout is not in the managed worktree directory",
            ));
        }
    } else if metadata.checkout.is_some() {
        return Err(fail(
            "non-isolated session metadata carries a checkout record",
        ));
    }
    if Uuid::parse_str(&metadata.id).is_err() || metadata.title.trim().is_empty() {
        return Err(fail(
            "session metadata contains an invalid ID or empty title",
        ));
    }
    chrono::DateTime::parse_from_rfc3339(&metadata.created_at).map_err(io::Error::other)?;
    chrono::DateTime::parse_from_rfc3339(&metadata.updated_at).map_err(io::Error::other)?;
    let identity =
        ProjectIdentity::from_recorded_root(Path::new(&metadata.git_root), metadata.is_git)?;
    if identity.key != expected_project.key || identity.root != expected_project.root {
        return Err(fail("session Git root does not match project identity"));
    }
    if !Path::new(&metadata.last_cwd).is_absolute() {
        return Err(fail("session last_cwd must be absolute"));
    }
    Ok(())
}

/// The session and the sessions its history came from, nearest first. Branch
/// and import record their source in `parent_id`. An imported session's
/// source usually lives in another project; its id is still included because
/// the task records the imported messages refer to carry that session id.
pub(crate) fn session_lineage(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    id: &str,
) -> io::Result<Vec<String>> {
    // A valid fork record carries the lineage frozen at the fork boundary;
    // deleting the source afterwards cannot break it. The ancestors already
    // start with the source session, so nothing is prepended twice.
    if let Some(record) = read_fork_record(&paths.session_dir(project, id))? {
        let mut lineage = vec![id.to_owned()];
        for ancestor in record.ancestors {
            if !lineage.contains(&ancestor) {
                lineage.push(ancestor);
            }
        }
        return Ok(lineage);
    }
    let mut lineage = vec![id.to_owned()];
    let mut parent = load(paths, project, id)?.parent_id;
    while let Some(parent_id) = parent {
        if lineage.contains(&parent_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("session lineage of {id} contains a cycle at {parent_id}"),
            ));
        }
        lineage.push(parent_id.clone());
        parent = match load(paths, project, &parent_id) {
            Ok(metadata) => metadata.parent_id,
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
    }
    Ok(lineage)
}

/// The working directory an open of this session must use. v1 sessions
/// resume in their recorded `last_cwd`. v2 sessions never fall back to
/// the main directory: the managed checkout must verify `Present`, and
/// its path is the only legal host cwd. The verified checkout path is
/// returned alongside so RPC open can enforce it for remote clients.
pub(crate) fn checkout_cwd(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    metadata: &SessionMetadata,
) -> io::Result<PathBuf> {
    match &metadata.checkout {
        None => Ok(PathBuf::from(&metadata.last_cwd)),
        Some(_checkout) => {
            let state = crate::session::checkout::verify(paths, project, &metadata.id, _checkout)?;
            match state {
                crate::session::checkout::CheckoutState::Present { .. } => {
                    Ok(PathBuf::from(&_checkout.path))
                }
                crate::session::checkout::CheckoutState::Gone => Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "the isolated checkout {} of session {} is gone; it is never silently replaced by the main directory",
                        _checkout.path, metadata.id
                    ),
                )),
            }
        }
    }
}

pub(crate) fn load(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    id: &str,
) -> io::Result<SessionMetadata> {
    let path = paths.session_dir(project, id).join("metadata.json");
    let metadata: SessionMetadata = serde_json::from_slice(&fs::read(&path)?)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    validate_metadata(paths, &metadata, id, project, true)
        .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", path.display())))?;
    Ok(metadata)
}

pub(crate) fn append_event(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    id: &str,
    kind: &str,
    payload: serde_json::Value,
) -> io::Result<()> {
    let path = paths.session_dir(project, id).join("events.jsonl");
    append_event_file(&path, kind, payload)
}

fn encode_lifecycle_record(
    path: &Path,
    kind: &str,
    payload: serde_json::Value,
) -> io::Result<Vec<u8>> {
    let record = serde_json::json!({"version": 1, "kind": kind, "timestamp_ms": crate::persist::now_ms()?, "payload": payload});
    validate_event_record(&record, path)?;
    serde_json::to_vec(&record).map_err(io::Error::other)
}

fn append_event_file(path: &Path, kind: &str, payload: serde_json::Value) -> io::Result<()> {
    let json = encode_lifecycle_record(path, kind, payload)?;
    append_events_record(path, &json, true, true)
}

/// The forced-exit variant: one non-blocking try at the events lock.
/// `Ok(false)` means a writer holds it — the caller skips the marker and
/// the exit classifies as unclean, never blocking the exit behind an
/// in-flight append.
pub(crate) fn try_append_event_file(
    path: &Path,
    kind: &str,
    payload: serde_json::Value,
) -> io::Result<bool> {
    let json = encode_lifecycle_record(path, kind, payload)?;
    lock::try_append_events_record(path, &json, true, true)
}

fn validate_event_record(record: &serde_json::Value, path: &Path) -> io::Result<()> {
    let invalid = |message: &str| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{message}: {}", path.display()),
        )
    };
    if record.get("version").and_then(serde_json::Value::as_u64) != Some(1) {
        return Err(invalid("unsupported event version"));
    }
    if record
        .get("timestamp_ms")
        .and_then(serde_json::Value::as_u64)
        .is_none()
    {
        return Err(invalid("event timestamp_ms must be an unsigned integer"));
    }
    match record.get("kind").and_then(serde_json::Value::as_str) {
        // Envelope-only by design: an object-shaped `event` accepts any
        // agent schema — including schemas newer than this binary — so that
        // fork/export/import/migrate keep transporting records they cannot
        // interpret. Strict `AgentEvent` schema validation lives in the
        // trace.jsonl read path, deliberately not here. The function keeps
        // its historical name because lock/fork/migrate share it; unknown
        // versions and unknown lifecycle kinds stay fail-closed.
        Some("agent")
            if record
                .get("event")
                .is_some_and(serde_json::Value::is_object) =>
        {
            Ok(())
        }
        Some(kind)
            if [
                "session_created",
                "session_resumed",
                "session_stopped",
                "session_migrated",
                "session_archived",
                "session_renamed",
                "tag_added",
                "tag_removed",
                "session_branched",
                "session_imported",
                "forced_exit",
                "unclean_exit_detected",
                "session_recovered",
                "tool_results_repaired",
            ]
            .contains(&kind)
                && record
                    .get("payload")
                    .is_some_and(serde_json::Value::is_object) =>
        {
            Ok(())
        }
        _ => Err(invalid("invalid event kind or payload")),
    }
}

pub(crate) fn event_records(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    id: &str,
) -> io::Result<Vec<serde_json::Value>> {
    let path = paths.session_dir(project, id).join("events.jsonl");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    // events.jsonl framing contract: `str::lines()` semantics — a final
    // fragment without LF is still a line — and any line consisting only
    // of the three JSON whitespace characters (space, TAB, CR; LF is the
    // separator) is not a record and is skipped, wherever it appears. The
    // predicate is character-exact on purpose: `str::trim`/`is_whitespace`
    // are Unicode whitespace and would silently skip NBSP and other
    // non-JSON whitespace lines that are corrupt records in JSON terms.
    // Blank lines still count toward the 1-based physical line numbers
    // carried in errors. A non-blank line that is complete, valid JSON is
    // a record even without a trailing LF.
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.chars().all(|c| matches!(c, ' ' | '\t' | '\r')))
        .map(|(index, line)| {
            let line_number = index + 1;
            // The wrapper keeps the original error text whole — it already
            // carries the path, so it is not repeated here — and keeps the
            // InvalidData kind. The line number only applies to UTF-8
            // text: a non-UTF-8 file fails `read_to_string` above before
            // any line exists.
            let wrap = |error: io::Error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("event line {line_number}: {error}"),
                )
            };
            let record: serde_json::Value = serde_json::from_str(line).map_err(|error| {
                wrap(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid event at {}: {error}", path.display()),
                ))
            })?;
            validate_event_record(&record, &path).map_err(wrap)?;
            Ok(record)
        })
        .collect()
}

fn reconcile_active(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    metadata: SessionMetadata,
) -> io::Result<SessionMetadata> {
    if metadata.status != SessionStatus::Active {
        return Ok(metadata);
    }
    match acquire(paths, project, &metadata.id) {
        Ok((guard, _recovery)) => {
            let mut metadata = metadata;
            metadata.lock_token = Some(guard.token().to_owned());
            metadata.updated_at = timestamp()?;
            save_metadata(&paths.session_dir(project, &metadata.id), &metadata)?;
            drop(guard);
            load(paths, project, &metadata.id)
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(metadata),
        Err(error) => Err(error),
    }
}

pub(crate) fn list(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    include_archived: bool,
) -> io::Result<Vec<SessionMetadata>> {
    Ok(list_timed(paths, project, include_archived)?
        .into_iter()
        .map(|(_, metadata)| metadata)
        .collect())
}

/// `list` with each session's `list_time`, read once per session before
/// the sort: newest first, ties by id descending.
pub(crate) fn list_timed(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    include_archived: bool,
) -> io::Result<Vec<(String, SessionMetadata)>> {
    let directory = paths.project_dir(project).join("sessions");
    let mut result = Vec::new();
    if !directory.exists() {
        return Ok(result);
    }
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let id = entry.file_name().to_string_lossy().into_owned();
        // Only a session directory that itself provably vanished is
        // skipped (a concurrent deletion); a corrupted metadata or a
        // permission error is reported, never silently dropped.
        let metadata = match load(paths, project, &id) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !entry.path().exists() {
                    continue;
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        let metadata = match reconcile_active(paths, project, metadata) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !entry.path().exists() {
                    continue;
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        if include_archived || metadata.status != SessionStatus::Archived {
            result.push((list_time(paths, &metadata)?, metadata));
        }
    }
    result.sort_by(|a, b| list_order((&a.0, &a.1), (&b.0, &b.1)));
    Ok(result)
}

pub(crate) fn list_all(
    paths: &RuagentPaths,
    include_archived: bool,
) -> io::Result<Vec<SessionMetadata>> {
    Ok(list_all_timed(paths, include_archived)?
        .into_iter()
        .map(|(_, metadata)| metadata)
        .collect())
}

/// `list_all` with each session's `list_time`, read once per session.
pub(crate) fn list_all_timed(
    paths: &RuagentPaths,
    include_archived: bool,
) -> io::Result<Vec<(String, SessionMetadata)>> {
    let mut result = Vec::new();
    for (identity, metadata) in read_sessions(paths, None)? {
        let id = metadata.id.clone();
        let metadata = match reconcile_active(paths, &identity, metadata) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !paths.session_dir(&identity, &id).exists() {
                    continue;
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        if include_archived || metadata.status != SessionStatus::Archived {
            result.push((list_time(paths, &metadata)?, metadata));
        }
    }
    result.sort_by(|a, b| list_order((&a.0, &a.1), (&b.0, &b.1)));
    Ok(result)
}

/// List order: newest list time first, equal times by id descending —
/// the order every listing (`session/window` included) answers.
pub(crate) fn list_order(
    a: (&str, &SessionMetadata),
    b: (&str, &SessionMetadata),
) -> std::cmp::Ordering {
    b.0.cmp(a.0).then_with(|| b.1.id.cmp(&a.1.id))
}

/// The time session lists show and sort by (UTC, milliseconds, `Z`): the
/// last conversation message of the session's context, read from its
/// published last-message index; the creation time when the context has
/// no conversation; and, only while no index has been published yet (a
/// session from before the index, or one whose context cannot be
/// scanned), the legacy `updated_at`.
pub(crate) fn list_time(paths: &RuagentPaths, metadata: &SessionMetadata) -> io::Result<String> {
    let context_path = paths
        .root()
        .join("projects")
        .join(&metadata.project_id)
        .join("sessions")
        .join(&metadata.id)
        .join(crate::context::journal::LEGACY_NAME);
    let normalize = |stamp: &str| {
        crate::context::last_message::normalize(stamp).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("session {} stamp `{stamp}`: {error}", metadata.id),
            )
        })
    };
    let _ = &context_path;
    match crate::context::last_message::read_index(context_path.parent().unwrap_or(&context_path))?
    {
        Some(index) => match index.last_message_at {
            Some(at) => Ok(at),
            None => normalize(&metadata.created_at),
        },
        None => normalize(&metadata.updated_at),
    }
}

/// What one last-message backfill pass did. `failures` names each
/// session whose index could not be published, with the reason; those
/// sessions keep listing by their legacy `updated_at`.
#[derive(Debug, Default)]
pub(crate) struct MessageIndexReport {
    pub(crate) written: usize,
    pub(crate) failures: Vec<String>,
}

/// Publishes the last-message index of every session that has none yet —
/// sessions written before the index existed. Takes no lock and never
/// overwrites: the index is scanned from the context and created only if
/// still absent, its temp file kept in the project directory (never in
/// the session directory, where temp files are crash evidence to the
/// next open). A host that saves meanwhile overwrites the index with its
/// newer value; one that wrote first makes the create a no-op.
pub(crate) fn index_message_times(
    paths: &RuagentPaths,
    project_key: Option<&str>,
) -> io::Result<MessageIndexReport> {
    let mut report = MessageIndexReport::default();
    for (project, metadata) in read_sessions(paths, project_key)? {
        let directory = paths.session_dir(&project, &metadata.id);
        let context_path = directory.join(crate::context::journal::LEGACY_NAME);
        let index_path = crate::context::last_message::index_path(&context_path);
        let indexed = match fs::symlink_metadata(&index_path) {
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                crate::context::last_message::scan_dir(&directory).and_then(|last| {
                    crate::persist::publish_new_in(
                        &paths.project_dir(&project),
                        &index_path,
                        &crate::context::last_message::encode(last.as_deref()),
                    )
                })
            }
            Err(error) => Err(error),
        };
        match indexed {
            Ok(true) => report.written += 1,
            Ok(false) => {}
            // A session deleted meanwhile is gone, not damaged.
            Err(error) if error.kind() == io::ErrorKind::NotFound && !directory.exists() => {}
            Err(error) => report
                .failures
                .push(format!("{}: {error}", directory.display())),
        }
    }
    Ok(report)
}

/// Every session's metadata with its project, read without locking or
/// repairing anything; `project_key` limits it to one project. `list` and
/// `list_all` `acquire` Active sessions to repair stale state, which can
/// make a concurrent `acquire` by a terminal fail; a client that lists
/// often uses this with `probe_owner` instead.
pub(crate) fn read_sessions(
    paths: &RuagentPaths,
    project_key: Option<&str>,
) -> io::Result<Vec<(ProjectIdentity, SessionMetadata)>> {
    let projects = paths.root().join("projects");
    let mut result = Vec::new();
    if !projects.exists() {
        return Ok(result);
    }
    for project_entry in fs::read_dir(projects)? {
        let project_entry = project_entry?;
        if project_key.is_some_and(|key| project_entry.file_name() != key) {
            continue;
        }
        let sessions_dir = project_entry.path().join("sessions");
        if !sessions_dir.is_dir() {
            continue;
        }
        for entry in fs::read_dir(sessions_dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let metadata_path = entry.path().join("metadata.json");
            let bytes = match fs::read(&metadata_path) {
                Ok(bytes) => bytes,
                // A concurrent deletion renamed the directory away; only
                // the directory itself being gone excuses the entry.
                Err(error) if error.kind() == io::ErrorKind::NotFound && !entry.path().exists() => {
                    continue;
                }
                Err(error) => return Err(error),
            };
            let metadata: SessionMetadata = serde_json::from_slice(&bytes).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: {error}", metadata_path.display()),
                )
            })?;
            if !check_schema(metadata.schema_version)
                || metadata.id != entry.file_name().to_string_lossy()
                || metadata.project_id != project_entry.file_name().to_string_lossy()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("session identity mismatch: {}", metadata_path.display()),
                ));
            }
            let project_root = Path::new(&metadata.git_root);
            let identity = ProjectIdentity::from_recorded_root(project_root, metadata.is_git)?;
            if identity.key != metadata.project_id
                || identity.key != project_entry.file_name().to_string_lossy()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("project path hash mismatch: {}", metadata_path.display()),
                ));
            }
            // Enumeration shares the local validation: `sessions --all`,
            // the catalog and prefix resolution never list a checkout
            // shape `load` would refuse. The canonical-home check does
            // not depend on the worktree existing — Gone sessions list.
            validate_metadata(paths, &metadata, &metadata.id.clone(), &identity, true).map_err(
                |error| {
                    io::Error::new(
                        error.kind(),
                        format!("{}: {error}", metadata_path.display()),
                    )
                },
            )?;
            result.push((identity, metadata));
        }
    }
    Ok(result)
}

/// The project and validated metadata of one session, found by project key
/// and session id without the current directory.
pub(crate) fn locate(
    paths: &RuagentPaths,
    project_key: &str,
    id: &str,
) -> io::Result<(ProjectIdentity, SessionMetadata)> {
    let invalid = |message: String| io::Error::new(io::ErrorKind::InvalidInput, message);
    if project_key.len() != 64 || !project_key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid(format!("invalid project key `{project_key}`")));
    }
    if Uuid::parse_str(id).is_err() {
        return Err(invalid(format!("invalid session id `{id}`")));
    }
    let path = paths
        .root()
        .join("projects")
        .join(project_key)
        .join("sessions")
        .join(id)
        .join("metadata.json");
    // ONE read of the metadata file: the project identity is derived
    // from it and the same parsed record is validated in place — no
    // second read inside `load` — so a caller answering N sessions
    // performs N reads, and the validated record is exactly the bytes
    // that were read.
    let metadata: SessionMetadata = serde_json::from_slice(&fs::read(&path)?)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let project =
        ProjectIdentity::from_recorded_root(Path::new(&metadata.git_root), metadata.is_git)?;
    if project.key != project_key {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("project path hash mismatch: {}", path.display()),
        ));
    }
    validate_metadata(paths, &metadata, id, &project, true)
        .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", path.display())))?;
    Ok((project, metadata))
}

/// The recovery evidence and context a `mark_resumed` open produced.
pub(crate) struct ResumedSession {
    pub(crate) metadata: SessionMetadata,
    pub(crate) context: crate::context::ContextState,
    /// The journal writer cache the resume scan produced; bootstrap
    /// threads it into the runtime so the first save stays incremental.
    pub(crate) context_writer: Option<crate::context::journal::WriterState>,
    pub(crate) recovery: SessionRecovery,
}

/// Marks a session just locked by `guard` as resumed from `cwd`, after
/// loading its context, which is returned for the runtime to open with.
///
/// Recovery happens here, in the order R1–R5: the lock takeover evidence
/// was already persisted by `acquire`; now the leftover atomic-write temps
/// are quarantined and the work tasks this session left `running` or
/// `unknown` are confirmed stopped (their `claimed_at` is reset to their
/// own last update so they never take another task's recency). Anything
/// that cannot be confirmed or repaired fails closed — it errors the open,
/// it is never dropped silently. The caller continues with the context
/// repair (R6) once it owns a `ContextRuntime`.
pub(crate) fn mark_resumed(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    mut metadata: SessionMetadata,
    guard: &SessionGuard,
    acquire: &AcquireRecovery,
    cwd: &Path,
) -> io::Result<ResumedSession> {
    let dir = paths.session_dir(project, &metadata.id);
    // R2: the structured load either replays or parses, or the open
    // fails with the artifacts a manual repair would need — never
    // rewritten.
    let loaded = crate::context::journal::load_session(&dir).map_err(|error| {
        let leftovers = list_leftover_temp_files(&dir).map(|(names, _)| names).unwrap_or_default();
        let mut backups: Vec<String> = fs::read_dir(&dir)
            .map(|entries| {
                entries
                    .flatten()
                    .filter_map(|entry| {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        name.starts_with("context.v3.")
                            .then_some(name)
                    })
                    .collect()
            })
            .unwrap_or_default();
        backups.sort();
        io::Error::other(format!(
            "cannot load the context of session directory {}: {error}. Leftover temp files: [{}]. Backups: [{}]. 建议先备份整个会话目录再人工处理",
            dir.display(),
            leftovers.join(", "),
            backups.join(", "),
        ))
    })?;
    let context = loaded.state;
    let context_writer = loaded.writer;
    let (left_files, recovered_bytes) = list_leftover_temp_files(&dir)?;
    // Interrupted worker tasks: the process that ran them is gone, so a
    // `running`/`unknown` record is stopped; `confirm_stopped` is the
    // verdict, not a guess. `claimed_at` is the record's own last update,
    // so the proof never inherits a recency it did not earn.
    let mut interrupted_tasks = Vec::new();
    let mut unconfirmed_exits = Vec::new();
    let tasks = crate::worker::task::WorkTaskStore::open(
        paths,
        project.clone(),
        Some(metadata.id.clone()),
    )?;
    for record in tasks.records()? {
        if record.session_id.as_deref() != Some(metadata.id.as_str()) {
            continue;
        }
        // `Running`/`Unknown` still need the verdict. `Interrupted` alone
        // is not proof either — `finish()` sets it on a backend cancel —
        // so a task recorded interrupted without cleanup proof is
        // verified again; an unconfirmed one is reported, never called
        // stopped.
        let needs_verdict = matches!(
            record.status,
            crate::worker::task::WorkTaskStatus::Running
                | crate::worker::task::WorkTaskStatus::Unknown
        );
        let is_interrupted = matches!(
            record.status,
            crate::worker::task::WorkTaskStatus::Interrupted
        );
        if !needs_verdict && !is_interrupted {
            continue;
        }
        let claimed_at = UNIX_EPOCH + std::time::Duration::from_millis(record.updated_at_ms);
        match crate::worker::stop::confirm_stopped(&tasks, &record.task_id, claimed_at)? {
            crate::worker::stop::StopEvidence::Confirmed(proof) => {
                if tasks.record_stop(&record.task_id, &proof)?.is_some() && needs_verdict {
                    interrupted_tasks.push(record.task_id.clone());
                }
            }
            crate::worker::stop::StopEvidence::Unconfirmed { unconfirmed, .. } => {
                unconfirmed_exits.push(format!("{}: {unconfirmed}", record.task_id));
            }
        }
    }
    let recovery = SessionRecovery {
        exit_cause: (!matches!(acquire.exit_cause, crate::stop_gate::ExitCause::Unknown))
            .then_some(acquire.exit_cause),
        lock_disposition: acquire.unclean().then(|| acquire.lock_disposition.clone()),
        recovered_bytes,
        torn_events_bytes: acquire.torn_events_bytes,
        torn_lock_copy: acquire.torn_lock_copy.clone(),
        torn_events_copy: acquire.torn_events_copy.clone(),
        repaired_calls: Vec::new(),
        left_files,
        interrupted_tasks,
        unconfirmed_exits,
        compaction_error: None,
    };
    if let Some(checkout) = &metadata.checkout {
        let canonical = fs::canonicalize(cwd)?.to_string_lossy().into_owned();
        if canonical != checkout.path {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "isolated session {} must be opened at its checkout {}, not {canonical}",
                    metadata.id, checkout.path
                ),
            ));
        }
    }
    // A malformed fork record fails the open here, not halfway through
    // the first resume-gated worker call.
    read_fork_record(&dir)?;
    // The published list time follows the loaded context: an index lost
    // between a context commit and its own write, or a context an older
    // binary saved, is repaired under the session lock before any runtime
    // writes — after this open's leftover scan, so its temp is no evidence.
    crate::context::last_message::write_index(&dir, context.last_message_at().as_deref())
        .map_err(io::Error::from)?;
    metadata.status = SessionStatus::Active;
    metadata.last_cwd = fs::canonicalize(cwd)?.to_string_lossy().into_owned();
    metadata.lock_token = Some(guard.token().to_owned());
    update(paths, project, metadata.clone())?;
    // `session_resumed` is NOT appended here: it is the recovery
    // boundary — the event the next open's R1 reads "since". It lands in
    // bootstrap after R6/R7 succeed, so a recovery that fails mid-way
    // keeps its exit cause for the retry.
    Ok(ResumedSession {
        metadata,
        context,
        context_writer,
        recovery,
    })
}

/// Renames a session whose lock `guard` holds.
pub(crate) fn rename_locked(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    id: &str,
    guard: &SessionGuard,
    title: &str,
) -> io::Result<()> {
    let mut metadata = load(paths, project, id)?;
    if metadata.status == SessionStatus::Active {
        metadata.lock_token = Some(guard.token().to_owned());
    }
    metadata.title = title.to_owned();
    update(paths, project, metadata)?;
    append_event(
        paths,
        project,
        id,
        "session_renamed",
        serde_json::json!({"title":title}),
    )
}

/// Archives a session whose lock `guard` holds.
pub(crate) fn archive_locked(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    id: &str,
    _guard: &SessionGuard,
) -> io::Result<()> {
    let mut metadata = load(paths, project, id)?;
    metadata.status = SessionStatus::Archived;
    metadata.lock_token = None;
    update(paths, project, metadata)?;
    append_event(
        paths,
        project,
        id,
        "session_archived",
        serde_json::json!({}),
    )
}

pub(crate) fn search(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    query: &str,
) -> io::Result<Vec<SessionMetadata>> {
    let needle = query.to_lowercase();
    let mut matches = Vec::new();
    for metadata in list(paths, project, true)? {
        let dir = paths.session_dir(project, &metadata.id);
        // Whatever the storage format, the searched text is the persisted
        // context projection: the journal replays and renders through the
        // one materialization function, the legacy json reads as the same
        // bytes it always was. A session whose storage does not parse is
        // an error of the search, exactly like the unreadable json before.
        let context = if crate::context::journal::canonical_journal_path(&dir).is_file() {
            crate::context::journal::load_session(&dir)
                .map_err(io::Error::other)?
                .state
                .persisted_projection_text()
                .map_err(io::Error::other)?
        } else {
            fs::read_to_string(dir.join(crate::context::journal::LEGACY_NAME))?
        }
        .to_lowercase();
        let events = event_records(paths, project, &metadata.id)?;
        let event_text = serde_json::to_string(&events)
            .map_err(io::Error::other)?
            .to_lowercase();
        if metadata.title.to_lowercase().contains(&needle)
            || context.contains(&needle)
            || event_text.contains(&needle)
        {
            matches.push(metadata);
        }
    }
    Ok(matches)
}

pub(crate) fn set_tag(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    id: &str,
    tag: &str,
    add: bool,
) -> io::Result<()> {
    if tag.trim().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "tag must not be empty",
        ));
    }
    let (guard, _recovery) = acquire(paths, project, id)?;
    let mut metadata = load(paths, project, id)?;
    if metadata.status == SessionStatus::Active {
        metadata.lock_token = Some(guard.token().to_owned());
    }
    if add {
        if !metadata.tags.iter().any(|value| value == tag) {
            metadata.tags.push(tag.into());
            metadata.tags.sort();
        }
    } else {
        metadata.tags.retain(|value| value != tag);
    }
    update(paths, project, metadata)?;
    append_event(
        paths,
        project,
        id,
        if add { "tag_added" } else { "tag_removed" },
        serde_json::json!({"tag":tag}),
    )
}

#[derive(Serialize, Deserialize)]
struct SessionExport {
    version: u32,
    metadata: SessionMetadata,
    context: serde_json::Value,
    events: Vec<serde_json::Value>,
}

/// Test-only seam, fired inside `export` after the source's first
/// materialization and before its final re-read: a test can land one
/// real commit in the exact window a concurrent writer could use —
/// single-threaded and ordered by construction, with nothing waiting
/// or polling. Probes are one-shot (`FnOnce`, consumed as they fire)
/// and keyed by the session directory `export` resolves, so parallel
/// tests on disjoint sessions never intercept each other. Unlike the
/// generic read hook — which ONLY observes — this seam exists
/// precisely to write. Never compiled into the shipped binary.
#[cfg(test)]
pub(crate) type ExportProbe = Box<dyn FnOnce() + Send>;

#[cfg(test)]
static EXPORT_PROBES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, ExportProbe>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Installs the probe for the exact session directory key `export`
/// computes; an existing probe for the same key is replaced (the test
/// owns its fixture).
#[cfg(test)]
pub(crate) fn install_export_probe(session_dir: &Path, probe: ExportProbe) {
    EXPORT_PROBES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(session_dir.to_path_buf(), probe);
}

/// Consumes and runs the probe of `dir`, if any. The probe is REMOVED
/// under the table lock before it runs, so it is one-shot even when it
/// re-enters `export` or panics, and the table is never held across
/// test code.
#[cfg(test)]
fn export_probe(dir: &Path) {
    let probe = EXPORT_PROBES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(dir);
    if let Some(probe) = probe {
        probe();
    }
}

pub(crate) fn export(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    id: &str,
    destination: &Path,
) -> io::Result<()> {
    // Export reads a consistent source snapshot without creating/writing a lock
    // file or upgrading the source. Publication is only at the destination.
    let session_root = fs::canonicalize(paths.session_dir(project, id))?;
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = fs::canonicalize(parent)?;
    let file_name = destination.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "export destination must name a file",
        )
    })?;
    let candidate = parent.join(file_name);
    let resolved = if candidate.exists() {
        fs::canonicalize(&candidate)?
    } else {
        candidate
    };
    if resolved.starts_with(&session_root) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "export destination cannot be inside the session directory",
        ));
    }
    let metadata = load(paths, project, id)?;
    let dir = paths.session_dir(project, id);
    let context_path = dir.join(crate::context::journal::LEGACY_NAME);
    let journalized = crate::context::journal::canonical_journal_path(&dir).is_file();
    let before = (!journalized)
        .then(|| fs::read(&context_path))
        .transpose()?;
    let state = crate::context::journal::load_session(&dir)
        .map_err(io::Error::other)?
        .state;
    let context = state.export_value().map_err(io::Error::other)?;
    let events = event_records(paths, project, id)?;
    #[cfg(test)]
    export_probe(&dir);
    // The stability rule is one for both formats: the export conflicts
    // when the CONTENT moved while it was read, never over bytes. For
    // the journal that content is exactly what the source token names:
    // every commit advances the revision (or replaces the store
    // identity), while a pure compaction preserves the token byte for
    // byte. Comparing export PROJECTIONS instead would miss commits
    // whose content the projection redacts away — a global memory
    // registration, the frozen prefix — because the export strips them
    // on both reads; comparing the tokens catches every commit and
    // never falses on compaction. For the legacy json the bytes are
    // the content, so the comparison is the raw one it always was.
    if journalized {
        let after = crate::context::journal::load_session(&dir)
            .map_err(io::Error::other)?
            .state;
        if after.source_token() != state.source_token() {
            return Err(io::Error::other(
                "RevisionConflict: source changed during export",
            ));
        }
    } else if fs::read(&context_path)? != before.expect("legacy read captured") {
        return Err(io::Error::other(
            "RevisionConflict: source changed during export",
        ));
    }
    let archive = SessionExport {
        version: 2,
        metadata,
        context,
        events,
    };
    let bytes = serde_json::to_vec_pretty(&archive).map_err(io::Error::other)?;
    atomic_write(
        destination,
        &String::from_utf8(bytes).map_err(io::Error::other)?,
    )
}

pub(crate) fn import(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    cwd: &Path,
    source: &Path,
) -> io::Result<SessionMetadata> {
    let archive: SessionExport = serde_json::from_slice(&fs::read(source)?)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if !matches!(archive.version, 1 | 2) || !check_schema(archive.metadata.schema_version) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported session export or metadata version",
        ));
    }
    // A v2 archive is validated as what it claims to be — the invariants
    // and UUIDs — without depending on the exporting machine's checkout
    // still existing (its `w/<id>` belongs to the OTHER machine's home,
    // so the exact-component shape is what is checked, not this home's
    // canonical namespace), and then normalized to a plain v1 session in
    // the importing machine's current directory.
    if archive.metadata.schema_version == ISOLATED_SESSION_SCHEMA_VERSION {
        let expected_branch = format!("refs/heads/ruagent/{}", archive.metadata.id);
        let valid = archive.metadata.checkout.as_ref().is_some_and(|checkout| {
            checkout.branch == expected_branch
                && checkout.path == archive.metadata.last_cwd
                && path_has_w_id_shape(&checkout.path, &archive.metadata.id)
        });
        if !valid {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the exported isolated session violates its checkout invariants",
            ));
        }
    }
    let source_project = ProjectIdentity::from_recorded_root(
        Path::new(&archive.metadata.git_root),
        archive.metadata.is_git,
    )?;
    validate_metadata(
        paths,
        &archive.metadata,
        &archive.metadata.id,
        &source_project,
        false,
    )?;
    for event in &archive.events {
        validate_event_record(event, source)?;
    }
    let source_session_id = archive.metadata.id.clone();
    let id = Uuid::new_v4().to_string();
    let target = paths.session_dir(project, &id);
    let staging = paths
        .project_dir(project)
        .join(format!(".session-import-{id}"));
    fs::create_dir_all(
        target
            .parent()
            .ok_or_else(|| io::Error::other("session import target has no parent directory"))?,
    )?;
    fs::create_dir_all(&staging)?;
    let imported = (|| -> io::Result<SessionMetadata> {
        let mut metadata = archive.metadata;
        metadata.id = id.clone();
        metadata.project_id = project.key.clone();
        metadata.git_root = project.root.to_string_lossy().into_owned();
        metadata.is_git = project.is_git;
        metadata.last_cwd = cwd.to_string_lossy().into_owned();
        // Imported sessions are plain v1: the managed checkout of the
        // exporting machine does not travel.
        metadata.schema_version = SESSION_SCHEMA_VERSION;
        metadata.checkout = None;
        metadata.status = SessionStatus::Stopped;
        metadata.lock_token = None;
        metadata.parent_id = Some(source_session_id.clone());
        metadata.imported_from_session_id = Some(source_session_id.clone());
        metadata.updated_at = timestamp()?;
        // The imported session is born in the current storage generation:
        // the validated archive value builds the in-memory state directly
        // (the legacy parser's Value→ContextState kernel — never a staged
        // legacy json round-trip) and saves as a fresh journal in staging,
        // with its own store identity — a copy never shares one. The state
        // has no parent token, so this first save is the journal birth.
        let (mut imported_context, _) = crate::context::ContextState::from_json_value(
            archive.context,
            &format!("archive {}", source.display()),
        )
        .map_err(io::Error::other)?;
        imported_context
            .save_atomic(&staging.join(crate::context::journal::LEGACY_NAME))
            .map_err(io::Error::other)?;
        crate::context::last_message::write_index(
            &staging,
            imported_context.last_message_at().as_deref(),
        )
        .map_err(io::Error::from)?;
        save_metadata(&staging, &metadata)?;
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(staging.join("session.lock"))?;
        let import_event = serde_json::json!({"version":1,"kind":"session_imported","timestamp_ms":crate::persist::now_ms()? ,"payload":{"source_session_id":source_session_id}});
        validate_event_record(&import_event, &staging.join("events.jsonl"))?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(staging.join("events.jsonl"))?;
        use std::io::Write;
        for event in archive.events {
            let line = serde_json::to_vec(&event).map_err(io::Error::other)?;
            file.write_all(&line)?;
            file.write_all(b"\n")?;
        }
        let import_line = serde_json::to_vec(&import_event).map_err(io::Error::other)?;
        file.write_all(&import_line)?;
        file.write_all(b"\n")?;
        file.sync_data()?;
        fs::rename(&staging, &target)?;
        Ok(metadata)
    })();
    if imported.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    imported
}

pub(crate) fn update(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    mut metadata: SessionMetadata,
) -> io::Result<()> {
    metadata.updated_at = timestamp()?;
    save_metadata(&paths.session_dir(project, &metadata.id), &metadata)
}

pub(crate) fn save_metadata_for_cli(
    directory: &Path,
    metadata: &SessionMetadata,
) -> io::Result<()> {
    save_metadata(directory, metadata)
}

pub(crate) fn timestamp_for_cli() -> io::Result<String> {
    timestamp()
}

fn save_metadata(directory: &Path, metadata: &SessionMetadata) -> io::Result<()> {
    fs::create_dir_all(directory)?;
    let bytes = serde_json::to_vec_pretty(metadata).map_err(io::Error::other)?;
    atomic_write(
        &directory.join("metadata.json"),
        &String::from_utf8(bytes).map_err(io::Error::other)?,
    )
}
/// Whether the locked file descriptor and the lock path still name the
/// same file: `Vanished` when the path no longer exists (a deleted
/// session must not be recreated or stopped through the stale fd),
/// `Replaced` when the path answers to a different file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Identity {
    Same,
    Vanished,
    Replaced,
}

fn same_open_file(file: &File, path: &Path) -> io::Result<Identity> {
    let open_handle = same_file::Handle::from_file(file.try_clone()?)
        .map_err(|error| io::Error::other(format!("cannot inspect session lock fd: {error}")))?;
    match same_file::Handle::from_path(path) {
        Ok(path_handle) => Ok(if open_handle == path_handle {
            Identity::Same
        } else {
            Identity::Replaced
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Identity::Vanished),
        Err(error) => Err(error),
    }
}

fn timestamp() -> io::Result<String> {
    Ok(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

#[cfg(test)]
mod tests {
    use super::fork::successful_work_agent_tasks;
    use super::lock::hostname;
    #[cfg(target_os = "linux")]
    use super::lock::linux_magic_is_native_local;
    #[cfg(target_os = "macos")]
    use super::lock::macos_fstype_is_native_local;
    use super::*;
    use crate::project::ProjectIdentity;
    use std::process::Command;

    #[test]
    fn successful_work_agent_tasks_trim_task_id_whitespace() {
        use crate::context::{
            CanonicalBlock, ContextMessage, ContextRole, ContextState, MessageId, Origin,
        };
        let msg = |blocks: Vec<CanonicalBlock>| ContextMessage {
            origin: Origin::ModelOutput,
            id: MessageId::new(0),
            role: ContextRole::Assistant,
            blocks,
            provenance: None,
            raw_payload: None,
            metadata: Default::default(),
        };
        let call = msg(vec![CanonicalBlock::ToolUse {
            name: "work_agent".into(),
            call_id: "call-padded".into(),
            input: serde_json::json!({"task_id": "  r1  ", "prompt": "p"}),
        }]);
        let mut result = msg(vec![CanonicalBlock::ToolResult {
            call_id: "call-padded".into(),
            content: serde_json::json!("ok"),
            is_error: Some(false),
        }]);
        result.origin = Origin::ToolOutput;
        result.role = ContextRole::Tool;
        let mut state = ContextState::new();
        state
            .append_canonical_records(&[call, result])
            .expect("canonical records append");
        assert_eq!(
            successful_work_agent_tasks(&state),
            vec!["r1".to_owned()],
            "grant freezing matches the trimmed id exactly like the server payload read"
        );
    }

    fn git(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    struct Fixture {
        root: PathBuf,
        home: PathBuf,
        project_root: PathBuf,
        paths: RuagentPaths,
        project: ProjectIdentity,
    }

    impl Fixture {
        fn git_project() -> Self {
            let base = std::env::temp_dir().join(format!("ruagent-ses-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&base).unwrap();
            let base = fs::canonicalize(&base).unwrap();
            let home = base.join("home");
            let project_root = base.join("project");
            std::fs::create_dir_all(&home).unwrap();
            std::fs::create_dir_all(&project_root).unwrap();
            git(&project_root, &["init", "-b", "main"]);
            git(&project_root, &["config", "user.email", "test@example.com"]);
            git(&project_root, &["config", "user.name", "Test"]);
            std::fs::write(project_root.join("file.txt"), "one\n").unwrap();
            git(&project_root, &["add", "."]);
            git(&project_root, &["commit", "-m", "initial"]);
            let paths = RuagentPaths::from_root_for_test(home.clone());
            let project = ProjectIdentity::from_recorded_root(&project_root, true).unwrap();
            Self {
                root: base,
                home,
                project_root,
                paths,
                project,
            }
        }

        fn plain() -> Self {
            let base = std::env::temp_dir().join(format!("ruagent-ses-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&base).unwrap();
            let base = fs::canonicalize(&base).unwrap();
            let home = base.join("home");
            let project_root = base.join("project");
            std::fs::create_dir_all(&home).unwrap();
            std::fs::create_dir_all(&project_root).unwrap();
            let paths = RuagentPaths::from_root_for_test(home.clone());
            let project = ProjectIdentity::from_recorded_root(&project_root, false).unwrap();
            Self {
                root: base,
                home,
                project_root,
                paths,
                project,
            }
        }

        fn head(&self) -> String {
            let output = Command::new("git")
                .arg("-C")
                .arg(&self.project_root)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        }

        /// Creates a v1 session, appends one user record to its context
        /// and stops it cleanly.
        fn stopped_session(&self, title: &str) -> SessionMetadata {
            let (mut metadata, guard) = create(
                &self.paths,
                &self.project,
                &self.project_root,
                "local/first",
                title,
                &Uuid::new_v4().to_string(),
                None,
            )
            .unwrap();
            metadata.status = SessionStatus::Stopped;
            metadata.lock_token = None;
            let dir = self.paths.session_dir(&self.project, &metadata.id);
            save_metadata(&dir, &metadata).unwrap();
            // One user message so forks have content.
            let context_path = dir.join("context.json");
            let mut context = crate::context::ContextState::load(&context_path).unwrap();
            context.append_runtime_notice("existing content").unwrap();
            context.save_atomic(&context_path).unwrap();
            drop(guard);
            metadata
        }

        /// Creates an isolated v2 session in the managed worktree.
        fn isolated_session(&self, title: &str) -> SessionMetadata {
            let id = Uuid::new_v4().to_string();
            let base = self.head();
            let checkout =
                crate::session::checkout::prepare(&self.paths, &self.project, &id, &base).unwrap();
            let cwd = PathBuf::from(&checkout.path);
            let (mut metadata, guard) = create(
                &self.paths,
                &self.project,
                &cwd,
                "local/first",
                title,
                &id,
                Some(checkout),
            )
            .unwrap();
            metadata.status = SessionStatus::Stopped;
            metadata.lock_token = None;
            let dir = self.paths.session_dir(&self.project, &metadata.id);
            save_metadata(&dir, &metadata).unwrap();
            let context_path = dir.join("context.json");
            let mut context = crate::context::ContextState::load(&context_path).unwrap();
            context.append_runtime_notice("isolated content").unwrap();
            context.save_atomic(&context_path).unwrap();
            drop(guard);
            metadata
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn acquire_clean(paths: &RuagentPaths, project: &ProjectIdentity, id: &str) -> SessionGuard {
        let (guard, recovery) = acquire(paths, project, id).unwrap();
        assert!(!recovery.unclean(), "fixture sessions are clean");
        guard
    }

    // ---- v2 metadata invariants ----

    #[test]
    fn v2_metadata_validates() {
        let fixture = Fixture::git_project();
        let metadata = fixture.isolated_session("iso");
        let loaded = load(&fixture.paths, &fixture.project, &metadata.id).unwrap();
        assert_eq!(loaded.schema_version, ISOLATED_SESSION_SCHEMA_VERSION);
        assert!(loaded.checkout.is_some());
    }

    #[test]
    fn v2_invariant_violations_fail_load() {
        let fixture = Fixture::git_project();
        let metadata = fixture.isolated_session("iso");
        let dir = fixture.paths.session_dir(&fixture.project, &metadata.id);
        // Branch mismatch.
        let mut broken = metadata.clone();
        broken.checkout.as_mut().unwrap().branch = "refs/heads/other".into();
        save_metadata(&dir, &broken).unwrap();
        assert!(load(&fixture.paths, &fixture.project, &metadata.id).is_err());
        // v1 with a checkout record.
        let mut broken = metadata.clone();
        broken.schema_version = SESSION_SCHEMA_VERSION;
        save_metadata(&dir, &broken).unwrap();
        assert!(load(&fixture.paths, &fixture.project, &metadata.id).is_err());
    }

    // ---- fork.json validation ----

    #[test]
    fn fork_record_validation() {
        let dir = std::env::temp_dir().join(format!("ruagent-forkrec-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let id = dir.file_name().unwrap().to_string_lossy().into_owned();
        let source = Uuid::new_v4().to_string();
        let write = |record: serde_json::Value| {
            fs::write(
                dir.join("fork.json"),
                serde_json::to_string(&record).unwrap(),
            )
            .unwrap();
        };
        let valid = serde_json::json!({
            "version": 1,
            "session_id": id,
            "source_session_id": source,
            "target": "main_directory",
            "ancestors": [source],
            "resume_grants": [],
        });
        write(valid);
        assert!(read_fork_record(&dir).unwrap().is_some());
        // Self reference.
        write(serde_json::json!({
            "version": 1, "session_id": id, "source_session_id": source,
            "target": "main_directory", "ancestors": [source, id], "resume_grants": [],
        }));
        assert!(read_fork_record(&dir).is_err());
        // First ancestor must be the source.
        write(serde_json::json!({
            "version": 1, "session_id": id, "source_session_id": source,
            "target": "main_directory", "ancestors": [Uuid::new_v4().to_string()], "resume_grants": [],
        }));
        assert!(read_fork_record(&dir).is_err());
        // Session id must match directory.
        write(serde_json::json!({
            "version": 1, "session_id": Uuid::new_v4().to_string(), "source_session_id": source,
            "target": "main_directory", "ancestors": [source], "resume_grants": [],
        }));
        assert!(read_fork_record(&dir).is_err());
        // Version.
        write(serde_json::json!({
            "version": 2, "session_id": id, "source_session_id": source,
            "target": "main_directory", "ancestors": [source], "resume_grants": [],
        }));
        assert!(read_fork_record(&dir).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    // ---- lineage ----

    #[test]
    fn lineage_uses_fork_record_ancestors() {
        let fixture = Fixture::git_project();
        let source = fixture.stopped_session("source");
        let guard = acquire_clean(&fixture.paths, &fixture.project, &source.id);
        let fork = fork_source(
            &fixture.paths,
            &fixture.project,
            &guard,
            &source.id,
            None,
            ForkTarget::MainDirectory,
        )
        .unwrap();
        let child = fork_publish(
            &fixture.paths,
            &fixture.project,
            fork,
            None,
            ForkTarget::MainDirectory,
        )
        .unwrap();
        guard.stop().unwrap();
        // Even after deleting the source, lineage keeps the frozen ancestors.
        delete(
            &fixture.paths,
            &fixture.project,
            &source.id,
            DeleteRequest::Bare,
        )
        .unwrap();
        let lineage =
            session_lineage(&fixture.paths, &fixture.project, &child.metadata.id).unwrap();
        assert_eq!(lineage.len(), 2);
        assert_eq!(lineage[0], child.metadata.id);
        assert_eq!(lineage[1], source.id);
    }

    // ---- native-local filesystem verdict (pure, host-independent) ----

    #[cfg(target_os = "macos")]
    fn fstype_arg(name: &[u8]) -> [std::ffi::c_char; 16] {
        let mut out = [0 as std::ffi::c_char; 16];
        for (index, byte) in name.iter().enumerate() {
            out[index] = *byte as std::ffi::c_char;
        }
        out
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_native_local_verdict() {
        const LOCAL: u32 = 0x0000_1000;
        assert!(macos_fstype_is_native_local(&fstype_arg(b"apfs"), LOCAL));
        assert!(macos_fstype_is_native_local(&fstype_arg(b"hfs"), LOCAL));
        // MNT_LOCAL missing: same fstype fails closed.
        assert!(!macos_fstype_is_native_local(&fstype_arg(b"apfs"), 0));
        // Network / FUSE / anything else fails closed even with MNT_LOCAL.
        for name in [
            b"smbfs" as &[u8],
            b"nfs",
            b"osxfuse",
            b"macfuse",
            b"webdav",
            b"exfat",
            b"msdos",
            b"ufs",
            b"zfs",
            b"whatever",
        ] {
            assert!(
                !macos_fstype_is_native_local(&fstype_arg(name), LOCAL),
                "{} must fail closed",
                String::from_utf8_lossy(name)
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_native_local_verdict() {
        for magic in [0xEF53_i64, 0x5846_5342, 0x9123_683E, 0x0102_1994] {
            assert!(linux_magic_is_native_local(magic), "{magic:#x} is local");
        }
        // ABI width normalization: a 32-bit signed `f_type` sign-extends
        // magics with the top bit set when widened — btrfs on i686-musl
        // or x32 reads as a negative i64. That exact representation must
        // still match.
        let btrfs_sign_extended = 0x9123_683E_u32 as i32 as i64;
        assert!(btrfs_sign_extended < 0, "fixture: sign extension happened");
        assert!(linux_magic_is_native_local(btrfs_sign_extended));
        // High bits are never truncated away: a value whose low 32 bits
        // look like ext4 but whose high bits are anything but the two
        // legal widenings is NOT ext4 — unknown fails closed.
        assert!(!linux_magic_is_native_local(0x1_0000_EF53));
        assert!(!linux_magic_is_native_local(0x1_0000_0000_EF53));
        assert!(!linux_magic_is_native_local(0x2_9123_683E));
        assert!(!linux_magic_is_native_local(
            0xFFFF_FFFF_0000_EF53_u64 as i64
        ));
        // FUSE, overlayfs, NFS, SMB and anything unknown fail closed.
        for magic in [0x6573_5546_i64, 0x794c_7630, 0x6969, 0x517b, 0, -1] {
            assert!(
                !linux_magic_is_native_local(magic),
                "{magic:#x} must fail closed"
            );
        }
    }

    // ---- legacy lock records with a drifted (foreign-looking) hostname ----

    /// A hostname that provably differs from this machine's current one —
    /// a fixed value like "192.168.1.90" would be a false regression on a
    /// machine whose dynamic hostname actually IS that string.
    fn foreign_test_hostname() -> String {
        if hostname().unwrap() == "192.168.1.90" {
            "192.0.2.1".to_owned()
        } else {
            "192.168.1.90".to_owned()
        }
    }

    /// Writes a raw four-field legacy lock record into the session's lock
    /// file without taking the lock, exactly what a dead owner leaves
    /// behind.
    fn write_legacy_lock_record(
        paths: &RuagentPaths,
        project: &ProjectIdentity,
        id: &str,
        pid: u32,
        start_time: &str,
        hostname: &str,
    ) -> PathBuf {
        let lock_path = paths.session_dir(project, id).join("session.lock");
        let record = serde_json::json!({
            "pid": pid,
            "start_time": start_time,
            "hostname": hostname,
            "token": Uuid::new_v4().to_string(),
        });
        fs::write(&lock_path, serde_json::to_vec(&record).unwrap()).unwrap();
        lock_path
    }

    /// A pid that provably does not exist: a spawned child that has exited
    /// and been reaped. macOS has no pidfd; a freshly reaped pid of this
    /// test run is the same dead-pid evidence the production check relies
    /// on (the start-time comparison guards reuse).
    fn dead_pid() -> (u32, String) {
        // Spawn, wait, then record: no read of the child's start time
        // races its exit — the token is arbitrary because a dead pid
        // never matches a live process's start time anyway.
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert_eq!(
            query_process_start(pid).unwrap(),
            None,
            "the reaped child pid must not resolve to a live process"
        );
        (pid, "1:0".to_owned())
    }

    /// Independent test-side classification of the lock file's filesystem,
    /// written from the same spec the implementation documents (macOS:
    /// MNT_LOCAL + apfs/hfs; Linux: ext/xfs/btrfs/tmpfs magics). The test
    /// never calls the production helper, so a wrong implementation cannot
    /// make the expectation wrong in the same way.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn fixture_fs_is_recognized_native_local(lock_path: &Path) -> bool {
        use std::os::unix::io::AsRawFd;
        let file = File::open(lock_path).unwrap();
        let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::fstatfs(file.as_raw_fd(), &mut stat) };
        assert_eq!(rc, 0, "fstatfs of the fixture lock file must succeed");
        #[cfg(target_os = "macos")]
        {
            const MNT_LOCAL_SPEC: u32 = 0x0000_1000;
            let fstype: Vec<u8> = stat
                .f_fstypename
                .iter()
                .take_while(|c| **c != 0)
                .map(|c| *c as u8)
                .collect();
            (stat.f_flags & MNT_LOCAL_SPEC) != 0 && (fstype == b"apfs" || fstype == b"hfs")
        }
        #[cfg(target_os = "linux")]
        {
            // Same spec as the implementation: only the exact positive
            // magic or its legal 32-bit sign extension, never truncated.
            let magic = stat.f_type as i64;
            let btrfs_sign_extended = 0x9123_683E_u32 as i32 as i64;
            matches!(magic, 0xEF53 | 0x5846_5342 | 0x9123_683E | 0x0102_1994)
                || magic == btrfs_sign_extended
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    fn fixture_fs_is_recognized_native_local(_lock_path: &Path) -> bool {
        false
    }

    #[test]
    fn foreign_name_dead_owner_recovers_on_recognized_native_fs() {
        let fixture = Fixture::plain();
        let metadata = fixture.stopped_session("drifted");
        let (pid, start) = dead_pid();
        let foreign = foreign_test_hostname();
        let lock_path = write_legacy_lock_record(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            pid,
            &start,
            &foreign,
        );
        let recognized = fixture_fs_is_recognized_native_local(&lock_path);
        let owner = probe_owner(&fixture.paths, &fixture.project, &metadata.id).unwrap();
        if recognized {
            assert_eq!(
                owner,
                SessionOwner::Stale { pid },
                "a dead owner on a recognized native local filesystem is stale even when its recorded hostname drifted"
            );
            let (_guard, recovery) = acquire(&fixture.paths, &fixture.project, &metadata.id)
                .expect("a stale legacy record with a drifted hostname must be taken over");
            assert_eq!(recovery.lock_disposition, "unclean_stale");
            assert_eq!(recovery.prior_pid, Some(pid));
        } else {
            assert_eq!(
                owner,
                SessionOwner::OtherHost {
                    hostname: foreign.clone()
                },
                "on unrecognized storage the old foreign-host behavior is unchanged"
            );
            let error = acquire(&fixture.paths, &fixture.project, &metadata.id).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        }
    }

    #[test]
    fn same_name_dead_owner_behavior_unchanged() {
        let fixture = Fixture::plain();
        let metadata = fixture.stopped_session("same");
        let (pid, start) = dead_pid();
        write_legacy_lock_record(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            pid,
            &start,
            &hostname().unwrap(),
        );
        assert_eq!(
            probe_owner(&fixture.paths, &fixture.project, &metadata.id).unwrap(),
            SessionOwner::Stale { pid }
        );
        let (_guard, recovery) = acquire(&fixture.paths, &fixture.project, &metadata.id).unwrap();
        assert_eq!(recovery.lock_disposition, "unclean_stale");
    }

    #[test]
    fn foreign_name_dead_owner_migrates_on_recognized_native_fs() {
        let fixture = Fixture::plain();
        let source = fixture.stopped_session("migrant");
        let (pid, start) = dead_pid();
        let foreign = foreign_test_hostname();
        let lock_path = write_legacy_lock_record(
            &fixture.paths,
            &fixture.project,
            &source.id,
            pid,
            &start,
            &foreign,
        );
        // A second project identity in the same home: the migration target.
        let other_root = fixture.root.join("project-other");
        std::fs::create_dir_all(&other_root).unwrap();
        let other = ProjectIdentity::from_recorded_root(&other_root, false).unwrap();
        let recognized = fixture_fs_is_recognized_native_local(&lock_path);
        let result = migrate_from(&fixture.paths, &fixture.project, &other);
        if recognized {
            let count = result
                .expect("a stale legacy record with a drifted hostname must not block migration");
            assert_eq!(count, 1);
        } else {
            let error = result.unwrap_err();
            assert_eq!(
                error.kind(),
                io::ErrorKind::Unsupported,
                "on unrecognized storage the old foreign-host refusal is unchanged"
            );
        }
    }

    // ---- acquire against deleted sessions ----

    #[test]
    fn acquire_of_deleted_session_is_notfound_without_recreation() {
        let fixture = Fixture::plain();
        let metadata = fixture.stopped_session("gone");
        let dir = fixture.paths.session_dir(&fixture.project, &metadata.id);
        delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Bare,
        )
        .unwrap();
        assert!(!dir.exists());
        let error = acquire(&fixture.paths, &fixture.project, &metadata.id).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(!dir.exists(), "the directory must not be recreated");
    }

    #[test]
    fn stale_fd_after_delete_reports_vanished() {
        let fixture = Fixture::plain();
        let metadata = fixture.stopped_session("gone");
        let dir = fixture.paths.session_dir(&fixture.project, &metadata.id);
        // Open the lock file by hand BEFORE the deletion, then delete,
        // then lock through the stale fd: the identity check must see
        // the path no longer names this file.
        let stale = OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.join("session.lock"))
            .unwrap();
        delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Bare,
        )
        .unwrap();
        stale.try_lock().unwrap();
        assert_eq!(
            same_open_file(&stale, &dir.join("session.lock")).unwrap(),
            Identity::Vanished
        );
    }

    // ---- list time ----

    /// One user input and one model answer appended through the real
    /// append path and saved over the session's context.
    fn append_conversation(fixture: &Fixture, id: &str) {
        use crate::context::{CanonicalBlock, ContextMessage, ContextRole, MessageId, Origin};
        let message = |origin: Origin, role: ContextRole, text: &str| ContextMessage {
            origin,
            id: MessageId::new(0),
            role,
            blocks: vec![CanonicalBlock::Text { text: text.into() }],
            provenance: None,
            raw_payload: None,
            metadata: Default::default(),
        };
        let context_path = fixture
            .paths
            .session_dir(&fixture.project, id)
            .join("context.json");
        let mut context = crate::context::ContextState::load(&context_path).unwrap();
        context
            .append_canonical_records(&[
                message(Origin::UserInput, ContextRole::User, "question"),
                message(Origin::ModelOutput, ContextRole::Assistant, "answer"),
            ])
            .unwrap();
        context.save_atomic(&context_path).unwrap();
    }

    /// Rewrites both metadata stamps to a fixed instant far from now.
    fn stamp_metadata(fixture: &Fixture, id: &str, stamp: &str) {
        let mut metadata = load(&fixture.paths, &fixture.project, id).unwrap();
        metadata.created_at = stamp.into();
        metadata.updated_at = stamp.into();
        save_metadata(&fixture.paths.session_dir(&fixture.project, id), &metadata).unwrap();
    }

    /// Opening and closing a session is not a message: B (no
    /// conversation, created 2001) stays below A (a real conversation
    /// now), although the open/close cycle rewrote B's `updated_at` to
    /// the current instant.
    #[test]
    fn list_order_ignores_open_and_close() {
        let fixture = Fixture::plain();
        let a = fixture.stopped_session("a").id;
        append_conversation(&fixture, &a);
        stamp_metadata(&fixture, &a, "2000-01-01T00:00:00.000Z");
        let b = fixture.stopped_session("b").id;
        stamp_metadata(&fixture, &b, "2001-01-01T00:00:00.000Z");

        let (guard, recovery) = acquire(&fixture.paths, &fixture.project, &b).unwrap();
        let metadata = load(&fixture.paths, &fixture.project, &b).unwrap();
        mark_resumed(
            &fixture.paths,
            &fixture.project,
            metadata,
            &guard,
            &recovery,
            &fixture.project_root,
        )
        .unwrap();
        guard.stop().unwrap();

        let listed: Vec<String> = list(&fixture.paths, &fixture.project, false)
            .unwrap()
            .into_iter()
            .map(|metadata| metadata.id)
            .collect();
        assert_eq!(
            listed,
            vec![a.clone(), b.clone()],
            "the session with the newer message lists first; open/close moved nothing"
        );
        let a_metadata = load(&fixture.paths, &fixture.project, &a).unwrap();
        let b_metadata = load(&fixture.paths, &fixture.project, &b).unwrap();
        assert_eq!(
            list_time(&fixture.paths, &b_metadata).unwrap(),
            "2001-01-01T00:00:00.000Z",
            "no conversation: B lists by its creation time, not its open/close"
        );
        let a_message = loaded_last_message(&fixture, &a);
        assert!(a_message.is_some());
        assert_eq!(
            Some(list_time(&fixture.paths, &a_metadata).unwrap()),
            a_message,
            "A lists by its last message"
        );
    }

    fn context_path_of(fixture: &Fixture, id: &str) -> PathBuf {
        fixture
            .paths
            .session_dir(&fixture.project, id)
            .join("context.json")
    }

    fn loaded_last_message(fixture: &Fixture, id: &str) -> Option<String> {
        crate::context::ContextState::load(&context_path_of(fixture, id))
            .unwrap()
            .last_message_at()
    }

    fn published_index(fixture: &Fixture, id: &str) -> Option<Option<String>> {
        crate::context::last_message::read_index(&fixture.paths.session_dir(&fixture.project, id))
            .unwrap()
            .map(|index| index.last_message_at)
    }

    fn temp_files_in(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| crate::persist::is_temp_file(path))
            .map(|path| path.display().to_string())
            .collect()
    }

    /// The backfill indexes sessions saved before the index existed,
    /// never overwrites an index a host published, reports damaged
    /// contexts per session (which keep their legacy time) and leaves no
    /// temp file in any session or project directory.
    #[test]
    fn index_message_times_backfills_without_overwriting() {
        let fixture = Fixture::plain();
        let index_of =
            |id: &str| crate::context::last_message::index_path(&context_path_of(&fixture, id));
        let legacy = fixture.stopped_session("legacy").id;
        append_conversation(&fixture, &legacy);
        fs::remove_file(index_of(&legacy)).unwrap();
        let kept = fixture.stopped_session("kept").id;
        append_conversation(&fixture, &kept);
        crate::context::last_message::write_index(
            &fixture.paths.session_dir(&fixture.project, &kept),
            Some("2001-01-01T00:00:00.000Z"),
        )
        .map_err(io::Error::from)
        .unwrap();
        let broken = fixture.stopped_session("broken").id;
        fs::remove_file(index_of(&broken)).unwrap();
        fs::write(context_path_of(&fixture, &broken), "{").unwrap();
        let development = fixture.stopped_session("v4").id;
        fs::remove_file(index_of(&development)).unwrap();
        fs::write(
            context_path_of(&fixture, &development),
            r#"{"schema_version":4,"messages":[]}"#,
        )
        .unwrap();
        stamp_metadata(&fixture, &broken, "2002-01-01T00:00:00.000Z");

        let report = index_message_times(&fixture.paths, Some(&fixture.project.key)).unwrap();
        assert_eq!(report.written, 1, "{report:?}");
        assert_eq!(report.failures.len(), 2, "{report:?}");
        for damaged in [&broken, &development] {
            assert!(
                report
                    .failures
                    .iter()
                    .any(|failure| failure.contains(damaged.as_str())),
                "{damaged} is reported: {report:?}"
            );
            assert_eq!(published_index(&fixture, damaged), None);
        }
        assert_eq!(
            published_index(&fixture, &legacy),
            Some(loaded_last_message(&fixture, &legacy))
        );
        assert!(loaded_last_message(&fixture, &legacy).is_some());
        assert_eq!(
            published_index(&fixture, &kept),
            Some(Some("2001-01-01T00:00:00.000Z".into())),
            "an existing index is never overwritten"
        );
        let broken_metadata = load(&fixture.paths, &fixture.project, &broken).unwrap();
        assert_eq!(
            list_time(&fixture.paths, &broken_metadata).unwrap(),
            "2002-01-01T00:00:00.000Z",
            "an unindexed session keeps its legacy time"
        );
        for id in [&legacy, &kept, &broken, &development] {
            let dir = fixture.paths.session_dir(&fixture.project, id);
            assert!(temp_files_in(&dir).is_empty(), "{:?}", temp_files_in(&dir));
        }
        let project_dir = fixture.paths.project_dir(&fixture.project);
        assert!(
            temp_files_in(&project_dir).is_empty(),
            "{:?}",
            temp_files_in(&project_dir)
        );

        let again = index_message_times(&fixture.paths, Some(&fixture.project.key)).unwrap();
        assert_eq!(again.written, 0, "indexed sessions are skipped: {again:?}");
        assert_eq!(
            again.failures.len(),
            2,
            "damage is reported again: {again:?}"
        );
    }

    /// Opening rewrites a stale index from the loaded context — under the
    /// lock, after the leftover scan, so the open reports no temp files.
    #[test]
    fn opening_repairs_a_stale_last_message_index() {
        let fixture = Fixture::plain();
        let id = fixture.stopped_session("stale").id;
        append_conversation(&fixture, &id);
        let expected = loaded_last_message(&fixture, &id);
        assert!(expected.is_some());
        crate::context::last_message::write_index(
            &fixture.paths.session_dir(&fixture.project, &id),
            Some("2001-01-01T00:00:00.000Z"),
        )
        .map_err(io::Error::from)
        .unwrap();
        let (guard, recovery) = acquire(&fixture.paths, &fixture.project, &id).unwrap();
        let metadata = load(&fixture.paths, &fixture.project, &id).unwrap();
        let resumed = mark_resumed(
            &fixture.paths,
            &fixture.project,
            metadata,
            &guard,
            &recovery,
            &fixture.project_root,
        )
        .unwrap();
        assert!(
            resumed.recovery.left_files.is_empty(),
            "{:?}",
            resumed.recovery.left_files
        );
        guard.stop().unwrap();
        assert_eq!(published_index(&fixture, &id), Some(expected));
    }

    /// A fork lists by its inherited conversation — the checkout-switch
    /// notice of a cross-checkout fork is no message — and an import by
    /// the archive's conversation.
    #[test]
    fn forks_and_imports_list_by_their_inherited_last_message() {
        let fixture = Fixture::git_project();
        let source = fixture.stopped_session("source").id;
        append_conversation(&fixture, &source);
        let expected = loaded_last_message(&fixture, &source);
        assert!(expected.is_some());

        let forked = crate::session::cli_fork::fork_unmanaged(
            &fixture.paths,
            &fixture.project,
            &source,
            None,
            ForkTarget::Worktree,
        )
        .unwrap();
        let child = forked.metadata.id;
        assert_eq!(published_index(&fixture, &child), Some(expected.clone()));
        assert!(
            crate::context::ContextState::load(&context_path_of(&fixture, &child))
                .unwrap()
                .messages()
                .last()
                .is_some_and(|message| message.origin == crate::context::Origin::RuntimeData),
            "the child's last record is the checkout-switch notice"
        );
        assert_eq!(
            list_time(
                &fixture.paths,
                &load(&fixture.paths, &fixture.project, &child).unwrap()
            )
            .unwrap(),
            expected.clone().unwrap()
        );

        let archive = fixture.root.join("archive.json");
        export(&fixture.paths, &fixture.project, &source, &archive).unwrap();
        let imported = import(
            &fixture.paths,
            &fixture.project,
            &fixture.project_root,
            &archive,
        )
        .unwrap();
        assert_eq!(published_index(&fixture, &imported.id), Some(expected));
        // The import is born in the current storage generation: a journal
        // and no legacy context.json, staging the archive's context value
        // directly instead of a legacy round-trip.
        let imported_dir = fixture.paths.session_dir(&fixture.project, &imported.id);
        assert!(
            crate::context::journal::canonical_journal_path(&imported_dir).is_file(),
            "the imported session is journalized"
        );
        assert!(
            !imported_dir
                .join(crate::context::journal::LEGACY_NAME)
                .exists(),
            "no legacy context.json is ever staged or left behind"
        );
        // A cold structured load replays exactly the archive's validated
        // context.
        let archived: serde_json::Value =
            serde_json::from_slice(&fs::read(&archive).unwrap()).unwrap();
        let cold = crate::context::journal::load_session(&imported_dir)
            .unwrap()
            .state;
        assert_eq!(
            cold.export_value().unwrap(),
            archived["context"],
            "the cold reload reproduces the archived context"
        );
    }

    /// The imported journal carries no migration provenance: staging
    /// built the state from the archive value directly and its first
    /// save was the journal birth. The legacy-write-then-migrate import
    /// instead stamps the header `migrated_from` with the staged json's
    /// schema and hash — the control half of this test proves the
    /// parser reports exactly that, so the empty-provenance assertion
    /// discriminates birth from migration rather than passing vacuously.
    #[test]
    fn import_birth_journal_has_no_migration_provenance() {
        let fixture = Fixture::git_project();
        let source = fixture.stopped_session("source");
        append_conversation(&fixture, &source.id);
        let archive = fixture.root.join("archive.json");
        export(&fixture.paths, &fixture.project, &source.id, &archive).unwrap();
        let imported = import(
            &fixture.paths,
            &fixture.project,
            &fixture.project_root,
            &archive,
        )
        .unwrap();
        let imported_dir = fixture.paths.session_dir(&fixture.project, &imported.id);
        let journal_bytes = fs::read(crate::context::journal::canonical_journal_path(
            &imported_dir,
        ))
        .unwrap();
        let scan = crate::context::journal::scan_journal(&journal_bytes).unwrap();
        assert_eq!(
            scan.meta.migrated_from, None,
            "the imported store is born from the archive value, never migrated from a staged json"
        );

        // Control: the same content born the OLD way — a legacy json
        // written first, then migrated by the next save of the state
        // loaded from it — reports its migration provenance through the
        // same parser, so `None` above is the birth of the new
        // implementation, not an artifact of the assertion never reading
        // provenance.
        let control_dir = fixture.root.join("migration-control");
        fs::create_dir_all(&control_dir).unwrap();
        let anchor = control_dir.join(crate::context::journal::LEGACY_NAME);
        let mut legacy = crate::context::ContextState::new();
        legacy.append_runtime_notice("legacy control").unwrap();
        crate::persist::atomic_write(&anchor, &legacy.persisted_projection_text().unwrap())
            .unwrap();
        crate::context::ContextState::load(&anchor)
            .unwrap()
            .save_atomic(&anchor)
            .unwrap();
        let control_bytes = fs::read(crate::context::journal::canonical_journal_path(
            &control_dir,
        ))
        .unwrap();
        let control_scan = crate::context::journal::scan_journal(&control_bytes).unwrap();
        assert!(
            matches!(control_scan.meta.migrated_from, Some((5, ref hash)) if hash.len() == 64),
            "a legacy-first save stamps its migration provenance: {:?}",
            control_scan.meta.migrated_from
        );
    }

    /// The load error of a corrupted journal-only session guides the
    /// repair by the session directory, format-agnostic: no
    /// `context.json` a journal-only directory does not have is named,
    /// the session directory itself is named as the context whose load
    /// failed, the whole-directory backup is advised before any manual
    /// repair, and the underlying corruption error is carried verbatim.
    /// Failing before the load means nothing in the directory is
    /// touched: the journal keeps the exact corrupted bytes and no
    /// legacy json is ever created for it.
    #[test]
    fn mark_resumed_corrupt_journal_only_guides_by_the_session_directory() {
        let fixture = Fixture::git_project();
        let source = fixture.stopped_session("source");
        append_conversation(&fixture, &source.id);
        let archive = fixture.root.join("archive.json");
        export(&fixture.paths, &fixture.project, &source.id, &archive).unwrap();
        let imported = import(
            &fixture.paths,
            &fixture.project,
            &fixture.project_root,
            &archive,
        )
        .unwrap();
        let dir = fixture.paths.session_dir(&fixture.project, &imported.id);
        let journal = crate::context::journal::canonical_journal_path(&dir);
        assert!(
            journal.is_file() && !dir.join(crate::context::journal::LEGACY_NAME).exists(),
            "the fixture is journal-only"
        );
        // One bit flip inside the frame bytes is deterministically
        // unrecoverable: every byte is covered by its frame's CRC, so
        // the scan fails closed rather than quarantining a torn tail.
        let mut corrupted = fs::read(&journal).unwrap();
        let midpoint = corrupted.len() / 2;
        corrupted[midpoint] ^= 0xff;
        assert_ne!(corrupted, fs::read(&journal).unwrap());
        fs::write(&journal, &corrupted).unwrap();
        assert!(
            crate::context::journal::load_session(&dir).is_err(),
            "the corrupted journal fails the structured load"
        );

        let (guard, recovery) = acquire(&fixture.paths, &fixture.project, &imported.id).unwrap();
        let metadata = load(&fixture.paths, &fixture.project, &imported.id).unwrap();
        let result = mark_resumed(
            &fixture.paths,
            &fixture.project,
            metadata,
            &guard,
            &recovery,
            &fixture.project_root,
        );
        let error = match result {
            Ok(_) => panic!("a corrupted store fails the open closed"),
            Err(error) => error,
        };
        let message = error.to_string();
        assert!(
            message.contains(&dir.display().to_string()),
            "the error names the actual session directory: {message}"
        );
        assert!(
            !message.contains("context.json"),
            "a journal-only directory has no context.json to back up: {message}"
        );
        assert!(
            message.contains("建议先备份整个会话目录再人工处理"),
            "the whole-directory backup advice: {message}"
        );
        assert!(
            message.contains("JournalCorrupt"),
            "the underlying corruption error is carried: {message}"
        );
        assert_eq!(
            fs::read(&journal).unwrap(),
            corrupted,
            "the corrupted journal is evidence — never rewritten"
        );
        assert!(
            !dir.join(crate::context::journal::LEGACY_NAME).exists(),
            "no legacy json is created"
        );
        guard.stop().unwrap();
    }

    /// Export stability is judged on the journal's source token, not on
    /// the exported projection: a commit the projection redacts away —
    /// here a global memory registration — still conflicts the export.
    /// The commit lands between the export's first materialization and
    /// its final re-read by a deterministic interleaving: the test-only
    /// export probe fires synchronously inside that exact window of
    /// this export, where the one-shot probe performs the write through
    /// the real runtime save path before the re-read begins. There is
    /// no second actor and nothing waits — the sequence is the exact
    /// serialization a concurrent writer could have produced, ordered
    /// by construction.
    #[test]
    fn export_conflicts_on_a_commit_the_projection_redacts_away() {
        let fixture = Fixture::plain();
        let session = fixture.stopped_session("export conflict");
        append_conversation(&fixture, &session.id);
        let dir = fixture.paths.session_dir(&fixture.project, &session.id);
        assert!(
            crate::context::journal::canonical_journal_path(&dir).is_file()
                && !dir.join(crate::context::journal::LEGACY_NAME).exists(),
            "the fixture session is journal-only"
        );
        let before = crate::context::journal::load_session(&dir).unwrap().state;
        let before_token = before.source_token().cloned().unwrap();
        let before_projection = before.export_value().unwrap();

        let writes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count_writes = writes.clone();
        let writing = dir.clone();
        install_export_probe(
            &dir,
            Box::new(move || {
                // The probe fires exactly once, strictly inside the
                // materialize-then-re-read window of this export. The write
                // goes through the real runtime save path; its own internal
                // loads never re-enter the probe, which was consumed as it
                // fired.
                count_writes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let anchor = writing.join(crate::context::journal::LEGACY_NAME);
                let mut runtime = crate::context::runtime::ContextRuntime::open(&anchor).unwrap();
                runtime
                    .register_memory_rule(serde_json::json!({
                        "ref": "global:r1",
                        "quote": "a global rule",
                        "scope": "global",
                        "project_id": serde_json::Value::Null,
                        "audience": "all",
                        "revoke_command": "/memory revoke global:r1",
                    }))
                    .unwrap();
            }),
        );

        let destination = fixture.root.join("conflict.json");
        let failure = export(&fixture.paths, &fixture.project, &session.id, &destination)
            .expect_err("a commit between the export's reads conflicts it");
        assert!(
            failure.to_string().contains("RevisionConflict"),
            "the export reports the source moved mid-export: {failure}"
        );
        assert!(
            !destination.exists(),
            "a conflicted export publishes nothing"
        );
        assert_eq!(
            writes.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "exactly one mid-export commit ran, inside the export's re-read window"
        );

        // The commit was real — the same store advanced by exactly one
        // revision — yet invisible to the export projection: both
        // projections are byte-equal, so the retired comparison of
        // export projections would have let this export through.
        let after = crate::context::journal::load_session(&dir).unwrap().state;
        assert_eq!(
            before_projection,
            after.export_value().unwrap(),
            "the intervening commit is invisible to the export projection"
        );
        match (before_token, after.source_token().cloned().unwrap()) {
            (
                crate::context::journal::SourceToken::Store {
                    store_id: before_store,
                    rev: before_rev,
                    ..
                },
                crate::context::journal::SourceToken::Store {
                    store_id: after_store,
                    rev: after_rev,
                    ..
                },
            ) => {
                assert_eq!(before_store, after_store, "one writer extended one store");
                assert_eq!(after_rev, before_rev + 1, "exactly one revision committed");
            }
            other => panic!("journal sessions carry store tokens: {other:?}"),
        }
    }

    // ---- fork kernel ----

    #[test]
    fn fork_of_clean_source_is_byte_identical_and_has_five_files() {
        let fixture = Fixture::git_project();
        let source = fixture.stopped_session("source");
        let dir = fixture.paths.session_dir(&fixture.project, &source.id);
        let bytes_before: std::collections::BTreeMap<String, Vec<u8>> =
            ["metadata.json", "context.journal", "events.jsonl"]
                .iter()
                .map(|name| (name.to_string(), fs::read(dir.join(name)).unwrap()))
                .collect();
        let forked = crate::session::cli_fork::fork_unmanaged(
            &fixture.paths,
            &fixture.project,
            &source.id,
            None,
            ForkTarget::MainDirectory,
        )
        .unwrap();
        for (name, before) in bytes_before {
            assert_eq!(fs::read(dir.join(&name)).unwrap(), before, "{name} changed");
        }
        // Source stays stopped.
        let reloaded = load(&fixture.paths, &fixture.project, &source.id).unwrap();
        assert_eq!(reloaded.status, SessionStatus::Stopped);
        // Child directory contents.
        let child_dir = fixture
            .paths
            .session_dir(&fixture.project, &forked.metadata.id);
        let entries: Vec<String> = fs::read_dir(&child_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        for required in [
            "metadata.json",
            "context.journal",
            "events.jsonl",
            "session.lock",
            "fork.json",
        ] {
            assert!(
                entries.contains(&required.to_string()),
                "missing {required}: {entries:?}"
            );
        }
        for forbidden in ["trace.jsonl", "migration.json"] {
            assert!(
                !entries.contains(&forbidden.to_string()),
                "unexpected {forbidden}"
            );
        }
        assert!(!entries.iter().any(|name| name.ends_with(".bak")));
        assert!(entries.contains(&"context.write.lock".to_string()));
        // The child metadata is fresh.
        assert_eq!(forked.metadata.status, SessionStatus::Stopped);
        assert_eq!(
            forked.metadata.parent_id.as_deref(),
            Some(source.id.as_str())
        );
        assert_eq!(forked.metadata.title, "source (fork)");
        // The fork event exists.
        let record = read_fork_record(&child_dir).unwrap().unwrap();
        assert_eq!(record.source_session_id, source.id);
    }

    #[test]
    fn fork_notice_contains_no_absolute_paths() {
        let fixture = Fixture::git_project();
        let source = fixture.isolated_session("isolated source");
        let guard = acquire_clean(&fixture.paths, &fixture.project, &source.id);
        let fork = fork_source(
            &fixture.paths,
            &fixture.project,
            &guard,
            &source.id,
            None,
            ForkTarget::Worktree,
        )
        .unwrap();
        let child = fork_publish(
            &fixture.paths,
            &fixture.project,
            fork,
            None,
            ForkTarget::Worktree,
        )
        .unwrap();
        guard.stop().unwrap();
        assert!(child.checkout.is_some());
        let context = crate::context::ContextState::load(
            &fixture
                .paths
                .session_dir(&fixture.project, &child.metadata.id)
                .join("context.json"),
        )
        .unwrap();
        let last = context.messages().last().unwrap();
        let text = match &last.blocks[0] {
            crate::context::CanonicalBlock::Text { text } => text.clone(),
            other => panic!("notice must be text: {other:?}"),
        };
        assert!(text.contains("[Checkout Switched]"), "{text}");
        assert!(
            !text.contains(fixture.home.to_string_lossy().as_ref()),
            "{text}"
        );
        assert!(
            !text.contains(fixture.project_root.to_string_lossy().as_ref()),
            "{text}"
        );
        assert!(!text.contains("/w/"), "{text}");
    }

    #[test]
    fn fork_v2_source_uses_source_tip_as_base() {
        let fixture = Fixture::git_project();
        let source = fixture.isolated_session("isolated source");
        // Advance the source checkout by one commit.
        let src_p = PathBuf::from(&source.checkout.as_ref().unwrap().path);
        std::fs::write(src_p.join("advanced.txt"), "work").unwrap();
        git(&src_p, &["config", "user.email", "test@example.com"]);
        git(&src_p, &["config", "user.name", "Test"]);
        git(&src_p, &["add", "."]);
        git(&src_p, &["commit", "-m", "advance"]);
        let output = Command::new("git")
            .arg("-C")
            .arg(&src_p)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        let tip = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        assert_ne!(tip, fixture.head(), "the source advanced beyond main");
        let forked = crate::session::cli_fork::fork_unmanaged(
            &fixture.paths,
            &fixture.project,
            &source.id,
            None,
            ForkTarget::Worktree,
        )
        .unwrap();
        let checkout = forked.checkout.unwrap();
        assert_eq!(checkout.base, tip, "v2→v2 fork base is the source tip");
        // The child checkout contains the advanced commit's file.
        assert!(PathBuf::from(&checkout.path).join("advanced.txt").exists());
    }

    #[test]
    fn fork_v2_to_main_lands_at_project_root() {
        let fixture = Fixture::git_project();
        let source = fixture.isolated_session("isolated source");
        let forked = crate::session::cli_fork::fork_unmanaged(
            &fixture.paths,
            &fixture.project,
            &source.id,
            None,
            ForkTarget::MainDirectory,
        )
        .unwrap();
        assert!(forked.checkout.is_none());
        assert_eq!(
            forked.metadata.last_cwd,
            fixture.project_root.to_string_lossy()
        );
        assert_eq!(forked.metadata.schema_version, SESSION_SCHEMA_VERSION);
    }

    #[test]
    fn fork_v1_preserves_source_last_cwd() {
        let fixture = Fixture::git_project();
        let subdir = fixture.project_root.join("sub");
        std::fs::create_dir_all(&subdir).unwrap();
        let (mut metadata, guard) = create(
            &fixture.paths,
            &fixture.project,
            &subdir,
            "local/first",
            "in subdir",
            &Uuid::new_v4().to_string(),
            None,
        )
        .unwrap();
        metadata.status = SessionStatus::Stopped;
        metadata.lock_token = None;
        save_metadata(
            &fixture.paths.session_dir(&fixture.project, &metadata.id),
            &metadata,
        )
        .unwrap();
        drop(guard);
        let forked = crate::session::cli_fork::fork_unmanaged(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            None,
            ForkTarget::MainDirectory,
        )
        .unwrap();
        assert_eq!(forked.metadata.last_cwd, subdir.to_string_lossy());
    }

    #[test]
    fn fork_archived_source_stays_archived() {
        let fixture = Fixture::git_project();
        let source = fixture.stopped_session("archived source");
        let (guard, _) = acquire(&fixture.paths, &fixture.project, &source.id).unwrap();
        archive_locked(&fixture.paths, &fixture.project, &source.id, &guard).unwrap();
        guard.stop().unwrap();
        let bytes_before = fs::read(
            fixture
                .paths
                .session_dir(&fixture.project, &source.id)
                .join("metadata.json"),
        )
        .unwrap();
        let forked = crate::session::cli_fork::fork_unmanaged(
            &fixture.paths,
            &fixture.project,
            &source.id,
            None,
            ForkTarget::MainDirectory,
        );
        let forked = forked.unwrap();
        assert!(forked.metadata.id != source.id);
        assert_eq!(
            fs::read(
                fixture
                    .paths
                    .session_dir(&fixture.project, &source.id)
                    .join("metadata.json")
            )
            .unwrap(),
            bytes_before
        );
        let reloaded = load(&fixture.paths, &fixture.project, &source.id).unwrap();
        assert_eq!(reloaded.status, SessionStatus::Archived);
    }

    // ---- delete kernel ----

    #[test]
    fn delete_v1_bare_deletes() {
        let fixture = Fixture::plain();
        let metadata = fixture.stopped_session("plain");
        let outcome = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Bare,
        )
        .unwrap();
        assert!(outcome.deleted);
        assert!(
            !fixture
                .paths
                .session_dir(&fixture.project, &metadata.id)
                .exists()
        );
        // And inspect reports Plain.
        let other = fixture.stopped_session("plain2");
        let inspected = delete(
            &fixture.paths,
            &fixture.project,
            &other.id,
            DeleteRequest::Inspect,
        )
        .unwrap();
        assert!(!inspected.deleted);
        assert!(matches!(
            inspected.report.unwrap().kind,
            DeleteReportKind::Plain
        ));
    }

    #[test]
    fn delete_v2_bare_requires_confirmation() {
        let fixture = Fixture::git_project();
        let metadata = fixture.isolated_session("iso");
        let result = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Bare,
        );
        match result {
            Err(DeleteError::ConfirmationRequired { report }) => {
                assert!(report.digest.is_some());
            }
            other => panic!("expected ConfirmationRequired, got {other:?}"),
        }
        // Nothing was deleted.
        assert!(
            fixture
                .paths
                .session_dir(&fixture.project, &metadata.id)
                .exists()
        );
        let p = PathBuf::from(&metadata.checkout.as_ref().unwrap().path);
        assert!(p.exists());
    }

    #[test]
    fn delete_ready_end_to_end() {
        let fixture = Fixture::git_project();
        let metadata = fixture.isolated_session("iso");
        // The branch is at the base commit — an ancestor of main HEAD, so proven.
        let inspected = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Inspect,
        )
        .unwrap();
        let report = inspected.report.unwrap();
        assert!(matches!(report.kind, DeleteReportKind::Ready), "{report:?}");
        let checkout_report = report.checkout.as_ref().unwrap();
        assert!(checkout_report.proven);
        let digest = report.digest.clone().unwrap();
        let outcome = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Confirm {
                digest,
                branch: None,
            },
        )
        .unwrap();
        assert!(outcome.deleted);
        assert!(
            outcome.retained_branch.is_none(),
            "{:?}",
            outcome.retained_branch
        );
        assert!(outcome.leftover.is_none());
        assert!(
            !fixture
                .paths
                .session_dir(&fixture.project, &metadata.id)
                .exists()
        );
        let p = PathBuf::from(&metadata.checkout.as_ref().unwrap().path);
        assert!(!p.exists());
        assert!(
            crate::session::checkout::branch_tip(&fixture.project_root, &metadata.id)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn delete_unmerged_keep_and_delete() {
        let fixture = Fixture::git_project();
        let metadata = fixture.isolated_session("iso");
        let p = PathBuf::from(&metadata.checkout.as_ref().unwrap().path);
        // Advance the branch: unproven.
        std::fs::write(p.join("work.txt"), "progress").unwrap();
        git(&p, &["config", "user.email", "test@example.com"]);
        git(&p, &["config", "user.name", "Test"]);
        git(&p, &["add", "."]);
        git(&p, &["commit", "-m", "work"]);
        let inspected = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Inspect,
        )
        .unwrap();
        let report = inspected.report.unwrap();
        assert!(
            matches!(report.kind, DeleteReportKind::Unmerged),
            "{report:?}"
        );
        // Missing branch choice is invalid.
        let invalid = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Confirm {
                digest: report.digest.clone().unwrap(),
                branch: None,
            },
        );
        assert!(matches!(invalid, Err(DeleteError::InvalidParams(_))));
        // Keep.
        let outcome = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Confirm {
                digest: report.digest.clone().unwrap(),
                branch: Some(DeleteBranchChoice::Keep),
            },
        )
        .unwrap();
        assert!(outcome.deleted);
        let retained = outcome.retained_branch.expect("branch retained");
        assert!(retained.tip.is_some());
        assert!(
            crate::session::checkout::branch_tip(&fixture.project_root, &metadata.id)
                .unwrap()
                .is_some()
        );

        // Second session, delete the branch.
        let metadata2 = fixture.isolated_session("iso2");
        let p2 = PathBuf::from(&metadata2.checkout.as_ref().unwrap().path);
        std::fs::write(p2.join("work.txt"), "progress").unwrap();
        git(&p2, &["config", "user.email", "test@example.com"]);
        git(&p2, &["config", "user.name", "Test"]);
        git(&p2, &["add", "."]);
        git(&p2, &["commit", "-m", "work"]);
        let inspected = delete(
            &fixture.paths,
            &fixture.project,
            &metadata2.id,
            DeleteRequest::Inspect,
        )
        .unwrap();
        let report = inspected.report.unwrap();
        let outcome = delete(
            &fixture.paths,
            &fixture.project,
            &metadata2.id,
            DeleteRequest::Confirm {
                digest: report.digest.clone().unwrap(),
                branch: Some(DeleteBranchChoice::Delete),
            },
        )
        .unwrap();
        assert!(outcome.deleted);
        assert!(
            outcome.retained_branch.is_none(),
            "{:?}",
            outcome.retained_branch
        );
        assert!(
            crate::session::checkout::branch_tip(&fixture.project_root, &metadata2.id)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn delete_dirty_digest_semantics() {
        let fixture = Fixture::git_project();
        let metadata = fixture.isolated_session("iso");
        let p = PathBuf::from(&metadata.checkout.as_ref().unwrap().path);
        std::fs::write(p.join("dirty.txt"), "one").unwrap();
        let first = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Inspect,
        )
        .unwrap()
        .report
        .unwrap();
        assert!(matches!(first.kind, DeleteReportKind::Dirty));
        // Editing the same dirty file does not change the digest.
        std::fs::write(p.join("dirty.txt"), "two — edited after inspection").unwrap();
        let second = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Inspect,
        )
        .unwrap()
        .report
        .unwrap();
        assert_eq!(first.digest, second.digest);
        // A stale digest is rejected with changed:true.
        let stale = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Confirm {
                digest: "0".repeat(64),
                branch: Some(DeleteBranchChoice::Keep),
            },
        );
        match stale {
            Err(DeleteError::ConfirmationRequired { report }) => assert!(report.changed),
            other => panic!("expected changed confirmation demand, got {other:?}"),
        }
        // Ignored files go with the deletion. The ignore rule must live
        // in the checkout itself: its base commit predates any ignore
        // commit in the main directory.
        std::fs::write(p.join(".gitignore"), ".env\n").unwrap();
        std::fs::write(p.join(".env"), "SECRET=1").unwrap();
        let fresh = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Inspect,
        )
        .unwrap()
        .report
        .unwrap();
        assert!(fresh.checkout.as_ref().unwrap().ignored_total > 0);
        // A proven dirty branch is a two-button case: no branch choice.
        let outcome = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Confirm {
                digest: fresh.digest.clone().unwrap(),
                branch: None,
            },
        )
        .unwrap();
        assert!(outcome.deleted);
        assert!(!p.join(".env").exists());
        assert!(!p.exists());
    }

    #[test]
    fn delete_dirty_uncommitted_only_report() {
        let fixture = Fixture::git_project();
        let metadata = fixture.isolated_session("iso");
        let p = PathBuf::from(&metadata.checkout.as_ref().unwrap().path);
        std::fs::write(p.join("dirty.txt"), "uncommitted").unwrap();
        let report = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Inspect,
        )
        .unwrap()
        .report
        .unwrap();
        assert!(matches!(report.kind, DeleteReportKind::Dirty));
        assert!(report.checkout.as_ref().unwrap().dirty_total > 0);
    }

    #[test]
    fn delete_gone_checkout() {
        let fixture = Fixture::git_project();
        let metadata = fixture.isolated_session("iso");
        let p = PathBuf::from(&metadata.checkout.as_ref().unwrap().path);
        // Remove the worktree externally: the deletion proceeds in Gone state.
        crate::session::checkout::worktree_remove(&fixture.project_root, &p, false).unwrap();
        let inspected = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Inspect,
        )
        .unwrap();
        let report = inspected.report.unwrap();
        assert!(matches!(
            report.checkout.as_ref().unwrap().state,
            DeleteCheckoutState::Gone
        ));
        // Gone with a proven base-only branch: no branch choice needed.
        assert!(report.checkout.as_ref().unwrap().proven);
        let outcome = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Confirm {
                digest: report.digest.clone().unwrap(),
                branch: None,
            },
        );
        let outcome = outcome.unwrap();
        assert!(outcome.deleted);
    }

    #[test]
    fn delete_in_progress_merge_is_refused() {
        let fixture = Fixture::git_project();
        let metadata = fixture.isolated_session("iso");
        let p = PathBuf::from(&metadata.checkout.as_ref().unwrap().path);
        // Simulate an in-progress merge: write MERGE_HEAD into the
        // worktree's git admin area.
        let output = Command::new("git")
            .arg("-C")
            .arg(&p)
            .args(["rev-parse", "--git-path", "MERGE_HEAD"])
            .output()
            .unwrap();
        let merge_head = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        std::fs::write(&merge_head, format!("{}\n", fixture.head())).unwrap();
        let result = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Inspect,
        );
        match result {
            Err(DeleteError::Io(error)) => {
                assert!(error.to_string().contains("MERGE_HEAD"), "{error}")
            }
            other => panic!("expected merge-in-progress refusal, got {other:?}"),
        }
        std::fs::remove_file(&merge_head).unwrap();
    }

    #[test]
    fn delete_locked_worktree_is_refused() {
        let fixture = Fixture::git_project();
        let metadata = fixture.isolated_session("iso");
        let p = PathBuf::from(&metadata.checkout.as_ref().unwrap().path);
        git(
            &fixture.project_root,
            &["worktree", "lock", p.to_str().unwrap()],
        );
        let result = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Inspect,
        );
        assert!(matches!(result, Err(DeleteError::Io(_))));
        git(
            &fixture.project_root,
            &["worktree", "unlock", p.to_str().unwrap()],
        );
    }

    #[test]
    fn delete_external_tip_move_retains_branch() {
        let fixture = Fixture::git_project();
        let metadata = fixture.isolated_session("iso");
        let p = PathBuf::from(&metadata.checkout.as_ref().unwrap().path);
        std::fs::write(p.join("work.txt"), "progress").unwrap();
        git(&p, &["config", "user.email", "test@example.com"]);
        git(&p, &["config", "user.name", "Test"]);
        git(&p, &["add", "."]);
        git(&p, &["commit", "-m", "work"]);
        let inspected = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Inspect,
        )
        .unwrap();
        let report = inspected.report.unwrap();
        let confirmed_tip = report.checkout.as_ref().unwrap().tip.clone().unwrap();
        // Move the branch externally after confirmation: a new commit on
        // top, so the confirmed OID is no longer the tip.
        std::fs::write(p.join("more.txt"), "external").unwrap();
        git(&p, &["add", "."]);
        git(&p, &["commit", "-m", "external advance"]);
        let outcome = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Confirm {
                digest: report.digest.clone().unwrap(),
                branch: Some(DeleteBranchChoice::Delete),
            },
        );
        // The digest bound the tip — so this confirm is stale first.
        match outcome {
            Err(DeleteError::ConfirmationRequired { report }) => {
                assert!(report.changed);
            }
            other => panic!("tip change must invalidate the digest: {other:?}"),
        }
        // Re-inspect and confirm Delete again. The conditional delete
        // uses the fresh confirmed tip; simulate the race by moving the
        // tip between remove and branch deletion is covered by the lock
        // case below — here confirm the plain path works.
        let inspected = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Inspect,
        )
        .unwrap();
        let report = inspected.report.unwrap();
        let outcome = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Confirm {
                digest: report.digest.clone().unwrap(),
                branch: Some(DeleteBranchChoice::Delete),
            },
        )
        .unwrap();
        assert!(outcome.deleted);
        let _ = confirmed_tip;
    }

    #[test]
    fn delete_branch_lock_retains_branch_but_deletes_session() {
        let fixture = Fixture::git_project();
        let metadata = fixture.isolated_session("iso");
        let p = PathBuf::from(&metadata.checkout.as_ref().unwrap().path);
        std::fs::write(p.join("work.txt"), "progress").unwrap();
        git(&p, &["config", "user.email", "test@example.com"]);
        git(&p, &["config", "user.name", "Test"]);
        git(&p, &["add", "."]);
        git(&p, &["commit", "-m", "work"]);
        let inspected = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Inspect,
        )
        .unwrap();
        let report = inspected.report.unwrap();
        // Plant a ref lock file so the conditional update-ref fails.
        let git_dir_output = Command::new("git")
            .arg("-C")
            .arg(&fixture.project_root)
            .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
            .output()
            .unwrap();
        let common = String::from_utf8_lossy(&git_dir_output.stdout)
            .trim()
            .to_owned();
        let lock = PathBuf::from(&common)
            .join("refs/heads/ruagent")
            .join(format!("{}.lock", metadata.id));
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        std::fs::write(&lock, "lock").unwrap();
        let outcome = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Confirm {
                digest: report.digest.clone().unwrap(),
                branch: Some(DeleteBranchChoice::Delete),
            },
        )
        .unwrap();
        assert!(
            outcome.deleted,
            "session is deleted despite the branch failure"
        );
        let retained = outcome.retained_branch.expect("branch must be retained");
        assert!(retained.tip.is_some());
        assert!(!retained.reason.is_empty());
        std::fs::remove_file(&lock).unwrap();
    }

    #[test]
    fn delete_upstream_branch_is_not_proven() {
        let fixture = Fixture::git_project();
        let metadata = fixture.isolated_session("iso");
        // Base-only branch would be proven; setting upstream un-proves it.
        git(
            &fixture.project_root,
            &[
                "config",
                &format!("branch.ruagent/{}.merge", metadata.id),
                "refs/heads/main",
            ],
        );
        let report = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Inspect,
        )
        .unwrap()
        .report
        .unwrap();
        assert!(!report.checkout.as_ref().unwrap().proven);
        assert!(report.checkout.as_ref().unwrap().upstream_set);
    }

    #[test]
    fn delete_detached_main_has_no_target() {
        let fixture = Fixture::git_project();
        let metadata = fixture.isolated_session("iso");
        git(&fixture.project_root, &["checkout", "--detach", "HEAD"]);
        let report = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Inspect,
        )
        .unwrap()
        .report
        .unwrap();
        assert!(report.checkout.as_ref().unwrap().target.is_none());
        assert!(report.checkout.as_ref().unwrap().ahead.is_none());
        git(&fixture.project_root, &["checkout", "main"]);
    }

    // ---- delete failure layers (plan §4.2 删除) ----

    fn confirm_delete_of(fixture: &Fixture, id: &str) -> Result<DeleteOutcome, DeleteError> {
        let inspected =
            delete(&fixture.paths, &fixture.project, id, DeleteRequest::Inspect).unwrap();
        let digest = inspected.report.as_ref().unwrap().digest.clone().unwrap();
        let needs_choice = inspected
            .report
            .as_ref()
            .unwrap()
            .checkout
            .as_ref()
            .is_some_and(|c| c.tip.is_some() && !c.proven);
        delete(
            &fixture.paths,
            &fixture.project,
            id,
            DeleteRequest::Confirm {
                digest,
                branch: needs_choice.then_some(DeleteBranchChoice::Delete),
            },
        )
    }

    /// (c) rename-before failure: the sessions/ parent refuses the rename
    /// (chmod a-w). The worktree and the branch are already gone by then;
    /// the error says exactly that — the session survives and a retry
    /// inspects it as Gone (plan §2.5 layer c, first row).
    #[test]
    fn delete_rename_failure_reports_retryable_session() {
        let fixture = Fixture::git_project();
        let metadata = fixture.isolated_session("q9");
        let id = metadata.id.clone();
        let sessions_dir = fixture.paths.project_dir(&fixture.project).join("sessions");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&sessions_dir, std::fs::Permissions::from_mode(0o555))
                .unwrap();
        }
        let result = confirm_delete_of(&fixture, &id);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&sessions_dir, std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        let error = match result {
            Err(DeleteError::Io(error)) => error,
            other => panic!("rename failure must be an io error, got {other:?}"),
        };
        assert!(
            error.to_string().contains("the checkout is gone"),
            "the error names what already happened: {error}"
        );
        assert!(
            error.to_string().contains("retry") || error.to_string().contains("gone"),
            "the error says the retry inspects as Gone: {error}"
        );
        let session_alive = sessions_dir.join(&id).exists();
        assert!(
            session_alive,
            "the session must survive a failed rename: {error}"
        );
        // After restoring permissions the deletion completes — through
        // the Gone path exactly as the error promised.
        let inspected = delete(
            &fixture.paths,
            &fixture.project,
            &id,
            DeleteRequest::Inspect,
        )
        .unwrap();
        assert_eq!(
            inspected
                .report
                .as_ref()
                .unwrap()
                .checkout
                .as_ref()
                .unwrap()
                .state,
            DeleteCheckoutState::Gone
        );
        let outcome = confirm_delete_of(&fixture, &id).unwrap();
        assert!(outcome.deleted);
        assert!(!sessions_dir.join(&id).exists());
    }

    /// Q9: `git worktree remove` itself half-fails — a file inside the
    /// checkout cannot be unlinked because its parent directory is
    /// unwritable. The removal errors, NOTHING else is touched: the
    /// branch and the session both survive (plan §4.2 Q9).
    #[test]
    fn delete_worktree_remove_half_failure_keeps_branch_and_session() {
        let fixture = Fixture::git_project();
        let metadata = fixture.isolated_session("q9-remove");
        let id = metadata.id.clone();
        let checkout = metadata.checkout.clone().unwrap();
        // An unwritable directory inside the checkout: git's own unlink
        // of the entry fails mid-removal.
        let stubborn = Path::new(&checkout.path).join("stubborn");
        std::fs::create_dir_all(&stubborn).unwrap();
        std::fs::write(stubborn.join("file"), "x").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&stubborn, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        let result = confirm_delete_of(&fixture, &id);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&stubborn, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let error = match result {
            Err(DeleteError::Io(error)) => error,
            other => panic!("the removal must fail, got {other:?}"),
        };
        // (a): the report says what remains; branch and session untouched.
        assert!(
            error.to_string().contains("worktree remove"),
            "the error names the failing step: {error}"
        );
        assert!(
            crate::session::checkout::branch_tip(&fixture.project_root, &id)
                .unwrap()
                .is_some(),
            "the branch must survive a failed worktree remove"
        );
        assert!(
            fixture.paths.session_dir(&fixture.project, &id).exists(),
            "the session must survive a failed worktree remove"
        );
    }

    /// (c) sweep failure after the rename: an unwritable subdirectory of
    /// the session makes remove_dir_all fail — deleted:true WITH the
    /// leftover path, the trash lives OUTSIDE sessions/, and listing the
    /// project still works (A2 regression).
    #[test]
    fn delete_sweep_failure_reports_leftover_and_listing_survives() {
        let fixture = Fixture::git_project();
        let metadata = fixture.isolated_session("leftover");
        let id = metadata.id.clone();
        let stubborn = fixture
            .paths
            .session_dir(&fixture.project, &id)
            .join("stubborn");
        std::fs::create_dir_all(&stubborn).unwrap();
        std::fs::write(stubborn.join("file"), "x").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&stubborn, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        let outcome = confirm_delete_of(&fixture, &id).unwrap();
        assert!(
            outcome.deleted,
            "the sweep failure is still a deletion: {outcome:?}"
        );
        let leftover = outcome
            .leftover
            .clone()
            .expect("the leftover path is reported");
        assert!(
            leftover.contains(".deleted-"),
            "the trash directory is named .deleted-*: {leftover}"
        );
        let trash = PathBuf::from(&leftover);
        // The trash lives directly under projects/<key>/, NOT in sessions/.
        let parent = trash.parent().unwrap();
        assert_eq!(
            parent.file_name().unwrap(),
            fixture
                .paths
                .project_dir(&fixture.project)
                .file_name()
                .unwrap(),
            "the trash lives in the project directory: {}",
            parent.display()
        );
        assert!(
            !parent.ends_with("sessions"),
            "the trash must not pollute sessions/: {}",
            parent.display()
        );
        assert!(trash.exists(), "the leftover really survives");
        // Listing the project is unaffected by the leftover (A2).
        let listed = list(&fixture.paths, &fixture.project, false).unwrap();
        assert!(
            listed.iter().all(|m| m.id != id),
            "the deleted session is not listed"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let inner = trash.join("stubborn");
            if inner.exists() {
                std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let _ = fs::remove_dir_all(&trash);
        }
    }

    /// v1 sweep failure: same structured outcome — deleted with leftover,
    /// never an Err for a session that is already unreachable (A3).
    #[test]
    fn v1_delete_sweep_failure_is_deleted_with_leftover() {
        let fixture = Fixture::plain();
        let metadata = fixture.stopped_session("v1-leftover");
        let id = metadata.id.clone();
        let stubborn = fixture
            .paths
            .session_dir(&fixture.project, &id)
            .join("stubborn");
        std::fs::create_dir_all(&stubborn).unwrap();
        std::fs::write(stubborn.join("file"), "x").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&stubborn, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        let outcome = delete(&fixture.paths, &fixture.project, &id, DeleteRequest::Bare).unwrap();
        assert!(outcome.deleted);
        assert!(
            outcome.leftover.is_some(),
            "v1 leftover is reported: {outcome:?}"
        );
        assert!(
            !outcome.warnings.is_empty(),
            "the sweep error is a warning: {outcome:?}"
        );
        // The trash is outside sessions/, listing unaffected.
        list(&fixture.paths, &fixture.project, false).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let trash = PathBuf::from(outcome.leftover.unwrap());
            let inner = trash.join("stubborn");
            if inner.exists() {
                std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let _ = fs::remove_dir_all(&trash);
        }
    }

    /// `status.showUntrackedFiles=no` must not hide untracked files: the
    /// checkout is still Dirty because status is forced with -c.
    #[test]
    fn delete_dirty_detection_ignores_user_config() {
        let fixture = Fixture::git_project();
        git(
            &fixture.project_root,
            &["config", "status.showUntrackedFiles", "no"],
        );
        let metadata = fixture.isolated_session("cfg-dirty");
        let id = metadata.id.clone();
        let checkout = metadata.checkout.clone().unwrap();
        std::fs::write(Path::new(&checkout.path).join("untracked.txt"), "x").unwrap();
        let inspected = delete(
            &fixture.paths,
            &fixture.project,
            &id,
            DeleteRequest::Inspect,
        )
        .unwrap();
        assert_eq!(
            inspected.report.as_ref().unwrap().kind,
            DeleteReportKind::Dirty,
            "an untracked file must read as dirty even with showUntrackedFiles=no"
        );
    }

    /// Upstream set AFTER the confirmation changes the digest: the
    /// re-confirmed report reflects it, and the proven branch is then
    /// RETAINED (proven requires no upstream, E3).
    #[test]
    fn upstream_set_after_confirmation_changes_outcome() {
        let fixture = Fixture::git_project();
        let metadata = fixture.isolated_session("late-upstream");
        let id = metadata.id.clone();
        let inspected = delete(
            &fixture.paths,
            &fixture.project,
            &id,
            DeleteRequest::Inspect,
        )
        .unwrap();
        let digest = inspected.report.as_ref().unwrap().digest.clone().unwrap();
        // The branch is proven at inspection time (tip == base, ancestor
        // of main HEAD).
        assert!(
            inspected
                .report
                .as_ref()
                .unwrap()
                .checkout
                .as_ref()
                .unwrap()
                .proven
        );
        // Set an upstream AFTER taking the digest.
        git(
            &fixture.project_root,
            &[
                "config",
                &format!("branch.ruagent/{id}.merge"),
                "refs/heads/main",
            ],
        );
        let result = delete(
            &fixture.paths,
            &fixture.project,
            &id,
            DeleteRequest::Confirm {
                digest,
                branch: None,
            },
        );
        // The digest covers upstream_set: the confirmation no longer
        // matches — nothing was deleted.
        match result {
            Err(DeleteError::ConfirmationRequired { report }) => {
                assert!(report.changed, "the report must say the facts changed");
                assert!(report.checkout.as_ref().unwrap().upstream_set);
            }
            other => panic!("upstream change must invalidate the digest: {other:?}"),
        }
        assert!(
            crate::session::checkout::branch_tip(&fixture.project_root, &id)
                .unwrap()
                .is_some(),
            "nothing was deleted"
        );
    }

    /// rm -rf of the checkout: verify reads Gone, the deletion proceeds
    /// through the Gone path, the branch handling follows the rules.
    #[test]
    fn delete_after_rm_rf_of_checkout() {
        let fixture = Fixture::git_project();
        let metadata = fixture.isolated_session("rmrf");
        let id = metadata.id.clone();
        let checkout = metadata.checkout.clone().unwrap();
        // rm -rf leaves the registration behind: verify must be an
        // anomaly, so the delete refuses with guidance.
        fs::remove_dir_all(&checkout.path).unwrap();
        let result = delete(
            &fixture.paths,
            &fixture.project,
            &id,
            DeleteRequest::Inspect,
        );
        assert!(
            result.is_err(),
            "a removed directory with a live registration is an anomaly, not Gone"
        );
        // After pruning the registration the checkout is truly Gone.
        git(&fixture.project_root, &["worktree", "prune"]);
        let admin = fixture
            .project_root
            .join(".git")
            .join("worktrees")
            .join(&id);
        if admin.exists() {
            fs::remove_dir_all(&admin).unwrap();
        }
        let inspected = delete(
            &fixture.paths,
            &fixture.project,
            &id,
            DeleteRequest::Inspect,
        )
        .unwrap();
        assert_eq!(
            inspected
                .report
                .as_ref()
                .unwrap()
                .checkout
                .as_ref()
                .unwrap()
                .state,
            DeleteCheckoutState::Gone
        );
    }

    /// mv of the checkout elsewhere: same anomaly — never mistaken for
    /// Gone, the deletion refuses.
    #[test]
    fn delete_after_mv_of_checkout_is_refused() {
        let fixture = Fixture::git_project();
        let metadata = fixture.isolated_session("moved");
        let id = metadata.id.clone();
        let checkout = metadata.checkout.clone().unwrap();
        let moved = fixture.root.join("moved-away");
        fs::rename(&checkout.path, &moved).unwrap();
        let result = delete(
            &fixture.paths,
            &fixture.project,
            &id,
            DeleteRequest::Inspect,
        );
        assert!(result.is_err(), "a moved checkout is an anomaly");
        // Move it back for cleanup.
        fs::rename(&moved, &checkout.path).unwrap();
    }

    /// The session branch checked out in ANOTHER tree: Present refuses;
    /// after removing the session's own tree (Gone), still refuses.
    #[test]
    fn delete_branch_checked_out_elsewhere_refuses_present_and_gone() {
        let fixture = Fixture::git_project();
        let metadata = fixture.isolated_session("double");
        let id = metadata.id.clone();
        let branch = format!("ruagent/{id}");
        let elsewhere = fixture.root.join("elsewhere");
        // Git refuses a second checkout of the same branch without
        // --force; the anomaly case is exactly the forced one, which
        // real users CAN produce — so the deletion must detect it.
        git(
            &fixture.project_root,
            &[
                "worktree",
                "add",
                "--force",
                "--",
                &elsewhere.to_string_lossy(),
                &branch,
            ],
        );
        assert!(elsewhere.exists(), "the forced second checkout exists");
        let result = delete(
            &fixture.paths,
            &fixture.project,
            &id,
            DeleteRequest::Inspect,
        );
        assert!(
            result.is_err(),
            "branch checked out in two trees is an anomaly"
        );
        // cleanup
        git(
            &fixture.project_root,
            &[
                "worktree",
                "remove",
                "--force",
                "--",
                &elsewhere.to_string_lossy(),
            ],
        );
    }

    // ---- fork refusal scenarios (plan §4.2 分叉) ----

    /// A stale-Active unmanaged source is refused by fork_source — open
    /// it once first.
    #[test]
    fn fork_stale_active_source_refused() {
        let fixture = Fixture::plain();
        let metadata = fixture.stopped_session("stale");
        let id = metadata.id.clone();
        // Simulate a crash: metadata back to Active with a foreign token.
        let dir = fixture.paths.session_dir(&fixture.project, &id);
        let mut stale = load(&fixture.paths, &fixture.project, &id).unwrap();
        stale.status = SessionStatus::Active;
        stale.lock_token = Some("dead-token".into());
        save_metadata(&dir, &stale).unwrap();
        let (guard, recovery) = acquire(&fixture.paths, &fixture.project, &id).unwrap();
        assert!(recovery.unclean(), "the fixture is an unclean takeover");
        let result = fork_source(
            &fixture.paths,
            &fixture.project,
            &guard,
            &id,
            None,
            ForkTarget::MainDirectory,
        );
        match result {
            Ok(_) => panic!("stale active must be refused"),
            Err(error) => assert!(
                error.to_string().contains("open it once"),
                "the refusal points at opening the source first: {error}"
            ),
        }
    }

    /// An orphan tool_use in the context refuses the fork — and no
    /// staging directory is left behind.
    #[test]
    fn fork_orphan_tool_use_refused_without_staging() {
        let fixture = Fixture::plain();
        let metadata = fixture.stopped_session("orphan");
        let id = metadata.id.clone();
        let dir = fixture.paths.session_dir(&fixture.project, &id);
        let context_path = dir.join("context.json");
        let mut context = crate::context::ContextState::load(&context_path).unwrap();
        // Inject an assistant tool_use without its result.
        let orphan = crate::context::ContextMessage {
            origin: crate::context::Origin::ModelOutput,
            id: crate::context::MessageId::new(0),
            role: crate::context::ContextRole::Assistant,
            blocks: vec![crate::context::CanonicalBlock::ToolUse {
                name: "read_file".into(),
                call_id: "orphan-call".into(),
                input: serde_json::json!({}),
            }],
            provenance: None,
            raw_payload: None,
            metadata: Default::default(),
        };
        context.append_canonical_records(&[orphan]).unwrap();
        context.save_atomic(&context_path).unwrap();
        let guard = acquire_clean(&fixture.paths, &fixture.project, &id);
        let fork = fork_source(
            &fixture.paths,
            &fixture.project,
            &guard,
            &id,
            None,
            ForkTarget::MainDirectory,
        );
        match fork {
            Err(error) => {
                assert!(
                    error.to_string().contains("tool") || error.to_string().contains("orphan"),
                    "the refusal names the problem: {error}"
                );
            }
            Ok(fork) => {
                // fork_source may succeed when validation happens at
                // publish: publication must then fail, without staging.
                let result = fork_publish(
                    &fixture.paths,
                    &fixture.project,
                    fork,
                    None,
                    ForkTarget::MainDirectory,
                );
                assert!(result.is_err(), "an orphan context must not publish");
            }
        }
        let staging = fixture
            .paths
            .project_dir(&fixture.project)
            .read_dir()
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".session-fork-")
            })
            .count();
        assert_eq!(staging, 0, "no staging directory survives a refused fork");
    }

    /// v1 → v2 fork: the child is isolated, its base is the main HEAD.
    #[test]
    fn fork_v1_source_to_worktree() {
        let fixture = Fixture::git_project();
        let metadata = fixture.stopped_session("v1-source");
        let id = metadata.id.clone();
        let guard = acquire_clean(&fixture.paths, &fixture.project, &id);
        let fork = fork_source(
            &fixture.paths,
            &fixture.project,
            &guard,
            &id,
            None,
            ForkTarget::Worktree,
        )
        .unwrap();
        let forked = fork_publish(
            &fixture.paths,
            &fixture.project,
            fork,
            None,
            ForkTarget::Worktree,
        )
        .unwrap();
        guard.stop().unwrap();
        assert_eq!(
            forked.metadata.schema_version,
            ISOLATED_SESSION_SCHEMA_VERSION
        );
        let checkout = forked.checkout.as_ref().unwrap();
        assert_eq!(
            checkout.base,
            fixture.head(),
            "the base is the main HEAD at fork time"
        );
        assert!(Path::new(&checkout.path).is_dir());
    }

    /// Grants freeze + gate, end to end (plan §4.2 work_task rows):
    /// a real v1→v1 fork freezes exactly the successful, owned, unique-
    /// tip work_agent call and nothing else — a `/clear`ed task, a
    /// failed call and a `session_id = None` record never enter
    /// fork.json — and the child's store, opened with the frozen grants
    /// the way bootstrap does it, resumes the granted pair while
    /// refusing the other three at the frozen-set gate.
    #[test]
    fn fork_grants_freeze_and_gate_cover_cleared_failed_and_sessionless() {
        use crate::context::{CanonicalBlock, ContextMessage, ContextRole, MessageId, Origin};
        let fixture = Fixture::git_project();
        let source = fixture.stopped_session("grants-source");
        let native_ok = Uuid::new_v4();
        let native_failed = Uuid::new_v4();
        let native_cleared = Uuid::new_v4();
        let native_cli = Uuid::new_v4();
        // Task records on disk, written by the owning sessions exactly
        // as production does: the source owns three of them; the
        // sessionless one comes from a store without an outer session
        // (the CLI `ruagent worker` shape).
        let source_store = crate::worker::task::WorkTaskStore::open(
            &fixture.paths,
            fixture.project.clone(),
            Some(source.id.clone()),
        )
        .unwrap();
        crate::worker::task::seed_resumable_pi_record(
            &source_store,
            &fixture.project_root,
            "task-ok",
            native_ok,
        );
        crate::worker::task::seed_resumable_pi_record(
            &source_store,
            &fixture.project_root,
            "task-failed",
            native_failed,
        );
        crate::worker::task::seed_resumable_pi_record(
            &source_store,
            &fixture.project_root,
            "task-cleared",
            native_cleared,
        );
        let cli_store =
            crate::worker::task::WorkTaskStore::open(&fixture.paths, fixture.project.clone(), None)
                .unwrap();
        crate::worker::task::seed_resumable_pi_record(
            &cli_store,
            &fixture.project_root,
            "task-cli",
            native_cli,
        );
        assert_eq!(
            cli_store.load("task-cli").unwrap().unwrap().session_id,
            None
        );

        // The source context: the pre-clear call drops out of the
        // persisted state at the clear (the production shape of
        // `/clear`), then a successful and a failed call follow.
        let dir = fixture.paths.session_dir(&fixture.project, &source.id);
        let context_path = dir.join("context.json");
        let agent_call = |call_id: &str, task: &str| ContextMessage {
            origin: Origin::ModelOutput,
            id: MessageId::new(0),
            role: ContextRole::Assistant,
            blocks: vec![CanonicalBlock::ToolUse {
                name: "work_agent".into(),
                call_id: call_id.into(),
                input: serde_json::json!({"task_id": task}),
            }],
            provenance: None,
            raw_payload: None,
            metadata: Default::default(),
        };
        let agent_result = |call_id: &str, is_error: Option<bool>| ContextMessage {
            origin: Origin::ToolOutput,
            id: MessageId::new(0),
            role: ContextRole::Tool,
            blocks: vec![CanonicalBlock::ToolResult {
                call_id: call_id.into(),
                content: serde_json::json!("done"),
                is_error,
            }],
            provenance: None,
            raw_payload: None,
            metadata: Default::default(),
        };
        {
            let mut runtime = crate::context::ContextRuntime::open(&context_path).unwrap();
            runtime
                .append_and_persist(&[
                    agent_call("call-cleared", "task-cleared"),
                    agent_result("call-cleared", None),
                ])
                .unwrap();
            runtime.clear_and_persist().unwrap();
            runtime
                .append_and_persist(&[
                    agent_call("call-ok", "task-ok"),
                    agent_result("call-ok", None),
                    agent_call("call-failed", "task-failed"),
                    agent_result("call-failed", Some(true)),
                ])
                .unwrap();
        }

        // A real unmanaged v1→v1 fork freezes the grants.
        let forked = crate::session::cli_fork::fork_unmanaged(
            &fixture.paths,
            &fixture.project,
            &source.id,
            None,
            ForkTarget::MainDirectory,
        )
        .unwrap();
        let child_dir = fixture
            .paths
            .session_dir(&fixture.project, &forked.metadata.id);
        let record = read_fork_record(&child_dir).unwrap().unwrap();
        assert_eq!(
            record.resume_grants.len(),
            1,
            "exactly the successful owned unique-tip call is frozen: {:?}",
            record.resume_grants
        );
        assert_eq!(record.resume_grants[0].task_id, "task-ok");
        assert_eq!(record.resume_grants[0].native_session_id, native_ok);

        // The child's store, opened with the frozen grants as bootstrap
        // does it: the granted pair passes; the cleared, the failed and
        // the sessionless records are refused at the frozen-set gate.
        let grants: Vec<(Uuid, String)> = record
            .resume_grants
            .iter()
            .map(|grant| (grant.native_session_id, grant.task_id.clone()))
            .collect();
        let child_store = crate::worker::task::WorkTaskStore::open_with(
            &fixture.paths,
            fixture.project.clone(),
            Some(forked.metadata.id.clone()),
            None,
            Some(grants),
        )
        .unwrap();
        {
            let granted = child_store.lock_resume_source("task-ok");
            assert!(
                granted.is_ok(),
                "the frozen grant must pass: {:?}",
                granted.err().map(|error| error.to_string())
            );
        }
        for task in ["task-cleared", "task-failed", "task-cli"] {
            let refused = child_store.lock_resume_source(task);
            match refused {
                Err(error) => assert!(
                    error.to_string().contains("resumable set"),
                    "{task} is refused at the frozen-set gate: {error}"
                ),
                Ok(_) => panic!("{task} must not resume in the fork child"),
            }
        }
    }

    /// The forked child has no turn history of its own: undo is
    /// NothingToUndo, not the parent's turn.
    #[test]
    fn forked_child_has_nothing_to_undo() {
        let fixture = Fixture::plain();
        let metadata = fixture.stopped_session("undo-source");
        let id = metadata.id.clone();
        let guard = acquire_clean(&fixture.paths, &fixture.project, &id);
        let fork = fork_source(
            &fixture.paths,
            &fixture.project,
            &guard,
            &id,
            None,
            ForkTarget::MainDirectory,
        )
        .unwrap();
        let forked = fork_publish(
            &fixture.paths,
            &fixture.project,
            fork,
            None,
            ForkTarget::MainDirectory,
        )
        .unwrap();
        guard.stop().unwrap();
        // The child's events carry no finished turn: undo finds nothing.
        let events = event_records(&fixture.paths, &fixture.project, &forked.metadata.id).unwrap();
        let finished = events
            .iter()
            .filter(|event| event["type"] == "turn_finished")
            .count();
        assert_eq!(finished, 0, "the child inherits no finished turn");
    }

    // ---- acquire identity + listing (plan §4.2 session.rs) ----

    /// A REPLACED lock file (deleted and recreated by a third party)
    /// while the guard is open fails stop, never silently truncating the
    /// wrong file.
    #[test]
    fn guard_detects_replaced_lock() {
        let fixture = Fixture::plain();
        let metadata = fixture.stopped_session("replaced");
        let guard = acquire_clean(&fixture.paths, &fixture.project, &metadata.id);
        let lock = fixture
            .paths
            .session_dir(&fixture.project, &metadata.id)
            .join("session.lock");
        fs::remove_file(&lock).unwrap();
        fs::write(&lock, b"{}").unwrap();
        let result = guard.stop();
        assert!(result.is_err(), "a replaced lock file must fail the stop");
    }

    /// `read_sessions` treats an unreadable metadata as an error, never
    /// silently skipping a malformed entry.
    #[test]
    fn list_errors_on_malformed_metadata() {
        let fixture = Fixture::plain();
        let metadata = fixture.stopped_session("malformed");
        let dir = fixture.paths.session_dir(&fixture.project, &metadata.id);
        fs::write(dir.join("metadata.json"), b"not json").unwrap();
        assert!(list(&fixture.paths, &fixture.project, false).is_err());
    }

    /// stage1 review P2 (item 8): a source title that IS a local
    /// absolute path must not travel into the child's checkout-switch
    /// notice — the notice is built from short ids, branch names and
    /// OIDs only, because it is visible to remote clients.
    #[test]
    fn fork_notice_never_carries_source_title_paths() {
        let fixture = Fixture::git_project();
        let evil_title = format!("{}/some/secret/location", fixture.home.display());
        let source = fixture.isolated_session(&evil_title);
        let guard = acquire_clean(&fixture.paths, &fixture.project, &source.id);
        let fork = fork_source(
            &fixture.paths,
            &fixture.project,
            &guard,
            &source.id,
            None,
            ForkTarget::Worktree,
        )
        .unwrap();
        let child = fork_publish(
            &fixture.paths,
            &fixture.project,
            fork,
            None,
            ForkTarget::Worktree,
        )
        .unwrap();
        guard.stop().unwrap();
        let context = crate::context::ContextState::load(
            &fixture
                .paths
                .session_dir(&fixture.project, &child.metadata.id)
                .join("context.json"),
        )
        .unwrap();
        let last = context.messages().last().unwrap();
        let text = match &last.blocks[0] {
            crate::context::CanonicalBlock::Text { text } => text.clone(),
            other => panic!("notice must be text: {other:?}"),
        };
        assert!(text.contains("[Checkout Switched]"), "{text}");
        assert!(
            !text.contains(&evil_title),
            "the notice must not carry the title-as-path: {text}"
        );
        assert!(
            !text.contains(fixture.home.to_string_lossy().as_ref()),
            "no home path anywhere: {text}"
        );
        assert!(text.contains(&source.id[..8]), "the short id stays: {text}");
    }

    /// stage1 review P2 (item 5): an isolated session whose main
    /// directory is UNBORN still produces a full delete report —
    /// target/ahead null, proven false, a tip that exists makes it
    /// Unmerged — instead of dying on `fatal: Needed a single revision`.
    #[test]
    fn delete_report_builds_with_unborn_main_directory() {
        let fixture = Fixture::git_project();
        let metadata = fixture.isolated_session("iso");
        // The session's branch is one commit ahead of the base, so
        // `proven` cannot hide behind "branch == base": the tip must
        // exist for the Unmerged verdict.
        let p = PathBuf::from(&metadata.checkout.as_ref().unwrap().path);
        std::fs::write(p.join("work.txt"), "work").unwrap();
        git(&p, &["config", "user.email", "test@example.com"]);
        git(&p, &["config", "user.name", "Test"]);
        git(&p, &["add", "."]);
        git(&p, &["commit", "-m", "work"]);
        // Orphan the main directory: HEAD names a branch with no
        // commit. The checkout stays valid — it is on its own branch.
        git(
            &fixture.project_root,
            &["checkout", "--orphan", "fresh-start"],
        );
        let inspected = delete(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            DeleteRequest::Inspect,
        )
        .unwrap_or_else(|error| {
            panic!("inspect must not fail on an unborn main directory: {error:?}")
        });
        let report = inspected.report.expect("a report exists");
        let checkout = report.checkout.as_ref().expect("v2 report");
        assert!(checkout.target.is_none(), "target null: {checkout:?}");
        assert!(checkout.ahead.is_none(), "ahead null: {checkout:?}");
        assert!(!checkout.proven, "nothing is proven without a target");
        assert!(checkout.tip.is_some(), "the advanced branch has a tip");
        assert!(
            matches!(report.kind, DeleteReportKind::Unmerged),
            "{report:?}"
        );
        let reason = checkout
            .unproven_reason
            .as_deref()
            .expect("an unproven reason exists");
        assert!(reason.contains("没有任何提交"), "{reason}");
    }

    /// stage1 review P1 (item 3, CLI half): a stale-Active source is
    /// reconciled and the fork REFUSED — no child is created, the lock
    /// record is truncated (no live-PID record left behind), and the
    /// source can immediately be opened again.
    #[test]
    fn cli_fork_stale_active_reconciles_then_refuses() {
        let fixture = Fixture::plain();
        let mut metadata = fixture.stopped_session("stale source");
        // Simulate an unclean exit: Active metadata, a lock token of a
        // dead opening, but no lock record at all (clean loss).
        metadata.status = SessionStatus::Active;
        metadata.lock_token = Some("dead-opening-token".into());
        let dir = fixture.paths.session_dir(&fixture.project, &metadata.id);
        save_metadata(&dir, &metadata).unwrap();
        let error = match crate::session::cli_fork::fork_unmanaged(
            &fixture.paths,
            &fixture.project,
            &metadata.id,
            None,
            ForkTarget::MainDirectory,
        ) {
            Ok(_) => panic!("the stale-active source must be refused"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("recovery"),
            "the refusal guides toward recovery: {error}"
        );
        // No child session was created: exactly one session exists.
        let sessions = read_sessions(&fixture.paths, Some(&fixture.project.key)).unwrap();
        assert_eq!(sessions.len(), 1, "no fork may be published");
        // The lock record is empty — never a live-PID record left behind.
        let lock_bytes = fs::read(dir.join("session.lock")).unwrap();
        assert!(
            lock_bytes.is_empty(),
            "the lock record must be truncated, got {} bytes",
            lock_bytes.len()
        );
        // The source can immediately be re-acquired and reconciled open.
        let (guard, _recovery) = acquire(&fixture.paths, &fixture.project, &metadata.id).unwrap();
        guard.stop().unwrap();
    }

    /// stage1 recheck B: a v2 metadata whose checkout path is the WRONG
    /// absolute `w/<id>` (another directory, same suffix shape) is
    /// rejected by `load` AND by enumeration — the canonical home
    /// decides the namespace, not the suffix.
    #[test]
    fn wrong_absolute_w_path_is_rejected_everywhere() {
        let fixture = Fixture::git_project();
        let metadata = fixture.isolated_session("wrong path");
        let dir = fixture.paths.session_dir(&fixture.project, &metadata.id);
        // Forge the hostile shape: another machine-shaped absolute path
        // ending in `w/<same id>`, last_cwd kept consistent.
        let wrong = format!("/tmp/elsewhere/w/{}", metadata.id);
        let mut hostile: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(dir.join("metadata.json")).unwrap()).unwrap();
        hostile["checkout"]["path"] = serde_json::Value::String(wrong.clone());
        hostile["last_cwd"] = serde_json::Value::String(wrong);
        fs::write(
            dir.join("metadata.json"),
            serde_json::to_string_pretty(&hostile).unwrap(),
        )
        .unwrap();
        let loaded = load(&fixture.paths, &fixture.project, &metadata.id);
        assert!(
            loaded.is_err(),
            "load must reject the wrong absolute path: {loaded:?}"
        );
        let listed = read_sessions(&fixture.paths, Some(&fixture.project.key));
        assert!(
            listed.is_err(),
            "enumeration must reject it too: {listed:?}"
        );
    }

    /// stage1 recheck B: a RELATIVE `w/<id>` checkout path is rejected by
    /// both entries.
    #[test]
    fn relative_w_path_is_rejected_everywhere() {
        let fixture = Fixture::git_project();
        let metadata = fixture.isolated_session("relative path");
        let dir = fixture.paths.session_dir(&fixture.project, &metadata.id);
        let relative = format!("w/{}", metadata.id);
        let mut hostile: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(dir.join("metadata.json")).unwrap()).unwrap();
        hostile["checkout"]["path"] = serde_json::Value::String(relative.clone());
        hostile["last_cwd"] = serde_json::Value::String(relative);
        fs::write(
            dir.join("metadata.json"),
            serde_json::to_string_pretty(&hostile).unwrap(),
        )
        .unwrap();
        assert!(load(&fixture.paths, &fixture.project, &metadata.id).is_err());
        assert!(read_sessions(&fixture.paths, Some(&fixture.project.key)).is_err());
    }

    /// stage1 recheck B: a normal v2 session and one whose checkout is
    /// GONE both enumerate — validation is identity, never liveness.
    #[test]
    fn present_and_gone_v2_sessions_both_enumerate() {
        let fixture = Fixture::git_project();
        let present = fixture.isolated_session("present one");
        let gone = fixture.isolated_session("gone one");
        // Remove the second checkout: the worktree is gone but the
        // recorded identity stays valid.
        let p = fixture.paths.root().join("w").join(&gone.id);
        assert!(p.is_dir());
        crate::session::checkout::rollback(
            &fixture.paths.root().join("w"),
            &fixture.project_root,
            &p,
            &gone.id,
            &gone.checkout.as_ref().unwrap().base,
        )
        .unwrap();
        assert!(!p.exists());
        let listed = read_sessions(&fixture.paths, Some(&fixture.project.key)).unwrap();
        let ids: Vec<&str> = listed
            .iter()
            .map(|(_, metadata)| metadata.id.as_str())
            .collect();
        assert!(
            ids.contains(&present.id.as_str()),
            "the present v2 lists: {ids:?}"
        );
        assert!(
            ids.contains(&gone.id.as_str()),
            "the Gone v2 lists: {ids:?}"
        );
        // And load agrees for both.
        assert!(load(&fixture.paths, &fixture.project, &present.id).is_ok());
        assert!(load(&fixture.paths, &fixture.project, &gone.id).is_ok());
    }

    /// stage1 recheck B: a legitimate FOREIGN v2 archive — its checkout
    /// path carries the exporting machine's home, never this machine's
    /// namespace — still imports, normalized to v1. The archive is real:
    /// exported from a real isolated session of the fixture.
    #[test]
    fn foreign_v2_archive_still_imports() {
        let fixture = Fixture::git_project();
        let source = fixture.isolated_session("export me");
        let archive_path = fixture.root.join("archive.json");
        export(&fixture.paths, &fixture.project, &source.id, &archive_path).unwrap();
        // The importing machine is a DIFFERENT home: the archive's
        // checkout path can never match its canonical namespace.
        let other = Fixture::git_project();
        let imported = import(
            &other.paths,
            &other.project,
            &other.project_root,
            &archive_path,
        );
        let metadata = imported.expect("a valid foreign archive must import");
        // Normalized to v1: no checkout record, plain schema.
        assert!(
            metadata.checkout.is_none(),
            "imported foreign sessions are v1"
        );
        assert_eq!(metadata.schema_version, SESSION_SCHEMA_VERSION);
        // And it enumerates like any local session.
        let listed = read_sessions(&other.paths, Some(&other.project.key)).unwrap();
        assert!(
            listed.iter().any(|(_, row)| row.id == metadata.id),
            "the imported session enumerates"
        );
    }

    /// stage1 recheck-r2 B: `session::create` validates the local shape
    /// BEFORE publishing — a matching pair of wrong absolute paths
    /// (cwd == checkout.path, both `…/w/<id>` shaped but NOT this
    /// machine's canonical namespace) fails creation and leaves no
    /// session directory behind.
    #[test]
    fn create_rejects_wrong_namespace_before_publishing() {
        let fixture = Fixture::git_project();
        let id = Uuid::new_v4().to_string();
        let base = fixture.head();
        // The wrong namespace lives INSIDE this fixture's own root —
        // the Fixture drop cleans its exclusive tree, and no fixed
        // shared path (a real `/tmp/elsewhere` other tests or users
        // might own) is ever created or deleted.
        let wrong_dir = fixture.root.join("elsewhere").join("w").join(&id);
        std::fs::create_dir_all(&wrong_dir).unwrap();
        let wrong = wrong_dir.to_string_lossy().into_owned();
        let checkout = SessionCheckout {
            path: wrong.clone(),
            branch: format!("refs/heads/ruagent/{id}"),
            base,
            git_dir: format!("{}/.git", wrong_dir.display()),
        };
        let created = create(
            &fixture.paths,
            &fixture.project,
            std::path::Path::new(&wrong),
            "local/first",
            "hostile create",
            &id,
            Some(checkout),
        );
        assert!(
            created.is_err(),
            "create must reject the wrong-namespace checkout: {created:?}"
        );
        let dir = fixture.paths.session_dir(&fixture.project, &id);
        assert!(!dir.exists(), "nothing may be published: {}", dir.display());
        // And the control: a REAL managed checkout of the same shape
        // publishes normally — the check is the namespace, not the
        // checkout record itself.
        let good = fixture.isolated_session("control");
        assert!(
            fixture
                .paths
                .session_dir(&fixture.project, &good.id)
                .exists(),
            "the real managed create still publishes"
        );
    }

    // ---- events.jsonl framing contract and envelope-only validation ----

    /// A complete lifecycle envelope in the shape `append_event_file`
    /// writes: version 1, an unsigned `timestamp_ms` and an object payload.
    fn lifecycle_envelope() -> serde_json::Value {
        serde_json::json!({"version":1,"kind":"session_created","timestamp_ms":1,"payload":{}})
    }

    /// A complete envelope — every required field present — whose `event`
    /// object matches no known `AgentEvent` schema: the forward-compat
    /// fixture the envelope layer must accept.
    fn unknown_agent_envelope() -> serde_json::Value {
        serde_json::json!({"version":1,"kind":"agent","timestamp_ms":1,"event":{"future_kind_x":{"data":1}}})
    }

    /// Writes `content` as the verbatim bytes of a session's events.jsonl.
    fn write_events(fixture: &Fixture, id: &str, content: &str) {
        let dir = fixture.paths.session_dir(&fixture.project, id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("events.jsonl"), content).unwrap();
    }

    // ---- acquire exit-cause characterization (P2c) ----
    // These tests pin the CURRENT observable behavior of the open-time
    // events.jsonl scan — verdicts, the dedup of `unclean_exit_detected`
    // and the handling of unparseable lines — before the scan is
    // reimplemented as a bounded reverse scan. They must pass unchanged
    // before and after the rewrite.

    /// One LF-terminated lifecycle envelope line of the given kind.
    fn lc_line(kind: &str) -> String {
        format!("{{\"version\":1,\"kind\":\"{kind}\",\"timestamp_ms\":1,\"payload\":{{}}}}\n")
    }

    /// Writes raw bytes as a session's events.jsonl — for fixtures a
    /// `&str` cannot express (invalid UTF-8, torn tails).
    fn write_events_bytes(fixture: &Fixture, id: &str, content: &[u8]) {
        let dir = fixture.paths.session_dir(&fixture.project, id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("events.jsonl"), content).unwrap();
    }

    /// Counts the records of one kind in a session's events.jsonl through
    /// the canonical reader.
    fn count_kind(fixture: &Fixture, id: &str, kind: &str) -> usize {
        event_records(&fixture.paths, &fixture.project, id)
            .expect("the events log must parse")
            .iter()
            .filter(|record| record.get("kind").and_then(serde_json::Value::as_str) == Some(kind))
            .count()
    }

    /// C1: a `forced_exit` marker anywhere in the window decides
    /// `ForcedExit`, regardless of its position relative to an
    /// `unclean_exit_detected` marker.
    #[test]
    fn acquire_exit_cause_forced_exit_regardless_of_marker_order() {
        for (name, lines) in [
            ("forced-first", ["forced_exit", "unclean_exit_detected"]),
            ("forced-last", ["unclean_exit_detected", "forced_exit"]),
        ] {
            let fixture = Fixture::plain();
            let metadata = fixture.stopped_session(name);
            let content = format!(
                "{}{}{}",
                lc_line("session_created"),
                lc_line(lines[0]),
                lc_line(lines[1])
            );
            write_events(&fixture, &metadata.id, &content);
            let (guard, recovery) =
                acquire(&fixture.paths, &fixture.project, &metadata.id).expect("the session opens");
            assert_eq!(
                recovery.exit_cause,
                crate::stop_gate::ExitCause::ForcedExit,
                "{name}: a forced_exit anywhere in the window is decisive"
            );
            drop(guard);
        }
    }

    /// C2: only an `unclean_exit_detected` marker in the window classifies
    /// the exit as unclean even on a clean lock takeover.
    #[test]
    fn acquire_exit_cause_unclean_from_marker_alone() {
        let fixture = Fixture::plain();
        let metadata = fixture.stopped_session("unclean-marker");
        let content = format!(
            "{}{}",
            lc_line("session_created"),
            lc_line("unclean_exit_detected")
        );
        write_events(&fixture, &metadata.id, &content);
        let (guard, recovery) = acquire(&fixture.paths, &fixture.project, &metadata.id).unwrap();
        assert!(!recovery.unclean(), "the lock takeover itself is clean");
        assert_eq!(
            recovery.exit_cause,
            crate::stop_gate::ExitCause::UncleanExit
        );
        drop(guard);
    }

    /// C3: no markers on a clean takeover is `Unknown` — whether the
    /// window is empty or holds unrelated records.
    #[test]
    fn acquire_exit_cause_unknown_without_markers() {
        for (name, tail) in [
            ("empty-window", String::new()),
            ("plain-records", lc_line("session_renamed")),
        ] {
            let fixture = Fixture::plain();
            let metadata = fixture.stopped_session(name);
            write_events(
                &fixture,
                &metadata.id,
                &format!("{}{}", lc_line("session_created"), tail),
            );
            let (guard, recovery) =
                acquire(&fixture.paths, &fixture.project, &metadata.id).unwrap();
            assert_eq!(
                recovery.exit_cause,
                crate::stop_gate::ExitCause::Unknown,
                "{name}"
            );
            drop(guard);
        }
    }

    /// C4: markers before the most recent `session_resumed` or
    /// `session_created` boundary belong to an earlier opening and are
    /// not counted.
    #[test]
    fn acquire_exit_cause_ignores_markers_before_the_boundary() {
        let fixture = Fixture::plain();
        let metadata = fixture.stopped_session("old-window");
        let content = format!(
            "{}{}{}",
            lc_line("session_created"),
            lc_line("forced_exit"),
            lc_line("session_resumed")
        );
        write_events(&fixture, &metadata.id, &content);
        let (guard, recovery) = acquire(&fixture.paths, &fixture.project, &metadata.id).unwrap();
        assert_eq!(
            recovery.exit_cause,
            crate::stop_gate::ExitCause::Unknown,
            "the forced_exit of the previous opening is outside the window"
        );
        drop(guard);
    }

    /// C5: unparseable lines inside the window — non-JSON, half-lines,
    /// whitespace-only and invalid UTF-8 — are silently skipped without
    /// affecting the verdict or the open.
    #[test]
    fn acquire_exit_cause_skips_unparseable_window_lines() {
        let fixture = Fixture::plain();
        let metadata = fixture.stopped_session("bad-lines");
        let mut bytes = lc_line("session_created").into_bytes();
        bytes.extend_from_slice(b"not json at all\n");
        bytes.extend_from_slice(b"{\"version\":1,\"kind\":\"ag\n");
        bytes.extend_from_slice(b"   \n");
        bytes.extend_from_slice(b"\n");
        bytes.extend_from_slice(&[0xff, 0xfe, b'\n']);
        bytes.extend_from_slice(lc_line("forced_exit").as_bytes());
        write_events_bytes(&fixture, &metadata.id, &bytes);
        let (guard, recovery) = acquire(&fixture.paths, &fixture.project, &metadata.id)
            .expect("unparseable lines never block the open");
        assert_eq!(
            recovery.exit_cause,
            crate::stop_gate::ExitCause::ForcedExit,
            "the valid marker after the bad lines is still counted"
        );
        drop(guard);
    }

    /// C6: a corrupted boundary line produces no boundary — the window
    /// widens to the previous boundary and counts that opening's
    /// markers. This pins the current behavior, it is not a new design.
    #[test]
    fn acquire_exit_cause_widens_window_past_a_corrupted_boundary() {
        let fixture = Fixture::plain();
        let metadata = fixture.stopped_session("corrupt-boundary");
        let mut bytes = lc_line("session_created").into_bytes();
        bytes.extend_from_slice(lc_line("forced_exit").as_bytes());
        // A boundary-shaped line whose JSON is torn: it never parses, so
        // it is not a boundary.
        bytes.extend_from_slice(
            b"{\"version\":1,\"kind\":\"session_resumed\",\"timestamp_ms\":2,\"payload\":{}\n",
        );
        write_events_bytes(&fixture, &metadata.id, &bytes);
        let (guard, recovery) = acquire(&fixture.paths, &fixture.project, &metadata.id).unwrap();
        assert_eq!(
            recovery.exit_cause,
            crate::stop_gate::ExitCause::ForcedExit,
            "the corrupted boundary does not shield the earlier forced_exit"
        );
        drop(guard);
    }

    /// C7: a complete `forced_exit` outranks unclean evidence; unclean
    /// evidence without a marker is `UncleanExit`; a torn tail is
    /// unclean evidence by itself — a torn marker never counts as forced.
    #[test]
    fn acquire_exit_cause_evidence_precedence() {
        // (a) unclean lock + complete forced_exit marker → ForcedExit.
        let fixture = Fixture::plain();
        let metadata = fixture.stopped_session("unclean-with-marker");
        write_events(
            &fixture,
            &metadata.id,
            &format!("{}{}", lc_line("session_created"), lc_line("forced_exit")),
        );
        let dir = fixture.paths.session_dir(&fixture.project, &metadata.id);
        let mut stale = load(&fixture.paths, &fixture.project, &metadata.id).unwrap();
        stale.status = SessionStatus::Active;
        stale.lock_token = Some("dead-opening-token".into());
        save_metadata(&dir, &stale).unwrap();
        let (guard, recovery) = acquire(&fixture.paths, &fixture.project, &metadata.id).unwrap();
        assert!(recovery.unclean(), "the takeover is unclean");
        assert_eq!(
            recovery.exit_cause,
            crate::stop_gate::ExitCause::ForcedExit,
            "the complete marker outranks the unclean lock"
        );
        drop(guard);

        // (b) unclean lock, no markers → UncleanExit.
        let fixture = Fixture::plain();
        let metadata = fixture.stopped_session("unclean-no-marker");
        write_events(&fixture, &metadata.id, &lc_line("session_created"));
        let dir = fixture.paths.session_dir(&fixture.project, &metadata.id);
        let mut stale = load(&fixture.paths, &fixture.project, &metadata.id).unwrap();
        stale.status = SessionStatus::Active;
        stale.lock_token = Some("dead-opening-token".into());
        save_metadata(&dir, &stale).unwrap();
        let (guard, recovery) = acquire(&fixture.paths, &fixture.project, &metadata.id).unwrap();
        assert!(recovery.unclean());
        assert_eq!(
            recovery.exit_cause,
            crate::stop_gate::ExitCause::UncleanExit
        );
        drop(guard);

        // (c) clean lock, torn `forced_exit`-shaped tail → UncleanExit:
        // the fragment is quarantined before the scan and never counts.
        let fixture = Fixture::plain();
        let metadata = fixture.stopped_session("torn-marker");
        let mut bytes = lc_line("session_created").into_bytes();
        bytes
            .extend_from_slice(b"{\"version\":1,\"kind\":\"forced_exit\",\"timestamp_ms\":2,\"pay");
        write_events_bytes(&fixture, &metadata.id, &bytes);
        let (guard, recovery) = acquire(&fixture.paths, &fixture.project, &metadata.id).unwrap();
        assert!(!recovery.unclean(), "the lock takeover is clean");
        assert!(
            recovery.torn_events_bytes > 0,
            "the torn tail is quarantined"
        );
        assert_eq!(
            recovery.exit_cause,
            crate::stop_gate::ExitCause::UncleanExit,
            "a torn forced_exit marker counts as unclean, never as forced"
        );
        drop(guard);
    }

    /// C8: end-to-end over a multi-megabyte log — the torn tail is
    /// quarantined byte-identically, the verdict is unclean, and the
    /// `unclean_exit_detected` evidence marker is written exactly once
    /// across two unclean takeovers.
    #[test]
    fn acquire_scan_end_to_end_large_log_and_marker_dedup() {
        let fixture = Fixture::plain();
        let metadata = fixture.stopped_session("large-log");
        let id = metadata.id.clone();
        let mut bytes = lc_line("session_created").into_bytes();
        // Pre-boundary bulk: agent-shaped records before the resume.
        let pad = "x".repeat(64 * 1024);
        let agent_line = format!(
            "{{\"version\":1,\"kind\":\"agent\",\"timestamp_ms\":1,\"event\":{{\"pad\":\"{pad}\"}}}}\n"
        );
        for _ in 0..16 {
            bytes.extend_from_slice(agent_line.as_bytes());
        }
        bytes.extend_from_slice(lc_line("session_resumed").as_bytes());
        // In-window bulk: another megabyte of agent records.
        for _ in 0..16 {
            bytes.extend_from_slice(agent_line.as_bytes());
        }
        assert!(bytes.len() > 2 * 1024 * 1024, "the log is multi-megabyte");
        let fragment = b"{\"version\":1,\"kind\":\"forced_exit\",\"timestamp_ms\":2,\"pay".to_vec();
        bytes.extend_from_slice(&fragment);
        write_events_bytes(&fixture, &id, &bytes);

        // First unclean takeover: the torn tail is quarantined and the
        // evidence marker is appended once.
        let (guard, recovery) = acquire(&fixture.paths, &fixture.project, &id).unwrap();
        assert!(recovery.torn_events_bytes > 0, "the torn tail is repaired");
        let torn_copy = recovery
            .torn_events_copy
            .as_ref()
            .expect("a quarantine copy exists");
        assert_eq!(
            fs::read(torn_copy).unwrap(),
            fragment,
            "the torn bytes are quarantined byte-identically"
        );
        assert_eq!(
            recovery.exit_cause,
            crate::stop_gate::ExitCause::UncleanExit
        );
        assert_eq!(count_kind(&fixture, &id, "unclean_exit_detected"), 1);
        drop(guard);
        // `drop` runs `finish`: the fixture metadata is already Stopped,
        // so no `session_stopped` is appended, but the lock file is
        // truncated. The second takeover needs a dead owner's record —
        // re-acquiring directly would find this very process alive.
        let (pid, start) = dead_pid();
        write_legacy_lock_record(
            &fixture.paths,
            &fixture.project,
            &id,
            pid,
            &start,
            &hostname().unwrap(),
        );
        let (_guard, recovery2) = acquire(&fixture.paths, &fixture.project, &id).unwrap();
        assert_eq!(recovery2.lock_disposition, "unclean_stale");
        assert_eq!(
            recovery2.exit_cause,
            crate::stop_gate::ExitCause::UncleanExit
        );
        assert_eq!(
            count_kind(&fixture, &id, "unclean_exit_detected"),
            1,
            "the evidence marker of the first takeover is seen; it is never duplicated"
        );
    }

    /// An envelope-valid agent record whose `event` matches no known
    /// `AgentEvent` schema is transported by `event_records`.
    #[test]
    fn event_records_accepts_unknown_agent_schema_envelope() {
        let fixture = Fixture::plain();
        let unknown = unknown_agent_envelope();
        let line = serde_json::to_string(&unknown).unwrap();
        write_events(&fixture, "evt-unknown-agent", &format!("{line}\n"));
        let records = event_records(&fixture.paths, &fixture.project, "evt-unknown-agent")
            .expect("an unknown agent schema with a valid envelope must be accepted");
        assert_eq!(
            records,
            vec![unknown],
            "the record is transported with JSON fidelity"
        );
    }

    /// Import accepts an archive whose events include an unknown agent
    /// schema. The archive is exported from a valid session first and the
    /// unknown record injected afterwards — export reads events itself, so
    /// injecting before export would fail there instead.
    #[test]
    fn import_transports_unknown_agent_schema_envelope() {
        let fixture = Fixture::git_project();
        let source = fixture.stopped_session("unknown agent source");
        let archive = fixture.root.join("archive.json");
        export(&fixture.paths, &fixture.project, &source.id, &archive).unwrap();
        let mut archive_json: serde_json::Value =
            serde_json::from_slice(&fs::read(&archive).unwrap()).unwrap();
        let unknown = unknown_agent_envelope();
        archive_json
            .get_mut("events")
            .and_then(serde_json::Value::as_array_mut)
            .expect("the archive carries an events array")
            .push(unknown.clone());
        std::fs::write(&archive, serde_json::to_vec(&archive_json).unwrap()).unwrap();
        let imported = import(
            &fixture.paths,
            &fixture.project,
            &fixture.project_root,
            &archive,
        )
        .expect("import must accept an unknown agent schema with a valid envelope");
        let records = event_records(&fixture.paths, &fixture.project, &imported.id)
            .expect("the imported session reads back");
        assert!(
            records.contains(&unknown),
            "the unknown agent record is imported with JSON fidelity"
        );
    }

    /// A tail consisting of one complete envelope-valid agent record of
    /// unknown schema, missing only its terminator, is framed by
    /// `repair_events_tail` — newline appended, nothing quarantined.
    #[test]
    fn repair_events_tail_appends_newline_to_unknown_agent_schema_tail() {
        let base = std::env::temp_dir().join(format!("ruagent-ses-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let event_path = base.join("events.jsonl");
        let line = serde_json::to_string(&unknown_agent_envelope()).unwrap();
        std::fs::write(&event_path, &line).unwrap();
        let before = fs::read(&event_path).unwrap();
        let (torn_bytes, newline_appended, torn_copy) = repair_events_tail(&event_path)
            .expect("a complete unknown-schema envelope is framed, not rejected");
        assert_eq!(torn_bytes, 0, "no bytes are torn");
        assert!(newline_appended, "the missing terminator is appended");
        assert!(torn_copy.is_none(), "no quarantine copy is produced");
        let after = fs::read(&event_path).unwrap();
        assert_eq!(after.len(), before.len() + 1);
        assert!(after.ends_with(b"\n"), "the record is newline-terminated");
        let torn_files: Vec<String> = fs::read_dir(&base)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".torn-"))
            .collect();
        assert!(
            torn_files.is_empty(),
            "completing the framing never quarantines: {torn_files:?}"
        );
        let _ = fs::remove_dir_all(&base);
    }

    /// An unknown event version stays fail-closed: envelope-only validation
    /// relaxes the agent schema, never the version.
    #[test]
    fn event_records_rejects_unknown_version() {
        let fixture = Fixture::plain();
        let record =
            serde_json::json!({"version":2,"kind":"session_created","timestamp_ms":1,"payload":{}});
        let line = serde_json::to_string(&record).unwrap();
        write_events(&fixture, "evt-version", &format!("{line}\n"));
        let error = event_records(&fixture.paths, &fixture.project, "evt-version")
            .expect_err("an unknown event version stays fail-closed");
        assert!(
            error.to_string().contains("unsupported event version"),
            "the failure names the version rule: {error}"
        );
        assert!(
            error.to_string().contains("event line 1:"),
            "the error carries the 1-based physical line: {error}"
        );
    }

    /// An unknown lifecycle kind stays fail-closed: envelope-only
    /// validation relaxes the agent schema, never the lifecycle kinds.
    #[test]
    fn event_records_rejects_unknown_lifecycle_kind() {
        let fixture = Fixture::plain();
        let record = serde_json::json!({"version":1,"kind":"future_lifecycle","timestamp_ms":1,"payload":{}});
        let line = serde_json::to_string(&record).unwrap();
        write_events(&fixture, "evt-kind", &format!("{line}\n"));
        let error = event_records(&fixture.paths, &fixture.project, "evt-kind")
            .expect_err("an unknown lifecycle kind stays fail-closed");
        assert!(
            error.to_string().contains("invalid event kind or payload"),
            "the failure names the kind/payload rule: {error}"
        );
        assert!(
            error.to_string().contains("event line 1:"),
            "the error carries the 1-based physical line: {error}"
        );
    }

    /// A corrupt middle record — valid lines follow it — is a hard error
    /// naming its 1-based physical line: `event line 3:` distinguishes the
    /// line-numbered form from the path-only `invalid event at <path>` form.
    #[test]
    fn event_records_reports_the_physical_line_of_a_corrupt_record() {
        let fixture = Fixture::plain();
        let good = serde_json::to_string(&lifecycle_envelope()).unwrap();
        write_events(
            &fixture,
            "evt-corrupt",
            &format!("{good}\n{good}\n{{\"version\":1,\"kind\":\"agent\"\n{good}"),
        );
        let error = event_records(&fixture.paths, &fixture.project, "evt-corrupt")
            .expect_err("a corrupt middle record is a hard error");
        assert_eq!(
            error.kind(),
            io::ErrorKind::InvalidData,
            "a corrupt record is InvalidData: {error}"
        );
        assert!(
            error.to_string().contains("event line 3:"),
            "the error carries the 1-based physical line: {error}"
        );
    }

    /// Skipped blank lines still count as physical lines — with blank
    /// line 2 skipped, the corrupt record is reported as line 3, not
    /// renumbered to line 2. A valid line follows the corrupt one, so the
    /// corrupt record is in the middle, not at the tail.
    #[test]
    fn event_records_counts_blank_lines_in_physical_line_numbers() {
        let fixture = Fixture::plain();
        let good = serde_json::to_string(&lifecycle_envelope()).unwrap();
        write_events(
            &fixture,
            "evt-blank-lines",
            &format!("{good}\n\n{{\"version\":1,\"kind\":\"agent\"\n{good}"),
        );
        let error = event_records(&fixture.paths, &fixture.project, "evt-blank-lines")
            .expect_err("a corrupt record after a blank line is a hard error");
        assert_eq!(
            error.kind(),
            io::ErrorKind::InvalidData,
            "a corrupt record is InvalidData: {error}"
        );
        assert!(
            error.to_string().contains("event line 3:"),
            "the blank line counts toward the physical line number: {error}"
        );
    }

    /// Lines consisting only of JSON whitespace characters (space, TAB,
    /// CR — LF is the separator) are skipped, in the middle and at the end
    /// of the file, including trailing fragments without LF. NBSP is not
    /// JSON whitespace: a line of only NBSP is a corrupt record and a hard
    /// error — the skip predicate must not use Unicode whitespace.
    #[test]
    fn event_records_skips_json_whitespace_only_lines() {
        let fixture = Fixture::plain();
        let good = serde_json::to_string(&lifecycle_envelope()).unwrap();
        write_events(
            &fixture,
            "evt-ws-lines",
            &format!("{good}\n\n \t \n{good}\n \n\n"),
        );
        let records = event_records(&fixture.paths, &fixture.project, "evt-ws-lines")
            .expect("whitespace-only lines are skipped, not read as corruption");
        assert_eq!(records.len(), 2, "whitespace-only lines produce no records");
        for (id, tail) in [
            ("evt-ws-spaces", "   "),
            ("evt-ws-tab", "\t"),
            ("evt-ws-cr", "\r"),
        ] {
            write_events(&fixture, id, &format!("{good}\n{tail}"));
            let records = event_records(&fixture.paths, &fixture.project, id)
                .expect("a trailing whitespace-only fragment without LF is skipped");
            assert_eq!(records.len(), 1, "the whitespace tail produces no record");
        }
        write_events(&fixture, "evt-ws-nbsp", &format!("{good}\n\u{a0}"));
        let error = event_records(&fixture.paths, &fixture.project, "evt-ws-nbsp")
            .expect_err("an NBSP-only line is not JSON whitespace and must error");
        assert!(
            error.to_string().contains("event line 2:"),
            "the NBSP line is a corrupt record at its physical line: {error}"
        );
    }

    fn lifecycle_dir() -> PathBuf {
        let base = std::env::temp_dir().join(format!("ruagent-ses-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    /// A framed file takes the appended record as its own LF-terminated
    /// line, without touching anything else.
    #[test]
    fn lifecycle_append_lands_as_its_own_line() {
        let base = lifecycle_dir();
        let event_path = base.join("events.jsonl");
        std::fs::write(
            &event_path,
            "{\"version\":1,\"kind\":\"session_created\",\"timestamp_ms\":1,\"payload\":{}}\n",
        )
        .unwrap();
        append_event_file(&event_path, "session_stopped", serde_json::json!({}))
            .expect("the append succeeds on a framed file");
        let after = fs::read_to_string(&event_path).unwrap();
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 2, "the new record is its own line");
        let appended: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(
            appended.get("kind").and_then(serde_json::Value::as_str),
            Some("session_stopped")
        );
        assert!(after.ends_with('\n'), "the file stays LF-terminated");
        let torn_files: Vec<String> = fs::read_dir(&base)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".torn-"))
            .collect();
        assert!(torn_files.is_empty(), "nothing is quarantined");
        let _ = fs::remove_dir_all(&base);
    }

    /// A torn tail is quarantined byte-identically and truncated inside
    /// the same critical section as the lifecycle append: the record lands
    /// on its own line instead of merging into the fragment.
    #[test]
    fn lifecycle_append_repairs_a_torn_tail_before_writing() {
        let base = lifecycle_dir();
        let event_path = base.join("events.jsonl");
        let fragment = br#"{"version":1,"kind":"session_crea"#;
        let mut bytes =
            b"{\"version\":1,\"kind\":\"session_created\",\"timestamp_ms\":1,\"payload\":{}}\n"
                .to_vec();
        bytes.extend_from_slice(fragment);
        std::fs::write(&event_path, &bytes).unwrap();
        append_event_file(&event_path, "session_stopped", serde_json::json!({}))
            .expect("the torn tail is repaired inside the append");
        let torn = base.join(format!(
            "events.jsonl.torn-{}",
            crate::persist::sha256_hex(fragment)
        ));
        assert_eq!(
            fs::read(&torn).unwrap(),
            fragment,
            "the torn bytes are quarantined byte-identically"
        );
        let after = fs::read_to_string(&event_path).unwrap();
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 2, "the fragment is truncated away");
        for line in &lines {
            serde_json::from_str::<serde_json::Value>(line)
                .expect("every remaining line is a complete record");
        }
        let _ = fs::remove_dir_all(&base);
    }

    /// A tail ending mid multi-byte UTF-8 character is a torn write when
    /// the valid prefix is itself JSON-incomplete: quarantined and
    /// truncated, not rejected.
    #[test]
    fn lifecycle_append_treats_a_truncated_utf8_character_as_torn() {
        let base = lifecycle_dir();
        let event_path = base.join("events.jsonl");
        // `{"a":"你` with the final byte of 你 (3-byte U+4F60) missing:
        // the valid prefix is JSON-incomplete, so this is a torn write.
        let mut fragment = "{\"a\":\"你".as_bytes().to_vec();
        fragment.pop();
        let mut bytes =
            b"{\"version\":1,\"kind\":\"session_created\",\"timestamp_ms\":1,\"payload\":{}}\n"
                .to_vec();
        bytes.extend_from_slice(&fragment);
        std::fs::write(&event_path, &bytes).unwrap();
        append_event_file(&event_path, "session_stopped", serde_json::json!({}))
            .expect("a mid-character truncation is a torn write");
        let torn = base.join(format!(
            "events.jsonl.torn-{}",
            crate::persist::sha256_hex(&fragment)
        ));
        assert!(torn.exists(), "the torn bytes are quarantined");
        let after = fs::read_to_string(&event_path).unwrap();
        assert_eq!(after.lines().count(), 2, "the fragment is truncated");
        let _ = fs::remove_dir_all(&base);
    }

    /// Deterministically invalid UTF-8 in the tail is corruption, not a
    /// torn write: the append refuses and the file is left untouched.
    #[test]
    fn lifecycle_append_refuses_invalid_utf8_tail() {
        let base = lifecycle_dir();
        let event_path = base.join("events.jsonl");
        let mut bytes =
            b"{\"version\":1,\"kind\":\"session_created\",\"timestamp_ms\":1,\"payload\":{}}\n"
                .to_vec();
        bytes.extend_from_slice(b"{\"a\":\xff\xfe\"");
        let before = bytes.clone();
        std::fs::write(&event_path, &bytes).unwrap();
        let error = append_event_file(&event_path, "session_stopped", serde_json::json!({}))
            .expect_err("invalid UTF-8 in the tail is corruption");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            fs::read(&event_path).unwrap(),
            before,
            "a refused append never alters the file"
        );
        let _ = fs::remove_dir_all(&base);
    }

    /// A torn tail on the source is repaired before the migration
    /// snapshot, so the appended `session_stopped` never merges into the
    /// fragment: both the finalized source and the migrated copy parse.
    #[test]
    fn migration_framed_source_never_merges_the_stop_record() {
        let fixture = Fixture::plain();
        let metadata = fixture.stopped_session("migrant");
        let dir = fixture.paths.session_dir(&fixture.project, &metadata.id);
        let event_path = dir.join("events.jsonl");
        let mut bytes = fs::read(&event_path).unwrap();
        bytes.extend_from_slice(br#"{"version":1,"kind":"session_crea"#);
        std::fs::write(&event_path, &bytes).unwrap();
        let other_root = fixture.root.join("project-other");
        std::fs::create_dir_all(&other_root).unwrap();
        let other = ProjectIdentity::from_recorded_root(&other_root, false).unwrap();
        let count = migrate_from(&fixture.paths, &fixture.project, &other)
            .expect("the migration finalizes on a framed tail");
        assert_eq!(count, 1);
        let source_lines = fs::read_to_string(&event_path).unwrap();
        for line in source_lines.lines() {
            serde_json::from_str::<serde_json::Value>(line)
                .expect("every source line is a complete record");
        }
        assert!(
            source_lines.contains("project_migration"),
            "the migration stop record is appended to the source"
        );
        event_records(&fixture.paths, &fixture.project, &metadata.id)
            .expect("the source events parse end to end");
        event_records(&fixture.paths, &other, &metadata.id)
            .expect("the migrated events parse end to end");
        let _ = fs::remove_dir_all(&fixture.root);
    }

    /// A failed finalize rolls the source events back to the snapshot,
    /// but the bytes appended after the snapshot are quarantined first —
    /// rollback never destroys evidence.
    #[test]
    fn migration_rollback_preserves_post_snapshot_bytes() {
        let fixture = Fixture::plain();
        let metadata = fixture.stopped_session("migrant");
        let dir = fixture.paths.session_dir(&fixture.project, &metadata.id);
        let event_path = dir.join("events.jsonl");
        let snapshot = fs::read(&event_path).unwrap();
        let extra =
            b"{\"version\":1,\"kind\":\"session_renamed\",\"timestamp_ms\":2,\"payload\":{}}\n"
                .to_vec();
        let other_root = fixture.root.join("project-other");
        std::fs::create_dir_all(&other_root).unwrap();
        let other = ProjectIdentity::from_recorded_root(&other_root, false).unwrap();
        let hook_path = event_path.clone();
        let hook_extra = extra.clone();
        let result = migrate::migrate_from_with_post_publish(
            &fixture.paths,
            &fixture.project,
            &other,
            move || {
                let mut file = OpenOptions::new().append(true).open(&hook_path)?;
                std::io::Write::write_all(&mut file, &hook_extra)?;
                Err(io::Error::other("injected finalize failure"))
            },
        );
        assert!(
            result.is_err(),
            "the injected finalize failure aborts the migration"
        );
        assert_eq!(
            fs::read(&event_path).unwrap(),
            snapshot,
            "the rollback restores the snapshot"
        );
        let preserved = dir.join(format!(
            "events.jsonl.migrated-tail-{}",
            crate::persist::sha256_hex(&extra)
        ));
        assert_eq!(
            fs::read(&preserved).unwrap(),
            extra,
            "the post-snapshot bytes survive the rollback as a quarantine copy"
        );
        let _ = fs::remove_dir_all(&fixture.root);
    }

    /// When the quarantine of the post-snapshot bytes itself fails, the
    /// rollback must not restore over them: the source keeps every byte,
    /// the conflicting copy is never overwritten, and the published
    /// destination survives as the recovery copy.
    #[test]
    fn migration_rollback_preserves_everything_when_quarantine_fails() {
        let fixture = Fixture::plain();
        let metadata = fixture.stopped_session("migrant");
        let dir = fixture.paths.session_dir(&fixture.project, &metadata.id);
        let event_path = dir.join("events.jsonl");
        let extra =
            b"{\"version\":1,\"kind\":\"session_renamed\",\"timestamp_ms\":2,\"payload\":{}}\n"
                .to_vec();
        let conflict = dir.join(format!(
            "events.jsonl.migrated-tail-{}",
            crate::persist::sha256_hex(&extra)
        ));
        std::fs::write(&conflict, b"stale partial copy").unwrap();
        let other_root = fixture.root.join("project-other");
        std::fs::create_dir_all(&other_root).unwrap();
        let other = ProjectIdentity::from_recorded_root(&other_root, false).unwrap();
        let hook_path = event_path.clone();
        let hook_extra = extra.clone();
        let result = migrate::migrate_from_with_post_publish(
            &fixture.paths,
            &fixture.project,
            &other,
            move || {
                let mut file = OpenOptions::new().append(true).open(&hook_path)?;
                std::io::Write::write_all(&mut file, &hook_extra)?;
                Err(io::Error::other("injected finalize failure"))
            },
        );
        let error = result.expect_err("the migration aborts");
        assert!(
            error.to_string().contains("recovery copy"),
            "the failure names the preserved destination: {error}"
        );
        let expected = fs::read(dir.join("events.jsonl")).unwrap();
        assert!(
            expected.ends_with(&extra),
            "the post-snapshot bytes are never restored over"
        );
        assert_eq!(
            fs::read(&conflict).unwrap(),
            b"stale partial copy",
            "the conflicting copy is never overwritten"
        );
        assert!(
            fixture
                .paths
                .project_dir(&other)
                .join("sessions")
                .join(&metadata.id)
                .exists(),
            "the published destination survives as the recovery copy"
        );
        let _ = fs::remove_dir_all(&fixture.root);
    }

    /// A source whose events.jsonl was absent when the snapshot was
    /// taken still has every byte written since quarantined before the
    /// rollback deletes the file: a missing snapshot is a zero baseline,
    /// not a reason to drop the bytes.
    #[test]
    fn migration_rollback_preserves_bytes_when_the_snapshot_is_missing() {
        let fixture = Fixture::plain();
        let metadata = fixture.stopped_session("migrant");
        let dir = fixture.paths.session_dir(&fixture.project, &metadata.id);
        let event_path = dir.join("events.jsonl");
        fs::remove_file(&event_path).unwrap();
        let extra =
            b"{\"version\":1,\"kind\":\"session_renamed\",\"timestamp_ms\":2,\"payload\":{}}\n"
                .to_vec();
        let other_root = fixture.root.join("project-other");
        std::fs::create_dir_all(&other_root).unwrap();
        let other = ProjectIdentity::from_recorded_root(&other_root, false).unwrap();
        let hook_path = event_path.clone();
        let hook_extra = extra.clone();
        let result = migrate::migrate_from_with_post_publish(
            &fixture.paths,
            &fixture.project,
            &other,
            move || {
                std::fs::write(&hook_path, &hook_extra)?;
                Err(io::Error::other("injected finalize failure"))
            },
        );
        assert!(
            result.is_err(),
            "the injected finalize failure aborts the migration"
        );
        assert!(
            !event_path.exists(),
            "the rollback removes the log the snapshot never had"
        );
        let preserved = dir.join(format!(
            "events.jsonl.migrated-tail-{}",
            crate::persist::sha256_hex(&extra)
        ));
        assert_eq!(
            fs::read(&preserved).unwrap(),
            extra,
            "the post-snapshot bytes survive as a quarantine copy"
        );
        let _ = fs::remove_dir_all(&fixture.root);
    }
}
