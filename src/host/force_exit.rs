//! Force-quit: the application is exiting and may be a power loss. Every
//! worker whose processes can be *verified* is killed now; unverifiable
//! ones are recorded, never killed — a PID that cannot be proved to be the
//! worker's is a different user's process as often as it is the worker's.
//! Nothing is auto-resumed; the next open recovers context from the
//! persisted facts the `forced_exit` marker starts.

use super::session::SessionHost;
use crate::process::read_receipt;
use crate::worker::task::WorkTaskRecord;
use serde::Serialize;

/// What `force_exit` did, also persisted as the `forced_exit` event's
/// payload.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ForceExitReport {
    /// Whether a turn (or admin op) was running when the exit began.
    pub(crate) turn_running: bool,
    /// Worker tasks at least one verified process group was signalled
    /// for. A task whose targets were all gone before the signal is
    /// neither killed nor unconfirmed.
    pub(crate) killed_tasks: Vec<String>,
    /// Worker tasks whose process identities could not be verified; they
    /// were not signalled. A next open confirms them, it does not resume.
    pub(crate) unconfirmed_tasks: Vec<String>,
    /// PIDs or PGIDs signalled.
    pub(crate) signalled: Vec<u32>,
    /// Whether the `forced_exit` marker was actually appended. `false`
    /// means the next open classifies this exit as `unclean_exit`.
    #[serde(skip)]
    pub(crate) marker_written: bool,
    /// Problems that did not stop the exit, kept for diagnosis.
    #[serde(skip)]
    pub(crate) diagnostics: Vec<String>,
}

/// The result of one signal: `Killed` delivered, `NotFound` means the
/// target was already gone (equally safe), `Failed` means the signal
/// could not be delivered — never reported as killed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KillOutcome {
    Killed,
    NotFound,
    Failed,
}

fn kill_target(pid: u32, group: bool) -> KillOutcome {
    if pid == 0 || pid > i32::MAX as u32 {
        return KillOutcome::Failed;
    }
    #[cfg(unix)]
    {
        let target = if group { -(pid as i32) } else { pid as i32 };
        if unsafe { libc::kill(target, libc::SIGKILL) } == 0 {
            return KillOutcome::Killed;
        }
        if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            return KillOutcome::NotFound;
        }
        KillOutcome::Failed
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, group);
        KillOutcome::Failed
    }
}

/// What the process table proves about a recorded identity.
enum IdentityVerdict {
    /// The process (and, for a group target, the whole recorded group)
    /// is gone: the record is stale, nothing needs a signal.
    Dead,
    /// A live process carries the recorded start token: it IS the
    /// process this task started and may be signalled.
    Killable,
    /// Anything else — no token, a live pid whose token differs (the
    /// pid was reused), a group whose leader died but still has
    /// members, a query error, an invalid pid. Never signalled: a
    /// reused pid/pgid cannot be told apart from an unrelated one.
    Unverifiable,
}

/// The verdict for a recorded identity, group-aware: when `group` is
/// true and the recorded pid is gone, the verdict checks whether the
/// process GROUP (the same id, pgid == pid) still has members. A live
/// group whose recorded leader is dead cannot be safely attributed to
/// this task — descendants may remain but their identity was never
/// recorded — so it is Unverifiable, never signalled.
fn identity_verdict(pid: u32, start_token: Option<&str>, group: bool) -> IdentityVerdict {
    if pid == 0 || pid > i32::MAX as u32 {
        return IdentityVerdict::Unverifiable;
    }
    match crate::process::query_process_start(pid) {
        Ok(None) => {
            if !group {
                return IdentityVerdict::Dead;
            }
            match crate::process::is_executing(pid, true) {
                Ok(false) => IdentityVerdict::Dead,
                Ok(true) | Err(_) => IdentityVerdict::Unverifiable,
            }
        }
        Ok(Some(observed)) => match start_token {
            Some(token) if observed == token => IdentityVerdict::Killable,
            _ => IdentityVerdict::Unverifiable,
        },
        Err(_) => IdentityVerdict::Unverifiable,
    }
}

