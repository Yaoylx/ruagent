use super::lock::{LockRecord, hostname, lock_fd_on_native_local_fs};
use super::*;

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum MigrationPhase {
    InProgress,
    Complete,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MigrationMarker {
    version: u32,
    source_project_id: String,
    destination_project_id: String,
    session_id: String,
    source_events_len: u64,
    phase: MigrationPhase,
}
pub(crate) fn migrate_from(
    paths: &RuagentPaths,
    old: &ProjectIdentity,
    current: &ProjectIdentity,
) -> io::Result<usize> {
    migrate_from_with_hooks(paths, old, current, || Ok(()), || Ok(()))
}

#[cfg(test)]
pub(super) fn migrate_from_with_post_publish(
    paths: &RuagentPaths,
    old: &ProjectIdentity,
    current: &ProjectIdentity,
    after_publish: impl FnMut() -> io::Result<()>,
) -> io::Result<usize> {
    migrate_from_with_hooks(paths, old, current, after_publish, || Ok(()))
}

fn migrate_from_with_hooks(
    paths: &RuagentPaths,
    old: &ProjectIdentity,
    current: &ProjectIdentity,
    mut after_publish: impl FnMut() -> io::Result<()>,
    mut after_complete: impl FnMut() -> io::Result<()>,
) -> io::Result<usize> {
    if old.key == current.key {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "source and destination project paths are identical",
        ));
    }
    let source = paths.project_dir(old).join("sessions");
    if !source.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no sessions found for old project {}", old.root.display()),
        ));
    }
    let destination = paths.project_dir(current).join("sessions");
    // Pre-scan once, before anything is created: isolated sessions cannot
    // migrate — their checkout, branch and lease are bound to this home
    // and this project root — so any v2 entry refuses the whole migration.
    // The loop below processes exactly this validated set; sessions that
    // appear after the scan are left behind and reported.
    let mut prescanned = Vec::new();
    for entry in fs::read_dir(&source)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let metadata_path = entry.path().join("metadata.json");
        let bytes = match fs::read(&metadata_path) {
            Ok(bytes) => bytes,
            // A session-shaped directory without metadata is malformed,
            // not absent: silently excluding it would strand its data in
            // the old project while reporting a clean migration. Refuse
            // the whole migration and name the entry — the operator
            // either removes it or repairs it first.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "session directory {} has no metadata.json; the migration cannot safely judge it — remove or repair it first",
                        entry.path().display()
                    ),
                ));
            }
            Err(error) => return Err(error),
        };
        let metadata: SessionMetadata = serde_json::from_slice(&bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if metadata.schema_version == ISOLATED_SESSION_SCHEMA_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "session {} is an isolated session; isolated sessions cannot migrate — delete or keep them before migrating the project",
                    metadata.id
                ),
            ));
        }
        prescanned.push(entry.file_name().to_string_lossy().into_owned());
    }
    fs::create_dir_all(&destination)?;
    let mut skipped_new = 0_usize;
    let mut migrated = 0;
    for entry in fs::read_dir(&source)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let id = entry.file_name().to_string_lossy().into_owned();
        if !prescanned.contains(&id) {
            skipped_new += 1;
            continue;
        }
        let target = destination.join(&id);
        let marker = if target.exists() {
            Some(read_migration_marker(&target, old, current, &id)?)
        } else {
            None
        };
        if let Some(marker) = marker.as_ref()
            && marker.phase == MigrationPhase::Complete
        {
            validate_completed_migration(paths, current, &target, &id, marker)?;
            migrated += 1;
            continue;
        }
        let mut metadata = load(paths, old, &id)?;
        let old_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(entry.path().join("session.lock"))?;
        old_lock.try_lock().map_err(|error| {
            io::Error::other(format!("cannot migrate active session {id}: {error}"))
        })?;
        let mut lock_bytes = Vec::new();
        let mut locked_file = old_lock.try_clone()?;
        locked_file.seek(SeekFrom::Start(0))?;
        locked_file.read_to_end(&mut lock_bytes)?;
        if !lock_bytes.is_empty() {
            let owner: LockRecord =
                serde_json::from_slice(&lock_bytes).map_err(io::Error::other)?;
            if owner.hostname != hostname()? && !lock_fd_on_native_local_fs(&old_lock) {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!(
                        "cannot verify old session {id} lock from host {}",
                        owner.hostname
                    ),
                ));
            }
            if query_process_start(owner.pid)?.as_deref() == Some(owner.start_time.as_str()) {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!("old session {id} owner process {} is still live", owner.pid),
                ));
            }
        }
        if let Some(marker) = marker {
            validate_published_migration(paths, current, &target, &id, &marker)?;
            finalize_source_migration(
                paths,
                old,
                &id,
                &old_lock,
                marker.source_events_len,
                &mut after_publish,
            )?;
            mark_migration_complete(&target, marker, &mut after_complete)?;
            migrated += 1;
            continue;
        }
        let _ = crate::context::journal::load_session(&entry.path()).map_err(io::Error::other)?;
        // The snapshot is the migration baseline, so it must end at a
        // record boundary: a torn tail is quarantined and truncated —
        // the same repair an opening performs — before its length is
        // recorded. Without this the migration stop record would append
        // onto the fragment and merge into one corrupt line.
        repair_events_tail(&entry.path().join("events.jsonl"))?;
        let original_metadata = fs::read(entry.path().join("metadata.json"))?;
        let original_events = match fs::read(entry.path().join("events.jsonl")) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let original_lock = lock_bytes.clone();
        let source_events_len = original_events
            .as_ref()
            .map(|bytes| u64::try_from(bytes.len()).map_err(io::Error::other))
            .transpose()?
            .unwrap_or(0);
        metadata.status = SessionStatus::Stopped;
        metadata.lock_token = None;
        let staging = paths
            .project_dir(current)
            .join(format!(".migrate-{id}-{}", Uuid::new_v4()));
        let marker = MigrationMarker {
            version: 1,
            source_project_id: old.key.clone(),
            destination_project_id: current.key.clone(),
            session_id: id.clone(),
            source_events_len,
            phase: MigrationPhase::InProgress,
        };
        fs::create_dir(&staging)?;
        let migration = (|| -> io::Result<()> {
            copy_session_files(&entry.path(), &staging)?;
            append_event_file(
                &staging.join("events.jsonl"),
                "session_migrated",
                serde_json::json!({"from_project_id":old.key}),
            )?;
            metadata.project_id = current.key.clone();
            metadata.git_root = current.root.to_string_lossy().into_owned();
            metadata.is_git = current.is_git;
            metadata.last_cwd = Path::new(&metadata.last_cwd)
                .strip_prefix(&old.root)
                .map(|relative| current.root.join(relative))
                .unwrap_or_else(|_| current.root.clone())
                .to_string_lossy()
                .into_owned();
            save_metadata(&staging, &metadata)?;
            let marker_bytes = serde_json::to_vec_pretty(&marker).map_err(io::Error::other)?;
            atomic_write(
                &staging.join("migration.json"),
                &String::from_utf8(marker_bytes).map_err(io::Error::other)?,
            )?;
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(staging.join("session.lock"))?;
            fs::rename(&staging, &target)?;
            Ok(())
        })();
        if migration.is_err() {
            let _ = fs::remove_dir_all(&staging);
        }
        migration?;
        let finalize = finalize_source_migration(
            paths,
            old,
            &id,
            &old_lock,
            source_events_len,
            &mut after_publish,
        );
        if let Err(error) = finalize {
            let mut rollback_errors = Vec::new();
            if let Err(rollback) = restore_file(
                &entry.path().join("metadata.json"),
                Some(&original_metadata),
            ) {
                rollback_errors.push(format!("restore source metadata: {rollback}"));
            }
            // The events rollback restores the migration-start snapshot
            // over whatever was appended since; those bytes are evidence
            // and are quarantined before the restore. A failed quarantine
            // blocks the restore itself — losing the bytes silently is
            // worse than leaving the migration for an operator.
            match preserve_post_snapshot_bytes(
                &entry.path().join("events.jsonl"),
                original_events.as_deref(),
            ) {
                Ok(()) => {
                    if let Err(rollback) = restore_file(
                        &entry.path().join("events.jsonl"),
                        original_events.as_deref(),
                    ) {
                        rollback_errors.push(format!("restore source events: {rollback}"));
                    }
                }
                Err(preserve) => {
                    rollback_errors.push(format!("preserve post-snapshot event bytes: {preserve}"))
                }
            }
            if let Err(rollback) = restore_locked_file(&old_lock, &original_lock) {
                rollback_errors.push(format!("restore source lock: {rollback}"));
            }
            if rollback_errors.is_empty()
                && let Err(rollback) = fs::remove_dir_all(&target)
            {
                rollback_errors.push(format!(
                    "remove published destination {}: {rollback}",
                    target.display()
                ));
            }
            if rollback_errors.is_empty() {
                return Err(error);
            }
            return Err(io::Error::other(format!(
                "migration finalization failed: {error}; recovery copy preserved at {}; rollback failed: {}",
                target.display(),
                rollback_errors.join("; ")
            )));
        }
        mark_migration_complete(&target, marker, &mut after_complete)?;
        drop(old_lock);
        migrated += 1;
    }
    if skipped_new > 0 {
        eprintln!(
            "note: {skipped_new} session(s) appeared after the migration scan and were not migrated"
        );
    }
    Ok(migrated)
}

