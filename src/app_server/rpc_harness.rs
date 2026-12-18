//! The client end of an in-process app-server connection: same `Server`,
//! `Connection` and `serve_conn` code as `ruagent app-server --listen stdio`,
//! minus the stdio byte transport. Fixtures write session state with THIS
//! build's `ContextRuntime` and the server must read exactly that shape, so
//! the server can never be a separately built binary: any `target/debug`
//! path may be stale, missing on a clean build, or relocated by a custom
//! target dir, and `CARGO_BIN_EXE` is not set for unit tests.
use super::server::Server;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

pub(super) struct Rpc {
    frames: Option<tokio::sync::mpsc::Sender<super::stdio::Frame>>,
    outbound: tokio::sync::mpsc::Receiver<Vec<u8>>,
    serving: Option<tokio::task::JoinHandle<Vec<String>>>,
    pub(super) seq: u64,
    pub(super) events: Vec<Value>,
}
/// One absolute deadline shared by an entire request: the send plus the
/// wait for the matching reply id. Unrelated notifications never extend
/// it — a flood of events cannot keep a dead server looking alive.
const REQUEST_DEADLINE: Duration = Duration::from_secs(20);
/// Session teardown after EOF is a few disk writes; far below the request
/// deadline, and on expiry the serve task is aborted and reaped.
const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(10);

impl Rpc {
    /// A stdio-transport connection to `server`, served in-process.
    pub(super) fn connect(server: Arc<Server>) -> Self {
        let (frames, serving_frames) = tokio::sync::mpsc::channel(64);
        let (outbound, outbound_rx) = tokio::sync::mpsc::channel(super::stdio::OUTBOUND_CAPACITY);
        let connection = super::connection::Connection::new(
            server,
            super::connection::Transport::Stdio,
            outbound,
        );
        let serving = tokio::spawn(super::connection::serve_conn(connection, serving_frames));
        Rpc {
            frames: Some(frames),
            outbound: outbound_rx,
            serving: Some(serving),
            seq: 0,
            events: vec![],
        }
    }

    pub(super) async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.seq += 1;
        let id = self.seq;
        let line =
            serde_json::to_vec(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
                .map_err(|e| e.to_string())?;
        let deadline = tokio::time::Instant::now() + REQUEST_DEADLINE;
        tokio::time::timeout_at(
            deadline,
            self.frames
                .as_ref()
                .ok_or("app-server connection closed")?
                .send(super::stdio::Frame::Line(line)),
        )
        .await
        .map_err(|_| format!("RPC timeout sending: {method}"))?
        .map_err(|_| "app-server connection closed".to_owned())?;
        loop {
            let line = tokio::time::timeout_at(deadline, self.outbound.recv())
                .await
                .map_err(|_| format!("RPC timeout: {method}"))?
                .ok_or("unexpected EOF")?;
            let value: Value = serde_json::from_slice(&line).map_err(|e| e.to_string())?;
            if value["id"] == id {
                if let Some(error) = value.get("error") {
                    return Err(format!("{method}: {error}"));
                }
                return value
                    .get("result")
                    .cloned()
                    .ok_or_else(|| "missing result".into());
            }
            self.events.push(value);
        }
    }

    /// The params of the next `method` notification `matches` accepts —
    /// taken out of the buffered frames first, then read as frames arrive
    /// under ONE absolute deadline; frames that do not match stay
    /// buffered. A notification that never comes fails at the deadline:
    /// no sleep, no polling, and the caller only ever waits for a
    /// notification its own request causally guarantees.
    pub(super) async fn await_notification(
        &mut self,
        method: &str,
        matches: impl Fn(&Value) -> bool,
    ) -> Result<Value, String> {
        if let Some(index) = self
            .events
            .iter()
            .position(|event| event["method"] == method && matches(&event["params"]))
        {
            return Ok(self.events.remove(index)["params"].take());
        }
        let deadline = tokio::time::Instant::now() + REQUEST_DEADLINE;
        loop {
            let line = tokio::time::timeout_at(deadline, self.outbound.recv())
                .await
                .map_err(|_| format!("notification {method} never arrived"))?
                .ok_or_else(|| format!("connection ended before notification {method}"))?;
            let mut value: Value = serde_json::from_slice(&line).map_err(|e| e.to_string())?;
            if value["method"] == method && matches(&value["params"]) {
                return Ok(value["params"].take());
            }
            self.events.push(value);
        }
    }

    /// EOF: drop the request sender, then the connection joins in-flight
    /// requests and closes every hosted session (the stdio contract), exactly
    /// as when a real client's stdin ends. A teardown that outlives its
    /// deadline aborts the serve task and reaps it before failing, so the
    /// test never detaches a live server into its own runtime.
    pub(super) async fn close_process(&mut self) -> Result<(), String> {
        drop(self.frames.take());
        let mut serving = self
            .serving
            .take()
            .ok_or_else(|| "app-server already closed".to_owned())?;
        match tokio::time::timeout(SHUTDOWN_DEADLINE, &mut serving).await {
            Ok(Ok(failures)) if failures.is_empty() => Ok(()),
            Ok(Ok(failures)) => Err(format!("app-server session close failures: {failures:?}")),
            Ok(Err(error)) => Err(format!("app-server task failed: {error}")),
            Err(_) => {
                serving.abort();
                let _ = serving.await;
                Err("app-server did not finish session teardown after EOF; serve task aborted and reaped".into())
            }
        }
    }
}
