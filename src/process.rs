use serde::{Deserialize, Serialize};
#[cfg(target_os = "linux")]
use std::fs;
use std::io;
use std::path::Path;

/// A worker process identified by PID plus its kernel start time, so a reused
/// PID is never mistaken for the original process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProcessIdentity {
    pub(crate) pid: u32,
    pub(crate) start_token: String,
}

pub(crate) fn query_process_start(pid: u32) -> io::Result<Option<String>> {
    #[cfg(target_os = "linux")]
    {
        match fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => {
                let end = stat.rfind(')').ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "invalid Linux process stat")
                })?;
                let start = stat[end + 1..].split_whitespace().nth(19).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Linux process stat has no start time",
                    )
                })?;
                return Ok(Some(start.to_owned()));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
    }
    #[cfg(target_os = "macos")]
    {
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
        let size = unsafe {
            libc::proc_pidinfo(
                pid as libc::c_int,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int,
            )
        };
        if size == 0 {
            return Ok(None);
        }
        if size != std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int {
            return Err(io::Error::other(format!(
                "cannot read process start time for PID {pid}"
            )));
        }
        let info = unsafe { info.assume_init() };
        Ok(Some(format!(
            "{}:{}",
            info.pbi_start_tvsec, info.pbi_start_tvusec
        )))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "PID start-time validation is unsupported on this operating system",
        ))
    }
}

pub(crate) fn process_start_token() -> io::Result<String> {
    query_process_start(std::process::id())?
        .ok_or_else(|| io::Error::other("current process is missing from process table"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OwnershipReceipt {
    pub(crate) version: u32,
    pub(crate) token: String,
    pub(crate) adapter_pid: u32,
    pub(crate) phase: String,
    pub(crate) processes: Vec<OwnedProcess>,
    pub(crate) diagnostic: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct OwnedProcess {
    pub(crate) pid: u32,
    pub(crate) group: bool,
    pub(crate) kind: String,
    pub(crate) exited: bool,
    /// The process's recorded start token, compared against the live
    /// process before any signal is sent — a reused PID whose token
    /// differs, or a record without one, is never signalled.
    #[serde(default)]
    pub(crate) start_token: Option<String>,
}

/// Read an adapter ownership receipt. A missing file keeps `NotFound`; an
/// oversized or undecodable one is `InvalidData`.
pub(crate) fn read_receipt(path: &Path) -> io::Result<OwnershipReceipt> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(1024 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("ownership receipt {} exceeds 1 MiB", path.display()),
        ));
    }
    serde_json::from_slice(&bytes).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid ownership receipt {}: {error}", path.display()),
        )
    })
}

pub(crate) fn confirm_cleanup(
    path: &Path,
    token: &str,
    adapter_pid: Option<u32>,
) -> io::Result<OwnershipReceipt> {
    let receipt = read_receipt(path)?;
    if receipt.version != 1
        || receipt.token != token
        || receipt.phase != "closed"
        || receipt.adapter_pid == 0
        || receipt.adapter_pid > i32::MAX as u32
        || adapter_pid.is_some_and(|pid| pid != receipt.adapter_pid)
    {
        return Err(io::Error::other(
            "Pi cleanup receipt does not confirm this invocation closed",
        ));
    }
    // Take the snapshot AFTER the receipt has been read: an exit
    // observation is only evidence against a process table taken once the
    // recorder had finished observing. One reading then judges every record
    // at the same moment.
    let table = ProcessTable::capture()?;
    for process in &receipt.processes {
        if process.pid == 0
            || process.pid > i32::MAX as u32
            || !matches!(process.kind.as_str(), "pi" | "child")
        {
            return Err(io::Error::other("invalid Pi process ownership record"));
        }
        if table.executing(Recorded {
            pid: process.pid,
            group: process.group,
            start_token: process.start_token.as_deref(),
            exited: process.exited, // phase == "closed" was checked above
        })? {
            return Err(io::Error::other(format!(
                "owned process {} may still execute; no signal was sent",
                process.pid
            )));
        }
    }
    Ok(receipt)
}

