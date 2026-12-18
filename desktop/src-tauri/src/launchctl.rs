//! `/bin/launchctl` invocation and `print` parsing (plan nov29-mac-service).
//! Interpretation is conservative: only explicitly recognized output
//! shapes mean anything; anything unparsed is "unknown" — never guessed.

use std::path::PathBuf;
use std::process::Command;

pub const LABEL: &str = "ru.agent.daemon";

pub fn service_target(uid: u32) -> String {
    format!("gui/{uid}/{LABEL}")
}

pub struct Outcome {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Every launchctl invocation is bounded by this hard timeout: a hung
/// launchd interaction must never pin the operation lock forever.
const LAUNCHCTL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Runs launchctl with exact arguments; no shell, no interpolation.
/// Spawn failure is distinct from a non-zero exit, and a timeout is
/// distinct from both — callers treat it as unknown, never as success.
pub fn run(args: &[&str]) -> Result<Outcome, String> {
    let mut child = Command::new("/bin/launchctl")
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| crate::lang::tr_args("无法执行 launchctl：{{v0}}", &[&error.to_string()]))?;
    let deadline = std::time::Instant::now() + LAUNCHCTL_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let output = child
                    .wait_with_output()
                    .map_err(|error| crate::lang::tr_args("读取 launchctl 输出失败：{{v0}}", &[&error.to_string()]))?;
                return Ok(Outcome {
                    code: output.status.code(),
                    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                });
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    // Kill and reap our own child — never leave it behind.
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(crate::lang::tr_args(
                        "launchctl {{v0}} 超过 {{v1}} 秒无响应，按未知处理",
                        &[args.first().copied().unwrap_or(""), &LAUNCHCTL_TIMEOUT.as_secs().to_string()],
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(error) => return Err(crate::lang::tr_args("等待 launchctl 失败：{{v0}}", &[&error.to_string()])),
        }
    }
}

/// The exact error shapes launchd produces for a missing service, used by
/// `print` classification — the list is closed; anything else is unknown.
pub(crate) fn is_absent_error_shape(text: &str) -> bool {
    text.contains("could not find service")
        || text.contains("no such process")
        || text.contains("could not be found")
}

/// What `launchctl print gui/<uid>/ru.agent.daemon` proved.
#[derive(Debug, Clone, PartialEq)]
pub enum PrintInfo {
    /// The job is loaded; pid is None when it has no running process.
    Loaded {
        pid: Option<u32>,
        diagnostic: Option<String>,
        spawn_failed: bool,
        plist_path: Option<PathBuf>,
        /// Present when launchd says the job was submitted by
        /// SMAppService (`managed_by = com.apple.xpc.ServiceManagement`).
        /// Such jobs carry NO plist path (`path = (submitted by smd.N)`);
        /// their attribution evidence is the parent bundle + program.
        sm_submission: Option<SmSubmission>,
    },
    /// Clearly not loaded: the error output explicitly says so. ONLY the
    /// recognized "could not find service / no such process" shapes count.
    NotLoaded,
    /// Anything else: parse failure, unexpected error, partial output.
    Unknown(String),
}

/// launchd's attribution facts for an SMAppService-submitted job.
#[derive(Debug, Clone, PartialEq)]
pub struct SmSubmission {
    /// `parent bundle identifier` — the app that registered the job.
    pub parent_bundle_id: String,
    /// `program identifier` with the ` (mode: N)` suffix stripped —
    /// the bundle-relative BundleProgram.
    pub program: String,
}

const SM_MANAGED_BY: &str = "com.apple.xpc.ServiceManagement";

pub fn print_service(uid: u32) -> Result<PrintInfo, String> {
    let target = service_target(uid);
    let outcome = run(&["print", &target])?;
    if outcome.code == Some(0) {
        return Ok(parse_print(&outcome.stdout));
    }
    let combined = format!("{}{}", outcome.stdout, outcome.stderr).to_lowercase();
    // Verified shapes only: launchd reports a missing service with these
    // exact phrases. Anything else is Unknown — we never guess.
    if is_absent_error_shape(&combined) {
        return Ok(PrintInfo::NotLoaded);
    }
    Ok(PrintInfo::Unknown(crate::lang::tr_args(
        "launchctl print 退出码 {{v0}}：{{v1}}",
        &[&format!("{:?}", outcome.code), &combined.chars().take(200).collect::<String>()],
    )))
}

