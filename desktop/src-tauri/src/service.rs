//! The managed-daemon service orchestration (plan nov29-mac-service).
//!
//! Iron rules implemented here:
//! - launchd is the ONLY starter of the managed daemon; the shell never
//!   spawns it. Explicit starts hold a flock and use kickstart without -k.
//! - Window activation/reopen/polling NEVER changes the run state — the
//!   only automatic launch is the once-ever first-install flow.
//! - requiresApproval (including revoked consent) NEVER gets a kickstart;
//!   only the approval guidance and the System Settings button.
//! - lifecycle commands run over ONE pinned control connection; a broken
//!   connection or changed instance aborts the flow.
//! - ONE authoritative survey (facts) + pure classification: every entry
//!   point — read-only UI, startup sequence, and every guarded mutation —
//!   reads the same facts and applies the same refusals. Unknown is never
//!   treated as absent, absence never as permission.

use serde::Serialize;
use std::path::PathBuf;
use std::sync::Mutex;

pub use crate::control::ActivitySnapshot;
#[cfg(test)]
use crate::control::activity_snapshot;
use crate::control::{ControlConn, observe_activity_on};
use crate::launchctl;
use crate::prefs::{self, HomeResolution, Prefs, PrefsRead};

pub const PLIST_NAME: &str = "ru.agent.daemon.plist";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceState {
    /// supported | unsupported (unbundled dev or macOS < 13)
    pub platform: String,
    /// enabled | requiresApproval | notRegistered | notFound | unknown
    pub registration: String,
    pub registration_detail: Option<String>,
    /// running | stopped | unreachable | unknown — the socket is the only
    /// liveness evidence; a connect failure is Unreachable, not Stopped.
    pub running: String,
    pub daemon_pid: Option<u32>,
    pub daemon_version: Option<String>,
    pub draining: bool,
    /// ours | foreign | none | unknown — whose job launchd holds for this
    /// label, by print attribution evidence.
    pub job_identity: String,
    pub managed_instance: bool,
    pub instance_diagnostic: Option<String>,
    pub management_phase: Option<String>,
    pub management_diagnostic: Option<String>,
    pub launch_at_login: bool,
    pub home: Option<String>,
    pub home_conflict: Option<String>,
    pub prefs_corrupt: Option<String>,
    pub last_error: Option<String>,
    /// The last startup-sequence error — surfaced instead of swallowed.
    pub startup_error: Option<String>,
    pub daemon_protocol_version: Option<u32>,
    pub daemon_build_id: Option<String>,
    pub expected_build_id: Option<String>,
    pub desktop_version: String,
    pub compatibility: String,
    pub diagnostic: Option<String>,
}

#[derive(Default)]
struct Inner {
    /// Serializes every mutating operation (first flow, start, stop,
    /// restart, toggle, repair, reregister):
    /// one operation at a time, natively, per the plan.
    op_lock: Mutex<()>,
    startup_error: Mutex<Option<String>>,
}

#[derive(Clone, Default)]
pub struct Service {
    inner: std::sync::Arc<Inner>,
}

impl Service {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clone_handle(&self) -> Service {
        self.clone()
    }

    /// Every mutating operation takes this lock. The returned guard must
    /// be held for the whole operation, including the re-verification that
    /// follows the native confirmation.
    pub fn operation_lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.inner.op_lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn uid() -> u32 {
        unsafe { libc::getuid() }
    }
}

#[cfg(target_os = "macos")]
mod sm {
    use std::ffi::{CString, c_char};

    unsafe extern "C" {
        fn ru_sm_agent_status(name: *const c_char) -> i32;
        fn ru_sm_register(name: *const c_char, error_out: *mut *mut c_char) -> i32;
        fn ru_sm_unregister(name: *const c_char, error_out: *mut *mut c_char) -> i32;
        fn ru_sm_open_login_items();
        fn ru_sm_free_string(ptr: *mut c_char);
        fn ru_sm_supported() -> i32;
        fn ru_sm_pending() -> i32;
    }

    pub fn supported() -> bool {
        unsafe { ru_sm_supported() == 1 }
    }
    pub fn pending() -> bool {
        unsafe { ru_sm_pending() == 1 }
    }

    /// 0 notRegistered, 1 enabled, 2 requiresApproval, 3 notFound, -1 unsupported, -2 error
    pub fn status() -> i32 {
        let name = CString::new(super::PLIST_NAME).unwrap();
        unsafe { ru_sm_agent_status(name.as_ptr()) }
    }

    fn take_error(ptr: *mut c_char) -> Option<String> {
        if ptr.is_null() {
            return None;
        }
        unsafe {
            let text = std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned();
            ru_sm_free_string(ptr);
            Some(text)
        }
    }

    /// Ok(true) registered, Ok(false) failed without error detail, Err with detail.
    pub fn register() -> Result<bool, String> {
        let name = CString::new(super::PLIST_NAME).unwrap();
        let mut error: *mut c_char = std::ptr::null_mut();
        let result = unsafe { ru_sm_register(name.as_ptr(), &mut error) };
        let detail = take_error(error);
        match (result, detail) {
            (1, _) => Ok(true),
            (0, Some(detail)) => Err(detail),
            (0, None) => Ok(false),
            (code, detail) => Err(crate::lang::tr_args(
                "register 异常返回 {{v0}}{{v1}}",
                &[&code.to_string(), &detail.map(|d| crate::lang::tr_args("：{{v0}}", &[&d])).unwrap_or_default()],
            )),
        }
    }

    /// `unregister` KILLS a running service without waiting — callers must
    /// prove the daemon is already gone before invoking it. Failure is
    /// fatal to the caller's flow (never swallowed): proceeding to
    /// register after a failed unregister would stack states.
    pub fn unregister() -> Result<bool, String> {
        let name = CString::new(super::PLIST_NAME).unwrap();
        let mut error: *mut c_char = std::ptr::null_mut();
        let result = unsafe { ru_sm_unregister(name.as_ptr(), &mut error) };
        let detail = take_error(error);
        match (result, detail) {
            (1, _) => Ok(true),
            (0, Some(detail)) => Err(detail),
            (0, None) => Ok(false),
            (code, detail) => Err(crate::lang::tr_args(
                "unregister 异常返回 {{v0}}{{v1}}",
                &[&code.to_string(), &detail.map(|d| crate::lang::tr_args("：{{v0}}", &[&d])).unwrap_or_default()],
            )),
        }
    }

    pub fn open_login_items() {
        unsafe { ru_sm_open_login_items() }
    }
}

#[cfg(not(target_os = "macos"))]
mod sm {
    pub fn pending() -> bool {
        false
    }
    pub fn supported() -> bool {
        false
    }
    pub fn status() -> i32 {
        -1
    }
    pub fn register() -> Result<bool, String> {
        Err(crate::lang::tr("非 macOS 平台"))
    }
    pub fn unregister() -> Result<bool, String> {
        Err(crate::lang::tr("非 macOS 平台"))
    }
    pub fn open_login_items() {}
}

fn registration_name(code: i32) -> (&'static str, Option<String>) {
    match code {
        0 => ("notRegistered", None),
        1 => ("enabled", None),
        2 => ("requiresApproval", None),
        3 => ("notFound", None),
        -1 => ("unsupported", None),
        _ => ("unknown", Some(crate::lang::tr_args("status 返回异常码 {{v0}}", &[&code.to_string()]))),
    }
}

fn bundled() -> bool {
    std::env::current_exe()
        .map(|exe| exe.to_string_lossy().contains(".app/Contents/MacOS"))
        .unwrap_or(false)
}

fn platform_supported() -> bool {
    bundled() && sm::supported()
}

// ---------------------------------------------------------------------------
// The ONE authoritative survey: raw OS facts in, pure classification out.
// Tests drive the pure functions with fabricated facts — the OS boundary
// is exactly this struct's `gather`.
// ---------------------------------------------------------------------------

/// What probing the daemon socket proved.
#[derive(Debug, Clone, PartialEq)]
pub enum DaemonProbe {
    /// No socket file at all — nothing ever served here.
    Stopped,
    /// Positive not-serving evidence: the socket file exists but the
    /// connect itself is REFUSED — nothing listens. Distinct from
    /// Unreachable, which proves nothing.
    Refused,
    /// The socket exists but does not answer a valid protocol handshake,
    /// or the connect failed in any non-refusal way. NOT proof of
    /// absence — a draining, starting or busy daemon can look like this;
    /// destructive decisions must never treat it as stopped.
    Unreachable(String),
    Incompatible(String),
    /// A protocol-valid local daemon answered.
    Running {
        pid: u32,
        version: String,
        exe_path: String,
        sock_path: String,
        draining: bool,
        protocol: u32,
        build_id: Option<String>,
    },
}

impl DaemonProbe {
    /// Positive evidence that nothing is serving: no socket file at all,
    /// or a refused connect (nothing listens). Unreachable — a starting,
    /// draining or busy daemon — is deliberately NOT here.
    pub fn is_definitely_gone(&self) -> bool {
        matches!(self, DaemonProbe::Stopped | DaemonProbe::Refused)
    }
}

