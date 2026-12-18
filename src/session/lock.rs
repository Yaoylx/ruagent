use super::*;

#[derive(Serialize, Deserialize)]
pub(super) struct LockRecord {
    pub(super) pid: u32,
    pub(super) start_time: String,
    pub(super) hostname: String,
    token: String,
}
impl std::fmt::Debug for SessionGuard {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionGuard")
            .field("session_id", &self.session_id)
            .finish()
    }
}

#[must_use = "keep the guard alive for the full session"]
pub(crate) struct SessionGuard {
    file: File,
    metadata_path: std::path::PathBuf,
    lock_path: std::path::PathBuf,
    event_path: std::path::PathBuf,
    token: String,
    session_id: String,
    project_id: String,
    finalized: bool,
}

impl SessionGuard {
    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    fn finish(&mut self) -> io::Result<()> {
        if same_open_file(&self.file, &self.lock_path)? != Identity::Same {
            return Err(io::Error::other(
                "session lock ownership changed before stop",
            ));
        }
        let mut file = self.file.try_clone()?;
        file.seek(SeekFrom::Start(0))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let record: LockRecord = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        if record.token != self.token {
            return Err(io::Error::other("session lock token changed before stop"));
        }
        let bytes = fs::read(&self.metadata_path)?;
        let mut metadata: SessionMetadata =
            serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        if !check_schema(metadata.schema_version)
            || metadata.id != self.session_id
            || metadata.project_id != self.project_id
        {
            return Err(io::Error::other(
                "session metadata identity changed before stop",
            ));
        }
        if metadata.status == SessionStatus::Active {
            if metadata.lock_token.as_deref() != Some(self.token.as_str()) {
                return Err(io::Error::other(
                    "session metadata lock owner changed before stop",
                ));
            }
            metadata.status = SessionStatus::Stopped;
            metadata.lock_token = None;
            metadata.updated_at = timestamp()?;
            let encoded = serde_json::to_vec_pretty(&metadata).map_err(io::Error::other)?;
            atomic_write(
                &self.metadata_path,
                &String::from_utf8(encoded).map_err(io::Error::other)?,
            )?;
            append_event_file(&self.event_path, "session_stopped", serde_json::json!({}))?;
        }
        self.file.set_len(0)?;
        Ok(())
    }

    pub(crate) fn stop(mut self) -> io::Result<()> {
        self.finish()?;
        self.finalized = true;
        self.file.unlock()
    }

    /// Deletes the session directory while the lock is held, closing the
    /// race where a second opener could recreate or lock a directory that
    /// is being removed: the directory is first renamed out of
    /// `sessions/` (after which no opener can find it), then removed,
    /// and the lock is released only once it is gone.
    ///
    /// On success the caller no longer owns a usable guard; on failure
    /// before the rename the guard stays valid for a normal `stop` — the
    /// `Err` carries no leftover path then. Once the rename succeeded the
    /// session directory is unreachable for every opener and lister
    /// (the trash directory lives in `projects/<key>/`, OUTSIDE
    /// `sessions/`, on the same filesystem); a failure of the sweep is
    /// reported as `Ok(GuardDeleteOutcome::Leftover { .. })` with the
    /// exact trash path, never by string parsing.
    pub(crate) fn delete(mut self) -> io::Result<GuardDeleteOutcome> {
        let directory = self
            .metadata_path
            .parent()
            .ok_or_else(|| io::Error::other("session metadata path has no parent directory"))?
            .to_path_buf();
        // Lock ownership is verified before anything is unlinked.
        match same_open_file(&self.file, &self.lock_path)? {
            Identity::Same => {}
            Identity::Vanished => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "session lock file vanished before delete",
                ));
            }
            Identity::Replaced => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "session lock file was replaced before delete",
                ));
            }
        }
        let trash = directory
            .parent()
            .and_then(Path::parent)
            .ok_or_else(|| io::Error::other("session directory has no project directory"))?
            .join(format!(".deleted-{}-{}", self.session_id, Uuid::new_v4()));
        // Before the rename the guard is still valid: a failure here
        // leaves the session fully intact and `self` is dropped into a
        // normal finish.
        fs::rename(&directory, &trash)?;
        // Past the rename the guard must never finish against the old
        // path: the directory no longer answers to it.
        self.finalized = true;
        let removal = fs::remove_dir_all(&trash);
        // The lock file went with the directory (or its trash); whether
        // `unlock` fails afterwards is immaterial — the fd closes on drop
        // either way.
        let _unlock = self.file.unlock();
        match removal {
            Ok(()) => Ok(GuardDeleteOutcome::Removed),
            Err(error) => Ok(GuardDeleteOutcome::Leftover {
                path: trash,
                error: error.to_string(),
            }),
        }
    }
}

/// What happened to the session directory of a `SessionGuard::delete`.
/// `Leftover` means the rename succeeded but the sweep did not: the
/// session content survives at `path` (outside `sessions/`, never
/// listed), and the error explains why.
pub(crate) enum GuardDeleteOutcome {
    Removed,
    Leftover { path: PathBuf, error: String },
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        if self.finalized {
            return;
        }
        let _ = self.finish();
        let _ = self.file.unlock();
    }
}

/// What `acquire` found under the flock: whether the prior opening ended
/// cleanly, what it repaired before any append, and the exit cause decided
/// from persisted facts only.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AcquireRecovery {
    /// `clean`: an empty lock on a stopped/never-opened session.
    /// `no_prior`: an empty lock on a session that never existed.
    /// `unclean_empty`/`unclean_stale`/`unclean_corrupt`: a lock left by a
    /// dead or crashed opening — empty record, record of a dead process,
    /// or unreadable record.
    pub(crate) lock_disposition: String,
    /// PID and start token of the dead recorded owner, when readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) prior_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) prior_start_token: Option<String>,
    /// Byte copy of an unreadable prior lock record, kept before
    /// overwrite, and its SHA-256.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) torn_lock_copy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) torn_lock_sha256: Option<String>,
    /// The torn tail of `events.jsonl`, kept before the file was
    /// truncated, and its SHA-256.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) torn_events_copy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) torn_events_sha256: Option<String>,
    /// Bytes removed from `events.jsonl`'s tail, if any.
    pub(crate) torn_events_bytes: u64,
    /// A complete last record missing only its newline was completed.
    pub(crate) newline_appended: bool,
    /// How the previous opening ended, from persisted facts only.
    pub(crate) exit_cause: crate::stop_gate::ExitCause,
}

impl AcquireRecovery {
    /// An unclean takeover whose evidence a `session/list` must not lose:
    /// `acquire` appends `unclean_exit_detected` for it before any other
    /// write.
    pub(crate) fn unclean(&self) -> bool {
        self.lock_disposition.starts_with("unclean")
    }

    fn payload(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or_else(|_| serde_json::json!({}))
    }
}