/// One reading of the process table: every process, its process group and
/// whether it is a zombie. All records of one check are judged against the
/// same reading; take it AFTER reading the records it judges.
pub(crate) struct ProcessTable(Vec<ProcessRow>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProcessRow {
    pid: u32,
    pgid: u32,
    zombie: bool,
}

/// A process a task record says the task started.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Recorded<'a> {
    pub(crate) pid: u32,
    /// Started as the leader of its own process group: the same-numbered
    /// group (pgid == pid) belongs to the record too.
    pub(crate) group: bool,
    pub(crate) start_token: Option<&'a str>,
    /// The recorder observed this process exit. Only a pi-acp receipt whose
    /// close verified its owned groups (phase "closed") counts: its flag is
    /// set from the child's `exit` event, emitted after waitpid reaped it.
    /// GenericAgent sets its flag even when `poll()` found the child
    /// running, so its records pass `false`.
    pub(crate) exited: bool,
}

impl ProcessTable {
    pub(crate) fn capture() -> io::Result<Self> {
        #[cfg(unix)]
        {
            let output = std::process::Command::new("ps")
                .args(["-axo", "pid=,pgid=,stat="])
                .output()?;
            if !output.status.success() || output.stdout.len() > 2 * 1024 * 1024 {
                return Err(io::Error::other("cannot inspect process execution state"));
            }
            Self::parse(&String::from_utf8(output.stdout).map_err(io::Error::other)?)
        }
        #[cfg(not(unix))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "managed process ownership is currently supported on Unix",
            ))
        }
    }

    /// Pure parser of the `ps -axo pid=,pgid=,stat=` output. A line that
    /// does not parse is an error, never silently skipped: skipping could
    /// misjudge an existing process as absent.
    #[cfg_attr(not(unix), allow(dead_code))]
    fn parse(rows: &str) -> io::Result<Self> {
        let mut table = Vec::new();
        for line in rows.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let row = (|| {
                let fields = line.split_whitespace().collect::<Vec<_>>();
                if fields.len() < 3 {
                    return None;
                }
                Some(ProcessRow {
                    pid: fields[0].parse::<u32>().ok()?,
                    pgid: fields[1].parse::<u32>().ok()?,
                    zombie: fields[2].starts_with('Z'),
                })
            })();
            let Some(row) = row else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "cannot parse process execution state",
                ));
            };
            table.push(row);
        }
        Ok(Self(table))
    }

    fn row(&self, pid: u32) -> Option<&ProcessRow> {
        self.0.iter().find(|row| row.pid == pid)
    }

    /// A non-zombie process whose process group is `pgid` exists in this
    /// reading — the leader itself counts while it occupies the number.
    fn live_member(&self, pgid: u32) -> bool {
        self.0.iter().any(|row| row.pgid == pgid && !row.zombie)
    }

    /// Whether the recorded process may still execute, judged against this
    /// one reading. POSIX 4.17: a pid is reassigned only after the original
    /// process was reaped AND any process group of the same number ended,
    /// so a trustworthy exit observation or a differing start time — with a
    /// live non-zombie process now occupying the number — proves both the
    /// original process and the original group are over. A matching start
    /// time vetoes a contradicting `exited` flag (fail closed). Zombies
    /// never count as reuse evidence: the row may be the unreaped original
    /// whose group still has live members.
    pub(crate) fn executing(&self, record: Recorded<'_>) -> io::Result<bool> {
        if record.pid == 0 || record.pid > i32::MAX as u32 {
            return Err(io::Error::other("invalid process identifier"));
        }
        // Whenever a live row and a token exist — even with `exited` — so a
        // matching start time can veto a contradicting flag.
        let observed = match (self.row(record.pid), record.start_token) {
            (Some(row), Some(_)) if !row.zombie => query_process_start(record.pid)?,
            _ => None,
        };
        Ok(self.judge(record, observed.as_deref()))
    }

    fn judge(&self, record: Recorded<'_>, observed: Option<&str>) -> bool {
        match self.row(record.pid) {
            None | Some(ProcessRow { zombie: true, .. }) => {
                record.group && self.live_member(record.pid)
            }
            Some(_) => {
                if matches!((record.start_token, observed), (Some(token), Some(seen)) if seen == token)
                {
                    // The kernel start time says the original still runs; a
                    // contradicting `exited` flag loses (fail closed).
                    return true;
                }
                let reused = record.exited
                    || matches!((record.start_token, observed), (Some(token), Some(seen)) if seen != token);
                if reused {
                    // POSIX 4.17: P went to a new process only after the
                    // original process and any process group P ended.
                    return false;
                }
                !record.group || self.live_member(record.pid)
            }
        }
    }

    /// Whether the recorded process ITSELF still runs, looking only at this
    /// reading's non-zombie rows; `None` from the start-time query only ever
    /// means "identity unknown". An invalid pid counts as not alive, the
    /// same verdict the previous free-standing check gave, so callers need
    /// no range check of their own.
    pub(crate) fn original_alive(&self, pid: u32, start_token: Option<&str>) -> io::Result<bool> {
        if pid == 0 || pid > i32::MAX as u32 {
            return Ok(false);
        }
        let Some(token) = start_token else {
            // No identity: a live PID cannot be told apart from a reused one.
            return self.executing(Recorded {
                pid,
                group: false,
                start_token: None,
                exited: false,
            });
        };
        if !self.row(pid).is_some_and(|row| !row.zombie) {
            return Ok(false);
        }
        Ok(query_process_start(pid)?.as_deref() == Some(token))
    }

    /// Whether the process group whose recorded leader was `pid` may be
    /// signalled now, judged against this one reading.
    pub(crate) fn may_signal_group(&self, pid: u32, start_token: &str) -> io::Result<bool> {
        if pid == 0 || pid > i32::MAX as u32 {
            return Ok(false);
        }
        let observed = match self.row(pid) {
            Some(_) => query_process_start(pid)?,
            None => None,
        };
        Ok(self.signal_allowed(pid, start_token, observed.as_deref()))
    }

    fn signal_allowed(&self, pid: u32, start_token: &str, observed: Option<&str>) -> bool {
        match (self.row(pid), observed) {
            // P is free: group P can only hold the original group's orphans
            // (POSIX 4.17) — the same assumption `stop_group` always made.
            (None, _) => true,
            // Readable start time (live, or a Linux zombie): only the original.
            (Some(_), Some(seen)) => seen == start_token,
            // Unreadable: a macOS zombie (as before) may be signalled; a live
            // process whose start time cannot be read (EPERM) never is.
            (Some(row), None) => row.zombie,
        }
    }
}

