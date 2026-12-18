//! The shell's link to the user-level daemon (`ruagent daemon` listening on
//! `$RUAGENT_HOME/daemon/daemon.sock`, plan §4/§10.2): the shell no longer
//! spawns a kernel. NDJSON JSON-RPC on dedicated threads, responses matched
//! by `id`, notifications forwarded to the window's channel. Quitting closes
//! the socket — the daemon detaches this client but keeps every session
//! hosted (plan §10.1).

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, mpsc};
use tauri::ipc::Channel;
use tauri::{AppHandle, Manager, State};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tokio::sync::oneshot;

/// What the window receives on its channel.
#[derive(Clone, Serialize)]
#[serde(tag = "type")]
pub enum ShellMessage {
    /// A daemon notification as received (`session/event`, `session/lagged`,
    /// `catalog/changed`).
    #[serde(rename = "notification")]
    Notification { method: String, params: Value },
    /// The daemon connection ended; the daemon (and its sessions) may well
    /// still run — the window reconnects with `kernel_restart` (plan §10.2).
    #[serde(rename = "kernel/exited", rename_all = "camelCase")]
    KernelExited {
        code: Option<i32>,
        signal: Option<i32>,
        stderr_tail: String,
    },
    /// The daemon wrote something that is not this protocol.
    #[serde(rename = "kernel/protocolError")]
    ProtocolError { message: String },
    /// The startup connection settled AFTER the window subscribed (cold-
    /// start race, subscription first): the fresh kernel/initialize state,
    /// so the window converges without re-invoking anything.
    #[serde(rename = "kernel/status", rename_all = "camelCase")]
    Status { status: Value },
    /// Cmd+Q: the window asks `kernel/status` and confirms with `quit_confirmed`.
    #[serde(rename = "app/quitRequested")]
    QuitRequested,
    /// Cmd+N.
    #[serde(rename = "app/newSession")]
    NewSession,
    /// A Dock click brought the hidden window back.
    #[serde(rename = "app/reopened")]
    Reopened {
        /// True when this activation was raised by a notification click
        /// — correlated in the SHELL, where the click and the reopen
        /// both originate in order. The frontend never guesses from
        /// wall-clock windows or selections (errata round 5).
        #[serde(rename = "notificationClick")]
        notification_click: bool,
    },
    /// A system notification was clicked (normal or cold start): the
    /// opaque locator ids of its userInfo — the window routes to exactly
    /// this session, never a guessed one (plan stop-notifications).
    #[serde(rename = "notify/tap")]
    NotifyTap { userinfo: Value },
    #[serde(rename = "window/focus")]
    Focus { focused: bool },
}

#[derive(Clone, Serialize)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum KernelState {
    Connecting,
    Blocked {
        service: Box<crate::service::ServiceState>,
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    /// Connected to the daemon's Unix socket. `pid` is the daemon's own
    /// process id when `daemon/status` reports it, else 0; `program` is
    /// the socket path (the window shows it where the sidecar path was).
    Running {
        pid: u32,
        program: String,
        log_path: String,
    },
    /// The daemon socket cannot be reached (`message` says why and how to
    /// reload the LaunchAgent).
    Failed { message: String },
    /// The connection ended; `stderr_tail` carries the reason.
    Exited {
        code: Option<i32>,
        signal: Option<i32>,
        stderr_tail: String,
        log_path: String,
    },
}

type Reply = Result<Value, Value>;

struct Inner {
    generation: u64,
    state: KernelState,
    /// Present while connected; dropping it closes the socket, which makes
    /// the daemon detach this client (sessions stay hosted, plan §9.3).
    stdin: Option<mpsc::Sender<Vec<u8>>>,
    socket: Option<UnixStream>,
    pending: HashMap<u64, oneshot::Sender<Reply>>,
    next_id: u64,
    channel: Option<Channel<ShellMessage>>,
    /// The window's `initialize` params, sent again after a reconnect.
    client: Option<Value>,
    initialized: Option<Value>,
    /// `false` when fix-path-env failed: the link must not open (§8.2).
    path_fixed: bool,
    quitting: bool,
    /// The startup thread is still deciding the first connection:
    /// neither success nor failure is known yet.
    startup_pending: bool,
    /// Notification clicks that arrived before the webview subscribed.
    /// The UN delegate fires right after launch — possibly seconds
    /// before `kernel_subscribe` registers the channel — and a click is
    /// never dropped (Codex review): it is staged here and delivered the
    /// moment the channel exists, consumed exactly once.
    staged_taps: Vec<Value>,
    /// Activation correlation without time windows: the epoch bumps on
    /// every deactivation (hide/minimize), a tap records the epoch it
    /// arrived in, and a reopen reports whether the latest tap belongs
    /// to THIS activation. A tap on a visible window followed by hide
    /// and an independent Dock reopen is in an older epoch — never
    /// mislabeled (Codex reproduction).
    activation_epoch: u64,
    tap_epoch: Option<u64>,
}

pub struct Kernel {
    inner: Mutex<Inner>,
    /// One `initialize` per connection, even if two subscribes race.
    initializing: tokio::sync::Mutex<()>,
    /// Set when the startup attempt (success OR failure) has completed,
    /// waking any subscriber that arrived before the startup thread
    /// connected. Cold-start race: the WebView subscribes whenever its
    /// JS runs, the startup thread connects whenever it finishes — BOTH
    /// orders must converge on the initialized state.
    startup_done: tokio::sync::Notify,
}

/// An error the shell itself returns, shaped like a JSON-RPC error.
fn shell_error(code: &str, message: impl Into<String>) -> Value {
    json!({"code": -32000, "message": message.into(), "data": {"code": code}})
}

/// The daemon socket through the SHARED managed-home resolution (plan
/// nov29-mac-service §1): env → bound homeOverride → default, with an
/// env/binding conflict refusing the connection instead of silently
/// landing in the wrong home. The unmanaged CLI is unaffected — this is
/// the shell's own resolution.
fn daemon_socket() -> Result<PathBuf, String> {
    let prefs = match crate::prefs::read() {
        crate::prefs::PrefsRead::Absent => None,
        // Corruption is fail-closed: treating it as absent would silently
        // connect the default home and split the user's data.
        crate::prefs::PrefsRead::Corrupt(detail) => {
            return Err(crate::lang::tr_args(
                "后台服务配置损坏，拒绝连接任何 home；请在「设置 → 后台」中修复。{{v0}}",
                &[&detail],
            ));
        }
        crate::prefs::PrefsRead::Present(prefs) => Some(prefs),
    };
    match crate::prefs::resolve_home(prefs.as_ref()) {
        crate::prefs::HomeResolution::Home(home) => Ok(crate::prefs::socket_path(&home)),
        crate::prefs::HomeResolution::Conflict(detail) => Err(detail),
    }
}

