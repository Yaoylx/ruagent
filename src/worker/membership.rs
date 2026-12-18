//! The session-task ownership rule (M2 K9): which task records belong
//! to a session — the ids its lineage's messages called and the tasks
//! the host queued, judged per record by lineage with legacy ids
//! admitted only when called. The rule lives in `worker` because its
//! consumers are the worker surfaces: the handlers' list/rows/get, the
//! lookback cache, bootstrap and the dream runner. The context runtime
//! merely copies its inputs out under the context lock; this module
//! owns the rule and its error type.

use crate::project::{ProjectIdentity, RuagentPaths};
use crate::worker::task::{WorkTaskRecord, WorkTaskStore};
use std::collections::BTreeSet;
use std::fmt;

/// Why the membership cannot answer (M2 K9). Display is byte-identical
/// to what these failures produced as ContextError before the move —
/// no consumer-visible text changes.
#[derive(Debug)]
pub(crate) enum MembershipError {
    /// No task store is mounted for this runtime: membership can never
    /// be judged, which is invalid input to the rule — not corruption.
    NoStore,
    /// A task file failed to load.
    Load(std::io::Error),
}

impl fmt::Display for MembershipError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MembershipError::NoStore => write!(
                formatter,
                "invalid context message: task records cannot be read without a mounted task store"
            ),
            MembershipError::Load(error) => {
                write!(formatter, "context persistence failed: {error}")
            }
        }
    }
}

impl std::error::Error for MembershipError {}

/// What the session-task ownership rule needs, copied out under the
/// context lock; the task files are read after the lock is released.
/// Holds no reference to the runtime or its lock.
pub(crate) struct TaskMembership {
    store: Option<(RuagentPaths, ProjectIdentity)>,
    called: BTreeSet<String>,
    started: Vec<String>,
    lineage: Vec<String>,
}

impl TaskMembership {
    /// The one constructor (M2 K9): the inputs are exactly what the
    /// context runtime copies out — the mounted task store, the called
    /// ids, the host-queued ids and the session lineage.
    pub(crate) fn new(
        store: Option<(RuagentPaths, ProjectIdentity)>,
        called: BTreeSet<String>,
        started: Vec<String>,
        lineage: Vec<String>,
    ) -> Self {
        Self {
            store,
            called,
            started,
            lineage,
        }
    }

    /// The ids the ownership rule may load, deduplicated in the old
    /// implementation's order (BTreeSet of called ∪ started).
    fn candidate_ids(&self) -> BTreeSet<&String> {
        self.called.iter().chain(self.started.iter()).collect()
    }

    fn member(&self, record: &WorkTaskRecord, id: &str) -> bool {
        match &record.session_id {
            Some(session) => self.lineage.contains(session),
            None => self.called.contains(id),
        }
    }

    /// Member records in the old id order, one at a time. Each id is read
    /// through its own short-lived read-only store, so the store's record
    /// cache never holds more than the record being visited — complete
    /// records never accumulate across ids. Any single load error fails
    /// the whole iteration in place.
    pub(crate) fn for_each_record(
        &self,
        mut visit: impl FnMut(WorkTaskRecord),
    ) -> Result<(), MembershipError> {
        let Some((paths, project)) = &self.store else {
            return Err(MembershipError::NoStore);
        };
        for id in self.candidate_ids() {
            let store = WorkTaskStore::read_only(paths, project.clone());
            let record = store.load(id).map_err(MembershipError::Load)?;
            if let Some(record) = record
                && self.member(&record, id)
            {
                visit(record);
            }
        }
        Ok(())
    }

    /// All member records, oldest first: `for_each_record` collected and
    /// stably sorted, exactly the old `session_task_records` output. This
    /// holds every complete record of the session at once — only
    /// bootstrap needs that shape (`configure_workers` takes a slice),
    /// once per open, outside every RPC path.
    pub(crate) fn records(&self) -> Result<Vec<WorkTaskRecord>, MembershipError> {
        let mut records = Vec::new();
        self.for_each_record(|record| records.push(record))?;
        records.sort_by_key(|record| record.created_at_ms);
        Ok(records)
    }

    /// One task record of this session by id — the single-record form of
    /// `records`: same membership (`called` ∪ `started`) and ownership
    /// (lineage, legacy ids must be `called`) intersection, but reads
    /// only this task's file. A non-member id answers `Ok(None)` before
    /// the store is even checked. `store.load` keeps validating the id
    /// itself.
    pub(crate) fn record(&self, task_id: &str) -> Result<Option<WorkTaskRecord>, MembershipError> {
        if !self.called.contains(task_id) && !self.started.iter().any(|id| id == task_id) {
            return Ok(None);
        }
        let Some((paths, project)) = &self.store else {
            return Err(MembershipError::NoStore);
        };
        let store = WorkTaskStore::read_only(paths, project.clone());
        let record = store.load(task_id).map_err(MembershipError::Load)?;
        Ok(record.filter(|record| self.member(record, task_id)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// K9: the error Display text is byte-identical to what the
    /// ContextError versions produced — every consumer's string stays
    /// unchanged across the move.
    #[test]
    fn membership_error_display_is_verbatim() {
        assert_eq!(
            MembershipError::NoStore.to_string(),
            "invalid context message: task records cannot be read without a mounted task store"
        );
        let error =
            MembershipError::Load(std::io::Error::new(std::io::ErrorKind::NotFound, "gone"));
        assert_eq!(error.to_string(), "context persistence failed: gone",);
        // The Error + Send + Sync bound io::Error::other requires.
        fn assert_error<T: std::error::Error + Send + Sync + 'static>(_: &T) {}
        assert_error(&error);
    }
}
