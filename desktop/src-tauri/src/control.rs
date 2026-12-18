use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(10);

pub fn connect_socket(socket: &Path, budget: Duration) -> std::io::Result<UnixStream> {
    let stream = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    stream.connect_timeout(&socket2::SockAddr::unix(socket)?, budget)?;
    Ok(stream.into())
}

#[derive(Debug)]
pub enum ControlError {
    Io(std::io::Error),
    Rpc(Value),
    Invalid(String),
    Incompatible(String),
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "{}", crate::lang::tr_args("后台连接失败 {{v0}}", &[&error.to_string()])),
            Self::Rpc(error) => write!(formatter, "{}", crate::lang::tr_args("后台 RPC 失败 {{v0}}", &[&error.to_string()])),
            Self::Invalid(detail) | Self::Incompatible(detail) => formatter.write_str(detail),
        }
    }
}

impl From<ControlError> for String {
    fn from(error: ControlError) -> String {
        error.to_string()
    }
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DaemonStatus {
    pub pid: u32,
    pub protocol_version: u32,
    pub kernel_version: String,
    pub build_id: Option<String>,
    pub sock_path: String,
    pub exe_path: String,
    pub draining: bool,
}

pub fn validate_initialize(value: &Value, expected_build: Option<&str>) -> Result<(), String> {
    if value.pointer("/auth/scope/kind").and_then(Value::as_str) != Some("local")
        || value.pointer("/auth/serverRole").and_then(Value::as_str) != Some("daemon")
        || value
            .get("pid")
            .and_then(Value::as_u64)
            .filter(|pid| *pid > 0 && *pid <= u32::MAX as u64)
            .is_none()
    {
        return Err(crate::lang::tr_args("无法核实本机 daemon 身份 {{v0}}", &[&value.to_string()]));
    }
    let protocol: u32 = serde_json::from_value(
        value
            .get("protocolVersion")
            .cloned()
            .ok_or_else(|| crate::lang::tr("initialize 缺少 protocolVersion"))?,
    )
    .map_err(|error| crate::lang::tr_args("initialize 协议无效 {{v0}}", &[&error.to_string()]))?;
    business_compatibility(
        protocol,
        value.get("buildId").and_then(Value::as_str),
        expected_build,
    )
}

pub fn business_compatibility(
    protocol: u32,
    build: Option<&str>,
    expected: Option<&str>,
) -> Result<(), String> {
    let current = crate::protocol_generated::PROTOCOL_VERSION;
    if protocol != current {
        return Err(crate::lang::tr_args(
            "后台协议 {{v0}}，桌面协议 {{v1}}，需要更新后台",
            &[&protocol.to_string(), &current.to_string()],
        ));
    }
    if let Some(expected) = expected {
        if expected.is_empty() {
            return Err(crate::lang::tr("发布包缺少构建标识，请重新打包"));
        }
        if build != Some(expected) {
            return Err(crate::lang::tr_args(
                "后台需要更新。后台 {{v0}} / 协议 {{v1}}，桌面 {{v2}} / 协议 {{v3}}",
                &[
                    &short_build(build),
                    &protocol.to_string(),
                    &short_build(Some(expected)),
                    &current.to_string(),
                ],
            ));
        }
    }
    Ok(())
}

pub fn short_build(build: Option<&str>) -> String {
    build
        .map(|value| value.chars().take(8).collect())
        .unwrap_or_else(|| crate::lang::tr("无构建标识"))
}

pub struct ControlConn {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
    next_id: u64,
    budget: Duration,
    connecting_deadline: Option<Instant>,
    pub pid: u32,
    pub sock_path: String,
    pub kernel_version: String,
    pub exe_path: String,
    pub protocol_version: u32,
    pub build_id: Option<String>,
    pub draining: bool,
}

impl ControlConn {
    pub fn connect(socket: &Path) -> Result<Self, ControlError> {
        Self::connect_with_budget(socket, TIMEOUT)
    }

