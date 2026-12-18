use crate::process::ProcessIdentity;
use crate::project::{ProjectIdentity, RuagentPaths};
use crate::worker::candidate::{CandidateState, WorkBaseline, capture_candidate};
use crate::worker::stop::StopReason;
use crate::worker::{
    CheckoutMode, WorkAgentError, WorkRequest, WorkResult, WorkStatus, WorkerSession,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// `load_resume_source` split by cause: `Io` is a broken or missing
/// record file (I/O or corruption — propagated by the chain validation,
/// never read as a negative), `NotResumable` is the legitimate chain
/// state of a record that reads fine but does not satisfy the
/// resumability conditions.
enum ResumeSourceFailure {
    NotResumable(String),
    Io(io::Error),
}
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

pub(crate) const WORK_TASK_SCHEMA_VERSION: u32 = 11;

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WorkTaskStatus {
    Pending,
    Running,
    Completed,
    Failed,
    NeedsReview,
    Interrupted,
    Unknown,
    Abandoned,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct CheckoutRecord {
    pub(crate) mode: CheckoutMode,
    pub(crate) path: Option<PathBuf>,
    pub(crate) branch: Option<String>,
}

/// The user-readable terminal note `record_stop` writes into
/// `last_error` of an interrupted task. One fixed string, free of any
/// path or host detail; exported so the remote row projection can
/// recognize exactly this user-facing stop reason.
pub(crate) const INTERRUPTED_STOP_NOTE: &str = "ruagent's stop check passed for this interrupted task (it covers only processes the backend recorded; depending on the backend and the verdict it may have passed without observing any exit). Earlier dispatch may have executed. Resume with new instructions, never replay it automatically.";

/// The stop note an older schema version (the ancestor records of
/// 79759319, schema 11 — still readable by this store) persisted into
/// `last_error`. Its wording differs from today's but carries the same
/// fixed user-facing meaning; records written with it are part of
/// today's supported task records, so the remote row projection
/// recognizes this exact text verbatim as well.
pub(crate) const INTERRUPTED_STOP_NOTE_LEGACY: &str = "Process cleanup confirmed after interruption; earlier dispatch may have executed. Resume with new instructions, never replay it automatically.";

/// The one-line encoding of a `received/content.jsonl` record
/// (`{"field","value"}` without the newline), shared with projection
/// tests so fixture files are byte-identical to what `save_received`
/// writes.
pub(crate) fn encode_received_line(record: &serde_json::Value) -> String {
    serde_json::to_string(record).expect("received record encodes as JSON")
}

/// The stop that reached a worker, persisted with its cause.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StopRequestRecord {
    /// `manual_stop` | `graceful_exit` | `unknown`.
    pub(crate) cause: String,
    pub(crate) at_ms: u64,
}

/// The one backend state a task carries. The disk shape keeps the six
/// per-backend keys of the legacy record — serde never sees this enum —
/// but inside the store exactly one variant can exist, and every write
/// goes through `set_backend`, which refuses to mix them.
#[derive(Clone, Debug)]
pub(crate) enum BackendState {
    // Boxed: the records differ by 300+ bytes, so boxing keeps the
    // enum itself pointer-sized (cloning still deep-clones the boxed
    // record — it only stops moving a kilobyte through the enum).
    Claude(Box<crate::worker::backend::claude::ClaudeTaskRecord>),
    Codex(Box<crate::worker::backend::codex::CodexTaskRecord>),
    Antigravity(Box<crate::worker::backend::antigravity::AntigravityTaskRecord>),
    Grok(Box<crate::worker::backend::grok::GrokTaskRecord>),
    Pi(Box<crate::worker::backend::pi::PiTaskRecord>),
    Generic(Box<crate::worker::backend::generic::GenericTaskRecord>),
}

impl BackendState {
    pub(crate) fn backend(&self) -> crate::worker::Backend {
        match self {
            Self::Claude(_) => crate::worker::Backend::Claude,
            Self::Codex(_) => crate::worker::Backend::Codex,
            Self::Antigravity(_) => crate::worker::Backend::Antigravity,
            Self::Grok(_) => crate::worker::Backend::Grok,
            Self::Pi(_) => crate::worker::Backend::Pi,
            Self::Generic(_) => crate::worker::Backend::Generic,
        }
    }
}

/// The task record shape shared by the domain record and the on-disk
/// transfer type: every field except the backend slots is identical.
/// `B` is `BackendField` in the domain (at most one backend, never
/// deserializable) and `BackendSlots` on disk (the six legacy keys,
/// never serializable).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct TaskRecordFields<B> {
    pub(crate) schema_version: u32,
    pub(crate) task_id: String,
    pub(crate) project: ProjectIdentity,
    pub(crate) owner_run_id: Option<String>,
    #[serde(default)]
    pub(crate) session_id: Option<String>,
    pub(crate) request: WorkRequest,
    pub(crate) checkout: CheckoutRecord,
    pub(crate) status: WorkTaskStatus,
    pub(crate) attempt: u32,
    pub(crate) created_at_ms: u64,
    pub(crate) updated_at_ms: u64,
    pub(crate) last_result: Option<WorkResult>,
    pub(crate) last_error: Option<String>,
    pub(crate) candidate: CandidateState,
    /// The backend state, occupying the position of the legacy
    /// `pi`..`grok` keys: serialized flattened, with the keys in the
    /// same fixed order and every key written, `None` as `null`.
    #[serde(flatten)]
    pub(crate) backend: B,
    /// The adapter's own process identity when the backend keeps none of
    /// its own in the record; `worker_stop::backend_stop` checks it.
    #[serde(default)]
    pub(crate) process: Option<ProcessIdentity>,
    /// The stop that cancelled this task, with its cause; recorded when
    /// the Cancel reaches the worker, before its termination begins.
    #[serde(default)]
    pub(crate) stop_request: Option<StopRequestRecord>,
    /// Adapter processes this task started after `process` (recovery
    /// clients and the leaders of command process groups recorded while
    /// the task ran). Append-only: a later process never replaces an
    /// earlier one, because closing a session does not prove its process
    /// exited.
    #[serde(default)]
    pub(crate) later_processes: Vec<ProcessIdentity>,
    /// SHA-256 of the user-rules section the worker session was last given.
    /// A resume sends the full current rules only when this differs.
    #[serde(default)]
    pub(crate) delivered_rules_hash: Option<String>,
    /// Why this invocation's native business operation is KNOWN to be
    /// over, when the proof does not live in a backend state: written by
    /// `finish` for the pre-dispatch failures (configuration, launch),
    /// which never reach the backend at all. Backend-level proofs stay
    /// in the backend records; `invocation_end_evidence` reads both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) invocation_end_proof: Option<String>,
}

/// The domain record. Its backend field is write-only at the serde
/// level: it implements no `Deserialize`, so a domain record can only
/// ever come out of `load`, never out of a bare decode.
pub(crate) type WorkTaskRecord = TaskRecordFields<BackendField>;

/// The on-disk transfer type. `BackendSlots` implements no `Serialize`,
/// so this type can never be written back — every write starts from a
/// domain record.
type RecordOnDisk = TaskRecordFields<BackendSlots>;

/// The six legacy backend keys as the disk carries them. Deserialize
/// only: a decode collects whatever the file holds — possibly several
/// backends at once — and `load` rejects that before conversion.
#[derive(Deserialize)]
struct BackendSlots {
    #[serde(default)]
    pi: Option<crate::worker::backend::pi::PiTaskRecord>,
    #[serde(default)]
    generic: Option<crate::worker::backend::generic::GenericTaskRecord>,
    #[serde(default)]
    claude: Option<crate::worker::backend::claude::ClaudeTaskRecord>,
    #[serde(default)]
    codex: Option<crate::worker::backend::codex::CodexTaskRecord>,
    #[serde(default)]
    antigravity: Option<crate::worker::backend::antigravity::AntigravityTaskRecord>,
    #[serde(default)]
    grok: Option<crate::worker::backend::grok::GrokTaskRecord>,
}

impl BackendSlots {
    /// The names of the populated slots, in the fixed key order the
    /// multi-backend error reports.
    fn present(&self) -> Vec<&'static str> {
        let mut names = Vec::new();
        if self.pi.is_some() {
            names.push("pi");
        }
        if self.generic.is_some() {
            names.push("generic");
        }
        if self.claude.is_some() {
            names.push("claude");
        }
        if self.codex.is_some() {
            names.push("codex");
        }
        if self.antigravity.is_some() {
            names.push("antigravity");
        }
        if self.grok.is_some() {
            names.push("grok");
        }
        names
    }

    /// The single backend the slots hold. Callers prove uniqueness
    /// first (§4.1.3 step 5): with more than one slot populated the
    /// first in key order wins, a combination `load` never reaches.
    fn into_state(self) -> Option<BackendState> {
        if let Some(pi) = self.pi {
            return Some(BackendState::Pi(Box::new(pi)));
        }
        if let Some(generic) = self.generic {
            return Some(BackendState::Generic(Box::new(generic)));
        }
        if let Some(claude) = self.claude {
            return Some(BackendState::Claude(Box::new(claude)));
        }
        if let Some(codex) = self.codex {
            return Some(BackendState::Codex(Box::new(codex)));
        }
        if let Some(antigravity) = self.antigravity {
            return Some(BackendState::Antigravity(Box::new(antigravity)));
        }
        self.grok.map(|grok| BackendState::Grok(Box::new(grok)))
    }
}

/// The domain backend field: at most one backend state. Serialization
/// writes the six legacy keys in their fixed order — `pi`, `generic`,
/// `claude`, `codex`, `antigravity`, `grok` — every key present, the
/// empty ones as `null`, exactly as the flat struct always did. It
/// deliberately does not implement `Deserialize`.
#[derive(Clone, Debug)]
pub(crate) struct BackendField(pub(crate) Option<BackendState>);

impl Serialize for BackendField {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let pi = match &self.0 {
            Some(BackendState::Pi(state)) => Some(state),
            _ => None,
        };
        let generic = match &self.0 {
            Some(BackendState::Generic(state)) => Some(state),
            _ => None,
        };
        let claude = match &self.0 {
            Some(BackendState::Claude(state)) => Some(state),
            _ => None,
        };
        let codex = match &self.0 {
            Some(BackendState::Codex(state)) => Some(state),
            _ => None,
        };
        let antigravity = match &self.0 {
            Some(BackendState::Antigravity(state)) => Some(state),
            _ => None,
        };
        let grok = match &self.0 {
            Some(BackendState::Grok(state)) => Some(state),
            _ => None,
        };
        let mut map = serializer.serialize_map(Some(6))?;
        map.serialize_entry("pi", &pi)?;
        map.serialize_entry("generic", &generic)?;
        map.serialize_entry("claude", &claude)?;
        map.serialize_entry("codex", &codex)?;
        map.serialize_entry("antigravity", &antigravity)?;
        map.serialize_entry("grok", &grok)?;
        map.end()
    }
}

impl WorkTaskRecord {
    /// The single backend state this record carries, if any.
    pub(crate) fn backend(&self) -> Option<&BackendState> {
        self.backend.0.as_ref()
    }
}

type TaskRecordCache =
    std::sync::Mutex<std::collections::BTreeMap<String, (String, WorkTaskRecord)>>;
type ReceivedCache =
    std::sync::Mutex<std::collections::BTreeMap<String, (String, serde_json::Value)>>;
pub(crate) struct WorkTaskStore {
    project: ProjectIdentity,
    directory: PathBuf,
    files_directory: PathBuf,
    session_lock_directory: PathBuf,
    outer_session_id: Option<String>,
    /// Which checkout this store's workers may use: the project main
    /// directory or one isolated session's managed worktree. Resume,
    /// recover and import are all bound to it.
    slot: crate::worker::checkout::CheckoutSlot,
    home: PathBuf,
    /// Frozen `(native_session_id, task_id)` pairs a forked session may
    /// resume; `None` when this store is not bound to a forked session
    /// (the unrestricted pre-fork behavior).
    fork_grants: Option<Vec<(uuid::Uuid, String)>>,
    record_cache: TaskRecordCache,
    received_cache: ReceivedCache,
}

#[must_use = "keep the session guard until the task result has been persisted"]
pub(crate) struct WorkSessionGuard {
    session_id: Uuid,
    _lock: fs::File,
}

/// The write path every mutation of a record converges on: pretty
/// serialization of the domain record, atomically into its canonical
/// path. Timestamps stay with the callers.
/// Unique staging suffixes for `create`'s atomic publish — two threads
/// racing the same task id must never share one staging file.
static CREATE_STAGING_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn write_task_record(path: &Path, record: &WorkTaskRecord) -> io::Result<()> {
    let json = serde_json::to_string_pretty(record).map_err(io::Error::other)?;
    crate::persist::atomic_write(path, &json)
}

/// The disk-to-domain conversion: the flat slots collapse into the
/// single backend state. Callers prove slot uniqueness first — with
/// several slots populated the first in key order would win, a
/// combination `load` never lets through.
fn record_from_disk(on_disk: RecordOnDisk) -> WorkTaskRecord {
    TaskRecordFields {
        schema_version: on_disk.schema_version,
        task_id: on_disk.task_id,
        project: on_disk.project,
        owner_run_id: on_disk.owner_run_id,
        session_id: on_disk.session_id,
        request: on_disk.request,
        checkout: on_disk.checkout,
        status: on_disk.status,
        attempt: on_disk.attempt,
        created_at_ms: on_disk.created_at_ms,
        updated_at_ms: on_disk.updated_at_ms,
        last_result: on_disk.last_result,
        last_error: on_disk.last_error,
        candidate: on_disk.candidate,
        backend: BackendField(on_disk.backend.into_state()),
        process: on_disk.process,
        stop_request: on_disk.stop_request,
        later_processes: on_disk.later_processes,
        delivered_rules_hash: on_disk.delivered_rules_hash,
        invocation_end_proof: on_disk.invocation_end_proof,
    }
}

/// Version and identity gate of `load` (step 4): the same conditions
/// and the same text the flat record always used, generic over the
/// backend parameter so both the disk transfer type and the cached
/// domain record pass through it.
fn check_version_identity<B>(
    record: &TaskRecordFields<B>,
    task_id: &str,
    project: &ProjectIdentity,
    path: &Path,
) -> io::Result<()> {
    if !matches!(record.schema_version, 9 | 10 | WORK_TASK_SCHEMA_VERSION)
        || record.task_id != task_id
        || record.project.key != project.key
        || record.project.root != project.root
        || record.request.task_id != record.task_id
        || record
            .session_id
            .as_ref()
            .is_some_and(|id| Uuid::parse_str(id).is_err())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "task record version or identity mismatch at {}",
                path.display()
            ),
        ));
    }
    Ok(())
}