/// What opening a session found and repaired. Every field is measured or
/// deduced from files; nothing is guessed.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionRecovery {
    /// How the previous opening ended, from persisted facts only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) exit_cause: Option<crate::stop_gate::ExitCause>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) lock_disposition: Option<String>,
    /// Bytes of the leftover temp files listed (never moved or adopted).
    #[serde(default)]
    pub(crate) recovered_bytes: u64,
    #[serde(default)]
    pub(crate) torn_events_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) torn_lock_copy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) torn_events_copy: Option<String>,
    /// Tool calls of the interrupted trailing batch answered with an
    /// Interrupted result during open.
    #[serde(default)]
    pub(crate) repaired_calls: Vec<String>,
    /// Leftover atomic-write temp files found; listed only, never
    /// deleted or adopted.
    #[serde(default)]
    pub(crate) left_files: Vec<String>,
    /// Worker tasks found `running`/`unknown` and confirmed stopped.
    #[serde(default)]
    pub(crate) interrupted_tasks: Vec<String>,
    /// Worker exits the recovery could not confirm.
    #[serde(default)]
    pub(crate) unconfirmed_exits: Vec<String>,
    /// The open-time opportunistic context compaction failed. Not crash
    /// recovery, but the same internal observability channel: the
    /// session opens normally (the plan requires compaction never to
    /// block the open) and the complete failure text is recorded once,
    /// here — its persistent home is the `session_recovered` events
    /// record, never a user-facing wire field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) compaction_error: Option<String>,
}

impl SessionRecovery {
    /// The crash-recovery facts, single source of truth for both gates:
    /// what only an abnormal previous opening can leave behind. A
    /// compaction maintenance failure is deliberately NOT one — it is
    /// deferred maintenance, never evidence of a crash.
    pub(crate) fn crash_facts(&self) -> bool {
        self.exit_cause.is_some()
            || self.torn_events_bytes > 0
            || !self.repaired_calls.is_empty()
            || !self.interrupted_tasks.is_empty()
            || !self.unconfirmed_exits.is_empty()
    }

    /// Whether anything beyond a clean reopen happened — decides whether
    /// the host publishes the Recovered event. Crash facts plus the
    /// byte/file counts of a real recovery; a compaction maintenance
    /// failure alone never qualifies.
    pub(crate) fn nontrivial(&self) -> bool {
        self.crash_facts() || self.recovered_bytes > 0 || !self.left_files.is_empty()
    }

    /// Whether `session_recovered` is appended this open. Leftover temp
    /// files only ever get *listed* — they persist, so they alone do not
    /// re-write the event on a second open. A compaction failure IS
    /// recorded: it is transient (the next open retries the compaction),
    /// so re-recording it then is correct, not noise.
    pub(crate) fn recordable(&self) -> bool {
        self.crash_facts() || self.compaction_error.is_some()
    }
}

pub(super) enum LockDisposition {
    Clean,
    NoPrior,
    UncleanEmpty,
    UncleanStale,
    UncleanCorrupt,
}

impl LockDisposition {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::NoPrior => "no_prior",
            Self::UncleanEmpty => "unclean_empty",
            Self::UncleanStale => "unclean_stale",
            Self::UncleanCorrupt => "unclean_corrupt",
        }
    }
}

/// A torn byte span kept before repair, published through a hard-linked
/// temp: a crash mid-write can only leave a temp file, never a partial
/// copy at the final path. The temp sits in the target's own directory
/// so the link never crosses filesystems — and in a session directory a
/// leftover temp is listed as recovery evidence on the next open.
/// A same-name copy is reused only when its bytes match and it is
/// re-synced; a different one fails closed — evidence is never
/// overwritten, even when it looks like a partial write left by an older
/// version (such a leftover blocks the automated quarantine until an
/// operator removes it, which the error reports).
pub(super) fn quarantine_copy(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if crate::persist::publish_bytes_in_place(path, bytes)? {
        return Ok(());
    }
    if fs::read(path)? != bytes {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "a different torn copy already exists at {}; refusing to overwrite evidence",
                path.display()
            ),
        ));
    }
    // The same torn bytes were quarantined before: reuse the copy, but
    // only after re-syncing it — a copy whose earlier sync failed must
    // not be treated as durable before the original is touched.
    let file = File::open(path)?;
    file.sync_all()?;
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "quarantine copy {} has no parent directory to sync",
                path.display()
            ),
        )
    })?;
    File::open(parent)
        .and_then(|dir| dir.sync_all())
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "quarantine copy {} is written but its directory could not be synced: {error}",
                    path.display()
                ),
            )
        })
}

/// What the final newline-less fragment of an events log is. `Torn`
/// covers a torn write — including one cut in the middle of a multi-byte
/// UTF-8 character when the valid prefix is itself an incomplete JSON
/// document; everything else is either a complete record or corruption
/// that must never be silently dropped.
pub(super) enum TailClass {
    Torn,
    Complete(serde_json::Value),
    Illegal,
}

pub(super) fn classify_event_fragment(fragment: &[u8], path: &Path) -> TailClass {
    let text = match std::str::from_utf8(fragment) {
        Ok(text) => text,
        Err(utf8) if utf8.error_len().is_none() => {
            // The bytes end mid multi-byte character. This is a torn
            // write only when the valid prefix is itself an incomplete
            // JSON document — a completed prefix followed by garbage is
            // corruption either way.
            let prefix = &fragment[..utf8.valid_up_to()];
            let Ok(prefix) = std::str::from_utf8(prefix) else {
                return TailClass::Illegal;
            };
            return match serde_json::from_str::<serde_json::Value>(prefix) {
                Err(error) if error.is_eof() => TailClass::Torn,
                _ => TailClass::Illegal,
            };
        }
        Err(_) => return TailClass::Illegal,
    };
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(record) if validate_event_record(&record, path).is_ok() => TailClass::Complete(record),
        Ok(_) => TailClass::Illegal,
        Err(error) if error.is_eof() => TailClass::Torn,
        Err(_) => TailClass::Illegal,
    }
}

/// The outcome of framing an events log before an append.
pub(super) enum FrameRepair {
    /// Empty or already LF-terminated: appending is safe as-is.
    Clean,
    /// A complete record missing only its terminator was completed.
    CompletedNewline,
    /// A torn tail was quarantined and truncated away.
    TruncatedTorn { torn_bytes: u64, copy: PathBuf },
}

/// The chunk size of the backwards scans over `events.jsonl`: large
/// enough that a bounded tail costs a handful of reads, small enough
/// that the scan buffers stay trivial next to a single record line.
const EVENTS_SCAN_CHUNK_BYTES: usize = 64 * 1024;

