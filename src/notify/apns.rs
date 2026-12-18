//! APNs channel: the daemon talks to Apple's fixed production/sandbox
//! hosts directly (HTTP/2, provider token signed ES256 from the user's own
//! .p8). There is no custom endpoint anywhere in production code — the
//! host is chosen by the `sandbox` boolean and nothing else. The key is
//! read lazily at first real use, its file permissions are verified, and
//! neither the key nor device tokens are ever logged.
//!
//! "Accepted by Apple" is reported honestly as accepted — never as
//! delivered: APNs 200 means the proxy accepted the push, nothing more.
//!
//! Error policy:
//! - 410 Unregistered / 400 BadDeviceToken: the registration is removed
//!   ONLY when it is not newer than the failure evidence (a rotated or
//!   re-registered token must survive the stale response);
//! - 429/500/503 and transport errors: bounded in-memory backoff retries
//!   (3), then the push is dropped with a log line — notification loss is
//!   reported, never hidden, and never retried forever;
//! - other 4xx (payload/topic errors — daemon bugs): no retry, logged.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(crate) const APNS_PRODUCTION_HOST: &str = "api.push.apple.com";
pub(crate) const APNS_SANDBOX_HOST: &str = "api.sandbox.push.apple.com";

/// Provider token lifetime cap is 60 minutes per Apple; we re-sign at 50.
const TOKEN_REUSE_SECS: u64 = 50 * 60;
/// Stored pushes expire on Apple's side after one hour.
const PUSH_EXPIRATION_SECS: u64 = 3600;

/// `[apns]` of the USER-level `$RUAGENT_HOME/config.toml` only — project
/// configuration (`.ruagent/config.toml`) never participates: what reaches
/// a user's paired devices is a property of the daemon owner's account,
/// not of any project (plan decision 3).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ApnsConfig {
    /// Path to the user's own APNs auth key (.p8). Read lazily at first
    /// use; never copied, never logged.
    pub(crate) key_file: Option<String>,
    pub(crate) key_id: Option<String>,
    pub(crate) team_id: Option<String>,
    /// The iOS app's bundle id (`apns-topic`).
    pub(crate) topic: Option<String>,
    /// Sandbox vs production is a boolean choice between Apple's two
    /// FIXED hosts; there is deliberately no endpoint field.
    #[serde(default)]
    pub(crate) sandbox: bool,
}

impl ApnsConfig {
    /// Parses ONLY the user-level config file; absent file/section means
    /// unconfigured, a malformed section is an honest error.
    /// Parses ONLY the user-level config file; absent file/section means
    /// unconfigured. Error texts are deliberately generic: TOML parser
    /// messages embed the offending LINE, which can carry the key path
    /// or secret-adjacent values — logs and RPC answers get the problem
    /// class, never the line (a canary test pins this).
    pub(crate) fn load_user(user_config: &Path) -> Result<Option<Self>, String> {
        let text = match std::fs::read_to_string(user_config) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("cannot read the user configuration file".to_owned()),
        };
        let value: toml::Value = toml::from_str(&text)
            .map_err(|_| "the user configuration file is not valid TOML".to_owned())?;
        let Some(table) = value.get("apns") else {
            return Ok(None);
        };
        let config: Self = table.clone().try_into().map_err(|_| {
            "the [apns] section is malformed (field types or unknown keys)".to_owned()
        })?;
        Ok(Some(config))
    }

    /// Whether every field a push needs is present. Distinct from
    /// `is_some()` of load: a partial `[apns]` is INCOMPLETE, not
    /// unconfigured — the status must say so instead of looking merely
    /// absent.
    pub(crate) fn missing_fields(&self) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if self.key_file.is_none() {
            missing.push("keyFile");
        }
        if self.key_id.is_none() {
            missing.push("keyId");
        }
        if self.team_id.is_none() {
            missing.push("teamId");
        }
        if self.topic.is_none() {
            missing.push("topic");
        }
        missing
    }

    pub(crate) fn is_configured(&self) -> bool {
        self.key_file.is_some()
            && self.key_id.is_some()
            && self.team_id.is_some()
            && self.topic.is_some()
    }

    pub(crate) fn host(&self) -> &'static str {
        if self.sandbox {
            APNS_SANDBOX_HOST
        } else {
            APNS_PRODUCTION_HOST
        }
    }
}

/// The configuration state of the channel. `Error` is reserved for
/// section-level problems (malformed TOML/section); its text never
/// contains key material, tokens or paths.
#[derive(Clone, Debug)]
pub(crate) enum ApnsReadiness {
    Ready,
    Unconfigured,
    /// The section exists but is incomplete: exactly which field names
    /// are missing (field NAMES only — never values).
    Incomplete {
        missing: Vec<&'static str>,
    },
    Error(String),
}

