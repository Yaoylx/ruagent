//! The server-level lifecycle of the worker-activity lookback (design
//! `iphone-loading-design-20261203.md` §6): generations are OPEN FILES,
//! not paths. A generation file is created with an exclusive fresh UUID
//! name inside the server-private cache root and unlinked immediately,
//! inside the same closure that created it; everything after that —
//! every incremental append, every page — goes through the already
//! open file handle alone. Close, drop or a crash of every holder
//! releases the inode. Nothing is ever deleted by path and no
//! directory is ever recursively removed.
//!
//! Lifetimes have exactly one mechanism — reference counting — and one
//! rule: the per-task ENTRY anchors the current successful generation
//! (strongly); each session HOST holds the entries it uses (strongly);
//! the server registry holds entries only weakly. A failed build
//! unanchors its generation immediately: from then on only a reader
//! that already holds it (a finished page walk in the same request
//! chain) can still page its committed prefix; every new request
//! mints a fresh generation. A host close drops the host's entries;
//! when the last host and the last in-flight closure let go, the
//! entry, the generation and the file descriptor die together — no
//! user counters, no drop-time self-eviction, no lock games.
//!
//! Singleflight, per design §6, at the SERVER scope: one in-flight
//! build per `(project key, task id)` of this server process. Every
//! host of this server whose membership admits the task — parent and
//! fork alike — shares the same entry, the same generation and the
//! same in-flight build. Different server processes (stdio sidecar vs
//! daemon) can never corrupt each other: neither can observe the
//! other's unlinked files at all.
//!
//! Async shape: followers wait for the leader's outcome on a
//! `tokio::sync::Notify` — the async runtime, never a blocking-pool
//! thread — so a crowd of followers costs zero pool permits and cold
//! reads are never starved. Only real file IO enters the blocking
//! pool: the leader's build and each request's own bounded positional
//! page. Pagination never shares a seek cursor; builds append through
//! a positional writer created per build and dropped with it — the
//! projection state (open tool ids, tail buffer) is the only thing
//! retained across builds, exactly the memory design §6 budgets.

use crate::project::{ProjectIdentity, RuagentPaths};
use crate::protocol::is_valid_task_id;
use crate::worker::lookback::derived::{
    FRAGMENT_LINE_BYTES, PAGE_MAX_BYTES, Page, PageError, ReverseReader,
};
use crate::worker::lookback::source::{BuildStep, SourceBuildError, SourceBuilder};
use crate::worker::task::WorkTaskStore;
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};

/// The private cache root: `<ruagent home>/cache/worker-activity` —
/// flat and private to this program: generations are minted here and
/// nowhere else, and the startup sweep never descends into anything
/// else.
fn cache_root(paths: &RuagentPaths) -> PathBuf {
    paths.root().join("cache").join("worker-activity")
}

/// Verifies the private cache root and creates it when missing: 0700,
/// a real directory, no symlink anywhere between the home and the
/// root. Called BEFORE any file is created or removed inside, by
/// creation and sweep alike — an identity failure refuses the
/// operation rather than following a link outside the
/// program-controlled tree. Creation races are benign
/// (`create_dir_all` semantics).
pub(crate) fn trusted_cache_root(paths: &RuagentPaths) -> io::Result<PathBuf> {
    let root = cache_root(paths);
    // The trusted parent is verified BEFORE anything is created: a
    // symlinked ancestor (or a symlink already sitting at the root
    // path) must never steer creation into foreign territory. The
    // check walks from the root path up to the ruagent home —
    // everything that exists along the way must be a real directory.
    let mut ancestor = Some(root.as_path());
    while let Some(dir) = ancestor {
        if dir == paths.root() {
            break;
        }
        match std::fs::symlink_metadata(dir) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the worker-activity cache root or its ancestor is not a real directory",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        ancestor = dir.parent();
    }
    // Creation happens only into the verified parent chain — and on
    // unix private from the first instant.
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)?;
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(&root)?;
    // After creation the outcome itself is verified: creation raced or
    // pre-existing, the root must be a real private directory.
    let meta = std::fs::symlink_metadata(&root)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the worker-activity cache root is not a real directory",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o777 != 0o700 {
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(root)
}

/// Positional append writer of one build: writes at the committed end
/// offset with `pwrite`-class calls — never moved by, never moving,
/// the offset of any concurrent pagination. Created when a build
/// starts and dropped when it ends; nothing writer-shaped exists
/// between builds. Buffers at most `WRITE_THROUGH_BYTES` before going
/// to disk: the committed end never covers unflushed bytes anyway (it
/// advances only after `finish_build` returns), so writing through
/// early is free and a large first build never buffers its output.
pub(crate) struct PosWriter {
    file: Arc<std::fs::File>,
    at: u64,
    buffer: Vec<u8>,
    #[cfg(test)]
    faults: write_fault::Script,
}

const WRITE_THROUGH_BYTES: usize = 64 * 1024;

impl PosWriter {
    fn new(file: Arc<std::fs::File>, at: u64) -> Self {
        Self {
            file,
            at,
            buffer: Vec::new(),
            #[cfg(test)]
            faults: write_fault::Script::default(),
        }
    }

    /// Writes the buffered bytes out in full and only then advances
    /// the offset. The fault script — test-only, picked up with the
    /// writer for exactly this file — travels inside `self` into
    /// whatever thread performs the write, so it can never leak into
    /// or be stolen by an unrelated writer.
    fn push_through(&mut self) -> io::Result<()> {
        #[cfg(test)]
        write_all_at(&self.file, &self.buffer, self.at, Some(&mut self.faults))?;
        #[cfg(not(test))]
        write_all_at(&self.file, &self.buffer, self.at)?;
        self.at += self.buffer.len() as u64;
        self.buffer.clear();
        Ok(())
    }
}

