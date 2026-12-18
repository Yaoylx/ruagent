//! Stop-proof verdicts when the PID or PGID a task record names has been
//! reassigned by the kernel to an unrelated process (worker-pid-reuse-stop-fix).
//!
//! Every process here is one this test spawned itself (`/bin/sleep 30`);
//! `Owned` reaps it in `Drop`, so a failed assertion never leaks a process.
//! Nothing signals a process by a bare pid the test does not own, and no
//! test waits on another test.

use crate::process::{OwnedProcess, OwnershipReceipt, ProcessIdentity};
use crate::project::{ProjectIdentity, RuagentPaths};
use crate::worker::backend::pi::PiTaskRecord;
use crate::worker::stop::{StopEvidence, StopReason};
use crate::worker::task::{
    BackendField, BackendState, WorkTaskRecord, WorkTaskStatus, WorkTaskStore,
};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use uuid::Uuid;

/// A child process this test owns: killed and reaped exactly, even when an
/// assertion fails — the guard's `Drop` runs during the panic unwind.
struct Owned(std::process::Child);

impl Owned {
    fn pid(&self) -> u32 {
        self.0.id()
    }

    /// The kernel start time of this process — the same token the backends
    /// record at spawn.
    fn token(&self) -> String {
        crate::process::query_process_start(self.pid())
            .unwrap()
            .expect("a live child has a start time")
    }