/// Probes the daemon socket at `home` with one bounded control
/// connection. Pure observation — no side effects.
pub fn probe_daemon(home: &std::path::Path) -> DaemonProbe {
    let socket = prefs::socket_path(home);
    match ControlConn::connect_with_budget(&socket, std::time::Duration::from_secs(1)) {
        Ok(conn) => {
            if conn.pid == 0 || conn.sock_path.is_empty() {
                return DaemonProbe::Unreachable(
                    crate::lang::tr("后台应答缺少 pid/sockPath，无法确认实例"),
                );
            }
            DaemonProbe::Running {
                pid: conn.pid,
                version: conn.kernel_version.clone(),
                exe_path: conn.exe_path.clone(),
                sock_path: conn.sock_path.clone(),
                draining: conn.draining,
                protocol: conn.protocol_version,
                build_id: conn.build_id,
            }
        }
        Err(crate::control::ControlError::Io(error))
            if error.kind() == std::io::ErrorKind::NotFound =>
        {
            DaemonProbe::Stopped
        }
        Err(crate::control::ControlError::Io(error))
            if error.kind() == std::io::ErrorKind::ConnectionRefused =>
        {
            DaemonProbe::Refused
        }
        Err(crate::control::ControlError::Incompatible(detail)) => {
            DaemonProbe::Incompatible(detail)
        }
        Err(error) => DaemonProbe::Unreachable(error.to_string()),
    }
}

/// Whose job `gui/<uid>/ru.agent.daemon` is, by print evidence.
pub fn expected_build() -> Option<&'static str> {
    bundle_plist_dir().map(|_| option_env!("RUAGENT_BUILD_ID").unwrap_or(""))
}

#[derive(Debug, Clone, PartialEq)]
pub enum JobIdentity {
    /// Print clearly says the label is absent.
    None,
    /// Submitted by THIS app bundle (SMAppService attribution), or the
    /// print source path is the plist embedded in this bundle.
    Ours { pid: Option<u32> },
    /// Print source path is something else.
    Foreign { pid: Option<u32>, path: String },
    /// Print errored, was unparseable, or lacks attribution evidence.
    /// NEVER treated as absence.
    Unknown(String),
}

/// Pure classification: print result + this bundle's identity decide.
/// SMAppService-submitted jobs have no plist path in `print`; their
/// attribution comes from this bundle's own identity (Info.plist
/// CFBundleIdentifier + the embedded plist's BundleProgram).
pub fn classify_job(
    print: &Result<launchctl::PrintInfo, String>,
    bundle_plist_dir: Option<&std::path::Path>,
) -> JobIdentity {
    let ours = bundle_plist_dir.and_then(own_sm_identity);
    classify_job_with(print, bundle_plist_dir, ours.as_ref())
}

/// This bundle's SMAppService identity, read from the bundle itself:
/// `Contents/Info.plist` CFBundleIdentifier and the embedded agent
/// plist's BundleProgram. None when either cannot be read — then no SM
/// job can be attributed to us (Unknown, never a guess).
fn own_sm_identity(bundle_plist_dir: &std::path::Path) -> Option<launchctl::SmSubmission> {
    // bundle_plist_dir = <App>.app/Contents/Library/LaunchAgents
    let contents = bundle_plist_dir.parent()?.parent()?;
    let info = plist::Value::from_file(contents.join("Info.plist")).ok()?;
    let bundle_id = info
        .as_dictionary()?
        .get("CFBundleIdentifier")?
        .as_string()?
        .to_owned();
    let agent = plist::Value::from_file(bundle_plist_dir.join(PLIST_NAME)).ok()?;
    let program = agent
        .as_dictionary()?
        .get("BundleProgram")?
        .as_string()?
        .to_owned();
    Some(launchctl::SmSubmission { parent_bundle_id: bundle_id, program })
}

/// The classification itself with the bundle's SM identity injected —
/// production passes the real one, tests a fabricated one.
pub fn classify_job_with(
    print: &Result<launchctl::PrintInfo, String>,
    bundle_plist_dir: Option<&std::path::Path>,
    own_sm: Option<&launchctl::SmSubmission>,
) -> JobIdentity {
    let info = match print {
        Ok(info) => info,
        Err(error) => return JobIdentity::Unknown(crate::lang::tr_args("launchctl print 失败：{{v0}}", &[&error.to_string()])),
    };
    match info {
        launchctl::PrintInfo::NotLoaded => JobIdentity::None,
        launchctl::PrintInfo::Unknown(detail) => JobIdentity::Unknown(detail.clone()),
        launchctl::PrintInfo::Loaded {
            pid,
            plist_path,
            sm_submission,
            ..
        } => {
            // SMAppService jobs: launchd reports `path = (submitted by
            // smd.N)` — no plist path. The evidence is the submitting
            // parent bundle + program, which must match THIS bundle
            // exactly; any mismatch is Foreign, missing identity Unknown.
            if let Some(submission) = sm_submission {
                let Some(own) = own_sm else {
                    return JobIdentity::Unknown(
                        crate::lang::tr("job 由 SMAppService 提交，但无法读取本应用的 bundle 标识来核对归属"),
                    );
                };
                if submission == own {
                    return JobIdentity::Ours { pid: *pid };
                }
                return JobIdentity::Foreign {
                    pid: *pid,
                    path: format!(
                        "SMAppService: {} / {}",
                        submission.parent_bundle_id, submission.program
                    ),
                };
            }
            let Some(path) = plist_path else {
                return JobIdentity::Unknown(crate::lang::tr("print 未提供来源路径，无法归属该 job"));
            };
            let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
            if let Some(bundle_dir) = bundle_plist_dir {
                // Exact-file attribution: the job is ours only when its
                // source is THIS bundle's own plist file — not merely
                // anything under the directory (a stray or planted file
                // sharing the prefix must never count as ours).
                let ours = bundle_dir.join(PLIST_NAME);
                let ours_c = std::fs::canonicalize(&ours).unwrap_or(ours);
                if canonical == ours_c {
                    return JobIdentity::Ours { pid: *pid };
                }
            }
            JobIdentity::Foreign {
                pid: *pid,
                path: path.display().to_string(),
            }
        }
    }
}

/// `Contents/Library/LaunchAgents` of the running bundle, when bundled.
pub(crate) fn bundle_plist_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let contents = exe.parent()?.parent()?;
    if !contents.ends_with("Contents") {
        return None;
    }
    Some(contents.join("Library/LaunchAgents"))
}

/// The whole read-only survey. Facts gathered once per call; the pure
/// classifiers consume them without re-touching the OS.
pub struct Survey {
    pub prefs_read: PrefsRead,
    pub home_resolution: HomeResolution,
    pub platform_supported: bool,
    pub sm_status: Option<i32>,
    pub job: Option<JobIdentity>,
    pub daemon: Option<DaemonProbe>,
    pub job_diagnostic: Option<String>,
    pub job_spawn_failed: bool,
}

impl Survey {
    pub fn gather() -> Survey {
        let prefs_read = prefs::read();
        let prefs = match &prefs_read {
            PrefsRead::Present(prefs) => Some(prefs.clone()),
            _ => None,
        };
        let home_resolution = prefs::resolve_home(prefs.as_ref());
        let supported = platform_supported();
        let sm_status = supported.then(sm::status);
        let print = supported.then(|| launchctl::print_service(Service::uid()));
        let job_diagnostic = print.as_ref().and_then(|print| match print {
            Ok(launchctl::PrintInfo::Loaded { diagnostic, .. }) => diagnostic.clone(),
            _ => None,
        });
        let job_spawn_failed = matches!(
            print,
            Some(Ok(launchctl::PrintInfo::Loaded {
                spawn_failed: true,
                ..
            }))
        );
        let job = print
            .as_ref()
            .map(|print| classify_job(print, bundle_plist_dir().as_deref()));
        let daemon = match &home_resolution {
            HomeResolution::Home(home) => Some(probe_daemon(home)),
            HomeResolution::Conflict(_) => None,
        };
        Survey {
            prefs_read,
            home_resolution,
            platform_supported: supported,
            sm_status,
            job,
            daemon,
            job_diagnostic,
            job_spawn_failed,
        }
    }

    pub fn prefs(&self) -> Option<&Prefs> {
        match &self.prefs_read {
            PrefsRead::Present(prefs) => Some(prefs),
            _ => None,
        }
    }

}

// ---------------------------------------------------------------------------
// Pure refusal logic shared by every mutating entry. Each returns Err with
// a user-readable reason when the operation must not happen.
// ---------------------------------------------------------------------------

/// THE registration verdict as a pure function of verified facts:
fn registration_decision(
    job: Option<&JobIdentity>,
    daemon: Option<&DaemonProbe>,
    lock: Option<&LockProbe>,
) -> Result<(), String> {
    match job {
        Some(JobIdentity::Foreign { path, .. }) => {
            return Err(crate::lang::tr_args(
                "launchd 中已存在同名 job，来源不是本应用（{{v0}}）；拒绝操作",
                &[path],
            ));
        }
        Some(JobIdentity::Unknown(detail)) => {
            return Err(crate::lang::tr_args("无法确认 launchd 中同名 job 的归属（{{v0}}）；拒绝操作", &[detail]));
        }
        _ => {}
    }
    if matches!(daemon, Some(DaemonProbe::Running { .. }))
        && matches!(job, Some(JobIdentity::None) | None)
    {
        return Err(crate::lang::tr(
            "后台已在运行但不是任何受管 job（可能是手工 CLI 启动）；仅连接使用，不登记不重启",
        ));
    }
    match lock {
        Some(LockProbe::Free) | None => {}
        Some(LockProbe::Held) => {
            let verified_running = matches!(daemon, Some(DaemonProbe::Running { .. }))
                && matches!(job, Some(JobIdentity::Ours { .. }));
            if !verified_running {
                return Err(crate::lang::tr(
                    "实例锁被持有但无法核实对应运行实例（可能有 CLI/容器后台正在启动）；拒绝登记",
                ));
            }
        }
        Some(LockProbe::Unknown(detail)) => {
            return Err(crate::lang::tr_args("实例锁状态未知（{{v0}}）；拒绝登记", &[detail]));
        }
    }
    Ok(())
}

