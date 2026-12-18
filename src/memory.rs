//! Editable Markdown knowledge files. No catalog, receipt log, or database.
pub(crate) mod commands;
pub(crate) mod dream;
#[cfg(test)]
pub(crate) mod tests;

use crate::persist::atomic_write;
use crate::project::{ProjectIdentity, RuagentPaths};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Scope {
    Global,
    Project,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    /// Scratch notes — the only knowledge entries still written.
    Note,
    /// Archived legacy kinds: deserialization still accepts them for
    /// reading the old files; writes are denied inside the lock.
    Fact,
    Procedure,
    UserRule,
    Lesson,
    Proposal,
}
impl Kind {
    fn directory(self) -> &'static str {
        match self {
            Self::Note => "notes",
            Self::Fact => "facts",
            Self::Procedure => "procedures",
            Self::UserRule => "user-rules",
            Self::Lesson => "lessons",
            Self::Proposal => "proposals",
        }
    }
    fn prefix(self) -> char {
        match self {
            Self::Note => 'n',
            Self::Fact => 'f',
            Self::Procedure => 'p',
            Self::UserRule => 'u',
            Self::Lesson => 'e',
            Self::Proposal => 'q',
        }
    }
    fn all() -> [Self; 6] {
        [
            Self::Note,
            Self::Fact,
            Self::Procedure,
            Self::UserRule,
            Self::Lesson,
            Self::Proposal,
        ]
    }
    pub(crate) fn user_rule(self) -> bool {
        self == Self::UserRule
    }
    /// Legacy kinds the knowledge layer archived: never written, never
    /// in the default search or the session prefix, still readable by
    /// exact reference.
    pub(crate) fn archived(self) -> bool {
        matches!(self, Self::Fact | Self::Procedure)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    Active,
    Invalid,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Audience {
    Main,
    Worker,
    Both,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EntryDraft {
    pub kind: Kind,
    pub title: String,
    pub applies: Option<String>,
    pub indexed: bool,
    pub status: Status,
    pub sources: Vec<String>,
    pub body: String,
    pub quote: Option<String>,
    pub quote_ref: Option<String>,
    pub why_long_term: Option<String>,
    pub audience: Option<Audience>,
    pub backends: Option<Vec<String>>,
    pub evidence: Option<Vec<String>>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    id: String,
    kind: Kind,
    title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    applies: Option<String>,
    // Legacy header vocabulary: archived fact/procedure files carry it
    // and the global migration reads it; new entries never write it.
    #[serde(default, skip_serializing_if = "is_false")]
    indexed: bool,
    status: Status,
    updated: String,
    sources: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    quote: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    quote_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    why_long_term: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    audience: Option<Audience>,
    #[serde(skip_serializing_if = "Option::is_none")]
    backends: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    evidence: Option<Vec<String>>,
    /// The session that created the entry, written by the runtime alone
    /// — never part of the model's entry draft. Updates and
    /// invalidations preserve the original creator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_session: Option<String>,
}
/// The TOML header of one wiki page file (`versions/vNNNN/pages/<slug>.md`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WikiPageHeader {
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub listed: bool,
    #[serde(default)]
    pub sources: Vec<String>,
}
/// `publish.toml` of one immutable wiki version. `content_version` is a
/// digest over the sorted page bytes; `None` on an empty publication.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PublishToml {
    pub version: u32,
    pub base: Option<u32>,
    pub content_version: Option<String>,
    #[serde(default)]
    pub origin: String,
    #[serde(default)]
    pub run_id: String,
    #[serde(default)]
    pub manifest_revision: u64,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub reviewed_head: Option<ReviewedHead>,
    pub published_at: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReviewedHead {
    #[serde(rename = "ref")]
    pub reference: String,
    pub oid: String,
}
/// Everything the shared wiki commit function needs; `publish_wiki`
/// (dreaming) and `ensure_global_wiki` both go through it, and later
/// dream publishing reuses the exact same disk ceremony.
pub(crate) struct WikiCommit {
    /// Page slug → full file bytes (TOML header + body).
    pub pages: BTreeMap<String, String>,
    /// Cumulative note digestion table `{note_id → hash}`.
    pub consumed: BTreeMap<String, String>,
    /// Base version number, `None` when no CURRENT exists yet.
    pub base: Option<u32>,
    pub origin: String,
    pub run_id: String,
    pub manifest_revision: u64,
    pub summary: String,
    pub reviewed_head: Option<ReviewedHead>,
}
pub(crate) fn valid_wiki_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 64
        && slug
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && slug.as_bytes()[0] != b'-'
}
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Entry {
    pub id: String,
    pub updated: String,
    pub content_hash: String,
    pub reference: String,
    /// ruagent-assigned creator session — never writable through the
    /// entry draft, preserved across updates and invalidations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_session: Option<String>,
    #[serde(flatten)]
    pub fields: EntryDraft,
}
#[derive(Clone, Debug, Default)]
pub(crate) struct MemoryStore {
    pub entries: BTreeMap<String, Entry>,
    pub warnings: Vec<String>,
    /// Typed copy of every per-file load failure, keyed by the entry
    /// file's absolute path. The write path classifies a target file
    /// that failed to load from this — it never parses warning text.
    pub failed: BTreeMap<PathBuf, MemoryError>,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Operation {
    Create,
    Update,
    Invalidate,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WriteRequest {
    pub scope: Scope,
    pub project_id: Option<String>,
    pub op: Operation,
    pub id: Option<String>,
    pub expected_hash: Option<String>,
    pub entry: Option<EntryDraft>,
    pub reason: String,
}
#[derive(Clone, Debug, Serialize)]
pub(crate) struct MemoryError {
    pub error: &'static str,
    pub message: String,
    pub source_committed: bool,
    pub committed_result: Option<Value>,
    /// Extra keys merged into the displayed JSON object. They never
    /// override the four core keys — the model receives one flat object
    /// exactly as `agent.rs` passes the text through.
    #[serde(skip)]
    pub details: Option<serde_json::Map<String, Value>>,
}
impl MemoryError {
    pub(crate) fn new(error: &'static str, message: impl ToString) -> Self {
        Self {
            error,
            message: message.to_string(),
            source_committed: false,
            committed_result: None,
            details: None,
        }
    }
    pub(crate) fn detailed(
        error: &'static str,
        message: impl ToString,
        details: serde_json::Map<String, Value>,
    ) -> Self {
        let mut this = Self::new(error, message);
        this.details = Some(details);
        this
    }
}
impl std::fmt::Display for MemoryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut object = serde_json::Map::new();
        object.insert("error".into(), json!(self.error));
        object.insert("message".into(), json!(self.message));
        object.insert("source_committed".into(), json!(self.source_committed));
        object.insert("committed_result".into(), json!(self.committed_result));
        if let Some(details) = &self.details {
            for (key, value) in details {
                if !matches!(
                    key.as_str(),
                    "error" | "message" | "source_committed" | "committed_result"
                ) {
                    object.insert(key.clone(), value.clone());
                }
            }
        }
        write!(f, "{}", Value::Object(object))
    }
}
impl std::error::Error for MemoryError {}
type Result<T> = std::result::Result<T, MemoryError>;
fn err(message: impl ToString) -> MemoryError {
    MemoryError::new("InvalidArguments", message)
}
fn disk(error: impl ToString) -> MemoryError {
    MemoryError::new("PersistenceFailed", error)
}
/// Rejecting a write whose target is one of the archived legacy kinds
/// (fact/procedure): the files stay on disk for exact reads, but nothing
/// new is written into them.
fn archived_write_error() -> MemoryError {
    MemoryError::new(
        "ScopeDenied",
        "old facts/procedures are archived and read-only; write a note instead",
    )
}
/// One invalid field reported on its own, with the actual value where
/// it carries information — validation errors are split per field so the
/// model never has to parse a combined sentence.
pub(crate) fn invalid_field(field: &str, message: impl ToString, value: Value) -> MemoryError {
    MemoryError::detailed(
        "InvalidArguments",
        message,
        serde_json::Map::from_iter([("field".into(), json!(field)), ("value".into(), value)]),
    )
}
fn details_of(pairs: &[(&str, Value)]) -> serde_json::Map<String, Value> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).into(), value.clone()))
        .collect()
}
/// The typed dispatch for a target file that exists but is not a
/// loadable entry. A read-time conflict means the file changed under
/// the loader; every other failure means the file itself cannot be
/// loaded — the write never degrades either case into a misleading
/// unknown-id or changed-hash report.
/// The typed dispatch for a target file that exists but failed to
/// load — the scan's or the fresh write-path decode's typed error is
/// classified, never flattened into corruption. A read-time conflict
/// means the file changed under the reader (retryable); a persistence
/// failure keeps the operating system's own text as persistence (no
/// corruption wording, no retry advice); everything else is content the
/// file itself cannot parse as.
pub(crate) fn failed_target_error(id: &str, relative: &str, failed: &MemoryError) -> MemoryError {
    let base = details_of(&[
        ("field", json!("id")),
        ("id", json!(id)),
        ("path", json!(relative)),
    ]);
    if failed.error == "Conflict" {
        let mut details = base;
        details.insert("conflict".into(), json!("file_changed_while_reading"));
        return MemoryError::detailed(
            "Conflict",
            "memory file changed while it was being read (likely edited outside ruagent); nothing was written; retry the same request",
            details,
        );
    }
    if failed.error == "PersistenceFailed" {
        let mut details = base;
        details.insert("load_error".into(), json!(failed.to_string()));
        return MemoryError::detailed(
            "PersistenceFailed",
            format!(
                "memory file {relative} cannot be read: {}; nothing was written",
                failed.message
            ),
            details,
        );
    }
    let mut details = base;
    details.insert("load_error".into(), json!(failed.to_string()));
    MemoryError::detailed(
        "ValidationFailed",
        format!(
            "memory file {relative} exists but cannot be loaded: {}; nothing was written; the file must be repaired outside memory_write",
            failed.message
        ),
        details,
    )
}
/// The scope pair every write-path conflict report carries; project_id
/// appears only in project scope and is the key the write actually
/// targeted — never null in project scope.
fn scope_details(scope: Scope, project_id: Option<&str>) -> serde_json::Map<String, Value> {
    let mut details = details_of(&[("scope", json!(scope))]);
    if scope == Scope::Project {
        details.insert("project_id".into(), json!(project_id));
    }
    details
}
impl MemoryService {
    /// The effective project key of one write in this service: the
    /// explicit id or the current project, exactly as `directory` picks
    /// the target.
    fn effective_project<'a>(
        &'a self,
        scope: Scope,
        project_id: Option<&'a str>,
    ) -> Option<&'a str> {
        if scope == Scope::Project {
            Some(project_id.unwrap_or(&self.current_project))
        } else {
            None
        }
    }
}
/// The lock error split: only `WouldBlock` is a held lock — anything
/// else is the operating system's own failure, reported as persistence
/// with its text unchanged and no retry advice.
pub(crate) fn lock_error(
    error: std::fs::TryLockError,
    scope: Scope,
    project_id: Option<&str>,
) -> MemoryError {
    match error {
        std::fs::TryLockError::WouldBlock => MemoryError::detailed(
            "Conflict",
            "another memory write in this scope holds memory.lock; nothing was written; retry the same request unchanged",
            {
                let mut details = scope_details(scope, project_id);
                details.insert("conflict".into(), json!("lock_held"));
                details
            },
        ),
        std::fs::TryLockError::Error(io) => disk(io),
    }
}
pub(crate) fn content_hash(bytes: &[u8]) -> String {
    crate::persist::sha256_hex(bytes)
}