/// The verdict for one recorded adapter process: dead needs nothing,
/// killable is pushed to `targets`, everything else is reported — a
/// record that cannot be verified must never be silently treated as
/// handled, so the task it belongs to stays unconfirmed.
fn plan_identity(
    pid: u32,
    start_token: Option<&str>,
    group: bool,
    what: &str,
    targets: &mut Vec<(u32, bool)>,
    unverifiable: &mut Vec<String>,
) {
    match identity_verdict(pid, start_token, group) {
        IdentityVerdict::Dead => {}
        IdentityVerdict::Killable => targets.push((pid, group)),
        IdentityVerdict::Unverifiable => {
            let detail = if group
                && crate::process::query_process_start(pid)
                    .ok()
                    .flatten()
                    .is_none()
            {
                format!(
                    "{what} process {pid} exited but its process group still runs or cannot be checked"
                )
            } else {
                format!("{what} process {pid} cannot be identity-verified")
            };
            unverifiable.push(detail);
        }
    }
}

/// The verified kill targets of one task record plus the recorded
/// processes that could NOT be verified. Nothing unverified is ever
/// signalled — a PID that cannot be proved to be the worker's may be a
/// different user's process.
struct KillPlan {
    /// (pid, is-group) targets whose start token matched a live process.
    targets: Vec<(u32, bool)>,
    /// Why recorded processes were not verifiable, for the report.
    unverifiable: Vec<String>,
    /// Any identity this task's record actually contains — adapter
    /// processes and receipt entries, alive or declared exited. An
    /// all-dead record is not "no identity recorded".
    has_recorded_identity: bool,
}

/// Receipt processes are only signalled when each one's recorded start
/// token still matches the live process; a receipt written before
/// tokens existed (no `start_token`) fails closed.
fn verify_receipt_processes(
    processes: &[crate::process::OwnedProcess],
    unverifiable: &mut Vec<String>,
) -> Vec<(u32, bool)> {
    let mut targets = Vec::new();
    for process in processes {
        if process.exited {
            continue;
        }
        match identity_verdict(process.pid, process.start_token.as_deref(), process.group) {
            // Already dead is like an exited record: nothing to signal.
            IdentityVerdict::Dead => {}
            IdentityVerdict::Killable => targets.push((process.pid, process.group)),
            IdentityVerdict::Unverifiable => unverifiable.push(format!(
                "receipt process {} cannot be identity-verified",
                process.pid
            )),
        }
    }
    targets
}

