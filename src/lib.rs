mod agent;
mod app;
mod app_server;
mod config;
mod context;
mod daemon;
mod event;
mod host;
mod memory;
mod model;
mod notify;
mod persist;
mod process;
mod project;
mod prompt;
mod protocol;
mod session;
mod stop_gate;
#[cfg(test)]
mod testing;
mod tool;
mod tui;
mod worker;
pub use app::run;
pub use daemon::serve::{ManagedEntry, daemon_managed_preflight, daemon_path_repair_failed};

/// The one mutex-poison policy of the crate (M2 K7): a poisoned lock
/// still hands over its state — every mutex here guards recoverable
/// bookkeeping, so losing the contents to an unrelated panic is worse
/// than reading them. Replaces five identical local copies.
pub(crate) fn locked<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