/// The content version of one wiki page set: the SHA-256 over the
/// slug-sorted concatenation of `slug + '\0' + raw page file bytes +
/// '\0'`, `None` for an empty publication. This is the ONE algorithm
/// `commit_wiki_version` declares in publish.toml — extracted so a
/// reader can recompute it from the bytes actually on disk and detect
/// a version directory whose pages no longer match their declaration
/// (a deleted or rewritten page file, a partial restore).
pub(crate) fn wiki_content_version<'a>(
    pages: impl Iterator<Item = (&'a str, &'a [u8])>,
) -> Option<String> {
    let mut sorted: Vec<(&str, &[u8])> = pages.collect();
    if sorted.is_empty() {
        return None;
    }
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    let mut bytes = Vec::new();
    for (slug, body) in sorted {
        bytes.extend_from_slice(slug.as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(body);
        bytes.push(0);
    }
    Some(content_hash(&bytes))
}
type EntryCache = Arc<Mutex<BTreeMap<PathBuf, (u64, std::time::SystemTime, Entry)>>>;
/// The current wiki version cached per scope memory directory — one
/// slot each, replaced when CURRENT moves, never a history of stale
/// versions. Revalidated on publish.toml's length+mtime exactly like
/// the entry scan's cache. The cached `Arc` is shared, never deep
/// copied: version directories are immutable, so the hot paths (the
/// session prefix reads one version on every render) neither re-read
/// nor re-allocate page bodies while CURRENT is unchanged.
type WikiCache = Arc<Mutex<BTreeMap<PathBuf, (u64, std::time::SystemTime, Arc<WikiVersion>)>>>;
#[derive(Clone)]
pub(crate) struct MemoryService {
    root: PathBuf,
    current_project: String,
    projects: BTreeMap<String, PathBuf>,
    /// The session this service writes on behalf of — stamped into
    /// `created_session` of newly created entries. `None` for CLI
    /// services, which create entries without a session.
    session_id: Option<String>,
    cache: EntryCache,
    wiki_cache: WikiCache,
}
impl MemoryService {
    pub(crate) fn new(paths: &RuagentPaths, project: &ProjectIdentity) -> Self {
        Self {
            root: paths.root().to_path_buf(),
            current_project: project.key.clone(),
            projects: BTreeMap::from([(
                project.key.clone(),
                paths.project_dir(project).join("memory"),
            )]),
            session_id: None,
            cache: Default::default(),
            wiki_cache: Default::default(),
        }
    }
    /// The writing session for `created_session` stamps — the runtime
    /// mounts the service with the session id it hosts.
    pub(crate) fn with_session_id(mut self, session_id: &str) -> Self {
        self.session_id = Some(session_id.to_owned());
        self
    }
    /// The multi-project read view (§3.2): reads route to the named
    /// project's own memory directories — the dreaming session's
    /// worker rules come from the SOURCE project through exactly this
    /// service. Writes are possible in principle (the directory set is
    /// the same), but nothing production-facing writes through it.
    pub(crate) fn multi_source(paths: &RuagentPaths, projects: &[ProjectIdentity]) -> Self {
        Self {
            root: paths.root().to_path_buf(),
            current_project: projects.first().map(|p| p.key.clone()).unwrap_or_default(),
            projects: projects
                .iter()
                .map(|p| (p.key.clone(), paths.project_dir(p).join("memory")))
                .collect(),
            session_id: None,
            cache: Default::default(),
            wiki_cache: Default::default(),
        }
    }
    fn directory(&self, scope: Scope, project_id: Option<&str>) -> Result<PathBuf> {
        if scope == Scope::Global {
            if project_id.is_some() {
                return Err(err("global scope requires null project_id"));
            }
            return Ok(self.root.join("memory"));
        }
        let id = project_id.unwrap_or(&self.current_project);
        self.projects
            .get(id)
            .cloned()
            .ok_or_else(|| MemoryError::new("ScopeDenied", "project is outside selected scope"))
    }
    fn reference(&self, scope: Scope, project_id: Option<&str>, id: &str) -> String {
        if scope == Scope::Global {
            format!("global:{id}")
        } else {
            format!(
                "project:{}:{id}",
                project_id.unwrap_or(&self.current_project)
            )
        }
    }
    fn safe(&self, path: &Path) -> Result<()> {
        let relative = path
            .strip_prefix(&self.root)
            .map_err(|_| MemoryError::new("ScopeDenied", "outside data root"))?;
        let mut current = self.root.clone();
        for component in std::iter::once(std::path::Component::CurDir).chain(relative.components())
        {
            if matches!(component, std::path::Component::ParentDir) {
                return Err(err("parent traversal forbidden"));
            }
            current.push(component.as_os_str());
            match fs::symlink_metadata(&current) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(MemoryError::new("ScopeDenied", "symlinked memory source"));
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(disk(e)),
            }
        }
        Ok(())
    }
    fn path(&self, dir: &Path, id: &str) -> Result<PathBuf> {
        let kind = kind_of(id).ok_or_else(|| err("invalid memory ID"))?;
        if id.len() < 5
            || !id[1..].bytes().all(|b| b.is_ascii_digit())
            || id[1..].parse::<u64>().ok().is_none_or(|n| n == 0)
        {
            return Err(err("invalid memory ID"));
        }
        let path = dir.join(kind.directory()).join(format!("{id}.md"));
        self.safe(&path)?;
        Ok(path)
    }
    /// Decode the CURRENT bytes of one entry file into a fully checked
    /// entry — the shared parsing of the scan, used wherever bytes must
    /// not come from the enumeration cache (the write path inside its
    /// lock, precise object reads). No metadata revalidation, no cache:
    /// callers that need those layers opt into them separately.
    fn decode_entry(
        &self,
        scope: Scope,
        project_id: Option<&str>,
        dir: &Path,
        path: &Path,
        bytes: &[u8],
    ) -> Result<Entry> {
        let text = String::from_utf8(bytes.to_vec())
            .map_err(|e| MemoryError::new("ValidationFailed", e.to_string()))?;
        let (header, body) = decode::<Header>(&text)?;
        if path != self.path(dir, &header.id)? {
            return Err(err("file ID/kind mismatch"));
        }
        let Some(kind) = kind_of(&header.id) else {
            return Err(err("file ID/kind mismatch"));
        };
        if header.kind != kind {
            return Err(err("file ID/kind mismatch"));
        }
        let fields = EntryDraft {
            kind: header.kind,
            title: header.title,
            applies: header.applies,
            indexed: header.indexed,
            status: header.status,
            sources: header.sources,
            body,
            quote: header.quote,
            quote_ref: header.quote_ref,
            why_long_term: header.why_long_term,
            audience: header.audience,
            backends: header.backends,
            evidence: header.evidence,
        };
        validate(scope, &fields)?;
        Ok(Entry {
            id: header.id.clone(),
            updated: header.updated,
            content_hash: content_hash(bytes),
            reference: self.reference(scope, project_id, &header.id),
            created_session: header.created_session,
            fields,
        })
    }
    /// The outcome of one precise memory object read: what the current
    /// file bytes mean for the exact reference, honestly. `NotMemory`
    /// is a non-memory reference shape the caller never should have
    /// routed here; `Missing` is absent on disk NOW (the scan record
    /// set's absence stays authoritative — a fresh read never
    /// resurrects a scan-absent entry, this enum's callers only
    /// replace or remove records the scan produced); `Failed` is a
    /// file that exists but cannot be read or decoded NOW — never
    /// degraded into silence, because the scan's enumeration cache
    /// (keyed by length+mtime) can hold a stale good copy of exactly
    /// this file.
    /// Exact-read of one wiki page of the CURRENT version. Page files
    /// are immutable inside their version, so the fresh read never
    /// needs a hash handshake — it either decodes now or fails.
    fn precise_read_wiki(
        &self,
        scope: Scope,
        project: Option<&str>,
        dir: &Path,
        slug: &str,
    ) -> Result<PreciseRead> {
        if !valid_wiki_slug(slug) {
            return Ok(PreciseRead::Missing);
        }
        // The verified metadata read first: corruption of CURRENT,
        // publish.toml, consumed.toml or the version structure is its
        // own error — never a page-level UnknownRef. Only a genuinely
        // absent CURRENT means this reference is missing.
        let Some((number, publish, consumed)) = self.read_wiki_meta(scope, project)? else {
            return Ok(PreciseRead::Missing);
        };
        // Beyond the metadata, the exact read touches ONLY the one
        // requested page — a corrupt unrelated sibling in the same
        // version cannot break it. The pages/ directory itself is
        // structural: missing is corruption, not absence.
        let version_dir = dir
            .join("wiki")
            .join("versions")
            .join(format!("v{number:04}"));
        let pages_dir = version_dir.join("pages");
        self.safe(&pages_dir)?;
        if !pages_dir.is_dir() {
            return Err(err(format!(
                "published wiki version v{number:04} is missing its pages directory"
            )));
        }
        let page_path = pages_dir.join(format!("{slug}.md"));
        self.safe(&page_path)?;
        let bytes = match fs::read(&page_path) {
            Ok(bytes) => bytes,
            // The ONE case Missing is honest: every ancestor verified
            // and only the target slug absent.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(PreciseRead::Missing);
            }
            Err(error) => {
                return Ok(PreciseRead::Failed(disk(format!(
                    "wiki page {} cannot be read: {error}",
                    page_path.display()
                ))));
            }
        };
        let text = String::from_utf8(bytes.clone())
            .map_err(|e| MemoryError::new("ValidationFailed", e.to_string()))?;
        let (header, body) = decode::<WikiPageHeader>(&text)?;
        let page = WikiPage {
            slug: slug.to_owned(),
            header,
            body,
            content_hash: content_hash(&bytes),
        };
        let version = WikiVersion {
            version: number,
            publish,
            consumed,
            actual_content_version: wiki_content_version(std::iter::once((slug, bytes.as_slice()))),
            pages: vec![page],
        };
        let Some(index) = version.pages.iter().position(|page| page.slug == slug) else {
            return Ok(PreciseRead::Missing);
        };
        Ok(PreciseRead::Fresh(Box::new(MemoryObject::WikiPage(
            Arc::new(version),
            index,
        ))))
    }

    pub(crate) fn precise_read(&self, reference: &str) -> Result<PreciseRead> {
        let (scope, project, id) = if let Some(id) = reference.strip_prefix("global:") {
            (Scope::Global, None, id)
        } else if let Some((project, id)) = reference
            .strip_prefix("project:")
            .and_then(|rest| rest.split_once(':'))
        {
            (Scope::Project, Some(project), id)
        } else {
            return Ok(PreciseRead::NotMemory);
        };
        // Scope authorization first: a reference outside this service's
        // selection is the scan's own ScopeDenied — the refusal travels
        // before any byte of the target is read, identical to what the
        // scan reports, and nothing crosses the selection boundary.
        let dir = self.directory(scope, project)?;
        if let Some(slug) = id.strip_prefix("wiki/") {
            return self.precise_read_wiki(scope, project, &dir, slug);
        }
        let path = match self.path(&dir, id) {
            Ok(path) => path,
            // A malformed id shape is the ordinary absent case; path
            // protection failures — symlinks, escapes — are errors
            // every consumer propagates, never a quiet missing.
            Err(error) if error.error == "InvalidArguments" => {
                return Ok(PreciseRead::Missing);
            }
            Err(error) => return Err(error),
        };
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(PreciseRead::Missing);
            }
            Err(error) => {
                return Ok(PreciseRead::Failed(disk(format!(
                    "memory file {} cannot be read: {error}",
                    path.display()
                ))));
            }
        };
        match self.decode_entry(scope, project, &dir, &path, &bytes) {
            Ok(entry) => Ok(PreciseRead::Fresh(Box::new(MemoryObject::Entry(Box::new(
                entry,
            ))))),
            Err(mut error) => {
                // Decode and validation failures are content corruption
                // of a file that EXISTS now: the read reports the real
                // failure instead of falling back to a cache-stale copy.
                if error.error == "PersistenceFailed" {
                    error.message = format!(
                        "memory file {} cannot be read: {}",
                        path.display(),
                        error.message
                    );
                } else {
                    error.message = format!(
                        "memory file {} exists but cannot be loaded: {}",
                        path.display(),
                        error.message
                    );
                }
                Ok(PreciseRead::Failed(error))
            }
        }
    }
    #[cfg(test)]
    /// Test-only visibility into cache population — the cross-project
    /// isolation regression asserts the temporary service never shares
    /// the parent's scan/wiki payload caches.
    pub(crate) fn cache_sizes(&self) -> (usize, usize) {
        let entries = self.cache.lock().map(|cache| cache.len()).unwrap_or(0);
        let wiki = self.wiki_cache.lock().map(|cache| cache.len()).unwrap_or(0);
        (entries, wiki)
    }

    /// User command only: select a project by a fully qualified reference after
    /// verifying its registered identity. Model writes never call this method.
    pub(crate) fn for_user_reference(&self, reference: Option<&str>) -> Result<Self> {
        let Some((project, _)) = reference
            .and_then(|reference| reference.strip_prefix("project:"))
            .and_then(|value| value.split_once(':'))
        else {
            return Ok(self.clone());
        };
        if project.is_empty()
            || !project
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(err("invalid project reference"));
        }
        // Both branches reset the caches: the temporary selection must
        // never pin another project's payloads inside the shared
        // long-lived caches of the session's service.
        if let Some(directory) = self.projects.get(project) {
            let mut selected = self.clone();
            selected.current_project = project.into();
            selected.projects = BTreeMap::from([(project.into(), directory.clone())]);
            selected.cache = Default::default();
            selected.wiki_cache = Default::default();
            return Ok(selected);
        }
        let directory = self.root.join("projects").join(project);
        let metadata = directory.join("project.json");
        self.safe(&metadata)?;
        let identity: ProjectIdentity =
            serde_json::from_slice(&fs::read(metadata).map_err(disk)?).map_err(disk)?;
        if identity.key != project {
            return Err(MemoryError::new("ScopeDenied", "project identity mismatch"));
        }
        let mut selected = self.clone();
        selected.current_project = project.into();
        selected.projects = BTreeMap::from([(project.into(), directory.join("memory"))]);
        selected.cache = Default::default();
        selected.wiki_cache = Default::default();
        Ok(selected)
    }

    /// The kind-filtered scan the hot paths use: the session prefix
    /// needs rules only and the default search never opens archived
    /// fact/procedure files, so neither of them enumerates note,
    /// fact or procedure directories. `None` scans every kind (the
    /// user-facing /memory commands and the write path).
    pub(crate) fn read_kinds(
        &self,
        scope: Scope,
        project_id: Option<&str>,
        kinds: Option<&[Kind]>,
    ) -> Result<MemoryStore> {
        let dir = self.directory(scope, project_id)?;
        self.safe(&dir)?;
        let mut store = MemoryStore::default();
        if dir.join("store.json").exists() {
            store
                .warnings
                .push("旧未发布格式store.json不可用；未转换、未删除".into());
        }
        for legacy in ["preferences", "constraints", "todos"] {
            if dir.join(legacy).exists() {
                store
                    .warnings
                    .push(format!("旧未发布目录{legacy}不可用；未转换、未删除"));
            }
        }
        for kind in kinds
            .map(<[Kind]>::to_vec)
            .unwrap_or_else(|| Kind::all().into())
        {
            let directory = dir.join(kind.directory());
            self.safe(&directory)?;
            let files = match fs::read_dir(&directory) {
                Ok(files) => files,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(disk(e)),
            };
            for file in files {
                let file = file.map_err(disk)?;
                let path = file.path();
                if path.extension().and_then(|s| s.to_str()) != Some("md") {
                    continue;
                }
                let loaded = (|| -> Result<Entry> {
                    self.safe(&path)?;
                    let meta = fs::metadata(&path).map_err(disk)?;
                    let modified = meta.modified().map_err(disk)?;
                    if let Some((_, _, entry)) = self
                        .cache
                        .lock()
                        .map_err(disk)?
                        .get(&path)
                        .filter(|(len, time, _)| *len == meta.len() && *time == modified)
                    {
                        return Ok(entry.clone());
                    }
                    let bytes = fs::read(&path).map_err(disk)?;
                    // Test hook point: a mid-scan deterministic edit
                    // lands between the read and its revalidation.
                    #[cfg(test)]
                    crate::testing::read_hook::fire(&path);
                    let entry = self.decode_entry(scope, project_id, &dir, &path, &bytes)?;
                    let after = fs::metadata(&path).map_err(disk)?;
                    if after.len() != meta.len() || after.modified().map_err(disk)? != modified {
                        return Err(MemoryError::new("Conflict", "file changed while reading"));
                    }
                    self.cache
                        .lock()
                        .map_err(disk)?
                        .insert(path.clone(), (meta.len(), modified, entry.clone()));
                    Ok(entry)
                })();
                match loaded {
                    Ok(entry) => {
                        store.entries.insert(entry.id.clone(), entry);
                    }
                    Err(e) => {
                        store.warnings.push(format!("{}: {e}", path.display()));
                        store.failed.insert(path.clone(), e);
                    }
                }
            }
        }
        Ok(store)
    }
    pub(crate) fn read_project(
        &self,
        scope: Scope,
        project_id: Option<&str>,
    ) -> Result<MemoryStore> {
        self.read_kinds(scope, project_id, None)
    }
    /// The wiki directory of one scope (`<memory>/wiki`); absent or
    /// empty without CURRENT simply means the project has no wiki yet.
    fn wiki_dir(&self, scope: Scope, project_id: Option<&str>) -> Result<PathBuf> {
        Ok(self.directory(scope, project_id)?.join("wiki"))
    }

    /// The current wiki version of one scope, fully decoded: CURRENT's
    /// version number resolves to `versions/vNNNN`, whose publish.toml,
    /// consumed.toml and pages must all decode — a version that does
    /// not decode is a corruption error, never silent absence. `None`
    /// only when there is no CURRENT yet.
    /// The one wiki metadata read every consumer shares (§1.2/§3.3):
    /// CURRENT, publish.toml and consumed.toml of the pointed version,
    /// each segment safe-checked and each failure reported as itself.
    /// Only a genuinely absent CURRENT means "no wiki yet"; a dangling
    /// CURRENT, a symlinked or non-regular metadata file, parse
    /// corruption, a manifest mismatching its directory, or a missing
    /// companion of a published version are errors — never silence,
    /// never an empty wiki, never a page-level UnknownRef.
    pub(crate) fn read_wiki_meta(
        &self,
        scope: Scope,
        project_id: Option<&str>,
    ) -> Result<Option<(u32, PublishToml, BTreeMap<String, String>)>> {
        let dir = self.wiki_dir(scope, project_id)?;
        self.safe(&dir)?;
        let current_path = dir.join("CURRENT");
        self.safe(&current_path)?;
        // Non-regular means corrupt: a directory, a device, anything
        // that is not the plain file the commit ceremony wrote.
        match fs::symlink_metadata(&current_path) {
            Ok(metadata) if !metadata.is_file() => {
                return Err(err("wiki CURRENT is not a regular file"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(disk(error)),
        }
        let current = match fs::read_to_string(&current_path) {
            Ok(text) => text,
            Err(error) => return Err(disk(error)),
        };
        let version: u32 = current
            .trim()
            .strip_prefix('v')
            .and_then(|number| number.parse().ok())
            .ok_or_else(|| err("wiki CURRENT is not a version number"))?;
        let version_dir = dir.join("versions").join(format!("v{version:04}"));
        self.safe(&version_dir)?;
        let publish_path = version_dir.join("publish.toml");
        self.safe(&publish_path)?;
        let publish_text = match fs::read_to_string(&publish_path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(err(format!(
                    "wiki CURRENT points at v{version:04} but that version does not exist"
                )));
            }
            Err(error) => return Err(disk(error)),
        };
        let publish: PublishToml =
            toml::from_str(&publish_text).map_err(|e| err(format!("invalid publish.toml: {e}")))?;
        if publish.version != version {
            return Err(err("publish.toml version does not match its directory"));
        }
        let consumed_path = version_dir.join("consumed.toml");
        self.safe(&consumed_path)?;
        let consumed = match fs::read_to_string(&consumed_path) {
            Ok(text) => {
                toml::from_str(&text).map_err(|e| err(format!("invalid consumed.toml: {e}")))?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(err(format!(
                    "published wiki version v{version:04} is missing consumed.toml"
                )));
            }
            Err(error) => return Err(disk(error)),
        };
        Ok(Some((version, publish, consumed)))
    }

    pub(crate) fn read_wiki(
        &self,
        scope: Scope,
        project_id: Option<&str>,
    ) -> Result<Option<Arc<WikiVersion>>> {
        let Some((version, _, _)) = self.read_wiki_meta(scope, project_id)? else {
            return Ok(None);
        };
        self.read_wiki_version(scope, project_id, version)?
            .ok_or_else(|| {
                err(format!(
                    "wiki CURRENT points at v{version:04} but that version does not exist"
                ))
            })
            .map(Some)
    }

    /// One immutable version directory, whether CURRENT points at it or
    /// not — the base chain of `publish_wiki` reads ancestors this way.
    /// The cached wrapper around `load_wiki_version_uncached`: the one
    /// cache slot per scope wiki directory keeps the hot CURRENT read
    /// cheap, while callers comparing ANCESTOR versions (the wiki
    /// notice's change detail) use the uncached load so an off-chain
    /// lookback never evicts the current slot.
    pub(crate) fn read_wiki_version(
        &self,
        scope: Scope,
        project_id: Option<&str>,
        version: u32,
    ) -> Result<Option<Arc<WikiVersion>>> {
        let dir = self
            .wiki_dir(scope, project_id)?
            .join("versions")
            .join(format!("v{version:04}"));
        self.safe(&dir)?;
        // Cache hit on the immutable version: publish.toml's length and
        // mtime revalidate exactly like the entry scan's cache. A hit
        // means no page body is read again — the version is immutable.
        let publish_path = dir.join("publish.toml");
        // One cache slot per scope wiki directory — CURRENT movement
        // replaces it; the cache never holds stale history.
        let scope_key = dir
            .parent()
            .and_then(Path::parent)
            .unwrap_or(&dir)
            .to_path_buf();
        if let Ok(metadata) = fs::metadata(&publish_path) {
            let modified = metadata.modified().map_err(disk)?;
            let hit = self
                .wiki_cache
                .lock()
                .map_err(disk)?
                .get(&scope_key)
                .filter(|(len, time, cached)| {
                    *len == metadata.len() && *time == modified && cached.version == version
                })
                .map(|(_, _, cached)| cached.clone());
            if let Some(hit) = hit {
                // A hit shares the immutable version — page bodies are
                // neither re-read nor deep copied.
                return Ok(Some(hit));
            }
        }
        let Some(read) = self.load_wiki_version_uncached(scope, project_id, version)? else {
            return Ok(None);
        };
        if let Ok(metadata) = fs::metadata(&publish_path)
            && let Ok(modified) = metadata.modified()
        {
            // Replacing the slot, never accumulating versions.
            let shared = Arc::new(read);
            self.wiki_cache
                .lock()
                .map_err(disk)?
                .insert(scope_key, (metadata.len(), modified, shared.clone()));
            return Ok(Some(shared));
        }
        Ok(Some(Arc::new(read)))
    }

    /// The pure disk half of `read_wiki_version`: decodes one version
    /// directory straight off disk, never probing or filling the
    /// cache slot. The wiki-update detail's ancestor lookback reads
    /// exactly one matched ancestor this way — a lookback that filled
    /// the single slot would evict the hot CURRENT read on every
    /// notice.
    pub(crate) fn load_wiki_version_uncached(
        &self,
        scope: Scope,
        project_id: Option<&str>,
        version: u32,
    ) -> Result<Option<WikiVersion>> {
        let dir = self
            .wiki_dir(scope, project_id)?
            .join("versions")
            .join(format!("v{version:04}"));
        self.safe(&dir)?;
        let publish_path = dir.join("publish.toml");
        self.safe(&publish_path)?;
        let publish_text = match fs::read_to_string(&publish_path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(disk(error)),
        };
        let publish: PublishToml =
            toml::from_str(&publish_text).map_err(|e| err(format!("invalid publish.toml: {e}")))?;
        if publish.version != version {
            return Err(err("publish.toml version does not match its directory"));
        }
        // A published version missing its companion files or directory
        // is corruption — loud, never an empty wiki.
        self.safe(&dir.join("consumed.toml"))?;
        let consumed = match fs::read_to_string(dir.join("consumed.toml")) {
            Ok(text) => {
                toml::from_str(&text).map_err(|e| err(format!("invalid consumed.toml: {e}")))?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(err(format!(
                    "published wiki version v{version:04} is missing consumed.toml"
                )));
            }
            Err(error) => return Err(disk(error)),
        };
        let mut pages = Vec::new();
        // The raw bytes of every page file, kept alongside the decode
        // so the content version can be recomputed from what the disk
        // actually holds — zero extra I/O, the bytes are read anyway.
        let mut raw_pages: Vec<(String, Vec<u8>)> = Vec::new();
        let pages_dir = dir.join("pages");
        let entries = match fs::read_dir(&pages_dir) {
            Ok(entries) => Some(entries),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(err(format!(
                    "published wiki version v{version:04} is missing its pages directory"
                )));
            }
            Err(error) => return Err(disk(error)),
        };
        if let Some(entries) = entries {
            for entry in entries {
                let entry = entry.map_err(disk)?;
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
                    continue;
                }
                let slug = path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .ok_or_else(|| err("wiki page name is not UTF-8"))?
                    .to_owned();
                if !valid_wiki_slug(&slug) {
                    return Err(err(format!("invalid wiki page slug {slug}")));
                }
                self.safe(&path)?;
                let bytes = fs::read(&path).map_err(disk)?;
                let text = String::from_utf8(bytes.clone())
                    .map_err(|e| MemoryError::new("ValidationFailed", e.to_string()))?;
                let (header, body) = decode::<WikiPageHeader>(&text)?;
                raw_pages.push((slug.clone(), bytes.clone()));
                pages.push(WikiPage {
                    slug,
                    header,
                    body,
                    content_hash: content_hash(&bytes),
                });
            }
        }
        pages.sort_by(|a, b| a.slug.cmp(&b.slug));
        let actual_content_version = wiki_content_version(
            raw_pages
                .iter()
                .map(|(slug, bytes)| (slug.as_str(), bytes.as_slice())),
        );
        Ok(Some(WikiVersion {
            version,
            publish,
            consumed,
            pages,
            actual_content_version,
        }))
    }

    /// The lightweight `publish.toml` read of one version directory —
    /// the wiki-update detail walks the base chain with nothing else:
    /// no page bodies, no consumed table, no cache. `None` means the
    /// version directory does not exist; corruption is an error, never
    /// silence.
    pub(crate) fn read_publish_meta(
        &self,
        scope: Scope,
        project_id: Option<&str>,
        version: u32,
    ) -> Result<Option<PublishToml>> {
        let dir = self
            .wiki_dir(scope, project_id)?
            .join("versions")
            .join(format!("v{version:04}"));
        self.safe(&dir)?;
        let publish_path = dir.join("publish.toml");
        self.safe(&publish_path)?;
        let text = match fs::read_to_string(&publish_path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(disk(error)),
        };
        let publish: PublishToml =
            toml::from_str(&text).map_err(|e| err(format!("invalid publish.toml: {e}")))?;
        if publish.version != version {
            return Err(err("publish.toml version does not match its directory"));
        }
        Ok(Some(publish))
    }

    /// The shared commit ceremony every wiki publication performs
    /// (§3.3): caller holds the scope's memory.lock, base was already
    /// verified. Writes `versions/.tmp-<run>/` fully and syncs it,
    /// renames it to the next free `vNNNN` (orphan directories of
    /// crashed publications are skipped), syncs `versions/`, then
    /// atomically replaces CURRENT. Returns the committed publication.
    pub(crate) fn commit_wiki_version(
        &self,
        scope: Scope,
        project_id: Option<&str>,
        commit: &WikiCommit,
    ) -> Result<WikiVersion> {
        let dir = self.wiki_dir(scope, project_id)?;
        self.safe(&dir)?;
        let versions = dir.join("versions");
        fs::create_dir_all(&versions).map_err(disk)?;
        // Number from what is really on disk — including orphans a
        // crashed publication left behind, which are never reused.
        let mut next = 1u32;
        for entry in fs::read_dir(&versions).map_err(disk)? {
            let entry = entry.map_err(disk)?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(number) = name
                .strip_prefix('v')
                .and_then(|number| number.parse::<u32>().ok())
                .filter(|_| entry.file_type().map(|t| t.is_dir()).unwrap_or(false))
            {
                next = next.max(number.saturating_add(1));
            }
        }
        for slug in commit.pages.keys() {
            if !valid_wiki_slug(slug) {
                return Err(err(format!("invalid wiki page slug {slug}")));
            }
        }
        let content_version = wiki_content_version(
            commit
                .pages
                .iter()
                .map(|(slug, body)| (slug.as_str(), body.as_bytes())),
        );
        let publish = PublishToml {
            version: next,
            base: commit.base,
            content_version,
            origin: commit.origin.clone(),
            run_id: commit.run_id.clone(),
            manifest_revision: commit.manifest_revision,
            summary: commit.summary.clone(),
            reviewed_head: commit.reviewed_head.clone(),
            published_at: chrono::Utc::now().to_rfc3339(),
        };
        let temporary = versions.join(format!(".tmp-{}", commit.run_id));
        if temporary.exists() {
            fs::remove_dir_all(&temporary).map_err(disk)?;
        }
        let pages_dir = temporary.join("pages");
        fs::create_dir_all(&pages_dir).map_err(disk)?;
        for (slug, body) in &commit.pages {
            self.safe(&pages_dir)?;
            let path = pages_dir.join(format!("{slug}.md"));
            fs::write(&path, body).map_err(disk)?;
            fs::File::open(&path)
                .and_then(|file| file.sync_all())
                .map_err(disk)?;
        }
        // Both TOML files, the pages/ directory and the version
        // directory itself are fsynced before the rename commits them —
        // a publication is either fully durable or absent.
        let publish_toml = temporary.join("publish.toml");
        fs::write(
            &publish_toml,
            toml::to_string_pretty(&publish).map_err(disk)?,
        )
        .map_err(disk)?;
        fs::File::open(&publish_toml)
            .and_then(|file| file.sync_all())
            .map_err(disk)?;
        let consumed_toml = temporary.join("consumed.toml");
        fs::write(
            &consumed_toml,
            toml::to_string_pretty(&commit.consumed).map_err(disk)?,
        )
        .map_err(disk)?;
        fs::File::open(&consumed_toml)
            .and_then(|file| file.sync_all())
            .map_err(disk)?;
        fs::File::open(&pages_dir)
            .and_then(|file| file.sync_all())
            .map_err(disk)?;
        fs::File::open(&temporary)
            .and_then(|file| file.sync_all())
            .map_err(disk)?;
        let target = versions.join(format!("v{next:04}"));
        fs::rename(&temporary, &target).map_err(disk)?;
        // The version directory landing is NOT the commit boundary
        // (§3.3): until CURRENT moves, the new directory is merely an
        // orphan — failures here are uncommitted, CURRENT unchanged,
        // and a retry simply numbers past the orphan.
        fs::File::open(&versions)
            .and_then(|file| file.sync_all())
            .map_err(disk)?;
        // CURRENT commits atomically into `wiki/` itself; its own
        // atomic_write already syncs that parent directory. The rename
        // of CURRENT is the one commit boundary: the write failing
        // before it is uncommitted, anything after it — including the
        // wiki/ directory sync — is source_committed because the
        // version is already published (§7.3: 沿链认定已发布).
        let current = dir.join("CURRENT");
        self.safe(&current)?;
        crate::persist::atomic_write_commit(&current, &format!("v{next:04}\n")).map_err(
            |failure| {
                let mut error = disk(failure.error);
                error.source_committed = failure.committed;
                error
            },
        )?;
        Ok(WikiVersion {
            version: next,
            publish,
            consumed: commit.consumed.clone(),
            // The bytes just committed ARE the declaration — the
            // in-memory copy recomputes the same digest rather than
            // copying publish.content_version, so both paths (commit
            // and later disk loads) answer the same question the same
            // way.
            actual_content_version: wiki_content_version(
                commit
                    .pages
                    .iter()
                    .map(|(slug, body)| (slug.as_str(), body.as_bytes())),
            ),
            pages: commit
                .pages
                .iter()
                .map(|(slug, body)| {
                    let (header, page_body) = decode::<WikiPageHeader>(body).unwrap_or((
                        WikiPageHeader {
                            title: slug.clone(),
                            summary: String::new(),
                            listed: false,
                            sources: Vec::new(),
                        },
                        body.clone(),
                    ));
                    WikiPage {
                        slug: slug.clone(),
                        header,
                        body: page_body,
                        content_hash: content_hash(body.as_bytes()),
                    }
                })
                .collect(),
        })
    }

    /// The one-time migration of the global development preference
    /// (§1.4): only `global:f0002` seeds the global wiki, exactly once.
    /// An existing CURRENT ends the call immediately; a held lock skips
    /// the attempt (the next mount retries) — every other failure is
    /// reported. Nothing else in global memory is scanned or copied.
    pub(crate) fn ensure_global_wiki(&self) -> Result<()> {
        let dir = self.directory(Scope::Global, None)?;
        // The fast path never touches the write lock, and the probe is
        // the same verified metadata read every consumer uses: a VALID
        // CURRENT means there is nothing to migrate — a corrupt one
        // (dangling, malformed, non-regular, symlinked) propagates its
        // error here already instead of letting the commit create yet
        // another orphan version on every attempt. Only a genuine
        // NotFound means "no wiki yet".
        if self.read_wiki_meta(Scope::Global, None)?.is_some() {
            return Ok(());
        }
        // Skipping on a held lock (WouldBlock) is deliberate: acquiring
        // is exactly the fallible step; every other failure — including
        // a lock path that cannot even be opened — errors out.
        let lock = match self.lock(&dir, Scope::Global, None) {
            Ok(lock) => Some(lock),
            Err(error)
                if error
                    .details
                    .as_ref()
                    .is_some_and(|d| d.get("conflict") == Some(&json!("lock_held"))) =>
            {
                None
            }
            Err(error) => return Err(error),
        };
        let Some(_lock) = lock else { return Ok(()) };
        // Recheck inside the lock — another writer may have migrated
        // between the fast-path check and the acquisition.
        if self.read_wiki_meta(Scope::Global, None)?.is_some() {
            return Ok(());
        }
        let entry = match self.precise_read("global:f0002")? {
            PreciseRead::Fresh(object) => match *object {
                MemoryObject::Entry(entry) => entry,
                // The wiki reference shape never collides with f0002.
                MemoryObject::WikiPage(..) => return Ok(()),
            },
            // Truly absent: nothing to migrate, quietly.
            PreciseRead::Missing | PreciseRead::NotMemory => return Ok(()),
            // A present-but-unloadable f0002 fails loudly upward —
            // corruption is never silently "not there".
            PreciseRead::Failed(error) => return Err(error),
        };
        let raw = serde_json::to_value(&*entry).map_err(disk)?;
        if raw["kind"] != "fact" || raw["status"] != "active" {
            return Ok(());
        }
        let title = raw["title"].as_str().unwrap_or("开发偏好").to_owned();
        let summary = raw["applies"]
            .as_str()
            .unwrap_or("")
            .chars()
            .take(80)
            .collect::<String>();
        let summary = if summary.trim().is_empty() {
            title.chars().take(80).collect::<String>()
        } else {
            summary
        };
        let body = raw["body"].as_str().unwrap_or("").to_owned();
        let listed = raw["indexed"].as_bool().unwrap_or(false);
        let header = WikiPageHeader {
            title,
            summary,
            listed,
            sources: vec!["global:f0002".to_owned()],
        };
        let page = format!(
            "+++\n{}+++\n{}",
            toml::to_string(&header).map_err(disk)?,
            body
        );
        let mut pages = BTreeMap::new();
        pages.insert("f0002".to_owned(), page);
        self.commit_wiki_version(
            Scope::Global,
            None,
            &WikiCommit {
                pages,
                consumed: BTreeMap::new(),
                base: None,
                origin: "migration".to_owned(),
                run_id: "ensure-global-wiki".to_owned(),
                manifest_revision: 0,
                summary: "global 开发偏好初始化".to_owned(),
                reviewed_head: None,
            },
        )?;
        Ok(())
    }

    /// Whether CURRENT or any ancestor along its `base` chain already
    /// carries this run id — the idempotence proof `publish_wiki` checks
    /// first: a publication that committed before its caller saw the
    /// answer must answer the same result on retry, even when later
    /// versions published since (§3.3 step 1).
    pub(crate) fn wiki_run_committed(
        &self,
        scope: Scope,
        project_id: Option<&str>,
        run_id: &str,
    ) -> Result<Option<WikiVersion>> {
        let Some((mut version, _, _)) = self.read_wiki_meta(scope, project_id)? else {
            return Ok(None);
        };
        // The chain is finite: version numbers strictly decrease along
        // `base`. A corrupt ancestor is corruption, loudly — the loop
        // never mistakes it for absence.
        loop {
            let Some(read) = self.read_wiki_version(scope, project_id, version)? else {
                return Err(err(format!(
                    "wiki base chain references v{version:04} but that version does not exist"
                )));
            };
            if read.publish.run_id == run_id {
                return Ok(Some((*read).clone()));
            }
            match read.publish.base {
                Some(base) if base < version => version = base,
                // A self-referencing or forward-pointing base is chain
                // corruption (§3.2): it must surface as an error, not
                // silently read as "the run never committed" — the
                // daemon would otherwise erase the in-flight record of
                // a possibly committed run.
                Some(base) => {
                    return Err(err(format!(
                        "wiki base chain of v{version:04} does not descend (base v{base:04})"
                    )));
                }
                None => return Ok(None),
            }
        }
    }

    /// Everything `publish_wiki` needs decided against the source
    /// project's memory, computed by the caller (offline validation
    /// already read the candidate pages). `base` is the CURRENT version
    /// number the run opened with (`None` on an empty base).
    pub(crate) fn publish_wiki_dream(
        &self,
        project_id: &str,
        input: &DreamPublish,
    ) -> Result<DreamPublishOutcome> {
        // Step 1 of §3.3: already committed answers first — even before
        // validation repeats, a retry of a committed publication never
        // becomes a conflict or a second version.
        if let Some(committed) =
            self.wiki_run_committed(Scope::Project, Some(project_id), &input.run_id)?
        {
            return Ok(DreamPublishOutcome::Committed(committed));
        }
        // consumed ⊆ consume: notes the run never opened with cannot be
        // digested — they belong to a later run's manifest.
        for id in &input.consumed {
            if !input.consume.contains_key(id) {
                return Err(err(format!(
                    "consumed note {id} is not part of this run's manifest"
                )));
            }
        }
        // Sources referencing notes must be inside consume ∪ deps:
        // anything else is an undigested or unknown note the wiki must
        // not silently rely on.
        for source in input.sources.iter().flatten() {
            if let Some((project, id)) = source
                .strip_prefix("project:")
                .and_then(|rest| rest.split_once(':'))
                && project == project_id
                && kind_of(id) == Some(Kind::Note)
                && !input.consume.contains_key(id)
                && !input.deps.contains_key(id)
            {
                return Err(err(format!(
                    "wiki page source {source} references note {id} outside this run's manifest"
                )));
            }
        }
        let dir = self.directory(Scope::Project, Some(project_id))?;
        let lock = match self.lock(&dir, Scope::Project, Some(project_id)) {
            Ok(lock) => lock,
            Err(mut error) => {
                if error.error == "Conflict" {
                    error.message = format!(
                        "{}; publish_wiki shares memory.lock with note writes — retry the same publish unchanged",
                        error.message
                    );
                }
                return Err(error);
            }
        };
        let _lock = lock;
        // Inside the lock: CURRENT must still be the run's base — a
        // concurrent publication since the run opened voids it.
        let current = self.read_wiki_meta(Scope::Project, Some(project_id))?;
        let current_version = current.as_ref().map(|(version, _, _)| *version);
        if current_version != input.base {
            return Err(MemoryError::detailed(
                "Conflict",
                "the wiki moved since this run opened; nothing was published",
                details_of(&[("conflict", json!("base_moved"))]),
            ));
        }
        // Re-read only the notes THIS publish actually relies on (§3.3):
        // every digested note plus the consume/deps notes the candidate
        // pages cite. A note the run neither digests nor references
        // cannot block it; a cited note is re-read because the pages
        // inherit its content.
        let mut needed: std::collections::BTreeSet<String> =
            input.consumed.iter().cloned().collect();
        for source in input.sources.iter().flatten() {
            if let Some((project, id)) = source
                .strip_prefix("project:")
                .and_then(|rest| rest.split_once(':'))
                && project == project_id
                && kind_of(id) == Some(Kind::Note)
                && (input.consume.contains_key(id) || input.deps.contains_key(id))
            {
                needed.insert(id.to_owned());
            }
        }
        let notes_dir = dir.join("notes");
        let mut mismatches: Vec<(String, Vec<u8>)> = Vec::new();
        let mut note_hashes: BTreeMap<String, String> = BTreeMap::new();
        for id in &needed {
            let expected = input
                .consume
                .get(id)
                .or_else(|| input.deps.get(id))
                .ok_or_else(|| err(format!("note {id} is needed but not in the manifest")))?;
            let path = notes_dir.join(format!("{id}.md"));
            self.safe(&path)?;
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Err(err(format!("note {id} of the manifest is missing on disk")));
                }
                Err(error) => return Err(disk(error)),
            };
            let hash = content_hash(&bytes);
            if &hash != expected {
                mismatches.push((id.clone(), bytes));
                continue;
            }
            // A note whose bytes match the manifest must decode as a
            // valid note (§3.3: the same decode rule the scan uses) —
            // corrupted bytes can never be digested into consumed.toml,
            // even when the run's manifest honestly describes them.
            // Drifted bytes take the conflict path instead: the model
            // re-reviews against fresh material, and the corruption is
            // caught only once the hashes agree.
            self.decode_entry(Scope::Project, Some(project_id), &dir, &path, &bytes)?;
            note_hashes.insert(id.clone(), hash);
        }
        if !mismatches.is_empty() {
            return Ok(DreamPublishOutcome::NoteConflict(mismatches));
        }
        // Cumulative digestion: the base table plus every consumed note
        // at the hash the in-lock read just verified.
        let mut consumed = current
            .as_ref()
            .map(|(_, _, table)| table.clone())
            .unwrap_or_default();
        for id in &input.consumed {
            consumed.insert(
                id.clone(),
                note_hashes
                    .get(id)
                    .cloned()
                    .ok_or_else(|| err("consumed note hash missing"))?,
            );
        }
        let version = self.commit_wiki_version(
            Scope::Project,
            Some(project_id),
            &WikiCommit {
                pages: input.pages.clone(),
                consumed,
                base: input.base,
                origin: input.origin.clone(),
                run_id: input.run_id.clone(),
                manifest_revision: input.manifest_revision,
                summary: input.summary.clone(),
                reviewed_head: input.reviewed_head.clone(),
            },
        )?;
        Ok(DreamPublishOutcome::Published(version))
    }

    /// The undigested active notes of one project scope (§1.2): every
    /// note whose current hash differs from the current version's
    /// consumed record — including notes a previous version digested
    /// that were revised or invalidated since. Returns `(id, hash)`
    /// pairs, plus whether the project has any CURRENT wiki at all.
    pub(crate) fn undigested_notes(
        &self,
        project_id: &str,
    ) -> Result<(BTreeMap<String, String>, bool)> {
        let store = self.read_kinds(Scope::Project, Some(project_id), Some(&[Kind::Note]))?;
        let wiki = self.read_wiki(Scope::Project, Some(project_id))?;
        let consumed = wiki
            .as_ref()
            .map(|wiki| wiki.consumed.clone())
            .unwrap_or_default();
        let mut undigested = BTreeMap::new();
        for entry in store.entries.values() {
            if entry.fields.kind != Kind::Note {
                continue;
            }
            let digested = consumed
                .get(&entry.id)
                .is_some_and(|hash| hash == &entry.content_hash);
            if digested {
                continue;
            }
            // §1.2: undigested means a VALID note whose hash moved, or
            // one that WAS digested and was then invalidated or
            // revised. A note that was never digested and is now
            // invalid is withdrawn — it is not material.
            if entry.fields.status != Status::Active && !consumed.contains_key(&entry.id) {
                continue;
            }
            undigested.insert(entry.id.clone(), entry.content_hash.clone());
        }
        Ok((undigested, wiki.is_some()))
    }

    /// Entries matching the default searchable projection of one scope
    /// (§1.3): active rules, lessons, proposals and undigested notes,
    /// plus the current wiki's pages. Archived legacy entries, invalid
    /// entries and digested notes are out — exactly what the model's
    /// search_context sees, exposed as rows for user commands.
    pub(crate) fn search_rows(
        &self,
        scope: Scope,
        project_id: Option<&str>,
    ) -> Result<Vec<MemoryRow>> {
        self.search_rows_warnings(scope, project_id)
            .map(|(rows, _)| rows)
    }

    /// The default searchable projection plus the scan's warnings —
    /// the legacy store.json / legacy-directory notices reach search
    /// exactly like list.
    pub(crate) fn search_rows_warnings(
        &self,
        scope: Scope,
        project_id: Option<&str>,
    ) -> Result<(Vec<MemoryRow>, Vec<String>)> {
        let store = self.read_kinds(
            scope,
            project_id,
            Some(&[Kind::UserRule, Kind::Lesson, Kind::Proposal, Kind::Note]),
        )?;
        let wiki = self.read_wiki(scope, project_id)?;
        let consumed = wiki
            .as_ref()
            .map(|wiki| wiki.consumed.clone())
            .unwrap_or_default();
        let resolved_project = if scope == Scope::Project {
            Some(project_id.unwrap_or(&self.current_project))
        } else {
            None
        };
        let mut rows = Vec::new();
        for entry in store.entries.values() {
            let row = entry_row(entry, &consumed);
            // The default searchable projection, identical to the
            // model's search_context: only effective entries — active
            // rules, lessons and proposals, notes active and
            // undigested (§1.3) — plus the current wiki pages. Invalid
            // entries of every kind, archived legacy kinds and
            // digested notes are out; exact references still open
            // them.
            if row.status != "active" {
                continue;
            }
            rows.push(row);
        }
        if let Some(wiki) = &wiki {
            for page in &wiki.pages {
                rows.push(MemoryRow {
                    reference: wiki_reference(scope, resolved_project, &page.slug),
                    entry_id: None,
                    kind: "wiki".into(),
                    title: page.header.title.clone(),
                    status: "active".into(),
                    updated: wiki.publish.published_at.clone(),
                    body: page.body.clone(),
                    sources: page.header.sources.clone(),
                    revision: page.content_hash.clone(),
                    search_text: page.header.summary.clone(),
                });
            }
        }
        Ok((rows, store.warnings))
    }

    /// The exact read shared by every user-facing show path (§1.3):
    /// the scope is validated FIRST, then the full reference resolves
    /// off the current file bytes alone — no scan of unrelated
    /// directories, so corruption elsewhere cannot break the read. A
    /// bare short id resolves through the scan for the ambiguity check
    /// (one scan, both scopes), and the hit is still read precisely.
    pub(crate) fn read_exact(&self, input: &str, scopes: &[Scope]) -> Result<MemoryRow> {
        self.read_exact_kinds(input, scopes, None)
    }

    /// `read_exact` with the bare-short-id scan narrowed to specific
    /// entry kinds — review decisions resolve rules and proposals only,
    /// so they never depend on the notes directory (or any wiki) at all.
    pub(crate) fn read_exact_kinds(
        &self,
        input: &str,
        scopes: &[Scope],
        kinds: Option<&[Kind]>,
    ) -> Result<MemoryRow> {
        // Scope validation first: a full reference must live in one of
        // the validated scopes, and its project must be inside this
        // service's selection — both before any content is read.
        let qualified_project = input
            .strip_prefix("project:")
            .and_then(|rest| rest.split_once(':'))
            .map(|(key, _)| key);
        let is_full_reference = input.starts_with("global:") || qualified_project.is_some();
        if is_full_reference {
            let reference_scope = if input.starts_with("global:") {
                Scope::Global
            } else {
                Scope::Project
            };
            if !scopes.contains(&reference_scope) {
                return Err(MemoryError::new(
                    "ScopeDenied",
                    "the reference is outside the selected scope",
                ));
            }
        }
        let full = if is_full_reference {
            input.to_owned()
        } else {
            if !crate::memory::valid_memory_id(input) {
                return Err(err("invalid memory ID"));
            }
            // The short-id ambiguity check scans entry ids of the
            // validated scopes; the scan's only job here is resolution.
            let mut matches = Vec::new();
            for scope in scopes {
                for (_, project) in self.scan_projects(*scope) {
                    let store = self.read_kinds(*scope, project, kinds)?;
                    if let Some(entry) = store.entries.get(input) {
                        matches.push(entry.reference.clone());
                    }
                }
            }
            match matches.len() {
                1 => matches.into_iter().next().expect("one match"),
                0 => {
                    return Err(MemoryError::new(
                        "UnknownRef",
                        format!("no memory entry {input} in the selected scope"),
                    ));
                }
                _ => {
                    return Err(err(format!(
                        "memory ID {input} is ambiguous; specify --scope or full ref"
                    )));
                }
            }
        };
        match self.precise_read(&full)? {
            PreciseRead::NotMemory | PreciseRead::Missing => Err(MemoryError::new(
                "UnknownRef",
                format!("no memory entry {input} in the selected scope"),
            )),
            PreciseRead::Failed(error) => Err(error),
            PreciseRead::Fresh(object) => {
                let mut row = MemoryRow::from_object(&object, &full)?;
                // The effective status comes from the same computation
                // the scan rows share — show and list never disagree
                // about one entry, and the check opens only the wiki
                // metadata (never a full page load), so unrelated wiki
                // corruption cannot break the read.
                if let MemoryObject::Entry(entry) = &*object {
                    row.status = self.effective_status(entry)?.as_str().into();
                }
                Ok(row)
            }
        }
    }

    /// The effective status of one entry, resolved off the wiki
    /// metadata alone: only an ACTIVE NOTE even opens the wiki
    /// metadata (§1.2) — every other entry answers from its own bytes
    /// — so a corrupt unrelated wiki page can never break a rule's,
    /// an archived entry's or an invalid note's read, and a note read
    /// never loads page bodies. Wiki metadata corruption itself still
    /// errors exactly as the scan does.
    pub(crate) fn effective_status(&self, entry: &Entry) -> Result<EffectiveStatus> {
        let mut consumed = BTreeMap::new();
        let mut version = None;
        if entry.fields.kind == Kind::Note && entry.fields.status == Status::Active {
            let (scope, project) = if entry.reference.starts_with("global:") {
                (Scope::Global, None)
            } else {
                let project = entry
                    .reference
                    .strip_prefix("project:")
                    .and_then(|rest| rest.split_once(':'))
                    .map(|(key, _)| key);
                (Scope::Project, project)
            };
            if let Some((number, _, table)) = self.read_wiki_meta(scope, project)? {
                consumed = table;
                version = Some(number);
            }
        }
        Ok(effective_status_of(entry, &consumed, version))
    }

    /// The source notes of one wiki page whose state changed since the
    /// page's own version digested or referenced them. `page_ref` is
    /// the ALREADY AUTHORIZED reference the exact read resolved — its
    /// project key decides which notes are in scope (a global page
    /// cites no note sources this check can authorize, so it checks
    /// nothing). Only same-project `project:<key>:<id>` references
    /// with a valid note id are inspected, deduplicated in order;
    /// wiki pages, global entries, task references and malformed ids
    /// are out of scope for this check by design. Detection boundary,
    /// honestly documented: a note the version's consumed table has
    /// no baseline hash for can only be checked for deletion and
    /// invalidation — that covers notes the run's manifest carried in
    /// `consume` without listing them into `consumed` (deps can never
    /// hit this: the dream runner only records deps whose id the
    /// consumed table already carries).
    pub(crate) fn stale_wiki_sources(
        &self,
        page_ref: &str,
        version: &WikiVersion,
        index: usize,
    ) -> Vec<StaleSource> {
        let Some((key, _)) = page_ref
            .strip_prefix("project:")
            .and_then(|rest| rest.split_once(':'))
        else {
            return Vec::new();
        };
        let mut seen = std::collections::BTreeSet::new();
        let mut stale = Vec::new();
        let page = &version.pages[index];
        for source in &page.header.sources {
            let Some((project, id)) = source
                .strip_prefix("project:")
                .and_then(|rest| rest.split_once(':'))
            else {
                continue;
            };
            if project != key
                || !valid_memory_id(id)
                || !id.starts_with(Kind::Note.prefix())
                || !seen.insert(source.clone())
            {
                continue;
            }
            // `precise_read` itself performs the path and symlink
            // protection, so the outer Err — scope denial, escapes,
            // symlinked files — is reported as `error` with its code,
            // never mistaken for an honestly absent file.
            let first_line = |text: &str| {
                text.lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(200)
                    .collect::<String>()
            };
            match self.precise_read(source) {
                Ok(PreciseRead::Missing) | Ok(PreciseRead::NotMemory) => stale.push(StaleSource {
                    reference: source.clone(),
                    change: "deleted",
                    error: None,
                }),
                Ok(PreciseRead::Fresh(object)) => {
                    if let MemoryObject::Entry(entry) = &*object {
                        if entry.fields.status == Status::Invalid {
                            stale.push(StaleSource {
                                reference: source.clone(),
                                change: "invalidated",
                                error: None,
                            });
                        } else if version
                            .consumed
                            .get(&entry.id)
                            .is_some_and(|hash| hash != &entry.content_hash)
                        {
                            stale.push(StaleSource {
                                reference: source.clone(),
                                change: "modified",
                                error: None,
                            });
                        }
                    }
                }
                Ok(PreciseRead::Failed(error)) => stale.push(StaleSource {
                    reference: source.clone(),
                    change: "unreadable",
                    error: Some(first_line(&error.to_string())),
                }),
                Err(error) => stale.push(StaleSource {
                    reference: source.clone(),
                    change: "error",
                    error: Some(format!("{}: {}", error.error, first_line(&error.message))),
                }),
            }
        }
        stale
    }

    /// The (project key) pairs this service scans for one scope —
    /// global is a single unscoped directory, project scope iterates
    /// the registered selection.
    fn scan_projects(&self, scope: Scope) -> Vec<(Scope, Option<&str>)> {
        if scope == Scope::Global {
            vec![(Scope::Global, None)]
        } else {
            self.projects
                .keys()
                .map(|key| (Scope::Project, Some(key.as_str())))
                .collect()
        }
    }

    /// The user-facing row projection of one scope (§1.3): every entry
    /// file (including archived legacy kinds, which user commands still
    /// list) plus the pages of the current wiki version, each row
    /// carrying the shared list shape and — for show — body, sources
    /// and revision. The model-facing default search filters much more;
    /// this projection is complete on purpose.
    pub(crate) fn projection(
        &self,
        scope: Scope,
        project_id: Option<&str>,
    ) -> Result<(Vec<MemoryRow>, Vec<String>)> {
        let store = self.read_project(scope, project_id)?;
        let wiki = self.read_wiki(scope, project_id)?;
        let consumed = wiki
            .as_ref()
            .map(|wiki| wiki.consumed.clone())
            .unwrap_or_default();
        let mut rows = Vec::new();
        for entry in store.entries.values() {
            rows.push(entry_row(entry, &consumed));
        }
        if let Some(wiki) = &wiki {
            let resolved_project = if scope == Scope::Project {
                Some(project_id.unwrap_or(&self.current_project))
            } else {
                None
            };
            for page in &wiki.pages {
                rows.push(MemoryRow {
                    reference: wiki_reference(scope, resolved_project, &page.slug),
                    entry_id: None,
                    kind: "wiki".into(),
                    title: page.header.title.clone(),
                    status: "active".into(),
                    updated: wiki.publish.published_at.clone(),
                    body: page.body.clone(),
                    sources: page.header.sources.clone(),
                    revision: page.content_hash.clone(),
                    search_text: page.header.summary.clone(),
                });
            }
        }
        rows.sort_by(|a, b| a.reference.cmp(&b.reference));
        // Every scan warning reaches the user surface — including the
        // legacy store.json / legacy-directory notices, which are the
        // only place that tells the user their old data was never
        // converted or deleted.
        Ok((rows, store.warnings))
    }

    fn lock(
        &self,
        dir: &Path,
        scope: Scope,
        project_id: Option<&str>,
    ) -> Result<crate::persist::WriteLock> {
        self.safe(dir)?;
        fs::create_dir_all(dir).map_err(disk)?;
        let path = dir.join("memory.lock");
        self.safe(&path)?;
        // The WriteLock guard unlocks explicitly before closing: macOS
        // shares flock file descriptions across fork, so the close-on-
        // drop release alone leaves children forked mid-write holding
        // the lock past the writer's own drop — the next write in this
        // very process then reports a phantom lock_held conflict.
        crate::persist::WriteLock::acquire(&path).map_err(|e| match e {
            // Opening the lock file failing is the operating system's
            // own io failure — the exact disk() mapping the pre-WriteLock
            // implementation gave it — while the acquisition itself keeps
            // the WouldBlock/io split inside lock_error.
            crate::persist::WriteLockError::Open(error) => disk(error),
            crate::persist::WriteLockError::TryLock(error) => lock_error(error, scope, project_id),
        })
    }
    fn allocate(&self, dir: &Path, kind: Kind) -> Result<String> {
        let folder = dir.join(kind.directory());
        self.safe(&folder)?;
        let mut max = 0u64;
        match fs::read_dir(folder) {
            Ok(files) => {
                for file in files {
                    let file = file.map_err(disk)?;
                    let name = file.file_name();
                    let name = name.to_string_lossy();
                    if let Some(number) = name
                        .strip_prefix(kind.prefix())
                        .and_then(|s| s.strip_suffix(".md"))
                        .and_then(|s| s.parse::<u64>().ok())
                    {
                        max = max.max(number);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(disk(e)),
        }
        Ok(format!(
            "{}{:04}",
            kind.prefix(),
            max.checked_add(1).ok_or_else(|| err("ID overflow"))?
        ))
    }
    fn publish(&self, dir: &Path, entry: &Entry) -> Result<()> {
        let path = self.path(dir, &entry.id)?;
        fs::create_dir_all(path.parent().ok_or_else(|| err("missing parent"))?).map_err(disk)?;
        atomic_write(&path, &encode(entry)?).map_err(|e| {
            let mut error = disk(&e);
            error.source_committed = e.to_string().contains("source_committed=true");
            error
        })?;
        self.cache.lock().map_err(disk)?.remove(&path);
        Ok(())
    }
    pub(crate) fn write(
        &self,
        request: WriteRequest,
        source: impl Fn(&str) -> std::result::Result<SourceText, String>,
    ) -> Result<Value> {
        let dir = self.directory(request.scope, request.project_id.as_deref())?;
        let effective_project =
            self.effective_project(request.scope, request.project_id.as_deref());
        let _lock = self.lock(&dir, request.scope, effective_project)?;
        let mut store = self.read_project(request.scope, request.project_id.as_deref())?;
        let mut prior: Option<Entry> = None;
        let (id, mut fields, state) = match request.op {
            Operation::Create => {
                if request.id.is_some() || request.expected_hash.is_some() {
                    return Err(err("create does not accept id/hash"));
                }
                let fields = request.entry.ok_or_else(|| err("entry required"))?;
                if fields.kind == Kind::Lesson {
                    return Err(MemoryError::new(
                        "ScopeDenied",
                        "only user acceptance creates lessons",
                    ));
                }
                // Archived legacy kinds are denied INSIDE the lock, from
                // the entry the write itself carries.
                if fields.kind.archived() {
                    return Err(archived_write_error());
                }
                if fields.kind == Kind::Note && request.scope != Scope::Project {
                    return Err(MemoryError::new(
                        "ScopeDenied",
                        "notes live in project scope only",
                    ));
                }
                (self.allocate(&dir, fields.kind)?, fields, "created")
            }
            Operation::Update | Operation::Invalidate => {
                let id = request.id.ok_or_else(|| err("id required"))?;
                let path = self.path(&dir, &id).map_err(|mut error| {
                    error.details = Some(details_of(&[("field", json!("id"))]));
                    error
                })?;
                let expected = request
                    .expected_hash
                    .as_deref()
                    .ok_or_else(|| err("update/invalidate requires expected_hash"))?;
                let relative = path
                    .strip_prefix(&dir)
                    .map(|relative| relative.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| id.clone());
                // A scan-time read conflict on THIS target means the
                // file moved under the reader moments ago: the write
                // must not proceed on whichever bytes happen to be
                // there now. The retryable conflict report goes out
                // before any content comparison — nothing is written.
                if let Some(failed) = store.failed.get(&path)
                    && failed.error == "Conflict"
                {
                    return Err(failed_target_error(&id, &relative, failed));
                }
                let actual = match fs::read(&path) {
                    Ok(bytes) => bytes,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        let mut details = details_of(&[("field", json!("id")), ("id", json!(id))]);
                        for (key, value) in scope_details(request.scope, effective_project) {
                            details.insert(key, value);
                        }
                        return Err(MemoryError::detailed(
                            "UnknownRef",
                            format!("no memory entry {id} in this scope; nothing was written"),
                            details,
                        ));
                    }
                    Err(error) => return Err(disk(error)),
                };
                let actual_hash = content_hash(&actual);
                // Decode the SAME bytes the hash check compares, inside
                // the lock — an invalidate or an unchanged-comparison
                // never falls back to a stale enumeration-cache copy of
                // the body. A file that fails to decode is classified
                // through the scan's typed failure when it has one,
                // otherwise through the fresh decode error itself.
                let old = match self.decode_entry(
                    request.scope,
                    request.project_id.as_deref(),
                    &dir,
                    &path,
                    &actual,
                ) {
                    Ok(old) => old,
                    Err(fresh) => {
                        let classified = store.failed.get(&path).unwrap_or(&fresh);
                        return Err(failed_target_error(&id, &relative, classified));
                    }
                };
                if expected != actual_hash {
                    let reference =
                        self.reference(request.scope, request.project_id.as_deref(), &id);
                    let mut details = details_of(&[
                        ("field", json!("expected_hash")),
                        ("id", json!(id)),
                        ("ref", json!(reference.clone())),
                        ("conflict", json!("entry_changed")),
                        ("expected_hash", json!(expected)),
                        (
                            "read_with",
                            json!({"tool":"read_context","arguments":{
                                "scope":"memory",
                                "target":{"kind":"object","ref":reference}}}),
                        ),
                    ]);
                    for (key, value) in scope_details(request.scope, effective_project) {
                        details.insert(key, value);
                    }
                    return Err(MemoryError::detailed(
                        "Conflict",
                        format!(
                            "nothing was written; read the entry with read_with — the result shows its text and identity.object_revision (its content_hash); pointer \"/content_hash\" or \"/body\" returns just that field; check your change against the current text, then retry memory_write with id \"{id}\" and expected_hash set to that value. id and ref are different: memory_write takes id, read_context takes ref."
                        ),
                        details,
                    ));
                }
                if old.fields.kind.user_rule() || old.fields.kind == Kind::Lesson {
                    return Err(MemoryError::new(
                        "ScopeDenied",
                        "model cannot modify existing user rules or lessons",
                    ));
                }
                // The kind of the EXISTING entry decides archival: an
                // update or invalidate of an archived fact/procedure is
                // denied inside the lock from the freshly decoded bytes.
                if old.fields.kind.archived() {
                    return Err(archived_write_error());
                }
                if old.fields.kind == Kind::Note && request.scope != Scope::Project {
                    return Err(MemoryError::new(
                        "ScopeDenied",
                        "notes live in project scope only",
                    ));
                }
                let fields = if matches!(request.op, Operation::Invalidate) {
                    if request.entry.is_some() {
                        return Err(err("invalidate accepts no entry"));
                    }
                    let mut fields = old.fields.clone();
                    fields.status = Status::Invalid;
                    fields
                } else {
                    let fields = request.entry.ok_or_else(|| err("update requires entry"))?;
                    if fields.kind != old.fields.kind {
                        return Err(err("cannot change entry kind"));
                    }
                    fields
                };
                prior = Some(old);
                (
                    id,
                    fields,
                    if matches!(request.op, Operation::Invalidate) {
                        "invalidated"
                    } else {
                        "updated"
                    },
                )
            }
        };
        // reason stays mandatory for the rule/proposal vocabulary;
        // notes are quick enough that the write itself is the reason.
        if fields.kind != Kind::Note && request.reason.trim().is_empty() {
            return Err(err("reason is required"));
        }
        validate(request.scope, &fields)?;
        // The in-lock re-verification walks the same per-field, per-index
        // positions the tool boundary normalized: one bad item fails the
        // whole write atomically, and its report carries the field, the
        // index and the underlying resolution's own error class — the
        // value itself is never echoed (it may carry a secret).
        let recheck = |hint: SourceHint,
                       field: &str,
                       index: Option<usize>,
                       reference: &str|
         -> std::result::Result<(), MemoryError> {
            source(reference).map(|_| ()).map_err(|failure| {
                let (code, reason) = split_error_code(&failure);
                source_reference_error(code, field.to_owned(), index, reference, &reason, hint)
            })
        };
        let sources_hint = if fields.kind == Kind::Note {
            SourceHint::NoteSources
        } else {
            SourceHint::MandatorySources
        };
        for (index, reference) in fields.sources.iter().enumerate() {
            recheck(sources_hint, "entry.sources", Some(index), reference)?;
        }
        if let Some(evidence) = fields.evidence.as_ref() {
            let evidence_hint = if matches!(fields.kind, Kind::Proposal | Kind::Lesson) {
                SourceHint::ProposalEvidence
            } else {
                SourceHint::MandatorySources
            };
            for (index, reference) in evidence.iter().enumerate() {
                recheck(evidence_hint, "entry.evidence", Some(index), reference)?;
            }
        }
        if fields.kind.user_rule() {
            let reference = fields
                .quote_ref
                .as_deref()
                .ok_or_else(|| err("quote_ref required"))?;
            let original = source(reference).map_err(|failure| {
                let (code, reason) = split_error_code(&failure);
                source_reference_error(
                    code,
                    "entry.quote_ref".to_owned(),
                    None,
                    reference,
                    &reason,
                    SourceHint::QuoteRef,
                )
            })?;
            let quote = fields
                .quote
                .as_deref()
                .ok_or_else(|| err("quote required"))?;
            if !original.user_input || quote.is_empty() {
                return Err(err("quote requires real user input"));
            }
            let start = original
                .text
                .find(quote)
                .ok_or_else(|| err("quote is not an exact user substring"))?;
            fields.quote = Some(original.text[start..start + quote.len()].to_owned());
        }
        check_secrets(&fields)?;
        // created_session is ruagent's own bookkeeping: creation stamps
        // the writing session, updates and invalidations preserve the
        // original creator — never the draft's content.
        let created_session = if state == "created" {
            self.session_id.clone()
        } else {
            prior.as_ref().and_then(|old| old.created_session.clone())
        };
        let mut entry = Entry {
            id: id.clone(),
            updated: chrono::Utc::now().to_rfc3339(),
            content_hash: String::new(),
            reference: self.reference(request.scope, request.project_id.as_deref(), &id),
            created_session,
            fields,
        };
        entry.content_hash = content_hash(encode(&entry)?.as_bytes());
        let unchanged = prior.as_ref().is_some_and(|old| {
            serde_json::to_value(&old.fields).ok() == serde_json::to_value(&entry.fields).ok()
        });
        store.entries.insert(id.clone(), entry.clone());
        if unchanged {
            entry = prior
                .clone()
                .ok_or_else(|| disk("unchanged entry disappeared"))?;
        }
        let result = json!({"state":if unchanged{"unchanged"}else{state},"id":id,"ref":entry.reference,
            "content_hash": entry.content_hash,
            "proposal_created": if state == "created" && entry.fields.kind == Kind::Proposal {
                Some(json!({"ref":entry.reference,"id":id,"title":entry.fields.title,
                    "audience":entry.fields.audience,"backends":entry.fields.backends,
                    "accept_command":format!("/memory accept {}", entry.reference),
                    "reject_command":format!("/memory reject {}", entry.reference)}))
            } else { None },
            "registration": if entry.fields.kind.user_rule(){
                // The registration-time applicability note joins the
                // receipt exactly when nonempty — mirroring the scan's
                // rule object, so the receipt fold and the next scan
                // produce identical objects and nothing re-notifies.
                let mut registration = json!({
                    "ref": entry.reference,
                    "quote": entry.fields.quote,
                    "scope": request.scope,
                    "project_id": request.project_id,
                    "audience": entry.fields.audience,
                    "revoke_command": format!("/memory revoke {}", entry.reference)});
                if entry.fields.applies.as_deref().is_some_and(|applies| !applies.trim().is_empty()) {
                    registration["applies"] = json!(entry.fields.applies);
                }
                Some(registration)
            }else{None}});
        if !unchanged {
            self.publish(&dir, &entry).map_err(|mut error| {
                if error.source_committed {
                    error.committed_result = Some(result.clone());
                }
                error
            })?;
        }
        // INDEX.md is retired: the knowledge layer indexes nothing and
        // old INDEX.md files are left untouched on disk.
        Ok(result)
    }
    pub(crate) fn revoke(
        &self,
        scope: Scope,
        project_id: Option<&str>,
        id: &str,
    ) -> Result<MemoryRevokeOutcome> {
        let dir = self.directory(scope, project_id)?;
        let _lock = self.lock(&dir, scope, project_id)?;
        // The decision never depends on unrelated notes, archived
        // directories or the wiki: revocation scans exactly the kinds
        // it can act on.
        let mut store =
            self.read_kinds(scope, project_id, Some(&[Kind::UserRule, Kind::Lesson]))?;
        let entry = store
            .entries
            .get_mut(id)
            .ok_or_else(|| MemoryError::new("UnknownRef", id))?;
        if !matches!(entry.fields.kind, Kind::UserRule | Kind::Lesson) {
            return Err(err("revoke requires user_rule or lesson"));
        }
        if entry.fields.status == Status::Invalid {
            return Ok(MemoryRevokeOutcome {
                state: MemoryRevokeState::Unchanged,
                reference: entry.reference.clone(),
            });
        }
        entry.fields.status = Status::Invalid;
        entry.updated = chrono::Utc::now().to_rfc3339();
        let result = MemoryRevokeOutcome {
            state: MemoryRevokeState::Revoked,
            reference: entry.reference.clone(),
        };
        self.publish(&dir, entry)?;
        Ok(result)
    }
    pub(crate) fn decide(
        &self,
        scope: Scope,
        project_id: Option<&str>,
        id: &str,
        accept: bool,
    ) -> Result<MemoryDecideOutcome> {
        let dir = self.directory(scope, project_id)?;
        let _lock = self.lock(&dir, scope, project_id)?;
        // Proposals and lessons only: a decision never depends on
        // unrelated notes, archived directories or the wiki.
        let mut store =
            self.read_kinds(scope, project_id, Some(&[Kind::Lesson, Kind::Proposal]))?;
        let mut proposal = store
            .entries
            .get(id)
            .cloned()
            .ok_or_else(|| MemoryError::new("UnknownRef", id))?;
        if proposal.fields.kind != Kind::Proposal {
            return Err(err("accept/reject requires proposal ID"));
        }
        let prior = store
            .entries
            .values()
            .filter(|e| {
                e.fields.kind == Kind::Lesson && e.fields.sources.contains(&proposal.reference)
            })
            .collect::<Vec<_>>();
        if prior.len() > 1 {
            return Err(MemoryError::new(
                "Conflict",
                "multiple lessons reference proposal",
            ));
        }
        let mut lesson_ref = None;
        if accept {
            if let Some(existing) = prior.first() {
                lesson_ref = Some(existing.reference.clone());
            } else {
                if proposal.fields.status != Status::Active {
                    return Err(err("proposal is no longer active"));
                }
                let new_id = self.allocate(&dir, Kind::Lesson)?;
                let mut fields = proposal.fields.clone();
                fields.kind = Kind::Lesson;
                fields.indexed = false;
                fields.sources.push(proposal.reference.clone());
                check_secrets(&fields)?;
                let lesson = Entry {
                    id: new_id.clone(),
                    updated: chrono::Utc::now().to_rfc3339(),
                    content_hash: String::new(),
                    reference: self.reference(scope, project_id, &new_id),
                    // The accepting session authors the lesson.
                    created_session: self.session_id.clone(),
                    fields,
                };
                self.publish(&dir, &lesson)?;
                lesson_ref = Some(lesson.reference.clone());
                store.entries.insert(new_id, lesson);
            }
        } else if !prior.is_empty() {
            return Err(err("proposal already accepted; edit lesson directly"));
        }
        proposal.fields.status = Status::Invalid;
        if let Some(reference) = &lesson_ref {
            if !proposal.fields.body.contains(reference) {
                proposal
                    .fields
                    .body
                    .push_str(&format!("\n\naccepted_as: {reference}\n"));
            }
        } else if !proposal.fields.body.ends_with("rejected\n") {
            proposal.fields.body.push_str("\n\nrejected\n");
        }
        self.publish(&dir, &proposal).map_err(|mut error| {
            if lesson_ref.is_some() {
                error.source_committed = true;
                error.committed_result = Some(json!({
                    "lesson_ref": lesson_ref,
                    "proposal_ref": proposal.reference,
                    "proposal_status_saved": false}));
            }
            error
        })?;
        store.entries.insert(id.into(), proposal);
        Ok(MemoryDecideOutcome {
            accepted: accept,
            lesson_ref,
            proposal_ref: self.reference(scope, project_id, id),
        })
    }
    /// The live knowledge the session prefix carries: user rules and
    /// accepted lessons plus the wiki table of contents of every scope.
    /// Hot path — the scans are kind-restricted and never enumerate the
    /// notes/facts/procedures directories.
    pub(crate) fn resident(&self) -> Result<Value> {
        self.scan_resident().map(|(resident, _)| resident)
    }

    /// `resident` plus the fully qualified references of rule files
    /// (user-rule/lesson kind directories) that exist but failed to
    /// load. The notification diff needs them: a corrupted rule file
    /// keeps its last notified value instead of reading as a
    /// revocation.
    pub(crate) fn scan_resident(&self) -> Result<(Value, Vec<String>)> {
        let mut wikis = Vec::new();
        let mut rules = Vec::new();
        let mut warnings = Vec::new();
        let mut failed_rule_refs = Vec::new();
        for (scope, id) in std::iter::once((Scope::Global, None)).chain(
            self.projects
                .keys()
                .map(|id| (Scope::Project, Some(id.as_str()))),
        ) {
            let store = self.read_kinds(scope, id, Some(&[Kind::UserRule, Kind::Lesson]))?;
            // Unpublished-layout notices belong to /memory, not every model tail.
            warnings.extend(
                store
                    .warnings
                    .into_iter()
                    .filter(|warning| !warning.starts_with("旧未发布")),
            );
            let scope_name = if scope == Scope::Global {
                "global".to_owned()
            } else {
                format!("project:{}", id.unwrap_or(&self.current_project))
            };
            let dir = self.directory(scope, id)?;
            match self.read_wiki(scope, id) {
                Ok(Some(wiki)) => {
                    let pages: Vec<Value> = wiki
                        .pages
                        .iter()
                        .filter(|page| page.header.listed)
                        .map(|page| {
                            json!({
                                "ref": wiki_reference(scope, id, &page.slug),
                                "slug": page.slug,
                                "line": format!("- [{}]({}) — {}",
                                    page.header.title,
                                    wiki_reference(scope, id, &page.slug),
                                    page.header.summary),
                            })
                        })
                        .collect();
                    wikis.push(json!({
                        "scope": scope,
                        "project_id": id,
                        "scope_name": scope_name,
                        "version": wiki.publish.version,
                        "content_version": wiki.publish.content_version,
                        "entries": pages,
                    }));
                }
                Ok(None) => {
                    wikis.push(json!({
                        "scope": scope,
                        "project_id": id,
                        "scope_name": scope_name,
                        "version": null,
                        "content_version": null,
                        "entries": [],
                    }));
                }
                Err(error) => {
                    warnings.push(format!(
                        "wiki {}: {}",
                        dir.join("wiki").display(),
                        error.message
                    ));
                }
            }
            for entry in store.entries.values().filter(|e| {
                e.fields.status == Status::Active
                    && matches!(e.fields.audience, Some(Audience::Main | Audience::Both))
            }) {
                if entry.fields.kind.user_rule() || entry.fields.kind == Kind::Lesson {
                    let text = if entry.fields.kind.user_rule() {
                        entry.fields.quote.as_deref().unwrap_or("")
                    } else {
                        &entry.fields.body
                    };
                    let mut rule = json!({"ref":entry.reference,"scope":scope_name,"text":text});
                    if entry.fields.kind == Kind::Lesson {
                        rule["applies"] = json!(entry.fields.applies);
                    }
                    // A user rule's registration-time applicability
                    // note travels with the object when it is nonempty
                    // — the frozen-prefix diff and the receipt fold
                    // produce this same key, so a session-registered
                    // rule and its next scan agree exactly.
                    if entry.fields.kind.user_rule()
                        && entry
                            .fields
                            .applies
                            .as_deref()
                            .is_some_and(|applies| !applies.trim().is_empty())
                    {
                        rule["applies"] = json!(entry.fields.applies);
                    }
                    rules.push(rule);
                }
            }
            // Rule files that failed to load: their reference derives
            // from the file name alone, so a corrupted rule is never
            // reported as revoked.
            for path in store.failed.keys() {
                if let Some(stem) = path.file_stem().and_then(|stem| stem.to_str())
                    && valid_memory_id(stem)
                {
                    failed_rule_refs.push(self.reference(scope, id, stem));
                }
            }
        }
        Ok((
            json!({"rules":rules,"wikis":wikis,"warnings":warnings}),
            failed_rule_refs,
        ))
    }
    pub(crate) fn worker_rules(&self, backend: &str) -> Result<String> {
        let mut rules = Vec::new();
        let mut rule_has_applies = false;
        for (scope, id) in std::iter::once((Scope::Global, None)).chain(
            self.projects
                .keys()
                .map(|id| (Scope::Project, Some(id.as_str()))),
        ) {
            let store = self.read_kinds(scope, id, Some(&[Kind::UserRule, Kind::Lesson]))?;
            for entry in store.entries.values().filter(|e| {
                e.fields.status == Status::Active
                    && matches!(e.fields.audience, Some(Audience::Worker | Audience::Both))
            }) {
                let f = &entry.fields;
                if f.kind == Kind::UserRule
                    || (f.kind == Kind::Lesson
                        && f.backends
                            .as_ref()
                            .is_some_and(|b| b.is_empty() || b.iter().any(|b| b == backend)))
                {
                    let scope_name = if scope == Scope::Global {
                        "global".to_owned()
                    } else {
                        format!("project:{}", id.unwrap_or(&self.current_project))
                    };
                    // The registration-time applicability note joins
                    // the header when it is nonempty — for lessons as
                    // it always has, for user rules the same way; the
                    // body stays the developer's verbatim quote alone.
                    let applies = f
                        .applies
                        .as_deref()
                        .filter(|applies| !applies.trim().is_empty());
                    let notes = match (f.kind, applies) {
                        (Kind::Lesson, _) => {
                            format!(" applies={}", f.applies.as_deref().unwrap_or(""))
                        }
                        (Kind::UserRule, Some(applies)) => format!(" applies={applies}"),
                        _ => String::new(),
                    };
                    if f.kind == Kind::UserRule && applies.is_some() {
                        rule_has_applies = true;
                    }
                    rules.push(format!(
                        "[{} scope={scope_name}{notes}]\n{}",
                        entry.reference,
                        if f.kind == Kind::UserRule {
                            f.quote.as_deref().unwrap_or("")
                        } else {
                            &f.body
                        }
                    ));
                }
            }
        }
        let mut output = rules.join("\n");
        // Workers never read keeping.md, so the precedence contract
        // travels with the rules themselves — but only when some rule
        // actually carries an applies note: without one the output is
        // byte-identical to what it always was, and the rules hash of
        // running sessions never moves.
        if rule_has_applies {
            output = format!(
                "(The body under each user rule is the developer's verbatim words and the highest authority; applies is only the scope summarized at registration, and the verbatim words win on any ambiguity.)\n{output}"
            );
        }
        Ok(output)
    }
    /// The default searchable memory objects of one scope: user
    /// rules, lessons, proposals, undigested active notes and the pages
    /// of the current wiki version. Archived facts/procedures, invalid
    /// entries and digested notes never appear here — exact references
    /// still open them through `precise_read`. The objects are domain
    /// values; their query-record projection lives in context.
    pub(crate) fn searchable_objects(
        &self,
        scope: Scope,
        project: Option<&str>,
    ) -> Result<Vec<MemoryObject>> {
        let mut objects = Vec::new();
        // Rules, lessons, proposals and notes only: archived kinds are
        // never in the default search, so their directories never open.
        let store = self.read_kinds(
            scope,
            project,
            Some(&[Kind::UserRule, Kind::Lesson, Kind::Proposal, Kind::Note]),
        )?;
        let wiki = self.read_wiki(scope, project)?;
        let consumed = wiki
            .as_ref()
            .map(|wiki| wiki.consumed.clone())
            .unwrap_or_default();
        for entry in store.entries.values() {
            let f = &entry.fields;
            if f.kind.archived() {
                continue;
            }
            // One rule for every kind (§1.3): only effective entries
            // are searchable — invalid entries of every kind are out,
            // and notes additionally drop out the moment the current
            // wiki version digested their current hash. Exact
            // references still open them through `precise_read`.
            if f.status != Status::Active
                || (f.kind == Kind::Note
                    && consumed
                        .get(&entry.id)
                        .is_some_and(|hash| hash == &entry.content_hash))
            {
                continue;
            }
            objects.push(MemoryObject::Entry(Box::new(entry.clone())));
        }
        if let Some(wiki) = wiki {
            for index in 0..wiki.pages.len() {
                // One shared arc per version: N pages cost N arc clones,
                // never N deep copies of the whole version.
                objects.push(MemoryObject::WikiPage(Arc::clone(&wiki), index));
            }
        }
        Ok(objects)
    }
}
fn kind_of(id: &str) -> Option<Kind> {
    Kind::all().into_iter().find(|k| id.starts_with(k.prefix()))
}

/// The id shape `Store::path` accepts: a memory kind prefix followed by
/// digits with a nonzero numeric part — the single definition shared by
/// the write path's validation and the query compaction carve-out.
pub(crate) fn valid_memory_id(id: &str) -> bool {
    kind_of(id).is_some()
        && id.len() >= 5
        && id[1..].bytes().all(|byte| byte.is_ascii_digit())
        && id[1..].parse::<u64>().ok().is_some_and(|n| n > 0)
}
/// The query record of one entry — the single shape both the scan-based
/// enumeration and precise fresh reads produce.
/// The dreaming publication's inputs, validated offline by the
/// publish tool and decided in-lock here. `pages` are full page file
/// bytes (TOML header + body), `consumed` the note ids the dream claims
/// digested, `consume`/`deps` the manifest's note→hash tables.
pub(crate) struct DreamPublish {
    pub(crate) pages: BTreeMap<String, String>,
    pub(crate) consumed: Vec<String>,
    pub(crate) consume: BTreeMap<String, String>,
    pub(crate) deps: BTreeMap<String, String>,
    pub(crate) sources: Vec<Vec<String>>,
    pub(crate) base: Option<u32>,
    pub(crate) origin: String,
    pub(crate) run_id: String,
    pub(crate) manifest_revision: u64,
    pub(crate) summary: String,
    pub(crate) reviewed_head: Option<ReviewedHead>,
}

#[derive(Debug)]
pub(crate) enum DreamPublishOutcome {
    /// The run id was already on the committed chain — the retried
    /// publish answers the original version.
    Committed(WikiVersion),
    /// A note moved since the manifest was written: `(id, fresh bytes)`
    /// for every mismatching note of consume ∪ deps. Nothing committed.
    NoteConflict(Vec<(String, Vec<u8>)>),
    Published(WikiVersion),
}

/// One wiki page file decoded into its header and body — the validation
/// the publish tool runs offline before the commit ceremony.
pub(crate) fn decode_wiki_page(text: &str) -> Result<(WikiPageHeader, String)> {
    decode::<WikiPageHeader>(text)
}

fn secret_pattern() -> &'static regex::Regex {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    // The token boundaries are ASCII-only `(?-u:\b)`: the default
    // Unicode `\b` treats CJK characters as word characters, so a key
    // written directly against Chinese text (`密钥sk-…`) would sit
    // inside one Unicode "word" and escape detection, while the ASCII
    // boundary still refuses to fire inside an English word
    // (`ask-…` is prose, not a key).
    PATTERN.get_or_init(|| regex::Regex::new(
        r"-----BEGIN (?:RSA |EC |OPENSSH |DSA )?PRIVATE KEY-----|(?i:Authorization:\s*Bearer\s+)[A-Za-z0-9._~+/-]{16,}|(?-u:\b)sk-[A-Za-z0-9_-]{16,}|(?-u:\b)gh[a-z_]*_[A-Za-z0-9]{16,}|(?-u:\b)AKIA[A-Z0-9]{16}(?-u:\b)"
    ).expect("fixed secret pattern"))
}