/// Opens the key file with O_NOFOLLOW and validates the SAME descriptor:
/// regular file, owned by this process's effective user, mode exactly
/// 0600 or 0400 — then reads the bytes from that very fd. A symlink at
/// the path fails at open; a swap after open cannot matter because the
/// checks and the read share the inode. Nothing beyond the path string
/// itself ever leaves this function.
#[cfg(unix)]
fn read_key_file_secure(path: &Path) -> Result<String, String> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;

    // The NUL check is explicit and first: the error names the path
    // SHAPE, never conflated with an open failure (M2 K5).
    if path.as_os_str().as_bytes().contains(&0) {
        return Err("APNs key file path is not valid".to_owned());
    }
    // O_NOFOLLOW at open: a symlink at the path fails here; a swap
    // after open cannot matter because the permission/owner checks and
    // the read share this one descriptor's inode.
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|_| "APNs key file cannot be opened (missing, or a symlink)".to_owned())?;
    let metadata = file
        .metadata()
        .map_err(|_| "cannot inspect the APNs key file".to_owned())?;
    if !metadata.is_file() {
        return Err("APNs key file is not a regular file".to_owned());
    }
    {
        use std::os::unix::fs::MetadataExt;
        let mode = metadata.mode() & 0o777;
        if mode != 0o600 && mode != 0o400 {
            return Err(format!(
                "APNs key file permissions are {mode:o}, must be 600 or 400"
            ));
        }
        // SAFETY: geteuid has no failure mode — it always returns the
        // effective user id of the calling process.
        if metadata.uid() != unsafe { libc::geteuid() } {
            return Err("APNs key file is not owned by this user".to_owned());
        }
    }
    use std::io::Read;
    let mut pem = String::new();
    file.read_to_string(&mut pem)
        .map_err(|_| "cannot read the APNs key file".to_owned())?;
    Ok(pem)
}

#[cfg(not(unix))]
fn read_key_file_secure(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|_| "cannot read the APNs key file".to_owned())
}

struct SigningKey {
    key: p256::ecdsa::SigningKey,
}

pub(crate) struct ApnsSender {
    config: ApnsConfig,
    key: Mutex<Option<SigningKey>>,
    /// Cached provider token and when it was signed.
    token: Mutex<Option<(String, u64)>>,
    /// A configuration-deterministic failure observed at send time
    /// (unreadable/invalid key file — as opposed to transient network
    /// failure): once known, the daemon provably cannot push, so
    /// routing must treat APNs as unavailable and the status must say
    /// error instead of ready (Codex errata round 4). The class only,
    /// never key paths or content.
    fatal: Mutex<Option<String>>,
}

/// Whether this sender can carry pushes right now — the configuration
/// shape AND the absence of a known deterministic failure. Used by the
/// routing decision (one carrier per notice per device) and by status.
pub(crate) enum CarrierState {
    /// Structurally configured and no known failure: pushes are attempted.
    Ready,
    /// Partial or broken configuration: no push can ever be built.
    Broken,
}

// The key is held behind a Mutex; neither SigningKey nor the cached token
// is ever printed. A bad key is an error every time, but the file is
// re-read so a fixed file recovers.

impl ApnsSender {
    pub(crate) fn new(config: ApnsConfig) -> Self {
        Self {
            config,
            key: Mutex::new(None),
            token: Mutex::new(None),
            fatal: Mutex::new(None),
        }
    }

    /// The carrier truth for routing and status: ready only when the
    /// configuration is complete AND nothing has yet proven it broken.
    /// `fatal_error` reports the problem class when broken.
    pub(crate) fn carrier_state(&self) -> CarrierState {
        if !self.config.missing_fields().is_empty()
            || self
                .fatal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
        {
            CarrierState::Broken
        } else {
            CarrierState::Ready
        }
    }

    /// Records a configuration-deterministic failure (build/sign/key
    /// errors are deterministic for a fixed config; network and Apple
    /// answers are not). Idempotent — the first class is kept.
    pub(crate) fn note_fatal(&self, error: &str) {
        let mut fatal = self
            .fatal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if fatal.is_none() {
            *fatal = Some(error.to_owned());
        }
    }

    pub(crate) fn fatal_error(&self) -> Option<String> {
        self.fatal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// One of the two FIXED Apple hosts; there is no other endpoint.
    pub(crate) fn host(&self) -> &'static str {
        self.config.host()
    }

    /// Configuration shape only. The key file is deliberately NOT read
    /// here — a status query must never touch secret material; the first
    /// real send validates it, and a failure there is logged then.
    pub(crate) fn readiness(&self) -> ApnsReadiness {
        let missing = self.config.missing_fields();
        if !missing.is_empty() {
            return ApnsReadiness::Incomplete { missing };
        }
        ApnsReadiness::Ready
    }

    /// Reads and validates the key file lazily — ONLY at the first real
    /// send, never for status reporting. The check is race-free: the
    /// file is opened with O_NOFOLLOW, and permission/ownership/filetype
    /// are validated by fstat on THE SAME open fd the bytes are then
    /// read from — no symlink swap can pass the check and redirect the
    /// read. This never widens trust: the only accepted keys are still
    /// regular files owned by this user with mode exactly 600 or 400.
    /// Error texts carry the problem class, never the path or content.
    fn ensure_key(&self) -> Result<(), String> {
        let mut slot = self
            .key
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_some() {
            return Ok(());
        }
        let path = PathBuf::from(self.config.key_file.clone().unwrap_or_default());
        let pem = read_key_file_secure(&path)?;
        use p256::pkcs8::DecodePrivateKey;
        let key = p256::ecdsa::SigningKey::from_pkcs8_pem(&pem)
            .map_err(|_| "APNs key file is not a valid ES256 PKCS#8 PEM".to_owned())?;
        *slot = Some(SigningKey { key });
        Ok(())
    }