fn read_migration_marker(
    target: &Path,
    old: &ProjectIdentity,
    current: &ProjectIdentity,
    id: &str,
) -> io::Result<MigrationMarker> {
    let path = target.join("migration.json");
    let marker: MigrationMarker = serde_json::from_slice(&fs::read(&path)?).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid migration marker at {}: {error}", path.display()),
        )
    })?;
    if marker.version != 1
        || marker.source_project_id != old.key
        || marker.destination_project_id != current.key
        || marker.session_id != id
    {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "destination session is not this migration: {}",
                target.display()
            ),
        ));
    }
    Ok(marker)
}

fn validate_published_migration(
    paths: &RuagentPaths,
    current: &ProjectIdentity,
    target: &Path,
    id: &str,
    marker: &MigrationMarker,
) -> io::Result<()> {
    let metadata = load(paths, current, id)?;
    if metadata.status != SessionStatus::Stopped || metadata.lock_token.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "published migration metadata is not stopped: {}",
                target.display()
            ),
        ));
    }
    let _ = crate::context::journal::load_session(&target).map_err(io::Error::other)?;
    let events = event_records(paths, current, id)?;
    if !events.iter().any(|event| {
        event.get("kind").and_then(serde_json::Value::as_str) == Some("session_migrated")
            && event
                .get("payload")
                .and_then(|payload| payload.get("from_project_id"))
                .and_then(serde_json::Value::as_str)
                == Some(marker.source_project_id.as_str())
    }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("published migration event is missing: {}", target.display()),
        ));
    }
    Ok(())
}

