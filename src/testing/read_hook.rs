//! Test-only disk-read observation hook: the two bulk-read call sites
//! (`ContextState::load`, `WorkTaskStore::load`) fire it so a test can
//! prove — from inside the real read — where it ran, under which lock,
//! and how many permits were held. Hooks are keyed by path; installing
//! one returns a guard whose drop removes it, so parallel tests on
//! disjoint paths never interfere. Never compiled into the shipped
//! binary. The hook ONLY observes: it must never block, wait, or write.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

type Hook = Arc<dyn Fn() + Send + Sync>;

static HOOKS: Mutex<BTreeMap<PathBuf, Hook>> = Mutex::new(BTreeMap::new());

pub(crate) struct ReadHookGuard {
    path: PathBuf,
}

impl Drop for ReadHookGuard {
    fn drop(&mut self) {
        HOOKS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.path);
    }
}

/// Calls `f` inside every read at `path` until the guard is dropped.
pub(crate) fn install(path: &Path, f: impl Fn() + Send + Sync + 'static) -> ReadHookGuard {
    HOOKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(path.to_path_buf(), Arc::new(f));
    ReadHookGuard {
        path: path.to_path_buf(),
    }
}

/// Fires the hook of `path`, if any. The callback is cloned out and the
/// table lock released BEFORE it runs: a hook that itself reads (or
/// panics) can never wedge the table.
pub(crate) fn fire(path: &Path) {
    let hook = HOOKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(path)
        .cloned();
    if let Some(hook) = hook {
        hook();
    }
}
