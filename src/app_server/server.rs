use crate::config::AppConfig;
use crate::host::{BootstrapError, OpenSession, SessionHost, open_session_runtime};
use crate::project::{ProjectIdentity, RuagentPaths};
use crate::protocol::{ErrorCode, RpcError};
use crate::session::{SessionGuard, SessionMetadata};
use crate::worker::runtime::FrontendGuard;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

/// One session this server hosts. The guard counts the clients as the
/// worker's frontend while the host lives (plan §9.2): no attach counting —
/// a daemon session keeps its frontend through disconnects, so pending
/// worker questions stay answerable by the next client that attaches. The
/// guard is released only by orderly close (`run_close`), never by a
/// disconnect or a process-level `daemon/forceExit`.
pub(crate) struct Hosted {
    pub(crate) host: SessionHost,
    /// Whether this session is a source project's dream session (§3.2):
    /// no resident frontend guard — each live subscription holds its
    /// own, released with its forwarding task.
    pub(crate) dream: bool,
    pub(crate) frontend: Mutex<Option<FrontendGuard>>,
    /// `session/create` registers the host before its first turn starts;
    /// while false every external visibility point hides the session
    /// (`SESSION_NOT_HOSTED` on lookup, no listing, no catalog entry).
    dispatchable: AtomicBool,
    /// The close coordinator slot (plan §9.3): read and written only under
    /// the host's `busy` mutex — `request_close` enters through
    /// `host.under_busy_lock`.
    pub(crate) close: Mutex<CloseSlot>,
}

pub(crate) enum CloseSlot {
    Idle,
    /// A daemon-owned runner is finishing the session; waiters share its
    /// result through `notify` + `result`.
    Running(Arc<CloseShared>),
    /// Finished. `Err` is retryable only when the gate did not advance
    /// (`close_with_outcome` Busy race); a new `request_close` takes over as
    /// runner under the same fence.
    Done(Result<Option<String>, String>),
}

pub(crate) struct CloseShared {
    pub(crate) notify: tokio::sync::Notify,
    pub(crate) result: Mutex<Option<Result<Option<String>, String>>>,
}

pub(crate) enum CloseAdmission {
    /// This call spawned the runner task; the returned shared state
    /// carries the eventual outcome.
    Runner(Arc<CloseShared>),
    /// Another close is in flight or done; wait on or reuse the shared
    /// result.
    Waiter(Arc<CloseShared>),
    /// The close state was `Done(Ok)` already; the warning travels so a
    /// re-entered close still reports what the first close saw.
    AlreadyClosed(Option<String>),
}

impl Hosted {
    pub(crate) fn mark_ready(&self) {
        self.dispatchable.store(true, Ordering::Release);
    }

    pub(crate) fn dispatchable(&self) -> bool {
        self.dispatchable.load(Ordering::Acquire)
    }

    /// The admission point of `session/close` (plan §9.3): inside the host
    /// `busy` mutex it refuses a running turn/admin unless `cancel_workers`,
    /// sets the `closing` fence, then opens or reuses the close slot.
    pub(crate) fn request_close(&self, cancel_workers: bool) -> Result<CloseAdmission, RpcError> {
        self.host
            .close_admission(cancel_workers, || {
                let mut slot = self
                    .close
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match &*slot {
                    CloseSlot::Idle => {
                        let shared = Arc::new(CloseShared {
                            notify: tokio::sync::Notify::new(),
                            result: Mutex::new(None),
                        });
                        *slot = CloseSlot::Running(shared.clone());
                        Ok(CloseAdmission::Runner(shared))
                    }
                    CloseSlot::Running(shared) => Ok(CloseAdmission::Waiter(shared.clone())),
                    CloseSlot::Done(Ok(warning)) => {
                        Ok(CloseAdmission::AlreadyClosed(warning.clone()))
                    }
                    // A failed close keeps `closing` set; the next caller
                    // becomes the new runner under the same fence.
                    CloseSlot::Done(Err(_)) => {
                        let shared = Arc::new(CloseShared {
                            notify: tokio::sync::Notify::new(),
                            result: Mutex::new(None),
                        });
                        *slot = CloseSlot::Running(shared.clone());
                        Ok(CloseAdmission::Runner(shared))
                    }
                }
            })
            .map_err(|error| match error {
                crate::host::HostError::TurnRunning => RpcError::server(
                    ErrorCode::TurnRunning,
                    "a turn or worker operation is running; close with cancelWorkers to stop it",
                ),
                other => RpcError::kernel(other.to_string()),
            })?
    }
}

