use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Serialize, Deserialize)]
struct Owner {
    task_id: String,
    root: PathBuf,
    active: bool,
    /// When this occupancy began. Older files lack it; their modification
    /// time is used instead, because only `claim` writes `active: true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    claimed_at_ms: Option<u64>,
    /// The previous occupancy this claim released, with the proof used:
    /// its processes verifiably stopped, or its invocation verifiably
    /// returned (the dispatch right is the invocation's, not the
    /// processes').
    #[serde(default, skip_serializing_if = "Option::is_none")]
    released: Option<serde_json::Value>,
    /// Tasks whose invocations ended (or whose markers were released)
    /// WITHOUT a confirmation that the processes they started stopped.
    /// Dispatching ignores this list — the dispatch right ended with the
    /// invocation — but deleting the checkout must not: the worktree is
    /// preserved exactly for the processes these entries cover, so
    /// deletion re-verifies every one of them. Entries are never removed
    /// by rewriting; a `record_stop` or a later confirmation makes them
    /// pass the verification, so the list is bounded by the tasks that
    /// ran here and never grows per entry. Only deletable slots carry it:
    /// the project main directory has no deletion path, so the list
    /// would be unbounded accumulation without any consumer there.
    ///
    /// COMPATIBILITY: binaries predating this field ignore it on read —
    /// their deletion path checks only the active owner, so a rollback
    /// re-exposes the deletion of worktrees whose unconfirmed invocations
    /// released. There is no format-level guard for that (the field was
    /// designed additive); the boundary is documented here rather than
    /// silently claimed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_cleanup: Vec<PendingCleanup>,
}

/// A task whose invocation ended on this checkout without its process
/// exits confirmed. `claimed_at_ms` is the time THAT task claimed the
/// checkout — each entry's reboot evidence must be judged against its
/// own occupancy, never against the current owner's: a reboot between
/// the two claims covers the entry but not the owner, and vice versa.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
enum PendingCleanup {
    /// The current shape: the task with the time it claimed the checkout.
    Stamped { task_id: String, claimed_at_ms: u64 },
    /// Legacy markers written before timestamps existed. Their claim
    /// time is unknowable, so they are judged conservatively — against
    /// the active owner's own claim time, which can only postdate the
    /// entry's real occupancy.
    Bare(String),
}

impl PendingCleanup {
    fn task_id(&self) -> &str {
        match self {
            Self::Stamped { task_id, .. } => task_id,
            Self::Bare(task_id) => task_id,
        }
    }
}

/// Which checkout a worker lease covers: the project's main directory
/// (shared, `direct-worker.{lock,json}`) or one isolated session's
/// managed worktree (`checkouts/<session-id>.{lock,json}`). The isolated
/// sentinel lock file is never unlinked, so lease identity survives the
/// checkout itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CheckoutSlot {
    Main { root: PathBuf },
    Isolated { session_id: String, root: PathBuf },
}

impl CheckoutSlot {
    pub(crate) fn root(&self) -> &Path {
        match self {
            Self::Main { root } | Self::Isolated { root, .. } => root,
        }
    }

    /// The lock sentinel and marker file of this slot inside the project
    /// directory, creating `checkouts/` for isolated slots on demand.
    pub(crate) fn files(&self, project_directory: &Path) -> io::Result<(PathBuf, PathBuf)> {
        match self {
            Self::Main { .. } => Ok((
                project_directory.join("direct-worker.lock"),
                project_directory.join("direct-worker.json"),
            )),
            Self::Isolated { session_id, .. } => {
                if uuid::Uuid::parse_str(session_id).is_err() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("isolated checkout slot id `{session_id}` is not a UUID"),
                    ));
                }
                let directory = project_directory.join("checkouts");
                fs::create_dir_all(&directory)?;
                Ok((
                    directory.join(format!("{session_id}.lock")),
                    directory.join(format!("{session_id}.json")),
                ))
            }
        }
    }

    /// The files of this slot for deletion. The `create_dir_all` here
    /// is deliberate: the sentinel lock is created on first use —
    /// deletion included — and NEVER unlinked afterwards, so lease
    /// identity survives the checkout itself and a racing worker claim
    /// fails on the locked sentinel instead of re-creating state
    /// underneath the delete. Deletion never unlinks the sentinel or
    /// the marker; only the marker content stays unwritten.
    fn files_existing(&self, project_directory: &Path) -> io::Result<(PathBuf, PathBuf)> {
        match self {
            Self::Main { .. } => Ok((
                project_directory.join("direct-worker.lock"),
                project_directory.join("direct-worker.json"),
            )),
            Self::Isolated { session_id, .. } => {
                if uuid::Uuid::parse_str(session_id).is_err() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("isolated checkout slot id `{session_id}` is not a UUID"),
                    ));
                }
                let directory = project_directory.join("checkouts");
                // The sentinel is created on first use and never
                // unlinked — deletion included — so lease identity
                // survives the checkout itself.
                fs::create_dir_all(&directory)?;
                Ok((
                    directory.join(format!("{session_id}.lock")),
                    directory.join(format!("{session_id}.json")),
                ))
            }
        }
    }
}