fn finalize_source_migration(
    paths: &RuagentPaths,
    old: &ProjectIdentity,
    id: &str,
    old_lock: &File,
    source_events_len: u64,
    after_metadata_update: &mut impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    let mut source_metadata = load(paths, old, id)?;
    if source_metadata.status != SessionStatus::Stopped || source_metadata.lock_token.is_some() {
        source_metadata.status = SessionStatus::Stopped;
        source_metadata.lock_token = None;
        update(paths, old, source_metadata)?;
    }
    after_metadata_update()?;
    let already_stopped = prepare_migration_stop_event(
        &paths.session_dir(old, id).join("events.jsonl"),
        source_events_len,
    )?;
    if !already_stopped {
        append_event(
            paths,
            old,
            id,
            "session_stopped",
            serde_json::json!({"reason":"project_migration"}),
        )?;
    }
    old_lock.set_len(0)?;
    old_lock.sync_data()
}

/// Bytes appended to `path` after `snapshot` was taken are quarantined
/// as `events.jsonl.migrated-tail-<sha256>` so a rollback that restores
/// the snapshot never destroys them. A missing snapshot means the log
/// did not exist at migration start, so every byte of a log created
/// since is post-snapshot data and the baseline is zero. Nothing is
/// written — and nothing needs preserving — when the file already ends
/// inside the snapshot. The read is taken under the events log's own
/// leaf lock; the handle is dropped with the function, before the
/// caller restores the file.
fn preserve_post_snapshot_bytes(path: &Path, snapshot: Option<&[u8]>) -> io::Result<()> {
    let baseline_len = snapshot.map_or(0, <[u8]>::len);
    let mut file = match super::lock::open_events_file(path, false) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    file.lock()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    if bytes.len() <= baseline_len {
        return Ok(());
    }
    let extra = &bytes[baseline_len..];
    let copy = path.with_file_name(format!(
        "{}.migrated-tail-{}",
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "events.jsonl".to_owned()),
        crate::persist::sha256_hex(extra)
    ));
    super::lock::quarantine_copy(&copy, extra)
}