    /// Signs (or reuses) the provider JWT: `{"alg":"ES256","kid"}` /
    /// `{"iss": teamId, "iat"}` — nothing else, per Apple's documentation.
    fn provider_token(&self, now_secs: u64) -> Result<String, String> {
        {
            let cache = self
                .token
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((token, signed_at)) = cache.as_ref()
                && now_secs.saturating_sub(*signed_at) < TOKEN_REUSE_SECS
            {
                return Ok(token.clone());
            }
        }
        self.ensure_key()?;
        let header = serde_json::json!({
            "alg": "ES256",
            "kid": self.config.key_id.as_deref().unwrap_or_default(),
        });
        let claims = serde_json::json!({
            "iss": self.config.team_id.as_deref().unwrap_or_default(),
            "iat": now_secs,
        });
        let encode = |value: &serde_json::Value| -> Result<String, String> {
            let bytes = serde_json::to_vec(value)
                .map_err(|error| format!("cannot encode JWT part: {error}"))?;
            Ok(URL_SAFE_NO_PAD.encode(bytes))
        };
        let signing_input = format!("{}.{}", encode(&header)?, encode(&claims)?);
        let signature = {
            let key = self
                .key
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(key) = key.as_ref() else {
                return Err("APNs key unavailable".to_owned());
            };
            use p256::ecdsa::signature::Signer;
            let signature: p256::ecdsa::Signature = key.key.sign(signing_input.as_bytes());
            signature
        };
        let token = format!(
            "{}.{}",
            signing_input,
            URL_SAFE_NO_PAD.encode(signature.to_bytes())
        );
        *self
            .token
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((token.clone(), now_secs));
        Ok(token)
    }
}

/// The alert payload. The body is the generic template; locator ids ride
/// as custom keys, `thread-id` is the FULL session id so one session's
/// notifications group together (plan decision 3).
#[derive(Serialize)]
struct AlertPayload<'a> {
    aps: Aps<'a>,
    ruagent: RuagentCustom<'a>,
}

#[derive(Serialize)]
struct Aps<'a> {
    alert: Alert<'a>,
    sound: &'a str,
    #[serde(rename = "thread-id")]
    thread_id: &'a str,
}

#[derive(Serialize)]
struct Alert<'a> {
    title: &'a str,
    body: &'a str,
}

#[derive(Serialize)]
struct RuagentCustom<'a> {
    nid: &'a str,
    sid: &'a str,
    pk: &'a str,
    k: &'a str,
}

/// Deterministic canonical UUID (version 8 shape) from the opaque notice
/// id: same input, same UUID, forever — the retries of one notice are
/// idempotent at Apple's gate, and two different notices never share one
/// (128 bits of the SHA-256).
fn apns_id_for(notice_id: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(notice_id.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    // Version/variant bits for a well-formed UUID.
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

pub(crate) struct PushRequest {
    pub(crate) path: String,
    pub(crate) authorization: String,
    pub(crate) topic: String,
    pub(crate) expiration_secs: u64,
    pub(crate) apns_id: String,
    pub(crate) body: Vec<u8>,
}

impl ApnsSender {
    /// Builds the exact HTTP/2 request for one notice to one device token.
    /// Pure: no I/O — the request/signature correctness is testable
    /// without any network (plan decision 4).
    pub(crate) fn build_request(
        &self,
        notice: &super::Notice,
        device_token: &str,
        now: SystemTime,
    ) -> Result<PushRequest, String> {
        let now_secs = now
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let token = self.provider_token(now_secs)?;
        let kind = serde_json::to_value(notice.kind)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_else(|| "unknown".to_owned());
        let payload = AlertPayload {
            aps: Aps {
                alert: Alert {
                    title: "ruagent",
                    body: notice.body(),
                },
                sound: "default",
                thread_id: &notice.session_id,
            },
            ruagent: RuagentCustom {
                nid: &notice.id,
                sid: &notice.session_id,
                pk: &notice.project_key,
                k: &kind,
            },
        };
        let body = serde_json::to_vec(&payload)
            .map_err(|error| format!("cannot encode APNs payload: {error}"))?;
        Ok(PushRequest {
            path: format!("/3/device/{device_token}"),
            authorization: format!("bearer {token}"),
            topic: self.config.topic.clone().unwrap_or_default(),
            expiration_secs: now_secs + PUSH_EXPIRATION_SECS,
            // Apple validates apns-id as a canonical UUID; the internal
            // `ntf-…` notice id is NOT one (it stays in the payload as
            // `nid` for the client). Deriving the UUID deterministically
            // from the notice id keeps the idempotency property the
            // header exists for: every retry of the same notice carries
            // the SAME apns-id.
            apns_id: apns_id_for(&notice.id),
            body,
        })
    }
}

/// What Apple answered, reduced to the delivery decision. The raw body
/// may contain a timestamp for 410 (the eviction evidence), which the
/// caller compares with its registration time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PushOutcome {
    /// HTTP 200 — Apple ACCEPTED the push. This is not a delivery
    /// confirmation and is never reported as one.
    Accepted,
    /// The token is dead (`410` or `400 BadDeviceToken`).
    /// `evidence_ms` is Apple's timestamp — `None` when the answer
    /// carries none, in which case it is INCONCLUSIVE evidence: the
    /// arrival time must never substitute, because it cannot prove the
    /// death predates the current registration.
    TokenDead { evidence_ms: Option<u64> },
    /// Transient (429/500/503 or transport): worth a bounded retry.
    Transient(String),
    /// Permanent daemon-side error (other 4xx): retrying is pointless.
    Permanent(String),
}

#[derive(Deserialize)]
struct ApnsErrorBody {
    reason: Option<String>,
    timestamp: Option<u64>,
}

/// Interprets one response. Exported for the pure tests.
pub(crate) fn interpret_response(status: u16, body: &[u8]) -> PushOutcome {
    match status {
        200 => PushOutcome::Accepted,
        400 | 410 => {
            let parsed: Option<ApnsErrorBody> = serde_json::from_slice(body).ok();
            let reason = parsed
                .as_ref()
                .and_then(|body| body.reason.clone())
                .unwrap_or_default();
            if status == 410 || reason == "BadDeviceToken" {
                PushOutcome::TokenDead {
                    evidence_ms: parsed.and_then(|body| body.timestamp),
                }
            } else {
                PushOutcome::Permanent(format!("APNs {status}: {reason}"))
            }
        }
        429 | 500 | 503 => PushOutcome::Transient(format!("APNs {status}")),
        other => PushOutcome::Permanent(format!("APNs {other}")),
    }
}

/// Retries: bounded, in-memory only, exponential backoff. The worker is
/// the fan-out task; a push that still fails is dropped and logged.
pub(crate) const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(500),
    Duration::from_secs(2),
    Duration::from_secs(8),
];

