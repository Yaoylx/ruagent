use super::*;

/// Where a forked child lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ForkTarget {
    MainDirectory,
    Worktree,
}

/// One frozen resume permission of a fork: this native worker session's
/// chain may be resumed at exactly this task.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct ResumeGrant {
    pub(crate) native_session_id: Uuid,
    pub(crate) task_id: String,
}

/// `fork.json` of a forked session, written once and never edited again.
/// It lives outside metadata.json and context.json on purpose: old
/// binaries rewrite those wholesale and would silently widen the frozen
/// permissions, but they never touch unknown files in the directory.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct ForkRecord {
    pub(crate) version: u32,
    pub(crate) session_id: String,
    pub(crate) source_session_id: String,
    pub(crate) target: ForkTarget,
    pub(crate) ancestors: Vec<String>,
    #[serde(default)]
    pub(crate) resume_grants: Vec<ResumeGrant>,
}

/// Reads and validates the fork record of `dir`. Absent means an ordinary
/// session. Invalid content fails the open with InvalidData naming the
/// file — in particular the legacy `branch` copied the parent's record
/// along, which this check catches.
pub(crate) fn read_fork_record(dir: &Path) -> io::Result<Option<ForkRecord>> {
    let path = dir.join("fork.json");
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let fail = |message: &str| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{}: {message}; 如果这个会话是旧版 branch 复制的，删掉这个文件后按普通会话打开",
                path.display()
            ),
        )
    };
    let record: ForkRecord = serde_json::from_slice(&bytes)
        .map_err(|error| fail(&format!("fork record does not parse: {error}")))?;
    if record.version != 1 {
        return Err(fail("unsupported fork record version"));
    }
    let Some(dir_id) = dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
    else {
        return Err(fail("session directory has no name"));
    };
    if record.session_id != dir_id {
        return Err(fail("fork record session id does not match its directory"));
    }
    if Uuid::parse_str(&record.source_session_id).is_err() {
        return Err(fail("source session id is not a UUID"));
    }
    if record.ancestors.is_empty() || record.ancestors[0] != record.source_session_id {
        return Err(fail("ancestors must start with the source session"));
    }
    let mut seen = std::collections::HashSet::new();
    for ancestor in &record.ancestors {
        if Uuid::parse_str(ancestor).is_err() {
            return Err(fail("ancestor id is not a UUID"));
        }
        if *ancestor == record.session_id {
            return Err(fail("ancestors contain the session itself"));
        }
        if !seen.insert(ancestor) {
            return Err(fail("ancestors contain a duplicate"));
        }
    }
    Ok(Some(record))
}

/// The frozen resume grants of a session, if it is a fork.
/// Everything `fork_publish` needs, captured under the source's lock or
/// the host's admin claim. Read-only: the source session's bytes are not
/// touched by either half of a fork.
pub(crate) struct ForkSource {
    pub(crate) source: SessionMetadata,
    pub(crate) context: crate::context::ContextState,
    pub(crate) events: Vec<serde_json::Value>,
    /// Base commit for a worktree child: the main directory HEAD for a v1
    /// source, the verified tip of the source checkout for a v2 source.
    pub(crate) base: Option<String>,
    pub(crate) ancestors: Vec<String>,
    pub(crate) resume_grants: Vec<ResumeGrant>,
    /// True when the source is an isolated session.
    pub(crate) source_isolated: bool,
    /// The checkout root the child ends up in must be compared with this.
    pub(crate) source_checkout_root: PathBuf,
}

pub(crate) struct ForkedSession {
    pub(crate) metadata: SessionMetadata,
    pub(crate) checkout: Option<SessionCheckout>,
}

