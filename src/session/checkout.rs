//! Isolated checkout management: managed worktrees under
//! `canonical($RUAGENT_HOME)/w/<session-id>` on branch `ruagent/<session-id>`,
//! created once at session creation or fork and removed with the session.
//!
//! Only Git's machine interfaces are used; the environment variables
//! `GIT_DIR`, `GIT_WORK_TREE`, `GIT_COMMON_DIR` and `GIT_INDEX_FILE` are
//! cleared for every invocation so a caller inside a Git hook or an odd
//! shell cannot redirect the commands. Exit codes distinguish three cases:
//! 0 and 1 are answers (`git config --get` missing a key exits 1, so does
//! `merge-base --is-ancestor` for a non-ancestor, `symbolic-ref -q` for a
//! detached HEAD and `rev-parse --verify -q` for a missing ref); anything
//! above is an error carrying the command and stderr. `worktree list
//! --porcelain -z` requires Git >= 2.36.

use crate::project::{ProjectIdentity, RuagentPaths};
use crate::session::SessionCheckout;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) fn branch_ref(session_id: &str) -> String {
    format!("refs/heads/ruagent/{session_id}")
}

fn git_command(directory: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(directory)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE");
    command
}

struct GitRun {
    code: i32,
    stdout: Vec<u8>,
    stderr: String,
}

fn run_git(directory: &Path, args: &[&str]) -> io::Result<GitRun> {
    let output = git_command(directory, args).output().map_err(|error| {
        io::Error::other(format!(
            "cannot run git -C {} {}: {error}",
            directory.display(),
            args.join(" ")
        ))
    })?;
    Ok(GitRun {
        code: output.status.code().unwrap_or(-1),
        stdout: output.stdout,
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    })
}

fn failed(directory: &Path, args: &[&str], run: &GitRun) -> io::Error {
    io::Error::other(format!(
        "git -C {} {} failed (exit {}){}",
        directory.display(),
        args.join(" "),
        run.code,
        if run.stderr.is_empty() {
            String::new()
        } else {
            format!(": {}", run.stderr)
        }
    ))
}

/// Exit 0 → `true`, exit 1 → `false`, anything else is an error.
pub(crate) fn git_check(directory: &Path, args: &[&str]) -> io::Result<bool> {
    let run = run_git(directory, args)?;
    match run.code {
        0 => Ok(true),
        1 => Ok(false),
        _ => Err(failed(directory, args, &run)),
    }
}

/// Exit 0 → stdout, exit 1 or missing-ref style failure of a `-q` probe →
/// `None`, anything else is an error. Only for probes documented to use
/// exit 1 as the negative answer.
fn git_probe(directory: &Path, args: &[&str]) -> io::Result<Option<Vec<u8>>> {
    let run = run_git(directory, args)?;
    match run.code {
        0 => Ok(Some(run.stdout)),
        1 => Ok(None),
        _ => Err(failed(directory, args, &run)),
    }
}

/// Exit 0 → stdout or an error. For commands where exit 1 is always a
/// failure.
fn git_required(directory: &Path, args: &[&str]) -> io::Result<Vec<u8>> {
    let run = run_git(directory, args)?;
    if run.code == 0 {
        Ok(run.stdout)
    } else {
        Err(failed(directory, args, &run))
    }
}

fn first_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_owned()
}

// ---------- porcelain parsing ----------

/// One record of `git worktree list --porcelain -z`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorktreeRecord {
    pub(crate) path: PathBuf,
    pub(crate) head: Option<String>,
    pub(crate) branch: Option<String>,
    pub(crate) detached: bool,
    pub(crate) locked: bool,
    pub(crate) prunable: bool,
}

/// Parses the NUL-terminated porcelain format of git-worktree(1):
/// attributes are `key value` (or a bare key) lines, records are separated
/// by an empty token. Unknown keys are ignored.
pub(crate) fn parse_worktree_list(bytes: &[u8]) -> io::Result<Vec<WorktreeRecord>> {
    let mut records = Vec::new();
    let mut current: Option<WorktreeRecord> = None;
    for token in bytes.split(|byte| *byte == 0) {
        if token.is_empty() {
            if let Some(record) = current.take() {
                records.push(record);
            }
            continue;
        }
        let line = std::str::from_utf8(token).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "worktree list is not UTF-8")
        })?;
        let (key, value) = match line.split_once(' ') {
            Some((key, value)) => (key, value),
            None => (line, ""),
        };
        match key {
            "worktree" => {
                if let Some(record) = current.take() {
                    records.push(record);
                }
                current = Some(WorktreeRecord {
                    path: PathBuf::from(value),
                    head: None,
                    branch: None,
                    detached: false,
                    locked: false,
                    prunable: false,
                });
            }
            "HEAD" => {
                if let Some(record) = current.as_mut() {
                    record.head = Some(value.to_owned());
                }
            }
            "branch" => {
                if let Some(record) = current.as_mut() {
                    record.branch = Some(value.to_owned());
                }
            }
            "detached" => {
                if let Some(record) = current.as_mut() {
                    record.detached = true;
                }
            }
            "locked" => {
                if let Some(record) = current.as_mut() {
                    record.locked = true;
                }
            }
            "prunable" => {
                if let Some(record) = current.as_mut() {
                    record.prunable = true;
                }
            }
            _ => {}
        }
    }
    if let Some(record) = current.take() {
        records.push(record);
    }
    if records.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "git worktree list --porcelain produced no records",
        ));
    }
    Ok(records)
}

fn worktree_list(root: &Path) -> io::Result<Vec<WorktreeRecord>> {
    let bytes = git_required(root, &["worktree", "list", "--porcelain", "-z"])?;
    parse_worktree_list(&bytes)
}

// ---------- paths ----------

/// `canonical($RUAGENT_HOME)/w` WITHOUT resolving it, so symlink checks
/// can look at the namespace root itself instead of whatever it points
/// at (the home is canonical first, so only the final component is in
/// question).
pub(crate) fn unresolved_worktree_root(paths: &RuagentPaths) -> io::Result<PathBuf> {
    Ok(fs::canonicalize(paths.root())?.join("w"))
}

/// `canonical($RUAGENT_HOME)/w`. Creates `w` when missing; the canonical
/// home itself must already be resolvable. A `w` that is a symlink — to
/// anything, even inside the home — is refused before creation, because
/// checkouts created through it would land outside the managed namespace
/// while their recorded paths claim to be inside it.
pub(crate) fn worktree_root(paths: &RuagentPaths) -> io::Result<PathBuf> {
    let w = unresolved_worktree_root(paths)?;
    match fs::symlink_metadata(&w) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "the managed worktree directory {} is a symlink; it is never followed — remove it after inspection",
                    w.display()
                ),
            ));
        }
        Ok(meta) if !meta.is_dir() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "the managed worktree path {} exists but is not a directory",
                    w.display()
                ),
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!("cannot inspect {}: {error}", w.display()),
            ));
        }
    }
    fs::create_dir_all(&w)?;
    fs::canonicalize(&w)
}

/// `canonical($RUAGENT_HOME)/w` when the home exists; `None` when it does
/// not (nothing can be managed yet). Other I/O failures are errors.
fn existing_worktree_root(paths: &RuagentPaths) -> io::Result<Option<PathBuf>> {
    let home = match fs::canonicalize(paths.root()) {
        Ok(home) => home,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let w = home.join("w");
    match fs::canonicalize(&w) {
        Ok(w) => Ok(Some(w)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// The outcome of a non-following stat of one path: `Missing` only for a
/// real NotFound — a type mismatch is NEVER missing, and other I/O
/// errors propagate instead of guessing.
enum PathStat {
    Symlink,
    Directory,
    Other,
    Missing,
}

fn stat_no_follow(path: &Path) -> io::Result<PathStat> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Ok(PathStat::Symlink),
        Ok(meta) if meta.is_dir() => Ok(PathStat::Directory),
        Ok(_) => Ok(PathStat::Other),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(PathStat::Missing),
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!("cannot inspect {}: {error}", path.display()),
        )),
    }
}

/// The expected checkout path of a session id, given the canonical `w`.
pub(crate) fn checkout_path(worktree_root: &Path, session_id: &str) -> PathBuf {
    worktree_root.join(session_id)
}