impl Kernel {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                generation: 0,
                state: KernelState::Failed {
                    message: crate::lang::tr("还没有连接后台"),
                },
                stdin: None,
                socket: None,
                pending: HashMap::new(),
                next_id: 0,
                channel: None,
                client: None,
                initialized: None,
                path_fixed: true,
                quitting: false,
                startup_pending: false,
                staged_taps: Vec::new(),
                activation_epoch: 0,
                tap_epoch: None,
            }),
            initializing: tokio::sync::Mutex::new(()),
            startup_done: tokio::sync::Notify::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// fix-path-env failed: report it and never connect (the daemon itself
    /// refuses to start in this state, so no socket can answer anyway).
    pub fn refuse_start(&self, message: String) {
        let mut inner = self.lock();
        inner.path_fixed = false;
        inner.state = KernelState::Failed { message };
    }

    /// Marks that the startup thread is deciding the first connection.
    /// Called in setup BEFORE spawning it, so a WebView that subscribes
    /// at any time during startup knows to wait instead of settling on
    /// the never-attempted failure placeholder.
    pub fn startup_begun(&self) {
        self.lock().startup_pending = true;
    }

    /// PATH repair failed before any connection was attempted: settle the
    /// pending startup so subscribers answer now instead of waiting out
    /// the full timeout. The failure state itself was written by
    /// `refuse_start` already.
    pub fn startup_settled_without_connect(&self) {
        self.lock().startup_pending = false;
        self.startup_done.notify_waiters();
        self.notify(ShellMessage::Status {
            status: status(self),
        });
    }

    /// Startup-thread completion of the first connection: connect, then —
    /// if the window ALREADY subscribed (the cold-start race, subscription
    /// first) — initialize over the fresh connection and push the settled
    /// status into the window. Failure settles the failed state either
    /// way. `startup_done` fires in ALL outcomes so no subscriber waits
    /// forever. Blocks the startup thread only, never the UI/runtime.
    pub fn start_with_subscriber(&self, app: &AppHandle) {
        let connected = match self.connect(app) {
            Ok(()) => true,
            Err(message) => {
                if !matches!(self.lock().state, KernelState::Blocked { .. }) {
                    self.lock().state = KernelState::Failed { message };
                }
                false
            }
        };
        {
            let mut inner = self.lock();
            inner.startup_pending = false;
        }
        if connected {
            let channel_registered = self.lock().channel.is_some();
            if channel_registered {
                let outcome = tauri::async_runtime::block_on(
                    self.initialize(app.state::<crate::service::Service>().inner()),
                );
                if let Err(error) = &outcome {
                    let detail = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or(&crate::lang::tr("initialize 失败"))
                        .to_owned();
                    eprintln!("ruagent-desktop: initialize failed {detail}");
                }
            }
        }
        self.startup_done.notify_waiters();
        self.notify(ShellMessage::Status {
            status: status(self),
        });
    }

    fn disconnect(&self, state: KernelState) {
        let mut inner = self.lock();
        inner.generation += 1;
        if let Some(socket) = inner.socket.take() {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
        inner.stdin = None;
        inner.initialized = None;
        inner.state = state;
        for (_, waiter) in inner.pending.drain() {
            let _ = waiter.send(Err(shell_error(
                "KERNEL_UNAVAILABLE",
                crate::lang::tr("连接已关闭，后台会话可能仍在运行"),
            )));
        }
    }

    fn connect(&self, app: &AppHandle) -> Result<(), String> {
        if let Err(service) = app.state::<crate::service::Service>().connection_ready() {
            self.disconnect(KernelState::Blocked {
                service: Box::new(service),
                message: None,
            });
            return Err(crate::lang::tr("后台尚未满足业务连接条件"));
        }
        let socket_path = daemon_socket()?;
        let stream =
            crate::control::connect_socket(&socket_path, std::time::Duration::from_secs(2))
                .map_err(|error| {
                    crate::lang::tr_args(
                        "连不上后台 {{v0}}：{{v1}}。在「设置 → 后台」中查看状态并启动。",
                        &[&socket_path.display().to_string(), &error.to_string()],
                    )
                })?;
        let reader = stream
            .try_clone()
            .map_err(|error| crate::lang::tr_args("不能复制后台连接：{{v0}}", &[&error.to_string()]))?;
        let shutdown = stream.try_clone().map_err(|error| error.to_string())?;
        let (sender, receiver) = mpsc::channel();
        let generation = {
            let mut inner = self.lock();
            inner.generation += 1;
            inner.stdin = Some(sender);
            inner.socket = Some(shutdown);
            inner.initialized = None;
            inner.state = KernelState::Connecting;
            inner.generation
        };
        let thread = |name: &str| std::thread::Builder::new().name(name.into());
        if let Err(error) = thread("daemon-writer").spawn(move || write_lines(stream, receiver)) {
            let message = format!("cannot start the daemon writer thread: {error}");
            self.disconnect(KernelState::Failed {
                message: message.clone(),
            });
            return Err(message);
        }
        let reader_app = app.clone();
        if let Err(error) = thread("daemon-reader").spawn(move || {
            read_lines(&reader_app, generation, reader);
            finish(&reader_app, generation);
        }) {
            let message = format!("cannot start the daemon reader thread: {error}");
            self.disconnect(KernelState::Failed {
                message: message.clone(),
            });
            return Err(message);
        }
        Ok(())
    }

    /// Sends one request and waits for its response; no timeout (closing a
    /// session waits for its turn), a dropped connection answers every waiter.
    pub async fn request(&self, method: &str, params: Value) -> Reply {
        let (reply, response) = oneshot::channel();
        {
            let mut inner = self.lock();
            if method != "initialize" && inner.initialized.is_none() {
                return Err(shell_error(
                    "SHELL_REFUSED",
                    crate::lang::tr("后台构建验证尚未完成，暂不发送业务请求"),
                ));
            }
            let Some(stdin) = inner.stdin.clone() else {
                let message = match &inner.state {
                    _ if inner.quitting => crate::lang::tr("应用正在退出，后台不再接受请求"),
                    KernelState::Failed { message } => crate::lang::tr_args("后台不可用：{{v0}}", &[message]),
                    KernelState::Exited { stderr_tail, .. } => {
                        crate::lang::tr_args("与后台的连接已断开：{{v0}}", &[stderr_tail])
                    }
                    KernelState::Running { .. } => crate::lang::tr("与后台的连接已关闭"),
                    KernelState::Connecting | KernelState::Blocked { .. } => {
                        crate::lang::tr("后台尚未就绪，请检查后台服务状态")
                    }
                };
                return Err(shell_error("KERNEL_UNAVAILABLE", message));
            };
            inner.next_id += 1;
            let id = inner.next_id;
            let line = serde_json::to_vec(
                &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
            )
            .map_err(|error| shell_error("KERNEL_UNAVAILABLE", error.to_string()))?;
            inner.pending.insert(id, reply);
            if stdin.send(line).is_err() {
                inner.pending.remove(&id);
                return Err(shell_error("KERNEL_UNAVAILABLE", crate::lang::tr("与后台的连接已关闭")));
            }
        }
        response.await.unwrap_or_else(|_| {
            Err(shell_error(
                "KERNEL_UNAVAILABLE",
                crate::lang::tr("后台在回复之前断开了连接"),
            ))
        })
    }

    async fn initialize(&self, service: &crate::service::Service) -> Reply {
        let _one = self.initializing.lock().await;
        let (cached, client) = {
            let inner = self.lock();
            (inner.initialized.clone(), inner.client.clone())
        };
        if let Some(result) = cached {
            return Ok(result);
        }
        let client =
            client.ok_or_else(|| shell_error("KERNEL_UNAVAILABLE", crate::lang::tr("窗口还没有订阅后台")))?;
        let generation = self.lock().generation;
        let outcome: Reply = async {
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(15),
                self.request("initialize", client),
            )
            .await
            .map_err(|_| shell_error("KERNEL_UNAVAILABLE", crate::lang::tr("后台握手超时")))??;
            crate::control::validate_initialize(&result, crate::service::expected_build())
                .map_err(|message| shell_error("SHELL_REFUSED", message))?;
            let verified_pid = result["pid"].as_u64().unwrap() as u32;
            let handle = service.clone_handle();
            tokio::task::spawn_blocking(move || handle.mark_connected(verified_pid))
                .await
                .map_err(|error| shell_error("SHELL_REFUSED", error.to_string()))?
                .map_err(|message| shell_error("SHELL_REFUSED", message))?;
            Ok(result)
        }
        .await;
        let result = match outcome {
            Ok(result) => result,
            Err(error) => {
                if self.lock().generation == generation {
                    let handle = service.clone_handle();
                    let state = tokio::task::spawn_blocking(move || handle.collect_state())
                        .await
                        .map_err(|error| shell_error("SHELL_REFUSED", error.to_string()))?;
                    self.disconnect(KernelState::Blocked {
                        service: Box::new(state),
                        message: error.get("message").and_then(Value::as_str).map(str::to_owned),
                    });
                }
                return Err(error);
            }
        };
        {
            let mut inner = self.lock();
            if inner.generation != generation || inner.stdin.is_none() {
                return Err(shell_error("KERNEL_UNAVAILABLE", crate::lang::tr("验证期间连接已变化")));
            }
            inner.state = KernelState::Running {
                pid: result.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32,
                program: daemon_socket()
                    .map_err(|message| shell_error("SHELL_REFUSED", message))?
                    .display()
                    .to_string(),
                log_path: String::new(),
            };
            inner.initialized = Some(result.clone());
        }
        Ok(result)
    }

    /// Sends to the window's channel, outside the lock. A NotifyTap with
    /// no channel yet is STAGED, not dropped — a cold click must survive
    /// the race with the webview subscription and be consumed once.
    pub fn notify(&self, message: ShellMessage) {
        let channel = {
            let mut inner = self.lock();
            if let ShellMessage::NotifyTap { userinfo } = &message {
                if inner.channel.is_none() {
                    inner.staged_taps.push(userinfo.clone());
                    return;
                }
            }
            inner.channel.clone()
        };
        if let Some(channel) = channel
            && let Err(error) = channel.send(message)
        {
            eprintln!("ruagent-desktop: cannot reach the window: {error}");
        }
    }

    /// A notification tap arrived: it belongs to the CURRENT
    /// activation epoch. Order-independent by construction — whether
    /// the system's reopen precedes or follows this tap, the epoch
    /// comparison at the reopen decides, never arrival order.
    pub fn notify_tap(&self, userinfo: Value) {
        {
            let mut inner = self.lock();
            inner.tap_epoch = Some(inner.activation_epoch);
        }
        self.notify(ShellMessage::NotifyTap { userinfo });
    }

    /// The window went away (hide/minimize/close-to-tray): a new
    /// activation epoch begins. Any tap recorded before this belongs
    /// to the old activation and can never label a future reopen.
    pub fn note_deactivated(&self) {
        let mut inner = self.lock();
        inner.activation_epoch += 1;
    }

    /// Emits a reopen/launch activation: the click correlation is the
    /// epoch comparison — a tap of THIS activation (the one the reopen
    /// belongs to) marks it, anything older does not. Consumed exactly
    /// once: the correlation never leaks past the reopen that uses it.
    pub fn notify_reopened(&self) {
        let from_tap = self.take_reopen_correlation();
        self.notify(ShellMessage::Reopened {
            notification_click: from_tap,
        });
    }

    /// The epoch comparison at the heart of the correlation, exactly
    /// once per reopen — separated so the production decision itself is
    /// unit-testable without a window channel.
    fn take_reopen_correlation(&self) -> bool {
        let mut inner = self.lock();
        let hit = inner.tap_epoch == Some(inner.activation_epoch);
        inner.tap_epoch = None;
        hit
    }

    fn connected(&self) -> bool {
        self.lock().channel.is_some()
    }

    /// Cmd+Q without a window to ask (it never subscribed): quit directly.
    pub fn request_quit(&self, app: &AppHandle) {
        if self.connected() {
            self.notify(ShellMessage::QuitRequested);
        } else {
            self.quit(app);
        }
    }

    /// Disconnects and exits. Closing the socket makes the daemon detach
    /// this client; sessions the window did not close keep running in the
    /// daemon (plan §10.1 — "退出（会话继续在 daemon 运行）" is the default).
    fn quit(&self, app: &AppHandle) {
        {
            let mut inner = self.lock();
            inner.quitting = true;
            inner.stdin = None;
        }
        app.exit(0);
    }
}

