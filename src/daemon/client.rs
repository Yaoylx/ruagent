//! The NDJSON JSON-RPC client the terminal (and CLI one-shots) use to
//! reach the daemon over `daemon.sock` (plan §10.3). Wire `session/event`s
//! become notifications on the inbox channel; replies resolve exactly one
//! waiter each — no waiter is ever left to hit the timeout on a dead link.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use crate::host::HostEvent;
use crate::protocol::PROTOCOL_VERSION;
use crate::tui::rpc_result;

/// The write-time validation of a trust-gated answer, owned by the
/// host side (review round-4 A1/A3): the writer invokes it briefly
/// before `write_all` and never holds it across the blocking write.
/// The host decides what the gate locks — the client only knows the
/// proof shape.
pub(crate) type WriteGate = Arc<dyn Fn(&AnswerStamp) -> bool + Send + Sync>;

/// How a call returns: `request` blocks (used by `initialize` at
/// connect), `call` returns a receiver the caller polls so the UI never
/// blocks (plan §10.3). Every request gets exactly one terminal outcome:
/// a reply, or a single "connection closed" error — no waiter is left
/// to hit the 600s timeout on a dead link.
pub(crate) type Reply = Result<Value, Value>;

/// One queued outbound frame. `stamp` is Some only for trust-gated
/// non-cancel answers: the writer re-validates it immediately before
/// `write_all` — never while holding a lock across the blocking write
/// (review round-4 A2). `report` is Some only for stop frames: the
/// RAII write-outcome reporter — exactly one write conclusion per
/// frame, guaranteed by ownership.
struct Outbound {
    id: u64,
    line: Vec<u8>,
    report: Option<WriteReport>,
    verdict: Option<mpsc::Sender<WriteVerdict>>,
    stamp: Option<AnswerStamp>,
}

/// The terminal outcome of one registered request (M4 §5.1.3): an
/// ordinary call resolves to its reply; a stop receives typed
/// cross-thread facts — the write conclusion can only come from the
/// writer thread, the read conclusion only from the reader or the
/// close settlement, and neither is ever reconstructed from text.
pub(crate) enum Waiter {
    Reply(mpsc::Sender<Reply>),
    Stop(mpsc::Sender<StopEvent>),
}

/// The typed delivery facts of one stop request (M4 §5.1.3).
/// Write-thread conclusions — exactly one per frame, guaranteed by
/// `WriteReport`'s ownership:
///   `Flushed`      — write_all + flush succeeded;
///   `WriteFailed`  — write_all or flush errored (partial bytes are
///                    possible: the outcome is honestly unknown);
///   `NotAttempted` — the frame never started (the queue died with it).
/// Read-side facts — at most one per request:
///   `ServerAccepted`/`ServerRejected` — the server's own word;
///   `ReaderClosed` — the request can never be answered again (EOF,
///   read error, write failure, local shutdown). It says NOTHING about
///   the write: a stop is only judged once both conclusions are in.
#[derive(Debug)]
pub(crate) enum StopEvent {
    Flushed,
    WriteFailed,
    NotAttempted,
    ServerAccepted(Value),
    ServerRejected(Value),
    ReaderClosed,
}

/// The writer-side reporting handle for one stop frame (M4 §5.1.3):
/// `flushed`/`failed` consume it, and if neither ran — the frame died
/// with its queue — `Drop` sends `NotAttempted`. Exactly one write
/// conclusion per frame, by construction.
struct WriteReport(Option<mpsc::Sender<StopEvent>>);

impl WriteReport {
    fn flushed(mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(StopEvent::Flushed);
        }
    }

    fn failed(mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(StopEvent::WriteFailed);
        }
    }
}

impl Drop for WriteReport {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(StopEvent::NotAttempted);
        }
    }
}

/// The only "this request will never be answered" settlement (M4
/// §5.1.3): Reply waiters get the closed error, Stop waiters get
/// `ReaderClosed` — exactly once each, because entries leave the
/// pending table exactly once.
fn settle_on_close(waiter: Waiter) {
    match waiter {
        Waiter::Reply(sender) => {
            let _ = sender.send(Err(closed_error()));
        }
        Waiter::Stop(sender) => {
            let _ = sender.send(StopEvent::ReaderClosed);
        }
    }
}

/// Drains the whole pending table under its lock, then settles every
/// entry outside it — the single close-settlement shape `fail_all`
/// and `shutdown` share.
fn drain_pending_on_close(pending: &Mutex<HashMap<u64, Waiter>>) {
    let waiters: Vec<_> = {
        pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain()
            .map(|(_, waiter)| waiter)
            .collect()
    };
    for waiter in waiters {
        settle_on_close(waiter);
    }
}

/// The writer's verdict for one frame, keyed by the rpc id it carries
/// (review round-4 A4): only the writer ever sends it. `Written` means
/// the bytes were flushed; `Dropped` means validation failed BEFORE a
/// single byte went out — the typed "not sent" proof. A write failure
/// has no verdict at all: the connection's closed error settles every
/// waiter as unknown, which is the honest verdict for partial bytes.
pub(crate) enum WriteVerdict {
    Written,
    Dropped,
}