/// Transport seam: the production fan-out uses `post_h2` against the
/// fixed Apple host; tests exercise the SAME HTTP/2 mechanics against a
/// local TLS server without touching Apple (plan decision 4 — a test
/// transport, not a fake endpoint inside production code).
/// The outcome the send decision can produce: posted, a transport error,
/// or ABORTED — the revalidation callback said the send must not happen.
/// Abort is distinct from an error: nothing went wrong on the wire,
/// the authorization simply no longer held when the wire was ready.
#[derive(Debug)]
pub(crate) enum PostResult {
    Posted(u16, Vec<u8>),
    Aborted,
}

pub(crate) async fn post_h2(
    host: &str,
    port: u16,
    server_name: &str,
    request: &PushRequest,
    tls: tokio_rustls::rustls::ClientConfig,
    revalidate: &(dyn Fn() -> bool + Send + Sync),
) -> Result<PostResult, String> {
    use h2::client;
    use tokio_rustls::TlsConnector;
    use tokio_rustls::rustls::pki_types::ServerName;

    // Hand-rolled HTTP/2 over TLS (tokio-rustls + h2): APNs needs exactly
    // one POST per push, and driving the protocol directly keeps every
    // byte accountable — no connector magic between us and the wire.
    let mut tls = tls;
    tls.alpn_protocols = vec![b"h2".to_vec()];
    let tcp = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::net::TcpStream::connect((host, port)),
    )
    .await
    .map_err(|_| "APNs TCP connect timed out".to_owned())?
    .map_err(|error| format!("APNs TCP connect failed: {error}"))?;
    let name = ServerName::try_from(server_name.to_owned())
        .map_err(|error| format!("invalid server name: {error}"))?;
    let connector = TlsConnector::from(std::sync::Arc::new(tls));
    let stream = tokio::time::timeout(Duration::from_secs(10), connector.connect(name, tcp))
        .await
        .map_err(|_| "APNs TLS handshake timed out".to_owned())?
        .map_err(|error| format!("APNs TLS handshake failed: {error}"))?;
    {
        // The fixed-host contract is enforced by the TLS session itself:
        // the negotiated protocol must be h2.
        let (_, connection) = stream.get_ref();
        if connection.alpn_protocol() != Some(b"h2") {
            return Err("APNs did not negotiate HTTP/2".to_owned());
        }
    }
    let (mut send_request, connection) = client::handshake(stream)
        .await
        .map_err(|error| format!("HTTP/2 handshake failed: {error}"))?;
    tokio::spawn(async move {
        if let Err(error) = connection.await {
            eprintln!("[notify] h2 connection driver ended: {error}");
        }
    });
    // THE point of no return: the connection is established and the h2
    // handshake completed — seconds may have passed since the permit
    // was first read, and a revocation/switch-off/rotation in between
    // must still stop this exact submission (Codex errata round 4: the
    // check cannot happen only before the TCP connect). The connection
    // drops unused when the send is vetoed.
    if !revalidate() {
        return Ok(PostResult::Aborted);
    }
    let uri = format!("https://{host}:{port}{}", request.path);
    let http_request = hyper::Request::post(uri)
        .header("authorization", &request.authorization)
        .header("apns-topic", &request.topic)
        .header("apns-push-type", "alert")
        .header("apns-priority", "10")
        .header("apns-expiration", request.expiration_secs.to_string())
        .header("apns-id", &request.apns_id)
        .header("content-type", "application/json")
        .body(())
        .map_err(|error| format!("cannot build APNs request: {error}"))?;
    let work = async move {
        let (response, mut send_stream) = send_request
            .send_request(http_request, false)
            .map_err(|error| format!("HTTP/2 send failed: {error}"))?;
        send_stream
            .send_data(bytes::Bytes::from(request.body.clone()), true)
            .map_err(|error| format!("HTTP/2 body send failed: {error}"))?;
        let response = response
            .await
            .map_err(|error| format!("HTTP/2 response failed: {error}"))?;
        let status = response.status().as_u16();
        let mut body = Vec::new();
        let mut response_body = response.into_body();
        while let Some(chunk) = response_body.data().await {
            let chunk = chunk.map_err(|error| format!("HTTP/2 body read failed: {error}"))?;
            body.extend_from_slice(&chunk);
            let _ = response_body.flow_control().release_capacity(chunk.len());
        }
        Ok::<PostResult, String>(PostResult::Posted(status, body))
    };
    tokio::time::timeout(Duration::from_secs(20), work)
        .await
        .map_err(|_| "APNs request timed out".to_owned())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_key(dir: &Path, mode: u32) -> PathBuf {
        let key = p256::ecdsa::SigningKey::random(&mut p256::elliptic_curve::rand_core::OsRng);
        use p256::pkcs8::EncodePrivateKey;
        let pem = key
            .to_pkcs8_pem(p256::pkcs8::LineEnding::LF)
            .expect("encode test key");
        let path = dir.join("test-key.p8");
        let mut file = std::fs::File::create(&path).expect("create key file");
        file.write_all(pem.as_bytes()).expect("write key");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        path
    }

    fn configured_sender(key_path: &Path) -> ApnsSender {
        ApnsSender::new(ApnsConfig {
            key_file: Some(key_path.to_string_lossy().to_string()),
            key_id: Some("KEYID12345".into()),
            team_id: Some("TEAMID1234".into()),
            topic: Some("ru.agent.mobile".into()),
            sandbox: true,
        })
    }

    fn notice() -> super::super::Notice {
        super::super::Notice {
            id: "ntf-run-1".into(),
            kind: super::super::NoticeKind::TurnCompleted,
            session_id: "sess-full-id".into(),
            project_key: "pk-1".into(),
            created_at_ms: 1,
        }
    }

    fn tempdir() -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ruagent-notify-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn apns_config_only_from_user_level() {
        let dir = tempdir();
        // No file → unconfigured, no error.
        assert!(
            ApnsConfig::load_user(&dir.join("config.toml"))
                .unwrap()
                .is_none()
        );
        // A present but incomplete section is honestly configured=false.
        let path = dir.join("config.toml");
        std::fs::write(&path, "[apns]\nkeyId = \"X\"\n").unwrap();
        let config = ApnsConfig::load_user(&path).unwrap().unwrap();
        assert!(!config.is_configured());
        // Unknown fields are rejected (deny_unknown_fields): no silent
        // endpoint or drift.
        std::fs::write(&path, "[apns]\nendpoint = \"https://evil.example\"\n").unwrap();
        assert!(ApnsConfig::load_user(&path).is_err());
        // The host is exactly one of Apple's two fixed hosts.
        let mut config = ApnsConfig::default();
        assert_eq!(config.host(), APNS_PRODUCTION_HOST);
        config.sandbox = true;
        assert_eq!(config.host(), APNS_SANDBOX_HOST);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// M2 K5: a symlink at the key path fails AT OPEN — the O_NOFOLLOW
    /// descriptor mechanism — with the open error, not the read error.
    #[cfg(unix)]
    #[test]
    fn key_file_symlink_fails_at_open() {
        let dir = tempdir();
        let target = write_key(&dir, 0o600);
        let link = dir.join("linked-key.p8");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        let error = read_key_file_secure(&link).expect_err("a symlink must fail");
        assert!(
            error.contains("cannot be opened"),
            "the open failure, not the read: {error}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// M2 K5: a NUL inside the path is a shape error named before any
    /// open attempt — never conflated with "missing, or a symlink".
    #[cfg(unix)]
    #[test]
    fn key_file_path_with_nul_is_invalid() {
        use std::os::unix::ffi::OsStrExt;
        let bytes = b"key\0inside";
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(bytes));
        let error = read_key_file_secure(&path).expect_err("a NUL path must fail");
        assert_eq!(error, "APNs key file path is not valid");
    }

    #[test]
    fn key_permissions_enforced() {
        let dir = tempdir();
        for (mode, ok) in [
            (0o600u32, true),
            (0o400, true),
            (0o644, false),
            (0o666, false),
        ] {
            let path = write_key(&dir, mode);
            let sender = configured_sender(&path);
            let result =
                sender.build_request(&notice(), "aa".repeat(32).as_str(), SystemTime::now());
            assert_eq!(result.is_ok(), ok, "mode {mode:o}");
            std::fs::remove_file(&path).ok();
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn jwt_structure_matches_apple_spec() {
        let dir = tempdir();
        let path = write_key(&dir, 0o600);
        let sender = configured_sender(&path);
        let request = sender
            .build_request(&notice(), &"ab".repeat(32), SystemTime::now())
            .expect("build request");
        let jwt = request
            .authorization
            .strip_prefix("bearer ")
            .expect("bearer scheme");
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3, "JWT must have header.payload.signature");
        let decode = |part: &str| -> serde_json::Value {
            let bytes = URL_SAFE_NO_PAD.decode(part).expect("base64url");
            serde_json::from_slice(&bytes).expect("json part")
        };
        let header = decode(parts[0]);
        assert_eq!(header["alg"], "ES256");
        assert_eq!(header["kid"], "KEYID12345");
        // Exactly the two header fields Apple documents.
        assert_eq!(header.as_object().unwrap().len(), 2);
        let claims = decode(parts[1]);
        assert_eq!(claims["iss"], "TEAMID1234");
        assert!(claims["iat"].as_u64().unwrap() > 1_700_000_000);
        assert_eq!(claims.as_object().unwrap().len(), 2);
        // The signature verifies against the key's own public half.
        use p256::ecdsa::signature::Verifier;
        let signing = format!("{}.{}", parts[0], parts[1]);
        let sig_bytes = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        let signature = p256::ecdsa::Signature::from_slice(&sig_bytes).unwrap();
        // Rebuild the public key from the same file.
        let pem = std::fs::read_to_string(&path).unwrap();
        use p256::pkcs8::DecodePrivateKey;
        let key = p256::ecdsa::SigningKey::from_pkcs8_pem(&pem).unwrap();
        let verify_key = p256::ecdsa::VerifyingKey::from(&key);
        assert!(verify_key.verify(signing.as_bytes(), &signature).is_ok());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn payload_bytes_are_exact() {
        let dir = tempdir();
        let path = write_key(&dir, 0o600);
        let sender = configured_sender(&path);
        let request = sender
            .build_request(
                &notice(),
                &"ab".repeat(32),
                SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            )
            .expect("build request");
        // Byte-level truth: aps has EXACTLY alert+sound+thread-id, the
        // alert is the generic template, the custom block carries only
        // the opaque locator ids — no content anywhere.
        let payload: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        let aps = payload["aps"].as_object().unwrap();
        assert_eq!(aps.len(), 3, "{payload}");
        assert_eq!(aps["sound"], "default");
        assert_eq!(aps["thread-id"], "sess-full-id");
        assert_eq!(aps["alert"]["title"], "ruagent");
        assert_eq!(aps["alert"]["body"], "一个会话的工作已完成");
        let custom = payload["ruagent"].as_object().unwrap();
        assert_eq!(custom.len(), 4);
        assert_eq!(custom["nid"], "ntf-run-1");
        assert_eq!(custom["sid"], "sess-full-id");
        assert_eq!(custom["pk"], "pk-1");
        assert_eq!(custom["k"], "turnCompleted");
        assert_eq!(payload.as_object().unwrap().len(), 2, "only aps + ruagent");
        // Request headers: priority 10 (plan decision 3), alert type,
        // one-hour expiration, apns-id = notice id.
        assert_eq!(
            request.expiration_secs,
            1_700_000_000 + PUSH_EXPIRATION_SECS
        );
        // apns-id is a canonical UUID derived deterministically from the
        // notice id — the raw ntf-* id never leaves the device as a
        // header (it stays in the payload as nid).
        assert_ne!(request.apns_id, "ntf-run-1");
        assert_eq!(request.apns_id.len(), 36);
        assert_eq!(request.apns_id.chars().filter(|c| *c == '-').count(), 4);
        assert!(
            request
                .apns_id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b'-')
        );
        // Deterministic: same notice id → same apns-id (retry idempotency).
        let again = sender
            .build_request(
                &notice(),
                &"ab".repeat(32),
                SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            )
            .expect("build request again");
        assert_eq!(request.apns_id, again.apns_id);
        assert_eq!(request.topic, "ru.agent.mobile");
        assert!(request.path.starts_with("/3/device/"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn provider_token_is_reused_within_fifty_minutes() {
        let dir = tempdir();
        let path = write_key(&dir, 0o600);
        let sender = configured_sender(&path);
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let first = sender
            .build_request(&notice(), "tok", t0)
            .unwrap()
            .authorization;
        let again = sender
            .build_request(&notice(), "tok", t0 + Duration::from_secs(49 * 60))
            .unwrap()
            .authorization;
        assert_eq!(first, again);
        let later = sender
            .build_request(&notice(), "tok", t0 + Duration::from_secs(51 * 60))
            .unwrap()
            .authorization;
        assert_ne!(first, later);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn interpret_response_matrix() {
        // 200 → accepted, honestly NOT a delivery confirmation.
        assert_eq!(interpret_response(200, b""), PushOutcome::Accepted);
        // 410 with Apple's timestamp carries the evidence.
        let body = br#"{"reason":"Unregistered","timestamp":1700000000000}"#;
        match interpret_response(410, body) {
            PushOutcome::TokenDead { evidence_ms } => {
                assert_eq!(evidence_ms, Some(1_700_000_000_000))
            }
            other => panic!("{other:?}"),
        }
        // 410 without Apple's timestamp is INCONCLUSIVE evidence: the
        // arrival time must never substitute (a newer registration would
        // be falsely condemned).
        match interpret_response(410, b"{}") {
            PushOutcome::TokenDead { evidence_ms } => assert_eq!(evidence_ms, None),
            other => panic!("{other:?}"),
        }
        // 400 BadDeviceToken is also terminal for the token.
        let bad = br#"{"reason":"BadDeviceToken"}"#;
        assert!(matches!(
            interpret_response(400, bad),
            PushOutcome::TokenDead { .. }
        ));
        // Other 400s are permanent daemon errors.
        let topic = br#"{"reason":"BadTopic"}"#;
        assert!(matches!(
            interpret_response(400, topic),
            PushOutcome::Permanent(_)
        ));
        for status in [429u16, 500, 503] {
            assert!(matches!(
                interpret_response(status, b""),
                PushOutcome::Transient(_)
            ));
        }
        assert!(matches!(
            interpret_response(403, b""),
            PushOutcome::Permanent(_)
        ));
    }

    #[test]
    fn retry_delays_are_bounded() {
        assert_eq!(RETRY_DELAYS.len(), 3);
        assert!(RETRY_DELAYS[0] < RETRY_DELAYS[1]);
        assert!(RETRY_DELAYS[1] < RETRY_DELAYS[2]);
    }

    /// The local test transport: a loopback TLS+HTTP/2 server that speaks
    /// the real protocol bytes. The SAME production client path
    /// (`post_h2`) drives it — headers, body and status handling are
    /// verified end-to-end without touching Apple (plan decision 4).
    /// There is no fake endpoint in production code: the test server
    /// exists only here.
    #[tokio::test]
    async fn post_h2_against_local_tls_server() {
        use rcgen::{CertificateParams, KeyPair};
        use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

        let key_pair = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
        params.distinguished_name = rcgen::DistinguishedName::new();
        let cert = params.self_signed(&key_pair).unwrap();
        let cert_der: CertificateDer<'static> = cert.der().clone();
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pair.serialize_der()));

        let mut server_config = tokio_rustls::rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der.clone()], key_der)
            .unwrap();
        server_config.alpn_protocols = vec![b"h2".to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(server_config));

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();

        // The server: accept one TLS+h2 connection, capture method,
        // path, the APNs headers and the body, answer 200.
        let (captured_tx, captured_rx) =
            std::sync::mpsc::channel::<(String, String, Vec<(String, String)>, Vec<u8>)>();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let stream = acceptor.accept(stream).await.unwrap();
            let mut connection = h2::server::handshake(stream).await.unwrap();
            let (request, mut respond) = connection.accept().await.unwrap().unwrap();
            let (parts, mut stream_body) = request.into_parts();
            let mut body = Vec::new();
            while let Some(chunk) = stream_body.data().await {
                body.extend_from_slice(&chunk.unwrap());
            }
            let headers: Vec<(String, String)> = parts
                .headers
                .iter()
                .map(|(name, value)| {
                    (
                        name.as_str().to_owned(),
                        value.to_str().unwrap_or("?").to_owned(),
                    )
                })
                .collect();
            let _ = captured_tx.send((
                parts.method.to_string(),
                parts.uri.to_string(),
                headers,
                body,
            ));
            let mut send = respond
                .send_response(
                    hyper::Response::builder().status(200).body(()).unwrap(),
                    false,
                )
                .unwrap();
            send.send_data(bytes::Bytes::from_static(b"{}"), true)
                .unwrap();
            // The h2 server connection only makes progress while it is
            // polled: keep accepting (and thus driving) until the peer
            // goes away, so our response actually reaches the wire.
            while let Some(result) = connection.accept().await {
                if result.is_err() {
                    break;
                }
            }
        });

        // The client: production config PLUS the self-signed cert as the
        // only extra root — the test's trust anchor, nothing user-facing.
        let mut roots = tokio_rustls::rustls::RootCertStore::empty();
        roots.add(cert_der).unwrap();
        let mut tls = tokio_rustls::rustls::ClientConfig::builder_with_provider(
            std::sync::Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider()),
        )
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();

        let dir = tempdir();
        let path = write_key(&dir, 0o600);
        let sender = configured_sender(&path);
        let request = sender
            .build_request(&notice(), &"ab".repeat(32), SystemTime::now())
            .unwrap();
        let result = post_h2("127.0.0.1", port, "localhost", &request, tls, &|| true)
            .await
            .expect("post_h2 against local server");
        let PostResult::Posted(status, body) = result else {
            panic!("the always-valid revalidate must post: {result:?}");
        };
        assert_eq!(status, 200);
        assert_eq!(body, b"{}");
        let (method, path, headers, captured_body) = captured_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("server captured the request");
        assert_eq!(method, "POST");
        // h2 may reconstruct the request target as the absolute URI the
        // client built; the device-token resource path is what matters.
        assert!(path.contains("/3/device/"), "{path}");
        let header = |name: &str| -> Option<String> {
            headers
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(header("apns-push-type").as_deref(), Some("alert"));
        assert_eq!(header("apns-priority").as_deref(), Some("10"));
        assert_eq!(header("apns-topic").as_deref(), Some("ru.agent.mobile"));
        let apns_id = header("apns-id").expect("apns-id header");
        assert_eq!(
            apns_id.len(),
            36,
            "apns-id must be a canonical UUID: {apns_id}"
        );
        assert_ne!(
            apns_id, "ntf-run-1",
            "the internal notice id must not leak as the apns-id header"
        );
        assert!(
            header("authorization")
                .map(|value| value.starts_with("bearer ey"))
                .unwrap_or(false),
            "provider token must ride as a bearer header"
        );
        let payload: serde_json::Value = serde_json::from_slice(&captured_body).unwrap();
        assert_eq!(payload["aps"]["alert"]["body"], "一个会话的工作已完成");
        std::fs::remove_dir_all(&dir).ok();
    }
}

