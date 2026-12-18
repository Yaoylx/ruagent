//! Decide whether a previous worker and the processes it started have
//! stopped, so its checkout or browser occupancy can be released without a
//! person. Only facts that prove a stop are accepted:
//! - holding the task's system file lock proves no ruagent process still runs
//!   that task (the kernel releases the lock when its holder exits);
//! - a PID whose start time differs from the recorded one, or that no longer
//!   exists, proves the recorded process exited; a matching start time keeps
//!   the occupancy;
//! - a trustworthy exit observation, or a differing start time, while a
//!   non-zombie process occupies the pid, proves the original process AND
//!   the same-numbered process group both ended: the kernel only reassigns
//!   a process id once the process and any process group of that number
//!   are over (POSIX.1-2024 XBD 4.17);
//! - `kill(-pgid, 0)` reporting no process proves the adapter's process group
//!   is empty;
//! - a system boot later than the claim proves every process from that time
//!   exited.
//!
//! This module only reads. It sends no signal and writes no file
//! (docs/pi_acp_integration_plan.md:81, :221).

use crate::process::ProcessIdentity;
use crate::process::{OwnershipReceipt, ProcessTable, Recorded, read_receipt};
use crate::worker::acp::RpcError;
use crate::worker::backend::generic::GenericTaskRecord;
use crate::worker::task::{WorkTaskRecord, WorkTaskStore};
use serde_json::Value;
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopReason {
    /// The record already confirms cleanup (Pi `cleanup_confirmed`, GA
    /// `idle_confirmed` or `stop_confirmed`).
    AlreadyConfirmed,
    /// The adapter, its process group and every receipt process are gone.
    ProcessGroupExited,
    /// The system booted after the occupancy was claimed.
    Rebooted,
    /// The invocation the checkout marker belongs to provably returned:
    /// a task id identifies exactly one invocation (a resume opens a new
    /// task id and `next_run` never copies an outcome), so the persisted
    /// finalization of that task's record IS that invocation ending. This
    /// says nothing about processes it started; `record_stop` must not be
    /// derived from it.
    InvocationEnded,
}

impl StopReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::AlreadyConfirmed => "already_confirmed",
            Self::ProcessGroupExited => "process_group_exited",
            Self::Rebooted => "rebooted",
            Self::InvocationEnded => "invocation_ended",
        }
    }
}

#[derive(Debug)]
pub(crate) struct StopProof {
    pub(crate) reason: StopReason,
    /// Why the reason applies, when one sentence says more than the enum.
    pub(crate) detail: Option<String>,
    /// Whether this proof covers the PROCESSES the invocation started.
    /// True for every `confirm_stopped` verdict; false for
    /// `InvocationEnded`, which says the invocation returned but nothing
    /// about its processes. Deletion of a checkout and `record_stop` only
    /// ever rest on the process-covering kind.
    pub(crate) cleanup_proven: bool,
    pub(crate) receipt: Option<OwnershipReceipt>,
    /// The task lock taken during the check. Keeping it until the caller has
    /// written the record back means nobody can change the record between
    /// the check and the write. `None` when the task directory is absent.
    _task_lock: Option<std::fs::File>,
}

#[derive(Debug)]
pub(crate) enum StopEvidence {
    Confirmed(StopProof),
    Unconfirmed {
        task_id: String,
        unconfirmed: String,
        releases_when: String,
    },
}

impl StopProof {
    /// The proof that a previous invocation returned, carrying the task
    /// lock only as long as the caller needs the record stable.
    pub(crate) fn invocation_ended(detail: String, task_lock: Option<std::fs::File>) -> Self {
        Self {
            reason: StopReason::InvocationEnded,
            detail: Some(detail),
            cleanup_proven: false,
            receipt: None,
            _task_lock: task_lock,
        }
    }
}

impl StopEvidence {
    /// A stop proven only by a reboot after the claim, with no task record
    /// to lock (old browser markers name no task).
    pub(crate) fn rebooted() -> Self {
        Self::Confirmed(StopProof {
            reason: StopReason::Rebooted,
            detail: None,
            cleanup_proven: true,
            receipt: None,
            _task_lock: None,
        })
    }
}

