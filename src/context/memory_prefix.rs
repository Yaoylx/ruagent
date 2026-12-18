//! The frozen memory prefix (§2): three states, legacy snapshot
//! conversion, per-request candidate computation and the persistent
//! memory-change notices. The prefix bytes sent to the model are frozen
//! at the first actually-sent request and never re-rendered for human
//! input, reopening, partial compression or undo; changes travel as
//! persistent tail notices committed atomically with the sent request.
//!
//! Notices are trusted structured records: the human-readable text is a
//! rendering of the metadata written at candidate time, folding reads
//! the metadata (never the rendered text), and remote/export projections
//! rebuild their redacted text from the same metadata — a notice whose
//! metadata this version cannot recognize collapses to one placeholder.
use super::state::ContextState;
use super::{CanonicalBlock, ContextMessage, ContextProvenance, ContextRole, MessageId, Origin};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// The complete memory state the frozen prefix was sent with: full rule
/// objects (accepted lessons carry `applies`), per-scope wiki content
/// versions and the rendered sections the budget attribution uses.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct MemoryBasis {
    pub rules: Vec<Value>,
    /// scope_name (`global` or `project:<key>`) → content_version.
    /// `None` means a version exists without content (an empty
    /// publication) or a scope whose wiki the prefix era did not know.
    pub wikis: BTreeMap<String, Option<String>>,
    /// `(bucket, text)` sections exactly as rendered into the prefix.
    #[serde(default)]
    pub sections: Vec<(String, String)>,
}

/// What the model saw at the front of the request. `Unfrozen` means no
/// request has gone out yet (or the session was cleared/forked); the
/// first actually-sent request freezes whatever it carries — including
/// a maintenance request's prefix, which is why `FrozenEmpty` exists as
/// a state distinct from `Unfrozen`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum MemoryPrefix {
    #[default]
    Unfrozen,
    FrozenEmpty {
        basis: MemoryBasis,
        /// The first message id assigned in the freeze commit: only
        /// memory_change notices at or after it fold into the notified
        /// state (§2.1 — a fork folds notices committed after ITS OWN
        /// freeze, never the inherited ones). `0` in converted legacy
        /// files, which fold everything visible. Reused ids after an
        /// undo are safe: an id the freeze assigned cannot reappear,
        /// so anything at or past the watermark is this session's own.
        #[serde(default)]
        since: u64,
    },
    Frozen {
        /// The exact prefix bytes of the first sent request.
        text: String,
        basis: MemoryBasis,
        #[serde(default)]
        since: u64,
    },
}

impl MemoryPrefix {
    pub(crate) fn basis(&self) -> Option<&MemoryBasis> {
        match self {
            Self::Unfrozen => None,
            Self::FrozenEmpty { basis, .. } | Self::Frozen { basis, .. } => Some(basis),
        }
    }
    /// The notice-folding watermark, `None` while unfrozen.
    pub(crate) fn since(&self) -> Option<u64> {
        match self {
            Self::Unfrozen => None,
            Self::FrozenEmpty { since, .. } | Self::Frozen { since, .. } => Some(*since),
        }
    }
}

// ── Rendering ──────────────────────────────────────────────────────

/// Structured wiki table-of-contents rows of one resident wiki object.
/// Fails when a row lacks its ref or line — row corruption is file
/// corruption, never silently re-rendered.
fn wiki_rows(wiki: &Value) -> Result<Vec<(&str, &str)>, String> {
    let rows = wiki["entries"]
        .as_array()
        .ok_or_else(|| "memory snapshot wiki has no entries array".to_owned())?;
    rows.iter()
        .map(|row| {
            let reference = row["ref"]
                .as_str()
                .ok_or_else(|| "memory snapshot wiki entry has no string ref".to_owned())?;
            let line = row["line"]
                .as_str()
                .ok_or_else(|| "memory snapshot wiki entry has no string line".to_owned())?;
            Ok((reference, line))
        })
        .collect()
}

/// Rule objects of one resident, grouped into the two rule sections.
fn rule_sections(rules_json: &Value, skip_empty: bool) -> Vec<(String, String)> {
    let mut sections = Vec::new();
    for (prefix, name) in [('u', "user_rules"), ('e', "accepted_lessons")] {
        let rules = rules_json
            .as_array()
            .into_iter()
            .flatten()
            .filter(|rule| {
                rule["ref"]
                    .as_str()
                    .and_then(|reference| reference.rsplit(':').next())
                    .is_some_and(|id| id.starts_with(prefix))
            })
            .collect::<Vec<_>>();
        if skip_empty && rules.is_empty() {
            continue;
        }
        sections.push((
            name.to_owned(),
            format!("[{name}]\n{}\n", serde_json::json!(rules)),
        ));
    }
    sections
}

/// Non-empty sections only. Rules are the exact JSON rule objects;
/// wikis list their TOC lines (project wikis headed by `project:<id>`).
pub(crate) fn render_sections(resident: &Value) -> Result<Vec<(String, String)>, String> {
    let mut sections = rule_sections(&resident["rules"], true);
    for (scope, name) in [("global", "global_wiki"), ("project", "project_wiki")] {
        let mut text = String::new();
        for wiki in resident["wikis"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|wiki| wiki["scope"] == scope)
        {
            let rows = wiki_rows(wiki)?;
            if rows.is_empty() {
                continue;
            }
            if scope == "project" {
                text.push_str(&format!(
                    "project:{}\n",
                    wiki["project_id"].as_str().unwrap_or("")
                ));
            }
            for (_, line) in rows {
                text.push_str(line);
                text.push('\n');
            }
        }
        if !text.is_empty() {
            sections.push((name.to_owned(), format!("[{name}]\n{text}")));
        }
    }
    Ok(sections)
}

/// The complete `<memory_snapshot>` body, or `None` when every section
/// is empty: nothing is sent to the model.
pub(crate) fn render_body(sections: &[(String, String)]) -> Option<String> {
    if sections.is_empty() {
        return None;
    }
    let mut body = String::from("<memory_snapshot>\n");
    for (_, section) in sections {
        body.push_str(section);
    }
    body.push_str("</memory_snapshot>");
    Some(body)
}

/// A basis captured from one `resident()` projection.
pub(crate) fn capture_basis(resident: &Value) -> Result<MemoryBasis, String> {
    let rules = resident["rules"]
        .as_array()
        .into_iter()
        .flatten()
        .cloned()
        .collect::<Vec<_>>();
    let mut wikis = BTreeMap::new();
    for wiki in resident["wikis"].as_array().into_iter().flatten() {
        if let Some(scope_name) = wiki["scope_name"].as_str() {
            let content_version = wiki["content_version"].as_str().map(str::to_owned);
            wikis.insert(scope_name.to_owned(), content_version);
        }
    }
    let sections = render_sections(resident)?;
    Ok(MemoryBasis {
        rules,
        wikis,
        sections,
    })
}

// ── Legacy conversion ──────────────────────────────────────────────