/// The freshness proof captured at enqueue and re-checked at write
/// time (review round-4 A1/A3): the write generation (odd = frozen,
/// even = trusted), the resync event the UI drained (pointer identity
/// against the host's latest published one), and the question content
/// token (fingerprint + change counter).
pub(crate) struct AnswerStamp {
    pub(crate) generation: u64,
    pub(crate) resync: Option<Arc<HostEvent>>,
    pub(crate) key: TokenKey,
    pub(crate) fingerprint: u64,
    /// The instance identity of the question the user confirmed —
    /// validated against the authoritative token, never re-derived.
    pub(crate) instance: u64,
}

/// Question-token identity: task id, worker generation (uuid text) and
/// request id — the host-side authoritative key a UI answer binds to.
pub(crate) type TokenKey = (String, String, String);

pub(crate) struct DaemonClient {
    /// Kept so `shutdown` can force the socket closed: reader/writer
    /// threads and in-flight waiters all observe one closed fact.
    socket: UnixStream,
    /// Test-only write-thread pauses, PER CLIENT INSTANCE (M4 §5.1.3):
    /// a hook fires at most once, first signals the fact to the test
    /// ("frame taken"/"frame flushed") and then blocks on the test's
    /// one-way release. Scoped to the client so parallel tests can
    /// never consume each other's pauses.
    #[cfg(test)]
    hooks: Arc<Mutex<test_hooks::Table>>,
    /// `None` once `shutdown` ran — dropping it ends the writer's
    /// `recv` wait deterministically (an idle client must not hang on
    /// detach), and `call` fails fast without it.
    writer: Mutex<Option<mpsc::SyncSender<Outbound>>>,
    pending: Arc<Mutex<HashMap<u64, Waiter>>>,
    next_id: AtomicU64,
    closed: Arc<AtomicBool>,
    /// Reader/writer thread handles — joined by `shutdown`.
    threads: Mutex<Vec<std::thread::JoinHandle<()>>>,
    /// The trust mirror the writer sees (review round-4 A1): ODD while
    /// the projection is frozen, EVEN while trusted. Every transition —
    /// freeze, recovery, snapshot install — increments it, so a stamp
    /// taken before any of them can never match again.
    write_generation: Arc<AtomicU64>,
    /// The write gate the writer consults for the write-time re-check;
    /// installed by the host after construction. Invoking it is brief
    /// and never spans the blocking write.
    validator: Arc<Mutex<Option<WriteGate>>>,
}

pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(600);
const OUTBOUND_QUEUE: usize = 256;
const NOTIFY_QUEUE: usize = 256;
/// The writer's idle wake-up: `shutdown` never waits on it longer than
/// one tick plus an in-flight write (the socket shutdown aborts that).
const WRITER_TICK: Duration = Duration::from_millis(50);

pub(crate) fn closed_error() -> Value {
    json!({
        "code": -32000, "message": "与后台的连接已断开，本次操作结果未知",
        "data": {"code": "KERNEL_ERROR"}
    })
}

/// The typed local not-sent fact the writer produces when it drops a
/// trust-gated answer BEFORE the write (review round-4 A4). Only the
/// verdict channel classifies the outcome — this payload is the user
/// message, never a wire signal: a daemon echoing the same code after
/// bytes were written stays Unknown.
pub(crate) fn not_sent_error() -> Value {
    json!({
        "code": -32000, "message": "事件流已变化，回答未发送，恢复后可重试",
        "data": {"code": "ANSWER_NOT_SENT"}
    })
}

/// The typed enqueue refusal for a stop on a LIVE connection whose
/// bounded outbound queue is full (M4 final review blocker 4): the
/// frame provably never entered the pipe at all — a clearer fact than
/// the closed error, which would falsely claim the link is dead. Only
/// ever produced locally, never matched by text.
pub(crate) fn queue_full_error() -> Value {
    json!({
        "code": -32000, "message": "与后台连接的请求队列已满，本次操作未发出，请稍后重试",
        "data": {"code": "QUEUE_FULL"}
    })
}

struct CallOutcome {
    reply: mpsc::Receiver<Reply>,
    id: u64,
}

impl DaemonClient {
    /// The real transport setup on an already-connected UDS: reader and
    /// writer threads, bounded queues, the shared closed fact. Tests use
    /// this exact path — there is no second client implementation.
    pub(crate) fn connect_at(path: &Path) -> Result<(Self, mpsc::Receiver<Value>), String> {
        let stream = UnixStream::connect(path)
            .map_err(|error| format!("连不上后台 {}：{error}", path.display()))?;
        Self::connect_stream(stream)
    }