/// Reads the fork facts of the source under its held lock (or the host's
/// admin claim). `live_hash` is the in-memory `loaded_hash` of a hosted
/// source; a mismatch with the disk file refuses the fork rather than
/// capturing a torn snapshot. Refuses sources whose recovery is pending:
/// an unclean takeover, torn events, or a stale-Active metadata that was
/// not yet reconciled — open the source once first.
pub(crate) fn fork_source(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    guard: &SessionGuard,
    source_id: &str,
    live_hash: Option<&str>,
    target: ForkTarget,
) -> io::Result<ForkSource> {
    let _ = guard;
    let dir = paths.session_dir(project, source_id);
    // Re-read under the lock: the pre-lock copy may be stale.
    let source = load(paths, project, source_id)?;
    // Active metadata means two different things depending on the path:
    // an unmanaged open (live_hash is None) reads a STALE Active — the
    // prior opening never reconciled it — and must be refused until the
    // session is opened once; a hosted source (live_hash is Some) is
    // Active exactly because the live host is managing it, which is the
    // normal case of the admin path and proves nothing is stale.
    if source.status == SessionStatus::Active && live_hash.is_none() {
        return Err(io::Error::other(format!(
            "source session {source_id} is still marked active; open it once so its recovery completes, then fork"
        )));
    }
    let mut context = crate::context::journal::load_session(&dir)
        .map_err(io::Error::other)?
        .state;
    if let Some(live) = live_hash
        && context
            .source_token()
            .map(crate::context::journal::SourceToken::wire)
            .as_deref()
            != Some(live)
    {
        return Err(io::Error::other(
            "the hosted source session context on disk differs from its in-memory state; refusing to fork a torn snapshot",
        ));
    }
    let forked = context.forked().map_err(io::Error::other)?;
    context = forked;
    let events = event_records(paths, project, source_id)?;
    let source_isolated = source.checkout.is_some();
    // The checkout facts. A v2 source must verify Present whatever the
    // target: its state decides the fork base and the copy semantics.
    let mut base = None;
    if let Some(checkout) = &source.checkout {
        let state = crate::session::checkout::verify(paths, project, source_id, checkout)?;
        let crate::session::checkout::CheckoutState::Present { head } = state else {
            return Err(io::Error::other(format!(
                "the source session's isolated checkout is gone; restore it before forking ({})",
                checkout.path
            )));
        };
        let tip = crate::session::checkout::branch_tip(&project.root, source_id)?;
        if tip.as_deref() != Some(head.as_str()) {
            return Err(io::Error::other(format!(
                "the source checkout HEAD {head} differs from its branch tip {tip:?}; refusing to fork an inconsistent checkout"
            )));
        }
        base = Some(head);
    } else if target == ForkTarget::Worktree {
        base = Some(
            crate::session::checkout::main_head_commit(&project.root)?.ok_or_else(|| {
                io::Error::other("the project main directory has no HEAD commit to fork from")
            })?,
        );
    }
    let ancestors = session_lineage(paths, project, source_id)?;
    let resume_grants = if !source_isolated && target == ForkTarget::MainDirectory {
        freeze_resume_grants(paths, project, source_id, &context)?
    } else {
        Vec::new()
    };
    let source_checkout_root = source
        .checkout
        .as_ref()
        .map(|checkout| PathBuf::from(&checkout.path))
        .unwrap_or_else(|| project.root.clone());
    Ok(ForkSource {
        source,
        context,
        events,
        base,
        ancestors,
        resume_grants,
        source_isolated,
        source_checkout_root,
    })
}

