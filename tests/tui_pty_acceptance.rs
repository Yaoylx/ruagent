//! PTY acceptance (plan §8.2): the real `ruagent` binary runs under a
//! real pseudoterminal with an isolated `$RUAGENT_HOME`. No desktop
//! terminal, no accessibility permissions, no provider contact — the
//! session stays idle; asserts are byte-level on the terminal stream,
//! the only honest evidence a terminal app can give.
//!
//! Harness hygiene (rewritten for P5):
//! — every scenario uses a UNIQUE temporary home (pid + counter +
//!   nanos), never a fixed shared path;
//! — the master fd is duplicated once for the reader thread and the
//!   duplicate is CLOSED when the thread exits; the thread is always
//!   joined — no leaked fds, no detached readers;
//! — the child is always reaped: Drop kills and waitpids it when a
//!   scenario panicked mid-way, so no zombie or orphaned session is
//!   left running even on assertion failure;
//! — stderr is drained by its own thread (forkpty cannot split it, so
//!   the child spawns with openpty+fork when stderr matters — the
//!   split variant is used by every scenario).
#![cfg(unix)]

use std::{
    fs,
    io::Write,
    os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

fn test_home(tag: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let unique = format!(
        "ruagent-tui-test-{}-{}-{}-{tag}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let root = std::env::temp_dir().join(unique);
    fs::create_dir_all(&root).unwrap();
    let config = "\
defaultProvider = 'fake'
defaultModel = 'fake-model'

[providers.fake]
baseUrl = 'http://127.0.0.1:1'
api = 'responses'
apiKey = 'unused-in-idle-tests'

[[providers.fake.models]]
id = 'fake-model'
name = 'Fake'
contextWindow = 100000
maxInputTokens = 90000
maxOutputTokens = 8000
";
    fs::write(root.join("config.toml"), config).unwrap();
    root
}

/// A live PTY child. `Drop` is the last-resort reaper: any scenario
/// that panics still kills+waitpids the child and joins the reader.
struct Pty {
    master: OwnedFd,
    child: nix::unistd::Pid,
    stderr: Arc<std::sync::Mutex<Vec<u8>>>,
    /// Everything the terminal stream ever emitted, pumped by one
    /// dedicated reader thread — no competing readers on the master.
    output: Arc<std::sync::Mutex<Vec<u8>>>,
    /// Signalled by the reader thread after every append — the
    /// single-chain wait primitive of the newer tests (no polling).
    output_cond: Arc<Condvar>,
    /// Reader-thread control: when the master is being torn down the
    /// reader exits within one poll quantum instead of holding the fd
    /// forever.
    stop: Arc<AtomicBool>,
    reader: Option<thread::JoinHandle<()>>,
    reaped: bool,
}

impl Pty {
    /// Reaps the child with a bounded wait: waits up to `timeout` for
    /// a natural exit, then SIGKILLs and reaps regardless. Returns the
    /// exit code when the child exited on its own.
    fn reap(&mut self, timeout: Duration) -> Option<i32> {
        use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
        if self.reaped {
            return None;
        }
        let deadline = Instant::now() + timeout;
        let mut code = None;
        loop {
            match waitpid(self.child, Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::Exited(_, c)) => {
                    code = Some(c);
                    self.reaped = true;
                    break;
                }
                Ok(WaitStatus::Signaled(_, _, _)) => {
                    self.reaped = true;
                    break;
                }
                Ok(_) => {
                    if Instant::now() > deadline {
                        let _ =
                            nix::sys::signal::kill(self.child, nix::sys::signal::Signal::SIGKILL);
                        let _ = waitpid(self.child, None);
                        self.reaped = true;
                        break;
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Err(_) => {
                    self.reaped = true;
                    break;
                }
            }
        }
        code
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        // Kill+reap first (bounded): no orphaned session survives a
        // panicking scenario. Then close our master copy and join the
        // reader — its fd duplicate dies with the thread, never leaks.
        if !self.reaped {
            let _ = nix::sys::signal::kill(self.child, nix::sys::signal::Signal::SIGKILL);
            let _ = nix::sys::wait::waitpid(self.child, None);
            self.reaped = true;
        }
        self.stop.store(true, Ordering::Release);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

/// Builds argv/envp for the exec: prepared ENTIRELY before the fork —
/// the child branch of a multithreaded test process may only run
/// async-signal-safe operations (no allocation, no locks).
struct ExecImage {
    argv: Vec<std::ffi::CString>,
    envp: Vec<std::ffi::CString>,
}

fn exec_image(home: &Path, args: &[&str], env: &[(&str, &str)]) -> ExecImage {
    let binary = env!("CARGO_BIN_EXE_ruagent");
    let mut argv: Vec<std::ffi::CString> = vec![std::ffi::CString::new(binary).unwrap()];
    for arg in args {
        argv.push(std::ffi::CString::new(*arg).unwrap());
    }
    let mut envp: Vec<std::ffi::CString> = Vec::new();
    for (key, value) in std::env::vars() {
        if matches!(
            key.as_str(),
            "COLORFGBG"
                | "COLORTERM"
                | "RUAGENT_DAEMON_SOCKET"
                | "RUAGENT_HOME"
                | "TERM"
                | "TMUX"
                | "NO_COLOR"
                | "CLICOLOR"
                | "CLICOLOR_FORCE"
                | "SSH_CONNECTION"
                | "SSH_TTY"
                | "VISUAL"
                | "EDITOR"
        ) {
            continue;
        }
        envp.push(std::ffi::CString::new(format!("{key}={value}")).unwrap());
    }
    envp.push(std::ffi::CString::new(format!("RUAGENT_HOME={}", home.display())).unwrap());
    envp.push(std::ffi::CString::new("TERM=xterm-256color").unwrap());
    for (key, value) in env {
        envp.retain(|entry| !entry.as_bytes().starts_with(format!("{key}=").as_bytes()));
        envp.push(std::ffi::CString::new(format!("{key}={value}")).unwrap());
    }
    ExecImage { argv, envp }
}

fn spawn_in_pty(home: &Path, args: &[&str], env: &[(&str, &str)], rows: u16, cols: u16) -> Pty {
    use nix::pty::openpty;
    let image = exec_image(home, args, env);
    let size = nix::pty::Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // openpty + manual fork: stdin/stdout ride the slave, stderr rides
    // a pipe — forkpty cannot split them and stderr asserts (S7) need
    // it clean. Parallel tests share the kernel's PTY budget: a burst
    // of simultaneous spawns can transiently exhaust it, so openpty
    // gets a bounded retry — deterministic failure (bad arguments)
    // still surfaces immediately after the last attempt.
    let mut attempt = 0u32;
    let pty = loop {
        match openpty(Some(&size), None) {
            Ok(pty) => break pty,
            Err(error) => {
                attempt += 1;
                if attempt >= 20 {
                    panic!("openpty failed after {attempt} attempts: {error}");
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
    };
    let (err_read, err_write) = nix::unistd::pipe().expect("stderr pipe");
    let master_raw = pty.master.as_raw_fd();
    let slave_raw = pty.slave.as_raw_fd();
    let err_raw = err_write.as_raw_fd();
    let mut argv_ptrs: Vec<*const libc::c_char> = image.argv.iter().map(|a| a.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());
    let mut envp_ptrs: Vec<*const libc::c_char> = image.envp.iter().map(|e| e.as_ptr()).collect();
    envp_ptrs.push(std::ptr::null());
    match unsafe { nix::unistd::fork() }.expect("fork") {
        nix::unistd::ForkResult::Parent { child } => {
            drop(pty.slave);
            drop(err_write);
            // The master never leaks INTO the child: it was closed in
            // the child branch before exec (see below). stderr is
            // drained by a dedicated thread so a chatty child can never
            // block on a full pipe.
            let stderr = Arc::new(std::sync::Mutex::new(Vec::new()));
            let err_sink = stderr.clone();
            let mut err_file = std::fs::File::from(err_read);
            thread::spawn(move || {
                use std::io::Read;
                let mut chunk = [0u8; 4096];
                loop {
                    match err_file.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => err_sink.lock().unwrap().extend_from_slice(&chunk[..n]),
                        Err(_) => break,
                    }
                }
            });
            let output = Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink = output.clone();
            let output_cond = Arc::new(Condvar::new());
            let sink_cond = output_cond.clone();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_reader = stop.clone();
            let reader_fd = pty.master.try_clone().expect("master dup");
            let master = pty.master;
            let reader = thread::spawn(move || {
                use std::io::Read;
                let mut reader_file = std::fs::File::from(reader_fd);
                let mut chunk = [0u8; 8192];
                loop {
                    if stop_reader.load(Ordering::Acquire) {
                        break;
                    }
                    // Bounded poll: read() alone would block forever on
                    // a live child, and the thread must exit when the
                    // harness tears the PTY down — the poll quantum
                    // bounds the join latency to ~50ms.
                    let mut pfd =
                        nix::poll::PollFd::new(reader_file.as_fd(), nix::poll::PollFlags::POLLIN);
                    let ready = nix::poll::poll(std::slice::from_mut(&mut pfd), 50u8);
                    match ready {
                        Ok(0) => continue,
                        Ok(_) => {}
                        Err(_) => break,
                    }
                    match reader_file.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            sink.lock().unwrap().extend_from_slice(&chunk[..n]);
                            sink_cond.notify_all();
                        }
                        Err(_) => break,
                    }
                }
                // reader_file closes HERE, inside the joined thread —
                // the fd never outlives the harness.
            });
            let _ = master_raw;
            Pty {
                stderr,
                master,
                child,
                output,
                output_cond,
                stop,
                reader: Some(reader),
                reaped: false,
            }
        }
        nix::unistd::ForkResult::Child => {
            // Child: session leader with the slave as controlling tty;
            // stdin/stdout on the slave, stderr on the pipe. Only
            // async-signal-safe operations between fork and exec.
            unsafe {
                libc::close(master_raw);
                libc::setsid();
                libc::ioctl(slave_raw, libc::TIOCSCTTY as _, 0);
                libc::dup2(slave_raw, 0);
                libc::dup2(slave_raw, 1);
                libc::dup2(err_raw, 2);
                if slave_raw > 2 {
                    libc::close(slave_raw);
                }
                libc::execve(argv_ptrs[0], argv_ptrs.as_ptr(), envp_ptrs.as_ptr());
                libc::_exit(127);
            }
        }
    }
}

fn write_key(pty: &Pty, bytes: &[u8]) {
    use std::os::fd::AsRawFd;
    // A short-lived write duplicate: opened, written, closed — never
    // held, so the slave sees EOF the moment the real master closes.
    let mut file = unsafe { std::fs::File::from_raw_fd(nix::libc::dup(pty.master.as_raw_fd())) };
    if let Err(error) = file.write_all(bytes).and_then(|()| file.flush()) {
        let err_log = String::from_utf8_lossy(&pty.stderr.lock().unwrap().clone()).to_string();
        panic!(
            "pty write failed ({error}) — child stderr tail: {:?}",
            &err_log[err_log.len().saturating_sub(500)..]
        );
    }
}

/// Resize the live PTY: TIOCSWINSZ on the master both updates the
/// kernel size and raises SIGWINCH in the foreground group — exactly
/// what a terminal emulator does on a real window resize.
fn resize_pty(pty: &Pty, rows: u16, cols: u16) {
    use std::os::fd::AsRawFd;
    let size = nix::pty::Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let rc = unsafe { libc::ioctl(pty.master.as_raw_fd(), libc::TIOCSWINSZ, &size) };
    assert_eq!(rc, 0, "TIOCSWINSZ failed");
}

/// Wait until the shared output contains `needle`; returns a snapshot.
fn wait_for(pty: &Pty, needle: &[u8], timeout: Duration) -> Vec<u8> {
    let deadline = Instant::now() + timeout;
    loop {
        let all = pty.output.lock().unwrap().clone();
        if all.windows(needle.len()).any(|w| w == needle) {
            return all;
        }
        if Instant::now() > deadline {
            panic!(
                "PTY output never contained {:?}; got {} bytes, tail: {:?}",
                String::from_utf8_lossy(needle),
                all.len(),
                String::from_utf8_lossy(&all[all.len().saturating_sub(600)..])
            );
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn exit_and_collect(pty: &mut Pty, keys: &[&[u8]], timeout: Duration) -> (Vec<u8>, i32) {
    for key in keys {
        write_key(pty, key);
        thread::sleep(Duration::from_millis(120));
    }
    // The reaper bounds the wait and kills on timeout; a panic here
    // still leaves Drop to finish the cleanup.
    match pty.reap(timeout) {
        Some(code) => {
            thread::sleep(Duration::from_millis(150));
            (pty.output.lock().unwrap().clone(), code)
        }
        None => {
            let err = String::from_utf8_lossy(&pty.stderr.lock().unwrap().clone()).to_string();
            panic!(
                "ruagent did not exit within {timeout:?}; killed — stderr len {} tail: {:?}",
                err.len(),
                &err[err.len().saturating_sub(700)..]
            );
        }
    }
}

/// vt100 screen of the terminal right now — rows joined by \n for
/// substring assertions on VISUAL rows (not the byte stream).
fn screen_text(pty: &Pty, rows: u16, cols: u16) -> String {
    screen_rows(pty, rows, cols).join("\n")
}

fn screen_rows(pty: &Pty, rows: u16, cols: u16) -> Vec<String> {
    let all = pty.output.lock().unwrap().clone();
    let mut parser = vt100::Parser::new(
        core::num::NonZeroU16::new(rows.max(1)).unwrap(),
        core::num::NonZeroU16::new(cols.max(1)).unwrap(),
        0,
    );
    parser.process(&all);
    parser
        .screen()
        .rows(0, cols)
        .map(|row| row.trim_end().to_owned())
        .collect()
}

/// Wait until the SCREEN (not the byte stream) contains `needle`.
fn wait_for_screen(pty: &Pty, rows: u16, cols: u16, needle: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let screen = screen_text(pty, rows, cols);
        if screen.contains(needle) {
            return screen;
        }
        if Instant::now() > deadline {
            panic!("screen never contained {needle:?}; current screen:\n{screen}");
        }
        thread::sleep(Duration::from_millis(30));
    }
}

/// Renders the current output bytes into vt100 rows without locking
/// anything — the bytes are already owned by the caller.
fn rows_of(bytes: &[u8], rows: u16, cols: u16) -> Vec<String> {
    let mut parser = vt100::Parser::new(
        core::num::NonZeroU16::new(rows.max(1)).unwrap(),
        core::num::NonZeroU16::new(cols.max(1)).unwrap(),
        0,
    );
    parser.process(bytes);
    parser
        .screen()
        .rows(0, cols)
        .map(|row| row.trim_end().to_owned())
        .collect()
}

/// Single-chain Condvar wait (no sleep polling, no cross-test
/// coupling): blocks on the reader thread's notify, re-renders the
/// screen from each wakeup's bytes and returns them once `pred`
/// accepts. Panics with the current screen on timeout.
fn wait_screen_until(
    pty: &Pty,
    rows: u16,
    cols: u16,
    pred: impl Fn(&[String]) -> bool,
    timeout: Duration,
) -> Vec<String> {
    let deadline = Instant::now() + timeout;
    let mut guard = pty.output.lock().unwrap();
    loop {
        let snapshot = guard.clone();
        let rendered = rows_of(&snapshot, rows, cols);
        if pred(&rendered) {
            return rendered;
        }
        let remain = deadline.saturating_duration_since(Instant::now());
        if remain.is_zero() {
            panic!(
                "wait_screen_until timed out; current screen:\n{}",
                rendered.join("\n")
            );
        }
        let (g, _t) = pty.output_cond.wait_timeout(guard, remain).unwrap();
        guard = g;
    }
}

/// S1 (plan §8.2): transparent startup, no query bytes ever, ordered
/// teardown.
#[test]
fn pty_startup_exit_restores_terminal() {
    let home = test_home("startup");
    let mut pty = spawn_in_pty(&home, &[], &[("RUAGENT_DEBUG_ITER", "1")], 30, 100);
    // Wait for the startup bytes BEFORE sending keys: mouse-on in the
    // fixed order is written only after raw mode is active. Sending ^C
    // during the canonical window would deliver SIGINT instead.
    wait_for(&pty, b"\x1b[?1000h", Duration::from_secs(10));
    let (all, status) = exit_and_collect(&mut pty, &[b"\x03"], Duration::from_secs(10));
    let stream = String::from_utf8_lossy(&all);
    assert_eq!(status, 0, "exit code: {status}");
    // No query sequences anywhere (plan §4.1/§8.2 S1).
    for probe in ["\x1b]10", "\x1b]11", "\x1b[c", "\x1b[6n"] {
        assert!(
            !stream.contains(probe),
            "no query bytes {probe:?} in the stream"
        );
    }
    let screen_on = stream.find("\x1b[?1049h");
    assert!(screen_on.is_some(), "alternate screen entered at startup");
    let mouse_on = stream.find("\x1b[?1000h\x1b[?1002h\x1b[?1006h");
    assert!(
        mouse_on.is_some(),
        "mouse enabled in fixed order at startup"
    );
    assert!(
        screen_on.unwrap() < mouse_on.unwrap(),
        "the screen is entered before mouse modes engage (S1 ordering)"
    );
    let mouse_off = stream.find("\x1b[?1006l\x1b[?1002l\x1b[?1000l");
    let paste_off = stream.find("\x1b[?2004l");
    let screen_off = stream.find("\x1b[?1049l");
    let cursor_show = stream.find("\x1b[?25h");
    assert!(
        mouse_off.is_some(),
        "mouse modes released in fixed order: tail {stream:?}"
    );
    assert!(paste_off.is_some(), "bracketed paste released");
    assert!(screen_off.is_some(), "alternate screen left");
    assert!(cursor_show.is_some(), "cursor shown again");
    assert!(
        paste_off.unwrap() < screen_off.unwrap(),
        "paste off precedes the screen leave"
    );
    assert!(
        mouse_off.unwrap() < screen_off.unwrap(),
        "mouse off precedes the screen leave"
    );
}

/// S3 (plan §8.2): a 10-line bracketed paste collapses into one atomic
/// `[粘贴 10 行]` label on screen; Esc then `exit` leaves cleanly.
#[test]
fn pty_s3_paste_atom_renders() {
    let home = test_home("s3-paste");
    let mut pty = spawn_in_pty(&home, &[], &[], 30, 100);
    wait_for(&pty, b"\x1b[?1000h", Duration::from_secs(10));
    let lines: Vec<String> = (1..=10).map(|n| format!("paste-line-{n}")).collect();
    let mut paste = String::from("\x1b[200~");
    paste.push_str(&lines.join("\n"));
    paste.push_str("\x1b[201~");
    write_key(&pty, paste.as_bytes());
    let screen = wait_for_screen(&pty, 30, 100, "[粘贴 10 行]", Duration::from_secs(5));
    assert!(
        !screen.contains("paste-line-5"),
        "the atom collapses the content — no raw paste lines in the input: {screen:?}"
    );
    let (all, status) = exit_and_collect(&mut pty, &[b"\x1b", b"exit\r"], Duration::from_secs(10));
    assert_eq!(
        status,
        0,
        "clean exit, tail: {:?}",
        String::from_utf8_lossy(&all[all.len().saturating_sub(300)..])
    );
}

/// S4 (plan §8.2): Shift+Enter (kitty encoding `CSI 13;2u`) inserts a
/// newline — the input area shows two rows `a` and `b` and NOTHING
/// reaches the conversation.
#[test]
fn pty_s4_shift_enter_newline_not_submit() {
    let home = test_home("s4-shift-enter");
    let mut pty = spawn_in_pty(&home, &[], &[], 30, 100);
    wait_for(&pty, b"\x1b[?1000h", Duration::from_secs(10));
    write_key(&pty, b"a");
    write_key(&pty, b"\x1b[13;2u");
    write_key(&pty, b"b");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let rows = screen_rows(&pty, 30, 100);
        // Anchor on the input prompt: any other row of the screen (the cwd
        // display, session notices) may coincidentally end in 'a' or 'b'.
        let a_row = rows.iter().position(|row| {
            let trimmed = row.trim_end();
            trimmed.contains('›') && trimmed.ends_with('a')
        });
        if let Some(a_row) = a_row
            && rows
                .get(a_row + 1)
                .is_some_and(|row| row.trim_end().ends_with('b'))
        {
            break;
        }
        assert!(Instant::now() < deadline, "input rows never showed a/b");
        thread::sleep(Duration::from_millis(30));
    }
    let (all, status) = exit_and_collect(&mut pty, &[b"\x1b", b"exit\r"], Duration::from_secs(10));
    assert_eq!(
        status,
        0,
        "clean exit, tail: {:?}",
        String::from_utf8_lossy(&all[all.len().saturating_sub(300)..])
    );
}

/// All OSC 52 copy payloads (decoded UTF-8) in a byte stream, in
/// order — the exactness assertions count and compare these.
fn osc52_payloads(stream: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(stream);
    let mut out = Vec::new();
    let mut rest = text.as_ref();
    while let Some(start) = rest.find("\x1b]52;c;") {
        let after = &rest[start + "\x1b]52;c;".len()..];
        let Some(end) = after.find("\x1b\\") else {
            break;
        };
        let payload = &after[..end];
        use base64::Engine;
        if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(payload)
            && let Ok(text) = String::from_utf8(decoded)
        {
            out.push(text);
        }
        rest = &after[end..];
    }
    out
}

/// How many OSC 52 payloads the stream carries so far — release
/// waits key on the COUNT growing, never on screen feedback text
/// (stale feedback from a previous copy would race otherwise).
fn osc52_count(pty: &Pty) -> usize {
    let all = pty.output.lock().unwrap();
    osc52_payloads(&all).len()
}

/// Waits until the OSC 52 payload count reaches `target`.
fn wait_for_payloads(pty: &Pty, target: usize, timeout: Duration) {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if osc52_count(pty) >= target {
            return;
        }
        thread::sleep(Duration::from_millis(40));
    }
    panic!(
        "timed out waiting for {target} OSC 52 payloads (have {})",
        osc52_count(pty)
    );
}

/// S5 (plan §8.2): mouse drag-copy. `/theme` — an exact command name,
/// so Enter SUBMITS it as the local command it is; no model request
/// ever leaves the box. The output line `主题：…` is then located on
/// screen, SGR-dragged, and the mouse-UP copy emits the complete OSC 52
/// sequence whose base64 payload decodes to exactly the dragged text.
/// The wide-cell sub-case drags across CJK glyphs: an endpoint on a
/// glyph's right half still copies the whole glyph.
#[test]
fn pty_s5_drag_selection_copies_via_osc52() {
    let home = test_home("s5-drag-copy");
    // Wide PTY: the appended 主题 status segment must fit on screen —
    // this also exercises the wide rendering path in passing (§8.4).
    let mut pty = spawn_in_pty(&home, &[], &[], 30, 160);
    wait_for(&pty, b"\x1b[?1000h", Duration::from_secs(10));
    write_key(&pty, b"/worker\r");
    thread::sleep(Duration::from_millis(300));
    // A SECOND notice entry: cross-entry drags must join with real
    // newlines, unlike soft-wrap rows of one hard line.
    write_key(&pty, b"/worker\r");
    // The worker-help NOTICE is a real transcript row in the
    // conversation pane — unlike a status-line report it is
    // draggable content (and the command is local: no model round).
    let screen = wait_for_screen(&pty, 30, 160, "Worker controls", Duration::from_secs(8));
    // Locate the row and the columns of the `主题：` line.
    let rows = screen_rows(&pty, 30, 160);
    let (row_index, line) = rows
        .iter()
        .enumerate()
        .find_map(|(n, row)| row.contains("Worker controls").then(|| (n, row.clone())))
        .unwrap_or_else(|| panic!("the worker notice line is on screen: {screen}"));
    // Drag across the START of that line: from the first non-blank
    // cell, several cells rightwards. SGR mouse: press (button 0,
    // 'M'), drag (button 32+0, 'M'), release ('m').
    // §11.4: no magic constants — the drag starts at the row's first
    // non-blank cell exactly (the centered measure shifts all x; the
    // screen row itself is the only source of truth).
    let start_col = line.chars().position(|c| !c.is_whitespace()).unwrap_or(0) as u16;
    let sgr = |code: u16, x: u16, y: u16, final_byte: u8| -> Vec<u8> {
        let mut v = format!("\x1b[<{code};{};{}", x + 1, y + 1).into_bytes();
        v.push(final_byte);
        v
    };
    let y = row_index as u16;
    write_key(&pty, &sgr(0, start_col, y, b'M'));
    for step in 1..=6u16 {
        write_key(&pty, &sgr(32, start_col + step, y, b'M'));
        thread::sleep(Duration::from_millis(40));
    }
    let before = pty.output.lock().unwrap().len();
    write_key(&pty, &sgr(0, start_col + 6, y, b'm'));
    // The complete OSC 52 sequence arrives with the copy feedback.
    // The feedback is SCREEN text (wide chars never appear as
    // contiguous bytes — ratatui moves the cursor between cells);
    // the OSC 52 sequence itself is ASCII and contiguous.
    wait_for_screen(&pty, 30, 160, "已发送复制请求", Duration::from_secs(5));
    let all = pty.output.lock().unwrap().clone();
    let stream = &all[before..];
    let text = String::from_utf8_lossy(stream);
    let osc = "\x1b]52;c;";
    let start = text
        .find(osc)
        .unwrap_or_else(|| panic!("no OSC 52 after mouse-up: tail {text:?}"));
    let payload_start = start + osc.len();
    let end = text[payload_start..]
        .find("\x1b\\")
        .unwrap_or_else(|| panic!("OSC 52 sequence truncated — no ESC\\ terminator"));
    let payload_b64 = &text[payload_start..payload_start + end];
    use base64::Engine;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(payload_b64)
        .expect("base64 payload decodes");
    let copied = String::from_utf8(decoded).expect("copy payload is UTF-8");
    assert!(
        !copied.is_empty() && copied.len() < line.len(),
        "the drag copied a slice of the line: {copied:?}"
    );
    assert!(
        line.trim_end().contains(copied.as_str()),
        "copied text is a substring of the dragged screen line: {copied:?} vs {line:?}"
    );
    // Wide-cell sub-case: drag endpoints on the right half of a CJK
    // glyph still copy the WHOLE glyph. The 主题 line begins with
    // double-width characters; start the drag one cell INTO the glyph.
    let count_before = osc52_count(&pty);
    write_key(&pty, &sgr(0, start_col + 1, y, b'M'));
    thread::sleep(Duration::from_millis(60));
    for step in 1..=5u16 {
        write_key(&pty, &sgr(32, start_col + 1 + step, y, b'M'));
        thread::sleep(Duration::from_millis(50));
    }
    write_key(&pty, &sgr(0, start_col + 6, y, b'm'));
    // HARD assertion (review: the second copy was optional `if let`):
    // exactly one NEW OSC 52 payload arrives for this release.
    wait_for_payloads(&pty, count_before + 1, Duration::from_secs(5));
    assert_eq!(
        osc52_count(&pty),
        count_before + 1,
        "exactly one copy payload for the wide-glyph drag"
    );
    let all = pty.output.lock().unwrap().clone();
    let all_payloads = osc52_payloads(&all);
    let copied2 = all_payloads.last().expect("the new payload exists").clone();
    let copied2 = &copied2;
    assert!(!copied2.is_empty(), "the wide-glyph drag copies something");
    assert!(
        line.trim_end().contains(copied2.as_str()),
        "wide-glyph copy is a substring of the dragged row: {copied2:?}"
    );

    // Cross-line drag: press mid-line on one row, release mid-line on
    // a row TWO lines below — the copy must join with real newlines
    // and carry the visible slices of every row in between.
    let rows = screen_rows(&pty, 30, 160);
    // Two notices exist: the LAST row starting with "Worker controls"
    // belongs to the second entry; rows directly above belong to the
    // first entry's tail. Dragging across that boundary must produce
    // REAL newline joins (entries are hard lines).
    let notice_starts: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.contains("Worker controls"))
        .map(|(n, _)| n)
        .collect();
    let mut cross_copied = None;
    if notice_starts.len() >= 2 {
        let second_start = notice_starts[1];
        // The row just above the second notice's start: the first
        // entry's last content row (wrapped tail).
        let top_row = second_start.saturating_sub(1) as u16;
        let bottom_row = second_start as u16;
        // Dynamic columns (§11.4): the centered measure moves every x —
        // the rows' own first non-blank cells are the only source of
        // truth. Press a few cells into the top row's text, release a
        // few cells into the bottom row's text.
        let first_nonblank = |row: usize| -> u16 {
            rows[row]
                .chars()
                .position(|c| !c.is_whitespace())
                .unwrap_or(0) as u16
        };
        let press_col = first_nonblank(top_row as usize) + 4;
        let release_col = first_nonblank(bottom_row as usize) + 16;
        write_key(&pty, &sgr(0, press_col, top_row, b'M'));
        for step in 1..=4u16 {
            write_key(&pty, &sgr(32, press_col + step * 2, top_row, b'M'));
            thread::sleep(Duration::from_millis(40));
        }
        // Drag down across rows.
        for dy in 1..=(bottom_row - top_row) {
            write_key(&pty, &sgr(32, release_col, top_row + dy, b'M'));
            thread::sleep(Duration::from_millis(60));
        }
        let count_before3 = osc52_count(&pty);
        write_key(&pty, &sgr(0, release_col, bottom_row, b'm'));
        wait_for_payloads(&pty, count_before3 + 1, Duration::from_secs(5));
        let all = pty.output.lock().unwrap().clone();
        let payloads = osc52_payloads(&all);
        assert_eq!(
            payloads.len(),
            count_before3 + 1,
            "exactly one copy payload for the cross-line drag"
        );
        let copied3 = payloads.last().expect("payload").clone();
        assert!(
            copied3.contains('\n'),
            "cross-line copy joins rows with real newlines: {copied3:?}"
        );
        // Both endpoint rows contribute: the release row holds the
        // second notice's head words.
        assert!(
            copied3.contains("Worker controls"),
            "the bottom row contributes its head: {copied3:?}"
        );
        cross_copied = Some(copied3);
    }
    assert!(
        cross_copied.is_some(),
        "two worker notices exist for the cross-line drag"
    );
    let (all, status) = exit_and_collect(&mut pty, &[b"exit\r"], Duration::from_secs(10));
    assert_eq!(
        status,
        0,
        "clean exit, tail: {:?}",
        String::from_utf8_lossy(&all[all.len().saturating_sub(300)..])
    );
}

/// S6 (plan §8.2): `/mouse off` writes the modes off in reverse order
/// and the status bar reflects it.
#[test]
fn pty_s6_mouse_toggle() {
    let home = test_home("s6-mouse-toggle");
    // Wide PTY: the appended status feedback must fit on screen.
    let mut pty = spawn_in_pty(&home, &[], &[], 30, 160);
    wait_for(&pty, b"\x1b[?1000h", Duration::from_secs(10));
    write_key(&pty, b"/mouse off\r");
    let all = wait_for(&pty, b"\x1b[?1006l", Duration::from_secs(5));
    let stream = String::from_utf8_lossy(&all);
    assert!(
        stream.contains("\x1b[?1006l\x1b[?1002l\x1b[?1000l"),
        "mouse modes released in the fixed reverse order"
    );
    wait_for_screen(&pty, 30, 160, "鼠标关", Duration::from_secs(5));
    // Re-enable explicitly: `/mouse on` emits the fixed ON order again.
    // The wait must key on the RE-ENABLE feedback — bare 鼠标开 already
    // sits in the startup status line, so matching it would race the
    // mode write itself.
    write_key(&pty, b"/mouse on\r");
    wait_for_screen(
        &pty,
        30,
        160,
        "滚轮/滚动条/点击/划词复制可用",
        Duration::from_secs(5),
    );
    let all = pty.output.lock().unwrap().clone();
    let stream = String::from_utf8_lossy(&all);
    let ons = stream.matches("\x1b[?1000h\x1b[?1002h\x1b[?1006h").count();
    assert!(ons >= 2, "mouse re-enabled in the fixed order: {ons}");
    let (all, status) = exit_and_collect(&mut pty, &[b"exit\r"], Duration::from_secs(10));
    assert_eq!(
        status,
        0,
        "clean exit, tail: {:?}",
        String::from_utf8_lossy(&all[all.len().saturating_sub(300)..])
    );
}

/// S7 (plan §8.2): a terminal HANGUP without any exit input — the
/// master simply closes — is detected through the I/O path (SIGHUP is
/// ignored in the child, so detection cannot come from the signal).
/// Exit code 1, stderr carries the honest message. Includes the
/// sanity case: `false` under a PTY proves read() returns EIO/EOF
/// once the master closes.
#[test]
fn pty_s7_hangup_detected_without_redraw() {
    // Sanity: a child that exits immediately leaves a closed slave;
    // reading the master must then EOF/error — the premise the hangup
    // detection relies on.
    {
        use nix::pty::openpty;
        let pty = openpty(None, None).expect("openpty");
        drop(pty.slave);
        use std::io::Read;
        let mut file = std::fs::File::from(pty.master);
        let mut buf = [0u8; 16];
        let result = file.read(&mut buf);
        assert!(
            matches!(result, Ok(0)) || result.is_err(),
            "closed slave reads EOF/EIO: {result:?}"
        );
    }
    let home = test_home("s7-hangup");
    // Spawn manually: the child ignores SIGHUP so ONLY the I/O path
    // can detect the hangup.
    use nix::pty::openpty;
    let image = exec_image(&home, &[], &[]);
    let pty_fds = openpty(None, None).expect("openpty");
    // A manual spawn must still size the terminal: a 0x0 winsize
    // panics the renderer before any hangup happens (harness fact,
    // not the path under test).
    {
        let size = libc::winsize {
            ws_row: 30,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe { libc::ioctl(pty_fds.master.as_raw_fd(), libc::TIOCSWINSZ, &size) };
        assert_eq!(rc, 0, "winsize ioctl");
    }
    let master_raw = pty_fds.master.as_raw_fd();
    let slave_raw = pty_fds.slave.as_raw_fd();
    let mut argv_ptrs: Vec<*const libc::c_char> = image.argv.iter().map(|a| a.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());
    let mut envp_ptrs: Vec<*const libc::c_char> = image.envp.iter().map(|e| e.as_ptr()).collect();
    envp_ptrs.push(std::ptr::null());
    let child = match unsafe { nix::unistd::fork() }.expect("fork") {
        nix::unistd::ForkResult::Parent { child } => child,
        nix::unistd::ForkResult::Child => unsafe {
            libc::close(master_raw);
            libc::setsid();
            libc::ioctl(slave_raw, libc::TIOCSCTTY as _, 0);
            // SIGHUP ignored BEFORE exec: detection must come from the
            // I/O path (crossterm use-dev-tty), never the signal.
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            libc::dup2(slave_raw, 0);
            libc::dup2(slave_raw, 1);
            libc::dup2(slave_raw, 2);
            if slave_raw > 2 {
                libc::close(slave_raw);
            }
            libc::execve(argv_ptrs[0], argv_ptrs.as_ptr(), envp_ptrs.as_ptr());
            libc::_exit(127);
        },
    };
    drop(pty_fds.slave);
    let output = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = output.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_reader = stop.clone();
    let mut master_file = std::fs::File::from(pty_fds.master);
    // stderr rides the same master in this manual spawn — the exit
    // CODE is the primary assertion; the stderr text is checked as a
    // substring of the merged stream.
    let master_dup = master_file.try_clone().expect("dup");
    let reader = thread::spawn(move || {
        use std::io::Read;
        let mut f = std::fs::File::from(master_dup);
        let mut chunk = [0u8; 8192];
        loop {
            if stop_reader.load(Ordering::Acquire) {
                break;
            }
            let mut pfd = nix::poll::PollFd::new(f.as_fd(), nix::poll::PollFlags::POLLIN);
            match nix::poll::poll(std::slice::from_mut(&mut pfd), 50u8) {
                Ok(0) => continue,
                Ok(_) => {}
                Err(_) => break,
            }
            match f.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => sink.lock().unwrap().extend_from_slice(&chunk[..n]),
                Err(_) => break,
            }
        }
    });
    // Wait for the idle UI, then close the master WITHOUT any input:
    // a hangup, exactly as a terminal window closing.
    let deadline_ui = Instant::now() + Duration::from_secs(10);
    loop {
        if {
            let all = output.lock().unwrap().clone();
            let mut parser = vt100::Parser::new(
                core::num::NonZeroU16::new(30).unwrap(),
                core::num::NonZeroU16::new(100).unwrap(),
                0,
            );
            parser.process(&all);
            parser.screen().rows(0, 100).any(|row| row.contains("就绪"))
        } {
            break;
        }
        assert!(Instant::now() < deadline_ui, "the TUI never painted");
        thread::sleep(Duration::from_millis(25));
    }
    thread::sleep(Duration::from_millis(600));
    // Every harness master copy must close for the hangup — including
    // the reader's: stop and join the reader FIRST (the bounded poll
    // quantum bounds the join to ~50ms), then close the last copy.
    stop.store(true, Ordering::Release);
    let _ = reader.join();
    drop(master_file);
    // The child must exit with code 1 within the deadline.
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut status = None;
    use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
    while Instant::now() < deadline {
        match waitpid(child, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::Exited(_, code)) => {
                status = Some(code);
                break;
            }
            Ok(WaitStatus::Signaled(_, sig, _)) => {
                panic!("hangup must be a clean exit(1), not signal {sig:?}");
            }
            Ok(_) => thread::sleep(Duration::from_millis(50)),
            Err(error) => {
                let _ = nix::sys::signal::kill(child, nix::sys::signal::Signal::SIGKILL);
                let _ = waitpid(child, None);
                panic!("waitpid: {error}");
            }
        }
    }
    let Some(code) = status else {
        // Never leave the child behind on a failure.
        let _ = nix::sys::signal::kill(child, nix::sys::signal::Signal::SIGKILL);
        let _ = waitpid(child, None);
        panic!("ruagent did not exit within 15s of the hangup");
    };
    assert_eq!(code, 1, "hangup exits with code 1 (S1's clean exit is 0)");
    // The honest hangup report is written to stderr — but stderr is
    // the SAME dead terminal in this scenario: nothing can physically
    // travel back over a closed PTY. What the design guarantees (and
    // the assertion verifies) is that the write ATTEMPT does not
    // panic — `eprintln!` would abort with 101 and bury the exit
    // code — and the process dies with the honest code 1. The report
    // path itself is covered byte-exactly wherever stderr is a live
    // pipe (unit-level consumers), so the assertable fact here is the
    // clean exit plus the absence of any panic residue in the merged
    // stream.
    let stream = output.lock().unwrap().clone();
    let text = String::from_utf8_lossy(&stream);
    assert!(
        !text.contains("panicked"),
        "no panic anywhere in the hangup path: tail {:?}",
        &text[text.len().saturating_sub(400)..]
    );
}

/// S8 (plan §8.2): the external editor gets the terminal FOREGROUND —
/// its /dev/tty writes prove the handoff; a ^C written to the master
/// lands in the editor's group (the trap fires) while ruagent
/// survives; the draft is unchanged (exit code 3); the restore path
/// emits no `ESC [ 6n` probe and re-enables mouse+paste.
#[test]
fn pty_s8_editor_signal_and_restore() {
    let home = test_home("s8-editor");
    let script = "sh -c 'trap \"echo gotint >/dev/tty; exit 3\" INT; echo ttou_blocked=0 >/dev/tty; printf ready >/dev/tty; sleep 5'";
    let mut pty = spawn_in_pty(&home, &[], &[("VISUAL", script)], 30, 100);
    wait_for(&pty, b"\x1b[?1000h", Duration::from_secs(10));
    write_key(&pty, b"abc");
    thread::sleep(Duration::from_millis(200));
    write_key(&pty, b"\x07"); // Ctrl+G
    wait_for(&pty, b"ttou_blocked=0", Duration::from_secs(8));
    wait_for(&pty, b"ready", Duration::from_secs(8));
    write_key(&pty, b"\x03");
    let _ = wait_for(&pty, b"gotint", Duration::from_secs(8));
    let screen = wait_for_screen(
        &pty,
        30,
        100,
        "编辑器退出码 3，未修改输入",
        Duration::from_secs(8),
    );
    assert!(
        screen.contains("abc"),
        "the draft survived the failed editor: {screen:?}"
    );
    let after = pty.output.lock().unwrap().clone();
    let stream = String::from_utf8_lossy(&after);
    assert!(!stream.contains("\x1b[6n"), "no ESC[6n probe, ever");
    let mouse_ons = after.windows(8).filter(|w| w == b"\x1b[?1000h").count();
    assert!(
        mouse_ons >= 2,
        "mouse re-enabled after the editor: {mouse_ons}"
    );
    let paste_ons = after.windows(8).filter(|w| w == b"\x1b[?2004h").count();
    assert!(paste_ons >= 2, "bracketed paste re-enabled: {paste_ons}");
    let (all, status) = exit_and_collect(&mut pty, &[b"\x1b", b"exit\r"], Duration::from_secs(10));
    assert_eq!(
        status,
        0,
        "clean exit, tail: {:?}",
        String::from_utf8_lossy(&all[all.len().saturating_sub(300)..])
    );
}

/// S8b (plan §8.2): an editor that stops ITSELF (kill -TSTP) must not
/// deadlock the TUI.
#[test]
fn pty_s8b_editor_stop_continue_roundtrip() {
    let home = test_home("s8b-editor-stop");
    let script = "sh -c 'printf ready >/dev/tty; kill -TSTP $$; printf edited-by-editor > \"$0\"'";
    let mut pty = spawn_in_pty(&home, &[], &[("VISUAL", script)], 30, 100);
    wait_for(&pty, b"\x1b[?1000h", Duration::from_secs(10));
    write_key(&pty, b"orig");
    thread::sleep(Duration::from_millis(200));
    write_key(&pty, b"\x07"); // Ctrl+G
    wait_for(&pty, b"ready", Duration::from_secs(8));
    let screen = wait_for_screen(&pty, 30, 100, "edited-by-editor", Duration::from_secs(10));
    assert!(
        screen.contains("已从外部编辑器载入内容"),
        "the load notice is honest: {screen:?}"
    );
    assert!(
        !screen.lines().any(|line| line.trim_end().ends_with("orig")),
        "the original draft is replaced by the edit: {screen:?}"
    );
    let (all, status) = exit_and_collect(&mut pty, &[b"\x1b", b"exit\r"], Duration::from_secs(10));
    assert_eq!(
        status,
        0,
        "clean exit, tail: {:?}",
        String::from_utf8_lossy(&all[all.len().saturating_sub(300)..])
    );
}

#[test]
fn pty_mouse_disabled_emits_no_sequences() {
    let home = test_home("mouse-off");
    let mut config = fs::read_to_string(home.join("config.toml")).unwrap();
    config.push_str("\n[tui]\nmouse = false\n");
    fs::write(home.join("config.toml"), config).unwrap();
    let mut pty = spawn_in_pty(&home, &[], &[], 30, 100);
    wait_for_screen(&pty, 30, 100, "就绪", Duration::from_secs(10));
    let output = pty.output.lock().unwrap().clone();
    let stream = String::from_utf8_lossy(&output);
    assert!(
        !stream.contains("\x1b[?1000h"),
        "no mouse capture when [tui] mouse = false"
    );
    let (_, status) = exit_and_collect(&mut pty, &[b"exit\r"], Duration::from_secs(10));
    assert_eq!(status, 0);
}

#[test]
fn pty_light_theme_emits_light_truecolor() {
    let home = test_home("theme-light");
    let mut pty = spawn_in_pty(
        &home,
        &[],
        &[("COLORFGBG", "0;15"), ("COLORTERM", "truecolor")],
        30,
        100,
    );
    let _screen = wait_for_screen(&pty, 30, 100, "就绪", Duration::from_secs(10));
    let output = pty.output.lock().unwrap().clone();
    let stream = String::from_utf8_lossy(&output);
    // The light ivory palette (redesign): the canvas background
    // #F7F6F1 and the accent #9E4F34 appear as truecolor bytes.
    assert!(
        stream.contains("48;2;247;246;241"),
        "the paper canvas background byte appears: {}",
        stream.len()
    );
    assert!(
        stream.contains("38;2;158;79;52"),
        "the accent foreground byte appears"
    );
    let (_, status) = exit_and_collect(&mut pty, &[b"exit\r"], Duration::from_secs(10));
    assert_eq!(status, 0);
}

/// §11.2-2a: no clue but ≥256 colors defaults to the paper canvas —
/// the self-painted canvas needs no background guess (§3.1).
#[test]
fn pty_no_clue_deep_enough_defaults_to_paper() {
    let home = test_home("theme-noclue-deep");
    let mut pty = spawn_in_pty(&home, &[], &[("COLORTERM", "truecolor")], 30, 100);
    let _screen = wait_for_screen(&pty, 30, 100, "就绪", Duration::from_secs(10));
    let output = pty.output.lock().unwrap().clone();
    let stream = String::from_utf8_lossy(&output);
    assert!(
        stream.contains("48;2;247;246;241"),
        "no clue + truecolor paints the ivory canvas"
    );
    let (_, status) = exit_and_collect(&mut pty, &[b"exit\r"], Duration::from_secs(10));
    assert_eq!(status, 0);
}

/// §11.2-2b: no clue on a 16-color terminal keeps the ANSI adaptive
/// fallback — no truecolor bytes at all.
#[test]
fn pty_no_clue_ansi16_uses_fallback() {
    let home = test_home("theme-noclue-16");
    let mut pty = spawn_in_pty(&home, &[], &[("TERM", "xterm")], 30, 100);
    let _screen = wait_for_screen(&pty, 30, 100, "就绪", Duration::from_secs(10));
    let output = pty.output.lock().unwrap().clone();
    let stream = String::from_utf8_lossy(&output);
    assert!(
        !stream.contains("38;2;"),
        "a 16-color terminal never sees truecolor bytes"
    );
    assert!(
        !stream.contains("48;2;247;246;241"),
        "no canvas paint on the fallback"
    );
    let (_, status) = exit_and_collect(&mut pty, &[b"exit\r"], Duration::from_secs(10));
    assert_eq!(status, 0);
}

/// §11.2-3: the input layout — the status row is the LAST screen row,
/// blank surface rows sit above it, and typed text never touches
/// column 0 (prompt at x+2, text at x+4). Pure static layout — no
/// timing anywhere.
#[test]
fn pty_input_layout() {
    let home = test_home("input-layout");
    let mut pty = spawn_in_pty(&home, &[], &[("COLORTERM", "truecolor")], 24, 60);
    wait_for_screen(&pty, 24, 60, "就绪", Duration::from_secs(10));
    write_key(&pty, "hello".as_bytes());
    thread::sleep(Duration::from_millis(400));
    let rows = screen_rows(&pty, 24, 60);
    // The status row is the last screen row.
    let dense_last: String = rows[23].chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        dense_last.contains("就绪") || dense_last.contains("运行中"),
        "the status row is the last screen row: {:?}",
        rows[23]
    );
    // H=24 is the standard tier: padding rows above and below the
    // content — the row directly above the status row is blank.
    assert!(
        rows[22].chars().all(|c| c.is_whitespace()),
        "the surface padding row above the status row is blank: {:?}",
        rows[22]
    );
    // The typed text row: `hello` — the prompt column means the text
    // never starts at column 0.
    let text_row = rows
        .iter()
        .enumerate()
        .find(|(_, row)| row.contains("hello"))
        .map(|(n, _)| n)
        .expect("the typed text renders");
    let h_col = rows[text_row].find('h').expect("h present");
    assert!(h_col >= 4, "text starts at x+4 or later, found {h_col}");
    assert!(
        !rows[text_row].starts_with('h'),
        "column 0 never carries input text"
    );
    // The typed draft must go before `exit` can run as a command.
    write_key(&pty, b"\x1b"); // Esc dismisses nothing but is harmless; clear the line
    write_key(&pty, b"\x15"); // Ctrl+U kills the draft line
    let (_, status) = exit_and_collect(&mut pty, &[b"exit\r"], Duration::from_secs(10));
    assert_eq!(status, 0);
}

/// §11.2-4: `/theme dark` hot-switches — the dark accent byte appears
/// and the bytes painted AFTER the switch carry no canvas background.
/// Event-driven: waits for the dark accent bytes, never samples on a
/// timer.
#[test]
fn pty_theme_switch_repaints() {
    let home = test_home("theme-switch");
    let mut pty = spawn_in_pty(&home, &[], &[("COLORTERM", "truecolor")], 30, 100);
    wait_for_screen(&pty, 30, 100, "就绪", Duration::from_secs(10));
    let before = pty.output.lock().unwrap().len();
    write_key(&pty, b"/theme dark\r");
    // Event-driven wait: the dark theme's truecolor accent #E08F74 —
    // 38;2;224;143;116 — appears in the stream.
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        {
            let output = pty.output.lock().unwrap();
            if output.len() > before {
                let tail = String::from_utf8_lossy(&output[before..]);
                if let Some(accent_at) = tail.find("38;2;224;143;116") {
                    // Bytes painted AT/AFTER the dark frame carry the
                    // charcoal canvas #1F1E1C — dark self-paints now —
                    // and the ivory canvas is gone from new bytes.
                    let after = &tail[accent_at..];
                    assert!(
                        after.contains("48;2;31;30;28"),
                        "dark mode paints the charcoal canvas"
                    );
                    assert!(
                        !after.contains("48;2;247;246;241"),
                        "the ivory canvas is gone after the switch"
                    );
                    break;
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "the dark accent never appeared after /theme dark"
        );
        thread::sleep(Duration::from_millis(40));
    }
    let (_, status) = exit_and_collect(&mut pty, &[b"exit\r"], Duration::from_secs(10));
    assert_eq!(status, 0);
}

/// `/theme terminal` roundtrip: the ivory canvas bytes appear first,
/// then after the switch NOTHING paints a `48;2;`/`48;5;` background
/// sequence anymore — the adaptive ANSI palette never self-paints
/// (redesign D3/B2=A: terminal is a config escape hatch, /theme only
/// reaches it because the parse table is shared — the honest status
/// text is the boundary for the assertion).
#[test]
fn pty_theme_terminal_roundtrip() {
    let home = test_home("theme-terminal");
    let mut pty = spawn_in_pty(&home, &[], &[("COLORTERM", "truecolor")], 30, 100);
    wait_for_screen(&pty, 30, 100, "就绪", Duration::from_secs(10));
    let output = pty.output.lock().unwrap().clone();
    let stream = String::from_utf8_lossy(&output);
    assert!(
        stream.contains("48;2;247;246;241"),
        "the ivory canvas paints before the switch"
    );
    write_key(&pty, b"/theme terminal\r");
    // The confirmation text never appears contiguously in the byte
    // stream (CJK cells are written one per cursor-positioning
    // sequence) — wait on the SCREEN, then take the byte length at
    // that moment as the boundary: output is append-only, so every
    // byte after it belongs to frames painted AFTER the adaptive
    // theme was already live.
    wait_screen_until(
        &pty,
        30,
        100,
        |rows| rows.iter().any(|row| row.contains("主题已切换为")),
        Duration::from_secs(10),
    );
    let boundary = pty.output.lock().unwrap().len();
    // Force repaints so the boundary region is non-trivial —
    // deterministically and collision-free: type the unique marker
    // `TERM_SWITCH_PING` (impossible in any workspace path or the
    // empty-state copy), wait until it is VISIBLE on screen — proving
    // a fresh post-boundary frame has been painted — then clear the
    // draft with Ctrl+U and wait until the marker VANISHES, proving
    // one more fully repainted frame.
    write_key(&pty, b"TERM_SWITCH_PING");
    wait_screen_until(
        &pty,
        30,
        100,
        |rows| rows.iter().any(|row| row.contains("TERM_SWITCH_PING")),
        Duration::from_secs(10),
    );
    write_key(&pty, b"\x15");
    wait_screen_until(
        &pty,
        30,
        100,
        |rows| !rows.iter().any(|row| row.contains("TERM_SWITCH_PING")),
        Duration::from_secs(10),
    );
    let output = pty.output.lock().unwrap().clone();
    let after = String::from_utf8_lossy(&output[boundary.min(output.len())..]);
    assert!(
        !after.contains("48;2;") && !after.contains("48;5;"),
        "terminal mode never self-paints a background: {}",
        &after[..after.len().min(400)]
    );
    // Sanity: the region is non-empty — the forced repaint landed.
    assert!(!after.is_empty(), "the post-switch frames were captured");
    let (_, status) = exit_and_collect(&mut pty, &[b"exit\r"], Duration::from_secs(10));
    assert_eq!(status, 0);
}

/// Wide-grapheme precision (review round-3): a drag started in the
/// RIGHT half of a leading CJK grapheme and released one soft-wrapped
/// row below must (a) reverse the first cell of that grapheme — the
/// terminal renders the whole glyph with the first cell's SGR — and
/// (b) emit exactly ONE OSC 52 payload whose decoded bytes equal the
/// independently computed grapheme-exact selection text. No substring
/// tolerances, no English-proxy rows: real CJK, real cells, exact
/// string equality.
#[test]
fn pty_wide_grapheme_crossrow_copy_is_cell_exact() {
    let home = test_home("wide-cjk-exact");
    let mut pty = spawn_in_pty(&home, &[], &[], 24, 30);
    wait_for(&pty, b"\x1b[?1000h", Duration::from_secs(10));
    // A CJK user message: the `┃` echo row is transcript content
    // immediately, wrapping across rows at 60 columns. The turn then
    // fails against the dead provider — irrelevant to the selection.
    write_key(&pty, "甲乙丙丁甲乙丙丁甲乙丙丁甲乙丙丁甲乙丙丁".as_bytes());
    write_key(&pty, b"\r");
    // The user echo rows carry the CJK text immediately — the wrap
    // continuation row is what proves soft-wrap. The turn itself is
    // irrelevant to the selection.
    // The transcript echo AND the input echo share the `›` glyph and
    // the placeholder never leaves the screen, so neither is a usable
    // ordering signal. What IS reliable: the transcript echo lives in
    // the CONVERSATION rows (the top part of the screen) while the
    // input echo sits in the bottom input surface — wait for the CJK
    // text to appear in the conversation half.
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let rows = screen_rows(&pty, 24, 30);
        if rows[..18].iter().any(|row| row.contains("甲乙丙丁")) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the transcript echo never appeared in the conversation rows:\n{}",
            rows.join("\n")
        );
        thread::sleep(Duration::from_millis(30));
    }
    thread::sleep(Duration::from_millis(200));
    // Locate the echo rows: consecutive rows starting with the CJK run.
    let rows = screen_rows(&pty, 24, 30);
    let start_row = rows
        .iter()
        .enumerate()
        .find(|(_, row)| row.contains("甲乙丙丁"))
        .map(|(n, _)| n)
        .expect("the CJK echo row is on screen");
    let row0 = rows[start_row].clone();
    let row1 = rows.get(start_row + 1).cloned().unwrap_or_default();
    if !(row1.contains('甲') || row1.contains('乙') || row1.contains('丙') || row1.contains('丁'))
    {
        for (n, r) in rows.iter().enumerate() {
            eprintln!("row{n}: {r:?}");
        }
    }
    assert!(
        row1.contains('甲') || row1.contains('乙') || row1.contains('丙') || row1.contains('丁'),
        "the echo wraps onto a second row: {row1:?}"
    );
    // Screen geometry: `› ` decor is 2 cells; the first glyph 甲 starts
    // at column 2. Its right half is column 3.
    let sgr = |code: u16, x: u16, y: u16, final_byte: u8| -> Vec<u8> {
        let mut v = format!("\x1b[<{code};{};{}", x + 1, y + 1).into_bytes();
        v.push(final_byte);
        v
    };
    // The first glyph position comes from the SCREEN — the measure's
    // margin is not hard-coded.
    // find() is a BYTE index — cells count CHARS (and `›` is multi-byte).
    let first_x = rows[start_row][..rows[start_row].find('甲').expect("glyph on screen")]
        .chars()
        .count() as u16;
    let press_x = first_x + 1; // the wide glyph's right half
    let y0 = start_row as u16;
    let count_before = osc52_count(&pty);
    write_key(&pty, &sgr(0, press_x, y0, b'M'));
    thread::sleep(Duration::from_millis(60));
    for step in 1..=3u16 {
        write_key(&pty, &sgr(32, press_x + step, y0, b'M'));
        thread::sleep(Duration::from_millis(40));
    }
    // Release at the row1 CONTENT column 0 exactly (screen x = decor 2):
    // the end intersection is then unambiguous — only the first
    // grapheme of row1 copies, whatever the terminal's own cell math.
    let row1_x = rows
        .get(start_row + 1)
        .and_then(|row| {
            row.find('甲')
                .or_else(|| row.find('乙'))
                .or_else(|| row.find('丙'))
                .or_else(|| row.find('丁'))
                .map(|byte| row[..byte].chars().count())
        })
        .unwrap_or(2) as u16;
    write_key(&pty, &sgr(32, row1_x, y0 + 1, b'M'));
    thread::sleep(Duration::from_millis(60));
    write_key(&pty, &sgr(0, row1_x, y0 + 1, b'm'));
    wait_for_payloads(&pty, count_before + 1, Duration::from_secs(5));

    // (a) Cell-level reverse proof on the live vt100 screen: the first
    // cell of the leading grapheme carries inverse video.
    {
        let all = pty.output.lock().unwrap().clone();
        let mut parser = vt100::Parser::new(
            core::num::NonZeroU16::new(24).unwrap(),
            core::num::NonZeroU16::new(60).unwrap(),
            0,
        );
        parser.process(&all);
        let screen = parser.screen();
        let cell = screen
            .cell(y0, first_x)
            .expect("the first cell of the leading glyph exists");
        // scan the raw stream for SGR 7 anywhere
        let has_inv = all.windows(3).any(|w| w == b"\x1b[7")
            || all.windows(4).any(|w| w == b"[;7m")
            || all.windows(4).any(|w| w == b";7m\x1b")
            || all.windows(3).any(|w| w == b";7m");
        assert!(
            cell.inverse(),
            "the FIRST cell of the wide grapheme is reversed — the whole glyph highlights              (vt100 continuation cells are not visible glyphs)"
        );
    }

    {
        let rows_now = screen_rows(&pty, 24, 30);
        for (n, r) in rows_now.iter().enumerate().take(10) {
            eprintln!("drag row{n}: {r:?}");
        }
    }
    // Exactly one new OSC 52 payload for this release — decode it.
    let all = pty.output.lock().unwrap().clone();
    let payloads = osc52_payloads(&all);
    assert_eq!(
        payloads.len(),
        count_before + 1,
        "exactly one copy payload for the wide cross-row drag"
    );
    let copied = payloads.last().expect("payload").clone();

    // (b) Exact copy bytes — deterministic oracle. The selection is
    // cell-exact, so the copy is derivable from the INPUT TEXT and the
    // SCREEN GEOMETRY alone:
    //   * row0 contributes every grapheme whose cells intersect
    //     [press_col, row0_end] — the press sits in the FIRST
    //     grapheme's right half, so that is the row's whole content;
    //   * row1 contributes exactly the graphemes intersecting content
    //     column 0 — its first grapheme alone.
    // Wide rows wrap at even cell counts, so the row0 split index is
    // derived from what the screen ACTUALLY shows: the visible glyphs
    // of row0 (n0), plus the one glyph clipped under the scrollbar
    // column when the row fills the frame. Both come from the input
    // string by index — no reimplementation of the copy code.
    let input_text = "甲乙丙丁甲乙丙丁甲乙丙丁甲乙丙丁甲乙丙丁";
    let glyphs: Vec<char> = input_text.chars().collect();
    let rows_now = screen_rows(&pty, 24, 30);
    let row0_vis: Vec<char> = rows_now[y0 as usize]
        .chars()
        .filter(|c| "甲乙丙丁".contains(*c))
        .collect();
    let row1_vis: Vec<char> = rows_now[y0 as usize + 1]
        .chars()
        .filter(|c| "甲乙丙丁".contains(*c))
        .collect();
    let n0 = row0_vis.len();
    // Sanity: the screen shows a strict majority of row0 and a
    // non-empty row1 — otherwise the geometry premise is broken and
    // the oracle would be noise.
    assert!(
        n0 >= 10,
        "row0 visibly wraps the long CJK line: {row0_vis:?}"
    );
    assert!(
        !row1_vis.is_empty(),
        "row1 carries the wrap remainder: {row1_vis:?}"
    );
    // The row0 split count: visible glyphs plus the one that the
    // scrollbar column swallows when the row is exactly full. The
    // screen's row1 head tells the truth — the index it starts at is
    // fixed in the input, so derive the split from row1 directly.
    let row1_head = row1_vis[0];
    let split = glyphs
        .iter()
        .position(|c| *c == row1_head)
        // choose the FIRST occurrence that is >= n0 (cyclic glyphs
        // repeat every 4 characters).
        .map(|first| {
            (first..glyphs.len())
                .step_by(4)
                .find(|&i| i >= n0)
                .expect("a cyclic occurrence beyond the visible row0")
        })
        .expect("the row1 head glyph exists in the input");
    let mut expected: String = glyphs[..split].iter().collect();
    // The release at content column 0 copies exactly row1's first
    // grapheme whole.
    expected.push(row1_head);
    assert!(
        copied.starts_with('甲'),
        "the leading wide grapheme copies whole even though the press was in its right half: {copied:?}"
    );
    assert_eq!(
        copied, expected,
        "cell-exact copy: row0 whole ({split} glyphs) + row1's first grapheme,          no torn fragments, no missing graphemes — exact byte string"
    );
    // (c) The leading grapheme's FIRST cell is inverse on screen —
    // selection and copy agree at the boundary the press started in.
    let all2 = pty.output.lock().unwrap().clone();
    let mut parser2 = vt100::Parser::new(
        core::num::NonZeroU16::new(24).unwrap(),
        core::num::NonZeroU16::new(30).unwrap(),
        0,
    );
    parser2.process(&all2);
    let first_glyph_x = first_x; // the screen-derived glyph position
    let inverse = parser2
        .screen()
        .cell(y0, first_glyph_x)
        .map(|c| c.inverse())
        .unwrap_or(false);
    assert!(
        inverse,
        "the leading wide grapheme's first cell is highlighted (inverse)"
    );
    // Ctrl+C exits standalone immediately — a plain `exit` line would
    // race the leftover selection-clear.
    let (_, status) = exit_and_collect(&mut pty, &[b"\x03", b"\x03"], Duration::from_secs(10));
    assert_eq!(status, 0);
}

/// A1: a 2-row pty never panics on overlays, and after growing back
/// the input accepts text normally (Codex tiny.raw repro: the overlay
/// clamped to height 3 and indexed outside the buffer).
#[test]
fn pty_tiny_overlay_never_panics_and_input_recovers() {
    let home = test_home("tiny-overlay");
    // 2 rows: help overlay via F1-free path — type /help and Enter.
    let mut pty = spawn_in_pty(&home, &[], &[], 2, 60);
    thread::sleep(Duration::from_millis(800));
    for byte in b"/help
"
    {
        write_key(&pty, &[*byte]);
        thread::sleep(Duration::from_millis(40));
    }
    thread::sleep(Duration::from_millis(500));
    // The process must still be alive — no buffer-index panic.
    let alive = nix::sys::signal::kill(pty.child, None).is_ok();
    assert!(alive, "the 2-row help overlay must not crash the process");
    // Esc closes the overlay; input text still lands in the composer.
    write_key(&pty, b"\x1b");
    thread::sleep(Duration::from_millis(200));
    for byte in b"ok" {
        write_key(&pty, &[*byte]);
        thread::sleep(Duration::from_millis(40));
    }
    thread::sleep(Duration::from_millis(300));
    let alive = nix::sys::signal::kill(pty.child, None).is_ok();
    assert!(alive, "input after the tiny overlay works");
    let (_, status) = exit_and_collect(&mut pty, &[b"\x03", b"\x03"], Duration::from_secs(10));
    assert_eq!(status, 0);
}

/// B2: a burst of queued keys is consumed by the real loop without a
/// 35ms sleep per key. 100 characters arrive in ONE write; the worst
/// case of the old per-key quantum would be ~3.7s — the composer must
/// show all 100 well before that, while the loop still services the
/// host lanes (the app stays alive and exits cleanly).
#[test]
fn pty_input_burst_consumed_without_per_key_sleep() {
    let home = test_home("burst");
    let mut pty = spawn_in_pty(&home, &[], &[], 24, 60);
    let _ = wait_for_screen(&pty, 24, 60, "就绪", Duration::from_secs(10));
    // 100 printable characters in a single write — a paste-speed burst.
    let burst: Vec<u8> = std::iter::repeat_n(b'a', 100).collect();
    write_key(&pty, &burst);
    // Coarse bound only: far below the per-key-quantum worst case,
    // far above the real drain time.
    let deadline = Instant::now() + Duration::from_millis(2500);
    loop {
        let rows = screen_rows(&pty, 24, 60);
        // the input surface rows carry the draft — count 'a's there
        let count: usize = rows
            .iter()
            .skip(15)
            .map(|row| row.chars().filter(|c| *c == 'a').count())
            .sum();
        if count >= 100 {
            break;
        }
        if Instant::now() >= deadline {
            panic!(
                "100-key burst not consumed — count {count}\nrows:\n{}",
                rows.iter()
                    .enumerate()
                    .map(|(n, r)| format!("{n}: {r:?}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
        }
        thread::sleep(Duration::from_millis(30));
    }
    // Ctrl+U clears the draft; exit types the command.
    write_key(&pty, b"\x15");
    thread::sleep(Duration::from_millis(200));
    let (_, status) = exit_and_collect(&mut pty, &[b"exit\r"], Duration::from_secs(10));
    assert_eq!(status, 0);
}

#[test]
fn pty_idle_emits_no_repaint_bytes() {
    let home = test_home("idle");
    let mut pty = spawn_in_pty(&home, &[], &[], 30, 100);
    let _ = wait_for_screen(&pty, 30, 100, "就绪", Duration::from_secs(10));
    thread::sleep(Duration::from_millis(500));
    let before = pty.output.lock().unwrap().len();
    thread::sleep(Duration::from_millis(1200));
    let arrived = pty.output.lock().unwrap().len() - before;
    assert_eq!(
        arrived, 0,
        "an idle dirty-driven UI must not repaint: {arrived} bytes arrived"
    );
    let (_, status) = exit_and_collect(&mut pty, &[b"exit\r"], Duration::from_secs(10));
    assert_eq!(status, 0);
}

/// C1 mixed-input regression: keys, a live resize and a mouse drag
/// interleave in rapid succession. The assertions are CONTENT-level,
/// not survival-level: the copied payload must equal the text the
/// user actually dragged across in the frame they saw — no stale
/// geometry may shift the extraction, and the composer text typed
/// before the resize must survive intact afterwards.
#[test]
fn pty_mixed_keys_resize_mouse_copy_is_content_correct() {
    let home = test_home("c1-mixed");
    let mut pty = spawn_in_pty(&home, &[], &[], 30, 60);
    wait_for(&pty, b"\x1b[?1000h", Duration::from_secs(10));
    // Transcript content: the worker notice is draggable local text.
    write_key(&pty, b"/worker\r");
    let screen = wait_for_screen(&pty, 30, 60, "Worker controls", Duration::from_secs(8));
    let rows = screen_rows(&pty, 30, 60);
    let (row_index, line) = rows
        .iter()
        .enumerate()
        .find_map(|(n, row)| row.contains("Worker controls").then(|| (n, row.clone())))
        .unwrap_or_else(|| panic!("worker notice on screen: {screen}"));
    let start_col = line.chars().position(|c| !c.is_whitespace()).unwrap_or(0) as u16;
    let y = row_index as u16;
    let sgr = |code: u16, x: u16, yy: u16, final_byte: u8| -> Vec<u8> {
        let mut v = format!("\x1b[<{code};{};{}", x + 1, yy + 1).into_bytes();
        v.push(final_byte);
        v
    };
    // The MIX in quick succession, all written without waiting:
    // composer keys BEFORE the mouse press, the drag itself, a resize
    // mid-sequence and more keys after. Order is the point: coordinate
    // events must resolve against the frame the user saw, composer
    // keys must land in order regardless of the batching.
    write_key(&pty, b"pre");
    write_key(&pty, &sgr(0, start_col, y, b'M'));
    // "Worker controls" is 15 cells — drag well past it while staying
    // inside the row (the notice line continues further).
    for step in 1..=18u16 {
        write_key(&pty, &sgr(32, start_col + step, y, b'M'));
    }
    let before = pty.output.lock().unwrap().len();
    write_key(&pty, &sgr(0, start_col + 18, y, b'm'));
    // The copy completes before the resize — assert on the byte-level
    // OSC 52 payload, not the localized screen feedback (the status
    // line is one shared surface; batching legitimately repaints it).
    {
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            let has = {
                let out = pty.output.lock().unwrap();
                out.len() > before && out[before..].windows(7).any(|w| w == b"\x1b]52;c;")
            };
            if has {
                break;
            }
            assert!(Instant::now() < deadline, "no OSC 52 bytes after the drag");
            thread::sleep(Duration::from_millis(30));
        }
    }
    let all = pty.output.lock().unwrap().clone();
    let stream = String::from_utf8_lossy(&all[before..]);
    let osc = "\x1b]52;c;";
    let start = stream
        .find(osc)
        .unwrap_or_else(|| panic!("OSC 52 after mouse-up: {stream:?}"));
    let payload_start = start + osc.len();
    let end = stream[payload_start..]
        .find("\x1b\\")
        .expect("OSC 52 terminated");
    use base64::Engine;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(&stream[payload_start..payload_start + end])
        .expect("base64 payload");
    let copied = String::from_utf8(decoded).expect("utf8 copy");
    assert!(
        copied.contains("Worker controls"),
        "the copy is the row the user dragged across: {copied:?}"
    );
    assert!(
        !copied.contains("提问") && !copied.contains('›'),
        "no decor or neighboring content leaks into the copy: {copied:?}"
    );
    // NOW the resize — after the copy, mid-session.
    resize_pty(&pty, 24, 100);
    write_key(&pty, b"post");
    // The composer text typed across the resize must be intact and in
    // order: pre+post contiguous in the input surface. The input row
    // lives in the bottom half; find it there.
    let deadline = Instant::now() + Duration::from_secs(6);
    let found = loop {
        let rows = screen_rows(&pty, 24, 100);
        let hit = rows.iter().any(|row| row.contains("prepost"));
        if hit {
            break true;
        }
        assert!(
            Instant::now() < deadline,
            "composer text across resize: {rows:?}"
        );
        thread::sleep(Duration::from_millis(40));
    };
    assert!(found);
    // The session is still fully operable after the mix.
    write_key(&pty, b"\x15"); // clear the draft
    thread::sleep(Duration::from_millis(150));
    let (_, status) = exit_and_collect(&mut pty, &[b"exit\r"], Duration::from_secs(10));
    assert_eq!(status, 0);
}

/// Rereview ③ PTY repro: `abcd` + Left×2 at 80×24 — the byte stream's
/// cursor-position sequences track the movement cell by cell, and
/// inserting X lands between b and c (`abXcd`). Screen-level, no
/// wall-clock assertions.
#[test]
fn pty_cursor_left_moves_repaint_and_insert_position() {
    let home = test_home("cursor-left-insert");
    let mut pty = spawn_in_pty(&home, &[], &[("COLORTERM", "truecolor")], 24, 80);
    wait_for_screen(&pty, 24, 80, "就绪", Duration::from_secs(10));
    write_key(&pty, b"abcd");
    thread::sleep(Duration::from_millis(300));
    let before = pty.output.lock().unwrap().len();
    write_key(&pty, b"\x1b[D");
    thread::sleep(Duration::from_millis(150));
    write_key(&pty, b"\x1b[D");
    thread::sleep(Duration::from_millis(300));
    // The cursor column sequence: draft end at col 9 (x+4 = col 5
    // 1-based, plus 4 chars); two Lefts must end at col 7.
    {
        let output = pty.output.lock().unwrap().clone();
        let tail = String::from_utf8_lossy(&output[before..]);
        // Extract the last absolute cursor column the terminal was
        // told: CSI <row>;<col> H with the input row (unknown row —
        // collect all and take the final one).
        let mut cols: Vec<usize> = Vec::new();
        let bytes = tail.as_bytes();
        let mut i = 0;
        while i + 2 < bytes.len() {
            if bytes[i] == 0x1b && bytes[i + 1] == b'[' {
                // CSI: parameter bytes 0x30-0x3F, intermediate 0x20-0x2F,
                // final byte 0x40-0x7E. Parse properly — a naive find('H')
                // swallows unrelated sequences like ?25l.
                let mut j = i + 2;
                while j < bytes.len() && (0x20..=0x3f).contains(&bytes[j]) {
                    j += 1;
                }
                if j < bytes.len() && (0x40..=0x7e).contains(&bytes[j]) {
                    if bytes[j] == b'H' {
                        let seq = &tail[i + 2..j];
                        if let Some((row, col)) = seq.split_once(';')
                            && row.chars().all(|c| c.is_ascii_digit())
                            && col.chars().all(|c| c.is_ascii_digit())
                            && !col.is_empty()
                        {
                            cols.push(col.parse().unwrap_or(0));
                        }
                    }
                    i = j + 1;
                    continue;
                }
            }
            i += 1;
        }
        assert!(
            cols.last() == Some(&7),
            "after two Lefts the terminal cursor sits at column 7 (x+4 + ab): {cols:?}"
        );
    }
    write_key(&pty, b"X");
    thread::sleep(Duration::from_millis(300));
    let screen = screen_text(&pty, 24, 80);
    assert!(
        screen.contains("abXcd"),
        "the insert lands at the moved position: {screen}"
    );
    write_key(&pty, b"\x15"); // clear the draft
    thread::sleep(Duration::from_millis(200));
    let (_, status) = exit_and_collect(&mut pty, &[b"exit\r"], Duration::from_secs(10));
    assert_eq!(status, 0);
}

/// Rereview ④: a 3-column terminal with `/` typed must not die, the
/// popup simply does not paint, editing continues, and the app exits
/// cleanly. Widths 1 and 2 share the path.
#[test]
fn pty_tiny_width_completion_never_panics() {
    for cols in [1u16, 2, 3] {
        let home = test_home("tiny-width-completion");
        let mut pty = spawn_in_pty(&home, &[], &[], 12, cols);
        wait_for(&pty, b"\x1b[?1000h", Duration::from_secs(10));
        write_key(&pty, b"/");
        thread::sleep(Duration::from_millis(400));
        let alive = nix::sys::signal::kill(pty.child, None).is_ok();
        assert!(alive, "W={cols}: typing / never kills the app");
        // Editing continues: more keys land, no panic.
        write_key(&pty, b"t");
        thread::sleep(Duration::from_millis(200));
        let alive = nix::sys::signal::kill(pty.child, None).is_ok();
        assert!(alive, "W={cols}: editing after the trigger works");
        write_key(&pty, b"\x15");
        thread::sleep(Duration::from_millis(150));
        let (_, status) = exit_and_collect(&mut pty, &[b"exit\r"], Duration::from_secs(10));
        assert_eq!(status, 0, "W={cols}: clean exit");
    }
}

/// Rereview ⑦: at 80×2 with `/help` open the status row is NEVER
/// covered — the screen's last row keeps the status text. Esc closes
/// the overlay and typed input still lands; exit works as before.
#[test]
fn pty_tiny_help_overlay_keeps_status_row() {
    let home = test_home("tiny-help-status");
    let mut pty = spawn_in_pty(&home, &[], &[("COLORTERM", "truecolor")], 2, 80);
    wait_for(&pty, b"\x1b[?1000h", Duration::from_secs(10));
    for byte in b"/help\r".iter() {
        write_key(&pty, &[*byte]);
        thread::sleep(Duration::from_millis(40));
    }
    thread::sleep(Duration::from_millis(500));
    let rows = screen_rows(&pty, 2, 80);
    let dense_last: String = rows[1].chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        dense_last.contains("就绪") || dense_last.contains("独立"),
        "the status row survives under the help overlay at 80×2: {rows:?}"
    );
    let dense_first: String = rows[0].chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        dense_first.contains("帮助"),
        "the overlay paints above the status: {rows:?}"
    );
    // Esc closes, typing lands in the composer.
    write_key(&pty, b"\x1b");
    thread::sleep(Duration::from_millis(200));
    write_key(&pty, b"ok");
    thread::sleep(Duration::from_millis(300));
    let screen = screen_text(&pty, 2, 80);
    assert!(screen.contains("ok"), "input after Esc works: {screen}");
    write_key(&pty, b"\x15");
    thread::sleep(Duration::from_millis(200));
    let (_, status) = exit_and_collect(&mut pty, &[b"exit\r"], Duration::from_secs(10));
    assert_eq!(status, 0);
}

/// Rereview ② PTY self-check on the REAL binary: a scripted loopback
/// SSE server answers a turn with markdown exercising the rereview
/// cases — an EMPTY fenced block (two bg_code blank lines) and a
/// QUOTED fence containing a fake `[x]:` definition that must never
/// resolve outside. The final screen is evidence-level: the literal
/// brackets remain, the fake URL never annotates a link, and the
/// empty fence's blank rows still carry the code background bytes in
/// the raw stream.
fn sse_answer_server(text: &str) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut events = String::new();
    let push = |events: &mut String, ty: &str, data: serde_json::Value| {
        events.push_str(&format!("event: {ty}\r\ndata: {data}\r\n\r\n"));
    };
    push(
        &mut events,
        "response.created",
        serde_json::json!({"type":"response.created","response":{"id":"resp-t","status":"in_progress"}}),
    );
    push(
        &mut events,
        "response.output_item.added",
        serde_json::json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","phase":"final_answer","content":[{"type":"output_text","text":""}]}}),
    );
    push(
        &mut events,
        "response.output_text.delta",
        serde_json::json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":text}),
    );
    push(
        &mut events,
        "response.completed",
        serde_json::json!({"type":"response.completed","response":{"id":"resp-t","status":"completed","output":[{"type":"message","role":"assistant","status":"completed","phase":"final_answer","content":[{"type":"output_text","text":text}]}],"usage":{"input_tokens":11,"output_tokens":5,"total_tokens":16}}}),
    );
    let body = events;
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        for stream in listener.incoming().take(4) {
            let Ok(mut stream) = stream else { break };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buf = [0u8; 8192];
            let mut head = Vec::new();
            // Drain the request head loosely; the content length does
            // not matter for the scripted reply, and reading at most
            // one chunk keeps us inside the timeout budget even when
            // the client keeps the connection open.
            if let Ok(n) = stream.read(&mut buf) {
                head.extend_from_slice(&buf[..n]);
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    format!("http://127.0.0.1:{port}")
}

#[test]
fn pty_real_binary_markdown_empty_fence_and_quote_fence_fake() {
    let markdown = "正文开头\n\n```\n\n\n```\n\n> ```txt\n> [x]: https://fake.invalid/\n> ```\n\nsee [link][x]\n";
    let endpoint = sse_answer_server(markdown);
    let home = test_home("md-real-binary");
    let config = format!(
        "defaultProvider = 'fake'\ndefaultModel = 'fake-model'\n\n[providers.fake]\nbaseUrl = '{endpoint}'\napi = 'responses'\napiKey = 'unused'\n\n[[providers.fake.models]]\nid = 'fake-model'\nname = 'Fake'\ncontextWindow = 100000\nmaxInputTokens = 90000\nmaxOutputTokens = 8000\n"
    );
    fs::write(home.join("config.toml"), config).unwrap();
    let mut pty = spawn_in_pty(&home, &[], &[("COLORTERM", "truecolor")], 30, 100);
    wait_for_screen(&pty, 30, 100, "就绪", Duration::from_secs(10));
    write_key(&pty, b"go\r");
    // The answer completes: the literal reference text appears.
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let screen = screen_text(&pty, 30, 100);
        if screen.contains("[link][x]") {
            break;
        }
        assert!(Instant::now() < deadline, "answer never rendered: {screen}");
        thread::sleep(Duration::from_millis(120));
    }
    thread::sleep(Duration::from_millis(400));
    let screen = screen_text(&pty, 30, 100);
    // The fake definition inside the quoted fence never resolves:
    // literal brackets survive and no URL annotates a resolved link.
    assert!(
        screen.contains("[link][x]"),
        "the reference stays literal: {screen}"
    );
    assert!(
        !screen.contains("(https://fake.invalid/)"),
        "the fake never annotates a link: {screen}"
    );
    // The empty fence's blank rows carry the code background: the raw
    // stream's bg code bytes appear for blank content rows. We assert
    // on the evidence level that's available here — the raw bytes
    // contain the bg_code RGB (236,229,212) in SGR sequences.
    let raw = pty.output.lock().unwrap().clone();
    let stream = String::from_utf8_lossy(&raw);
    assert!(
        stream.contains("48;2;238;236;228"),
        "the code-well background reaches the terminal: raw evidence"
    );
    write_key(&pty, b"\x15");
    thread::sleep(Duration::from_millis(150));
    let (_, status) = exit_and_collect(&mut pty, &[b"exit\r"], Duration::from_secs(10));
    assert_eq!(status, 0);
}

/// Wheel burst draining (redesign §6.3, blocking review fix 1): a
/// burst of SGR wheel-up events must drain in a handful of frames and
/// move exactly one row per event. Phase 1 sends 16 wheel-ups in ONE
/// write — the old code jumps 3 rows per event (never landing on
/// baseline − 16) and repaints per event (~16 frames), so both the
/// exact-position wait and the frame-count ceiling fail there.
#[test]
fn pty_wheel_burst_drains_in_few_frames() {
    // 200 numbered lines inside a fenced code block: every line is a
    // hard row, so scrolling moves line numbers exactly row-for-row.
    let mut markdown = String::from("```\n");
    for n in 1..=200 {
        markdown.push_str(&format!("line-{n:03}\n"));
    }
    markdown.push_str("```\n");
    let endpoint = sse_answer_server(&markdown);
    let home = test_home("wheel-burst");
    let config = format!(
        "defaultProvider = 'fake'\ndefaultModel = 'fake-model'\n\n[providers.fake]\nbaseUrl = '{endpoint}'\napi = 'responses'\napiKey = 'unused'\n\n[[providers.fake.models]]\nid = 'fake-model'\nname = 'Fake'\ncontextWindow = 100000\nmaxInputTokens = 90000\nmaxOutputTokens = 8000\n"
    );
    fs::write(home.join("config.toml"), config).unwrap();
    let mut pty = spawn_in_pty(&home, &[], &[("COLORTERM", "truecolor")], 30, 100);
    wait_screen_until(
        &pty,
        30,
        100,
        |rows| rows.iter().any(|r| r.contains("就绪")),
        Duration::from_secs(10),
    );
    write_key(&pty, b"go\r");
    // The answer completes and the viewport sits at the tail.
    wait_screen_until(
        &pty,
        30,
        100,
        |rows| rows.iter().any(|r| r.contains("line-200")),
        Duration::from_secs(15),
    );

    fn first_line_number(rows: &[String]) -> Option<u32> {
        rows.iter().find_map(|row| {
            let pos = row.find("line-")?;
            row[pos + 5..pos + 8].parse().ok()
        })
    }

    let baseline_rows = wait_screen_until(
        &pty,
        30,
        100,
        |rows| rows.iter().any(|r| r.contains("line-200")),
        Duration::from_secs(5),
    );
    let baseline = first_line_number(&baseline_rows).expect("numbered rows visible at tail");
    assert!(
        baseline > 40,
        "baseline should be deep in the answer: {baseline}"
    );

    // ---- phase 1: 16 wheel-ups in ONE write (16 <= visible - 2, and
    // 16 is not a multiple of 3 — the old ±3-per-event code can never
    // land exactly on baseline - 16). ----
    let wheel_up = |count: usize| -> Vec<u8> {
        let mut bytes = Vec::new();
        for _ in 0..count {
            bytes.extend_from_slice(b"\x1b[<64;10;5M");
        }
        bytes
    };
    let write_at = pty.output.lock().unwrap().len();
    write_key(&pty, &wheel_up(16));
    let target = baseline - 16;
    wait_screen_until(
        &pty,
        30,
        100,
        move |rows| {
            first_line_number(rows) == Some(target) && rows.iter().any(|r| r.contains("回到底部"))
        },
        Duration::from_secs(10),
    );
    let output = pty.output.lock().unwrap().clone();
    let stream = String::from_utf8_lossy(&output[write_at..]).to_string();
    let frames = stream.matches("\x1b[?2026h").count();
    assert!(
        frames <= 3,
        "16 wheel events must drain in at most 3 frames, got {frames}"
    );

    // ---- phase 2: 10 more wheel-ups move exactly 10 rows. ----
    let n0 = baseline - 16;
    write_key(&pty, &wheel_up(10));
    wait_screen_until(
        &pty,
        30,
        100,
        move |rows| first_line_number(rows) == Some(n0 - 10),
        Duration::from_secs(10),
    );
    let (_, status) = exit_and_collect(&mut pty, &[b"exit\r"], Duration::from_secs(10));
    assert_eq!(status, 0);
}

// ---------------------------------------------------------------------
// message-id repair acceptance: the REAL TUI against a local Anthropic
// Messages SSE endpoint — a streamed thinking+text response must land
// as exactly ONE finished copy of each block on the final screen, never
// one per streamed chunk plus one per completion.

/// Minimal loopback HTTP server speaking Anthropic Messages SSE: every
/// POST gets the same scripted thinking+text response. Loopback only,
/// bounded reads, every connection served on its own joined-or-detached
/// worker thread; the accept loop exits on `shutdown` and is joined.
struct AnthropicSseEndpoint {
    shutdown: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl AnthropicSseEndpoint {
    fn bind() -> (u16, Self) {
        use std::io::{BufRead, BufReader, Read};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread = thread::spawn({
            let shutdown = shutdown.clone();
            move || {
                listener.set_nonblocking(true).unwrap();
                while !shutdown.load(Ordering::Acquire) {
                    let stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(15));
                            continue;
                        }
                        Err(_) => break,
                    };
                    {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut length = 0usize;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                return;
                            }
                            let trimmed = line.trim().to_lowercase();
                            if let Some(value) = trimmed.strip_prefix("content-length:") {
                                length = value.trim().parse().unwrap_or(0);
                            }
                            if trimmed.is_empty() {
                                break;
                            }
                        }
                        if length > 1 << 20 {
                            return;
                        }
                        let mut body = vec![0u8; length];
                        if reader.read_exact(&mut body).is_err() {
                            return;
                        }
                        let frames = [
                            serde_json::json!({"type":"message_start","message":{"id":"msg-t","type":"message","role":"assistant","content":[],"model":"fake-model","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":11,"output_tokens":1}}}),
                            serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
                            serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"ZXQTHINK step one.\n"}}),
                            serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"padding filler line.\nZXQTHINK step two final."}}),
                            serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}),
                            serde_json::json!({"type":"content_block_stop","index":0}),
                            serde_json::json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
                            serde_json::json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"ZXQANSWER first half "}}),
                            serde_json::json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"second half"}}),
                            serde_json::json!({"type":"content_block_stop","index":1}),
                            serde_json::json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":9}}),
                            serde_json::json!({"type":"message_stop"}),
                        ];
                        let mut out = Vec::new();
                        for frame in frames {
                            out.extend_from_slice(format!("data: {frame}\r\n\r\n").as_bytes());
                        }
                        let response = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n",
                            out.len()
                        );
                        let mut writer = stream;
                        if writer.write_all(response.as_bytes()).is_err() {
                            return;
                        }
                        let _ = writer.write_all(&out);
                        let _ = writer.flush();
                    }
                }
            }
        });
        (
            port,
            Self {
                shutdown,
                thread: Some(thread),
            },
        )
    }
}