fn kill_plan(record: &WorkTaskRecord) -> KillPlan {
    let mut plan = KillPlan {
        targets: Vec::new(),
        unverifiable: Vec::new(),
        has_recorded_identity: !record.process.is_none()
            || !record.later_processes.is_empty()
            || matches!(
                record.backend(),
                Some(crate::worker::task::BackendState::Pi(pi)) if pi.process.is_some()
            )
            || matches!(
                record.backend(),
                Some(crate::worker::task::BackendState::Generic(generic)) if generic.adapter_pid.is_some()
            ),
    };
    // The adapter's own identity: `process` and every `later_processes`
    // entry are recorded group leaders; a token-verified live one is
    // killed as a group.
    for identity in record.process.iter().chain(&record.later_processes) {
        plan_identity(
            identity.pid,
            Some(identity.start_token.as_str()),
            true,
            "adapter",
            &mut plan.targets,
            &mut plan.unverifiable,
        );
    }
    // Backend adapter identities.
    if let Some(crate::worker::task::BackendState::Pi(pi)) = record.backend() {
        if let Some(process) = &pi.process {
            plan_identity(
                process.pid,
                Some(process.start_token.as_str()),
                true,
                "Pi adapter",
                &mut plan.targets,
                &mut plan.unverifiable,
            );
        }
        // A recorded ownership receipt lists exactly the processes this
        // run started; token-checked, then each process re-verified.
        if let (Some(path), Some(token)) = (&pi.ownership_path, &pi.ownership_token) {
            match read_receipt(path) {
                Ok(receipt) if receipt.token == *token && receipt.version == 1 => {
                    // Exited entries count as recorded identities too.
                    plan.has_recorded_identity |= !receipt.processes.is_empty();
                    plan.targets.extend(verify_receipt_processes(
                        &receipt.processes,
                        &mut plan.unverifiable,
                    ));
                }
                Ok(_) => plan
                    .unverifiable
                    .push("ownership receipt identity mismatch".into()),
                Err(error) => plan
                    .unverifiable
                    .push(format!("ownership receipt unreadable: {error}")),
            }
        }
    }
    if let Some(crate::worker::task::BackendState::Generic(generic)) = record.backend() {
        if let Some(pid) = generic.adapter_pid {
            plan_identity(
                pid,
                generic.adapter_start_token.as_deref(),
                true,
                "GA adapter",
                &mut plan.targets,
                &mut plan.unverifiable,
            );
        }
        match crate::worker::backend::generic::ownership_identity(generic) {
            Ok(Some((path, token))) => match read_receipt(&path) {
                Ok(receipt) if receipt.token == token && receipt.version == 1 => {
                    // Exited entries count as recorded identities too.
                    plan.has_recorded_identity |= !receipt.processes.is_empty();
                    plan.targets.extend(verify_receipt_processes(
                        &receipt.processes,
                        &mut plan.unverifiable,
                    ));
                }
                Ok(_) => plan
                    .unverifiable
                    .push("GA ownership receipt identity mismatch".into()),
                Err(error) => plan
                    .unverifiable
                    .push(format!("GA ownership receipt unreadable: {error}")),
            },
            Ok(None) => {}
            Err(error) => plan
                .unverifiable
                .push(format!("GA ownership identity error: {error}")),
        }
    }
    if matches!(
        record.backend(),
        Some(crate::worker::task::BackendState::Antigravity(antigravity)) if antigravity.ownership_gap
    ) {
        // Descendant groups were seen that identity checks could not
        // verify: this task's processes are declared not fully known.
        plan.unverifiable
            .push("an unverifiable Antigravity process group was recorded".into());
    }
    plan
}

/// Tail repair and the marker are one critical section under the
/// events log's own lock, tried exactly once and never blocking:
/// a power-loss exit must not wait on an in-flight append. When
/// the lock is busy or the write fails no marker is appended; the
/// leftover lock record then classifies the exit as `unclean_exit`,
/// and the failure is left in the report for diagnostics.
fn write_forced_exit_marker(event_path: &std::path::Path, report: &mut ForceExitReport) {
    match crate::session::try_append_event_file(
        event_path,
        "forced_exit",
        serde_json::to_value(&*report).unwrap_or_else(|_| serde_json::json!({})),
    ) {
        Ok(true) => report.marker_written = true,
        Ok(false) => report
            .diagnostics
            .push("forced_exit marker skipped: the events log lock is held".into()),
        Err(error) => report
            .diagnostics
            .push(format!("forced_exit marker not written: {error}")),
    }
}