/// The exact rendering the d9715f8-era sessions sent: the Chinese
/// header, all four sections unconditionally, index sections carrying
/// the FULL index objects (whose `text` is the raw index markdown) as
/// one JSON array. Reconstructed verbatim from the resident value.
fn legacy_indexes_era_body(resident: &Value) -> Result<String, String> {
    if !resident["rules"].is_array() {
        return Err("legacy memory snapshot rules is not an array".into());
    }
    let indexes = resident["indexes"]
        .as_array()
        .ok_or_else(|| "legacy memory snapshot indexes is not an array".to_owned())?;
    let mut body = String::from("[会话记忆快照资料；规则只限声明范围，不增加外部行动授权]\n");
    for (_, section) in rule_sections(&resident["rules"], false) {
        body.push_str(&section);
    }
    for (scope, name) in [("global", "global_index"), ("project", "project_index")] {
        let matching: Vec<&Value> = indexes
            .iter()
            .filter(|index| index["scope"] == scope)
            .collect();
        body.push_str(&format!("[{name}]\n{}\n", serde_json::json!(matching)));
    }
    Ok(body)
}

/// The f2d5348-era rendering (entries era): the `<memory_snapshot>`
/// wrapper, non-empty rule sections, index rows joined as lines.
fn legacy_entries_era_sections(resident: &Value) -> Result<Vec<(String, String)>, String> {
    let mut sections = rule_sections(&resident["rules"], true);
    for (scope, name) in [("global", "global_index"), ("project", "project_index")] {
        let mut text = String::new();
        for index in resident["indexes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|index| index["scope"] == scope)
        {
            let rows = index["entries"]
                .as_array()
                .ok_or_else(|| "memory snapshot index has no entries array".to_owned())?;
            let rows: Vec<(&str, &str)> = rows
                .iter()
                .map(|row| {
                    let id = row["id"]
                        .as_str()
                        .ok_or_else(|| "memory snapshot index entry has no string id".to_owned())?;
                    let line = row["line"].as_str().ok_or_else(|| {
                        "memory snapshot index entry has no string line".to_owned()
                    })?;
                    Ok((id, line))
                })
                .collect::<Result<Vec<_>, String>>()?;
            if rows.is_empty() {
                continue;
            }
            if scope == "project" {
                text.push_str(&format!(
                    "project:{}\n",
                    index["project_id"].as_str().unwrap_or("")
                ));
            }
            for (_, line) in rows {
                text.push_str(line);
                text.push('\n');
            }
        }
        if !text.is_empty() {
            sections.push((name.to_owned(), format!("[{name}]\n{text}")));
        }
    }
    Ok(sections)
}

/// Converts the old `memory_snapshot` field (`{revision, resident}`)
/// into the three-state prefix, compatible with every baseline era.
///
/// - an absent field or an outer `null` is a never-sent snapshot:
///   `Unfrozen`;
/// - `revision` missing or not a `u64`, or `resident` missing entirely,
///   is corruption — the typed baseline refused the same files;
/// - `resident: null` (present but empty) rendered `body() == None` in
///   every era: `FrozenEmpty`;
/// - the three resident eras convert to their own exact wire bytes:
///   the wikis era from entries rows, the entries era from entries
///   rows, and the oldest indexes era from the full index objects
///   (their `text` fields carry the original lines verbatim);
/// - material an era requires being ABSENT means the file predates the
///   era: defer to `Unfrozen` and freeze freshly at the next send;
/// - a field present with the WRONG TYPE is corruption: the load fails.
pub(crate) fn convert_legacy_snapshot(
    snapshot: Option<&Value>,
) -> Result<Option<MemoryPrefix>, String> {
    let Some(snapshot) = snapshot else {
        return Ok(Some(MemoryPrefix::Unfrozen));
    };
    if snapshot.is_null() {
        // An outer null: nothing was ever snapshotted — unfrozen.
        return Ok(Some(MemoryPrefix::Unfrozen));
    }
    if !snapshot.is_object() {
        return Err("legacy memory snapshot is not an object".into());
    }
    if !snapshot.get("revision").is_some_and(|v| v.is_u64()) {
        return Err("legacy memory snapshot revision is missing or not a u64".into());
    }
    if !snapshot
        .as_object()
        .is_some_and(|o| o.contains_key("resident"))
    {
        return Err("legacy memory snapshot resident is missing".into());
    }
    let resident = &snapshot["resident"];
    let convert = |text: Option<String>, basis: MemoryBasis| match text {
        Some(text) => MemoryPrefix::Frozen {
            text,
            basis,
            since: 0,
        },
        None => MemoryPrefix::FrozenEmpty { basis, since: 0 },
    };
    let empty_basis = MemoryBasis::default();
    if resident.is_null() {
        // Present but null: every era's `body()` was `None` — the
        // session sent an empty prefix and it stays frozen empty.
        return Ok(Some(convert(None, empty_basis)));
    }
    if !resident.is_object() {
        return Err("legacy memory snapshot resident is not an object".into());
    }
    if !resident["rules"].is_array() && !resident["rules"].is_null() {
        return Err("legacy memory snapshot rules is not an array".into());
    }
    let rules = resident["rules"]
        .as_array()
        .into_iter()
        .flatten()
        .cloned()
        .collect::<Vec<_>>();
    if let Some(wikis) = resident.get("wikis") {
        // The wikis era is IDENTIFIED by the key itself: `wikis` exists
        // in exactly one production format, the one `scan_resident`
        // writes — every element an object with a string scope and an
        // entries array of `{ref, line}` rows, published scopes
        // additionally carrying `version`/`content_version`. Anything
        // deviating from that identified format is corruption, decided
        // structurally — never by matching error strings. (The
        // pre-entries leniency exists only for the `indexes` key,
        // whose text-bearing ancestor formats are historically real;
        // `wikis` has no ancestor without entries.)
        if !wikis.is_array() {
            return Err("legacy memory snapshot wikis is not an array".into());
        }
        for wiki in wikis.as_array().into_iter().flatten() {
            if !wiki.is_object() {
                return Err("legacy memory snapshot wiki scope record is not an object".into());
            }
            match wiki.get("entries") {
                None => {
                    return Err(
                        "memory snapshot wiki in the identified format is missing its entries array"
                            .into(),
                    );
                }
                Some(value) if !value.is_array() => {
                    return Err("memory snapshot wiki entries is not an array".into());
                }
                _ => {}
            }
        }
        let basis = capture_basis(resident)?;
        return Ok(Some(convert(render_body(&basis.sections), basis)));
    }
    if let Some(indexes) = resident.get("indexes") {
        if !indexes.is_array() {
            return Err("legacy memory snapshot indexes is not an array".into());
        }
        let indexes = indexes.as_array().cloned().unwrap_or_default();
        // Wrong types in known fields are corruption, in either era.
        for index in &indexes {
            if index.get("entries").is_some_and(|v| !v.is_array()) {
                return Err("legacy memory snapshot index entries is not an array".into());
            }
            if index.get("text").is_some_and(|v| !v.is_string()) {
                return Err("legacy memory snapshot index text is not a string".into());
            }
        }
        let all_lack_entries = indexes.iter().all(|index| index.get("entries").is_none());
        let all_have_text = indexes.iter().all(|index| index.get("text").is_some());
        if !indexes.is_empty() && all_lack_entries && all_have_text {
            // The oldest era: the exact original wire bytes live in
            // the index objects themselves.
            let body = legacy_indexes_era_body(resident)?;
            return Ok(Some(convert(
                Some(body),
                MemoryBasis {
                    rules,
                    wikis: BTreeMap::new(),
                    sections: Vec::new(),
                },
            )));
        }
        if all_lack_entries && !indexes.is_empty() {
            // Neither entries nor raw text somewhere: pre-era material.
            return Ok(Some(MemoryPrefix::Unfrozen));
        }
        // Entries-era rendering; an index object lacking its entries
        // array inside the era defers (pre-era rows), malformed rows
        // are corruption.
        return match legacy_entries_era_sections(resident) {
            Ok(sections) => {
                let basis = MemoryBasis {
                    rules,
                    wikis: BTreeMap::new(),
                    sections: sections.clone(),
                };
                Ok(Some(convert(render_body(&sections), basis)))
            }
            Err(error) if error.contains("no entries array") => Ok(Some(MemoryPrefix::Unfrozen)),
            Err(error) => Err(error),
        };
    }
    // Neither era key: a rules-only resident renders exactly like the
    // eras did (empty means `body() == None`); anything else is too
    // old to reconstruct.
    if rules.is_empty() {
        return Ok(Some(convert(None, empty_basis)));
    }
    Ok(Some(MemoryPrefix::Unfrozen))
}

// ── Notices: rendering, structured metadata, folding ───────────────

pub(crate) const MEMORY_CHANGE_ITEM_TYPE: &str = "memory_change";
pub(crate) const MEMORY_CHANGE_METADATA_VERSION: u64 = 1;

/// One computed memory-change notice set. The metadata persisted with
/// the notice is exactly this structure serialized — the single source
/// of truth for folding and redaction.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct MemoryChanges {
    /// `(ref, current rule object)` in ref order.
    #[serde(default)]
    pub updates: Vec<(String, Value)>,
    /// invalidated refs in ref order.
    #[serde(default)]
    pub invalidations: Vec<String>,
    /// `(scope_name, version number, content_version)` in scope order:
    /// the content version travels WITH the notice, so folding never
    /// scans version directories again. The tuple is frozen: serde
    /// requires exact tuple lengths, so extending it would make every
    /// pre-upgrade notice unrecognizable — the change detail below is
    /// a separate optional vector instead.
    #[serde(default)]
    pub wiki_updates: Vec<(String, u32, Option<String>)>,
    /// The human-readable change detail of each wiki update, aligned
    /// with `wiki_updates` by (scope, version). Optional and absent
    /// from pre-P3 metadata; folding never reads it (it folds the
    /// tuples), so old sessions upgrade without re-notifying anything.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wiki_details: Vec<WikiUpdateDetail>,
}