    /// Wires an open stream to the bounded queues and threads. Any setup
    /// failure drops the pieces that did start — the writer exits when
    /// its sender drops, the reader on EOF — so a half-built client can
    /// never leave a thread parked on a dead stream.
    fn connect_stream(stream: UnixStream) -> Result<(Self, mpsc::Receiver<Value>), String> {
        let reader = stream
            .try_clone()
            .map_err(|error| format!("cannot clone the daemon stream: {error}"))?;
        let writer_stream = stream
            .try_clone()
            .map_err(|error| format!("cannot clone the daemon stream: {error}"))?;
        let (writer, outgoing) = mpsc::sync_channel::<Outbound>(OUTBOUND_QUEUE);
        let (notifications, inbox) = mpsc::sync_channel::<Value>(NOTIFY_QUEUE);
        let pending: Arc<Mutex<HashMap<u64, Waiter>>> = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let threads = Mutex::new(Vec::new());
        let write_generation = Arc::new(AtomicU64::new(0));
        let validator: Arc<Mutex<Option<WriteGate>>> = Arc::new(Mutex::new(None));
        #[cfg(test)]
        let hooks: Arc<Mutex<test_hooks::Table>> =
            Arc::new(Mutex::new(std::collections::HashMap::new()));

        // Fails every waiter exactly once and marks the client closed:
        // the single "connection closed" fact both transport threads and
        // `shutdown` converge on.
        let fail_all = {
            let pending = Arc::clone(&pending);
            let closed = Arc::clone(&closed);
            let notifications = notifications.clone();
            move || {
                // First writer wins: shutdown/EOF/write-failure converge
                // on one closed fact.
                if closed.swap(true, Ordering::Release) {
                    return;
                }
                drain_pending_on_close(&pending);
                // The pump sees the link death as one notification —
                // mutation outcomes stay UNKNOWN, nothing auto-resends.
                let _ = notifications.try_send(json!({
                    "jsonrpc":"2.0",
                    "method":"ruagent/disconnected"
                }));
            }
        };

        // Writer: drains the bounded queue; wakes each WRITER_TICK to
        // honor `closed` even when nothing was queued — shutdown can
        // never wait longer than one tick plus one write. A write
        // failure reports the same closed fact. Trust-gated frames are
        // re-validated immediately BEFORE `write_all` — the generation
        // mirror (odd/even), then briefly under the host state lock the
        // resync ticket pointer and the question token. A failed check
        // drops the frame BEFORE a single byte goes out: the waiter is
        // removed by rpc id and resolved with the typed not-sent fact,
        // the verdict is Dropped. A frame whose check passed may finish
        // writing after a freeze begins — bytes cannot be unwritten —
        // but a frame whose check failed NEVER starts (review round-4 A2).
        {
            let fail_all = fail_all.clone();
            let closed = Arc::clone(&closed);
            let pending_writer = Arc::clone(&pending);
            let mirror = Arc::clone(&write_generation);
            let validator = Arc::clone(&validator);
            #[cfg(test)]
            let writer_hooks = Arc::clone(&hooks);
            let handle = std::thread::Builder::new()
                .name("daemon-writer".into())
                .spawn(move || {
                    let mut stream = writer_stream;
                    loop {
                        if closed.load(Ordering::Acquire) {
                            return;
                        }
                        match outgoing.recv_timeout(WRITER_TICK) {
                            Ok(mut frame) => {
                                frame.line.push(b'\n');
                                if let Some(stamp) = &frame.stamp {
                                    let fresh = stamp.generation == mirror.load(Ordering::Acquire)
                                        && stamp.generation % 2 == 0
                                        && {
                                            let gate = validator
                                                .lock()
                                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                                .clone();
                                            match gate {
                                                None => false,
                                                Some(gate) => gate(stamp),
                                            }
                                        };
                                    if !fresh {
                                        // Dropped BEFORE the write: the
                                        // waiter learns the typed not-sent
                                        // fact — never bytes, never a fake
                                        // server error.
                                        let waiter = pending_writer
                                            .lock()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                                            .remove(&frame.id);
                                        if let Some(Waiter::Reply(waiter)) = waiter {
                                            let _ = waiter.send(Err(not_sent_error()));
                                        } else if waiter.is_some() {
                                            unreachable!("stop 帧不带 stamp");
                                        }
                                        if let Some(verdict) = frame.verdict {
                                            let _ = verdict.send(WriteVerdict::Dropped);
                                        }
                                        continue;
                                    }
                                }
                                #[cfg(test)]
                                if frame.report.is_some() {
                                    test_hooks::fire(&writer_hooks, "before_write");
                                }
                                if stream
                                    .write_all(&frame.line)
                                    .and_then(|()| stream.flush())
                                    .is_err()
                                {
                                    // The write conclusion comes FIRST:
                                    // the stop settles WriteFailed before
                                    // ReaderClosed can reach it, and both
                                    // facts stay typed (M4 §5.1.3).
                                    if let Some(report) = frame.report {
                                        report.failed();
                                    }
                                    // Kill the peer read side too so the
                                    // reader unwinds instead of waiting
                                    // on EOF.
                                    let _ = stream.shutdown(std::net::Shutdown::Both);
                                    fail_all();
                                    return;
                                }
                                if let Some(verdict) = frame.verdict {
                                    let _ = verdict.send(WriteVerdict::Written);
                                }
                                // The write CONFIRMS after the bytes are
                                // flushed — this is the "已发出" fact the
                                // stop semantics key on (plan §5.6).
                                #[cfg(test)]
                                if frame.report.is_some() {
                                    test_hooks::fire(&writer_hooks, "after_flush");
                                }
                                if let Some(report) = frame.report {
                                    report.flushed();
                                }
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => continue,
                            Err(mpsc::RecvTimeoutError::Disconnected) => return,
                        }
                    }
                })
                .map_err(|error| format!("cannot start the daemon writer: {error}"))?;
            threads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(handle);
        }

        // Reader: notifications go to the bounded inbox (overflow is a
        // resync signal, not a silent drop — the pump re-attaches), replies
        // resolve their waiter; ANY exit path fails pending waiters.
        {
            let reader_pending = Arc::clone(&pending);
            let fail_all = fail_all.clone();
            let notifications = notifications.clone();
            let handle = std::thread::Builder::new()
                .name("daemon-reader".into())
                .spawn(move || {
                    // `Some` while a lost-notice could not be queued
                    // either: retried on every subsequent message AND at
                    // exit, so one full queue can never make the loss
                    // itself silent.
                    let mut lost_pending = false;
                    for line in BufReader::new(&reader).split(b'\n') {
                        let Ok(line) = line else { break };
                        if line.is_empty() {
                            continue;
                        }
                        let Ok(mut message) = serde_json::from_slice::<Value>(&line) else {
                            continue;
                        };
                        if message.get("method").is_some() {
                            if lost_pending {
                                lost_pending = notifications
                                    .try_send(json!({
                                        "jsonrpc":"2.0",
                                        "method":"ruagent/notificationsLost"
                                    }))
                                    .is_err();
                            }
                            if !lost_pending && notifications.try_send(message).is_err() {
                                lost_pending = true;
                            }
                            continue;
                        }
                        let waiter = message.get("id").and_then(Value::as_u64).and_then(|id| {
                            reader_pending
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .remove(&id)
                        });
                        if let Some(waiter) = waiter {
                            // Only the waiter we just removed gets the
                            // reply — nothing else can send on it.
                            match waiter {
                                Waiter::Reply(sender) => {
                                    let reply = match message.get_mut("error") {
                                        Some(error) => Err(error.take()),
                                        None => Ok(message
                                            .get_mut("result")
                                            .map(Value::take)
                                            .unwrap_or(Value::Null)),
                                    };
                                    let _ = sender.send(reply);
                                }
                                Waiter::Stop(sender) => {
                                    let event = match message.get_mut("error") {
                                        Some(error) => StopEvent::ServerRejected(error.take()),
                                        None => StopEvent::ServerAccepted(
                                            message
                                                .get_mut("result")
                                                .map(Value::take)
                                                .unwrap_or(Value::Null),
                                        ),
                                    };
                                    let _ = sender.send(event);
                                }
                            }
                        }
                    }
                    if lost_pending {
                        let _ = notifications.try_send(json!({
                            "jsonrpc":"2.0",
                            "method":"ruagent/notificationsLost"
                        }));
                    }
                    // EOF or read error: close the write half too (the
                    // writer's next send/flush fails instead of idling
                    // against a dead peer), then one closed fact.
                    let _ = reader.shutdown(std::net::Shutdown::Both);
                    fail_all();
                })
                .map_err(|error| format!("cannot start the daemon reader: {error}"))?;
            threads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(handle);
        }
        Ok((
            Self {
                socket: stream,
                #[cfg(test)]
                hooks,
                writer: Mutex::new(Some(writer)),
                pending,
                next_id: AtomicU64::new(0),
                closed,
                threads,
                write_generation,
                validator,
            },
            inbox,
        ))
    }

    /// Installs the write gate the writer consults for the write-time
    /// validation of trust-gated answers (review round-4 A1): the host
    /// owns the projection facts behind it; the client never locks the
    /// host state itself.
    pub(crate) fn install_validator(&self, gate: WriteGate) {
        *self
            .validator
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(gate);
    }

    /// The shared write-generation mirror: odd = frozen, even = trusted.
    pub(crate) fn generation_mirror(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.write_generation)
    }