/// Refuse paths inside the managed worktree namespace for anything but an
/// isolated session's own runtime: project discovery, local creation,
/// remote grant roots, project import and migration sources. A missing
/// home means nothing is managed; other I/O failures are reported.
pub(crate) fn refuse_managed(paths: &RuagentPaths, path: &Path) -> io::Result<()> {
    let Some(w) = existing_worktree_root(paths)? else {
        return Ok(());
    };
    let canonical = match fs::canonicalize(path) {
        Ok(canonical) => canonical,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // A not-yet-existing path can still be inside the namespace by
            // its literal shape; compare against the parent that exists.
            let mut probe = path.to_path_buf();
            loop {
                match fs::canonicalize(&probe) {
                    Ok(base) => {
                        let suffix = path.strip_prefix(&probe).unwrap_or(Path::new(""));
                        break base.join(suffix);
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        if !probe.pop() {
                            return Ok(());
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        Err(error) => return Err(error),
    };
    if !canonical.starts_with(&w) {
        return Ok(());
    }
    let relative = canonical.strip_prefix(&w).unwrap_or(Path::new(""));
    let sid = relative
        .components()
        .next()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .unwrap_or_default();
    // Find the owning project's main directory for the message.
    let mut owner = String::from("unknown project");
    if uuid::Uuid::parse_str(&sid).is_ok()
        && let Ok((project, metadata)) = find_session(paths, &sid)
    {
        owner = format!("project {} ({})", project.root.display(), metadata.title);
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "{} is the managed isolated checkout of session {sid} of {owner}; \
             open that session instead of using the checkout path directly",
            path.display()
        ),
    ))
}

fn find_session(
    paths: &RuagentPaths,
    sid: &str,
) -> io::Result<(ProjectIdentity, crate::session::SessionMetadata)> {
    let projects = paths.root().join("projects");
    for entry in fs::read_dir(&projects)? {
        let entry = entry?;
        let candidate = entry
            .path()
            .join("sessions")
            .join(sid)
            .join("metadata.json");
        if candidate.exists() {
            return crate::session::locate(paths, &entry.file_name().to_string_lossy(), sid);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("no session {sid} in this home"),
    ))
}

// ---------- verify ----------

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CheckoutState {
    /// Verified consistent: registered exactly once, on the session's own
    /// branch, both sides of the registration pointing at each other.
    Present { head: String },
    /// Verifiably removed: the directory, its admin entry and every
    /// registration are gone; the branch may or may not survive.
    Gone,
}

fn anomaly(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// Verifies the managed checkout of an isolated session against both the
/// file system and the repository's worktree registration. Anything that
/// is neither cleanly `Present` nor cleanly `Gone` is an anomaly error —
/// deletion and opening stop there, nothing is silently repaired.
pub(crate) fn verify(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    session_id: &str,
    checkout: &SessionCheckout,
) -> io::Result<CheckoutState> {
    let w = unresolved_worktree_root(paths)?;
    let expected = checkout_path(&w, session_id);
    if Path::new(&checkout.path) != expected {
        return Err(anomaly(format!(
            "checkout path {} is not the expected {}",
            checkout.path,
            expected.display()
        )));
    }
    // The namespace root is checked WITHOUT following links: a symlink
    // w/ makes every recorded path a lie, a missing w/ only means the
    // empty namespace directory was removed — a legitimately Gone
    // session must still verify against its registrations instead of
    // erroring (and must never recreate w/).
    match stat_no_follow(&w)? {
        PathStat::Symlink => {
            return Err(anomaly(format!(
                "the managed worktree directory {} is a symlink",
                w.display()
            )));
        }
        PathStat::Other => {
            return Err(anomaly(format!(
                "the managed worktree path {} exists but is not a directory",
                w.display()
            )));
        }
        PathStat::Directory => {}
        PathStat::Missing => {}
    }
    let p = PathBuf::from(&checkout.path);
    let p_status = match stat_no_follow(&p)? {
        PathStat::Symlink => {
            return Err(anomaly(format!(
                "the checkout path {} is a symlink",
                p.display()
            )));
        }
        PathStat::Other => {
            return Err(anomaly(format!(
                "the checkout path {} exists but is not a directory; stopping for manual inspection",
                p.display()
            )));
        }
        PathStat::Directory => PStatus::Directory,
        PathStat::Missing => PStatus::Missing,
    };
    // The main repository must still be the one the checkout was created
    // from: the recorded admin git-dir is `<common>/worktrees/<name>`.
    let recorded_common = Path::new(&checkout.git_dir)
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| {
            anomaly(format!(
                "recorded git_dir {} has no common-dir shape",
                checkout.git_dir
            ))
        })?;
    let common_probe = git_probe(
        &project.root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let main_common = common_probe
        .as_deref()
        .map(first_line)
        .filter(|line| !line.is_empty());
    let common_matches = match (main_common.as_deref(), recorded_common) {
        (Some(actual), recorded) => {
            let actual_path = Path::new(actual);
            let actual_canonical =
                fs::canonicalize(actual_path).unwrap_or_else(|_| actual_path.to_path_buf());
            let recorded_canonical =
                fs::canonicalize(recorded).unwrap_or_else(|_| recorded.to_path_buf());
            actual_canonical == recorded_canonical || actual_path == recorded
        }
        _ => false,
    };
    if !common_matches {
        return Err(anomaly(format!(
            "the main repository at {} is no longer the repository this checkout belongs to \
             (recorded common dir {}, current {:?}); stopping for manual inspection",
            project.root.display(),
            recorded_common.display(),
            main_common
        )));
    }
    let records = worktree_list(&project.root)?;
    let branch = branch_ref(session_id);
    let at_p: Vec<&WorktreeRecord> = records.iter().filter(|record| record.path == p).collect();
    let on_branch: Vec<&WorktreeRecord> = records
        .iter()
        .filter(|record| record.branch.as_deref() == Some(branch.as_str()))
        .collect();
    // The admin entry is probed without following links: only NotFound
    // means it is gone; a regular file (or anything non-directory) at
    // the admin location is an anomaly, never silent "missing".
    let git_dir_exists = match stat_no_follow(Path::new(&checkout.git_dir))? {
        PathStat::Directory => true,
        PathStat::Missing => false,
        PathStat::Symlink | PathStat::Other => {
            return Err(anomaly(format!(
                "the admin entry {} exists but is not a directory; stopping for manual inspection",
                checkout.git_dir
            )));
        }
    };
    match p_status {
        PStatus::Missing => {
            if at_p.is_empty() && !git_dir_exists && on_branch.is_empty() {
                return Ok(CheckoutState::Gone);
            }
            let mut detail = format!("the checkout directory {} is missing but", p.display());
            if !at_p.is_empty() {
                detail.push_str(
                    " the repository still registers it — if it was moved, move it back or run \
                     `git worktree repair <new path>`; to discard the registration run \
                     `git -C <project root> worktree remove <path>`;",
                );
            }
            if git_dir_exists {
                detail.push_str(" its admin entry still exists;");
            }
            if !on_branch.is_empty() {
                detail.push_str(" its branch is checked out elsewhere;");
            }
            Err(anomaly(format!("{detail} nothing was deleted")))
        }
        PStatus::Directory => {
            let head = verify_present_facts(&project.root, &p, session_id, &checkout.git_dir)?;
            Ok(CheckoutState::Present { head })
        }
    }
}

/// The repository-side identity facts of a managed checkout: registered
/// exactly once at P, never locked or prunable, on the session's own
/// branch in exactly one worktree — and that one IS P. `prepare` and
/// `rollback` share this with `verify` so a created tree is published
/// only as what the invariant demands, and a rollback only touches what
/// still IS that checkout: a HEAD OID alone never proves identity —
/// another branch can point at the same commit.
fn verify_registration_facts(root: &Path, p: &Path, session_id: &str) -> io::Result<()> {
    let records = worktree_list(root)?;
    let branch = branch_ref(session_id);
    let at_p: Vec<&WorktreeRecord> = records.iter().filter(|record| record.path == p).collect();
    let on_branch: Vec<&WorktreeRecord> = records
        .iter()
        .filter(|record| record.branch.as_deref() == Some(branch.as_str()))
        .collect();
    if at_p.len() != 1 {
        return Err(anomaly(format!(
            "the checkout {} is registered {} times in the repository; manual repair required",
            p.display(),
            at_p.len()
        )));
    }
    let record = at_p[0];
    if record.branch.as_deref() != Some(branch.as_str()) || record.locked || record.prunable {
        return Err(anomaly(format!(
            "the checkout {} registration is unexpected (branch {:?}, locked {}, prunable {}); \
             manual repair required",
            p.display(),
            record.branch,
            record.locked,
            record.prunable
        )));
    }
    if on_branch.len() != 1 || on_branch[0].path != p {
        return Err(anomaly(format!(
            "the branch {branch} is checked out in {} worktrees; \
             a force-added second registration makes this checkout unsafe to delete",
            on_branch.len()
        )));
    }
    Ok(())
}

/// Canonicalize-for-comparison: a path that does not resolve is compared
/// verbatim, never silently equal.
fn canonical_or_verbatim(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Probes `--git-common-dir` of a repository or worktree, canonicalized
/// for comparison. Missing/unparseable output is an error, never a guess.
fn probe_common_dir(directory: &Path) -> io::Result<PathBuf> {
    let probe = git_probe(
        directory,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?
    .map(|bytes| first_line(&bytes))
    .filter(|line| !line.is_empty())
    .ok_or_else(|| {
        anomaly(format!(
            "cannot resolve the common dir of {}",
            directory.display()
        ))
    })?;
    Ok(canonical_or_verbatim(&probe))
}

/// The complete checkout identity evidence shared by `prepare`, `verify`
/// and `rollback` — everything that proves P is THE managed worktree of
/// this session in THIS repository, independently of any recorded path:
///
/// 1. repository side (`verify_registration_facts`): registered exactly
///    once at P, never locked/prunable, on the session's own branch in
///    exactly one worktree — and that one IS P;
/// 2. P is a worktree of THIS repository: the canonical common dir
///    probed in P equals the canonical common dir probed in the main
///    root — the main repository is the independent anchor, a same-named
///    branch in a different repository never satisfies it;
/// 3. the admin dir is DERIVED from that anchor (`<common>/worktrees/
///    <sid>`), never read out of P and trusted — and then both sides of
///    the bidirectional registration must point at it: P's own
///    `--absolute-git-dir` AND the `gitdir:` back-pointer in P's `.git`
///    file;
/// 4. the worktree HEAD is the session's own branch resolving to a real
///    commit.
///
/// Returns the derived admin dir and the HEAD commit. Any probe failure
/// is an error with its real cause; nothing is guessed.
/// Scans the repository's real `<common>/worktrees/` registrations for
/// the UNIQUE admin entry whose `gitdir` back-pointer (canonicalized)
/// points at `p_dot_git`. This is the repository-side evidence of the
/// bidirectional registration: Git is free to assign a numeric suffix
/// to the admin directory name when the same basename is taken, so the
/// name is never assumed — the back-pointer is the identity. Zero or
/// multiple matches are anomalies, never guesses.
fn find_admin_entry(main_common: &Path, p_dot_git: &Path) -> io::Result<PathBuf> {
    let worktrees = main_common.join("worktrees");
    let entries = match fs::read_dir(&worktrees) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(anomaly(format!(
                "the repository has no worktree admin entries at {}; \
                 the registration is destroyed",
                worktrees.display()
            )));
        }
        Err(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!("cannot scan {}: {error}", worktrees.display()),
            ));
        }
    };
    let expected = canonical_or_verbatim(p_dot_git);
    let mut matches = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("cannot enumerate {}: {error}", worktrees.display()),
            )
        })?;
        let back_pointer = entry.path().join("gitdir");
        let Ok(back) = fs::read_to_string(&back_pointer) else {
            // An entry without a readable back-pointer is not evidence
            // for this checkout — foreign or destroyed registrations
            // simply do not match.
            continue;
        };
        let target = back.lines().next().unwrap_or("").trim();
        if target.is_empty() {
            continue;
        }
        let target_path = if Path::new(target).is_absolute() {
            PathBuf::from(target)
        } else {
            entry.path().join(target)
        };
        if canonical_or_verbatim(&target_path) == expected {
            matches.push(canonical_or_verbatim(entry.path()));
        }
    }
    match matches.len() {
        1 => Ok(matches.remove(0)),
        0 => Err(anomaly(format!(
            "no worktree admin entry in {} back-points at {}; \
             the registration and the checkout do not agree on each other",
            worktrees.display(),
            expected.display()
        ))),
        count => Err(anomaly(format!(
            "{count} worktree admin entries in {} back-point at {}; \
             the registration is corrupt",
            worktrees.display(),
            expected.display()
        ))),
    }
}

