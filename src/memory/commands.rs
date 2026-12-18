//! Local user commands do not load model configuration or start workers.
//!
//! Every verb has a typed core the RPC handlers call directly; the
//! terminal-facing `command` is the same verbs serialized into the
//! historical display document, byte-for-byte what it always was.
use crate::memory::{MemoryService, Scope};
use crate::project::{ProjectIdentity, RuagentPaths};
use serde_json::Value;
use std::io::{self, IsTerminal};

/// The wire/protocol `MemoryEntry` of one projection row. `full` is
/// the show shape: body, sources and revision join the list keys.
pub(crate) fn entry_from_row(
    row: &crate::memory::MemoryRow,
    full: bool,
) -> crate::protocol::MemoryEntry {
    crate::protocol::MemoryEntry {
        reference: row.reference.clone(),
        kind: row.kind.clone(),
        title: row.title.clone(),
        status: row.status.clone(),
        updated: row.updated.clone(),
        body: full.then(|| row.body.clone()),
        sources: full.then(|| row.sources.clone()),
        revision: full.then(|| row.revision.clone()),
    }
}

/// The typed `list` answer: rows plus the proposal counters and the
/// scan warnings the projection carried.
pub(crate) struct ListOutcome {
    pub(crate) entries: Vec<crate::protocol::MemoryEntry>,
    pub(crate) pending_proposals: crate::protocol::PendingProposals,
    pub(crate) warnings: Vec<String>,
}

/// The typed `search` answer.
pub(crate) struct SearchOutcome {
    pub(crate) entries: Vec<crate::protocol::MemoryEntry>,
    pub(crate) warnings: Vec<String>,
}

/// What one invocation selects: the scopes the flag admits and the
/// positional words after it.
struct Invocation<'a> {
    action: &'a str,
    scopes: Vec<Scope>,
    rest: Vec<&'a str>,
}

fn parse<'a>(words: &[&'a str]) -> Result<Invocation<'a>, String> {
    let action = words.first().copied().unwrap_or("list");
    let mut scope = None;
    let mut rest = Vec::new();
    let mut index = 1;
    while index < words.len() {
        if words[index] == "--scope" {
            index += 1;
            scope = Some(match words.get(index).copied() {
                Some("global") => Scope::Global,
                Some("project") => Scope::Project,
                _ => return Err("--scope requires global or project".into()),
            });
        } else {
            rest.push(words[index]);
        }
        index += 1;
    }
    let scopes = [Scope::Global, Scope::Project]
        .into_iter()
        .filter(|selected| !scope.is_some_and(|scope| scope != *selected))
        .collect();
    Ok(Invocation {
        action,
        scopes,
        rest,
    })
}

/// The service a user reference selects (`for_user_reference` on the
/// first positional word of show/decide/revoke), so corruption in
/// unrelated projects cannot break an exact read.
fn select_service<'a>(
    service: &'a MemoryService,
    invocation: &Invocation<'_>,
) -> Result<std::borrow::Cow<'a, MemoryService>, String> {
    let reference = if matches!(invocation.action, "show" | "accept" | "reject" | "revoke") {
        invocation.rest.first().copied()
    } else {
        None
    };
    service
        .for_user_reference(reference)
        .map(std::borrow::Cow::Owned)
        .map_err(|error| error.to_string())
}

/// list is the one complete projection; search and show deliberately
/// avoid it — search follows the default searchable projection
/// (§1.3), show reads precisely after validating the scope.
fn full_projection(
    service: &MemoryService,
    scopes: &[Scope],
) -> Result<(Vec<crate::memory::MemoryRow>, Vec<String>), String> {
    let mut rows = Vec::new();
    let mut warnings = Vec::new();
    for selected in scopes {
        let (mut scope_rows, scope_warnings) = service
            .projection(*selected, None)
            .map_err(|e| e.to_string())?;
        rows.append(&mut scope_rows);
        warnings.extend(scope_warnings);
    }
    Ok((rows, warnings))
}