    /// SIGKILL and reap. After this the pid is back with the kernel, exactly
    /// like an adapter or child that exited on its own.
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

/// A `/bin/sleep 30` started as the leader of its own process group.
fn spawn_group_leader() -> Owned {
    Owned(
        std::process::Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap(),
    )
}

/// A `/bin/sleep 30` inside the process group of `leader`.
fn spawn_group_member(leader: u32) -> Owned {
    Owned(
        std::process::Command::new("/bin/sleep")
            .arg("30")
            .process_group(leader as i32)
            .spawn()
            .unwrap(),
    )
}

fn write_receipt(path: &Path, receipt: &OwnershipReceipt) {
    crate::persist::atomic_write(path, &serde_json::to_string_pretty(receipt).unwrap()).unwrap();
}

fn receipt(
    token: &str,
    adapter_pid: u32,
    phase: &str,
    processes: Vec<OwnedProcess>,
) -> OwnershipReceipt {
    OwnershipReceipt {
        version: 1,
        token: token.into(),
        adapter_pid,
        phase: phase.into(),
        processes,
        diagnostic: None,
    }
}

/// A v1 receipt token is a uuid — `check_backend_binding` rejects anything else.
fn token() -> String {
    Uuid::new_v4().to_string()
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

struct Fx {
    _tree: crate::testing::util::TempTree,
    project_root: PathBuf,
    project: ProjectIdentity,
    paths: RuagentPaths,
    store: WorkTaskStore,
}

impl Fx {
    fn new(label: &str) -> Self {
        let tree = crate::testing::util::TempTree::unique(&format!("stop-reuse-{label}"));
        let home = tree.path().join("home");
        let project_root = tree.path().join("project");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project_root).unwrap();
        let project_root = std::fs::canonicalize(&project_root).unwrap();
        let project = ProjectIdentity::from_recorded_root(&project_root, true).unwrap();
        let paths = RuagentPaths::from_root_for_test(home);
        let store = WorkTaskStore::open_with(
            &paths,
            project.clone(),
            Some(Uuid::new_v4().to_string()),
            None,
            None,
        )
        .unwrap();
        Self {
            _tree: tree,
            project_root,
            project,
            paths,
            store,
        }
    }

    fn seed(&self, task_id: &str) -> WorkTaskRecord {
        let request = crate::worker::WorkRequest {
            worker_profile: Some("pi-main".into()),
            pi_operation: Default::default(),
            task_id: task_id.into(),
            prompt: "p".into(),
            cwd: self.project_root.clone(),
            session_cwd: None,
            session: crate::worker::WorkerSession::New {
                session_id: Uuid::new_v4(),
            },
            checkout_mode: crate::worker::CheckoutMode::CurrentDirectory,
            baseline: None,
            system_prompt: None,
            rules_hash: None,
        };
        self.store.create_pending(&request).unwrap()
    }

    fn persist(&self, record: &WorkTaskRecord) {
        let path = self
            .paths
            .task_dir(&self.project)
            .join(format!("{}.json", record.task_id));
        let json = serde_json::to_string_pretty(record).unwrap();
        crate::persist::atomic_write(&path, &json).unwrap();
    }

    fn receipt_path(&self, task_id: &str) -> PathBuf {
        self.paths
            .task_dir(&self.project)
            .join(format!("{task_id}.pi.runtime"))
    }
}

/// A spawned-then-reaped process: the identity of an adapter that once ran
/// and exited, exactly what a finished task's record carries.
struct DeadAdapter {
    pid: u32,
    token: String,
}

fn dead_adapter() -> DeadAdapter {
    let adapter = spawn_group_leader();
    let dead = DeadAdapter {
        pid: adapter.pid(),
        token: adapter.token(),
    };
    adapter.terminate();
    dead
}

/// A Pi task record whose invocation ended with `cleanup_confirmed = false`:
/// the shape the stuck task `millcloud-desktop-p0-pi-3` was left in.
fn seed_pi_interrupted(
    fx: &Fx,
    task_id: &str,
    adapter: &DeadAdapter,
    token: &str,
    receipt_path: &Path,
) {
    let mut record = fx.seed(task_id);
    record.status = WorkTaskStatus::Interrupted;
    record.backend = BackendField(Some(BackendState::Pi(Box::new(PiTaskRecord {
        process: Some(ProcessIdentity {
            pid: adapter.pid,
            start_token: adapter.token.clone(),
        }),
        ownership_path: Some(receipt_path.to_path_buf()),
        ownership_token: Some(token.into()),
        cleanup_confirmed: false,
        ..Default::default()
    }))));
    fx.persist(&record);
}

fn verdict(fx: &Fx, task_id: &str) -> StopEvidence {
    crate::worker::stop::confirm_stopped(&fx.store, task_id, SystemTime::now()).unwrap()
}

/// D1 — the incident itself: the receipt (phase closed) says the child
/// exited, yet its pid is now occupied by a live group leader with no token
/// to compare. POSIX 4.17 proves the original process and group both ended
/// before the number could be reassigned, so the stop is confirmed.
#[test]
fn pi_receipt_exited_child_with_reused_pid_is_confirmed() {
    let fx = Fx::new("d1");
    let adapter = dead_adapter();

    // The reuser: a live leader of its own process group occupying the
    // number the receipt marks exited.
    let reuser = spawn_group_leader();
    // The second entry: a child that exited for real.
    let dead = spawn_group_leader();
    let dead_pid = dead.pid();
    dead.terminate();

    let receipt_path = fx.receipt_path("task-d1");
    let token = token();
    write_receipt(
        &receipt_path,
        &receipt(
            &token,
            adapter.pid,
            "closed",
            vec![child_entry(reuser.pid(), true), child_entry(dead_pid, true)],
        ),
    );
    seed_pi_interrupted(&fx, "task-d1", &adapter, &token, &receipt_path);

    match verdict(&fx, "task-d1") {
        StopEvidence::Confirmed(proof) => {
            assert_eq!(proof.reason, StopReason::ProcessGroupExited);
            assert!(proof.cleanup_proven);
        }
        StopEvidence::Unconfirmed { unconfirmed, .. } => {
            panic!("expected Confirmed, got Unconfirmed: {unconfirmed}")
        }
    }
}

/// D2 — the `identities` path: the recorded token `0:0` matches nothing, so
/// the live group leader occupying the pid is a stranger and the stop is
/// confirmed; with the leader's true token the same process blocks it.
#[test]
fn identities_with_reused_pid_are_confirmed_and_true_token_blocks() {
    let fx = Fx::new("d2");
    let leader = spawn_group_leader();
    let pid = leader.pid();
    let token = leader.token();

    let mut record = fx.seed("task-d2");
    record.status = WorkTaskStatus::Interrupted;
    record.process = Some(ProcessIdentity {
        pid,
        start_token: "0:0".into(),
    });
    fx.persist(&record);

    match verdict(&fx, "task-d2") {
        StopEvidence::Confirmed(proof) => {
            assert_eq!(proof.reason, StopReason::ProcessGroupExited);
            assert!(proof.cleanup_proven);
        }
        StopEvidence::Unconfirmed { unconfirmed, .. } => {
            panic!("expected Confirmed, got Unconfirmed: {unconfirmed}")
        }
    }

    record.process = Some(ProcessIdentity {
        pid,
        start_token: token,
    });
    fx.persist(&record);
    match verdict(&fx, "task-d2") {
        StopEvidence::Unconfirmed { unconfirmed, .. } => {
            assert_eq!(unconfirmed, format!("worker 适配器进程 {pid} 仍在运行"));
        }
        StopEvidence::Confirmed(_) => {
            panic!("a live adapter with its true token must block the release")
        }
    }
}

/// D3 — the counterexample: the receipt's leader L was reaped, but a member
/// of its group still runs (a true orphan process group). `exited: true`
/// must NOT release this shape: the group provably still has a process.
#[test]
fn orphan_group_member_keeps_the_stop_unconfirmed() {
    let fx = Fx::new("d3");
    let adapter = dead_adapter();

    let leader = spawn_group_leader();
    let leader_pid = leader.pid();
    let member = spawn_group_member(leader_pid);
    leader.terminate();

    let receipt_path = fx.receipt_path("task-d3");
    let token = token();
    write_receipt(
        &receipt_path,
        &receipt(
            &token,
            adapter.pid,
            "closed",
            vec![child_entry(leader_pid, true)],
        ),
    );
    seed_pi_interrupted(&fx, "task-d3", &adapter, &token, &receipt_path);

    match verdict(&fx, "task-d3") {
        StopEvidence::Unconfirmed { unconfirmed, .. } => {
            assert!(
                unconfirmed.contains(&leader_pid.to_string()),
                "the refusal names the group whose member still runs: {unconfirmed}"
            );
        }
        StopEvidence::Confirmed(_) => {
            panic!("an orphan group with a live member must not be released")
        }
    }

    member.terminate();
    match verdict(&fx, "task-d3") {
        StopEvidence::Confirmed(proof) => {
            assert_eq!(proof.reason, StopReason::ProcessGroupExited);
        }
        StopEvidence::Unconfirmed { unconfirmed, .. } => {
            panic!("once the last member exited the stop must confirm: {unconfirmed}")
        }
    }
}