/// The per-backend binding rules of `load` (step 6), applied to the
/// single backend the record carries. The mutual-exclusion subconditions
/// of the legacy flat record are gone: uniqueness is proven before any
/// of this runs, and the error kinds and texts are unchanged.
fn check_backend_binding(record: &WorkTaskRecord, path: &Path) -> io::Result<()> {
    match record.backend() {
        Some(BackendState::Pi(pi)) => {
            let invalid = record.schema_version < 10
                || record.request.worker_profile.is_none()
                || record.checkout.mode != CheckoutMode::CurrentDirectory
                || pi
                    .ownership_path
                    .as_ref()
                    .is_some_and(|saved| saved != &path.with_extension("pi.runtime"))
                || pi
                    .ownership_token
                    .as_ref()
                    .is_some_and(|token| Uuid::parse_str(token).is_err())
                || pi.binding.as_ref().is_some_and(|binding| {
                    binding.external_session_id.is_empty()
                        || binding.external_session_id.len() > 512
                        || binding.cwd != record.request.cwd
                        || Some(&binding.identity.profile_id)
                            != record.request.worker_profile.as_ref()
                        || !binding.session_file.is_absolute()
                        || !binding.identity.agent_dir.is_absolute()
                        || !binding.identity.adapter_data_dir.is_absolute()
                });
            if invalid {
                return Err(io::Error::other(
                    "Pi task binding or ownership identity is inconsistent",
                ));
            }
        }
        Some(BackendState::Generic(generic)) => {
            // GenericAgent reads accept the legacy CurrentDirectory shape
            // (records written before the task-directory decoupling —
            // they stay recoverable and browser-releasable) and the new
            // TaskDirectory shape; nothing else.
            if record.schema_version < 11
                || !matches!(
                    record.checkout.mode,
                    CheckoutMode::CurrentDirectory | CheckoutMode::TaskDirectory
                )
                || generic.binding.as_ref().is_some_and(|binding| {
                    Some(&binding.profile_id) != record.request.worker_profile.as_ref()
                        || binding.external_session_id.is_empty()
                        || binding.local_session_id != record.request.session.target_id()
                })
            {
                return Err(io::Error::other(
                    "GenericAgent task binding is inconsistent",
                ));
            }
        }
        Some(BackendState::Antigravity(antigravity)) => {
            // A confirmed cleanup with a recorded gap is contradictory:
            // only `record_stop` with a real stop proof may set both.
            let invalid = record.schema_version < WORK_TASK_SCHEMA_VERSION
                || record.request.worker_profile.is_none()
                || record.checkout.mode != CheckoutMode::CurrentDirectory
                || (antigravity.cleanup_confirmed && antigravity.ownership_gap)
                || antigravity.binding.as_ref().is_some_and(|binding| {
                    binding.external_session_id.is_empty()
                        || binding.external_session_id.len() > 512
                        || binding.cwd != record.request.cwd
                        || Some(&binding.profile_id) != record.request.worker_profile.as_ref()
                        || binding.local_session_id != record.request.session.target_id()
                });
            if invalid {
                return Err(io::Error::other("Antigravity task binding is inconsistent"));
            }
        }
        // Claude, Codex and Grok never carried load-time binding rules.
        _ => {}
    }
    // The internal shape of a task-directory record (independent of any
    // profile configuration, which `load` never loads): the task keeps
    // no checkout path, the two mode fields agree, and no project-
    // directory backend state may live on it — those backends require
    // the checkout the task-directory shape never holds.
    if record.checkout.mode == CheckoutMode::TaskDirectory
        || record.request.checkout_mode == CheckoutMode::TaskDirectory
    {
        let invalid = record.checkout.mode != record.request.checkout_mode
            || record.checkout.path.is_some()
            || matches!(
                record.backend(),
                Some(
                    BackendState::Claude(_)
                        | BackendState::Codex(_)
                        | BackendState::Antigravity(_)
                        | BackendState::Grok(_)
                        | BackendState::Pi(_)
                )
            );
        if invalid {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "task-directory record carries inconsistent checkout metadata or a project-directory backend state",
            ));
        }
    }
    Ok(())
}