/// The display-ready change detail of one wiki publication: the
/// sanitized summary of the notified version plus — when the model's
/// known content version could be traced back to a readable ancestor —
/// the page slugs that version added, updated or removed. Everything
/// here is already sanitized for display: single-line, length-capped
/// and secret-masked at generation time.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct WikiUpdateDetail {
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub version: u32,
    /// Sanitized one-line summary of the notified version (empty when
    /// the version carried none or the read failed).
    #[serde(default)]
    pub summary: String,
    /// Page slugs vs the model's last known content version. `None`
    /// when there is no reliable ancestor to compare against (first
    /// notification, unknown basis, unreadable or skipped ancestry) —
    /// never a guess of "everything is new".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pages: Option<PageChanges>,
    /// First line of the read failure, when the detail itself could
    /// not be produced. The notice still renders — the failure rides
    /// along as a parenthesized note instead of blocking the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The page-slug changes between the model's known wiki content and
/// the notified version. The lists are capped in the persisted
/// metadata itself: at most [`PAGE_SLUG_CAP`] slugs across all three
/// lists, everything else counting into `more`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct PageChanges {
    #[serde(default)]
    pub added: Vec<String>,
    #[serde(default)]
    pub updated: Vec<String>,
    #[serde(default)]
    pub removed: Vec<String>,
    /// How many changed slugs the lists dropped to stay within the cap.
    #[serde(default)]
    pub more: u32,
}

/// The total number of slugs a detail may list across its three change
/// lists — enforced when the metadata is generated, so folding,
/// redaction and rendering never re-truncate.
pub(crate) const PAGE_SLUG_CAP: usize = 8;

/// The display length limits of a wiki update line: summaries carry
/// one sentence, errors one fragment, and the whole rendered line
/// stays a single glanceable row.
pub(crate) const SUMMARY_CHAR_CAP: usize = 120;
pub(crate) const ERROR_CHAR_CAP: usize = 80;
pub(crate) const WIKI_LINE_CHAR_CAP: usize = 400;

/// The placeholder replacing a summary whose text matches the secret
/// scanner — the summary is a free-text field every session receives,
/// so a suspicious value never rides the notice at all.
pub(crate) const SECRET_MASKED_SUMMARY: &str = "[summary hidden: it may contain a secret]";
pub(crate) const SECRET_MASKED_ERROR: &str = "[error detail hidden: it may contain a secret]";

/// Collapses whitespace (newlines, control characters, repeated
/// spaces) into single spaces, caps the text at `cap` characters and
/// replaces anything the secret scanner fires on with the sentinel —
/// a notice is broadcast into every session, so a suspicious summary
/// or error detail never travels at all. The check runs on the
/// original text: truncation must not launder a secret into display.
pub(crate) fn sanitize_notice_text(text: &str, cap: usize, masked: &'static str) -> String {
    if crate::memory::text_has_secret(text) {
        return masked.to_owned();
    }
    let mut collapsed = String::new();
    for ch in text.chars() {
        if ch.is_whitespace() || ch.is_control() {
            if !collapsed.is_empty() && !collapsed.ends_with(' ') {
                collapsed.push(' ');
            }
        } else {
            collapsed.push(ch);
        }
    }
    let collapsed = collapsed.trim_end().to_owned();
    if crate::memory::text_has_secret(&collapsed) {
        return masked.to_owned();
    }
    if collapsed.chars().count() <= cap {
        return collapsed;
    }
    let mut truncated: String = collapsed.chars().take(cap.saturating_sub(1)).collect();
    truncated.push('…');
    if crate::memory::text_has_secret(&truncated) {
        return masked.to_owned();
    }
    truncated
}

