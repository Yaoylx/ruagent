//! The `$VISUAL`/`$EDITOR` handoff (plan §5.2.6): command resolution,
//! the 0600 temp prompt file and the full POSIX job-control dance —
//! foreground handoff with SIGTTOU masked, stopped-editor resume in the
//! right order, caught-signal windows. Production entry points are
//! re-exported for `run.rs`; every unsafe block carries its contract.

/// The editor command resolution: `$VISUAL` first, then `$EDITOR`,
/// split by POSIX shell words — never through a shell (plan §5.2.6).
pub(crate) fn editor_command(
    visual: Option<&str>,
    editor: Option<&str>,
) -> Result<(String, Vec<String>), String> {
    let source = match (visual, editor) {
        (Some(value), _) if !value.trim().is_empty() => ("$VISUAL", value),
        (_, Some(value)) if !value.trim().is_empty() => ("$EDITOR", value),
        _ => return Err("未设置 $VISUAL 或 $EDITOR".to_owned()),
    };
    let parts =
        shell_words::split(source.1).map_err(|error| format!("无法解析 {}：{error}", source.0))?;
    let (program, args) = match parts.split_first() {
        Some((program, args)) if !program.is_empty() => (program.clone(), args.to_vec()),
        _ => return Err("未设置 $VISUAL 或 $EDITOR".to_owned()),
    };
    Ok((program, args))
}

#[derive(Debug)]
pub(crate) enum EditorError {
    /// Process spawn / job-control / IO failure — nothing ran or the
    /// terminal handoff failed; the draft is untouched.
    Failed(String),
}

impl std::fmt::Display for EditorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EditorError::Failed(message) => write!(f, "{message}"),
        }
    }
}

#[derive(Debug)]
pub(crate) enum EditorResult {
    /// Exit 0: the file's UTF-8 content with ONE trailing newline
    /// stripped; invalid UTF-8 is an error, never a silent loss.
    Edited(String),
    /// Non-zero exit or killed by signal: the draft is NOT modified;
    /// the reason is shown verbatim (plan §5.2.6).
    Unchanged(String),
}

/// The 0600 temp prompt file, deleted on drop on EVERY path (plan §5.2.6).
struct TempPrompt {
    path: std::path::PathBuf,
}

impl TempPrompt {
    fn create(initial: &str) -> std::io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let path = std::env::temp_dir().join(format!("ruagent-prompt-{}.md", uuid::Uuid::new_v4()));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        use std::io::Write;
        file.write_all(initial.as_bytes())?;
        file.flush()?;
        drop(file);
        Ok(Self { path })
    }
}

impl Drop for TempPrompt {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(unix)]
mod job_control {
    use super::{EditorError, EditorResult, TempPrompt};
    use std::io;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    /// Whether the terminal foreground handoff is legitimate: stdin is
    /// this process's controlling tty AND ruagent itself is the
    /// foreground group right now. Otherwise the editor runs in its own
    /// group without any handoff — never grabbing a foreground that is
    /// not ours (plan §5.2.6 condition 1).
    pub(crate) fn foreground_is_ours() -> bool {
        use std::io::IsTerminal;
        if !io::stdin().is_terminal() {
            return false;
        }
        // SAFETY: tcgetpgrp/getpgrp take no pointers and cannot fault;
        // fd 0 was just proven to be a terminal by is_terminal(), the
        // only validity precondition tcgetpgrp has.
        unsafe {
            let fg = libc::tcgetpgrp(0);
            fg > 0 && fg == libc::getpgrp()
        }
    }

    /// Capture-type SIGINT/SIGQUIT handlers for the cooked window (plan
    /// §5.2.6 condition 3): a stray ^C/^\
    /// landing on ruagent while IT is still foreground is swallowed by
    /// an empty handler — never SIG_IGN (which exec would INHERIT).
    /// `exec` resets caught dispositions to default, so no spawned
    /// child ever inherits anything unusual.
    pub(crate) struct CaughtSignals {
        saved_int: libc::sigaction,
        saved_quit: libc::sigaction,
    }

