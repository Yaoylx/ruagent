use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::task::JoinHandle;

type Pending = Arc<Mutex<HashMap<String, oneshot::Sender<Result<Value, RpcError>>>>>;
const MAX_WIRE_BYTES: usize = 16 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 64 * 1024;

/// The `Closed` reason the reader emits only when stdout reached EOF
/// without a read or parse failure; any other reason is an abnormal end.
pub(crate) const ACP_EOF_REASON: &str = "ACP stdout closed";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum RpcError {
    Remote {
        code: i64,
        message: String,
        data: Value,
    },
    Transport {
        message: String,
    },
    Timeout {
        method: String,
    },
}

impl From<String> for RpcError {
    fn from(message: String) -> Self {
        Self::Transport { message }
    }
}
impl From<&str> for RpcError {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}
impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Remote {
                code,
                message,
                data,
            } => write!(f, "ACP error {code}: {message} ({data})"),
            Self::Transport { message } => f.write_str(message),
            Self::Timeout { method } => write!(f, "ACP {method} timed out"),
        }
    }
}
impl std::error::Error for RpcError {}

#[derive(Debug)]
pub(crate) enum AcpEvent {
    Message {
        value: Value,
        _budget: OwnedSemaphorePermit,
    },
    /// The response frame of `request_id`, delivered on the same
    /// ordered channel as notifications when the peer opted into reply
    /// events. Everything already in the channel precedes the reply,
    /// everything later follows it.
    Reply {
        request_id: String,
        result: Result<Value, RpcError>,
        _budget: OwnedSemaphorePermit,
    },
    Closed(String),
}

#[derive(Clone)]
pub(crate) struct RpcPeer {
    writer: Arc<tokio::sync::Mutex<Option<ChildStdin>>>,
    pending: Pending,
    next_id: Arc<AtomicU64>,
    closed: Arc<AtomicBool>,
    reply_boundaries: Arc<AtomicBool>,
}

struct PendingGuard {
    pending: Pending,
    id: String,
}
impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.id);
    }
}

impl RpcPeer {
    pub(crate) async fn send(&self, value: &Value) -> Result<(), String> {
        tokio::time::timeout(Duration::from_secs(5), self.write(value))
            .await
            .map_err(|_| "ACP write timed out".to_owned())?
    }

    async fn write(&self, value: &Value) -> Result<(), String> {
        let mut writer = self.writer.lock().await;
        let writer = writer.as_mut().ok_or("ACP stdin is closed")?;
        let mut bytes = serde_json::to_vec(value).map_err(|error| error.to_string())?;
        if bytes.len() > MAX_WIRE_BYTES {
            return Err("ACP outgoing frame exceeds 16 MiB".into());
        }
        bytes.push(b'\n');
        writer
            .write_all(&bytes)
            .await
            .map_err(|error| format!("ACP write failed: {error}"))?;
        writer
            .flush()
            .await
            .map_err(|error| format!("ACP flush failed: {error}"))
    }

    pub(crate) async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        let id = format!("ruagent-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        self.request_id(&id, method, params, timeout).await
    }

    /// Sends a request whose reply arrives exclusively as an
    /// `AcpEvent::Reply` on the transport's ordered event channel.
    /// Returns the unique wire id the caller matches the reply against.
    /// Requires reply boundaries: the request is never registered in the
    /// oneshot table, so nothing outside the ordered channel can resolve
    /// or drop its result.
    pub(crate) async fn send_request(&self, method: &str, params: Value) -> Result<String, String> {
        if !self.reply_boundaries.load(Ordering::Acquire) {
            return Err("ordered replies require reply boundaries".into());
        }
        if self.closed.load(Ordering::Acquire) {
            return Err("ACP connection is closed".into());
        }
        let id = format!("ruagent-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        self.send(&json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}))
            .await?;
        Ok(id)
    }

    async fn request_id(
        &self,
        id: &str,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        if self.closed.load(Ordering::Acquire) {
            return Err("ACP connection is closed".into());
        }
        let (sender, receiver) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.to_owned(), sender);
        let _guard = PendingGuard {
            pending: self.pending.clone(),
            id: id.to_owned(),
        };
        let exchange = async {
            if self.closed.load(Ordering::Acquire) {
                return Err("ACP connection is closed".into());
            }
            self.send(&json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}))
                .await?;
            receiver
                .await
                .map_err(|_| format!("ACP {method} response disappeared"))?
        };
        tokio::time::timeout(timeout, exchange)
            .await
            .map_err(|_| RpcError::Timeout {
                method: method.into(),
            })?
    }

    pub(crate) async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        self.send(&json!({"jsonrpc":"2.0", "method":method, "params":params}))
            .await
    }

    pub(crate) async fn respond(&self, id: Value, result: Value) -> Result<(), String> {
        self.send(&json!({"jsonrpc":"2.0", "id":id, "result":result}))
            .await
    }

    /// Closes the write side without waiting for the process; the
    /// reader then emits every frame the adapter already wrote plus its
    /// `Closed` event.
    pub(crate) async fn stop_writing(&self) {
        self.writer.lock().await.take();
    }
}