/// Backwards line iterator over a `Read + Seek` stream, anchored at the
/// end: chunks of `chunk_size` are read tail-first, and lines come out
/// latest-first as `(content, start_offset)` pairs with exactly the
/// segmentation of a forward `split(b'\n')` — the final fragment of a
/// file without a trailing newline is a line, the empty artifact after
/// a trailing newline is not, and middle empty lines are lines. `\r` is
/// never special-cased. Memory stays bounded by the chunk size plus the
/// line being stitched: fragments of a line spanning chunks accumulate
/// in reverse order and concatenate once, linearly, when the line is
/// complete — never re-prefixed chunk by chunk.
struct ReverseLines<R> {
    reader: R,
    len: u64,
    chunk_size: usize,
    /// Exclusive end of the next chunk to read; the scan is done when
    /// this reaches 0.
    next_chunk_end: u64,
    /// The one reusable chunk read buffer.
    buffer: Vec<u8>,
    /// Fragments of the line currently being stitched, latest-first.
    frags: Vec<Vec<u8>>,
    /// Completed lines of the current chunk, in serve order when popped.
    ready: Vec<(Vec<u8>, u64)>,
    /// The segment starting at offset 0 is still owed: every non-empty
    /// file ends its backward scan with exactly one flush, possibly an
    /// empty line (a file that is a single `\n` yields one empty line).
    pending_first: bool,
    done: bool,
}

impl<R: Read + Seek> ReverseLines<R> {
    fn new(reader: R, len: u64, chunk_size: usize) -> Self {
        assert!(chunk_size > 0, "a zero chunk size cannot make progress");
        Self {
            reader,
            len,
            chunk_size,
            next_chunk_end: len,
            buffer: Vec::new(),
            frags: Vec::new(),
            ready: Vec::new(),
            pending_first: len > 0,
            done: false,
        }
    }

    /// Concatenates the in-progress line's fragments — plus the leading
    /// fragment just found, which predates them all — in one linear
    /// pass with the total length preallocated.
    fn assemble(leading: &[u8], frags: &[Vec<u8>]) -> Vec<u8> {
        let total = leading.len() + frags.iter().map(Vec::len).sum::<usize>();
        let mut line = Vec::with_capacity(total);
        line.extend_from_slice(leading);
        for fragment in frags.iter().rev() {
            line.extend_from_slice(fragment);
        }
        line
    }

    /// Reads one chunk backwards and harvests its complete lines into
    /// `ready` (pushed so that popping serves the backwards-most first);
    /// the chunk prefix that belongs to the still-unfinished line is
    /// carried in `frags`.
    fn load_chunk(&mut self) -> io::Result<()> {
        let end = self.next_chunk_end;
        let start = end.saturating_sub(self.chunk_size as u64);
        let size = usize::try_from(end - start).map_err(io::Error::other)?;
        self.buffer.clear();
        self.buffer.resize(size, 0);
        self.reader.seek(SeekFrom::Start(start))?;
        self.reader.read_exact(&mut self.buffer)?;
        self.next_chunk_end = start;
        let mut found = Vec::new();
        let mut scan = size;
        while scan > 0 {
            let Some(local) = self.buffer[..scan].iter().rposition(|byte| *byte == b'\n') else {
                break;
            };
            let absolute = start + u64::try_from(local).map_err(io::Error::other)?;
            // The chunk suffix after this newline is the earliest piece
            // of the line being stitched; everything previously carried
            // follows it in file order.
            let line = Self::assemble(&self.buffer[local + 1..scan], &self.frags);
            self.frags.clear();
            let line_start = absolute + 1;
            // The one suppressed empty segment: the artifact a trailing
            // newline would otherwise yield at EOF. Middle empty lines
            // start below `len` and are ordinary lines.
            if !(line.is_empty() && line_start == self.len) {
                found.push((line, line_start));
            }
            scan = local;
        }
        if scan > 0 {
            // No newline terminates the in-progress line inside this
            // chunk: its prefix carries over into the next chunk.
            self.frags.push(self.buffer[..scan].to_vec());
        }
        self.ready.extend(found.into_iter().rev());
        Ok(())
    }

    fn next_line(&mut self) -> io::Result<Option<(Vec<u8>, u64)>> {
        if self.done {
            return Ok(None);
        }
        if let Some(line) = self.ready.pop() {
            return Ok(Some(line));
        }
        while self.next_chunk_end > 0 {
            self.load_chunk()?;
            if let Some(line) = self.ready.pop() {
                return Ok(Some(line));
            }
        }
        self.done = true;
        if self.pending_first {
            self.pending_first = false;
            return Ok(Some((Self::assemble(&[], &self.frags), 0)));
        }
        Ok(None)
    }
}

/// The unterminated final fragment of an events log — the bytes after
/// the last `\n`, or the whole file when it has none — with its start
/// offset. `None` covers both clean cases: an empty file (read nothing)
/// and an LF-terminated file (read exactly one byte). When `Some` is
/// returned the fragment is never empty: the final byte is not `\n`, so
/// at least it belongs to the fragment.
fn unterminated_tail<R: Read + Seek>(
    reader: &mut R,
    len: u64,
    chunk_size: usize,
) -> io::Result<Option<(Vec<u8>, u64)>> {
    if len == 0 {
        return Ok(None);
    }
    reader.seek(SeekFrom::End(-1))?;
    let mut last_byte = [0u8; 1];
    reader.read_exact(&mut last_byte)?;
    if last_byte == *b"\n" {
        return Ok(None);
    }
    let mut lines = ReverseLines::new(&mut *reader, len, chunk_size);
    lines.next_line()
}

/// Frames `file` — already opened read+append and exclusively locked —
/// for appending. The terminator check is a constant-cost read of the
/// final byte; only a non-LF tail pays for scanning, and the scan reads
/// backwards in chunks — never the whole file — because everything the
/// frame check needs is the final fragment. A torn tail is quarantined
/// before truncation and never truncated when the quarantine fails; a
/// complete record missing only its newline is completed;
/// complete-but-illegal tails refuse to alter the file.
pub(super) fn repair_events_frame(file: &mut File, path: &Path) -> io::Result<FrameRepair> {
    let len = file.metadata()?.len();
    let Some((fragment, end)) = unterminated_tail(file, len, EVENTS_SCAN_CHUNK_BYTES)? else {
        return Ok(FrameRepair::Clean);
    };
    match classify_event_fragment(&fragment, path) {
        TailClass::Complete(_) => {
            use std::io::Write;
            file.write_all(b"\n")?;
            file.sync_data()?;
            Ok(FrameRepair::CompletedNewline)
        }
        TailClass::Illegal => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "the tail of {} is not a torn record; refusing to alter the file",
                path.display()
            ),
        )),
        TailClass::Torn => {
            let copy = torn_copy_path(path, &fragment);
            quarantine_copy(&copy, &fragment)?;
            file.set_len(end)?;
            file.sync_data()?;
            if let Some(parent) = path.parent() {
                let _ = File::open(parent).and_then(|dir| dir.sync_all());
            }
            Ok(FrameRepair::TruncatedTorn {
                torn_bytes: u64::try_from(fragment.len()).map_err(io::Error::other)?,
                copy,
            })
        }
    }
}

/// The sha256-named quarantine path for a torn span of `path`.
pub(super) fn torn_copy_path(path: &Path, bytes: &[u8]) -> PathBuf {
    path.with_file_name(format!(
        "{}.torn-{}",
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "events.jsonl".to_owned()),
        crate::persist::sha256_hex(bytes)
    ))
}