fn write_lines(mut stream: UnixStream, lines: mpsc::Receiver<Vec<u8>>) {
    for mut line in lines {
        line.push(b'\n');
        if let Err(error) = stream.write_all(&line).and_then(|()| stream.flush()) {
            eprintln!("ruagent-desktop: writing to the daemon failed: {error}");
            return;
        }
    }
}

fn read_lines(app: &AppHandle, generation: u64, stream: impl Read) {
    let kernel = app.state::<Kernel>();
    for line in BufReader::new(stream).split(b'\n') {
        let line = match line {
            Ok(line) => line,
            Err(error) => {
                if kernel.lock().generation != generation {
                    return;
                }
                kernel.notify(ShellMessage::ProtocolError {
                    message: crate::lang::tr_args("读取后台输出失败：{{v0}}", &[&error.to_string()]),
                });
                return;
            }
        };
        if line.is_empty() {
            continue;
        }
        if kernel.lock().generation != generation {
            return;
        }
        match serde_json::from_slice::<Value>(&line) {
            Ok(message) => route(&kernel, generation, message),
            Err(error) => kernel.notify(ShellMessage::ProtocolError {
                message: crate::lang::tr_args(
                    "后台输出了一行不是 JSON 的内容（{{v0}}）：{{v1}}",
                    &[&error.to_string(), &String::from_utf8_lossy(&line[..line.len().min(400)]).into_owned()],
                ),
            }),
        }
    }
}