fn checkout_identity(root: &Path, p: &Path, session_id: &str) -> io::Result<(PathBuf, String)> {
    verify_registration_facts(root, p, session_id)?;
    let branch = branch_ref(session_id);
    let main_common = probe_common_dir(root)?;
    let p_common = probe_common_dir(p)?;
    if p_common != main_common {
        return Err(anomaly(format!(
            "the checkout {} belongs to common dir {} but the repository at {} uses {}; \
             it is not a worktree of this repository",
            p.display(),
            p_common.display(),
            root.display(),
            main_common.display()
        )));
    }
    // The .git file inside P must be a regular file — a symlink is
    // never followed into, a directory means the linkage is destroyed.
    let dot_git = p.join(".git");
    match stat_no_follow(&dot_git)? {
        PathStat::Other => {}
        PathStat::Directory => {
            return Err(anomaly(format!(
                "{} is a directory; a linked worktree must have a .git FILE",
                dot_git.display()
            )));
        }
        PathStat::Symlink => {
            return Err(anomaly(format!(
                "{} is a symlink; stopping for manual inspection",
                dot_git.display()
            )));
        }
        PathStat::Missing => {
            return Err(anomaly(format!(
                "{} does not exist; the checkout's registration is destroyed",
                dot_git.display()
            )));
        }
    }
    // The admin dir is discovered from the repository's own worktree
    // registrations, never read out of the checkout and trusted and
    // never ASSUMED to be named after the session: Git assigns a
    // numeric suffix when the same basename is already taken by a
    // legitimate detached worktree (a `<sid>` entry elsewhere makes
    // this checkout's admin `<sid>1`). The repository-side evidence is
    // the UNIQUE admin entry whose `gitdir` back-pointer, canonicalized,
    // points back at P/.git — zero or multiple matches are anomalies.
    // The scan runs only after the .git shape check: canonicalizing
    // through a symlinked .git would resolve to the wrong target.
    let admin = find_admin_entry(&main_common, &dot_git)?;
    // The forward direction of the registration: P's own git-dir
    // resolution must point at the same admin entry.
    let actual_git_dir = git_probe(p, &["rev-parse", "--absolute-git-dir"])?
        .map(|bytes| first_line(&bytes))
        .filter(|line| !line.is_empty())
        .ok_or_else(|| anomaly(format!("cannot resolve the admin dir of {}", p.display())))?;
    let actual_git_dir = canonical_or_verbatim(&actual_git_dir);
    if actual_git_dir != admin {
        return Err(anomaly(format!(
            "the checkout {} points at admin dir {} but this repository's registration for it is {}",
            p.display(),
            actual_git_dir.display(),
            admin.display()
        )));
    }
    let head_ref = git_probe(p, &["symbolic-ref", "-q", "HEAD"])?
        .map(|bytes| first_line(&bytes))
        .unwrap_or_default();
    if head_ref != branch {
        return Err(anomaly(format!(
            "the checkout {} is on {head_ref:?} instead of {branch}",
            p.display()
        )));
    }
    let head = git_probe(p, &["rev-parse", "--verify", "HEAD"])?
        .map(|bytes| first_line(&bytes))
        .unwrap_or_default();
    if head.is_empty() {
        return Err(anomaly(format!(
            "the checkout {} has no HEAD commit",
            p.display()
        )));
    }
    Ok((admin, head))
}

/// The checkout-side identity facts on top of the repository-side ones:
/// the shared complete identity evidence holds and the derived admin dir
/// is the recorded one. Returns the HEAD commit.
fn verify_present_facts(
    root: &Path,
    p: &Path,
    session_id: &str,
    recorded_git_dir: &str,
) -> io::Result<String> {
    let (admin, head) = checkout_identity(root, p, session_id)?;
    let recorded = canonical_or_verbatim(recorded_git_dir);
    if admin != recorded {
        return Err(anomaly(format!(
            "the checkout {} belongs to admin dir {} but {} was recorded",
            p.display(),
            admin.display(),
            recorded.display()
        )));
    }
    Ok(head)
}

enum PStatus {
    Directory,
    Missing,
}

// ---------- creation ----------

/// Creates the branch and the worktree of an isolated session. Pure
/// validation belongs to the caller; this function assumes `base` is a
/// full commit OID of the project's repository. On failure after the
/// branch exists the rollback rules apply: a clean, untouched tree at the
/// base commit is removed together with the branch (conditional on the
/// branch still pointing at `base`); anything else is reported as
/// leftover and never force-removed.
pub(crate) fn prepare(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    session_id: &str,
    base: &str,
) -> io::Result<SessionCheckout> {
    let root = &project.root;
    // The overlap check runs BEFORE anything is created: canonical(home)
    // and the canonical project root must not contain each other — a
    // project inside the home (even outside w/) is as unsound as a home
    // inside the repository, and the check must not first leave a stray
    // w/ inside the very repository it protects. Both sides are resolved
    // so a root that merely REACHES the repository through a symlink
    // cannot slip past the comparison.
    let home = fs::canonicalize(paths.root())?;
    let resolved_root = fs::canonicalize(root).unwrap_or_else(|_| root.clone());
    if home.starts_with(&resolved_root) || resolved_root.starts_with(&home) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "the ruagent home {} and the project root {} overlap",
                home.display(),
                resolved_root.display()
            ),
        ));
    }
    let w = worktree_root(paths)?;
    let p = checkout_path(&w, session_id);
    // P must never have existed: an equally named directory or symlink is
    // refused and never touched.
    match fs::symlink_metadata(&p) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{} already exists; it is left untouched and nothing was created",
                    p.display()
                ),
            ));
        }
        Err(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!("cannot inspect {}: {error}", p.display()),
            ));
        }
    }
    let branch = branch_ref(session_id);
    let short = branch.strip_prefix("refs/heads/").unwrap_or(&branch);
    // Winning the branch name is part of the creation: if it exists, this
    // session cannot have it.
    git_required(root, &["branch", "--no-track", "--", short, base]).map_err(|error| {
        io::Error::other(format!(
            "cannot create branch {branch} at {base}: {error}; nothing was created"
        ))
    })?;
    let p_text = p.to_string_lossy().into_owned();
    if let Err(error) = git_required(root, &["worktree", "add", "--", &p_text, short]) {
        // The add failed. If the tree never appeared, the branch is
        // removed again — but freeing ANY ref first requires enumerating
        // every worktree registration: a same-named branch checked out
        // elsewhere must never be deleted underneath its user. The OID
        // condition alone does not protect a checked-out branch.
        let still_absent = matches!(
            fs::symlink_metadata(&p),
            Err(missing) if missing.kind() == io::ErrorKind::NotFound
        ) && !worktree_list(root)
            .map(|records| records.iter().any(|record| record.path == p))
            .unwrap_or(true);
        if still_absent {
            return Err(io::Error::other(
                match cleanup_failed_add(root, session_id, base) {
                    FailedAddCleanup::Removed => format!(
                        "git worktree add failed: {error}; the branch was removed again, nothing remains"
                    ),
                    FailedAddCleanup::CheckedOutElsewhere => format!(
                        "git worktree add failed: {error}; the branch {branch} is checked out in another worktree \
                     (or its registrations cannot be read) — it is NOT removed and needs manual inspection"
                    ),
                    FailedAddCleanup::DeleteFailed => format!(
                        "git worktree add failed: {error}; the branch {branch} could not be removed again and is left at {base}"
                    ),
                },
            ));
        }
        return Err(io::Error::other(format!(
            "git worktree add failed: {error}; leftover state is NOT removed: \
             path {}, its registration and branch {branch} need manual inspection",
            p.display()
        )));
    }
    // After the add, the managed namespace is re-checked without
    // following links before anything is published: a swapped symlink
    // makes every fact that follows a lie.
    if let Err(error) = prepare_namespace_facts(&w, &p) {
        let rollback_note = match rollback(&w, root, &p, session_id, base) {
            Ok(()) => "it was rolled back".to_owned(),
            Err(rollback_error) => format!(
                "the rollback also failed: {rollback_error}; leftover path, registration and branch need manual inspection"
            ),
        };
        return Err(io::Error::other(format!(
            "the managed namespace facts of {} do not hold ({error}); {rollback_note}",
            p.display()
        )));
    }
    // The new checkout is published only when the COMPLETE identity
    // evidence holds for it — unique registration, no lock, exactly one
    // worktree on the branch, P proven a worktree of THIS repository,
    // both directions of the admin registration, HEAD == base. The
    // repository and the bidirectional registration are the independent
    // evidence; nothing read out of P is trusted by itself. Any failure
    // rolls the checkout back, preserving the original prepare error
    // with the independent rollback outcome appended — never overwritten.
    let publish_error = match checkout_identity(root, &p, session_id) {
        Ok((admin, head)) if head == base => {
            return Ok(SessionCheckout {
                path: p.to_string_lossy().into_owned(),
                branch,
                base: base.to_owned(),
                git_dir: admin.to_string_lossy().into_owned(),
            });
        }
        Ok((_, head)) => format!(
            "the new checkout {} is at {head} instead of base {base}",
            p.display()
        ),
        Err(error) => format!(
            "the new checkout {} fails the checkout identity evidence: {error}",
            p.display()
        ),
    };
    let rollback_note = match rollback(&w, root, &p, session_id, base) {
        Ok(()) => "it was rolled back".to_owned(),
        Err(rollback_error) => format!(
            "the rollback also failed: {rollback_error}; leftover path, registration and branch need manual inspection"
        ),
    };
    Err(io::Error::other(format!(
        "{publish_error}; {rollback_note}"
    )))
}

/// The file-system facts of the managed namespace after a worktree add,
/// checked without following links: the namespace root must be a real
/// directory (or legitimately still absent — it is not created by us)
/// and P must be a real directory.
fn prepare_namespace_facts(w: &Path, p: &Path) -> io::Result<()> {
    match stat_no_follow(w)? {
        PathStat::Symlink => {
            return Err(anomaly(format!(
                "the managed worktree directory {} is a symlink",
                w.display()
            )));
        }
        PathStat::Other => {
            return Err(anomaly(format!(
                "the managed worktree path {} exists but is not a directory",
                w.display()
            )));
        }
        PathStat::Directory | PathStat::Missing => {}
    }
    match stat_no_follow(p)? {
        PathStat::Directory => Ok(()),
        PathStat::Symlink => Err(anomaly(format!(
            "the checkout {} is a symlink",
            p.display()
        ))),
        PathStat::Other => Err(anomaly(format!(
            "the checkout {} exists but is not a directory",
            p.display()
        ))),
        PathStat::Missing => Err(anomaly(format!(
            "the checkout {} does not exist after the add",
            p.display()
        ))),
    }
}

/// Removes a freshly created checkout and its branch — only while every
/// fact still matches creation: registered, HEAD at the base commit, no
/// committed or uncommitted changes and no ignored extras. Any deviation
/// is reported as leftover, nothing is force-removed.
/// Test-only probe registry keyed by the canonical project root, the
/// same discipline as the publish probe of `session.rs`: the test
/// installs one synchronous probe for ITS fixture, the rollback invokes
/// it once at the real rollback entry and then finishes naturally —
/// never waiting for the test, no release, no polling. Probes of other
/// fixtures are never consumed. Never compiled into the shipped binary.
#[cfg(test)]
static ROLLBACK_PROBES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, crate::session::PublishProbe>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