/// The pure page-set diff between two wiki versions, keyed by slug and
/// decided by the page file hash: a page present only in `after` is
/// added, present in both with a different hash is updated, missing
/// from `after` is removed. The result is sorted by slug inside each
/// list — the input page vectors are already slug-sorted.
pub(crate) fn diff_pages(
    before: &[crate::memory::WikiPage],
    after: &[crate::memory::WikiPage],
) -> PageChanges {
    let before_map: BTreeMap<&str, &str> = before
        .iter()
        .map(|page| (page.slug.as_str(), page.content_hash.as_str()))
        .collect();
    let after_map: BTreeMap<&str, &str> = after
        .iter()
        .map(|page| (page.slug.as_str(), page.content_hash.as_str()))
        .collect();
    let mut changes = PageChanges::default();
    for (slug, hash) in &after_map {
        match before_map.get(slug) {
            None => changes.added.push((*slug).to_owned()),
            Some(previous) if previous != hash => changes.updated.push((*slug).to_owned()),
            _ => {}
        }
    }
    for slug in before_map.keys() {
        if !after_map.contains_key(slug) {
            changes.removed.push((*slug).to_owned());
        }
    }
    changes
}

/// Enforces the metadata cap: at most [`PAGE_SLUG_CAP`] slugs in total
/// across the three lists, filled in display order (added, updated,
/// removed); the overflow counts into `more`. Deterministic — the same
/// diff always produces the same persisted shape.
pub(crate) fn cap_page_changes(mut changes: PageChanges) -> PageChanges {
    let total = changes.added.len() + changes.updated.len() + changes.removed.len();
    if total <= PAGE_SLUG_CAP {
        changes.more = 0;
        return changes;
    }
    changes.more = (total - PAGE_SLUG_CAP) as u32;
    if changes.added.len() > PAGE_SLUG_CAP {
        changes.added.truncate(PAGE_SLUG_CAP);
    }
    let remaining = PAGE_SLUG_CAP - changes.added.len();
    if changes.updated.len() > remaining {
        changes.updated.truncate(remaining);
    }
    let remaining = remaining - changes.updated.len();
    changes.removed.truncate(remaining);
    changes
}

impl MemoryChanges {
    pub(crate) fn empty(&self) -> bool {
        self.updates.is_empty() && self.invalidations.is_empty() && self.wiki_updates.is_empty()
    }
    /// Renders one wiki update line: the frozen-format head, then the
    /// detail when one exists — summary, the page changes against the
    /// model's known version, or the honest statement when nothing
    /// page-shaped changed. Without a detail the line is byte-identical
    /// to the pre-detail format, which is what old sessions' notices
    /// re-render to. The retrieval guidance is pinned at the tail: if
    /// the line would exceed the cap, the DETAIL truncates, never the
    /// pointer telling the model where to read more.
    fn render_wiki_line(&self, index: usize) -> String {
        let (scope, version, _) = &self.wiki_updates[index];
        let head = format!("[wiki] {scope} updated to v{version:04}");
        let detail = self
            .wiki_details
            .iter()
            .find(|detail| detail.scope == *scope && detail.version == *version);
        let Some(detail) = detail else {
            return format!(
                "[wiki] {scope} updated to v{version:04}; search with search_context when needed"
            );
        };
        let mut middle = String::new();
        if !detail.summary.is_empty() {
            middle.push_str(&format!(": {}", detail.summary));
        }
        if let Some(pages) = &detail.pages {
            let mut clauses = Vec::new();
            if !pages.added.is_empty() {
                clauses.push(format!("added {}", pages.added.join(", ")));
            }
            if !pages.updated.is_empty() {
                clauses.push(format!("updated {}", pages.updated.join(", ")));
            }
            if !pages.removed.is_empty() {
                clauses.push(format!("removed {}", pages.removed.join(", ")));
            }
            if clauses.is_empty() {
                // The version traces back to the content the model
                // already knows yet the diff is empty: the publication
                // recorded digests/reviews without touching pages —
                // say that instead of implying a page list.
                middle.push_str("; no page changes (only digests or reviews recorded)");
            } else {
                let mut pages_text = clauses.join("; ");
                if pages.more > 0 {
                    pages_text.push_str(&format!(" (+{} more pages)", pages.more));
                }
                middle.push_str(&format!("; {pages_text}"));
            }
        }
        if let Some(error) = &detail.error {
            middle.push_str(&format!(" (failed to read the change summary: {error})"));
        }
        // The guidance tail never truncates: an over-long detail loses
        // its own tail bytes with an ellipsis instead. A nonempty
        // detail closes with a full stop and a new sentence before the
        // guidance; the bare head keeps the semicolon shape of the
        // detail-less line.
        let tail = if middle.is_empty() {
            "; search with search_context or read pages with read_context when needed"
        } else {
            ". Search with search_context or read pages with read_context when needed"
        };
        let budget = WIKI_LINE_CHAR_CAP.saturating_sub(head.chars().count() + tail.chars().count());
        if middle.chars().count() > budget {
            middle = middle
                .chars()
                .take(budget.saturating_sub(1))
                .collect::<String>();
            middle.push('…');
        }
        format!("{head}{middle}{tail}")
    }
    /// The model-facing notice text: short, persistent, no paths.
    pub(crate) fn render(&self) -> String {
        let mut lines = Vec::new();
        if !self.updates.is_empty() || !self.invalidations.is_empty() {
            let mut line = String::from("[Memory Change] ");
            let mut parts = Vec::new();
            if !self.updates.is_empty() {
                let entries: Vec<Value> = self
                    .updates
                    .iter()
                    .map(|(reference, current)| json!({"ref": reference, "current": current}))
                    .collect();
                parts.push(format!("Rules updated: {}", serde_json::json!(entries)));
            }
            if !self.invalidations.is_empty() {
                parts.push(format!(
                    "Rules invalidated: {}",
                    serde_json::json!(self.invalidations)
                ));
            }
            line.push_str(&parts.join("; "));
            lines.push(line);
        }
        for index in 0..self.wiki_updates.len() {
            lines.push(self.render_wiki_line(index));
        }
        lines.join("\n")
    }
    /// The structured metadata persisted alongside the rendered text.
    pub(crate) fn metadata(&self) -> Value {
        serde_json::to_value(json!({
            "version": MEMORY_CHANGE_METADATA_VERSION,
            "changes": self,
        }))
        .unwrap_or_else(|_| json!({"version": 0}))
    }
    /// Parses the trusted metadata of one notice message. `None` for
    /// anything this version does not recognize — absent metadata, an
    /// unknown version, a malformed structure. Folding treats an
    /// unrecognized notice as never-folded evidence; projections show
    /// it as one placeholder.
    pub(crate) fn from_metadata(metadata: Option<&Value>) -> Option<Self> {
        let metadata = metadata?;
        if metadata["version"].as_u64() != Some(MEMORY_CHANGE_METADATA_VERSION) {
            return None;
        }
        serde_json::from_value(metadata["changes"].clone()).ok()
    }
}