impl Write for PosWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.buffer.extend_from_slice(bytes);
        if self.buffer.len() >= WRITE_THROUGH_BYTES {
            self.push_through()?;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.push_through()
    }
}

/// Writes `bytes` at `offset` in full: short writes continue within
/// the REMAINING slice at its advanced offset, and `Interrupted`
/// retries the remaining slice — exactly the retry contract of
/// `std::io::Write::write_all`, positional. Retrying inside this loop
/// is load-bearing: the error must never escape to a caller that
/// rewrites the whole line, because bytes already on disk would then
/// be written a second time (the torn-generation defect of the first
/// implementation). A permanent error is returned as-is: the caller
/// discards writer and generation rather than publishing.
fn write_all_at(
    file: &std::fs::File,
    mut bytes: &[u8],
    mut offset: u64,
    #[cfg(test)] mut faults: Option<&mut write_fault::Script>,
) -> io::Result<()> {
    while !bytes.is_empty() {
        #[allow(unused_mut)]
        let mut attempt: &[u8] = bytes;
        #[cfg(test)]
        if let Some(script) = faults.as_deref_mut() {
            match script.apply(attempt) {
                Ok(slice) => attempt = slice,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        #[cfg(unix)]
        let written = {
            use std::os::unix::fs::FileExt;
            match file.write_at(attempt, offset) {
                Ok(written) => written,
                // Interrupted after a partial write: the written part
                // was already accounted for by the previous iteration,
                // so the REMAINING slice simply retries.
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        };
        #[cfg(windows)]
        let written = {
            use std::os::windows::fs::FileExt;
            match file.seek_write(attempt, offset) {
                Ok(written) => written,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        };
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "the derived file accepted no bytes",
            ));
        }
        bytes = &bytes[written..];
        offset += written as u64;
    }
    Ok(())
}

/// Test-only scripted write faults, modelling what a real positional
/// write may legitimately do: accept fewer bytes than requested,
/// answer `Interrupted`, or fail permanently. A script is a plain
/// VALUE with no registry anywhere: the test hands it to the exact
/// object it targets — directly into the `PosWriter` under test, or
/// onto the one `Generation` instance whose build must act it out —
/// and it travels inside that object for exactly that object's
/// lifetime. Nothing is ever keyed by a task name or a raw descriptor,
/// so a fault can never be consumed, overwritten or inherited by an
/// unrelated writer, task, project or recycled file handle; a
/// generation dropped before its writer was ever constructed takes
/// its script with it.
#[cfg(test)]
pub(crate) mod write_fault {
    use std::collections::VecDeque;
    use std::io;

    enum Step {
        /// This write accepts at most this many bytes.
        Accept(usize),
        /// This write answers `Interrupted` (the caller retries the
        /// remaining slice, so exactly one such step is consumed per
        /// interruption).
        Interrupted,
        /// This write fails permanently.
        Permanent,
    }

    /// One writer-bound fault script: the steps this writer's
    /// positional writes still act out, in order. Owned by the writer
    /// itself, so its lifetime and its thread are exactly the
    /// writer's.
    #[derive(Default)]
    pub(crate) struct Script {
        steps: VecDeque<Step>,
    }

    impl Script {
        /// A short write of 13 bytes followed by `Interrupted` — the
        /// sequence a real short write followed by EINTR produces.
        pub(crate) fn short_then_interrupted() -> Self {
            Self {
                steps: VecDeque::from([Step::Accept(13), Step::Interrupted]),
            }
        }

        /// The first write fails permanently.
        pub(crate) fn permanent() -> Self {
            Self {
                steps: VecDeque::from([Step::Permanent]),
            }
        }

        /// Applies one scripted step to this write, returning the
        /// slice the write may actually attempt; no steps left means
        /// the write is untouched.
        pub(super) fn apply<'a>(&mut self, bytes: &'a [u8]) -> io::Result<&'a [u8]> {
            match self.steps.pop_front() {
                Some(Step::Accept(limit)) => Ok(&bytes[..limit.min(bytes.len())]),
                Some(Step::Interrupted) => Err(io::ErrorKind::Interrupted.into()),
                Some(Step::Permanent) => Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "injected permanent write failure",
                )),
                None => Ok(bytes),
            }
        }
    }
}

/// One derived generation: the open file handle IS the generation.
/// The UUID name existed only inside the creation closure. Strong
/// references — the anchoring entry, in-flight builds and readers —
/// are the sole lifetime: the last drop closes the descriptor and the
/// OS reclaims the unlinked inode.
pub(crate) struct Generation {
    uuid: String,
    file: Arc<std::fs::File>,
    /// Set when a reader proved the published contents corrupt (the
    /// committed end is not a line boundary, or bytes the end covers
    /// cannot be read back): the generation must never be anchored
    /// again, so the next claim mints fresh. Other holders keep their
    /// handle — only the anchoring is retired.
    retired: std::sync::atomic::AtomicBool,
    /// The incremental projection state, or `None` permanently once
    /// the generation completed or any build failed (poisoned). The
    /// mutex is held for the whole length of a build — the only
    /// accessor that needs inside — while `step` publishes through
    /// its own quick mutex, so readers never queue behind a build.
    builder: Mutex<Option<SourceBuilder>>,
    /// The last published build facts, only ever locked for quick
    /// copies and the final publish of a build.
    step: Mutex<BuildStep>,
    /// The write-fault script a test armed on THIS instance: taken by
    /// the first writer this generation's build constructs and owned
    /// by it from then on. Bound to the generation object itself —
    /// never to a task name, a descriptor or any registry — so the
    /// script dies with the generation and can never reach a writer
    /// of any other file, task or project, not even a re-minted
    /// generation of the very same task.
    #[cfg(test)]
    fault_script: Mutex<Option<write_fault::Script>>,
}