fn prepare_migration_stop_event(path: &Path, baseline_len: u64) -> io::Result<bool> {
    // The whole tail inspection and any mutation happen on one locked
    // handle of the events log — the leaf lock every writer of this file
    // shares. A missing log is the historical empty-input case: a zero
    // baseline still needs the stop record, anything else is short.
    let mut file = match super::lock::open_events_file(path, false) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return if baseline_len == 0 {
                Ok(false)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "source event log is shorter than migration marker baseline: {}",
                        path.display()
                    ),
                ))
            };
        }
        Err(error) => return Err(error),
    };
    file.lock()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).map_err(io::Error::other)? < baseline_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "source event log is shorter than migration marker baseline: {}",
                path.display()
            ),
        ));
    }
    let unexpected = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "unexpected event data after migration baseline: {}",
                path.display()
            ),
        )
    };
    // A baseline taken before the snapshot was framed can point into the
    // middle of a line; interpreting bytes after it would guess at record
    // boundaries, so the tail stays exactly as it is.
    if baseline_len > 0 {
        let last = usize::try_from(baseline_len - 1).map_err(io::Error::other)?;
        if bytes[last] != b'\n' {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "migration baseline is not newline-terminated: {}",
                    path.display()
                ),
            ));
        }
    }
    let baseline_len = usize::try_from(baseline_len).map_err(io::Error::other)?;
    let tail = &bytes[baseline_len..];
    if tail.is_empty() {
        return Ok(false);
    }
    // Bare line feeds split to empty segments and are skipped; everything
    // else classifies as a complete record, corruption, or a torn write.
    // A torn write only counts when it is the entire tail: a fragment
    // after any record means complete data sits after the baseline and
    // must never be truncated away.
    let mut records = Vec::new();
    let mut torn_tail = false;
    let mut segments = 0_usize;
    let mut corrupt = false;
    for (index, segment) in tail.split(|byte| *byte == b'\n').enumerate() {
        if segment.is_empty() {
            continue;
        }
        segments += 1;
        let is_final_fragment =
            !tail.ends_with(b"\n") && index == tail.iter().filter(|byte| **byte == b'\n').count();
        match super::lock::classify_event_fragment(segment, path) {
            super::lock::TailClass::Complete(record) => records.push(record),
            super::lock::TailClass::Torn if is_final_fragment && segments == 1 => {
                torn_tail = true;
            }
            _ => corrupt = true,
        }
    }
    if corrupt {
        return Err(unexpected());
    }
    if torn_tail && records.is_empty() {
        // The whole tail is one torn span: quarantine every byte of it
        // before truncating, and never truncate when the quarantine
        // fails — evidence outlives the repair either way. The
        // truncation uses the same locked handle, mirroring
        // `repair_events_frame`.
        let copy = super::lock::torn_copy_path(path, tail);
        super::lock::quarantine_copy(&copy, tail)?;
        file.set_len(u64::try_from(baseline_len).map_err(io::Error::other)?)?;
        file.sync_data()?;
        if let Some(parent) = path.parent() {
            let _ = File::open(parent).and_then(|dir| dir.sync_all());
        }
        return Ok(false);
    }
    let is_migration_stop = records.len() == 1
        && records[0].get("kind").and_then(serde_json::Value::as_str) == Some("session_stopped")
        && records[0]
            .get("payload")
            .and_then(|payload| payload.get("reason"))
            .and_then(serde_json::Value::as_str)
            == Some("project_migration");
    if !is_migration_stop {
        return Err(unexpected());
    }
    if !tail.ends_with(b"\n") {
        use std::io::Write;
        file.write_all(b"\n")?;
        file.sync_data()?;
    }
    Ok(true)
}