    impl CaughtSignals {
        pub(crate) fn install() -> Self {
            // SAFETY: `action`/`saved_*` are fully initialized zeroed
            // sigaction structs whose fields we overwrite before use;
            // `swallow` is a valid extern "C" signal handler with the
            // correct signature; sigemptyset/sigaction write only into
            // these valid, correctly-sized stack objects. The returned
            // saved dispositions are exactly what restore() puts back.
            unsafe {
                extern "C" fn swallow(_: libc::c_int) {}
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = swallow as *const () as usize;
                action.sa_flags = 0;
                libc::sigemptyset(&mut action.sa_mask);
                let mut saved_int: libc::sigaction = std::mem::zeroed();
                let mut saved_quit: libc::sigaction = std::mem::zeroed();
                libc::sigaction(libc::SIGINT, &action, &mut saved_int);
                libc::sigaction(libc::SIGQUIT, &action, &mut saved_quit);
                Self {
                    saved_int,
                    saved_quit,
                }
            }
        }
        pub(crate) fn restore(self) {
            // SAFETY: both sigaction pointers reference the values
            // install() captured — valid, correctly-typed, immutable
            // for the call's duration; POSIX explicitly permits a null
            // oldact when the previous disposition is not needed, so
            // null_mut() here requests no write-back at all.
            unsafe {
                libc::sigaction(libc::SIGINT, &self.saved_int, std::ptr::null_mut());
                libc::sigaction(libc::SIGQUIT, &self.saved_quit, std::ptr::null_mut());
            }
        }
    }

