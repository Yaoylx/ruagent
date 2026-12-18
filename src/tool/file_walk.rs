use crate::tool::ToolError;
use ignore::WalkBuilder;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

pub(crate) const MAX_ENTRIES: usize = 20_000;
pub(super) const MAX_DEPTH: usize = 32;

pub(crate) fn collect(
    root: &Path,
    hidden: bool,
    ignored: bool,
    recursive: bool,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<(Vec<PathBuf>, bool), ToolError> {
    collect_with_limits(
        root,
        hidden,
        ignored,
        recursive,
        MAX_ENTRIES,
        MAX_DEPTH,
        cancel,
    )
}

pub(super) fn collect_with_limits(
    root: &Path,
    hidden: bool,
    ignored: bool,
    recursive: bool,
    entry_limit: usize,
    depth_limit: usize,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<(Vec<PathBuf>, bool), ToolError> {
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(!hidden)
        .require_git(false)
        .git_global(false)
        .ignore(!ignored)
        .git_ignore(!ignored)
        .git_exclude(!ignored)
        .parents(!ignored)
        .follow_links(false)
        .max_depth(Some(if recursive { depth_limit } else { 1 }))
        .sort_by_file_path(|a, b| a.cmp(b));
    let mut paths = Vec::new();
    let mut failed = None;
    let mut overflow = false;
    for result in builder.build() {
        // One flag check per directory entry is the walk's cooperative
        // checkpoint: an abandoned walk exits here, before more metadata
        // or file content is read.
        if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire)) {
            return Err(ToolError::Execution("abandoned".into()));
        }
        let entry = match result {
            Ok(entry) => entry,
            Err(error) => {
                failed = Some(error.to_string());
                break;
            }
        };
        let path = entry.path();
        if path == root {
            continue;
        }
        if entry.file_type().is_some_and(|kind| kind.is_symlink()) {
            continue;
        }
        if recursive
            && entry.depth() >= depth_limit
            && entry.file_type().is_some_and(|kind| kind.is_dir())
        {
            overflow = true;
        }
        if paths.len() == entry_limit {
            overflow = true;
            break;
        }
        paths.push(path.to_path_buf());
    }
    if let Some(error) = failed {
        return Err(ToolError::Execution(format!(
            "directory traversal failed: {error}"
        )));
    }
    paths.sort();
    Ok((paths, overflow))
}