/// How much of the wiki change detail a candidate computation reads.
/// The real send uses `Full` — the page-level diff against the model's
/// known content version; the budget forecast uses `SummaryOnly`,
/// which reads the notified version's own publish metadata (already
/// warm in the cache) but never walks the ancestry or loads ancestor
/// pages: the predicted wire differs from the real one by at most the
/// capped slug list, a few dozen bytes against the whole request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WikiDetail {
    Full,
    SummaryOnly,
}

/// The memory knowledge the model is known to have seen: the frozen
/// basis, folded with the visible memory_change notices and verified
/// memory_write receipts.
pub(crate) struct NotifiedState {
    /// ref → last content the model provably saw (absent = invalidated
    /// or never existed).
    pub rules: BTreeMap<String, Value>,
    /// scope_name → last content_version the model was told about.
    pub wikis: BTreeMap<String, Option<String>>,
}

/// Everything one prepared request carries for the memory layer:
/// committed atomically by `record_generation_attempt` when — and only
/// when — this exact request is the one that actually goes out.
#[derive(Clone, Debug)]
pub(crate) struct MemoryRequestCandidate {
    /// Wire form of the source token of the context state the
    /// projection of THIS SAME candidate was built from, captured in the
    /// one lock that covers both. The commit refuses when the storage
    /// moved since — an intervening commit can never ride out on a
    /// stale projection.
    pub source_wire: Option<String>,
    /// The prefix bytes this request carries: the frozen text or the
    /// fresh unfrozen render. `None` means the wire carries no prefix.
    pub prefix_text: Option<String>,
    /// `Some` while the session is unfrozen: committing this candidate
    /// freezes the prefix with this basis and the exact prefix text.
    pub freeze_basis: Option<MemoryBasis>,
    /// The persistent change notices to append, identities preassigned.
    /// Restricted (maintenance) requests never carry any.
    pub notices: Vec<ContextMessage>,
    /// The sections of the prefix this request carries, for manifest
    /// attribution: the frozen basis sections, or the candidate's own
    /// while unfrozen. `None` when the wire carries no prefix.
    pub attribution_sections: Option<Vec<(String, String)>>,
    /// The first message id available when the candidate was computed:
    /// the freeze watermark, committed with the frozen prefix.
    pub next_message_id: u64,
}

/// Whether the visible tail of the history is one of the five shapes
/// the notice contract covers: user-ending, tool-result-ending,
/// assistant-ending, empty, or compressed (the trailing visible records
/// collapse into compression blocks). Anything else — a system record
/// at the tail, a trailing server-tool continuation — is NOT a
/// supported shape: this request carries no notice, it stays pending.
pub(crate) fn safe_notice_tail(state: &ContextState) -> bool {
    let covered: HashSet<MessageId> = state
        .blocks()
        .iter()
        .filter(|block| block.active)
        .flat_map(|block| block.message_ids.iter().copied())
        .collect();
    let visible: Vec<&ContextMessage> = state
        .messages()
        .iter()
        .filter(|message| !covered.contains(&message.id))
        .collect();
    let Some(last) = visible.last() else {
        // Everything compressed away or nothing at all: shapes four
        // and five.
        return true;
    };
    matches!(
        last.role,
        ContextRole::User | ContextRole::Tool | ContextRole::Assistant
    )
}

/// Folds the trusted structured records: memory_change notices at or
/// after the watermark, parsed from their metadata; memory_write
/// registration receipts, only when the pairing tool_use record with
/// the same call_id is verified to be `memory_write` and the
/// registration's audience is main/both. Visible means not covered by
/// an active compression block — a compressed-away notice is resent.
pub(crate) fn fold_notified(
    state: &ContextState,
    basis: &MemoryBasis,
    since: u64,
) -> NotifiedState {
    let mut rules: BTreeMap<String, Value> = basis
        .rules
        .iter()
        .filter_map(|rule| {
            rule["ref"]
                .as_str()
                .map(|reference| (reference.to_owned(), rule.clone()))
        })
        .collect();
    let mut wikis = basis.wikis.clone();
    let covered: HashSet<MessageId> = state
        .blocks()
        .iter()
        .filter(|block| block.active)
        .flat_map(|block| block.message_ids.iter().copied())
        .collect();
    // Verify receipts: call_id → the name of the tool that was called.
    let tool_names: HashMap<&str, &str> = state
        .messages()
        .iter()
        .flat_map(|message| &message.blocks)
        .filter_map(|block| match block {
            CanonicalBlock::ToolUse { name, call_id, .. } => {
                Some((call_id.as_str(), name.as_str()))
            }
            _ => None,
        })
        .collect();
    for message in state.messages() {
        if covered.contains(&message.id) {
            continue;
        }
        // Notices AND receipts fold only when they postdate THIS
        // session's freeze watermark — inherited evidence of a fork
        // never satisfies the child's own notified state, so a rule
        // whose content changed after the freeze notifies even when
        // the parent session already showed that same content.
        if message.id.value() < since {
            continue;
        }
        let is_notice = message.origin == Origin::RuntimeData
            && message
                .provenance
                .as_ref()
                .and_then(|p| p.item_type.as_deref())
                == Some(MEMORY_CHANGE_ITEM_TYPE);
        // An unrecognized notice folds nothing: its changes stay
        // pending and are recomputed against the current scan.
        if is_notice
            && let Some(changes) =
                MemoryChanges::from_metadata(message.metadata.get("memory_change"))
        {
            for reference in &changes.invalidations {
                rules.remove(reference);
            }
            for (reference, current) in changes.updates {
                rules.insert(reference, current);
            }
            for (scope, _, content_version) in changes.wiki_updates {
                if let Some(content_version) = content_version {
                    wikis.insert(scope, Some(content_version));
                }
            }
        }
        for block in &message.blocks {
            if let CanonicalBlock::ToolResult {
                call_id,
                content,
                is_error,
            } = block
            {
                if *is_error == Some(true) {
                    continue;
                }
                // The receipt folds only when the pairing tool_use is
                // verifiably memory_write — an arbitrary tool result
                // carrying registration-shaped bytes proves nothing.
                if tool_names.get(call_id.as_str()).copied() != Some("memory_write") {
                    continue;
                }
                let output = match content {
                    Value::String(text) => serde_json::from_str::<Value>(text).ok(),
                    other => Some(other.clone()),
                };
                let Some(output) = output else { continue };
                let registration = &output["registration"];
                if !registration.is_object() {
                    continue;
                }
                let audience = registration["audience"].as_str();
                if !matches!(audience, Some("main") | Some("both")) {
                    continue;
                }
                let Some(reference) = registration["ref"].as_str() else {
                    continue;
                };
                let scope_name = if reference.starts_with("global:") {
                    "global".to_owned()
                } else if let Some(rest) = reference.strip_prefix("project:") {
                    format!("project:{}", rest.split(':').next().unwrap_or(""))
                } else {
                    continue;
                };
                // The receipt-synthesized rule mirrors the scan's
                // object exactly — the nonempty applies note joins it,
                // so a session-registered rule folds to the same
                // object the next scan produces and nothing
                // re-notifies.
                let mut rule = json!({
                    "ref": reference,
                    "scope": scope_name,
                    "text": registration["quote"].as_str().unwrap_or(""),
                });
                if registration["applies"]
                    .as_str()
                    .is_some_and(|applies| !applies.trim().is_empty())
                {
                    rule["applies"] = registration["applies"].clone();
                }
                rules.insert(reference.to_owned(), rule);
            }
        }
    }
    NotifiedState { rules, wikis }
}

