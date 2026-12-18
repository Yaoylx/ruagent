//! `publish_wiki(consumed, manifest_revision, summary)` — the dreaming
//! session's one write into formal memory (§3.3). Target scope, base,
//! run id and manifest are bound by the daemon; the tool itself only
//! validates the candidate, decides the publish inside the scope's
//! memory lock (shared with note writes) and refreshes the run inputs
//! on a note conflict.

use super::{Tool, ToolFuture, ToolParameter};
use crate::context::SharedContext;
use crate::tool::ToolError;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

/// What one active run binds the publish to (§3.3): everything the
/// model never gets to choose. The manifest is shared with the runner
/// and mutable exactly one way — a note conflict refreshes its hashes
/// and bumps the revision.
pub(crate) struct PublishTarget {
    /// The daemon's data root — the publish is decided against the
    /// source project's memory in it. Never resolved from the process
    /// environment: daemon tests isolate their own homes.
    pub(crate) paths: crate::project::RuagentPaths,
    pub(crate) source: crate::project::ProjectIdentity,
    /// The dreaming project's own identity — the multi-source read-only
    /// view sources resolve against is anchored at it (§3.2).
    pub(crate) dreaming: crate::project::ProjectIdentity,
    pub(crate) run_id: String,
    pub(crate) run_dir: std::path::PathBuf,
    pub(crate) manifest: Arc<Mutex<crate::memory::dream::RunManifest>>,
}

pub(crate) type PublishBinding = Arc<Mutex<Option<Arc<PublishTarget>>>>;

pub(crate) fn empty_binding() -> PublishBinding {
    Arc::new(Mutex::new(None))
}

/// Locking access to a publish binding for the runners that fill it:
/// bootstrap (cold-open recovery) and the dream dispatcher.
pub(crate) fn publish_locked(
    binding: &PublishBinding,
) -> std::sync::MutexGuard<'_, Option<Arc<PublishTarget>>> {
    crate::locked(binding)
}

pub(crate) struct PublishWikiTool {
    context: SharedContext,
    binding: PublishBinding,
}

impl PublishWikiTool {
    pub(crate) fn new(context: SharedContext, binding: PublishBinding) -> Self {
        Self { context, binding }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WirePublish {
    consumed: Option<Vec<String>>,
    manifest_revision: Option<u64>,
    summary: Option<String>,
}

/// One candidate page read off disk, fully validated offline.
struct CandidatePage {
    slug: String,
    text: String,
    summary: String,
    title: String,
    listed: bool,
    sources: Vec<String>,
}

fn read_candidate(
    run_dir: &std::path::Path,
    source_key: &str,
) -> Result<Vec<CandidatePage>, ToolError> {
    let candidate = run_dir.join("candidate");
    let mut pages = Vec::new();
    let entries = match std::fs::read_dir(&candidate) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(ToolError::Execution(format!(
                "the run candidate directory {} does not exist",
                candidate.display()
            )));
        }
        Err(error) => return Err(ToolError::Execution(error.to_string())),
    };
    for entry in entries {
        let entry = entry.map_err(|error| ToolError::Execution(error.to_string()))?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
            continue;
        }
        let metadata = entry
            .metadata()
            .map_err(|error| ToolError::Execution(error.to_string()))?;
        if !metadata.is_file() {
            continue;
        }
        let slug = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_owned();
        if !crate::memory::valid_wiki_slug(&slug) {
            return Err(ToolError::InvalidArguments(format!(
                "invalid wiki page slug `{slug}`"
            )));
        }
        let bytes =
            std::fs::read(&path).map_err(|error| ToolError::Execution(error.to_string()))?;
        let text = String::from_utf8(bytes)
            .map_err(|error| ToolError::InvalidArguments(format!("page {slug}: {error}")))?;
        // Secrets are scanned on the RAW bytes before any decode: no
        // field shape can hide them (§3.3).
        if crate::memory::text_has_secret(&text) {
            return Err(ToolError::InvalidArguments(format!(
                "SecretDetected in page {slug}; value not echoed"
            )));
        }
        let (header, _body) = crate::memory::decode_wiki_page(&text)
            .map_err(|error| ToolError::InvalidArguments(format!("page {slug}: {error}")))?;
        if header.title.trim().is_empty() || header.title.chars().count() > 80 {
            return Err(ToolError::InvalidArguments(format!(
                "page {slug}: title must be 1–80 characters"
            )));
        }
        if header.summary.chars().count() > 80 {
            return Err(ToolError::InvalidArguments(format!(
                "page {slug}: summary must be at most 80 characters"
            )));
        }
        for source in &header.sources {
            // Qualification by TYPE (§3.3): a source must parse as an
            // object reference and name something the source project
            // owns — its memory, wiki, tasks or ITS sessions' messages
            // — or global memory. Bare `m…` resolves against the dream
            // session itself and is rejected; refs into the dreaming
            // project (or any foreign project) never resolve in the
            // source-only view and are rejected downstream, but the
            // type check here is what keeps the shapes honest.
            let parsed = crate::context::identity::ObjectRef::parse(source).map_err(|error| {
                ToolError::InvalidArguments(format!("page {slug}: source `{source}`: {error}"))
            })?;
            let qualified = match &parsed {
                crate::context::identity::ObjectRef::Memory { project_id, .. }
                | crate::context::identity::ObjectRef::MemoryWiki { project_id, .. } => {
                    project_id.as_deref() == Some(source_key) || project_id.is_none()
                }
                crate::context::identity::ObjectRef::ProjectTask { project_id, .. } => {
                    project_id.as_str() == source_key
                }
                // Session-qualified and task-local references parse as
                // fully qualified; whether they RESOLVE inside the
                // source view is decided by the precise-read check.
                crate::context::identity::ObjectRef::SessionMessage { .. }
                | crate::context::identity::ObjectRef::TaskDelivery(_)
                | crate::context::identity::ObjectRef::TaskEvent { .. } => true,
                _ => false,
            };
            if !qualified {
                return Err(ToolError::InvalidArguments(format!(
                    "page {slug}: source `{source}` is not a fully qualified reference"
                )));
            }
        }
        pages.push(CandidatePage {
            slug,
            text,
            summary: header.summary,
            title: header.title,
            listed: header.listed,
            sources: header.sources,
        });
    }
    pages.sort_by(|a, b| a.slug.cmp(&b.slug));
    Ok(pages)
}