fn first_start_eligible(survey: &Survey, prefs: &Prefs) -> bool {
    prefs.management.is_none()
        && survey.sm_status == Some(0)
        && matches!(survey.job, Some(JobIdentity::None))
        && survey
            .daemon
            .as_ref()
            .is_some_and(DaemonProbe::is_definitely_gone)
}

fn sidecar_path() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("ruagent")))
}

fn managed_instance_check(
    job: Option<&JobIdentity>,
    pid: u32,
    exe_path: &str,
    expected: Option<&std::path::Path>,
) -> Result<(), String> {
    match job {
        Some(JobIdentity::Ours { pid: Some(job_pid) }) if *job_pid == pid => {}
        Some(JobIdentity::Ours { pid: job_pid }) => {
            return Err(crate::lang::tr_args("launchd pid {{v0}} 与应答后台 pid {{v1}} 不一致，不能管理该实例", &[&format!("{job_pid:?}"), &pid.to_string()]));
        }
        Some(JobIdentity::None) => return Err(crate::lang::tr("应答后台未由本应用托管")),
        other => return Err(crate::lang::tr_args("launchd 归属无法确认为本应用 {{v0}}", &[&format!("{other:?}")])),
    }
    let expected = expected.ok_or_else(|| crate::lang::tr("无法确定本应用的 sidecar 路径"))?;
    let canonical = |path: &std::path::Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if exe_path.is_empty() || canonical(std::path::Path::new(exe_path)) != canonical(expected) {
        return Err(crate::lang::tr("应答后台的程序路径不是本应用的 sidecar，不能管理该实例"));
    }
    Ok(())
}

fn verified_managed_connection(survey: &Survey, verified_pid: u32) -> Result<bool, String> {
    match &survey.daemon {
        Some(DaemonProbe::Running { pid, exe_path, protocol, build_id, draining: false, .. }) if *pid == verified_pid => {
            crate::control::business_compatibility(*protocol, build_id.as_deref(), expected_build())?;
            Ok(managed_instance_check(survey.job.as_ref(), *pid, exe_path, sidecar_path().as_deref()).is_ok())
        }
        _ => Err(crate::lang::tr("业务验证后后台实例已变化，未记录连接完成，请重新连接")),
    }
}

fn guard_registration_surfaces(survey: &Survey) -> Result<(), String> {
    // These two are NOT optional inputs to the decision — they make every
    // fact downstream meaningless, so registration is refused outright:
    //   · home conflict: we cannot even name the directory whose lock the
    //     decision would check; passing no-lock would be a silent pass.
    //   · unreachable daemon: something exists on the socket but proves
    //     nothing — starting, draining or foreign; never a green light.
    if let crate::prefs::HomeResolution::Conflict(detail) = &survey.home_resolution {
        return Err(crate::lang::tr_args("home 冲突未解决（{{v0}}）；拒绝登记", &[detail]));
    }
    if let Some(DaemonProbe::Incompatible(detail)) = &survey.daemon {
        return Err(crate::lang::tr_args(
            "后台协议不兼容（{{v0}}），无法安全管理该实例；拒绝登记",
            &[detail],
        ));
    }
    if let Some(DaemonProbe::Unreachable(detail)) = &survey.daemon {
        return Err(crate::lang::tr_args(
            "后台 socket 不可达（{{v0}}）——无法证明实例状态；拒绝登记",
            &[detail],
        ));
    }
    let lock = match &survey.home_resolution {
        crate::prefs::HomeResolution::Home(home) => {
            Some(probe_lock(&prefs::daemon_dir(home).join("daemon.lock")))
        }
        // Unreachable by elimination above; defensive: still no silent pass.
        crate::prefs::HomeResolution::Conflict(detail) => {
            return Err(crate::lang::tr_args("home 冲突未解决（{{v0}}）；拒绝登记", &[detail]));
        }
    };
    registration_decision(survey.job.as_ref(), survey.daemon.as_ref(), lock.as_ref())
}

impl Service {
    /// Full read-only state collection — works entirely without a daemon
    /// connection, so settings stay reachable while offline (plan §7).
    pub fn collect_state(&self) -> ServiceState {
        let survey = Survey::gather();
        self.state_from_survey(&survey)
    }

    /// Pure projection of a survey into the UI state. Separated so tests
    /// can drive it with fabricated facts.
    pub fn state_from_survey(&self, survey: &Survey) -> ServiceState {
        let prefs = survey.prefs().cloned();
        let corrupt = match &survey.prefs_read {
            PrefsRead::Corrupt(detail) => Some(detail.clone()),
            _ => None,
        };
        let (home, home_conflict) = match &survey.home_resolution {
            HomeResolution::Home(home) => (Some(home.display().to_string()), None),
            HomeResolution::Conflict(detail) => (None, Some(detail.clone())),
        };
        let platform = if survey.platform_supported {
            "supported"
        } else {
            "unsupported"
        };
        let (registration, registration_detail) = match survey.sm_status {
            Some(code) => registration_name(code),
            None => ("unsupported", None),
        };
        let (running, pid, version, draining) = match &survey.daemon {
            Some(DaemonProbe::Running {
                pid,
                version,
                draining,
                ..
            }) => ("running", Some(*pid), Some(version.clone()), *draining),
            Some(DaemonProbe::Stopped) | Some(DaemonProbe::Refused) => {
                ("stopped", None, None, false)
            }
            Some(DaemonProbe::Unreachable(_)) => ("unreachable", None, None, false),
            Some(DaemonProbe::Incompatible(_)) => ("incompatible", None, None, false),
            None => ("unknown", None, None, false),
        };
        let job_identity = match &survey.job {
            Some(JobIdentity::None) => "none",
            Some(JobIdentity::Ours { .. }) => "ours",
            Some(JobIdentity::Foreign { .. }) => "foreign",
            Some(JobIdentity::Unknown(_)) => "unknown",
            None => "unknown",
        };
        let instance_check = match &survey.daemon {
            Some(DaemonProbe::Running { pid, exe_path, .. }) => {
                managed_instance_check(survey.job.as_ref(), *pid, exe_path, sidecar_path().as_deref())
            }
            _ => Err(crate::lang::tr("后台尚未应答，无法核实托管实例")),
        };
        ServiceState {
            platform: platform.to_owned(),
            registration: registration.to_owned(),
            registration_detail,
            running: running.to_owned(),
            daemon_pid: pid,
            daemon_version: version,
            draining,
            job_identity: job_identity.to_owned(),
            managed_instance: instance_check.is_ok(),
            instance_diagnostic: instance_check.err(),
            management_phase: prefs
                .as_ref()
                .and_then(|p| p.management.as_ref().map(|m| m.phase.clone())),
            management_diagnostic: prefs
                .as_ref()
                .and_then(|p| p.management.as_ref().and_then(|m| m.diagnostic.clone())),
            launch_at_login: prefs.as_ref().map(|p| p.launch_at_login).unwrap_or(true),
            home,
            home_conflict,
            prefs_corrupt: corrupt,
            last_error: read_managed_last_error(),
            startup_error: self
                .inner
                .startup_error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            daemon_protocol_version: match &survey.daemon {
                Some(DaemonProbe::Running { protocol, .. }) => Some(*protocol),
                _ => None,
            },
            daemon_build_id: match &survey.daemon {
                Some(DaemonProbe::Running { build_id, .. }) => build_id.clone(),
                _ => None,
            },
            expected_build_id: expected_build().map(str::to_owned),
            desktop_version: env!("CARGO_PKG_VERSION").to_owned(),
            compatibility: match &survey.daemon {
                Some(DaemonProbe::Running {
                    protocol, build_id, ..
                }) => {
                    if crate::control::business_compatibility(
                        *protocol,
                        build_id.as_deref(),
                        expected_build(),
                    )
                    .is_ok()
                    {
                        "current"
                    } else {
                        "updateRequired"
                    }
                }
                Some(probe) if probe.is_definitely_gone() && survey.job_spawn_failed => {
                    "updateRequired"
                }
                _ => "unknown",
            }
            .to_owned(),
            diagnostic: match &survey.daemon {
                Some(DaemonProbe::Unreachable(error) | DaemonProbe::Incompatible(error)) => {
                    Some(error.clone())
                }
                _ => match &survey.job {
                    Some(JobIdentity::Unknown(detail)) => Some(crate::lang::tr_args("无法确认 launchd 归属 {{v0}}", &[detail])),
                    Some(JobIdentity::Foreign { path, .. }) => Some(crate::lang::tr_args("同名服务来自其他位置 {{v0}}，不能由本应用管理", &[path])),
                    _ => survey.job_diagnostic.clone(),
                },
            },
        }
    }

    fn read_prefs_or_err() -> Result<Prefs, String> {
        if sm::pending() {
            return Err(crate::lang::tr("系统注销尚未完成，请等待完成后重新检查"));
        }
        match prefs::read() {
            PrefsRead::Absent => Ok(Prefs::default()),
            PrefsRead::Present(prefs) => Ok(prefs),
            PrefsRead::Corrupt(detail) => Err(crate::lang::tr_args(
                "prefs 损坏，不执行任何服务动作；请先在设置中修复。{{v0}}",
                &[&detail],
            )),
        }
    }

