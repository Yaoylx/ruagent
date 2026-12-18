//! One client connection: the `initialize` gate, request dispatch, and one
//! forwarder per attached session (plan §5.5). `Transport` marks how the
//! connection reached the server: `Local` (stdio sidecar, daemon UDS) or
//! `Remote` (daemon loopback WebSocket, only reachable via Tailscale Serve).

use super::handlers::{daemon, notify, sessions, turns, workers};
use super::server::Server;
use super::stdio::Frame;
use crate::host::SequencedHostEvent;
use crate::protocol::*;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;

/// The listener that accepted the connection fixes the transport; peer
/// addresses are never guessed (plan §3.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Transport {
    /// stdio sidecar: stdin EOF closes every hosted session (legacy contract).
    Stdio,
    /// Daemon Unix socket: same trust level as stdio.
    Local,
    /// Daemon loopback WebSocket: device-token authentication, method
    /// whitelist, grant scopes and field-level projections.
    Remote,
}

/// Authenticated identity of a connection.
#[derive(Clone, Debug)]
pub(crate) enum Auth {
    Local,
    Remote { device_id: String },
}

/// A subscription to start forwarding once the response that created it is
/// queued, so the client reads the snapshot before any later event.
pub(crate) struct Attach {
    pub(crate) session_id: String,
    pub(crate) run_id: String,
    pub(crate) epoch: uuid::Uuid,
    pub(crate) receiver: broadcast::Receiver<SequencedHostEvent>,
    /// The live-op ticket that made the attach admissible; released once the
    /// forwarder is registered (plan §9.3 `begin_attach`).
    pub(crate) ticket: Option<crate::host::HostTicket>,
    /// Dream sessions only (§3.2): this subscription's own frontend
    /// guard, moved INTO the forwarding task. The guard outlives the
    /// task exactly as long as the task runs — Lagged exits, aborts,
    /// detach and disconnects all release it with the task, never
    /// sooner and never later.
    pub(crate) frontend: Option<crate::worker::runtime::FrontendGuard>,
}

pub(crate) type Reply = Result<(Value, Option<Attach>), RpcError>;

pub(crate) struct Connection {
    pub(crate) server: Arc<Server>,
    pub(crate) transport: Transport,
    pub(crate) id: u64,
    outbound: mpsc::Sender<Vec<u8>>,
    initialized: AtomicBool,
    /// Set when the peer is gone or the connection is revoked; dispatched
    /// work keeps running (daemon-owned), replies and new attachments drop.
    pub(crate) dead: AtomicBool,
    /// Wakes transport reader/writer tasks on `mark_dead` so a revoke or an
    /// outbound overflow closes the socket at once.
    pub(crate) dead_notify: tokio::sync::Notify,
    /// Wakes when `auth` is set: an unauthenticated remote slot is released
    /// the moment initialize succeeds (plan §3.2).
    pub(crate) auth_notify: tokio::sync::Notify,
    /// One-shot hook invoked from `set_auth` (the UNAUTH slot release):
    /// fires inside the setter so no task is needed and a fast
    /// initialize can't miss a notify.
    pub(crate) on_auth_once: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Consecutive failed redeems on this connection; ≥limit kills it
    /// (redeem rate limit, plan §5).
    pub(crate) redeem_failures: AtomicUsize,
    /// Bytes queued outbound but not yet written; overflow drops the
    /// connection, the client resyncs after reconnecting (plan §3.2).
    pending_bytes: AtomicUsize,
    auth: Mutex<Option<Auth>>,
    attachments: Mutex<HashMap<String, JoinHandle<()>>>,
}

/// Outbound byte ceiling per connection; notifications stop when the queue
/// exceeds it (plan §3.2 ≈8 MiB).
const OUTBOUND_BYTE_LIMIT: usize = 8 * 1024 * 1024;
/// In-flight requests an authenticated connection may hold at once.
const INFLIGHT_LIMIT: usize = 64;
/// An unauthenticated remote may hold exactly one in-flight request (the
/// redeem itself); everything else is refused before it can pile up.
const UNAUTH_INFLIGHT_LIMIT: usize = 1;

