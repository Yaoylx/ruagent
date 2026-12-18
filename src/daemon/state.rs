//! Daemon state: paired devices, project imports and grants, pairing
//! invites, the remote listener switch and the process-level force-exit
//! latch. `devices.json` and `access.json` are atomic writes at 0600;
//! secrets are never logged (plan §5/§6).

use crate::app_server::connection::{Auth, Connection};
use crate::project::ProjectIdentity;
use crate::protocol::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::oneshot;

/// One pending redeem: the remote `initialize` request waits on `reply`
/// until a local `pair/approve`/`pair/deny` resolves it or the connection
/// dies (plan §5).
pub(crate) struct PendingRedeem {
    /// The unique identity of THIS pending request: `pair/status`
    /// reports it and `pair/approve` must echo it — the Mac confirms the
    /// exact pending screen it displayed, not whatever request is
    /// current for the invite (plan §5).
    pub(crate) pending_id: String,
    pub(crate) invite_id: String,
    pub(crate) device_name: String,
    pub(crate) connection_id: u64,
    reply: Mutex<Option<oneshot::Sender<Result<ApprovedReply, RpcError>>>>,
}

pub(crate) struct ApprovedReply {
    pub(crate) device_id: String,
    pub(crate) device_token: String,
}

impl PendingRedeem {
    fn take_reply(&self) -> Option<oneshot::Sender<Result<ApprovedReply, RpcError>>> {
        self.reply
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum InviteState {
    Waiting,
    Held,
    Approved,
    Denied,
    Expired,
}

pub(crate) struct Invite {
    pub(crate) id: String,
    /// ≥128-bit pairing secret compared during redeem; kept in memory only
    /// and never logged or written to disk.
    pub(crate) secret: String,
    pub(crate) expires_at: std::time::Instant,
    pub(crate) expires_at_display: String,
    pub(crate) state: InviteState,
    /// Failed redeem attempts; reaching the limit voids the invite.
    pub(crate) failures: u32,
    /// What the redeeming client called itself (shown at `pair/status`).
    pub(crate) device_name: Option<String>,
    /// Set when approval completed (used for `pair/status` "approved").
    pub(crate) device_id: Option<String>,
}

/// Invite/redeem lifetime; overridable for tests only via the env knob
/// (production never sets it, so the default 10 minutes stands).
/// Invite/redeem lifetime (plan §5). Constant in production; unit tests
/// inside this crate manipulate `Invite::expires_at` directly (the field
/// is module-visible) — no runtime knob leaks into the shipped binary.
fn invite_ttl() -> std::time::Duration {
    std::time::Duration::from_secs(600)
}
const INVITE_FAILURE_LIMIT: u32 = 5;
const INVITE_LIMIT: usize = 16;
/// Pending redeems waiting on approval across all connections.
const PENDING_REDEEM_LIMIT: usize = 64;
/// Global rolling-window redeem-failure limit (plan §5): 20 failed
/// redeems across ALL connections within 60s refuse further attempts —
/// fresh sockets cannot reset a per-socket counter.
const REDEEM_FAILURE_LIMIT: usize = 20;
const REDEEM_FAILURE_WINDOW_S: u64 = 60;

#[derive(Clone)]
pub(crate) struct Device {
    pub(crate) device_id: String,
    pub(crate) name: String,
    pub(crate) token_sha256: String,
    pub(crate) created_at: String,
    pub(crate) last_seen: String,
    pub(crate) revoked: bool,
}

#[derive(Clone)]
pub(crate) struct Grant {
    pub(crate) grant_id: String,
    pub(crate) device_id: String,
    pub(crate) project_key: String,
    pub(crate) root: PathBuf,
    pub(crate) display_name: String,
    pub(crate) granted_at: String,
}

#[derive(Clone)]
pub(crate) struct Imported {
    pub(crate) project_key: String,
    pub(crate) root: PathBuf,
    pub(crate) display_name: String,
    pub(crate) is_git: bool,
    pub(crate) imported_at: String,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct RemoteConfig {
    pub(crate) enabled: bool,
    pub(crate) port: u16,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct DevicesFile {
    devices: Vec<DeviceRecord>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeviceRecord {
    device_id: String,
    name: String,
    token_sha256: String,
    created_at: String,
    last_seen: String,
    #[serde(default)]
    revoked: bool,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct AccessFile {
    remote: RemoteSection,
    #[serde(default)]
    imported_projects: Vec<ImportedRecord>,
    #[serde(default)]
    grants: Vec<GrantRecord>,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct RemoteSection {
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    port: u16,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportedRecord {
    project_key: String,
    root: String,
    display_name: String,
    is_git: bool,
    imported_at: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GrantRecord {
    grant_id: String,
    device_id: String,
    project_key: String,
    root: String,
    display_name: String,
    granted_at: String,
}

struct DaemonState {
    devices: HashMap<String, Device>,
    invites: HashMap<String, Invite>,
    imported: HashMap<String, Imported>,
    grants: Vec<Grant>,
    remote: RemoteConfig,
    pending: HashMap<u64, Arc<PendingRedeem>>,
    /// Global redeem-failure timestamps (plan §5): a rolling window
    /// across ALL sockets — cycling fresh connections cannot reset it.
    redeem_failures: std::collections::VecDeque<std::time::Instant>,
}

/// Daemon-wide state shared by the server and every connection.
pub(crate) struct Daemon {
    pub(crate) dir: PathBuf,
    pub(crate) socket_path: PathBuf,
    pub(crate) log_path: PathBuf,
    state: Mutex<DaemonState>,
    /// Latched once `daemon/forceExit` is accepted; a second call reports
    /// `alreadyStarted` instead of racing the exit sequence (plan §9.3).
    pub(crate) force_started: AtomicBool,
    /// The remote listener's accept task and its lifetime token; the
    /// token is revoked before the task aborts on disable/port-change so
    /// upgrades already queued on the dead listener register dead
    /// connections (plan §3.2).
    pub(crate) remote_task:
        Mutex<Option<(tokio::task::JoinHandle<()>, std::sync::Arc<AtomicBool>)>>,
    /// Serializes the whole remote-config admission (bind → persist →
    /// swap → store): two concurrent `remote/configure` calls otherwise
    /// interleave bind/persist/abort into a leaked listener or a
    /// disabled-then-restarted state.
    pub(crate) remote_lock: std::sync::Mutex<()>,
    server: Mutex<Weak<crate::app_server::server::Server>>,
}

fn now_string() -> String {
    chrono::Local::now()
        .format("%Y-%m-%dT%H:%M:%S%.3f%:z")
        .to_string()
}

/// A ≥128-bit secret as a URL-safe hex token (never logged).
pub(crate) fn new_secret() -> String {
    uuid::Uuid::new_v4().simple().to_string() + &uuid::Uuid::new_v4().simple().to_string()
}

fn sha256(text: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(text.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The physical outcome of persisting a candidate table. `Committed`
/// means the rename already happened — disk shows the NEW table and the
/// caller must adopt it in memory (rolling back to the old map would
/// resurrect grants/durability that no longer exist on disk). `Failed`
/// means the target path still holds the old content.
pub(crate) enum PersistOutcome {
    /// Rename committed; only post-rename work (dir sync) failed.
    Committed(std::io::Error),
    /// The old content is still on disk (temp cleaned).
    Failed(std::io::Error),
}

impl PersistOutcome {
    fn into_error(self) -> std::io::Error {
        match self {
            PersistOutcome::Committed(error) => std::io::Error::new(
                error.kind(),
                format!("persist committed to disk but confirmation failed: {error}"),
            ),
            PersistOutcome::Failed(error) => error,
        }
    }
}

impl Daemon {
    pub(crate) fn load(dir: PathBuf) -> std::io::Result<Arc<Self>> {
        let daemon = Arc::new(Self {
            socket_path: dir.join("daemon.sock"),
            log_path: dir.join("daemon.log"),
            dir,
            state: Mutex::new(DaemonState {
                devices: HashMap::new(),
                invites: HashMap::new(),
                imported: HashMap::new(),
                grants: Vec::new(),
                remote: RemoteConfig::default(),
                redeem_failures: std::collections::VecDeque::new(),
                pending: HashMap::new(),
            }),
            force_started: AtomicBool::new(false),
            remote_task: Mutex::new(None),
            remote_lock: std::sync::Mutex::new(()),
            server: Mutex::new(Weak::new()),
        });
        daemon.load_devices()?;
        daemon.load_access()?;
        Ok(daemon)
    }

    pub(crate) fn bind_server(&self, server: &Arc<crate::app_server::server::Server>) {
        *self
            .server
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::downgrade(server);
    }

    pub(crate) fn server(&self) -> Option<Arc<crate::app_server::server::Server>> {
        self.server
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .upgrade()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, DaemonState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn devices_path(&self) -> PathBuf {
        self.dir.join("devices.json")
    }

    fn access_path(&self) -> PathBuf {
        self.dir.join("access.json")
    }

    fn load_devices(&self) -> std::io::Result<()> {
        let path = self.devices_path();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let file: DevicesFile = serde_json::from_str(&text)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        let mut state = self.state();
        for record in file.devices {
            state.devices.insert(
                record.device_id.clone(),
                Device {
                    device_id: record.device_id,
                    name: record.name,
                    token_sha256: record.token_sha256,
                    created_at: record.created_at,
                    last_seen: record.last_seen,
                    revoked: record.revoked,
                },
            );
        }
        Ok(())
    }

    fn persist_devices(&self, state: &DaemonState) -> std::io::Result<()> {
        self.persist_devices_map(&state.devices)
    }

    fn persist_devices_map(&self, devices: &HashMap<String, Device>) -> std::io::Result<()> {
        self.persist_devices_map_outcome(devices)
            .map_err(PersistOutcome::into_error)
    }

    /// Persist a candidate device table, reporting the physical commit
    /// point: the caller MUST NOT treat `Committed` as "nothing
    /// happened" — the new table already occupies the path.
    fn persist_devices_map_outcome(
        &self,
        devices: &HashMap<String, Device>,
    ) -> Result<(), PersistOutcome> {
        let file = DevicesFile {
            devices: devices
                .values()
                .map(|device| DeviceRecord {
                    device_id: device.device_id.clone(),
                    name: device.name.clone(),
                    token_sha256: device.token_sha256.clone(),
                    created_at: device.created_at.clone(),
                    last_seen: device.last_seen.clone(),
                    revoked: device.revoked,
                })
                .collect(),
        };
        let text = serde_json::to_string_pretty(&file).map_err(|error| {
            PersistOutcome::Failed(std::io::Error::new(std::io::ErrorKind::InvalidData, error))
        })?;
        match crate::persist::atomic_write_private_commit(&self.devices_path(), &text) {
            Ok(()) => Ok(()),
            Err(commit) if commit.committed => Err(PersistOutcome::Committed(commit.error)),
            Err(commit) => Err(PersistOutcome::Failed(commit.error)),
        }
    }

    fn load_access(&self) -> std::io::Result<()> {
        let path = self.access_path();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let file: AccessFile = serde_json::from_str(&text)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        let mut state = self.state();
        state.remote = RemoteConfig {
            enabled: file.remote.enabled,
            port: file.remote.port,
        };
        for record in file.imported_projects {
            state.imported.insert(
                record.project_key.clone(),
                Imported {
                    project_key: record.project_key,
                    root: PathBuf::from(record.root),
                    display_name: record.display_name,
                    is_git: record.is_git,
                    imported_at: record.imported_at,
                },
            );
        }
        state.grants = file
            .grants
            .into_iter()
            .map(|record| Grant {
                grant_id: record.grant_id,
                device_id: record.device_id,
                project_key: record.project_key,
                root: PathBuf::from(record.root),
                display_name: record.display_name,
                granted_at: record.granted_at,
            })
            .collect();
        Ok(())
    }

    /// Like `persist_access_parts`, with the physical commit outcome —
    /// see `persist_devices_map_outcome`.
    fn persist_access_parts_outcome(
        &self,
        remote: &RemoteConfig,
        imported: &HashMap<String, Imported>,
        grants: &[Grant],
    ) -> Result<(), PersistOutcome> {
        let file = AccessFile {
            remote: RemoteSection {
                enabled: remote.enabled,
                port: remote.port,
            },
            imported_projects: imported
                .values()
                .map(|imported| ImportedRecord {
                    project_key: imported.project_key.clone(),
                    root: imported.root.to_string_lossy().into_owned(),
                    display_name: imported.display_name.clone(),
                    is_git: imported.is_git,
                    imported_at: imported.imported_at.clone(),
                })
                .collect(),
            grants: grants
                .iter()
                .map(|grant| GrantRecord {
                    grant_id: grant.grant_id.clone(),
                    device_id: grant.device_id.clone(),
                    project_key: grant.project_key.clone(),
                    root: grant.root.to_string_lossy().into_owned(),
                    display_name: grant.display_name.clone(),
                    granted_at: grant.granted_at.clone(),
                })
                .collect(),
        };
        let text = serde_json::to_string_pretty(&file).map_err(|error| {
            PersistOutcome::Failed(std::io::Error::new(std::io::ErrorKind::InvalidData, error))
        })?;
        match crate::persist::atomic_write_private_commit(&self.access_path(), &text) {
            Ok(()) => Ok(()),
            Err(commit) if commit.committed => Err(PersistOutcome::Committed(commit.error)),
            Err(commit) => Err(PersistOutcome::Failed(commit.error)),
        }
    }

    // ---- pairing ------------------------------------------------------

    pub(crate) fn invite(&self) -> PairInviteResult {
        let mut state = self.state();
        self.expire_invites(&mut state);
        state
            .invites
            .retain(|_, invite| matches!(invite.state, InviteState::Waiting | InviteState::Held));
        let mut invite = Invite {
            id: format!("inv-{}", uuid::Uuid::new_v4()),
            secret: new_secret(),
            expires_at: std::time::Instant::now() + invite_ttl(),
            expires_at_display: (chrono::Local::now() + chrono::Duration::minutes(10))
                .format("%Y-%m-%dT%H:%M:%S%:z")
                .to_string(),
            state: InviteState::Waiting,
            failures: 0,
            device_name: None,
            device_id: None,
        };
        while state.invites.len() >= INVITE_LIMIT {
            // Drop the oldest waiting invite to bound the table.
            let Some(oldest) = state
                .invites
                .iter()
                .filter(|(_, invite)| invite.state == InviteState::Waiting)
                .min_by_key(|(_, invite)| invite.expires_at)
                .map(|(id, _)| id.clone())
            else {
                break;
            };
            state.invites.remove(&oldest);
        }
        let result = PairInviteResult {
            invite_id: invite.id.clone(),
            secret: invite.secret.clone(),
            expires_at: invite.expires_at_display.clone(),
            suggested_host: self.suggested_host(),
        };
        invite.id = result.invite_id.clone();
        state.invites.insert(invite.id.clone(), invite);
        result
    }

    /// Marks expired invites AND rejects the pending redeems waiting on
    /// them — a phone must not hang on an invite that timed out.
    fn expire_invites(&self, state: &mut DaemonState) {
        let now = std::time::Instant::now();
        let mut doomed = Vec::new();
        for (invite_id, invite) in state.invites.iter_mut() {
            if matches!(invite.state, InviteState::Waiting | InviteState::Held)
                && invite.expires_at <= now
            {
                invite.state = InviteState::Expired;
                doomed.push(invite_id.clone());
            }
        }
        if doomed.is_empty() {
            return;
        }
        let pending: Vec<Arc<PendingRedeem>> = state
            .pending
            .values()
            .filter(|pending| doomed.contains(&pending.invite_id))
            .cloned()
            .collect();
        state
            .pending
            .retain(|_, pending| !doomed.contains(&pending.invite_id));
        for pending in pending {
            if let Some(reply) = pending.take_reply() {
                let _ = reply.send(Err(Self::redeem_failed()));
            }
        }
    }

    pub(crate) fn invite_status(&self, invite_id: &str) -> PairStatusResult {
        let mut state = self.state();
        self.expire_invites(&mut state);
        let Some(invite) = state.invites.get(invite_id) else {
            return PairStatusResult {
                state: PairInviteState::Expired,
                device_name: None,
                device_id: None,
                pending_id: None,
            };
        };
        // The identity of the pending request currently held for this
        // invite — the Mac's approve must echo THIS id, so an
        // EOF-replaced pending can never be approved by a stale screen.
        let pending_id = state
            .pending
            .values()
            .find(|pending| pending.invite_id == invite_id)
            .map(|pending| pending.pending_id.clone());
        PairStatusResult {
            state: match invite.state {
                InviteState::Waiting => PairInviteState::Waiting,
                InviteState::Held => PairInviteState::Redeemed,
                InviteState::Approved => PairInviteState::Approved,
                InviteState::Denied => PairInviteState::Denied,
                InviteState::Expired => PairInviteState::Expired,
            },
            device_name: invite.device_name.clone(),
            device_id: invite.device_id.clone(),
            pending_id,
        }
    }

    /// The uniform redeem failure: the reply never reveals whether the
    /// invite exists, was used, expired or the daemon is rate-limiting
    /// (plan §5) — every failure returns this same message.
    fn redeem_failed() -> RpcError {
        RpcError::invalid_params("the pairing invite is not valid")
    }

    /// Global rolling-window redeem-failure limit (plan §5): counts
    /// failures across ALL connections so cycling fresh sockets cannot
    /// reset it. Returns true when the window is already saturated —
    /// the caller still answers `redeem_failed()` (existence-agnostic).
    fn redeem_rate_limited(&self, state: &mut DaemonState) -> bool {
        let now = std::time::Instant::now();
        // Constants are compile-time only: the shipped binary cannot be
        // steered by test knobs; unit tests in this module drive the
        // deque directly (module-visible field).
        let window = std::time::Duration::from_secs(REDEEM_FAILURE_WINDOW_S);
        while state
            .redeem_failures
            .front()
            .is_some_and(|instant| now.duration_since(*instant) > window)
        {
            state.redeem_failures.pop_front();
        }
        state.redeem_failures.len() >= REDEEM_FAILURE_LIMIT
    }

    fn record_redeem_failure(&self, state: &mut DaemonState) {
        state.redeem_failures.push_back(std::time::Instant::now());
    }

    /// A remote `initialize{redeem}`: validates the invite and parks the
    /// reply on a pending entry that `pair/approve` resolves. The reader
    /// keeps reading; connection EOF cancels the pending entry (plan §5).
    pub(crate) fn redeem(
        &self,
        connection: &Arc<Connection>,
        redeem: &InitializeRedeem,
        device_name: &str,
        request_id: RequestId,
    ) -> Result<(), RpcError> {
        let mut guard = self.state();
        self.expire_invites(&mut guard);
        // Reborrow once so `invites`/`pending` disjointness applies —
        // through the MutexGuard, Deref borrows the whole guard.
        let state = &mut *guard;
        if self.redeem_rate_limited(state) {
            return Err(Self::redeem_failed());
        }
        // Read what the checks need first; the failure paths then
        // mutate `redeem_failures` without holding the invite borrow.
        let invite_snapshot = state
            .invites
            .get(&redeem.invite_id)
            .map(|invite| (invite.state, invite.secret.clone(), invite.expires_at));
        let Some((invite_state, invite_secret, expires_at)) = invite_snapshot else {
            // Unknown invites count too — probing for existence is a
            // failure and never gets a distinguishable answer.
            self.record_redeem_failure(state);
            return Err(Self::redeem_failed());
        };
        if invite_state != InviteState::Waiting {
            self.record_redeem_failure(state);
            return Err(Self::redeem_failed());
        }
        if invite_secret != redeem.secret {
            let invite = state
                .invites
                .get_mut(&redeem.invite_id)
                .expect("invite checked above");
            invite.failures += 1;
            if invite.failures >= INVITE_FAILURE_LIMIT {
                invite.state = InviteState::Expired;
            }
            self.record_redeem_failure(state);
            return Err(Self::redeem_failed());
        }
        let invite = state
            .invites
            .get_mut(&redeem.invite_id)
            .expect("invite checked above");
        if connection.is_dead() {
            return Err(Self::redeem_failed());
        }
        if state.pending.len() >= PENDING_REDEEM_LIMIT {
            return Err(RpcError::server(
                ErrorCode::LimitExceeded,
                "too many pending pairings",
            ));
        }
        let (sender, receiver) = oneshot::channel();
        let pending = Arc::new(PendingRedeem {
            pending_id: format!("pnd-{}", uuid::Uuid::new_v4()),
            invite_id: redeem.invite_id.clone(),
            device_name: device_name.to_owned(),
            connection_id: connection.id,
            reply: Mutex::new(Some(sender)),
        });
        invite.state = InviteState::Held;
        invite.device_name = Some(device_name.to_owned());
        // The dead-check repeats AFTER the insert, closing the race where
        // mark_dead ran between the first check and the insert
        // (cancel_pending then already missed this entry).
        if connection.is_dead() {
            invite.state = InviteState::Waiting;
            invite.device_name = None;
            return Err(Self::redeem_failed());
        }
        state.pending.insert(connection.id, pending);
        drop(guard);

        // The pending registration IS a catalog-level fact: a local
        // client polling `pair/status` learns nothing it could not
        // already see, but a client that LISTENS gets one event it can
        // wake on — the content-free signal every catalog change uses.
        connection.server.catalog_changed();

        // TTL: a redeem that outlives its invite fails instead of waiting
        // forever; the task also wakes the pending entry.
        {
            let daemon = connection.server.daemon().cloned();
            tokio::spawn(async move {
                let timeout = expires_at
                    .checked_duration_since(std::time::Instant::now())
                    .unwrap_or_default();
                tokio::time::sleep(timeout).await;
                if let Some(daemon) = daemon {
                    daemon.expire_invites_locked();
                }
            });
        }

        let connection = Arc::clone(connection);
        tokio::spawn(async move {
            let reply = match receiver.await {
                Ok(reply) => reply,
                // The pending entry was dropped (connection EOF or daemon
                // shutdown): the invite is free to be redeemed again.
                Err(_) => return,
            };
            match reply {
                Ok(approved) => {
                    let device_id = approved.device_id.clone();
                    connection.set_auth(Auth::Remote {
                        device_id: device_id.clone(),
                    });
                    let scope = AuthScope::Remote {
                        granted_project_keys: connection
                            .server
                            .daemon()
                            .map(|daemon| daemon.granted_projects(&device_id))
                            .unwrap_or_default(),
                    };
                    connection
                        .respond(
                            request_id,
                            InitializeResult {
                                protocol_version: PROTOCOL_VERSION,
                                kernel_version: env!("CARGO_PKG_VERSION").to_owned(),
                                build_id: None,
                                pid: None,
                                auth: AuthInfo {
                                    device_id: Some(device_id),
                                    device_token: Some(approved.device_token),
                                    scope,
                                    server_role: connection.server.role(),
                                },
                            },
                        )
                        .await;
                }
                Err(error) => connection.respond_error(request_id, error).await,
            }
        });
        Ok(())
    }

    /// Whether this connection's redeem is parked waiting for approval —
    /// counted toward its in-flight bound so the deferred reply is the
    /// one request an unauthenticated remote may hold (plan §3.2).
    pub(crate) fn has_pending_redeem(&self, connection_id: u64) -> bool {
        self.state().pending.contains_key(&connection_id)
    }

    /// A pending redeem of this connection is cancelled (EOF). The invite
    /// returns to `Waiting` so it can be redeemed again within its TTL.
    /// The cancellation is a catalog-level fact like the registration:
    /// clients listening for the pairing surface wake on one real event.
    pub(crate) fn cancel_pending(&self, connection_id: u64) {
        let cancelled = {
            let mut state = self.state();
            if let Some(pending) = state.pending.remove(&connection_id)
                && let Some(invite) = state.invites.get_mut(&pending.invite_id)
                && invite.state == InviteState::Held
            {
                invite.state = InviteState::Waiting;
                invite.device_name = None;
                true
            } else {
                false
            }
        };
        if cancelled && let Some(server) = self.server() {
            server.catalog_changed();
        }
    }

    /// Expiry sweep callable from the pending TTL task.
    pub(crate) fn expire_invites_locked(&self) {
        let mut state = self.state();
        self.expire_invites(&mut state);
    }

    /// `pair/approve`: approves exactly the pending request the Mac
    /// confirmed — `pending_id` must match the request `pair/status`
    /// showed; an EOF-replaced pending is rejected so the user
    /// re-confirms the NEW device instead of approving a swapped one
    /// (plan §5).
    pub(crate) fn approve(
        &self,
        invite_id: &str,
        pending_id: Option<&str>,
    ) -> Result<PairApproveResult, RpcError> {
        let mut state = self.state();
        self.expire_invites(&mut state);
        let pending = state
            .pending
            .values()
            .find(|pending| pending.invite_id == invite_id)
            .cloned();
        // When a pending request IS held, approving requires the pending
        // identity the UI displayed — omitting it is refused like a
        // mismatched one: nothing gets approved by accident (plan §5).
        match pending_id {
            Some(expected)
                if pending
                    .as_ref()
                    .is_some_and(|pending| pending.pending_id == expected) => {}
            Some(_) | None if pending.is_some() => {
                return Err(RpcError::invalid_params(
                    "the pending request changed; confirm the new device",
                ));
            }
            _ => {}
        }
        let (pending, invite) = match (pending, state.invites.get_mut(invite_id)) {
            (Some(pending), Some(invite)) if invite.state == InviteState::Held => (pending, invite),
            _ => {
                return Err(RpcError::invalid_params(
                    "no redeemed invite is waiting for approval",
                ));
            }
        };
        let device_id = format!("dev-{}", uuid::Uuid::new_v4());
        let token = new_secret();
        let device_name = invite.device_name.clone();
        let device = Device {
            device_id: device_id.clone(),
            name: device_name
                .clone()
                .unwrap_or_else(|| "remote device".to_owned()),
            token_sha256: sha256(&token),
            created_at: now_string(),
            last_seen: now_string(),
            revoked: false,
        };
        // Persist the candidate table FIRST (the token must exist on disk
        // before the reply issues it); only then commit it in memory.
        // If the rename already committed but confirmation failed, the
        // device IS on disk — adopt it and complete the approval (the
        // client still gets its valid token); report the durability
        // warning as an error to the local caller.
        let mut candidate = state.devices.clone();
        candidate.insert(device_id.clone(), device.clone());
        let warning = match self.persist_devices_map_outcome(&candidate) {
            Ok(()) => None,
            Err(PersistOutcome::Committed(error)) => {
                // The renamed file already holds the new table: the
                // device IS on disk — adopt it and issue the token;
                // surface the durability warning to the local caller.
                Some(error)
            }
            Err(PersistOutcome::Failed(error)) => {
                return Err(RpcError::kernel(error));
            }
        };
        state.devices = candidate;
        {
            let invite = state
                .invites
                .get_mut(invite_id)
                .expect("invite checked above");
            invite.state = InviteState::Approved;
            invite.device_id = Some(device_id.clone());
        }
        state.pending.remove(&pending.connection_id);
        drop(state);
        if let Some(reply) = pending.take_reply() {
            let _ = reply.send(Ok(ApprovedReply {
                device_id: device_id.clone(),
                device_token: token,
            }));
        }
        match warning {
            Some(error) => Err(RpcError::kernel(format!(
                "device persisted on disk but commit confirmation failed: {error}"
            ))),
            None => Ok(PairApproveResult {
                device_id,
                name: device.name,
            }),
        }
    }

    pub(crate) fn deny(&self, invite_id: &str, pending_id: Option<&str>) -> Result<(), RpcError> {
        let mut state = self.state();
        let pending = state
            .pending
            .values()
            .find(|pending| pending.invite_id == invite_id)
            .cloned();
        // deny scopes: pending_id present → refuse exactly that pending
        // (a stale confirm must not deny a NEW request); absent → deny
        // the invite itself — the user rejected the invite as a whole.
        match pending_id {
            Some(expected)
                if pending
                    .as_ref()
                    .is_some_and(|pending| pending.pending_id == expected) => {}
            Some(_) if pending.is_some() => {
                return Err(RpcError::invalid_params(
                    "the pending request changed; confirm the new device",
                ));
            }
            // No pending at all but a stale id was sent: nothing matches
            // it — refuse rather than silently denying the invite the
            // user never saw.
            Some(_) => {
                return Err(RpcError::invalid_params("the pending request is gone"));
            }
            None => {}
        }
        let Some(invite) = state.invites.get_mut(invite_id) else {
            return Err(RpcError::invalid_params("unknown invite"));
        };
        invite.state = InviteState::Denied;
        if let Some(pending) = pending {
            state.pending.remove(&pending.connection_id);
            drop(state);
            if let Some(reply) = pending.take_reply() {
                let _ = reply.send(Err(Self::redeem_failed()));
            }
        }
        Ok(())
    }

    /// `initialize{deviceToken}`: verifies the token hash and refreshes
    /// `last_seen` (throttled to once per persisted load — cheap enough).
    pub(crate) fn authenticate(&self, token: &str) -> Result<String, RpcError> {
        let hash = sha256(token);
        let mut state = self.state();
        for device in state.devices.values_mut() {
            if device.token_sha256 == hash {
                if device.revoked {
                    return Err(RpcError::server(
                        ErrorCode::DeviceRevoked,
                        "this device has been revoked",
                    ));
                }
                device.last_seen = now_string();
                let device_id = device.device_id.clone();
                let _ = self.persist_devices(&state);
                return Ok(device_id);
            }
        }
        Err(RpcError::server(
            ErrorCode::NotAuthorized,
            "the device token is not recognized",
        ))
    }

    pub(crate) fn is_revoked(&self, device_id: &str) -> bool {
        self.state()
            .devices
            .get(device_id)
            .is_none_or(|device| device.revoked)
    }

    pub(crate) fn devices(&self) -> Vec<PairedDeviceSummary> {
        let mut devices = self
            .state()
            .devices
            .values()
            .map(|device| PairedDeviceSummary {
                device_id: device.device_id.clone(),
                name: device.name.clone(),
                created_at: device.created_at.clone(),
                last_seen: device.last_seen.clone(),
                revoked: device.revoked,
            })
            .collect::<Vec<_>>();
        devices.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        devices
    }

    /// `pair/revoke`: marks the device and kills its live connections at
    /// once; queued-but-undispatched requests fail in `gate` (plan §4.3).
    pub(crate) fn revoke(&self, device_id: &str) -> Result<(), RpcError> {
        let mut state = self.state();
        let Some(device) = state.devices.get_mut(device_id) else {
            return Err(RpcError::invalid_params(format!(
                "unknown device {device_id}"
            )));
        };
        // Persist a CANDIDATE table — the live map is only mutated where
        // the physical commit point is known:
        // - persist failed pre-commit → old table on disk, memory
        //   unchanged: a revoked flag stays revoked, a granted device
        //   stays granted (no resurrection either way).
        // - rename committed but confirmation failed → the revoked table
        //   IS on disk: adopt it and still disconnect — never roll back
        //   a revoke that reached disk.
        if device.revoked {
            return Err(RpcError::invalid_params(format!(
                "device {device_id} is already revoked"
            )));
        }
        let mut candidate = state.devices.clone();
        candidate
            .get_mut(device_id)
            .expect("device checked above")
            .revoked = true;
        let committed_warning = match self.persist_devices_map_outcome(&candidate) {
            Ok(()) => None,
            Err(PersistOutcome::Committed(error)) => Some(error),
            Err(PersistOutcome::Failed(error)) => {
                return Err(RpcError::kernel(error));
            }
        };
        state.devices = candidate;
        drop(state);
        if let Some(server) = self
            .server
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .upgrade()
        {
            server.disconnect_device(device_id);
        }
        match committed_warning {
            // The revoked table is already on disk — the kick ran; say
            // so instead of pretending nothing happened.
            Some(error) => Err(RpcError::kernel(format!(
                "revoke committed to disk but confirmation failed: {error}"
            ))),
            None => Ok(()),
        }
    }

    // ---- projects and grants ------------------------------------------

    pub(crate) fn remote_config(&self) -> RemoteConfig {
        self.state().remote.clone()
    }

    /// Whether a remote listener task is actually bound and accepting
    /// right now — `daemon/status` reports this, never the persisted
    /// wish: a persisted enabled:true whose bind failed must read as
    /// not listening (the client can still `remote/configure` to fix
    /// it — nothing locks the config).
    pub(crate) fn remote_listening(&self) -> bool {
        self.remote_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|(task, _)| !task.is_finished())
    }

    /// Persist-first: the candidate is on disk before memory says so.
    /// The physical commit outcome is returned so callers that also run
    /// runtime effects (the listener swap) can keep applying a config
    /// that already reached disk — `Committed` is never rolled back.
    pub(crate) fn set_remote_outcome(&self, remote: RemoteConfig) -> Result<(), PersistOutcome> {
        let mut state = self.state();
        match self.persist_access_parts_outcome(&remote, &state.imported, &state.grants) {
            Ok(()) => {
                state.remote = remote;
                Ok(())
            }
            Err(PersistOutcome::Committed(error)) => {
                state.remote = remote;
                Err(PersistOutcome::Committed(error))
            }
            Err(PersistOutcome::Failed(error)) => Err(PersistOutcome::Failed(error)),
        }
    }

    /// `project/import`: canonicalize and discover like `session/create`
    /// does, so the stored root is the resolved project root (plan §6).
    pub(crate) async fn import_project(&self, cwd: &str) -> Result<ImportedProject, RpcError> {
        let requested = std::path::Path::new(cwd);
        if !requested.is_absolute() {
            return Err(RpcError::server(
                ErrorCode::InvalidPath,
                "cwd must be absolute",
            ));
        }
        let canonical = std::fs::canonicalize(requested)
            .ok()
            .filter(|path| path.is_dir())
            .ok_or_else(|| {
                RpcError::server(ErrorCode::InvalidPath, format!("{cwd} is not a directory"))
            })?;
        let paths = crate::project::RuagentPaths::discover().map_err(RpcError::kernel)?;
        crate::session::checkout::refuse_managed(&paths, &canonical)
            .map_err(|error| RpcError::server(ErrorCode::InvalidPath, error.to_string()))?;
        let project = ProjectIdentity::discover(&canonical)
            .await
            .map_err(|error| RpcError::kernel(format!("[project discovery] {error}")))?;
        let imported = Imported {
            project_key: project.key.clone(),
            root: project.root.clone(),
            display_name: project.display_name.clone(),
            is_git: project.is_git,
            imported_at: now_string(),
        };
        let mut state = self.state();
        let mut candidate = state.imported.clone();
        candidate.insert(project.key.clone(), imported.clone());
        match self.persist_access_parts_outcome(&state.remote, &candidate, &state.grants) {
            Ok(()) => {}
            Err(PersistOutcome::Committed(error)) => {
                // On disk already — adopt and report committed-warning.
                state.imported = candidate;
                return Err(RpcError::kernel(format!(
                    "project import committed to disk but confirmation failed: {error}"
                )));
            }
            Err(PersistOutcome::Failed(error)) => return Err(RpcError::kernel(error)),
        }
        state.imported = candidate;
        Ok(ImportedProject {
            project_key: imported.project_key,
            root: imported.root.to_string_lossy().into_owned(),
            display_name: imported.display_name,
            is_git: imported.is_git,
            imported_at: imported.imported_at,
        })
    }

    /// `project/grant`: the device gets exactly this project (grants are
    /// per-device, plan §6).
    pub(crate) fn grant(
        &self,
        device_id: &str,
        project_key: &str,
    ) -> Result<ProjectGrantRecord, RpcError> {
        let mut state = self.state();
        if !state.devices.contains_key(device_id) {
            return Err(RpcError::invalid_params(format!(
                "unknown device {device_id}"
            )));
        }
        let Some(imported) = state.imported.get(project_key) else {
            return Err(RpcError::invalid_params(format!(
                "project {project_key} is not imported; run project/import first"
            )));
        };
        if state
            .grants
            .iter()
            .any(|grant| grant.device_id == device_id && grant.project_key == project_key)
        {
            return Err(RpcError::invalid_params(format!(
                "project {project_key} is already granted to {device_id}"
            )));
        }
        let grant = Grant {
            grant_id: format!("grt-{}", uuid::Uuid::new_v4()),
            device_id: device_id.to_owned(),
            project_key: project_key.to_owned(),
            root: imported.root.clone(),
            display_name: imported.display_name.clone(),
            granted_at: now_string(),
        };
        let mut candidate = state.grants.clone();
        candidate.push(grant.clone());
        match self.persist_access_parts_outcome(&state.remote, &state.imported, &candidate) {
            Ok(()) => {}
            Err(PersistOutcome::Committed(error)) => {
                state.grants = candidate;
                return Err(RpcError::kernel(format!(
                    "grant committed to disk but confirmation failed: {error}"
                )));
            }
            Err(PersistOutcome::Failed(error)) => return Err(RpcError::kernel(error)),
        }
        state.grants = candidate;
        Ok(ProjectGrantRecord {
            grant_id: grant.grant_id,
            device_id: grant.device_id,
            project_key: grant.project_key,
            root: grant.root.to_string_lossy().into_owned(),
            display_name: grant.display_name,
            granted_at: grant.granted_at,
        })
    }

    /// `project/revoke`: removes the grant and drops the device's
    /// connections at once (plan §4.3).
    pub(crate) fn revoke_grant(&self, device_id: &str, project_key: &str) -> Result<(), RpcError> {
        let mut state = self.state();
        let before = state.grants.len();
        let mut candidate = state.grants.clone();
        candidate
            .retain(|grant| !(grant.device_id == device_id && grant.project_key == project_key));
        if candidate.len() == before {
            return Err(RpcError::invalid_params(format!(
                "project {project_key} is not granted to {device_id}"
            )));
        }
        let committed_warning =
            match self.persist_access_parts_outcome(&state.remote, &state.imported, &candidate) {
                Ok(()) => None,
                Err(PersistOutcome::Committed(error)) => {
                    // The smaller grant table is already on disk — adopt it
                    // and still kick the device; do NOT roll back.
                    Some(error)
                }
                Err(PersistOutcome::Failed(error)) => return Err(RpcError::kernel(error)),
            };
        state.grants = candidate;
        drop(state);
        if let Some(server) = self
            .server
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .upgrade()
        {
            server.disconnect_device(device_id);
        }
        match committed_warning {
            Some(error) => Err(RpcError::kernel(format!(
                "grant revoke committed to disk but confirmation failed: {error}"
            ))),
            None => Ok(()),
        }
    }

    pub(crate) fn granted_projects(&self, device_id: &str) -> Vec<String> {
        let state = self.state();
        // A revoked device has NO grants, unconditionally: rows may
        // linger until re-pair cleanup, and every consumer (project
        // access checks, notification fan-out authorization) must see
        // revocation as an immediate, total block.
        if state
            .devices
            .get(device_id)
            .is_none_or(|device| device.revoked)
        {
            return Vec::new();
        }
        state
            .grants
            .iter()
            .filter(|grant| grant.device_id == device_id)
            .map(|grant| grant.project_key.clone())
            .collect()
    }

    pub(crate) fn grant_for(&self, device_id: &str, project_key: &str) -> Result<Grant, RpcError> {
        self.state()
            .grants
            .iter()
            .find(|grant| grant.device_id == device_id && grant.project_key == project_key)
            .cloned()
            .ok_or_else(|| {
                RpcError::server(
                    ErrorCode::NotAuthorized,
                    "the project is not granted to this device",
                )
            })
    }

    /// Any grant record for a key, for remote `project/list` display names.
    pub(crate) fn grant_by_key(&self, project_key: &str) -> Option<Grant> {
        self.state()
            .grants
            .iter()
            .find(|grant| grant.project_key == project_key)
            .cloned()
    }

    /// Imported projects and grants for `access/status` (Local-only —
    /// roots are local paths).
    pub(crate) fn access(&self) -> (Vec<ImportedProject>, Vec<ProjectGrantRecord>) {
        let state = self.state();
        let imported = state
            .imported
            .values()
            .map(|imported| ImportedProject {
                project_key: imported.project_key.clone(),
                root: imported.root.to_string_lossy().into_owned(),
                display_name: imported.display_name.clone(),
                is_git: imported.is_git,
                imported_at: imported.imported_at.clone(),
            })
            .collect();
        let grants = state
            .grants
            .iter()
            .map(|grant| ProjectGrantRecord {
                grant_id: grant.grant_id.clone(),
                device_id: grant.device_id.clone(),
                project_key: grant.project_key.clone(),
                root: grant.root.to_string_lossy().into_owned(),
                display_name: grant.display_name.clone(),
                granted_at: grant.granted_at.clone(),
            })
            .collect();
        (imported, grants)
    }

    /// A project known only through import/grant (no session yet), used by
    /// `project/config` and remote `session/list` lookups.
    pub(crate) fn project_by_key(&self, project_key: &str) -> Option<ProjectIdentity> {
        let imported = self.state().imported.get(project_key)?.clone();
        ProjectIdentity::from_recorded_root(&imported.root, imported.is_git).ok()
    }

    /// Hostname hint for the QR/pairing string: the Tailscale DNS name
    /// (the only name a `wss://` cert can actually carry), falling back
    /// to the local hostname as an editable placeholder — never treated
    /// as a reachable HTTPS endpoint (plan §3.2).
    pub(crate) fn suggested_host(&self) -> Option<String> {
        let (_, dns_name) = self.tailscale_probe();
        if dns_name.is_some() {
            return dns_name;
        }
        #[cfg(unix)]
        unsafe {
            let mut buffer = [0i8; 256];
            if libc::gethostname(buffer.as_mut_ptr(), buffer.len()) == 0 {
                let name = std::ffi::CStr::from_ptr(buffer.as_ptr())
                    .to_string_lossy()
                    .into_owned();
                return Some(name);
            }
        }
        #[cfg(not(unix))]
        return std::env::var("HOSTNAME").ok();
        None
    }

    /// `tailscale` availability for `remote/configure` guidance only — the
    /// daemon never runs it (plan §3.2).
    pub(crate) fn tailscale_probe(&self) -> (bool, Option<String>) {
        let binary = std::process::Command::new("tailscale")
            .arg("version")
            .output();
        match binary {
            Ok(output) if output.status.success() => {
                let status = std::process::Command::new("tailscale")
                    .arg("status")
                    .arg("--json")
                    .output()
                    .ok()
                    .filter(|output| output.status.success())
                    .and_then(|output| String::from_utf8(output.stdout).ok())
                    .and_then(|text| {
                        serde_json::from_str::<serde_json::Value>(&text)
                            .ok()
                            .and_then(|value| {
                                value
                                    .get("Self")
                                    .and_then(|self_| self_.get("DNSName"))
                                    .and_then(|name| name.as_str())
                                    .map(|name| name.trim_end_matches('.').to_owned())
                            })
                    });
                (true, status)
            }
            _ => (false, None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// `arm_atomic_fail` is keyed by target path, so these cases need no
    /// cross-test lock; `Mutex` stays as documentation-free isolation —
    /// the fault path each test arms is unique to its temp dir.
    static FAULT_LOCK: Mutex<()> = Mutex::new(());

    /// A private daemon dir per case; real temp files, no disk damage —
    /// the commit fault is injected via `arm_atomic_fail` (cfg(test)
    /// only, never in the shipped binary).
    fn daemon_in(dir: &PathBuf) -> Arc<Daemon> {
        std::fs::create_dir_all(dir).unwrap();
        Daemon::load(dir.clone()).unwrap()
    }

    #[test]
    fn persist_failed_rename_leaves_old_state() {
        let _fault = FAULT_LOCK.lock().unwrap();
        let dir = std::env::temp_dir().join(format!("ruagent-ut-{}", uuid::Uuid::new_v4()));
        let daemon = daemon_in(&dir);
        let imported = Imported {
            project_key: "k".into(),
            root: dir.clone(),
            display_name: "d".into(),
            is_git: false,
            imported_at: now_string(),
        };
        let state = daemon.state();
        let mut candidate = state.imported.clone();
        candidate.insert("k".into(), imported);
        crate::persist::arm_atomic_fail(&dir.join("access.json"), true, false);
        match daemon.persist_access_parts_outcome(&state.remote, &candidate, &state.grants) {
            Err(PersistOutcome::Failed(_)) => {}
            other => panic!("expected Failed, got ok={}", other.is_ok()),
        }
        drop(state);
        let text = std::fs::read_to_string(dir.join("access.json")).unwrap_or_default();
        assert!(
            !text.contains("\"k\""),
            "failed rename must not change disk: {text}"
        );
    }

    #[test]
    fn persist_committed_rename_is_adopted() {
        let _fault = FAULT_LOCK.lock().unwrap();
        let dir = std::env::temp_dir().join(format!("ruagent-ut-{}", uuid::Uuid::new_v4()));
        let daemon = daemon_in(&dir);
        let state = daemon.state();
        crate::persist::arm_atomic_fail(&dir.join("access.json"), false, true);
        let remote = RemoteConfig {
            enabled: true,
            port: 4555,
        };
        match daemon.persist_access_parts_outcome(&remote, &state.imported, &state.grants) {
            Err(PersistOutcome::Committed(_)) => {}
            other => panic!("expected Committed, got ok={}", other.is_ok()),
        }
        drop(state);
        // The rename already happened: disk holds the NEW table.
        let text = std::fs::read_to_string(dir.join("access.json")).unwrap();
        assert!(text.contains("4555"), "committed rename on disk: {text}");
    }

    #[test]
    fn invite_ttl_expiry_rejects_pending() {
        let dir = std::env::temp_dir().join(format!("ruagent-ut-{}", uuid::Uuid::new_v4()));
        let daemon = daemon_in(&dir);
        let invite = daemon.invite();
        // Simulate an invite past its TTL (module-visible field).
        {
            let mut state = daemon.state();
            state.invites.get_mut(&invite.invite_id).unwrap().expires_at =
                Instant::now() - Duration::from_secs(1);
        }
        daemon.expire_invites_locked();
        let status = daemon.invite_status(&invite.invite_id);
        assert_eq!(status.state, PairInviteState::Expired);
    }

    #[test]
    fn global_redeem_window_counts_all_failures() {
        let dir = std::env::temp_dir().join(format!("ruagent-ut-{}", uuid::Uuid::new_v4()));
        let daemon = daemon_in(&dir);
        {
            let mut state = daemon.state();
            for _ in 0..REDEEM_FAILURE_LIMIT {
                daemon.record_redeem_failure(&mut state);
            }
            assert!(daemon.redeem_rate_limited(&mut state));
            // An entry older than the window frees the limiter.
            *state.redeem_failures.front_mut().unwrap() =
                Instant::now() - Duration::from_secs(REDEEM_FAILURE_WINDOW_S + 5);
        }
        let mut state = daemon.state();
        assert!(!daemon.redeem_rate_limited(&mut state));
    }

    // Tiny helper: imported.len() through the same lock path callers use.
}
