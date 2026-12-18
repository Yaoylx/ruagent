//! Dreaming (plan §3): the wiki-consolidating background agent of one
//! source project. This module holds everything project- and
//! daemon-independent: the on-disk state shapes, the dreaming workspace,
//! the trigger policy's pure `decide`, branch candidates and OID reads,
//! and the run material preparation. The runner itself lives in
//! `app_server::dream_runner`; the publish tool in `tool::publish_wiki`.

use crate::memory::ReviewedHead;
use crate::project::ProjectIdentity;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

/// `projects/<source key>/dream/` — the daemon state of one source
/// project's dreaming, deliberately NOT in project.json (§3.1).
pub(crate) fn dream_dir(root: &Path, project: &ProjectIdentity) -> PathBuf {
    root.join("projects").join(&project.key).join("dream")
}

/// `~/.ruagent/dreaming` — the independent Git project the dream works
/// in. It must not exist yet or carry the `.ruagent-dreaming` marker.
pub(crate) fn dreaming_root(root: &Path) -> PathBuf {
    root.join("dreaming")
}

/// A branch binding is legitimate only when it names a LOCAL branch
/// ref and never a ruagent-internal session branch (§3.4): `HEAD`,
/// remote refs and symbolic names cannot be frozen as an integration
/// head, and `ruagent/<session>` branches are internal infrastructure
/// the candidate picker already excludes — the write path and the
/// scan of a persisted configuration share this one rule.
pub(crate) fn valid_branch_binding(reference: &str) -> bool {
    reference.starts_with("refs/heads/")
        && !reference["refs/heads/".len()..].starts_with("ruagent/")
        && reference != "refs/heads/ruagent"
        && reference.len() > "refs/heads/".len()
}

pub(crate) const DREAMING_MARKER: &str = ".ruagent-dreaming";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DreamStrategy {
    Off,
    Notes,
    NotesAndBranch,
}

/// `projects/<key>/dream/config.toml`; absent means `off` (§3.4).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DreamConfig {
    #[serde(default = "default_strategy")]
    pub(crate) strategy: DreamStrategy,
    /// `refs/heads/<name>`; meaningful for `notes_and_branch` only.
    #[serde(default)]
    pub(crate) branch: Option<String>,
}

fn default_strategy() -> DreamStrategy {
    DreamStrategy::Off
}

impl Default for DreamConfig {
    fn default() -> Self {
        Self {
            strategy: DreamStrategy::Off,
            branch: None,
        }
    }
}

impl DreamConfig {
    pub(crate) fn load(dir: &Path) -> ioResult<Self> {
        let path = dir.join("config.toml");
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(error),
        };
        toml::from_str(&text).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid {}: {error}", path.display()),
            )
        })
    }

    pub(crate) fn save(&self, dir: &Path) -> io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let text = toml::to_string_pretty(self).map_err(io::Error::other)?;
        crate::persist::atomic_write(&dir.join("config.toml"), &text)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct DreamPending {
    pub(crate) manual: bool,
    pub(crate) auto: bool,
}

/// The run currently in flight, as the state file remembers it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct RunInFlight {
    pub(crate) run_id: String,
    #[serde(default)]
    pub(crate) manual: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RunOutcome {
    Published {
        version: u32,
    },
    /// The turn finished without a publish — including a stopped or
    /// failed turn. `detail` is the turn end or the runner's own error.
    NoPublish {
        detail: String,
    },
}

/// `projects/<key>/dream/state.json` — everything the next daemon start
/// needs to reconcile and resume (§3.1).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct DreamState {
    pub(crate) session_id: Option<String>,
    /// The most recent run's id — the binding a cold-opened session
    /// rebuilds its publish target from (§3.2).
    #[serde(default)]
    pub(crate) last_run_id: Option<String>,
    /// The run in flight when the daemon stopped; reconciled against
    /// the wiki chain at startup, never trusted as-is. The channel is
    /// remembered so an interrupted run re-arms exactly the bit it
    /// consumed (§3.2).
    pub(crate) running: Option<RunInFlight>,
    pub(crate) pending: DreamPending,
    /// Fingerprint of the materials the last AUTO attempt saw; a repeat
    /// of the same fingerprint after a failed or unpublished run does
    /// not trigger again (§3.4).
    pub(crate) last_fingerprint: Option<String>,
    /// The last auto attempt failed or ended unpublished with this
    /// fingerprint; automatic checks do not re-trigger on it.
    pub(crate) failed_fingerprint: Option<String>,
    pub(crate) last_result: Option<RunOutcome>,
    /// Wall clock of the last finished AUTO run (RFC3339) — the
    /// four-hour minimum interval counts from it.
    pub(crate) last_auto_finished: Option<String>,
}