struct Request {
    id: RequestId,
    method: String,
    params: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMessage {
    jsonrpc: Option<String>,
    #[serde(default)]
    id: Option<RequestId>,
    method: Option<String>,
    #[serde(default)]
    params: Option<Value>,
}

enum Incoming {
    Request(Request),
    /// The protocol has no client notifications; it is reported, not answered
    /// (JSON-RPC 2.0 forbids replying to a notification).
    Notification(String),
}

fn parse_message(bytes: &[u8]) -> Result<Incoming, (Option<RequestId>, RpcError)> {
    let value: Value = serde_json::from_slice(bytes).map_err(|error| {
        (
            None,
            RpcError::new(PARSE_ERROR, format!("invalid JSON: {error}")),
        )
    })?;
    let id = value
        .get("id")
        .and_then(|id| serde_json::from_value::<RequestId>(id.clone()).ok());
    let message: RawMessage = serde_json::from_value(value).map_err(|error| {
        (
            id.clone(),
            RpcError::new(INVALID_REQUEST, format!("invalid request: {error}")),
        )
    })?;
    if message.jsonrpc.as_deref() != Some("2.0") {
        return Err((
            id,
            RpcError::new(INVALID_REQUEST, "jsonrpc must be \"2.0\""),
        ));
    }
    let Some(method) = message.method else {
        return Err((id, RpcError::new(INVALID_REQUEST, "method is required")));
    };
    match message.id {
        Some(id) => Ok(Incoming::Request(Request {
            id,
            method,
            params: message.params,
        })),
        None => Ok(Incoming::Notification(method)),
    }
}

static CONNECTION_SEQ: AtomicUsize = AtomicUsize::new(0);

impl Connection {
    pub(crate) fn new(
        server: Arc<Server>,
        transport: Transport,
        outbound: mpsc::Sender<Vec<u8>>,
    ) -> Arc<Self> {
        let connection = Arc::new(Self {
            server: server.clone(),
            transport,
            id: CONNECTION_SEQ.fetch_add(1, Ordering::Relaxed) as u64,
            outbound,
            initialized: AtomicBool::new(false),
            dead: AtomicBool::new(false),
            dead_notify: tokio::sync::Notify::new(),
            auth_notify: tokio::sync::Notify::new(),
            on_auth_once: Mutex::new(None),
            redeem_failures: AtomicUsize::new(0),
            pending_bytes: AtomicUsize::new(0),
            auth: Mutex::new(if transport == Transport::Remote {
                None
            } else {
                Some(Auth::Local)
            }),
            attachments: Mutex::new(HashMap::new()),
        });
        server.register_connection(&connection);
        connection
    }
}

/// Serves one connection until its input ends or it dies. On `Transport::Stdio`
/// EOF the legacy contract closes every hosted session; on daemon transports
/// EOF only detaches — sessions keep running (plan §9.2).
pub(crate) async fn serve_conn(
    connection: Arc<Connection>,
    mut frames: mpsc::Receiver<Frame>,
) -> Vec<String> {
    let mut requests = tokio::task::JoinSet::new();
    // A dead mark that predates the FIRST frames.poll (kill raced the
    // loop's start) is observed before any frame is handled: the loop
    // must not serve one more request off a dead connection.
    if connection.transport == Transport::Remote && connection.is_dead() {
        connection.server.unregister_connection(connection.id);
        return Vec::new();
    }
    while let Some(frame) = frames.recv().await {
        while let Some(done) = requests.try_join_next() {
            report_join(done);
        }
        // The death check protects REMOTE connections (revoke kills the
        // socket — nothing further may execute). A LOCAL connection's
        // death is a transport artifact (the peer closed after writing;
        // EOF is legitimate): frames already received are valid requests
        // and their admission must not be cancelled by the write side.
        if connection.transport == Transport::Remote && connection.is_dead() {
            break;
        }
        let bytes = match frame {
            Frame::Oversized(length) => {
                let error = RpcError::server(
                    ErrorCode::LimitExceeded,
                    format!("request line of {length} bytes exceeds the message limit"),
                );
                connection.send_error(None, error).await;
                // The limit is one warning frame for an authenticated
                // local client. An unauthenticated remote gets none of
                // the buffer back — its first oversized message kills the
                // socket (plan §3.2: the 16 KiB bound is enforced, not
                // merely reported).
                if connection.transport == Transport::Remote && connection.auth().is_none() {
                    connection.mark_dead();
                }
                continue;
            }
            Frame::Line(bytes) => bytes,
        };
        match parse_message(&bytes) {
            Err((id, error)) => connection.send_error(id, error).await,
            Ok(Incoming::Notification(method)) => {
                eprintln!(
                    "[app-server] ignored client notification `{method}`: the protocol defines none"
                )
            }
            // Handled before the next line is read, so a pipelined request
            // after it is already initialized.
            Ok(Incoming::Request(request)) if request.method == m::Initialize::NAME => {
                connection.initialize(request).await
            }
            Ok(Incoming::Request(request)) => {
                // In-flight bound (plan §3.2): an unauthenticated remote
                // may hold one request — and while its redeem waits for
                // approval that one slot is already taken, so anything
                // else is refused. Authenticated connections get 64. This
                // is THE bound, shared verbatim by every request — the
                // daemon/shutdown admission below checks it as well, so no
                // flood of shutdown frames bypasses the limit.
                let limit = if connection.auth().is_some() {
                    INFLIGHT_LIMIT
                } else {
                    UNAUTH_INFLIGHT_LIMIT
                };
                let held = requests.len()
                    + usize::from(
                        connection
                            .server
                            .daemon()
                            .is_some_and(|daemon| daemon.has_pending_redeem(connection.id)),
                    );
                if held >= limit {
                    connection
                        .send_error(
                            Some(request.id),
                            RpcError::server(
                                ErrorCode::LimitExceeded,
                                "too many in-flight requests",
                            ),
                        )
                        .await;
                    continue;
                }
                // `daemon/shutdown` admission happens HERE, synchronously in
                // the receive loop — never inside a spawned task that EOF
                // teardown can abort before it is even scheduled. Only a
                // fully validated AND params-parsed AND in-flight-checked
                // request produces the trigger, exactly once; the pre-state
                // comes atomically from the server's swap. Reply delivery
                // is best-effort: the drain does not depend on it (EOF
                // after writing is legitimate).
                if request.method == m::DaemonShutdown::NAME {
                    let admitted = connection
                        .validate_request(&request.method, request.params.as_ref())
                        .and_then(|()| parse_params::<NoParams>(request.params.clone()))
                        .and_then(|_| daemon::validate_shutdown_target(&connection));
                    match admitted {
                        Err(error) => connection.send_error(Some(request.id), error).await,
                        Ok(()) => {
                            let already = connection.server.trigger_drain();
                            connection
                                .send(serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": request.id,
                                    "result": DaemonShutdownResult {
                                        status: if already {
                                            crate::protocol::DaemonShutdownStatus::AlreadyDraining
                                        } else {
                                            crate::protocol::DaemonShutdownStatus::Draining
                                        },
                                    },
                                }))
                                .await;
                        }
                    }
                    continue;
                }
                let connection = Arc::clone(&connection);
                requests.spawn(async move { connection.handle(request).await });
            }
        }
    }
    if connection.transport == Transport::Stdio {
        // Stdio keeps the legacy contract: stdin EOF joins in-flight
        // requests — their replies still go out, the client may keep
        // reading stdout — then closes every hosted session. Forwarders
        // end when the hosts' broadcasts close.
        while let Some(done) = requests.join_next().await {
            report_join(done);
        }
        connection.mark_dead();
        let failures = sessions::shutdown_all(&connection).await;
        connection.server.unregister_connection(connection.id);
        failures
    } else {
        // Daemon transports: EOF is a dead peer — detach at once; in-flight
        // requests are daemon-owned and are never joined (plan §9.2).
        connection.mark_dead();
        if let Some(daemon) = connection.server.daemon() {
            daemon.cancel_pending(connection.id);
        }
        connection.server.unregister_connection(connection.id);
        Vec::new()
    }
}

fn report_join(done: Result<(), tokio::task::JoinError>) {
    if let Err(error) = done {
        eprintln!("[app-server] request task failed: {error}");
    }
}

impl Connection {
    /// Marks the connection dead and aborts every forwarder at once. Under
    /// the same attachments lock no new forwarder can slip in (plan §9.2).
    pub(crate) fn mark_dead(&self) {
        self.dead.store(true, Ordering::Release);
        self.dead_notify.notify_waiters();
        self.abort_forwarders_sync();
    }

    pub(crate) fn initialized_flag(&self) -> bool {
        self.initialized.load(Ordering::Acquire)
    }