/// A project's configuration and the model it opens sessions with.
pub(crate) struct Configured {
    pub(crate) config: AppConfig,
    pub(crate) model_config: crate::config::ModelConfig,
    pub(crate) identity: crate::config::ModelIdentity,
}

/// The session registry of one app-server process.
pub(crate) struct Server {
    pub(crate) paths: RuagentPaths,
    sessions: Mutex<HashMap<String, Arc<Hosted>>>,
    /// Serializes `session/create`, `session/open`, the registry removal in
    /// `session/close` and the session/project enumeration, so a `Starting`
    /// create is never visible to a list (plan §8.3).
    pub(crate) opening: tokio::sync::Mutex<()>,
    /// SIGTERM or `daemon/forceExit` has fenced new work (plan §9.3/§9.4);
    /// shared with every host so per-host admission fences too.
    draining: Arc<AtomicBool>,
    /// Internal drain trigger: `daemon/shutdown` and the signal forwarder
    /// both notify this; the serve loop drains on it. One permit is all
    /// that is needed — the retry semantic is idempotent.
    drain_trigger: Arc<tokio::sync::Notify>,
    /// Daemon-wide state (device pairing, grants, remote listener); `None`
    /// for the stdio sidecar.
    daemon: Option<Arc<crate::daemon::Daemon>>,
    /// Live connections, for `catalog/changed` and revocation disconnects.
    connections: Mutex<HashMap<u64, Weak<super::connection::Connection>>>,
    /// Bounds concurrent bulk disk reads (cold history pages and
    /// `worker/list`) across ALL connections of this server: at most two
    /// whole-file parses or per-id record scans at once; everything else
    /// is a queued future. Live-memory projections, single-record reads
    /// and recoveries never queue here.
    pub(crate) bulk_reads: Arc<tokio::sync::Semaphore>,
    /// The dreaming runner once it started (§3.5): `dream/run` and
    /// `dream/configure` wake it. A Weak — the runner's dispatch loop
    /// holds the server, a strong back-reference would cycle.
    dream_runner: Mutex<Option<Weak<super::dream_runner::DreamRunner>>>,
    /// The server-wide worker-activity lookback registry (design §6):
    /// `(project key, task id)` singleflight across every host of this
    /// server — forked sessions sharing one task's membership included
    /// — with generations held only weakly so the server never anchors
    /// them beyond their real users.
    pub(crate) activity: Arc<crate::worker::lookback::cache::ActivityRegistry>,
    /// Terminal-state notifications (plan stop-notifications): installed
    /// by the daemon at startup. The stdio sidecar and standalone hosts
    /// have none — notifications are a daemon feature.
    notify: Mutex<Option<Arc<crate::notify::deliver::NotifyCenter>>>,
}

/// At most one cold page parse and one full worker list scan in flight.
const BULK_READ_PERMITS: usize = 2;