/// The raw-text variant of the entry secret scan (§3.3): candidate wiki
/// pages are scanned as bytes before any decode, so a page cannot smuggle
/// a secret through a field shape the entry scan never visits.
pub(crate) fn text_has_secret(text: &str) -> bool {
    secret_pattern().is_match(text)
}

/// One source note of a wiki page whose state changed since the page
/// digested or referenced it — reported honestly per note, never
/// silently merged: a deleted note is genuinely absent on disk, an
/// invalidated one carries status invalid, a modified one's hash no
/// longer matches the version's consumed record, `unreadable` is a
/// file that exists but cannot be decoded right now, and `error` is
/// everything else (scope denial, path traversal, a symlinked file)
/// — NEVER collapsed into `deleted`.
#[derive(Clone, Debug)]
pub(crate) struct StaleSource {
    pub reference: String,
    pub change: &'static str,
    /// First line of the underlying error, present only for
    /// `unreadable` and `error`.
    pub error: Option<String>,
}

/// The honest outcome of a precise memory object read, fresh off the
/// current file bytes — see `MemoryService::precise_read`.
pub(crate) enum PreciseRead {
    /// The reference is not a memory object reference at all.
    NotMemory,
    /// No entry file exists on disk for the reference right now.
    Missing,
    /// The file exists but cannot be read or decoded now; the error
    /// carries the failure in the same typed shape memory errors use.
    Failed(MemoryError),
    /// The fully checked decode of the current bytes — boxed: the
    /// record dwarfs every other variant and precise reads are rare.
    Fresh(Box<MemoryObject>),
}
/// One memory object in its domain shape, exactly what the file bytes
/// decode to — entries stay entries, wiki pages stay their version and
/// index. The query-record projection of an object lives in
/// `context::query_service::memory_object_record`; memory itself never
/// knows the query vocabulary.
/// The typed outcome of `MemoryService::revoke`: `unchanged` when the
/// entry already was invalid, `revoked` when this call invalidated it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MemoryRevokeState {
    Unchanged,
    Revoked,
}