    pub fn connect_with_budget(socket: &Path, budget: Duration) -> Result<Self, ControlError> {
        let deadline = Instant::now() + budget;
        let stream = connect_socket(socket, budget).map_err(ControlError::Io)?;
        let reader = BufReader::new(stream.try_clone().map_err(ControlError::Io)?);
        let mut conn = Self {
            stream,
            reader,
            next_id: 0,
            budget,
            connecting_deadline: Some(deadline),
            pid: 0,
            sock_path: String::new(),
            kernel_version: String::new(),
            exe_path: String::new(),
            protocol_version: 0,
            build_id: None,
            draining: false,
        };
        let current = crate::protocol_generated::PROTOCOL_VERSION;
        let mut negotiated = current;
        let init = match conn.initialize(current) {
            Ok(init) => init,
            Err(ControlError::Rpc(error))
                if error.pointer("/data/code").and_then(Value::as_str)
                    == Some("PROTOCOL_MISMATCH") =>
            {
                let protocol = mismatch_protocol(&error, current)?;
                if !matches!(protocol, 5 | 6 | 7) {
                    return Err(ControlError::Incompatible(crate::lang::tr_args(
                        "后台协议 {{v0}}，桌面协议 {{v1}}。此协议尚无经过验证的管理兼容路径，不能更新该实例",
                        &[&protocol.to_string(), &current.to_string()],
                    )));
                }
                negotiated = protocol;
                conn.initialize(protocol)?
            }
            Err(error) => return Err(error),
        };
        if init.get("protocolVersion").and_then(Value::as_u64) != Some(negotiated as u64) {
            return Err(ControlError::Incompatible(crate::lang::tr_args(
                "后台 initialize 协议与本次握手协议 {{v0}} 不一致 {{v1}}",
                &[&negotiated.to_string(), &init.to_string()],
            )));
        }
        if init.pointer("/auth/scope/kind").and_then(Value::as_str) != Some("local")
            || init.pointer("/auth/serverRole").and_then(Value::as_str) != Some("daemon")
        {
            return Err(ControlError::Invalid(crate::lang::tr_args(
                "后台没有按本机 daemon 身份应答 {{v0}}",
                &[&init.to_string()],
            )));
        }
        let status = conn.status()?;
        if status.pid == 0
            || status.sock_path != socket.to_string_lossy()
            || init.get("pid").and_then(Value::as_u64) != Some(status.pid as u64)
            || init.get("protocolVersion").and_then(Value::as_u64)
                != Some(status.protocol_version as u64)
            || init.get("kernelVersion").and_then(Value::as_str)
                != Some(status.kernel_version.as_str())
            || init.get("buildId").and_then(Value::as_str) != status.build_id.as_deref()
        {
            return Err(ControlError::Invalid(crate::lang::tr_args(
                "后台身份应答不一致 {{v0}} / {{v1}}",
                &[&init.to_string(), &format!("{status:?}")],
            )));
        }
        conn.pid = status.pid;
        conn.protocol_version = status.protocol_version;
        conn.kernel_version = status.kernel_version;
        conn.build_id = status.build_id;
        conn.sock_path = status.sock_path;
        conn.exe_path = status.exe_path;
        conn.draining = status.draining;
        conn.connecting_deadline = None;
        Ok(conn)
    }

    fn initialize(&mut self, protocol: u32) -> Result<Value, ControlError> {
        self.request("initialize", json!({"clientInfo": {"name": "ruagent-desktop-service", "version": env!("CARGO_PKG_VERSION")}, "protocolVersion": protocol}))
    }

    fn status(&mut self) -> Result<DaemonStatus, ControlError> {
        serde_json::from_value(self.request("daemon/status", json!({}))?)
            .map_err(|error| ControlError::Invalid(crate::lang::tr_args("后台 status 无法核实 {{v0}}", &[&error.to_string()])))
    }