    /// Sends `initialize` (protocol 4, local scope) — the only blocking
    /// call; the session must be established before `run` starts.
    pub(crate) fn initialize(&self, client_info: Value) -> Result<Value, String> {
        let result = rpc_result(self.request(
            "initialize",
            json!({"clientInfo": client_info, "protocolVersion": PROTOCOL_VERSION}),
        ))
        .map_err(|error| error.to_string())?;
        let local = result
            .get("auth")
            .and_then(|auth| auth.get("scope"))
            .and_then(|scope| scope.get("kind"))
            .and_then(Value::as_str)
            == Some("local");
        if !local {
            return Err(format!("后台没有按本机身份应答 initialize：{result}"));
        }
        Ok(result)
    }

    /// Non-blocking call: the reply arrives on the returned receiver.
    /// The waiter is registered BEFORE the write is queued, and a send
    /// failure removes it — exactly-once outcome: only the path that
    /// removed the waiter may send its terminal error.
    pub(crate) fn call(&self, method: &str, params: Value) -> Result<mpsc::Receiver<Reply>, Value> {
        self.call_inner(method, params, None, None, None)
            .map(|outcome| outcome.reply)
    }

    /// A stop call (M4 §5.1.3): the returned receiver carries typed
    /// `StopEvent`s — exactly one write conclusion from the writer
    /// thread (RAII `WriteReport`) and at most one read-side fact
    /// (a server reply or `ReaderClosed` from the close settlement).
    /// Queueing failure returns `Err` directly — the stop never
    /// entered the pipe at all: `closed_error()` when the link is dead
    /// (already closed, close race, dead writer), the typed queue-full
    /// error when a LIVE connection's bounded queue is full.
    pub(crate) fn call_stop(
        &self,
        params: Value,
    ) -> Result<(u64, mpsc::Receiver<StopEvent>), Value> {
        let (events_tx, events_rx) = mpsc::channel();
        self.call_inner("turn/stop", params, Some(events_tx), None, None)
            .map(|outcome| (outcome.id, events_rx))
    }

