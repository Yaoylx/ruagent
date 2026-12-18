//! The daemon's dreaming runner (§3.2/§3.4): one global dispatch loop,
//! the run slot, the continuous per-source-project dream sessions, the
//! pending bits, the restart reconciliation and the periodic automatic
//! checks. Everything user-facing (the RPC surface) is a later step;
//! this module is the daemon-internal machinery those methods will
//! drive.

use super::server::Server;
use crate::host::TurnOrigin;
use crate::memory::ReviewedHead;
use crate::memory::dream::{
    DecideFacts, DreamConfig, DreamState, RunManifest, RunOutcome, decide, dream_dir,
};
use crate::project::ProjectIdentity;
use std::sync::Arc;
use std::sync::Mutex;

use crate::memory::dream::update_state;

/// Shared mutable dispatch facts of the runner. The run slot is exactly
/// the dispatch loop itself (§3.4: globally one run at a time); this
/// state only carries what concurrent producers touch.
pub(crate) struct DreamRunner {
    /// Notified by manual/auto run requests and by the idle watchers of
    /// dream sessions — the dispatcher never polls for either.
    wake: tokio::sync::Notify,
    /// Notified once per run finalization — the fact a test (and step
    /// 4's status surface) waits on instead of polling the state file.
    pub(crate) finalized: tokio::sync::Notify,
    /// Session ids this runner currently watches for idle wake-ups.
    watchers: Mutex<std::collections::BTreeSet<String>>,
    /// The global run slot (§3.4: one run at a time). Held from a
    /// successful claim inside the admission section until the run's
    /// finalization writes its outcome; released by RAII on every
    /// path — error, cancellation, panic — that never starts a turn.
    slot: std::sync::atomic::AtomicBool,
    /// The single admission section (§3.4/§3.5): request re-reading,
    /// the foreign-running check, selection, the slot claim,
    /// preparation and the session claim are ONE serialized whole,
    /// shared by the `dream/run` RPC and the dispatcher alike. The
    /// pending bit is consumed exactly once — inside this section, in
    /// the same locked write that persists `state.running` — so no
    /// second party can observe a consumption it did not perform, and
    /// a `queued` receipt always corresponds to a bit still on disk.
    admission: tokio::sync::Mutex<()>,
    /// Run ids this process dispatched and still watches, keyed by
    /// project. A `state.running` record whose id is NOT here is a
    /// run this process never finished — restart reconciliation owns
    /// it; a scan must never reconcile a live one out from under its
    /// watcher.
    live: Mutex<std::collections::BTreeMap<String, String>>,
}