/// The owning task must drain events while requests are in flight. Server requests
/// are delivered as data; the read task never waits for a human response.
pub(crate) struct AcpTransport {
    pub(crate) rpc: RpcPeer,
    pub(crate) events: mpsc::Receiver<AcpEvent>,
    pid: Option<u32>,
    // Shared so the exit wait can run concurrently with the owner
    // draining the event channel.
    child: Arc<tokio::sync::Mutex<Child>>,
    reader: JoinHandle<()>,
    stderr_reader: JoinHandle<()>,
    stderr: Arc<Mutex<Vec<u8>>>,
}

impl AcpTransport {
    pub(crate) fn spawn(
        command: &Path,
        args: &[String],
        cwd: &Path,
        env: &std::collections::BTreeMap<String, String>,
    ) -> Result<Self, String> {
        Self::spawn_with_reply_boundaries(command, args, cwd, env, false)
    }

    /// `spawn`, with reply boundaries enabled atomically before the
    /// reader sees a frame; enabling it afterwards would race the first
    /// response.
    pub(crate) fn spawn_with_reply_boundaries(
        command: &Path,
        args: &[String],
        cwd: &Path,
        env: &std::collections::BTreeMap<String, String>,
        reply_boundaries_enabled: bool,
    ) -> Result<Self, String> {
        let mut command_builder = Command::new(command);
        command_builder
            .args(args)
            .current_dir(cwd)
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command_builder.process_group(0);
        let mut child = command_builder
            .spawn()
            .map_err(|error| format!("cannot start ACP adapter: {error}"))?;
        let stdin = child.stdin.take().ok_or("ACP stdin unavailable")?;
        let stdout = child.stdout.take().ok_or("ACP stdout unavailable")?;
        let mut stderr_pipe = child.stderr.take().ok_or("ACP stderr unavailable")?;
        let stderr = Arc::new(Mutex::new(Vec::<u8>::new()));
        let stderr_buffer = stderr.clone();
        let stderr_reader = tokio::spawn(async move {
            let mut chunk = [0; 4096];
            loop {
                match stderr_pipe.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(size) => {
                        let mut bytes = stderr_buffer
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        bytes.extend_from_slice(&chunk[..size]);
                        let excess = bytes.len().saturating_sub(MAX_STDERR_BYTES);
                        bytes.drain(..excess);
                    }
                }
            }
        });
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let rpc = RpcPeer {
            writer: Arc::new(tokio::sync::Mutex::new(Some(stdin))),
            pending: pending.clone(),
            next_id: Arc::new(AtomicU64::new(1)),
            closed: Arc::new(AtomicBool::new(false)),
            reply_boundaries: Arc::new(AtomicBool::new(reply_boundaries_enabled)),
        };
        let closed = rpc.closed.clone();
        let reply_boundaries = rpc.reply_boundaries.clone();
        let (sender, events) = mpsc::channel(256);
        let event_budget = Arc::new(Semaphore::new(MAX_WIRE_BYTES));
        let reader = tokio::spawn(async move {
            let mut input = BufReader::new(stdout);
            let failure = loop {
                let bytes = match read_frame(&mut input).await {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) => break ACP_EOF_REASON.to_owned(),
                    Err(error) => break error,
                };
                if bytes.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let message: Value = match serde_json::from_slice(&bytes) {
                    Ok(value) => value,
                    Err(error) => break format!("invalid ACP JSON frame: {error}"),
                };
                if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
                    break "invalid ACP JSON-RPC version".into();
                }
                if message.get("method").is_some() {
                    let Ok(budget) = event_budget
                        .clone()
                        .acquire_many_owned(bytes.len().max(1) as u32)
                        .await
                    else {
                        break "ACP event byte budget closed".into();
                    };
                    if sender
                        .send(AcpEvent::Message {
                            value: message,
                            _budget: budget,
                        })
                        .await
                        .is_err()
                    {
                        break "ACP event consumer disconnected".into();
                    }
                } else if let Some(id) = message.get("id").and_then(Value::as_str) {
                    if reply_boundaries.load(Ordering::Acquire) {
                        // Every response frame becomes an ordered reply
                        // event, so a consumer sees it exactly where it
                        // sat on the wire — even a reply whose oneshot
                        // sender was never registered. The channel, not
                        // a side oneshot, is the only way the result
                        // reaches its requester, which keeps a queued
                        // reply deliverable while the process exits.
                        let result = response_result(&message);
                        let Ok(budget) = event_budget
                            .clone()
                            .acquire_many_owned(bytes.len().max(1) as u32)
                            .await
                        else {
                            break "ACP event byte budget closed".into();
                        };
                        if sender
                            .send(AcpEvent::Reply {
                                request_id: id.to_owned(),
                                result,
                                _budget: budget,
                            })
                            .await
                            .is_err()
                        {
                            break "ACP event consumer disconnected".into();
                        }
                    } else {
                        let response = pending
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remove(id);
                        if let Some(response) = response {
                            let _ = response.send(response_result(&message));
                        }
                    }
                }
            };
            closed.store(true, Ordering::Release);
            for (_, sender) in pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .drain()
            {
                let _ = sender.send(Err(failure.clone().into()));
            }
            let _ = sender.send(AcpEvent::Closed(failure)).await;
        });
        let pid = child.id();
        Ok(Self {
            rpc,
            events,
            pid,
            child: Arc::new(tokio::sync::Mutex::new(child)),
            reader,
            stderr_reader,
            stderr,
        })
    }

    pub(crate) fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub(crate) fn stderr_tail(&self) -> String {
        String::from_utf8_lossy(
            &self
                .stderr
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
        .into_owned()
    }

    /// Waits for the adapter to exit after stdin closes, killing the
    /// process group after `grace`. The error reports only the exit
    /// status; stderr is server-controlled text and is not copied.
    /// The future borrows nothing but a shared child handle, so the
    /// caller can keep draining events while it is pending. The reader
    /// is left running: the caller decides when to `stop_readers`.
    pub(crate) fn wait_for_exit(
        &self,
        grace: Duration,
    ) -> impl Future<Output = Result<(), String>> + use<> {
        let child = self.child.clone();
        async move {
            let mut child = child.lock().await;
            let status = match tokio::time::timeout(grace, child.wait()).await {
                Ok(status) => status.map_err(|error| error.to_string())?,
                Err(_) => {
                    #[cfg(unix)]
                    if let Some(pid) = child.id() {
                        unsafe {
                            libc::kill(-(pid as i32), libc::SIGTERM);
                        }
                    }
                    match tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
                        Ok(status) => status.map_err(|error| error.to_string())?,
                        Err(_) => {
                            child.kill().await.map_err(|error| {
                                format!("ACP process could not be stopped: {error}")
                            })?;
                            child.wait().await.map_err(|error| error.to_string())?
                        }
                    }
                }
            };
            if !status.success() {
                return Err(format!(
                    "ACP adapter exited {status}; cleanup is not confirmed"
                ));
            }
            Ok(())
        }
    }

    /// Stops the read side: the stdout reader is aborted and the stderr
    /// reader gets one second to see EOF before it is aborted too.
    pub(crate) async fn stop_readers(&mut self) {
        self.reader.abort();
        if tokio::time::timeout(Duration::from_secs(1), &mut self.stderr_reader)
            .await
            .is_err()
        {
            self.stderr_reader.abort();
        }
    }

    /// `wait_for_exit` after closing stdin, then `stop_readers`.
    pub(crate) async fn close_with_exit(&mut self, grace: Duration) -> Result<(), String> {
        self.rpc.writer.lock().await.take();
        let result = self.wait_for_exit(grace).await;
        self.stop_readers().await;
        result
    }

    /// `close_with_exit` plus the raw stderr tail in the error for
    /// adapters whose diagnostics include it.
    pub(crate) async fn close(&mut self, grace: Duration) -> Result<(), String> {
        match self.close_with_exit(grace).await {
            Ok(()) => Ok(()),
            Err(error) => Err(format!("{error}: {}", self.stderr_tail())),
        }
    }
}

