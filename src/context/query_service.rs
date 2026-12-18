use super::query::{self, Identity, Part, Record, Scope, Selector, Snapshot};
use super::{ContextError, ContextRole, Origin};
use crate::memory::{MemoryService, Scope as MemoryScope};
use crate::project::{ProjectIdentity, RuagentPaths};
use crate::worker::task::WorkTaskStore;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Pages kept for continuations. Eight entries already cover an agent
/// paging serially through several searches at once; anything older is
/// evicted FIFO (a continuation refreshes its entry back to the tail).
pub(crate) const PAGE_CACHE_CAPACITY: usize = 8;

pub(crate) struct PageEntry {
    signature: String,
    scope: Scope,
    snapshot: Arc<Snapshot>,
}

/// One frozen query page. `inner` is the cursor payload continuation
/// queries execute against; `slot` decides how the result publishes.
pub(crate) struct Page {
    pub(crate) snapshot: Arc<Snapshot>,
    pub(crate) inner: Option<String>,
    slot: Slot,
}

enum Slot {
    First { signature: String, scope: Scope },
    Continued { id: String },
}

/// The outcome of `finish_page`: what `publish_page` must apply. It is a
/// plain value, so the blocking query thread never touches the cache.
pub(crate) enum PagePublish {
    Insert(String, PageEntry),
    Touch(String),
}

pub(crate) struct QueryService {
    paths: RuagentPaths,
    project: ProjectIdentity,
    memory: MemoryService,
    cache: Mutex<HashMap<PathBuf, (String, Vec<Record>)>>,
    pages: Mutex<VecDeque<(String, PageEntry)>>,
    sources: Vec<QueryService>,
    multi_source: bool,
    historical_sessions: Option<BTreeSet<String>>,
}
impl QueryService {
    pub(crate) fn new(paths: RuagentPaths, project: ProjectIdentity) -> Self {
        let memory = MemoryService::new(&paths, &project);
        Self {
            paths,
            project,
            memory,
            cache: Mutex::new(HashMap::new()),
            pages: Mutex::new(VecDeque::new()),
            sources: Vec::new(),
            multi_source: false,
            historical_sessions: None,
        }
    }
    /// The multi-source read-only view (§3.2): the session's own
    /// project plus every project the caller selects, read-only and
    /// cross-project — the dreaming session rebinds its query tools to
    /// one of these per run so the dream reads the SOURCE project's
    /// sessions, tasks and memory while its own writes stay impossible.
    /// `exclude_own_session` drops one session of the own project from
    /// the historical scan (the review's own session). A missing
    /// project directory simply scans empty.
    pub(crate) fn multi_readonly(
        paths: RuagentPaths,
        own: ProjectIdentity,
        projects: &[ProjectIdentity],
        exclude_own_session: Option<&str>,
    ) -> Result<Self, String> {
        if let Some(session) = exclude_own_session {
            uuid::Uuid::parse_str(session).map_err(|_| "InvalidArguments: session UUID")?;
        }
        let mut service = Self::new(paths.clone(), own);
        // The dreaming workspace is internal infrastructure (§3.5): as
        // a SOURCE it never contributes — a dream session reads its
        // source projects' history, never other dreams'. As the OWNER
        // it is unaffected: the session's own context (its own memory
        // scope) stays readable — it is the session's present, not
        // project history.
        let workspace = crate::memory::dream::dreaming_project(paths.root())
            .map(|identity| identity.key)
            .unwrap_or_default();
        service.sources = projects
            .iter()
            .filter(|project| project.key != workspace)
            .map(|project| {
                let mut source = Self::new(paths.clone(), project.clone());
                let excluded = (project.key == service.project.key)
                    .then_some(exclude_own_session)
                    .flatten();
                source.historical_sessions = Some(source.capture_historical_sessions(excluded)?);
                Ok(source)
            })
            .collect::<Result<Vec<_>, String>>()?;
        service.multi_source = true;
        Ok(service)
    }