impl Default for DreamState {
    fn default() -> Self {
        Self {
            session_id: None,
            last_run_id: None,
            running: None,
            pending: DreamPending::default(),
            last_fingerprint: None,
            failed_fingerprint: None,
            last_result: None,
            last_auto_finished: None,
        }
    }
}

use std::io::Result as ioResult;

/// The one write lock every read-modify-write of any project's dream
/// state file goes through. The files are small and the writes rare,
/// but the writers are concurrent — the dispatcher, run finalization,
/// `dream/run` requests, publish completions and session creation all
/// mutate the same state.json, and an unserialized load-modify-save
/// loses whichever write landed in between.
fn state_write_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

/// Load → mutate → save of one project's state.json under the write
/// lock: the ONLY way the daemon writes the file. Returns the persisted
/// state.
pub(crate) fn update_state(
    dir: &Path,
    apply: impl FnOnce(&mut DreamState),
) -> Result<DreamState, String> {
    let _write = state_write_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut state = DreamState::load(dir).map_err(|error| error.to_string())?;
    apply(&mut state);
    state.save(dir).map_err(|error| error.to_string())?;
    Ok(state)
}

impl DreamState {
    pub(crate) fn load(dir: &Path) -> ioResult<Self> {
        let path = dir.join("state.json");
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid {}: {error}", path.display()),
                )
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn save(&self, dir: &Path) -> io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let json = serde_json::to_string_pretty(self).map_err(io::Error::other)?;
        crate::persist::atomic_write(&dir.join("state.json"), &json)
    }
}

/// `dreaming/runs/<key prefix>/<run_id>/manifest.toml` (§3.1): what this
/// run opened with — fixed for the run's whole life except the note hash
/// refreshes a conflict forces (which bump `revision`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RunManifest {
    /// This run's id — persisted so a cold-opened dream session can
    /// rebind its publish tool to the most recent run (§3.2).
    pub(crate) run_id: String,
    /// CURRENT version number the run opened with; `None` = no wiki yet.
    pub(crate) base: Option<u32>,
    pub(crate) revision: u64,
    /// The branch check frozen at open: ref + OID. `None` in A mode.
    pub(crate) head: Option<ReviewedHead>,
    /// Notes this run must digest: id → hash at open.
    pub(crate) consume: BTreeMap<String, String>,
    /// Already-digested notes the base pages reference: id → hash.
    pub(crate) deps: BTreeMap<String, String>,
}

impl RunManifest {
    /// Step 4 surface (conflict refresh reads) and tests.
    #[allow(dead_code)]
    pub(crate) fn load(dir: &Path) -> ioResult<Self> {
        let text = std::fs::read_to_string(dir.join("manifest.toml"))?;
        toml::from_str(&text).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid manifest.toml: {error}"),
            )
        })
    }

    pub(crate) fn save(&self, dir: &Path) -> io::Result<()> {
        let text = toml::to_string_pretty(self).map_err(io::Error::other)?;
        crate::persist::atomic_write(&dir.join("manifest.toml"), &text)
    }
}

// ---------- git helpers (blocking; the runner puts them on the blocking pool) ----------

fn git(root: &Path, args: &[&str]) -> ioResult<std::process::Output> {
    std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .output()
}

fn git_stdout(root: &Path, args: &[&str]) -> ioResult<Option<String>> {
    let output = git(root, args)?;
    if output.status.success() {
        let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        return Ok(Some(text).filter(|text| !text.is_empty()));
    }
    match output.status.code() {
        Some(1) => Ok(None),
        _ => Err(io::Error::other(format!(
            "git -C {} {} failed ({}): {}",
            root.display(),
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))),
    }
}