/// Opens `path` for the shared append protocol. `create` matches the
/// caller's contract: appends create the log like before, repairs must
/// not create a missing file.
pub(super) fn open_events_file(path: &Path, create: bool) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .append(true)
        .create(create)
        .open(path)
}

fn append_events_record_inner(
    path: &Path,
    json: &[u8],
    create: bool,
    sync_data: bool,
    blocking: bool,
) -> io::Result<bool> {
    let mut file = open_events_file(path, create)?;
    if blocking {
        file.lock()?;
    } else {
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(false),
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
    }
    // The lock serializes the frame check, any repair and the append into
    // one critical section; it is a leaf lock — nothing else is acquired
    // while it is held. The record and its terminator go out in a single
    // write; atomicity is not the point of the write, the lock is.
    repair_events_frame(&mut file, path)?;
    let mut line = Vec::with_capacity(json.len() + 1);
    line.extend_from_slice(json);
    line.push(b'\n');
    use std::io::Write;
    file.write_all(&line)?;
    if sync_data {
        file.sync_data()?;
    }
    Ok(true)
}

/// Appends one newline-terminated record under the events log's own
/// short-lived exclusive lock, framing the tail first. `json` is the
/// record without its terminator.
pub(crate) fn append_events_record(
    path: &Path,
    json: &[u8],
    create: bool,
    sync_data: bool,
) -> io::Result<()> {
    append_events_record_inner(path, json, create, sync_data, true).map(|_| ())
}

/// The non-blocking variant for exits that must never wait on a writer:
/// `Ok(false)` means another handle holds the lock and nothing was
/// written. flock locks are per open file description, so a caller must
/// never clone or re-enter through a second handle of its own — the same
/// description silently re-acquires.
pub(crate) fn try_append_events_record(
    path: &Path,
    json: &[u8],
    create: bool,
    sync_data: bool,
) -> io::Result<bool> {
    append_events_record_inner(path, json, create, sync_data, false)
}

/// How `events.jsonl` ends, decided before any append writes to it: a torn
/// tail is quarantined (as `events.jsonl.torn-<sha256>`, byte-identical,
/// reused when the same torn tail is processed twice) and truncated; a
/// complete last record missing only its newline is completed. The
/// session stays fail-closed on I/O errors. Returns
/// (torn bytes, newline appended, torn copy path when a tail was found).
pub(crate) fn repair_events_tail(event_path: &Path) -> io::Result<(u64, bool, Option<PathBuf>)> {
    // A repair never creates the log: a missing file is a clean tail.
    let mut file = match open_events_file(event_path, false) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((0, false, None));
        }
        Err(error) => return Err(error),
    };
    file.lock()?;
    match repair_events_frame(&mut file, event_path)? {
        FrameRepair::Clean => Ok((0, false, None)),
        FrameRepair::CompletedNewline => Ok((0, true, None)),
        FrameRepair::TruncatedTorn { torn_bytes, copy } => Ok((torn_bytes, false, Some(copy))),
    }
}

/// What the backwards scan of `events.jsonl` found in the window since
/// the previous opening of the session — the lines after the most
/// recent `session_resumed` or `session_created` record, never the
/// boundary line itself. Both questions `acquire` asks of the window
/// are order-independent existence checks, so one backwards pass
/// answers them together.
struct OpenWindowScan {
    saw_forced_exit: bool,
    saw_unclean_marker: bool,
}

/// Scans the events log backwards in chunks, parsing each non-empty
/// line exactly like the historical forward scan did — one throwaway
/// `serde_json::Value` per line, unparseable lines silently skipped —
/// and stopping at the first `session_resumed`/`session_created`
/// boundary, so bytes before the boundary are never read. No leaf lock
/// is taken: `acquire` runs this while holding `session.lock` after
/// proving the recorded owner dead, so no cooperative writer can exist,
/// and a lock would not stop a non-cooperative one anyway.
fn scan_open_window<R: Read + Seek>(
    reader: &mut R,
    len: u64,
    chunk_size: usize,
) -> io::Result<OpenWindowScan> {
    let mut scan = OpenWindowScan {
        saw_forced_exit: false,
        saw_unclean_marker: false,
    };
    let mut lines = ReverseLines::new(&mut *reader, len, chunk_size);
    while let Some((line, _)) = lines.next_line()? {
        if line.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_slice::<serde_json::Value>(&line) else {
            continue;
        };
        match record.get("kind").and_then(serde_json::Value::as_str) {
            Some("session_resumed") | Some("session_created") => break,
            Some("forced_exit") => scan.saw_forced_exit = true,
            Some("unclean_exit_detected") => scan.saw_unclean_marker = true,
            _ => {}
        }
    }
    Ok(scan)
}

/// How the previous opening ended, from the window scan plus the
/// unclean evidence gathered outside it: a complete `forced_exit`
/// marker is decisive wherever it sits in the window; an
/// `unclean_exit_detected` marker (this opening's or an earlier
/// attempt's) or outside unclean evidence means `UncleanExit`; neither
/// means `Unknown`.
fn exit_cause_from(scan: &OpenWindowScan, unclean_evidence: bool) -> crate::stop_gate::ExitCause {
    if scan.saw_forced_exit {
        crate::stop_gate::ExitCause::ForcedExit
    } else if unclean_evidence || scan.saw_unclean_marker {
        crate::stop_gate::ExitCause::UncleanExit
    } else {
        crate::stop_gate::ExitCause::Unknown
    }
}

/// Opens `event_path` read-only and scans the current opening's window.
/// A missing log is the empty window, like the historical `fs::read`
/// fallback; the length comes from the open handle itself.
fn scan_events_window(event_path: &Path) -> io::Result<OpenWindowScan> {
    let mut file = match File::open(event_path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(OpenWindowScan {
                saw_forced_exit: false,
                saw_unclean_marker: false,
            });
        }
        Err(error) => return Err(error),
    };
    let len = file.metadata()?.len();
    scan_open_window(&mut file, len, EVENTS_SCAN_CHUNK_BYTES)
}

pub(super) fn file_sha256(path: &Path) -> io::Result<String> {
    Ok(crate::persist::sha256_hex(&fs::read(path)?))
}

/// Atomic-write leftovers in the session directory, listed for the
/// recovery notice only: they are never deleted and never adopted — even
/// a complete one represents a version that was never committed.
/// Returns the file names and their total bytes.
pub(super) fn list_leftover_temp_files(dir: &Path) -> io::Result<(Vec<String>, u64)> {
    let mut names = Vec::new();
    let mut bytes = 0_u64;
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((names, bytes));
        }
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !crate::persist::is_temp_file(&entry.path()) || !entry.file_type()?.is_file() {
            continue;
        }
        names.push(name);
        bytes += entry.metadata()?.len();
    }
    Ok((names, bytes))
}