    /// A trust-gated answer: the write verdict proves written/dropped
    /// per rpc id (review round-4 A4). The stamp is re-validated by the
    /// writer immediately before `write_all`.
    #[allow(clippy::type_complexity)]
    pub(crate) fn call_answer(
        &self,
        method: &str,
        params: Value,
        stamp: AnswerStamp,
    ) -> Result<(mpsc::Receiver<Reply>, mpsc::Receiver<WriteVerdict>, u64), Value> {
        let (verdict_tx, verdict_rx) = mpsc::channel();
        self.call_inner(method, params, None, Some(verdict_tx), Some(stamp))
            .map(|outcome| (outcome.reply, verdict_rx, outcome.id))
    }

    fn call_inner(
        &self,
        method: &str,
        params: Value,
        stop_events: Option<mpsc::Sender<StopEvent>>,
        verdict: Option<mpsc::Sender<WriteVerdict>>,
        stamp: Option<AnswerStamp>,
    ) -> Result<CallOutcome, Value> {
        // A known-dead link refuses new work outright — no reply channel
        // a caller could mistake for an in-flight request.
        if self.closed.load(Ordering::Acquire) {
            return Err(closed_error());
        }
        let (reply, response) = mpsc::channel();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let line = serde_json::to_vec(
            &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        )
        .map_err(|error| {
            json!({"code": -32000, "message": error.to_string(), "data": {"code": "KERNEL_ERROR"}})
        })?;
        /// How the enqueue attempt ended, distinguished by cause (M4
        /// final review blocker 4): the full/closed discrimination is
        /// what `call_stop` reports to its caller.
        enum Enqueue {
            /// The frame sits in the bounded queue.
            Sent,
            /// The re-check after the waiter insert found the link
            /// closed — the write may still be queued, but no reply
            /// can ever arrive, so the request is refused honestly.
            ClosedAfterInsert,
            /// `try_send` failed on a FULL queue — the frame never
            /// entered the pipe and the connection is NOT closed.
            QueueFull,
            /// `try_send` failed because the writer is gone — the link
            /// is dead even if the flag was not observed yet.
            WriterGone,
        }
        // The write goes through the Option guard: a client whose
        // sender was taken (shutdown) refuses new work outright — no
        // reply channel a caller could mistake for an in-flight request.
        let enqueue = {
            let guard = self
                .writer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match guard.as_ref() {
                None => {
                    drop(guard);
                    return Err(closed_error());
                }
                Some(writer) => {
                    let waiter = match &stop_events {
                        Some(sender) => Waiter::Stop(sender.clone()),
                        None => Waiter::Reply(reply.clone()),
                    };
                    self.pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(id, waiter);
                    if self.closed.load(Ordering::Acquire) {
                        Enqueue::ClosedAfterInsert
                    } else {
                        // A failed try_send returns the frame by value;
                        // dropping it here ends its WriteReport — a stop
                        // frame reports exactly its one NotAttempted to
                        // the channel clone, which for a failed stop is
                        // dropped with the caller's receiver anyway.
                        match writer.try_send(Outbound {
                            id,
                            line,
                            report: stop_events
                                .as_ref()
                                .map(|sender| WriteReport(Some(sender.clone()))),
                            verdict,
                            stamp,
                        }) {
                            Ok(()) => Enqueue::Sent,
                            Err(mpsc::TrySendError::Full(_)) => Enqueue::QueueFull,
                            Err(mpsc::TrySendError::Disconnected(_)) => Enqueue::WriterGone,
                        }
                    }
                }
            }
        };
        if matches!(enqueue, Enqueue::Sent) {
            return Ok(CallOutcome {
                reply: response,
                id,
            });
        }
        // Exactly-once: only if WE still own the waiter does this
        // call settle it — if `fail_all`/`shutdown` already drained the
        // table, the single close settlement already went out and a
        // second one would be a duplicate outcome. Either way the
        // entry can never leak: whoever removes it settles it.
        let waiter = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
        if let Some(waiter) = waiter {
            settle_on_close(waiter);
        }
        let error = match enqueue {
            Enqueue::QueueFull => queue_full_error(),
            Enqueue::ClosedAfterInsert | Enqueue::WriterGone => closed_error(),
            Enqueue::Sent => unreachable!("the sent path already returned"),
        };
        if stop_events.is_none() {
            // The reply-call contract (unchanged): the outcome travels
            // on the returned receiver — the settled error above is
            // exactly its one terminal item.
            return Ok(CallOutcome {
                reply: response,
                id,
            });
        }
        // The stop contract (M4 final review blocker 4): a frame that
        // never entered the pipe fails the call itself — no receiver a
        // caller could mistake for an in-flight stop.
        Err(error)
    }