/// Whether `pid` — or, with `group`, the process group of the same number —
/// still has a non-zombie process. This check knows nothing about identity:
/// a reused PID or PGID counts as executing exactly like the original. Where
/// a record carries a start token or a trustworthy exit observation, use
/// `ProcessTable` instead.
pub(crate) fn is_executing(pid: u32, group: bool) -> io::Result<bool> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Err(io::Error::other("invalid process identifier"));
    }
    #[cfg(unix)]
    {
        let target = if group { -(pid as i32) } else { pid as i32 };
        if unsafe { libc::kill(target, 0) } != 0
            && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        {
            return Ok(false);
        }
    }
    ProcessTable::capture()?.executing(Recorded {
        pid,
        group,
        start_token: None,
        exited: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::process::CommandExt;

    const P: u32 = 1000;
    const M: u32 = 2000;

    fn row(pid: u32, pgid: u32, zombie: bool) -> ProcessRow {
        ProcessRow { pid, pgid, zombie }
    }

    fn table(rows: &[ProcessRow]) -> ProcessTable {
        ProcessTable(rows.to_vec())
    }

    fn judge(
        table: &ProcessTable,
        group: bool,
        start_token: Option<&str>,
        exited: bool,
        observed: Option<&str>,
    ) -> bool {
        table.judge(
            Recorded {
                pid: P,
                group,
                start_token,
                exited,
            },
            observed,
        )
    }

    // 1. The incident shape: P alive and its group's leader, no token, a
    // trustworthy exit observation — the occupant is a stranger and the
    // original provably ended.
    #[test]
    fn live_leader_without_token_and_exited_is_stopped() {
        let table = table(&[row(P, P, false)]);
        assert!(!judge(&table, true, None, true, None));
    }

    // 2. P alive but not the leader of its own group, exited — still a
    // stranger occupying the number.
    #[test]
    fn live_nonleader_without_token_and_exited_is_stopped() {
        let table = table(&[row(P, 3000, false)]);
        assert!(!judge(&table, true, None, true, None));
    }

    // 3. P alive as the leader with other live members — reuse ignores the
    // members entirely: group P provably ended before the number moved.
    #[test]
    fn live_leader_with_members_and_exited_is_stopped() {
        let table = table(&[row(P, P, false), row(M, P, false)]);
        assert!(!judge(&table, true, None, true, None));
    }

    // 4. True orphan group: P absent, another process still in group P —
    // `exited` must NOT release it. No member at all: stopped.
    #[test]
    fn orphan_group_member_runs_and_empty_group_is_stopped() {
        let with_member = table(&[row(M, P, false)]);
        assert!(judge(&with_member, true, None, true, None));
        let empty = table(&[]);
        assert!(!judge(&empty, true, None, true, None));
    }

    // 5. Zombie leader with a live member: never reuse evidence — the row
    // may be the unreaped original. Even a token matching what Linux would
    // read from the zombie cannot release the group.
    #[test]
    fn zombie_leader_with_live_member_never_counts_as_reuse() {
        let table = table(&[row(P, P, true), row(M, P, false)]);
        assert!(judge(&table, true, None, true, None));
        assert!(judge(&table, true, Some("1:1"), false, Some("1:1")));
    }

    // 6. A lone zombie leader: stopped either way.
    #[test]
    fn lone_zombie_is_stopped() {
        let table = table(&[row(P, P, true)]);
        assert!(!judge(&table, true, None, true, None));
        assert!(!judge(&table, false, None, false, None));
    }

    // 7. An empty table stops every shape.
    #[test]
    fn empty_table_is_stopped_for_group_and_plain_records() {
        let table = table(&[]);
        assert!(!judge(&table, true, None, false, None));
        assert!(!judge(&table, false, None, false, None));
    }

    // 8. No token, no exit observation: identity unknown, the legacy
    // verdicts — alive leader runs; alive non-leader of an otherwise empty
    // group is stopped; a plain record with a live process runs.
    #[test]
    fn unknown_identity_keeps_the_legacy_verdicts() {
        let leader = table(&[row(P, P, false)]);
        assert!(judge(&leader, true, None, false, None));
        let stray = table(&[row(P, 3000, false)]);
        assert!(!judge(&stray, true, None, false, None));
        assert!(judge(&stray, false, None, false, None));
    }

    // 9. R3 and R2: a matching token runs; a differing token — even with
    // live members in the group — is a reused number and stops.
    #[test]
    fn matching_token_runs_and_differing_token_is_reused() {
        let table = table(&[row(P, P, false), row(M, P, false)]);
        assert!(judge(&table, true, Some("1:1"), false, Some("1:1")));
        assert!(!judge(&table, true, Some("1:1"), false, Some("2:2")));
    }

    // 10. R3 vetoes a contradicting exit flag: the kernel start time is the
    // stronger evidence, fail closed.
    #[test]
    fn matching_token_vetoes_a_contradicting_exit_flag() {
        let table = table(&[row(P, P, false)]);
        assert!(judge(&table, true, Some("1:1"), true, Some("1:1")));
        assert!(judge(&table, false, Some("1:1"), true, Some("1:1")));
    }

    // 11. A token whose start time cannot be read: identity unknown — the
    // membership verdicts apply; the exit observation alone still releases,
    // for a live leader and a plain record alike.
    #[test]
    fn unreadable_start_time_falls_back_to_membership() {
        let leader = table(&[row(P, P, false)]);
        assert!(judge(&leader, true, Some("1:1"), false, None));
        let stray = table(&[row(P, 3000, false)]);
        assert!(!judge(&stray, true, Some("1:1"), false, None));
        // The leader would be judged running on membership alone, so this
        // stop can only come from the exit observation releasing it.
        assert!(!judge(&leader, true, Some("1:1"), true, None));
        assert!(!judge(&leader, false, Some("1:1"), true, None));
    }

    // 12. A plain record with a trustworthy exit observation is stopped
    // whether P is alive or already gone.
    #[test]
    fn plain_record_with_exit_observation_is_stopped() {
        let alive = table(&[row(P, P, false)]);
        assert!(!judge(&alive, false, None, true, None));
        let empty = table(&[]);
        assert!(!judge(&empty, false, None, true, None));
    }

    // 13. `signal_allowed`: only identity-proofed live processes — and the
    // shapes `stop_group` always assumed — may be signalled.
    #[test]
    fn signal_allowed_follows_identity() {
        // P is free: group P can only hold the original group's orphans.
        assert!(table(&[]).signal_allowed(P, "1:1", None));
        // A readable start time signals only the original.
        assert!(table(&[row(P, P, false)]).signal_allowed(P, "1:1", Some("1:1")));
        assert!(!table(&[row(P, P, false)]).signal_allowed(P, "1:1", Some("2:2")));
        // Unreadable: a live process never is; a zombie may be, as before.
        assert!(!table(&[row(P, P, false)]).signal_allowed(P, "1:1", None));
        assert!(table(&[row(P, P, true)]).signal_allowed(P, "1:1", None));
        // A zombie whose readable start time differs (Linux) never is.
        assert!(!table(&[row(P, P, true)]).signal_allowed(P, "1:1", Some("2:2")));
    }

    // 14. `parse` reads zombie and live rows, and any malformed line — even
    // one — is an error rather than a silently skipped process.
    #[test]
    fn parse_reads_rows_and_rejects_malformed_lines() {
        let parsed = ProcessTable::parse("  1000  1000  Z+\n 2000 1000 Ss\n\n 3000 1 Z\n").unwrap();
        assert_eq!(parsed.0.len(), 3);
        assert!(parsed.row(1000).unwrap().zombie);
        assert_eq!(parsed.row(2000).unwrap().pgid, 1000);
        assert!(!parsed.row(2000).unwrap().zombie);
        assert!(parsed.row(3000).unwrap().zombie);
        for bad in ["garbage", "1 2", "x 2 Ss", "1 y Ss"] {
            assert_eq!(
                ProcessTable::parse(bad).err().unwrap().kind(),
                io::ErrorKind::InvalidData,
                "{bad:?} must be rejected"
            );
        }
    }

    /// SIGKILLed children become zombies only once the kernel delivers the
    /// exit; `waitid` with `WNOWAIT` observes exactly that for a child this
    /// test already killed — it blocks on the test's own kill, never on
    /// another process, and does not reap. Whether the row IS a zombie is
    /// asserted through a fresh `ProcessTable`, because the `siginfo_t`
    /// layouts differ between macOS and Linux.
    #[cfg(unix)]
    fn wait_until_zombie(child: &std::process::Child) {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let status = unsafe {
            libc::waitid(
                libc::P_PID,
                child.id() as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(
            status,
            0,
            "waitid failed: {}",
            std::io::Error::last_os_error()
        );
    }

    /// A child this test owns: killed and reaped exactly, even when an
    /// assertion fails — the guard's `Drop` runs during the panic unwind.
    #[cfg(unix)]
    struct Owned(std::process::Child);

    #[cfg(unix)]
    impl Owned {
        fn pid(&self) -> u32 {
            self.0.id()
        }

        fn token(&self) -> String {
            query_process_start(self.pid())
                .unwrap()
                .expect("a live child has a start time")
        }

        fn terminate(mut self) {
            self.0.kill().unwrap();
            self.0.wait().unwrap();
        }
    }

    #[cfg(unix)]
    impl Drop for Owned {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[cfg(unix)]
    fn spawn_group_leader() -> Owned {
        Owned(
            std::process::Command::new("/bin/sleep")
                .arg("30")
                .process_group(0)
                .spawn()
                .unwrap(),
        )
    }

    #[cfg(unix)]
    fn spawn_group_member(leader: u32) -> Owned {
        Owned(
            std::process::Command::new("/bin/sleep")
                .arg("30")
                .process_group(leader as i32)
                .spawn()
                .unwrap(),
        )
    }

    #[cfg(unix)]
    fn spawn_plain() -> Owned {
        Owned(
            std::process::Command::new("/bin/sleep")
                .arg("30")
                .spawn()
                .unwrap(),
        )
    }

    #[cfg(unix)]
    fn executing(pid: u32, group: bool, start_token: Option<&str>, exited: bool) -> bool {
        ProcessTable::capture()
            .unwrap()
            .executing(Recorded {
                pid,
                group,
                start_token,
                exited,
            })
            .unwrap()
    }

    // B1. A live group leader occupying the number: the exit observation
    // releases what the identity-less legacy check keeps forever; tokens
    // decide identity, and a matching token vetoes even a contradicting
    // exit flag.
    #[cfg(unix)]
    #[test]
    fn reused_live_leader_identity_decides() {
        let leader = spawn_group_leader();
        let pid = leader.pid();
        let token = leader.token();
        assert!(!executing(pid, true, None, true));
        // The identity-less check still blocks — this is exactly why the
        // stop used to wedge on a reused pid.
        assert!(is_executing(pid, true).unwrap());
        assert!(executing(pid, true, Some(&token), false));
        assert!(!executing(pid, true, Some("0:0"), false));
        assert!(executing(pid, true, None, false));
        assert!(executing(pid, true, Some(&token), true));
    }

    // B2. A true orphan group: the reaped leader's number cannot be reused
    // while group members live (POSIX 4.17), so there is no race in this
    // verdict; the stop stays blocked until the last member exits.
    #[cfg(unix)]
    #[test]
    fn orphan_group_member_blocks_until_it_exits() {
        let leader = spawn_group_leader();
        let pid = leader.pid();
        let member = spawn_group_member(pid);
        leader.terminate();
        assert!(executing(pid, true, None, true));
        member.terminate();
        assert!(!executing(pid, true, None, true));
    }

    // B3. A zombie leader never proves reuse: its group may still have live
    // members. Signalling follows the zombie's readability per platform.
    #[cfg(unix)]
    #[test]
    fn zombie_leader_never_counts_as_reuse() {
        let mut leader = spawn_group_leader();
        let pid = leader.pid();
        let token = leader.token();
        let member = spawn_group_member(pid);
        leader.0.kill().unwrap();
        wait_until_zombie(&leader.0);
        let table = ProcessTable::capture().unwrap();
        assert!(
            table.row(pid).is_some_and(|row| row.zombie),
            "the killed and unreaped leader must be a zombie row"
        );
        assert!(executing(pid, true, None, true));
        assert!(executing(pid, true, Some(&token), false));
        let table = ProcessTable::capture().unwrap();
        assert!(table.may_signal_group(pid, &token).unwrap());
        #[cfg(target_os = "linux")]
        assert!(!table.may_signal_group(pid, "0:0").unwrap());
        #[cfg(target_os = "macos")]
        assert!(table.may_signal_group(pid, "0:0").unwrap());
        member.terminate();
        assert!(!executing(pid, true, None, true));
        // The guard's Drop finally reaps the zombie leader.
    }

    // B4. `original_alive` follows the token while the process runs, and
    // falls to not-alive once it was reaped — for a tokenless record too.
    #[cfg(unix)]
    #[test]
    fn original_alive_follows_the_token() {
        let process = spawn_plain();
        let pid = process.pid();
        let token = process.token();
        let table = ProcessTable::capture().unwrap();
        assert!(table.original_alive(pid, Some(&token)).unwrap());
        assert!(!table.original_alive(pid, Some("0:0")).unwrap());
        assert!(table.original_alive(pid, None).unwrap());
        process.terminate();
        let table = ProcessTable::capture().unwrap();
        assert!(!table.original_alive(pid, Some(&token)).unwrap());
        assert!(!table.original_alive(pid, None).unwrap());
    }

    // B5. A live group leader may be signalled only with its own token.
    #[cfg(unix)]
    #[test]
    fn live_leader_may_be_signalled_only_with_its_token() {
        let leader = spawn_group_leader();
        let table = ProcessTable::capture().unwrap();
        assert!(
            table
                .may_signal_group(leader.pid(), &leader.token())
                .unwrap()
        );
        assert!(!table.may_signal_group(leader.pid(), "0:0").unwrap());
    }

    // An invalid pid is never signalled — the same defensive range verdict
    // `original_alive` gives.
    #[test]
    fn may_signal_group_rejects_an_invalid_pid() {
        let table = table(&[row(P, P, false)]);
        assert!(!table.may_signal_group(0, "1:1").unwrap());
    }

    #[cfg(unix)]
    fn receipt(entries: Vec<OwnedProcess>) -> OwnershipReceipt {
        OwnershipReceipt {
            version: 1,
            token: "confirm-cleanup-test-token".into(),
            adapter_pid: std::process::id(),
            phase: "closed".into(),
            processes: entries,
            diagnostic: None,
        }
    }

    #[cfg(unix)]
    fn child_entry(pid: u32, group: bool, exited: bool) -> OwnedProcess {
        OwnedProcess {
            pid,
            group,
            kind: "child".into(),
            exited,
            start_token: None,
        }
    }

    #[cfg(unix)]
    fn write_receipt(path: &std::path::Path, entries: Vec<OwnedProcess>) {
        std::fs::write(
            path,
            serde_json::to_string_pretty(&receipt(entries)).unwrap(),
        )
        .unwrap();
    }

    #[cfg(unix)]
    fn cleanup_verdict(path: &std::path::Path) -> io::Result<OwnershipReceipt> {
        confirm_cleanup(path, "confirm-cleanup-test-token", None)
    }

    // The incident's first failure point: pi-acp's close verified its owned
    // groups, the child is marked exited, and a live group leader occupies
    // its number — POSIX 4.17 proves the original ended, so cleanup confirms.
    #[cfg(unix)]
    #[test]
    fn confirm_cleanup_confirms_an_exited_child_with_reused_pid() {
        let tree = crate::testing::util::TempTree::unique("confirm-cleanup-a");
        let reuser = spawn_group_leader();
        let path = tree.path().join("task.pi.runtime");
        write_receipt(&path, vec![child_entry(reuser.pid(), true, true)]);
        cleanup_verdict(&path).expect("a closed receipt with a reused pid must confirm");
    }

    // The same occupant without the exit observation: identity unknown,
    // the number may still belong to the original — cleanup refuses and
    // names the process.
    #[cfg(unix)]
    #[test]
    fn confirm_cleanup_refuses_a_live_occupant_without_exit_observation() {
        let tree = crate::testing::util::TempTree::unique("confirm-cleanup-b");
        let occupant = spawn_group_leader();
        let path = tree.path().join("task.pi.runtime");
        write_receipt(&path, vec![child_entry(occupant.pid(), true, false)]);
        let error = cleanup_verdict(&path).expect_err("a live occupant must block the cleanup");
        assert!(
            error.to_string().contains(&occupant.pid().to_string()),
            "the refusal names the occupied pid: {error}"
        );
    }

    // A true orphan group: the receipt's leader was reaped, but a member
    // still runs in its group. `exited` must not release this shape; only
    // the member's exit does.
    #[cfg(unix)]
    #[test]
    fn confirm_cleanup_orphan_group_member_blocks_until_it_exits() {
        let tree = crate::testing::util::TempTree::unique("confirm-cleanup-c");
        let leader = spawn_group_leader();
        let leader_pid = leader.pid();
        let member = spawn_group_member(leader_pid);
        leader.terminate();
        let path = tree.path().join("task.pi.runtime");
        write_receipt(&path, vec![child_entry(leader_pid, true, true)]);
        let error =
            cleanup_verdict(&path).expect_err("a live orphan member must block the cleanup");
        assert!(
            error.to_string().contains(&leader_pid.to_string()),
            "the refusal names the group whose member still runs: {error}"
        );
        member.terminate();
        cleanup_verdict(&path).expect("once the last member exited the cleanup must confirm");
    }
}