fn unconfirmed(task_id: &str, unconfirmed: String, releases_when: String) -> StopEvidence {
    StopEvidence::Unconfirmed {
        task_id: task_id.to_owned(),
        unconfirmed,
        releases_when,
    }
}

const AFTER_REBOOT: &str = "系统重启以后";

/// Whether task `task_id` of `store` and everything it started have stopped.
/// `claimed_at` is when the occupancy being released was taken.
/// `Err` only means a query itself failed; it is never read as "stopped".
pub(crate) fn confirm_stopped(
    store: &WorkTaskStore,
    task_id: &str,
    claimed_at: SystemTime,
) -> io::Result<StopEvidence> {
    let Some(task_lock) = store.try_lock_task(task_id)? else {
        return Ok(unconfirmed(
            task_id,
            format!("任务 {task_id} 仍由一个正在运行的 ruagent 进程持有"),
            "该进程结束这个任务以后".into(),
        ));
    };
    let proof = |reason, receipt| {
        StopEvidence::Confirmed(StopProof {
            reason,
            detail: None,
            cleanup_proven: true,
            receipt,
            _task_lock: task_lock,
        })
    };
    if booted_after(claimed_at)? {
        return Ok(proof(StopReason::Rebooted, None));
    }
    let record = match store.load(task_id) {
        Ok(Some(record)) => record,
        Ok(None) => {
            return Ok(unconfirmed(
                task_id,
                format!("任务记录 {task_id} 找不到"),
                AFTER_REBOOT.into(),
            ));
        }
        Err(error) => {
            return Ok(unconfirmed(
                task_id,
                format!("任务记录读不出：{error}"),
                AFTER_REBOOT.into(),
            ));
        }
    };
    Ok(match backend_stop(&record)? {
        Ok((reason, receipt)) => proof(reason, receipt),
        Err((unconfirmed_text, releases_when)) => {
            unconfirmed(task_id, unconfirmed_text, releases_when)
        }
    })
}

type BackendStop = Result<(StopReason, Option<OwnershipReceipt>), (String, String)>;

fn backend_stop(record: &WorkTaskRecord) -> io::Result<BackendStop> {
    if let Some(crate::worker::task::BackendState::Pi(pi)) = record.backend() {
        if pi.cleanup_confirmed {
            return Ok(Ok((StopReason::AlreadyConfirmed, None)));
        }
        let receipt = match (&pi.ownership_path, &pi.ownership_token) {
            (Some(path), Some(token)) => Some(receipt_for(path, token)?),
            _ => None,
        };
        return adapter_stop(
            "Pi",
            pi.process
                .as_ref()
                .map(|p| (p.pid, Some(p.start_token.as_str()))),
            receipt,
            true,
        );
    }
    if let Some(crate::worker::task::BackendState::Generic(generic)) = record.backend() {
        if generic.idle_confirmed || generic.stop_confirmed {
            return Ok(Ok((StopReason::AlreadyConfirmed, None)));
        }
        return generic_adapter_stop(generic);
    }
    if let Some(crate::worker::task::BackendState::Antigravity(antigravity)) = record.backend() {
        // A descendant group was observed whose identity could not be
        // verified, so the recorded processes below do not cover
        // everything this task may have started. The gap is checked
        // before a claimed confirmation: a record that holds both cannot
        // be treated as confirmed. Only the reboot proof (checked by the
        // caller) clears this.
        if antigravity.ownership_gap {
            return Ok(Err((
                "这个任务曾观察到无法核实身份的 Antigravity 进程组，无法确认它启动的进程已退出"
                    .into(),
                AFTER_REBOOT.into(),
            )));
        }
        if antigravity.cleanup_confirmed {
            return Ok(Ok((StopReason::AlreadyConfirmed, None)));
        }
    }
    // Every adapter process this task started must have stopped: the first
    // one, each later recovery client and each recorded Codex command group.
    let identities = record
        .process
        .iter()
        .chain(&record.later_processes)
        .collect::<Vec<_>>();
    if identities.is_empty() {
        return Ok(Err((
            "这个任务没有记下进程身份，无法确认它启动的进程已退出".into(),
            AFTER_REBOOT.into(),
        )));
    }
    let table = ProcessTable::capture()?;
    for ProcessIdentity { pid, start_token } in identities {
        if table.original_alive(*pid, Some(start_token))? {
            return Ok(Err((
                format!("worker 适配器进程 {pid} 仍在运行"),
                format!("进程 {pid} 退出以后"),
            )));
        }
        if table.executing(Recorded {
            pid: *pid,
            group: true,
            start_token: Some(start_token),
            exited: false,
        })? {
            return Ok(Err((
                format!("worker 适配器进程组 {pid} 里还有进程"),
                format!("进程组 {pid} 里的进程都退出以后"),
            )));
        }
    }
    Ok(Ok((StopReason::ProcessGroupExited, None)))
}