impl WorkTaskStore {
    pub(crate) fn records(&self) -> io::Result<Vec<WorkTaskRecord>> {
        let mut records = Vec::new();
        let entries = match fs::read_dir(&self.directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(records),
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_file()
                || entry
                    .path()
                    .extension()
                    .is_none_or(|extension| extension != "json")
            {
                continue;
            }
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid task filename"))?;
            let id = name.strip_suffix(".json").ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid task filename")
            })?;
            let record = self.load(id)?.ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "task changed during snapshot read")
            })?;
            records.push(record);
        }
        records.sort_by(|left, right| left.task_id.cmp(&right.task_id));
        Ok(records)
    }

    pub(crate) fn project_is_git(&self) -> bool {
        self.project.is_git
    }
    pub(crate) fn open(
        paths: &RuagentPaths,
        project: ProjectIdentity,
        outer_session_id: Option<String>,
    ) -> io::Result<Self> {
        Self::open_with(paths, project, outer_session_id, None, None)
    }

    /// `slot` defaults to the project main directory; pass the isolated
    /// session's checkout for a v2 session. `fork_grants` is the frozen
    /// resume set of `fork.json` for a forked session.
    pub(crate) fn open_with(
        paths: &RuagentPaths,
        project: ProjectIdentity,
        outer_session_id: Option<String>,
        slot: Option<crate::worker::checkout::CheckoutSlot>,
        fork_grants: Option<Vec<(uuid::Uuid, String)>>,
    ) -> io::Result<Self> {
        paths.ensure_project(&project)?;
        let directory = paths.task_dir(&project);
        let files_directory = paths.files_dir(&project);
        let session_lock_directory = paths.root().join("worker_sessions");
        fs::create_dir_all(&session_lock_directory)?;
        let slot = slot.unwrap_or_else(|| crate::worker::checkout::CheckoutSlot::Main {
            root: project.root.clone(),
        });
        Ok(Self {
            project,
            directory,
            files_directory,
            session_lock_directory,
            outer_session_id,
            slot,
            home: paths.root().to_path_buf(),
            fork_grants,
            record_cache: Default::default(),
            received_cache: Default::default(),
        })
    }

    pub(crate) fn read_only(paths: &RuagentPaths, project: ProjectIdentity) -> Self {
        let directory = paths.task_dir(&project);
        let files_directory = paths.files_dir(&project);
        Self {
            slot: crate::worker::checkout::CheckoutSlot::Main {
                root: project.root.clone(),
            },
            home: paths.root().to_path_buf(),
            fork_grants: None,
            project,
            directory,
            files_directory,
            session_lock_directory: paths.root().join("worker_sessions"),
            outer_session_id: None,
            record_cache: Default::default(),
            received_cache: Default::default(),
        }
    }

    /// The ruagent home this store's files live under — backends use it
    /// for their own data-directory fallbacks rather than threading the
    /// runner's home through every dispatch.
    pub(crate) fn home(&self) -> &Path {
        &self.home
    }

    pub(crate) fn checkout_slot(&self) -> &crate::worker::checkout::CheckoutSlot {
        &self.slot
    }

    pub(crate) fn project_root(&self) -> &Path {
        &self.project.root
    }

    /// The worker files directory of this project (see `RuagentPaths::files_dir`).
    pub(crate) fn files_dir(&self) -> &Path {
        &self.files_directory
    }

    /// The artifact directory of one task-directory task: `<task
    /// id>.artifacts` next to its record. Only computes the path —
    /// callers create the directory themselves at dispatch time. The
    /// overlap guard keeps the guarantee that artifacts never land
    /// inside any checkout: a `RUAGENT_HOME` placed inside the project
    /// (or the current checkout) would put the task directory there,
    /// and dispatching a checkout-free worker into a checkout is
    /// exactly what this mode exists to prevent. Both comparisons use
    /// canonical paths, like the session-checkout overlap check.
    pub(crate) fn artifact_directory(&self, task_id: &str) -> io::Result<PathBuf> {
        // Same task-id validation as every other task-derived path.
        let _ = self.task_path(task_id)?;
        let directory = fs::canonicalize(&self.directory)?;
        let dir = directory.join(format!("{task_id}.artifacts"));
        let project = fs::canonicalize(&self.project.root)?;
        let mut roots = vec![project];
        let slot_root = self.slot.root();
        if slot_root != self.project.root {
            roots.push(fs::canonicalize(slot_root)?);
        }
        for root in roots {
            if dir.starts_with(&root) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "GenericAgent's task directory {} lies inside the project or checkout directory {} (RUAGENT_HOME={}); move RUAGENT_HOME outside the project before dispatching GenericAgent.",
                        dir.display(),
                        root.display(),
                        self.home.display()
                    ),
                ));
            }
        }
        Ok(dir)
    }

    /// Read-only store of the project recorded under `projects/<key>`, using
    /// the identity that `ensure_project` saved in its `project.json`.
    pub(crate) fn read_only_recorded(home: &Path, key: &str) -> io::Result<Self> {
        if key.len() != 64 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid project key {key:?}"),
            ));
        }
        let paths = RuagentPaths {
            root: home.to_path_buf(),
        };
        let path = paths.root.join("projects").join(key).join("project.json");
        let project: ProjectIdentity =
            serde_json::from_slice(&fs::read(&path)?).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid project identity at {}: {error}", path.display()),
                )
            })?;
        if project.key != key {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("project identity mismatch at {}", path.display()),
            ));
        }
        Ok(Self::read_only(&paths, project))
    }

    /// Try the per-task lock that `claim` holds for the whole execution.
    /// `Ok(None)`: another live process holds it. A missing task directory
    /// means nobody can hold the lock; the returned guard is then `Some(None)`.
    pub(crate) fn try_lock_task(&self, task_id: &str) -> io::Result<Option<Option<fs::File>>> {
        let path = self.task_path(task_id)?.with_extension("lock");
        let lock = match fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
        {
            Ok(lock) => lock,
            Err(error) if error.kind() == io::ErrorKind::NotFound && !self.directory.exists() => {
                return Ok(Some(None));
            }
            Err(error) => return Err(error),
        };
        match lock.try_lock() {
            Ok(()) => Ok(Some(Some(lock))),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(error)) => Err(error),
        }
    }

    /// Write back that a previous task's processes are confirmed stopped.
    /// The caller holds the task lock inside `proof` until this returns.
    pub(crate) fn record_stop(
        &self,
        task_id: &str,
        proof: &crate::worker::stop::StopProof,
    ) -> io::Result<Option<WorkTaskRecord>> {
        let path = self.task_path(task_id)?;
        let Some(mut record) = self.load(task_id)? else {
            return Ok(None);
        };
        // No exit claim: the stop check behind this note also passes when
        // nothing was ever dispatched, on a start failure, through a prior
        // confirmation, or across a reboot — paths with no exit observation
        // at all. It never covers processes the backend never recorded.
        let interrupted = INTERRUPTED_STOP_NOTE;
        match record.backend.0.as_mut() {
            Some(BackendState::Pi(pi)) => {
                pi.cleanup_confirmed = true;
                pi.phase = crate::worker::backend::pi::PiPhase::Finished;
                if let Some(receipt) = &proof.receipt {
                    pi.ownership_receipt = Some(receipt.clone());
                }
                if matches!(
                    record.status,
                    WorkTaskStatus::Running | WorkTaskStatus::Unknown
                ) {
                    record.status = WorkTaskStatus::Interrupted;
                    pi.events_truncated = true;
                    record.last_error = Some(interrupted.into());
                }
            }
            Some(BackendState::Antigravity(antigravity)) => {
                // Re-declaring the record confirmed keeps a recorded ownership
                // gap: only a real stop (group exit or reboot) clears it.
                if proof.reason != StopReason::AlreadyConfirmed {
                    antigravity.cleanup_confirmed = true;
                    antigravity.ownership_gap = false;
                }
                antigravity.phase = crate::worker::backend::antigravity::AntigravityPhase::Finished;
                if matches!(
                    record.status,
                    WorkTaskStatus::Running | WorkTaskStatus::Unknown
                ) {
                    record.status = WorkTaskStatus::Interrupted;
                    record.last_error = Some(interrupted.into());
                }
            }
            Some(BackendState::Generic(generic)) => {
                // The adapter is gone, so is its native session.
                generic.stop_confirmed = true;
                if let Some(receipt) = &proof.receipt {
                    generic.owned_processes = receipt.processes.clone();
                }
                generic.phase = "finished".into();
                generic.session_lost = true;
                if matches!(record.status, WorkTaskStatus::Running) {
                    record.status = WorkTaskStatus::Interrupted;
                    record.last_error = Some(interrupted.into());
                }
            }
            backend => {
                // Claude, Codex, Grok and no-backend records share the
                // flat record's fallback arm; the three real backends
                // additionally confirm their cleanup, exactly like the
                // orthogonal mutation did before.
                if matches!(record.status, WorkTaskStatus::Running) {
                    record.status = WorkTaskStatus::Interrupted;
                    record.last_error = Some(interrupted.into());
                }
                // Claude Code is stopped through the adapter identity in
                // `process`; the proof above confirms it, so the binding
                // may be resumed. Codex and Grok likewise.
                match backend {
                    Some(BackendState::Claude(claude)) => claude.cleanup_confirmed = true,
                    Some(BackendState::Codex(codex)) => codex.cleanup_confirmed = true,
                    Some(BackendState::Grok(grok)) => grok.cleanup_confirmed = true,
                    _ => {}
                }
            }
        }
        record.updated_at_ms = crate::persist::now_ms()?.max(record.updated_at_ms);
        write_task_record(&path, &record)?;
        Ok(Some(record))
    }

    pub(crate) fn claim_checkout(
        &self,
        task_id: &str,
    ) -> io::Result<crate::worker::checkout::CheckoutLease> {
        crate::worker::checkout::CheckoutLease::claim(
            self.directory
                .parent()
                .expect("task store has project parent"),
            &self.slot,
            self.slot.root(),
            task_id,
            |previous, claimed_at| self.release_stopped(previous, claimed_at),
        )
    }

    /// Release the checkout occupancy of `previous` when there is proof
    /// that THE invocation the marker belongs to is over. Two independent
    /// proofs exist: the invocation's own finalization persisted in its
    /// task record (`invocation_end_evidence` — a task id is exactly one
    /// invocation, and the checkout claim happens inside it after its
    /// start, so the evidence cannot predate the claim), and the process
    /// proof of `confirm_stopped`. Only the process proof is written back
    /// with `record_stop`: invocation-end says nothing about the processes
    /// the invocation started, so `cleanup_confirmed` stays exactly as the
    /// invocation left it.
    fn release_stopped(
        &self,
        previous: &str,
        claimed_at: SystemTime,
    ) -> io::Result<crate::worker::stop::StopEvidence> {
        // Holding the task lock for the check keeps a live invocation
        // unconfirmed no matter what its record currently says: the guard
        // carries this lock from claim to finalization, so a free lock with
        // a running-looking record can only be an invocation that is over.
        // The lock is NOT part of the positive evidence — it never proves
        // a return — it only vetoes the negative case.
        let Some(task_lock) = self.try_lock_task(previous)? else {
            return Ok(crate::worker::stop::StopEvidence::Unconfirmed {
                task_id: previous.into(),
                unconfirmed: format!("任务 {previous} 仍由一个正在运行的 ruagent 进程持有"),
                releases_when: "该进程结束这个任务以后".into(),
            });
        };
        if let Ok(Some(record)) = self.load(previous)
            && let Some(detail) = crate::worker::stop::invocation_end_evidence(&record)
        {
            return Ok(crate::worker::stop::StopEvidence::Confirmed(
                crate::worker::stop::StopProof::invocation_ended(detail, task_lock),
            ));
        }
        drop(task_lock);
        let evidence = crate::worker::stop::confirm_stopped(self, previous, claimed_at)?;
        if let crate::worker::stop::StopEvidence::Confirmed(proof) = &evidence {
            self.record_stop(previous, proof)?;
        }
        Ok(evidence)
    }

    pub(crate) fn try_lock_session(&self, session_id: Uuid) -> io::Result<WorkSessionGuard> {
        let path = self
            .session_lock_directory
            .join(format!("{session_id}.lock"));
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        lock.try_lock().map_err(|error| {
            let error = io::Error::from(error);
            io::Error::new(
                error.kind(),
                format!(
                    "worker session {session_id} is occupied by another invocation of this session; it cannot start a second one at the same time: {error}"
                ),
            )
        })?;
        Ok(WorkSessionGuard {
            session_id,
            _lock: lock,
        })
    }

    fn verify_query_source(&self, path: &Path) -> io::Result<()> {
        if !path.exists() {
            return Ok(());
        }
        let root = self.directory.canonicalize()?;
        let source = path.canonicalize()?;
        let relative = path
            .strip_prefix(&self.directory)
            .map_err(|_| io::Error::other("ScopeDenied: task source is outside project tasks"))?;
        if source.strip_prefix(&root).ok() != Some(relative) {
            return Err(io::Error::other(
                "ScopeDenied: task source symbolic link changes object identity",
            ));
        }
        Ok(())
    }

    fn task_path(&self, task_id: &str) -> io::Result<PathBuf> {
        if !crate::protocol::is_valid_task_id(task_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "task_id must contain 1-64 lowercase ASCII letters, digits, '-' or '_'",
            ));
        }
        Ok(self.directory.join(format!("{task_id}.json")))
    }

    pub(crate) fn query_events(&self, task_id: &str) -> io::Result<Vec<serde_json::Value>> {
        use std::io::BufRead;
        let record = self
            .load(task_id)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "unknown task"))?;
        let received = match self.received(task_id) {
            Ok(received) => received,
            Err(error)
                if matches!(record.backend(), Some(BackendState::Antigravity(antigravity)) if antigravity.events_truncated)
                    && !error.to_string().contains("ScopeDenied")
                    && !error.to_string().contains("RevisionConflict") =>
            {
                // Truncation is already the record's declared state; the
                // standalone event log below remains the readable source.
                serde_json::Value::Null
            }
            Err(error) => return Err(error),
        };
        if let Some(events) = received["events"]
            .as_array()
            .filter(|events| !events.is_empty())
        {
            return Ok(events.clone());
        }
        // Grok and no-backend records have no standalone event log
        // this API serves: exactly the flat record's final `else`.
        let suffix = match record.backend() {
            Some(BackendState::Pi(_)) => "pi.events.jsonl",
            Some(BackendState::Generic(_)) => "generic.events.jsonl",
            Some(BackendState::Claude(_)) => "claude.events.jsonl",
            Some(BackendState::Codex(_)) => "codex.events.jsonl",
            Some(BackendState::Antigravity(_)) => "antigravity.events.jsonl",
            Some(BackendState::Grok(_)) | None => return Ok(Vec::new()),
        };
        let path = self.task_path(task_id)?.with_extension(suffix);
        self.verify_query_source(&path)?;
        let before = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut records = Vec::new();
        for line in std::io::BufReader::new(before.as_slice()).lines() {
            let line = line?;
            records.push(serde_json::from_str(&line).map_err(io::Error::other)?);
        }
        if fs::read(&path)? != before {
            return Err(io::Error::other(
                "RevisionConflict: task event source changed during query",
            ));
        }
        Ok(records)
    }

    pub(crate) fn received(&self, task_id: &str) -> io::Result<serde_json::Value> {
        use std::io::BufRead;
        let path = self
            .task_path(task_id)?
            .with_extension("received")
            .join("content.jsonl");
        self.verify_query_source(&path)?;
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(serde_json::Value::Null),
            Err(e) => return Err(e),
        };
        let hash = crate::persist::sha256_hex(&bytes);
        if let Some((_, value)) = self
            .received_cache
            .lock()
            .map_err(|_| io::Error::other("received cache poisoned"))?
            .get(task_id)
            .filter(|(old, _)| old == &hash)
        {
            return Ok(value.clone());
        }
        let mut values = serde_json::Map::new();
        let mut delivery = String::new();
        let mut observations = Vec::new();
        let mut events = Vec::new();
        for line in std::io::BufReader::new(bytes.as_slice()).lines() {
            let line = line?;
            let event: serde_json::Value = serde_json::from_str(&line).map_err(io::Error::other)?;
            let field = event["field"]
                .as_str()
                .ok_or_else(|| io::Error::other("received content field missing"))?;
            match field {
                "delivery_chunk" => delivery.push_str(
                    event["value"]
                        .as_str()
                        .ok_or_else(|| io::Error::other("delivery chunk is not text"))?,
                ),
                "observation" => observations.push(event["value"].clone()),
                "event" => events.push(event["value"].clone()),
                _ => {
                    values.insert(field.into(), event["value"].clone());
                }
            }
        }
        if fs::read(&path)? != bytes {
            return Err(io::Error::other(
                "RevisionConflict: received content changed during query",
            ));
        }
        values.insert("events".into(), serde_json::Value::Array(events));
        values.insert("delivery".into(), serde_json::Value::String(delivery));
        values.insert(
            "observations".into(),
            serde_json::Value::Array(observations),
        );
        let value = serde_json::Value::Object(values);
        self.received_cache
            .lock()
            .map_err(|_| io::Error::other("received cache poisoned"))?
            .insert(task_id.into(), (hash, value.clone()));
        Ok(value)
    }

    pub(crate) fn query_version(&self, task_id: &str) -> io::Result<String> {
        let path = self.task_path(task_id)?;
        let mut versions = Vec::new();
        for path in [
            &path,
            &path.with_extension("received").join("content.jsonl"),
            &path.with_extension("pi.events.jsonl"),
            &path.with_extension("generic.events.jsonl"),
        ] {
            self.verify_query_source(path)?;
            versions.push(crate::persist::file_version(path).map_err(io::Error::other)?);
        }
        Ok(versions.join("\n"))
    }

    pub(crate) fn query_source_path(&self, task_id: &str) -> io::Result<PathBuf> {
        self.task_path(task_id)
    }

    /// Opens one of the task's canonical activity sources read-only:
    /// the `received/content.jsonl` envelope file or the
    /// `*.grok.events.jsonl` message log. Both are fixed task-derived
    /// paths — resume never relocates them — and go through the same
    /// scope verification as `received`/`query_events`, so a symlinked
    /// source can never redirect the read outside the task store.
    /// Callers learn whether the file exists from the `io::Result`
    /// itself; no directory scanning happens here.
    pub(crate) fn open_activity_source(
        &self,
        task_id: &str,
        grok_log: bool,
    ) -> io::Result<fs::File> {
        let task = self.task_path(task_id)?;
        let path = if grok_log {
            task.with_extension("grok.events.jsonl")
        } else {
            task.with_extension("received").join("content.jsonl")
        };
        self.verify_query_source(&path)?;
        // A canonical source is a regular file. Writers create it as
        // one; anything else here — a directory, a device — is not a
        // source and must not be opened as one. `metadata` follows the
        // in-scope symlinks the verification above permits.
        let meta = fs::metadata(&path)?;
        if !meta.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("activity source is not a regular file: {}", path.display()),
            ));
        }
        fs::File::open(&path)
    }

    pub(crate) fn load(&self, task_id: &str) -> io::Result<Option<WorkTaskRecord>> {
        let path = self.task_path(&task_id)?;
        self.verify_query_source(&path)?;
        #[cfg(test)]
        crate::testing::read_hook::fire(&self.directory);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let hash = crate::persist::sha256_hex(&bytes);
        let cached = self
            .record_cache
            .lock()
            .map_err(|_| io::Error::other("task record cache poisoned"))?
            .get(task_id)
            .filter(|(old, _)| old == &hash)
            .map(|(_, record)| record.clone());
        // Steps 4-6 of the load run on whatever record the earlier
        // steps produced: a cache hit is already a validated domain
        // record, a fresh parse is the disk transfer type converted
        // only after the multi-backend rejection. Either way the
        // version and identity check re-runs, exactly like the flat
        // record always did on a cache hit.
        let record: WorkTaskRecord = if let Some(record) = cached {
            check_version_identity(&record, task_id, &self.project, &path)?;
            check_backend_binding(&record, &path)?;
            record
        } else {
            let on_disk: RecordOnDisk = serde_json::from_slice(&bytes).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid task record at {}: {error}", path.display()),
                )
            })?;
            check_version_identity(&on_disk, task_id, &self.project, &path)?;
            // Backend uniqueness is its own error class, decided before
            // any binding check: a record whose slots disagree never
            // reaches the per-backend rules.
            let names = on_disk.backend.present();
            if names.len() > 1 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "task record at {} carries more than one backend state: {}",
                        path.display(),
                        names.join(", ")
                    ),
                ));
            }
            let record = record_from_disk(on_disk);
            check_backend_binding(&record, &path)?;
            record
        };
        self.record_cache
            .lock()
            .map_err(|_| io::Error::other("task record cache poisoned"))?
            .insert(task_id.into(), (hash, record.clone()));
        Ok(Some(record))
    }

    /// The lease slot of a task being recovered, inferred from its
    /// recorded checkout path. Records whose path falls into the managed
    /// worktree namespace `canonical(home)/w/<sid>` belong to that isolated
    /// session's slot — but only when every fact agrees: the sid is a
    /// UUID, the record names it as its session, the checkout still exists
    /// inside it, and this project's session metadata is v2 with exactly
    /// that path. Any mismatch in the managed namespace is an error, never
    /// a silent fall back to the main slot. Records outside the namespace
    /// (including unmanaged legacy ones) keep the original behavior.
    fn recover_slot(
        &self,
        record: &WorkTaskRecord,
    ) -> io::Result<crate::worker::checkout::CheckoutSlot> {
        let main = || crate::worker::checkout::CheckoutSlot::Main {
            root: self.project.root.clone(),
        };
        let Some(recorded) = record.checkout.path.as_ref() else {
            return Ok(main());
        };
        let home = match fs::canonicalize(&self.home) {
            Ok(home) => home,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(main()),
            Err(error) => return Err(error),
        };
        let w = home.join("w");
        let canonical_recorded = match fs::canonicalize(recorded) {
            Ok(path) => path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // The checkout is gone — typically because its session was
                // deleted after the task's processes verifiably stopped.
                // Recovery is still possible: the sentinel files live in
                // the project's `checkouts/` namespace, not in the deleted
                // tree, and the stop proof is exactly what allows the
                // deletion and the recovery in the first place. The slot
                // is inferred from the unchecked recorded path with the
                // same namespace validation — never a fall back to main.
                if recorded.starts_with(&w) {
                    let relative = recorded
                        .strip_prefix(&w)
                        .map_err(|_| io::Error::other("managed path outside namespace"))?;
                    let sid = relative
                        .components()
                        .next()
                        .map(|component| component.as_os_str().to_string_lossy().into_owned())
                        .ok_or_else(|| io::Error::other("missing session id"))?;
                    let sid_uuid = Uuid::parse_str(&sid)
                        .map_err(|_| io::Error::other("session id is not a UUID"))?;
                    if record.session_id.as_deref() != Some(sid.as_str()) {
                        return Err(io::Error::other(format!(
                            "task {} in the deleted managed checkout {} names a different owning session; refusing to recover it",
                            record.task_id,
                            recorded.display()
                        )));
                    }
                    if relative.components().count() != 1 {
                        // Managed session checkouts sit directly at
                        // w/<sid>. A deeper path inside the deleted
                        // namespace is anomalous — fail closed rather
                        // than silently writing to the main slot.
                        return Err(io::Error::other(format!(
                            "task {} in the deleted managed checkout {} is not the session checkout root; refusing to recover it against the main directory",
                            record.task_id,
                            recorded.display()
                        )));
                    }
                    return Ok(crate::worker::checkout::CheckoutSlot::Isolated {
                        session_id: sid_uuid.to_string(),
                        root: recorded.clone(),
                    });
                }
                return Ok(main());
            }
            Err(error) => return Err(error),
        };
        let violation = |rule: &str| {
            io::Error::other(format!(
                "task {} in managed checkout {} violates {rule}; refusing to recover it against the main directory",
                record.task_id,
                recorded.display()
            ))
        };
        if !canonical_recorded.starts_with(&w) {
            // A record that NAMES the managed namespace but RESOLVES
            // outside it (a symlink inside w/, a swapped directory) is a
            // violation of the slot identity — never a silent recovery
            // against the main directory. Only paths that never claimed
            // the namespace belong to main.
            if recorded.starts_with(&w) {
                return Err(violation("its path resolves outside the managed namespace"));
            }
            return Ok(main());
        }
        let relative = canonical_recorded
            .strip_prefix(&w)
            .map_err(|_| violation("the namespace prefix"))?;
        let mut components = relative.components();
        let sid = components
            .next()
            .map(|component| component.as_os_str().to_string_lossy().into_owned())
            .ok_or_else(|| violation("missing session id"))?;
        let sid_uuid = Uuid::parse_str(&sid).map_err(|_| violation("session id is not a UUID"))?;
        if record.session_id.as_deref() != Some(sid.as_str()) {
            return Err(violation("the record's owning session differs"));
        }
        let base = w.join(&sid);
        if !base.is_dir() {
            return Err(violation("the checkout itself is missing"));
        }
        // The recorded path must be the checkout or inside it.
        if !canonical_recorded.starts_with(&base) {
            return Err(violation("the recorded path escapes the checkout"));
        }
        // This project's metadata of `sid` must be v2 with exactly this path.
        let metadata_path = paths_project_sessions(&self.home, &self.project)
            .join(&sid)
            .join("metadata.json");
        let metadata_bytes = fs::read(&metadata_path)
            .map_err(|_| violation("the session metadata is missing or unreadable"))?;
        let metadata: crate::session::SessionMetadata = serde_json::from_slice(&metadata_bytes)
            .map_err(|_| violation("the session metadata does not parse"))?;
        let checkout = metadata
            .checkout
            .as_ref()
            .filter(|_| metadata.schema_version == crate::session::ISOLATED_SESSION_SCHEMA_VERSION)
            .ok_or_else(|| violation("the session is not an isolated v2 session"))?;
        let recorded_p = fs::canonicalize(&checkout.path)
            .map_err(|_| violation("the session's checkout path does not resolve"))?;
        if recorded_p != base {
            return Err(violation("the session's checkout path differs"));
        }
        let _ = sid_uuid;
        Ok(crate::worker::checkout::CheckoutSlot::Isolated {
            session_id: sid,
            root: base,
        })
    }

    pub(crate) fn recover(&self, task_id: &str) -> io::Result<WorkTaskRecord> {
        let record = self
            .load(task_id)?
            .ok_or_else(|| io::Error::other("worker task not found"))?;
        let _session = self.try_lock_session(record.request.session.target_id())?;
        if record.backend().is_none() {
            return Err(io::Error::other(
                "task is not a Pi, Claude Code, Codex, GenericAgent, Grok or Antigravity invocation",
            ));
        }
        // Every claim after a reboot updates the record, so a boot later than
        // the last update proves the recorded processes ended.
        let claimed_at = UNIX_EPOCH + std::time::Duration::from_millis(record.updated_at_ms);
        let proof = match crate::worker::stop::confirm_stopped(self, task_id, claimed_at)? {
            crate::worker::stop::StopEvidence::Confirmed(proof) => proof,
            crate::worker::stop::StopEvidence::Unconfirmed {
                unconfirmed,
                releases_when,
                ..
            } => {
                return Err(io::Error::other(format!(
                    "task {task_id} cannot be recovered yet: {unconfirmed}; it will be released automatically when {releases_when}"
                )));
            }
        };
        // Route by how the invocation actually occupied a checkout.
        // An invocation whose checkout mode is not CurrentDirectory —
        // Grok's own git worktrees, isolated managed runs, GenericAgent
        // task directories — never claimed the shared slot: its recovery
        // is exactly the persisted stop evidence, and no other slot's
        // lock or marker is touched.
        if record.checkout.mode != CheckoutMode::CurrentDirectory {
            let recovered = self.record_stop(task_id, &proof)?;
            drop(proof);
            return recovered.ok_or_else(|| io::Error::other("worker task disappeared"));
        }
        let mut recovered = None;
        let slot = self.recover_slot(&record)?;
        crate::worker::checkout::CheckoutLease::recover(
            self.directory.parent().expect("project directory"),
            &slot,
            slot.root(),
            task_id,
            || {
                recovered = self.record_stop(task_id, &proof)?;
                Ok(())
            },
        )?;
        drop(proof);
        recovered.ok_or_else(|| io::Error::other("worker task disappeared"))
    }
    pub(crate) fn load_resume_source(&self, source_task_id: &str) -> io::Result<WorkTaskRecord> {
        match self.load_resume_source_verdict(source_task_id) {
            Ok(record) => Ok(record),
            Err(ResumeSourceFailure::NotResumable(reason)) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "task {source_task_id} is not a resumable terminal session state: {reason}"
                ),
            )),
            Err(ResumeSourceFailure::Io(error)) => Err(error),
        }
    }

    /// `load_resume_source` with the outcome typed: a failure to read or
    /// parse the record is I/O or corruption and NEVER reads as a
    /// chain-state mismatch; a record that reads fine but does not
    /// satisfy the resumability conditions is `NotResumable`. The chain
    /// validation (`unique_tip_check`) uses this to propagate corruption
    /// instead of silently treating a broken store as "nothing to
    /// freeze".
    fn load_resume_source_verdict(
        &self,
        source_task_id: &str,
    ) -> Result<WorkTaskRecord, ResumeSourceFailure> {
        let record = self
            .load(source_task_id)
            .map_err(ResumeSourceFailure::Io)?
            .ok_or_else(|| {
                ResumeSourceFailure::Io(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("resume source task not found: {source_task_id}"),
                ))
            })?;
        self.validate_resume_source(&record)
            .map_err(|reason| ResumeSourceFailure::NotResumable(format!("{reason}")))?;
        Ok(record)
    }

    /// The resumability verdict of one already-loaded record, as one
    /// reason string. Purely a function of the record and the store's
    /// slot — no I/O, so every failure it reports is chain state.
    fn validate_resume_source(&self, record: &WorkTaskRecord) -> Result<(), &'static str> {
        let source_task_id = record.task_id.as_str();
        let _ = source_task_id;
        let result = record.last_result.as_ref();
        let pi_resumable = match record.backend() {
            Some(BackendState::Pi(pi)) => {
                pi.binding.is_some()
                    && !pi.binding_invalid
                    && pi.cleanup_confirmed
                    && !matches!(
                        record.status,
                        WorkTaskStatus::Pending
                            | WorkTaskStatus::Running
                            | WorkTaskStatus::Abandoned
                    )
            }
            _ => false,
        };
        let resumable_state = match record.backend() {
            // GenericAgent keeps no session between tasks; every task is new.
            Some(BackendState::Generic(_)) => false,
            Some(BackendState::Pi(_)) => pi_resumable,
            Some(BackendState::Claude(claude)) => {
                claude.binding.is_some()
                    && claude.cleanup_confirmed
                    && !matches!(
                        record.status,
                        WorkTaskStatus::Pending
                            | WorkTaskStatus::Running
                            | WorkTaskStatus::Abandoned
                    )
            }
            Some(BackendState::Codex(codex)) => {
                codex.binding.is_some()
                    && codex.cleanup_confirmed
                    && !matches!(
                        record.status,
                        WorkTaskStatus::Pending
                            | WorkTaskStatus::Running
                            | WorkTaskStatus::Abandoned
                    )
            }
            Some(BackendState::Antigravity(antigravity)) => {
                antigravity.binding.is_some()
                    && antigravity.cleanup_confirmed
                    && !matches!(
                        record.status,
                        WorkTaskStatus::Pending
                            | WorkTaskStatus::Running
                            | WorkTaskStatus::Abandoned
                    )
            }
            Some(BackendState::Grok(grok)) => {
                grok.binding.is_some()
                    && grok.cleanup_confirmed
                    && !matches!(
                        record.status,
                        WorkTaskStatus::Pending
                            | WorkTaskStatus::Running
                            | WorkTaskStatus::Abandoned
                    )
            }
            // Records carrying no backend state stay readable but
            // cannot be resumed, exactly like the flat record's final
            // `else` (Grok records written before `grok` existed).
            None => false,
        };
        let result_identity_matches = result.is_none_or(|result| {
            result.task_id == record.task_id
                && result.session_id == record.request.session.target_id()
        });
        if !resumable_state || !result_identity_matches {
            return Err("the record is not in a resumable terminal session state");
        }
        let Some(path) = record.checkout.path.as_deref() else {
            return Err("the record has no confirmed checkout path");
        };
        let checkout_matches = match record.checkout.mode {
            CheckoutMode::CurrentDirectory => {
                path == record.request.cwd.as_path()
                    && record
                        .request
                        .session_cwd
                        .as_deref()
                        .is_none_or(|session_cwd| session_cwd == path)
                    && result.is_none_or(|result| result.worktree_path.is_none())
            }
            CheckoutMode::Worktree => {
                result.is_none_or(|result| result.worktree_path.as_deref() == Some(path))
                    && record.request.session_cwd.as_deref() == Some(path)
                    && path != record.request.cwd.as_path()
                    && record.request.cwd == self.slot.root()
            }
            // GenericAgent keeps no session between tasks and never
            // reaches this validation (`resumable_state` is false for
            // it), so a task-directory record is never a resume source.
            CheckoutMode::TaskDirectory => false,
        };
        let baseline_matches = match (
            record.request.checkout_mode,
            record.request.baseline.as_ref(),
        ) {
            (CheckoutMode::CurrentDirectory, None) => true,
            (CheckoutMode::Worktree, Some(baseline)) => {
                baseline.target_root == record.project.root
                    && baseline.target_root == record.request.cwd
            }
            _ => false,
        };

        if record.checkout.mode != record.request.checkout_mode
            || !record.request.cwd.is_absolute()
            || !record.request.cwd.starts_with(self.slot.root())
            || !path.is_absolute()
            || !checkout_matches
            || !baseline_matches
        {
            return Err("the record has inconsistent checkout metadata");
        }
        Ok(())
    }

    /// The Pi-import uniqueness gate, run entirely through `load`:
    /// every record of this store's directory is read with the full
    /// validation chain — version, identity, backend uniqueness and
    /// binding rules — so a corrupt or foreign file fails the import
    /// instead of being parsed raw. `current_task_id` is the importing
    /// task itself, whose own record never counts as a duplicate.
    pub(crate) fn ensure_unique_pi_import(
        &self,
        current_task_id: &str,
        identity: &crate::config::workers::PiProfileIdentity,
        external_id: &str,
    ) -> io::Result<()> {
        for entry in fs::read_dir(&self.directory)? {
            let path = entry?.path();
            if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
                continue;
            }
            let task_id = path
                .file_stem()
                .and_then(|name| name.to_str())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid task filename"))?
                .to_owned();
            if task_id == current_task_id {
                continue;
            }
            let Some(record) = self.load(&task_id)? else {
                // The file vanished between the scan and the read: it
                // cannot hold the session any more than it exists.
                continue;
            };
            if let Some(BackendState::Pi(pi)) = record.backend()
                && pi.binding.as_ref().is_some_and(|binding| {
                    binding.identity.agent_dir == identity.agent_dir
                        && binding.external_session_id == external_id
                })
            {
                return Err(io::Error::other(format!(
                    "Pi session is already managed in task {}; use its latest task instead of importing it again",
                    record.task_id
                )));
            }
        }
        Ok(())
    }

    /// Every record of one native worker session, read without any
    /// lock. Corruption and I/O failures propagate — the chain callers
    /// decide between "the chain state does not satisfy" and "the store
    /// itself is broken", and conflating them would freeze grants the
    /// executor can never honor.
    fn scan_session_chain(&self, session_id: Uuid) -> io::Result<Vec<WorkTaskRecord>> {
        let mut records = Vec::new();
        for entry in fs::read_dir(&self.directory)? {
            let path = entry?.path();
            if path.extension() != Some(std::ffi::OsStr::new("json")) {
                continue;
            }
            let task_id = path
                .file_stem()
                .and_then(|name| name.to_str())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid task filename"))?
                .to_owned();
            let other = match self.load(&task_id)? {
                Some(other) => other,
                None => continue,
            };
            if other.request.session.target_id() == session_id {
                records.push(other);
            }
        }
        Ok(records)
    }

    /// The structural verdict of one scanned chain: the unique tip, or
    /// why the chain has none (empty, a resume predecessor missing, zero
    /// or multiple tips). Purely a function of the records — the ONE
    /// rule both the lock-free grant freeze (`unique_tip_check`) and
    /// the lock-holding executor (`ensure_session_resumable`) validate
    /// against, so a frozen grant is always resumable at execution.
    fn chain_tip<'a>(
        records: &'a [WorkTaskRecord],
        session_id: Uuid,
    ) -> Result<&'a WorkTaskRecord, String> {
        if records.is_empty() {
            return Err(format!("session {session_id} has no task records"));
        }
        let task_ids: HashSet<&str> = records
            .iter()
            .map(|record| record.task_id.as_str())
            .collect();
        let mut referenced = HashSet::new();
        for record in records {
            if let WorkerSession::Resume { source_task_id, .. } = &record.request.session {
                if !task_ids.contains(source_task_id.as_str()) {
                    return Err(format!(
                        "session {session_id} has task {} referencing missing source task {source_task_id}",
                        record.task_id
                    ));
                }
                referenced.insert(source_task_id.as_str());
            }
        }
        let mut tips = records
            .iter()
            .filter(|record| !referenced.contains(record.task_id.as_str()));
        let Some(tip) = tips.next() else {
            return Err(format!("session {session_id} has no unique latest task"));
        };
        if tips.next().is_some() {
            return Err(format!(
                "session {session_id} has multiple latest task records"
            ));
        }
        Ok(tip)
    }

    /// Whether `record` is the unique tip of its native worker session
    /// chain: no other record of the same session resumes from it, every
    /// resume predecessor exists, and it is resumable — exactly the rule
    /// the executor applies under the session lock. Read-only; callers
    /// that need the session lock race the check again under it. I/O and
    /// corruption propagate; only legitimate chain-state mismatches are
    /// a plain `false`.
    pub(crate) fn unique_tip_check(&self, record: &WorkTaskRecord) -> io::Result<bool> {
        let session = record.request.session.target_id();
        let records = self.scan_session_chain(session)?;
        let tip = match Self::chain_tip(&records, session) {
            Ok(tip) => tip,
            Err(_) => return Ok(false),
        };
        if tip.task_id != record.task_id {
            return Ok(false);
        }
        match self.load_resume_source_verdict(&record.task_id) {
            Ok(_) => Ok(true),
            Err(ResumeSourceFailure::NotResumable(_)) => Ok(false),
            Err(ResumeSourceFailure::Io(error)) => Err(error),
        }
    }

    fn ensure_session_resumable(
        &self,
        guard: &WorkSessionGuard,
        requested_source_task_id: &str,
    ) -> io::Result<()> {
        let records = self.scan_session_chain(guard.session_id)?;
        let tip = Self::chain_tip(&records, guard.session_id)
            .map_err(|reason| io::Error::new(io::ErrorKind::InvalidData, reason))?;
        if tip.task_id != requested_source_task_id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "session {} has advanced to task {}; resume that latest task instead of {}",
                    guard.session_id, tip.task_id, requested_source_task_id
                ),
            ));
        }

        self.load_resume_source(&tip.task_id).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "session {} latest task {} is not resumable: {}",
                    guard.session_id, tip.task_id, error
                ),
            )
        })?;
        Ok(())
    }

    pub(crate) fn lock_resume_source(
        &self,
        source_task_id: &str,
    ) -> io::Result<(WorkTaskRecord, WorkSessionGuard)> {
        let source = self.load_resume_source(source_task_id)?;
        let guard = self.try_lock_session(source.request.session.target_id())?;
        let source = self.load_resume_source(source_task_id)?;
        if source.request.session.target_id() != guard.session_id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "resume source session changed while acquiring its lock",
            ));
        }
        self.ensure_session_resumable(&guard, source_task_id)?;
        // Forked sessions resume only what was frozen resumable at the
        // fork boundary — or what the fork itself advanced. The source
        // session pushing a native session further after the fork does not
        // extend this set; wall-clock time plays no role.
        if let Some(grants) = &self.fork_grants
            && let Some(outer) = &self.outer_session_id
        {
            let tip_is_own = source.session_id.as_deref() == Some(outer.as_str());
            let granted = grants
                .iter()
                .any(|(native, task)| *native == guard.session_id && task == source_task_id);
            if !tip_is_own && !granted {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        concat!(
                            "worker session of task {} is outside this fork's resumable set ",
                            "(the source session advanced it after the fork, or it was not resumable at the fork); ",
                            "start a new task with work_agent instead"
                        ),
                        source_task_id
                    ),
                ));
            }
        }
        Ok((source, guard))
    }

    fn create(&self, record: &WorkTaskRecord) -> io::Result<()> {
        let path = self.task_path(&record.task_id)?;
        if record.schema_version != WORK_TASK_SCHEMA_VERSION
            || record.project.key != self.project.key
            || record.project.root != self.project.root
            || record.request.task_id != record.task_id
            || record.session_id != self.outer_session_id
            || record
                .session_id
                .as_ref()
                .is_some_and(|id| Uuid::parse_str(id).is_err())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "task record version or project identity mismatch",
            ));
        }
        // Atomic create-or-fail WITHOUT the task lock: the payload is
        // written to a sibling temporary file and published by hard-link,
        // which fails atomically when the canonical name already exists.
        // The earlier lock/close/re-lock relay put a transient flock of
        // this vnode into every concurrently spawned child's file table,
        // and macOS then answered a perfectly valid claim with
        // WouldBlock — the proof is in the order tests' forensics.
        if fs::symlink_metadata(&path).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("task already exists: {}", record.task_id),
            ));
        }
        let json = serde_json::to_string_pretty(record).map_err(io::Error::other)?;
        let staging = path.with_extension(format!(
            "{}-{}.create",
            std::process::id(),
            CREATE_STAGING_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        ));
        // Exclusive creation is the write path's identity proof: a
        // pre-planted staging symlink (attacker or leftover) makes
        // create_new fail instead of silently truncating whatever it
        // points at. The file is synced before publication and the
        // parent directory after, exactly like persist::atomic_write —
        // the task either survives a crash completely or not at all.
        let staging_file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staging);
        let outcome = (|| -> io::Result<()> {
            let mut file = staging_file?;
            use std::io::Write as _;
            file.write_all(json.as_bytes())?;
            file.sync_all()?;
            drop(file);
            fs::hard_link(&staging, &path).map_err(|error| {
                if fs::symlink_metadata(&path).is_ok() {
                    io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("task already exists: {}", record.task_id),
                    )
                } else {
                    error
                }
            })?;
            if let Some(parent) = path.parent() {
                fs::File::open(parent).and_then(|directory| directory.sync_all())?;
            }
            Ok(())
        })();
        let _ = fs::remove_file(&staging);
        outcome
    }

    pub(crate) fn create_pending(&self, request: &WorkRequest) -> io::Result<WorkTaskRecord> {
        if matches!(&request.session, WorkerSession::New { .. }) && request.baseline.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "new tasks must capture their baseline after claiming the task",
            ));
        }
        let now_ms = crate::persist::now_ms()?;

        // The resume source is read EXACTLY ONCE: the checkout
        // validation, the per-backend continuations and the delivered
        // rules hash all derive from this single read.
        let source = match &request.session {
            WorkerSession::Resume { source_task_id, .. } => {
                Some(self.load_resume_source(source_task_id)?)
            }
            _ => None,
        };

        let checkout = match &request.session {
            WorkerSession::New { .. } => CheckoutRecord {
                mode: request.checkout_mode,
                path: match request.checkout_mode {
                    CheckoutMode::CurrentDirectory => Some(request.cwd.clone()),
                    CheckoutMode::Worktree | CheckoutMode::TaskDirectory => None,
                },
                branch: None,
            },
            WorkerSession::Resume { session_id, .. } => {
                let source = source.as_ref().expect("a resume read its source");
                if *session_id != source.request.session.target_id()
                    || request.cwd != source.request.cwd
                    || request.session_cwd.as_deref() != source.checkout.path.as_deref()
                    || request.checkout_mode != source.checkout.mode
                    || request.baseline != source.request.baseline
                    || request.worker_profile != source.request.worker_profile
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "resume request does not match its source task",
                    ));
                }
                source.checkout.clone()
            }
        };

        let record = WorkTaskRecord {
            schema_version: WORK_TASK_SCHEMA_VERSION,
            task_id: request.task_id.clone(),
            project: self.project.clone(),
            request: request.clone(),
            owner_run_id: None,
            session_id: self.outer_session_id.clone(),
            checkout,
            status: WorkTaskStatus::Pending,
            attempt: 0,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            last_result: None,
            last_error: None,
            candidate: match request.checkout_mode {
                CheckoutMode::CurrentDirectory | CheckoutMode::TaskDirectory => {
                    CandidateState::NotApplicable
                }
                CheckoutMode::Worktree => CandidateState::Pending,
            },
            stop_request: None,
            // The continuation of a resumable backend carries exactly
            // that backend's next-run state; GenericAgent keeps no
            // session between tasks, exactly like the flat record.
            backend: BackendField(source.as_ref().and_then(|source| match source.backend()? {
                BackendState::Pi(state) => Some(BackendState::Pi(Box::new(state.next_run()))),
                BackendState::Claude(state) => {
                    Some(BackendState::Claude(Box::new(state.next_run())))
                }
                BackendState::Codex(state) => Some(BackendState::Codex(Box::new(state.next_run()))),
                BackendState::Antigravity(state) => {
                    Some(BackendState::Antigravity(Box::new(state.next_run())))
                }
                BackendState::Grok(state) => Some(BackendState::Grok(Box::new(state.next_run()))),
                BackendState::Generic(_) => None,
            })),
            process: None,
            later_processes: Vec::new(),
            delivered_rules_hash: source
                .as_ref()
                .and_then(|source| source.delivered_rules_hash.clone()),
            // A continuation is a new invocation: it never inherits the
            // source invocation's end proof, exactly like the outcomes.
            invocation_end_proof: None,
        };
        self.create(&record)?;
        Ok(record)
    }
    pub(crate) fn claim(
        &self,
        task_id: &str,
        run_id: &str,
        session_guard: WorkSessionGuard,
    ) -> io::Result<WorkTaskGuard> {
        if run_id.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "run_id must not be empty",
            ));
        }

        let path = self.task_path(task_id)?;
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("lock"))?;
        lock.try_lock().map_err(|error| {
            let kind = match &error {
                std::fs::TryLockError::Error(inner) => inner.kind(),
                std::fs::TryLockError::WouldBlock => io::ErrorKind::WouldBlock,
            };
            io::Error::new(
                kind,
                format!(
                    "task lock {} is held: {error}",
                    path.with_extension("lock").display(),
                ),
            )
        })?;

        let mut record = self.load(task_id)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("task not found: {task_id}"),
            )
        })?;

        if session_guard.session_id != record.request.session.target_id() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "session guard does not match the task's target session",
            ));
        }

        if !matches!(record.status, WorkTaskStatus::Pending) || record.owner_run_id.is_some() {
            return Err(io::Error::other(format!(
                "task is not an unclaimed pending task: {task_id}"
            )));
        }

        record.attempt = record
            .attempt
            .checked_add(1)
            .ok_or_else(|| io::Error::other("task attempt overflow"))?;
        record.owner_run_id = Some(run_id.to_owned());
        record.status = WorkTaskStatus::Running;
        migrate_task_record(&path, &mut record)?;
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_millis();
        record.updated_at_ms = u64::try_from(millis)
            .map_err(io::Error::other)?
            .max(record.updated_at_ms);

        write_task_record(&path, &record)?;
        Ok(WorkTaskGuard {
            path,
            record,
            _lock: lock,
            _session_guard: session_guard,
            finalized: false,
        })
    }

    pub(crate) fn mark_pending_failure(&self, task_id: &str, error: &str) -> io::Result<()> {
        let path = self.task_path(task_id)?;
        // create(true): the lock FILE is not state — creation writes no
        // content and the mutual exclusion is the lock itself. Since the
        // atomic hard-link create stopped touching this file, a failure
        // before claim can be the first opener at all.
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("lock"))?;
        lock.try_lock().map_err(|error| {
            let kind = match &error {
                std::fs::TryLockError::Error(inner) => inner.kind(),
                std::fs::TryLockError::WouldBlock => io::ErrorKind::WouldBlock,
            };
            io::Error::new(
                kind,
                format!(
                    "task lock {} is held: {error}",
                    path.with_extension("lock").display(),
                ),
            )
        })?;

        let mut record = self.load(task_id)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("task not found while recording claim failure: {task_id}"),
            )
        })?;
        if !matches!(record.status, WorkTaskStatus::Pending) || record.owner_run_id.is_some() {
            return Err(io::Error::other(format!(
                "task {task_id} changed before its claim failure could be recorded"
            )));
        }
        record.status = WorkTaskStatus::Failed;
        record.last_result = None;
        record.last_error = Some(error.to_owned());
        if matches!(record.checkout.mode, CheckoutMode::Worktree) {
            record.candidate = CandidateState::Failed {
                error: "candidate not captured: task claim failed before worker start".to_owned(),
            };
        }
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_millis();
        record.updated_at_ms = u64::try_from(millis)
            .map_err(io::Error::other)?
            .max(record.updated_at_ms);
        write_task_record(&path, &record)
    }
}