impl Tool for PublishWikiTool {
    fn name(&self) -> &str {
        "publish_wiki"
    }
    fn description(&self) -> &str {
        "Publish the candidate wiki pages of this run as one immutable version of the source project's wiki. Candidate pages live in the run directory's candidate/ as <slug>.md files with a TOML header (title, summary ≤80 chars, listed, sources — fully qualified refs only). `consumed` lists every note id this run digested, including notes reviewed and deliberately left out of the wiki; consumed notes stop re-triggering. `manifest_revision` must equal the current manifest revision (0 at open; a conflict refresh bumps it). `summary` is a one-line description of the version. The publish is atomic: on a note conflict nothing commits and the run inputs are refreshed for re-review. Returns state, version and content_version; a retried call after a committed publish returns the original result."
    }
    fn parameters(&self) -> Vec<ToolParameter> {
        vec![]
    }
    fn schema(&self) -> Value {
        json!({"type":"object","properties":{
            "consumed":{"type":"array","items":{"type":"string"},"description":"note ids this run digested, including notes deliberately left out"},
            "manifest_revision":{"type":"integer","description":"current manifest revision of this run"},
            "summary":{"type":"string","description":"one-line description of the published version"}
        },"required":["consumed","manifest_revision","summary"],"additionalProperties":false})
    }
    fn execute<'a>(&'a self, arguments: &'a str) -> ToolFuture<'a> {
        Box::pin(async move {
            let binding = self
                .binding
                .lock()
                .map_err(|_| ToolError::Execution("publish binding lock poisoned".into()))?
                .clone();
            let Some(target) = binding else {
                return Err(ToolError::Execution(
                    "publish_wiki is bound to a run; there is no active run".into(),
                ));
            };
            let service = crate::memory::MemoryService::new(&target.paths, &target.source);
            // Step 1 of §3.3 FIRST — before ANY argument validation
            // (§3.3): a run already on the wiki chain answers its
            // original result no matter what shape the retry carries;
            // it can never become a validation error or a second
            // version. This is an idempotent READ of the chain, not a
            // write — it does not mark the turn as memory-written.
            if let Some(committed) = service
                .wiki_run_committed(
                    crate::memory::Scope::Project,
                    Some(&target.source.key),
                    &target.run_id,
                )
                .map_err(|error| ToolError::Execution(error.to_string()))?
            {
                return Ok(json!({
                    "state": "already_committed",
                    "version": committed.version,
                    "content_version": committed.publish.content_version,
                })
                .to_string());
            }
            // Uncommitted: the strict contract applies (§3.3 step 2).
            let wire: WirePublish = serde_json::from_str(arguments)
                .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
            let consumed = wire
                .consumed
                .ok_or_else(|| ToolError::InvalidArguments("consumed is required".into()))?;
            let manifest_revision = wire.manifest_revision.ok_or_else(|| {
                ToolError::InvalidArguments("manifest_revision is required".into())
            })?;
            let summary = wire
                .summary
                .ok_or_else(|| ToolError::InvalidArguments("summary is required".into()))?;
            // The summary enters every project's sessions verbatim as
            // part of the wiki-update notice — a secret in it would
            // replicate across sessions and exports, so it is refused
            // up front and never echoed back.
            if crate::memory::text_has_secret(&summary) {
                return Err(ToolError::InvalidArguments(
                    "SecretDetected in summary; value not echoed".into(),
                ));
            }
            // Offline validation (§3.3 step 2): nothing here holds the
            // memory lock. The FORMAL manifest in the source project's
            // daemon state is the single authority — hot and cold
            // bindings validate against the same on-disk facts; the
            // in-memory copy is never trusted for the revision decision.
            let pages = read_candidate(&target.run_dir, &target.source.key)?;
            let formal_dir = crate::memory::dream::dream_dir(target.paths.root(), &target.source)
                .join("runs")
                .join(&target.run_id);
            let manifest = crate::memory::dream::RunManifest::load(&formal_dir).map_err(|error| {
                ToolError::Execution(format!(
                    "the run's authoritative manifest cannot be read; publishing is refused: {error}"
                ))
            })?;
            if manifest_revision != manifest.revision {
                return Err(ToolError::InvalidArguments(format!(
                    "manifest_revision {manifest_revision} is stale; the current revision is {}",
                    manifest.revision
                )));
            }
            // Missing inputs cannot publish (§3.1): a manifest entry
            // whose frozen bytes are absent or mismatched means the
            // material the run opened with is no longer honestly
            // reviewable. One exception is structural, not optional: an
            // input whose LIVE note has meanwhile changed is exactly
            // the note-conflict case — the in-lock comparison below
            // detects it, the refresh rewrites the frozen copy, and the
            // model re-reviews; refusing here would deadlock the repair
            // path itself. The refusal therefore applies only when the
            // live note still matches the manifest — a broken freeze
            // with no conflict to explain it.
            let notes_input = target.run_dir.join("inputs").join("notes");
            let live_notes = target
                .paths
                .project_dir(&target.source)
                .join("memory/notes");
            for (id, hash) in manifest.consume.iter().chain(manifest.deps.iter()) {
                let file = notes_input.join(format!("{id}.md"));
                let frozen_ok = std::fs::read(&file)
                    .map(|bytes| crate::memory::content_hash(&bytes) == *hash)
                    .unwrap_or(false);
                if frozen_ok {
                    continue;
                }
                let live_matches = std::fs::read(live_notes.join(format!("{id}.md")))
                    .map(|bytes| crate::memory::content_hash(&bytes) == *hash)
                    .unwrap_or(false);
                if live_matches {
                    return Err(ToolError::Execution(format!(
                        "frozen input inputs/notes/{id}.md is missing or no longer matches the manifest; nothing was published — re-review the material"
                    )));
                }
                // Otherwise: the live note drifted — the conflict path
                // refreshes the freeze and the revision.
            }
            // Every source reference must RESOLVE inside the source
            // project (§3.3 step 2): the same multi-source read-only
            // view the dream session queries with answers the precise
            // read — memory entries and wiki pages through the in-lock
            // independent path, tasks and session messages through the
            // scan. An unresolvable reference is invalid input and
            // nothing publishes.
            let queries = crate::context::query_service::QueryService::multi_readonly(
                target.paths.clone(),
                target.dreaming.clone(),
                std::slice::from_ref(&target.source),
                None,
            )
            .map_err(ToolError::Execution)?;
            let blank = crate::context::ContextState::new();
            for page in &pages {
                for source in &page.sources {
                    if let Err(error) = queries.source(source, &blank) {
                        return Err(ToolError::InvalidArguments(format!(
                            "page {}: source `{source}` does not resolve in the source project: {error}",
                            page.slug
                        )));
                    }
                }
            }
            // The table-of-contents budget (§1.5): listed pages render
            // one line each into every session prefix; project and
            // global lines SHARE the 4000-character budget, so the
            // global wiki's current lines count against this publish
            // too.
            let mut toc_chars = 0usize;
            if let Some(global_wiki) = service
                .read_wiki(crate::memory::Scope::Global, None)
                .map_err(|error| ToolError::Execution(error.to_string()))?
            {
                for page in global_wiki.pages.iter().filter(|page| page.header.listed) {
                    toc_chars += format!(
                        "- [{}](global:wiki/{}) — {}",
                        page.header.title, page.slug, page.header.summary
                    )
                    .chars()
                    .count()
                        + 1;
                }
            }
            for page in pages.iter().filter(|page| page.listed) {
                toc_chars += format!(
                    "- [{}](project:{}:wiki/{}) — {}",
                    page.title, target.source.key, page.slug, page.summary
                )
                .chars()
                .count()
                    + 1;
            }
            if toc_chars > 4000 {
                return Err(ToolError::InvalidArguments(format!(
                    "the listed pages' table of contents is {toc_chars} characters, over the 4000 budget shared with global; unlist or shorten pages"
                )));
            }
            let input = crate::memory::DreamPublish {
                pages: pages
                    .iter()
                    .map(|page| (page.slug.clone(), page.text.clone()))
                    .collect(),
                consumed,
                consume: manifest.consume.clone(),
                deps: manifest.deps.clone(),
                sources: pages.iter().map(|page| page.sources.clone()).collect(),
                base: manifest.base,
                origin: "dream".to_owned(),
                run_id: target.run_id.clone(),
                manifest_revision: manifest.revision,
                summary: summary.clone(),
                reviewed_head: manifest.head.clone(),
            };
            let outcome = service.publish_wiki_dream(&target.source.key, &input);
            let mut runtime = self
                .context
                .lock()
                .map_err(|_| ToolError::Execution("context lock poisoned".into()))?;
            match outcome {
                Ok(crate::memory::DreamPublishOutcome::Committed(version)) => {
                    // Idempotent re-read of a committed run (§3.3
                    // step 5): nothing was written by THIS answer, so
                    // the turn stays undoable unless it committed
                    // something itself. An existing write mark from
                    // earlier in the turn is untouched.
                    Ok(json!({
                        "state": "already_committed",
                        "version": version.version,
                        "content_version": version.publish.content_version,
                    })
                    .to_string())
                }
                Ok(crate::memory::DreamPublishOutcome::Published(version)) => {
                    runtime.note_memory_written();
                    runtime.invalidate_prediction_pub();
                    drop(runtime);
                    // The run's truth is the wiki chain (§3.2): a
                    // user-turn publish that commits THIS run's version
                    // updates the daemon-visible outcome — a status
                    // read after the publish must not keep reporting
                    // the scheduled turn's NoPublish.
                    let dream_dir =
                        crate::memory::dream::dream_dir(target.paths.root(), &target.source);
                    if let Err(error) = crate::memory::dream::update_state(&dream_dir, |state| {
                        if state.last_run_id.as_deref() == Some(target.run_id.as_str()) {
                            state.last_result = Some(crate::memory::dream::RunOutcome::Published {
                                version: version.version,
                            });
                        }
                    }) {
                        eprintln!("[dream] cannot persist {}: {error}", dream_dir.display());
                    }
                    Ok(json!({
                        "state": "published",
                        "version": version.version,
                        "content_version": version.publish.content_version,
                    })
                    .to_string())
                }
                Ok(crate::memory::DreamPublishOutcome::NoteConflict(mismatches)) => {
                    drop(runtime);
                    // Refresh the run inputs from the bytes the in-lock
                    // read just verified, then bump the revision — the
                    // model must re-review against fresh material and
                    // republish with the new revision (§3.3).
                    // Authorization order (§3.3): the refreshed INPUTS
                    // land first, then the formal manifest in the
                    // source project's daemon state — the single
                    // authority — then the scratch copy, and only then
                    // the in-memory swap. A failure anywhere leaves the
                    // run at the OLD revision everywhere that matters
                    // for validation, so no publish can ever be
                    // authorized by bytes the disk does not own.
                    let notes_dir = target.run_dir.join("inputs").join("notes");
                    for (id, bytes) in &mismatches {
                        std::fs::write(notes_dir.join(format!("{id}.md")), bytes)
                            .map_err(|error| ToolError::Execution(error.to_string()))?;
                    }
                    // Authorization order (§3.3): the formal manifest
                    // in the source project's daemon state is the
                    // single authority. The scratch copy is a
                    // rebuildable display replica — its failure NEVER
                    // vetoes a refresh the authority already accepted,
                    // and never authorizes anything either. If the
                    // formal write reports an error the file is
                    // re-read: a manifest that visibly carries the new
                    // revision IS the new authority (a post-rename
                    // durability error), anything else means the
                    // refresh did not happen and the old revision
                    // stands — the caller is told to re-review against
                    // it.
                    let new_revision = {
                        let manifest = crate::locked(&target.manifest);
                        let mut refreshed = manifest.clone();
                        for (id, bytes) in &mismatches {
                            let hash = crate::memory::content_hash(bytes);
                            if refreshed.consume.contains_key(id) {
                                refreshed.consume.insert(id.clone(), hash);
                            } else {
                                refreshed.deps.insert(id.clone(), hash);
                            }
                        }
                        refreshed.revision += 1;
                        let formal_dir =
                            crate::memory::dream::dream_dir(target.paths.root(), &target.source)
                                .join("runs")
                                .join(&target.run_id);
                        let mut save_error = String::new();
                        let persisted = match refreshed.save(&formal_dir) {
                            Ok(()) => true,
                            Err(error) => {
                                save_error = error.to_string();
                                // Unknown outcome: re-read the
                                // authority before deciding anything.
                                match crate::memory::dream::RunManifest::load(&formal_dir) {
                                    Ok(on_disk)
                                        if on_disk.revision == refreshed.revision
                                            && on_disk.consume == refreshed.consume
                                            && on_disk.deps == refreshed.deps =>
                                    {
                                        eprintln!(
                                            "[dream] formal manifest write errored ({error}) but the authority carries the revision; treating it as persisted"
                                        );
                                        true
                                    }
                                    _ => false,
                                }
                            }
                        };
                        if !persisted {
                            return Err(ToolError::Execution(format!(
                                "the authoritative manifest refresh did not persist ({save_error}); nothing changed — re-review against revision {}",
                                manifest.revision
                            )));
                        }
                        // Scratch is a replica: rebuild it best-effort.
                        // A failure here changes nothing about what
                        // future publishes may use — validation reads
                        // the formal copy.
                        if let Err(error) = refreshed.save(&target.run_dir) {
                            eprintln!(
                                "[dream] scratch manifest replica of {} cannot be written: {error}",
                                target.run_id
                            );
                        }
                        let revision = refreshed.revision;
                        drop(manifest);
                        *crate::locked(&target.manifest) = refreshed;
                        revision
                    };
                    Err(ToolError::Execution(
                        json!({
                            "error": "Conflict",
                            "conflict": "notes_changed",
                            "message": format!(
                                "notes changed since this run opened; nothing was published. inputs/notes/ and the manifest were refreshed — re-review the material and republish with manifest_revision {new_revision}"
                            ),
                            "notes": mismatches.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
                            "manifest_revision": new_revision,
                        })
                        .to_string(),
                    ))
                }
                Err(error) => {
                    // The commit boundary may already have passed (§3.3
                    // step 5): CURRENT moved, only durability is unsure.
                    // The write counts exactly like memory_write — this
                    // turn is never undoable past it.
                    if error.source_committed {
                        runtime.note_memory_written();
                        drop(runtime);
                        // Align the daemon-visible outcome with the
                        // chain (§3.2): the version IS on the wiki —
                        // a post-commit durability error must not leave
                        // the run recorded as unpublished.
                        let committed = service
                            .wiki_run_committed(
                                crate::memory::Scope::Project,
                                Some(&target.source.key),
                                &target.run_id,
                            )
                            .ok()
                            .flatten();
                        if let Some(version) = committed {
                            let dream_dir = crate::memory::dream::dream_dir(
                                target.paths.root(),
                                &target.source,
                            );
                            if let Err(error) =
                                crate::memory::dream::update_state(&dream_dir, |state| {
                                    if state.last_run_id.as_deref() == Some(target.run_id.as_str())
                                    {
                                        state.last_result =
                                            Some(crate::memory::dream::RunOutcome::Published {
                                                version: version.version,
                                            });
                                    }
                                })
                            {
                                eprintln!(
                                    "[dream] cannot persist {}: {error}",
                                    dream_dir.display()
                                );
                            }
                        }
                    }
                    Err(ToolError::Execution(error.to_string()))
                }
            }
        })
    }
}