    pub fn request(&mut self, method: &str, params: Value) -> Result<Value, ControlError> {
        if !matches!(
            method,
            "initialize" | "daemon/status" | "daemon/activity" | "daemon/shutdown"
        ) {
            return Err(ControlError::Invalid(crate::lang::tr_args("管理连接不允许 {{v0}}", &[method])));
        }
        self.next_id += 1;
        let id = self.next_id;
        let deadline = self
            .connecting_deadline
            .unwrap_or_else(|| Instant::now() + self.budget);
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|duration| !duration.is_zero())
            .ok_or_else(|| {
                ControlError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    crate::lang::tr("管理请求超时"),
                ))
            })?;
        self.stream
            .set_write_timeout(Some(remaining))
            .map_err(ControlError::Io)?;
        let mut line = serde_json::to_vec(
            &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        )
        .unwrap();
        line.push(b'\n');
        self.stream.write_all(&line).map_err(ControlError::Io)?;
        loop {
            let mut buf = Vec::new();
            loop {
                let remaining = deadline
                    .checked_duration_since(Instant::now())
                    .filter(|duration| !duration.is_zero())
                    .ok_or_else(|| {
                        ControlError::Io(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            crate::lang::tr("管理请求超时"),
                        ))
                    })?;
                self.reader
                    .get_ref()
                    .set_read_timeout(Some(remaining))
                    .map_err(ControlError::Io)?;
                let bytes = self.reader.fill_buf().map_err(ControlError::Io)?;
                if bytes.is_empty() {
                    return Err(ControlError::Io(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        crate::lang::tr("后台关闭了连接"),
                    )));
                }
                let end = bytes.iter().position(|byte| *byte == b'\n');
                let consumed = end.map_or(bytes.len(), |index| index + 1);
                buf.extend_from_slice(&bytes[..consumed]);
                self.reader.consume(consumed);
                if end.is_some() {
                    break;
                }
            }
            let message: Value = serde_json::from_slice(&buf)
                .map_err(|error| ControlError::Invalid(crate::lang::tr_args("后台 JSON 无法解析 {{v0}}", &[&error.to_string()])))?;
            if message.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = message.get("error") {
                return Err(ControlError::Rpc(error.clone()));
            }
            return message
                .get("result")
                .cloned()
                .ok_or_else(|| ControlError::Invalid(crate::lang::tr("后台回复缺少 result")));
        }
    }

    pub fn verify_instance(&mut self) -> Result<(), String> {
        let status = self.status()?;
        if status.pid != self.pid
            || status.sock_path != self.sock_path
            || status.kernel_version != self.kernel_version
            || status.protocol_version != self.protocol_version
            || status.build_id != self.build_id
            || status.exe_path != self.exe_path
        {
            return Err(crate::lang::tr("后台实例身份发生变化，已中止"));
        }
        Ok(())
    }
}

fn mismatch_protocol(error: &Value, client: u32) -> Result<u32, ControlError> {
    if let Some(value) = error.pointer("/data/serverProtocolVersion") {
        return serde_json::from_value(value.clone())
            .map_err(|error| ControlError::Invalid(crate::lang::tr_args("服务端协议字段无效 {{v0}}", &[&error.to_string()])));
    }
    let prefix = format!("client protocol {client} but kernel protocol ");
    error
        .get("message")
        .and_then(Value::as_str)
        .and_then(|text| text.strip_prefix(&prefix))
        .filter(|text| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|text| text.parse().ok())
        .ok_or_else(|| {
            ControlError::Incompatible(crate::lang::tr_args("后台协议不一致，服务端协议无法确认 {{v0}}", &[&error.to_string()]))
        })
}

#[cfg(test)]
mod tests {
    #[test]
    fn error_frames_translate_in_english() {
        // Fixed frames are bilingual; the dynamic diagnostics inside stay
        // verbatim.
        let err = business_compatibility(1, Some("abc"), Some("def")).unwrap_err();
        let zh = crate::lang::tr_in(crate::ui_prefs::Language::Zh, "后台协议 {{v0}}，桌面协议 {{v1}}，需要更新后台", &["1", "2"]);
        assert!(err.contains("协议"), "{err}");
        let _ = zh;
        // english frame for the need-update path
        let en = crate::lang::tr_in(
            crate::ui_prefs::Language::En,
            "后台需要更新。后台 {{v0}} / 协议 {{v1}}，桌面 {{v2}} / 协议 {{v3}}",
            &["aaaaaaaa", "9", "bbbbbbbb", "9"],
        );
        assert!(en.starts_with("the daemon needs an update"), "{en}");
        assert!(en.contains("aaaaaaaa"), "build ids pass through verbatim: {en}");
        // the enumeration separator follows the language
        assert_eq!(crate::lang::tr_in(crate::ui_prefs::Language::En, "、", &[]), ", ");
        assert_eq!(crate::lang::tr_in(crate::ui_prefs::Language::Zh, "、", &[]), "、");
    }