/// The typed `memory/list` core.
pub(crate) fn list(service: &MemoryService, words: &[&str]) -> Result<ListOutcome, String> {
    let invocation = parse(words)?;
    if invocation.action != "list" || !invocation.rest.is_empty() {
        return Err(usage());
    }
    let (rows, warnings) = full_projection(service, &invocation.scopes)?;
    let proposals = |scope_prefix: &str| {
        rows.iter()
            .filter(|row| {
                row.kind == "proposal"
                    && row.status == "active"
                    && row.reference.starts_with(scope_prefix)
            })
            .count() as u64
    };
    Ok(ListOutcome {
        entries: rows.iter().map(|row| entry_from_row(row, false)).collect(),
        pending_proposals: crate::protocol::PendingProposals {
            global: proposals("global:"),
            project: proposals("project:"),
            total: rows
                .iter()
                .filter(|row| row.kind == "proposal" && row.status == "active")
                .count() as u64,
        },
        warnings,
    })
}

/// The typed `memory/search` core.
pub(crate) fn search(service: &MemoryService, words: &[&str]) -> Result<SearchOutcome, String> {
    let invocation = parse(words)?;
    if invocation.action != "search" || invocation.rest.is_empty() {
        return Err(usage());
    }
    let query = invocation.rest.join(" ").to_lowercase();
    let mut entries = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    for selected in &invocation.scopes {
        let (rows, scan_warnings) = service
            .search_rows_warnings(*selected, None)
            .map_err(|e| e.to_string())?;
        warnings.extend(scan_warnings);
        for row in rows {
            if row.matches(&query) {
                entries.push(entry_from_row(&row, false));
            }
        }
    }
    Ok(SearchOutcome { entries, warnings })
}

/// The typed `memory/show` core: scope first, precise read second —
/// corruption in unrelated directories cannot break an exact show,
/// and archived, invalid or digested entries open by reference.
pub(crate) fn show(
    service: &MemoryService,
    words: &[&str],
) -> Result<crate::protocol::MemoryEntry, String> {
    let invocation = parse(words)?;
    if invocation.action != "show" || invocation.rest.len() != 1 {
        return Err(usage());
    }
    // `for_user_reference` narrows the service to the referenced
    // project before the exact read, exactly like the CLI.
    let service = select_service(service, &invocation)?;
    let row = service
        .read_exact(invocation.rest[0], &invocation.scopes)
        .map_err(|e| e.to_string())?;
    Ok(entry_from_row(&row, true))
}

/// What the decision verbs resolve to: the scope, the entry id and
/// the validation outcome of the reference, or the refusal reason.
fn decision_target(
    service: &MemoryService,
    invocation: &Invocation<'_>,
    terminal: bool,
) -> Result<(Scope, String), String> {
    // Scope first, precise read second: a full reference reads
    // exactly its own file, a bare id resolves through a scan
    // restricted to decidable entries — the decision never
    // depends on unrelated notes or the wiki.
    let row = service
        .read_exact_kinds(
            invocation.rest[0],
            &invocation.scopes,
            Some(&[
                crate::memory::Kind::UserRule,
                crate::memory::Kind::Lesson,
                crate::memory::Kind::Proposal,
            ]),
        )
        .map_err(|e| e.to_string())?;
    if row.kind == "wiki" {
        return Err("wiki pages are read-only here; decide/revoke applies to entries".into());
    }
    if !terminal {
        return Err(String::from(
            "accept/reject/revoke requires terminal stdin; this prevents accidental scripts, not same-user impersonation",
        ));
    }
    let selected = if row.reference.starts_with("global:") {
        Scope::Global
    } else {
        Scope::Project
    };
    let id = row.entry_id.clone().expect("entry rows carry their id");
    Ok((selected, id))
}

/// The typed `memory/decide` core (`accept` true, `reject` false).
pub(crate) fn decide(
    service: &MemoryService,
    words: &[&str],
    accept: bool,
    terminal: bool,
) -> Result<crate::memory::MemoryDecideOutcome, String> {
    let invocation = parse(words)?;
    let verb = if accept { "accept" } else { "reject" };
    if invocation.action != verb || invocation.rest.len() != 1 {
        return Err(usage());
    }
    let service = select_service(service, &invocation)?;
    let (scope, id) = decision_target(&service, &invocation, terminal)?;
    service
        .decide(scope, None, &id, accept)
        .map_err(|e| e.to_string())
}