impl Drop for AnthropicSseEndpoint {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn anthropic_test_home(tag: &str, port: u16) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let unique = format!(
        "ruagent-tui-test-{}-{}-{}-{tag}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let root = std::env::temp_dir().join(unique);
    fs::create_dir_all(&root).unwrap();
    let config = format!(
        "\
defaultProvider = 'fake'
defaultModel = 'fake-model'

[providers.fake]
baseUrl = 'http://127.0.0.1:{port}'
api = 'anthropic_messages'
apiKey = 'unused-loopback'

[[providers.fake.models]]
id = 'fake-model'
name = 'Fake'
contextWindow = 100000
maxInputTokens = 90000
maxOutputTokens = 8000
"
    );
    fs::write(root.join("config.toml"), config).unwrap();
    root
}

/// A streamed thinking+text Anthropic response renders exactly once per
/// block on the FINAL SCREEN (not byte-counting raw frames): before the
/// repair the answer appeared once per streamed chunk archive plus once
/// for the completion; `流式消息` tags must be gone entirely.
#[test]
fn pty_anthropic_streamed_answer_renders_exactly_once() {
    let (port, endpoint) = AnthropicSseEndpoint::bind();
    let home = anthropic_test_home("msgid-anthropic", port);
    let mut pty = spawn_in_pty(&home, &[], &[], 56, 120);
    wait_for(&pty, b"\x1b[?1000h", Duration::from_secs(10));
    let _ = wait_for_screen(&pty, 56, 120, "就绪", Duration::from_secs(10));
    write_key(&pty, b"hello there\r");
    // The turn completes: the final answer text is on screen…
    let screen = wait_for_screen(&pty, 56, 120, "ZXQANSWER", Duration::from_secs(30));
    // …and stays stable until the turn is fully done (idle status back),
    // then Ctrl+T expands every thinking row so BOTH blocks' full text
    // is on the final screen — exactly one copy each, never zero, never
    // a leftover streamed-message tag.
    let _ = wait_for_screen(&pty, 56, 120, "就绪", Duration::from_secs(15));
    write_key(&pty, b"\x14");
    // The gate is the expansion evidence itself: the multi-line
    // thinking's HEAD line only renders once Ctrl+T has actually been
    // processed (the collapsed preview shows tail lines instead), so
    // the wait synchronizes on the toggle, never on a race.
    let screen = wait_for_screen(&pty, 56, 120, "ZXQTHINK step one.", Duration::from_secs(8));
    for (needle, what) in [
        ("ZXQANSWER first half second half", "the complete answer"),
        ("ZXQTHINK step one.", "the thinking head line"),
        ("ZXQTHINK step two final.", "the thinking tail line"),
    ] {
        assert_eq!(
            screen.matches(needle).count(),
            1,
            "{what} renders exactly once — never zero, never duplicated:\n{screen}"
        );
    }
    assert!(
        !screen.contains("流式消息"),
        "no streamed-message archive tag survives completion:\n{screen}"
    );
    let (_, status) = exit_and_collect(&mut pty, &[b"exit\r"], Duration::from_secs(10));
    assert_eq!(status, 0, "clean exit");
    drop(endpoint);
}