impl DreamRunner {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            wake: tokio::sync::Notify::new(),
            finalized: tokio::sync::Notify::new(),
            watchers: Mutex::new(std::collections::BTreeSet::new()),
            slot: std::sync::atomic::AtomicBool::new(false),
            admission: tokio::sync::Mutex::new(()),
            live: Mutex::new(std::collections::BTreeMap::new()),
        })
    }

    pub(crate) fn wake(&self) {
        self.wake.notify_one();
    }

    /// The global slot, atomically: `true` when it was free and is now
    /// held by the caller, `false` when some attempt already holds it.
    fn try_claim_slot(&self) -> bool {
        self.slot
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
    }

    fn release_slot(&self) {
        self.slot.store(false, std::sync::atomic::Ordering::Release);
    }

    /// Test-only observation: whether the slot is currently held —
    /// non-destructive, unlike `try_claim_slot`, so the cancellation
    /// regression test can await the first attempt's claim without any
    /// chance of stealing the slot itself.
    #[cfg(test)]
    pub(crate) fn slot_held(&self) -> bool {
        self.slot.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// `dream/changed` — local connections only, and only initialized ones
/// (§3.5). The payload is deliberately thin: the page pulls
/// `dream/status` itself.
pub(crate) async fn emit_dream_changed(server: &Arc<Server>, project_key: &str) {
    for connection in server.connections() {
        if connection.is_remote() || !connection.initialized_flag() {
            continue;
        }
        let key = project_key.to_owned();
        tokio::spawn(async move {
            connection
                .notify("dream/changed", serde_json::json!({"projectKey": key}))
                .await;
        });
    }
}

/// The registered projects that have any dream state at all (config or
/// state file). Never errors a project away: one corrupt project is
/// skipped with a log line, the rest still scan.
///
/// Two registration shapes exist and BOTH must scan: a project whose
/// own sessions wrote `projects/<slug>/project.json` (local use), and
/// a daemon-imported project that lives only in the daemon's registry
/// (`access.json`) until its first session (plan §6). Missing the
/// second shape means an imported project's manual runs never
/// dispatch — exactly the failure this enumeration exists to prevent.
fn dream_projects(server: &Server) -> Vec<ProjectIdentity> {
    let mut projects = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if let Ok(entries) = std::fs::read_dir(server.paths.root().join("projects")) {
        for entry in entries.flatten() {
            if !entry.path().join("dream/state.json").exists()
                && !entry.path().join("dream/config.toml").exists()
            {
                continue;
            }
            let Ok(bytes) = std::fs::read(entry.path().join("project.json")) else {
                continue;
            };
            match serde_json::from_slice::<ProjectIdentity>(&bytes) {
                Ok(identity) => {
                    seen.insert(identity.key.clone());
                    projects.push(identity);
                }
                Err(error) => eprintln!("[dream] skipping corrupt project.json: {error}"),
            }
        }
    }
    if let Some(daemon) = server.daemon() {
        let (imported, _) = daemon.access();
        for record in imported {
            let Some(identity) = ProjectIdentity::from_recorded_root(
                std::path::Path::new(&record.root),
                record.is_git,
            )
            .ok() else {
                continue;
            };
            if seen.contains(&identity.key) {
                continue;
            }
            let dir = server.paths.project_dir(&identity).join("dream");
            if !dir.join("state.json").exists() && !dir.join("config.toml").exists() {
                continue;
            }
            seen.insert(identity.key.clone());
            projects.push(identity);
        }
    }
    projects
}

/// Reconciles `state.running` of one project against the wiki chain
/// (§3.2 restart recovery): a run whose version committed is recorded
/// published; everything else is interrupted. Orphan version
/// directories — never pointed at by CURRENT — count as uncommitted.
/// Restart/runtime reconciliation of one in-flight record (§3.2).
/// Returns `true` when the state file actually changed — running,
/// pending and lastResult all move in that write, so observers need a
/// `dream/changed` (§3.5) — and `false` when the record was absent,
/// the chain still cannot answer, or the write itself failed.
pub(crate) fn reconcile_project(
    server: &Server,
    runner: &DreamRunner,
    project: &ProjectIdentity,
) -> bool {
    let dir = dream_dir(server.paths.root(), project);
    let in_flight = match DreamState::load(&dir) {
        Ok(state) => state.running.clone(),
        Err(error) => {
            eprintln!("[dream] cannot read {}: {error}", dir.display());
            return false;
        }
    };
    let Some(in_flight) = in_flight else {
        return false;
    };
    // Live ownership is decided BEFORE the chain is walked, at the one
    // place every reconciliation — startup AND scan-time — passes
    // through. A running record this process admitted is NEVER a
    // crashed run: the live entry is registered before the state write
    // that published this run id, so observing the id at read time
    // guarantees the registration is visible here. Without this check
    // a startup reconciliation still walking another project's long
    // chain would mistake a just-admitted run for an interrupted one —
    // clearing its record, re-arming the consumed bit and dispatching
    // a second run for the same request.
    if crate::locked(&runner.live)
        .get(&project.key)
        .cloned()
        .as_deref()
        == Some(in_flight.run_id.as_str())
    {
        return false;
    }
    let service = crate::memory::MemoryService::new(&server.paths, project);
    let committed = service.wiki_run_committed(
        crate::memory::Scope::Project,
        Some(&project.key),
        &in_flight.run_id,
    );
    match &committed {
        // A corrupt or unreadable chain proves NOTHING (§3.2): the
        // in-flight record and the diagnosis stay exactly where they
        // are, no bit is re-armed, no outcome is invented. The project
        // pauses — scans skip anything marked running — until the chain
        // is repaired and reconciliation can answer again.
        Err(error) => {
            eprintln!(
                "[dream] {}: wiki chain unreadable during reconciliation of {}: {error}; the run stays in flight until the chain is repaired",
                project.display_name, in_flight.run_id
            );
            return false;
        }
        Ok(committed) => {
            let outcome = match committed {
                Some(version) => RunOutcome::Published {
                    version: version.version,
                },
                None => RunOutcome::NoPublish {
                    detail: "interrupted before the wiki committed".to_owned(),
                },
            };
            // The interrupted run never answered its trigger: re-arm
            // exactly the bit it consumed so the next check retries the
            // work (§3.2). A committed run consumed its materials and
            // re-arms nothing; a committed AUTOMATIC run also restores
            // the cooldown clock — the version is fresh right now, so
            // an immediate re-check would re-review the same material.
            // The write is guarded against re-read drift: a run that
            // claimed the slot while this reconciliation was checking
            // the chain must survive — clearing ITS running record
            // would orphan a live run. The chain verdict applies only
            // to the exact run this reconciliation read.
            let expected = in_flight.run_id.clone();
            let mut applied = false;
            if let Err(error) = update_state(&dir, |state| {
                let ours = state
                    .running
                    .as_ref()
                    .is_some_and(|running| running.run_id == expected);
                if !ours {
                    return;
                }
                applied = true;
                state.running = None;
                if committed.is_some() {
                    state.failed_fingerprint = None;
                    if !in_flight.manual {
                        state.last_auto_finished = Some(chrono::Utc::now().to_rfc3339());
                    }
                } else if in_flight.manual {
                    state.pending.manual = true;
                } else {
                    state.pending.auto = true;
                }
                state.last_result = Some(outcome.clone());
            }) {
                eprintln!("[dream] cannot persist {}: {error}", dir.display());
                return false;
            }
            return applied;
        }
    }
    false
}

/// What one automatic check gathers for `decide` (§3.4). Pure disk and
/// git facts, computed on the blocking pool.
pub(crate) struct ProjectMaterials {
    state: DreamState,
    config: DreamConfig,
    /// note id → hash of the undigested notes.
    undigested: std::collections::BTreeMap<String, String>,
    /// The bytes those hashes were computed from: the manifest and the
    /// frozen inputs must agree, so both derive from THIS ONE read.
    note_bytes: std::collections::BTreeMap<String, Vec<u8>>,
    /// Inherited deps (digested notes the base wiki pages rely on):
    /// hash and bytes frozen together at gather time, exactly like the
    /// consumed notes — a dep that drifts between scan and copy is a
    /// conflict the publish catches, never a silent mismatch.
    deps: std::collections::BTreeMap<String, String>,
    dep_bytes: std::collections::BTreeMap<String, Vec<u8>>,
    has_current: bool,
    reviewed_head: Option<ReviewedHead>,
    /// `(ref, oid)` of the bound branch right now; `None` when the
    /// branch is missing or no branch is bound.
    current_head: Option<ReviewedHead>,
    /// Whether the previous reviewed OID is still a valid commit.
    reviewed_oid_alive: bool,
}

impl ProjectMaterials {
    pub(crate) fn current_head_pub(&self) -> Option<&ReviewedHead> {
        self.current_head.as_ref()
    }
}

fn gather_materials(
    server: &Server,
    project: &ProjectIdentity,
) -> Result<ProjectMaterials, String> {
    let dir = dream_dir(server.paths.root(), project);
    let state = DreamState::load(&dir).map_err(|error| error.to_string())?;
    let config = DreamConfig::load(&dir).map_err(|error| error.to_string())?;
    let service = crate::memory::MemoryService::new(&server.paths, project);
    let (undigested, has_current) = service
        .undigested_notes(&project.key)
        .map_err(|error| error.to_string())?;
    // The frozen bytes and the manifest hash come from ONE read (§3.1):
    // anything else lets a note change between hash computation and
    // input copy without any conflict ever firing.
    let mut note_bytes = std::collections::BTreeMap::new();
    for id in undigested.keys() {
        let file = server
            .paths
            .project_dir(project)
            .join("memory/notes")
            .join(format!("{id}.md"));
        let bytes = std::fs::read(&file)
            .map_err(|error| format!("cannot read note {}: {error}", file.display()))?;
        if crate::memory::content_hash(&bytes) != undigested[id] {
            return Err(format!(
                "note {id} changed while its material was being read; retry"
            ));
        }
        note_bytes.insert(id.clone(), bytes);
    }
    // Inherited deps freeze the same way: the base wiki version is read
    // at GATHER time, the digested notes its pages cite are read once,
    // and hash and bytes travel together into the manifest and the
    // frozen inputs — a dep drifting afterwards is a publish conflict,
    // never a manifest that disagrees with its own frozen copies.
    let wiki_at_gather = service
        .read_wiki(crate::memory::Scope::Project, Some(&project.key))
        .map_err(|error| error.to_string())?;
    let mut deps = std::collections::BTreeMap::new();
    let mut dep_bytes = std::collections::BTreeMap::new();
    if let Some(wiki) = &wiki_at_gather {
        for page in &wiki.pages {
            for source in &page.header.sources {
                if let Some(id) = source
                    .strip_prefix(&format!("project:{}:", project.key))
                    .filter(|id| id.starts_with('n'))
                    && !undigested.contains_key(id)
                    && let Some(hash) = wiki.consumed.get(id)
                    && !deps.contains_key(id)
                {
                    let file = server
                        .paths
                        .project_dir(project)
                        .join("memory/notes")
                        .join(format!("{id}.md"));
                    let bytes = std::fs::read(&file).map_err(|error| {
                        format!("cannot read dep note {}: {error}", file.display())
                    })?;
                    if &crate::memory::content_hash(&bytes) != hash {
                        return Err(format!(
                            "dep note {id} changed while its material was being read; retry"
                        ));
                    }
                    deps.insert(id.to_owned(), hash.clone());
                    dep_bytes.insert(id.to_owned(), bytes);
                }
            }
        }
    }
    let reviewed_head = service
        .read_wiki_meta(crate::memory::Scope::Project, Some(&project.key))
        .map_err(|error| error.to_string())?
        .and_then(|(_, publish, _)| publish.reviewed_head);
    let current_head = if config.strategy == crate::memory::dream::DreamStrategy::NotesAndBranch {
        match &config.branch {
            // An invalid binding — `HEAD`, a remote ref, an internal
            // ruagent branch — can never have been written by the
            // validated configure; a hand-edited or legacy config file
            // falls back to note material with a warning, the same
            // outcome a deleted branch gets (§3.4).
            Some(reference) if !crate::memory::dream::valid_branch_binding(reference) => {
                eprintln!(
                    "[dream] {}: persisted branch binding `{reference}` is not a legitimate local integration branch; falling back to note material",
                    project.display_name
                );
                None
            }
            Some(reference) => {
                match crate::memory::dream::ref_tip(&project.root, reference)
                    .map_err(|error| error.to_string())?
                {
                    Some(oid) => Some(ReviewedHead {
                        reference: reference.clone(),
                        oid,
                    }),
                    // §3.4: a bound branch that no longer exists is a
                    // WARNING and the check falls back to A-material —
                    // silently inheriting the old head would hide the
                    // binding's death.
                    None => {
                        eprintln!(
                            "[dream] {}: bound branch {reference} no longer exists; falling back to note material",
                            project.display_name
                        );
                        None
                    }
                }
            }
            None => None,
        }
    } else {
        None
    };
    let reviewed_oid_alive = match &reviewed_head {
        Some(head) => crate::memory::dream::object_exists(&project.root, &head.oid)
            .map_err(|error| error.to_string())?,
        None => false,
    };
    Ok(ProjectMaterials {
        state,
        config,
        undigested,
        note_bytes,
        deps,
        dep_bytes,
        has_current,
        reviewed_head,
        current_head,
        reviewed_oid_alive,
    })
}

fn fingerprint_of(materials: &ProjectMaterials) -> String {
    crate::memory::dream::fingerprint(
        &materials.undigested,
        !materials.has_current,
        materials.current_head.as_ref(),
    )
}

fn in_cooldown(materials: &ProjectMaterials) -> bool {
    let Some(finished) = &materials.state.last_auto_finished else {
        return false;
    };
    let Ok(finished) = chrono::DateTime::parse_from_rfc3339(finished) else {
        return false;
    };
    chrono::Utc::now().signed_duration_since(finished.with_timezone(&chrono::Utc))
        < chrono::Duration::hours(4)
}

fn decide_facts(materials: &ProjectMaterials) -> DecideFacts {
    let first_build = !materials.has_current;
    let notes_material = !materials.undigested.is_empty() || first_build;
    let branch_changed = match (&materials.reviewed_head, &materials.current_head) {
        (Some(reviewed), Some(current)) => {
            reviewed.reference != current.reference || reviewed.oid != current.oid
        }
        // Never reviewed while a branch resolves: changed.
        (None, Some(_)) => true,
        _ => false,
    };
    DecideFacts {
        strategy: materials.config.strategy,
        notes_material,
        branch_present: materials.current_head.is_some(),
        branch_changed,
        in_cooldown: in_cooldown(materials),
        fingerprint: fingerprint_of(materials),
        failed_fingerprint: materials.state.failed_fingerprint.clone(),
    }
}

/// The scan order of one pass (§3.4): pending manual first — even for
/// `off` strategies — then `decide`d automatic material.
#[derive(Clone, Copy)]
pub(crate) enum Trigger {
    Manual,
    Auto,
}

impl Trigger {
    fn is_manual(self) -> bool {
        matches!(self, Trigger::Manual)
    }
}

/// One scan pass (§3.4), in dispatch order. A pending MANUAL bit is
/// taken as-is — manual requests run regardless of strategy and
/// materials. Automatic candidates — the pending auto bit included —
/// still pass through `decide` against the CURRENT materials: the
/// material may have been consumed meanwhile, the strategy switched
/// off, the cooldown restarted. Blocking IO; callers use the blocking
/// pool.
/// The scan result: dispatch candidates in priority order plus the
/// projects whose running-records reconciliation just rewrote — their
/// observers need a `dream/changed` to pull the new state (§3.5).
pub(crate) struct ScanResult {
    candidates: Vec<(ProjectIdentity, Trigger)>,
    reconciled: Vec<String>,
}

fn scan_pending(server: &Server, runner: &DreamRunner) -> ScanResult {
    let mut manual = Vec::new();
    let mut automatic = Vec::new();
    let mut reconciled = Vec::new();
    for project in dream_projects(server) {
        let materials = match gather_materials(server, &project) {
            Ok(materials) => materials,
            Err(error) => {
                eprintln!(
                    "[dream] {}: material scan failed: {error}",
                    project.display_name
                );
                continue;
            }
        };
        // A project marked running at scan time is one of two things:
        // a run THIS process dispatched and still watches (the live
        // registry knows its id — reconciliation must leave it alone),
        // or a run no live watcher owns: a daemon restart, or an
        // earlier reconcile that found the chain unreadable. Retry the
        // reconciliation for the second kind; while the mark survives,
        // the project dispatches nothing (§3.2).
        if let Some(in_flight) = &materials.state.running {
            let live = crate::locked(&runner.live).get(&project.key).cloned();
            if live.as_deref() != Some(in_flight.run_id.as_str())
                && reconcile_project(server, runner, &project)
            {
                reconciled.push(project.key.clone());
            }
            continue;
        }
        if materials.state.pending.manual {
            manual.push((project.clone(), Trigger::Manual));
            continue;
        }
        // Automatic candidates pass through `decide` against CURRENT
        // materials — the persisted bit only says a request exists.
        if materials.state.pending.auto && decide(&decide_facts(&materials)) {
            automatic.push((project.clone(), Trigger::Auto));
        }
    }
    manual.extend(automatic);
    ScanResult {
        candidates: manual,
        reconciled,
    }
}

/// One periodic-check tick (§3.4): the automatic check runs even while
/// the global run slot is occupied — it cannot dispatch then, but it
/// MUST still recognize materialized projects and persist their
/// pending.auto bit, so the request survives the run and any restart.
fn tick_materialize(server: &Server, runner: &Arc<DreamRunner>) -> Vec<String> {
    let mut armed = Vec::new();
    for project in dream_projects(server) {
        let decided = {
            let materials = match gather_materials(server, &project) {
                Ok(materials) => materials,
                Err(_) => continue,
            };
            !materials.state.pending.auto && decide(&decide_facts(&materials))
        };
        if !decided {
            continue;
        }
        let dir = dream_dir(server.paths.root(), &project);
        match update_state(&dir, |state| {
            state.pending.auto = true;
        }) {
            Ok(_) => {
                armed.push(project.key.clone());
                runner.wake();
            }
            Err(error) => eprintln!("[dream] cannot persist {}: {error}", dir.display()),
        }
    }
    armed
}

/// One full materialize pass including its notifications (§3.5): the
/// periodic timer calls exactly this, and nothing else. Shared with
/// tests so the emission path under test IS the production one.
pub(crate) async fn tick_and_emit(server: &Arc<Server>, runner: &Arc<DreamRunner>) {
    let armed = tokio::task::spawn_blocking({
        let server = server.clone();
        let runner = runner.clone();
        move || tick_materialize(&server, &runner)
    })
    .await
    .unwrap_or_default();
    // The automatic request is a real state change (§3.5): a client
    // watching the project sees the queueing itself, not just the run
    // that may start much later — even while another project's run
    // occupies the slot the whole time.
    for key in armed {
        emit_dream_changed(server, &key).await;
    }
}

// ---------- the run ----------

/// Collects and freezes one run's material (§3.1): the manifest, the
/// inputs directory and the candidate prefill. Everything disk-shaped;
/// the caller runs it on the blocking pool. IO errors propagate — a
/// half-prepared run directory is never silently presented as complete.
fn prepare_run(
    server: &Server,
    project: &ProjectIdentity,
    run_id: &str,
    materials: &ProjectMaterials,
) -> Result<(RunManifest, std::path::PathBuf), String> {
    let service = crate::memory::MemoryService::new(&server.paths, project);
    let dir = crate::memory::dream::run_dir(server.paths.root(), &project.key, run_id);
    let inputs = dir.join("inputs");
    let notes_dir = inputs.join("notes");
    let candidate = dir.join("candidate");
    for create in [&inputs, &notes_dir, &candidate] {
        std::fs::create_dir_all(create).map_err(|error| error.to_string())?;
    }
    // Base pages prefill the candidate (§3.1): the dream edits from the
    // current version, never from scratch. The deps were frozen at
    // gather time — hash and bytes of one read — and the base version
    // must still cite exactly what the gather froze; a wiki whose
    // dependency set moved since makes these materials stale and fails
    // the preparation instead of freezing a mixture of two versions.
    let wiki = service
        .read_wiki(crate::memory::Scope::Project, Some(&project.key))
        .map_err(|error| error.to_string())?;
    let deps = materials.deps.clone();
    let mut base = None;
    if let Some(wiki) = &wiki {
        {
            let mut still_needed = std::collections::BTreeSet::new();
            for page in &wiki.pages {
                for source in &page.header.sources {
                    if let Some(id) = source
                        .strip_prefix(&format!("project:{}:", project.key))
                        .filter(|id| id.starts_with('n'))
                        && !materials.undigested.contains_key(id)
                    {
                        still_needed.insert(id.to_owned());
                    }
                }
            }
            if still_needed.into_iter().collect::<Vec<_>>()
                != deps.keys().cloned().collect::<Vec<_>>()
            {
                return Err(
                    "the wiki's dependency set changed between scan and preparation; retry"
                        .to_owned(),
                );
            }
        }
        base = Some(wiki.version);
        let pages_input = inputs.join("base_pages");
        std::fs::create_dir_all(&pages_input).map_err(|error| error.to_string())?;
        let version_pages = server
            .paths
            .project_dir(project)
            .join("memory/wiki/versions")
            .join(format!("v{:04}/pages", wiki.version));
        for page in &wiki.pages {
            let file = version_pages.join(format!("{}.md", page.slug));
            let bytes = std::fs::read(&file)
                .map_err(|error| format!("cannot copy base page {}: {error}", file.display()))?;
            std::fs::write(pages_input.join(format!("{}.md", page.slug)), &bytes)
                .map_err(|error| error.to_string())?;
            std::fs::write(candidate.join(format!("{}.md", page.slug)), &bytes)
                .map_err(|error| error.to_string())?;
        }
    }
    // Note bytes copy: exactly what the in-lock publish re-read compares
    // against — the conflict then refreshes this same directory. Both
    // manifest lists copy (§3.1): the notes to consume AND the digested
    // deps the base pages rely on. The consumed notes copy the SAME bytes
    // their manifest hashes were computed from at gather time.
    let project_memory = server.paths.project_dir(project).join("memory");
    for id in materials.undigested.keys() {
        let bytes = materials
            .note_bytes
            .get(id)
            .ok_or_else(|| format!("note {id} lost its gathered bytes"))?;
        std::fs::write(notes_dir.join(format!("{id}.md")), bytes)
            .map_err(|error| error.to_string())?;
    }
    for id in deps.keys() {
        let bytes = materials
            .dep_bytes
            .get(id)
            .ok_or_else(|| format!("dep note {id} lost its gathered bytes"))?;
        std::fs::write(notes_dir.join(format!("{id}.md")), bytes)
            .map_err(|error| error.to_string())?;
    }
    let _ = project_memory;
    // B-mode source material: diff against the still-valid reviewed OID,
    // or the ls-tree fallback when it is gone (§3.4).
    if let Some(head) = &materials.current_head {
        // §3.4 line 229: whenever the reviewed head of the same ref is
        // still a valid commit — including when both ends are the SAME
        // oid, where `git diff` honestly yields zero bytes — the diff
        // is the material. Only a missing review, a different ref or a
        // GC'd oid falls back to the full ls-tree.
        let genuinely_reviewed = materials.reviewed_head.as_ref().is_some_and(|reviewed| {
            reviewed.reference == head.reference && materials.reviewed_oid_alive
        });
        let material = if genuinely_reviewed {
            let reviewed = materials.reviewed_head.as_ref().expect("checked above");
            crate::memory::dream::diff_bytes(&project.root, &reviewed.oid, &head.oid)
                .map_err(|error| error.to_string())?
        } else {
            crate::memory::dream::ls_tree_bytes(&project.root, &head.oid)
                .map_err(|error| error.to_string())?
        };
        std::fs::write(inputs.join("source.diff"), material).map_err(|error| error.to_string())?;
    }
    // The recorded head (§3.4): a B-mode run with a resolving branch
    // fixes `(ref, oid)` at open. A-mode runs, manual runs under `off`,
    // and runs whose bound branch is missing INHERIT the base version's
    // reviewed head — the wiki's last review position never regresses
    // just because a run did not look at the branch.
    let head = materials
        .current_head
        .clone()
        .or_else(|| materials.reviewed_head.clone());
    let manifest = RunManifest {
        run_id: run_id.to_owned(),
        base,
        revision: 0,
        head,
        consume: materials.undigested.clone(),
        deps,
    };
    // The authoritative copy lives in the source project's daemon state
    // (§3.1: projects/<key>/dream/runs/<id>/manifest.toml); the run
    // directory inside the dreaming workspace carries the same bytes
    // for the dream's convenience. Both writes propagate — a partial
    // freeze is never presented as complete.
    let formal = dream_dir(server.paths.root(), project)
        .join("runs")
        .join(run_id);
    std::fs::create_dir_all(&formal).map_err(|error| error.to_string())?;
    manifest.save(&dir).map_err(|error| error.to_string())?;
    manifest.save(&formal).map_err(|error| error.to_string())?;
    Ok((manifest, dir))
}

/// The scheduled turn's opening message: self-contained, pointing at
/// the frozen material rather than live state. `checked_head` is Some
/// only when this run actually performed a branch check — an inherited
/// reviewed head (A mode, off-strategy manual runs, missing branches)
/// freezes no diff and the prompt must not claim one.
fn opening_prompt(
    project: &ProjectIdentity,
    run_dir: &std::path::Path,
    manifest: &RunManifest,
    checked_head: bool,
) -> String {
    let mut text = format!(
        "This is the dream turn for project {}. This run's directory is {} (inside the dreaming workspace); the working rules are in sop.md in the dreaming workspace.\n",
        project.display_name,
        run_dir.display()
    );
    text.push_str(&format!(
        "The material is frozen in inputs/: original-byte copies of the {} notes to digest are in inputs/notes/{}.\n",
        manifest.consume.len(),
        if manifest.base.is_some() {
            "; the base pages are in inputs/base_pages/, and candidate/ is prefilled with the base pages"
        } else {
            "; the project has no wiki yet, so this is the first build and candidate/ is empty"
        }
    ));
    if checked_head && let Some(head) = &manifest.head {
        text.push_str(&format!(
            "Integration branch {} is checked at the fixed OID {}; inputs/source.diff holds the changes since the last check (or the full ls-tree). Read code at this fixed OID; do not follow the branch as it moves.\n",
            head.reference, head.oid
        ));
    }
    text.push_str(
        "After checking, write the candidate pages into candidate/, then call publish_wiki (manifest_revision 0). List notes that are not worth adding to the wiki in consumed as well. Do not modify the source project; change formal memory only through publish_wiki.",
    );
    text.push_str(
        "\nReview the listed values that pages in candidate/ inherited from the base pages: the resident index keeps only current knowledge that later development reuses repeatedly; set listed = false on historical pages.",
    );
    text.push_str(
        "\nAfter publish_wiki succeeds, use compress_context when appropriate to consolidate this run's review material, candidate page reads and writes, and worker deliveries, keeping important judgments, open questions, and references for later lookup.",
    );
    text
}

/// Creates a fresh dream session for the source project: a blank
/// successor when the recorded one cannot serve (§3.2). Everything here
/// mirrors the internal half of `session/create` — the dreaming project,
/// no checkout, no first turn (the scheduled turn opens separately).
async fn create_dream_session(
    server: &Arc<Server>,
    project: &ProjectIdentity,
) -> Result<(String, Arc<super::server::Hosted>), String> {
    let dreaming = crate::memory::dream::ensure_dreaming_workspace(&server.paths)
        .map_err(|error| error.to_string())?;
    let configured = server.configure(&dreaming).map_err(|error| error.message)?;
    let session_id = uuid::Uuid::new_v4().to_string();
    let title = format!("做梦：{}", project.display_name);
    let _opening = server.opening.lock().await;
    if server.draining() {
        return Err("the daemon is shutting down".to_owned());
    }
    let cwd = crate::memory::dream::dreaming_root(server.paths.root());
    let (metadata, guard) = crate::session::create(
        &server.paths,
        &dreaming,
        &cwd,
        &configured.identity.display_with_effort(),
        &title,
        &session_id,
        None,
    )
    .map_err(|error| error.to_string())?;
    // The state file must name the session BEFORE the host is built:
    // bootstrap binding detection reads it, and a session bootstrapped
    // without its binding would get memory_write instead of publish_wiki.
    let dir = dream_dir(server.paths.root(), project);
    update_state(&dir, |state| {
        state.session_id = Some(session_id.clone());
    })?;
    let host = server
        .start_host(
            dreaming, configured, metadata, guard, None, None, None, &cwd,
        )
        .map_err(|error| error.message)?;
    let hosted = server.insert_dream(host.clone(), true);
    host.publish_status();
    spawn_catalog_pump(server, &hosted);
    hosted.mark_ready();
    server.catalog_changed();
    Ok((session_id, hosted))
}

fn spawn_catalog_pump(server: &Arc<Server>, hosted: &Arc<super::server::Hosted>) {
    super::handlers::sessions::spawn_catalog_pump_pub(server, hosted);
}

/// Opens the recorded dream session; a missing, archived, model-stale
/// or unopenable one is replaced by a blank successor (§3.2).
/// The §3.2 reuse bar for one recorded dream session: the model
/// identity still matches the current configuration AND the last
/// request stayed under half the context window. Both facts come from
/// durable session data (metadata + persisted context), so the check
/// is identical for a hot host and a cold reopen.
fn needs_successor(server: &Arc<Server>, dreaming: &ProjectIdentity, session_id: &str) -> bool {
    let Ok(configured) = server.configure(dreaming) else {
        return false;
    };
    let Ok((_, metadata)) = crate::session::locate(&server.paths, &dreaming.key, session_id) else {
        return true;
    };
    if metadata.model != configured.identity.display_with_effort() {
        return true;
    }
    let session_dir = server.paths.session_dir(dreaming, session_id);
    let used = crate::context::journal::load_session(&session_dir)
        .ok()
        .and_then(|loaded| loaded.state.last_input_tokens());
    match used {
        Some(used) => used > configured.model_config.context_window / 2,
        None => false,
    }
}

/// Opens the recorded dream session; a missing, archived, model-stale
/// or unopenable one is replaced by a blank successor (§3.2). The
/// succession conditions — model drift, a last request past half the
/// context window, gone/archived/unopenable — apply to hot reuse and
/// cold opens alike.
pub(crate) async fn ensure_dream_session(
    server: &Arc<Server>,
    project: &ProjectIdentity,
    state: &DreamState,
) -> Result<Arc<super::server::Hosted>, String> {
    if let Some(session_id) = &state.session_id {
        let dreaming = crate::memory::dream::dreaming_project(server.paths.root())
            .map_err(|error| error.to_string())?;
        if !needs_successor(server, &dreaming, session_id) {
            if let Some(hosted) = server.get(session_id) {
                return Ok(hosted);
            }
            let located = crate::session::locate(&server.paths, &dreaming.key, session_id);
            // Successors are for sessions that are gone, archived or
            // unopenable (§3.2); a STOPPED session is exactly what a
            // clean close leaves behind, and session/open resumes it —
            // dropping it here would split the continuous dream session
            // on every cold open.
            let usable = match &located {
                Ok((_, metadata)) => metadata.status != crate::session::SessionStatus::Archived,
                Err(_) => false,
            };
            if usable {
                let opened = open_dream_session(server, &dreaming, session_id).await;
                match opened {
                    Ok(hosted) => return Ok(hosted),
                    Err(error) => {
                        eprintln!(
                            "[dream] session {session_id} cannot open ({error}); starting a successor"
                        );
                    }
                }
            }
        }
    }
    let (_, hosted) = create_dream_session(server, project).await?;
    Ok(hosted)
}

/// The internal half of `session/open` for the dreaming project (§3.2):
/// no RPC params, no overrides, the session is daemon-managed.
async fn open_dream_session(
    server: &Arc<Server>,
    dreaming: &ProjectIdentity,
    session_id: &str,
) -> Result<Arc<super::server::Hosted>, String> {
    let _opening = server.opening.lock().await;
    if server.draining() {
        return Err("the daemon is shutting down".to_owned());
    }
    let (project, metadata) = crate::session::locate(&server.paths, &dreaming.key, session_id)
        .map_err(|error| error.to_string())?;
    let (guard, acquire) = crate::session::acquire(&server.paths, &project, &metadata.id)
        .map_err(|error| error.to_string())?;
    let metadata = crate::session::load(&server.paths, &project, &metadata.id)
        .map_err(|error| error.to_string())?;
    let cwd = crate::session::checkout_cwd(&server.paths, &project, &metadata)
        .map_err(|error| error.to_string())?;
    let resumed =
        crate::session::mark_resumed(&server.paths, &project, metadata, &guard, &acquire, &cwd)
            .map_err(|error| error.to_string())?;
    let cwd = std::path::PathBuf::from(&resumed.metadata.last_cwd);
    let configured = server.configure(&project).map_err(|error| error.message)?;
    let host = server
        .start_host(
            project,
            configured,
            resumed.metadata,
            guard,
            Some(resumed.context),
            resumed.context_writer,
            Some(resumed.recovery),
            &cwd,
        )
        .map_err(|error| error.message)?;
    let hosted = server.insert_dream(host.clone(), true);
    host.publish_status();
    spawn_catalog_pump(server, &hosted);
    hosted.mark_ready();
    server.catalog_changed();
    Ok(hosted)
}

/// Watches a dream session's host for turn ends (§3.2): a user turn
/// releasing the host is the promptest moment a deferred scheduled turn
/// can claim it — the dispatcher wakes instead of waiting for the
/// periodic check. Ends with the host's broadcast.
fn watch_session(runner: &Arc<DreamRunner>, host: &crate::host::SessionHost) {
    // Watchers key on the HOST INSTANCE (run id), not the session id:
    // a closed host's watcher must die with it so the reopened host of
    // the same session gets its own — otherwise a cold-opened dream
    // session would never wake the dispatcher again.
    let key = host.run_id().to_owned();
    if !crate::locked(&runner.watchers).insert(key.clone()) {
        return;
    }
    let runner = runner.clone();
    let host = host.clone();
    let mut receiver = host.subscribe().receiver;
    tokio::spawn(async move {
        loop {
            match receiver.recv().await {
                Ok(sequenced) => {
                    if matches!(
                        sequenced.event.as_ref(),
                        crate::host::HostEvent::TurnEnded { .. }
                    ) {
                        runner.wake();
                    }
                    if matches!(sequenced.event.as_ref(), crate::host::HostEvent::Closed) {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    // Events were missed: a turn end may be among them.
                    // An idle host is the wake condition itself.
                    if !host.is_running() {
                        runner.wake();
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
        crate::locked(&runner.watchers).remove(&key);
    });
}

/// The outcome of one dispatch ATTEMPT (§3.2/§3.5): what happened to
/// the request inside the single admission section — the only facts
/// `dream/run` may report, because they are the facts that actually
/// occurred, and they cannot disagree with the state on disk.
#[derive(Debug)]
pub(crate) enum Attempt {
    /// The admission section itself consumed the pending bit, persisted
    /// `state.running` and started the scheduled turn. The
    /// watcher/finalizer task owns the rest.
    Claimed,
    /// The dream session is occupied (§3.2 deferral): nothing was
    /// consumed, the pending bit survives, and the idle watcher wakes
    /// the dispatcher when the occupying turn ends.
    HostBusy,
    /// A run is in flight: the global slot is held. The pending bit
    /// survives on disk and this request IS the next run.
    SlotBusy,
    /// `state.running` names a run no live watcher owns — a crashed
    /// daemon's leftover or an unreadable-chain pause (§3.2). The
    /// record and its original trigger are untouchable: nothing is
    /// overwritten, the new request's bit survives, and scan-time
    /// reconciliation decides the old run first.
    ForeignRunning,
    /// The re-read shows nothing to dispatch (an automatic candidate
    /// whose material `decide` no longer wants). Nothing consumed.
    NotWanted,
    /// The attempt failed before any turn started — the bit was never
    /// consumed, the failure is recorded as the run outcome, and the
    /// detail explains why.
    Failed(String),
}

/// RAII release of the global run slot (§3.2/④): held across the whole
/// preparation phase inside the admission section. ANY exit — error
/// return, future cancellation mid-await, unwinding — stores the
/// release. On a successful claim the guard is deliberately forgotten
/// and the finalizer's own release takes over: ownership of the slot
/// moves exactly once, never twice, never zero times.
struct SlotGuard {
    runner: Option<Arc<DreamRunner>>,
    /// Cancellation leaves this armed: the attempt vanished without a
    /// verdict, so the dispatcher must be woken after the release —
    /// queued work cannot wait out the interval. Every normal exit
    /// (error return, busy, skip) disarms the wake first, because
    /// those paths must NOT wake: a permanently failing preparation
    /// would spin the dispatcher otherwise (§3.4/④).
    wake_on_drop: bool,
}
impl SlotGuard {
    /// Ownership of the slot moves to the finalizer exactly once: the
    /// release action is disabled for good and the guard drops
    /// normally — the Arc is freed here, never leaked.
    fn defuse(&mut self) {
        self.runner = None;
        self.wake_on_drop = false;
    }
}
impl Drop for SlotGuard {
    fn drop(&mut self) {
        // Release strictly BEFORE any wake (§3.2): a dispatcher woken
        // while the slot is still held would observe SlotBusy and
        // park, and nobody would wake it again — a queued run waiting
        // out the periodic interval for no reason.
        let Some(runner) = self.runner.take() else {
            return;
        };
        runner.release_slot();
        if self.wake_on_drop {
            runner.wake();
        }
    }
}

/// One dispatch attempt, entered through the SINGLE admission section
/// shared by the RPC and the dispatcher (§3.5): the request's pending
/// state is re-read, the foreign-running record honored, the candidate
/// selected, the slot claimed, the run prepared and the session
/// claimed — all inside one serialization, so the receipt cannot
/// diverge from what the disk and the slot actually did. None of it
/// waits on a model response; the model round trip belongs to the
/// watcher task spawned the moment the turn starts.
pub(crate) async fn attempt_run(
    server: &Arc<Server>,
    runner: &Arc<DreamRunner>,
    project: &ProjectIdentity,
    trigger: Trigger,
) -> Attempt {
    let _admission = runner.admission.lock().await;
    attempt_locked(server, runner, project, trigger).await
}

/// The admission decision with the runner's admission mutex ALREADY
/// held — the only way `dream/run`'s RPC and the dispatcher scan can
/// share one serialization without either re-taking the lock. The
/// request's pending state is re-read inside the section, the
/// foreign-running record honored, the candidate selected, the slot
/// claimed, the run prepared and the session claimed — the receipt
/// cannot diverge from what the disk and the slot actually did. None
/// of it waits on a model response; the model round trip belongs to
/// the watcher task the claim spawns.
pub(crate) async fn attempt_locked(
    server: &Arc<Server>,
    runner: &Arc<DreamRunner>,
    project: &ProjectIdentity,
    trigger: Trigger,
) -> Attempt {
    if server.draining() {
        return Attempt::Failed("the daemon is shutting down".to_owned());
    }
    // Re-read the request state INSIDE the section — every consumer
    // of the pending bit passes through this same mutex, so this read
    // is the decision itself, not a guess at state another party can
    // flip underneath:
    //  * bit still armed — this admission owns the consumption;
    //  * bit gone — whatever armed it was consumed or revoked before;
    //    for the dispatcher that is simply nothing to do (a scan that
    //    no longer sees a bit never produces a started receipt);
    //  * a foreign running record — reconciliation's property,
    //    untouchable here.
    let state = match DreamState::load(&dream_dir(server.paths.root(), project)) {
        Ok(state) => state,
        Err(error) => {
            return Attempt::Failed(format!("cannot read the dream state: {error}"));
        }
    };
    if let Some(in_flight) = &state.running {
        let live = crate::locked(&runner.live).get(&project.key).cloned();
        if live.as_deref() != Some(in_flight.run_id.as_str()) {
            return Attempt::ForeignRunning;
        }
        // A live running record means this process holds the slot —
        // the slot check below reports it uniformly.
    }
    // Nothing dispatches without its pending bit (§3.4): a bit that
    // is not armed — manual or automatic — is nothing at all,
    // whatever the scan believed. The RPC's bit is written inside
    // this same lock immediately before the attempt (`admit_manual`),
    // so the bit it re-reads here is provably its own.
    let armed = match trigger {
        Trigger::Manual => state.pending.manual,
        Trigger::Auto => state.pending.auto,
    };
    if !armed {
        return Attempt::NotWanted;
    }
    if !runner.try_claim_slot() {
        return Attempt::SlotBusy;
    }
    let mut guard = SlotGuard {
        runner: Some(runner.clone()),
        wake_on_drop: true,
    };
    let outcome = attempt_in_slot(server, runner, project, trigger).await;
    if matches!(outcome, Attempt::Claimed) {
        // The finalizer owns the slot from here: it releases after the
        // settlement write, before waking the dispatcher. The guard is
        // defused — the release action transfers, the Arc drops here.
        guard.defuse();
    } else {
        // A NORMAL verdict — failure, busy, skip: the release is
        // silent. Only a cancellation (no verdict at all) wakes.
        guard.wake_on_drop = false;
    }
    outcome
}

/// The manual RPC's complete admission (§3.5): the pending bit is
/// persisted AND the attempt executed inside ONE hold of the
/// admission mutex. Because the bit this request wrote can only be
/// consumed inside this same lock, the receipt is exact: a `started`
/// means THIS admission consumed THIS request's bit and started its
/// turn — two concurrent runs of the same project can never both
/// answer `started` for one run. A `queued` means the bit is still
/// on disk at the moment the receipt is decided — exactly one
/// follow-up run is owed. Nothing here waits on a model round trip:
/// the attempt ends where the turn starts, and the lock is never
/// held across the model's network I/O.
pub(crate) async fn admit_manual(
    server: &Arc<Server>,
    runner: &Arc<DreamRunner>,
    project: &ProjectIdentity,
) -> Result<Attempt, String> {
    let _admission = runner.admission.lock().await;
    // The persist is part of the admission: it never wakes the
    // dispatcher on its own (the wake happens once, after the verdict,
    // outside the lock), so no background pass can consume the bit
    // between the write and this request's own attempt.
    let dir = dream_dir(server.paths.root(), project);
    update_state(&dir, |state| {
        state.pending.manual = true;
    })?;
    Ok(attempt_locked(server, runner, project, Trigger::Manual).await)
}

/// The attempt itself, inside the admission section with the slot
/// guard armed. Every exit short of a successful claim releases the
/// slot through the guard's Drop — error return AND cancellation of
/// the whole attempt future alike (§3.2/④); a successful claim hands
/// ownership to the finalizer exactly once.
async fn attempt_in_slot(
    server: &Arc<Server>,
    runner: &Arc<DreamRunner>,
    project: &ProjectIdentity,
    trigger: Trigger,
) -> Attempt {
    let dir = dream_dir(server.paths.root(), project);
    let run_id = crate::memory::dream::new_run_id();
    // Terminal settlement of one run, one locked write. The semantics
    // matrix (§3.2/§3.4):
    //  * published — clear a stale failure fingerprint;
    //  * completed-but-declined and genuinely FAILED/FATAL runs — the
    //    material was seen, record its fingerprint so unchanged material
    //    does not re-trigger automatic checks;
    //  * drain-interrupted and unpublished — the run never answered its
    //    trigger: re-arm exactly the bit it consumed (in THIS write) and
    //    record no fingerprint; a user stop without a drain is a
    //    deliberate answer and re-arms nothing;
    //  * pre-claim failures — never reviewed, no fingerprint, and the
    //    bit was never consumed in the first place.
    let finish = |outcome: RunOutcome, fingerprint: Option<String>, suppress: bool, rearm: bool| {
        let outcome_fields = outcome.clone();
        if let Err(error) = update_state(&dir, |state| {
            // A pre-claim failure owns NO running record: it may only
            // ever clear its own run — which was never written — so a
            // foreign in-flight record (restart recovery's property,
            // §3.2) is structurally untouchable here, never erased by
            // an unrelated preparation failure.
            if state
                .running
                .as_ref()
                .is_some_and(|running| running.run_id == run_id)
            {
                state.running = None;
            }
            state.last_result = Some(outcome_fields);
            if rearm {
                match trigger {
                    Trigger::Manual => state.pending.manual = true,
                    Trigger::Auto => state.pending.auto = true,
                }
            }
            if !trigger.is_manual() {
                state.last_auto_finished = Some(chrono::Utc::now().to_rfc3339());
                state.last_fingerprint = fingerprint.clone();
            }
            match (&outcome, fingerprint, suppress) {
                (RunOutcome::Published { .. }, _, _) => {
                    state.failed_fingerprint = None;
                }
                (RunOutcome::NoPublish { .. }, Some(fingerprint), true) => {
                    state.failed_fingerprint = Some(fingerprint);
                }
                _ => {}
            }
        }) {
            eprintln!("[dream] cannot persist {}: {error}", dir.display());
        }
    };
    let materials = match gather_materials(server, project) {
        Ok(materials) => materials,
        Err(error) => {
            finish(
                RunOutcome::NoPublish {
                    detail: error.clone(),
                },
                None,
                false,
                false,
            );
            runner.finalized.notify_one();
            emit_dream_changed(server, &project.key).await;
            return Attempt::Failed(error);
        }
    };
    // Automatic candidates re-pass `decide` against the materials
    // read INSIDE the admission section (§3.4): the scan that
    // nominated this candidate worked off older state, and the bit
    // only says a request exists. A manual request runs regardless —
    // its bit was already re-validated before the slot claim.
    if !trigger.is_manual() && !decide(&decide_facts(&materials)) {
        return Attempt::NotWanted;
    }
    let fingerprint = fingerprint_of(&materials);
    let state_snapshot = materials.state.clone();
    // Whether THIS run checks the branch — the inherited head case
    // (§3.4) freezes no diff and the prompt must not claim one.
    let checked_head = materials.current_head.is_some();
    macro_rules! fail {
        ($detail:expr) => {{
            let detail: String = $detail;
            finish(
                RunOutcome::NoPublish {
                    detail: detail.clone(),
                },
                Some(fingerprint.clone()),
                false,
                false,
            );
            eprintln!("[dream] {}: {detail}", project.display_name);
            runner.finalized.notify_one();
            emit_dream_changed(server, &project.key).await;
            return Attempt::Failed(detail);
        }};
    }
    // The workspace comes first: the run directory lives INSIDE it, and
    // the initializer refuses a dreaming root that exists without its
    // marker — creating the run directory first would poison it.
    if let Err(error) = crate::memory::dream::ensure_dreaming_workspace(&server.paths) {
        fail!(format!("dreaming workspace: {error}"));
    }
    let prepared = {
        let server = server.clone();
        let project = project.clone();
        let run_id = run_id.clone();
        tokio::task::spawn_blocking(move || prepare_run(&server, &project, &run_id, &materials))
            .await
            .map_err(|error| error.to_string())
            .and_then(|prepared| prepared)
    };
    let (manifest, run_dir) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            fail!(format!("run preparation failed: {error}"));
        }
    };
    // The source project's identity must be registered before the
    // dream session binds (§3.2): `binding_scan` resolves the source
    // through `projects/<key>/project.json`, and a daemon-imported
    // project lives in the daemon registry only until its first
    // session — without this write its dream session can never open.
    // Idempotent: an existing matching registration is a no-op.
    if let Err(error) = server.paths.ensure_project(project) {
        fail!(format!("source project registration: {error}"));
    }
    let hosted = match ensure_dream_session(server, project, &state_snapshot).await {
        Ok(hosted) => hosted,
        Err(error) => {
            fail!(format!("session hosting failed: {error}"));
        }
    };
    watch_session(runner, &hosted.host);
    let host = hosted.host.clone();
    // Everything fallible about the rebind is computed BEFORE the claim:
    // inside it the swap cannot fail, so a binding error fails the run
    // outright — the session never starts a scheduled turn on the
    // previous run's (or the bootstrap) tools, worker configuration or
    // query view (§3.2).
    let rebound = (|| {
        let source_config = crate::config::AppConfig::load(
            &server.paths.root().join("config.toml"),
            &project.root.join(".ruagent/config.toml"),
            &[],
        )
        .map_err(|error| format!("source project configuration: {error}"))?;
        let dreaming = crate::memory::dream::dreaming_project(server.paths.root())
            .map_err(|error| format!("dreaming project: {error}"))?;
        let queries = crate::context::query_service::QueryService::multi_readonly(
            server.paths.clone(),
            dreaming.clone(),
            std::slice::from_ref(project),
            None,
        )
        .map_err(|error| format!("multi-source read-only view: {error}"))?;
        let queries = std::sync::Arc::new(queries);
        let lineage = {
            let runtime = host
                .context()
                .lock()
                .map_err(|_| "context lock poisoned".to_owned())?;
            runtime
                .task_membership(Vec::new())
                .records()
                .map_err(|error| format!("session lineage: {error}"))?
        };
        let cwd = crate::memory::dream::dreaming_root(server.paths.root());
        let workspace = crate::tool::workspace::Workspace::new(&cwd)
            .map_err(|error| format!("workspace: {error}"))?;
        Ok::<_, String>((source_config, dreaming, queries, lineage, workspace))
    })();
    let (source_config, dreaming, queries, lineage, workspace) = match rebound {
        Ok(parts) => parts,
        Err(error) => {
            fail!(format!("rebind preparation failed: {error}"));
        }
    };
    let manifest_shared = std::sync::Arc::new(std::sync::Mutex::new(manifest.clone()));
    let publish_target = std::sync::Arc::new(crate::tool::PublishTarget {
        paths: server.paths.clone(),
        source: project.clone(),
        dreaming: dreaming.clone(),
        run_id: run_id.clone(),
        run_dir: run_dir.clone(),
        manifest: manifest_shared,
    });
    let binding = crate::tool::empty_binding();
    *crate::locked(&binding) = Some(publish_target);
    let prompt = opening_prompt(project, &run_dir, &manifest, checked_head);
    // Subscribe BEFORE the claim: a turn that ends faster than the
    // subscriber can attach is still observed — the broadcast receiver
    // buffers from subscription time, so the end of even an instant
    // turn can never be missed.
    let receiver = host.subscribe().receiver;
    // Two-phase claim (§3.2): the host is claimed and rebound in one
    // indivisible step, but the scheduled TURN starts only after the
    // run state persisted — the model must never run for a run the
    // disk does not own.
    let claim = {
        let context = host.context().clone();
        let runner_for_tools = host.runner().clone();
        host.claim_turn_rebind(TurnOrigin::RuntimeContinuation, move |idle| {
            // Infallible by construction (everything fallible is
            // precomputed): worker profiles of the SOURCE project (§3.2),
            // the multi-source read-only view, the source project's
            // worker rules memory and this run's publish tool swap in
            // while the host is already Turn-busy — no user turn can
            // interleave into a half-bound session.
            runner_for_tools.set_workers(source_config.workers.clone());
            let mut runtime = crate::locked(&context);
            runtime.mount_query(queries.clone());
            runtime.set_dream_role();
            let rules_memory = crate::memory::MemoryService::multi_source(
                &server.paths,
                std::slice::from_ref(project),
            );
            runtime.mount_worker_rules_memory(Some(rules_memory));
            runtime.configure_workers(&source_config.workers, &lineage);
            drop(runtime);
            idle.tools = crate::host::build_tools(
                &runner_for_tools,
                &workspace,
                &context,
                &queries,
                crate::host::MemoryWrite::Publish(binding),
            );
        })
    };
    let pending_turn = match claim {
        Ok(pending_turn) => pending_turn,
        Err(error) => {
            // A busy host defers rather than fails (§3.2): the pending
            // bit is untouched — it was never consumed and clears only
            // at a successful claim — and the idle watcher wakes the
            // dispatcher the moment the occupying turn releases the host.
            if matches!(error, crate::host::HostError::Busy) {
                emit_dream_changed(server, &project.key).await;
                return Attempt::HostBusy;
            }
            fail!(format!("the scheduled turn cannot start: {error}"));
        }
    };
    // The claim succeeded — NOW the consumed bit clears and the running
    // run persists, in the same locked write, BEFORE the scheduled turn
    // starts: a daemon restart reconciles exactly this run id against
    // the wiki chain (§3.2), and a pending bit outliving its claim
    // would redispatch a run that is already in flight. If this write
    // fails the turn NEVER dispatches to the model: the claim aborts
    // (restoring the pre-rebind tools and releasing the host) and the
    // run is recorded as failed with its pending bit intact.
    // The previous run's id is captured inside the SAME locked write
    // that replaces it: if this write fails at any point, the
    // compensation below restores exactly what this run overwrote — the
    // idle user turn keeps its most-recent-run publish binding (§3.2),
    // identical hot and cold.
    // The live registry entry lands BEFORE the claim-write: a scan
    // that observes the persisted `running` must already be able to
    // tell this process owns it — otherwise the scanner reconciles a
    // live run out from under its own watcher (re-arming the bit and
    // dispatching a duplicate run). A failed claim-write removes the
    // entry again in the same failure path.
    crate::locked(&runner.live).insert(project.key.clone(), run_id.clone());
    let mut previous_run_id: Option<String> = None;
    if let Err(error) = update_state(&dir, |state| {
        previous_run_id = state.last_run_id.clone();
        match trigger {
            Trigger::Manual => state.pending.manual = false,
            Trigger::Auto => state.pending.auto = false,
        }
        state.running = Some(crate::memory::dream::RunInFlight {
            run_id: run_id.clone(),
            manual: trigger.is_manual(),
        });
        state.last_run_id = Some(run_id.clone());
    }) {
        crate::locked(&runner.live).remove(&project.key);
        eprintln!("[dream] cannot persist {}: {error}", dir.display());
        drop(pending_turn);
        // The claim write failed at an unknown point — the rename may
        // even have landed. ONE recovery write reconciles the request
        // exactly once: while the state still carries THIS never-started
        // run it is revoked atomically — running cleared, the consumed
        // bit re-armed, and last_run_id restored to the previous run the
        // failed write replaced. Independently arrived bits are
        // untouched. If this write also fails the daemon log keeps the
        // evidence; nothing else may guess.
        let restore = previous_run_id.clone();
        if let Err(error) = update_state(&dir, |state| {
            let ours = state
                .running
                .as_ref()
                .is_some_and(|running| running.run_id == run_id);
            if ours {
                state.running = None;
                match trigger {
                    Trigger::Manual => state.pending.manual = true,
                    Trigger::Auto => state.pending.auto = true,
                }
                state.last_run_id = restore.clone();
            }
        }) {
            eprintln!("[dream] cannot recover {}: {error}", dir.display());
        }
        finish(
            RunOutcome::NoPublish {
                detail: format!("cannot persist the running state: {error}"),
            },
            Some(fingerprint.clone()),
            false,
            false,
        );
        runner.finalized.notify_one();
        emit_dream_changed(server, &project.key).await;
        return Attempt::Failed(format!("cannot persist the running state: {error}"));
    }
    // From the successful claim-write to the finalizer's spawn there
    // is deliberately NO await: `start` and `tokio::spawn` are
    // synchronous, so a cancelled caller (a dropped RPC connection)
    // cannot orphan a claimed run between the write and its watcher —
    // cancellation is only possible at await points, and there are
    // none in this section.
    let turn_id = pending_turn.start(prompt);
    // The turn started: the watcher/finalizer owns everything from
    // here — the model round trip, the chain check, the settlement
    // write, the slot release. Neither the RPC nor the dispatcher loop
    // waits on any of it.
    {
        let server = server.clone();
        let runner = runner.clone();
        let project = project.clone();
        let dir = dir.clone();
        let host = host.clone();
        let run_id = run_id.clone();
        let fingerprint = fingerprint.clone();
        tokio::spawn(async move {
            finalize_run(
                server,
                runner,
                project,
                trigger,
                dir,
                host,
                receiver,
                run_id,
                turn_id,
                fingerprint,
            )
            .await;
        });
    }
    emit_dream_changed(server, &project.key).await;
    Attempt::Claimed
}

/// The post-claim half of a run: wait for exactly this turn's end,
/// check the wiki chain, settle the state, emit, release the slot.
/// Runs in its own task — a long model round trip never occupies the
/// dispatcher loop or an RPC handler.
#[allow(clippy::too_many_arguments)]
async fn finalize_run(
    server: Arc<Server>,
    runner: Arc<DreamRunner>,
    project: ProjectIdentity,
    trigger: Trigger,
    dir: std::path::PathBuf,
    host: crate::host::SessionHost,
    mut receiver: tokio::sync::broadcast::Receiver<crate::host::SequencedHostEvent>,
    run_id: String,
    turn_id: u64,
    fingerprint: String,
) {
    // Slot release on EVERY exit path of the watch — including a panic
    // path aborting the task mid-await, where the store in Drop still
    // runs for the frame that is being unwound, and the kill-on-drop
    // daemon teardown, where the task simply ceases (a restarted
    // daemon re-derives everything from disk anyway).
    struct SlotRelease(Arc<DreamRunner>);
    impl Drop for SlotRelease {
        fn drop(&mut self) {
            self.0.release_slot();
        }
    }
    let slot = SlotRelease(runner.clone());
    // Wait for exactly this turn's end — event-driven off the host's
    // own broadcast, never polled.
    let end = {
        let external = format!("{}:{turn_id}", host.run_id());
        loop {
            match receiver.recv().await {
                Ok(sequenced) => {
                    if let crate::host::HostEvent::TurnEnded {
                        turn_id: ended,
                        end,
                        ..
                    } = sequenced.event.as_ref()
                        && format!("{}:{ended}", host.run_id()) == external
                    {
                        break end.clone();
                    }
                    if matches!(sequenced.event.as_ref(), crate::host::HostEvent::Closed) {
                        break crate::host::TurnEnd::Failed("session closed".to_owned());
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    // A lagged watcher re-checks the host state once:
                    // an idle host whose context shows the turn closed
                    // is the end; anything else keeps waiting on fresh
                    // events. Never a sleep loop.
                    if !host.is_running() {
                        break crate::host::TurnEnd::Failed(
                            "turn end event missed (lagged)".to_owned(),
                        );
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    break crate::host::TurnEnd::Failed("host closed".to_owned());
                }
            }
        }
    };
    // The outcome the wiki chain proves — the SAME chain-check
    // semantics restart reconciliation uses (§3.2): a committed version
    // is published even when the publishing turn was stopped or failed
    // afterwards; a chain that cannot be read keeps the in-flight
    // record in place so a repair plus reconciliation recovers the run
    // instead of inventing a wrong `NoPublish`. The live entry stays
    // registered through the whole chain check and settlement write:
    // a scan in that window must still recognize this run as owned —
    // dropping it early lets the scanner "reconcile" a live run,
    // re-arm a consumed bit and dispatch a duplicate.
    struct LiveRelease {
        runner: Arc<DreamRunner>,
        key: String,
    }
    impl Drop for LiveRelease {
        fn drop(&mut self) {
            crate::locked(&self.runner.live).remove(&self.key);
        }
    }
    let live = LiveRelease {
        runner: runner.clone(),
        key: project.key.clone(),
    };
    let service = crate::memory::MemoryService::new(&server.paths, &project);
    let checked =
        service.wiki_run_committed(crate::memory::Scope::Project, Some(&project.key), &run_id);
    let outcome = match &checked {
        Ok(Some(version)) => RunOutcome::Published {
            version: version.version,
        },
        Ok(None) => RunOutcome::NoPublish {
            detail: match &end {
                crate::host::TurnEnd::Completed => {
                    "the turn completed without publishing".to_owned()
                }
                crate::host::TurnEnd::StoppedByUser => {
                    if server.draining() {
                        "interrupted by shutdown".to_owned()
                    } else {
                        "the turn was stopped".to_owned()
                    }
                }
                crate::host::TurnEnd::Failed(error) | crate::host::TurnEnd::Fatal(error) => {
                    error.clone()
                }
            },
        },
        Err(error) => {
            // Unreadable chain: the running record STAYS (finish is not
            // called) — scan-time reconciliation retries it, and a
            // repaired chain then answers truthfully.
            eprintln!(
                "[dream] {}: wiki chain unreadable at finish of {run_id}: {error}; the run stays in flight until the chain is repaired",
                project.display_name
            );
            runner.finalized.notify_one();
            emit_dream_changed(&server, &project.key).await;
            // Release strictly BEFORE the wake (§3.2): the live
            // registration drops first (scans no longer attribute the
            // running record to this process), then the slot, and only
            // then does the dispatcher wake — a dispatcher woken while
            // the slot is still held would park on SlotBusy with no
            // further wake coming.
            drop(live);
            drop(slot);
            runner.wake();
            return;
        }
    };
    // Terminal settlement, one locked write — same matrix as the
    // pre-claim paths (see `attempt_in_slot`).
    let outcome_fields = outcome.clone();
    let interrupted = server.draining()
        && !matches!(end, crate::host::TurnEnd::Completed)
        && matches!(checked, Ok(None));
    let suppress = matches!(checked, Ok(None))
        && (matches!(end, crate::host::TurnEnd::Completed)
            || matches!(
                end,
                crate::host::TurnEnd::Failed(_) | crate::host::TurnEnd::Fatal(_)
            ));
    if let Err(error) = update_state(&dir, |state| {
        state.running = None;
        state.last_result = Some(outcome_fields);
        if interrupted {
            match trigger {
                Trigger::Manual => state.pending.manual = true,
                Trigger::Auto => state.pending.auto = true,
            }
        }
        if !trigger.is_manual() {
            state.last_auto_finished = Some(chrono::Utc::now().to_rfc3339());
            state.last_fingerprint = Some(fingerprint.clone());
        }
        match (&outcome, suppress) {
            (RunOutcome::Published { .. }, _) => {
                state.failed_fingerprint = None;
            }
            (RunOutcome::NoPublish { .. }, true) => {
                state.failed_fingerprint = Some(fingerprint.clone());
            }
            _ => {}
        }
    }) {
        eprintln!("[dream] cannot persist {}: {error}", dir.display());
    }
    // `notify_one` retains one permit: a finalization that lands
    // before a waiter parks is still observed — the wake can never
    // be lost the way notify_waiters would lose it.
    runner.finalized.notify_one();
    emit_dream_changed(&server, &project.key).await;
    // The dispatcher rescans at once: a request that arrived mid-run
    // is the next dispatch rather than an interval's wait (§3.4).
    // Release order is the contract: the live registration first, the
    // slot second, the wake last — a woken dispatcher must find the
    // slot actually free.
    drop(live);
    drop(slot);
    runner.wake();
}

/// The dispatcher loop (§3.4): globally one run at a time — the loop
/// itself is the slot, so a run in flight naturally serializes every
/// other dispatch. Restart reconciliation runs first. Every pass
/// dispatches at most ONE run — the scan re-orders afterwards, so a
/// manual request that arrived mid-run is the next dispatch even when
/// automatic material predates it. A pass that executes nothing parks
/// on the wake/interval select instead of spinning.
pub(crate) async fn dispatch_loop(server: Arc<Server>, runner: Arc<DreamRunner>) {
    // Restart reconciliation (§3.2): runs marked running are decided
    // against the wiki chain BEFORE anything new dispatches.
    for project in dream_projects(&server) {
        let key = project.key.clone();
        let reconciled = tokio::task::spawn_blocking({
            let server = server.clone();
            let runner = runner.clone();
            move || reconcile_project(&server, &runner, &project)
        })
        .await
        .unwrap_or(false);
        if reconciled {
            emit_dream_changed(&server, &key).await;
        }
    }
    eprintln!("[dream] dispatcher restarted; reconciliation complete");
    loop {
        if server.draining() {
            return;
        }
        let scanned = {
            let server = server.clone();
            let runner = runner.clone();
            tokio::task::spawn_blocking(move || scan_pending(&server, &runner))
                .await
                .unwrap_or_else(|_| ScanResult {
                    candidates: Vec::new(),
                    reconciled: Vec::new(),
                })
        };
        for key in scanned.reconciled {
            emit_dream_changed(&server, &key).await;
        }
        let mut attempted = false;
        for (project, trigger) in scanned.candidates {
            if server.draining() {
                return;
            }
            // The scan's candidate list is a hint; the admission
            // section re-reads everything inside the mutex — the bit,
            // the foreign-running record, `decide` against current
            // materials — so no decision here can go stale between
            // scan and claim.
            match attempt_run(&server, &runner, &project, trigger).await {
                // A claimed run or a busy slot ends the pass: nothing
                // else can start now.
                Attempt::Claimed | Attempt::SlotBusy => {
                    attempted = true;
                    break;
                }
                // The candidate evaporated or belongs to reconciliation:
                // try the next one in the same pass.
                Attempt::NotWanted | Attempt::ForeignRunning => {}
                // A busy HOST or a failed attempt does not block other
                // projects' candidates in the same pass.
                Attempt::HostBusy | Attempt::Failed(_) => {
                    attempted = true;
                }
            }
        }
        // Park on a wake (run request, idle watcher, run finalizer) or
        // the periodic check — whichever first. Every pass outcome has
        // its wake source: a claimed run's finalizer wakes for the
        // rescan (a manual request that arrived mid-run is then the
        // next dispatch), a deferred run is woken by its session's idle
        // watcher, and failed or slot-blocked work retries at the
        // interval — nothing spins.
        let _ = attempted;
        tokio::select! {
            _ = runner.wake.notified() => {}
            _ = tokio::time::sleep(check_interval()) => {}
        }
    }
}

fn check_interval() -> std::time::Duration {
    // The periodic automatic check (§3.4): thirty minutes in
    // production. The knob exists for the isolated daemon fixtures,
    // which drive the same production loop faster; it is an interval,
    // never a behavior switch.
    std::env::var("RUAGENT_DREAM_CHECK_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(std::time::Duration::from_millis)
        .unwrap_or_else(|| std::time::Duration::from_secs(30 * 60))
}

/// Starts the runner: one dispatch loop owned by the server. Manual and
/// automatic requests are persisted bits in the project state files —
/// this process only ever reads them (§3.4).
pub(crate) fn start(server: &Arc<Server>) -> Arc<DreamRunner> {
    let runner = DreamRunner::new();
    server.install_dream_runner(&runner);
    {
        let server = server.clone();
        let runner = runner.clone();
        tokio::spawn(async move {
            dispatch_loop(server, runner).await;
        });
    }
    {
        // The periodic automatic check (§3.4): a ticker independent of
        // the dispatch loop — materialization must happen even while
        // the loop sits inside an in-flight run. Every tick scans the
        // materials, persists newly-due pending.auto bits and wakes the
        // dispatcher; the tick itself never dispatches.
        let server = server.clone();
        let runner = runner.clone();
        tokio::spawn(async move {
            loop {
                if server.draining() {
                    return;
                }
                tick_and_emit(&server, &runner).await;
                tokio::time::sleep(check_interval()).await;
            }
        });
    }
    runner
}

/// Test-facing wrappers over the blocking-pool material gather and
/// run preparation — same production functions the dispatcher drives.
pub(crate) fn gather_materials_pub(
    server: &Server,
    project: &ProjectIdentity,
) -> Result<ProjectMaterials, String> {
    gather_materials(server, project)
}

pub(crate) fn prepare_run_pub(
    server: &Server,
    project: &ProjectIdentity,
    run_id: &str,
    materials: &ProjectMaterials,
) -> Result<(RunManifest, std::path::PathBuf), String> {
    prepare_run(server, project, run_id, materials)
}

/// Records a run request (§3.4): the pending bit persists BEFORE the
/// dispatcher is woken, so a restart cannot lose it. Step 4's `dream/run`
/// RPC drives this; in-process tests use it directly.
#[allow(dead_code)]
pub(crate) fn request_run(
    server: &Arc<Server>,
    runner: &Arc<DreamRunner>,
    project: &ProjectIdentity,
    manual: bool,
) -> Result<(), String> {
    let dir = dream_dir(server.paths.root(), project);
    update_state(&dir, |state| {
        if manual {
            state.pending.manual = true;
        } else {
            state.pending.auto = true;
        }
    })?;
    runner.wake();
    Ok(())
}

/// Writes the project's dream configuration (§3.4). Disabling automatic
/// dreaming clears the auto bit only; a running run finishes. Step 4's
/// `dream/configure` RPC drives this.
#[allow(dead_code)]
pub(crate) fn configure(
    server: &Arc<Server>,
    runner: &Arc<DreamRunner>,
    project: &ProjectIdentity,
    config: &DreamConfig,
) -> Result<(), String> {
    // A branch-bound configuration must name a ref that EXISTS as a
    // commit in the source project at configure time (§3.4): binding a
    // run to a hallucinated branch is never accepted.
    if config.strategy == crate::memory::dream::DreamStrategy::NotesAndBranch {
        let reference = config
            .branch
            .as_deref()
            .ok_or_else(|| "notes_and_branch requires a branch binding".to_owned())?;
        if !crate::memory::dream::valid_branch_binding(reference) {
            return Err(format!(
                "branch binding `{reference}` is not a legitimate local integration branch"
            ));
        }
        match crate::memory::dream::ref_tip(&project.root, reference)
            .map_err(|error| error.to_string())?
        {
            Some(_) => {}
            None => {
                return Err(format!(
                    "branch binding `{reference}` does not exist in {}",
                    project.display_name
                ));
            }
        }
    }
    let dir = dream_dir(server.paths.root(), project);
    config.save(&dir).map_err(|error| error.to_string())?;
    update_state(&dir, |state| {
        if config.strategy == crate::memory::dream::DreamStrategy::Off {
            state.pending.auto = false;
        }
    })?;
    runner.wake();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::dream::RunManifest;

    fn fixture_manifest(base: Option<u32>) -> RunManifest {
        RunManifest {
            run_id: "run-test".to_owned(),
            base,
            revision: 0,
            head: None,
            consume: std::collections::BTreeMap::new(),
            deps: std::collections::BTreeMap::new(),
        }
    }

    /// P3/C2: the opening message carries the two edition-policy
    /// sentences — the listed review of pages inherited from the base
    /// and the post-publish compression guidance. The sentences arrive
    /// with AND without a branch check, while the source.diff pointer
    /// still appears only when a branch was actually checked.
    #[test]
    fn p3_opening_prompt_carries_listed_review_and_compress() {
        let root = std::path::Path::new("/tmp/p3-opening-fixture-project");
        let project = crate::project::ProjectIdentity::from_historical_root(root)
            .expect("the fixture identity builds");
        let run_dir = std::path::Path::new("/tmp/p3-opening-fixture-run");
        for base in [None, Some(3)] {
            let manifest = fixture_manifest(base);
            let prompt = opening_prompt(&project, run_dir, &manifest, false);
            assert!(
                prompt.contains("Review the listed values that pages in candidate/ inherited from the base pages"),
                "the listed review sentence is present: {prompt}"
            );
            assert!(
                prompt.contains("set listed = false on historical pages"),
                "the historical-page guidance is present: {prompt}"
            );
            assert!(
                prompt.contains("After publish_wiki succeeds, use compress_context when appropriate to consolidate this run's review material"),
                "the post-publish compression sentence is present: {prompt}"
            );
            assert!(
                !prompt.contains("source.diff"),
                "an unchecked run never claims a frozen diff: {prompt}"
            );
            // With a checked head the diff pointer appears — the new
            // sentences stay alongside it, not instead of it.
            let mut headed = fixture_manifest(base);
            headed.head = Some(crate::memory::ReviewedHead {
                reference: "refs/heads/main".to_owned(),
                oid: "deadbeef".to_owned(),
            });
            let prompt = opening_prompt(&project, run_dir, &headed, true);
            assert!(
                prompt.contains("source.diff"),
                "a checked run keeps its diff pointer: {prompt}"
            );
            assert!(
                prompt.contains("Review the listed values that pages in candidate/ inherited from the base pages")
                    && prompt.contains("compress_context"),
                "both new sentences survive the branch-check shape: {prompt}"
            );
        }
    }
}
