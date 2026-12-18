//! The ONE scripted loopback server both backend test suites share.
//!
//! A single independent service thread executes the script strictly in
//! order — accept, read the request, capture its body, run the optional
//! hook, write the scripted response, close — with every step bounded.
//! The test thread never coordinates with the server beyond a bounded
//! completion signal: no lock is ever held across a join, no thread
//! waits for another thread to acquire a lock it holds, and `join` has
//! a hard timeout after which the test fails with a diagnosis instead
//! of hanging the suite.
//!
//! A connection beyond the scripted count is accepted, drained briefly,
//! and closed without a response. Its existence is recorded in
//! `extra_connections` — negative tests (the failure must NOT retry)
//! assert it is zero, so an implementation that erroneously retries is
//! detected by the assertion itself rather than by a benign timeout.

use std::io::{Read, Write};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Everything the server thread observed when it finished.
pub(crate) struct ServerOutcome {
    /// Request bodies in arrival order, one per scripted connection.
    pub(crate) captured: Vec<Vec<u8>>,
    /// Connections beyond the script: zero means the client never
    /// attempted one more dispatch than scripted.
    pub(crate) extra_connections: usize,
}

pub(crate) type Hook = Box<dyn FnOnce() + Send>;
type ServerHook = Option<Hook>;

pub(crate) struct ScriptedServer {
    endpoint: String,
    done: Option<mpsc::Receiver<std::thread::Result<ServerOutcome>>>,
    /// Join result cache: used only from the test thread (`join` takes
    /// `&mut self`), never shared with the service thread.
    outcome: Option<ServerOutcome>,
}

const IO_TIMEOUT: Duration = Duration::from_secs(10);
/// Accept deadline per scripted connection: generous because 100+
/// parallel loopback tests share one machine, yet still finite — a
/// client that never connects fails the test, it never hangs it.
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(25);
/// How long `join` waits for the service thread before declaring the
/// test broken. Beyond every scripted deadline inside the thread
/// (accept + drain window).
const JOIN_TIMEOUT: Duration = Duration::from_secs(30);

impl ScriptedServer {
    /// `script` maps request ordinals to response bytes: a body starting
    /// with `HTTP/` is already a complete raw HTTP response (error
    /// scripting) and passes through untouched; anything else is framed
    /// as a `text/event-stream` 200.
    pub(crate) fn serve(path: &str, bodies: Vec<String>) -> Self {
        Self::serve_hooked(path, bodies.into_iter().map(|body| (body, None)).collect())
    }

    /// Like `serve`, with an optional hook executed inside the service
    /// thread after the request arrived and before the response bytes
    /// are written — the only way to interleave a real filesystem
    /// condition into the middle of a dispatch without mocking anything.
    pub(crate) fn serve_hooked(path: &str, bodies: Vec<(String, ServerHook)>) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_server(listener, bodies)
            }));
            let _ = tx.send(outcome);
        });
        Self {
            endpoint: format!("http://127.0.0.1:{port}{path}"),
            done: Some(rx),
            outcome: None,
        }
    }

    /// Waits — with a hard timeout — for the service thread to complete
    /// its script, then returns everything it observed. A server thread
    /// that panicked fails the test here with that panic's message; a
    /// thread that did not finish in time means a mutual-wait bug.
    pub(crate) fn join(&mut self) -> ServerOutcome {
        if let Some(cached) = self.outcome.as_ref() {
            return ServerOutcome {
                captured: cached.captured.clone(),
                extra_connections: cached.extra_connections,
            };
        }
        let receiver = self
            .done
            .take()
            .expect("join is only meaningful once per server");
        let outcome = receiver
            .recv_timeout(JOIN_TIMEOUT)
            .unwrap_or_else(|_| {
                panic!(
                    "scripted server did not finish within {JOIN_TIMEOUT:?} — \
                     a mutual wait between test and server threads"
                )
            })
            .unwrap_or_else(|panic| {
                let message = panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_else(|| "unknown panic".to_owned());
                panic!("scripted server thread panicked: {message}");
            });
        self.outcome = Some(ServerOutcome {
            captured: outcome.captured.clone(),
            extra_connections: outcome.extra_connections,
        });
        outcome
    }

    pub(crate) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Convenience for the common test shape: joins (bounded, cached)
    /// and returns the captured request bodies.
    pub(crate) fn captured(&mut self) -> Vec<Vec<u8>> {
        self.join().captured
    }

    /// Convenience: joins and returns the extra-connection count.
    pub(crate) fn extra_connections(&mut self) -> usize {
        self.join().extra_connections
    }
}