fn validate_completed_migration(
    paths: &RuagentPaths,
    current: &ProjectIdentity,
    target: &Path,
    id: &str,
    marker: &MigrationMarker,
) -> io::Result<()> {
    let _metadata = load(paths, current, id)?;
    let events = event_records(paths, current, id)?;
    if !events.iter().any(|event| {
        event.get("kind").and_then(serde_json::Value::as_str) == Some("session_migrated")
            && event
                .get("payload")
                .and_then(|payload| payload.get("from_project_id"))
                .and_then(serde_json::Value::as_str)
                == Some(marker.source_project_id.as_str())
    }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("completed migration event is missing: {}", target.display()),
        ));
    }
    Ok(())
}

fn mark_migration_complete(
    target: &Path,
    mut marker: MigrationMarker,
    after_complete: &mut impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    marker.phase = MigrationPhase::Complete;
    let bytes = serde_json::to_vec_pretty(&marker).map_err(io::Error::other)?;
    atomic_write(
        &target.join("migration.json"),
        &String::from_utf8(bytes).map_err(io::Error::other)?,
    )?;
    after_complete()
}

fn restore_file(path: &Path, contents: Option<&[u8]>) -> io::Result<()> {
    match contents {
        Some(bytes) => {
            let contents = std::str::from_utf8(bytes).map_err(io::Error::other)?;
            atomic_write(path, contents)
        }
        None => match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        },
    }
}

fn restore_locked_file(file: &File, contents: &[u8]) -> io::Result<()> {
    let mut file = file.try_clone()?;
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    use std::io::Write;
    file.write_all(contents)?;
    file.sync_data()
}