#[must_use = "keep this guard until the worker result has been persisted"]
pub(crate) struct WorkTaskGuard {
    path: PathBuf,
    record: WorkTaskRecord,
    _lock: fs::File,
    _session_guard: WorkSessionGuard,
    finalized: bool,
}

impl Drop for WorkTaskGuard {
    fn drop(&mut self) {
        if self.finalized {
            return;
        }

        self.record.status = WorkTaskStatus::Unknown;
        self.record.last_result = None;
        self.record.last_error =
            Some("worker task guard dropped before the execution result was persisted".to_owned());
        if matches!(self.record.request.checkout_mode, CheckoutMode::Worktree) {
            self.record.candidate = CandidateState::Failed {
                error:
                    "candidate not captured: worker execution was interrupted before finalization"
                        .to_owned(),
            };
        }
        if let Ok(millis) = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)
            .and_then(|duration| u64::try_from(duration.as_millis()).map_err(io::Error::other))
        {
            self.record.updated_at_ms = millis.max(self.record.updated_at_ms);
        }
        let _ = self.write_record();
        self.finalized = true;
    }
}

impl WorkTaskGuard {
    /// The single backend state of the task record behind this guard.
    pub(crate) fn backend(&self) -> Option<&BackendState> {
        self.record.backend()
    }