/// One computed diff of `current` against what the model provably
/// knows. `failed_refs` are rule files that exist but failed to load:
/// they keep their last notified value (never a revocation), while
/// every other rule of the same scope compares normally.
/// `current_wikis` maps scope_name → (current version number, current
/// content_version) — both come from the same `resident()` scan.
pub(crate) fn compute_changes(
    notified: &NotifiedState,
    current_rules: &BTreeMap<String, Value>,
    current_wikis: &BTreeMap<String, (Option<u32>, Option<String>)>,
    failed_refs: &BTreeSet<String>,
) -> MemoryChanges {
    let mut changes = MemoryChanges::default();
    let mut refs: BTreeSet<&String> = current_rules.keys().collect();
    refs.extend(notified.rules.keys());
    for reference in refs {
        let current = current_rules.get(reference);
        let known = notified.rules.get(reference);
        match (current, known) {
            (Some(current), Some(known)) => {
                if current != known {
                    changes.updates.push((reference.clone(), current.clone()));
                }
            }
            (Some(current), None) => {
                changes.updates.push((reference.clone(), current.clone()));
            }
            (None, Some(_)) => {
                // A rule file that failed to load keeps its last value:
                // corruption is not a revocation. Everything else that
                // disappeared is one.
                if !failed_refs.contains(reference) {
                    changes.invalidations.push(reference.clone());
                }
            }
            (None, None) => {}
        }
    }
    let mut scopes: BTreeSet<&String> = current_wikis.keys().collect();
    scopes.extend(notified.wikis.keys());
    for scope in scopes {
        let (current_version, current_content) =
            current_wikis.get(scope).cloned().unwrap_or((None, None));
        let known_content = notified.wikis.get(scope).cloned().flatten();
        if current_content == known_content {
            continue;
        }
        // Content actually changed only when a content version exists;
        // an empty publication (or a deleted wiki) notifies nothing.
        if let (Some(content), Some(version)) = (current_content, current_version) {
            // The notice names the CURRENT version number and carries
            // its content_version; intermediate versions between two
            // requests fold into this one line without any rescanning.
            changes
                .wiki_updates
                .push((scope.clone(), version, Some(content)));
        }
    }
    changes
}

/// Builds one persistent memory-change notice record for the wire and
/// the later atomic commit: the rendered text plus its structured
/// metadata. Ids and refs are preassigned deterministically: the commit
/// appends the same records when nothing else intervened (guaranteed
/// by the loaded-hash check).
pub(crate) fn notice_message(
    id: MessageId,
    reference: &str,
    changes: &MemoryChanges,
) -> ContextMessage {
    let mut metadata = serde_json::Map::new();
    metadata.insert("message_ref".into(), json!(reference));
    metadata.insert("memory_change".into(), changes.metadata());
    ContextMessage {
        origin: Origin::RuntimeData,
        id,
        role: ContextRole::User,
        blocks: vec![CanonicalBlock::Text {
            text: changes.render(),
        }],
        provenance: Some(ContextProvenance {
            provider: "ruagent_context".into(),
            item_type: Some(MEMORY_CHANGE_ITEM_TYPE.into()),
        }),
        raw_payload: None,
        metadata,
    }
}

// ── Redaction (remote history and export) ──────────────────────────

pub(crate) const GLOBAL_REDACTED: &str =
    "[global rule; content not returned under project authorization]";
/// The one line an unrecognized memory-change notice collapses to in
/// remote and export projections: the message (and its id) stays
/// visible, no metadata and no original text ever leaves.
pub(crate) const UNRECOGNIZED_NOTICE: &str =
    "[unrecognized memory-change notice; content not included in this projection]";

/// Whether the message is a memory-change notice.
pub(crate) fn is_memory_change_notice(message: &ContextMessage) -> bool {
    message.origin == Origin::RuntimeData
        && message
            .provenance
            .as_ref()
            .and_then(|p| p.item_type.as_deref())
            == Some(MEMORY_CHANGE_ITEM_TYPE)
}

/// The redacted form of one parsed notice: global rule entries collapse
/// to the placeholder, invalidated global refs drop out, project
/// content passes through unchanged. Wiki update TUPLES carry no
/// content and pass through — but the wiki details DO: a global-scope
/// detail (its summary, its page slugs, its error text) is global
/// knowledge and drops out entirely, and a project detail survives
/// only when its (scope, version) pair matches a wiki update the
/// redacted notice still carries.
/// A notice left with nothing visible at all (every entry was global)
/// keeps exactly one synthetic placeholder update — never a real ref —
/// so its render is a stable, recognizable line that round-trips
/// through export and re-export byte-for-byte.
fn redact_changes(changes: &MemoryChanges) -> MemoryChanges {
    let mut redacted = MemoryChanges::default();
    for (reference, current) in &changes.updates {
        if reference.starts_with("global:") {
            redacted
                .updates
                .push((reference.clone(), json!(GLOBAL_REDACTED)));
        } else {
            redacted.updates.push((reference.clone(), current.clone()));
        }
    }
    for reference in &changes.invalidations {
        if !reference.starts_with("global:") {
            redacted.invalidations.push(reference.clone());
        }
    }
    redacted.wiki_updates = changes.wiki_updates.clone();
    redacted.wiki_details = changes
        .wiki_details
        .iter()
        .filter(|detail| {
            // Strict whitelist — never a blocklist: only a detail of
            // the project's own scope that still matches a surviving
            // wiki update tuple (scope AND version) may leave the
            // machine. Unknown scope shapes and orphan details (their
            // tuple filtered away or never present) drop out here.
            detail.scope.starts_with("project:")
                && redacted
                    .wiki_updates
                    .iter()
                    .any(|(scope, version, _)| *scope == detail.scope && *version == detail.version)
        })
        .cloned()
        .collect();
    if redacted.empty() {
        redacted
            .updates
            .push(("global:".to_owned(), json!(GLOBAL_REDACTED)));
    }
    redacted
}

/// The redacted projection text of one memory-change notice, rebuilt
/// from its TRUSTED structured metadata — never parsed out of the
/// rendered text. A notice whose metadata this version cannot parse
/// shows as the one unrecognized placeholder.
pub(crate) fn redacted_notice_text(message: &ContextMessage) -> String {
    let Some(changes) = MemoryChanges::from_metadata(message.metadata.get("memory_change")) else {
        return UNRECOGNIZED_NOTICE.to_owned();
    };
    redact_changes(&changes).render()
}

