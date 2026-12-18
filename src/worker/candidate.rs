use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct GitSnapshot {
    pub(crate) commit_id: String,
    pub(crate) reference: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct WorkBaseline {
    pub(crate) target_root: PathBuf,
    pub(crate) snapshot: GitSnapshot,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct WorkCandidate {
    pub(crate) candidate_id: Uuid,
    pub(crate) baseline: WorkBaseline,
    pub(crate) worktree_root: PathBuf,
    pub(crate) snapshot: GitSnapshot,
    pub(crate) captured_at_ms: u64,
    /// `git diff --name-status --find-renames` from baseline to candidate,
    /// one entry per change, such as `M src/a.rs` or `R100 old -> new`.
    /// Empty in records written before it existed.
    #[serde(default)]
    pub(crate) changed_paths: Vec<String>,
    /// Text patch from baseline to candidate, for locating changes with
    /// `file_read`. Empty in records written before it existed.
    #[serde(default)]
    pub(crate) patch_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum CandidateState {
    NotApplicable,
    Pending,
    Ready {
        candidate: WorkCandidate,
    },
    NoChanges {
        baseline_commit_id: String,
        tree_id: String,
        captured_at_ms: u64,
    },
    Failed {
        error: String,
    },
}

impl CandidateState {
    /// The one-line display text of the state — the exact strings the
    /// worker-side producers built before they moved here verbatim, so
    /// every frontend renders the same sentence.
    pub(crate) fn summary(&self) -> String {
        match self {
            Self::NotApplicable => "not applicable".to_owned(),
            Self::Pending => "capture pending".to_owned(),
            Self::Ready { .. } => "candidate ready for review".to_owned(),
            Self::NoChanges { .. } => "no candidate changes".to_owned(),
            Self::Failed { error } => format!("capture failed: {error}"),
        }
    }
}

const SNAPSHOT_GIT_TIMEOUT: Duration = Duration::from_secs(30);

async fn run_snapshot_git(
    root: &Path,
    index_path: Option<&Path>,
    args: &[&str],
) -> io::Result<Vec<u8>> {
    run_snapshot_git_with_input(root, index_path, args, None).await
}

async fn run_snapshot_git_with_input(
    root: &Path,
    index_path: Option<&Path>,
    args: &[&str],
    stdin_path: Option<&Path>,
) -> io::Result<Vec<u8>> {
    if !root.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "snapshot Git root must be an absolute path",
        ));
    }
    if let Some(path) = index_path {
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "snapshot index must be an absolute path",
            ));
        }
    }
    let stdin = match stdin_path {
        Some(path) => Stdio::from(fs::File::open(path)?),
        None => Stdio::null(),
    };
    let mut command = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            command.env_remove(name);
        }
    }

    command
        .arg("--no-pager")
        .arg("--no-replace-objects")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(stdin)
        .kill_on_drop(true);

    if let Some(path) = index_path {
        command.env("GIT_INDEX_FILE", path);
    }

    let output = tokio::time::timeout(SNAPSHOT_GIT_TIMEOUT, command.output())
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("git {} timed out in {}", args.join(" "), root.display()),
            )
        })?
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("cannot execute Git in {}: {error}", root.display()),
            )
        })?;

    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git {} failed in {} ({}): {}",
            args.join(" "),
            root.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim(),
        )));
    }

    Ok(output.stdout)
}

fn parse_git_object_id(output: &[u8]) -> io::Result<String> {
    let text = std::str::from_utf8(output)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let object_id = text.trim();
    if object_id.is_empty() || !object_id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Git did not return a single hexadecimal object ID",
        ));
    }
    Ok(object_id.to_owned())
}

async fn read_head_commit(root: &Path) -> io::Result<String> {
    let output = run_snapshot_git(
        root,
        None,
        &["rev-parse", "--verify", "--end-of-options", "HEAD^{commit}"],
    )
    .await?;
    parse_git_object_id(&output)
}

struct TemporaryIndex {
    directory: PathBuf,
    path: PathBuf,
}

impl TemporaryIndex {
    fn create() -> io::Result<Self> {
        let base = std::env::temp_dir();
        if !base.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "system temporary directory is not absolute",
            ));
        }
        for _ in 0..8 {
            let directory = base.join(format!("ruagent-index-{}", Uuid::new_v4()));
            match fs::create_dir(&directory) {
                Ok(()) => {
                    return Ok(Self {
                        path: directory.join("index"),
                        directory,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a unique temporary Git index directory",
        ))
    }
}

impl Drop for TemporaryIndex {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

fn internal_reference(kind: &str, id: Uuid) -> io::Result<String> {
    if !matches!(kind, "baselines" | "candidates") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported ruagent reference kind",
        ));
    }
    Ok(format!("refs/ruagent/{kind}/{id}"))
}