impl Generation {
    /// Arms this exact generation instance with a write-fault script
    /// the next build of it — and only of it — acts out. The binding
    /// is the object: no global state is involved at any point.
    #[cfg(test)]
    pub(crate) fn arm_write_fault(&self, script: write_fault::Script) {
        *crate::locked(&self.fault_script) = Some(script);
    }
}

impl std::fmt::Debug for SharedBuild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SharedBuild(..)")
    }
}

impl std::fmt::Debug for Built {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Built")
            .field("uuid", &self.generation.uuid)
            .field("end", &self.step.end)
            .finish()
    }
}

impl Generation {
    /// The generation identity (the minted UUID).
    pub(crate) fn uuid(&self) -> &str {
        &self.uuid
    }

    /// The open handle, exposed to crate tests so readers-of-record
    /// mechanics can be exercised exactly like a live page closure.
    #[cfg(test)]
    pub(crate) fn file_for_test(&self) -> &Arc<std::fs::File> {
        &self.file
    }
}

/// The anchor of an entry, for tests emulating what a live page
/// closure legitimately holds — nothing more.
#[cfg(test)]
pub(crate) fn anchor_of(entry: &Entry) -> Option<Arc<Generation>> {
    crate::locked(&entry.state).anchor.clone()
}

/// An IO-class lookback error, for tests publishing shared failures
/// through the real type.
#[cfg(test)]
pub(crate) fn io_error(kind: std::io::ErrorKind, message: &str) -> std::io::Error {
    std::io::Error::new(kind, message.to_owned())
}

impl std::fmt::Debug for Generation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Generation")
            .field("uuid", &self.uuid)
            .finish_non_exhaustive()
    }
}

impl Generation {
    /// Mints a fresh generation. The parent is verified BEFORE
    /// anything is created; the exclusive file is unlinked inside the
    /// same closure — on unix unlinking the open file is the defined
    /// lifetime mechanism, and a `NotFound` there just means the
    /// startup sweep already performed the same unlink, which is
    /// success, not an error. On filesystems where an open file
    /// cannot be unlinked the name stays, still private inside the
    /// 0700 root; nothing ever depends on it either way.
    pub(crate) fn create(paths: &RuagentPaths, task_id: &str) -> io::Result<Arc<Self>> {
        let root = trusted_cache_root(paths)?;
        let uuid = uuid::Uuid::new_v4().to_string();
        let name = root.join(format!("{uuid}.jsonl"));
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&name)?;
        match std::fs::remove_file(&name) {
            Ok(()) => {}
            // Already gone: the sweep performs the creator's own
            // unlink — the handle is unaffected either way.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) if cfg!(unix) => return Err(error),
            Err(_) => {}
        }
        Ok(Arc::new(Self {
            uuid,
            retired: std::sync::atomic::AtomicBool::new(false),
            file: Arc::new(file),
            builder: Mutex::new(Some(SourceBuilder::new(task_id))),
            step: Mutex::new(seed_step()),
            #[cfg(test)]
            fault_script: Mutex::new(None),
        }))
    }
}

/// The seed facts of a generation that has never built: nothing
/// committed, nothing observed. It is only ever published attached to
/// the first real build's step — the cache-hit path requires
/// `complete`.
fn seed_step() -> BuildStep {
    BuildStep {
        end: 0,
        read_through_ms: 0,
        complete: false,
        source_missing: true,
        never_started: false,
        source_len: None,
        trailing_partial: false,
        events_truncated: false,
        source_gap: None,
        bytes_read: 0,
    }
}

#[derive(Debug)]
pub(crate) enum LookbackError {
    Io(io::Error),
    Build(SourceBuildError),
    Page(PageError),
    /// The generation's published contents proved corrupt while
    /// paging — server-side damage (the committed end is not a line
    /// boundary, or bytes below it cannot be read back), NEVER a user
    /// error. The generation was unanchored by identity when this was
    /// produced, so the next request mints fresh and recovers.
    Corrupt(String),
    /// The leader's blocking work died without publishing — a panic
    /// or a lost closure; never silent, never an empty page.
    Join(String),
}

impl std::fmt::Display for LookbackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "lookback cache I/O failed: {error}"),
            Self::Build(error) => write!(f, "{error}"),
            Self::Page(error) => write!(f, "{error}"),
            Self::Corrupt(detail) => write!(f, "the derived generation is corrupt: {detail}"),
            Self::Join(error) => write!(f, "the lookback build failed to complete: {error}"),
        }
    }
}

impl std::error::Error for LookbackError {}

impl From<SourceBuildError> for LookbackError {
    fn from(error: SourceBuildError) -> Self {
        Self::Build(error)
    }
}

/// What a successful build published to everyone who shared it: the
/// generation plus the EXACT step snapshot the build produced.
/// Followers page against this snapshot, never a re-read.
pub(crate) struct Built {
    pub(crate) generation: Arc<Generation>,
    pub(crate) step: BuildStep,
}

type BuildOutcome = Result<Arc<Built>, Arc<LookbackError>>;

/// One in-flight build followers wait on. `notify` is a tokio
/// primitive: followers park on the ASYNC runtime and never occupy a
/// blocking-pool thread while they wait. The result is written —
/// under the mutex — before the notification, and waiters enroll
/// before they check, so no outcome can pass a waiter by (the same
/// ordering the previous implementation's audit verified for this
/// exact pattern).
pub(crate) struct SharedBuild {
    notify: tokio::sync::Notify,
    outcome: Mutex<Option<BuildOutcome>>,
}