    use super::*;

    fn control_peer(name: &str, respond: impl FnOnce(UnixStream, Value) + Send + 'static) -> (std::path::PathBuf, std::thread::JoinHandle<()>) {
        let socket = std::env::temp_dir().join(format!("ruagent-control-{name}-{}.sock", std::process::id()));
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let peer = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                    Err(error) => panic!("test peer accept failed {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
            stream.set_write_timeout(Some(Duration::from_secs(1))).unwrap();
            let mut request = String::new();
            BufReader::new(stream.try_clone().unwrap()).read_line(&mut request).unwrap();
            respond(stream, serde_json::from_str(&request).unwrap());
        });
        (socket, peer)
    }

    #[test]
    fn control_deadline_covers_fragmented_replies() {
        let (socket, peer) = control_peer("deadline", |mut stream, _| {
            for _ in 0..10 {
                if stream.write_all(b" ").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
        });
        let began = Instant::now();
        let result = ControlConn::connect_with_budget(&socket, Duration::from_millis(100));
        assert!(
            matches!(result, Err(ControlError::Io(error)) if matches!(error.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock))
        );
        assert!(began.elapsed() < Duration::from_millis(500));
        peer.join().unwrap();
        std::fs::remove_file(socket).unwrap();
    }

    #[test]
    fn unknown_protocol_is_incompatible_and_never_retried() {
        let (socket, peer) = control_peer("unknown", |mut stream, request| {
            writeln!(stream, "{}", json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32602,"message":"protocol mismatch","data":{"code":"PROTOCOL_MISMATCH","serverProtocolVersion":9}}})).unwrap();
            let mut next = String::new();
            assert_eq!(BufReader::new(stream).read_line(&mut next).unwrap(), 0);
        });
        let result = ControlConn::connect_with_budget(&socket, Duration::from_secs(1));
        assert!(
            matches!(result, Err(ControlError::Incompatible(detail)) if detail.contains("协议 9"))
        );
        peer.join().unwrap();
        std::fs::remove_file(socket).unwrap();
    }

    #[test]
    fn business_requires_exact_package_build() {
        assert!(business_compatibility(8, Some("release-a"), Some("release-a")).is_ok());
        assert!(business_compatibility(8, Some("release-a"), Some("release-b")).is_err());
        assert!(business_compatibility(8, None, Some("release-b")).is_err());
        assert!(business_compatibility(5, None, Some("release-b")).is_err());
        assert!(business_compatibility(8, None, None).is_ok());
        assert!(business_compatibility(8, None, Some("")).is_err());
    }

    #[test]
    fn initialize_protocol_must_match_negotiated_protocol() {
        let (socket, peer) = control_peer("wrong-init", |mut stream, request| {
            writeln!(stream, "{}", json!({"jsonrpc":"2.0","id":request["id"],"result":{"protocolVersion":9,"pid":42,"auth":{"scope":{"kind":"local"},"serverRole":"daemon"}}})).unwrap();
            let mut next = String::new();
            assert_eq!(BufReader::new(stream).read_line(&mut next).unwrap(), 0);
        });
        let result = ControlConn::connect_with_budget(&socket, Duration::from_secs(1));
        assert!(matches!(result, Err(ControlError::Incompatible(_))));
        peer.join().unwrap();
        std::fs::remove_file(socket).unwrap();
    }

    #[test]
    fn historical_mismatch_parser_accepts_only_verified_shape() {
        assert_eq!(
            mismatch_protocol(
                &json!({"message":"client protocol 8 but kernel protocol 5"}),
                8
            )
            .unwrap(),
            5
        );
        assert_eq!(
            mismatch_protocol(&json!({"data":{"serverProtocolVersion":9}}), 8).unwrap(),
            9
        );
        for message in [
            "client protocol 8 but kernel protocol 5 trailing",
            "client protocol 7 but kernel protocol 5",
            "protocol mismatch",
        ] {
            assert!(matches!(
                mismatch_protocol(&json!({"message":message}), 8),
                Err(ControlError::Incompatible(_))
            ));
        }
    }

    #[test]
    fn initialize_identity_precedes_business_readiness() {
        let mut value = json!({"protocolVersion":8,"pid":42,"buildId":"release-b","auth":{"scope":{"kind":"local"},"serverRole":"daemon"}});
        assert!(validate_initialize(&value, Some("release-b")).is_ok());
        value["buildId"] = json!("release-a");
        assert!(validate_initialize(&value, Some("release-b")).is_err());
        value["auth"]["serverRole"] = json!("stdio");
        assert!(validate_initialize(&value, None).is_err());
    }
}