// ---------------------------------------------------------------------------
// Loopback APNs test transport support (shared by apns/deliver tests).
// A real TLS+HTTP/2 server on 127.0.0.1 — the production post_h2 speaks
// to it byte-for-byte. Nothing of this exists in production paths.
// ---------------------------------------------------------------------------
#[cfg(test)]
pub(crate) mod loopback {
    use super::Duration;

    /// What the server captured of one request.
    pub(crate) struct Captured {
        pub(crate) method: String,
        pub(crate) path: String,
        pub(crate) headers: Vec<(String, String)>,
        pub(crate) body: Vec<u8>,
    }

    /// A running loopback h2 server: counts requests, serves them with
    /// the scripted status, optionally stalls the TLS accept so the
    /// client's handshake window stays open while the test mutates
    /// authorization facts.
    pub(crate) struct Server {
        pub(crate) port: u16,
        pub(crate) tls_client_config: tokio_rustls::rustls::ClientConfig,
        pub(crate) requests: std::sync::Arc<std::sync::Mutex<Vec<Captured>>>,
        /// Fires when the TCP connection was accepted but the TLS accept
        /// is deliberately stalled — the deterministic point INSIDE the
        /// client's handshake window.
        pub(crate) handshake_started: std::sync::Arc<tokio::sync::Notify>,
        /// The test resolves the stall when it is done mutating state.
        pub(crate) release_handshake: std::sync::Arc<tokio::sync::Notify>,
        stall: std::sync::Arc<std::sync::atomic::AtomicBool>,
        stop: std::sync::Arc<tokio::sync::Notify>,
        status: std::sync::Arc<std::sync::atomic::AtomicU16>,
    }