async fn capture_tree(root: &Path) -> io::Result<String> {
    let index = TemporaryIndex::create()?;
    seed_snapshot_index(root, &index).await?;
    run_snapshot_git(root, Some(&index.path), &["add", "--all", "--", "."]).await?;
    let tree =
        parse_git_object_id(&run_snapshot_git(root, Some(&index.path), &["write-tree"]).await?)?;
    let entries =
        run_snapshot_git(root, Some(&index.path), &["ls-tree", "-r", "-z", &tree]).await?;
    for entry in entries
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        if !entry.starts_with(b"100644 ")
            && !entry.starts_with(b"100755 ")
            && !entry.starts_with(b"120000 ")
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "snapshot tree contains an unsupported entry; gitlinks are not supported",
            ));
        }
    }
    Ok(tree)
}

async fn write_snapshot_commit(
    root: &Path,
    tree: &str,
    parent: &str,
    reference: &str,
    message: &str,
) -> io::Result<String> {
    let commit = parse_git_object_id(
        &run_snapshot_git(
            root,
            None,
            &[
                "-c",
                "user.name=ruagent",
                "-c",
                "user.email=ruagent@localhost",
                "commit-tree",
                tree,
                "-p",
                parent,
                "-m",
                message,
            ],
        )
        .await?,
    )?;
    run_snapshot_git(root, None, &["update-ref", reference, &commit, ""]).await?;
    Ok(commit)
}

async fn capture_commit(
    root: &Path,
    parent: &str,
    reference: &str,
    message: &str,
) -> io::Result<String> {
    let tree = capture_tree(root).await?;
    write_snapshot_commit(root, &tree, parent, reference, message).await
}

pub(crate) async fn capture_baseline(root: &Path) -> io::Result<WorkBaseline> {
    let target_root = require_checkout_root(root).await?;
    let parent = read_head_commit(&target_root).await?;
    let id = Uuid::new_v4();
    let reference = internal_reference("baselines", id)?;
    let commit = capture_commit(
        &target_root,
        &parent,
        &reference,
        &format!("ruagent baseline {id}"),
    )
    .await?;
    Ok(WorkBaseline {
        target_root,
        snapshot: GitSnapshot {
            commit_id: commit,
            reference,
        },
    })
}

/// Snapshots the worktree as a commit whose parent is the baseline. A ready
/// candidate also gets its changed paths and a text patch at `patch_path`.
pub(crate) async fn capture_candidate(
    baseline: &WorkBaseline,
    candidate_id: Uuid,
    worktree: &Path,
    patch_path: &Path,
) -> io::Result<CandidateState> {
    let worktree_root = verify_candidate_checkout(baseline, worktree).await?;
    let tree = capture_tree(&worktree_root).await?;
    let baseline_tree = parse_git_object_id(
        &run_snapshot_git(
            &worktree_root,
            None,
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{}^{{tree}}", baseline.snapshot.commit_id),
            ],
        )
        .await?,
    )?;
    let captured_at_ms = crate::persist::now_ms()?;
    if tree == baseline_tree {
        return Ok(CandidateState::NoChanges {
            baseline_commit_id: baseline.snapshot.commit_id.clone(),
            tree_id: tree,
            captured_at_ms,
        });
    }

    let reference = internal_reference("candidates", candidate_id)?;
    let commit = write_snapshot_commit(
        &worktree_root,
        &tree,
        &baseline.snapshot.commit_id,
        &reference,
        &format!("ruagent candidate {candidate_id}"),
    )
    .await?;
    let base = &baseline.snapshot.commit_id;
    let changed_paths = parse_name_status(
        &run_snapshot_git(
            &worktree_root,
            None,
            &[
                "diff",
                "--name-status",
                "-z",
                "--find-renames",
                base,
                &commit,
                "--",
            ],
        )
        .await?,
    )?;
    let patch = run_snapshot_git(
        &worktree_root,
        None,
        &[
            "diff",
            "--find-renames",
            "--no-ext-diff",
            "--no-textconv",
            base,
            &commit,
            "--",
        ],
    )
    .await?;
    fs::write(patch_path, patch)?;
    Ok(CandidateState::Ready {
        candidate: WorkCandidate {
            candidate_id,
            baseline: baseline.clone(),
            worktree_root,
            snapshot: GitSnapshot {
                commit_id: commit,
                reference,
            },
            captured_at_ms,
            changed_paths,
            patch_path: patch_path.to_path_buf(),
        },
    })
}

/// `git diff --name-status -z` output as one line per change: the status,
/// then the path, or `old -> new` for a rename or copy.
fn parse_name_status(output: &[u8]) -> io::Result<Vec<String>> {
    let text = std::str::from_utf8(output)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut fields = text.split('\0').filter(|field| !field.is_empty());
    let mut changes = Vec::new();
    while let Some(status) = fields.next() {
        let missing = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "git diff --name-status ended early",
            )
        };
        let path = fields.next().ok_or_else(missing)?;
        if status.starts_with('R') || status.starts_with('C') {
            let target = fields.next().ok_or_else(missing)?;
            changes.push(format!("{status} {path} -> {target}"));
        } else {
            changes.push(format!("{status} {path}"));
        }
    }
    Ok(changes)
}