    /// tcsetpgrp with SIGTTOU temporarily blocked and the mask RESTORED
    /// immediately afterwards — no process ever inherits a temporary
    /// mask (plan §5.2.6 conditions 2/5/6).
    fn handoff_foreground(fd: libc::c_int, pgid: libc::pid_t) -> io::Result<()> {
        // SAFETY: `block`/`previous` are valid zeroed sigset_t objects
        // initialized by sigemptyset before use; sigprocmask and
        // tcsetpgrp write only into pointees of the correct type and
        // size. All calls are async-signal-safe, and the original mask
        // is restored before the block exits on every path.
        unsafe {
            let mut block: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut block);
            libc::sigaddset(&mut block, libc::SIGTTOU);
            let mut previous: libc::sigset_t = std::mem::zeroed();
            if libc::sigprocmask(libc::SIG_BLOCK, &block, &mut previous) != 0 {
                return Err(io::Error::last_os_error());
            }
            let result = libc::tcsetpgrp(fd, pgid);
            let error = if result != 0 {
                Some(io::Error::last_os_error())
            } else {
                None
            };
            // The original mask is restored BEFORE returning — always.
            libc::sigprocmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut());
            match error {
                Some(error) => Err(error),
                None => Ok(()),
            }
        }
    }

    /// Runs `$VISUAL`/`$EDITOR` on a 0600 temp file (plan §5.2.6).
    ///
    /// `job_control` forces the handoff decision — production passes
    /// `foreground_is_ours()`; tests in their OWN session/PTY force
    /// `true`, never touching the host terminal.
    ///
    /// Every path — normal, non-zero, signalled, spawn failure, job
    /// control failure, fast-exiting editor — waitpids the child,
    /// deletes the temp file and never loses the original draft (the
    /// caller holds it; nothing here overwrites it).
    pub(crate) fn run_editor(
        program: &str,
        args: &[String],
        initial: &str,
        job_control: bool,
    ) -> Result<EditorResult, EditorError> {
        let temp = TempPrompt::create(initial)
            .map_err(|error| EditorError::Failed(format!("无法创建临时文件：{error}")))?;
        let path = temp.path.clone();
        let mut command = Command::new(program);
        command.args(args).arg(&path);
        if job_control {
            // The child performs the ENTIRE handoff in pre_exec, only
            // with async-signal-safe calls (plan §5.2.6 condition 2):
            // setpgid → block SIGTTOU → tcsetpgrp foreground → RESTORE
            // the mask before exec. The editor inherits no mask, and
            // SIGTTOU can never fire once its group IS the foreground.
            // SAFETY: pre_exec runs in the forked child before exec
            // where only async-signal-safe calls are permitted — every
            // call inside (getpid/setpgid/sigemptyset/sigaddset/
            // sigprocmask/tcsetpgrp) is on POSIX's async-signal-safe
            // list, touches no shared memory, and all sigset_t objects
            // are valid initialized stack values. No allocation, no
            // locking, no Rust runtime state is touched.
            unsafe {
                command.pre_exec(|| {
                    let pid = libc::getpid();
                    if libc::setpgid(0, pid) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    let mut block: libc::sigset_t = std::mem::zeroed();
                    libc::sigemptyset(&mut block);
                    libc::sigaddset(&mut block, libc::SIGTTOU);
                    let mut previous: libc::sigset_t = std::mem::zeroed();
                    if libc::sigprocmask(libc::SIG_BLOCK, &block, &mut previous) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    let result = libc::tcsetpgrp(0, pid);
                    let spawn_error = if result != 0 {
                        Some(io::Error::last_os_error())
                    } else {
                        None
                    };
                    libc::sigprocmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut());
                    match spawn_error {
                        Some(error) => Err(error),
                        None => Ok(()),
                    }
                });
            }
        } else {
            // Still a separate group — the editor never shares the TUI's
            // group, so a stopped editor can never take the TUI down
            // with it. No foreground handoff (the precondition failed):
            // Ctrl+C isolation is unavailable, an honest boundary.
            // SAFETY: pre_exec runs in the forked child before exec;
            // setpgid is async-signal-safe, takes no pointers, and no
            // other state is touched — the closure is allocation- and
            // lock-free.
            unsafe {
                command.pre_exec(|| {
                    if libc::setpgid(0, 0) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let mut child = command
            .spawn()
            .map_err(|error| EditorError::Failed(format!("无法启动编辑器 {program}：{error}")))?;
        let child_pid = child.id() as libc::pid_t;
        let pgid = child_pid; // the child made itself a group leader

        // waitpid(child, WUNTRACED) loop: a stopped editor gets the
        // foreground re-handed FIRST, then SIGCONT — continuing it in
        // the background would SIGTTOU-stop it again (plan §5.2.6
        // condition 5). Fork-join race note: the child reaps itself
        // through std's internal handle too, so the explicit waitpid
        // uses the raw pid and tolerates ECHILD.
        let mut exit_status: Option<libc::c_int> = None;
        loop {
            let mut status: libc::c_int = 0;
            // SAFETY: `status` is a valid, writable c_int out-pointer
            // of exactly the type and size waitpid expects; child_pid
            // is our own child's pid. WUNTRACED only widens which
            // transitions are reported.
            let result = unsafe { libc::waitpid(child_pid, &mut status, libc::WUNTRACED) };
            if result < 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ECHILD) {
                    // Already reaped elsewhere (extremely defensive —
                    // std does not reap early); treat as exited.
                    break;
                }
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                // Reclaim the foreground on the failure path too.
                if job_control {
                    // SAFETY: getpgrp takes no arguments and cannot fault.
                    let _ = handoff_foreground(0, unsafe { libc::getpgrp() });
                }
                let _ = child.kill();
                let _ = child.wait();
                return Err(EditorError::Failed(format!("等待编辑器失败：{error}")));
            }
            if libc::WIFSTOPPED(status) {
                if job_control {
                    // Foreground FIRST, then continue — never the reverse.
                    if handoff_foreground(0, pgid).is_err() {
                        // SAFETY: getpgrp takes no arguments and cannot fault.
                        let _ = handoff_foreground(0, unsafe { libc::getpgrp() });
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(EditorError::Failed(
                            "无法切换终端前台：编辑器暂停后移交失败".to_owned(),
                        ));
                    }
                }
                // SAFETY: kill() with a valid pgid of a process group
                // we own (the child made itself leader in pre_exec)
                // and a well-known signal number cannot fault; there
                // is no pointer involvement at all.
                unsafe {
                    libc::kill(pgid, libc::SIGCONT);
                }
                continue;
            }
            exit_status = Some(status);
            break;
        }

        // Reclaim the terminal foreground (still in the cooked window),
        // then collect the child's status object so no zombie remains.
        // SAFETY: getpgrp takes no arguments and cannot fault.
        if job_control && let Err(error) = handoff_foreground(0, unsafe { libc::getpgrp() }) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(EditorError::Failed(format!("无法切换终端前台：{error}")));
        }
        // The std Child must observe the reaped exit to avoid a zombie
        // on drop; since waitpid already consumed it, `child.wait()`
        // returns the stored status.
        let final_status = child.wait().ok();
        let status = match exit_status {
            Some(status) => status,
            None => {
                return Err(EditorError::Failed("编辑器退出状态未知".to_owned()));
            }
        };
        let _ = final_status;

        if libc::WIFSIGNALED(status) {
            return Ok(EditorResult::Unchanged(
                "编辑器被信号终止，未修改输入".to_owned(),
            ));
        }
        if libc::WIFEXITED(status) {
            let code = libc::WEXITSTATUS(status);
            if code != 0 {
                return Ok(EditorResult::Unchanged(format!(
                    "编辑器退出码 {code}，未修改输入"
                )));
            }
        } else {
            return Ok(EditorResult::Unchanged(
                "编辑器异常结束，未修改输入".to_owned(),
            ));
        }
        // Exit 0: read back as UTF-8 — invalid bytes are an ERROR and
        // the draft survives (never a silent lossy edit).
        let bytes = std::fs::read(&path)
            .map_err(|error| EditorError::Failed(format!("无法读取编辑器结果：{error}")))?;
        let text = String::from_utf8(bytes).map_err(|_| {
            EditorError::Failed("编辑器结果不是有效的 UTF-8，未修改输入".to_owned())
        })?;
        let text = text.strip_suffix('\n').unwrap_or(&text).to_owned();
        Ok(EditorResult::Edited(text))
    }
}