/// One activity observation for the native confirmation dialog. Counts
/// are never fabricated: an observation failure is an error, and the
/// `starting` cohort is reported separately — never folded into the
/// active count.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivitySnapshot {
    pub active_sessions: u32,
    pub total_sessions: u32,
    pub starting_sessions: u32,
    pub remote_connections: u32,
    pub details: Vec<String>,
}

/// The census over an already-pinned connection. Counts are never
/// fabricated: malformed answers are errors, never zeros.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActivitySession {
    session_id: String,
    turn_running: bool,
    admin_running: bool,
    active_workers: Vec<String>,
    pending_questions: u32,
    starting: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Activity {
    sessions: Vec<ActivitySession>,
    active_sessions: u32,
    remote_connections: u32,
}

impl ActivitySnapshot {
    pub fn require_idle(&self) -> Result<(), String> {
        if self.active_sessions > 0 || self.starting_sessions > 0 {
            return Err(crate::lang::tr_args(
                "后台仍有 {{v0}} 个活动会话、{{v1}} 个创建中会话，未执行更新。{{v2}}",
                &[
                    &self.active_sessions.to_string(),
                    &self.starting_sessions.to_string(),
                    &self.details.join(&crate::lang::tr("，")),
                ],
            ));
        }
        Ok(())
    }
}

pub fn observe_activity_on(conn: &mut ControlConn) -> Result<ActivitySnapshot, String> {
    activity_snapshot(conn.request("daemon/activity", serde_json::json!({}))?)
}

pub(crate) fn activity_snapshot(value: serde_json::Value) -> Result<ActivitySnapshot, String> {
    let activity: Activity =
        serde_json::from_value(value).map_err(|error| crate::lang::tr_args("无法确认后台活动 {{v0}}", &[&error.to_string()]))?;
    let mut details = Vec::new();
    let starting_sessions = activity
        .sessions
        .iter()
        .filter(|session| session.starting)
        .count() as u32;
    for session in &activity.sessions {
        // These lines surface inside the stop/restart confirmation
        // dialogs — bilingual like the rest of that copy.
        let mut parts = Vec::new();
        if session.turn_running {
            parts.push(crate::lang::tr("回合进行中"));
        }
        if session.admin_running {
            parts.push(crate::lang::tr("管理操作进行中"));
        }
        if !session.active_workers.is_empty() {
            parts.push(crate::lang::tr_args(
                "{{v0}} 个 worker",
                &[&session.active_workers.len().to_string()],
            ));
        }
        if session.pending_questions > 0 {
            parts.push(crate::lang::tr_args(
                "{{v0}} 个待答问题",
                &[&session.pending_questions.to_string()],
            ));
        }
        if !parts.is_empty() {
            details.push(crate::lang::tr_args(
                "会话 {{v0}} {{v1}}",
                &[
                    &session.session_id.chars().take(8).collect::<String>(),
                    &parts.join(&crate::lang::tr("、")),
                ],
            ));
        }
    }
    if activity.active_sessions as usize != details.len() {
        return Err(crate::lang::tr("后台活动统计不一致，未执行更新"));
    }
    Ok(ActivitySnapshot {
        total_sessions: activity.sessions.len() as u32,
        active_sessions: activity.active_sessions,
        starting_sessions,
        remote_connections: activity.remote_connections,
        details,
    })
}