    /// The one write of the record every mutation converges on:
    /// pretty serialization, atomically into the task's canonical path.
    /// Timestamp updates stay with the callers.
    fn write_record(&self) -> io::Result<()> {
        write_task_record(&self.path, &self.record)
    }

    /// The event log path of one backend: the legacy per-backend
    /// suffix table, one entry per backend.
    pub(crate) fn event_log_path(&self, backend: crate::worker::Backend) -> PathBuf {
        self.path
            .with_extension(format!("{}.events.jsonl", backend.slot_name()))
    }

    /// Replaces the six `save_X_state` writers. A task carries exactly
    /// one backend: writing a different variant than the one already
    /// recorded is refused, writing the same variant replaces the
    /// state. The per-backend preconditions and timestamp rules are
    /// the legacy ones, verbatim; Generic never updated the timestamp.
    pub(crate) fn set_backend(&mut self, state: BackendState) -> io::Result<()> {
        if let Some(existing) = self.record.backend()
            && existing.backend() != state.backend()
        {
            return Err(io::Error::other(format!(
                "task {} already carries {:?} state; refusing {:?}",
                self.record.task_id,
                existing.backend(),
                state.backend()
            )));
        }
        match &state {
            BackendState::Claude(_) => {
                if self.record.request.checkout_mode != CheckoutMode::CurrentDirectory
                    || self.record.request.worker_profile.is_none()
                {
                    return Err(io::Error::other(
                        "Claude Code state requires a named worker profile and direct checkout",
                    ));
                }
            }
            BackendState::Codex(_) => {
                if self.record.request.checkout_mode != CheckoutMode::CurrentDirectory
                    || self.record.request.worker_profile.is_none()
                {
                    return Err(io::Error::other(
                        "Codex state requires a named worker profile and direct checkout",
                    ));
                }
            }
            BackendState::Antigravity(_) => {
                if self.record.request.checkout_mode != CheckoutMode::CurrentDirectory
                    || self.record.request.worker_profile.is_none()
                {
                    return Err(io::Error::other(
                        "Antigravity state requires a named worker profile and direct checkout",
                    ));
                }
            }
            BackendState::Grok(_) => {
                if self.record.request.checkout_mode != CheckoutMode::Worktree {
                    return Err(io::Error::other("Grok state requires a worktree task"));
                }
            }
            BackendState::Pi(_) => {
                if self.record.request.checkout_mode != CheckoutMode::CurrentDirectory
                    || self.record.request.worker_profile.is_none()
                {
                    return Err(io::Error::other(
                        "Pi state requires a named worker profile and direct checkout",
                    ));
                }
            }
            BackendState::Generic(_) => {
                // New writes only: legacy CurrentDirectory records stay
                // readable and finishable through `record_stop` (which
                // never passes through here), but no invocation writes a
                // fresh GenericAgent state onto them.
                if self.record.request.checkout_mode != CheckoutMode::TaskDirectory {
                    return Err(io::Error::other(
                        "GenericAgent state requires a task-directory task",
                    ));
                }
            }
        }
        self.record.backend = BackendField(Some(state));
        if !matches!(self.record.backend(), Some(BackendState::Generic(_))) {
            self.record.updated_at_ms = crate::persist::now_ms()?.max(self.record.updated_at_ms);
        }
        self.write_record()
    }

    /// Persists the cause of the stop that cancelled this task. Best
    /// effort is not acceptable here either: a record that cannot record
    /// the stop is a record the recovery cannot reason about.
    pub(crate) fn save_stop_request(
        &mut self,
        cause: Option<crate::stop_gate::StopCause>,
    ) -> io::Result<()> {
        // First cause wins, exactly like the turn stop gate: the reason
        // that ACTUALLY STARTED this cancellation is the fact. A later
        // re-cancel — or a service drain racing in behind a manual
        // cancel — must never overwrite it (a reverse-order graceful
        // first is equally protected: it keeps its own notification).
        if self.record.stop_request.is_some() {
            return Ok(());
        }
        self.record.stop_request = Some(StopRequestRecord {
            cause: cause
                .map_or("unknown", crate::stop_gate::StopCause::as_str)
                .to_owned(),
            at_ms: crate::persist::now_ms()?,
        });
        self.record.updated_at_ms = crate::persist::now_ms()?.max(self.record.updated_at_ms);
        self.write_record()
    }

    /// Records a worktree Grok just created, with the state that binds it,
    /// before anything else runs in it: a failure later in the task keeps
    /// the path.
    pub(crate) fn save_grok_worktree(
        &mut self,
        path: &Path,
        state: &crate::worker::backend::grok::GrokTaskRecord,
    ) -> io::Result<()> {
        if self.record.request.checkout_mode != CheckoutMode::Worktree
            || !matches!(self.record.request.session, WorkerSession::New { .. })
            || self.record.checkout.path.is_some()
        {
            return Err(io::Error::other(
                "only a new worktree task records the worktree it created",
            ));
        }
        self.record.checkout.path = Some(path.to_path_buf());
        self.record.request.session_cwd = Some(path.to_path_buf());
        self.set_backend(BackendState::Grok(Box::new(state.clone())))
    }

    pub(crate) fn antigravity_cli_log_path(&self) -> PathBuf {
        self.path.with_extension("antigravity.cli.log")
    }

