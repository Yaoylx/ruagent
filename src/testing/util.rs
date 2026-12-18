//! Test-only RAII helpers: temporary trees and files that are removed
//! when the guard drops — on success, on a failed assertion, and on
//! panic unwind alike, so a leaking `Drop` never depends on the test's
//! outcome.

use std::path::{Path, PathBuf};

/// A temporary directory (or file) removed recursively on drop. The
/// canonical path is kept: on macOS temp_dir is itself a symlink chain,
/// and deletion must target the same real tree creation canonicalized.
pub(crate) struct TempTree {
    paths: Vec<PathBuf>,
}

impl TempTree {
    /// Creates `root` (with all parents) and registers it for removal.
    pub(crate) fn create_dir(root: PathBuf) -> Self {
        std::fs::create_dir_all(&root).expect("create the temp tree root");
        Self { paths: vec![root] }
    }

    /// A fresh unique directory under the system temp dir.
    pub(crate) fn unique(label: &str) -> Self {
        Self::create_dir(
            std::env::temp_dir().join(format!("ruagent-{label}-{}", uuid::Uuid::new_v4())),
        )
    }

    /// Registers an additional path (a file or directory) for removal;
    /// missing at drop time is fine.
    pub(crate) fn track(&mut self, path: PathBuf) {
        self.paths.push(path);
    }

    /// The first registered path — the tree root.
    pub(crate) fn path(&self) -> &Path {
        &self.paths[0]
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        for path in self.paths.drain(..) {
            if path.is_dir() {
                let _ = std::fs::remove_dir_all(&path);
            } else {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}