impl SessionHost {
    /// The application is exiting and may be a power loss: kill every
    /// worker whose processes verify, append the `forced_exit` marker, and
    /// return. The session lock's record stays — the next open takes it
    /// over with the marker deciding `forced_exit` vs `unclean_exit`.
    /// Runs in whatever order verification allows; an identity that cannot
    /// be proven is recorded and left alone.
    pub(crate) fn force_exit(&self) -> ForceExitReport {
        let mut report = ForceExitReport {
            turn_running: self.is_running(),
            killed_tasks: Vec::new(),
            unconfirmed_tasks: Vec::new(),
            signalled: Vec::new(),
            marker_written: false,
            diagnostics: Vec::new(),
        };
        // The session guard serializes this with `close`: whichever takes
        // it first owns the exit. A close that already released the guard
        // means the session cleanly closed — a `forced_exit` marker after
        // that would wrongly classify the clean close, so this force
        // exit is a no-op. The mutex is held for the whole verification
        // so a close cannot take the guard away mid-exit.
        let guard = crate::locked(&self.0.guard);
        if guard.is_none() {
            report
                .diagnostics
                .push("session already closed; forced_exit marker skipped".into());
            return report;
        }
        let active = self.0.worker_runtime.active();
        let store = self.0.runner.task_store();
        for address in &active {
            let record = store.load(&address.task_id);
            match record {
                Ok(Some(record)) => {
                    let plan = kill_plan(&record);
                    // Every verified target is signalled; a target the
                    // signal could not reach and is not confirmed dead
                    // makes the task unconfirmed — nothing is reported
                    // killed that was not.
                    let mut failed_signals = 0usize;
                    // At least one signal actually delivered: only then
                    // may the task be reported killed — a plan whose
                    // targets all died before the signal is a task that
                    // exited on its own, not one we killed.
                    let mut signalled_this_task = false;
                    for (pid, group) in &plan.targets {
                        match kill_target(*pid, *group) {
                            KillOutcome::Killed => {
                                signalled_this_task = true;
                                report.signalled.push(*pid);
                            }
                            // Already gone: verified dead, not a signal.
                            KillOutcome::NotFound => {}
                            KillOutcome::Failed => failed_signals += 1,
                        }
                    }
                    let mut unconfirmed: Vec<String> = plan.unverifiable;
                    if plan.targets.is_empty() && !plan.has_recorded_identity {
                        unconfirmed.push("no verifiable process identity recorded".into());
                    }
                    if failed_signals > 0 {
                        unconfirmed.push(format!(
                            "SIGKILL failed for {failed_signals} verified target(s)"
                        ));
                    }
                    if unconfirmed.is_empty() && signalled_this_task {
                        report.killed_tasks.push(address.task_id.clone());
                    } else if unconfirmed.is_empty() {
                        // Identities existed and every one was verifiably
                        // dead: the task exited on its own — it is neither
                        // killed nor unconfirmed.
                    } else {
                        report.unconfirmed_tasks.push(format!(
                            "{}: {}",
                            address.task_id,
                            unconfirmed.join("; ")
                        ));
                    }
                }
                Ok(None) => report
                    .unconfirmed_tasks
                    .push(format!("{}: task record not found", address.task_id)),
                Err(error) => report.unconfirmed_tasks.push(format!(
                    "{}: task record unreadable: {error}",
                    address.task_id
                )),
            }
        }
        let dir = crate::project::RuagentPaths::session_dir(
            &self.0.paths,
            &self.0.project,
            &self.0.session_id,
        );
        let event_path = dir.join("events.jsonl");
        write_forced_exit_marker(&event_path, &mut report);
        // The guard stays: `close` is not run and the lock record keeps the
        // mark a force exit leaves; the next open's `acquire` takes it over.
        report
    }