fn copy_session_files(source: &Path, target: &Path) -> io::Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        if entry.file_name() == "session.lock" {
            continue;
        }
        let kind = entry.file_type()?;
        let destination = target.join(entry.file_name());
        if kind.is_dir() {
            fs::create_dir(&destination)?;
            copy_session_files(&entry.path(), &destination)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), destination)?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "unsupported file type in session: {}",
                    entry.path().display()
                ),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T9: envelope-valid but schema-unknown agent data after the migration
    /// baseline takes the explicit error path — the function itself never
    /// truncates or rewrites the file. The result and the file bytes are
    /// captured right after the call so both properties are asserted on
    /// saved state (the old implementation truncates inside the call).
    /// This covers only the function-level contract of
    /// `prepare_migration_stop_event` — not any end-to-end migration run
    /// or the outer fresh-path rollback.
    #[test]
    fn migration_tail_unknown_agent_schema_errors_without_truncating() {
        let base = std::env::temp_dir().join(format!("ruagent-ses-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let path = base.join("events.jsonl");
        let baseline = serde_json::to_string(
            &serde_json::json!({"version":1,"kind":"session_created","timestamp_ms":1,"payload":{}}),
        )
        .unwrap();
        let unknown = serde_json::to_string(
            &serde_json::json!({"version":1,"kind":"agent","timestamp_ms":1,"event":{"future_kind_x":{"data":1}}}),
        )
        .unwrap();
        std::fs::write(&path, format!("{baseline}\n{unknown}\n")).unwrap();
        let bytes_before = fs::read(&path).unwrap();
        let baseline_len = u64::try_from(baseline.len() + 1).unwrap();
        let outcome = prepare_migration_stop_event(&path, baseline_len);
        let bytes_after = fs::read(&path).unwrap();
        let error =
            outcome.expect_err("unknown-schema data after the baseline is an explicit error");
        assert!(
            error
                .to_string()
                .contains("unexpected event data after migration baseline"),
            "the error names the migration baseline: {error}"
        );
        assert_eq!(
            bytes_after, bytes_before,
            "the function never truncates or rewrites the file"
        );
        let _ = fs::remove_dir_all(&base);
    }

    const BASELINE_LINE: &str =
        r#"{"version":1,"kind":"session_created","timestamp_ms":1,"payload":{}}"#;

    fn tail_fixture(tail: &[u8]) -> (PathBuf, PathBuf, u64) {
        let base = std::env::temp_dir().join(format!("ruagent-ses-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let path = base.join("events.jsonl");
        let mut bytes = BASELINE_LINE.as_bytes().to_vec();
        bytes.push(b'\n');
        let baseline_len = u64::try_from(bytes.len()).unwrap();
        bytes.extend_from_slice(tail);
        std::fs::write(&path, &bytes).unwrap();
        (base, path, baseline_len)
    }

    /// A valid record followed by a torn fragment after the baseline is
    /// never truncated away: the whole tail is evidence and the function
    /// refuses to alter the file.
    #[test]
    fn migration_tail_valid_record_before_fragment_fails_closed() {
        let valid =
            br#"{"version":1,"kind":"session_renamed","timestamp_ms":2,"payload":{}}"#.to_vec();
        let mut tail = valid.clone();
        tail.push(b'\n');
        tail.extend_from_slice(br#"{"version":1,"kind":"ag"#);
        let (base, path, baseline_len) = tail_fixture(&tail);
        let before = fs::read(&path).unwrap();
        let error = prepare_migration_stop_event(&path, baseline_len)
            .expect_err("complete data after the baseline is never truncated");
        assert!(
            error
                .to_string()
                .contains("unexpected event data after migration baseline"),
            "the refusal names the baseline: {error}"
        );
        assert_eq!(fs::read(&path).unwrap(), before, "the file is untouched");
        let _ = fs::remove_dir_all(&base);
    }

    /// LF-terminated corrupt lines after the baseline — bytes that are
    /// not JSON, or JSON that fails envelope validation — fail closed
    /// without any truncation.
    #[test]
    fn migration_tail_corrupt_terminated_lines_fail_closed() {
        for tail in [
            b"{not json}\n".to_vec(),
            br#"{"version":2,"kind":"session_created","timestamp_ms":1,"payload":{}}"#.to_vec(),
        ] {
            let mut tail = tail;
            if !tail.ends_with(b"\n") {
                tail.push(b'\n');
            }
            let (base, path, baseline_len) = tail_fixture(&tail);
            let before = fs::read(&path).unwrap();
            prepare_migration_stop_event(&path, baseline_len)
                .expect_err("a corrupt LF-terminated line fails closed");
            assert_eq!(
                fs::read(&path).unwrap(),
                before,
                "a refused tail is never truncated"
            );
            let _ = fs::remove_dir_all(&base);
        }
    }

    /// A complete, valid record that is not the migration stop — with or
    /// without its terminator — is unexpected data after the baseline:
    /// refused, never silently completed or truncated.
    #[test]
    fn migration_tail_valid_nonstop_record_fails_closed() {
        let record =
            br#"{"version":1,"kind":"session_renamed","timestamp_ms":2,"payload":{}}"#.to_vec();
        for tail in [record.clone(), {
            let mut terminated = record.clone();
            terminated.push(b'\n');
            terminated
        }] {
            let (base, path, baseline_len) = tail_fixture(&tail);
            let before = fs::read(&path).unwrap();
            let error = prepare_migration_stop_event(&path, baseline_len)
                .expect_err("a valid non-stop record after the baseline is refused");
            assert!(
                error
                    .to_string()
                    .contains("unexpected event data after migration baseline"),
                "the refusal names the baseline: {error}"
            );
            assert_eq!(fs::read(&path).unwrap(), before, "the file is untouched");
            let _ = fs::remove_dir_all(&base);
        }
    }

    /// A single torn EOF fragment — including a whitespace-only fragment
    /// — after the baseline is quarantined byte-identically before the
    /// truncation, never dropped.
    #[test]
    fn migration_tail_pure_torn_fragment_is_quarantined_before_truncation() {
        for tail in [br#"{"version":1,"kind":"ag"#.to_vec(), b" \t ".to_vec()] {
            let (base, path, baseline_len) = tail_fixture(&tail);
            let outcome = prepare_migration_stop_event(&path, baseline_len)
                .expect("a lone torn tail is repaired");
            assert!(!outcome, "the migration stop is not yet written");
            let copy = path.with_file_name(format!(
                "events.jsonl.torn-{}",
                crate::persist::sha256_hex(&tail)
            ));
            assert_eq!(
                fs::read(&copy).unwrap(),
                tail,
                "the torn bytes are quarantined byte-identically"
            );
            assert_eq!(
                u64::try_from(fs::metadata(&path).unwrap().len()).unwrap(),
                baseline_len,
                "the file is truncated back to the baseline"
            );
            let _ = fs::remove_dir_all(&base);
        }
    }

    /// A tail of nothing but line feeds is no torn write and no record:
    /// it is unexpected data and stays in place.
    #[test]
    fn migration_tail_of_bare_line_feeds_fails_closed() {
        let (base, path, baseline_len) = tail_fixture(b"\n\n");
        let before = fs::read(&path).unwrap();
        prepare_migration_stop_event(&path, baseline_len)
            .expect_err("bare line feeds after the baseline are unexpected data");
        assert_eq!(fs::read(&path).unwrap(), before, "the file is untouched");
        let _ = fs::remove_dir_all(&base);
    }

    /// A quarantine conflict — a same-named copy with different bytes —
    /// blocks the truncation: evidence is never overwritten and the
    /// original bytes stay in place.
    #[test]
    fn migration_tail_torn_quarantine_conflict_never_truncates() {
        let tail = br#"{"version":1,"kind":"ag"#.to_vec();
        let (base, path, baseline_len) = tail_fixture(&tail);
        let conflict = path.with_file_name(format!(
            "events.jsonl.torn-{}",
            crate::persist::sha256_hex(&tail)
        ));
        std::fs::write(&conflict, b"stale partial copy").unwrap();
        let before = fs::read(&path).unwrap();
        prepare_migration_stop_event(&path, baseline_len)
            .expect_err("a conflicting quarantine copy fails closed");
        assert_eq!(fs::read(&path).unwrap(), before, "the source is untouched");
        assert_eq!(
            fs::read(&conflict).unwrap(),
            b"stale partial copy",
            "the conflicting copy is never overwritten"
        );
        let _ = fs::remove_dir_all(&base);
    }

    /// A baseline pointing into the middle of a line — a pre-framing
    /// migration snapshot — is untrustworthy: the function refuses
    /// without altering a byte.
    #[test]
    fn migration_baseline_not_lf_terminated_fails_closed() {
        let base = std::env::temp_dir().join(format!("ruagent-ses-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let path = base.join("events.jsonl");
        let bytes = format!("{BASELINE_LINE}\n");
        std::fs::write(&path, &bytes).unwrap();
        let before = fs::read(&path).unwrap();
        prepare_migration_stop_event(&path, 10).expect_err("a mid-line baseline is untrustworthy");
        assert_eq!(fs::read(&path).unwrap(), before, "the file is untouched");
        let _ = fs::remove_dir_all(&base);
    }

    /// Exactly one valid migration-stop record after the baseline — with
    /// or without its terminator — is the idempotent end state: completed
    /// when missing the LF, and a retry is a byte-identical no-op.
    #[test]
    fn migration_tail_stop_record_is_idempotent() {
        let stop =
            br#"{"version":1,"kind":"session_stopped","timestamp_ms":2,"payload":{"reason":"project_migration"}}"#
                .to_vec();
        let (base, path, baseline_len) = tail_fixture(&stop);
        let first = prepare_migration_stop_event(&path, baseline_len)
            .expect("the migration stop record counts as already stopped");
        assert!(first, "a valid migration stop is idempotent success");
        let completed = fs::read(&path).unwrap();
        assert!(
            completed.ends_with(b"\n"),
            "the missing terminator is appended"
        );
        let second =
            prepare_migration_stop_event(&path, baseline_len).expect("the retry is a no-op");
        assert!(second);
        assert_eq!(
            fs::read(&path).unwrap(),
            completed,
            "the retry never appends or rewrites"
        );
        let _ = fs::remove_dir_all(&base);
    }
}