#[cfg(test)]
pub(crate) fn install_rollback_probe(
    project_root: &std::path::Path,
    probe: crate::session::PublishProbe,
) {
    let key = project_root.to_string_lossy().into_owned();
    ROLLBACK_PROBES.lock().unwrap().insert(key, probe);
}

/// Removes a freshly created checkout and its branch. `w` is the
/// unresolved managed namespace root (`canonical(home)/w` — callers
/// obtain it from `unresolved_worktree_root`): the namespace is
/// re-checked WITHOUT following links BEFORE P itself, because
/// `symlink_metadata` on P follows intermediate components — a symlink
/// anywhere in `w` would make every subsequent fact a lie.
pub(crate) fn rollback(
    w: &Path,
    root: &Path,
    p: &Path,
    session_id: &str,
    base: &str,
) -> io::Result<()> {
    // The managed namespace root first, never following links: symlink
    // or non-directory shapes refuse the rollback entirely — nothing is
    // operated on under a path that might not be the real namespace.
    // A missing w means there is nothing to roll back at all.
    match stat_no_follow(w)? {
        PathStat::Symlink => {
            return Err(io::Error::other(format!(
                "rollback of {} refused: the managed worktree directory {} is a symlink; \
                 the scene is preserved for manual inspection",
                p.display(),
                w.display()
            )));
        }
        PathStat::Other => {
            return Err(io::Error::other(format!(
                "rollback of {} refused: the managed worktree path {} exists but is not a directory; \
                 the scene is preserved for manual inspection",
                p.display(),
                w.display()
            )));
        }
        PathStat::Missing => {
            return Err(io::Error::other(format!(
                "rollback of {} refused: the managed worktree directory {} does not exist; \
                 the scene is preserved for manual inspection",
                p.display(),
                w.display()
            )));
        }
        PathStat::Directory => {}
    }
    #[cfg(test)]
    {
        let key = root.to_string_lossy().into_owned();
        let probe = ROLLBACK_PROBES.lock().unwrap().remove(&key);
        if let Some(probe) = probe {
            probe();
        }
    }
    // Identity is re-verified from scratch, independently of how the
    // checkout looked at creation time. Every fact is reported with its
    // real value or its real refusal reason; a fact that was never
    // tested is `unknown`, NEVER fabricated as false.
    // - path: P itself a real, non-symlink directory;
    // - identity: the complete shared evidence — unique registration on
    //   the session's own branch in exactly one worktree (which IS P),
    //   P proven a worktree of THIS repository through the common dirs,
    //   both directions of the admin registration;
    // - head: the worktree HEAD resolves and equals the base commit;
    // - dirty/ignored: only evaluated when identity holds (a checkout
    //   that is not ours is never scanned). Comparing HEAD to the base
    //   OID alone proves nothing: another branch can point at the same
    //   commit, and removing that checkout would destroy work that was
    //   never ours.
    enum Fact {
        Yes,
        No(String),
        Unknown,
    }
    impl Fact {
        fn display(&self) -> String {
            match self {
                Fact::Yes => "yes".to_owned(),
                Fact::No(reason) => format!("no ({reason})"),
                Fact::Unknown => "unknown (never tested)".to_owned(),
            }
        }
    }
    let mut untestable = false;
    let path_fact = match stat_no_follow(p) {
        Ok(PathStat::Directory) => Fact::Yes,
        Ok(PathStat::Missing) => Fact::No("the path does not exist".to_owned()),
        Ok(PathStat::Symlink) => Fact::No("the path is a symlink".to_owned()),
        Ok(PathStat::Other) => Fact::No("the path exists but is not a directory".to_owned()),
        Err(error) => {
            untestable = true;
            Fact::No(format!("the path cannot be inspected: {error}"))
        }
    };
    let testable = matches!(path_fact, Fact::Yes) && !untestable;
    let (identity_fact, head_fact) = if testable {
        match checkout_identity(root, p, session_id) {
            Ok((_, head)) => (
                Fact::Yes,
                if head == base {
                    Fact::Yes
                } else {
                    Fact::No(format!("HEAD is {head} instead of base {base}"))
                },
            ),
            Err(error) => (
                Fact::No(error.to_string()),
                // HEAD was never established against a proven checkout.
                Fact::Unknown,
            ),
        }
    } else {
        (Fact::Unknown, Fact::Unknown)
    };
    let (dirty_fact, ignored_fact) =
        if matches!((&identity_fact, &head_fact), (Fact::Yes, Fact::Yes)) {
            match (status_bytes(p), ignored_bytes(p)) {
                (Ok(status), Ok(ignored)) => (
                    if status.is_empty() {
                        Fact::Yes
                    } else {
                        Fact::No("the worktree has uncommitted changes".to_owned())
                    },
                    if ignored.is_empty() {
                        Fact::Yes
                    } else {
                        Fact::No("the worktree has ignored extra files".to_owned())
                    },
                ),
                (status, ignored) => {
                    let first_error = status.err().or(ignored.err());
                    let reason = first_error
                        .map(|error| format!("the worktree state cannot be read: {error}"))
                        .unwrap_or_default();
                    (Fact::No(reason.clone()), Fact::No(reason))
                }
            }
        } else {
            (Fact::Unknown, Fact::Unknown)
        };
    let clean = matches!(
        (
            &path_fact,
            &identity_fact,
            &head_fact,
            &dirty_fact,
            &ignored_fact
        ),
        (Fact::Yes, Fact::Yes, Fact::Yes, Fact::Yes, Fact::Yes)
    );
    if !clean {
        return Err(io::Error::other(format!(
            "rollback of {} refused: real directory {}, identity {}, HEAD at base {}, \
             clean worktree {}, no ignored files {}; \
             the scene is preserved: leftover path {}, its registration and branch {} need manual inspection",
            p.display(),
            path_fact.display(),
            identity_fact.display(),
            head_fact.display(),
            dirty_fact.display(),
            ignored_fact.display(),
            p.display(),
            branch_ref(session_id)
        )));
    }
    let p_text = p.to_string_lossy().into_owned();
    git_required(root, &["worktree", "remove", "--", &p_text]).map_err(|error| {
        io::Error::other(format!(
            "rollback of {} failed at worktree remove: {error}; leftover path, registration and branch {} need manual inspection",
            p.display(),
            branch_ref(session_id)
        ))
    })?;
    // The ref is only freed once NO remaining worktree has it checked
    // out: a force-added second registration elsewhere must not lose
    // its branch underneath it.
    if branch_checked_out(root, &branch_ref(session_id))? {
        return Err(io::Error::other(format!(
            "rollback of {} removed the worktree but the branch {} is still checked out in another worktree; \
             the branch is leftover state and needs manual inspection",
            p.display(),
            branch_ref(session_id)
        )));
    }
    let outcome = delete_branch_conditional(root, session_id, base)?;
    if outcome.deleted {
        return Ok(());
    }
    // The worktree is gone; the branch surviving its conditional delete
    // is reported as leftover, never swallowed or reduced to a log line.
    let detail = if outcome.stderr.is_empty() {
        String::new()
    } else {
        format!(" (git: {})", outcome.stderr)
    };
    Err(io::Error::other(format!(
        "rollback of {} removed the worktree but the branch {} survived its conditional delete{detail}; \
         the branch is leftover state and needs manual inspection",
        p.display(),
        branch_ref(session_id)
    )))
}

#[cfg(test)]
pub(crate) fn rollback_for_test(
    root: &Path,
    p: &Path,
    session_id: &str,
    base: &str,
) -> io::Result<()> {
    let w = p
        .parent()
        .expect("the checkout path has a parent")
        .to_path_buf();
    rollback(&w, root, p, session_id, base)
}

/// `update-ref --no-deref -d refs/heads/ruagent/<sid> <expected_tip>`:
/// deletes the branch only while it still points at the commit the caller
/// confirmed. `--no-deref` keeps a symref from being followed. Returns
/// whether the branch is gone afterwards.
pub(crate) struct ConditionalDelete {
    pub(crate) deleted: bool,
    /// Git's stderr when the conditional delete did not apply — the
    /// reason (tip moved, ref locked) the caller reports, never dropped.
    pub(crate) stderr: String,
}

pub(crate) fn delete_branch_conditional(
    root: &Path,
    session_id: &str,
    expected_tip: &str,
) -> io::Result<ConditionalDelete> {
    let reference = branch_ref(session_id);
    let run = run_git(
        root,
        &["update-ref", "--no-deref", "-d", &reference, expected_tip],
    )?;
    let stderr = run.stderr.clone();
    if run.code == 0 {
        return Ok(ConditionalDelete {
            deleted: true,
            stderr,
        });
    }
    // A failure is never fatal to the caller: the branch is retained and
    // reported, stderr included. Only a spawn error (io) propagates.
    Ok(ConditionalDelete {
        deleted: false,
        stderr,
    })
}

/// The outcome of freeing a branch whose worktree add failed.
#[derive(Debug)]
enum FailedAddCleanup {
    /// The conditional delete applied; nothing remains.
    Removed,
    /// The branch is checked out in another worktree, or the
    /// registrations cannot be read: it is NEVER deleted underneath a
    /// user — the OID condition alone does not protect a checked-out
    /// branch.
    CheckedOutElsewhere,
    /// The conditional delete itself did not apply (tip moved, lock).
    DeleteFailed,
}

/// Frees the branch of a worktree add that produced nothing: before ANY
/// ref release, every worktree registration is enumerated so the branch
/// is only conditionally deleted when nothing else has it checked out.
fn cleanup_failed_add(root: &Path, session_id: &str, base: &str) -> FailedAddCleanup {
    let branch = branch_ref(session_id);
    let elsewhere = branch_checked_out(root, &branch).unwrap_or(true);
    if elsewhere {
        return FailedAddCleanup::CheckedOutElsewhere;
    }
    match delete_branch_conditional(root, session_id, base) {
        Ok(outcome) if outcome.deleted => FailedAddCleanup::Removed,
        _ => FailedAddCleanup::DeleteFailed,
    }
}

pub(crate) fn branch_tip(root: &Path, session_id: &str) -> io::Result<Option<String>> {
    let reference = branch_ref(session_id);
    Ok(
        git_probe(root, &["rev-parse", "--verify", "-q", &reference])?
            .map(|bytes| first_line(&bytes))
            .filter(|line| !line.is_empty()),
    )
}