    pub(crate) fn save_received(&self, field: &str, value: &serde_json::Value) -> io::Result<()> {
        use std::io::Write;
        let directory = self.path.with_extension("received");
        fs::create_dir_all(&directory)?;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(directory.join("content.jsonl"))?;
        let encoded = encode_received_line(&serde_json::json!({"field":field,"value":value}));
        file.write_all(encoded.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_data()
    }

    pub(crate) fn save_delivered_rules_hash(&mut self, hash: &str) -> io::Result<()> {
        self.record.delivered_rules_hash = Some(hash.to_owned());
        self.write_record()
    }

    /// The invocation-end evidence of this task as the guard's record
    /// currently knows it. The backends write the end proof into the
    /// state they hand to `save_*_state`, which updates this copy even
    /// when the write underneath fails — so an answered operation stays
    /// evidence here exactly when the finalizing write could not carry
    /// it to disk.
    pub(crate) fn end_evidence(&self) -> Option<String> {
        crate::worker::stop::invocation_end_evidence(&self.record)
    }

    pub(crate) fn ownership_path(&self) -> PathBuf {
        self.path.with_extension("pi.runtime")
    }

    pub(crate) fn task_id(&self) -> &str {
        &self.record.task_id
    }

    pub(crate) fn project_key(&self) -> &str {
        &self.record.project.key
    }

    /// Persist an adapter identity right after spawn, so a crash at any later
    /// point leaves an identity the next claim can verify. The first process
    /// goes to `process`; every later one is appended to `later_processes`.
    pub(crate) fn save_process(&mut self, identity: ProcessIdentity) -> io::Result<()> {
        if self.record.process.is_none() {
            self.record.process = Some(identity);
        } else {
            self.record.later_processes.push(identity);
        }
        self.record.updated_at_ms = crate::persist::now_ms()?.max(self.record.updated_at_ms);
        self.write_record()
    }

    /// Saves a command process group identity, idempotent on the full
    /// (pid, start_token) pair: the same pid under a different start
    /// token is a different process and is appended, while a retry of
    /// an already recorded identity writes the unchanged record without
    /// duplicating the entry the earlier attempt may have serialized.
    pub(crate) fn save_group(&mut self, identity: &ProcessIdentity) -> io::Result<()> {
        let known = self.record.process.as_ref() == Some(identity)
            || self.record.later_processes.contains(identity);
        if !known {
            if self.record.process.is_none() {
                self.record.process = Some(identity.clone());
            } else {
                self.record.later_processes.push(identity.clone());
            }
        }
        self.record.updated_at_ms = crate::persist::now_ms()?.max(self.record.updated_at_ms);
        self.write_record()
    }

    pub(crate) async fn finish(
        mut self,
        outcome: &Result<WorkResult, WorkAgentError>,
    ) -> io::Result<WorkTaskRecord> {
        match outcome {
            Ok(result) => {
                if result.task_id != self.record.task_id
                    || result.session_id != self.record.request.session.target_id()
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "worker result task/session identity mismatch",
                    ));
                }
                self.record.status = match &result.status {
                    WorkStatus::Completed => WorkTaskStatus::Completed,
                    WorkStatus::Failed => WorkTaskStatus::Failed,
                    WorkStatus::NeedsReview => WorkTaskStatus::NeedsReview,
                };
                self.record.last_result = Some(result.clone());
                self.record.last_error = None;
            }
            Err(error) => {
                self.record.status = match error {
                    WorkAgentError::Configuration(_) => WorkTaskStatus::Failed,
                    WorkAgentError::Launch(_) | WorkAgentError::Protocol(_) => {
                        WorkTaskStatus::Unknown
                    }
                };
                self.record.last_result = None;
                self.record.last_error = Some(error.to_string());
            }
        }
        if self.record.invocation_end_proof.is_none()
            && matches!(
                outcome,
                Err(WorkAgentError::Configuration(_)) | Err(WorkAgentError::Launch(_))
            )
        {
            // Configuration and launch failures are all constructed
            // before the backend dispatched anything native: the
            // operation provably never started. This record-level proof
            // is what keeps their checkout occupancy releasable from
            // history even though no backend state exists.
            self.record.invocation_end_proof =
                Some("the invocation failed before dispatching any native operation".into());
        }
        self.record.candidate = self.capture_outcome(outcome).await;
        let interrupted_outcome = match self.record.backend() {
            Some(BackendState::Generic(state)) => matches!(
                state.termination.as_str(),
                "cancelled" | "timeout" | "needs_input"
            ),
            Some(BackendState::Pi(pi)) => pi.outcome.as_ref().is_some_and(|native| {
                matches!(
                    native.termination,
                    crate::worker::backend::pi::PiTermination::Cancelled
                        | crate::worker::backend::pi::PiTermination::Timeout
                        | crate::worker::backend::pi::PiTermination::Interrupted
                        | crate::worker::backend::pi::PiTermination::NeedsInput
                )
            }),
            Some(BackendState::Claude(claude)) => {
                claude.outcome.as_ref().is_some_and(|outcome| {
                    matches!(
                        outcome.termination,
                        crate::worker::backend::claude::ClaudeTermination::Cancelled
                            | crate::worker::backend::claude::ClaudeTermination::Timeout
                            | crate::worker::backend::claude::ClaudeTermination::Interrupted
                            | crate::worker::backend::claude::ClaudeTermination::NeedsInput
                    )
                })
            }
            Some(BackendState::Codex(codex)) => codex.outcome.as_ref().is_some_and(|outcome| {
                matches!(
                    outcome.termination,
                    crate::worker::backend::codex::CodexTermination::Cancelled
                        | crate::worker::backend::codex::CodexTermination::Timeout
                        | crate::worker::backend::codex::CodexTermination::Interrupted
                        | crate::worker::backend::codex::CodexTermination::NeedsInput
                )
            }),
            Some(BackendState::Antigravity(antigravity)) => {
                antigravity.outcome.as_ref().is_some_and(|outcome| {
                    matches!(
                        outcome.termination,
                        crate::worker::backend::antigravity::AntigravityTermination::Cancelled
                            | crate::worker::backend::antigravity::AntigravityTermination::Timeout
                            | crate::worker::backend::antigravity::AntigravityTermination::Interrupted
                            | crate::worker::backend::antigravity::AntigravityTermination::NeedsInput
                    )
                })
            }
            Some(BackendState::Grok(grok)) => grok.outcome.as_ref().is_some_and(|outcome| {
                matches!(
                    outcome.termination,
                    crate::worker::backend::grok::GrokTermination::Cancelled
                        | crate::worker::backend::grok::GrokTermination::Timeout
                        | crate::worker::backend::grok::GrokTermination::Interrupted
                )
            }),
            None => false,
        };
        if interrupted_outcome {
            self.record.status = WorkTaskStatus::Interrupted;
        }
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_millis();
        self.record.updated_at_ms = u64::try_from(millis)
            .map_err(io::Error::other)?
            .max(self.record.updated_at_ms);

        self.write_record()?;
        self.finalized = true;
        Ok(self.record.clone())
    }

    pub(crate) fn prepare_baseline(&mut self, baseline: WorkBaseline) -> io::Result<WorkRequest> {
        if !matches!(self.record.status, WorkTaskStatus::Running)
            || !matches!(&self.record.request.session, WorkerSession::New { .. })
            || self.record.request.checkout_mode != CheckoutMode::Worktree
            || self.record.request.baseline.is_some()
            || baseline.target_root != self.record.project.root
            || baseline.target_root != self.record.request.cwd
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "task cannot accept this worktree baseline",
            ));
        }
        self.record.request.baseline = Some(baseline);
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_millis();
        self.record.updated_at_ms = u64::try_from(millis)
            .map_err(io::Error::other)?
            .max(self.record.updated_at_ms);

        self.write_record()?;
        Ok(self.record.request.clone())
    }
    async fn capture_outcome(
        &self,
        outcome: &Result<WorkResult, WorkAgentError>,
    ) -> CandidateState {
        if self.record.request.checkout_mode != CheckoutMode::Worktree {
            return CandidateState::NotApplicable;
        }

        let captured = async {
            let report = outcome.as_ref().map_err(|error| {
                io::Error::other(format!(
                    "candidate not captured: worker returned no verified report: {error}"
                ))
            })?;
            if !matches!(
                self.record.backend(),
                Some(BackendState::Grok(grok)) if grok.cleanup_confirmed
            ) {
                return Err(io::Error::other(
                    "candidate not captured: Grok process exit was not confirmed, so the worktree may still change",
                ));
            }
            let baseline = self.record.request.baseline.as_ref().ok_or_else(|| {
                io::Error::other("candidate not captured: task has no saved baseline")
            })?;
            let worktree = report.worktree_path.as_deref().ok_or_else(|| {
                io::Error::other("candidate not captured: worker has no verified worktree path")
            })?;
            capture_candidate(
                baseline,
                Uuid::new_v4(),
                worktree,
                &self.path.with_extension("candidate.patch"),
            )
            .await
        }
        .await;

        match captured {
            Ok(state) => state,
            Err(error) => CandidateState::Failed {
                error: error.to_string(),
            },
        }
    }
}