    /// Blocking request used at connect/`initialize` only — the UI paths
    /// go through `call` + polling so a slow daemon can never pin the
    /// terminal (plan §10.3).
    pub(crate) fn request(&self, method: &str, params: Value) -> Reply {
        let response = self.call(method, params)?;
        response.recv_timeout(REQUEST_TIMEOUT).unwrap_or_else(|_| {
            Err(json!({
                "code": -32000, "message": format!("{method} 等待后台回复超时"),
                "data": {"code": "KERNEL_ERROR"}
            }))
        })
    }

    /// Withdraws one pending waiter by rpc id (M4 §5.1.3): the stop
    /// deadline uses it so a request judged unconfirmed cannot be
    /// answered afterwards — entries leave the table exactly once.
    pub(crate) fn remove_pending(&self, id: u64) {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
    }

    /// Explicit detach: marks closed, drops the outbound sender (the
    /// writer's recv wakes on Disconnected within WRITER_TICK), forces
    /// the socket shut (a blocked read/write unwinds now), fails every
    /// parked waiter once, then joins both threads — bounded, never an
    /// idle hang.
    pub(crate) fn shutdown(&self) {
        self.closed.store(true, Ordering::Release);
        self.writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
        drain_pending_on_close(&self.pending);
        let handles: Vec<_> = self
            .threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect();
        for handle in handles {
            let _ = handle.join();
        }
    }
}