/// The service thread body: strictly sequential, every read and write
/// bounded by `IO_TIMEOUT` socket timeouts and a per-connection accept
/// deadline.
/// One bounded `accept`: a single `poll` on the listener file
/// descriptor against an ABSOLUTE deadline, then the blocking accept
/// of the ready connection. No watchdog threads, no guessing at the
/// connection's bytes: every accepted connection is a real client —
/// the server never connects to itself, so nothing needs disarming.
pub(crate) fn accept_deadline(
    listener: &std::net::TcpListener,
    deadline: Instant,
) -> Result<std::net::TcpStream, String> {
    use std::os::fd::AsRawFd;
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err("accept deadline elapsed".to_owned());
    }
    let millis = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
    let mut fd = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let result = unsafe { libc::poll(&mut fd, 1, millis) };
    if result == 0 {
        return Err("accept deadline elapsed".to_owned());
    }
    if result < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            // An interrupted poll retries ONCE against the same
            // absolute deadline — the deadline, not the signal count,
            // decides termination.
            return accept_deadline(listener, deadline);
        }
        return Err(format!("accept poll failed: {error}"));
    }
    listener
        .accept()
        .map(|(stream, _)| stream)
        .map_err(|error| format!("accept failed: {error}"))
}

fn run_server(listener: std::net::TcpListener, bodies: Vec<(String, ServerHook)>) -> ServerOutcome {
    listener.set_nonblocking(false).unwrap();
    let mut captured = Vec::new();
    for (body, hook) in bodies {
        // One accept per scripted response, absolutely deadline-bound:
        // a client that never connects fails the test, it never hangs
        // it. The accepted connection is served as-is — a real client
        // of the model API always writes its request first, and a
        // client that connects and closes early is a genuine failure
        // `serve_one` reports.
        let deadline = Instant::now() + ACCEPT_TIMEOUT;
        let stream = accept_deadline(&listener, deadline).unwrap_or_else(|error| {
            panic!("no client connected within {ACCEPT_TIMEOUT:?} for a scripted response: {error}")
        });
        stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        serve_one(stream, &body, hook, &mut captured);
    }
    // The script is complete. Any further connection can only be an
    // erroneous extra retry: accept, drain briefly, close without a
    // response, count it — EVERY accepted connection counts, including
    // one that closes with zero bytes: the server never connects to
    // itself, so a zero-byte connection is a real client fact, and the
    // sweep window has its own absolute deadline.
    let mut extra_connections = 0;
    let deadline = Instant::now() + Duration::from_millis(500);
    while let Ok(mut stream) = accept_deadline(&listener, deadline) {
        extra_connections += 1;
        // Drain briefly and close without a response: the erroneous
        // retry fails fast instead of hanging.
        stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let mut sink = [0u8; 4096];
        let drained_deadline = Instant::now() + Duration::from_millis(100);
        while Instant::now() < drained_deadline {
            match stream.read(&mut sink) {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        drop(stream);
    }
    ServerOutcome {
        captured,
        extra_connections,
    }
}

pub(crate) fn serve_one(
    mut stream: std::net::TcpStream,
    body: &str,
    hook: ServerHook,
    captured: &mut Vec<Vec<u8>>,
) {
    // Accepted sockets inherit the listener's nonblocking flag on macOS;
    // this server speaks blocking HTTP with hard timeouts.
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
    stream.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
    // Consume the full request — closing a socket with unread request
    // bytes sends RST and the client loses the response.
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let read = stream
            .read(&mut byte)
            .expect("request head read timed out or failed");
        assert!(read != 0, "client closed before finishing the request head");
        head.push(byte[0]);
        assert!(head.len() < 64 * 1024, "unbounded request head");
    }
    let text = String::from_utf8_lossy(&head);
    let content_length: usize = text
        .lines()
        .find_map(|line| {
            line.strip_prefix("content-length: ")
                .or_else(|| line.strip_prefix("Content-Length: "))
                .and_then(|value| value.trim().parse().ok())
        })
        .unwrap_or(0);
    assert!(content_length < 16 * 1024 * 1024, "unbounded request body");
    let mut rest = vec![0u8; content_length];
    stream
        .read_exact(&mut rest)
        .expect("request body read timed out or failed");
    captured.push(rest.clone());
    if let Some(hook) = hook {
        hook();
    }
    let response = if body.starts_with("HTTP/") {
        body.to_owned()
    } else {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    };
    stream
        .write_all(response.as_bytes())
        .expect("response write failed");
    stream.flush().expect("response flush failed");
}