impl SharedBuild {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            notify: tokio::sync::Notify::new(),
            outcome: Mutex::new(None),
        })
    }

    fn publish(&self, outcome: BuildOutcome) {
        *crate::locked(&self.outcome) = Some(outcome);
        self.notify.notify_waiters();
    }

    fn peek(&self) -> Option<BuildOutcome> {
        crate::locked(&self.outcome).clone()
    }

    /// Async wait for the outcome: enrolls before every check, so a
    /// publish landing between check and wait still wakes this waiter.
    pub(crate) async fn wait(&self) -> BuildOutcome {
        loop {
            let notified = self.notify.notified();
            if let Some(outcome) = self.peek() {
                return outcome;
            }
            notified.await;
        }
    }
}

/// One server's registry slot of `(project key, task id)`. The entry
/// anchors the current successful generation — the ONLY strong anchor
/// besides in-flight work — and hosts hold entries for the tasks they
/// use, so a generation lives exactly as long as some host or in-flight
/// closure needs it and dies with the last of them.
pub(crate) struct Entry {
    state: Mutex<EntryState>,
}

struct EntryState {
    /// The current successful generation, or `None` before the first
    /// success and after a failure unanchored it. Never a poisoned
    /// generation.
    anchor: Option<Arc<Generation>>,
    building: Option<Arc<SharedBuild>>,
}

impl Entry {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(EntryState {
                anchor: None,
                building: None,
            }),
        })
    }
}

/// The per-server registry: canonical weak map of entries. Only
/// admission touches it; dead entries are dropped opportunistically —
/// they are a few dozen bytes and vanish with their last user either
/// way, so no scavenger exists.
pub(crate) struct ActivityRegistry {
    pub(crate) paths: RuagentPaths,
    entries: Mutex<HashMap<(String, String), Weak<Entry>>>,
    /// Admissions since the last amortized sweep; crossing the
    /// threshold sweeps the dead slots once. Counting admissions
    /// rather than scanning per request keeps the common path O(1)
    /// while bounding dead memory: at most a threshold of dead slots
    /// survives past their last user, and live entries — of this or
    /// any other host — are never touched (weak upgrade is the exact
    /// liveness test, no guessing).
    since_sweep: std::sync::atomic::AtomicUsize,
}

/// After this many distinct-key insertions the registry sweeps its
/// dead slots once — amortized O(1) per insertion, never a per-request
/// full-table scan, never unbounded growth of dead memory.
const SWEEP_EVERY_INSERTS: usize = 64;

impl ActivityRegistry {
    pub(crate) fn new(paths: RuagentPaths) -> Self {
        Self {
            paths,
            entries: Mutex::new(HashMap::new()),
            since_sweep: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// The canonical entry of this task for this server: existing and
    /// alive, or a fresh one. Dead slots of the SAME key are dropped as
    /// they are met; the amortized sweep handles the rest.
    pub(crate) fn entry(&self, project_key: &str, task_id: &str) -> Arc<Entry> {
        let key = (project_key.to_owned(), task_id.to_owned());
        if self
            .since_sweep
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1
            >= SWEEP_EVERY_INSERTS
        {
            self.since_sweep
                .store(0, std::sync::atomic::Ordering::Relaxed);
            crate::locked(&self.entries).retain(|_, weak| weak.upgrade().is_some());
        }
        let mut entries = crate::locked(&self.entries);
        if let Some(existing) = entries.get(&key) {
            if let Some(entry) = existing.upgrade() {
                return entry;
            }
            entries.remove(&key);
        }
        let entry = Entry::new();
        entries.insert(key, Arc::downgrade(&entry));
        entry
    }

    /// Test-only visibility into reclamation.
    #[cfg(test)]
    pub(crate) fn live_entries_for_test(&self) -> usize {
        crate::locked(&self.entries)
            .values()
            .filter(|weak| weak.upgrade().is_some())
            .count()
    }

    /// Test-only visibility into table size (live and dead slots).
    #[cfg(test)]
    pub(crate) fn slots_for_test(&self) -> usize {
        crate::locked(&self.entries).len()
    }
}

/// The host-side admission of one task's entry: the host's own table
/// first (one entry per task per host), the server registry for the
/// canonical one. Pure memory — no IO — safe inside and outside the
/// blocking pool alike.
pub(crate) fn anchor_entry(
    host_entries: &Mutex<HashMap<String, Arc<Entry>>>,
    registry: &Arc<ActivityRegistry>,
    project_key: &str,
    task_id: &str,
) -> Arc<Entry> {
    if let Some(entry) = crate::locked(host_entries).get(task_id) {
        return Arc::clone(entry);
    }
    let entry = registry.entry(project_key, task_id);
    crate::locked(host_entries).insert(task_id.to_owned(), Arc::clone(&entry));
    entry
}

/// The leader's publication guarantee: anything that kills the
/// blocking closure mid-build — a panic above all — still answers
/// every follower with an honest error instead of stranding them on
/// the notify. `defuse` after the real publish.
struct PublishGuard<'a> {
    entry: &'a Entry,
    shared: &'a Arc<SharedBuild>,
    armed: bool,
}

impl Drop for PublishGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.entry.finish_build(
                self.shared,
                Err(Arc::new(LookbackError::Join(
                    "the leader's build ended without a result".into(),
                ))),
            );
        }
    }
}

/// The singleflight decision of one admission, as a pure-memory step —
/// separated from the build so callers (and tests) can drive the
/// leader/follower mechanics explicitly. `Hit` needs no build at all
/// (a complete generation, membership already checked); `Leader`
/// hands over the generation and the shared slot the leader MUST
/// finish through `Entry::finish_build`; `Follower` waits async.
#[derive(Debug)]
pub(crate) enum Claim {
    Hit(Arc<Built>),
    /// Leads the next build of an EXISTING anchored generation. The
    /// leader must finish through `Entry::finish_build` — its panic
    /// guard does so even then.
    Leader(Arc<Generation>, Arc<SharedBuild>),
    /// No generation is anchored: this claim mints one through
    /// `Entry::mint` (the file creation happens OUTSIDE the entry
    /// lock, inside the leader's own blocking work) and then leads
    /// exactly like `Leader`. A mint failure is published through the
    /// same shared slot, so joiners share the outcome identically.
    Mint(Arc<SharedBuild>),
    Follower(Arc<SharedBuild>),
}