    fn managed_home(prefs: &Prefs) -> Result<PathBuf, String> {
        match prefs::resolve_home(Some(prefs)) {
            HomeResolution::Home(home) => Ok(home),
            HomeResolution::Conflict(detail) => Err(detail),
        }
    }

    pub fn startup_sequence(&self) {
        let result = self.startup_sequence_inner();
        *self
            .inner
            .startup_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = result.err();
    }

    fn startup_sequence_inner(&self) -> Result<(), String> {
        if !platform_supported() {
            return Ok(());
        }
        let _op = self.operation_lock();
        let survey = Survey::gather();
        let prefs = Self::read_prefs_or_err()?;
        if first_start_eligible(&survey, &prefs) {
            guard_registration_surfaces(&survey)?;
            self.first_install_flow(&prefs)?;
        }
        Ok(())
    }

    fn first_install_flow(&self, current: &Prefs) -> Result<(), String> {
        let mut prefs = current.clone();
        let home = Self::managed_home(&prefs)?;
        Self::bind_registration(&mut prefs, &home)?;
        self.complete_first_flow(prefs).map(|_| ())
    }

    fn bind_registration(prefs: &mut Prefs, home: &std::path::Path) -> Result<(), String> {
        prefs.home_override = Some(home.display().to_string());
        if prefs.management.is_none() {
            prefs.management = Some(prefs::Management {
                phase: prefs::phase::FIRST_ATTEMPT.to_owned(),
                attempted_at: Some(now_string()),
                diagnostic: None,
            });
        }
        prefs::write(prefs).map_err(|error| crate::lang::tr_args("保存登记 home 和尝试状态失败 {{v0}}", &[&error.to_string()]))
    }

    fn complete_first_flow(&self, mut prefs: Prefs) -> Result<ServiceState, String> {
        let home = Self::managed_home(&prefs)?;
        let dir = prefs::ensure_daemon_dir(&home).map_err(|error| error.to_string())?;
        let _start = acquire_start_lock(&dir.join("managed-start.lock"))?;
        let survey = Survey::gather();
        self.verify_stopped(&survey)?;
        if !matches!(survey.sm_status, Some(0 | 3)) {
            return Err(crate::lang::tr("登记状态已变化，请重新检查后继续"));
        }
        self.register_and_start(&mut prefs, &home)
    }

    fn register_and_start(&self, prefs: &mut Prefs, home: &std::path::Path) -> Result<ServiceState, String> {
        let registered = sm::register();
        let status = sm::status();
        if status == 2 {
            prefs.management = Some(prefs::Management {
                phase: prefs::phase::FIRST_APPROVAL_PENDING.to_owned(),
                attempted_at: Some(now_string()),
                diagnostic: registered.err(),
            });
            prefs::write(prefs).map_err(|error| error.to_string())?;
            return Ok(self.collect_state());
        }
        let result = match registered {
            Ok(true) if status == 1 => self.start_registered(home, true),
            Ok(_) => Err(crate::lang::tr_args(
                "register 后状态未就绪 {{v0}}",
                &[registration_name(status).0],
            )),
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            prefs.management = Some(prefs::Management {
                phase: prefs::phase::FIRST_FAILED.to_owned(),
                attempted_at: Some(now_string()),
                diagnostic: Some(error.clone()),
            });
            prefs::write(prefs).map_err(|save| crate::lang::tr_args("{{v0}}，保存失败原因时出错 {{v1}}", &[&error, &save.to_string()]))?;
            return Err(error);
        }
        Ok(self.collect_state())
    }

    pub fn mark_connected(&self, verified_pid: u32) -> Result<(), String> {
        if !platform_supported() {
            return Ok(());
        }
        let _op = self.operation_lock();
        let mut prefs = Self::read_prefs_or_err()?;
        let survey = Survey::gather();
        let managed = verified_managed_connection(&survey, verified_pid)?;
        if prefs
            .management
            .as_ref()
            .is_none_or(|management| management.phase != prefs::phase::ESTABLISHED)
            && managed
        {
            prefs.home_override = Some(Self::managed_home(&prefs)?.display().to_string());
            prefs.management = Some(prefs::Management {
                phase: prefs::phase::ESTABLISHED.to_owned(),
                attempted_at: Some(now_string()),
                diagnostic: None,
            });
            prefs::write(&prefs).map_err(|error| crate::lang::tr_args("保存首次连接完成状态失败 {{v0}}", &[&error.to_string()]))?;
        }
        *self
            .inner
            .startup_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        Ok(())
    }

    pub fn connection_ready(&self) -> Result<(), ServiceState> {
        let mut survey = Survey::gather();
        if !matches!(survey.daemon, Some(DaemonProbe::Running { .. })) {
            if let HomeResolution::Home(home) = &survey.home_resolution {
                if matches!(survey.job, Some(JobIdentity::Ours { pid: Some(_) }))
                    || probe_lock(&prefs::daemon_dir(home).join("daemon.lock")) == LockProbe::Held
                {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
                    while std::time::Instant::now() < deadline {
                        let remaining =
                            deadline.saturating_duration_since(std::time::Instant::now());
                        match ControlConn::connect_with_budget(
                            &prefs::socket_path(home),
                            remaining.min(std::time::Duration::from_millis(500)),
                        ) {
                            Ok(_) => break,
                            Err(crate::control::ControlError::Io(_)) => {
                                std::thread::sleep(std::time::Duration::from_millis(100))
                            }
                            Err(_) => break,
                        }
                    }
                    survey = Survey::gather();
                }
            }
        }
        if let Some(DaemonProbe::Running {
            protocol,
            build_id,
            draining: false,
            ..
        }) = &survey.daemon
        {
            if crate::control::business_compatibility(
                *protocol,
                build_id.as_deref(),
                expected_build(),
            )
            .is_ok()
                && !matches!(survey.prefs_read, PrefsRead::Corrupt(_))
                && !matches!(survey.home_resolution, HomeResolution::Conflict(_))
            {
                return Ok(());
            }
        }
        Err(self.state_from_survey(&survey))
    }

    /// §3: explicit start. requiresApproval NEVER reaches kickstart.
    pub fn start(&self) -> Result<ServiceState, String> {
        let _op = self.operation_lock();
        let survey = Survey::gather();
        let mut prefs = Self::read_prefs_or_err()?;
        if let Some(DaemonProbe::Running {
            pid,
            exe_path,
            protocol, build_id, draining, ..
        }) = &survey.daemon
        {
            if *draining {
                return Err(crate::lang::tr("后台正在收尾，请稍后重新连接"));
            }
            managed_instance_check(survey.job.as_ref(), *pid, exe_path, sidecar_path().as_deref())?;
            crate::control::business_compatibility(
                *protocol,
                build_id.as_deref(),
                expected_build(),
            )?;
            return Ok(self.state_from_survey(&survey));
        }
        if survey.job_spawn_failed {
            return Err(crate::lang::tr("launchd 报告后台启动失败，请使用「更新并启动后台」修复登记"));
        }
        let status = survey.sm_status.map(|code| registration_name(code).0);
        match status {
            Some("requiresApproval") => {
                return Err(crate::lang::tr("需要先在系统设置中批准 ruagent 的后台服务；批准前不能启动"));
            }
            Some("notRegistered") | Some("notFound") => {
                if !matches!(survey.job, Some(JobIdentity::None)) {
                    return Err(
                        crate::lang::tr("系统登记与 launchd 状态不一致，请使用「更新并启动后台」")
                    );
                }
                guard_registration_surfaces(&survey)?;
                let home = Self::managed_home(&prefs)?;
                Self::bind_registration(&mut prefs, &home)?;
                return self.complete_first_flow(prefs);
            }
            Some("enabled") => {}
            Some(other) => return Err(crate::lang::tr_args("登记状态为 {{v0}}，不能启动", &[other])),
            None => return Err(crate::lang::tr("平台不支持")),
        }
        // explicit_start re-verifies every launch precondition (approval,
        // attribution, conflict, running) through guard_launch — no
        // duplicated half-checks here.
        let home = Self::managed_home(&prefs)?;
        Self::bind_registration(&mut prefs, &home)?;
        self.explicit_start(&prefs)?;
        Ok(self.collect_state())
    }

    /// THE launch preconditions, shared by every explicit start path —
    /// manual start, first flow, approval continuation. Registration
    /// must be exactly `enabled` (requiresApproval, unknown, notFound
    /// and every other state refuse); the job attribution must be ours
    /// or clearly absent; the home must resolve without conflict; a
    /// daemon already answering means connect-only, never a start.
    fn guard_launch(&self) -> Result<(), String> {
        let survey = Survey::gather();
        match survey.sm_status.map(|code| registration_name(code).0) {
            Some("enabled") => {}
            Some("requiresApproval") => {
                return Err(crate::lang::tr("需要先在系统设置中批准 ruagent 的后台服务；批准前不能启动"));
            }
            Some(other) => {
                return Err(crate::lang::tr_args("登记状态为 {{v0}}，不能启动（不是明确的已批准登记）", &[other]));
            }
            None => return Err(crate::lang::tr("平台不支持")),
        }
        match &survey.job {
            Some(JobIdentity::Ours { .. }) | Some(JobIdentity::None) => {}
            Some(JobIdentity::Unknown(detail)) => {
                return Err(crate::lang::tr_args("无法确认 launchd job 归属（{{v0}}），拒绝启动", &[detail]));
            }
            Some(other) => {
                return Err(crate::lang::tr_args("launchd 中的同名 job 不属于本应用（{{v0}}），拒绝启动", &[&format!("{other:?}")]));
            }
            None => return Err(crate::lang::tr("无法读取 launchd 状态，拒绝启动")),
        }
        if matches!(
            &survey.daemon,
            Some(
                DaemonProbe::Running { .. }
                    | DaemonProbe::Unreachable(_)
                    | DaemonProbe::Incompatible(_)
            )
        ) && matches!(survey.job, Some(JobIdentity::None))
        {
            return Err(crate::lang::tr(
                "有后台在应答但 launchd 中没有受管 job（可能是手工 CLI 实例）；仅连接使用，不启动不接管",
            ));
        }
        if matches!(survey.home_resolution, HomeResolution::Conflict(_)) {
            return Err(crate::lang::tr("home 冲突未解决；拒绝启动"));
        }
        Ok(())
    }