/// The typed `memory/revoke` core.
pub(crate) fn revoke(
    service: &MemoryService,
    words: &[&str],
    terminal: bool,
) -> Result<crate::memory::MemoryRevokeOutcome, String> {
    let invocation = parse(words)?;
    if invocation.action != "revoke" || invocation.rest.len() != 1 {
        return Err(usage());
    }
    let service = select_service(service, &invocation)?;
    let (scope, id) = decision_target(&service, &invocation, terminal)?;
    service.revoke(scope, None, &id).map_err(|e| e.to_string())
}

fn usage() -> String {
    String::from(
        "memory 命令：list、show <引用>、search <词>、accept/reject <提案>、revoke <规则> [--scope global|project]；条目文件直接编辑；做梦由后台执行（/memory dream 或桌面做梦页）",
    )
}

/// The terminal-facing document of the typed outcomes — exactly the
/// shape the untyped command always emitted.
pub(crate) fn decide_value(outcome: &crate::memory::MemoryDecideOutcome) -> Value {
    serde_json::to_value(crate::protocol::MemoryDecideResult {
        accepted: outcome.accepted,
        lesson_ref: outcome.lesson_ref.clone(),
        proposal_ref: outcome.proposal_ref.clone(),
    })
    .expect("the decide answer is always serializable")
}

pub(crate) fn revoke_value(outcome: &crate::memory::MemoryRevokeOutcome) -> Value {
    serde_json::to_value(crate::protocol::MemoryRevokeResult {
        state: match outcome.state {
            crate::memory::MemoryRevokeState::Unchanged => {
                crate::protocol::MemoryRevokeState::Unchanged
            }
            crate::memory::MemoryRevokeState::Revoked => {
                crate::protocol::MemoryRevokeState::Revoked
            }
        },
        reference: outcome.reference.clone(),
    })
    .expect("the revoke answer is always serializable")
}

pub(crate) fn command(
    service: &MemoryService,
    words: &[&str],
    terminal: bool,
) -> Result<Value, String> {
    let invocation = parse(words)?;
    match invocation.action {
        "list" if invocation.rest.is_empty() => {
            let outcome = list(service, words)?;
            serde_json::to_value(crate::protocol::MemoryListResult {
                entries: outcome.entries,
                pending_proposals: Some(outcome.pending_proposals),
                warnings: Some(outcome.warnings),
            })
            .map_err(|error| error.to_string())
        }
        "search" if !invocation.rest.is_empty() => {
            let outcome = search(service, words)?;
            serde_json::to_value(crate::protocol::MemorySearchResult {
                entries: outcome.entries,
                warnings: Some(outcome.warnings),
            })
            .map_err(|error| error.to_string())
        }
        "show" if invocation.rest.len() == 1 => {
            serde_json::to_value(show(service, words)?).map_err(|error| error.to_string())
        }
        "accept" | "reject" if invocation.rest.len() == 1 => Ok(decide_value(&decide(
            service,
            words,
            invocation.action == "accept",
            terminal,
        )?)),
        "revoke" if invocation.rest.len() == 1 => {
            Ok(revoke_value(&revoke(service, words, terminal)?))
        }
        _ => Err(usage()),
    }
}

pub(crate) fn handle(
    args: &[String],
    paths: &RuagentPaths,
    project: &ProjectIdentity,
) -> io::Result<bool> {
    if args.first().map(String::as_str) != Some("memory")
        || args.get(1).map(String::as_str) == Some("dream")
    {
        return Ok(false);
    }
    let words = args[1..].iter().map(String::as_str).collect::<Vec<_>>();
    let service = MemoryService::new(paths, project);
    service.ensure_global_wiki().map_err(io::Error::other)?;
    let result = command(&service, &words, io::stdin().is_terminal()).map_err(io::Error::other)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).map_err(io::Error::other)?
    );
    Ok(true)
}