/// The commit a full refname points at; `None` when it does not resolve.
pub(crate) fn ref_tip(root: &Path, reference: &str) -> ioResult<Option<String>> {
    git_stdout(root, &["rev-parse", "--verify", "-q", reference])
}

/// Whether the object exists AND is a commit (B fallback check, §3.4):
/// the reviewed head is a commit position, so a tree or blob object
/// that happens to share the OID never counts as a live review base.
pub(crate) fn object_exists(root: &Path, oid: &str) -> ioResult<bool> {
    let output = git(root, &["cat-file", "-t", oid])?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).trim() == "commit");
    }
    match output.status.code() {
        Some(1) | Some(128) => Ok(false),
        _ => Err(io::Error::other(format!(
            "git -C {} cat-file -t {oid} failed ({}): {}",
            root.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))),
    }
}

/// `git diff <base> <head>` bytes of the B-mode source diff input.
pub(crate) fn diff_bytes(root: &Path, base: &str, head: &str) -> ioResult<Vec<u8>> {
    let output = git(root, &["diff", base, head])?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git -C {} diff {base} {head} failed ({}): {}",
            root.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output.stdout)
}

/// `git ls-tree -r <oid>` — the fallback material when the old reviewed
/// OID is no longer a valid commit (§3.4).
pub(crate) fn ls_tree_bytes(root: &Path, oid: &str) -> ioResult<Vec<u8>> {
    let output = git(root, &["ls-tree", "-r", oid])?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git -C {} ls-tree -r {oid} failed ({}): {}",
            root.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output.stdout)
}

// ---------- branch candidates (§3.4) ----------

/// Step 4 surface (dream/configure + dream/status) and tests.
#[allow(dead_code)]
pub(crate) struct BranchCandidates {
    /// Ordered candidates: the remote HEAD hit first, then the rest.
    pub(crate) candidates: Vec<String>,
    /// Exactly one remote HEAD or exactly one candidate overall — B may
    /// preselect; anything else is unreliable and must be chosen.
    pub(crate) reliable: bool,
}