    /// Best-effort worker kill for `daemon/forceExit`: verifies and SIGKILLs
    /// active workers up to `deadline` without locking `guard` or writing a
    /// `forced_exit` marker (plan §9.3).
    pub(crate) fn kill_workers_best_effort(&self, deadline: std::time::Instant) {
        let active = self.0.worker_runtime.active();
        let store = self.0.runner.task_store();
        for address in &active {
            if std::time::Instant::now() >= deadline {
                break;
            }
            if let Ok(Some(record)) = store.load(&address.task_id) {
                let plan = kill_plan(&record);
                for (pid, group) in plan.targets {
                    if std::time::Instant::now() >= deadline {
                        break;
                    }
                    let _ = kill_target(pid, group);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ForceExitReport, write_forced_exit_marker};
    use std::fs::{self, OpenOptions};

    fn empty_report() -> ForceExitReport {
        ForceExitReport {
            turn_running: false,
            killed_tasks: Vec::new(),
            unconfirmed_tasks: Vec::new(),
            signalled: Vec::new(),
            marker_written: false,
            diagnostics: Vec::new(),
        }
    }

    fn marker_fixture(content: &[u8]) -> std::path::PathBuf {
        let base = std::env::temp_dir().join(format!("ruagent-fexit-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&base).unwrap();
        let event_path = base.join("events.jsonl");
        fs::write(&event_path, content).unwrap();
        event_path
    }

    const FRAMED: &[u8] =
        b"{\"version\":1,\"kind\":\"session_created\",\"timestamp_ms\":1,\"payload\":{}}\n";

    /// The marker append frames and writes in one go on an uncontended,
    /// already-framed log.
    #[test]
    fn forced_exit_marker_appends_on_a_framed_log() {
        let event_path = marker_fixture(FRAMED);
        let mut report = empty_report();
        write_forced_exit_marker(&event_path, &mut report);
        assert!(report.marker_written, "the marker is written");
        assert!(
            report.diagnostics.is_empty(),
            "no diagnostics on the clean path: {:?}",
            report.diagnostics
        );
        let text = fs::read_to_string(&event_path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "the marker is its own line");
        let marker: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(
            marker.get("kind").and_then(serde_json::Value::as_str),
            Some("forced_exit")
        );
        let _ = fs::remove_dir_all(event_path.parent().unwrap());
    }

    /// flock is per open file description: an independent second handle
    /// in this same thread sees the lock as busy, so the non-blocking
    /// marker append reports busy without ever waiting — no threads, no
    /// retries, and the blocking lock call is never made while the lock
    /// is held here.
    #[test]
    fn forced_exit_marker_skips_when_the_events_lock_is_held() {
        let event_path = marker_fixture(FRAMED);
        let before = fs::read(&event_path).unwrap();
        let holder = OpenOptions::new()
            .read(true)
            .append(true)
            .open(&event_path)
            .unwrap();
        holder.lock().unwrap();
        let mut report = empty_report();
        write_forced_exit_marker(&event_path, &mut report);
        assert!(!report.marker_written, "the marker is skipped");
        assert!(
            report
                .diagnostics
                .iter()
                .any(|line| line.contains("lock is held")),
            "the busy lock is diagnosed: {:?}",
            report.diagnostics
        );
        assert_eq!(
            fs::read(&event_path).unwrap(),
            before,
            "nothing is written underneath the held lock"
        );
        drop(holder);
        let _ = fs::remove_dir_all(event_path.parent().unwrap());
    }

    /// Repair and the marker share one critical section: a torn tail is
    /// quarantined and truncated before the marker lands as its own line.
    #[test]
    fn forced_exit_marker_repairs_a_torn_tail_in_the_same_section() {
        let fragment = br#"{"version":1,"kind":"session_crea"#;
        let mut bytes = FRAMED.to_vec();
        bytes.extend_from_slice(fragment);
        let event_path = marker_fixture(&bytes);
        let mut report = empty_report();
        write_forced_exit_marker(&event_path, &mut report);
        assert!(report.marker_written, "the marker follows the repair");
        let torn = event_path.with_file_name(format!(
            "events.jsonl.torn-{}",
            crate::persist::sha256_hex(fragment)
        ));
        assert_eq!(
            fs::read(&torn).unwrap(),
            fragment,
            "the torn bytes are quarantined byte-identically"
        );
        let text = fs::read_to_string(&event_path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "no merged line survives");
        let marker: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(
            marker.get("kind").and_then(serde_json::Value::as_str),
            Some("forced_exit")
        );
        let _ = fs::remove_dir_all(event_path.parent().unwrap());
    }

    /// A complete-but-illegal tail refuses the append: no marker, the
    /// refusal is diagnosed, and the file keeps every byte.
    #[test]
    fn forced_exit_marker_refused_on_an_illegal_tail() {
        let mut bytes = FRAMED.to_vec();
        bytes.extend_from_slice(
            br#"{"version":2,"kind":"session_created","timestamp_ms":1,"payload":{}}"#,
        );
        let event_path = marker_fixture(&bytes);
        let mut report = empty_report();
        write_forced_exit_marker(&event_path, &mut report);
        assert!(!report.marker_written, "an illegal tail refuses the marker");
        assert!(
            report
                .diagnostics
                .iter()
                .any(|line| line.contains("not written")),
            "the refusal is diagnosed: {:?}",
            report.diagnostics
        );
        assert_eq!(
            fs::read(&event_path).unwrap(),
            bytes,
            "a refused append never alters the file"
        );
        let _ = fs::remove_dir_all(event_path.parent().unwrap());
    }
}
