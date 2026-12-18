use crate::tool::ToolError;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub(crate) struct Workspace {
    root: PathBuf,
}

impl Workspace {
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }
    pub(crate) fn new(root: &Path) -> Result<Self, ToolError> {
        let canonical_root = match fs::canonicalize(root) {
            Ok(path) => path,
            Err(error) => {
                return Err(ToolError::Execution(format!(
                    "failed to resolve workspace root {}: {}",
                    root.display(),
                    error
                )));
            }
        };

        if !canonical_root.is_dir() {
            return Err(ToolError::Execution(format!(
                "workspace root is not a directory: {}",
                canonical_root.display()
            )));
        }

        Ok(Self {
            root: canonical_root,
        })
    }

    pub(crate) fn resolve_worker_cwd(&self, requested_path: &str) -> Result<PathBuf, ToolError> {
        let requested_path = requested_path.trim();
        let requested = Path::new(requested_path);
        // The forbidden-name rule applies to the raw components inside
        // the workspace FIRST: even when `..` cancels the name out or the
        // path does not resolve at all (a `.git` FILE makes
        // `.git/../src` unresolvable), the refusal is the sensitive-path
        // one, never a resolution failure. Only the remainder INSIDE the
        // workspace is judged — the workspace's own ancestors may carry
        // any name. For an absolute path the entry point is the first
        // prefix — walking the raw components down from the root — whose
        // canonicalization lands inside the workspace: a literal prefix
        // of the canonical root, or a symlinked alias of the root or of a
        // directory inside it. Everything before that entry belongs to
        // the outside world and is exempt, exactly like the ancestors of
        // a workspace that itself sits inside a forbidden-named
        // directory; everything after it is raw and workspace-internal,
        // so a forbidden name hiding behind `..` or a missing component
        // is caught even when full canonicalization would fail.
        let raw_remainder = if requested.is_absolute() {
            workspace_entry_remainder(&self.root, requested)
        } else {
            Some(requested)
        };
        if raw_remainder.is_some_and(sensitive_worker_path) {
            return Err(ToolError::InvalidArguments(format!(
                "access to sensitive path is denied: {requested_path}"
            )));
        }
        if requested.is_absolute() {
            // Resolved BEFORE comparing: aliases such as /tmp ->
            // /private/tmp and symlinks of the workspace root land on the
            // real target. The target's workspace-relative remainder —
            // canonical, free of symlinks and `..` — is held to the same
            // forbidden-name rule, catching links INTO sensitive names.
            let path = fs::canonicalize(requested).map_err(|error| {
                ToolError::Execution(format!("failed to resolve path {requested_path}: {error}"))
            })?;
            let Ok(remainder) = path.strip_prefix(&self.root) else {
                return Err(ToolError::InvalidArguments(format!(
                    "path escapes workspace {requested_path}"
                )));
            };
            if sensitive_worker_path(remainder) {
                return Err(ToolError::InvalidArguments(format!(
                    "access to sensitive path is denied: {requested_path}"
                )));
            }
            // The root is canonical and the remainder came from the
            // canonical target, so this is byte-identical to what the
            // equivalent workspace-relative spelling resolves to.
            return Ok(path);
        }
        let path = self.resolve_existing_path(requested_path)?;
        if !path.starts_with(&self.root) {
            return Err(ToolError::InvalidArguments(format!(
                "path escapes workspace {requested_path}"
            )));
        }
        Ok(path)
    }

    pub(crate) fn resolve_existing_path(&self, requested_path: &str) -> Result<PathBuf, ToolError> {
        let requested_path = requested_path.trim();

        if requested_path.is_empty() {
            return Err(ToolError::InvalidArguments(String::from(
                "path must not be empty",
            )));
        }

        let requested = Path::new(requested_path);
        let candidate_path = if requested.is_absolute() {
            requested.to_path_buf()
        } else {
            self.root.join(requested)
        };
        fs::canonicalize(&candidate_path).map_err(|error| {
            ToolError::Execution(format!(
                "failed to resolve path {}: {}",
                requested_path, error
            ))
        })
    }
}

/// The raw remainder of an absolute path after it first enters the
/// workspace: the components following the first prefix whose
/// canonicalization lands inside the canonical workspace root. Aliases
/// of the root itself and links directly into directories inside the
/// workspace are valid entry points; prefixes that do not resolve are
/// skipped (a `.git` FILE or a missing component does not hide a
/// forbidden name that follows them). `None` when no prefix enters the
/// workspace — the path either escapes entirely, and the escape error
/// downstream decides.
fn workspace_entry_remainder<'a>(root: &Path, requested: &'a Path) -> Option<&'a Path> {
    let mut entry = None;
    for prefix in requested.ancestors() {
        // Longest-first iteration, overwriting: the last write is the
        // SHORTEST prefix inside the workspace, i.e. the entry point a
        // reader walking the path downward would cross first.
        if fs::canonicalize(prefix).is_ok_and(|canonical| canonical.starts_with(root)) {
            entry = Some(prefix);
        }
    }
    entry.and_then(|prefix| requested.strip_prefix(prefix).ok())
}

/// The names `resolve_worker_cwd` refuses in any component of a path
/// (the same rule the relative branch always had). `.env.example` is the
/// documented exception: it is a template meant to be read.
fn sensitive_worker_path(path: &Path) -> bool {
    path.components().any(|component| {
        let name = component.as_os_str().to_string_lossy();
        name == ".env"
            || (name.starts_with(".env.") && name != ".env.example")
            || name == ".git"
            || name == ".agent_memory.json"
            || name == ".agent_archive.jsonl"
    })
}