fn route(kernel: &Kernel, generation: u64, mut message: Value) {
    if kernel.lock().generation != generation {
        return;
    }
    if let Some(method) = message.get("method").and_then(Value::as_str) {
        let method = method.to_owned();
        if message.get("id").is_some() {
            kernel.notify(ShellMessage::ProtocolError {
                message: crate::lang::tr_args("后台发来了请求 {{v0}}；协议里没有服务器到客户端的请求", &[&method]),
            });
            return;
        }
        // Notifications too must stay with their connection: a stale
        // reader of the socket a `kernel_restart` replaced must not
        // deliver into the new connection's window state.
        if {
            let inner = kernel.lock();
            inner.generation != generation || inner.initialized.is_none()
        } {
            return;
        }
        let params = message
            .get_mut("params")
            .map(Value::take)
            .unwrap_or(Value::Null);
        kernel.notify(ShellMessage::Notification { method, params });
        return;
    }
    if kernel.lock().generation != generation {
        return;
    }
    let waiter = message.get("id").and_then(Value::as_u64).and_then(|id| {
        let mut inner = kernel.lock();
        (inner.generation == generation)
            .then(|| inner.pending.remove(&id))
            .flatten()
    });
    let Some(waiter) = waiter else {
        let text = message.to_string();
        kernel.notify(ShellMessage::ProtocolError {
            message: crate::lang::tr_args(
                "后台的回复对应不上任何请求：{{v0}}",
                &[&text[..text.len().min(400)]],
            ),
        });
        return;
    };
    let reply = match message.get_mut("error") {
        Some(error) => Err(error.take()),
        None => Ok(message
            .get_mut("result")
            .map(Value::take)
            .unwrap_or(Value::Null)),
    };
    // The requester gave up only if its command was dropped.
    let _requester_gone = waiter.send(reply);
}

/// The reader hit EOF: the daemon closed this connection (drain, force-exit
/// or restart). Every waiter is answered; the window is told to show the
/// "connection ended, reconnect" state.
fn finish(app: &AppHandle, generation: u64) {
    let kernel = app.state::<Kernel>();
    let (quitting, waiters) = {
        let mut inner = kernel.lock();
        if inner.generation != generation {
            return;
        }
        inner.stdin = None;
        inner.initialized = None;
        inner.state = KernelState::Exited {
            code: None,
            signal: None,
            stderr_tail: crate::lang::tr("后台断开了连接"),
            log_path: String::new(),
        };
        (inner.quitting, inner.pending.drain().collect::<Vec<_>>())
    };
    for (_, waiter) in waiters {
        let _requester_gone = waiter.send(Err(shell_error("KERNEL_UNAVAILABLE", crate::lang::tr("后台断开了连接"))));
    }
    if quitting {
        app.exit(0);
        return;
    }
    kernel.notify(ShellMessage::KernelExited {
        code: None,
        signal: None,
        stderr_tail: crate::lang::tr("后台断开了连接"),
    });
}

/// The connection's state and its `initialize` result, for the window.
fn status(kernel: &Kernel) -> Value {
    let inner = kernel.lock();
    json!({"kernel": inner.state, "initialize": inner.initialized})
}

/// Why this method cannot come from WebView content: the native flows
/// that own it. The five originals are today's exact texts; the fallback
/// covers any method a future protocol revision adds to NATIVE_ONLY.
fn refusal(method: &str) -> String {
    match method {
        "initialize" => crate::lang::tr("initialize 由壳在订阅时发送"),
        "memory/decide" | "memory/revoke" => {
            crate::lang::tr_args("{{v0}} 只能经过壳的原生确认框（memory_decide_confirmed）", &[method])
        }
        "session/delete" => crate::lang::tr("session/delete 只能经过壳的原生确认框（session_delete_confirmed）"),
        "daemon/shutdown" => crate::lang::tr("daemon/shutdown 只能经过壳的原生确认流程（service_request_stop）"),
        _ => crate::lang::tr_args("{{v0}} 只能经过壳的原生流程", &[method]),
    }
}

#[tauri::command]
pub async fn kernel_request(
    kernel: State<'_, Kernel>,
    method: String,
    params: Value,
) -> Result<Value, Value> {
    // The WebView may never reach native-only methods directly: the
    // kernel-generated table decides, and the refusal text stays the
    // per-method guidance of today's behavior.
    if method == crate::protocol_generated::HANDSHAKE_METHOD
        || crate::protocol_generated::NATIVE_ONLY.contains(&method.as_str())
    {
        return Err(shell_error("SHELL_REFUSED", refusal(&method)));
    }
    kernel.request(&method, params).await
}

/// Registers the window's channel (a reload replaces it) and initializes
/// the daemon once with the window's client info and protocol version.
#[tauri::command]
pub async fn kernel_subscribe(
    kernel: State<'_, Kernel>,
    service: State<'_, crate::service::Service>,
    channel: Channel<ShellMessage>,
    client: Value,
) -> Result<Value, Value> {
    let mut running = {
        let mut inner = kernel.lock();
        inner.client = Some(client);
        // Deliver every staged notification click exactly once now that
        // the channel exists (they were tapped before the webview
        // subscribed — cold start or early activation).
        let staged: Vec<Value> = std::mem::take(&mut inner.staged_taps);
        if !staged.is_empty() {
            // Cold-start clicks belong to THIS activation exactly like
            // live ones — the epoch marker must be recorded through the
            // same path or a same-activation reopen would be mislabeled
            // independent.
            inner.tap_epoch = Some(inner.activation_epoch);
        }
        for userinfo in staged {
            if let Err(error) = channel.send(ShellMessage::NotifyTap {
                userinfo: userinfo.clone(),
            }) {
                eprintln!("ruagent-desktop: cannot deliver a staged notification click: {error}");
                inner.staged_taps.push(userinfo);
            }
        }
        inner.channel = Some(channel);
        inner.stdin.is_some()
    };
    // Cold-start race: the subscription arrived while the startup thread
    // is still deciding the first connection. Wait — bounded — for its
    // completion instead of settling on the never-attempted failure
    // placeholder. The wait is on the NOTIFY, not a poll, and it can
    // never deadlock: the startup thread always fires it exactly once.
    if !running && kernel.lock().startup_pending {
        // Register the waiter BEFORE re-checking: notify_waiters() with no
        // registered waiter is lost, so a completion landing between the
        // first check and the registration must still be observed. The
        // re-check after enable() closes that window completely.
        let notified = kernel.startup_done.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if kernel.lock().startup_pending {
            let timeout = std::time::Duration::from_secs(120);
            let _ = tokio::time::timeout(timeout, notified).await;
        }
        running = kernel.lock().stdin.is_some();
    }
    if running {
        let _ = kernel.initialize(&service).await;
    }
    Ok(status(&kernel))
}