#[allow(dead_code)]
fn branch_listing(root: &Path, pattern: &str) -> ioResult<Vec<String>> {
    let output = git(root, &["for-each-ref", "--format=%(refname)", pattern])?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git -C {} for-each-ref {pattern} failed ({}): {}",
            root.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Candidate integration branches of a non-Git-aware caller (§3.4):
/// local non-`ruagent/` branches only. A remote HEAD that has a local
/// same-name branch leads and marks the selection reliable; a single
/// candidate is reliable by itself. Everything else is unreliable.
#[allow(dead_code)]
pub(crate) fn branch_candidates(root: &Path) -> ioResult<Option<BranchCandidates>> {
    // Not a git project: no candidates at all. `rev-parse` exits 128
    // outside a work tree, so probe directly instead of treating the
    // failure as corruption.
    {
        let probe = git(root, &["rev-parse", "--is-inside-work-tree"])?;
        if !probe.status.success() || String::from_utf8_lossy(&probe.stdout).trim() != "true" {
            if probe.status.success() || probe.status.code() == Some(128) {
                return Ok(None);
            }
        }
    }
    let mut branches: Vec<String> = branch_listing(root, "refs/heads/")?
        .into_iter()
        .filter(|reference| !reference.starts_with("refs/heads/ruagent/"))
        .collect();
    branches.sort();
    // Remote HEADs: `refs/remotes/<remote>/HEAD` symrefs whose target
    // branch exists locally under the same name.
    let mut hits: Vec<String> = Vec::new();
    for remote_head in branch_listing(root, "refs/remotes/")?
        .into_iter()
        .filter(|reference| reference.ends_with("/HEAD"))
    {
        if let Some(target) = git_stdout(root, &["symbolic-ref", "-q", &remote_head])?
            && let Some(name) = target.strip_prefix("refs/remotes/").and_then(|rest| {
                // refs/remotes/<remote>/<branch> → refs/heads/<branch>
                rest.split_once('/')
                    .map(|(_, branch)| format!("refs/heads/{branch}"))
            })
            && branches.contains(&name)
            && !hits.contains(&name)
        {
            hits.push(name);
        }
    }
    // Fallback ORDERING hint (§3.4): init.defaultBranch, then
    // main/master lead the list when they exist locally — they never
    // decide reliability, only which unreliable candidate shows first.
    if hits.is_empty()
        && let Ok(Some(configured)) = git_stdout(root, &["config", "--get", "init.defaultBranch"])
    {
        let candidate = format!("refs/heads/{configured}");
        if branches.contains(&candidate) {
            hits.push(candidate);
        }
    }
    if hits.is_empty() {
        for name in ["refs/heads/main", "refs/heads/master"] {
            if branches.contains(&name.to_owned()) {
                hits.push(name.to_owned());
                break;
            }
        }
    }
    // A fallback hint alone is not a reliable remote-HEAD hit.
    let mut ordered = hits.clone();
    for branch in &branches {
        if !ordered.contains(branch) {
            ordered.push(branch.clone());
        }
    }
    // Reliable exactly when ONE remote HEAD hit exists, or the project
    // has only one candidate branch at all. The init.defaultBranch and
    // main/master hints order the unreliable list; they never make it
    // reliable on their own.
    let remote_hits = branch_listing(root, "refs/remotes/")?
        .into_iter()
        .filter(|reference| reference.ends_with("/HEAD"))
        .filter_map(|remote_head| {
            git_stdout(root, &["symbolic-ref", "-q", &remote_head])
                .ok()
                .flatten()
                .and_then(|target| {
                    target.strip_prefix("refs/remotes/").and_then(|rest| {
                        rest.split_once('/')
                            .map(|(_, branch)| format!("refs/heads/{branch}"))
                    })
                })
                .filter(|name| branches.contains(name))
                .map(|name| (remote_head, name))
        })
        .count();
    let reliable = remote_hits == 1 || branches.len() == 1;
    Ok(Some(BranchCandidates {
        candidates: ordered,
        reliable,
    }))
}

// ---------- trigger decision (§3.4) ----------

/// What one automatic check knows about a project. All fields are facts
/// the caller already gathered; `decide` itself is pure and table-driven.
pub(crate) struct DecideFacts {
    pub(crate) strategy: DreamStrategy,
    /// Undigested notes exist, or the project has no CURRENT yet and
    /// never had a first publication (§3.4 A-material).
    pub(crate) notes_material: bool,
    /// The bound branch currently resolves (missing = warn and fall
    /// back to A-material).
    pub(crate) branch_present: bool,
    /// `(ref, oid)` now differs from the wiki's reviewed head.
    pub(crate) branch_changed: bool,
    /// Fewer than four hours since the last finished auto run.
    pub(crate) in_cooldown: bool,
    /// Fingerprint of the current materials.
    pub(crate) fingerprint: String,
    /// The fingerprint of a failed or unpublished last auto attempt.
    pub(crate) failed_fingerprint: Option<String>,
}

pub(crate) fn decide(facts: &DecideFacts) -> bool {
    if facts.strategy == DreamStrategy::Off {
        return false;
    }
    if facts.in_cooldown {
        return false;
    }
    if facts.failed_fingerprint.as_deref() == Some(facts.fingerprint.as_str()) {
        return false;
    }
    let mut material = facts.notes_material;
    if facts.strategy == DreamStrategy::NotesAndBranch && facts.branch_present {
        material = material || facts.branch_changed;
    }
    material
}

/// The fingerprint of one run's materials: everything that decides
/// whether another automatic run would see anything new.
pub(crate) fn fingerprint(
    notes: &BTreeMap<String, String>,
    first_build: bool,
    head: Option<&ReviewedHead>,
) -> String {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(if first_build { b"first" } else { b"built" });
    for (id, hash) in notes {
        bytes.extend_from_slice(id.as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(hash.as_bytes());
        bytes.push(0);
    }
    if let Some(head) = head {
        bytes.extend_from_slice(head.reference.as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(head.oid.as_bytes());
    }
    crate::persist::sha256_hex(&bytes)
}

// ---------- the dreaming workspace (§3.1) ----------

pub(crate) fn dreaming_project(root: &Path) -> ioResult<ProjectIdentity> {
    // The identity key derives from the root TEXT: aliased spellings
    // of the same directory (macOS /tmp → /private/tmp) must not fork
    // the project, and the resume-time checkout metadata compares
    // canonical paths. Canonicalize once, here, so identity creation,
    // metadata and every reopen compare the same bytes.
    let root = dreaming_root(root);
    let canonical = root.canonicalize().unwrap_or(root);
    ProjectIdentity::from_historical_root(&canonical)
}

pub(crate) const SOP_MD: &str = include_str!("../prompt/dream-sop.md");

/// The sha256 of the unmodified v1 SOP bytes the daemon shipped first
/// (f0de1a8, `src/memory/testdata/dream-sop-v1.md`). A workspace
/// `sop.md` whose bytes hash to this value is provably an unmodified
/// shipped copy — never a user edit.
pub(crate) const SHIPPED_SOP_V1_SHA256: &str =
    "5dcef7ca4a24bb97380d56b002e50183425c79e44546615d42339fbc0048928c";

/// The sha256 of the unmodified Chinese v2 SOP bytes the daemon shipped
/// next (ac2e44a, `src/memory/testdata/dream-sop-v2.md`). Together with
/// v1 these are every byte shape `git log -- src/prompt/dream-sop.md`
/// records before the English SOP, and the ONLY contents
/// `ensure_dreaming_workspace` upgrades in place.
pub(crate) const SHIPPED_SOP_V2_SHA256: &str =
    "042cf2726f3ed94a56548e31cc69cf421821f318579f99e6e1f092c7ca683230";

/// Decides what `ensure_dreaming_workspace` does with an existing
/// `sop.md` — the upgrade is deliberately conservative because the
/// dreaming workspace is shared across daemon generations:
///
/// - a SYMLINK is user-managed layout, never read and never written;
/// - a regular file whose bytes hash to `SHIPPED_SOP_V1_SHA256` or
///   `SHIPPED_SOP_V2_SHA256` is an unmodified shipped copy and upgrades
///   atomically to `SOP_MD`;
/// - any other content — including a file that already IS the current
///   `SOP_MD` — is left alone: bytes that differ from every shipped
///   shape are either already current or a user edit.
///
/// Anything not a regular file (a directory, a device) is an honest
/// error — the workspace is broken in a way initialization must not
/// silently walk past. Read failures likewise propagate: never silent
/// retention.
fn refresh_sop(root: &Path) -> ioResult<()> {
    let path = root.join("sop.md");
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            crate::persist::atomic_write(&path, SOP_MD)?;
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_symlink() {
        // A symlinked sop.md is user-managed — never followed, never
        // replaced: touching either end could clobber user content.
        return Ok(());
    }
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not a regular file", path.display()),
        ));
    }
    let bytes = std::fs::read(&path)?;
    let digest = crate::persist::sha256_hex(&bytes);
    if digest == SHIPPED_SOP_V1_SHA256 || digest == SHIPPED_SOP_V2_SHA256 {
        // The replacement is atomic (temp + rename). The workspace's
        // git will show sop.md modified until its next run — expected
        // and deliberately NOT committed here: dreaming's git only
        // carries the project identity and the initial commit.
        crate::persist::atomic_write(&path, SOP_MD)?;
    }
    Ok(())
}