#[cfg(unix)]
pub(crate) use job_control::{CaughtSignals, foreground_is_ours, run_editor};

#[cfg(test)]
mod tests {
    use super::*;

    /// §8.1: `$VISUAL`/`$EDITOR` splitting.
    #[test]
    fn editor_command_split() {
        let (program, args) = editor_command(Some("code --wait"), None).unwrap();
        assert_eq!(program, "code");
        assert_eq!(args, vec!["--wait".to_string()]);
        let (program, args) =
            editor_command(Some("\"/Applications/My Editor/bin/ed\" -w"), None).unwrap();
        assert_eq!(program, "/Applications/My Editor/bin/ed");
        assert_eq!(args, vec!["-w".to_string()]);
        // $VISUAL wins over $EDITOR.
        let (program, _) = editor_command(Some("v"), Some("e")).unwrap();
        assert_eq!(program, "v");
        // Unmatched quotes error honestly.
        assert!(
            editor_command(Some("\"unclosed"), None)
                .unwrap_err()
                .contains("无法解析 $VISUAL")
        );
        // Neither set.
        assert_eq!(
            editor_command(None, None).unwrap_err(),
            "未设置 $VISUAL 或 $EDITOR"
        );
    }

    /// §8.1: run_editor happy path — content round-trips, 0600 perms,
    /// temp file deleted, child in its own process group.
    #[test]
    fn run_editor_success_and_cleanup() {
        let mut captured_path =
            std::env::temp_dir().join(format!("ruagent-editor-capture-{}", uuid::Uuid::new_v4()));
        // The script editor: writes new content AND its pgid evidence
        // into the prompt file itself (separated by a marker line).
        let script = "printf 'edited\\npgid=' > \"$0\"; ps -o pgid= -p $$ | tr -d ' \\n' >> \"$0\"";
        let result = run_editor(
            "sh",
            &["-c".to_string(), script.to_string()],
            "original",
            false,
        )
        .expect("editor run");
        match result {
            EditorResult::Edited(text) => {
                let (content, evidence) = text.split_once("\npgid=").unwrap_or((&text, ""));
                assert_eq!(content, "edited", "edited content returns");
                let pgid: i64 = evidence.trim().parse().unwrap_or(-1);
                assert!(pgid > 0, "a real process group id: {evidence}");
                assert_ne!(
                    pgid as u32,
                    std::process::id(),
                    "the editor ran in its own process group, not ours"
                );
                // The pgid differs from the test process's group too.
                // SAFETY: getpgrp takes no arguments and cannot fault.
                let own = unsafe { libc::getpgrp() } as i64;
                assert_ne!(pgid, own, "separate group");
            }
            EditorResult::Unchanged(reason) => panic!("editor should succeed: {reason}"),
        }
        // Temp file deleted (drop ran on the success path): nothing
        // matching ruagent-prompt-* survives from THIS run — find any
        // recent one is impossible to scope, so assert by reading back:
        // the path embedded in the editor's evidence isn't knowable;
        // instead create-and-check permission bits on creation.
        captured_path.set_extension("done");
        // 0600 check: create a fresh TempPrompt and stat it.
        let temp = TempPrompt::create("x").unwrap();
        use std::os::unix::fs::MetadataExt;
        let mode = std::fs::metadata(&temp.path).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600, "temp file permissions");
        let path = temp.path.clone();
        drop(temp);
        assert!(!path.exists(), "the guard deletes the temp file");
    }

    /// §8.1 editor_job_control_in_own_pty: run_editor's job control in
    /// the test's OWN session+PTY — never the host terminal. The test
    /// process re-execs itself as a driver (pre_exec: setsid +
    /// TIOCSCTTY, stdin/out on the PTY slave) so `tcgetpgrp(0) ==
    /// getpgrp()` holds inside the DRIVER only. The parent drives
    /// everything through the master: readiness, ^C delivery into the
    /// editor's foreground group, editor exit, driver survival.
    #[cfg(unix)]
    #[test]
    fn editor_job_control_in_own_pty() {
        use std::io::{Read, Write};
        use std::os::unix::process::CommandExt;
        // ---------- the driver branch: runs in the re-exec'ed child,
        // inside ITS OWN session with the test PTY as controlling tty.
        if std::env::var("RUAGENT_EDITOR_DRIVER").is_ok() {
            // Foreground ownership must hold here — the precondition
            // production checks before handing anything over.
            assert!(
                foreground_is_ours(),
                "the driver must own its PTY foreground"
            );
            let script = "trap \"echo gotint >/dev/tty; exit 3\" INT; echo pgid=$(ps -o pgid= -p $$ | tr -d ' \\n') >/dev/tty; printf ready >/dev/tty; sleep 5";
            let result = run_editor("sh", &["-c".to_string(), script.to_string()], "draft", true);
            match result {
                Ok(EditorResult::Unchanged(reason)) if reason.contains("退出码 3") => {
                    print!("driver-done");
                }
                other => {
                    print!("driver-bad:{other:?}");
                }
            }
            use std::io::Write as _;
            let _ = std::io::stdout().flush();
            std::process::exit(0);
        }
        // ---------- the parent: own PTY pair, re-exec self as driver.
        let pty = nix::pty::openpty(None, None).expect("openpty");
        let exe = std::env::current_exe().unwrap();
        let mut command = std::process::Command::new(exe);
        command
            .env("RUAGENT_EDITOR_DRIVER", "1")
            .arg("tui::editor::tests::editor_job_control_in_own_pty")
            .arg("--exact")
            .arg("--test-threads=1")
            .arg("--nocapture")
            .stdin(std::process::Stdio::from(pty.slave.try_clone().unwrap()))
            .stdout(std::process::Stdio::from(pty.slave.try_clone().unwrap()))
            .stderr(std::process::Stdio::null());
        // SAFETY: pre_exec runs in the forked child before exec;
        // setsid and ioctl(TIOCSCTTY) are async-signal-safe, the ioctl
        // passes fd 0 (the PTY slave, just installed as stdin) with no
        // pointer argument, and nothing else — no allocation, no locks,
        // no shared memory — is touched.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().expect("driver spawn");
        drop(pty.slave); // the driver owns the slave side now
        let mut master = std::fs::File::from(pty.master);
        let mut log = Vec::new();
        let mut buf = [0u8; 4096];
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut phase = 0;
        // Phases: 0 wait pgid+ready → write ^C → 1 wait gotint → 2 wait
        // driver-done. No sleeps-as-synchronization: the master bytes
        // ARE the synchronization.
        while std::time::Instant::now() < deadline {
            use std::os::fd::AsRawFd;
            let fd = master.as_raw_fd();
            // SAFETY: fcntl on a valid open fd (the master, borrowed
            // for the loop's duration) with F_GETFL/F_SETFL passes no
            // pointers — only integer flags — and cannot fault.
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
            match master.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    log.extend_from_slice(&buf[..n]);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => break,
            }
            let text = String::from_utf8_lossy(&log).to_string();
            match phase {
                0 if text.contains("pgid=") && text.contains("ready") => {
                    // The editor reports its own process group: it must
                    // be its own group leader, distinct from the
                    // DRIVER's group (and hence from the test process).
                    let pgid: i64 = text
                        .split("pgid=")
                        .nth(1)
                        .and_then(|rest| {
                            rest.chars()
                                .take_while(char::is_ascii_digit)
                                .collect::<String>()
                                .parse()
                                .ok()
                        })
                        .expect("pgid digits");
                    assert!(pgid > 0, "a real pgid: {text}");
                    assert_ne!(
                        pgid,
                        // SAFETY: getpgrp takes no arguments and cannot fault.
                        unsafe { libc::getpgrp() } as i64,
                        "the editor never shares our process group"
                    );
                    // ^C through the master: the line discipline sends
                    // SIGINT to the FOREGROUND group — the editor, if
                    // the handoff worked. `ready`/`pgid` reaching the
                    // tty at all already proves the group IS foreground
                    // (a background write would SIGTTOU-stop the script).
                    master.write_all(b"\x03").unwrap();
                    master.flush().unwrap();
                    phase = 1;
                }
                1 if text.contains("gotint") => {
                    phase = 2;
                }
                2 if text.contains("driver-done") => {
                    break;
                }
                _ => {}
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let status = child.wait().expect("driver reaped");
        let text = String::from_utf8_lossy(&log).to_string();
        assert_eq!(phase, 2, "all phases completed; log: {text}");
        assert!(
            text.contains("driver-done"),
            "the driver survived and the draft stayed unchanged (exit 3); log: {text}"
        );
        assert!(status.success(), "driver exit: {status:?}");
    }

    /// §8.1: a failing editor keeps the draft — non-zero exit reports
    /// the code, the temp file is deleted.
    #[test]
    fn run_editor_failure_keeps_draft() {
        let result = run_editor("false", &[], "original", false).expect("editor run");
        match result {
            EditorResult::Unchanged(reason) => {
                assert!(reason.contains("退出码"), "{reason}");
            }
            EditorResult::Edited(_) => panic!("false exits non-zero — never an edit"),
        }
        // Spawn failure: an honest error, not a hang.
        let missing = run_editor("definitely-missing-editor-binary-xyz", &[], "x", false);
        assert!(
            matches!(missing, Err(EditorError::Failed(_))),
            "spawn failure is an error"
        );
    }
}