/// The deletion hold of one checkout slot: the sentinel lock is held for
/// the whole deletion and is never unlinked, so a racing worker claim
/// fails instead of re-creating state underneath the delete.
#[must_use = "the deletion hold must live until the deletion finishes"]
pub(crate) struct CheckoutHold {
    _lock: CheckoutLock,
}

/// Takes the deletion hold of `slot`. A conflicting lock is a busy
/// checkout; a marker naming a different root or an active occupancy that
/// `confirm` cannot prove stopped refuses the deletion. Nothing is
/// written: no marker, no task record, no owner.
pub(crate) fn hold_stopped(
    project_directory: &Path,
    slot: &CheckoutSlot,
    confirm: impl Fn(&str, SystemTime) -> io::Result<crate::worker::stop::StopEvidence>,
) -> io::Result<CheckoutHold> {
    let (lock_path, marker) = slot.files_existing(project_directory)?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    lock.try_lock().map_err(|error| {
        let owner = fs::read(&marker)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Owner>(&bytes).ok())
            .map(|owner| format!(" by task {}", owner.task_id))
            .unwrap_or_default();
        io::Error::new(
            io::ErrorKind::WouldBlock,
            format!(
                "checkout {} is in use{owner}; it cannot be deleted ({error})",
                slot.root().display()
            ),
        )
    })?;
    let hold = CheckoutHold {
        _lock: CheckoutLock(lock),
    };
    let bytes = match fs::read(&marker) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(hold),
        Err(error) => return Err(error),
    };
    let owner: Owner = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    // The marker's root is compared as text: the checkout directory may
    // already be gone, making canonicalization impossible.
    if owner.root != slot.root() {
        return Err(io::Error::other(format!(
            "checkout lease of {} names {}, not this slot's root; refusing to delete",
            marker.display(),
            owner.root.display()
        )));
    }
    // Deletion protects the worktree for the PROCESSES, never for the
    // invocation: the active owner needs the real stop proof — an
    // invocation-end proof has no place here — and so does every task
    // in the pending-cleanup list, the tasks whose invocations ended
    // without their process exits confirmed. The same `claimed_at` of
    // the current owner is used for the list: it is later than the time
    // any entry was written, so a reboot proof that covers the owner
    // covers them too, and everything else is per-task evidence.
    // Every pending entry counts, including one that names the owner
    // itself: a finished-but-unconfirmed owner is inactive yet its
    // processes are exactly what the list protects. Duplicates collapse.
    let owner_claimed_at = match owner.claimed_at_ms {
        Some(ms) => UNIX_EPOCH + Duration::from_millis(ms),
        None => fs::metadata(&marker)?.modified()?,
    };
    let mut occupied: Vec<(String, SystemTime)> = Vec::new();
    if owner.active {
        occupied.push((owner.task_id.clone(), owner_claimed_at));
    }
    for pending in &owner.pending_cleanup {
        let at = match pending {
            PendingCleanup::Stamped { claimed_at_ms, .. } => {
                UNIX_EPOCH + Duration::from_millis(*claimed_at_ms)
            }
            PendingCleanup::Bare(_) => owner_claimed_at,
        };
        occupied.push((pending.task_id().to_owned(), at));
    }
    occupied.sort();
    occupied.dedup();
    if occupied.is_empty() {
        return Ok(hold);
    }
    for (task, claimed_at) in &occupied {
        match confirm(task, *claimed_at)? {
            crate::worker::stop::StopEvidence::Confirmed(_) => {}
            crate::worker::stop::StopEvidence::Unconfirmed {
                unconfirmed,
                releases_when,
                ..
            } => {
                return Err(io::Error::other(format!(
                    "checkout {} is still occupied by task {task}: {unconfirmed}; \
                     it will be released automatically when {releases_when}; the session cannot be deleted",
                    slot.root().display()
                )));
            }
        }
    }
    Ok(hold)
}