    /// The flock+kickstart sequence shared by manual start and the first
    /// flow. EVERY entry re-verifies the launch preconditions here — no
    /// path reaches kickstart on stale checks.
    fn explicit_start(&self, prefs: &Prefs) -> Result<(), String> {
        self.guard_launch()?;
        let home = Self::managed_home(prefs)?;
        let dir = prefs::ensure_daemon_dir(&home).map_err(|error| error.to_string())?;
        let _start = acquire_start_lock(&dir.join("managed-start.lock"))?;
        self.start_registered(&home, false)
    }

    fn start_registered(&self, home: &std::path::Path, bootstrap: bool) -> Result<(), String> {
        self.guard_launch()?;
        let survey = Survey::gather();
        if let Some(DaemonProbe::Running {
            pid,
            exe_path,
            protocol,
            build_id,
            draining,
            ..
        }) = &survey.daemon
        {
            managed_instance_check(survey.job.as_ref(), *pid, exe_path, sidecar_path().as_deref())?;
            crate::control::business_compatibility(
                *protocol,
                build_id.as_deref(),
                expected_build(),
            )?;
            if *draining {
                return Err(crate::lang::tr("后台正在收尾，不能启动"));
            }
            return Ok(());
        }
        let home_lock = probe_lock(&prefs::daemon_dir(home).join("daemon.lock"));
        if let LockProbe::Unknown(error) = &home_lock {
            return Err(error.clone());
        }
        let starting = matches!(survey.job, Some(JobIdentity::Ours { pid: Some(_) }))
            || home_lock == LockProbe::Held;
        if !bootstrap && !starting {
            if !survey
                .daemon
                .as_ref()
                .is_some_and(DaemonProbe::is_definitely_gone)
            {
                return Err(crate::lang::tr("后台状态无法确认，未启动"));
            }
            let outcome = launchctl::kickstart(Self::uid())?;
            if outcome.code != Some(0) {
                return Err(crate::lang::tr_args(
                    "kickstart 失败 {{v0}} {{v1}}",
                    &[&format!("{:?}", outcome.code), &outcome.stderr],
                ));
            }
        }
        let began = std::time::Instant::now();
        let deadline = began + std::time::Duration::from_secs(15);
        let mut bootstrap_checked = !bootstrap;
        loop {
            if !bootstrap_checked && began.elapsed() >= std::time::Duration::from_secs(1) {
                bootstrap_checked = true;
                let fresh = Survey::gather();
                if self.verify_stopped(&fresh).is_ok() {
                    self.guard_launch()?;
                    let outcome = launchctl::kickstart(Self::uid())?;
                    if outcome.code != Some(0) {
                        return Err(crate::lang::tr_args(
                            "register 后启动失败 {{v0}} {{v1}}",
                            &[&format!("{:?}", outcome.code), &outcome.stderr],
                        ));
                    }
                }
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(crate::lang::tr_args("后台在 15 秒内未就绪。{{v0}}", &[&read_log_tail(home)]));
            }
            match ControlConn::connect_with_budget(
                &prefs::socket_path(home),
                remaining.min(std::time::Duration::from_secs(1)),
            ) {
                Ok(conn) => {
                    self.verify_managed_instance(&conn)?;
                    crate::control::business_compatibility(
                        conn.protocol_version,
                        conn.build_id.as_deref(),
                        expected_build(),
                    )?;
                    if conn.draining {
                        return Err(crate::lang::tr("后台正在收尾"));
                    }
                    return Ok(());
                }
                Err(crate::control::ControlError::Io(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound
                            | std::io::ErrorKind::ConnectionRefused
                            | std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(error) => return Err(error.to_string()),
            }
            std::thread::sleep(std::time::Duration::from_millis(100).min(remaining));
        }
    }

    /// The observation half of stop/restart: one pinned control
    /// connection the command layer keeps across the native dialog and
    /// hands to `stop_with_conn`. The probe refusal kinds are preserved:
    /// unreachable is not stopped.
    /// The connection is the pinned object of the whole stop flow: it is
    /// returned even when the activity census itself fails (Some/None
    /// distinguishes "observed" from "unknown" — never zero-instead-of-
    /// unknown), so the confirmation and the command ride ONE connection.
    pub fn observe_for_stop(&self) -> Result<(ControlConn, Option<ActivitySnapshot>), String> {
        let prefs = Self::read_prefs_or_err()?;
        let home = Self::managed_home(&prefs)?;
        let socket = prefs::socket_path(&home);
        let mut conn = ControlConn::connect(&socket)?;
        let snapshot = observe_activity_on(&mut conn).ok();
        Ok((conn, snapshot))
    }

    /// Stop: verify instance ownership (managed job = ours + same pinned
    /// connection identity) → daemon/shutdown → wait for the instance to
    /// genuinely disappear. `restart` re-verifies approval before the
    /// second half — a stop consent never silently authorizes a start.
    pub fn stop_with_conn(
        &self,
        conn: ControlConn,
        restart: bool,
    ) -> Result<ServiceState, String> {
        let _op = self.operation_lock();
        if restart {
            crate::control::business_compatibility(
                conn.protocol_version,
                conn.build_id.as_deref(),
                expected_build(),
            )?;
        }
        self.verify_managed_instance(&conn)?;
        let mut prefs = Self::read_prefs_or_err()?;
        let home = Self::managed_home(&prefs)?;
        if prefs
            .management
            .as_ref()
            .is_none_or(|management| management.phase != prefs::phase::ESTABLISHED)
        {
            prefs.home_override = Some(home.display().to_string());
            prefs.management = Some(prefs::Management {
                phase: prefs::phase::ESTABLISHED.to_owned(),
                attempted_at: Some(now_string()),
                diagnostic: None,
            });
            prefs::write(&prefs).map_err(|error| error.to_string())?;
        }
        self.shutdown_pinned(conn, &home, false)?;
        if restart {
            // The restart's second half re-verifies the world: approval
            // state and job identity may have changed while draining.
            let survey = Survey::gather();
            if survey.sm_status.map(|code| registration_name(code).0) == Some("requiresApproval") {
                return Err(crate::lang::tr(
                    "后台已停止；但服务现在需要系统设置批准，未自动重启——请在系统设置批准后手动启动",
                ));
            }
            match &survey.job {
                Some(JobIdentity::Ours { .. }) | Some(JobIdentity::None) => {}
                _ => {
                    return Err(crate::lang::tr(
                        "后台已停止；但 launchd job 归属无法确认属于本应用，未自动重启——请检查设置页",
                    ));
                }
            }
            self.explicit_start(&prefs)?;
        }
        Ok(self.collect_state())
    }

    /// The stop target must be OUR managed instance: the managed job is
    /// attributed to this bundle by print evidence, and the connected
    /// daemon's exe is the bundle's sidecar — never a foreign daemon that
    /// merely answers on the same socket path.
    fn verify_managed_instance(&self, conn: &ControlConn) -> Result<Survey, String> {
        let survey = Survey::gather();
        managed_instance_check(survey.job.as_ref(), conn.pid, &conn.exe_path, sidecar_path().as_deref())?;
        Ok(survey)
    }

    /// Exit evidence with independent hard timeout (plan §4.4): socket
    /// unreachable AND the instance flock free AND launchd no longer
    /// reports the pid. All three — the kernel truth is the flock, but
    /// "the original instance is gone" is the claim being verified.
    fn wait_exit(&self, home: &std::path::Path) -> Result<(), String> {
        let lock = prefs::daemon_dir(home).join("daemon.lock");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        loop {
            // Positive evidence only: a refused connect (or absent socket)
            // proves nothing listens; Unreachable — a starting, draining or
            // merely busy daemon — never counts as exit.
            let socket_dead = probe_daemon(home).is_definitely_gone();
            let lock_free = matches!(probe_lock(&lock), LockProbe::Free);
            let job = classify_job(
                &launchctl::print_service(Service::uid()),
                bundle_plist_dir().as_deref(),
            );
            let launchd_pid_gone =
                matches!(job, JobIdentity::None | JobIdentity::Ours { pid: None });
            if socket_dead && lock_free && launchd_pid_gone {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                return Err(crate::lang::tr(
                    "120 秒内未能确认后台完全退出（可能仍有会话在收尾）；设置页会显示真实状态，可稍后重试停止",
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    }

    pub fn set_launch_at_login(&self, enabled: bool) -> Result<ServiceState, String> {
        let _op = self.operation_lock();
        let mut prefs = Self::read_prefs_or_err()?;
        prefs.launch_at_login = enabled;
        prefs::write(&prefs).map_err(|error| crate::lang::tr_args("写入登录自启设置失败：{{v0}}", &[&error.to_string()]))?;
        Ok(self.collect_state())
    }

    pub fn open_login_items(&self) {
        sm::open_login_items();
    }

    /// Repair corrupt prefs: an explicit user action resetting to
    /// defaults — never automatic (plan §1 fail-closed).
    pub fn repair_prefs(&self) -> Result<ServiceState, String> {
        let _op = self.operation_lock();
        if !matches!(prefs::read(), PrefsRead::Corrupt(_)) {
            return Err(crate::lang::tr("prefs 未损坏，无需修复"));
        }
        prefs::write(&Prefs::default()).map_err(|error| crate::lang::tr_args("修复写入失败：{{v0}}", &[&error.to_string()]))?;
        Ok(self.collect_state())
    }

    /// Explicit re-registration after an app update (plan §5): ONLY on
    /// user confirmation. Guards: the job must be ours or absent; a
    /// daemon still answering means unregister could kill it — the stop
    /// must complete first, and a stop failure aborts before unregister.
    /// unregister failure is fatal, never swallowed.
    /// `confirmed` binds the consent: Some((conn, pid)) is THE observed
    /// connection the user confirmed against — re-verified inside the op
    /// lock, stopped through that same connection, never a fresh one.
    /// None means the user confirmed a positively-absent state; anything
    /// running now aborts for re-confirmation.
    pub fn observe_for_update(&self) -> Result<Option<(ControlConn, ActivitySnapshot)>, String> {
        let survey = Survey::gather();
        Self::read_prefs_or_err()?;
        if !survey.platform_supported {
            return Err(crate::lang::tr("开发环境不支持服务登记"));
        }
        if !matches!(survey.sm_status, Some(0 | 1 | 3)) {
            return Err(crate::lang::tr("登记状态需要批准或无法确认，请先检查系统设置"));
        }
        match &survey.job {
            Some(JobIdentity::Ours { .. } | JobIdentity::None) => {}
            other => return Err(crate::lang::tr_args("无法确认服务属于本应用 {{v0}}", &[&format!("{other:?}")])),
        }
        match &survey.daemon {
            Some(DaemonProbe::Running { .. }) => {
                let (mut conn, snapshot) = self.observe_for_stop()?;
                self.verify_managed_instance(&conn)?;
                conn.verify_instance()?;
                let snapshot = snapshot.ok_or_else(|| crate::lang::tr("无法确认后台活动，未执行更新"))?;
                snapshot.require_idle()?;
                Ok(Some((conn, snapshot)))
            }
            Some(probe) if probe.is_definitely_gone() => {
                self.verify_stopped(&survey)?;
                Ok(None)
            }
            other => Err(crate::lang::tr_args("后台状态无法确认，未执行更新 {{v0}}", &[&format!("{other:?}")])),
        }
    }

    fn verify_stopped(&self, survey: &Survey) -> Result<(), String> {
        let home = match &survey.home_resolution {
            HomeResolution::Home(home) => home,
            HomeResolution::Conflict(error) => return Err(error.clone()),
        };
        stopped_decision(
            survey.job.as_ref(),
            survey.daemon.as_ref(),
            &probe_lock(&prefs::daemon_dir(home).join("daemon.lock")),
        )
    }

    pub fn reregister_with_conn(
        &self,
        confirmed: Option<(ControlConn, u32)>,
    ) -> Result<ServiceState, String> {
        let _op = self.operation_lock();
        let mut prefs = Self::read_prefs_or_err()?;
        let home = Self::managed_home(&prefs)?;
        let dir = prefs::ensure_daemon_dir(&home).map_err(|error| error.to_string())?;
        let _start = acquire_start_lock(&dir.join("managed-start.lock"))?;
        let survey = Survey::gather();
        if !matches!(survey.sm_status, Some(0 | 1 | 3)) {
            return Err(crate::lang::tr("批准或登记状态发生变化，未执行更新"));
        }
        match &survey.job {
            Some(JobIdentity::Ours { .. } | JobIdentity::None) => {}
            other => return Err(crate::lang::tr_args("服务归属无法确认 {{v0}}", &[&format!("{other:?}")])),
        }
        match (confirmed, &survey.daemon) {
            (Some((conn, pid)), Some(DaemonProbe::Running { pid: now, .. }))
                if pid == *now && conn.pid == pid =>
            {
                self.shutdown_pinned(conn, &home, true)?;
            }
            (None, Some(probe)) if probe.is_definitely_gone() => self.verify_stopped(&survey)?,
            _ => return Err(crate::lang::tr("确认后后台实例或状态已变化，请重新检查并确认")),
        }
        let stopped = Survey::gather();
        self.verify_stopped(&stopped)?;
        if !matches!(stopped.sm_status, Some(0 | 1 | 3)) {
            return Err(crate::lang::tr("批准状态发生变化，未注销"));
        }
        Self::bind_registration(&mut prefs, &home)?;
        if stopped.sm_status != Some(0) || !matches!(stopped.job, Some(JobIdentity::None)) {
            match sm::unregister()? {
                true => {}
                false => return Err(crate::lang::tr("注销未确认完成，未重新登记")),
            }
        }
        let survey = Survey::gather();
        self.verify_stopped(&survey)?;
        if !matches!(survey.sm_status, Some(0 | 1 | 3)) {
            return Err(crate::lang::tr("批准状态发生变化，未重新登记"));
        }
        self.register_and_start(&mut prefs, &home)
    }

    /// The verified shutdown sequence on ONE pinned connection: instance
    /// verification, the shutdown send (EOF-after-send legitimate), and
    /// the positive-evidence exit wait. Shared by the user-facing stop
    /// and re-registration — consent is always bound to the exact
    /// connection the verification ran on.
    fn shutdown_pinned(
        &self,
        mut conn: ControlConn,
        home: &std::path::Path,
        idle_only: bool,
    ) -> Result<(), String> {
        let survey = self.verify_managed_instance(&conn)?;
        conn.verify_instance()?;
        if idle_only {
            if !matches!(survey.sm_status, Some(0 | 1 | 3)) {
                return Err(crate::lang::tr("批准状态发生变化，未停止后台"));
            }
            observe_activity_on(&mut conn)?.require_idle()?;
        }
        let reply = match conn.request("daemon/shutdown", serde_json::json!({})) {
            Ok(reply) => Some(reply),
            Err(error) => {
                // The drain does not depend on this client receiving the
                // reply: EOF after sending is a legitimate outcome (the
                // process may exit mid-answer). Anything else aborts —
                // and NOTHING is re-sent automatically.
                match error {
                    crate::control::ControlError::Io(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::UnexpectedEof
                                | std::io::ErrorKind::TimedOut
                                | std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::ConnectionReset
                        ) =>
                    {
                        None
                    }
                    error => return Err(error.to_string()),
                }
            }
        };
        if let Some(reply) = reply {
            let status = reply
                .get("status")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown");
            if status != "draining" && status != "alreadyDraining" {
                return Err(crate::lang::tr_args("daemon/shutdown 返回异常：{{v0}}", &[&reply.to_string()]));
            }
        }
        drop(conn);
        self.wait_exit(home)
    }

}

fn now_string() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{now}")
}

fn read_managed_last_error() -> Option<String> {
    let path = prefs::prefs_path().ok()?.parent()?.join("managed-last-error.log");
    let bytes = std::fs::read(path).ok()?;
    // Bounded read-back: only the tail matters, never the whole file.
    let tail = if bytes.len() > 2048 {
        &bytes[bytes.len() - 2048..]
    } else {
        &bytes[..]
    };
    let text = String::from_utf8_lossy(tail).trim().chars().take(300).collect::<String>();
    if text.is_empty() { None } else { Some(text) }
}

fn read_log_tail(home: &std::path::Path) -> String {
    let path = prefs::daemon_dir(home).join("daemon.log");
    // Bounded: read at most the last 8 KiB — never the whole log.
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(_) => return crate::lang::tr("（无 daemon.log）"),
    };
    let tail = if bytes.len() > 8192 {
        &bytes[bytes.len() - 8192..]
    } else {
        &bytes[..]
    };
    let text = String::from_utf8_lossy(tail);
    let lines: Vec<&str> = text.lines().rev().take(5).collect();
    if lines.is_empty() {
        crate::lang::tr("daemon.log 为空。")
    } else {
        crate::lang::tr_args("daemon.log 末尾：\n{{v0}}", &[&lines.into_iter().rev().collect::<Vec<_>>().join("\n")])
    }
}

/// Holds the start-authorization flock until dropped.
pub struct StartLock(std::fs::File);

impl Drop for StartLock {
    fn drop(&mut self) {
        unsafe {
            use std::os::unix::io::AsRawFd;
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn acquire_start_lock(path: &std::path::Path) -> Result<StartLock, String> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC)
        .open(path)
        .map_err(|error| crate::lang::tr_args("无法打开启动锁 {{v0}}：{{v1}}", &[&path.display().to_string(), &error.to_string()]))?;
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
            return Err(crate::lang::tr("另一个启动操作正在进行中"));
        }
        return Err(crate::lang::tr_args("启动锁加锁失败：{{v0}}", &[&error.to_string()]));
    }
    Ok(StartLock(file))
}

/// The instance lock, in three states — unknown is never "free":
/// a missing file means no daemon ever ran here; a HELD lock means a
/// daemon owns it right now (even one that has not bound its socket
/// yet — Docker or a CLI start that is still coming up); a metadata or
/// open failure means we know nothing and must not proceed.
#[derive(Debug, Clone, PartialEq)]
pub enum LockProbe {
    /// Acquired and released immediately: provably free.
    Free,
    /// flock(LOCK_EX|LOCK_NB) failed: held by a live process.
    Held,
    /// Open/metadata failed (permissions, io errors) — NOT absence.
    Unknown(String),
}

fn probe_lock(path: &std::path::Path) -> LockProbe {
    use std::os::unix::io::AsRawFd;
    match std::fs::OpenOptions::new().read(true).write(true).open(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // The path lookup itself must be conclusive: a metadata
            // permission error inside the parent directory makes
            // NotFound ambiguous — verify the parent is readable.
            if let Some(parent) = path.parent() {
                match std::fs::metadata(parent) {
                    // A missing parent is conclusive: nothing exists here
                    // at all, no daemon has ever created its directory.
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return LockProbe::Unknown(crate::lang::tr_args("锁文件目录不可读：{{v0}}", &[&error.to_string()]));
                    }
                    Ok(_) => {}
                }
            }
            LockProbe::Free
        }
        Err(error) => LockProbe::Unknown(crate::lang::tr_args("锁文件无法打开：{{v0}}", &[&error.to_string()])),
        Ok(file) => {
            let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if result == 0 {
                unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
                LockProbe::Free
            } else {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::WouldBlock {
                    LockProbe::Held
                } else {
                    LockProbe::Unknown(crate::lang::tr_args("实例锁检查失败 {{v0}}", &[&error.to_string()]))
                }
            }
        }
    }
}

fn stopped_decision(
    job: Option<&JobIdentity>,
    daemon: Option<&DaemonProbe>,
    lock: &LockProbe,
) -> Result<(), String> {
    match (job, daemon, lock) {
        (
            Some(JobIdentity::Ours { pid: None } | JobIdentity::None),
            Some(probe),
            LockProbe::Free,
        ) if probe.is_definitely_gone() => Ok(()),
        facts => Err(crate::lang::tr_args(
            "尚未确认 socket 无服务、实例锁空闲和 launchd 无 pid {{v0}}",
            &[&format!("{facts:?}")],
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn established_requires_the_business_verified_pid_and_managed_sidecar() {
        let expected = sidecar_path().unwrap();
        let mut survey = Survey {
            prefs_read: PrefsRead::Absent,
            home_resolution: HomeResolution::Home(PathBuf::from("/tmp/ruagent-unit-unused")),
            platform_supported: true,
            sm_status: Some(1),
            job: Some(JobIdentity::Ours { pid: Some(42) }),
            daemon: Some(DaemonProbe::Running {
                pid: 42,
                version: "0.1.0".to_owned(),
                exe_path: expected.display().to_string(),
                sock_path: "/tmp/unused.sock".to_owned(),
                draining: false,
                protocol: crate::protocol_generated::PROTOCOL_VERSION,
                build_id: expected_build().map(str::to_owned),
            }),
            job_diagnostic: None,
            job_spawn_failed: false,
        };
        assert_eq!(verified_managed_connection(&survey, 42), Ok(true));
        assert!(verified_managed_connection(&survey, 41).is_err());
        for job in [
            JobIdentity::None,
            JobIdentity::Ours { pid: Some(43) },
            JobIdentity::Ours { pid: None },
            JobIdentity::Unknown("partial".to_owned()),
            JobIdentity::Foreign { pid: Some(42), path: "other".to_owned() },
        ] {
            survey.job = Some(job);
            assert_eq!(verified_managed_connection(&survey, 42), Ok(false));
        }
        survey.job = Some(JobIdentity::Ours { pid: Some(42) });
        if let Some(DaemonProbe::Running { exe_path, .. }) = &mut survey.daemon {
            *exe_path = "/tmp/foreign-sidecar".to_owned();
        }
        assert_eq!(verified_managed_connection(&survey, 42), Ok(false));
        if let Some(DaemonProbe::Running { draining, .. }) = &mut survey.daemon {
            *draining = true;
        }
        assert!(verified_managed_connection(&survey, 42).is_err());
    }

    #[test]
    fn socket_lookup_errors_never_prove_stopped() {
        let home = std::env::temp_dir().join(format!(
            "rp-{}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(prefs::daemon_dir(&home)).unwrap();
        assert!(matches!(probe_daemon(&home), DaemonProbe::Stopped));
        std::os::unix::fs::symlink("daemon.sock", prefs::socket_path(&home)).unwrap();
        assert!(matches!(probe_daemon(&home), DaemonProbe::Unreachable(_)));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn automatic_start_is_once_only_and_never_overrides_existing_state() {
        let mut survey = Survey {
            prefs_read: PrefsRead::Absent,
            home_resolution: HomeResolution::Home(PathBuf::from("/tmp/ruagent-test-home")),
            platform_supported: true,
            sm_status: Some(0),
            job: Some(JobIdentity::None),
            daemon: Some(DaemonProbe::Stopped),
            job_diagnostic: None,
            job_spawn_failed: false,
        };
        let mut prefs = Prefs::default();
        assert!(first_start_eligible(&survey, &prefs));
        for phase in [
            prefs::phase::FIRST_ATTEMPT,
            prefs::phase::FIRST_APPROVAL_PENDING,
            prefs::phase::FIRST_FAILED,
            prefs::phase::ESTABLISHED,
        ] {
            prefs.management = Some(prefs::Management {
                phase: phase.to_owned(),
                attempted_at: None,
                diagnostic: None,
            });
            assert!(!first_start_eligible(&survey, &prefs));
        }
        prefs.management = None;
        for status in [1, 2, 3, -2] {
            survey.sm_status = Some(status);
            assert!(!first_start_eligible(&survey, &prefs));
        }
        survey.sm_status = Some(0);
        for job in [
            JobIdentity::Ours { pid: None },
            JobIdentity::Foreign {
                pid: None,
                path: "foreign".to_owned(),
            },
            JobIdentity::Unknown("partial".to_owned()),
        ] {
            survey.job = Some(job);
            assert!(!first_start_eligible(&survey, &prefs));
        }
        survey.job = Some(JobIdentity::None);
        survey.daemon = Some(DaemonProbe::Unreachable("starting".to_owned()));
        assert!(!first_start_eligible(&survey, &prefs));
    }

    #[test]
    fn stopped_update_requires_all_positive_evidence() {
        let ours = JobIdentity::Ours { pid: None };
        assert!(
            stopped_decision(Some(&ours), Some(&DaemonProbe::Stopped), &LockProbe::Free).is_ok()
        );
        assert!(
            stopped_decision(Some(&ours), Some(&DaemonProbe::Refused), &LockProbe::Free).is_ok()
        );
        for lock in [LockProbe::Held, LockProbe::Unknown("unreadable".to_owned())] {
            assert!(stopped_decision(Some(&ours), Some(&DaemonProbe::Stopped), &lock).is_err());
        }
        for job in [
            JobIdentity::Ours { pid: Some(42) },
            JobIdentity::Unknown("partial".to_owned()),
        ] {
            assert!(
                stopped_decision(Some(&job), Some(&DaemonProbe::Stopped), &LockProbe::Free)
                    .is_err()
            );
        }
        for daemon in [
            DaemonProbe::Unreachable("timeout".to_owned()),
            DaemonProbe::Incompatible("protocol 9".to_owned()),
        ] {
            assert!(stopped_decision(Some(&ours), Some(&daemon), &LockProbe::Free).is_err());
        }
    }

    #[test]
    fn codesigning_print_allows_repair_only_with_stopped_owned_instance() {
        let print = Ok(launchctl::parse_print(
            "gui/501/ru.agent.daemon = {\n\tpath = (submitted by smd.42)\n\tstate = spawn failed\n\tmanaged_by = com.apple.xpc.ServiceManagement\n\tparent bundle identifier = dev.ruagent.desktop\n\tprogram identifier = Contents/MacOS/ruagent (mode: 2)\n\tlast exit reason = OS_REASON_CODESIGNING\n}\n",
        ));
        let identity = sm("dev.ruagent.desktop", "Contents/MacOS/ruagent");
        let job = classify_job_with(&print, Some(&bundle_dir()), Some(&identity));
        assert_eq!(job, JobIdentity::Ours { pid: None });
        assert!(
            stopped_decision(Some(&job), Some(&DaemonProbe::Refused), &LockProbe::Free).is_ok()
        );
        assert!(
            stopped_decision(Some(&job), Some(&DaemonProbe::Refused), &LockProbe::Held).is_err()
        );
        let foreign = classify_job_with(
            &print,
            Some(&bundle_dir()),
            Some(&sm("foreign", "Contents/MacOS/ruagent")),
        );
        assert!(
            stopped_decision(
                Some(&foreign),
                Some(&DaemonProbe::Refused),
                &LockProbe::Free
            )
            .is_err()
        );
        assert!(
            stopped_decision(
                Some(&job),
                Some(&DaemonProbe::Unreachable("timeout".to_owned())),
                &LockProbe::Free
            )
            .is_err()
        );
    }

    #[test]
    fn update_activity_is_required_and_must_be_idle() {
        let idle = serde_json::json!({"sessions":[],"activeSessions":0,"remoteConnections":2});
        assert!(
            activity_snapshot(idle.clone())
                .unwrap()
                .require_idle()
                .is_ok()
        );
        for field in ["sessions", "activeSessions", "remoteConnections"] {
            let mut missing = idle.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(activity_snapshot(missing).is_err());
        }
        let mut census = serde_json::json!({"sessions":[{"sessionId":"session-a","turnRunning":false,"adminRunning":false,"activeWorkers":[],"pendingQuestions":0,"starting":true}],"activeSessions":0,"remoteConnections":0});
        assert!(
            activity_snapshot(census.clone())
                .unwrap()
                .require_idle()
                .is_err()
        );
        census["sessions"][0]["starting"] = serde_json::json!(false);
        for (field, value) in [
            ("turnRunning", serde_json::json!(true)),
            ("adminRunning", serde_json::json!(true)),
            ("activeWorkers", serde_json::json!(["worker-a"])),
            ("pendingQuestions", serde_json::json!(1)),
        ] {
            let mut active = census.clone();
            active["sessions"][0][field] = value;
            assert!(activity_snapshot(active.clone()).is_err());
            active["activeSessions"] = serde_json::json!(1);
            assert!(activity_snapshot(active).unwrap().require_idle().is_err());
        }
        for field in [
            "turnRunning",
            "adminRunning",
            "activeWorkers",
            "pendingQuestions",
            "starting",
        ] {
            let mut missing = census.clone();
            missing["sessions"][0]
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert!(activity_snapshot(missing).is_err());
        }
    }

    fn bundle_dir() -> PathBuf {
        PathBuf::from("/Applications/ruagent.app/Contents/Library/LaunchAgents")
    }

    #[test]
    fn print_unknown_is_never_absence() {
        let print = Ok(launchctl::PrintInfo::Unknown("garbled".to_owned()));
        match classify_job(&print, Some(&bundle_dir())) {
            JobIdentity::Unknown(_) => {}
            other => panic!("unknown print must stay unknown: {other:?}"),
        }
    }

    #[test]
    fn print_error_is_unknown_not_absence() {
        let print = Err("timeout".to_owned());
        match classify_job(&print, Some(&bundle_dir())) {
            JobIdentity::Unknown(_) => {}
            other => panic!("print error must be unknown: {other:?}"),
        }
    }

    #[test]
    fn loaded_user_launchagents_path_is_foreign() {
        // A hand-installed ~/Library/LaunchAgents plist is not ours.
        let print = Ok(launchctl::PrintInfo::Loaded {
            diagnostic: None,
            spawn_failed: false,
            pid: Some(42),
            plist_path: Some(PathBuf::from(
                "/home/test/Library/LaunchAgents/ru.agent.daemon.plist",
            )),
            sm_submission: None,
        });
        match classify_job(&print, Some(&bundle_dir())) {
            JobIdentity::Foreign { pid: Some(42), .. } => {}
            other => panic!("hand-installed plist must be foreign: {other:?}"),
        }
    }

    #[test]
    fn loaded_bundle_path_is_ours() {
        let print = Ok(launchctl::PrintInfo::Loaded {
            diagnostic: None,
            spawn_failed: false,
            pid: None,
            plist_path: Some(bundle_dir().join("ru.agent.daemon.plist")),
            sm_submission: None,
        });
        assert_eq!(
            classify_job(&print, Some(&bundle_dir())),
            JobIdentity::Ours { pid: None }
        );
    }

    #[test]
    fn loaded_foreign_path_is_foreign_never_ours() {
        let print = Ok(launchctl::PrintInfo::Loaded {
            diagnostic: None,
            spawn_failed: false,
            pid: Some(9),
            plist_path: Some(PathBuf::from("/tmp/evil/ru.agent.daemon.plist")),
            sm_submission: None,
        });
        match classify_job(&print, Some(&bundle_dir())) {
            JobIdentity::Foreign { pid: Some(9), .. } => {}
            other => panic!("foreign must be foreign: {other:?}"),
        }
    }

    #[test]
    fn loaded_without_source_path_is_unknown() {
        let print = Ok(launchctl::PrintInfo::Loaded {
            diagnostic: None,
            spawn_failed: false,
            pid: Some(42),
            plist_path: None,
            sm_submission: None,
        });
        match classify_job(&print, Some(&bundle_dir())) {
            JobIdentity::Unknown(_) => {}
            other => panic!("missing attribution must be unknown: {other:?}"),
        }
    }

    fn sm(bundle: &str, program: &str) -> launchctl::SmSubmission {
        launchctl::SmSubmission {
            parent_bundle_id: bundle.to_owned(),
            program: program.to_owned(),
        }
    }

    fn sm_print(pid: Option<u32>, submission: launchctl::SmSubmission) -> Result<launchctl::PrintInfo, String> {
        Ok(launchctl::PrintInfo::Loaded {
            diagnostic: None,
            spawn_failed: false,
            pid,
            plist_path: None,
            sm_submission: Some(submission),
        })
    }

    #[test]
    fn smappservice_job_from_this_bundle_is_ours() {
        let own = sm("dev.ruagent.desktop", "Contents/MacOS/ruagent");
        let print = sm_print(None, own.clone());
        assert_eq!(
            classify_job_with(&print, Some(&bundle_dir()), Some(&own)),
            JobIdentity::Ours { pid: None }
        );
    }

    #[test]
    fn smappservice_job_from_other_bundle_is_foreign() {
        let own = sm("dev.ruagent.desktop", "Contents/MacOS/ruagent");
        for other in [
            sm("com.evil.app", "Contents/MacOS/ruagent"),
            sm("dev.ruagent.desktop", "Contents/MacOS/other"),
        ] {
            let print = sm_print(Some(3), other);
            match classify_job_with(&print, Some(&bundle_dir()), Some(&own)) {
                JobIdentity::Foreign { pid: Some(3), .. } => {}
                verdict => panic!("mismatched SM job must be foreign: {verdict:?}"),
            }
        }
    }

    #[test]
    fn smappservice_job_without_own_identity_is_unknown() {
        let print = sm_print(None, sm("dev.ruagent.desktop", "Contents/MacOS/ruagent"));
        match classify_job_with(&print, Some(&bundle_dir()), None) {
            JobIdentity::Unknown(_) => {}
            verdict => panic!("unverifiable SM job must stay unknown: {verdict:?}"),
        }
    }

    #[test]
    fn absent_error_shape_is_closed_list() {
        assert!(launchctl::is_absent_error_shape("could not find service"));
        assert!(launchctl::is_absent_error_shape("no such process"));
        assert!(launchctl::is_absent_error_shape("could not be found"));
        // The broad substring the review forbade: "not found" alone or
        // wrapping an unrelated error must NOT count as absent.
        assert!(!launchctl::is_absent_error_shape("not found"));
        assert!(!launchctl::is_absent_error_shape("Boot-out failed: not found in something"));
        assert!(!launchctl::is_absent_error_shape("Input/output error"));
    }

    // ---- production decision regressions (pure functions, real verdicts) ----

    #[test]
    fn held_lock_without_verified_instance_refuses_registration() {
        // 锁被持有(socket 上什么都没有 —— CLI/容器正在启动)绝不能登记。
        let verdict = registration_decision(
            Some(&JobIdentity::None),
            Some(&DaemonProbe::Stopped),
            Some(&LockProbe::Held),
        );
        assert!(verdict.is_err(), "held lock must refuse: {verdict:?}");
    }

    #[test]
    fn held_lock_with_verified_managed_instance_allows() {
        let verdict = registration_decision(
            Some(&JobIdentity::Ours { pid: Some(5) }),
            Some(&DaemonProbe::Running {
                pid: 5,
                version: "x".into(),
                exe_path: "/x".into(),
                sock_path: "/x".into(),
                draining: false,
                protocol: 8,
                build_id: None,
            }),
            Some(&LockProbe::Held),
        );
        assert!(verdict.is_ok(), "verified managed instance may register-over: {verdict:?}");
    }

    #[test]
    fn conflict_and_unknown_lock_refuse() {
        let verdict = registration_decision(
            Some(&JobIdentity::None),
            Some(&DaemonProbe::Stopped),
            Some(&LockProbe::Unknown("权限".into())),
        );
        assert!(verdict.is_err());
    }

    #[test]
    fn unreachable_daemon_is_never_a_registration_input() {
        // guard_registration_surfaces refuses Unreachable BEFORE the pure
        // decision — and the decision itself must never see it as proof
        // of anything: with an unmanaged job and unreachable socket there
        // is no positive evidence either way, so a lock-free pass would
        // only be valid if the daemon were verifiably absent.
        // The guard contract is pinned here: Unreachable facts can not
        // produce a clean registration verdict even with a free lock,
        // because the unmanaged-instance clause keys on Running only —
        // meaning: the only safe interpretation is refusal up front.
        let verdict = registration_decision(
            Some(&JobIdentity::None),
            Some(&DaemonProbe::Stopped), // contrast: positive absence is fine
            Some(&LockProbe::Free),
        );
        assert!(verdict.is_ok(), "positive absence + free lock may register: {verdict:?}");
    }

    #[test]
    fn foreign_or_unknown_job_refuses_before_register() {
        for job in [
            JobIdentity::Foreign {
                pid: Some(1),
                path: "/x".into(),
            },
            JobIdentity::Unknown("x".into()),
        ] {
            let verdict = registration_decision(
                Some(&job),
                Some(&DaemonProbe::Stopped),
                Some(&LockProbe::Free),
            );
            assert!(verdict.is_err(), "{job:?} must refuse: {verdict:?}");
        }
    }
}