/// The typed result of a revocation — the domain fact the wire's
/// `MemoryRevokeResult` and the terminal document both carry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MemoryRevokeOutcome {
    pub(crate) state: MemoryRevokeState,
    pub(crate) reference: String,
}

/// The typed result of a proposal decision: `lesson_ref` is the
/// reference of the lesson an acceptance authored or reused; a
/// rejection never has one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MemoryDecideOutcome {
    pub(crate) accepted: bool,
    pub(crate) lesson_ref: Option<String>,
    pub(crate) proposal_ref: String,
}

#[derive(Clone, Debug)]
pub(crate) enum MemoryObject {
    Entry(Box<Entry>),
    /// The shared, immutable published version plus the page's index —
    /// one enumeration of N pages shares the ONE version arc; nothing
    /// deep-copies the version per page.
    WikiPage(Arc<WikiVersion>, usize),
}
/// The plain text of one read source plus its input marking — owned by
/// memory because the memory write path is its only producer side;
/// context imports it rather than the reverse.
#[derive(Clone, Debug)]
pub(crate) struct SourceText {
    pub text: String,
    pub user_input: bool,
}

/// One wiki page of one published version, decoded.
#[derive(Clone, Debug)]
pub(crate) struct WikiPage {
    pub slug: String,
    pub header: WikiPageHeader,
    pub body: String,
    /// Hash of the exact file bytes — wiki pages are immutable inside
    /// their version, so this doubles as identity.
    pub content_hash: String,
}
/// One published wiki version read off disk.
#[derive(Clone, Debug)]
pub(crate) struct WikiVersion {
    pub version: u32,
    pub publish: PublishToml,
    pub consumed: BTreeMap<String, String>,
    pub pages: Vec<WikiPage>,
    /// The content version recomputed from the page bytes actually
    /// read into `pages` — in memory only, costing no extra disk I/O.
    /// Compared against `publish.content_version` it exposes a version
    /// directory whose pages were deleted or rewritten after
    /// publication. Honest scope note: the digest covers exactly the
    /// pages this struct carries, so a partial view (the single-page
    /// precise read) never matches the declaration even on intact
    /// disk — only full-version consumers may compare the two.
    pub actual_content_version: Option<String>,
}
/// The fully qualified reference of one wiki page, always pointing at
/// the current version.
pub(crate) fn wiki_reference(scope: Scope, project_id: Option<&str>, slug: &str) -> String {
    if scope == Scope::Global {
        format!("global:wiki/{slug}")
    } else {
        format!(
            "project:{}:wiki/{slug}",
            project_id.expect("project wiki references resolve their project first")
        )
    }
}
/// One row of the user-facing projection (§1.3): the list shape is
/// `{ref, kind, title, status, updated}`; `body`, `sources` and
/// `revision` join it on show. `entry_id` is the bare short id of entry
/// files (notes, rules, legacy) — wiki rows have none and match only
/// their full reference.
#[derive(Clone, Debug)]
pub(crate) struct MemoryRow {
    pub reference: String,
    pub entry_id: Option<String>,
    pub kind: String,
    pub title: String,
    pub status: String,
    pub updated: String,
    pub body: String,
    pub sources: Vec<String>,
    pub revision: String,
    /// Extra searchable text — entries carry `applies`/`quote`, wiki
    /// pages their summary. Never serialized onto the wire rows.
    pub search_text: String,
}