/// Raw `git status --porcelain=v1 -z` bytes of a checkout: untracked files
/// included, submodules not ignored. The config of the repository or user
/// must not be able to hide untracked files.
fn status_bytes(p: &Path) -> io::Result<Vec<u8>> {
    git_required(
        p,
        &[
            "-c",
            "status.showUntrackedFiles=all",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )
}

fn ignored_bytes(p: &Path) -> io::Result<Vec<u8>> {
    git_required(
        p,
        &[
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ],
    )
}

/// Every worktree registration of the repository, for post-removal
/// rechecks.
pub(crate) fn registrations(root: &Path) -> io::Result<Vec<WorktreeRecord>> {
    worktree_list(root)
}

/// Whether any worktree of the repository currently has `reference`
/// checked out.
pub(crate) fn branch_checked_out(root: &Path, reference: &str) -> io::Result<bool> {
    Ok(worktree_list(root)?
        .iter()
        .any(|record| record.branch.as_deref() == Some(reference)))
}

/// The raw porcelain status bytes of a checkout (untracked included,
/// submodules not ignored, config-proof).
pub(crate) fn status_bytes_of(p: &Path) -> io::Result<Vec<u8>> {
    status_bytes(p)
}

/// `git status --short` display lines, capped by the caller.
pub(crate) fn status_short(p: &Path) -> io::Result<Vec<String>> {
    let bytes = git_required(
        p,
        &[
            "-c",
            "status.showUntrackedFiles=all",
            "status",
            "--short",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )?;
    Ok(String::from_utf8_lossy(&bytes)
        .lines()
        .map(str::to_owned)
        .collect())
}

/// Ignored-and-untracked entries of the checkout, for the delete report.
pub(crate) fn ignored_entries(p: &Path) -> io::Result<Vec<String>> {
    let bytes = ignored_bytes(p)?;
    Ok(bytes
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| String::from_utf8_lossy(entry).into_owned())
        .collect())
}

/// Whether a Git operation is in progress in the checkout: merge, cherry
/// pick, revert, bisect, rebase or sequencer state exists. Each name is
/// resolved through `rev-parse --git-path` so worktree-specific admin
/// paths are honored.
pub(crate) fn git_operation_in_progress(p: &Path) -> io::Result<Option<String>> {
    for name in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_LOG",
        "rebase-merge",
        "rebase-apply",
        "sequencer",
    ] {
        let resolved = git_probe(p, &["rev-parse", "--git-path", name])?
            .map(|bytes| first_line(&bytes))
            .unwrap_or_default();
        if resolved.is_empty() {
            continue;
        }
        // Only NotFound means absent: a dangling symlink COUNTS as
        // present (git writes plain files here, so any symlink is
        // foreign and suspicious), and other stat failures are I/O
        // errors, never a silent "no operation in progress".
        match stat_no_follow(Path::new(&resolved))? {
            PathStat::Missing => {}
            PathStat::Symlink | PathStat::Directory | PathStat::Other => {
                return Ok(Some(name.to_owned()));
            }
        }
    }
    Ok(None)
}

/// The HEAD state of the main directory. Unborn (a branch with no
/// commit yet) is distinguished from detached: both refuse the merge
/// proof, but the report must say which one it is — and `rev-parse
/// --verify -q` keeps a missing commit (exit 1) apart from a Git
/// execution error (128+), which propagates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MainHead {
    Unborn { name: String },
    Detached,
    Branch { name: String, oid: String },
}

pub(crate) fn main_head_state(root: &Path) -> io::Result<MainHead> {
    let Some(name) = git_probe(root, &["symbolic-ref", "-q", "HEAD"])?
        .map(|bytes| first_line(&bytes))
        .filter(|line| !line.is_empty())
    else {
        return Ok(MainHead::Detached);
    };
    let oid = git_probe(root, &["rev-parse", "--verify", "-q", "HEAD"])?
        .map(|bytes| first_line(&bytes))
        .filter(|line| !line.is_empty());
    match oid {
        Some(oid) => Ok(MainHead::Branch { name, oid }),
        None => Ok(MainHead::Unborn { name }),
    }
}

/// `symbolic-ref -q HEAD` of the main directory plus the commit it points
/// at; `None` when detached or unborn.
pub(crate) fn main_checkout_target(root: &Path) -> io::Result<Option<(String, String)>> {
    match main_head_state(root)? {
        MainHead::Branch { name, oid } => Ok(Some((name, oid))),
        MainHead::Detached | MainHead::Unborn { .. } => Ok(None),
    }
}

/// Whether `ancestor` is an ancestor of `descendant` (or equal).
pub(crate) fn is_ancestor(root: &Path, ancestor: &str, descendant: &str) -> io::Result<bool> {
    git_check(root, &["merge-base", "--is-ancestor", ancestor, descendant])
}

/// `rev-list --count <from>..<to>` for display; `None` when either side is
/// missing.
pub(crate) fn ahead_count(root: &Path, from: &str, to: &str) -> io::Result<Option<u64>> {
    let range = format!("{from}..{to}");
    let run = run_git(root, &["rev-list", "--count", &range])?;
    if run.code != 0 {
        return Ok(None);
    }
    Ok(first_line(&run.stdout).parse::<u64>().ok())
}

/// `config --get branch.ruagent/<sid>.merge`: whether the branch has an
/// upstream configured.
pub(crate) fn branch_upstream_set(root: &Path, session_id: &str) -> io::Result<bool> {
    let key = format!("branch.ruagent/{session_id}.merge");
    git_check(root, &["config", "--get", &key])
}

/// Removes the branch configuration section after the branch itself was
/// deleted; a failure is a warning, never fatal.
pub(crate) fn remove_branch_config(root: &Path, session_id: &str) -> io::Result<()> {
    let section = format!("branch.ruagent/{session_id}");
    let run = run_git(root, &["config", "--remove-section", &section])?;
    if run.code == 0 {
        Ok(())
    } else {
        Err(failed(
            root,
            &["config", "--remove-section", &section],
            &run,
        ))
    }
}

/// `git worktree remove [--force] -- <path>`.
pub(crate) fn worktree_remove(root: &Path, p: &Path, force: bool) -> io::Result<()> {
    let p_text = p.to_string_lossy().into_owned();
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push("--");
    args.push(&p_text);
    git_required(root, &args).map(|_| ())
}