impl Server {
    pub(crate) fn new(paths: RuagentPaths) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            opening: tokio::sync::Mutex::new(()),
            draining: Arc::new(AtomicBool::new(false)),
            drain_trigger: Arc::new(tokio::sync::Notify::new()),
            daemon: None,
            connections: Mutex::new(HashMap::new()),
            bulk_reads: Arc::new(tokio::sync::Semaphore::new(BULK_READ_PERMITS)),
            dream_runner: Mutex::new(None),
            activity: Arc::new(crate::worker::lookback::cache::ActivityRegistry::new(
                paths.clone(),
            )),
            paths,
            notify: Mutex::new(None),
        }
    }

    /// Installed exactly once by `dream_runner::start` (§3.5).
    pub(crate) fn install_dream_runner(&self, runner: &Arc<super::dream_runner::DreamRunner>) {
        *self
            .dream_runner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::downgrade(runner));
    }

    /// The live dreaming runner, if the daemon started it. The legacy
    /// stdio sidecar has none — dreaming is daemon infrastructure.
    pub(crate) fn dream_runner(&self) -> Option<Arc<super::dream_runner::DreamRunner>> {
        self.dream_runner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(Weak::upgrade)
    }

    pub(crate) fn with_daemon(paths: RuagentPaths, daemon: Arc<crate::daemon::Daemon>) -> Self {
        let mut server = Self::new(paths);
        server.daemon = Some(daemon);
        server
    }

    pub(crate) fn daemon(&self) -> Option<&Arc<crate::daemon::Daemon>> {
        self.daemon.as_ref()
    }

    /// Installed once at daemon startup (`notify::deliver::start`).
    pub(crate) fn install_notify(&self, center: crate::notify::deliver::NotifyCenter) {
        *self
            .notify
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(center));
    }

    pub(crate) fn notify_center(&self) -> Option<Arc<crate::notify::deliver::NotifyCenter>> {
        self.notify
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Runs a disk-heavy read on the blocking pool under one of the
    /// server's few bulk-read permits. The permit moves into the closure
    /// and is dropped after everything the closure allocated — an early
    /// error return releases it the same way.
    // RpcError is large everywhere in this crate; the read closure is
    // where clippy counts it anew.
    #[allow(clippy::result_large_err)]
    pub(crate) async fn bounded_read<T: Send + 'static>(
        &self,
        label: &'static str,
        read: impl FnOnce() -> Result<T, RpcError> + Send + 'static,
    ) -> Result<T, RpcError> {
        let permit = self
            .bulk_reads
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| RpcError::kernel("bulk read limiter closed"))?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            read()
        })
        .await
        .map_err(|error| RpcError::kernel(format!("{label}: {error}")))?
    }

    pub(crate) fn role(&self) -> String {
        if self.daemon.is_some() {
            "daemon".to_owned()
        } else {
            "stdio".to_owned()
        }
    }

    pub(crate) fn draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }

    pub(crate) fn set_draining(&self) {
        self.draining.store(true, Ordering::Release);
    }

    /// Wakes the serve loop's drain: the internal equivalent of SIGTERM,
    /// used by `daemon/shutdown` and the signal forwarder. Never raises a
    /// signal. Returns the PRE-trigger draining state atomically (the
    /// swap), so the admitted caller can report honestly whether it was
    /// the first drain or a retry — no separate read, no stored state.
    /// `notify_one` — not notify_waiters: a trigger that fires before the
    /// loop reaches its wait must NOT vanish; the stored permit carries
    /// it across.
    pub(crate) fn trigger_drain(&self) -> bool {
        let already = self.draining.swap(true, Ordering::AcqRel);
        self.drain_trigger.notify_one();
        already
    }

    pub(crate) async fn drain_signaled(&self) {
        self.drain_trigger.notified().await;
    }

    fn sessions(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Hosted>>> {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Visible lookup: a `Starting` session answers like a missing one to
    /// every external caller (plan §8.3).
    pub(crate) fn get(&self, session_id: &str) -> Option<Arc<Hosted>> {
        self.sessions()
            .get(session_id)
            .filter(|hosted| hosted.dispatchable())
            .cloned()
    }

    /// The hosted session, or `SESSION_NOT_HOSTED`.
    pub(crate) fn hosted(&self, session_id: &str) -> Result<Arc<Hosted>, RpcError> {
        self.get(session_id).ok_or_else(|| {
            RpcError::server(
                ErrorCode::SessionNotHosted,
                format!("session {session_id} is not hosted by this server"),
            )
        })
    }

    /// Registers the host with the frontend guard already attached; the
    /// session starts invisible (`Starting`) until `mark_ready`.
    pub(crate) fn insert(&self, host: SessionHost) -> Arc<Hosted> {
        self.insert_dream(host, false)
    }

    /// `insert` for a dream session (§3.2): no resident guard — the
    /// worker's frontend is exactly the set of live subscriptions, so
    /// an unattached dream session answers no questions.
    pub(crate) fn insert_dream(&self, host: SessionHost, dream: bool) -> Arc<Hosted> {
        let frontend = (!dream).then(|| host.worker_runtime().attach_frontend());
        let hosted = Arc::new(Hosted {
            host: host.clone(),
            dream,
            frontend: Mutex::new(frontend),
            dispatchable: AtomicBool::new(false),
            close: Mutex::new(CloseSlot::Idle),
        });
        self.sessions()
            .insert(host.session_id().to_owned(), Arc::clone(&hosted));
        hosted
    }

    pub(crate) fn remove(&self, session_id: &str) -> Option<Arc<Hosted>> {
        self.sessions().remove(session_id)
    }

    /// Removes only if the map still holds THIS hosted entry — a stale
    /// close runner must not delete a session that was re-opened under
    /// the same id after removal (plan §9.3).
    pub(crate) fn remove_same(&self, hosted: &Arc<Hosted>) -> Option<Arc<Hosted>> {
        let mut sessions = self.sessions();
        if sessions
            .get(hosted.host.session_id())
            .is_some_and(|entry| Arc::ptr_eq(entry, hosted))
        {
            sessions.remove(hosted.host.session_id())
        } else {
            None
        }
    }

    /// Every hosted session including `Starting` ones: drain, close and
    /// detach paths must see them; listing/status callers filter
    /// `dispatchable` themselves.
    pub(crate) fn all(&self) -> Vec<Arc<Hosted>> {
        let mut hosted = self.sessions().values().cloned().collect::<Vec<_>>();
        hosted.sort_by(|a, b| a.host.session_id().cmp(b.host.session_id()));
        hosted
    }

    /// Dispatchable sessions only, for `kernel/status` and catalog entries.
    pub(crate) fn all_visible(&self) -> Vec<Arc<Hosted>> {
        self.all()
            .into_iter()
            .filter(|hosted| hosted.dispatchable())
            .collect()
    }

    pub(crate) fn register_connection(&self, connection: &Arc<super::connection::Connection>) {
        self.connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(connection.id, Arc::downgrade(connection));
    }

    pub(crate) fn unregister_connection(&self, id: u64) {
        self.connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
    }

    /// Live connections (drops stale weak refs).
    pub(crate) fn connections(&self) -> Vec<Arc<super::connection::Connection>> {
        let mut connections = self
            .connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let live = connections
            .values()
            .filter_map(Weak::upgrade)
            .collect::<Vec<_>>();
        connections.retain(|_, weak| weak.strong_count() > 0);
        live
    }

    /// Kills every connection of a revoked device/grant holder (plan §4.3).
    pub(crate) fn disconnect_device(&self, device_id: &str) {
        for connection in self.connections() {
            if let Some(super::connection::Auth::Remote { device_id: id }) = connection.auth()
                && id == device_id
            {
                connection.mark_dead();
            }
        }
    }

    /// `catalog/changed` to every live connection (content-free signal;
    /// each connection applies its own scope filter, plan §11).
    pub(crate) fn catalog_changed(&self) {
        for connection in self.connections() {
            tokio::spawn(async move { connection.catalog_changed().await });
        }
    }

    /// The one-time last-message backfill of a starting server: sessions
    /// saved before the index existed get it, off the async workers, and
    /// lists learn the corrected times through `catalog/changed`. The
    /// summary and every per-session failure go to `log`; those sessions
    /// keep their legacy list time. A pass that could not run at all is
    /// the `Err` the caller reports.
    pub(crate) async fn run_message_index(
        self: &Arc<Self>,
        log: impl Fn(&str),
    ) -> std::io::Result<crate::session::MessageIndexReport> {
        let paths = self.paths.clone();
        let report =
            tokio::task::spawn_blocking(move || crate::session::index_message_times(&paths, None))
                .await
                .map_err(|error| {
                    std::io::Error::other(format!("last-message backfill task: {error}"))
                })??;
        log(&format!(
            "last-message backfill: {} indexed, {} failed",
            report.written,
            report.failures.len()
        ));
        for failure in &report.failures {
            log(&format!("last-message backfill failed for {failure}"));
        }
        if report.written > 0 {
            self.catalog_changed();
        }
        Ok(report)
    }

    /// Live fan-out of one terminal-state notice to the authorized
    /// remote connections (plan stop-notifications errata: the minimal
    /// daemon→foreground channel — no inbox, no history, authorization
    /// re-checked per notice inside `notify_event`).
    pub(crate) fn notify_event(
        &self,
        notice: crate::protocol::Notice,
        route: crate::notify::LiveRoute,
    ) {
        // ONE shared instance per notice: every connection reads the
        // same (notice, route) pair instead of owning a clone.
        let shared = std::sync::Arc::new((notice, route));
        for connection in self.connections() {
            let shared = std::sync::Arc::clone(&shared);
            tokio::spawn(async move { connection.notify_event(&shared).await });
        }
    }

    /// Stops every connection's forwarder for a closing session (the
    /// forwarder would also end on the `Closed` event; detach covers the
    /// removal path where the broadcast may already be gone).
    pub(crate) fn detach_all(&self, session_id: &str) {
        for connection in self.connections() {
            connection.detach(session_id);
        }
    }

    /// Loads the project's configuration (no command-line overrides) and
    /// resolves its default model.
    pub(crate) fn configure(&self, project: &ProjectIdentity) -> Result<Configured, RpcError> {
        let config = AppConfig::load(
            &self.paths.root().join("config.toml"),
            &project.root.join(".ruagent/config.toml"),
            &[],
        )
        .map_err(|error| RpcError::kernel(format!("[application configuration] {error}")))?;
        let (provider, model) = config
            .model_selection
            .split_once('/')
            .ok_or_else(|| RpcError::kernel("model must use provider/model syntax".to_owned()))?;
        let (model_config, identity) = config
            .registry
            .resolve_model(provider, model)
            .map_err(RpcError::kernel)?;
        Ok(Configured {
            config,
            model_config,
            identity,
        })
    }

    /// Starts the host of a locked session. Nothing reads the process
    /// working directory: `cwd` is the session's.
    pub(crate) fn start_host(
        &self,
        project: ProjectIdentity,
        configured: Configured,
        metadata: SessionMetadata,
        guard: SessionGuard,
        context: Option<crate::context::ContextState>,
        context_writer: Option<crate::context::journal::WriterState>,
        recovery: Option<crate::session::SessionRecovery>,
        cwd: &Path,
    ) -> Result<SessionHost, RpcError> {
        let Configured {
            config,
            model_config,
            identity,
        } = configured;
        // Dreaming-project sessions are daemon infrastructure (§3.2):
        // their metadata model identity MUST match the current
        // configuration. A session recorded under another model is the
        // runner's successor business — opening it directly would hand
        // a publish binding to a session that is not the current dream.
        let dreaming = crate::memory::dream::dreaming_project(self.paths.root()).ok();
        if dreaming
            .as_ref()
            .is_some_and(|dream| dream.key == project.key)
            && metadata.model != identity.display_with_effort()
        {
            return Err(RpcError::kernel(format!(
                "session {} belongs to an older dream generation ({}); it cannot open as the current dream",
                metadata.id, metadata.model
            )));
        }
        let session = OpenSession {
            paths: self.paths.clone(),
            project,
            config,
            model_config,
            identity,
            metadata,
            guard,
            context,
            context_writer,
            recovery,
        };
        let runtime = open_session_runtime(session, cwd, false).map_err(|error| match error {
            BootstrapError::Reported { label, message } => {
                RpcError::kernel(format!("[{label}] {message}"))
            }
            BootstrapError::Io(error) => RpcError::kernel(error),
        })?;
        Ok(SessionHost::start_with_draining(
            runtime,
            self.draining_flag(),
        ))
    }

    /// The shared draining flag handed to every host so in-flight
    /// admissions (claim/begin_op) fence immediately on SIGTERM or
    /// `daemon/forceExit` (plan §9.3).
    pub(crate) fn draining_flag(&self) -> Arc<AtomicBool> {
        self.draining.clone()
    }
}