/// Parses the key lines of a successful print. Conservative: the output
/// must contain the service header to be a print of THIS job at all.
/// A complete top-level state must explicitly prove a pid-less job has
/// stopped. Nested fields and partial output provide no such evidence.
pub(crate) fn parse_print(stdout: &str) -> PrintInfo {
    let mut lines = stdout.lines();
    if !lines.next().is_some_and(|line| {
        line.strip_prefix("gui/")
            .and_then(|value| value.strip_suffix("/ru.agent.daemon = {"))
            .is_some_and(|uid| !uid.is_empty() && uid.bytes().all(|byte| byte.is_ascii_digit()))
    }) {
        return PrintInfo::Unknown(crate::lang::tr("print 输出不含本服务标识，无法确认是本 job 的信息"));
    }
    let mut pid: Option<u32> = None;
    let mut plist_path: Option<PathBuf> = None;
    let mut path_seen = false;
    let mut explicitly_not_running = false;
    let mut state = None;
    let mut exit_reason = None;
    let mut depth = 1usize;
    let mut managed_by: Option<String> = None;
    let mut parent_bundle_id: Option<String> = None;
    let mut program: Option<String> = None;
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "}" {
            if depth == 0 {
                return PrintInfo::Unknown(crate::lang::tr("print 存在多余闭合块"));
            }
            depth -= 1;
            continue;
        }
        if depth == 0 {
            return PrintInfo::Unknown(crate::lang::tr("print 根块之后还有内容"));
        }
        // SMAppService attribution keys are read from the job's own
        // top-level block only (one tab deep) — never from nested dicts.
        let top_level = depth == 1 && line.starts_with('\t') && !line.starts_with("\t\t");
        if trimmed.ends_with('{') {
            depth += 1;
        }
        if !top_level {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("managed_by =") {
            if managed_by.is_some() {
                return PrintInfo::Unknown(crate::lang::tr("print 重复 managed_by"));
            }
            managed_by = Some(rest.trim().to_owned());
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("parent bundle identifier =") {
            if parent_bundle_id.is_some() {
                return PrintInfo::Unknown(crate::lang::tr("print 重复 parent bundle identifier"));
            }
            parent_bundle_id = Some(rest.trim().to_owned());
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("program identifier =") {
            if program.is_some() {
                return PrintInfo::Unknown(crate::lang::tr("print 重复 program identifier"));
            }
            let value = rest.trim();
            let value = match value.rfind(" (mode:") {
                Some(index) if value.ends_with(')') => &value[..index],
                _ => value,
            };
            program = Some(value.trim().to_owned());
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("pid =") {
            match rest.trim().parse::<u32>() {
                Ok(value) if value > 0 && pid.is_none() => pid = Some(value),
                _ => {
                    return PrintInfo::Unknown(crate::lang::tr_args("print 的 pid 行无法解析：{{v0}}", &[trimmed]));
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("state =") {
            if state.is_some() {
                return PrintInfo::Unknown(crate::lang::tr("print 重复 state"));
            }
            state = Some(rest.trim().to_owned());
            explicitly_not_running =
                matches!(rest.trim(), "not running" | "spawn failed" | "exited");
        } else if let Some(rest) = trimmed.strip_prefix("last exit reason =") {
            if exit_reason.is_some() {
                return PrintInfo::Unknown(crate::lang::tr("print 重复 last exit reason"));
            }
            exit_reason = Some(rest.trim().to_owned());
        } else if let Some(rest) = trimmed.strip_prefix("path =") {
            if path_seen {
                return PrintInfo::Unknown(crate::lang::tr("print 重复 path"));
            }
            path_seen = true;
            let candidate = rest.trim();
            if candidate.ends_with(".plist") && plist_path.is_none() {
                plist_path = Some(PathBuf::from(candidate));
            }
        }
    }
    if depth != 0 {
        return PrintInfo::Unknown(crate::lang::tr("print 输出未完整闭合"));
    }
    let spawn_failed = state.as_deref() == Some("spawn failed");
    let diagnostic = state.map(|state| match exit_reason {
        Some(reason) => format!("state = {state}, last exit reason = {reason}"),
        None => format!("state = {state}"),
    });
    // Only a complete triple counts as SMAppService evidence; a partial
    // one is simply absent (classification then stays Unknown).
    let sm_submission = match (managed_by.as_deref(), parent_bundle_id, program) {
        (Some(SM_MANAGED_BY), Some(parent_bundle_id), Some(program))
            if !parent_bundle_id.is_empty() && !program.is_empty() =>
        {
            Some(SmSubmission {
                parent_bundle_id,
                program,
            })
        }
        _ => None,
    };
    if pid.is_some() && explicitly_not_running {
        return PrintInfo::Unknown(crate::lang::tr("print 同时报告 pid 和未运行状态"));
    }
    match (pid, explicitly_not_running) {
        (Some(pid), _) => PrintInfo::Loaded {
            pid: Some(pid),
            diagnostic,
            spawn_failed,
            plist_path,
            sm_submission,
        },
        (None, true) => PrintInfo::Loaded {
            pid: None,
            diagnostic,
            spawn_failed,
            plist_path,
            sm_submission,
        },
        // No pid and no explicit not-running: the output does not prove
        // the process state — refusing to guess is the whole point.
        (None, false) => {
            PrintInfo::Unknown(crate::lang::tr("print 输出既无 pid 也无明确未运行状态，无法证明进程状态"))
        }
    }
}

pub fn kickstart(uid: u32) -> Result<Outcome, String> {
    let target = service_target(uid);
    run(&["kickstart", &target])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codesigning_spawn_failure_preserves_ownership_and_reason() {
        let text = "gui/501/ru.agent.daemon = {\n\tactive count = 0\n\tpath = (submitted by smd.63970)\n\ttype = Submitted\n\tmanaged_by = com.apple.xpc.ServiceManagement\n\tstate = spawn failed\n\tprogram identifier = Contents/MacOS/ruagent (mode: 2)\n\tparent bundle identifier = dev.ruagent.desktop\n\tlast exit reason = OS_REASON_CODESIGNING\n\tresource coalition = {\n\t\tpid = 456\n\t\tstate = running\n\t}\n}\n";
        match parse_print(text) {
            PrintInfo::Loaded {
                pid: None,
                diagnostic: Some(reason),
                sm_submission: Some(owner),
                ..
            } => {
                assert!(reason.contains("OS_REASON_CODESIGNING"));
                assert_eq!(owner.parent_bundle_id, "dev.ruagent.desktop");
                assert_eq!(owner.program, "Contents/MacOS/ruagent");
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            parse_print(text.trim_end_matches("}\n")),
            PrintInfo::Unknown(_)
        ));
    }

    #[test]
    fn nested_partial_duplicate_and_unknown_state_never_prove_absence() {
        for body in [
            "\tstate = waiting\n",
            "\tresource coalition = {\n\t\tstate = spawn failed\n\t}\n",
            "\tstate = not running\n\tstate = spawn failed\n",
            "\tstate = spawn failed\n\tpid = 12\n",
            "\tstate = spawn failed\n\tpid = 0\n",
            "\tstate = not running\n\tpath = /a.plist\n\tpath = /b.plist\n",
        ] {
            assert!(
                matches!(
                    parse_print(&format!("gui/501/ru.agent.daemon = {{\n{body}}}\n")),
                    PrintInfo::Unknown(_)
                ),
                "{body}"
            );
        }
        for state in ["not running", "spawn failed", "exited"] {
            assert!(matches!(
                parse_print(&format!(
                    "gui/501/ru.agent.daemon = {{\n\tstate = {state}\n}}\n"
                )),
                PrintInfo::Loaded { pid: None, .. }
            ));
        }
        assert!(matches!(
            parse_print("gui/other/ru.agent.daemon = {\n\tstate = spawn failed\n}\n"),
            PrintInfo::Unknown(_)
        ));
    }

    #[test]
    fn parse_print_extracts_pid_and_path() {
        let text = "gui/501/ru.agent.daemon = {\n\tactive count = 1\n\tpid = 4242\n\tpath = /Users/x/Library/LaunchAgents/ru.agent.daemon.plist\n\tstate = running\n}\n";
        match parse_print(text) {
            PrintInfo::Loaded {
                pid, plist_path, ..
            } => {
                assert_eq!(pid, Some(4242));
                assert_eq!(
                    plist_path,
                    Some(PathBuf::from(
                        "/Users/x/Library/LaunchAgents/ru.agent.daemon.plist"
                    ))
                );
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn parse_print_without_pid_means_loaded_not_running() {
        let text = "gui/501/ru.agent.daemon = {\n\tactive count = 0\n\tpath = /Users/x/Library/LaunchAgents/ru.agent.daemon.plist\n\tstate = not running\n}\n";
        match parse_print(text) {
            PrintInfo::Loaded {
                pid, plist_path, ..
            } => {
                assert_eq!(pid, None);
                assert!(plist_path.is_some());
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn parse_print_garbage_is_unknown() {
        match parse_print("something entirely unexpected") {
            PrintInfo::Unknown(_) => {}
            other => panic!("garbage must be unknown: {other:?}"),
        }
    }

    #[test]
    fn parse_print_without_pid_and_without_state_is_unknown() {
        // Truncated output proves nothing about the process state.
        let text = "gui/501/ru.agent.daemon = {\n\tpath = /Users/x/Library/LaunchAgents/ru.agent.daemon.plist\n}\n";
        match parse_print(text) {
            PrintInfo::Unknown(_) => {}
            other => panic!("incomplete print must be unknown: {other:?}"),
        }
    }

    #[test]
    fn parse_print_smappservice_job_has_submission_not_path() {
        let text = "gui/501/ru.agent.daemon = {\n\tactive count = 0\n\tpath = (submitted by smd.63970)\n\ttype = Submitted\n\tmanaged_by = com.apple.xpc.ServiceManagement\n\tstate = not running\n\n\tprogram identifier = Contents/MacOS/ruagent (mode: 2)\n\tparent bundle identifier = dev.ruagent.desktop\n\tresource coalition = {\n\t\ttype = resource\n\t\tstate = active\n\t}\n}\n";
        match parse_print(text) {
            PrintInfo::Loaded {
                pid,
                plist_path,
                sm_submission,
                ..
            } => {
                assert_eq!(pid, None);
                assert_eq!(plist_path, None);
                assert_eq!(
                    sm_submission,
                    Some(SmSubmission {
                        parent_bundle_id: "dev.ruagent.desktop".to_owned(),
                        program: "Contents/MacOS/ruagent".to_owned(),
                    })
                );
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn parse_print_partial_sm_evidence_is_no_submission() {
        // No managed_by line: parent/program alone prove nothing.
        let text = "gui/501/ru.agent.daemon = {\n\tpath = (submitted by smd.1)\n\tstate = not running\n\tprogram identifier = Contents/MacOS/ruagent (mode: 2)\n\tparent bundle identifier = dev.ruagent.desktop\n}\n";
        match parse_print(text) {
            PrintInfo::Loaded { sm_submission, .. } => assert_eq!(sm_submission, None),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn parse_print_not_running_state_means_no_pid_honestly() {
        let text = "gui/501/ru.agent.daemon = {\n\tstate = not running\n\tpath = /Users/x/Library/LaunchAgents/ru.agent.daemon.plist\n}\n";
        match parse_print(text) {
            PrintInfo::Loaded { pid, .. } => assert_eq!(pid, None),
            other => panic!("unexpected: {other:?}"),
        }
    }
}