    pub(crate) fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Acquire)
    }

    pub(crate) fn auth(&self) -> Option<Auth> {
        self.auth
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn set_auth(&self, auth: Auth) {
        // A revoke that landed between `authenticate`/approve and this
        // deferred `set_auth` must not authenticate a dead device's
        // connection: check revocation at auth time and kill it — a
        // late `set_auth` can never outlive the disconnect scan it
        // raced past (plan §4.3).
        if let Auth::Remote { device_id } = &auth
            && let Some(daemon) = self.server.daemon()
            && daemon.is_revoked(device_id)
        {
            self.mark_dead();
            return;
        }
        *self
            .auth
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(auth);
        // Release the unauthenticated-connection slot (plan §3.2):
        // the hook runs inside the setter — a fast initialize can never
        // miss a notification it registered too late for, and exactly
        // one release happens between auth and EOF.
        self.auth_notify.notify_waiters();
        let hook = self
            .on_auth_once
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(crate) fn is_remote(&self) -> bool {
        self.transport == Transport::Remote
    }

    /// The project keys a remote device may reach; `None` = unrestricted
    /// (local connections).
    pub(crate) fn granted_projects(&self) -> Option<Vec<String>> {
        match self.auth() {
            None | Some(Auth::Local) => None,
            Some(Auth::Remote { device_id }) => Some(
                self.server
                    .daemon()
                    .map(|daemon| daemon.granted_projects(&device_id))
                    .unwrap_or_default(),
            ),
        }
    }

    /// Rejects a remote call whose project is not granted. Local passes.
    pub(crate) fn require_project(&self, project_key: &str) -> Result<(), RpcError> {
        if let Some(grants) = self.granted_projects()
            && !grants.iter().any(|key| key == project_key)
        {
            return Err(RpcError::server(
                ErrorCode::NotAuthorized,
                "the project is not granted to this device",
            ));
        }
        Ok(())
    }

    /// `server.hosted` plus the remote grant check on the host's project.
    pub(crate) fn hosted_scoped(
        &self,
        session_id: &str,
    ) -> Result<Arc<super::server::Hosted>, RpcError> {
        let hosted = self.server.hosted(session_id)?;
        self.require_project(&hosted.host.project().key)?;
        Ok(hosted)
    }

    async fn send(&self, message: Value) {
        // Stdio replies keep flowing at EOF: the legacy contract lets the
        // client close stdin early and still read the answers.
        if self.transport != Transport::Stdio && self.is_dead() {
            return;
        }
        let line = match serde_json::to_vec(&message) {
            Ok(line) => line,
            Err(error) => {
                eprintln!("[app-server] cannot encode an outgoing message: {error}");
                return;
            }
        };
        if self.transport != Transport::Stdio {
            // Byte-bounded outbounds (plan §3.2): overflow drops the
            // connection; the client resyncs after reconnecting. The stdio
            // sidecar keeps the old bounded-channel backpressure — its
            // writer thread is the client process itself.
            let pending = self.pending_bytes.fetch_add(line.len(), Ordering::AcqRel) + line.len();
            if pending > OUTBOUND_BYTE_LIMIT {
                self.mark_dead();
                return;
            }
        }
        if self.outbound.send(line).await.is_err() {
            self.mark_dead();
        }
    }

    /// The writer calls this after a frame left the queue.
    pub(crate) fn outbound_sent(&self, bytes: usize) {
        self.pending_bytes.fetch_sub(bytes, Ordering::AcqRel);
    }

    /// A non-JSON frame on a text-only protocol: one error frame, then the
    /// connection dies (plan §3.2 — binary is not a byte-limit bypass).
    pub(crate) async fn fail_protocol(&self, message: &str) {
        self.send_error(None, RpcError::new(INVALID_REQUEST, message))
            .await;
        self.mark_dead();
    }

    async fn send_error(&self, id: Option<RequestId>, error: RpcError) {
        let error = if self.is_remote() {
            project_error(error)
        } else {
            error
        };
        self.send(serde_json::json!({"jsonrpc": "2.0", "id": id, "error": error}))
            .await;
    }

    pub(crate) async fn notify(&self, method: &str, params: impl serde::Serialize) {
        match serde_json::to_value(params) {
            Ok(params) => {
                self.send(serde_json::json!({"jsonrpc": "2.0", "method": method, "params": params}))
                    .await
            }
            Err(error) => eprintln!("[app-server] cannot encode {method}: {error}"),
        }
    }

    /// `catalog/changed` filtered to this connection's scope (plan §11):
    /// remote devices only see granted projects and hosted sessions under
    /// them. An unauthenticated remote connection — including one whose
    /// `initialize{redeem}` is still waiting for approval — receives
    /// nothing: project keys and session ids are not public (plan §4.1).
    pub(crate) async fn catalog_changed(&self) {
        if self.is_remote() {
            let authorized = matches!(self.auth(), Some(Auth::Remote { ref device_id })
                if self
                    .server
                    .daemon()
                    .is_none_or(|daemon| !daemon.is_revoked(device_id)));
            if !self.initialized.load(Ordering::Acquire) || !authorized {
                return;
            }
        }
        let sessions: Vec<CatalogSessionChange> = self
            .server
            .all()
            .into_iter()
            .filter(|hosted| hosted.dispatchable())
            .map(|hosted| CatalogSessionChange {
                session_id: hosted.host.session_id().to_owned(),
                project_key: hosted.host.project().key.clone(),
                daemon_managed: hosted.dream,
                running: hosted.host.is_running(),
            })
            .collect();
        let (project_keys, sessions) = match self.granted_projects() {
            None => {
                // `opening` covers the disk enum for the same reason
                // project_list does: a `Starting` create must not leak
                // its project key through a half-visible catalog update.
                let _opening = self.server.opening.lock().await;
                let mut keys = sessions
                    .iter()
                    .map(|change| change.project_key.clone())
                    .collect::<Vec<_>>();
                // The dreaming workspace is internal infrastructure
                // (§3.5): it never appears as a user-visible project —
                // its sessions still carry daemonManaged in `sessions`.
                let dreaming_key = crate::memory::dream::dreaming_project(self.server.paths.root())
                    .map(|identity| identity.key)
                    .unwrap_or_default();
                keys.retain(|key| *key != dreaming_key);
                if let Ok(listed) = crate::session::read_sessions(&self.server.paths, None) {
                    keys.extend(
                        listed
                            .into_iter()
                            .map(|(project, _)| project.key)
                            .filter(|key| key != &dreaming_key),
                    );
                }
                keys.sort();
                keys.dedup();
                (keys, sessions)
            }
            Some(grants) => {
                // The dreaming workspace never appears as a project —
                // even if a grant somehow names it (§3.5); its sessions
                // still carry daemonManaged in the session list.
                let dreaming_key = crate::memory::dream::dreaming_project(self.server.paths.root())
                    .map(|identity| identity.key)
                    .unwrap_or_default();
                let grants: Vec<String> = grants
                    .into_iter()
                    .filter(|key| *key != dreaming_key)
                    .collect();
                let sessions = sessions
                    .into_iter()
                    .filter(|change| grants.contains(&change.project_key))
                    .collect();
                (grants, sessions)
            }
        };
        self.notify(
            "catalog/changed",
            CatalogChangedNotification {
                project_keys,
                sessions,
            },
        )
        .await;
    }

    /// One live terminal-state notification (protocol v7, plan
    /// stop-notifications errata): pushed ONLY to this connection when
    /// it is a remote device whose LIVE grants cover the notice's
    /// project. Live-only — no inbox, no history, nothing replayed: a
    /// phone that was offline simply has the system push. Locator-only
    /// payload (ids and the closed kind): nothing private crosses to a
    /// device the project is not granted to, and revoked devices get
    /// nothing because their grant list is empty.
    pub(crate) async fn notify_event(
        &self,
        shared: &std::sync::Arc<(crate::protocol::Notice, crate::notify::LiveRoute)>,
    ) {
        let (notice, route) = (&shared.0, &shared.1);
        if !self.is_remote() {
            return;
        }
        let Some(Auth::Remote { ref device_id }) = self.auth() else {
            return;
        };
        // The daemon's per-device routing decision. AllExcept lists the
        // devices APNs is carrying this notice for (or that the user
        // opted out of) — the live channel stays silent for them so one
        // event never surfaces twice. OnlyDevice is the targeted
        // fallback WHITELIST for a device whose APNs carrier PROVABLY
        // failed for this exact notice (never anything Apple accepted
        // or might have accepted): only that exact device receives it —
        // everyone else stays silent (Codex reproduction r4: an
        // opted-out second device received the fallback because the
        // empty suppress list could not exclude it).
        if !route.allows(device_id) {
            return;
        }
        if !self.initialized.load(Ordering::Acquire) {
            return;
        }
        let granted = self
            .server
            .daemon()
            .map(|daemon| daemon.granted_projects(device_id))
            .unwrap_or_default();
        if !granted.iter().any(|key| key == &notice.project_key) {
            return;
        }
        // `notice` is already a borrow of the shared Arc payload: serde
        // serializes `&T` through `T`, so passing the reference directly
        // saves one Notice allocation per granted connection.
        self.notify("notify/event", notice).await;
    }

    /// Sends a result frame; used by deferred replies like a pending
    /// pairing redeem.
    pub(crate) async fn respond(&self, id: RequestId, result: impl serde::Serialize) {
        match to_value(result) {
            Ok(value) => {
                self.send(serde_json::json!({"jsonrpc": "2.0", "id": id, "result": value}))
                    .await
            }
            Err(error) => self.send_error(Some(id), error).await,
        }
    }

    /// Sends an error frame (remote-projected); used by deferred replies.
    pub(crate) async fn respond_error(&self, id: RequestId, error: RpcError) {
        self.send_error(Some(id), error).await;
    }

    async fn initialize(self: &Arc<Self>, request: Request) {
        // Remote initialize while the daemon drains is refused like every
        // other remote method (plan §9.4).
        if self.is_remote() && self.server.draining() {
            self.send_error(
                Some(request.id),
                RpcError::server(ErrorCode::Draining, "the daemon is shutting down"),
            )
            .await;
            return;
        }
        enum InitOutcome {
            Reply(Result<Value, RpcError>),
            /// A redeem that waits for a local `pair/approve`; the waiter
            /// task owns the reply.
            Pending,
        }
        let outcome = (|| {
            let params: InitializeParams = match parse_params(request.params.clone()) {
                Ok(params) => params,
                Err(error) => return InitOutcome::Reply(Err(error)),
            };
            if params.protocol_version != PROTOCOL_VERSION {
                let mut error = RpcError::server(
                    ErrorCode::ProtocolMismatch,
                    format!(
                        "client protocol {} but kernel protocol {PROTOCOL_VERSION}",
                        params.protocol_version
                    ),
                );
                error.data.as_mut().unwrap().server_protocol_version = Some(PROTOCOL_VERSION);
                return InitOutcome::Reply(Err(error));
            }
            if self.initialized.load(Ordering::Acquire) {
                return InitOutcome::Reply(Err(RpcError::new(
                    INVALID_REQUEST,
                    "already initialized",
                )));
            }
            match self.transport {
                Transport::Stdio | Transport::Local => {
                    self.initialized.store(true, Ordering::Release);
                    InitOutcome::Reply(to_value(InitializeResult {
                        protocol_version: PROTOCOL_VERSION,
                        kernel_version: env!("CARGO_PKG_VERSION").to_owned(),
                        build_id: option_env!("RUAGENT_BUILD_ID").map(str::to_owned),
                        pid: Some(std::process::id()),
                        auth: AuthInfo {
                            device_id: None,
                            device_token: None,
                            scope: AuthScope::Local,
                            server_role: self.server.role(),
                        },
                    }))
                }
                Transport::Remote => {
                    let Some(daemon) = self.server.daemon() else {
                        return InitOutcome::Reply(Err(RpcError::server(
                            ErrorCode::NotAuthorized,
                            "remote access is not enabled",
                        )));
                    };
                    if let Some(token) = &params.device_token {
                        match daemon.authenticate(token) {
                            Ok(device_id) => {
                                self.set_auth(Auth::Remote {
                                    device_id: device_id.clone(),
                                });
                                self.initialized.store(true, Ordering::Release);
                                let scope = AuthScope::Remote {
                                    granted_project_keys: daemon.granted_projects(&device_id),
                                };
                                return InitOutcome::Reply(to_value(InitializeResult {
                                    protocol_version: PROTOCOL_VERSION,
                                    kernel_version: env!("CARGO_PKG_VERSION").to_owned(),
                                    build_id: None,
                                    pid: None,
                                    auth: AuthInfo {
                                        device_id: Some(device_id),
                                        device_token: None,
                                        scope,
                                        server_role: self.server.role(),
                                    },
                                }));
                            }
                            Err(error) => return InitOutcome::Reply(Err(error)),
                        }
                    }
                    if let Some(redeem) = params.redeem {
                        let device_name = params
                            .client_info
                            .device_name
                            .clone()
                            .unwrap_or_else(|| params.client_info.name.clone());
                        match daemon.redeem(self, &redeem, &device_name, request.id.clone()) {
                            Ok(()) => {
                                self.initialized.store(true, Ordering::Release);
                                InitOutcome::Pending
                            }
                            Err(error) => {
                                // Per-connection redeem rate limit (plan §5):
                                // enough bad guesses kill the socket.
                                let failures =
                                    self.redeem_failures.fetch_add(1, Ordering::AcqRel) + 1;
                                if failures >= 5 {
                                    self.mark_dead();
                                }
                                InitOutcome::Reply(Err(error))
                            }
                        }
                    } else {
                        InitOutcome::Reply(Err(RpcError::server(
                            ErrorCode::NotAuthorized,
                            "a device token or a pairing invite is required",
                        )))
                    }
                }
            }
        })();
        match outcome {
            InitOutcome::Pending => {}
            InitOutcome::Reply(Ok(value)) => {
                self.send(serde_json::json!({"jsonrpc": "2.0", "id": request.id, "result": value}))
                    .await
            }
            InitOutcome::Reply(Err(error)) => self.send_error(Some(request.id), error).await,
        }
    }

    /// Runs one request in its own task, so a panic becomes an error
    /// response instead of a missing one.
    async fn handle(self: Arc<Self>, request: Request) {
        let id = request.id.clone();
        if self.transport == Transport::Remote && self.is_dead() {
            return;
        }
        let gate_error = self
            .validate_request(&request.method, request.params.as_ref())
            .err();
        let reply = if let Some(error) = gate_error {
            Err(error)
        } else {
            let connection = Arc::clone(&self);
            tokio::spawn(
                async move { dispatch(&connection, &request.method, request.params).await },
            )
            .await
            .unwrap_or_else(|error| {
                Err(RpcError::new(
                    INTERNAL_ERROR,
                    format!("request handler failed: {error}"),
                ))
            })
        };
        if self.transport != Transport::Stdio && self.is_dead() {
            return;
        }
        match reply {
            Ok((value, attach)) => {
                let go = attach.map(|attach| self.attach(attach));
                self.send(serde_json::json!({"jsonrpc": "2.0", "id": id, "result": value}))
                    .await;
                if let Some(go) = go {
                    let _forwarder_ended = go.send(());
                }
            }
            Err(error) => self.send_error(Some(id), error).await,
        }
    }

    /// The full validation chain for an incoming request — protocol
    /// initialization, authentication, whitelists, drain fences. Purely
    /// synchronous so ADMISSION (in the serve_conn loop) and the spawned
    /// `handle` apply exactly the same checks; a request that fails any of
    /// them never changes server state.
    pub(crate) fn validate_request(
        &self,
        method: &str,
        params: Option<&Value>,
    ) -> Result<(), RpcError> {
        // Remote: authentication and the whitelist gate everything — an
        // unauthenticated call is NOT_AUTHORIZED whether or not the client
        // ever initialized (plan §4/§13). Local: initialize gates first.
        if self.is_remote() {
            return self.gate(method, params);
        }
        if !self.initialized.load(Ordering::Acquire) {
            return Err(RpcError::server(
                ErrorCode::NotInitialized,
                "send initialize first",
            ));
        }
        self.gate(method, params)
    }

    /// Pre-dispatch gates that apply to every method: remote authentication
    /// and whitelisting, drain fences, and the connection's own death.
    /// Re-checked here so a request queued behind `handle` cannot slip
    /// through a revocation that landed meanwhile.
    fn gate(&self, method: &str, params: Option<&Value>) -> Result<(), RpcError> {
        if self.is_remote() {
            if self.auth().is_none() {
                return Err(RpcError::server(
                    ErrorCode::NotAuthorized,
                    "this connection is not authenticated",
                ));
            }
            if let Some(daemon) = self.server.daemon()
                && let Some(Auth::Remote { device_id }) = self.auth()
                && daemon.is_revoked(&device_id)
            {
                return Err(RpcError::server(
                    ErrorCode::DeviceRevoked,
                    "this device has been revoked",
                ));
            }
            if !crate::protocol::eligibility(method).is_some_and(|e| e.remote) {
                return Err(RpcError::server(
                    ErrorCode::NotAuthorized,
                    format!("{method} is not available to remote clients"),
                ));
            }
            if self.server.draining() {
                return Err(RpcError::server(
                    ErrorCode::Draining,
                    "the daemon is shutting down",
                ));
            }
            // `turn/stop` from a remote client must target a turn; admin
            // operations stay local-only (plan §8.2).
            if method == m::TurnStop::NAME {
                let target = params.and_then(|value| value.get("target"));
                if target.and_then(|value| value.get("turnId")).is_none() {
                    return Err(RpcError::invalid_params(
                        "remote turn/stop requires target.turnId",
                    ));
                }
            }
            // Remote never sends `overrides` or `isolation` (Local-only
            // fields).
            if matches!(method, "session/open" | "session/create")
                && params.and_then(|value| value.get("overrides")).is_some()
            {
                return Err(RpcError::invalid_params(
                    "overrides are not accepted from remote clients",
                ));
            }
            if method == m::SessionCreate::NAME
                && params.and_then(|value| value.get("isolation")).is_some()
            {
                return Err(RpcError::server(
                    ErrorCode::NotAuthorized,
                    "isolated sessions cannot be created by remote clients",
                ));
            }
            return Ok(());
        }
        if self.server.draining() && !crate::protocol::eligibility(method).is_some_and(|e| e.drain)
        {
            return Err(RpcError::server(
                ErrorCode::Draining,
                "the daemon is shutting down",
            ));
        }
        // `session/forceExit` belongs to the legacy stdio sidecar contract;
        // the daemon's escape is the process-level `daemon/forceExit`
        // (plan §9.3).
        if self.transport == Transport::Local && method == m::SessionForceExit::NAME {
            return Err(RpcError::server(
                ErrorCode::NotAuthorized,
                "per-session force exit is not available on the daemon; use daemon/forceExit",
            ));
        }
        // `daemon/shutdown` and `daemon/activity` are Local-only lifecycle
        // methods; REMOTE_METHODS deliberately omits them (pinned by
        // tests) so no paired phone can stop or census the Mac's backend.
        Ok(())
    }

    /// Registers a forwarder that starts sending when `go` fires. A second
    /// attach to the same session replaces the first (re-sync after lag).
    /// Registration and the dead check share one lock so no forwarder
    /// outlives EOF (plan §9.2).
    fn attach(self: &Arc<Self>, attach: Attach) -> oneshot::Sender<()> {
        let (go, ready) = oneshot::channel();
        let connection = Arc::clone(self);
        let session_id = attach.session_id.clone();
        // The admission ticket ends at registration (plan §9.3): either
        // the forwarder is in `attachments` or the dead path drops it —
        // `close` never waits on a long-lived forwarder.
        let mut attach = attach;
        let ticket = attach.ticket.take();
        let forwarder = tokio::spawn(async move {
            if ready.await.is_ok() {
                connection.forward(attach).await;
            }
        });
        let mut attachments = self
            .attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.is_dead() {
            drop(attachments);
            forwarder.abort();
            drop(ticket);
            return go;
        }
        if let Some(replaced) = attachments.insert(session_id, forwarder) {
            replaced.abort();
        }
        drop(attachments);
        drop(ticket);
        go
    }

    async fn forward(&self, attach: Attach) {
        let Attach {
            session_id,
            run_id,
            epoch,
            mut receiver,
            ticket: _,
            frontend: _frontend,
        } = attach;
        loop {
            match receiver.recv().await {
                Ok(sequenced) => {
                    let closed = matches!(sequenced.event.as_ref(), crate::host::HostEvent::Closed);
                    if let Some(mut event) =
                        super::wire::notification(&session_id, &epoch, &run_id, &sequenced)
                    {
                        if self.is_remote() {
                            strip_event(&mut event.event);
                        }
                        self.notify("session/event", event).await;
                    }
                    if closed {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    let lagged = SessionLaggedNotification {
                        session_id: session_id.clone(),
                        missed,
                    };
                    self.notify("session/lagged", lagged).await;
                    return;
                }
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    }

    /// Stops forwarding a session; `false` if it was not attached.
    pub(crate) fn detach(&self, session_id: &str) -> bool {
        let removed = self
            .attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(session_id);
        match removed {
            Some(forwarder) => {
                forwarder.abort();
                true
            }
            None => false,
        }
    }

    fn abort_forwarders_sync(&self) {
        let forwarders = self
            .attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain()
            .map(|(_, forwarder)| forwarder)
            .collect::<Vec<_>>();
        for forwarder in forwarders {
            forwarder.abort();
        }
    }
}

/// Field-level remote projection for forwarded events (plan §4.1): byte
/// copies and local paths of the recovery report are stripped; worker
/// results keep their content but lose local paths.
fn strip_event(event: &mut SessionEvent) {
    match event {
        SessionEvent::SessionRecovered { recovery } => {
            recovery.torn_lock_copy = None;
            recovery.torn_events_copy = None;
        }
        SessionEvent::WorkerFinished { result, .. } => {
            result.worktree_path = None;
        }
        _ => {}
    }
}

/// The safe, templated message a remote device may read: it carries the
/// business meaning, never the local detail (paths, pids, hosts — those
/// stay in the daemon log, plan §4.1).
fn remote_message(code: ErrorCode) -> &'static str {
    match code {
        ErrorCode::NotInitialized => "send initialize first",
        ErrorCode::ProtocolMismatch => "the protocol versions do not match",
        ErrorCode::NotAuthorized => "not authorized",
        ErrorCode::DeviceRevoked => "this device has been revoked",
        ErrorCode::GrantStale => "the project grant is stale",
        ErrorCode::TurnMismatch => "the targeted operation does not match the current one",
        ErrorCode::Draining => "the daemon is shutting down",
        ErrorCode::SessionOwned => "the session is held by another owner",
        ErrorCode::SessionNotHosted => "the session is not hosted on this daemon",
        ErrorCode::SessionNotAttached => "the session is not attached on this connection",
        ErrorCode::TurnRunning => "a turn or admin operation is already running",
        ErrorCode::NotRunning => "no turn is running",
        ErrorCode::UndoRefused => "the undo was refused",
        ErrorCode::ConfirmationRequired => "the operation needs a confirmation",
        ErrorCode::WorkerNotActive => "the worker is not active",
        ErrorCode::WorkerGenerationChanged => "the worker's generation changed",
        ErrorCode::InvalidPath => "the path is invalid",
        ErrorCode::LimitExceeded => "a limit was exceeded",
        ErrorCode::KernelError => "the operation failed",
        ErrorCode::InvalidParams => "the parameters are invalid",
    }
}

/// Field-level remote projection for results and for errors (plan §4.1):
/// remote clients get `{code, templated message}` plus the `sessionId`
/// exception and a projected owner; local detail stays in the daemon log.
/// The original message is deliberately NOT carried over — it may embed
/// paths, pids or host names.
pub(crate) fn project_error(error: RpcError) -> RpcError {
    let session_id = error.data.as_ref().and_then(|data| data.session_id.clone());
    // The task id is a validated kernel identifier (1–64 lowercase ASCII
    // letters, digits, '-' or '_') — never parsed out of free text, so
    // carrying it to the remote phone cannot leak anything the id itself
    // does not already prove (which task failed); the local diagnostic
    // with its paths stays behind the templated message. The validity is
    // re-checked HERE: `with_task_id` already refuses non-conforming
    // ids, and this second gate keeps even an out-of-band populated
    // `data.taskId` from ever reaching the wire — an invalid id is in
    // neither the structured field nor the message.
    let task_id = error
        .data
        .as_ref()
        .and_then(|data| data.task_id.clone())
        .filter(|task_id| crate::protocol::is_valid_task_id(task_id));
    let mut owner = error.data.as_ref().and_then(|data| data.owner.clone());
    if let Some(owner) = owner.as_mut() {
        strip_owner(owner);
    }
    let business = error
        .data
        .as_ref()
        .map(|data| data.code)
        .unwrap_or(ErrorCode::KernelError);
    let turn_admitted = error.data.as_ref().and_then(|data| data.turn_admitted);
    // The phone renders `message` (not `data.taskId`), so a validated
    // task id also enters the templated message itself — still carrying
    // nothing but the kernel identifier.
    let message = match &task_id {
        Some(task_id) => format!("{} (task {task_id})", remote_message(business)),
        None => remote_message(business).to_owned(),
    };
    let mut projected = RpcError::server(business, message);
    projected.code = error.code;
    if let Some(data) = projected.data.as_mut() {
        data.session_id = session_id;
        data.task_id = task_id;
        // `turnAdmitted` is the same safe shape as sessionId (plan
        // §8.3): a bare boolean telling the client the create's first
        // turn was admitted despite the error reply — no path/pid.
        // It must survive the remote projection or the client cannot
        // distinguish "created but not started" from "already running".
        data.turn_admitted = turn_admitted;
        data.owner = owner;
        // The numeric bounds of a rejected parameter are typed bare
        // numbers — safe by construction, and required verbatim: the
        // phone cannot enforce or render the `[F, 64 KiB]` range
        // without them (design §6), and the templated message does
        // not carry them.
        data.min = error.data.as_ref().and_then(|original| original.min);
        data.max = error.data.as_ref().and_then(|original| original.max);
        // ConfirmationRequired impact counts (iphone-brand-and-
        // model-1127): bare record COUNTS, never content or paths — a
        // remote client cannot honestly render the switch confirmation
        // without them, and silently zeroing them would lie about the
        // impact. They survive ONLY as the original numbers: a missing
        // count stays missing (never fabricated as 0).
        if business == ErrorCode::ConfirmationRequired {
            data.hidden_thinking = error
                .data
                .as_ref()
                .and_then(|original| original.hidden_thinking);
            data.hidden_reasoning = error
                .data
                .as_ref()
                .and_then(|original| original.hidden_reasoning);
        }
    }
    projected
}

/// `snapshot`/`worker get` remote projection (plan §4.1): no absolute paths
/// or host internals.
pub(crate) fn strip_snapshot(snapshot: &mut Snapshot) {
    snapshot.session.root = None;
    if let Some(checkout) = snapshot.session.checkout.as_mut() {
        checkout.path = None;
    }
    snapshot.host = None;
}

/// `worker/window`/`worker/rows` remote projection lives in
/// `convert::worker_row` itself (iphone-loading-design-20261203 §3,
/// §8.4b review): the final row for its audience is built once at the
/// single scan read, so there is no after-the-fact strip pass. In
/// particular there is no path-TOKEN scanner: guessing path tokens in
/// arbitrary text cannot recognize paths with spaces or punctuation
/// and cannot be repaired into reliability. Error previews for remote
/// clients are instead classified deterministically
/// (`convert::remote_error_preview`): known launch failures collapse
/// to fixed operation reasons, exact user-facing stop notes and prose
/// proven free of any path/host detail pass verbatim, and everything
/// else yields a trustworthy reason pointing at the full task detail —
/// never pieces of the original diagnostic.
pub(crate) fn strip_task_summary(summary: &mut TaskSummary) {
    summary.candidate = match &mut summary.candidate {
        CandidateState::Ready {
            candidate_id,
            baseline_commit,
            candidate_commit,
            captured_at_ms,
            changed_paths,
            ..
        } => CandidateState::Ready {
            candidate_id: *candidate_id,
            baseline_commit: baseline_commit.clone(),
            candidate_commit: candidate_commit.clone(),
            captured_at_ms: *captured_at_ms,
            changed_paths: changed_paths.clone(),
            patch_path: None,
        },
        other => other.clone(),
    };
    if let Some(result) = summary.result.as_mut() {
        result.worktree_path = None;
    }
}

pub(crate) fn strip_task_detail(detail: &mut TaskDetail) {
    detail.cwd = None;
    detail.worktree_path = None;
    detail.event_log = None;
    strip_task_summary(&mut detail.summary);
}

/// `session/list` owner projection: remote only distinguishes
/// hosted/held/stale, never pid or hostname (plan §4.1).
pub(crate) fn strip_owner(owner: &mut SessionOwner) {
    *owner = match &*owner {
        SessionOwner::Process { .. } | SessionOwner::OtherHost { .. } => SessionOwner::HeldByOther,
        SessionOwner::Stale { .. } => SessionOwner::Stale { pid: None },
        other => other.clone(),
    };
}

pub(crate) fn parse_params<P: serde::de::DeserializeOwned>(
    params: Option<Value>,
) -> Result<P, RpcError> {
    serde_json::from_value(params.unwrap_or_else(|| Value::Object(Default::default())))
        .map_err(|error| RpcError::invalid_params(format!("invalid params: {error}")))
}

pub(crate) fn to_value(result: impl serde::Serialize) -> Result<Value, RpcError> {
    serde_json::to_value(result)
        .map_err(|error| RpcError::new(INTERNAL_ERROR, format!("cannot encode result: {error}")))
}

fn reply(result: Result<impl serde::Serialize, RpcError>) -> Reply {
    Ok((to_value(result?)?, None))
}

/// Typed call of one method: parse its params, run `handler`, encode its
/// result. The method table fixes both types.
macro_rules! call {
    ($method:ty, $params:expr, $handler:expr) => {{
        let params: <$method as Method>::Params = parse_params($params)?;
        let result: Result<<$method as Method>::Result, RpcError> = $handler(params).await;
        reply(result)
    }};
}

pub(crate) async fn dispatch(
    connection: &Arc<Connection>,
    method: &str,
    params: Option<Value>,
) -> Reply {
    let server = &connection.server;
    match method {
        name if name == m::ProjectList::NAME => {
            call!(m::ProjectList, params, |_| async {
                sessions::project_list(connection).await
            })
        }
        name if name == m::ProjectConfig::NAME => {
            call!(m::ProjectConfig, params, |p| async {
                workers::project_config(connection, p)
            })
        }
        name if name == m::SessionList::NAME => {
            call!(m::SessionList, params, |p| async {
                sessions::session_list(connection, p).await
            })
        }
        name if name == m::SessionWindow::NAME => {
            call!(m::SessionWindow, params, |p| async {
                sessions::session_window(connection, p).await
            })
        }
        name if name == m::SessionHistory::NAME => {
            call!(m::SessionHistory, params, |p| sessions::history(
                connection, p
            ))
        }
        name if name == m::SessionCreate::NAME => {
            let params = parse_params::<<m::SessionCreate as Method>::Params>(params)?;
            let (result, attach) = sessions::create(connection, params).await?;
            Ok((to_value(result)?, Some(attach)))
        }
        name if name == m::SessionOpen::NAME => {
            call!(m::SessionOpen, params, |p| sessions::open(connection, p))
        }
        name if name == m::SessionAttach::NAME => {
            let params = parse_params::<<m::SessionAttach as Method>::Params>(params)?;
            let (snapshot, attach) = sessions::attach(connection, &params.session_id)?;
            Ok((to_value(snapshot)?, Some(attach)))
        }
        name if name == m::SessionDetach::NAME => {
            call!(m::SessionDetach, params, |p| async {
                sessions::detach(connection, p)
            })
        }
        name if name == m::SessionClose::NAME => {
            call!(m::SessionClose, params, |p| sessions::close(connection, p))
        }
        name if name == m::SessionForceExit::NAME => {
            call!(m::SessionForceExit, params, |p| {
                sessions::force_exit(connection, p)
            })
        }
        name if name == m::SessionRename::NAME => {
            call!(m::SessionRename, params, |p| async {
                sessions::rename(connection, p)
            })
        }
        name if name == m::SessionArchive::NAME => {
            call!(m::SessionArchive, params, |p| async {
                sessions::archive(connection, p)
            })
        }
        name if name == m::SessionDelete::NAME => {
            call!(m::SessionDelete, params, |p| sessions::delete(
                connection, p
            ))
        }
        name if name == m::SessionFork::NAME => {
            call!(m::SessionFork, params, |p| sessions::fork(connection, p))
        }
        name if name == m::SessionClear::NAME => {
            call!(m::SessionClear, params, |p| async {
                turns::clear(connection, p)
            })
        }
        name if name == m::TurnStart::NAME => {
            call!(m::TurnStart, params, |p| async {
                turns::start(connection, p)
            })
        }
        name if name == m::TurnUndo::NAME => {
            call!(m::TurnUndo, params, |p| async {
                turns::undo(connection, p)
            })
        }
        name if name == m::TurnStop::NAME => {
            call!(m::TurnStop, params, |p| async {
                turns::stop(connection, p)
            })
        }
        name if name == m::ModelList::NAME => {
            call!(m::ModelList, params, |p| async {
                turns::model_list(connection, p)
            })
        }
        name if name == m::ModelSwitch::NAME => {
            call!(m::ModelSwitch, params, |p| async {
                turns::model_switch(connection, p)
            })
        }
        name if name == m::ModelSetEffort::NAME => {
            call!(m::ModelSetEffort, params, |p| async {
                turns::set_effort(connection, p)
            })
        }
        name if name == m::ContextReport::NAME => {
            call!(m::ContextReport, params, |p| async {
                turns::context_report(connection, p)
            })
        }
        name if name == m::ContextSummary::NAME => {
            call!(m::ContextSummary, params, |p| async {
                turns::context_summary(connection, p)
            })
        }
        name if name == m::ContextWorkingState::NAME => {
            call!(m::ContextWorkingState, params, |p| async {
                turns::working_state(connection, p)
            })
        }
        name if name == m::ContextProjection::NAME => {
            call!(m::ContextProjection, params, |p| async {
                turns::context_projection(connection, p).await
            })
        }
        name if name == m::ContextProjectionItems::NAME => {
            call!(m::ContextProjectionItems, params, |p| async {
                turns::context_projection_items(connection, p).await
            })
        }
        name if name == m::MemoryList::NAME => {
            call!(m::MemoryList, params, |p| async {
                turns::memory_list(connection, p)
            })
        }
        name if name == m::MemoryShow::NAME => {
            call!(m::MemoryShow, params, |p| async {
                turns::memory_show(connection, p)
            })
        }
        name if name == m::MemorySearch::NAME => {
            call!(m::MemorySearch, params, |p| async {
                turns::memory_search(connection, p)
            })
        }
        name if name == m::MemoryDecide::NAME => {
            call!(m::MemoryDecide, params, |p| async {
                turns::memory_decide(connection, p)
            })
        }
        name if name == m::MemoryRevoke::NAME => {
            call!(m::MemoryRevoke, params, |p| async {
                turns::memory_revoke(connection, p)
            })
        }
        name if name == m::WorkerList::NAME => {
            call!(m::WorkerList, params, |p| workers::list(connection, p))
        }
        name if name == m::WorkerWindow::NAME => {
            call!(m::WorkerWindow, params, |p| workers::window(connection, p))
        }
        name if name == m::WorkerRows::NAME => {
            call!(m::WorkerRows, params, |p| workers::rows(connection, p))
        }
        name if name == m::WorkerGet::NAME => {
            call!(m::WorkerGet, params, |p| async {
                workers::get(connection, p)
            })
        }
        name if name == m::WorkerActivity::NAME => {
            call!(m::WorkerActivity, params, |p| workers::activity(
                connection, p
            ))
        }
        name if name == m::WorkerRun::NAME => {
            call!(m::WorkerRun, params, |p| async {
                workers::run(connection, p)
            })
        }
        name if name == m::WorkerControl::NAME => {
            call!(m::WorkerControl, params, |p| async {
                workers::control(connection, p)
            })
        }
        name if name == m::WorkerAnswer::NAME => {
            call!(m::WorkerAnswer, params, |p| async {
                workers::answer(connection, p)
            })
        }
        name if name == m::WorkerRecover::NAME => {
            call!(m::WorkerRecover, params, |p| async {
                workers::recover(connection, p)
            })
        }
        name if name == m::WorkerManage::NAME => {
            call!(m::WorkerManage, params, |p| async {
                workers::manage(connection, p)
            })
        }
        name if name == m::PlansList::NAME => {
            call!(m::PlansList, params, |p| async {
                workers::plans_list(connection, p)
            })
        }
        name if name == m::PlansRead::NAME => {
            call!(m::PlansRead, params, |p| async {
                workers::plans_read(connection, p)
            })
        }
        name if name == m::KernelStatus::NAME => {
            call!(m::KernelStatus, params, |_| async {
                workers::kernel_status(connection)
            })
        }
        name if name == m::KernelConfigGet::NAME => {
            call!(m::KernelConfigGet, params, |p| workers::kernel_config(
                server, p
            ))
        }
        name if name == m::PairInvite::NAME => {
            call!(m::PairInvite, params, |_| async {
                daemon::pair_invite(connection)
            })
        }
        name if name == m::PairStatus::NAME => {
            call!(m::PairStatus, params, |p| async {
                daemon::pair_status(connection, p)
            })
        }
        name if name == m::PairApprove::NAME => {
            call!(m::PairApprove, params, |p| async {
                daemon::pair_approve(connection, p)
            })
        }
        name if name == m::PairDeny::NAME => {
            call!(m::PairDeny, params, |p| async {
                daemon::pair_deny(connection, p)
            })
        }
        name if name == m::PairList::NAME => {
            call!(m::PairList, params, |_| async {
                daemon::pair_list(connection)
            })
        }
        name if name == m::PairRevoke::NAME => {
            call!(m::PairRevoke, params, |p| async {
                daemon::pair_revoke(connection, p)
            })
        }
        name if name == m::ProjectImport::NAME => {
            call!(m::ProjectImport, params, |p| {
                daemon::project_import(connection, p)
            })
        }
        name if name == m::ProjectGrant::NAME => {
            call!(m::ProjectGrant, params, |p| async {
                daemon::project_grant(connection, p)
            })
        }
        name if name == m::ProjectRevoke::NAME => {
            call!(m::ProjectRevoke, params, |p| async {
                daemon::project_revoke(connection, p)
            })
        }
        name if name == m::RemoteConfigure::NAME => {
            call!(m::RemoteConfigure, params, |p| async {
                daemon::remote_configure(connection, p)
            })
        }
        name if name == m::AccessStatus::NAME => {
            call!(m::AccessStatus, params, |_| async {
                daemon::access_status(connection)
            })
        }
        name if name == m::NotifyStatus::NAME => {
            call!(m::NotifyStatus, params, |_| async {
                notify::notify_status(connection)
            })
        }
        name if name == m::NotifySetMacBanner::NAME => {
            call!(m::NotifySetMacBanner, params, |p| async {
                notify::set_mac_banner(connection, p)
            })
        }
        name if name == m::DevicePushRegister::NAME => {
            call!(m::DevicePushRegister, params, |p| async {
                notify::push_register(connection, p)
            })
        }
        name if name == m::DevicePushEnabled::NAME => {
            call!(m::DevicePushEnabled, params, |p| async {
                notify::push_enabled(connection, p)
            })
        }
        name if name == m::DevicePushUnregister::NAME => {
            call!(m::DevicePushUnregister, params, |_| async {
                notify::push_unregister(connection)
            })
        }
        name if name == m::DaemonStatus::NAME => {
            call!(m::DaemonStatus, params, |_| async {
                daemon::daemon_status(connection)
            })
        }
        name if name == m::DaemonForceExit::NAME => {
            call!(m::DaemonForceExit, params, |_| async {
                daemon::daemon_force_exit(connection)
            })
        }
        name if name == m::DaemonShutdown::NAME => {
            // The drain itself is triggered at ADMISSION time in `handle`
            // (exactly once, before any EOF-cancellable wait) — this arm
            // is the unreachable fallback for in-process callers and must
            // never trigger anything itself.
            call!(m::DaemonShutdown, params, |_| async {
                daemon::daemon_shutdown(connection)
            })
        }
        name if name == m::DaemonActivity::NAME => {
            call!(m::DaemonActivity, params, |_| async {
                daemon::daemon_activity(connection)
            })
        }
        name if name == m::DreamStatus::NAME => {
            call!(m::DreamStatus, params, |p| async {
                super::handlers::dream::status(connection, p).await
            })
        }
        name if name == m::DreamConfigure::NAME => {
            call!(m::DreamConfigure, params, |p| async {
                super::handlers::dream::configure(connection, p).await
            })
        }
        name if name == m::DreamRun::NAME => {
            call!(m::DreamRun, params, |p| async {
                super::handlers::dream::run(connection, p).await
            })
        }
        name if name == m::Initialize::NAME => unreachable!("initialize is handled inline"),
        _ => Err(RpcError::new(
            METHOD_NOT_FOUND,
            format!("unknown method `{method}`"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::project_error;
    use crate::protocol::{ErrorCode, RpcError};

    /// iphone-brand-and-model-1127: the ConfirmationRequired impact
    /// counts are safety numbers the remote phone needs verbatim — the
    /// projection must neither drop them (the phone could not honestly
    /// render the confirmation) nor fabricate zeros when absent.
    #[test]
    fn projection_keeps_confirmation_counts() {
        let mut error = RpcError::server(ErrorCode::ConfirmationRequired, "hidden impact");
        if let Some(data) = error.data.as_mut() {
            data.hidden_thinking = Some(3);
            data.hidden_reasoning = Some(5);
        }
        let projected = project_error(error);
        let data = projected.data.expect("projected error data");
        assert_eq!(data.hidden_thinking, Some(3));
        assert_eq!(data.hidden_reasoning, Some(5));
        assert_eq!(data.code, ErrorCode::ConfirmationRequired);
    }

    /// Absent counts stay absent — never invented as 0/0 (a zero would
    /// claim "no impact", the exact lie the confirmation exists against).
    #[test]
    fn projection_never_fabricates_zero_counts() {
        let error = RpcError::server(ErrorCode::ConfirmationRequired, "hidden impact");
        let projected = project_error(error);
        let data = projected.data.expect("projected error data");
        assert_eq!(data.hidden_thinking, None);
        assert_eq!(data.hidden_reasoning, None);
    }

    /// Counts of unrelated errors do not leak into their projection.
    #[test]
    fn projection_scoped_to_confirmation_required() {
        let mut error = RpcError::server(ErrorCode::KernelError, "unrelated");
        if let Some(data) = error.data.as_mut() {
            data.hidden_thinking = Some(9);
        }
        let projected = project_error(error);
        let data = projected.data.expect("projected error data");
        assert_eq!(data.hidden_thinking, None);
    }
}