impl MemoryRow {
    /// The searchable text of one row (§1.3): title, body and kind
    /// exactly as before, plus the entry's applies/quote or the wiki
    /// page's summary.
    pub(crate) fn matches(&self, needle: &str) -> bool {
        format!(
            "{} {} {} {}",
            self.title, self.body, self.kind, self.search_text
        )
        .to_lowercase()
        .contains(needle)
    }
}
/// The kind vocabulary of projection rows: legacy kinds stay visible
/// under their own names so archived entries remain identifiable.
pub(crate) fn row_kind(kind: Kind) -> &'static str {
    match kind {
        Kind::Note => "note",
        Kind::Fact => "fact",
        Kind::Procedure => "procedure",
        Kind::UserRule => "user_rule",
        Kind::Lesson => "lesson",
        Kind::Proposal => "proposal",
    }
}
/// The honest effective status of one entry — what the exact read
/// reports instead of the disk `status`, which never moves when the
/// wiki digests a note. `Digested` carries the CURRENT wiki version
/// number whose cumulative consumed table records the note's hash:
/// that means "the current wiki digested it", never the version that
/// first digested it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EffectiveStatus {
    Active,
    Digested { current_wiki_version: u32 },
    Invalid,
    Archived,
}
impl EffectiveStatus {
    /// The row-vocabulary words, identical to what `row_status` has
    /// always produced: list rows and the exact read's `/status`
    /// agree because both derive from this one definition.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Digested { .. } => "digested",
            Self::Invalid => "invalid",
            Self::Archived => "archived",
        }
    }
}
/// The pure effective-status computation: archived legacy kinds are
/// always archived, invalid files always invalid, and only an ACTIVE
/// note whose current hash the consumed table holds is digested. The
/// version is the wiki's CURRENT number when it exists — a digested
/// note implies a version on disk, so the `unwrap_or(0)` arm is
/// unreachable in practice and never lies about history: the number
/// is displayed as the CURRENT version only.
pub(crate) fn effective_status_of(
    entry: &Entry,
    consumed: &BTreeMap<String, String>,
    version: Option<u32>,
) -> EffectiveStatus {
    if entry.fields.kind.archived() {
        return EffectiveStatus::Archived;
    }
    if entry.fields.status == Status::Invalid {
        return EffectiveStatus::Invalid;
    }
    if entry.fields.kind == Kind::Note
        && consumed
            .get(&entry.id)
            .is_some_and(|hash| hash == &entry.content_hash)
    {
        return EffectiveStatus::Digested {
            current_wiki_version: version.unwrap_or(0),
        };
    }
    EffectiveStatus::Active
}
fn row_status(entry: &Entry, consumed: &BTreeMap<String, String>) -> &'static str {
    // The version number never enters the row vocabulary, so the scan
    // rows — which only ever know whether a hash is consumed — pass
    // None and keep their exact historical values.
    effective_status_of(entry, consumed, None).as_str()
}
impl MemoryRow {
    /// The projection row of one precisely read object — field values
    /// identical to what the deleted `record_row` derived from the
    /// query record's raw JSON, because that JSON was serialized from
    /// these very fields. Wiki rows keep the scan construction's
    /// shape: `revision` is the page hash, `updated` the publication
    /// time, and the legacy `applies`/`quote` search text is empty —
    /// exactly what the raw-JSON read produced for wiki pages.
    pub(crate) fn from_object(object: &MemoryObject, reference: &str) -> Result<MemoryRow> {
        match object {
            MemoryObject::Entry(entry) => {
                let raw = serde_json::to_value(&**entry).map_err(disk)?;
                let status = if matches!(raw["kind"].as_str(), Some("fact") | Some("procedure")) {
                    "archived"
                } else {
                    match raw["status"].as_str() {
                        Some("invalid") => "invalid",
                        _ => "active",
                    }
                };
                let title = raw["title"]
                    .as_str()
                    .ok_or_else(|| err("memory record has no title"))?
                    .to_owned();
                let body = raw["body"].as_str().unwrap_or("").to_owned();
                let sources = raw["sources"]
                    .as_array()
                    .map(|sources| {
                        sources
                            .iter()
                            .filter_map(|source| source.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let updated = raw["updated"].as_str().unwrap_or("").to_owned();
                let entry_id = reference
                    .rsplit_once(':')
                    .map(|(_, id)| id)
                    .filter(|id| valid_memory_id(id))
                    .map(str::to_owned);
                Ok(MemoryRow {
                    reference: reference.to_owned(),
                    entry_id,
                    kind: raw["kind"].as_str().unwrap_or("").to_owned(),
                    title,
                    status: status.into(),
                    updated,
                    body,
                    sources,
                    revision: entry.content_hash.clone(),
                    search_text: format!(
                        "{} {}",
                        raw["applies"].as_str().unwrap_or(""),
                        raw["quote"].as_str().unwrap_or("")
                    ),
                })
            }
            MemoryObject::WikiPage(version, index) => {
                let page = &version.pages[*index];
                let entry_id = reference
                    .rsplit_once(':')
                    .map(|(_, id)| id)
                    .filter(|id| valid_memory_id(id))
                    .map(str::to_owned);
                Ok(MemoryRow {
                    reference: reference.to_owned(),
                    entry_id,
                    kind: "wiki".into(),
                    title: page.header.title.clone(),
                    status: "active".into(),
                    updated: version.publish.published_at.clone(),
                    body: page.body.clone(),
                    sources: page.header.sources.clone(),
                    revision: page.content_hash.clone(),
                    search_text: String::new(),
                })
            }
        }
    }
}
fn entry_row(entry: &Entry, consumed: &BTreeMap<String, String>) -> MemoryRow {
    MemoryRow {
        reference: entry.reference.clone(),
        entry_id: Some(entry.id.clone()),
        kind: row_kind(entry.fields.kind).into(),
        title: entry.fields.title.clone(),
        status: row_status(entry, consumed).into(),
        updated: entry.updated.clone(),
        body: entry.fields.body.clone(),
        sources: entry.fields.sources.clone(),
        revision: entry.content_hash.clone(),
        search_text: format!(
            "{} {}",
            entry.fields.applies.as_deref().unwrap_or(""),
            entry.fields.quote.as_deref().unwrap_or("")
        ),
    }
}
fn is_false(value: &bool) -> bool {
    !*value
}
/// The first rule/proposal-vocabulary field a note illegally carries,
/// if any — the note field-applicability check on its own. The tool
/// boundary runs this BEFORE any reference resolution so a foreign
/// field's broken content can never mask the real contract violation
/// with a generic malformed-reference error; `validate` keeps it in
/// its own per-field sequence for the locked write path.
pub(crate) fn note_foreign_field(f: &EntryDraft) -> Option<&'static str> {
    if f.kind != Kind::Note {
        return None;
    }
    for (field, present) in [
        ("entry.applies", f.applies.is_some()),
        ("entry.quote", f.quote.is_some()),
        ("entry.quote_ref", f.quote_ref.is_some()),
        ("entry.why_long_term", f.why_long_term.is_some()),
        ("entry.audience", f.audience.is_some()),
        ("entry.backends", f.backends.is_some()),
        ("entry.evidence", f.evidence.is_some()),
    ] {
        if present {
            return Some(field);
        }
    }
    None
}
/// Which reference slot of a draft a source check failed on — the
/// hint text differs per slot, never generic: a note's optional source
/// may simply be dropped, the mandatory rule/proposal references may
/// only be replaced, and the quote must cite the developer's own
/// message, nothing else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SourceHint {
    /// `entry.sources[i]` of a note: the whole list is optional.
    NoteSources,
    /// `entry.sources[i]` of a user_rule or proposal: the list must
    /// stay nonempty.
    MandatorySources,
    /// `entry.evidence[i]` of a proposal: nonempty, never droppable.
    ProposalEvidence,
    /// `entry.quote_ref` of a user_rule: the developer's own words.
    QuoteRef,
}
/// Splits one resolution error string into its stable code and the
/// remainder. The recognized set is exactly the code prefixes this
/// codebase already writes ("Code: message") plus the `error` key of a
/// `MemoryError` JSON object — anything else is honestly labelled
/// ExecutionFailed with the original text kept verbatim, never
/// reclassified by guessing natural language.
pub(crate) fn split_error_code(text: &str) -> (&'static str, String) {
    /// The fixed vocabulary the codebase's own resolution errors use:
    /// the "Code: message" prefix convention plus the typed error key
    /// of a MemoryError JSON object.
    const PREFIXED: &[&str] = &[
        "InvalidArguments",
        "ScopeDenied",
        "UnknownRef",
        "RevisionConflict",
        "CursorExpired",
        "ValidationFailed",
        "PersistenceFailed",
    ];
    if let Ok(value) = serde_json::from_str::<Value>(text)
        && let Some(code) = value.get("error").and_then(Value::as_str)
    {
        for known in PREFIXED {
            if code == *known {
                let reason = value
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or(text)
                    .to_owned();
                return (known, reason);
            }
        }
    }
    // ContextError's Display prefixes reach here whenever a layer
    // flattened the typed error into text — the query service is one
    // such layer. Storage-layer failures of a source are the memory
    // vocabulary's own classes: unreadable bytes are PersistenceFailed,
    // undecodable content is ValidationFailed (exactly the memory
    // layer's mapping of its own persistence failures), and the
    // invalid-message prefix is presentation around an inner text that
    // may itself carry a "Code: " prefix, so it recurses.
    for (boilerplate, code) in [
        ("context persistence failed: ", "PersistenceFailed"),
        ("context serialization failed: ", "ValidationFailed"),
    ] {
        if text.starts_with(boilerplate) {
            return (code, text.to_owned());
        }
    }
    if let Some(inner) = text.strip_prefix("invalid context message: ") {
        return split_error_code(inner);
    }
    for known in PREFIXED {
        if text.starts_with(&format!("{known}: ")) {
            // The reason keeps the original line VERBATIM — prefix
            // included — exactly as the resolution reported it.
            return (known, text.to_owned());
        }
    }
    ("ExecutionFailed", text.to_owned())
}
/// One reference-slot failure of memory_write, with the error class of
/// the underlying resolution preserved. The offending value itself is
/// NEVER echoed: the secret scan runs after the reference checks, so a
/// rejected value may carry a key — the report gives the field path,
/// the item index and the character count only, exactly like the
/// "value not echoed" convention of the secret scan. `examples` are
/// the COMMON reference forms, not the complete grammar; the message
/// says so.
/// The fragments of one offending reference value that must never
/// survive into an error report: the whole value itself, plus every
/// payload piece of the structured shapes — the session id of
/// `s<session>/m00001`, the task id of `t<id>/delivery` (without its
/// `t` marker), the project key, entry id or wiki slug of the
/// qualified forms, the event number payload. Splitting on the
/// reference grammar's own separators (`/`, `:`, `#`) covers exactly
/// these positions for both well-formed and malformed input. Pieces
/// shorter than three characters and the grammar's literal words are
/// kept out so legitimate prose is never mangled; single letters and
/// the structural words carry no secrecy.
fn reference_fragments(value: &str) -> Vec<String> {
    const LITERALS: &[&str] = &["project", "global", "wiki", "delivery", "events"];
    let mut fragments = vec![value.to_owned()];
    for piece in value.split(['/', ':', '#']) {
        let task_payload = piece.strip_prefix('t').unwrap_or(piece);
        // Session refs carry a marker too (`s<uuid>`), and disk errors
        // name the bare UUID of the session file — the payload without
        // its `s` marker is a fragment as well, but only once the
        // remainder is long enough that stripping it cannot mangle
        // legitimate prose.
        let session_payload = if piece.len() >= 9 {
            piece.strip_prefix('s').unwrap_or(piece)
        } else {
            piece
        };
        for candidate in [piece, task_payload, session_payload] {
            if candidate.len() >= 3 && !LITERALS.contains(&candidate) {
                fragments.push(candidate.to_owned());
            }
        }
    }
    fragments.sort_by_key(|piece| std::cmp::Reverse(piece.len()));
    fragments.dedup();
    fragments
}
/// Replaces every fragment of the offending value inside one reason
/// text — the defense in depth behind the cleaned-up sources: even if
/// some resolution layer still embeds the input (or one of its
/// pieces), the report the model receives never carries it. Normal
/// reasons without any trace of the value pass through unchanged.
pub(crate) fn sanitize_reference_reason(reason: &str, offending_value: &str) -> String {
    let mut clean = reason.to_owned();
    for fragment in reference_fragments(offending_value) {
        if !fragment.is_empty() && clean.contains(&fragment) {
            clean = clean.replace(&fragment, "(redacted)");
        }
    }
    clean
}
pub(crate) fn source_reference_error(
    code: &'static str,
    field: String,
    index: Option<usize>,
    reference: &str,
    reason: &str,
    hint: SourceHint,
) -> MemoryError {
    let value_chars = reference.chars().count();
    let reason = sanitize_reference_reason(reason, reference);
    let (examples, guidance) = match hint {
        SourceHint::NoteSources => (
            vec![
                "m00001",
                "s<session-uuid>/m00001",
                "t<task-id>/delivery",
                "project:<key>:n0001",
                "project:<key>:wiki/<slug>",
                "global:wiki/<slug>",
            ],
            "Fix or drop only this item and keep the other valid sources.".to_owned(),
        ),
        SourceHint::MandatorySources => (
            vec![
                "m00001",
                "s<session-uuid>/m00001",
                "t<task-id>/delivery",
                "project:<key>:n0001",
                "project:<key>:wiki/<slug>",
                "global:wiki/<slug>",
            ],
            "Replace it with a valid reference and keep at least one valid source; a rule or proposal never drops below one source."
                .to_owned(),
        ),
        SourceHint::ProposalEvidence => (
            vec![
                "m00001",
                "s<session-uuid>/m00001",
                "t<task-id>/delivery",
                "project:<key>:n0001",
                "project:<key>:wiki/<slug>",
                "global:wiki/<slug>",
            ],
            "Replace it with a valid reference; evidence must stay nonempty.".to_owned(),
        ),
        SourceHint::QuoteRef => (
            vec!["m00001", "s<session-uuid>/m00001"],
            "A quote_ref cites the developer's own words: only the developer's message reference m00001 or s<session-uuid>/m00001 is acceptable — wiki pages, notes and task deliveries are never the source of a quote."
                .to_owned(),
        ),
    };
    let item = match index {
        Some(index) => format!("{field}[{index}]"),
        None => field.clone(),
    };
    let mut message = format!("{item} is not a valid source reference (value not echoed).");
    if hint != SourceHint::QuoteRef {
        message.push_str(
            " Common forms are listed in examples; project-qualified task refs project:<key>:t<id>/delivery and t<id>/events#<n> are also accepted. Put file paths and line numbers in the body, not in sources.",
        );
    }
    message.push_str(&format!(" {guidance}"));
    let mut details = details_of(&[
        ("field", json!(item)),
        ("value_chars", json!(value_chars)),
        ("reason", json!(reason)),
        ("examples", json!(examples)),
    ]);
    if let Some(index) = index {
        details.insert("index".into(), json!(index));
    }
    MemoryError::detailed(code, message, details)
}
fn validate(_scope: Scope, f: &EntryDraft) -> Result<()> {
    // NOTE: `indexed` is intentionally NOT validated here. Validation
    // runs on disk decodes as much as on new writes, and historical
    // live-kind entries (rules/lessons/proposals written before the
    // vocabulary retirement) legitimately carry indexed — they must
    // keep decoding. The new-write judgment lives at the tool
    // boundary instead: explicit indexed on live kinds is rejected
    // there; archived kinds meet their in-lock ScopeDenied.
    let applies = f.applies.as_deref().unwrap_or("");
    if f.kind.archived() && applies.trim().is_empty() {
        return Err(invalid_field(
            "entry.applies",
            "fact/procedure requires a nonempty applies",
            json!(applies),
        ));
    }
    let title_chars = f.title.chars().count();
    if f.title.trim().is_empty() {
        return Err(invalid_field(
            "entry.title",
            "title is required",
            json!(f.title),
        ));
    }
    let title_limit = if f.kind == Kind::Note { 80 } else { 40 };
    if title_chars > title_limit {
        return Err(invalid_field(
            "entry.title",
            format!("title has {title_chars} characters; limit {title_limit}"),
            json!(title_chars),
        ));
    }
    let applies_chars = applies.chars().count();
    if applies_chars > 80 {
        return Err(invalid_field(
            "entry.applies",
            format!("applies has {applies_chars} characters; limit 80"),
            json!(applies_chars),
        ));
    }
    if f.title.chars().any(char::is_control) {
        return Err(invalid_field(
            "entry.title",
            "title must not contain control characters",
            Value::Null,
        ));
    }
    if applies.chars().any(char::is_control) {
        return Err(invalid_field(
            "entry.applies",
            "applies must not contain control characters",
            Value::Null,
        ));
    }
    if let Some(field) = note_foreign_field(f) {
        // A note is only a title, a body and optional sources: every
        // field of the rule/proposal vocabulary is meaningless on it and
        // passing one is a contract violation, not something to ignore.
        return Err(invalid_field(
            field,
            format!(
                "{field} does not apply to a note — a note carries only kind, title, body and optional sources"
            ),
            Value::Null,
        ));
    }
    if f.kind != Kind::Note && f.sources.is_empty() {
        return Err(invalid_field(
            "entry.sources",
            "sources must be a nonempty list of references",
            json!(f.sources),
        ));
    }
    if f.kind.user_rule() {
        for (field, missing) in [
            (
                "entry.quote",
                f.quote.as_deref().is_none_or(|s| s.is_empty()),
            ),
            (
                "entry.quote_ref",
                f.quote_ref.as_deref().is_none_or(|s| s.is_empty()),
            ),
            (
                "entry.why_long_term",
                f.why_long_term
                    .as_deref()
                    .is_none_or(|s| s.trim().is_empty()),
            ),
            ("entry.audience", f.audience.is_none()),
        ] {
            if missing {
                return Err(invalid_field(
                    field,
                    format!("user rule requires {field}"),
                    Value::Null,
                ));
            }
        }
    }
    if matches!(f.kind, Kind::Lesson | Kind::Proposal) {
        let noun = if f.kind == Kind::Lesson {
            "lesson"
        } else {
            "proposal"
        };
        for (field, missing) in [
            ("entry.audience", f.audience.is_none()),
            ("entry.backends", f.backends.is_none()),
            (
                "entry.evidence",
                f.evidence.as_ref().is_none_or(|e| e.is_empty()),
            ),
        ] {
            if missing {
                return Err(invalid_field(
                    field,
                    format!("{noun} requires {field}"),
                    Value::Null,
                ));
            }
        }
    }
    if let Some(backends) = f.backends.as_ref()
        && let Some(unknown) = backends.iter().find(|b| {
            !matches!(
                b.as_str(),
                "grok" | "pi" | "generic_agent" | "claude_code" | "codex" | "antigravity"
            )
        })
    {
        return Err(invalid_field(
            "entry.backends",
            format!("unknown backend {unknown}"),
            json!(unknown),
        ));
    }
    Ok(())
}
/// The shared `+++ TOML +++` envelope of entry files and wiki pages;
/// the header shape is the caller's type.
fn decode<T: serde::de::DeserializeOwned>(text: &str) -> Result<(T, String)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let first = text.find('\n').ok_or_else(|| err("missing +++ header"))?;
    if text[..first].trim_end_matches('\r') != "+++" {
        return Err(err("file must begin with +++"));
    }
    let mut offset = first + 1;
    for line in text[offset..].split_inclusive('\n') {
        if line.trim_end_matches(['\r', '\n']) == "+++" {
            let header = toml::from_str(&text[first + 1..offset])
                .map_err(|e| err(format!("invalid TOML header: {e}")))?;
            return Ok((header, text[offset + line.len()..].into()));
        }
        offset += line.len();
    }
    Err(err("unclosed +++ header"))
}
fn encode(entry: &Entry) -> Result<String> {
    let f = &entry.fields;
    let header = Header {
        id: entry.id.clone(),
        kind: f.kind,
        title: f.title.clone(),
        applies: f.applies.clone(),
        indexed: f.indexed,
        status: f.status,
        updated: entry.updated.clone(),
        sources: f.sources.clone(),
        quote: f.quote.clone(),
        quote_ref: f.quote_ref.clone(),
        why_long_term: f.why_long_term.clone(),
        audience: f.audience,
        backends: f.backends.clone(),
        evidence: f.evidence.clone(),
        created_session: entry.created_session.clone(),
    };
    Ok(format!(
        "+++\n{}+++\n{}",
        toml::to_string(&header).map_err(disk)?,
        f.body
    ))
}
fn check_secrets(fields: &EntryDraft) -> Result<()> {
    let pattern = secret_pattern();
    let value = serde_json::to_value(fields).map_err(disk)?;
    for (field, value) in value
        .as_object()
        .ok_or_else(|| err("entry must be object"))?
    {
        if pattern.is_match(&value.to_string()) {
            return Err(MemoryError::new(
                "SecretDetected",
                format!("secret pattern in field {field}; value not echoed"),
            ));
        }
    }
    Ok(())
}