impl Entry {
    /// The atomic singleflight decision: exactly one caller becomes
    /// the leader of the next build; everyone else follows the shared
    /// slot. Complete generations hit without any build — the caller
    /// ran membership before this, so the hit never skips
    /// authorization. PURE MEMORY: no file IO happens under the entry
    /// lock — a generation missing entirely yields `Mint`, and the
    /// creation itself runs outside the lock through `mint`.
    pub(crate) fn claim(self: &Arc<Self>) -> Claim {
        let mut state = crate::locked(&self.state);
        if let Some(building) = &state.building {
            return Claim::Follower(Arc::clone(building));
        }
        let shared = SharedBuild::new();
        state.building = Some(Arc::clone(&shared));
        match state.anchor.as_ref().cloned() {
            None => Claim::Mint(shared),
            Some(generation) => {
                let step = crate::locked(&generation.step).clone();
                if step.complete {
                    state.building = None;
                    return Claim::Hit(Arc::new(Built { generation, step }));
                }
                Claim::Leader(generation, shared)
            }
        }
    }

    /// The mint half of a `Mint` claim, OUTSIDE every lock: create the
    /// generation file, publish it as the anchor while the build slot
    /// is still held — so the generation is strongly held throughout
    /// its own build and joiners of the slot share this exact
    /// generation — and hand the leader its pieces. The build slot
    /// was registered before this runs, so every concurrent claim
    /// joined the SAME outcome; a creation failure is the leader's
    /// outcome to publish, shared by all of them identically.
    pub(crate) fn mint(
        self: &Arc<Self>,
        paths: &RuagentPaths,
        task_id: &str,
    ) -> Result<Arc<Generation>, Arc<LookbackError>> {
        let generation = Generation::create(paths, task_id)
            .map_err(|error| Arc::new(LookbackError::Io(error)))?;
        let mut state = crate::locked(&self.state);
        debug_assert!(state.anchor.is_none(), "the mint slot is exclusive");
        state.anchor = Some(Arc::clone(&generation));
        Ok(generation)
    }

    /// Unanchors `generation` ONLY if it is still the current anchor —
    /// identity-compared, so a rebuilt newer generation or another
    /// reader's correct generation is never evicted by a stale
    /// corruption verdict. The generation itself is marked retired so
    /// `finish_build` can never re-anchor it either.
    pub(crate) fn retire_anchor(&self, generation: &Arc<Generation>) {
        generation
            .retired
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let mut state = crate::locked(&self.state);
        if state
            .anchor
            .as_ref()
            .is_some_and(|anchor| Arc::ptr_eq(anchor, generation))
        {
            state.anchor = None;
        }
    }

    /// The leader's completion: the outcome every follower shares,
    /// published BEFORE the slot frees. A failed build unanchors
    /// immediately — the anchor can only be this build's own
    /// generation or already `None` (the build slot is exclusive), so
    /// clearing it cannot evict a newer generation. A success anchors
    /// the built generation unless a corruption verdict retired it
    /// mid-build.
    pub(crate) fn finish_build(&self, shared: &Arc<SharedBuild>, outcome: BuildOutcome) {
        {
            let mut state = crate::locked(&self.state);
            match &outcome {
                Ok(built) => {
                    if !built
                        .generation
                        .retired
                        .load(std::sync::atomic::Ordering::SeqCst)
                    {
                        state.anchor = Some(Arc::clone(&built.generation));
                    }
                }
                Err(_) => state.anchor = None,
            }
            state.building = None;
        }
        shared.publish(outcome);
    }
}

/// What the blocking first pass of one request decided.
#[derive(Debug)]
pub(crate) enum FirstPass {
    /// This request was the leader (or hit a complete generation):
    /// build and page are done inside the closure.
    Done { built: Arc<Built>, page: Page },
    /// Another request leads the build right now: wait for its
    /// outcome on the async runtime, then page with it.
    Follower(Arc<SharedBuild>),
    /// Not a member of the calling session — nothing was started.
    NotMember,
    /// The leader's own build failed; followers share the same error.
    Failed(Arc<LookbackError>),
}