/// Redacts one notice message in place for the export projection: the
/// text rebuilt from its metadata AND the memory_change metadata
/// itself replaced by its redacted form — never the unredacted global
/// content, never dropped. The imported session then keeps the full
/// projection semantics: remote history and a re-export still show the
/// project rule bodies, the global placeholders and the message ids,
/// and unrecognized shapes still collapse to the placeholder. The
/// placeholder is a string, not the original rule — unauthorized
/// content never resurrects. `message_ref` stays so the id/ref
/// identity survives.
pub(crate) fn redact_notice_message(message: &mut ContextMessage) {
    let Some(changes) = MemoryChanges::from_metadata(message.metadata.get("memory_change")) else {
        // Unrecognized notices export as the placeholder with no
        // metadata at all — nothing unverifiable leaves the machine.
        for block in &mut message.blocks {
            if let CanonicalBlock::Text { text } = block {
                *text = UNRECOGNIZED_NOTICE.to_owned();
            }
        }
        message.metadata.remove("memory_change");
        return;
    };
    let redacted = redact_changes(&changes);
    let text = redacted.render();
    for block in &mut message.blocks {
        if let CanonicalBlock::Text { text: existing } = block {
            *existing = text.clone();
        }
    }
    message
        .metadata
        .insert("memory_change".into(), redacted.metadata());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{WikiPage, WikiPageHeader};

    fn page(slug: &str, body: &str) -> WikiPage {
        let bytes = format!("+++\ntitle = \"{slug}\"\n+++\n{body}").into_bytes();
        WikiPage {
            slug: slug.to_owned(),
            header: WikiPageHeader {
                title: slug.to_owned(),
                summary: String::new(),
                listed: false,
                sources: Vec::new(),
            },
            body: body.to_owned(),
            content_hash: crate::memory::content_hash(&bytes),
        }
    }

    fn notice_message_for(changes: &MemoryChanges) -> ContextMessage {
        notice_message(MessageId::new(99), "m00099", changes)
    }

    /// P3/C3: metadata written by the pre-detail binary — a bare
    /// `wiki_updates` tuple and nothing else — must still parse and
    /// render byte-identically to the old format, and serializing the
    /// parsed structure must not invent a `wiki_details` key. This is
    /// what keeps old sessions from re-notifying an already-notified
    /// version after the upgrade: folding reads the same tuples either
    /// way.
    #[test]
    fn p3_old_wiki_notice_metadata_parses_and_renders_unchanged() {
        let old_metadata: Value = serde_json::from_str(
            r#"{"version":1,"changes":{"updates":[],"invalidations":[],"wiki_updates":[["project:k",3,"cv"]]}}"#,
        )
        .unwrap();
        let changes =
            MemoryChanges::from_metadata(Some(&old_metadata)).expect("pre-detail metadata parses");
        assert_eq!(
            changes.render(),
            "[wiki] project:k updated to v0003; search with search_context when needed",
            "the detail-less line is byte-identical to the old format"
        );
        assert!(changes.wiki_details.is_empty());
        let reserialized = changes.metadata();
        assert!(
            reserialized["changes"].get("wiki_details").is_none(),
            "no detail key materializes on re-serialization: {reserialized}"
        );
    }

    /// P3/C3: the slug cap lives in the persisted metadata itself —
    /// twelve changed pages persist at most eight slugs, the rest
    /// counting into `more`, and the rendered line says so.
    #[test]
    fn p3_page_cap_enforced_in_metadata() {
        let pages = PageChanges {
            added: (0..12).map(|index| format!("page-{index:02}")).collect(),
            ..Default::default()
        };
        let capped = cap_page_changes(pages);
        let listed = capped.added.len() + capped.updated.len() + capped.removed.len();
        assert_eq!(listed, 8, "the lists cap at eight slugs in total");
        assert_eq!(capped.more, 4, "the overflow counts into more");
        assert_eq!(capped.added[0], "page-00");
        let mut changes = MemoryChanges::default();
        changes
            .wiki_updates
            .push(("project:k".to_owned(), 2, Some("cv2".to_owned())));
        changes.wiki_details.push(WikiUpdateDetail {
            scope: "project:k".to_owned(),
            version: 2,
            summary: "many pages".to_owned(),
            pages: Some(capped),
            error: None,
        });
        let rendered = changes.render();
        assert!(
            rendered.contains("added page-00") && rendered.contains(" (+4 more pages)"),
            "the render names the cap overflow: {rendered}"
        );
        // Serialization round-trip keeps the capped shape — nothing
        // re-expands beyond it.
        let reparsed = MemoryChanges::from_metadata(Some(&changes.metadata()))
            .expect("the capped metadata round-trips");
        let pages = reparsed.wiki_details[0].pages.as_ref().unwrap();
        assert_eq!(
            pages.added.len() + pages.updated.len() + pages.removed.len(),
            8
        );
        assert_eq!(pages.more, 4);
    }

    /// P3/C3: summaries are display-sanitized — newlines and control
    /// characters collapse to single spaces, the text caps at the
    /// length limit, and anything the secret scanner fires on is
    /// replaced by the sentinel instead of traveling at all.
    #[test]
    fn p3_summary_sanitized_and_secret_masked() {
        let multiline = sanitize_notice_text(
            "first line\nsecond line\ttabbed\x07bell  spaced",
            SUMMARY_CHAR_CAP,
            SECRET_MASKED_SUMMARY,
        );
        assert_eq!(multiline, "first line second line tabbed bell spaced");
        let long = sanitize_notice_text(&"x".repeat(300), SUMMARY_CHAR_CAP, SECRET_MASKED_SUMMARY);
        assert!(
            long.chars().count() <= SUMMARY_CHAR_CAP && long.ends_with('…'),
            "the summary caps at the length limit with an ellipsis: {}",
            long.len()
        );
        let secret = sanitize_notice_text(
            "deploy with sk-abcdefghijklmnopqrstuvwxyz inside",
            SUMMARY_CHAR_CAP,
            SECRET_MASKED_SUMMARY,
        );
        assert_eq!(secret, SECRET_MASKED_SUMMARY);
        // A secret hidden behind whitespace normalization is still
        // caught: the check runs on the original text.
        let split = sanitize_notice_text(
            "key\nsk-abcdefghijklmnopqrstuvwxyz",
            SUMMARY_CHAR_CAP,
            SECRET_MASKED_SUMMARY,
        );
        assert_eq!(split, SECRET_MASKED_SUMMARY);
        // Regression: a key written directly against Chinese text has
        // no whitespace or punctuation before it — the ASCII boundary
        // must still fire (the Unicode boundary treated CJK as word
        // characters and silently passed these).
        for cjk_adjacent in [
            "更新了密钥sk-1234567890abcdef123456",
            "配置ghp_1234567890abcdef123456",
            "泄露AKIAIOSFODNN7EXAMPLE说明",
        ] {
            assert_eq!(
                sanitize_notice_text(cjk_adjacent, SUMMARY_CHAR_CAP, SECRET_MASKED_SUMMARY),
                SECRET_MASKED_SUMMARY,
                "a key adjacent to Chinese text is masked: {cjk_adjacent}"
            );
        }
        // …while the same ASCII boundary never fires inside an
        // English word: `ask-…` is prose, not a token.
        let prose = sanitize_notice_text(
            "please ask-1234567890abcdef123456 for help",
            SUMMARY_CHAR_CAP,
            SECRET_MASKED_SUMMARY,
        );
        assert_eq!(
            prose, "please ask-1234567890abcdef123456 for help",
            "a substring inside an English word is not a secret"
        );
    }

    /// P3/C3: the redacted projection drops global-scope details
    /// entirely — summary, slugs and error text — and keeps only
    /// project details whose (scope, version) still has a surviving
    /// wiki update tuple.
    #[test]
    fn p3_redact_keeps_only_project_details_matching_kept_updates() {
        let mut changes = MemoryChanges::default();
        changes
            .wiki_updates
            .push(("global".to_owned(), 4, Some("gcv".to_owned())));
        changes
            .wiki_updates
            .push(("project:k".to_owned(), 2, Some("pcv".to_owned())));
        // A surviving wiki update tuple of the UNKNOWN scope — same
        // scope name, same version — so the unknown-scope detail below
        // is dropped by the `project:` whitelist itself, not merely
        // for lacking a matching tuple.
        changes
            .wiki_updates
            .push(("other".to_owned(), 2, Some("ocv".to_owned())));
        changes.wiki_details.push(WikiUpdateDetail {
            scope: "global".to_owned(),
            version: 4,
            summary: "global-secret-summary".to_owned(),
            pages: Some(PageChanges {
                added: vec!["global-secret-slug".to_owned()],
                updated: Vec::new(),
                removed: Vec::new(),
                more: 0,
            }),
            error: Some("global-secret-error".to_owned()),
        });
        changes.wiki_details.push(WikiUpdateDetail {
            scope: "project:k".to_owned(),
            version: 2,
            summary: "project summary".to_owned(),
            pages: None,
            error: None,
        });
        // Whitelist coverage: every detail shape that must NOT survive
        // — an unknown scope (with its tuple present, isolating the
        // whitelist check itself), a project detail whose scope or
        // version matches no surviving tuple, and an orphan with no
        // tuple at all. Each carries a unique marker string.
        for (scope, version, marker) in [
            ("other", 2, "marker-unknown-scope"),
            ("project:other-project", 2, "marker-foreign-project"),
            ("project:k", 9, "marker-wrong-version"),
            ("project:k", 7, "marker-orphan-detail"),
        ] {
            changes.wiki_details.push(WikiUpdateDetail {
                scope: scope.to_owned(),
                version,
                summary: marker.to_owned(),
                pages: None,
                error: None,
            });
        }
        let message = notice_message_for(&changes);
        let redacted = redacted_notice_text(&message);
        for forbidden in [
            "global-secret-summary",
            "global-secret-slug",
            "global-secret-error",
            "marker-unknown-scope",
            "marker-foreign-project",
            "marker-wrong-version",
            "marker-orphan-detail",
        ] {
            assert!(
                !redacted.contains(forbidden),
                "the redacted text never carries {forbidden}: {redacted}"
            );
        }
        assert!(
            redacted.contains("project summary"),
            "the project detail survives: {redacted}"
        );
        // The structural counterpart: exactly the one matching project
        // detail survives in the redacted metadata.
        let redacted_changes = redact_changes(&changes);
        assert_eq!(
            redacted_changes.wiki_details.len(),
            1,
            "only the project:k v2 detail survives the whitelist: {:?}",
            redacted_changes.wiki_details
        );
        assert_eq!(redacted_changes.wiki_details[0].scope, "project:k");
        assert_eq!(redacted_changes.wiki_details[0].version, 2);
        // The redacted in-place export form drops the metadata keys
        // too, so the stored metadata itself carries nothing global.
        let mut exported = notice_message_for(&changes);
        redact_notice_message(&mut exported);
        let metadata_text = serde_json::to_string(&exported.metadata.get("memory_change")).unwrap();
        for forbidden in [
            "global-secret-summary",
            "global-secret-slug",
            "global-secret-error",
        ] {
            assert!(
                !metadata_text.contains(forbidden),
                "the exported metadata never carries {forbidden}: {metadata_text}"
            );
        }
        assert!(
            metadata_text.contains("project summary"),
            "the project detail survives in metadata: {metadata_text}"
        );
    }

    /// P3/C3: the pure page diff — additions, hash-changed updates and
    /// removals, sorted and keyed by slug.
    #[test]
    fn p3_diff_pages_classifies_by_slug_and_hash() {
        let before = vec![page("keep", "same"), page("move", "old"), page("gone", "x")];
        let after = vec![page("keep", "same"), page("move", "new"), page("born", "y")];
        let diff = diff_pages(&before, &after);
        assert_eq!(diff.added, vec!["born".to_owned()]);
        assert_eq!(diff.updated, vec!["move".to_owned()]);
        assert_eq!(diff.removed, vec!["gone".to_owned()]);
        assert_eq!(diff.more, 0);
        // Identical page sets diff to nothing at all.
        let same = diff_pages(&before, &before);
        assert!(
            same.added.is_empty() && same.updated.is_empty() && same.removed.is_empty(),
            "no changes for identical versions"
        );
    }

    /// P3/C3: a detail whose page diff is empty says so honestly — the
    /// publication recorded digests without touching pages — and a
    /// read failure rides inside the line instead of blocking it.
    #[test]
    fn p3_render_states_empty_diff_and_error_honestly() {
        let mut changes = MemoryChanges::default();
        changes
            .wiki_updates
            .push(("project:k".to_owned(), 5, Some("cv5".to_owned())));
        changes.wiki_details.push(WikiUpdateDetail {
            scope: "project:k".to_owned(),
            version: 5,
            summary: "recheck only".to_owned(),
            pages: Some(PageChanges::default()),
            error: None,
        });
        let rendered = changes.render();
        assert!(
            rendered.contains("no page changes"),
            "an empty diff never fakes a page list: {rendered}"
        );
        assert!(rendered.contains("recheck only"));
        assert!(
            rendered
                .contains("Search with search_context or read pages with read_context when needed"),
            "the guidance survives: {rendered}"
        );
        // A read failure: the line still renders, error parenthesized.
        changes.wiki_details[0].pages = None;
        changes.wiki_details[0].error = Some("publish.toml unreadable".to_owned());
        let rendered = changes.render();
        assert!(
            rendered.contains(" (failed to read the change summary: publish.toml unreadable)"),
            "the failure is visible in the line: {rendered}"
        );
        // No detail at all: the byte-identical old format.
        changes.wiki_details.clear();
        assert_eq!(
            changes.render(),
            "[wiki] project:k updated to v0005; search with search_context when needed"
        );
    }
}