/// The successful, non-error `work_agent`/`resume_work_agent` calls of the
/// forked context, for grant freezing.
pub(super) fn successful_work_agent_tasks(context: &crate::context::ContextState) -> Vec<String> {
    use crate::context::CanonicalBlock;
    let mut results: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    let mut calls: Vec<(String, String)> = Vec::new();
    for message in context.messages() {
        for block in &message.blocks {
            match block {
                CanonicalBlock::ToolUse {
                    name,
                    call_id,
                    input,
                } if name == "work_agent" || name == "resume_work_agent" => {
                    if let Some(task_id) = input
                        .get("task_id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|id| !id.is_empty())
                    {
                        calls.push((call_id.clone(), task_id.to_owned()));
                    }
                }
                CanonicalBlock::ToolResult {
                    call_id, is_error, ..
                } => {
                    results.insert(call_id.clone(), is_error.unwrap_or(false));
                }
                _ => {}
            }
        }
    }
    let mut tasks = Vec::new();
    for (call_id, task_id) in calls {
        if results.get(&call_id) == Some(&false) && !tasks.contains(&task_id) {
            tasks.push(task_id);
        }
    }
    tasks
}

/// The frozen `(native_session, task)` pairs of a v1→v1 fork: each
/// candidate the source successfully called — plus the source's own
/// grants — that is still the unique tip of its native session chain.
fn freeze_resume_grants(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    source_id: &str,
    context: &crate::context::ContextState,
) -> io::Result<Vec<ResumeGrant>> {
    let dir = paths.session_dir(project, source_id);
    let source_grants = read_fork_record(&dir)?
        .map(|record| record.resume_grants)
        .unwrap_or_default();
    let store =
        crate::worker::task::WorkTaskStore::open(paths, project.clone(), Some(source_id.into()))?;
    let mut grants = Vec::new();
    let mut candidates = successful_work_agent_tasks(context);
    for grant in &source_grants {
        if !candidates.contains(&grant.task_id) {
            candidates.push(grant.task_id.clone());
        }
    }
    for task_id in candidates {
        let Some(record) = store.load(&task_id)? else {
            continue;
        };
        let owned = record.session_id.as_deref() == Some(source_id)
            || source_grants.iter().any(|grant| {
                grant.task_id == task_id
                    && grant.native_session_id == record.request.session.target_id()
            });
        if !owned {
            continue;
        }
        if !crate::worker::task::is_unique_tip(&store, &record)? {
            continue;
        }
        grants.push(ResumeGrant {
            native_session_id: record.request.session.target_id(),
            task_id,
        });
    }
    Ok(grants)
}

/// Publishes the forked child. Runs without the source lock: the source
/// is immutable for this whole operation. The checkout (worktree target)
/// is created before any session bytes; a publish failure after that
/// rolls the checkout back by the creation rules and never touches the
/// source.
/// Test-only probe registry keyed by the canonical project root: the
/// test installs exactly one synchronous probe for ITS fixture, the
/// publish invokes it once at the real publish entry, and the publish
/// then finishes naturally — it NEVER waits for the test, there is no
/// release and no polling. A probe keyed by a different fixture's root
/// is never consumed by this publish, so parallel tests cannot intercept
/// each other. Never compiled into the shipped binary.
#[cfg(test)]
pub(crate) type PublishProbe = Box<dyn FnOnce() + Send>;

#[cfg(test)]
static PUBLISH_PROBES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, PublishProbe>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Installs the probe for the project root's canonical form; an existing
/// probe for the same key is replaced (the test owns its fixture).
#[cfg(test)]
pub(crate) fn install_publish_probe(project_root: &std::path::Path, probe: PublishProbe) {
    let key = project_root.to_string_lossy().into_owned();
    PUBLISH_PROBES.lock().unwrap().insert(key, probe);
}

#[cfg(test)]
fn publish_probe(project: &ProjectIdentity) {
    let key = project.root.to_string_lossy().into_owned();
    let probe = PUBLISH_PROBES.lock().unwrap().remove(&key);
    if let Some(probe) = probe {
        probe();
    }
}

pub(crate) fn fork_publish(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    mut source: ForkSource,
    title: Option<&str>,
    target: ForkTarget,
) -> io::Result<ForkedSession> {
    #[cfg(test)]
    publish_probe(project);
    let child_id = Uuid::new_v4().to_string();
    // The isolated checkout first: nothing session-shaped exists yet, so
    // a failure here is only a checkout rollback.
    let checkout = if target == ForkTarget::Worktree {
        let base = source.base.clone().ok_or_else(|| {
            io::Error::other("fork source has no base commit for a worktree child")
        })?;
        Some(crate::session::checkout::prepare(
            paths, project, &child_id, &base,
        )?)
    } else {
        None
    };
    let publish = fork_publish_files(
        paths,
        project,
        &mut source,
        &child_id,
        title,
        target,
        &checkout,
    );
    if let Err(error) = publish {
        if let Some(checkout) = &checkout {
            let p = PathBuf::from(&checkout.path);
            let base = checkout.base.clone();
            let w = crate::session::checkout::unresolved_worktree_root(paths);
            let rollback_result = match &w {
                Ok(w) => crate::session::checkout::rollback(w, &project.root, &p, &child_id, &base),
                Err(error) => Err(io::Error::new(error.kind(), error.to_string())),
            };
            if let Err(rollback_error) = rollback_result {
                return Err(io::Error::other(format!(
                    "fork publication failed: {error}; checkout rollback also failed: {rollback_error}"
                )));
            }
        }
        return Err(error);
    }
    publish
}

fn fork_publish_files(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    source: &mut ForkSource,
    child_id: &str,
    title: Option<&str>,
    target: ForkTarget,
    checkout: &Option<SessionCheckout>,
) -> io::Result<ForkedSession> {
    let directory = paths.session_dir(project, child_id);
    let staging = paths
        .project_dir(project)
        .join(format!(".session-fork-{child_id}"));
    fs::create_dir(&staging)?;
    let result = (|| -> io::Result<ForkedSession> {
        // The one-time checkout-switch notice: no machine-absolute path,
        // visible in history, no protocol turn, no memory refresh.
        let child_isolated = checkout.is_some();
        if source.source_checkout_root
            != checkout
                .as_ref()
                .map(|checkout| PathBuf::from(&checkout.path))
                .unwrap_or_else(|| project.root.clone())
        {
            let describe = |isolated: bool, id: &str, base: Option<&str>| {
                if isolated {
                    match base {
                        Some(base) => format!("the isolated checkout ruagent/{id} (base {base})"),
                        None => format!("the isolated checkout ruagent/{id}"),
                    }
                } else {
                    "the main project directory".to_owned()
                }
            };
            let short_id = &source.source.id[..8.min(source.source.id.len())];
            let notice = format!(
                // Only kernel-controlled facts go into the remote-visible
                // notice: short ids, branch names and OIDs — never the
                // user-renameable source title (which may itself contain
                // a local absolute path) and never a checkout path.
                "[Checkout Switched] This session was forked from session {}. The source is in {}; this session is in {}. Paths, file contents, and worker results in the history above belong to the source's checkout; uncommitted changes in the source checkout were not carried over; worker tasks in the source checkout cannot be resumed, so start new ones with work_agent when needed. The current workspace is shown in `<runtime>` on every request.",
                short_id,
                describe(source.source_isolated, &source.source.id, None),
                describe(child_isolated, child_id, source.base.as_deref()),
            );
            source
                .context
                .append_runtime_notice(&notice)
                .map_err(io::Error::other)?;
        }
        source
            .context
            .save_atomic(&staging.join(crate::context::journal::LEGACY_NAME))
            .map_err(io::Error::other)?;
        // events.jsonl: the source's records plus the fork event.
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(staging.join("events.jsonl"))?;
        use std::io::Write;
        for event in &source.events {
            let line = serde_json::to_vec(event).map_err(io::Error::other)?;
            file.write_all(&line)?;
            file.write_all(b"\n")?;
        }
        let mut payload = serde_json::json!({
            "parent_id": source.source.id,
            "target": match target {
                ForkTarget::MainDirectory => "main_directory",
                ForkTarget::Worktree => "worktree",
            },
        });
        if let Some(checkout) = checkout {
            payload["branch"] = serde_json::json!(checkout.branch);
            payload["base"] = serde_json::json!(checkout.base);
        }
        let branch_event = serde_json::json!({
            "version": 1,
            "kind": "session_branched",
            "timestamp_ms": crate::persist::now_ms()?,
            "payload": payload,
        });
        validate_event_record(&branch_event, &staging.join("events.jsonl"))?;
        let line = serde_json::to_vec(&branch_event).map_err(io::Error::other)?;
        file.write_all(&line)?;
        file.write_all(b"\n")?;
        file.sync_data()?;
        drop(file);
        // session.lock: empty, never locked yet.
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(staging.join("session.lock"))?;
        // fork.json with the frozen grants (empty for cross-checkout forks).
        let record = ForkRecord {
            version: 1,
            session_id: child_id.to_owned(),
            source_session_id: source.source.id.clone(),
            target,
            ancestors: source.ancestors.clone(),
            resume_grants: source.resume_grants.clone(),
        };
        crate::persist::atomic_write(
            &staging.join("fork.json"),
            &serde_json::to_string_pretty(&record).map_err(io::Error::other)?,
        )?;
        // The metadata is built fresh: nothing is cloned wholesale.
        let now = timestamp()?;
        let title = match title {
            Some(title) if !title.trim().is_empty() => title.trim().to_owned(),
            _ => format!("{} (fork)", source.source.title),
        };
        let last_cwd = match checkout {
            Some(checkout) => checkout.path.clone(),
            None if source.source_isolated => project.root.to_string_lossy().into_owned(),
            None => source.source.last_cwd.clone(),
        };
        let metadata = SessionMetadata {
            schema_version: if checkout.is_some() {
                ISOLATED_SESSION_SCHEMA_VERSION
            } else {
                SESSION_SCHEMA_VERSION
            },
            id: child_id.to_owned(),
            project_id: project.key.clone(),
            status: SessionStatus::Stopped,
            created_at: now.clone(),
            updated_at: now,
            title,
            model: source.source.model.clone(),
            git_root: source.source.git_root.clone(),
            is_git: source.source.is_git,
            last_cwd,
            lock_token: None,
            tags: source.source.tags.clone(),
            parent_id: Some(source.source.id.clone()),
            imported_from_session_id: None,
            checkout: checkout.clone(),
        };
        validate_metadata(paths, &metadata, child_id, project, true)?;
        save_metadata(&staging, &metadata)?;
        fs::rename(&staging, &directory)?;
        Ok(ForkedSession {
            metadata,
            checkout: checkout.clone(),
        })
    })();
    if let Err(original) = result {
        match fs::remove_dir_all(&staging) {
            Ok(()) => {
                // The staging directory is gone; the ORIGINAL failure is
                // the answer, never replaced by a generic wrapper.
                return Err(original);
            }
            Err(cleanup) => {
                return Err(io::Error::other(format!(
                    "{original}; staging cleanup of {} also failed: {cleanup}",
                    staging.display()
                )));
            }
        }
    }
    result
}