pub(crate) fn acquire(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    id: &str,
) -> io::Result<(SessionGuard, AcquireRecovery)> {
    let dir = paths.session_dir(project, id);
    // The directory is never created here: creation belongs to the
    // create/import/fork publishers. A deleted session must not be
    // resurrected by an open or a list repair.
    let lock_path = dir.join("session.lock");
    let event_path = dir.join("events.jsonl");
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                held_lock_message(id, &lock_path),
            ));
        }
        Err(std::fs::TryLockError::Error(error)) => {
            return Err(io::Error::new(
                error.kind(),
                format!("cannot lock session {id}: {error}"),
            ));
        }
    }
    // Before anything is read or written: the locked fd must still be the
    // file the path names. A deleted-and-renamed directory would otherwise
    // be locked through a stale fd while the path answers to a fresh
    // session — or to nothing.
    match same_open_file(&file, &lock_path)? {
        Identity::Same => {}
        Identity::Vanished => {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("session {id} was deleted; its lock path is gone"),
            ));
        }
        Identity::Replaced => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("session {id} lock file was replaced underneath the opener"),
            ));
        }
    }
    file.seek(SeekFrom::Start(0))?;
    let mut prior_bytes = Vec::new();
    file.read_to_end(&mut prior_bytes)?;
    // The disposition is decided under the flock, before the record is
    // replaced: an empty record on a stopped session is clean; a record of
    // a dead process or an unreadable record is an unclean takeover.
    let mut prior_pid = None;
    let mut prior_start_token = None;
    let mut torn_lock_copy = None;
    let disposition = if prior_bytes.is_empty() {
        match fs::metadata(dir.join("metadata.json")) {
            Ok(_) => match load(paths, project, id) {
                Ok(metadata) if metadata.status == SessionStatus::Active => {
                    LockDisposition::UncleanEmpty
                }
                Ok(_) => LockDisposition::Clean,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    LockDisposition::UncleanEmpty
                }
                Err(_) => LockDisposition::UncleanEmpty,
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => LockDisposition::NoPrior,
            Err(error) => return Err(error),
        }
    } else {
        match serde_json::from_slice::<LockRecord>(&prior_bytes) {
            Ok(prior) => {
                if prior.hostname != hostname()? && !lock_fd_on_native_local_fs(&file) {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        format!(
                            "session {id} has a lock record from host {}; cross-host recovery is unsupported",
                            prior.hostname
                        ),
                    ));
                }
                if query_process_start(prior.pid)?.as_deref() == Some(prior.start_time.as_str()) {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        format!("session {id} is owned by live process {}", prior.pid),
                    ));
                }
                prior_pid = Some(prior.pid);
                prior_start_token = Some(prior.start_time);
                LockDisposition::UncleanStale
            }
            Err(_) => {
                // The record the dead process left is not readable. The
                // byte copy is kept before it is overwritten (named by
                // its sha256, synced before the takeover); the session
                // opens with the evidence, it does not fail closed on a
                // byte span it already owns the lock for.
                let copy = dir.join(format!(
                    "session.lock.corrupt-{}",
                    crate::persist::sha256_hex(&prior_bytes)
                ));
                quarantine_copy(&copy, &prior_bytes)?;
                torn_lock_copy = Some(copy.to_string_lossy().into_owned());
                LockDisposition::UncleanCorrupt
            }
        }
    };
    let unclean = matches!(
        disposition,
        LockDisposition::UncleanEmpty
            | LockDisposition::UncleanStale
            | LockDisposition::UncleanCorrupt
    );
    // Before any append reaches events.jsonl: a torn tail is quarantined
    // and truncated, a complete last record missing its newline is
    // completed.
    let (torn_events_bytes, newline_appended, torn_copy) = repair_events_tail(&event_path)?;
    let torn_events_copy = torn_copy.map(|path| path.to_string_lossy().into_owned());
    // One backwards scan of the log answers both questions of the
    // window — the exit cause and whether the evidence marker already
    // exists. A torn tail quarantined here — possibly a torn
    // `forced_exit` marker — is unclean evidence by itself: a torn
    // marker never counts as forced, it counts as unclean.
    let scan = scan_events_window(&event_path)?;
    let exit_cause = exit_cause_from(&scan, unclean || torn_events_bytes > 0);
    let recovery = AcquireRecovery {
        lock_disposition: disposition.as_str().to_owned(),
        prior_pid,
        prior_start_token,
        torn_lock_sha256: torn_lock_copy
            .as_ref()
            .and_then(|path| file_sha256(Path::new(path)).ok()),
        torn_lock_copy,
        torn_events_sha256: torn_events_copy
            .as_ref()
            .and_then(|path| file_sha256(Path::new(path)).ok()),
        torn_events_copy,
        torn_events_bytes,
        newline_appended,
        exit_cause,
    };
    // Unclean-exit evidence is persisted before the takeover — and before
    // any `session/list` reconcile — can make it disappear. Written once:
    // a crash between this append and the lock record's write must not
    // leave two markers.
    let evidence_due = recovery.unclean() || recovery.torn_events_bytes > 0;
    if evidence_due && !scan.saw_unclean_marker {
        append_event_file(&event_path, "unclean_exit_detected", recovery.payload())?;
    }
    let token = Uuid::new_v4().to_string();
    let record = LockRecord {
        pid: std::process::id(),
        start_time: process_start_token()?,
        hostname: hostname()?,
        token: token.clone(),
    };
    // One write: `probe_owner` reads without the lock and must see either
    // no record or the whole record, never a prefix.
    let encoded = serde_json::to_vec(&record).map_err(io::Error::other)?;
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    std::io::Write::write_all(&mut file, &encoded)?;
    file.sync_data()?;
    Ok((
        SessionGuard {
            file,
            metadata_path: dir.join("metadata.json"),
            lock_path,
            event_path,
            token,
            session_id: id.to_owned(),
            project_id: project.key.clone(),
            finalized: false,
        },
        recovery,
    ))
}

/// Why `acquire` found the lock held: the holder's record, read without the
/// lock like `probe_owner`. The holder writes its record right after it
/// locks, so a missing or stale record means it is still taking the lock.
fn held_lock_message(id: &str, lock_path: &Path) -> String {
    let held = |detail: String| format!("session {id} lock is held by another process; {detail}");
    let unreadable = |reason: String| held(format!("its lock record is unreadable: {reason}"));
    let bytes = match fs::read(lock_path) {
        Ok(bytes) => bytes,
        Err(error) => return unreadable(error.to_string()),
    };
    if bytes.is_empty() {
        return unreadable("the record is empty".into());
    }
    let record: LockRecord = match serde_json::from_slice(&bytes) {
        Ok(record) => record,
        Err(error) => return unreadable(error.to_string()),
    };
    match hostname() {
        Ok(host) if host != record.hostname => {
            return held(format!(
                "its lock record names process {} on host {}",
                record.pid, record.hostname
            ));
        }
        Ok(_) => {}
        Err(error) => return unreadable(format!("local hostname unavailable: {error}")),
    }
    match query_process_start(record.pid) {
        Ok(Some(start)) if start == record.start_time => {
            format!("session {id} is owned by live process {}", record.pid)
        }
        Ok(_) => held(format!(
            "its lock record names process {}, which has exited",
            record.pid
        )),
        Err(error) => unreadable(format!(
            "process {} cannot be inspected: {error}",
            record.pid
        )),
    }
}