/// `git rev-parse --verify -q HEAD^{commit}` of the main directory;
/// `None` when there is no commit yet, Git execution errors propagate.
pub(crate) fn main_head_commit(root: &Path) -> io::Result<Option<String>> {
    Ok(
        git_probe(root, &["rev-parse", "--verify", "-q", "HEAD^{commit}"])?
            .map(|bytes| first_line(&bytes))
            .filter(|line| !line.is_empty()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::ProjectIdentity;

    /// A temporary home + git project fixture, canonicalized (macOS /var
    /// is /private/var). Git operations run against the real binary.
    pub(crate) struct GitFixture {
        pub(crate) root: PathBuf,
        pub(crate) project_root: PathBuf,
        pub(crate) paths: RuagentPaths,
        pub(crate) project: ProjectIdentity,
    }

    pub(crate) fn run(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    impl GitFixture {
        pub(crate) fn new() -> Self {
            let base = std::env::temp_dir().join(format!("ruagent-fx-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&base).unwrap();
            let base = fs::canonicalize(base).unwrap();
            let home = base.join("home");
            let project_root = base.join("project");
            std::fs::create_dir_all(&home).unwrap();
            std::fs::create_dir_all(&project_root).unwrap();
            run(&project_root, &["init", "-b", "main"]);
            run(&project_root, &["config", "user.email", "test@example.com"]);
            run(&project_root, &["config", "user.name", "Test"]);
            std::fs::write(project_root.join("file.txt"), "one\n").unwrap();
            run(&project_root, &["add", "."]);
            run(&project_root, &["commit", "-m", "initial"]);
            let paths = RuagentPaths::from_root_for_test(home.clone());
            let project = ProjectIdentity::from_recorded_root(&project_root, true).unwrap();
            Self {
                root: base,
                project_root,
                paths,
                project,
            }
        }

        pub(crate) fn head(&self) -> String {
            let output = Command::new("git")
                .arg("-C")
                .arg(&self.project_root)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        }

        pub(crate) fn commit(&self, name: &str, content: &str) -> String {
            std::fs::write(self.project_root.join(name), content).unwrap();
            run(&self.project_root, &["add", "."]);
            run(&self.project_root, &["commit", "-m", name]);
            self.head()
        }
    }

    impl Drop for GitFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn porcelain_parses_records() {
        let sample = b"worktree /repo\0HEAD abc123\0branch refs/heads/main\0\0worktree /repo/w1\0HEAD def456\0branch refs/heads/ruagent/x\0locked\0\0worktree /repo/w2\0HEAD 000000\0detached\0prunable\0\0";
        let records = parse_worktree_list(sample).unwrap();
        assert_eq!(records.len(), 3);
        assert_eq!(records[0].branch.as_deref(), Some("refs/heads/main"));
        assert!(records[1].locked);
        assert!(records[2].detached);
        assert!(records[2].prunable);
    }

    #[test]
    fn porcelain_ignores_unknown_keys() {
        let sample = b"worktree /repo\0HEAD abc\0branch refs/heads/main\0foobar something\0\0";
        let records = parse_worktree_list(sample).unwrap();
        assert_eq!(records.len(), 1);
    }

    #[test]
    fn prepare_creates_verified_checkout() {
        let fixture = GitFixture::new();
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        // A dirty file in the main directory must NOT travel.
        std::fs::write(fixture.project_root.join("dirty.txt"), "uncommitted").unwrap();
        let checkout = prepare(&fixture.paths, &fixture.project, &sid, &base).unwrap();
        let p = PathBuf::from(&checkout.path);
        assert!(p.is_dir());
        assert_eq!(checkout.branch, format!("refs/heads/ruagent/{sid}"));
        assert_eq!(checkout.base, base);
        assert!(checkout.path.contains("/w/"));
        assert!(!p.join("dirty.txt").exists());
        assert!(p.join("file.txt").exists());
        let state = verify(&fixture.paths, &fixture.project, &sid, &checkout).unwrap();
        assert!(matches!(state, CheckoutState::Present { .. }));
        assert!(status_bytes(&p).unwrap().is_empty() && ignored_bytes(&p).unwrap().is_empty());
    }

    #[test]
    fn prepare_refuses_existing_path() {
        let fixture = GitFixture::new();
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        let w = worktree_root(&fixture.paths).unwrap();
        let p = w.join(&sid);
        std::fs::create_dir_all(&p).unwrap();
        let sentinel = p.join("sentinel");
        std::fs::write(&sentinel, "keep").unwrap();
        let error = prepare(&fixture.paths, &fixture.project, &sid, &base).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        // Untouched.
        assert_eq!(fs::read(&sentinel).unwrap(), b"keep");
        // No branch created.
        assert_eq!(branch_tip(&fixture.project_root, &sid).unwrap(), None);
    }

    #[test]
    fn prepare_refuses_branch_name_conflict() {
        let fixture = GitFixture::new();
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        run(
            &fixture.project_root,
            &["branch", &format!("ruagent/{sid}")],
        );
        assert!(prepare(&fixture.paths, &fixture.project, &sid, &base).is_err());
        // The pre-existing branch is untouched.
        assert!(branch_tip(&fixture.project_root, &sid).unwrap().is_some());
    }

    #[test]
    fn rollback_removes_untouched_checkout() {
        let fixture = GitFixture::new();
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        let checkout = prepare(&fixture.paths, &fixture.project, &sid, &base).unwrap();
        let p = PathBuf::from(&checkout.path);
        rollback_for_test(&fixture.project_root, &p, &sid, &base).unwrap();
        assert!(!p.exists());
        assert_eq!(branch_tip(&fixture.project_root, &sid).unwrap(), None);
        assert!(
            registrations(&fixture.project_root)
                .unwrap()
                .iter()
                .all(|record| record.path != p)
        );
    }

    #[test]
    fn rollback_refuses_dirty_checkout() {
        let fixture = GitFixture::new();
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        let checkout = prepare(&fixture.paths, &fixture.project, &sid, &base).unwrap();
        let p = PathBuf::from(&checkout.path);
        std::fs::write(p.join("new-file.txt"), "data").unwrap();
        assert!(rollback_for_test(&fixture.project_root, &p, &sid, &base).is_err());
        // Nothing removed.
        assert!(p.exists());
        assert!(branch_tip(&fixture.project_root, &sid).unwrap().is_some());
    }

    #[test]
    fn rollback_refuses_ignored_leftovers() {
        let fixture = GitFixture::new();
        std::fs::write(fixture.project_root.join(".gitignore"), "*.log\n").unwrap();
        run(&fixture.project_root, &["add", ".gitignore"]);
        run(&fixture.project_root, &["commit", "-m", "ignore"]);
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        let checkout = prepare(&fixture.paths, &fixture.project, &sid, &base).unwrap();
        let p = PathBuf::from(&checkout.path);
        std::fs::write(p.join("hook-output.log"), "generated").unwrap();
        assert!(rollback_for_test(&fixture.project_root, &p, &sid, &base).is_err());
    }

    #[test]
    fn conditional_branch_delete_respects_tip() {
        let fixture = GitFixture::new();
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        prepare(&fixture.paths, &fixture.project, &sid, &base).unwrap();
        // Tip moved: the conditional delete with the old oid fails, the
        // new tip survives.
        let p = checkout_path(&worktree_root(&fixture.paths).unwrap(), &sid);
        std::fs::write(p.join("f.txt"), "x").unwrap();
        run(&p, &["add", "."]);
        run(&p, &["config", "user.email", "test@example.com"]);
        run(&p, &["config", "user.name", "Test"]);
        run(&p, &["commit", "-m", "advance"]);
        assert!(
            !delete_branch_conditional(&fixture.project_root, &sid, &base)
                .unwrap()
                .deleted
        );
        let tip = branch_tip(&fixture.project_root, &sid).unwrap().unwrap();
        assert_ne!(tip, base);
        // With the right oid it deletes.
        assert!(
            delete_branch_conditional(&fixture.project_root, &sid, &tip)
                .unwrap()
                .deleted
        );
        assert_eq!(branch_tip(&fixture.project_root, &sid).unwrap(), None);
    }

    #[test]
    fn gone_after_full_removal_verifies_gone() {
        let fixture = GitFixture::new();
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        let checkout = prepare(&fixture.paths, &fixture.project, &sid, &base).unwrap();
        let p = PathBuf::from(&checkout.path);
        worktree_remove(&fixture.project_root, &p, false).unwrap();
        let state = verify(&fixture.paths, &fixture.project, &sid, &checkout).unwrap();
        assert!(matches!(state, CheckoutState::Gone));
    }

    #[test]
    fn missing_directory_with_registration_is_anomaly() {
        let fixture = GitFixture::new();
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        let checkout = prepare(&fixture.paths, &fixture.project, &sid, &base).unwrap();
        let p = PathBuf::from(&checkout.path);
        // rm -rf underneath git: the registration remains.
        fs::remove_dir_all(&p).unwrap();
        let error = verify(&fixture.paths, &fixture.project, &sid, &checkout).unwrap_err();
        assert!(error.to_string().contains("missing"), "{error}");
    }

    #[test]
    fn moved_checkout_is_anomaly() {
        let fixture = GitFixture::new();
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        let checkout = prepare(&fixture.paths, &fixture.project, &sid, &base).unwrap();
        let p = PathBuf::from(&checkout.path);
        let moved = fixture.root.join("moved-away");
        fs::rename(&p, &moved).unwrap();
        assert!(verify(&fixture.paths, &fixture.project, &sid, &checkout).is_err());
    }

    #[test]
    fn branch_checked_out_twice_is_anomaly() {
        let fixture = GitFixture::new();
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        let checkout = prepare(&fixture.paths, &fixture.project, &sid, &base).unwrap();
        let second = fixture.root.join("force-second");
        run(
            &fixture.project_root,
            &[
                "worktree",
                "add",
                "--force",
                second.to_str().unwrap(),
                &format!("ruagent/{sid}"),
            ],
        );
        assert!(verify(&fixture.paths, &fixture.project, &sid, &checkout).is_err());
    }

    #[test]
    fn detached_head_is_anomaly() {
        let fixture = GitFixture::new();
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        let checkout = prepare(&fixture.paths, &fixture.project, &sid, &base).unwrap();
        let p = PathBuf::from(&checkout.path);
        run(&p, &["checkout", "--detach", "HEAD"]);
        assert!(verify(&fixture.paths, &fixture.project, &sid, &checkout).is_err());
    }

    #[test]
    fn refuse_managed_rejects_inside_w() {
        let fixture = GitFixture::new();
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        let checkout = prepare(&fixture.paths, &fixture.project, &sid, &base).unwrap();
        assert!(refuse_managed(&fixture.paths, Path::new(&checkout.path)).is_err());
        assert!(refuse_managed(&fixture.paths, &fixture.project_root).is_ok());
    }

    #[test]
    fn overlapping_home_and_project_is_refused() {
        // RUAGENT_HOME inside the repository.
        let base_dir = std::env::temp_dir().join(format!("ruagent-ov-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base_dir).unwrap();
        let base_dir = fs::canonicalize(&base_dir).unwrap();
        let project_root = base_dir.join("project");
        std::fs::create_dir_all(&project_root).unwrap();
        run(&project_root, &["init", "-b", "main"]);
        run(&project_root, &["config", "user.email", "test@example.com"]);
        run(&project_root, &["config", "user.name", "Test"]);
        std::fs::write(project_root.join("f"), "x").unwrap();
        run(&project_root, &["add", "."]);
        run(&project_root, &["commit", "-m", "init"]);
        let home = project_root.join("home-inside");
        std::fs::create_dir_all(&home).unwrap();
        let paths = RuagentPaths::from_root_for_test(home);
        let project = ProjectIdentity::from_recorded_root(&project_root, true).unwrap();
        let sid = uuid::Uuid::new_v4().to_string();
        let output = Command::new("git")
            .arg("-C")
            .arg(&project_root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        let base = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        assert!(prepare(&paths, &project, &sid, &base).is_err());
        let _ = fs::remove_dir_all(&base_dir);
    }

    // ---- creation failure scenarios (plan §4.2 创建) ----

    /// add failure with P never created: the branch is removed again by
    /// OID-conditional delete — nothing remains.
    #[test]
    fn prepare_add_failure_conditionally_removes_branch() {
        let fixture = GitFixture::new();
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        // Make `worktree add` fail before creating anything: the admin
        // directory it must create under .git/worktrees is unwritable.
        let worktrees_admin = fixture.project_root.join(".git").join("worktrees");
        std::fs::create_dir_all(&worktrees_admin).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&worktrees_admin, std::fs::Permissions::from_mode(0o555))
                .unwrap();
        }
        let result = prepare(&fixture.paths, &fixture.project, &sid, &base);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&worktrees_admin, std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        let error = result.expect_err("worktree add must fail behind an index lock");
        let p = checkout_path(&worktree_root(&fixture.paths).unwrap(), &sid);
        assert!(!p.exists(), "P must not exist: {error}");
        // The branch is either gone entirely or the error says it was
        // left; the success path removes it conditionally.
        let branch_exists = git_probe(
            &fixture.project_root,
            &[
                "rev-parse",
                "--verify",
                "-q",
                &format!("refs/heads/ruagent/{sid}"),
            ],
        )
        .unwrap()
        .is_some();
        if error.to_string().contains("the branch was removed again") {
            assert!(
                !branch_exists,
                "branch must be conditionally removed: {error}"
            );
        } else {
            // The kernel is honest either way: no silent state.
            panic!("unexpected error shape: {error}");
        }
    }

    /// A post-checkout hook failing (E2): `worktree add` exits non-zero
    /// AFTER creating the tree — the leftover is reported, never removed.
    #[test]
    fn prepare_hook_failure_reports_leftover_untouched() {
        let fixture = GitFixture::new();
        let hooks = fixture.project_root.join(".git").join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join("post-checkout");
        std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        let result = prepare(&fixture.paths, &fixture.project, &sid, &base);
        std::fs::remove_file(&hook).unwrap();
        let error = result.expect_err("a failing post-checkout hook must fail the add");
        // E2: the tree appeared before the hook ran, so nothing is
        // rolled back — the leftover path is named and kept.
        assert!(
            error.to_string().contains("NOT removed") || error.to_string().contains("leftover"),
            "the failure must report leftover state: {error}"
        );
        let p = checkout_path(&worktree_root(&fixture.paths).unwrap(), &sid);
        // Whatever git left, the kernel did not clean it up.
        let branch_exists = git_probe(
            &fixture.project_root,
            &[
                "rev-parse",
                "--verify",
                "-q",
                &format!("refs/heads/ruagent/{sid}"),
            ],
        )
        .unwrap()
        .is_some();
        assert!(branch_exists, "the branch is part of the reported leftover");
        // Cleanup for the fixture drop.
        if p.exists() {
            let _ = worktree_remove(&fixture.project_root, &p, true);
        }
        let _ = delete_branch_conditional(&fixture.project_root, &sid, &base);
    }

    /// Hook-generated IGNORED content blocks the rollback: the tree is
    /// not force-removed and the branch survives (rollback rules).
    #[test]
    fn rollback_refuses_ignored_hook_content() {
        let fixture = GitFixture::new();
        std::fs::write(fixture.project_root.join(".gitignore"), "*.log\n").unwrap();
        run(&fixture.project_root, &["add", ".gitignore"]);
        run(&fixture.project_root, &["commit", "-m", "ignore"]);
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        let checkout = prepare(&fixture.paths, &fixture.project, &sid, &base).unwrap();
        // Simulated hook output: an ignored file inside the checkout.
        std::fs::write(std::path::Path::new(&checkout.path).join("build.log"), "x").unwrap();
        let result = rollback_for_test(
            &fixture.project_root,
            std::path::Path::new(&checkout.path),
            &sid,
            &base,
        );
        let error = result.expect_err("rollback must refuse a tree with ignored content");
        assert!(error.to_string().contains("refused"), "{error}");
        assert!(
            std::path::Path::new(&checkout.path).exists(),
            "the tree is never force-removed"
        );
        assert!(
            git_probe(
                &fixture.project_root,
                &[
                    "rev-parse",
                    "--verify",
                    "-q",
                    &format!("refs/heads/ruagent/{sid}")
                ]
            )
            .unwrap()
            .is_some(),
            "the branch survives a refused rollback"
        );
        let _ = worktree_remove(
            &fixture.project_root,
            std::path::Path::new(&checkout.path),
            true,
        );
        let _ = delete_branch_conditional(&fixture.project_root, &sid, &base);
    }

    /// v2→v2 rollback: the base commit is NOT the main directory's HEAD
    /// (it is the source branch's tip). The OID-conditional delete still
    /// succeeds because it compares the branch tip, not HEAD ancestry —
    /// the exact reason `branch -d` is never used.
    #[test]
    fn rollback_conditional_delete_works_off_main_head() {
        let fixture = GitFixture::new();
        // Move main ahead so B is behind.
        let base = fixture.head();
        fixture.commit("later.txt", "later");
        let sid = uuid::Uuid::new_v4().to_string();
        let checkout = prepare(&fixture.paths, &fixture.project, &sid, &base).unwrap();
        let result = rollback_for_test(
            &fixture.project_root,
            std::path::Path::new(&checkout.path),
            &sid,
            &base,
        );
        assert!(
            result.is_ok(),
            "rollback must succeed off the main HEAD: {result:?}"
        );
        assert!(
            git_probe(
                &fixture.project_root,
                &[
                    "rev-parse",
                    "--verify",
                    "-q",
                    &format!("refs/heads/ruagent/{sid}")
                ]
            )
            .unwrap()
            .is_none(),
            "the branch must be gone after rollback"
        );
    }

    /// Rollback whose worktree removal succeeds but whose branch
    /// survives the conditional delete (here: a planted ref lock file,
    /// the same shape as `delete_branch_lock_retains_branch…`) must
    /// return Err — naming the surviving branch and carrying git's
    /// stderr — never Ok with an eprintln. The worktree is already gone
    /// at that point; the branch is the reported leftover.
    #[test]
    fn rollback_branch_lock_is_an_error_naming_the_leftover() {
        let fixture = GitFixture::new();
        let base = fixture.head();
        let sid = uuid::Uuid::new_v4().to_string();
        let checkout = prepare(&fixture.paths, &fixture.project, &sid, &base).unwrap();
        // Plant the lock AFTER prepare so the conditional delete inside
        // rollback fails with git's own stderr.
        let output = Command::new("git")
            .arg("-C")
            .arg(&fixture.project_root)
            .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
            .output()
            .unwrap();
        let common = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let lock = std::path::PathBuf::from(&common)
            .join("refs/heads/ruagent")
            .join(format!("{sid}.lock"));
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        std::fs::write(&lock, "lock").unwrap();
        let result = rollback_for_test(
            &fixture.project_root,
            std::path::Path::new(&checkout.path),
            &sid,
            &base,
        );
        let error = result.expect_err("a surviving branch must make rollback fail, never Ok");
        let text = error.to_string();
        assert!(
            text.contains(&format!("refs/heads/ruagent/{sid}")),
            "the error names the surviving branch: {text}"
        );
        assert!(
            text.contains("cannot lock ref") || text.contains("git: "),
            "the error carries git's stderr: {text}"
        );
        // The worktree itself was removed before the branch step.
        assert!(
            !std::path::Path::new(&checkout.path).exists(),
            "the worktree is already gone when the branch survives"
        );
        assert!(
            git_probe(
                &fixture.project_root,
                &[
                    "rev-parse",
                    "--verify",
                    "-q",
                    &format!("refs/heads/ruagent/{sid}")
                ]
            )
            .unwrap()
            .is_some(),
            "the branch really survives"
        );
        // Cleanup so the fixture's drop can remove the tree.
        std::fs::remove_file(&lock).unwrap();
        let _ = delete_branch_conditional(&fixture.project_root, &sid, &base);
    }

    /// The home living INSIDE the repository is refused before anything
    /// is created — and no stray w/ directory appears in the repository.
    #[test]
    fn prepare_refuses_home_inside_repository() {
        let fixture = GitFixture::new();
        let evil_home = fixture.project_root.join("nested-home");
        std::fs::create_dir_all(&evil_home).unwrap();
        let paths = RuagentPaths::from_root_for_test(evil_home.clone());
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        let result = prepare(&paths, &fixture.project, &sid, &base);
        assert!(
            result.is_err(),
            "home inside the repository must be refused"
        );
        assert!(
            !evil_home.join("w").exists(),
            "the refusal must not first create w/ inside the repository"
        );
        assert!(
            git_probe(
                &fixture.project_root,
                &[
                    "rev-parse",
                    "--verify",
                    "-q",
                    &format!("refs/heads/ruagent/{sid}")
                ]
            )
            .unwrap()
            .is_none(),
            "no branch may exist"
        );
    }

    /// stage1 review P1: a `w/` that is a symlink is refused BEFORE
    /// anything is created — checkouts made through it would land
    /// outside the managed namespace while their recorded paths claim
    /// to be inside it.
    #[test]
    fn prepare_refuses_symlinked_worktree_root() {
        let fixture = GitFixture::new();
        let w = fixture.paths.root().canonicalize().unwrap().join("w");
        let shadow = fixture.root.join("shadow");
        std::fs::create_dir_all(&shadow).unwrap();
        std::os::unix::fs::symlink(&shadow, &w).unwrap();
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        let error = prepare(&fixture.paths, &fixture.project, &sid, &base)
            .expect_err("a symlinked w/ must be refused before creation");
        assert!(error.to_string().contains("symlink"), "{error}");
        assert!(
            git_probe(
                &fixture.project_root,
                &[
                    "rev-parse",
                    "--verify",
                    "-q",
                    &format!("refs/heads/ruagent/{sid}")
                ]
            )
            .unwrap()
            .is_none(),
            "no branch may exist"
        );
        assert!(
            std::fs::read_dir(&shadow).unwrap().next().is_none(),
            "nothing may be created through the symlink"
        );
    }

    /// stage1 review P1: rollback refuses when the checkout was switched
    /// to ANOTHER branch that happens to point at the same OID — an OID
    /// is not an identity. The scene is preserved: the tree, its
    /// registration and the foreign branch state are all still there.
    #[test]
    fn rollback_refuses_checkout_switched_to_same_oid_branch() {
        let fixture = GitFixture::new();
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        let checkout = prepare(&fixture.paths, &fixture.project, &sid, &base).unwrap();
        let p = PathBuf::from(&checkout.path);
        // Switch the checkout to a NEW branch at the very same commit.
        run(&p, &["checkout", "-b", "user-work"]); // same OID as base
        let error = rollback_for_test(&fixture.project_root, &p, &sid, &base)
            .expect_err("rollback must refuse a checkout that is no longer ours");
        assert!(error.to_string().contains("refused"), "{error}");
        assert!(p.exists(), "the tree is never removed");
        assert!(p.join("file.txt").exists(), "the content is preserved");
        let records = registrations(&fixture.project_root).unwrap();
        assert!(
            records.iter().any(|record| record.path == p),
            "the registration survives for manual inspection"
        );
        // Cleanup.
        run(&p, &["checkout", &format!("ruagent/{sid}")]);
        rollback_for_test(&fixture.project_root, &p, &sid, &base).unwrap();
    }

    /// stage1 review P1: rollback refuses a checkout locked after
    /// creation — locked is not the publishable invariant, and removing
    /// a locked worktree would destroy state someone explicitly pinned.
    #[test]
    fn rollback_refuses_locked_checkout() {
        let fixture = GitFixture::new();
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        let checkout = prepare(&fixture.paths, &fixture.project, &sid, &base).unwrap();
        let p = PathBuf::from(&checkout.path);
        run(
            &fixture.project_root,
            &["worktree", "lock", p.to_str().unwrap()],
        );
        let error = rollback_for_test(&fixture.project_root, &p, &sid, &base)
            .expect_err("rollback must refuse a locked checkout");
        assert!(error.to_string().contains("refused"), "{error}");
        assert!(p.exists(), "the tree is never removed");
        // Cleanup.
        run(
            &fixture.project_root,
            &["worktree", "unlock", p.to_str().unwrap()],
        );
        rollback_for_test(&fixture.project_root, &p, &sid, &base).unwrap();
    }

    /// stage1 review P1: before freeing the ref, rollback excludes
    /// ANOTHER worktree still using it — a force-added second
    /// registration must not lose its branch underneath it.
    #[test]
    fn rollback_never_deletes_ref_used_by_another_worktree() {
        let fixture = GitFixture::new();
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        let checkout = prepare(&fixture.paths, &fixture.project, &sid, &base).unwrap();
        let p = PathBuf::from(&checkout.path);
        let second = fixture.root.join("force-second");
        run(
            &fixture.project_root,
            &[
                "worktree",
                "add",
                "--force",
                second.to_str().unwrap(),
                &format!("ruagent/{sid}"),
            ],
        );
        // The registration no longer matches creation (two worktrees on
        // the branch), so the rollback refuses before touching anything.
        let error = rollback_for_test(&fixture.project_root, &p, &sid, &base)
            .expect_err("two worktrees on the branch must refuse");
        assert!(error.to_string().contains("refused"), "{error}");
        assert!(p.exists());
        assert!(
            branch_tip(&fixture.project_root, &sid).unwrap().is_some(),
            "the ref the second worktree uses is never freed"
        );
        // Cleanup.
        run(
            &fixture.project_root,
            &["worktree", "remove", "--force", second.to_str().unwrap()],
        );
        rollback_for_test(&fixture.project_root, &p, &sid, &base).unwrap();
    }

    /// stage1 review P1: a regular file at the admin location is an
    /// anomaly — never "the entry is gone, the session is Gone".
    #[test]
    fn verify_regular_file_at_admin_location_is_anomaly() {
        let fixture = GitFixture::new();
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        let checkout = prepare(&fixture.paths, &fixture.project, &sid, &base).unwrap();
        let admin = PathBuf::from(&checkout.git_dir);
        // Replace the admin directory with a regular file.
        fs::remove_dir_all(&admin).unwrap();
        std::fs::write(&admin, "not a directory").unwrap();
        let error = verify(&fixture.paths, &fixture.project, &sid, &checkout)
            .expect_err("a regular file at the admin location must be an anomaly");
        assert!(
            error.to_string().contains("not a directory"),
            "the anomaly names the type mismatch: {error}"
        );
        // Cleanup: restore enough for the fixture drop.
        std::fs::remove_file(&admin).unwrap();
    }

    /// stage1 review P1: a legitimately Gone session verifies as Gone
    /// even after the EMPTY w/ directory itself was removed — verify
    /// must not demand recreating the namespace, and never errors
    /// merely because w/ is absent.
    #[test]
    fn verify_gone_after_empty_worktree_root_removed() {
        let fixture = GitFixture::new();
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        let checkout = prepare(&fixture.paths, &fixture.project, &sid, &base).unwrap();
        let p = PathBuf::from(&checkout.path);
        worktree_remove(&fixture.project_root, &p, false).unwrap();
        // The empty namespace directory itself is removed by the user.
        let w = fixture.paths.root().canonicalize().unwrap().join("w");
        fs::remove_dir(&w).unwrap();
        let state = verify(&fixture.paths, &fixture.project, &sid, &checkout).unwrap();
        assert!(
            matches!(state, CheckoutState::Gone),
            "a fully removed checkout is Gone even without w/: {state:?}"
        );
        assert!(
            !w.exists(),
            "verify must not recreate the namespace directory"
        );
    }

    /// stage1 review P2: the main directory being UNBORN (no commit
    /// yet) is a missing-target answer, not a Git error — the delete
    /// report must build instead of dying on `fatal: Needed a single
    /// revision`.
    #[test]
    fn main_head_probes_distinguish_unborn_from_error() {
        let fixture = GitFixture::new();
        // Reset the main directory to an unborn branch: HEAD names a
        // branch with no commit.
        run(&fixture.project_root, &["checkout", "--orphan", "fresh"]);
        assert!(matches!(
            main_head_state(&fixture.project_root).unwrap(),
            MainHead::Unborn { .. }
        ));
        assert_eq!(main_checkout_target(&fixture.project_root).unwrap(), None);
        assert_eq!(main_head_commit(&fixture.project_root).unwrap(), None);
        // A detached HEAD with a real commit is reported as Detached.
        let base = fixture.root.join("detached-probe");
        std::fs::create_dir_all(&base).unwrap();
        run(&base, &["init", "-b", "main"]);
        run(&base, &["config", "user.email", "test@example.com"]);
        run(&base, &["config", "user.name", "Test"]);
        std::fs::write(base.join("f"), "x").unwrap();
        run(&base, &["add", "."]);
        run(&base, &["commit", "-m", "init"]);
        run(&base, &["checkout", "--detach", "HEAD"]);
        assert!(matches!(
            main_head_state(&base).unwrap(),
            MainHead::Detached
        ));
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    /// stage1 recheck A (regression 1): when the registration and P's
    /// ACTUAL admin/common evidence do not correspond, both `verify` and
    /// `rollback` refuse — the checkout is preserved, never operated on
    /// by half-identity. The corruption is real: P's .git back-pointer
    /// is rewritten at a wrong admin dir, so `rev-parse` in P still
    /// resolves (git-dir comes first) while the bidirectional evidence
    /// diverges.
    #[test]
    fn mismatched_admin_evidence_is_refused_and_preserved() {
        let fixture = tests::GitFixture::new();
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        let checkout = prepare(&fixture.paths, &fixture.project, &sid, &base).unwrap();
        let p = PathBuf::from(&checkout.path);
        // Corrupt the admin correspondence: P's .git file points at a
        // wrong admin dir — the worktree list registration still names
        // P (the repository-side evidence), but P itself no longer
        // resolves to the repository's admin dir.
        let admin = fixture
            .project_root
            .join(".git")
            .join("worktrees")
            .join(&sid);
        let original_link = std::fs::read_to_string(p.join(".git")).unwrap();
        std::fs::write(p.join(".git"), "gitdir: /tmp/nowhere/neverland\n").unwrap();
        // verify refuses with the real probe failure — never a guess.
        let verified = verify(&fixture.paths, &fixture.project, &sid, &checkout);
        let error = verified.expect_err("mismatched admin evidence must fail verify");
        let message = error.to_string();
        assert!(
            message.contains("common dir") || message.contains("admin") || message.contains("git"),
            "the refusal names the mismatch: {message}"
        );
        // rollback refuses and names the identity failure; nothing is removed.
        let rolled = rollback_for_test(&fixture.project_root, &p, &sid, &base);
        let error = rolled.expect_err("rollback must refuse the mismatched checkout");
        let message = error.to_string();
        assert!(
            message.contains("identity"),
            "the refusal carries the identity fact: {message}"
        );
        assert!(
            message.contains("no (") && message.contains("never tested"),
            "refusal reasons are specific and untested facts are unknown: {message}"
        );
        assert!(p.is_dir(), "the checkout is preserved");
        // The branch survives.
        let tip = branch_tip(&fixture.project_root, &sid).unwrap();
        assert_eq!(
            tip.as_deref(),
            Some(base.as_str()),
            "the branch is preserved"
        );
        // Cleanup: restore the .git file, then roll back for real.
        let _ = admin;
        std::fs::write(p.join(".git"), original_link).unwrap();
        rollback_for_test(&fixture.project_root, &p, &sid, &base).unwrap();
    }

    /// stage1 recheck A (regression 2): the add-failure cleanup never
    /// deletes a branch that is checked out in ANOTHER worktree — even
    /// when the branch still points at the exact base OID the
    /// conditional delete would match. Enumerating registrations is the
    /// guard; the OID condition alone protects nothing here.
    #[test]
    fn failed_add_cleanup_never_deletes_a_branch_checked_out_elsewhere() {
        let fixture = tests::GitFixture::new();
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        let branch = branch_ref(&sid);
        let short = branch.strip_prefix("refs/heads/").unwrap();
        // Create the session branch at base and check it out in another
        // worktree — the hostile interleave the cleanup must survive.
        tests::run(
            &fixture.project_root,
            &["branch", "--no-track", "--", short, &base],
        );
        let other = fixture.root.join("other-checkout");
        tests::run(
            &fixture.project_root,
            &["worktree", "add", "--", &other.to_string_lossy(), short],
        );
        assert!(other.is_dir());
        // P never existed: exactly the add-failure shape.
        let w = worktree_root(&fixture.paths).unwrap();
        let p = checkout_path(&w, &sid);
        assert!(!p.exists());
        let outcome = cleanup_failed_add(&fixture.project_root, &sid, &base);
        assert!(
            matches!(outcome, FailedAddCleanup::CheckedOutElsewhere),
            "a checked-out branch is never freed: {outcome:?}"
        );
        // The branch still exists at base.
        let tip = branch_tip(&fixture.project_root, &sid).unwrap();
        assert_eq!(
            tip.as_deref(),
            Some(base.as_str()),
            "the branch underneath the other worktree survives"
        );
        // Sanity: with the other worktree removed, the SAME branch is
        // cleaned up — the guard is the registration, not the OID.
        tests::run(
            &fixture.project_root,
            &["worktree", "remove", "--", &other.to_string_lossy()],
        );
        let outcome = cleanup_failed_add(&fixture.project_root, &sid, &base);
        assert!(
            matches!(outcome, FailedAddCleanup::Removed),
            "an unreferenced branch at base IS removed: {outcome:?}"
        );
        assert_eq!(branch_tip(&fixture.project_root, &sid).unwrap(), None);
    }
}

#[cfg(test)]
mod suffix_admin_tests {
    use super::*;

    /// stage1 recheck-r2 A: Git assigns a NUMERIC-SUFFIXED admin name
    /// when the basename is taken by a legitimate same-named worktree
    /// elsewhere. Setup: a detached worktree in an ordinary directory
    /// whose basename IS the session id takes `<sid>`; the managed
    /// prepare then gets `<sid>1`. prepare must publish it, verify must
    /// accept it (the open path), and rollback must remove it — the
    /// scan-discovered admin identity, never the assumed name.
    #[test]
    fn suffixed_admin_name_prepares_verifies_and_rolls_back() {
        let fixture = tests::GitFixture::new();
        let sid = uuid::Uuid::new_v4().to_string();
        let base = fixture.head();
        // A legitimate detached worktree in an ORDINARY directory whose
        // basename is the session id — it takes the admin name <sid>.
        let ordinary = fixture.root.join("elsewhere").join(&sid);
        tests::run(
            &fixture.project_root,
            &[
                "worktree",
                "add",
                "--detach",
                "--",
                &ordinary.to_string_lossy(),
                &base,
            ],
        );
        assert!(ordinary.is_dir());
        // Prepare the managed checkout: Git must assign <sid>1.
        let checkout = prepare(&fixture.paths, &fixture.project, &sid, &base);
        let checkout = checkout.expect("prepare must succeed with a suffixed admin name");
        assert!(
            checkout.git_dir.ends_with(&format!("worktrees/{sid}1")),
            "the recorded admin dir carries Git's real suffix assignment: {}",
            checkout.git_dir
        );
        let p = PathBuf::from(&checkout.path);
        assert!(p.is_dir());
        // verify (the open path) accepts it.
        let verified = verify(&fixture.paths, &fixture.project, &sid, &checkout);
        assert!(
            matches!(verified, Ok(CheckoutState::Present { .. })),
            "verify must accept the suffixed checkout: {verified:?}"
        );
        // rollback removes it cleanly.
        let w = unresolved_worktree_root(&fixture.paths).unwrap();
        rollback(&w, &fixture.project_root, &p, &sid, &base).unwrap();
        assert!(!p.exists(), "the checkout is removed");
        assert_eq!(
            branch_tip(&fixture.project_root, &sid).unwrap(),
            None,
            "the branch is freed"
        );
        // The ordinary worktree is untouched: still registered, still on disk.
        assert!(ordinary.is_dir());
        let records = registrations(&fixture.project_root).unwrap();
        assert!(
            records.iter().any(|record| record.path == ordinary),
            "the ordinary worktree is never touched"
        );
    }
}