async fn require_checkout_root(path: &Path) -> io::Result<PathBuf> {
    let root = fs::canonicalize(path)?;
    if !root.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "snapshot root is not a directory",
        ));
    }
    let inside = run_snapshot_git(&root, None, &["rev-parse", "--is-inside-work-tree"]).await?;
    if inside != b"true\n" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "snapshot requires a Git working tree",
        ));
    }
    let prefix = run_snapshot_git(&root, None, &["rev-parse", "--show-prefix"]).await?;
    if prefix != b"\n" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "snapshot path must be the checkout root, not a subdirectory",
        ));
    }
    Ok(root)
}

async fn seed_snapshot_index(root: &Path, index: &TemporaryIndex) -> io::Result<()> {
    let sparse = run_snapshot_git(
        root,
        None,
        &[
            "config",
            "--type=bool",
            "--default=false",
            "--get",
            "core.sparseCheckout",
        ],
    )
    .await?;
    if sparse != b"false\n" {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "snapshot capture does not support sparse checkouts yet",
        ));
    }
    let flags = run_snapshot_git(root, None, &["ls-files", "-v", "-z"]).await?;
    for entry in flags
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        if entry[0] == b'S' || entry[0].is_ascii_lowercase() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "snapshot capture does not support skip-worktree or assume-unchanged entries yet",
            ));
        }
    }

    let entries =
        run_snapshot_git(root, None, &["ls-files", "--stage", "--full-name", "-z"]).await?;

    for entry in entries
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let tab = entry
            .iter()
            .position(|byte| *byte == b'\t')
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid Git index entry"))?;
        let header = &entry[..tab];
        if !header.ends_with(b" 0") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "resolve index conflicts before capturing a snapshot",
            ));
        }
        if !header.starts_with(b"100644 ")
            && !header.starts_with(b"100755 ")
            && !header.starts_with(b"120000 ")
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "snapshot supports regular files and symlinks; gitlinks are not supported yet",
            ));
        }
    }

    let entries_path = index.directory.join("entries");
    fs::write(&entries_path, &entries)?;

    run_snapshot_git(root, Some(&index.path), &["read-tree", "--empty"]).await?;
    run_snapshot_git_with_input(
        root,
        Some(&index.path),
        &["update-index", "-z", "--index-info"],
        Some(&entries_path),
    )
    .await?;
    Ok(())
}

pub(crate) async fn verify_baseline(
    baseline: &WorkBaseline,
    expected_root: &Path,
) -> io::Result<()> {
    let root = require_checkout_root(expected_root).await?;
    if root.as_path() != expected_root || baseline.target_root != root {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "baseline target does not match the canonical project root",
        ));
    }
    let suffix = baseline
        .snapshot
        .reference
        .strip_prefix("refs/ruagent/baselines/")
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "baseline reference is outside the ruagent baseline namespace",
            )
        })?;
    Uuid::parse_str(suffix).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let declared = parse_git_object_id(baseline.snapshot.commit_id.as_bytes())?;
    if declared != baseline.snapshot.commit_id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "baseline commit ID contains whitespace",
        ));
    }
    let commit_spec = format!("{declared}^{{commit}}");
    let ref_spec = format!("{}^{{commit}}", baseline.snapshot.reference);
    let resolved_commit = parse_git_object_id(
        &run_snapshot_git(
            &root,
            None,
            &["rev-parse", "--verify", "--end-of-options", &commit_spec],
        )
        .await?,
    )?;
    let resolved_ref = parse_git_object_id(
        &run_snapshot_git(
            &root,
            None,
            &["rev-parse", "--verify", "--end-of-options", &ref_spec],
        )
        .await?,
    )?;
    if resolved_commit != declared || resolved_ref != declared {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "baseline commit or internal reference no longer matches the task record",
        ));
    }
    Ok(())
}

async fn git_common_directory(root: &Path) -> io::Result<PathBuf> {
    let output = run_snapshot_git(
        root,
        None,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .await?;
    let text = std::str::from_utf8(&output)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let path = text.strip_suffix('\n').ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Git common directory lacks a line terminator",
        )
    })?;
    if !Path::new(path).is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Git did not return an absolute common directory",
        ));
    }
    fs::canonicalize(path)
}

async fn verify_candidate_checkout(
    baseline: &WorkBaseline,
    worktree: &Path,
) -> io::Result<PathBuf> {
    verify_baseline(baseline, &baseline.target_root).await?;
    let root = require_checkout_root(worktree).await?;
    if root.as_path() != worktree || root == baseline.target_root {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "candidate requires a separate canonical checkout root",
        ));
    }
    if git_common_directory(&root).await? != git_common_directory(&baseline.target_root).await? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "candidate checkout belongs to a different Git repository",
        ));
    }
    let head = read_head_commit(&root).await?;
    run_snapshot_git(
        &root,
        None,
        &[
            "merge-base",
            "--is-ancestor",
            &baseline.snapshot.commit_id,
            &head,
        ],
    )
    .await?;
    Ok(root)
}