/// Who holds a session lock, read without taking the lock. Used by the
/// app-server's `session/list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionOwner {
    /// No lock record: never opened, or released by a normal stop.
    None,
    ThisProcess,
    Process {
        pid: u32,
    },
    /// The recorded process is gone; the next `acquire` may attempt the takeover.
    Stale {
        pid: u32,
    },
    OtherHost {
        hostname: String,
    },
}

/// Read-only owner probe for session lists. Unlike `list`, which calls
/// `acquire` to repair stale Active state, this never locks the file and never
/// writes metadata, so listing cannot make a concurrent `acquire` fail.
pub(crate) fn probe_owner(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    id: &str,
) -> io::Result<SessionOwner> {
    let lock_path = paths.session_dir(project, id).join("session.lock");
    // Read-only open, never locked: the fd exists so a foreign-looking
    // record can be classified by the filesystem it actually lives on.
    let file = match File::open(&lock_path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(SessionOwner::None),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    (&file).read_to_end(&mut bytes)?;
    if bytes.is_empty() {
        return Ok(SessionOwner::None);
    }
    let record: LockRecord = serde_json::from_slice(&bytes).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid lock record for session {id}: {error}"),
        )
    })?;
    if record.hostname != hostname()? && !lock_fd_on_native_local_fs(&file) {
        return Ok(SessionOwner::OtherHost {
            hostname: record.hostname,
        });
    }
    if query_process_start(record.pid)?.as_deref() != Some(record.start_time.as_str()) {
        return Ok(SessionOwner::Stale { pid: record.pid });
    }
    if record.pid == std::process::id() {
        Ok(SessionOwner::ThisProcess)
    } else {
        Ok(SessionOwner::Process { pid: record.pid })
    }
}
pub(super) fn hostname() -> io::Result<String> {
    let output = std::process::Command::new("hostname").output()?;
    if !output.status.success() {
        return Err(io::Error::other("cannot determine local hostname"));
    }
    let host = String::from_utf8(output.stdout)
        .map_err(io::Error::other)?
        .trim()
        .to_owned();
    if host.is_empty() {
        return Err(io::Error::other("local hostname is empty"));
    }
    Ok(host)
}

/// Whether the open lock file `fd` sits on a recognized native local
/// filesystem — the narrow window in which a lock record whose hostname
/// differs from the current one is still judged by pid/start liveness
/// instead of being treated as foreign.
///
/// The basis is NOT that the filesystem type proves the record's writer
/// was this machine — a local volume can be mounted elsewhere, synced or
/// copied, and a four-field record cannot verify its origin. The basis is
/// only that inside this product's promised non-shared single-machine
/// store (docs/multi-session-design.md), the kernel flock plus the
/// pid/start check already decide ownership safely, and a drifted
/// dynamic hostname is no counter-evidence. Anything unrecognized —
/// network filesystems, FUSE, overlay, other unixes, a failed fstatfs —
/// fails closed: the old foreign-host behavior applies unchanged.
#[cfg(target_os = "macos")]
pub(super) fn lock_fd_on_native_local_fs(fd: &File) -> bool {
    use std::os::unix::io::AsRawFd;
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(fd.as_raw_fd(), &mut stat) } != 0 {
        return false;
    }
    macos_fstype_is_native_local(&stat.f_fstypename, stat.f_flags)
}

/// macOS verdict, pure for testing: MNT_LOCAL (0x00001000, macOS SDK
/// usr/include/sys/mount.h) AND the filesystem is apfs or hfs. FUSE-based
/// mounts (osxfuse/macfuse) can carry MNT_LOCAL yet implement their own
/// locking semantics, so the fstype half is required.
#[cfg(target_os = "macos")]
pub(super) fn macos_fstype_is_native_local(fstype: &[std::ffi::c_char; 16], flags: u32) -> bool {
    const MNT_LOCAL: u32 = libc::MNT_LOCAL as u32;
    let name: Vec<u8> = fstype
        .iter()
        .take_while(|c| **c != 0)
        .map(|c| *c as u8)
        .collect();
    (flags & MNT_LOCAL) != 0 && (name == b"apfs" || name == b"hfs")
}

#[cfg(target_os = "linux")]
fn lock_fd_on_native_local_fs(fd: &File) -> bool {
    use std::os::unix::io::AsRawFd;
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(fd.as_raw_fd(), &mut stat) } != 0 {
        return false;
    }
    linux_magic_is_native_local(stat.f_type as i64)
}

/// Linux verdict, pure for testing: ext2/3/4, xfs, btrfs or tmpfs magics.
/// EXT4/TMPFS/BTRFS are libc-exported constants; XFS is not exported by
/// every libc target — 0x58465342 is XFS_SUPER_MAGIC from
/// linux/include/uapi/linux/magic.h. `f_type` is `c_long` whose width and
/// signedness depend on the ABI: on x86_64/aarch64 it is a 64-bit word
/// holding the positive magic; on i686-musl/x32 it is a 32-bit signed
/// word whose widening sign-extends magics with the top bit set (btrfs).
/// Only those two exact representations pass — a value with any other
/// high bits (e.g. 0x1_0000_EF53) is NOT ext4. FUSE, overlayfs, NFS and
/// everything unknown fail closed.
#[cfg(target_os = "linux")]
pub(super) fn linux_magic_is_native_local(magic: i64) -> bool {
    const XFS_SUPER_MAGIC: i64 = 0x5846_5342;
    const BTRFS_POSITIVE: i64 = 0x9123_683E;
    // The sign-extended widening of the btrfs magic on a 32-bit signed
    // `f_type`: among the four magics this function accepts, btrfs is
    // the ONLY one whose real statfs value can ever be negative.
    const BTRFS_SIGN_EXTENDED: i64 = 0x9123_683E_u32 as i32 as i64;
    matches!(
        magic,
        0xEF53 | XFS_SUPER_MAGIC | BTRFS_POSITIVE | BTRFS_SIGN_EXTENDED | 0x0102_1994
    )
}