impl Drop for DaemonClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// `$RUAGENT_HOME/daemon/daemon.sock`.
pub(crate) fn daemon_socket() -> PathBuf {
    std::env::var_os("RUAGENT_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".ruagent")))
        .unwrap_or_else(|| PathBuf::from(".ruagent"))
        .join("daemon")
        .join("daemon.sock")
}

/// Whether client mode is reachable: the socket must accept, not merely
/// exist — a stale file is not a daemon.
pub(crate) fn daemon_reachable() -> bool {
    daemon_socket().exists() && UnixStream::connect(daemon_socket()).is_ok()
}

/// Test-only write-thread pauses (M4 §5.1.3): each hook is scoped to
/// ONE client instance, fires at most once, first signals the fact to
/// the test ("frame taken"/"frame flushed") and then blocks on the
/// test's one-way release. The test itself only ever waits on facts
/// already emitted — never on a timeout — and the hook never fires
/// unless a test installed it on this very client.
#[cfg(test)]
pub(crate) mod test_hooks {
    use std::sync::mpsc::{self, Receiver, Sender};

    pub(crate) struct HookChannels {
        pub(crate) fact: Sender<()>,
        pub(crate) release: Receiver<()>,
    }

    pub(crate) type Table = std::collections::HashMap<&'static str, HookChannels>;

    /// Installs a hook on this client and hands the test the fact
    /// receiver plus the one-way release sender.
    fn install(client: &super::DaemonClient, name: &'static str) -> (Receiver<()>, Sender<()>) {
        let (fact_tx, fact_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        // A double install is a test bug — the hook table never
        // silently replaces.
        if client
            .hooks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                name,
                HookChannels {
                    fact: fact_tx,
                    release: release_rx,
                },
            )
            .is_some()
        {
            panic!("hook {name} installed twice");
        }
        (fact_rx, release_tx)
    }

    pub(crate) fn install_before_write(client: &super::DaemonClient) -> (Receiver<()>, Sender<()>) {
        install(client, "before_write")
    }

    pub(crate) fn install_after_flush(client: &super::DaemonClient) -> (Receiver<()>, Sender<()>) {
        install(client, "after_flush")
    }

    /// If installed on this client, signal the fact once and park on
    /// the release. `Disconnected` release counts as released — a
    /// panicking test never strands the writer thread. The hook is
    /// consumed by firing: exactly one frame is ever paused.
    pub(crate) fn fire(table: &std::sync::Mutex<Table>, name: &'static str) {
        let taken = table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(name);
        if let Some(channels) = taken {
            let _ = channels.fact.send(());
            let _ = channels.release.recv();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scripted endpoint over the real socket: binds BEFORE the test
    /// connects (a fact, never a startup guess), then reads every
    /// request line and answers it with `{ok: true}` — enough to prove
    /// which frames actually reached the wire.
    fn scripted_endpoint(dir: &Path) -> std::thread::JoinHandle<()> {
        let listener = std::os::unix::net::UnixListener::bind(dir.join("sock"))
            .expect("the fixture socket binds");
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("the client connects");
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut writer = stream;
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                            continue;
                        };
                        let Some(id) = frame.get("id").and_then(Value::as_u64) else {
                            continue;
                        };
                        let mut text = serde_json::to_string(
                            &json!({"jsonrpc":"2.0","id":id,"result":{"ok":true}}),
                        )
                        .unwrap();
                        text.push('\n');
                        if writer.write_all(text.as_bytes()).is_err() {
                            break;
                        }
                    }
                }
            }
        })
    }

    fn endpoint_dir() -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = PathBuf::from(format!(
            "/private/tmp/dc-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// M4 final review blocker 4 — live connection, FULL queue: the
    /// writer is parked on the first stop frame, the 256-slot queue is
    /// filled behind it, and the client is NOT closed. The next
    /// `call_stop` must return `Err` with the typed queue-full payload
    /// — never `Ok` with a receiver — and must leave no entry in the
    /// pending table. Releasing the writer then proves the connection
    /// itself is healthy: every queued stop settles ServerAccepted and
    /// an ordinary call is answered. Everything waits on blocking
    /// `.recv()` of facts the scripted transport and the hooks
    /// guarantee — no sleep, no timeout, no polling.
    #[test]
    fn call_stop_on_live_full_queue_returns_err_and_leaks_nothing() {
        let dir = endpoint_dir();
        let server = scripted_endpoint(&dir);
        let (client, _inbox) = DaemonClient::connect_at(&dir.join("sock")).unwrap();
        let client = Arc::new(client);

        // Frame A: taken by the writer and parked before write_all.
        let (taken, release) = test_hooks::install_before_write(&client);
        let (_id_a, events_a) = client
            .call_stop(json!({"sessionId": "s-1"}))
            .expect("frame A enters the queue");
        taken
            .recv()
            .expect("the writer took frame A — fact, not a guess");

        // Fill every one of the 256 queue slots with live stop frames.
        let mut queued: Vec<(u64, mpsc::Receiver<StopEvent>)> = Vec::new();
        for _ in 0..OUTBOUND_QUEUE {
            let outcome = client
                .call_stop(json!({"sessionId": "s-1"}))
                .expect("a frame within queue capacity still queues");
            queued.push(outcome);
        }
        let pending_before = client
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();

        // The 257th: the connection is alive, the queue is full — the
        // call itself fails with the typed queue-full error.
        let error = match client.call_stop(json!({"sessionId": "s-1"})) {
            Ok(_) => panic!("a full queue must fail the stop outright, never return Ok"),
            Err(error) => error,
        };
        assert_eq!(
            error
                .get("data")
                .and_then(|data| data.get("code"))
                .and_then(Value::as_str),
            Some("QUEUE_FULL"),
            "the typed queue-full error, not the closed error: {error}"
        );
        assert!(
            error
                .get("message")
                .and_then(Value::as_str)
                .is_some_and(|message| message.contains("队列已满")),
            "the message says the queue is full: {error}"
        );
        assert!(
            !client.closed.load(Ordering::Acquire),
            "the connection is NOT closed — queue full is not a close"
        );
        assert_eq!(
            client
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            pending_before,
            "the refused stop leaves no pending entry behind"
        );

        // Release the writer: the live pipe now drains — every queued
        // stop observes its write conclusion AND the server's word,
        // in whichever order the two threads deliver them, and an
        // ordinary call is answered, proving the connection works.
        let _ = release.send(());
        let mut saw_flushed_a = false;
        let mut saw_accepted_a = false;
        for _ in 0..2 {
            match events_a.recv().expect("frame A still settles both facts") {
                StopEvent::Flushed => saw_flushed_a = true,
                StopEvent::ServerAccepted(_) => saw_accepted_a = true,
                other => panic!("frame A on a live pipe: {other:?}"),
            }
        }
        assert!(saw_flushed_a && saw_accepted_a, "flushed AND accepted");
        assert!(
            events_a.try_recv().is_err(),
            "exactly the one write conclusion and the one reply"
        );
        for (index, (_id, events)) in queued.iter().enumerate() {
            let mut saw_accepted = false;
            for _ in 0..2 {
                match events
                    .recv()
                    .expect("every queued stop settles on the live pipe")
                {
                    StopEvent::Flushed => {}
                    StopEvent::ServerAccepted(_) => saw_accepted = true,
                    other => panic!("queued stop {index} on a live pipe: {other:?}"),
                }
            }
            assert!(saw_accepted, "stop {index} got the server's word");
        }
        let reply_rx = client
            .call("kernel/status", json!({}))
            .expect("an ordinary call still queues on the live connection");
        let reply = reply_rx
            .recv()
            .expect("the ordinary call is answered — the connection works");
        assert!(
            reply
                .as_ref()
                .is_ok_and(|result| result.get("ok") == Some(&json!(true))),
            "the live connection answers: {reply:?}"
        );
        assert!(
            client
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "every waiter resolved — nothing leaks"
        );

        client.shutdown();
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// M4 final review blocker 4 — close race: a stop call AFTER the
    /// connection began closing is refused with `Err(closed_error())`
    /// and registers no waiter at all, while the in-flight stop the
    /// shutdown raced against is settled EXACTLY once: one
    /// `ReaderClosed` from the close settlement, one `WriteFailed`
    /// write conclusion, and nothing more. Real transport, real
    /// writer/reader threads; shutdown runs on a derived thread because
    /// it joins the parked writer.
    #[test]
    fn call_stop_during_shutdown_refuses_and_settles_exactly_once() {
        let dir = endpoint_dir();
        // The endpoint answers whatever arrives — but frame A never
        // reaches it, so only the shutdown settles the waiters.
        let server = scripted_endpoint(&dir);
        let (client, _inbox) = DaemonClient::connect_at(&dir.join("sock")).unwrap();
        let client = Arc::new(client);

        // Frame A in flight: the writer is parked inside before_write.
        let (taken, release) = test_hooks::install_before_write(&client);
        let (_id_a, events_a) = client
            .call_stop(json!({"sessionId": "s-1"}))
            .expect("frame A enters the queue");
        taken
            .recv()
            .expect("the writer took frame A — fact, not a guess");
        let pending_in_flight = client
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        assert_eq!(pending_in_flight, 1, "frame A is the one in-flight waiter");

        // shutdown() joins the parked writer — run it off-thread.
        let shutdown_client = Arc::clone(&client);
        let shutdown_thread = std::thread::spawn(move || shutdown_client.shutdown());
        // The close settlement is a fact already emitted before the
        // joins: ReaderClosed for frame A is in the channel NOW.
        assert!(
            matches!(
                events_a
                    .recv()
                    .expect("the close settlement reaches frame A"),
                StopEvent::ReaderClosed
            ),
            "drain_pending_on_close settles frame A before shutdown returns"
        );

        // A stop call in the close window: refused outright, and — the
        // crucial leak check — its id never enters the pending table
        // (the fast-path refusal happens before any registration).
        let error = match client.call_stop(json!({"sessionId": "s-1"})) {
            Ok(_) => panic!("a stop on a closing client must never return Ok"),
            Err(error) => error,
        };
        assert!(
            error
                .get("message")
                .and_then(Value::as_str)
                .is_some_and(|message| message.contains("连接已断开")),
            "the closed error, not queue-full: {error}"
        );
        assert!(
            client
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "the refused stop never registered — the table only ever held frame A, already drained"
        );

        // Release the writer and let shutdown finish: frame A's write
        // conclusion arrives exactly once — WriteFailed on the dead
        // socket — and NOTHING else ever lands on its channel.
        let _ = release.send(());
        shutdown_thread
            .join()
            .expect("shutdown completes once the writer is released");
        assert!(
            matches!(
                events_a.recv().expect("the write conclusion is still owed"),
                StopEvent::WriteFailed
            ),
            "the write conclusion is exactly one WriteFailed"
        );
        assert!(
            events_a.try_recv().is_err(),
            "exactly once for the read side, exactly once for the write side — nothing more"
        );

        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// WriteReport RAII (M4 §5.1.3): dropping the report without
    /// either conclusion sends exactly one NotAttempted; consuming it
    /// with flushed() then dropping sends only the one Flushed.
    #[test]
    fn write_report_drop_contract() {
        let (sender, receiver) = mpsc::channel();
        drop(WriteReport(Some(sender)));
        assert!(
            matches!(receiver.try_recv(), Ok(StopEvent::NotAttempted)),
            "an unconsumed report reports NotAttempted exactly once"
        );
        assert!(receiver.try_recv().is_err(), "exactly one event");

        let (sender, receiver) = mpsc::channel();
        let report = WriteReport(Some(sender));
        report.flushed();
        assert!(matches!(receiver.try_recv(), Ok(StopEvent::Flushed)));
        assert!(
            receiver.try_recv().is_err(),
            "flushed() consumed the report — Drop adds nothing"
        );

        let (sender, receiver) = mpsc::channel();
        let report = WriteReport(Some(sender));
        report.failed();
        assert!(matches!(receiver.try_recv(), Ok(StopEvent::WriteFailed)));
        assert!(receiver.try_recv().is_err(), "exactly one conclusion");
    }

    /// Close settlement (M4 §5.1.3): a mixed pending table — Reply
    /// waiters get the closed error, Stop waiters get ReaderClosed,
    /// each exactly once; a second drain sends nothing at all.
    #[test]
    fn drain_pending_on_close_settles_each_waiter_once() {
        let pending: Mutex<HashMap<u64, Waiter>> = Mutex::new(HashMap::new());
        let (reply_tx, reply_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel();
        {
            let mut table = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            table.insert(1, Waiter::Reply(reply_tx));
            table.insert(2, Waiter::Stop(stop_tx));
        }
        drain_pending_on_close(&pending);
        assert!(
            matches!(reply_rx.try_recv(), Ok(Err(ref error)) if error.get("message").and_then(Value::as_str).is_some_and(|m| m.contains("连接已断开"))),
            "the reply waiter learns the closed error"
        );
        assert!(
            matches!(stop_rx.try_recv(), Ok(StopEvent::ReaderClosed)),
            "the stop waiter learns ReaderClosed"
        );
        assert!(reply_rx.try_recv().is_err() && stop_rx.try_recv().is_err());
        // A second drain settles nothing — the table is empty.
        drain_pending_on_close(&pending);
        assert!(
            reply_rx.try_recv().is_err() && stop_rx.try_recv().is_err(),
            "no waiter is ever settled twice"
        );
    }
}