impl Drop for AcpTransport {
    fn drop(&mut self) {
        self.reader.abort();
        self.stderr_reader.abort();
    }
}

/// Test-only forwarder so persistence-layer tests can reproduce the
/// exact value the live response path extracts — including the null
/// of a successful RPC result — instead of reimplementing it.
#[cfg(test)]
pub(crate) fn review_response(message: &Value) -> Value {
    response_result(message).unwrap_or(Value::Null)
}

/// The `result`/`error` payload of an inbound response frame.
fn response_result(message: &Value) -> Result<Value, RpcError> {
    if let Some(error) = message.get("error").filter(|error| !error.is_null()) {
        Err(RpcError::Remote {
            code: error.get("code").and_then(Value::as_i64).unwrap_or(-32603),
            message: error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Unknown ACP error")
                .into(),
            data: error.get("data").cloned().unwrap_or(Value::Null),
        })
    } else {
        Ok(message.get("result").cloned().unwrap_or(Value::Null))
    }
}

async fn read_frame<R: tokio::io::AsyncBufRead + Unpin>(
    input: &mut R,
) -> Result<Option<Vec<u8>>, String> {
    let mut bytes = Vec::new();
    loop {
        let chunk = input
            .fill_buf()
            .await
            .map_err(|error| format!("ACP read failed: {error}"))?;
        if chunk.is_empty() {
            return if bytes.is_empty() {
                Ok(None)
            } else {
                Err("ACP ended within a frame".into())
            };
        }
        let newline = chunk.iter().position(|byte| *byte == b'\n');
        let consumed = newline.map_or(chunk.len(), |position| position + 1);
        if bytes.len() + consumed > MAX_WIRE_BYTES {
            return Err("ACP incoming frame exceeds 16 MiB".into());
        }
        bytes.extend_from_slice(&chunk[..consumed]);
        input.consume(consumed);
        if newline.is_some() {
            return Ok(Some(bytes));
        }
    }
}