/// "重启" is now "reconnect": the shell never starts the daemon itself —
/// a missing socket is a LaunchAgent problem, not a restart (plan §10.2).
#[tauri::command]
pub async fn kernel_restart(app: AppHandle, kernel: State<'_, Kernel>) -> Result<Value, Value> {
    {
        let inner = kernel.lock();
        if !inner.path_fixed {
            return Err(shell_error(
                "SHELL_REFUSED",
                crate::lang::tr("PATH 没有修复成功，请修复登录 shell 配置后重新打开应用"),
            ));
        }
        if inner.startup_pending {
            return Err(shell_error("SHELL_REFUSED", crate::lang::tr("首次启动仍在进行，请稍后重试")));
        }
    }
    let service = app.state::<crate::service::Service>();
    let _one = kernel.initializing.lock().await;
    let handle = app.clone();
    let current_pid = tokio::task::spawn_blocking(move || {
        let service = handle.state::<crate::service::Service>();
        service.connection_ready()?;
        Ok::<_, crate::service::ServiceState>(service.collect_state().daemon_pid)
    })
    .await
    .map_err(|error| shell_error("KERNEL_UNAVAILABLE", error.to_string()))?;
    match current_pid {
        Ok(pid) => {
            let inner = kernel.lock();
            if inner.initialized.is_some()
                && pid.map(u64::from)
                    == inner
                        .initialized
                        .as_ref()
                        .and_then(|value| value.get("pid"))
                        .and_then(Value::as_u64)
            {
                return Ok(json!({"kernel": inner.state, "initialize": inner.initialized}));
            }
        }
        Err(state) => {
            kernel.disconnect(KernelState::Blocked {
                service: Box::new(state),
                message: None,
            });
            kernel.notify(ShellMessage::Status {
                status: status(&kernel),
            });
            return Ok(status(&kernel));
        }
    }
    kernel.disconnect(KernelState::Connecting);
    let handle = app.clone();
    let outcome = tokio::task::spawn_blocking(move || handle.state::<Kernel>().connect(&handle))
        .await
        .map_err(|error| error.to_string())
        .and_then(|result| result);
    if let Err(message) = outcome {
        if !matches!(kernel.lock().state, KernelState::Blocked { .. }) {
            kernel.disconnect(KernelState::Failed { message });
        }
        kernel.notify(ShellMessage::Status {
            status: status(&kernel),
        });
        return Ok(status(&kernel));
    }
    drop(_one);
    let outcome = kernel.initialize(&service).await;
    let result = status(&kernel);
    kernel.notify(ShellMessage::Status {
        status: result.clone(),
    });
    outcome?;
    Ok(result)
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MemoryAction {
    Accept,
    Reject,
    Revoke,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MemoryDecision {
    session_id: String,
    id: String,
    #[serde(default)]
    scope: Option<String>,
    action: MemoryAction,
}

/// The dialog preparation of `memory_decide_confirmed` as a pure
/// function: the memory/show record carries `ref` (the wire row key),
/// never `reference` — composing from the wrong key or without one is
/// a KERNEL_UNAVAILABLE refusal, never a guessed dialog.
fn prepare_memory_decision(
    language: crate::ui_prefs::Language,
    entry: &Value,
    action: MemoryAction,
) -> Result<(String, crate::memory_dialog::Composed), Value> {
    let text = |key: &str| entry.get(key).and_then(Value::as_str).unwrap_or("");
    let reference = text("ref").to_owned();
    if reference.is_empty() {
        return Err(shell_error(
            "KERNEL_UNAVAILABLE",
            crate::lang::tr_args("memory/show 的结果没有 ref：{{v0}}", &[&entry.to_string()]),
        ));
    }
    let action = match action {
        MemoryAction::Accept => crate::memory_dialog::MemoryActionKind::Accept,
        MemoryAction::Reject => crate::memory_dialog::MemoryActionKind::Reject,
        MemoryAction::Revoke => crate::memory_dialog::MemoryActionKind::Revoke,
    };
    Ok((
        reference.clone(),
        crate::memory_dialog::compose(
            language,
            action,
            text("kind"),
            text("title"),
            &reference,
        ),
    ))
}

/// D3: the dialog text comes from the kernel's own record of the entry
/// (`memory/show`), not from the WebView; only a click on the native
/// dialog's confirm button forwards `userConfirmed: true`.
#[tauri::command]
pub async fn memory_decide_confirmed(
    app: AppHandle,
    kernel: State<'_, Kernel>,
    params: MemoryDecision,
) -> Result<Value, Value> {
    let mut show = json!({"sessionId": params.session_id, "id": params.id});
    if let Some(scope) = &params.scope {
        show["scope"] = json!(scope);
    }
    let entry = kernel.request("memory/show", show).await?;
    let (reference, composed) =
        prepare_memory_decision(crate::ui_prefs::effective_language(), &entry, params.action)?;
    let message = composed.message.clone();
    let (answer, answered) = oneshot::channel();
    let mut dialog = app
        .dialog()
        .message(message)
        .title(composed.heading.clone())
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom(
            composed.verb.clone(),
            composed.cancel.clone(),
        ));
    if let Some(window) = app.get_webview_window("main") {
        dialog = dialog.parent(&window);
    }
    dialog.show(move |confirmed| {
        let _waiter_gone = answer.send(confirmed);
    });
    let confirmed = answered
        .await
        .map_err(|_| shell_error("SHELL_REFUSED", crate::lang::tr("确认框没有返回结果")))?;
    if !confirmed {
        return Ok(json!({"cancelled": true}));
    }
    let mut decide =
        json!({"sessionId": params.session_id, "id": reference, "userConfirmed": true});
    if let Some(scope) = &params.scope {
        decide["scope"] = json!(scope);
    }
    let method = match params.action {
        MemoryAction::Revoke => "memory/revoke",
        action => {
            decide["accept"] = json!(matches!(action, MemoryAction::Accept));
            "memory/decide"
        }
    };
    let result = kernel.request(method, decide).await?;
    Ok(json!({"cancelled": false, "result": result}))
}

/// The window confirmed a quit. "仅退出" arrives with `closeAll: false`:
/// the socket closes and the app exits — every session stays hosted in the
/// daemon. "全部关闭并退出" already sent `session/close` per session from
/// the WebView, so this entry is the same disconnect.
#[tauri::command]
pub fn quit_confirmed(app: AppHandle, kernel: State<'_, Kernel>) {
    kernel.quit(&app);
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionDeleteRequest {
    project_key: String,
    session_id: String,
}

fn report_facts(
    language: crate::ui_prefs::Language,
    report: &Value,
) -> Result<crate::session_dialog::DeleteFacts, Value> {
    let text = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    let kind = match text(report, "kind").as_deref() {
        Some("plain") => "plain",
        Some("ready") => "ready",
        Some("unmerged") => "unmerged",
        Some("dirty") => "dirty",
        other => {
            return Err(shell_error(
                "KERNEL_UNAVAILABLE",
                crate::lang::tr_args("session/delete 报告的 kind 无法识别：{{v0}}", &[&format!("{other:?}")]),
            ));
        }
    };
    let title = text(report, "title")
        .unwrap_or_else(|| crate::lang::tr_in(language, "未命名会话", &[]));
    let isolated = report.get("checkout").and_then(|checkout| {
        if checkout.is_null() {
            return None;
        }
        let list = |key: &str| -> (Vec<String>, usize) {
            let entries = checkout
                .get(key)
                .and_then(Value::as_array)
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(|entry| entry.as_str().map(str::to_owned))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let total_key = format!("{key}Total");
            let total = checkout
                .get(&total_key)
                .and_then(Value::as_u64)
                .map(|total| total as usize)
                .unwrap_or(entries.len());
            (entries, total)
        };
        let (dirty, dirty_total) = list("dirty");
        let (ignored, ignored_total) = list("ignored");
        let target_line = checkout.get("target").and_then(|target| {
            let name = target.get("name").and_then(Value::as_str)?;
            let oid = target.get("oid").and_then(Value::as_str)?;
            let ahead = checkout
                .get("ahead")
                .and_then(Value::as_u64)
                .map(|ahead| crate::lang::tr_in(language, "，领先 {{v0}} 个提交", &[&ahead.to_string()]))
                .unwrap_or_default();
            Some(crate::lang::tr_in(language, "主目录 {{v0}} 在 {{v1}}{{v2}}", &[name, oid, &ahead]))
        });
        Some(crate::session_dialog::IsolatedFacts {
            present: text(checkout, "state").as_deref() == Some("present"),
            branch: text(checkout, "branch").unwrap_or_default(),
            tip: checkout
                .get("tip")
                .and_then(|tip| if tip.is_null() { None } else { tip.as_str() })
                .map(str::to_owned),
            target_line,
            proven: checkout
                .get("proven")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            unproven_reason: text(checkout, "unprovenReason"),
            dirty,
            dirty_total,
            ignored,
            ignored_total,
        })
    });
    Ok(crate::session_dialog::DeleteFacts {
        kind,
        title,
        isolated,
    })
}

/// D3 for session deletion: the dialog text comes only from the kernel's
/// own inspect report, the click is matched strictly by custom button
/// labels, and the confirmation rides the kernel's state digest. A changed
/// digest re-opens the dialog with fresh facts; anything unrecognized —
/// cancel, close, unexpected values — sends no request.
#[tauri::command]
pub async fn session_delete_confirmed(
    app: AppHandle,
    kernel: State<'_, Kernel>,
    params: SessionDeleteRequest,
) -> Result<Value, Value> {
    loop {
        let inspected = kernel
            .request(
                "session/delete",
                json!({
                    "projectKey": params.project_key,
                    "sessionId": params.session_id,
                    "inspect": true,
                }),
            )
            .await?;
        let report = inspected
            .get("report")
            .cloned()
            .ok_or_else(|| shell_error("KERNEL_UNAVAILABLE", crate::lang::tr("session/delete inspect 没有报告")))?;
        let language = crate::ui_prefs::effective_language();
        let facts = report_facts(language, &report)?;
        let composed = crate::session_dialog::compose(language, &facts);
        let digest = report
            .get("digest")
            .and_then(Value::as_str)
            .map(str::to_owned);
        // v1 sessions have no digest: the bare semantics of before — one
        // native confirmation, then delete.
        let use_digest = digest.is_some() || facts.isolated.is_some();
        let (answer, answered) = oneshot::channel();
        let mut dialog = app
            .dialog()
            .message(composed.message.clone())
            .title(composed.heading.clone())
            .kind(MessageDialogKind::Warning);
        dialog = if composed.branch_choice {
            dialog.buttons(MessageDialogButtons::YesNoCancelCustom(
                composed.keep_branch.clone().unwrap_or_default(),
                composed.delete_branch.clone().unwrap_or_default(),
                composed.cancel.clone(),
            ))
        } else {
            dialog.buttons(MessageDialogButtons::OkCancelCustom(
                composed.confirm.clone(),
                composed.cancel.clone(),
            ))
        };
        if let Some(window) = app.get_webview_window("main") {
            dialog = dialog.parent(&window);
        }
        dialog.show_with_result(move |result| {
            let label = match result {
                tauri_plugin_dialog::MessageDialogResult::Custom(label) => label,
                _ => String::new(),
            };
            let _waiter_gone = answer.send(label);
        });
        let clicked = answered
            .await
            .map_err(|_| shell_error("SHELL_REFUSED", crate::lang::tr("确认框没有返回结果")))?;
        let decision = crate::session_dialog::decide(&composed, &clicked);
        if decision == crate::session_dialog::Decision::Cancelled {
            return Ok(json!({"cancelled": true}));
        }
        let branch = match decision {
            crate::session_dialog::Decision::KeepBranch => Some("keep"),
            crate::session_dialog::Decision::DeleteBranch => Some("delete"),
            _ => None,
        };
        let payload = if use_digest {
            let digest = digest.clone().ok_or_else(|| {
                shell_error("KERNEL_UNAVAILABLE", crate::lang::tr("隔离会话的删除报告缺少 digest"))
            })?;
            let mut confirm = json!({"digest": digest});
            if let Some(b) = branch {
                confirm["branch"] = json!(b);
            }
            json!({
                "projectKey": params.project_key,
                "sessionId": params.session_id,
                "confirm": confirm,
            })
        } else {
            json!({
                "projectKey": params.project_key,
                "sessionId": params.session_id,
            })
        };
        match kernel.request("session/delete", payload).await {
            Ok(result) => return Ok(json!({"cancelled": false, "result": result})),
            Err(error) => {
                let changed = error.pointer("/data/code").and_then(Value::as_str)
                    == Some("CONFIRMATION_REQUIRED")
                    && error
                        .pointer("/data/deleteReport/changed")
                        .and_then(Value::as_bool)
                        == Some(true);
                if changed {
                    // Facts changed between inspection and confirmation:
                    // re-inspect and re-ask; nothing was deleted.
                    continue;
                }
                return Err(error);
            }
        }
    }
}

#[cfg(test)]
mod mapping_tests {
    //! The wire-report → dialog-facts mapping of `session_delete_confirmed`:
    //! kind decoding, isolated checkout decoding with capped lists, unknown
    //! kinds refused as KERNEL_UNAVAILABLE (never a guessed dialog), and the
    //! composed dialog matching the plan's copy.
    use super::*;

    fn report(json: Value) -> Result<crate::session_dialog::DeleteFacts, Value> {
        report_facts(crate::ui_prefs::Language::Zh, &json)
    }

    #[test]
    fn plain_and_ready_kinds_decode_without_checkout() {
        for kind in ["plain", "ready", "unmerged", "dirty"] {
            let facts = report(json!({"kind": kind, "title": "T", "digest": "d"})).unwrap();
            assert_eq!(facts.kind, kind);
            assert_eq!(facts.title, "T");
            assert!(facts.isolated.is_none());
        }
    }

    #[test]
    fn unknown_kind_is_refused_not_guessed() {
        let err = match report(json!({"kind": "half-deleted", "title": "T"})) {
            Err(error) => error,
            Ok(_) => panic!("an unknown kind must be refused"),
        };
        assert_eq!(err["data"]["code"], "KERNEL_UNAVAILABLE");
        assert!(
            err["message"].as_str().unwrap().contains("half-deleted"),
            "the refusal names the unrecognized kind"
        );
    }

    #[test]
    fn missing_title_falls_back_but_never_drops_kind() {
        let facts = report(json!({"kind": "ready"})).unwrap();
        assert_eq!(facts.title, "未命名会话");
    }

    #[test]
    fn isolated_facts_decode_capped_lists_and_target_line() {
        let facts = report(json!({
            "kind": "dirty",
            "title": "T",
            "checkout": {
                "state": "present",
                "branch": "ruagent/x",
                "tip": "abc",
                "ahead": 3,
                "proven": false,
                "unprovenReason": "分支未合入主干",
                "target": {"name": "main", "oid": "deadbeef"},
                "dirty": ["M a", "?? b"],
                "dirtyTotal": 5,
                "ignored": ["target/"],
                "ignoredTotal": 1
            }
        }))
        .unwrap();
        let iso = facts.isolated.expect("isolated facts decode");
        assert!(iso.present);
        assert_eq!(iso.branch, "ruagent/x");
        assert_eq!(iso.tip.as_deref(), Some("abc"));
        assert!(!iso.proven);
        assert_eq!(iso.unproven_reason.as_deref(), Some("分支未合入主干"));
        assert_eq!(iso.dirty, vec!["M a", "?? b"]);
        assert_eq!(
            iso.dirty_total, 5,
            "the kernel's capped total wins over the visible entries"
        );
        assert_eq!(iso.ignored_total, 1);
        assert_eq!(
            iso.target_line.as_deref(),
            Some("主目录 main 在 deadbeef，领先 3 个提交")
        );
    }

    #[test]
    fn memory_decision_composes_from_ref_for_all_three_actions() {
        // The wire row key is `ref`; composing from `reference` (the
        // old key) produced an empty reference and refused every
        // dialog — regression coverage for all three actions.
        let entry = json!({
            "ref": "project:k:p0003",
            "kind": "proposal",
            "title": "建议标题",
        });
        for (action, verb) in [
            (MemoryAction::Accept, "接受"),
            (MemoryAction::Reject, "拒绝"),
            (MemoryAction::Revoke, "撤销规则"),
        ] {
            let (reference, composed) = prepare_memory_decision(crate::ui_prefs::Language::Zh, &entry, action)
                .unwrap_or_else(|error| panic!("composes: {error}"));
            assert_eq!(reference, "project:k:p0003");
            assert_eq!(composed.verb, verb);
            assert!(
                composed.message.contains("记忆引用：project:k:p0003"),
                "the composed dialog quotes the wire ref verbatim: {}",
                composed.message
            );
            assert!(
                composed.message.contains("记忆条目：建议标题"),
                "{}",
                composed.message
            );
        }
    }

    #[test]
    fn memory_decision_without_ref_is_refused_not_guessed() {
        let error = prepare_memory_decision(crate::ui_prefs::Language::Zh, &json!({"kind": "rule", "title": "t"}), MemoryAction::Accept)
            .err()
            .expect("a record without ref never composes");
        assert_eq!(error["data"]["code"], "KERNEL_UNAVAILABLE");
    }

    #[test]
    fn null_tip_stays_null_and_absent_totals_default_to_list_len() {
        let facts = report(json!({
            "kind": "unmerged",
            "title": "T",
            "checkout": {
                "state": "present",
                "branch": "ruagent/x",
                "tip": null,
                "proven": true,
                "dirty": ["M a"]
            }
        }))
        .unwrap();
        let iso = facts.isolated.unwrap();
        assert_eq!(iso.tip, None);
        assert_eq!(
            iso.dirty_total, 1,
            "without a total the visible list length is the count"
        );
    }

    #[test]
    fn null_checkout_means_not_isolated() {
        let facts = report(json!({"kind": "ready", "title": "T", "checkout": null})).unwrap();
        assert!(facts.isolated.is_none());
    }

    /// End-to-end at the shell seam: wire report → facts → composed dialog
    /// → strict label decision → the exact confirm payload branch choice.
    #[test]
    fn wire_to_compose_to_decision_matches_plan_copy() {
        let facts = report(json!({
            "kind": "dirty",
            "title": "重写登录",
            "checkout": {
                "state": "present",
                "branch": "ruagent/sid",
                "tip": "abc",
                "proven": false,
                "unprovenReason": "检出还有未提交的改动",
                "dirty": ["M login.rs"],
                "dirtyTotal": 1,
                "ignored": [],
                "ignoredTotal": 0
            }
        }))
        .unwrap();
        let composed = crate::session_dialog::compose(crate::ui_prefs::Language::Zh, &facts);
        assert!(
            composed.branch_choice,
            "an unproven branch offers the three-way choice"
        );
        assert!(
            composed.message.contains("重写登录"),
            "the dialog names the session"
        );
        // The plain confirm label decides nothing in a three-way dialog.
        assert_eq!(
            crate::session_dialog::decide(&composed, "删除"),
            crate::session_dialog::Decision::Cancelled
        );
        assert_eq!(
            crate::session_dialog::decide(&composed, &composed.keep_branch.clone().unwrap()),
            crate::session_dialog::Decision::KeepBranch
        );
        assert_eq!(
            crate::session_dialog::decide(&composed, &composed.delete_branch.clone().unwrap()),
            crate::session_dialog::Decision::DeleteBranch
        );
        // The proven case has no three-way choice: one confirm button.
        let proven = crate::session_dialog::DeleteFacts {
            kind: facts.kind,
            title: facts.title.clone(),
            isolated: facts.isolated.map(|mut iso| {
                iso.proven = true;
                iso.unproven_reason = None;
                iso
            }),
        };
        let composed = crate::session_dialog::compose(crate::ui_prefs::Language::Zh, &proven);
        assert!(!composed.branch_choice);
        assert_eq!(
            crate::session_dialog::decide(&composed, &composed.confirm),
            crate::session_dialog::Decision::Confirm
        );
    }

    /// The dirty-and-proven wire shape end to end (needs_choice == false
    /// in `src/session/delete.rs`): the report decodes dirty with proven, the
    /// dialog is the single confirm button — never the three-way choice
    /// — and the only reachable decision is plain Confirm, which the
    /// sender maps to a payload WITHOUT any `branch` key. A stray
    /// `branch` here would be INVALID_PARAMS kernel-side; the mapping
    /// chain cannot emit one because neither KeepBranch nor DeleteBranch
    /// is reachable, and Confirm maps to no branch at the exact seam
    /// where the payload is built (the `branch` match arm only yields
    /// Some for the two branch decisions).
    #[test]
    fn dirty_proven_wire_maps_to_branchless_confirm() {
        let facts = report(json!({
            "kind": "dirty",
            "title": "改了一半",
            "checkout": {
                "state": "present",
                "branch": "refs/heads/ruagent/sid",
                "tip": "abc",
                "proven": true,
                "target": {"name": "main", "oid": "deadbeef"},
                "dirty": ["M a.rs"],
                "dirtyTotal": 1,
                "ignored": [],
                "ignoredTotal": 0
            }
        }))
        .unwrap();
        let iso = facts.isolated.as_ref().expect("isolated facts decode");
        assert!(iso.proven, "the wire proven flag decodes");
        assert_eq!(iso.dirty_total, 1, "the session is dirty");
        let composed = crate::session_dialog::compose(crate::ui_prefs::Language::Zh, &facts);
        assert!(
            !composed.branch_choice,
            "dirty && proven never offers a branch choice — the kernel would reject it"
        );
        assert_eq!(composed.confirm, "丢弃并删除");
        // Every reachable label yields either Confirm or Cancelled —
        // never a branch decision.
        for label in [
            "删除",
            "丢弃并删除",
            "取消",
            "只删目录和会话，保留分支",
            "连分支一起彻底删掉",
            "Yes",
            "",
        ] {
            let decision = crate::session_dialog::decide(&composed, label);
            assert!(
                matches!(
                    decision,
                    crate::session_dialog::Decision::Confirm
                        | crate::session_dialog::Decision::Cancelled
                ),
                "label {label:?} must never map to a branch decision: {decision:?}"
            );
        }
        assert_eq!(
            crate::session_dialog::decide(&composed, "丢弃并删除"),
            crate::session_dialog::Decision::Confirm
        );
        // The sender seam: Confirm is the decision whose payload carries
        // no branch key — mirror of the `branch` match in
        // session_delete_confirmed.
        let branch: Option<&str> = match crate::session_dialog::decide(&composed, "丢弃并删除")
        {
            crate::session_dialog::Decision::KeepBranch => Some("keep"),
            crate::session_dialog::Decision::DeleteBranch => Some("delete"),
            _ => None,
        };
        assert_eq!(
            branch, None,
            "the dirty-proven confirm carries no branch parameter"
        );
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn business_requests_and_notifications_wait_for_validated_initialize() {
        tauri::async_runtime::block_on(async {
            let kernel = Kernel::new();
            let (sender, receiver) = mpsc::channel();
            let delivered = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let count = delivered.clone();
            {
                let mut inner = kernel.lock();
                inner.stdin = Some(sender);
                inner.state = KernelState::Connecting;
                inner.channel = Some(Channel::new(move |_| {
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                }));
            }
            let refused = kernel.request("project/list", json!({})).await.unwrap_err();
            assert_eq!(refused["data"]["code"], "SHELL_REFUSED");
            assert!(receiver.try_recv().is_err());
            let (reply, response) = oneshot::channel();
            kernel.lock().pending.insert(1, reply);
            route(&kernel, 0, json!({"id":1,"result":{"protocolVersion":8}}));
            assert!(response.await.unwrap().is_ok());
            route(&kernel, 0, json!({"method":"catalog/changed","params":{}}));
            assert_eq!(delivered.load(std::sync::atomic::Ordering::SeqCst), 0);
            kernel.lock().initialized = Some(json!({"protocolVersion":8}));
            route(&kernel, 0, json!({"method":"catalog/changed","params":{}}));
            assert_eq!(delivered.load(std::sync::atomic::Ordering::SeqCst), 1);
            route(&kernel, 1, json!({"method":"catalog/changed","params":{}}));
            assert_eq!(delivered.load(std::sync::atomic::Ordering::SeqCst), 1);
            kernel.disconnect(KernelState::Connecting);
            assert!(kernel.request("project/list", json!({})).await.is_err());
            assert!(receiver.try_recv().is_err());
        });
    }

    #[test]
    fn reopen_correlation_follows_activation_epochs_not_wall_clock() {
        // The production decision path: tap — hide — independent Dock
        // reopen must NOT inherit the click; a tap of the activation the
        // reopen belongs to must mark it, exactly once, in EITHER
        // arrival order.
        let kernel = Kernel::new();
        // Tap while the app is visible, then the user hides the window
        // and later clicks the Dock independently: no correlation.
        kernel.notify_tap(serde_json::json!({"sid": "s1", "pk": "p1"}));
        kernel.note_deactivated();
        assert!(
            !kernel.take_reopen_correlation(),
            "a tap of the previous activation must never label an independent reopen"
        );
        // Tap while hidden (this activation's cause), both orders:
        // reopen-first then tap — the reopen already reported false and
        // the tap still routes; tap-first — the reopen is click-caused.
        kernel.notify_tap(serde_json::json!({"sid": "s2", "pk": "p1"}));
        assert!(
            kernel.take_reopen_correlation(),
            "the tap of this activation labels its reopen"
        );
        // Consumed exactly once: nothing carries to the NEXT reopen.
        kernel.note_deactivated();
        assert!(
            !kernel.take_reopen_correlation(),
            "the correlation is consumed with its activation"
        );
    }
}