fn generic_adapter_stop(generic: &GenericTaskRecord) -> io::Result<BackendStop> {
    let receipt = match crate::worker::backend::generic::ownership_identity(generic) {
        Ok(Some((path, token))) => Some(receipt_for(&path, &token)?),
        Ok(None) => None,
        Err(error) => Some(Err(error)),
    };
    adapter_stop(
        "GenericAgent",
        generic
            .adapter_pid
            .map(|pid| (pid, generic.adapter_start_token.as_deref())),
        receipt,
        false,
    )
}

/// Whether the adapter of a finished GenericAgent task and every process it
/// started have exited. `Ok(Err(text))` says what is still running.
pub(crate) fn generic_stopped(generic: &GenericTaskRecord) -> io::Result<Result<(), String>> {
    Ok(generic_adapter_stop(generic)?
        .map(|_| ())
        .map_err(|(text, _)| text))
}

/// `Ok(Err(text))` describes a receipt that exists but cannot be used.
fn receipt_for(path: &Path, token: &str) -> io::Result<Result<OwnershipReceipt, String>> {
    match read_receipt(path) {
        Ok(receipt) if receipt.token == token && receipt.version == 1 => Ok(Ok(receipt)),
        Ok(_) => Ok(Err(format!(
            "进程归属回执 {} 不属于这次运行",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Err(
            "没有进程归属回执，无法确认它启动的子进程都已退出".into(),
        )),
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            Ok(Err(format!("进程归属回执读不出：{error}")))
        }
        Err(error) => Err(error),
    }
}

/// `receipt_exits_observed` is `true` only for a pi-acp receipt: its
/// `exited` flags are written from the child's `exit` event, emitted after
/// waitpid reaped it, and only count when the close verified the owned
/// groups (`phase == "closed"`). GenericAgent passes `false`: it writes the
/// flag even when `poll()` still found the child running.
fn adapter_stop(
    backend: &str,
    adapter: Option<(u32, Option<&str>)>,
    receipt: Option<Result<OwnershipReceipt, String>>,
    receipt_exits_observed: bool,
) -> io::Result<BackendStop> {
    // The caller has already read the receipt through `receipt_for`; the
    // snapshot must come AFTER that read — an exit observation is only
    // evidence against a process table taken once the recorder had finished
    // observing. One reading then judges every record at the same moment.
    let table = ProcessTable::capture()?;
    if let Some((pid, token)) = adapter
        && table.original_alive(pid, token)?
    {
        return Ok(Err((
            format!("{backend} 适配器进程 {pid} 仍在运行"),
            format!("进程 {pid} 退出以后"),
        )));
    }
    let receipt = match receipt {
        Some(Ok(receipt)) => receipt,
        Some(Err(text)) => return Ok(Err((text, AFTER_REBOOT.into()))),
        None => {
            return Ok(Err((
                "没有进程归属回执，无法确认它启动的子进程都已退出".into(),
                AFTER_REBOOT.into(),
            )));
        }
    };
    let group = match adapter {
        Some((pid, _)) => pid,
        None => receipt.adapter_pid,
    };
    if adapter.is_some_and(|(pid, _)| pid != receipt.adapter_pid) {
        return Ok(Err((
            format!(
                "进程归属回执记下的适配器 {} 和任务记录的 {group} 不一致",
                receipt.adapter_pid
            ),
            AFTER_REBOOT.into(),
        )));
    }
    if group == 0 || group > i32::MAX as u32 {
        return Ok(Err((
            format!("没有记下 {backend} 适配器的进程身份"),
            AFTER_REBOOT.into(),
        )));
    }
    if table.executing(Recorded {
        pid: group,
        group: true,
        start_token: adapter.and_then(|(_, token)| token),
        exited: false,
    })? {
        return Ok(Err((
            format!("{backend} 适配器进程组 {group} 里还有进程"),
            format!("进程组 {group} 里的进程都退出以后"),
        )));
    }
    // Only a pi-acp receipt whose close verified its owned groups counts as
    // an exit observation (fail closed, see the receipt module docs): one
    // reaping round can reap several children while a mid-round spawn
    // reuses the number, and a receipt written in doubt (`uncertain`) is
    // exactly the shape where trusting the flag could be wrong. This holds
    // for `group: true` and `group: false` records alike.
    let trust_exited = receipt_exits_observed && receipt.phase == "closed";
    for process in &receipt.processes {
        if process.pid == 0 || process.pid > i32::MAX as u32 {
            return Ok(Err((
                format!("进程归属回执里的进程号 {} 无效", process.pid),
                AFTER_REBOOT.into(),
            )));
        }
        if table.executing(Recorded {
            pid: process.pid,
            group: process.group,
            start_token: process.start_token.as_deref(),
            exited: trust_exited && process.exited,
        })? {
            return Ok(Err((
                format!("{backend} 启动的进程 {} 仍在运行", process.pid),
                format!("进程 {} 退出以后", process.pid),
            )));
        }
    }
    Ok(Ok((StopReason::ProcessGroupExited, Some(receipt))))
}

/// Durable evidence that THE native business operation of `record`'s
/// invocation provably ended — the one condition under which its checkout
/// dispatch right may be released. "Ended" means one of:
///
/// 1. the RPC response of the turn-running request itself arrived — an
///    ordinary result, a cancellation answer, or an application-level
///    (`Remote`) error response: in all three the server answered the
///    request, and the request defines the turn, so the turn is over;
/// 2. the operation provably never started a turn at all (a failure
///    before the turn-running request was dispatched, or a non-prompt
///    operation, which cannot run one);
/// 3. for non-prompt operations, the operation's own RPC answered.
///
/// What is NOT evidence — because in every one of these shapes the
/// operation may still be running on the native side:
///
/// - a timeout or transport error/EOF of the turn-running request: the
///   cancel grace or the connection ended before any answer arrived;
/// - `pi.phase`/`record.last_result`/the terminal task status: local
///   lifecycle bookkeeping, written by `guard.finish`/its `Drop` and by
///   `record_stop` — none of them says the native operation ended, and
///   `record_stop` in particular is written exactly when the invocation
///   ended WITHOUT that being known (abort, crash, timeout);
/// - a bare `outcome` object: outcome objects are written for EVERY
///   terminal shape including timeout/EOF, so only their content counts;
/// - `Remote`/`stop_reason` fields on a mid-operation stage: evidence is
///   produced strictly at the business-operation boundary inside the
///   backend run (`end_proof`), never re-attributed afterwards. For
///   records written before `end_proof` existed, a `Remote` outcome is
///   still safe for a different reason: every pre-dispatch stage either
///   precedes any turn or follows the answered one, so a remote error
///   response recorded as the final failure can only be the answered
///   business operation itself or proof that no turn ever started;
/// - legacy `Timeout` errors whose recorded method is NOT a turn-running
///   method are the same shape inverted: the turn was provably never
///   dispatched, so that IS evidence.
///
/// Correlation to the marked invocation needs no timestamp comparison:
/// a task id is exactly one invocation (resume opens a new task id and
/// `next_run` copies neither outcomes nor end proofs), the claim happens
/// inside that invocation, and nothing ever erases the evidence fields.
pub(crate) fn invocation_end_evidence(record: &WorkTaskRecord) -> Option<String> {
    if let Some(proof) = &record.invocation_end_proof {
        return Some(proof.clone());
    }
    if let Some(crate::worker::task::BackendState::Pi(pi)) = record.backend() {
        if let Some(proof) = &pi.end_proof {
            return Some(format!("Pi invocation ended: {proof}"));
        }
        let Some(outcome) = &pi.outcome else {
            return None;
        };
        if outcome.stop_reason.is_some() {
            return Some("Pi legacy end evidence: the prompt answered with a stop reason".into());
        }
        if pi.control_result.is_some() {
            return Some(
                "Pi legacy end evidence: the non-prompt control operation completed".into(),
            );
        }
        match &outcome.protocol_error {
            Some(remote @ RpcError::Remote { .. })
                if crate::worker::backend::pi::valid_terminal_answer(
                    "session/prompt",
                    &Err(remote.clone()),
                ) =>
            {
                return Some(
                    "Pi legacy end evidence: an application-level RPC error response arrived"
                        .into(),
                );
            }
            _ => return None,
        }
    }
    if let Some(crate::worker::task::BackendState::Claude(claude)) = record.backend() {
        if let Some(proof) = &claude.end_proof {
            return Some(format!("Claude Code invocation ended: {proof}"));
        }
        return acp_legacy_evidence(
            "Claude Code",
            claude.outcome.as_ref().map(|outcome| {
                (
                    outcome.stop_reason.as_deref(),
                    outcome.protocol_error.as_ref(),
                )
            }),
        );
    }
    if let Some(crate::worker::task::BackendState::Codex(codex)) = record.backend() {
        if let Some(proof) = &codex.end_proof {
            return Some(format!("Codex invocation ended: {proof}"));
        }
        return acp_legacy_evidence(
            "Codex",
            codex.outcome.as_ref().map(|outcome| {
                (
                    outcome.stop_reason.as_deref(),
                    outcome.protocol_error.as_ref(),
                )
            }),
        );
    }
    if let Some(crate::worker::task::BackendState::Antigravity(antigravity)) = record.backend() {
        if let Some(proof) = &antigravity.end_proof {
            return Some(format!("Antigravity invocation ended: {proof}"));
        }
        return acp_legacy_evidence(
            "Antigravity",
            antigravity.outcome.as_ref().map(|outcome| {
                (
                    outcome.stop_reason.as_deref(),
                    outcome.protocol_error.as_ref(),
                )
            }),
        );
    }
    if let Some(crate::worker::task::BackendState::Grok(grok)) = record.backend() {
        if let Some(proof) = &grok.end_proof {
            return Some(format!("Grok invocation ended: {proof}"));
        }
        return grok
            .outcome
            .as_ref()
            .and_then(|outcome| outcome.stop_reason.as_ref())
            .map(|_| "Grok legacy end evidence: the prompt answered with a stop reason".into());
    }
    if let Some(crate::worker::task::BackendState::Generic(generic)) = record.backend() {
        if let Some(proof) = &generic.end_proof {
            return Some(format!("GenericAgent invocation ended: {proof}"));
        }
        // Legacy shape: the persisted native_result is the full success
        // frame the bridge sent — and the bridge only sends it after the
        // native side settled. Its outcome or nativeResult is the
        // terminal evidence. The bare `termination` string is NOT
        // trusted: it is overwritten to `needs_review` whenever the idle
        // check disagreed, and timeout/cancelled can also be written
        // from the error branch's cancel kind, so the string alone
        // misattributes where the evidence came from. Records without a
        // verifiable terminal frame stay unproven.
        let terminal = generic.native_result.as_ref().is_some_and(|value| {
            let meta = value.pointer("/_meta/genericAgent");
            meta.and_then(|meta| meta.get("outcome"))
                .and_then(Value::as_str)
                .is_some_and(|outcome| {
                    matches!(
                        outcome,
                        "returned"
                            | "cancelled"
                            | "needs_input"
                            | "limit_reached"
                            | "needs_review"
                            | "interrupted"
                    )
                })
                || meta
                    .and_then(|meta| meta.get("nativeResult"))
                    .and_then(Value::as_str)
                    .is_some_and(|result| {
                        matches!(
                            result,
                            "CURRENT_TASK_DONE" | "MAX_TURNS_EXCEEDED" | "CANCELLED"
                        )
                    })
        });
        return terminal.then(|| {
            "GenericAgent legacy end evidence: the persisted native result frame carries a terminal outcome".into()
        });
    }
    None
}

/// The shared legacy mapping for the ACP backends whose single
/// turn-running method is `session/prompt`. Only content written
/// exclusively at the answered-prompt boundary counts.
fn acp_legacy_evidence(
    backend: &str,
    outcome: Option<(Option<&str>, Option<&RpcError>)>,
) -> Option<String> {
    let (stop_reason, protocol_error) = outcome?;
    if stop_reason.is_some() {
        return Some(format!(
            "{backend} legacy end evidence: the prompt answered with a stop reason"
        ));
    }
    match protocol_error {
        Some(remote @ RpcError::Remote { .. })
            if crate::worker::backend::pi::valid_terminal_answer(
                "session/prompt",
                &Err(remote.clone()),
            ) =>
        {
            Some(format!(
                "{backend} legacy end evidence: an application-level RPC error response arrived"
            ))
        }

        _ => None,
    }
}

pub(crate) fn booted_after(claimed_at: SystemTime) -> io::Result<bool> {
    let boot = sysinfo::System::boot_time()
        .map_err(|error| io::Error::other(format!("cannot read system boot time: {error}")))?;
    let claimed = claimed_at
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs();
    Ok(boot > claimed)
}

#[cfg(all(test, unix))]
mod tests {
    //! `adapter_stop` verdicts with real test-owned processes. Every child
    //! is a `/bin/sleep 30` this test spawned itself and `Owned` reaps in
    //! `Drop`, so a failed assertion never leaks one.

    use super::*;
    use crate::process::OwnedProcess;
    use std::os::unix::process::CommandExt;

    struct Owned(std::process::Child);

    impl Owned {
        fn pid(&self) -> u32 {
            self.0.id()
        }

        fn token(&self) -> String {
            crate::process::query_process_start(self.pid())
                .unwrap()
                .expect("a live child has a start time")
        }

        fn terminate(mut self) {
            self.0.kill().unwrap();
            self.0.wait().unwrap();
        }
    }

    impl Drop for Owned {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn spawn_group_leader() -> Owned {
        Owned(
            std::process::Command::new("/bin/sleep")
                .arg("30")
                .process_group(0)
                .spawn()
                .unwrap(),
        )
    }

    fn spawn_group_member(leader: u32) -> Owned {
        Owned(
            std::process::Command::new("/bin/sleep")
                .arg("30")
                .process_group(leader as i32)
                .spawn()
                .unwrap(),
        )
    }

    fn spawn_plain() -> Owned {
        Owned(
            std::process::Command::new("/bin/sleep")
                .arg("30")
                .spawn()
                .unwrap(),
        )
    }

    fn child_entry(pid: u32, group: bool) -> OwnedProcess {
        OwnedProcess {
            pid,
            group,
            kind: "child".into(),
            exited: true,
            start_token: None,
        }
    }

    fn receipt(adapter_pid: u32, phase: &str, processes: Vec<OwnedProcess>) -> OwnershipReceipt {
        OwnershipReceipt {
            version: 1,
            token: uuid::Uuid::new_v4().to_string(),
            adapter_pid,
            phase: phase.into(),
            processes,
            diagnostic: None,
        }
    }

    /// The incident receipt: the dead adapter's pid, phase closed, one live
    /// group leader whose number the receipt marks exited.
    struct Scene {
        reuser: Owned,
        receipt: OwnershipReceipt,
    }

    fn incident_scene(phase: &str) -> Scene {
        let adapter = spawn_group_leader();
        let adapter_pid = adapter.pid();
        adapter.terminate();
        let reuser = spawn_group_leader();
        let receipt = receipt(adapter_pid, phase, vec![child_entry(reuser.pid(), true)]);
        Scene { reuser, receipt }
    }

    // S1. GenericAgent passes `receipt_exits_observed = false`: the same
    // receipt does NOT release, because GA writes `exited` even for
    // children it never reaped.
    #[test]
    fn generic_agent_receipt_exits_are_not_trusted() {
        let scene = incident_scene("closed");
        match adapter_stop("GenericAgent", None, Some(Ok(scene.receipt)), false).unwrap() {
            Err((text, _)) => {
                assert!(
                    text.contains(&scene.reuser.pid().to_string()),
                    "the refusal names the occupied pid: {text}"
                );
            }
            Ok(_) => panic!("a GenericAgent receipt must never release on `exited` alone"),
        }
    }

    // S2. The pi-acp receipt of the same shape: phase closed, `exited` is a
    // trustworthy observation, so POSIX 4.17 proves the original group
    // ended and the stop is confirmed.
    #[test]
    fn pi_closed_receipt_exits_are_trusted() {
        let scene = incident_scene("closed");
        match adapter_stop("Pi", None, Some(Ok(scene.receipt)), true).unwrap() {
            Ok((reason, receipt)) => {
                assert_eq!(reason, StopReason::ProcessGroupExited);
                assert!(receipt.is_some());
            }
            Err((text, _)) => panic!("the closed pi-acp receipt must confirm: {text}"),
        }
    }

    // S3 (a). A live adapter with its true token blocks before anything
    // else — the original first step, unchanged.
    #[test]
    fn adapter_alive_with_true_token_blocks() {
        let adapter = spawn_group_leader();
        let pid = adapter.pid();
        let token = adapter.token();
        match adapter_stop("Pi", Some((pid, Some(&token))), None, true).unwrap() {
            Err((text, _)) => {
                assert_eq!(text, format!("Pi 适配器进程 {pid} 仍在运行"));
            }
            Ok(_) => panic!("a live adapter must block the release"),
        }
    }

    // S3 (b). A live adapter whose recorded token differs (`0:0`) is a
    // stranger: the adapter layer steps aside and an empty receipt of its
    // own number confirms — R2 in both checks.
    #[test]
    fn adapter_with_mismatching_token_steps_aside() {
        let adapter = spawn_group_leader();
        let pid = adapter.pid();
        let receipt = receipt(pid, "closed", Vec::new());
        match adapter_stop("Pi", Some((pid, Some("0:0"))), Some(Ok(receipt)), true).unwrap() {
            Ok((reason, _)) => assert_eq!(reason, StopReason::ProcessGroupExited),
            Err((text, _)) => panic!("a stranger occupying the adapter pid must not block: {text}"),
        }
    }

    // S3 (c). A tokenless live adapter — not even a group leader — blocks
    // on the plain pid check, exactly like the legacy `is_executing`.
    #[test]
    fn tokenless_live_adapter_blocks_on_the_pid_check() {
        let adapter = spawn_plain();
        let pid = adapter.pid();
        match adapter_stop("Pi", Some((pid, None)), None, true).unwrap() {
            Err((text, _)) => {
                assert_eq!(text, format!("Pi 适配器进程 {pid} 仍在运行"));
            }
            Ok(_) => panic!("a live tokenless adapter must block the release"),
        }
    }

    // S3 (d). The adapter is reaped but a member of its process group still
    // runs: the group check blocks, the second of the unchanged two steps.
    // The empty receipt of its own number only carries the check far enough.
    #[test]
    fn reaped_adapter_with_live_group_member_blocks() {
        let leader = spawn_group_leader();
        let pid = leader.pid();
        let token = leader.token();
        let member = spawn_group_member(pid);
        leader.terminate();
        let receipt = receipt(pid, "closed", Vec::new());
        match adapter_stop("Pi", Some((pid, Some(&token))), Some(Ok(receipt)), true).unwrap() {
            Err((text, _)) => {
                assert_eq!(text, format!("Pi 适配器进程组 {pid} 里还有进程"));
            }
            Ok(_) => panic!("a live group member must block the release"),
        }
        member.terminate();
    }

    // S4. G1: a receipt written in doubt (`phase` uncertain) never lends
    // its `exited` flags, even to pi-acp — fail closed.
    #[test]
    fn uncertain_receipt_exits_are_not_trusted() {
        let scene = incident_scene("uncertain");
        match adapter_stop("Pi", None, Some(Ok(scene.receipt)), true).unwrap() {
            Err((text, _)) => {
                assert!(
                    text.contains(&scene.reuser.pid().to_string()),
                    "the refusal names the occupied pid: {text}"
                );
            }
            Ok(_) => panic!("an uncertain receipt must never release on `exited`"),
        }
    }
}