    fn capture_historical_sessions(
        &self,
        excluded: Option<&str>,
    ) -> Result<BTreeSet<String>, String> {
        let directory = self.paths.project_dir(&self.project).join("sessions");
        let mut ids = BTreeSet::new();
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(ids),
            Err(error) => return Err(error.to_string()),
        };
        let expected = self
            .paths
            .root()
            .canonicalize()
            .map_err(|e| e.to_string())?
            .join("projects")
            .join(&self.project.key)
            .join("sessions");
        if directory.canonicalize().map_err(|e| e.to_string())? != expected {
            return Err("ScopeDenied: session directory escapes project".into());
        }
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            if !entry.file_type().map_err(|e| e.to_string())?.is_dir() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            if uuid::Uuid::parse_str(&id).is_err() || Some(id.as_str()) == excluded {
                continue;
            }
            let present = [super::journal::JOURNAL_NAME, super::journal::LEGACY_NAME]
                .iter()
                .any(|name| {
                    std::fs::symlink_metadata(entry.path().join(name))
                        .map(|metadata| metadata.file_type().is_file())
                        .unwrap_or(false)
                });
            if present {
                ids.insert(id);
            }
        }
        Ok(ids)
    }
    pub(crate) fn snapshot_selected(
        &self,
        current: &super::state::ContextState,
        scope: Scope,
        selector: &Selector,
        project_id: Option<&str>,
        task_filter: Option<&[String]>,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<Snapshot, String> {
        if check_cancel(cancel) {
            return Err("abandoned".into());
        }
        query::validate_selector(scope, selector)?;
        if scope == Scope::Session {
            if project_id.is_some_and(|id| id != self.project.key) {
                return Err("ScopeDenied: session is not a project selector".into());
            }
            return self.snapshot(
                current,
                scope,
                selector,
                &WorkTaskStore::read_only(&self.paths, self.project.clone()),
                // Session scope never reads task records; the filter is
                // applied against message metadata inside the search.
                None,
                cancel,
            );
        }
        let services = if self.multi_source {
            self.sources.iter().collect::<Vec<_>>()
        } else {
            vec![self]
        };
        let selected = services
            .into_iter()
            .filter(|s| project_id.is_none_or(|id| s.project.key == id))
            .collect::<Vec<_>>();
        if selected.is_empty() {
            return Err("ScopeDenied: project is outside selected scope".into());
        }
        let mut records = Vec::new();
        let mut warnings = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut task_matches = std::collections::BTreeMap::<String, usize>::new();
        for service in selected {
            if check_cancel(cancel) {
                return Err("abandoned".into());
            }
            let tasks = WorkTaskStore::read_only(&service.paths, service.project.clone());
            let mut selection = selector.clone();
            if let Some(ids) = &selector.task_ids {
                selection.task_ids = Some(
                    ids.iter()
                        .filter_map(|id| match tasks.load(id) {
                            Ok(Some(_)) => Some(Ok(id.clone())),
                            Ok(None) => None,
                            Err(e) => Some(Err(e.to_string())),
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                );
                if selection.task_ids.as_ref().is_some_and(Vec::is_empty) {
                    continue;
                }
                for id in selection.task_ids.iter().flatten() {
                    *task_matches.entry(id.clone()).or_default() += 1;
                }
            }
            let mut snapshot =
                service.snapshot(current, scope, &selection, &tasks, task_filter, cancel)?;
            if (self.multi_source || project_id.is_some()) && scope == Scope::Tasks {
                for record in &mut snapshot.records {
                    record.identity.r#ref =
                        format!("project:{}:{}", service.project.key, record.identity.r#ref);
                }
            }
            for record in snapshot.records {
                if seen.insert(record.identity.r#ref.clone()) {
                    records.push(record);
                } else if scope == Scope::ProjectSessions {
                    return Err(String::from(
                        "InvalidArguments: session reference occurs in multiple selected projects; supply project_id",
                    ));
                }
            }
            warnings.append(&mut snapshot.warnings);
        }
        if project_id.is_none()
            && self.multi_source
            && let Some(ids) = &selector.task_ids
        {
            for id in ids {
                if task_matches.get(id).copied().unwrap_or(0) > 1 {
                    return Err("InvalidArguments: ambiguous task_id; supply project_id".into());
                }
            }
        }
        if records.is_empty() && (selector.task_ids.is_some() || selector.session_ids.is_some()) {
            return Err(
                "UnknownRef: selected source is not in the permitted project/time range".into(),
            );
        }
        if self.multi_source && scope != Scope::Memory {
            let unknown = records
                .iter()
                .filter(|record| {
                    record
                        .identity
                        .timestamp
                        .as_deref()
                        .is_none_or(|time| chrono::DateTime::parse_from_rfc3339(time).is_err())
                })
                .count();
            if unknown > 0 {
                warnings.push(format!(
                    "{unknown} historical records have unknown time; included without invented dates"
                ));
            }
        }
        Ok(Snapshot {
            revision: query::digest(&records)?,
            records,
            warnings,
        })
    }
    /// Freezes a first query's snapshot or revalidates a continuation's.
    /// First queries touch neither the lock nor a copy: the snapshot moves
    /// into one `Arc` shared with the page cache entry that MAY be created
    /// later. Continuations clone the cached `Arc` inside the lock and run
    /// every check outside it.
    pub(crate) fn freeze_page(
        &self,
        current: Snapshot,
        scope: Scope,
        signature: String,
        cursor: Option<&str>,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<Page, String> {
        if check_cancel(cancel) {
            return Err("abandoned".into());
        }
        if let Some(cursor) = cursor {
            let cursor: Value =
                serde_json::from_str(cursor).map_err(|_| "InvalidArguments: cursor")?;
            let id = cursor["snapshot_id"]
                .as_str()
                .ok_or("CursorExpired: missing query snapshot")?;
            // Inside the lock: only the signature, scope and Arc clone.
            let (old_signature, old_scope, original) = {
                let pages = self.pages.lock().map_err(|_| "query page cache poisoned")?;
                let entry = pages
                    .iter()
                    .find(|(entry_id, _)| entry_id == id)
                    .map(|(_, entry)| entry)
                    .ok_or("CursorExpired: query process or snapshot changed")?;
                (entry.signature.clone(), entry.scope, entry.snapshot.clone())
            };
            if old_signature != signature || old_scope != scope {
                return Err("CursorExpired: query changed".into());
            }
            if scope != Scope::Session && current.revision != original.revision {
                return Err("CursorExpired: source changed".into());
            }
            let mut new_by_ref: HashMap<&str, &Record> = HashMap::new();
            for record in &current.records {
                new_by_ref
                    .entry(record.identity.r#ref.as_str())
                    .or_insert(record);
            }
            for old in &original.records {
                let new = new_by_ref
                    .get(old.identity.r#ref.as_str())
                    .ok_or("CursorExpired: selected source disappeared")?;
                if old.identity.object_revision != new.identity.object_revision
                    || old.identity.visibility != new.identity.visibility
                    || old.identity.covered_by != new.identity.covered_by
                    || old.identity.protection_reasons != new.identity.protection_reasons
                {
                    return Err("CursorExpired: selected source changed".into());
                }
            }
            // The inner payload is validated only after the snapshot id
            // and the source revision checks pass, exactly as before the
            // cache redesign: a dead or changed cursor never reaches the
            // argument error, a valid one does.
            let inner: String = cursor["inner"]
                .as_str()
                .ok_or("InvalidArguments: cursor inner")?
                .into();
            Ok(Page {
                snapshot: original,
                inner: Some(inner),
                slot: Slot::Continued { id: id.into() },
            })
        } else {
            Ok(Page {
                snapshot: Arc::new(current),
                inner: None,
                slot: Slot::First { signature, scope },
            })
        }
    }
    #[cfg(test)]
    pub(crate) fn cached_pages(&self) -> usize {
        self.pages.lock().expect("query page cache poisoned").len()
    }
    /// Wraps the page cursor and decides what publication the result
    /// needs. Only a result that really has a next page publishes at all:
    /// single-page queries and final pages never touch the cache. The
    /// wrapped cursor is byte-identical to the previous wire format.
    pub(crate) fn finish_page(
        &self,
        mut result: Value,
        page: &Page,
    ) -> Result<(Value, Option<PagePublish>), String> {
        let Some(inner) = result["next_cursor"].as_str() else {
            return Ok((result, None));
        };
        let inner = inner.to_owned();
        match &page.slot {
            Slot::First { signature, scope } => {
                let id = uuid::Uuid::new_v4().to_string();
                result["next_cursor"] = json!(json!({"snapshot_id":id,"inner":inner}).to_string());
                Ok((
                    result,
                    Some(PagePublish::Insert(
                        id,
                        PageEntry {
                            signature: signature.clone(),
                            scope: *scope,
                            snapshot: page.snapshot.clone(),
                        },
                    )),
                ))
            }
            Slot::Continued { id } => {
                result["next_cursor"] = json!(json!({"snapshot_id":id,"inner":inner}).to_string());
                Ok((result, Some(PagePublish::Touch(id.clone()))))
            }
        }
    }
    /// Applies the publication of one result AFTER every fallible step of
    /// the query completed. Lock-internal work is an O(8) queue operation;
    /// evicted snapshots are dropped after the lock is released.
    pub(crate) fn publish_page(&self, publish: PagePublish) -> Result<(), String> {
        let mut evicted: Vec<(String, PageEntry)> = Vec::new();
        {
            let mut pages = self.pages.lock().map_err(|_| "query page cache poisoned")?;
            match publish {
                PagePublish::Insert(id, entry) => {
                    pages.push_back((id, entry));
                    while pages.len() > PAGE_CACHE_CAPACITY {
                        if let Some(evict) = pages.pop_front() {
                            evicted.push(evict);
                        }
                    }
                }
                PagePublish::Touch(id) => {
                    let Some(position) = pages.iter().position(|(entry_id, _)| entry_id == &id)
                    else {
                        // The entry died between freeze and publish: issuing
                        // a cursor into it would promise a snapshot nobody
                        // can still continue. Refuse instead.
                        return Err("CursorExpired: query process or snapshot changed".into());
                    };
                    let entry = pages.remove(position).expect("position is in range");
                    pages.push_back(entry);
                }
            }
        }
        // Snapshots of evicted pages die outside the lock: their records
        // can be large and the destructor must never block other pages.
        drop(evicted);
        Ok(())
    }
    /// Resolve evidence in the source query scope, never in the memory write
    /// destination. Persisting a local task name would change its meaning when
    /// a global entry is later opened from another project.
    pub(crate) fn normalize_source(
        &self,
        reference: &str,
        current: &super::state::ContextState,
    ) -> Result<String, String> {
        use super::identity::ObjectRef;
        let parsed = ObjectRef::parse(reference)?;
        self.source(reference, current)?;
        let task_id = match parsed {
            ObjectRef::TaskDelivery(id) | ObjectRef::TaskEvent { task_id: id, .. } => id,
            _ => return Ok(reference.to_owned()),
        };
        if !self.multi_source {
            return Ok(format!("project:{}:{reference}", self.project.key));
        }
        let selector = Selector {
            task_ids: Some(vec![task_id]),
            ..Default::default()
        };
        let snapshot =
            self.snapshot_selected(current, Scope::Tasks, &selector, None, None, None)?;
        let suffix = format!(":{reference}");
        let mut matches = snapshot
            .records
            .iter()
            .filter(|record| record.identity.r#ref.ends_with(&suffix));
        let record = matches
            .next()
            .ok_or("UnknownRef: task evidence is unavailable")?;
        if matches.next().is_some() {
            return Err("InvalidArguments: ambiguous task reference; qualify project".into());
        }
        Ok(record.identity.r#ref.clone())
    }

    pub(crate) fn source(
        &self,
        reference: &str,
        current: &super::state::ContextState,
    ) -> Result<crate::memory::SourceText, String> {
        use super::identity::ObjectRef;
        let parsed = ObjectRef::parse(reference)?;
        let (scope, selector, project) = match &parsed {
            ObjectRef::Message(_) => return current.source_text(reference),
            ObjectRef::SessionMessage { session_id, .. } => (
                Scope::ProjectSessions,
                Selector {
                    session_ids: Some(vec![session_id.clone()]),
                    ..Default::default()
                },
                None,
            ),
            ObjectRef::TaskDelivery(id) | ObjectRef::TaskEvent { task_id: id, .. } => (
                Scope::Tasks,
                Selector {
                    task_ids: Some(vec![id.clone()]),
                    ..Default::default()
                },
                None,
            ),
            ObjectRef::ProjectTask { project_id, task } => {
                let id = match task.as_ref() {
                    ObjectRef::TaskDelivery(id) | ObjectRef::TaskEvent { task_id: id, .. } => id,
                    _ => return Err("InvalidArguments: task ref".into()),
                };
                (
                    Scope::Tasks,
                    Selector {
                        task_ids: Some(vec![id.clone()]),
                        ..Default::default()
                    },
                    Some(project_id.as_str()),
                )
            }
            ObjectRef::Memory { .. } | ObjectRef::MemoryWiki { .. } => {
                // Memory objects — entries AND wiki pages — resolve
                // through the precise read alone: the default search
                // projection hides archived entries, invalid entries
                // and digested notes, but an exact reference always
                // opens what is really on disk.
                // A qualified project reference outside the authorized
                // selection is a hard denial — the scan's own
                // ScopeDenied — never a fallback onto the owning
                // project's service, which would read persistent
                // material of a project nobody selected (§3.5).
                let service = match self.memory_for(reference) {
                    Some(service) => service.clone(),
                    None if reference.starts_with("project:") => {
                        return Err("ScopeDenied: project is outside selected scope".into());
                    }
                    None => self.memory.clone(),
                };
                return match service.precise_read(reference).map_err(|e| e.to_string())? {
                    crate::memory::PreciseRead::NotMemory | crate::memory::PreciseRead::Missing => {
                        Err("UnknownRef: source unavailable or ambiguous".into())
                    }
                    crate::memory::PreciseRead::Failed(error) => Err(error.to_string()),
                    crate::memory::PreciseRead::Fresh(object) => {
                        // Source verification stays pure: no
                        // annotation reads — validating a memory_write
                        // must not open wiki metadata or the cited
                        // notes of unrelated pages.
                        let record = memory_object_record(&object, reference.to_owned(), None)?;
                        Ok(crate::memory::SourceText {
                            text: record
                                .parts
                                .iter()
                                .filter(|p| !p.unreadable)
                                .map(|p| p.text.as_str())
                                .collect(),
                            user_input: record.identity.origin == Origin::UserInput,
                        })
                    }
                };
            }
            _ => return Err("UnknownRef: unpublished legacy memory reference".into()),
        };
        let snapshot = self.snapshot_selected(current, scope, &selector, project, None, None)?;
        let matches = snapshot
            .records
            .iter()
            .filter(|r| {
                r.identity.r#ref == reference
                    || (matches!(
                        parsed,
                        ObjectRef::TaskDelivery(_) | ObjectRef::TaskEvent { .. }
                    ) && r.identity.r#ref.ends_with(&format!(":{reference}")))
            })
            .collect::<Vec<_>>();
        if matches.len() != 1 {
            return Err("UnknownRef: source unavailable or ambiguous".into());
        }
        let record = matches[0];
        Ok(crate::memory::SourceText {
            text: record
                .parts
                .iter()
                .filter(|p| !p.unreadable)
                .map(|p| p.text.as_str())
                .collect(),
            user_input: record.identity.origin == Origin::UserInput,
        })
    }
    pub(crate) fn snapshot(
        &self,
        current: &super::state::ContextState,
        scope: Scope,
        selector: &Selector,
        tasks: &WorkTaskStore,
        task_filter: Option<&[String]>,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<Snapshot, String> {
        query::validate_selector(scope, selector)?;
        let directory = self.paths.project_dir(&self.project);
        if directory.exists() {
            let expected = self
                .paths
                .root()
                .canonicalize()
                .map_err(|e| e.to_string())?
                .join("projects")
                .join(&self.project.key);
            if directory.canonicalize().map_err(|e| e.to_string())? != expected {
                return Err("ScopeDenied: project directory redirects outside its identity".into());
            }
        }
        let records = match scope {
            Scope::Session => {
                let key = self
                    .paths
                    .project_dir(&self.project)
                    .join(".current-query-memory-only");
                let epoch = query::digest(&(
                    current.view_revision,
                    current.working_state.revision,
                    current.view.protocol_turns.last(),
                ))?;
                let version = format!("{}|{epoch}", current.messages().len());
                let cached = self
                    .cache
                    .lock()
                    .map_err(|_| "index cache poisoned")?
                    .get(&key)
                    .cloned();
                if let Some((old_version, records)) = &cached
                    && old_version == &version
                {
                    records.clone()
                } else {
                    let incremental = cached
                        .as_ref()
                        .and_then(|(old, _)| old.split_once('|'))
                        .and_then(|(count, old_epoch)| {
                            count.parse::<usize>().ok().filter(|count| {
                                old_epoch == epoch && *count < current.messages().len()
                            })
                        });
                    let records = if let Some(start) = incremental {
                        let mut records = cached.expect("cached incremental source").1;
                        let summaries = records
                            .iter()
                            .filter(|r| r.identity.record_type == "summary")
                            .cloned()
                            .collect::<Vec<_>>();
                        records.retain(|r| r.identity.record_type != "summary");
                        let appended = current.query_records_after("", "session", start)?;
                        for new in &appended {
                            if let Some(call_id) = &new.identity.call_id {
                                for old in records
                                    .iter_mut()
                                    .filter(|old| old.call_ids.contains(call_id))
                                {
                                    old.identity.paired_refs = new.identity.paired_refs.clone();
                                }
                            }
                        }
                        records.extend(appended);
                        records.extend(summaries);
                        records
                    } else {
                        current.query_records("", "session")?
                    };
                    self.cache
                        .lock()
                        .map_err(|_| "index cache poisoned")?
                        .insert(key, (version, records.clone()));
                    records
                }
            }
            Scope::ProjectSessions => {
                let sessions = self.paths.project_dir(&self.project).join("sessions");
                let mut records = Vec::new();
                let entries = match std::fs::read_dir(&sessions) {
                    Ok(entries) => Some(entries),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                    Err(e) => return Err(e.to_string()),
                };
                if let Some(entries) = entries {
                    for entry in entries {
                        // Cooperative checkpoint: between session files,
                        // before another directory's context is loaded.
                        if check_cancel(cancel) {
                            return Err("abandoned".into());
                        }
                        let entry = entry.map_err(|e| e.to_string())?;
                        if !entry.file_type().map_err(|e| e.to_string())?.is_dir() {
                            continue;
                        }
                        let id = entry
                            .file_name()
                            .into_string()
                            .map_err(|_| "invalid session filename")?;
                        if uuid::Uuid::parse_str(&id).is_err() {
                            continue;
                        }
                        if self
                            .historical_sessions
                            .as_ref()
                            .is_some_and(|ids| !ids.contains(&id))
                        {
                            continue;
                        }
                        if selector
                            .session_ids
                            .as_ref()
                            .is_some_and(|ids| !ids.contains(&id))
                        {
                            continue;
                        }
                        let dir = entry.path();
                        let anchor_name = if super::journal::canonical_journal_path(&dir).is_file()
                        {
                            super::journal::JOURNAL_NAME
                        } else {
                            super::journal::LEGACY_NAME
                        };
                        let path = dir.join(anchor_name);
                        let canonical = path.canonicalize().map_err(|e| e.to_string())?;
                        let root = sessions.canonicalize().map_err(|e| e.to_string())?;
                        if canonical.strip_prefix(&root).ok()
                            != Some(Path::new(&id).join(anchor_name).as_path())
                        {
                            return Err("ScopeDenied: session symlink escapes identity".into());
                        }
                        // Inode in the key: an atomically replaced file
                        // (compaction) and an in-place rewrite are both
                        // never served stale.
                        let hash = versioned_file_key(&path)?;
                        let cached = self
                            .cache
                            .lock()
                            .map_err(|_| "index cache poisoned")?
                            .get(&path)
                            .filter(|(version, _)| version == &hash)
                            .map(|(_, records)| records.clone());
                        let source = if let Some(cached) = cached {
                            cached
                        } else {
                            // The load anchor is the canonical context
                            // path regardless of which file the cache key
                            // stat'ed: format detection inside the load
                            // follows the migration truth table.
                            let state = super::journal::load_session(&dir)
                                .map_err(|e| e.to_string())?
                                .state;
                            if versioned_file_key(&path)? != hash {
                                return Err(
                                    "RevisionConflict: session changed while building index".into(),
                                );
                            }
                            let mut source = state.query_records("", "session")?;
                            for record in &mut source {
                                record.identity.r#ref = format!("s{id}/{}", record.identity.r#ref);
                                record.identity.scope = "project_sessions".into();
                                record.identity.visibility = "not_in_current_session".into();
                                for paired in &mut record.identity.paired_refs {
                                    *paired = format!("s{id}/{paired}");
                                }
                                record.identity.covered_by = record
                                    .identity
                                    .covered_by
                                    .as_ref()
                                    .map(|r| format!("s{id}/{r}"));
                            }
                            self.cache
                                .lock()
                                .map_err(|_| "index cache poisoned")?
                                .insert(path, (hash, source.clone()));
                            source
                        };
                        records.extend(source);
                    }
                }
                records
            }
            Scope::Tasks => {
                let mut records = Vec::new();
                let selected_tasks = if let Some(ids) = &selector.task_ids {
                    // Hard selector semantics: missing tasks are an error.
                    ids.iter()
                        .map(|id| {
                            tasks
                                .load(id)
                                .map_err(|e| e.to_string())?
                                .ok_or_else(|| format!("UnknownRef: task {id}"))
                        })
                        .collect::<Result<Vec<_>, String>>()?
                } else if let Some(ids) = task_filter {
                    // Soft filter pushdown: only the filtered ids load at
                    // all. Missing and non-canonical ids never existed for
                    // this query; corrupt records inside the filter fail
                    // the query, corrupt records outside it never surface.
                    let mut deduplicated = Vec::new();
                    let mut repeated = std::collections::HashSet::new();
                    for id in ids {
                        if !repeated.insert(id.as_str()) {
                            continue;
                        }
                        if !crate::protocol::is_valid_task_id(id) {
                            continue;
                        }
                        if let Some(task) = tasks.load(id).map_err(|e| e.to_string())? {
                            deduplicated.push(task);
                        }
                    }
                    deduplicated
                } else {
                    tasks.records().map_err(|e| e.to_string())?
                };
                for task in selected_tasks {
                    // Cooperative checkpoint: between task loads.
                    if check_cancel(cancel) {
                        return Err("abandoned".into());
                    }
                    if selector
                        .task_ids
                        .as_ref()
                        .is_some_and(|ids| !ids.contains(&task.task_id))
                    {
                        continue;
                    }
                    let path = tasks
                        .query_source_path(&task.task_id)
                        .map_err(|e| e.to_string())?;
                    let version = tasks
                        .query_version(&task.task_id)
                        .map_err(|e| e.to_string())?;
                    // Reload inside the version bracket. The initial listing
                    // may precede a concurrent completion; it must not combine
                    // an old delivery with newly appended task events.
                    let task = tasks
                        .load(&task.task_id)
                        .map_err(|e| e.to_string())?
                        .ok_or_else(|| {
                            "RevisionConflict: task disappeared during query".to_owned()
                        })?;
                    let cached = self
                        .cache
                        .lock()
                        .map_err(|_| "task index cache poisoned")?
                        .get(&path)
                        .cloned();
                    let source = if let Some((old, records)) = &cached
                        && old == &version
                    {
                        records.clone()
                    } else {
                        let records = task_records_incremental(
                            &task,
                            tasks,
                            cached
                                .as_ref()
                                .map(|(_, records)| records.as_slice())
                                .unwrap_or(&[]),
                        )?;
                        if tasks
                            .query_version(&task.task_id)
                            .map_err(|e| e.to_string())?
                            != version
                        {
                            return Err(
                                "RevisionConflict: task source changed during index build".into()
                            );
                        }
                        self.cache
                            .lock()
                            .map_err(|_| "task index cache poisoned")?
                            .insert(path, (version.clone(), records.clone()));
                        records
                    };
                    if tasks
                        .query_version(&task.task_id)
                        .map_err(|e| e.to_string())?
                        != version
                    {
                        return Err("RevisionConflict: task source changed during query".into());
                    }
                    records.extend(source);
                }
                records
            }
            Scope::Memory => self.memory_records(selector.memory_scope.as_deref())?,
        };
        let mut warnings = Vec::new();
        if scope == Scope::Memory {
            // The warning scan mirrors the projection exactly: archived
            // legacy directories are never opened — their corruption is
            // a user-facing /memory concern, never the model query's.
            for selected in [MemoryScope::Global, MemoryScope::Project] {
                warnings.extend(
                    self.memory
                        .read_kinds(
                            selected,
                            None,
                            Some(&[
                                crate::memory::Kind::UserRule,
                                crate::memory::Kind::Lesson,
                                crate::memory::Kind::Proposal,
                                crate::memory::Kind::Note,
                            ]),
                        )
                        .map_err(|e| e.to_string())?
                        .warnings,
                );
            }
        }
        // Query envelopes/copies are not changes to the default searchable
        // source. Otherwise recording a search result would expire its cursor.
        let revision = query::digest(
            &records
                .iter()
                .filter(|record| !record.query_activity)
                .map(|record| {
                    (
                        &record.identity.r#ref,
                        &record.identity.object_revision,
                        &record.identity.visibility,
                        &record.identity.covered_by,
                        &record.identity.protection_reasons,
                    )
                })
                .collect::<Vec<_>>(),
        )?;
        Ok(Snapshot {
            revision,
            records,
            warnings,
        })
    }
    fn memory_records(&self, scope: Option<&str>) -> Result<Vec<Record>, String> {
        let mut records = Vec::new();
        for selected in [MemoryScope::Global, MemoryScope::Project] {
            if matches!(
                (scope, selected),
                (Some("global"), MemoryScope::Project) | (Some("project"), MemoryScope::Global)
            ) {
                continue;
            }
            let objects = self
                .memory
                .searchable_objects(selected, None)
                .map_err(|e| e.to_string())?;
            for object in &objects {
                let reference = match object {
                    crate::memory::MemoryObject::Entry(entry) => entry.reference.clone(),
                    crate::memory::MemoryObject::WikiPage(version, index) => {
                        crate::memory::wiki_reference(
                            selected,
                            Some(&self.project.key),
                            &version.pages[*index].slug,
                        )
                    }
                };
                // Search and outline records carry no annotation:
                // their projection is the unchanged scan shape.
                records.push(memory_object_record(object, reference, None)?);
            }
        }
        Ok(records)
    }

    /// Whether an explicit `project_id` argument names a project
    /// inside this service's selection — the owning project in session
    /// mode, the source set in multi-source mode. The check applies to
    /// every read, memory references included.
    pub(crate) fn project_in_selection(&self, project_key: &str) -> bool {
        if self.project.key == project_key {
            return true;
        }
        self.multi_source
            && self
                .sources
                .iter()
                .any(|source| source.project.key == project_key)
    }

    /// The memory service registered for the project a qualified
    /// memory reference names: in multi-source mode the per-project
    /// source, otherwise this service itself. Memory references are
    /// fully qualified (`project:<key>:<id>` or `global:<id>`). The
    /// authorized source set and the internal owner are strictly
    /// distinct (§3.5):
    ///  * a key in the authorized selection (the owner in session
    ///    mode, the source set in multi-source mode) routes to that
    ///    project's own service — EXCEPT the dreaming workspace key,
    ///    whose persisted material is internal infrastructure and
    ///    never user memory, not even for a dream session whose
    ///    owning project IS the workspace;
    ///  * a key outside the selection is `None` — a hard denial at
    ///    the call sites, NEVER a fallback onto the owner's service:
    ///    a fallback would let persistent material of an unselected
    ///    project resolve through the wrong directory.
    fn memory_for<'a>(&'a self, reference: &str) -> Option<&'a MemoryService> {
        if reference.starts_with("global:") {
            return Some(&self.memory);
        }
        let key = reference
            .strip_prefix("project:")?
            .split_once(':')
            .map(|(key, _)| key)?;
        let workspace = crate::memory::dream::dreaming_project(self.paths.root())
            .map(|identity| identity.key)
            .unwrap_or_default();
        if !workspace.is_empty() && key == workspace {
            // Checked BEFORE the owner fast path: the dream session's
            // owning project is the internal workspace itself, and its
            // persisted memory — publish targets, dream-session
            // internals — is infrastructure. The session's own present
            // (its context objects) stays readable through the session
            // scan; qualified memory references into the workspace
            // resolve to nothing.
            return None;
        }
        if self.project.key == key {
            return Some(&self.memory);
        }
        if !self.multi_source {
            return None;
        }
        self.sources
            .iter()
            .find(|source| source.project.key == key)
            .map(|source| &source.memory)
    }

    /// Precise-read freshness: a read_context object target naming one
    /// memory entry replaces the scan-built record with a fresh decode
    /// of the current file bytes — the enumeration cache (keyed by
    /// length+mtime) can serve a stale copy when an external edit
    /// preserves the metadata. The replacement is honest in every
    /// direction: a file that cannot be read or decoded NOW is an
    /// error, not silence over a cache-stale copy; a file missing NOW
    /// removes the stale scan record so the read reports the ordinary
    /// unknown-ref; scan-absent entries are never resurrected, so the
    /// scan's read scope (memory_scope selection, review project set)
    /// decides presence exactly as before. Pagination expiry needs no
    /// extra machinery: the fresh record carries the current content
    /// hash, so a changed document revisions the read's own cursor.
    pub(crate) fn refresh_memory_record(
        &self,
        snapshot: &mut Snapshot,
        reference: &str,
    ) -> Result<bool, String> {
        use crate::memory::PreciseRead;
        // Project refs route to the per-project review service whenever
        // one is registered; everything else (global refs, non-memory
        // shapes, projects outside the selection) goes through this
        // service's own memory — its scope check raises the scan's own
        // ScopeDenied for out-of-selection projects, and NotMemory
        // passes non-memory shapes back to the scan snapshot.
        // Same denial rule as the object source read (§3.5): a
        // qualified reference into an unselected project — the
        // internal dreaming workspace included — is denied, never
        // routed onto the owning project's memory by default.
        let service = match self.memory_for(reference) {
            Some(service) => service,
            None if reference.starts_with("project:") => {
                return Err("ScopeDenied: project is outside selected scope".to_owned());
            }
            None => &self.memory,
        };
        let record = match service.precise_read(reference).map_err(|e| e.to_string())? {
            PreciseRead::NotMemory => return Ok(false),
            PreciseRead::Missing => {
                snapshot
                    .records
                    .retain(|record| record.identity.r#ref != reference);
                return Ok(true);
            }
            PreciseRead::Failed(error) => return Err(error.to_string()),
            PreciseRead::Fresh(object) => {
                // The exact read's annotation loads HERE only: the
                // effective status off the wiki metadata alone (an
                // entry) or the changed source notes (a wiki page).
                // A metadata failure degrades to the honest "待核实"
                // marker — the page or entry itself still reads.
                let annotation = match &*object {
                    crate::memory::MemoryObject::Entry(entry) => {
                        let status = service.effective_status(entry).map_err(|error| {
                            error
                                .message
                                .lines()
                                .next()
                                .unwrap_or("")
                                .chars()
                                .take(200)
                                .collect::<String>()
                        });
                        MemoryAnnotation {
                            status,
                            stale_sources: Vec::new(),
                        }
                    }
                    crate::memory::MemoryObject::WikiPage(version, index) => MemoryAnnotation {
                        status: Ok(crate::memory::EffectiveStatus::Active),
                        stale_sources: service.stale_wiki_sources(reference, version, *index),
                    },
                };
                memory_object_record(&object, reference.to_owned(), Some(&annotation))?
            }
        };
        if let Some(existing) = snapshot
            .records
            .iter_mut()
            .find(|existing| existing.identity.r#ref == reference)
        {
            *existing = record;
        } else {
            // Exact reads bypass the search projection's filtering:
            // archived entries, invalid entries and digested notes are
            // absent from the scan record set BY DESIGN, and an exact
            // reference still opens them — so a fresh decode joins the
            // read's snapshot even when the scan never produced one.
            snapshot.records.push(record);
        }
        Ok(true)
    }
}
fn check_cancel(cancel: Option<&std::sync::atomic::AtomicBool>) -> bool {
    cancel.is_some_and(|cancel| cancel.load(std::sync::atomic::Ordering::Acquire))
}

fn task_records_incremental(
    task: &crate::worker::task::WorkTaskRecord,
    tasks: &WorkTaskStore,
    prior: &[Record],
) -> Result<Vec<Record>, String> {
    let mut raw = serde_json::to_value(task).map_err(|e| e.to_string())?;
    raw["received"] = match tasks.received(&task.task_id) {
        Ok(received) => received,
        Err(error)
            if matches!(
                task.backend(),
                Some(crate::worker::task::BackendState::Antigravity(antigravity)) if antigravity.events_truncated
            ) && !error.to_string().contains("ScopeDenied")
                && !error.to_string().contains("RevisionConflict") =>
        {
            // The worker already marked this task's event persistence
            // truncated; an unreadable received file is one form of that
            // state. The query shows the task incomplete with the read
            // error instead of failing every other task with it.
            serde_json::json!({"read_error": error.to_string()})
        }
        Err(error) => return Err(error.to_string()),
    };
    let mut record = object_record(
        format!("t{}/delivery", task.task_id),
        "tasks",
        "tool_result",
        raw.clone(),
        Origin::ToolOutput,
    )?;
    record.identity.task_id = Some(task.task_id.clone());
    record.identity.timestamp = i64::try_from(task.updated_at_ms)
        .ok()
        .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
        .map(|time| time.to_rfc3339());
    let upstream = raw
        .pointer("/received/native_result/_meta/piAcp/finalTextTruncated")
        .or_else(|| raw.pointer("/received/native_result/_meta/genericAgent/truncated"))
        .and_then(Value::as_bool);
    record.identity.completeness = match upstream {
        Some(true) => "upstream_truncated",
        Some(false) => "complete_received",
        None if matches!(
            task.backend(),
            Some(crate::worker::task::BackendState::Claude(claude))
                if claude.outcome.as_ref().is_some_and(|outcome| outcome.truncated)
        ) =>
        {
            "upstream_truncated"
        }
        None if matches!(
            task.backend(),
            Some(crate::worker::task::BackendState::Claude(claude)) if claude.outcome.is_some()
        ) =>
        {
            "complete_received"
        }
        None if matches!(
            task.backend(),
            Some(crate::worker::task::BackendState::Codex(codex))
                if codex.outcome.as_ref().is_some_and(|outcome| outcome.truncated)
        ) =>
        {
            "upstream_truncated"
        }
        None if matches!(
            task.backend(),
            Some(crate::worker::task::BackendState::Codex(codex)) if codex.outcome.is_some()
        ) =>
        {
            "complete_received"
        }
        None if matches!(
            task.backend(),
            Some(crate::worker::task::BackendState::Antigravity(antigravity))
                if antigravity
                    .outcome
                    .as_ref()
                    .is_some_and(|outcome| outcome.truncated)
                    || antigravity.events_truncated
        ) =>
        {
            "upstream_truncated"
        }
        None if matches!(
            task.backend(),
            Some(crate::worker::task::BackendState::Antigravity(antigravity))
                if antigravity.outcome.is_some()
        ) =>
        {
            "complete_received"
        }
        // The flat record's disjunct omitted grok: records carrying no
        // backend state OR a grok state complete here, exactly as before.
        None if matches!(
            task.backend(),
            None | Some(crate::worker::task::BackendState::Grok(_))
        ) =>
        {
            "complete_received"
        }
        None => "unknown",
    }
    .into();
    let mut records = vec![record];
    for (sequence, event) in tasks
        .query_events(&task.task_id)
        .map_err(|e| e.to_string())?
        .into_iter()
        .enumerate()
    {
        let reference = format!("t{}/events#{}", task.task_id, sequence + 1);
        let mut record = if let Some(record) = prior
            .iter()
            .find(|record| record.identity.r#ref == reference && record.raw == event)
        {
            record.clone()
        } else {
            object_record(reference, "tasks", "task_event", event, Origin::ToolOutput)?
        };
        record.identity.task_id = Some(task.task_id.clone());
        record.identity.timestamp = record.raw["timestamp"]
            .as_str()
            .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
            .map(|time| time.to_rfc3339())
            .or_else(|| {
                record.raw["timestamp_ms"]
                    .as_i64()
                    .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
                    .map(|time| time.to_rfc3339())
            });
        records.push(record);
    }
    Ok(records)
}

/// The annotation only the model's EXACT memory read computes —
/// loaded once in `refresh_memory_record` and never in the scan,
/// search or source-verification paths. `status` is the effective
/// status of an entry (the honest answer of `MemoryService::
/// effective_status`), or the metadata failure's first line when the
/// wiki metadata itself cannot be read; `stale_sources` are the
/// changed source notes of a wiki page.
pub(crate) struct MemoryAnnotation {
    pub status: Result<crate::memory::EffectiveStatus, String>,
    pub stale_sources: Vec<crate::memory::StaleSource>,
}

/// The display line the exact read inserts after an entry's title.
/// The words match the status vocabulary `keeping.md` teaches; every
/// state gets its own honest sentence, and a metadata failure NEVER
/// reads as "active" — it cannot claim to know.
fn status_line(entry: &crate::memory::Entry, annotation: &MemoryAnnotation) -> String {
    match &annotation.status {
        Ok(crate::memory::EffectiveStatus::Active) => {
            if entry.fields.kind == crate::memory::Kind::Note {
                "Status: active, not yet digested by the current wiki".to_owned()
            } else {
                "Status: active".to_owned()
            }
        }
        Ok(crate::memory::EffectiveStatus::Digested {
            current_wiki_version,
        }) => format!("Status: digested (by current wiki v{current_wiki_version:04})"),
        Ok(crate::memory::EffectiveStatus::Invalid) => "Status: invalidated".to_owned(),
        Ok(crate::memory::EffectiveStatus::Archived) => {
            "Status: archived (legacy fact/procedure, read-only)".to_owned()
        }
        Err(error) => {
            format!(
                "Status: unverified (cannot read the wiki metadata, so whether it is digested is unknown: {error})"
            )
        }
    }
}

/// The label of one stale-source change kind in the text line; the
/// raw JSON keeps the typed change words.
fn stale_label(change: &str) -> &'static str {
    match change {
        "deleted" => "deleted",
        "invalidated" => "invalidated",
        "modified" => "modified",
        "unreadable" => "unreadable",
        _ => "check failed",
    }
}

/// The query-record projection of one memory object — the verbatim
/// construction memory's `memory_record`/`wiki_record` ran, moved to
/// the query side now that precise reads and scans hand over domain
/// objects instead. `reference` belongs to the query, never to the
/// object: the scan derives it from the scope and the service's
/// project, the exact read from the input string, and both constructions
/// must produce it identically. `annotation` is `Some` only for the
/// model's exact memory read: it rewrites `/status` to the effective
/// status (never `/content_hash` or `identity.object_revision` — both
/// stay the disk file's hash, the memory_write conflict handshake),
/// inserts the status line into the entry text and reports changed
/// wiki sources. Rewriting `/status` cannot corrupt data even when
/// the model copies it back verbatim: notes reject a written status,
/// rules and lessons cannot be modified, facts/procedures are
/// read-only, and proposals are never digested. The raw JSON is
/// patched BEFORE `object_record` runs because that constructor
/// copies the same JSON into `record.raw`, `part.raw` and
/// `part.decoded` — patching one copy afterwards would split them.
pub(crate) fn memory_object_record(
    object: &crate::memory::MemoryObject,
    reference: String,
    annotation: Option<&MemoryAnnotation>,
) -> Result<Record, String> {
    match object {
        crate::memory::MemoryObject::Entry(entry) => {
            let mut raw = serde_json::to_value(&**entry).map_err(|error| error.to_string())?;
            let mut status_text = None;
            if let Some(annotation) = annotation {
                status_text = Some(status_line(entry, annotation));
                match &annotation.status {
                    Ok(status) => {
                        raw["status"] = json!(status.as_str());
                        if let crate::memory::EffectiveStatus::Digested {
                            current_wiki_version,
                        } = status
                        {
                            // "The CURRENT wiki version digested this
                            // hash" — never the version that first did.
                            raw["wiki_version"] = json!(current_wiki_version);
                        }
                    }
                    Err(error) => {
                        raw["status"] = json!("unknown");
                        raw["status_error"] = json!(error);
                    }
                }
            }
            let mut record =
                object_record(reference, "memory", "memory", raw, Origin::RuntimeData)?;
            let mut text = if entry.fields.kind == crate::memory::Kind::Note {
                format!("{}\n{}", entry.fields.title, entry.fields.body)
            } else {
                format!(
                    "{}\nApplies: {}\nUser rule quote: {}\nBody or explanatory note:\n{}",
                    entry.fields.title,
                    entry.fields.applies.as_deref().unwrap_or(""),
                    entry.fields.quote.as_deref().unwrap_or("n/a"),
                    entry.fields.body
                )
            };
            if let Some(line) = status_text {
                // The status line sits right after the title: it is the
                // first thing a reader of this entry needs to know.
                let newline = text.find('\n').expect("the title line ends");
                text.insert_str(newline + 1, &format!("{line}\n"));
            }
            record.parts[0].text = text;
            record.identity.object_revision = entry.content_hash.clone();
            record.identity.timestamp = Some(entry.updated.clone());
            Ok(record)
        }
        crate::memory::MemoryObject::WikiPage(version, index) => {
            let page = &version.pages[*index];
            let mut raw = json!({
                "ref": reference,
                "kind": "wiki",
                "title": page.header.title,
                "summary": page.header.summary,
                "listed": page.header.listed,
                "sources": page.header.sources,
                "body": page.body,
                "version": version.version,
                "updated": version.publish.published_at,
            });
            if let Some(annotation) = annotation
                && !annotation.stale_sources.is_empty()
            {
                raw["stale_sources"] = json!(
                    annotation
                        .stale_sources
                        .iter()
                        .map(|source| {
                            let mut entry =
                                json!({"ref": source.reference, "change": source.change});
                            if let Some(error) = &source.error {
                                entry["error"] = json!(error);
                            }
                            entry
                        })
                        .collect::<Vec<_>>()
                );
            }
            let mut record =
                object_record(reference, "memory", "memory", raw, Origin::RuntimeData)?;
            let mut text = format!(
                "{}\nSummary: {}\n{}",
                page.header.title, page.header.summary, page.body
            );
            if let Some(annotation) = annotation
                && !annotation.stale_sources.is_empty()
            {
                // At most eight entries named inline; the rest collapse
                // into a count — the page text stays a page, not a
                // database dump.
                let shown: Vec<String> = annotation
                    .stale_sources
                    .iter()
                    .take(8)
                    .map(|source| format!("{} ({})", source.reference, stale_label(source.change)))
                    .collect();
                let mut line = format!(
                    "Sources changed, needs reconsolidation: {}",
                    shown.join(", ")
                );
                if annotation.stale_sources.len() > 8 {
                    line.push_str(&format!(" ({} in total)", annotation.stale_sources.len()));
                }
                // The line lands after the summary, before the body.
                let prefix = format!("{}\nSummary: {}\n", page.header.title, page.header.summary);
                text.insert_str(prefix.len(), &format!("{line}\n"));
            }
            record.parts[0].text = text;
            record.identity.object_revision = page.content_hash.clone();
            record.identity.timestamp = Some(version.publish.published_at.clone());
            Ok(record)
        }
    }
}

pub(crate) fn object_record(
    reference: String,
    scope: &str,
    kind: &str,
    raw: Value,
    origin: Origin,
) -> Result<Record, String> {
    let text = serde_json::to_string_pretty(&raw).map_err(|e| e.to_string())?;
    Ok(Record {
        identity: Identity {
            r#ref: reference,
            scope: scope.into(),
            object_revision: query::digest(&raw)?,
            record_type: kind.into(),
            origin,
            trust_class: "historical_data".into(),
            evidence_status: "unknown".into(),
            tool_name: None,
            call_id: None,
            paired_refs: Vec::new(),
            task_id: None,
            timestamp: None,
            estimated_tokens: super::budget::estimate(&text).map_err(|e| e.to_string())?,
            visibility: "not_in_current_session".into(),
            covered_by: None,
            protection_reasons: Vec::new(),
            completeness: "unknown".into(),
            raw_form: "normalized_json".into(),
        },
        parts: vec![Part {
            text,
            decoded: Some(raw.clone()),
            unreadable: false,
            raw: raw.clone(),
            tool_name: None,
            call_id: None,
        }],
        raw,
        query_activity: false,
        call_ids: Vec::new(),
        tool_names: Vec::new(),
    })
}
impl super::state::ContextState {
    pub(crate) fn query_records(&self, prefix: &str, scope: &str) -> Result<Vec<Record>, String> {
        self.query_records_after(prefix, scope, 0)
    }

    pub(crate) fn query_records_after(
        &self,
        prefix: &str,
        scope: &str,
        start: usize,
    ) -> Result<Vec<Record>, String> {
        let protected = super::policy::protection_reasons(self).map_err(|e| e.to_string())?;
        let pairs = super::message::tool_pair_index(self.messages()).map_err(|e| e.to_string())?;
        let mut records = Vec::new();
        for message in self.messages().iter().skip(start) {
            let reference = self
                .message_ref_for(&message.id)
                .ok_or("UnknownRef: missing message identity")?;
            let covered = self
                .blocks()
                .iter()
                .find(|b| b.active && b.message_ids.contains(&message.id))
                .map(|b| format!("{prefix}{}", b.id));
            let mut paired = Vec::new();
            // EVERY call id of the message resolves to its own tool — a
            // single Tool message legally carries several ToolResults of
            // different tools, and each one must attribute to the
            // ToolUse block carrying ITS OWN call id in the invoking
            // assistant message, never to the first call of the batch.
            let mut call_tools: std::collections::BTreeMap<String, String> =
                std::collections::BTreeMap::new();
            for call_id in message.blocks.iter().filter_map(|block| match block {
                super::CanonicalBlock::ToolUse { call_id, .. }
                | super::CanonicalBlock::ToolResult { call_id, .. } => Some(call_id),
                _ => None,
            }) {
                let Some((call, result)) = pairs.get(call_id) else {
                    continue;
                };
                for id in [call, result].into_iter().flatten() {
                    if let Some(r) = self.message_ref_for(id) {
                        let reference = format!("{prefix}{r}");
                        if !paired.contains(&reference) {
                            paired.push(reference);
                        }
                    }
                }
                if let Some(call) = call
                    && let Some(name) =
                        self.messages()
                            .iter()
                            .find(|m| m.id == *call)
                            .and_then(|m| {
                                m.blocks.iter().find_map(|block| match block {
                                    super::CanonicalBlock::ToolUse {
                                        name,
                                        call_id: use_id,
                                        ..
                                    } if use_id == call_id => Some(name.clone()),
                                    _ => None,
                                })
                            })
                {
                    call_tools.insert(call_id.clone(), name);
                }
            }
            let mut record = query::message_record(
                message,
                format!("{prefix}{reference}"),
                scope,
                covered,
                protected.get(&message.id).cloned().unwrap_or_default(),
                paired,
                &call_tools,
            )?;
            let is_user_original = message.origin == Origin::UserInput
                || (message.origin == Origin::Legacy && message.role == ContextRole::User);
            if is_user_original {
                // Query visibility follows the projection: user originals
                // stay visible only when no active block covers them, or
                // the covering block predates archiving. Blocks of the
                // single-step protocol archive their originals; they stay
                // covered, and the text remains readable by reference.
                let archived = self
                    .blocks()
                    .iter()
                    .find(|b| b.active && b.message_ids.contains(&message.id))
                    .is_some_and(|b| b.archives_user_originals);
                if !archived {
                    record.identity.visibility = "visible".into();
                    record.identity.covered_by = None;
                }
            }
            records.push(record);
        }
        for block in self.blocks().iter().filter(|_| start == 0) {
            let source_refs = block
                .message_ids
                .iter()
                .filter_map(|id| {
                    self.message_ref_for(id)
                        .map(|reference| format!("{prefix}{reference}"))
                })
                .collect::<Vec<_>>();
            let raw = json!({"block_id":block.id,"topic":block.topic,"summary":block.summary,"active":block.active,
            "source_refs": source_refs,
                        });
            let mut record = object_record(
                format!("{prefix}{}", block.id),
                scope,
                "summary",
                raw,
                Origin::RuntimeData,
            )?;
            record.identity.visibility = if block.active { "visible" } else { "covered" }.into();
            records.push(record);
        }
        Ok(records)
    }
}
impl From<String> for ContextError {
    fn from(value: String) -> Self {
        Self::InvalidMessage(value)
    }
}

/// The cache key of one session storage file: path, inode, length and
/// mtime, so an atomically replaced file (compaction) and an in-place
/// rewrite are both never served stale.
fn versioned_file_key(path: &std::path::Path) -> Result<String, String> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(format!(
            "{}:{}:{}:{:?}",
            path.display(),
            metadata.ino(),
            metadata.len(),
            metadata.modified().map_err(|error| error.to_string())?
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(format!("{}:missing", path.display()))
        }
        Err(error) => Err(error.to_string()),
    }
}