/// The blocking first pass of one `worker/activity` request:
/// membership FIRST (the membership snapshot plus this task's own
/// single authoritative read — the same rule `worker/get` applies —
/// before any source is measured or any generation minted), then the
/// server-wide singleflight decision, then — for the leader — the
/// build and this request's own positional page, all inside this one
/// closure. `anchor` supplies the host-side entry admission and runs
/// only after membership passed, so refused tasks never pollute any
/// table.
pub(crate) fn activity_first_pass(
    registry: &Arc<ActivityRegistry>,
    project: &ProjectIdentity,
    membership: &crate::worker::membership::TaskMembership,
    task_id: &str,
    before: Option<u64>,
    max_bytes: u64,
    anchor: impl FnOnce() -> Arc<Entry>,
) -> FirstPass {
    if !(FRAGMENT_LINE_BYTES as u64..=PAGE_MAX_BYTES as u64).contains(&max_bytes) {
        return FirstPass::Failed(Arc::new(LookbackError::Page(PageError::BudgetOutOfRange {
            max_bytes,
        })));
    }
    if !is_valid_task_id(task_id) {
        return FirstPass::NotMember;
    }
    let member = match membership.record(task_id) {
        Ok(member) => member,
        Err(error) => {
            return FirstPass::Failed(Arc::new(LookbackError::Build(
                SourceBuildError::InconsistentRecord(format!("membership record: {error}")),
            )));
        }
    };
    if member.is_none() {
        return FirstPass::NotMember;
    }
    let entry = anchor();
    match entry.claim() {
        Claim::Follower(shared) => FirstPass::Follower(shared),
        Claim::Hit(built) => match paginate_guarded(&entry, &built, before, max_bytes) {
            Ok(page) => FirstPass::Done { built, page },
            Err(error) => FirstPass::Failed(Arc::new(error)),
        },
        claim => {
            let (generation, shared) = match claim {
                Claim::Leader(generation, shared) => (generation, shared),
                Claim::Mint(shared) => {
                    // Mint OUTSIDE the entry lock, inside this blocking
                    // work: the shared slot was already registered, so
                    // concurrent claims join this exact outcome — a
                    // creation failure publishes through the same slot.
                    // The guard covers exactly the mint: a panic there
                    // still answers every follower.
                    let minted = {
                        let mut guard = PublishGuard {
                            entry: &entry,
                            shared: &shared,
                            armed: true,
                        };
                        let minted = entry.mint(&registry.paths, task_id);
                        guard.armed = false;
                        minted
                    };
                    match minted {
                        Ok(generation) => (generation, shared),
                        Err(error) => {
                            entry.finish_build(&shared, Err(Arc::clone(&error)));
                            return FirstPass::Failed(error);
                        }
                    }
                }
                Claim::Hit(_) | Claim::Follower(_) => unreachable!("matched above"),
            };
            let mut guard = PublishGuard {
                entry: &entry,
                shared: &shared,
                armed: true,
            };
            let outcome = match run_build(&generation, project, &registry.paths) {
                Ok(step) => Ok(Arc::new(Built {
                    generation: Arc::clone(&generation),
                    step,
                })),
                Err(error) => Err(Arc::new(error)),
            };
            let result = match &outcome {
                Ok(built) => match paginate_guarded(&entry, built, before, max_bytes) {
                    Ok(page) => FirstPass::Done {
                        built: Arc::clone(built),
                        page,
                    },
                    Err(error) => FirstPass::Failed(Arc::new(error)),
                },
                Err(error) => FirstPass::Failed(Arc::clone(error)),
            };
            entry.finish_build(&shared, outcome);
            guard.armed = false;
            result
        }
    }
}

/// One bounded positional page of a built generation — at most
/// `maxBytes + 1` bytes, independent offsets, no shared cursor.
pub(crate) fn paginate(
    built: &Built,
    before: Option<u64>,
    max_bytes: u64,
) -> Result<Page, LookbackError> {
    let mut reader = ReverseReader::new(Arc::clone(&built.generation.file));
    reader
        .paginate(built.step.end, before, max_bytes)
        .map_err(LookbackError::Page)
}

/// `paginate` plus the server-damage verdict: a bad user cursor stays
/// the user's parameter error, but corruption of the SERVER's own
/// published facts — the committed end failing to sit on a line
/// boundary whether it arrived as the default cursor or as the
/// explicit `before` equal to this build's own published end, bytes
/// below the end unreadable back, a line over the fragment limit —
/// is an internal error, and the generation is retired through
/// `entry` BY IDENTITY: only if it is still the anchor, never
/// touching a rebuilt newer generation or a correct generation
/// another host anchored since. Recovery is the next request minting
/// fresh; other holders of the corrupt file keep reading honest
/// errors instead of silent half-data. A `before` beyond the end or
/// mid-line inside healthy content stays the user's parameter error
/// and retires nothing.
pub(crate) fn paginate_guarded(
    entry: &Arc<Entry>,
    built: &Built,
    before: Option<u64>,
    max_bytes: u64,
) -> Result<Page, LookbackError> {
    match paginate(built, before, max_bytes) {
        Ok(page) => Ok(page),
        Err(error) => {
            let corrupt = match &error {
                LookbackError::Page(PageError::BeforeNotALineStart { before: bad }) => {
                    // The published end not being a line start is the
                    // server's own damage however the position
                    // arrived: omitted (the default cursor IS the end)
                    // or supplied by a client echoing the end a
                    // previous page told it. Positions strictly inside
                    // the file — beyond the end or mid-line — are the
                    // caller's own bad cursor instead.
                    before.is_none() || *bad == built.step.end
                }
                LookbackError::Page(PageError::LineExceedsFragmentLimit) => true,
                LookbackError::Page(PageError::Io(io)) => io.kind() == io::ErrorKind::UnexpectedEof,
                _ => false,
            };
            if corrupt {
                entry.retire_anchor(&built.generation);
                Err(LookbackError::Corrupt(format!(
                    "generation {} published end {} but {error}",
                    built.generation.uuid, built.step.end
                )))
            } else {
                Err(error)
            }
        }
    }
}

/// One incremental build of the generation: a fresh positional writer
/// at the committed end, created for this build and dropped with it.
/// Completion releases the projection state per design; failure
/// poisons the builder permanently.
pub(crate) fn run_build(
    generation: &Arc<Generation>,
    project: &ProjectIdentity,
    paths: &RuagentPaths,
) -> Result<BuildStep, LookbackError> {
    let store = WorkTaskStore::read_only(paths, project.clone());
    let mut builder_slot = crate::locked(&generation.builder);
    let Some(builder) = builder_slot.as_mut() else {
        // The generation completed and released its projection; the
        // fast path answers those without building, so reaching here
        // means a caller raced the completion — the frozen step is
        // the honest answer either way.
        return Ok(crate::locked(&generation.step).clone());
    };
    let end = crate::locked(&generation.step).end;
    let mut writer = PosWriter::new(Arc::clone(&generation.file), end);
    // The instance handover: a test-armed script moves from this
    // exact generation object into the writer this build alone owns —
    // once, so a re-arm is required for every further build, and no
    // other object can ever hold it.
    #[cfg(test)]
    if let Some(script) = crate::locked(&generation.fault_script).take() {
        writer.faults = script;
    }
    let step = builder
        .build(&store, &mut writer)
        .map_err(LookbackError::Build)?;
    drop(writer);
    *crate::locked(&generation.step) = step.clone();
    if step.complete {
        *builder_slot = None;
    }
    Ok(step)
}