    impl Server {
        pub(crate) fn start(status: u16, response_body: &'static [u8]) -> Self {
            use rcgen::{CertificateParams, KeyPair};
            use tokio_rustls::rustls::pki_types::{
                CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer,
            };

            let key_pair = KeyPair::generate().unwrap();
            let mut params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
            params.distinguished_name = rcgen::DistinguishedName::new();
            let cert = params.self_signed(&key_pair).unwrap();
            let cert_der: CertificateDer<'static> = cert.der().clone();
            let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pair.serialize_der()));

            let mut server_config = tokio_rustls::rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(vec![cert_der.clone()], key_der)
                .unwrap();
            server_config.alpn_protocols = vec![b"h2".to_vec()];
            let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(server_config));

            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            listener.set_nonblocking(true).unwrap();
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();

            let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let handshake_started = std::sync::Arc::new(tokio::sync::Notify::new());
            let release_handshake = std::sync::Arc::new(tokio::sync::Notify::new());
            let stall = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop = std::sync::Arc::new(tokio::sync::Notify::new());

            let status_arc = std::sync::Arc::new(std::sync::atomic::AtomicU16::new(status));
            let server = Self {
                port,
                requests: std::sync::Arc::clone(&requests),
                handshake_started: std::sync::Arc::clone(&handshake_started),
                release_handshake: std::sync::Arc::clone(&release_handshake),
                stall: std::sync::Arc::clone(&stall),
                stop: std::sync::Arc::clone(&stop),
                status: std::sync::Arc::clone(&status_arc),
                tls_client_config: {
                    let mut roots = tokio_rustls::rustls::RootCertStore::empty();
                    roots.add(cert_der).unwrap();
                    let mut tls = tokio_rustls::rustls::ClientConfig::builder_with_provider(
                        std::sync::Arc::new(
                            tokio_rustls::rustls::crypto::aws_lc_rs::default_provider(),
                        ),
                    )
                    .with_safe_default_protocol_versions()
                    .unwrap()
                    .with_root_certificates(roots)
                    .with_no_client_auth();
                    tls.alpn_protocols = vec![b"h2".to_vec()];
                    tls
                },
            };

            tokio::spawn(async move {
                loop {
                    let accept = listener.accept();
                    let stopper = stop.notified();
                    let (stream, _) = tokio::select! {
                        accepted = accept => match accepted {
                            Ok(pair) => pair,
                            Err(_) => continue,
                        },
                        () = stopper => break,
                    };
                    let acceptor = acceptor.clone();
                    let requests = std::sync::Arc::clone(&requests);
                    let handshake_started = std::sync::Arc::clone(&handshake_started);
                    let release_handshake = std::sync::Arc::clone(&release_handshake);
                    let stall = std::sync::Arc::clone(&stall);
                    let status_flag = std::sync::Arc::clone(&status_arc);
                    tokio::spawn(async move {
                        // The stall: inside the client's TLS/h2 handshake
                        // window, deterministic — the test observes
                        // handshake_started, mutates authorization, then
                        // releases.
                        // Once-only stall: after the test releases, later
                        // connections (the re-grant proof) proceed
                        // immediately — a still-armed stall would wedge
                        // them on a notification nobody sends again.
                        if stall.swap(false, std::sync::atomic::Ordering::AcqRel) {
                            handshake_started.notify_waiters();
                            release_handshake.notified().await;
                        }
                        let Ok(stream) = acceptor.accept(stream).await else {
                            return;
                        };
                        let mut connection = match h2::server::handshake(stream).await {
                            Ok(connection) => connection,
                            Err(_) => return,
                        };
                        while let Some(result) = connection.accept().await {
                            let Ok((request, mut respond)) = result else {
                                break;
                            };
                            let (parts, mut stream_body) = request.into_parts();
                            let mut body = Vec::new();
                            while let Some(chunk) = stream_body.data().await {
                                match chunk {
                                    Ok(chunk) => body.extend_from_slice(&chunk),
                                    Err(_) => break,
                                }
                            }
                            let headers: Vec<(String, String)> = parts
                                .headers
                                .iter()
                                .map(|(name, value)| {
                                    (
                                        name.as_str().to_owned(),
                                        value.to_str().unwrap_or("?").to_owned(),
                                    )
                                })
                                .collect();
                            requests.lock().unwrap().push(Captured {
                                method: parts.method.to_string(),
                                path: parts.uri.to_string(),
                                headers,
                                body,
                            });
                            let current_status =
                                status_flag.load(std::sync::atomic::Ordering::Acquire);
                            if let Ok(mut send) = respond.send_response(
                                hyper::Response::builder()
                                    .status(current_status)
                                    .body(())
                                    .unwrap(),
                                false,
                            ) {
                                let _ =
                                    send.send_data(bytes::Bytes::from_static(response_body), true);
                            }
                        }
                    });
                }
            });
            server
        }

        pub(crate) fn set_status(&self, status: u16) {
            self.status
                .store(status, std::sync::atomic::Ordering::Release);
        }

        pub(crate) fn stall_handshakes(&self) {
            self.stall.store(true, std::sync::atomic::Ordering::Release);
        }

        pub(crate) fn request_count(&self) -> usize {
            self.requests.lock().unwrap().len()
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.stop.notify_waiters();
            self.release_handshake.notify_waiters();
        }
    }
}