#[derive(Debug)]
pub(crate) struct CheckoutLease {
    protects_deletion: bool,
    _lock: CheckoutLock,
    marker: PathBuf,
    owner: Owner,
}

// No release-on-drop: the lease leaving scope says NOTHING about the
// native invocation. An abort, a panic or a dropped future is exactly
// the case in which the operation may still run natively, so the marker
// must stay active and be released later only on real evidence — the
// invocation's persisted end proof or the independent stop proof.
// Releasing the sentinel lock here is correct and sufficient: the next
// claimant takes it and evaluates the stale marker itself.

#[derive(Debug)]
struct CheckoutLock(File);

impl Drop for CheckoutLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl CheckoutLease {
    pub(crate) fn recover(
        project_directory: &Path,
        slot: &CheckoutSlot,
        root: &Path,
        task_id: &str,
        persist: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let (lock_path, marker) = slot.files(project_directory)?;
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;
        lock.try_lock().map_err(|error| {
            io::Error::other(format!("checkout still has an active writer: {error}"))
        })?;
        let _lock = CheckoutLock(lock);
        let marker_bytes = match fs::read(&marker) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // A managed checkout whose session never existed has no
                // sentinel marker at all: there is nothing to retire, and
                // recovery must not silently succeed against nothing.
                return Err(io::Error::other(format!(
                    "the isolated checkout's sentinel marker {} no longer exists or never existed; recovery has no lease to retire",
                    marker.display()
                )));
            }
            Err(error) => return Err(error),
        };
        let mut owner: Owner = serde_json::from_slice(&marker_bytes).map_err(io::Error::other)?;
        // The root comparison uses the canonical form when the tree still
        // exists and the recorded comparison otherwise: a deleted checkout
        // (deleted only after the stop proof existed) cannot be
        // canonicalized, and its marker — living in the sentinel
        // namespace — still needs the pending entries retired.
        let root_matches = match fs::canonicalize(root) {
            Ok(canonical) => owner.root == canonical,
            Err(_) => owner.root == root,
        };
        // The task being recovered must belong to THIS slot — proven by
        // the caller resolving its recorded checkout path against the
        // slot root before invoking recovery — and its stop proof must
        // already exist (`persist` writes it below; the caller only
        // reaches recovery with the evidence in hand). Another task may
        // actively own the checkout: recovery then still retires only
        // the recovered task's own entries — never touching the active
        // owner's occupancy.
        if !root_matches {
            return Err(io::Error::other(
                "checkout recovery does not match its owning task",
            ));
        }
        persist()?;
        // `persist` just wrote the stop proof into the task's record,
        // so neither its occupancy nor its pending-cleanup entry carries
        // any protection anymore — regardless of who the active owner is.
        // Only entries belonging to the recovered task are retired, and
        // the marker is rewritten ONLY when that actually changes it:
        // a recovery that touches nothing here leaves the file — inode
        // included — exactly as the active owner wrote it.
        let had_entry = owner
            .pending_cleanup
            .iter()
            .any(|pending| pending.task_id() == task_id);
        let was_owner = owner.task_id == task_id;
        // Judge against the ORIGINAL persisted state: retiring the
        // current owner's active occupancy or one of its pending entries
        // is a change that must reach the disk. Anything else — an
        // unrelated owner, or a repeat recovery of a task already fully
        // retired — leaves the file, inode included, exactly as written.
        let changes_marker = had_entry || (was_owner && owner.active);
        if !changes_marker {
            return Ok(());
        }
        owner
            .pending_cleanup
            .retain(|pending| pending.task_id() != task_id);
        if was_owner {
            owner.active = false;
        }
        crate::persist::atomic_write(
            &marker,
            &serde_json::to_string_pretty(&owner).map_err(io::Error::other)?,
        )?;
        Ok(())
    }

    /// Claim the direct checkout for `task_id`. A previous occupancy still
    /// marked active is passed to `verify` with the time it began; it is
    /// released when `verify` proves that the invocation it belongs to is
    /// over — by its own returned state or by its processes having stopped.
    pub(crate) fn claim(
        project_directory: &Path,
        slot: &CheckoutSlot,
        root: &Path,
        task_id: &str,
        verify: impl FnOnce(&str, SystemTime) -> io::Result<crate::worker::stop::StopEvidence>,
    ) -> io::Result<Self> {
        let root = fs::canonicalize(root)?;
        fs::create_dir_all(project_directory)?;
        let (lock_path, marker) = slot.files(project_directory)?;
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;
        if let Err(error) = lock.try_lock() {
            let owner = match fs::read(&marker) {
                Ok(bytes) => serde_json::from_slice::<Owner>(&bytes)
                    .map(|owner| owner.task_id)
                    .map_err(io::Error::other)?,
                Err(read) if read.kind() == io::ErrorKind::NotFound => {
                    "opening task (owner record pending)".into()
                }
                Err(read) => return Err(read),
            };
            return Err(io::Error::other(format!(
                "checkout {} is in use by running task {owner}; it is released automatically when that task finishes ({error})",
                root.display()
            )));
        }
        let lock = CheckoutLock(lock);
        // Deletion protection accumulates only where deletion exists:
        // the isolated managed worktree. The main directory is never
        // deleted through this machinery, so its marker does not collect
        // entries — the control lease and the task record remain the
        // recovery surface there.
        let protects_deletion = matches!(slot, CheckoutSlot::Isolated { .. });
        let mut released = None;
        let mut pending_cleanup = Vec::new();
        match fs::read(&marker) {
            Ok(bytes) => {
                let mut previous: Owner =
                    serde_json::from_slice(&bytes).map_err(io::Error::other)?;
                if previous.root != root {
                    return Err(io::Error::other("checkout lease identity mismatch"));
                }
                if previous.active {
                    let claimed_at = match previous.claimed_at_ms {
                        Some(ms) => UNIX_EPOCH + Duration::from_millis(ms),
                        None => fs::metadata(&marker)?.modified()?,
                    };
                    match verify(&previous.task_id, claimed_at)? {
                        crate::worker::stop::StopEvidence::Confirmed(proof) => {
                            let mut note = serde_json::json!({
                                "released": proof.reason.as_str(),
                                "previous_task_id": previous.task_id,
                            });
                            if let Some(detail) = &proof.detail {
                                note["detail"] = serde_json::Value::String(detail.clone());
                            }
                            released = Some(note);
                            // An invocation-end release says nothing about
                            // the processes the released invocation started:
                            // its deletion protection moves into the
                            // pending-cleanup list, which the marker then
                            // carries forward through every later owner.
                            if protects_deletion
                                && !proof.cleanup_proven
                                && !previous
                                    .pending_cleanup
                                    .iter()
                                    .any(|pending| pending.task_id() == previous.task_id)
                            {
                                let stamped_at = previous.claimed_at_ms.unwrap_or_else(|| {
                                    claimed_at
                                        .duration_since(UNIX_EPOCH)
                                        .map(|since| since.as_millis() as u64)
                                        .unwrap_or(0)
                                });
                                previous.pending_cleanup.push(PendingCleanup::Stamped {
                                    task_id: previous.task_id.clone(),
                                    claimed_at_ms: stamped_at,
                                });
                            }
                        }
                        crate::worker::stop::StopEvidence::Unconfirmed {
                            task_id,
                            unconfirmed,
                            releases_when,
                        } => {
                            return Err(io::Error::other(format!(
                                "checkout {} is still occupied by task {task_id}: {unconfirmed}; it will be released automatically when {releases_when}",
                                root.display()
                            )));
                        }
                    }
                }
                if protects_deletion {
                    pending_cleanup = previous.pending_cleanup;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let claimed_at_ms = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(io::Error::other)?
                .as_millis(),
        )
        .map_err(io::Error::other)?;
        let owner = Owner {
            task_id: task_id.into(),
            root,
            active: true,
            claimed_at_ms: Some(claimed_at_ms),
            released,
            pending_cleanup,
        };
        crate::persist::atomic_write(
            &marker,
            &serde_json::to_string_pretty(&owner).map_err(io::Error::other)?,
        )?;
        Ok(Self {
            _lock: lock,
            marker,
            owner,
            protects_deletion,
        })
    }

    /// Ends this occupancy. `cleanup_unconfirmed` is exactly the
    /// invocation's own verdict about the processes IT started: when
    /// their exit is unconfirmed, the deletion protection of this task
    /// moves into the marker's pending-cleanup list, carried forward
    /// through every later owner until a real stop verification passes.
    pub(crate) fn finish(mut self, cleanup_unconfirmed: bool) -> io::Result<()> {
        self.owner.active = false;
        if self.protects_deletion
            && cleanup_unconfirmed
            && !self
                .owner
                .pending_cleanup
                .iter()
                .any(|pending| pending.task_id() == self.owner.task_id)
        {
            self.owner.pending_cleanup.push(PendingCleanup::Stamped {
                task_id: self.owner.task_id.clone(),
                claimed_at_ms: self.owner.claimed_at_ms.unwrap_or(0),
            });
        }
        crate::persist::atomic_write(
            &self.marker,
            &serde_json::to_string_pretty(&self.owner).map_err(io::Error::other)?,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    fn fixture() -> PathBuf {
        let root = std::env::temp_dir().join(format!("ruagent-co-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::canonicalize(&root).unwrap()
    }

    fn always_confirmed(
        _task: &str,
        _at: SystemTime,
    ) -> io::Result<crate::worker::stop::StopEvidence> {
        Ok(crate::worker::stop::StopEvidence::rebooted())
    }

    fn never_confirmed(
        task: &str,
        _at: SystemTime,
    ) -> io::Result<crate::worker::stop::StopEvidence> {
        Ok(crate::worker::stop::StopEvidence::Unconfirmed {
            task_id: task.into(),
            unconfirmed: "processes may still run".into(),
            releases_when: "they verifiably exit".into(),
        })
    }

    #[test]
    fn recover_current_active_owner_persists_retirement() {
        use std::os::unix::fs::MetadataExt;
        // RAII-cleaned even on panic — this test manages its own tree.
        let tree = crate::testing::util::TempTree::unique("co-recover-owner");
        let project = tree.path().canonicalize().unwrap();
        let slot = CheckoutSlot::Main {
            root: project.clone(),
        };
        let lease =
            CheckoutLease::claim(&project, &slot, &project, "task-a", always_confirmed).unwrap();
        // The invocation is over: its lease (and with it the write lock)
        // is gone, but the marker still records the active occupancy.
        // Recovery of this owner must retire it ON DISK...
        drop(lease);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(
                &std::fs::read(project.join("direct-worker.json")).unwrap()
            )
            .unwrap()["active"],
            true
        );
        CheckoutLease::recover(&project, &slot, &project, "task-a", || Ok(())).unwrap();
        let persisted = serde_json::from_slice::<serde_json::Value>(
            &std::fs::read(project.join("direct-worker.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(persisted["active"], false);
        assert_eq!(persisted["task_id"], "task-a");
        // A repeated recovery is a no-op that does not rewrite unrelated
        // marker state — the inode is untouched.
        let inode = std::fs::metadata(project.join("direct-worker.json"))
            .unwrap()
            .ino();
        CheckoutLease::recover(&project, &slot, &project, "task-a", || Ok(())).unwrap();
        assert_eq!(
            std::fs::metadata(project.join("direct-worker.json"))
                .unwrap()
                .ino(),
            inode
        );
    }

    #[test]
    fn slots_have_distinct_lease_files() {
        let project = fixture();
        let main = CheckoutSlot::Main {
            root: project.clone(),
        };
        let iso = CheckoutSlot::Isolated {
            session_id: uuid::Uuid::new_v4().to_string(),
            root: project.join("w-x"),
        };
        // Sequential claims in one process: the same slot conflicts while
        // held, other slots are independent.
        let lease_a =
            CheckoutLease::claim(&project, &main, &project, "task-a", always_confirmed).unwrap();
        assert!(
            CheckoutLease::claim(&project, &main, &project, "task-b", always_confirmed).is_err()
        );
        let lease_iso =
            CheckoutLease::claim(&project, &iso, &project, "task-c", always_confirmed).unwrap();
        lease_iso.finish(false).unwrap();
        lease_a.finish(false).unwrap();
        // After finishing, a new claim succeeds.
        let again =
            CheckoutLease::claim(&project, &main, &project, "task-d", always_confirmed).unwrap();
        again.finish(false).unwrap();
        // The isolated slot lives under checkouts/.
        assert!(project.join("checkouts").is_dir());
    }

    #[test]
    fn hold_stopped_without_marker_passes() {
        let project = fixture();
        let sid = uuid::Uuid::new_v4().to_string();
        let slot = CheckoutSlot::Isolated {
            session_id: sid.clone(),
            root: project.join("gone"),
        };
        let hold = hold_stopped(&project, &slot, always_confirmed).unwrap();
        // The sentinel exists and survives.
        assert!(
            project
                .join("checkouts")
                .join(format!("{sid}.lock"))
                .exists()
        );
        drop(hold);
        assert!(
            project
                .join("checkouts")
                .join(format!("{sid}.lock"))
                .exists()
        );
        // No marker was written.
        assert!(
            !project
                .join("checkouts")
                .join(format!("{sid}.json"))
                .exists()
        );
    }

    #[test]
    fn hold_stopped_inactive_marker_with_wrong_root_refuses() {
        let project = fixture();
        let sid = uuid::Uuid::new_v4().to_string();
        let root = project.join("x");
        let slot = CheckoutSlot::Isolated {
            session_id: sid.clone(),
            root: root.clone(),
        };
        // Write an inactive marker naming a DIFFERENT root.
        let directory = project.join("checkouts");
        std::fs::create_dir_all(&directory).unwrap();
        let owner = serde_json::json!({
            "task_id": "t", "root": project.join("elsewhere"), "active": false,
        });
        std::fs::write(
            directory.join(format!("{sid}.json")),
            serde_json::to_string(&owner).unwrap(),
        )
        .unwrap();
        assert!(hold_stopped(&project, &slot, always_confirmed).is_err());
    }

    #[test]
    fn hold_stopped_unconfirmed_active_refuses_and_writes_nothing() {
        let project = fixture();
        let sid = uuid::Uuid::new_v4().to_string();
        let root = project.join("x");
        let slot = CheckoutSlot::Isolated {
            session_id: sid.clone(),
            root: root.clone(),
        };
        // An active occupancy, unconfirmed.
        std::fs::create_dir_all(&root).unwrap();
        let lease =
            CheckoutLease::claim(&project, &slot, &root, "task-live", always_confirmed).unwrap();
        lease.finish(false).unwrap();
        // Re-mark it active by hand (as a crashed task would leave it).
        let directory = project.join("checkouts");
        let marker_path = directory.join(format!("{sid}.json"));
        let mut owner: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&marker_path).unwrap()).unwrap();
        owner["active"] = serde_json::json!(true);
        let bytes_before = serde_json::to_string_pretty(&owner).unwrap();
        std::fs::write(&marker_path, &bytes_before).unwrap();
        let result = hold_stopped(&project, &slot, never_confirmed);
        assert!(result.is_err());
        // The marker bytes are unchanged.
        assert_eq!(std::fs::read_to_string(&marker_path).unwrap(), bytes_before);
        // A confirmed one passes.
        assert!(hold_stopped(&project, &slot, always_confirmed).is_ok());
    }

    /// §4.2 续跑门禁 — the production confirmation closure, not the test
    /// stubs above: `worker_stop::confirm_stopped` over a REAL task store.
    /// A Pi record with confirmed cleanup passes the stopped gate; an
    /// unconfirmed record (cleanup never confirmed, processes unknown)
    /// refuses recovery of the active occupancy.
    fn real_confirm(
        store: &crate::worker::task::WorkTaskStore,
    ) -> impl Fn(&str, SystemTime) -> io::Result<crate::worker::stop::StopEvidence> + '_ {
        move |task, at| crate::worker::stop::confirm_stopped(store, task, at)
    }

    fn real_store(
        project_root: &std::path::Path,
    ) -> (PathBuf, PathBuf, crate::worker::task::WorkTaskStore) {
        let home = std::env::temp_dir().join(format!("ruagent-co-home-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        let paths = crate::project::RuagentPaths::from_root_for_test(home.clone());
        let project =
            crate::project::ProjectIdentity::from_recorded_root(project_root, true).unwrap();
        let store = crate::worker::task::WorkTaskStore::open(
            &paths,
            project.clone(),
            Some(uuid::Uuid::new_v4().to_string()),
        )
        .unwrap();
        let task_dir = paths.task_dir(&project);
        (home, task_dir, store)
    }

    fn pi_terminal_record(
        store: &crate::worker::task::WorkTaskStore,
        task_dir: &std::path::Path,
        task_id: &str,
        confirmed: bool,
        project_root: &std::path::Path,
    ) {
        let store_task_path = |id: &str| task_dir.join(format!("{id}.json"));
        let request = crate::worker::WorkRequest {
            worker_profile: Some("pi-main".into()),
            pi_operation: Default::default(),
            task_id: task_id.into(),
            prompt: "p".into(),
            cwd: project_root.to_path_buf(),
            session_cwd: None,
            session: crate::worker::WorkerSession::New {
                session_id: uuid::Uuid::new_v4(),
            },
            checkout_mode: crate::worker::CheckoutMode::CurrentDirectory,
            baseline: None,
            system_prompt: None,
            rules_hash: None,
        };
        let mut record = store.create_pending(&request).unwrap();
        record.backend =
            crate::worker::task::BackendField(Some(crate::worker::task::BackendState::Pi(
                Box::new(crate::worker::backend::pi::PiTaskRecord {
                    turn_capable: true,
                    binding: None,
                    binding_invalid: false,
                    phase: crate::worker::backend::pi::PiPhase::Finished,
                    controls: Vec::new(),
                    agent_info: None,
                    negotiated_capabilities: None,
                    verification: Default::default(),
                    // No recorded process identity: an unconfirmed record of this
                    // shape can never prove its processes exited (进程退出证明
                    // is exactly what the gate demands).
                    process: None,
                    cleanup_confirmed: confirmed,
                    external_advancement: None,
                    outcome: None,
                    end_proof: None,
                    event_log: None,
                    events_truncated: false,
                    before: None,
                    after: None,
                    control_result: None,
                    ownership_path: None,
                    ownership_token: None,
                    ownership_receipt: None,
                }),
            )));
        record.status = crate::worker::task::WorkTaskStatus::Interrupted;
        let json = serde_json::to_string_pretty(&record).unwrap();
        crate::persist::atomic_write(&store_task_path(task_id), &json).unwrap();
    }

    #[test]
    fn recovery_gate_uses_real_confirm_stopped_evidence() {
        let project = fixture();
        let (_home, task_dir1, store) = real_store(&project);
        let sid = uuid::Uuid::new_v4().to_string();
        let root = project.join("x-real");
        std::fs::create_dir_all(&root).unwrap();
        let slot = CheckoutSlot::Isolated {
            session_id: sid.clone(),
            root: root.clone(),
        };
        // A confirmed-cleanup task: the real evidence path passes and the
        // lease is recoverable.
        pi_terminal_record(&store, &task_dir1, "confirmed-task", true, &project);
        {
            let lease = CheckoutLease::claim(
                &project,
                &slot,
                &root,
                "confirmed-task",
                real_confirm(&store),
            )
            .unwrap();
            lease.finish(false).unwrap();
        }
        // Mark the occupancy active again (as a crash would leave it):
        // the same confirmed evidence recovers it, because the record's
        // own proof says every process is gone.
        let directory = project.join("checkouts");
        let marker_path = directory.join(format!("{sid}.json"));
        let mut owner: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&marker_path).unwrap()).unwrap();
        owner["active"] = serde_json::json!(true);
        std::fs::write(&marker_path, serde_json::to_string_pretty(&owner).unwrap()).unwrap();
        assert!(hold_stopped(&project, &slot, real_confirm(&store)).is_ok());

        // An UNCONFIRMED task (no process identity recorded, cleanup never
        // confirmed) refuses the very same active occupancy — the real
        // evidence, not a stub.
        let project2 = fixture();
        let (_home2, task_dir2, store2) = real_store(&project2);
        pi_terminal_record(&store2, &task_dir2, "unconfirmed-task", false, &project2);
        let sid2 = uuid::Uuid::new_v4().to_string();
        let root2 = project2.join("x-real");
        std::fs::create_dir_all(&root2).unwrap();
        let slot2 = CheckoutSlot::Isolated {
            session_id: sid2.clone(),
            root: root2.clone(),
        };
        {
            let lease = CheckoutLease::claim(
                &project2,
                &slot2,
                &root2,
                "unconfirmed-task",
                real_confirm(&store2),
            )
            .unwrap();
            lease.finish(false).unwrap();
        }
        let marker2 = project2.join("checkouts").join(format!("{sid2}.json"));
        let mut owner2: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&marker2).unwrap()).unwrap();
        owner2["active"] = serde_json::json!(true);
        std::fs::write(&marker2, serde_json::to_string_pretty(&owner2).unwrap()).unwrap();
        let refused = hold_stopped(&project2, &slot2, real_confirm(&store2));
        assert!(
            refused.is_err(),
            "an unconfirmed active occupancy must refuse recovery"
        );
    }
}