// ---------- crash-window sweep ----------

/// What the daemon-startup sweep did, for its log line.
#[derive(Debug, Default)]
pub(crate) struct SweepReport {
    pub(crate) removed: u64,
    /// Anything that is not a proven crash-window leftover: unknown
    /// names, non-empty files, non-regular entries, unreadable data.
    pub(crate) skipped: u64,
}

/// Removes ONLY the crash leftovers of this module's own create-unlink
/// window: empty regular files named exactly `<canonical uuid>.jsonl`
/// directly inside the verified private cache root. Empty is
/// load-bearing proof: between `create_new` and `unlink` the file
/// necessarily has zero bytes, so an empty UUID-named file can ONLY be
/// that window's leftover (or the still-open file of a concurrent
/// creator — whose removal performs the creator's own unlink
/// harmlessly early: the creator keeps its handle, writes nothing by
/// path, and treats an already-removed name as success). The parent is
/// verified before anything is touched, nothing outside it is ever
/// read, non-empty files, foreign names, symlinks and directories are
/// skipped untouched, and the sweep never recurses.
pub(crate) fn sweep_crash_leftovers(paths: &RuagentPaths) -> io::Result<SweepReport> {
    let mut report = SweepReport::default();
    let root = match trusted_cache_root(paths) {
        Ok(root) => root,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(report),
        Err(error) => return Err(error),
    };
    let entries = std::fs::read_dir(&root)?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            report.skipped += 1;
            continue;
        };
        if !is_generation_name(name) {
            report.skipped += 1;
            continue;
        }
        // symlink_metadata: a link is foreign even if its target would
        // look right — this program never creates links here.
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            report.skipped += 1;
            continue;
        };
        if !meta.file_type().is_file() || meta.len() != 0 {
            report.skipped += 1;
            continue;
        }
        match std::fs::remove_file(entry.path()) {
            Ok(()) => report.removed += 1,
            Err(_) => report.skipped += 1,
        }
    }
    Ok(report)
}