fn migrate_task_record(path: &Path, record: &mut WorkTaskRecord) -> io::Result<()> {
    if matches!(record.schema_version, 9 | 10) {
        let backup = path.with_extension(format!("v{}.bak", record.schema_version));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&backup)
        {
            Ok(mut file) => {
                use std::io::Write;
                file.write_all(&fs::read(path)?)?;
                file.sync_all()?;
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        record.schema_version = WORK_TASK_SCHEMA_VERSION;
    }
    Ok(())
}

fn paths_project_sessions(home: &Path, project: &ProjectIdentity) -> PathBuf {
    home.join("projects").join(&project.key).join("sessions")
}

/// `WorkTaskStore::unique_tip_check` as a free function for the fork
/// kernel, which must not depend on the store's method surface.
pub(crate) fn is_unique_tip(store: &WorkTaskStore, record: &WorkTaskRecord) -> io::Result<bool> {
    store.unique_tip_check(record)
}

/// Test-only seeder shared by the isolation tests below and the
/// fork-grants integration test of `session.rs`: a terminal, resumable
/// Pi record (binding present, cleanup confirmed, checkout metadata
/// consistent for the main-directory slot) written through the store's
/// own persistence path — `create_pending` plus a direct rewrite of the
/// persisted record, because no public API constructs a terminal native
/// binding.
#[cfg(test)]
pub(crate) fn seed_resumable_pi_record(
    store: &WorkTaskStore,
    project_root: &Path,
    task_id: &str,
    session: uuid::Uuid,
) {
    use crate::worker::WorkerSession;
    let request = crate::worker::WorkRequest {
        worker_profile: Some("pi-main".into()),
        pi_operation: Default::default(),
        task_id: task_id.into(),
        prompt: "p".into(),
        cwd: project_root.to_path_buf(),
        session_cwd: None,
        session: WorkerSession::New {
            session_id: session,
        },
        checkout_mode: CheckoutMode::CurrentDirectory,
        baseline: None,
        system_prompt: None,
        rules_hash: None,
    };
    let mut record = store.create_pending(&request).unwrap();
    record.backend = BackendField(Some(BackendState::Pi(Box::new(
        crate::worker::backend::pi::PiTaskRecord {
            turn_capable: true,
            binding: Some(crate::worker::backend::pi::PiSessionBinding {
                identity: crate::config::workers::PiProfileIdentity {
                    profile_id: "pi-main".into(),
                    build_id: "test".into(),
                    pi_command: project_root.join("pi"),
                    agent_dir: project_root.join("agent"),
                    adapter_data_dir: project_root.join("adapter"),
                    pi_version: "1".into(),
                },
                external_session_id: "ext-1".into(),
                cwd: project_root.to_path_buf(),
                session_file: project_root.join("session.jsonl"),
                leaf_id: None,
            }),
            binding_invalid: false,
            phase: crate::worker::backend::pi::PiPhase::Finished,
            controls: Vec::new(),
            agent_info: None,
            negotiated_capabilities: None,
            verification: Default::default(),
            process: None,
            cleanup_confirmed: true,
            external_advancement: None,
            outcome: None,
            end_proof: None,
            event_log: None,
            events_truncated: false,
            before: None,
            after: None,
            control_result: None,
            ownership_path: None,
            ownership_token: None,
            ownership_receipt: None,
        },
    ))));
    record.status = WorkTaskStatus::Completed;
    let path = store.task_path(task_id).unwrap();
    let json = serde_json::to_string_pretty(&record).unwrap();
    crate::persist::atomic_write(&path, &json).unwrap();
}

#[cfg(test)]
mod serde_tests;

#[cfg(test)]
mod isolation_tests {
    //! §4.2 work_task rows: cross-checkout refusal, frozen fork grants,
    //! and recover of a task whose managed checkout is gone. Records are
    //! built through `create_pending` and finished by direct mutation of
    //! the persisted record — the store's own save path — because no
    //! public API constructs a terminal native binding.
    use super::*;
    use crate::worker::WorkerSession;

    struct Fx {
        root: PathBuf,
        home: PathBuf,
        project_root: PathBuf,
        paths: RuagentPaths,
        project: ProjectIdentity,
    }

    impl Fx {
        fn new() -> Self {
            let base = std::env::temp_dir().join(format!("ruagent-wt-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&base).unwrap();
            let base = fs::canonicalize(&base).unwrap();
            let home = base.join("home");
            let project_root = base.join("project");
            std::fs::create_dir_all(&home).unwrap();
            std::fs::create_dir_all(&project_root).unwrap();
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

        fn store(&self, session: &str) -> WorkTaskStore {
            WorkTaskStore::open(&self.paths, self.project.clone(), Some(session.to_owned()))
                .unwrap()
        }

        /// A terminal, resumable Pi record: binding present, cleanup
        /// confirmed, checkout metadata consistent for the MAIN slot.
        fn resumable_pi_record(&self, store: &WorkTaskStore, task_id: &str, session: uuid::Uuid) {
            seed_resumable_pi_record(store, &self.project_root, task_id, session);
        }
    }

    impl Drop for Fx {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    /// Cross-checkout refusal (§4.2): a store whose slot is Isolated for
    /// checkout w/<b> refuses to even READ the resume metadata of a task
    /// that ran in the main directory — the cwd containment check is
    /// against the slot root, not the project root.
    #[test]
    fn isolated_slot_refuses_main_directory_resume_source() {
        let fx = Fx::new();
        let outer = "bbbbbbbb-0000-0000-0000-000000000000";
        let main_store = fx.store(outer);
        let session = uuid::Uuid::new_v4();
        fx.resumable_pi_record(&main_store, "main-task", session);
        // Sanity: the MAIN-slot store accepts it.
        assert!(main_store.load_resume_source("main-task").is_ok());
        // The same record read through an ISOLATED slot rooted elsewhere
        // must fail: its cwd is outside the slot root.
        let isolated_root = fx.home.join("w").join(outer);
        std::fs::create_dir_all(&isolated_root).unwrap();
        let isolated = WorkTaskStore::open_with(
            &fx.paths,
            fx.project.clone(),
            Some(outer.to_owned()),
            Some(crate::worker::checkout::CheckoutSlot::Isolated {
                session_id: outer.to_owned(),
                root: isolated_root,
            }),
            None,
        )
        .unwrap();
        let error = isolated.load_resume_source("main-task").unwrap_err();
        assert!(
            error.to_string().contains("checkout metadata")
                || error.to_string().contains("inconsistent"),
            "the refusal names the metadata mismatch: {error}"
        );
    }

    /// The interruption note written by `record_stop` must not claim any
    /// exit was observed: this very test proves the reboot verdict, where no
    /// process was observed at all — and the same note is written for the
    /// already-confirmed verdict or for a task that never dispatched. The
    /// note must say the check covers only recorded processes and may have
    /// passed without observing exits, and must end in the explicit-resume
    /// guidance.
    #[test]
    fn interrupted_record_makes_no_exit_claim_without_exit_observation() {
        let fx = Fx::new();
        let store = fx.store("cccccccc-0000-0000-0000-000000000000");
        let session = uuid::Uuid::new_v4();
        seed_resumable_pi_record(&store, &fx.project_root, "running-task", session);
        let mut record = store.load("running-task").unwrap().unwrap();
        record.status = WorkTaskStatus::Running;
        match record.backend.0.as_mut().unwrap() {
            BackendState::Pi(pi) => pi.cleanup_confirmed = false,
            _ => unreachable!(),
        }
        let path = store.task_path("running-task").unwrap();
        crate::persist::atomic_write(&path, &serde_json::to_string_pretty(&record).unwrap())
            .unwrap();
        // claimed at boot: the reboot proof never inspects processes.
        let evidence = crate::worker::stop::confirm_stopped(
            &store,
            "running-task",
            std::time::SystemTime::UNIX_EPOCH,
        )
        .unwrap();
        let crate::worker::stop::StopEvidence::Confirmed(proof) = evidence else {
            panic!("the reboot verdict must confirm: {evidence:?}");
        };
        let written = store.record_stop("running-task", &proof).unwrap().unwrap();
        assert!(matches!(written.status, WorkTaskStatus::Interrupted));
        let note = written.last_error.as_deref().unwrap();
        assert!(note.contains("stop check passed"), "{note}");
        assert!(note.contains("recorded"), "{note}");
        assert!(note.contains("without observing any exit"), "{note}");
        assert!(note.contains("Resume with new instructions"), "{note}");
        assert!(!note.contains("confirmed exited"), "{note}");
        assert!(!note.contains("every process"), "{note}");
        assert!(matches!(
            written.backend(),
            Some(BackendState::Pi(pi)) if pi.cleanup_confirmed
        ));
        let reloaded = store.load("running-task").unwrap().unwrap();
        assert_eq!(reloaded.last_error.as_deref(), Some(note));
        assert!(matches!(reloaded.status, WorkTaskStatus::Interrupted));
    }

    /// Frozen grants (§4.2): a forked session resumes exactly what was
    /// frozen at the fork boundary — the granted (native, task) pair — and
    /// refuses everything else, including the same native session advanced
    /// past the grant.
    #[test]
    fn fork_grants_gate_exact_pairs_only() {
        let fx = Fx::new();
        // The source session's own store: its tasks are recorded under
        // the SOURCE outer session, as in production.
        let source_outer = "11111111-0000-0000-0000-000000000000";
        let fork_outer = "cccccccc-0000-0000-0000-000000000000";
        let source_store = fx.store(source_outer);
        let native = uuid::Uuid::new_v4();
        fx.resumable_pi_record(&source_store, "granted-task", native);
        // Sanity: the source itself resumes its own tip.
        assert!(source_store.lock_resume_source("granted-task").is_ok());
        // A fork carrying the grant for (native, granted-task).
        let fork_store = WorkTaskStore::open_with(
            &fx.paths,
            fx.project.clone(),
            Some(fork_outer.to_owned()),
            None,
            Some(vec![(native, "granted-task".to_owned())]),
        )
        .unwrap();
        // The exact granted pair passes the gate.
        // Scope the first lock: the returned guard holds the native
        // session lock, so it must drop before later probes of the same
        // session — as the worker admin loop does per task.
        {
            let result = fork_store.lock_resume_source("granted-task");
            assert!(
                result.is_ok(),
                "the frozen grant must pass: {}",
                result.err().map(|e| e.to_string()).unwrap_or_default()
            );
        }
        // A task of a DIFFERENT native session — even in the same
        // directory — is not in the frozen set and is refused.
        let other_native = uuid::Uuid::new_v4();
        fx.resumable_pi_record(&source_store, "other-task", other_native);
        let refused = fork_store.lock_resume_source("other-task");
        match refused {
            Err(error) => assert!(
                error.to_string().contains("resumable set"),
                "the refusal names the frozen set: {error}"
            ),
            Ok(_) => panic!("an ungranted task must not resume in the fork"),
        }
        // The same native session ADVANCED past the grant: a newer task
        // resumes from granted-task, so granted-task is no longer the
        // unique tip — the refusal then names the advancement, which is
        // exactly why frozen grants never extend.
        let resume_request = crate::worker::WorkRequest {
            worker_profile: Some("pi-main".into()),
            pi_operation: Default::default(),
            task_id: "advanced-task".into(),
            prompt: "p".into(),
            cwd: fx.project_root.clone(),
            session_cwd: None,
            session: WorkerSession::Resume {
                source_task_id: "granted-task".into(),
                session_id: native,
            },
            checkout_mode: CheckoutMode::CurrentDirectory,
            baseline: None,
            system_prompt: None,
            rules_hash: None,
        };
        // The resume request must mirror the source exactly: same cwd,
        // and session_cwd equal to the source's confirmed checkout path.
        let mut resume_request = resume_request;
        resume_request.session_cwd = Some(fx.project_root.clone());
        let mut advanced = source_store.create_pending(&resume_request).unwrap();
        advanced.backend = BackendField(
            source_store
                .load("granted-task")
                .unwrap()
                .unwrap()
                .backend
                .0
                .clone(),
        );
        advanced.status = WorkTaskStatus::Completed;
        let path = source_store.task_path("advanced-task").unwrap();
        crate::persist::atomic_write(&path, &serde_json::to_string_pretty(&advanced).unwrap())
            .unwrap();
        let refused = fork_store.lock_resume_source("granted-task");
        match refused {
            Err(error) => assert!(
                error.to_string().contains("advanced") || error.to_string().contains("resumable"),
                "the advanced chain is refused with the reason: {error}"
            ),
            Ok(_) => panic!("a superseded grant tip must not resume"),
        }
    }

    /// Frozen grants: an unrelated session of the same directory (no
    /// grants for it) is refused; a fork WITHOUT grants (session_id=None
    /// record) is refused by the same gate's shape.
    #[test]
    fn fork_grants_refuse_unrelated_sessions() {
        let fx = Fx::new();
        let source_outer = "22222222-0000-0000-0000-000000000000";
        let fork_outer = "dddddddd-0000-0000-0000-000000000000";
        let source_store = fx.store(source_outer);
        let native = uuid::Uuid::new_v4();
        fx.resumable_pi_record(&source_store, "task-x", native);
        // Grants exist but name a DIFFERENT task of a DIFFERENT native
        // session.
        let fork_store = WorkTaskStore::open_with(
            &fx.paths,
            fx.project.clone(),
            Some(fork_outer.to_owned()),
            None,
            Some(vec![(uuid::Uuid::new_v4(), "some-other-task".to_owned())]),
        )
        .unwrap();
        let refused = fork_store.lock_resume_source("task-x");
        assert!(
            refused.is_err(),
            "grants for other sessions never cover this one"
        );
    }

    /// Grants gate: a record the SOURCE session itself owns is still
    /// refused in the fork child when it is not in the frozen set — the
    /// exact state of a `/clear`ed source: the call dropped out of the
    /// context at the clear, so the freeze never granted it, while the
    /// record on disk still carries the source's session id. Ownership
    /// alone is never a grant.
    #[test]
    fn fork_grants_refuse_cleared_source_session_records() {
        let fx = Fx::new();
        let source_outer = "33333333-0000-0000-0000-000000000000";
        let fork_outer = "44444444-0000-0000-0000-000000000000";
        let source_store = fx.store(source_outer);
        let native = uuid::Uuid::new_v4();
        fx.resumable_pi_record(&source_store, "cleared-task", native);
        // The record is owned by the source (its session_id is the
        // source's) but never enters the child's frozen set — the
        // freeze saw no surviving call for it after the clear.
        let record = source_store.load("cleared-task").unwrap().unwrap();
        assert_eq!(record.session_id.as_deref(), Some(source_outer));
        let fork_store = WorkTaskStore::open_with(
            &fx.paths,
            fx.project.clone(),
            Some(fork_outer.to_owned()),
            None,
            Some(vec![]),
        )
        .unwrap();
        let refused = fork_store.lock_resume_source("cleared-task");
        match refused {
            Err(error) => assert!(
                error.to_string().contains("resumable set"),
                "the refusal is the frozen-set gate, not a missing record: {error}"
            ),
            Ok(_) => panic!("a cleared, ungranted task must not resume in the fork"),
        }
    }

    /// Grants gate: a record with `session_id = None` — written by a
    /// store opened without an outer session, the CLI `ruagent worker`
    /// path — is refused in the fork child even though it is the unique
    /// tip of its native session: it belongs to no session, so it can
    /// never be frozen into a grant either.
    #[test]
    fn fork_grants_refuse_sessionless_records() {
        let fx = Fx::new();
        let fork_outer = "55555555-0000-0000-0000-000000000000";
        let cli_store = WorkTaskStore::open(&fx.paths, fx.project.clone(), None).unwrap();
        let native = uuid::Uuid::new_v4();
        fx.resumable_pi_record(&cli_store, "cli-task", native);
        let record = cli_store.load("cli-task").unwrap().unwrap();
        assert_eq!(
            record.session_id, None,
            "the seeder mirrors CLI-written records"
        );
        // Sanity: the CLI-shaped store itself resumes it fine — the
        // refusal must be the fork's gate, not a broken record.
        assert!(
            cli_store.lock_resume_source("cli-task").is_ok(),
            "a sessionless store resumes its own record"
        );
        let fork_store = WorkTaskStore::open_with(
            &fx.paths,
            fx.project.clone(),
            Some(fork_outer.to_owned()),
            None,
            Some(vec![]),
        )
        .unwrap();
        let refused = fork_store.lock_resume_source("cli-task");
        match refused {
            Err(error) => assert!(
                error.to_string().contains("resumable set"),
                "the refusal is the frozen-set gate: {error}"
            ),
            Ok(_) => panic!("a sessionless record must not resume in the fork"),
        }
    }

    /// Recover of a task whose managed isolated checkout no longer exists
    /// (§4.2 门禁): the refusal names the managed checkout instead of
    /// falling back to the main directory.
    #[test]
    fn recover_of_task_in_gone_managed_checkout_refuses() {
        let fx = Fx::new();
        let outer = "eeeeeeee-0000-0000-0000-000000000000";
        let store = fx.store(outer);
        // Forge a record whose checkout path lives in the managed
        // namespace w/<sid>, with matching v2 metadata.
        let sid = uuid::Uuid::new_v4().to_string();
        let request = crate::worker::WorkRequest {
            worker_profile: Some("pi-main".into()),
            pi_operation: Default::default(),
            task_id: "managed-task".into(),
            prompt: "p".into(),
            cwd: fx.project_root.clone(),
            session_cwd: None,
            session: WorkerSession::New {
                session_id: uuid::Uuid::new_v4(),
            },
            checkout_mode: CheckoutMode::CurrentDirectory,
            baseline: None,
            system_prompt: None,
            rules_hash: None,
        };
        fx.resumable_pi_record(&store, "managed-task", request.session.target_id());
        let mut record = store.load("managed-task").unwrap().unwrap();
        let managed = fx.home.join("w").join(&sid);
        record.checkout.path = Some(managed.clone());
        record.session_id = Some(sid.clone());
        record.status = WorkTaskStatus::Interrupted;
        let path = store.task_path("managed-task").unwrap();
        crate::persist::atomic_write(&path, &serde_json::to_string_pretty(&record).unwrap())
            .unwrap();
        // The managed checkout never existed: recover must refuse with
        // the managed-checkout wording, NOT touch the main directory.
        let error = store.recover("managed-task").unwrap_err();
        assert!(
            error.to_string().contains("managed isolated checkout")
                || error.to_string().contains("cannot be recovered")
                || error.to_string().contains("no longer exists"),
            "the refusal names the managed checkout: {error}"
        );
    }

    /// `recover` of a task whose recorded path escapes the managed
    /// namespace but still carries a managed shape is refused as a
    /// violation, never silently recovering against main.
    #[test]
    fn recover_managed_shape_outside_namespace_is_violation() {
        let fx = Fx::new();
        let outer = "ffffffff-0000-0000-0000-000000000000";
        let store = fx.store(outer);
        let sid = uuid::Uuid::new_v4().to_string();
        let request = crate::worker::WorkRequest {
            worker_profile: Some("pi-main".into()),
            pi_operation: Default::default(),
            task_id: "escape-task".into(),
            prompt: "p".into(),
            cwd: fx.project_root.clone(),
            session_cwd: None,
            session: WorkerSession::New {
                session_id: uuid::Uuid::new_v4(),
            },
            checkout_mode: CheckoutMode::CurrentDirectory,
            baseline: None,
            system_prompt: None,
            rules_hash: None,
        };
        fx.resumable_pi_record(&store, "escape-task", request.session.target_id());
        let mut record = store.load("escape-task").unwrap().unwrap();
        // Inside w/<sid> in shape but the session id in the record does
        // NOT match the namespace sid — a violation, not a fallback.
        let managed = fx.home.join("w").join(&sid);
        std::fs::create_dir_all(&managed).unwrap();
        record.checkout.path = Some(managed.clone());
        record.session_id = Some(uuid::Uuid::new_v4().to_string());
        let path = store.task_path("escape-task").unwrap();
        crate::persist::atomic_write(&path, &serde_json::to_string_pretty(&record).unwrap())
            .unwrap();
        let error = store.recover("escape-task").unwrap_err();
        assert!(
            error.to_string().contains("violates") || error.to_string().contains("refusing"),
            "the namespace violation is named: {error}"
        );
    }

    /// stage1 review P1 (item 2): a record whose recorded path NAMES
    /// the managed namespace but RESOLVES outside it — a symlink inside
    /// w/ redirecting the session directory — is refused with the
    /// violation wording. The main directory is never touched: the
    /// recovery must not fall back to Main for a managed-shape record.
    #[test]
    fn recover_managed_shape_symlinked_outside_namespace_is_violation() {
        let fx = Fx::new();
        let outer = "eeeeeeee-0000-0000-0000-000000000000";
        let store = fx.store(outer);
        let sid = uuid::Uuid::new_v4().to_string();
        fx.resumable_pi_record(&store, "link-task", uuid::Uuid::new_v4());
        let mut record = store.load("link-task").unwrap().unwrap();
        record.session_id = Some(sid.clone());
        // The recorded path is w/<sid> in shape — but w/<sid> is a
        // symlink to a directory OUTSIDE the namespace.
        let outside = fx.root.join("outside-target");
        std::fs::create_dir_all(&outside).unwrap();
        let w = fx.home.join("w");
        std::fs::create_dir_all(&w).unwrap();
        let link = w.join(&sid);
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        record.checkout.path = Some(link.clone());
        // v2 metadata agreeing with the record, so ONLY the resolution
        // can be at fault.
        let sessions = crate::worker::task::paths_project_sessions(&fx.home, &fx.project);
        let session_dir = sessions.join(&sid);
        std::fs::create_dir_all(&session_dir).unwrap();
        let metadata = serde_json::json!({
            "schemaVersion": crate::session::ISOLATED_SESSION_SCHEMA_VERSION,
            "id": sid,
            "projectId": fx.project.key,
            "status": "stopped",
            "createdAt": "2025-01-01T00:00:00Z",
            "updatedAt": "2025-01-01T00:00:00Z",
            "title": "t",
            "model": "m",
            "gitRoot": fx.project_root,
            "isGit": true,
            "lastCwd": link,
            "checkout": {
                "path": link,
                "branch": format!("refs/heads/ruagent/{sid}"),
                "base": "0".repeat(40),
                "gitDir": link.join(".git"),
            }
        });
        std::fs::write(
            session_dir.join("metadata.json"),
            serde_json::to_string_pretty(&metadata).unwrap(),
        )
        .unwrap();
        let path = store.task_path("link-task").unwrap();
        crate::persist::atomic_write(&path, &serde_json::to_string_pretty(&record).unwrap())
            .unwrap();
        let error = store.recover("link-task").unwrap_err();
        assert!(
            error.to_string().contains("violates")
                && error.to_string().contains("resolves outside"),
            "the resolution violation is named: {error}"
        );
    }

    /// stage1 review P2 (item 7): a chain with a resumable leaf but a
    /// MISSING predecessor is not a unique tip — the freeze must not
    /// write a grant the executor would refuse. Both paths share the
    /// one validation: the lock-free check answers false, the
    /// lock-holding executor errors naming the missing predecessor.
    #[test]
    fn broken_chain_is_no_unique_tip_anywhere() {
        let fx = Fx::new();
        let outer = "33333333-0000-0000-0000-000000000000";
        let store = fx.store(outer);
        let native = uuid::Uuid::new_v4();
        // leaf resumes from "ghost-task", which does not exist. The
        // record is created as New first (a missing predecessor rightly
        // fails at create_pending validation — the executor's own
        // guard), then rewritten into the broken shape by direct
        // mutation of the persisted record, the way real corruption
        // would produce it.
        let request = crate::worker::WorkRequest {
            worker_profile: Some("pi-main".into()),
            pi_operation: Default::default(),
            task_id: "leaf-task".into(),
            prompt: "p".into(),
            cwd: fx.project_root.clone(),
            session_cwd: Some(fx.project_root.clone()),
            session: WorkerSession::New { session_id: native },
            checkout_mode: CheckoutMode::CurrentDirectory,
            baseline: None,
            system_prompt: None,
            rules_hash: None,
        };
        // A donor in an UNRELATED native session supplies the terminal
        // binding; its file is then removed so the chain under test has
        // exactly one record.
        let donor_native = uuid::Uuid::new_v4();
        fx.resumable_pi_record(&store, "donor-task", donor_native);
        let backend = store.load("donor-task").unwrap().unwrap().backend.0;
        fs::remove_file(store.task_path("donor-task").unwrap()).unwrap();
        let mut leaf = store.create_pending(&request).unwrap();
        leaf.backend = BackendField(backend);
        leaf.status = WorkTaskStatus::Completed;
        leaf.checkout.path = Some(fx.project_root.clone());
        leaf.request.session = WorkerSession::Resume {
            source_task_id: "ghost-task".into(),
            session_id: native,
        };
        let path = store.task_path("leaf-task").unwrap();
        crate::persist::atomic_write(&path, &serde_json::to_string_pretty(&leaf).unwrap()).unwrap();
        // The lock-free freeze check: a plain false, never a grant.
        assert!(
            !store.unique_tip_check(&leaf).unwrap(),
            "a chain with a missing predecessor has no unique tip"
        );
        // The lock-holding executor refuses with the broken-chain
        // reason — the two paths validate the same rule.
        let error = match store.lock_resume_source("leaf-task") {
            Ok(_) => panic!("a broken chain must not resume"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("missing source task"),
            "the executor names the missing predecessor: {error}"
        );
    }

    /// stage1 review P2 (item 7): corruption of a record file is NEVER
    /// a plain "not the tip" — the freeze check propagates the I/O
    /// class instead of silently freezing nothing or, worse, freezing a
    /// grant on partial facts.
    #[test]
    fn corrupt_record_propagates_through_tip_check() {
        let fx = Fx::new();
        let outer = "44444444-0000-0000-0000-000000000000";
        let store = fx.store(outer);
        let native = uuid::Uuid::new_v4();
        fx.resumable_pi_record(&store, "tip-task", native);
        let record = store.load("tip-task").unwrap().unwrap();
        assert!(store.unique_tip_check(&record).unwrap());
        // Corrupt an unrelated record of the same directory — reading
        // the chain must fail, not silently exclude it.
        let trash = crate::worker::WorkRequest {
            worker_profile: Some("pi-main".into()),
            pi_operation: Default::default(),
            task_id: "corrupt-task".into(),
            prompt: "p".into(),
            cwd: fx.project_root.clone(),
            session_cwd: None,
            session: WorkerSession::New {
                session_id: uuid::Uuid::new_v4(),
            },
            checkout_mode: CheckoutMode::CurrentDirectory,
            baseline: None,
            system_prompt: None,
            rules_hash: None,
        };
        let _ = store.create_pending(&trash).unwrap();
        std::fs::write(store.task_path("corrupt-task").unwrap(), b"{not json").unwrap();
        assert!(
            store.unique_tip_check(&record).is_err(),
            "corruption propagates as an error, never a silent false"
        );
    }

    /// D6 regression: one `create_pending` of a Resume reads the source
    /// record EXACTLY ONCE — the checkout validation and the six
    /// backend/rules-hash derivations share that single read. The read
    /// hook counts every real disk read of the store directory.
    #[test]
    fn create_pending_resume_reads_source_once() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let fx = Fx::new();
        let store = fx.store("55555555-0000-0000-0000-000000000000");
        let native = uuid::Uuid::new_v4();
        fx.resumable_pi_record(&store, "source-task", native);
        let reads = std::sync::Arc::new(AtomicU64::new(0));
        let counter = std::sync::Arc::clone(&reads);
        let _hook = crate::testing::read_hook::install(&store.directory, move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let resume = crate::worker::WorkRequest {
            worker_profile: Some("pi-main".into()),
            pi_operation: Default::default(),
            task_id: "continuation-task".into(),
            prompt: "p".into(),
            cwd: fx.project_root.clone(),
            session_cwd: Some(fx.project_root.clone()),
            session: WorkerSession::Resume {
                source_task_id: "source-task".into(),
                session_id: native,
            },
            checkout_mode: CheckoutMode::CurrentDirectory,
            baseline: None,
            system_prompt: None,
            rules_hash: None,
        };
        store.create_pending(&resume).unwrap();
        assert_eq!(
            reads.load(Ordering::SeqCst),
            1,
            "the source record is read exactly once per create_pending"
        );
    }

    #[test]
    fn stop_request_first_cause_wins_and_never_overwrites() {
        use crate::stop_gate::StopCause;
        let fx = Fx::new();
        let store = fx.store("aaaaaaaa-0000-0000-0000-000000000000");
        let session = uuid::Uuid::new_v4();
        let request = crate::worker::WorkRequest {
            task_id: "stop-cause".into(),
            worker_profile: Some("pi".into()),
            prompt: "x".into(),
            cwd: fx.project_root.clone(),
            session_cwd: None,
            session: crate::worker::WorkerSession::New {
                session_id: session,
            },
            checkout_mode: crate::worker::CheckoutMode::CurrentDirectory,
            baseline: None,
            system_prompt: None,
            rules_hash: None,
            pi_operation: crate::worker::backend::pi::PiOperation::Prompt,
        };
        let pending = store.create_pending(&request).unwrap();
        let mut guard = store
            .claim(
                &pending.task_id,
                "run-test",
                store.try_lock_session(session).unwrap(),
            )
            .unwrap();
        // The FIRST cancel is the fact: manual first stays manual even
        // when a drain lands behind it...
        guard
            .save_stop_request(Some(StopCause::ManualStop))
            .unwrap();
        guard
            .save_stop_request(Some(StopCause::GracefulExit))
            .unwrap();
        let record = store.load("stop-cause").unwrap().unwrap();
        assert_eq!(
            record.stop_request.as_ref().unwrap().cause,
            "manual_stop",
            "a later graceful cancel must never overwrite the manual cause"
        );
        // ...and graceful first stays graceful — the reverse order must
        // keep its notification equally.
        let session2 = uuid::Uuid::new_v4();
        let request2 = crate::worker::WorkRequest {
            session: crate::worker::WorkerSession::New {
                session_id: session2,
            },
            task_id: "stop-cause-2".into(),
            pi_operation: crate::worker::backend::pi::PiOperation::Prompt,
            ..request
        };
        let pending2 = store.create_pending(&request2).unwrap();
        let mut guard2 = store
            .claim(
                &pending2.task_id,
                "run-test",
                store.try_lock_session(session2).unwrap(),
            )
            .unwrap();
        guard2
            .save_stop_request(Some(StopCause::GracefulExit))
            .unwrap();
        guard2
            .save_stop_request(Some(StopCause::ManualStop))
            .unwrap();
        let record = store.load("stop-cause-2").unwrap().unwrap();
        assert_eq!(
            record.stop_request.as_ref().unwrap().cause,
            "graceful_exit",
            "the first cause is the fact, in either order"
        );
    }

    /// A pre-planted staging symlink must NEVER be followed: the
    /// exclusive create_new write path fails instead of truncating
    /// whatever file the link points at. The predicted staging name
    /// embeds the shared sequence counter, which a parallel test can
    /// advance between prediction and creation — every iteration with
    /// the collision in place is a genuine proof, and at least one
    /// collision is required within the bounded attempts (each one
    /// provably planted before its creation because a consumed
    /// counter never repeats within this process).
    #[test]
    fn staging_symlink_never_overwrites_and_created_task_is_a_real_file() {
        use std::os::unix::fs::symlink;
        let fx = Fx::new();
        let store = fx.store("aaaaaaaa-0000-0000-0000-000000000000");
        let victim = fx.root.join("unrelated.txt");
        fs::write(&victim, "original user bytes").unwrap();
        let mut collisions = 0;
        for attempt in 0..16u32 {
            let task_id = format!("audit-link-{attempt}");
            let session = uuid::Uuid::new_v4();
            let request = crate::worker::WorkRequest {
                task_id: task_id.clone(),
                worker_profile: Some("pi".into()),
                prompt: "x".into(),
                cwd: fx.project_root.clone(),
                session_cwd: None,
                session: crate::worker::WorkerSession::New {
                    session_id: session,
                },
                checkout_mode: crate::worker::CheckoutMode::CurrentDirectory,
                baseline: None,
                system_prompt: None,
                rules_hash: None,
                pi_operation: crate::worker::backend::pi::PiOperation::Prompt,
            };
            let final_path = store.task_path(&task_id).unwrap();
            let sequence = CREATE_STAGING_SEQ.load(std::sync::atomic::Ordering::Relaxed);
            let staging =
                final_path.with_extension(format!("{}-{sequence}.create", std::process::id()));
            symlink(&victim, &staging).unwrap();
            let result = store.create_pending(&request);
            let victim_text = fs::read_to_string(&victim).unwrap();
            assert_eq!(
                victim_text, "original user bytes",
                "create_pending followed its staging symlink and truncated another file"
            );
            if result.is_err() {
                // The collision was hit: creation refused the planted
                // symlink, and no final file was published through it.
                collisions += 1;
                assert!(
                    fs::symlink_metadata(&final_path).is_err(),
                    "a refused creation never publishes the final path"
                );
            } else {
                // A parallel test consumed the predicted sequence — the
                // symlink went unused and this creation was honest. It
                // still proves the second half of the contract.
                let meta = fs::symlink_metadata(&final_path).unwrap();
                assert!(
                    !meta.file_type().is_symlink(),
                    "the published task file is a real file, never a symlink"
                );
                assert!(store.load(&task_id).unwrap().is_some());
            }
            let _ = fs::remove_file(&staging);
        }
        assert!(
            collisions > 0,
            "at least one planted collision must have been exercised"
        );
    }
}

/// Task-directory task behavior: the capture, recovery-routing and
/// artifact-directory rules of the GenericAgent checkout decoupling
/// (plan §7.1 U4-U6, §7.2 L2), each driven through the store's real
/// mutation and validation paths.
#[cfg(test)]
mod task_directory_tests {
    use super::*;
    use crate::worker::WorkerSession;

    struct Fx {
        root: PathBuf,
        project_root: PathBuf,
        paths: RuagentPaths,
        project: ProjectIdentity,
    }

    impl Fx {
        fn new() -> Self {
            let base = std::env::temp_dir().join(format!("ruagent-td-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&base).unwrap();
            let base = fs::canonicalize(&base).unwrap();
            let home = base.join("home");
            let project_root = base.join("project");
            std::fs::create_dir_all(&home).unwrap();
            std::fs::create_dir_all(&project_root).unwrap();
            let paths = RuagentPaths::from_root_for_test(home);
            let project = ProjectIdentity::from_recorded_root(&project_root, true).unwrap();
            Self {
                root: base,
                project_root,
                paths,
                project,
            }
        }

        fn store(&self) -> WorkTaskStore {
            WorkTaskStore::open(
                &self.paths,
                self.project.clone(),
                Some(uuid::Uuid::new_v4().to_string()),
            )
            .unwrap()
        }

        fn task_dir(&self) -> PathBuf {
            self.paths.task_dir(&self.project)
        }

        fn request(&self, task_id: &str, mode: CheckoutMode, session: Uuid) -> WorkRequest {
            WorkRequest {
                worker_profile: Some("ga-main".into()),
                pi_operation: Default::default(),
                task_id: task_id.into(),
                prompt: "p".into(),
                cwd: self.project_root.clone(),
                session_cwd: None,
                session: WorkerSession::New {
                    session_id: session,
                },
                checkout_mode: mode,
                baseline: None,
                system_prompt: None,
                rules_hash: None,
            }
        }

        /// Writes a Running GenericAgent record directly — the shape
        /// `/worker recover` meets after a crash — through the record's
        /// own serialization, never a constructor fake.
        fn write_running_generic(&self, store: &WorkTaskStore, task_id: &str) {
            let mut record = store.load(task_id).unwrap().unwrap();
            record.status = WorkTaskStatus::Running;
            record.backend = BackendField(Some(BackendState::Generic(Box::new(
                crate::worker::backend::generic::GenericTaskRecord {
                    idle_confirmed: true,
                    ..Default::default()
                },
            ))));
            let path = store.task_path(task_id).unwrap();
            crate::persist::atomic_write(&path, &serde_json::to_string_pretty(&record).unwrap())
                .unwrap();
        }
    }

    impl Drop for Fx {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    /// U4: a finished task-directory task never enters candidate
    /// capture at all — its candidate is NotApplicable, not the
    /// Failed("candidate not captured: Grok process exit …") the old
    /// two-way split would produce.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn task_directory_candidate_is_not_applicable() {
        let fx = Fx::new();
        let store = fx.store();
        let session = uuid::Uuid::new_v4();
        let request = fx.request("ga-outcome", CheckoutMode::TaskDirectory, session);
        store.create_pending(&request).unwrap();
        let guard = store
            .claim(
                "ga-outcome",
                "td-run",
                store.try_lock_session(session).unwrap(),
            )
            .unwrap();
        let result = crate::worker::WorkResult {
            task_id: "ga-outcome".into(),
            status: crate::worker::WorkStatus::Completed,
            summary: "done".into(),
            session_id: session,
            usage: None,
            changed_files: None,
            tests: None,
            remaining_issues: Vec::new(),
            worktree_path: None,
        };
        let finished = guard.finish(&Ok(result)).await.expect("the finish lands");
        assert!(
            matches!(finished.candidate, CandidateState::NotApplicable),
            "a task-directory task never captures a candidate: {:?}",
            finished.candidate
        );
    }

    /// U5: recovery of a task-directory record touches no checkout —
    /// the project never had a `direct-worker.json` marker and still
    /// has none afterwards, because the recovery route is the pure
    /// stop-evidence write.
    #[test]
    fn task_directory_recovery_never_touches_a_checkout_marker() {
        let fx = Fx::new();
        let store = fx.store();
        let session = uuid::Uuid::new_v4();
        let request = fx.request("ga-running", CheckoutMode::TaskDirectory, session);
        store.create_pending(&request).unwrap();
        fx.write_running_generic(&store, "ga-running");
        let marker = fx.paths.project_dir(&fx.project).join("direct-worker.json");
        assert!(!marker.exists(), "this project never had a checkout marker");
        let recovered = store
            .recover("ga-running")
            .expect("recovery of a task-directory task does not need any marker");
        assert!(
            matches!(recovered.status, WorkTaskStatus::Interrupted),
            "the running task is interrupted: {:?}",
            recovered.status
        );
        assert!(
            matches!(recovered.backend(), Some(BackendState::Generic(generic)) if generic.stop_confirmed),
            "the stop is confirmed in the record"
        );
        assert!(
            !marker.exists(),
            "recovery created no checkout marker either"
        );
    }

    /// U6: `artifact_directory` refuses a home inside the project,
    /// never creating anything; a sibling home yields the canonical
    /// tasks path without creating it either; an isolated slot rooted
    /// outside the home passes the same check.
    #[test]
    fn artifact_directory_overlap_matrix() {
        let fx = Fx::new();
        // Refusal: the home lives inside the project, so every task
        // directory would land inside the checkout.
        let inner_home = fx.project_root.join(".ruagent");
        std::fs::create_dir_all(&inner_home).unwrap();
        let inner_paths = RuagentPaths::from_root_for_test(inner_home.clone());
        let inner_store = WorkTaskStore::open(
            &inner_paths,
            fx.project.clone(),
            Some(uuid::Uuid::new_v4().to_string()),
        )
        .unwrap();
        let error = inner_store
            .artifact_directory("ga-x")
            .expect_err("a home inside the project must be refused");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(
            error.to_string().contains("RUAGENT_HOME"),
            "the refusal names the misplacement: {error}"
        );
        let would_be = inner_paths.task_dir(&fx.project).join("ga-x.artifacts");
        assert!(!would_be.exists(), "nothing is created for a refusal");

        // Control: the home is the project's sibling, so the answer is
        // the canonical `<tasks>/ga-x.artifacts` — computed, not created.
        let store = fx.store();
        let dir = store
            .artifact_directory("ga-x")
            .expect("a disjoint home passes");
        assert_eq!(
            dir,
            fs::canonicalize(fx.task_dir())
                .unwrap()
                .join("ga-x.artifacts"),
            "the canonical artifact path: {}",
            dir.display()
        );
        assert!(!dir.exists(), "the function only computes the path");

        // Control: an isolated slot rooted outside the home passes, and
        // its root joins the overlap comparison without failing it.
        let iso_root = fx.root.join("isolated");
        std::fs::create_dir_all(&iso_root).unwrap();
        let sid = uuid::Uuid::new_v4().to_string();
        let isolated = WorkTaskStore::open_with(
            &fx.paths,
            fx.project.clone(),
            Some(uuid::Uuid::new_v4().to_string()),
            Some(crate::worker::checkout::CheckoutSlot::Isolated {
                session_id: sid,
                root: iso_root,
            }),
            None,
        )
        .unwrap();
        assert!(
            isolated.artifact_directory("ga-x").is_ok(),
            "an isolated slot outside the home passes"
        );
    }

    /// L2: the legacy current-directory GenericAgent record — written
    /// before the decoupling, its checkout marker still active — keeps
    /// recovering through the checkout path exactly as before: the
    /// recovery retires its marker occupancy and writes the stop
    /// confirmation.
    #[test]
    fn legacy_current_directory_generic_recovers_through_checkout() {
        let fx = Fx::new();
        let store = fx.store();
        let session = uuid::Uuid::new_v4();
        // `create_pending` never validated the profile/mode pairing, so
        // the historical shape is constructible through the store's own
        // create path with a generic profile name.
        let request = fx.request("ga-legacy", CheckoutMode::CurrentDirectory, session);
        store.create_pending(&request).unwrap();
        // The task claimed the checkout and its host died: the lease
        // drops without finishing, the marker stays active.
        let lease = store.claim_checkout("ga-legacy").unwrap();
        drop(lease);
        fx.write_running_generic(&store, "ga-legacy");
        let recovered = store
            .recover("ga-legacy")
            .expect("the legacy shape recovers through the checkout lease");
        assert!(
            matches!(recovered.backend(), Some(BackendState::Generic(generic)) if generic.stop_confirmed),
            "the stop is confirmed in the record"
        );
        let marker_path = fx.paths.project_dir(&fx.project).join("direct-worker.json");
        let marker: serde_json::Value =
            serde_json::from_slice(&fs::read(&marker_path).unwrap()).expect("the marker parses");
        assert_eq!(
            marker["active"],
            serde_json::json!(false),
            "the recovery retired the legacy occupancy: {marker}"
        );
        assert_eq!(
            marker["task_id"],
            serde_json::json!("ga-legacy"),
            "the retired owner is the recovered task: {marker}"
        );
    }
}