/// Initializes `~/.ruagent/dreaming` as ruagent's own Git project and
/// registers it (§3.1). Refuses a directory that exists without the
/// marker. Idempotent: an already-initialized workspace returns as-is.
pub(crate) fn ensure_dreaming_workspace(
    paths: &crate::project::RuagentPaths,
) -> ioResult<ProjectIdentity> {
    let root = dreaming_root(paths.root());
    let marker = root.join(DREAMING_MARKER);
    if root.exists() && !marker.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "{} exists without the {} marker; refusing to adopt it as the dreaming workspace",
                root.display(),
                DREAMING_MARKER
            ),
        ));
    }
    let run = |args: &[&str]| -> ioResult<()> {
        let output = git(&root, args)?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "git -C {} {} failed ({}): {}",
                root.display(),
                args.join(" "),
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(())
    };
    if !marker.exists() {
        std::fs::create_dir_all(&root)?;
        std::fs::write(&marker, b"ruagent dreaming workspace\n")?;
    }
    // Initialize-or-complete (§3.1): an interrupted first initialization
    // may have stopped after the marker write — every missing piece is
    // written now, and only a COMPLETE workspace (files, git repo,
    // initial commit) is ever registered. A piece that exists but
    // cannot be completed errors loudly instead of passing as done.
    if !root.join("scripts").is_dir() {
        std::fs::create_dir_all(root.join("scripts"))?;
    }
    refresh_sop(&root)?;
    if !root.join(".gitignore").is_file() {
        std::fs::write(root.join(".gitignore"), "runs/\n")?;
    }
    if !root.join(".git").is_dir() {
        run(&["init", "--initial-branch=main"])?;
    }
    // An unborn HEAD means the initial commit never landed.
    if ref_tip(&root, "HEAD")?.is_none() {
        run(&[
            "-c",
            "user.email=dreaming@ruagent",
            "-c",
            "user.name=ruagent dreaming",
            "add",
            "-A",
        ])?;
        run(&[
            "-c",
            "user.email=dreaming@ruagent",
            "-c",
            "user.name=ruagent dreaming",
            "commit",
            "-m",
            "dreaming workspace",
        ])?;
    }
    let project = dreaming_project(paths.root())?;
    paths.ensure_project(&project)?;
    Ok(project)
}