/// Exactly the canonical hyphenated-uuid name this module mints.
fn is_generation_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".jsonl") else {
        return false;
    };
    uuid::Uuid::parse_str(stem)
        .map(|uuid| uuid.to_string() == stem)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::activity::DisplayDelta;
    use crate::worker::lookback::derived::DerivedWriter;

    /// The reference bytes of one delta stream, written through the
    /// real writer machinery into memory — never touched by the fault
    /// script because the fault lives in `write_all_at`, which only
    /// `PosWriter` uses.
    fn reference_image(deltas: &[DisplayDelta]) -> (Vec<u8>, u64) {
        let mut projection = DerivedWriter::new();
        let mut sink = Vec::new();
        for delta in deltas {
            projection.push(&mut sink, delta).unwrap();
        }
        let end = projection.finish_build(&mut sink).unwrap();
        (sink, end)
    }

    fn write_through_poswriter(
        file: Arc<std::fs::File>,
        script: write_fault::Script,
        deltas: &[DisplayDelta],
    ) -> (u64, u64) {
        let mut projection = DerivedWriter::new();
        let mut writer = PosWriter::new(file, 0);
        writer.faults = script;
        for delta in deltas {
            projection.push(&mut writer, delta).unwrap();
        }
        let end = projection.finish_build(&mut writer).unwrap();
        let published = projection.end();
        (end, published)
    }

    /// A short write followed by `Interrupted` must be invisible: the
    /// retry continues within the REMAINING slice at the advanced
    /// offset, so the file is byte-identical to the reference image —
    /// physical length, contents and every legal backward page. The
    /// defect this guards duplicated the retried line: the published
    /// end no longer matched the file and the newest page was torn.
    #[test]
    fn short_write_then_interrupted_retries_inside_the_remaining_slice() {
        let tree = crate::testing::util::TempTree::unique("poswriter-retry");
        let path = tree.path().join("derived.jsonl");
        let file = Arc::new(
            std::fs::File::options()
                .create_new(true)
                .read(true)
                .write(true)
                .open(&path)
                .unwrap(),
        );
        // Large enough that the write-through flush crosses several
        // positional writes, so the scripted short write and the
        // interruption land inside real flush traffic.
        let deltas = [
            DisplayDelta::Text("payload".repeat(24_444)),
            DisplayDelta::Thinking("thought".repeat(9_000)),
        ];
        let (reference, expected_end) = reference_image(&deltas);
        let (end, published) = write_through_poswriter(
            Arc::clone(&file),
            write_fault::Script::short_then_interrupted(),
            &deltas,
        );
        assert_eq!(end, expected_end, "the published end is the reference end");
        assert_eq!(published, expected_end);
        let physical = file.metadata().unwrap().len();
        assert_eq!(
            physical, expected_end,
            "no byte was written twice: the physical length IS the committed length"
        );
        use std::os::unix::fs::FileExt;
        let mut actual = vec![0u8; end as usize];
        file.read_exact_at(&mut actual, 0).unwrap();
        assert_eq!(actual, reference, "byte-identical to the reference image");
        // Legal pagination over the real handle: the newest page must
        // be well-formed and paging backwards must tile the file.
        let mut reader = ReverseReader::new(Arc::clone(&file));
        let newest = reader
            .paginate(end, None, FRAGMENT_LINE_BYTES as u64)
            .expect("the default cursor is a line start of the server's own file");
        assert!(!newest.lines.is_empty());
        assert_eq!(newest.e, end);
        let mut before = Some(newest.b);
        let mut tiled = newest.e - newest.b;
        let mut steps = 0;
        while let Some(cursor) = before {
            steps += 1;
            assert!(steps < 10_000, "paging advances");
            if cursor == 0 {
                break;
            }
            let page = reader
                .paginate(end, Some(cursor), PAGE_MAX_BYTES as u64)
                .expect("every earlier page is valid");
            tiled += page.e - page.b;
            before = (page.b != 0).then_some(page.b);
        }
        assert_eq!(
            tiled, end,
            "the backward walk tiles the whole committed image"
        );
    }

    /// A permanent write error propagates out of the write path: the
    /// build fails, nothing is published as a healthy generation, and
    /// the counter never claims bytes the file does not hold.
    #[test]
    fn permanent_write_error_propagates_and_poisons() {
        let tree = crate::testing::util::TempTree::unique("poswriter-permanent");
        let path = tree.path().join("derived.jsonl");
        let file = Arc::new(
            std::fs::File::options()
                .create_new(true)
                .read(true)
                .write(true)
                .open(&path)
                .unwrap(),
        );
        let deltas = [DisplayDelta::Text("payload".repeat(24_444))];
        let mut projection = DerivedWriter::new();
        let mut writer = PosWriter::new(file, 0);
        writer.faults = write_fault::Script::permanent();
        let error = projection
            .push(&mut writer, &deltas[0])
            .expect_err("the permanent failure surfaces at the first write-through");
        assert!(
            matches!(error, crate::worker::lookback::derived::WriteError::Io(_)),
            "{error}"
        );
        assert!(matches!(
            projection.finish_build(&mut writer).unwrap_err(),
            crate::worker::lookback::derived::WriteError::Poisoned
        ));
        assert_eq!(
            projection.end(),
            0,
            "a poisoned projection publishes nothing"
        );
    }

    /// The amortized dead-slot sweep: many distinct keys whose entries
    /// died do not accumulate in the table, while a live entry of
    /// another key — the other host still holding it — is never
    /// evicted by the sweep.
    #[test]
    fn registry_sweeps_dead_slots_amortized_and_keeps_live_hosts() {
        let tree = crate::testing::util::TempTree::unique("registry-sweep");
        let paths = crate::project::RuagentPaths::from_root_for_test(tree.path().join("home"));
        let registry = ActivityRegistry::new(paths);
        // One entry stays alive — a second host of the same server.
        let alive = registry.entry("project", "alive");
        for id in 0..300 {
            drop(registry.entry("project", &format!("dead-{id}")));
        }
        assert_eq!(
            registry.live_entries_for_test(),
            1,
            "only the held entry lives"
        );
        assert!(
            registry.slots_for_test() <= SWEEP_EVERY_INSERTS + 1,
            "dead slots are swept amortized, never unbounded: {} slots",
            registry.slots_for_test()
        );
        // The live entry resolves to the SAME object — the sweep
        // never confused generations or evicted a live host.
        assert!(
            Arc::ptr_eq(&registry.entry("project", "alive"), &alive),
            "the surviving host keeps its canonical entry"
        );
    }

    /// Fault binding is per exact writer instance: the script one
    /// writer carries must act out in that writer alone — the defect
    /// of every registry-shaped injection, where the wrong build
    /// absorbed the injected failure and the intended one published
    /// healthy. One-way interleaving: all writers created and armed
    /// up front, the unrelated write first, the intended write second.
    #[test]
    fn write_faults_are_bound_to_their_own_writer() {
        let tree = crate::testing::util::TempTree::unique("poswriter-binding");
        let files: Vec<Arc<std::fs::File>> = ["intended", "unrelated"]
            .iter()
            .map(|name| {
                Arc::new(
                    std::fs::File::options()
                        .create_new(true)
                        .read(true)
                        .write(true)
                        .open(tree.path().join(format!("{name}.jsonl")))
                        .unwrap(),
                )
            })
            .collect();
        let deltas = [DisplayDelta::Text("payload".repeat(24_444))];
        // The UNRELATED writer goes first: it acts out only its own
        // script (short write + interruption, retried correctly), and
        // the permanent fault never reaches it.
        let (reference, expected_end) = reference_image(&deltas);
        let (end, _) = write_through_poswriter(
            Arc::clone(&files[1]),
            write_fault::Script::short_then_interrupted(),
            &deltas,
        );
        assert_eq!(
            end, expected_end,
            "the unrelated writer is healthy after retries"
        );
        use std::os::unix::fs::FileExt;
        let mut actual = vec![0u8; end as usize];
        files[1].read_exact_at(&mut actual, 0).unwrap();
        assert_eq!(
            actual, reference,
            "byte-identical reference on the retried file"
        );
        // The intended writer acts out exactly its own permanent fault.
        let mut projection = DerivedWriter::new();
        let mut writer = PosWriter::new(Arc::clone(&files[0]), 0);
        writer.faults = write_fault::Script::permanent();
        assert!(
            projection.push(&mut writer, &deltas[0]).is_err(),
            "the permanent fault hits exactly its own writer"
        );
        // And a writer nobody armed anything for is untouched even
        // afterwards — no state of any kind crosses objects.
        let (end, _) = write_through_poswriter(
            Arc::clone(&files[1]),
            write_fault::Script::default(),
            &deltas,
        );
        assert_eq!(end, expected_end);
    }
}