/// `statfs`/`fstatfs` as libc exposes them exist only under the macOS and
/// Linux cfgs above; every other target fails closed without referencing
/// them.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn lock_fd_on_native_local_fs(_fd: &File) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// A read-counting wrapper: every byte the scanner pulls through
    /// `read` is accumulated, so tests can prove the bounded-scan
    /// contract with exact byte counts.
    struct CountingReader<R> {
        inner: R,
        bytes_read: u64,
    }

    impl<R: Read> Read for CountingReader<R> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let read = self.inner.read(buffer)?;
            self.bytes_read += u64::try_from(read).map_err(io::Error::other)?;
            Ok(read)
        }
    }

    impl<R: Seek> Seek for CountingReader<R> {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.inner.seek(position)
        }
    }

    fn counting(bytes: &[u8]) -> CountingReader<Cursor<Vec<u8>>> {
        CountingReader {
            inner: Cursor::new(bytes.to_vec()),
            bytes_read: 0,
        }
    }

    fn lc(kind: &str) -> String {
        format!("{{\"version\":1,\"kind\":\"{kind}\",\"timestamp_ms\":1,\"payload\":{{}}}}")
    }

    fn line(kind: &str) -> String {
        format!("{}\n", lc(kind))
    }

    /// T1: exhaustive equivalence with forward `split(b'\n')` line
    /// splitting — every byte string over {a, \n} of length 0..=8, at
    /// every chunk size from 1 to len+1, compared line-by-line with
    /// content and start offset against the independent reference.
    #[test]
    fn reverse_lines_matches_split_reference_exhaustively() {
        let reference = |bytes: &[u8]| -> Vec<(Vec<u8>, u64)> {
            let mut segments: Vec<(Vec<u8>, u64)> = Vec::new();
            let mut start = 0_usize;
            for (index, byte) in bytes.iter().enumerate() {
                if *byte == b'\n' {
                    segments.push((bytes[start..index].to_vec(), start as u64));
                    start = index + 1;
                }
            }
            segments.push((bytes[start..].to_vec(), start as u64));
            if segments.last().is_some_and(|(line, _)| line.is_empty()) {
                segments.pop();
            }
            segments.reverse();
            segments
        };
        for len in 0_usize..=8 {
            for bits in 0_u32..(1 << len) {
                let bytes: Vec<u8> = (0..len)
                    .map(|position| {
                        if bits & (1 << position) != 0 {
                            b'\n'
                        } else {
                            b'a'
                        }
                    })
                    .collect();
                let expected = reference(&bytes);
                for chunk_size in 1..=len + 1 {
                    let mut scanner = ReverseLines::new(
                        Cursor::new(bytes.clone()),
                        bytes.len() as u64,
                        chunk_size,
                    );
                    let mut actual = Vec::new();
                    while let Some(line) = scanner.next_line().expect("scanning succeeds") {
                        actual.push(line);
                    }
                    assert_eq!(
                        actual, expected,
                        "bytes {bytes:?} at chunk size {chunk_size}"
                    );
                }
            }
        }
    }

    /// T1b: a single line spanning more than three chunks is stitched
    /// byte-exactly, and the lines around it keep their offsets.
    #[test]
    fn reverse_lines_stitches_a_line_spanning_many_chunks() {
        let long = "b".repeat(100);
        let bytes = format!("header\n{long}\ntrailer").into_bytes();
        for chunk_size in [3, 7, 16] {
            let mut scanner =
                ReverseLines::new(Cursor::new(bytes.clone()), bytes.len() as u64, chunk_size);
            let mut lines = Vec::new();
            while let Some(line) = scanner.next_line().unwrap() {
                lines.push(line);
            }
            assert_eq!(lines.len(), 3, "three lines at chunk size {chunk_size}");
            assert_eq!(lines[0].0, b"trailer");
            assert_eq!(lines[0].1, (bytes.len() - "trailer".len()) as u64);
            assert_eq!(lines[1].0, long.as_bytes());
            assert_eq!(lines[1].1, 7);
            assert_eq!(lines[2].0, b"header");
            assert_eq!(lines[2].1, 0);
        }
    }

    /// T1c: `\r` is not special — CRLF line endings keep the carriage
    /// return at the end of the line bytes, like forward splitting does.
    #[test]
    fn reverse_lines_keeps_cr_in_crlf_line_endings() {
        let bytes = b"ab\r\ncd\r\n".to_vec();
        let mut scanner = ReverseLines::new(Cursor::new(bytes.clone()), bytes.len() as u64, 4);
        let mut lines = Vec::new();
        while let Some(line) = scanner.next_line().unwrap() {
            lines.push(line);
        }
        assert_eq!(
            lines,
            vec![(b"cd\r".to_vec(), 4_u64), (b"ab\r".to_vec(), 0_u64)]
        );
    }

    fn scan_bytes(bytes: &[u8], chunk_size: usize) -> (OpenWindowScan, u64) {
        let mut reader = counting(bytes);
        let len = bytes.len() as u64;
        let scan = scan_open_window(&mut reader, len, chunk_size).expect("the scan succeeds");
        (scan, reader.bytes_read)
    }

    /// T2: a boundary at offset 0 is still a boundary — the scan must
    /// consume the whole file to prove it — and a boundary-less file is
    /// scanned to its head in full.
    #[test]
    fn scan_open_window_boundary_at_zero_and_no_boundary() {
        let content = format!("{}{}", line("session_resumed"), line("forced_exit"));
        let (scan, bytes_read) = scan_bytes(content.as_bytes(), 8);
        assert!(scan.saw_forced_exit);
        assert!(!scan.saw_unclean_marker);
        assert_eq!(
            bytes_read,
            content.len() as u64,
            "proving the boundary sits at offset 0 consumes the whole file"
        );

        let content = format!("{}{}", line("forced_exit"), line("session_renamed"));
        let (scan, bytes_read) = scan_bytes(content.as_bytes(), 8);
        assert!(scan.saw_forced_exit);
        assert_eq!(
            bytes_read,
            content.len() as u64,
            "without any boundary the scan reads to the head of the file"
        );
    }

    /// T3: a boundary line straddling chunk boundaries is recognized —
    /// markers after it count, markers before it do not.
    #[test]
    fn scan_open_window_boundary_straddling_chunks() {
        // chunk 7 with a ~60-byte boundary line: the boundary always
        // straddles several chunks wherever it starts.
        let before = format!(
            "{}{}{}{}",
            line("forced_exit"),
            line("unclean_exit_detected"),
            "pad padding padding\n",
            line("session_resumed")
        );
        let (scan, _) = scan_bytes(before.as_bytes(), 7);
        assert!(
            !scan.saw_forced_exit && !scan.saw_unclean_marker,
            "markers before the boundary belong to the older opening"
        );

        let after = format!(
            "{}{}{}",
            line("session_resumed"),
            line("forced_exit"),
            line("unclean_exit_detected")
        );
        let (scan, _) = scan_bytes(after.as_bytes(), 7);
        assert!(scan.saw_forced_exit);
        assert!(scan.saw_unclean_marker);
    }

    /// T4: large agent-shaped records inside the window are classified
    /// by their `kind` alone — they never shadow or mimic markers.
    #[test]
    fn scan_open_window_large_agent_lines_in_window() {
        let pad = "x".repeat(200 * 1024);
        let agent = format!(
            "{{\"version\":1,\"kind\":\"agent\",\"timestamp_ms\":1,\"event\":{{\"pad\":\"{pad}\"}}}}\n"
        );
        let content = format!(
            "{}{}{}{}",
            line("session_resumed"),
            agent,
            agent,
            line("forced_exit")
        );
        let (scan, _) = scan_bytes(content.as_bytes(), 64 * 1024);
        assert!(scan.saw_forced_exit);
        assert!(
            !scan.saw_unclean_marker,
            "agent content never counts as a marker"
        );
    }

    /// T5: the verdict assembly truth table. This pins the pure
    /// function; parity itself is proven by the acquire-level
    /// characterization tests.
    #[test]
    fn exit_cause_from_truth_table() {
        use crate::stop_gate::ExitCause;
        let scan = |forced, unclean| OpenWindowScan {
            saw_forced_exit: forced,
            saw_unclean_marker: unclean,
        };
        assert_eq!(
            exit_cause_from(&scan(true, true), true),
            ExitCause::ForcedExit
        );
        assert_eq!(
            exit_cause_from(&scan(true, false), false),
            ExitCause::ForcedExit
        );
        assert_eq!(
            exit_cause_from(&scan(false, true), false),
            ExitCause::UncleanExit
        );
        assert_eq!(
            exit_cause_from(&scan(false, false), true),
            ExitCause::UncleanExit
        );
        assert_eq!(
            exit_cause_from(&scan(false, false), false),
            ExitCause::Unknown
        );
    }

    /// T6: `unterminated_tail` shape matrix — empty and LF-terminated
    /// inputs are `None`; a non-LF tail yields the exact fragment and
    /// start offset; the fragment is never empty.
    #[test]
    fn unterminated_tail_shapes() {
        for (bytes, chunk) in [
            (b"".to_vec(), 4),
            (b"aa\n".to_vec(), 4),
            (b"\n".to_vec(), 1),
        ] {
            let mut reader = counting(&bytes);
            let len = bytes.len() as u64;
            let tail = unterminated_tail(&mut reader, len, chunk).unwrap();
            assert!(tail.is_none(), "input {bytes:?} has no unterminated tail");
        }

        let content = b"header\npartial-tail".to_vec();
        let mut reader = counting(&content);
        let len = content.len() as u64;
        let (fragment, start) = unterminated_tail(&mut reader, len, 4)
            .unwrap()
            .expect("a non-LF tail is a fragment");
        assert_eq!(fragment, b"partial-tail");
        assert_eq!(start, 7);
        assert!(
            !fragment.is_empty(),
            "the contract never yields empty fragments"
        );

        let single = b"no-newline-at-all".to_vec();
        let mut reader = counting(&single);
        let len = single.len() as u64;
        let (fragment, start) = unterminated_tail(&mut reader, len, 4)
            .unwrap()
            .expect("a newline-less file is one fragment");
        assert_eq!(fragment, single);
        assert_eq!(start, 0);
    }

    /// T7: the tail fragment read is exactly `1 + c·ceil((F+1)/c)` bytes
    /// and independent of the padded history in front of it.
    #[test]
    fn unterminated_tail_read_bytes_exact_and_history_independent() {
        let chunk = 16_usize;
        let fragment = b"t".repeat(40); // F = 40 → 1 + 16·ceil(41/16) = 1 + 48 = 49
        let expected = 1 + chunk * (fragment.len() + 1).div_ceil(chunk);
        assert_eq!(expected, 49);
        for padding in [80_usize, 180] {
            let mut bytes = vec![b'p'; padding];
            bytes.extend_from_slice(b"\n");
            bytes.extend_from_slice(&fragment);
            let len = bytes.len() as u64;
            assert!(
                len >= (chunk * (fragment.len() + 1).div_ceil(chunk)) as u64,
                "the fixture satisfies the full-chunk precondition"
            );
            let mut reader = counting(&bytes);
            let tail = unterminated_tail(&mut reader, len, chunk)
                .unwrap()
                .expect("a tail fragment exists");
            assert_eq!(tail.0, fragment);
            assert_eq!(tail.1, padding as u64 + 1);
            assert_eq!(
                reader.bytes_read, expected as u64,
                "exact byte count at padding {padding}"
            );
            assert!(
                reader.bytes_read < len / 2,
                "the read stays a small bounded suffix of the file"
            );
        }
    }

    /// T8: the hot path stays a single byte — an LF-terminated file is
    /// `None` after reading exactly one byte, an empty file reads none.
    #[test]
    fn unterminated_tail_hot_path_reads_one_byte() {
        let content = format!("{}", line("session_created")).into_bytes();
        let mut reader = counting(&content);
        let len = content.len() as u64;
        assert!(unterminated_tail(&mut reader, len, 16).unwrap().is_none());
        assert_eq!(reader.bytes_read, 1, "the LF fast path reads one byte");

        let empty: Vec<u8> = Vec::new();
        let mut reader = counting(&empty);
        assert!(unterminated_tail(&mut reader, 0, 16).unwrap().is_none());
        assert_eq!(reader.bytes_read, 0, "an empty file reads nothing");
    }

    /// T9: the window scan reads exactly `c·ceil((W+1)/c)` bytes,
    /// independent of history padding — large agent lines inside the
    /// window are part of W and counted honestly.
    #[test]
    fn scan_open_window_read_bytes_exact_and_history_independent() {
        let chunk = 64_usize;
        let pad = "x".repeat(200 * 1024);
        let agent = format!(
            "{{\"version\":1,\"kind\":\"agent\",\"timestamp_ms\":1,\"event\":{{\"pad\":\"{pad}\"}}}}\n"
        );
        let window = format!(
            "{}{}{}",
            line("session_resumed"),
            agent,
            line("forced_exit")
        );
        // W = bytes from the boundary line start to EOF; the scan must
        // additionally cover the newline just before the boundary.
        let w = window.len();
        let expected = chunk * (w + 1).div_ceil(chunk);
        for padding_lines in [2_usize, 5] {
            let mut bytes = String::new();
            for _ in 0..padding_lines {
                bytes.push_str(&"p".repeat(4096));
                bytes.push('\n');
            }
            let padding_len = bytes.len();
            bytes.push_str(&window);
            let len = bytes.len() as u64;
            assert!(
                len >= expected as u64,
                "the fixture satisfies the full-chunk precondition"
            );
            let (scan, bytes_read) = scan_bytes(bytes.as_bytes(), chunk);
            assert!(scan.saw_forced_exit);
            assert_eq!(
                bytes_read, expected as u64,
                "exact byte count at {padding_lines} padding lines"
            );
            assert!(
                (bytes_read as usize) < padding_len + w,
                "the scan never reaches the whole file"
            );
        }
    }

    /// T10: without a boundary — or with the boundary at offset 0 — the
    /// scan reads exactly the whole file, no more and no less.
    #[test]
    fn scan_open_window_full_scan_reads_exactly_len() {
        let content = format!("{}{}", line("forced_exit"), line("session_renamed"));
        let (scan, bytes_read) = scan_bytes(content.as_bytes(), 64);
        assert!(scan.saw_forced_exit);
        assert_eq!(bytes_read, content.len() as u64);

        let content = format!("{}{}", line("session_created"), line("forced_exit"));
        let (scan, bytes_read) = scan_bytes(content.as_bytes(), 64);
        assert!(scan.saw_forced_exit);
        assert_eq!(bytes_read, content.len() as u64);
    }
}