/// `dreaming/runs/<key prefix>/<run_id>/` — the per-run directory the
/// dream's inputs and candidate live in (§3.1).
pub(crate) fn run_dir(root: &Path, source_key: &str, run_id: &str) -> PathBuf {
    let prefix: String = source_key.chars().take(12).collect();
    dreaming_root(root).join("runs").join(prefix).join(run_id)
}

pub(crate) fn new_run_id() -> String {
    format!("run-{}", uuid::Uuid::new_v4().simple())
}

// ---------- dream session lookup ----------

/// The dream binding of one session of the dreaming project, if any:
/// which source project's dream it serves. Derived from the daemon
/// state files — the single place the session id is recorded (§3.2).
pub(crate) struct DreamBinding {
    /// The source project's registered identity, when its project.json
    /// still reads. `None` only when the registration vanished or is
    /// corrupt — a bound session must not bootstrap then.
    pub(crate) source: Option<ProjectIdentity>,
}

/// What the scan of the per-project dream states knows about one
/// session of the dreaming project.
pub(crate) enum DreamBindingScan {
    /// The session is not recorded as any source project's dream
    /// session.
    Unbound,
    /// A source project's dream state names this session.
    Bound(DreamBinding),
    /// A state file exists but cannot be decoded — the session MIGHT
    /// be a dream session and the truth is unreadable. Bootstrap must
    /// never fall back to the ordinary memory write in this case.
    Corrupt(String),
}

/// Scans `projects/*/dream/state.json` for the session id. Only the
/// dreaming project itself ever calls this, so the scan is bounded by
/// the number of registered projects.
pub(crate) fn binding_scan(
    paths: &crate::project::RuagentPaths,
    session_id: &str,
) -> DreamBindingScan {
    let projects = paths.root().join("projects");
    let mut corruption = None;
    let entries = match std::fs::read_dir(&projects) {
        Ok(entries) => entries,
        Err(error) => {
            return DreamBindingScan::Corrupt(format!(
                "cannot scan {}: {error}",
                projects.display()
            ));
        }
    };
    for entry in entries.flatten() {
        let dream = entry.path().join("dream");
        if !dream.join("state.json").exists() && !dream.join("config.toml").exists() {
            continue;
        }
        match DreamState::load(&dream) {
            Ok(state) => {
                if state.session_id.as_deref() != Some(session_id) {
                    continue;
                }
                // The source project root comes from its registered
                // identity; a state file that names a session of a
                // project whose registration is unreadable cannot bind.
                let project_json = entry.path().join("project.json");
                let identity = std::fs::read(&project_json)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<ProjectIdentity>(&bytes).ok());
                return DreamBindingScan::Bound(DreamBinding { source: identity });
            }
            Err(error) => {
                corruption = Some(format!("{}: {error}", dream.join("state.json").display()));
            }
        }
    }
    match corruption {
        Some(corruption) => DreamBindingScan::Corrupt(corruption),
        None => DreamBindingScan::Unbound,
    }
}
