//! Managed-launch support for `ruagent daemon --managed` (plan
//! nov29-mac-service): the desktop-managed LaunchAgent's thin entry.
//! The bare `ruagent daemon` CLI never reads any of this.
//!
//! The contract with the desktop shell:
//! - prefs live at a FIXED path outside the ruagent home so a launchd-
//!   spawned daemon (no inherited environment) can find a custom home;
//! - a running explicit start is authorized by the shell HOLDING an
//!   exclusive flock on `<home>/daemon/managed-start.lock` — the file's
//!   existence means nothing, only `WouldBlock` proves a live holder.

use serde::Deserialize;
use std::io;
use std::path::PathBuf;

/// The fixed prefs path: `~/Library/Application Support/dev.ruagent.desktop/daemon-prefs.json`.
pub(crate) fn prefs_path() -> io::Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))?;
    Ok(PathBuf::from(home)
        .join("Library/Application Support/dev.ruagent.desktop/daemon-prefs.json"))
}

/// The managed prefs — the SAME file and the SAME validation rules the
/// desktop shell applies (desktop/src-tauri/src/prefs.rs): version must be
/// the known schema, management (when present) must carry a string phase,
/// homeOverride must be absolute. Unknown extra fields are ignored
/// (forward compatibility); a broken shape is corruption — fail closed,
/// never silently defaulted.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ManagedPrefs {
    /// The shell writes 1. A missing or unknown version is corruption —
    /// guessing the schema is how corrupt data becomes "defaults".
    pub(crate) version: u32,
    #[serde(default = "default_true")]
    pub(crate) launch_at_login: bool,
    #[serde(default)]
    pub(crate) home_override: Option<String>,
    #[serde(default)]
    pub(crate) management: Option<ManagedManagement>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ManagedManagement {
    /// Presence and string-ness is all the kernel needs; phase semantics
    /// belong to the shell.
    #[allow(dead_code)]
    pub(crate) phase: String,
}

fn default_true() -> bool {
    true
}

pub(crate) enum PrefsRead {
    /// No file exists: defaults apply (first install).
    Absent(ManagedPrefs),
    Present(ManagedPrefs),
    /// The file exists but cannot be parsed or violates the shape.
    Corrupt(String),
}

pub(crate) fn read_prefs() -> io::Result<PrefsRead> {
    let path = prefs_path()?;
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(PrefsRead::Absent(ManagedPrefs {
                version: 1,
                launch_at_login: true,
                home_override: None,
                management: None,
            }));
        }
        Err(error) => return Err(error),
    };
    match serde_json::from_str::<ManagedPrefs>(&text) {
        Ok(prefs) => match validate(&prefs) {
            Ok(()) => Ok(PrefsRead::Present(prefs)),
            Err(detail) => Ok(PrefsRead::Corrupt(format!("{}: {detail}", path.display()))),
        },
        Err(error) => Ok(PrefsRead::Corrupt(format!("{}: {error}", path.display()))),
    }
}

fn validate(prefs: &ManagedPrefs) -> Result<(), String> {
    if prefs.version != 1 {
        return Err(format!("unknown prefs version {}", prefs.version));
    }
    if let Some(override_path) = &prefs.home_override
        && !std::path::Path::new(override_path).is_absolute()
    {
        return Err("homeOverride is not an absolute path".to_owned());
    }
    Ok(())
}

/// Resolves the ruagent home for the managed entry: env first (it must
/// agree with the bound home when both exist), then the prefs override,
/// then the default. A conflict is fatal — never silently picks a side.
pub(crate) struct ManagedHome {
    pub(crate) root: PathBuf,
}

pub(crate) fn resolve_home(prefs: &ManagedPrefs) -> io::Result<ManagedHome> {
    resolve_home_with(std::env::var_os("RUAGENT_HOME").as_deref(), prefs)
}

/// The resolution logic with the environment value passed in, so tests
/// never mutate the process-wide environment.
pub(crate) fn resolve_home_with(
    env: Option<&std::ffi::OsStr>,
    prefs: &ManagedPrefs,
) -> io::Result<ManagedHome> {
    let env = env.map(PathBuf::from);
    if let Some(env) = &env
        && !env.is_absolute()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "RUAGENT_HOME ({}) is not absolute; refusing to start",
                env.display()
            ),
        ));
    }
    let bound = if prefs.management.is_some() || prefs.home_override.is_some() {
        Some(
            prefs
                .home_override
                .as_ref()
                .map(PathBuf::from)
                .unwrap_or_else(default_home_fallback),
        )
    } else {
        None
    };
    if let (Some(env), Some(bound)) = (&env, &bound) {
        if env != bound {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "RUAGENT_HOME ({}) conflicts with the managed home binding ({}); refusing to start",
                    env.display(),
                    bound.display()
                ),
            ));
        }
    }
    let root = match env.or(bound) {
        Some(root) => root,
        None => {
            let home = std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))?;
            PathBuf::from(home).join(".ruagent")
        }
    };
    if !root.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "managed ruagent home must be an absolute path",
        ));
    }
    Ok(ManagedHome { root })
}

/// Default-home fallback when HOME is unusable: still a deterministic
/// path — never a silent different machine state.
fn default_home_fallback() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(|home| PathBuf::from(home).join(".ruagent"))
        .unwrap_or_else(|| PathBuf::from(".ruagent"))
}

/// Creates the daemon directory if missing and enforces 0700 either way.
/// Failure refuses the launch — no half-created state is acceptable.
pub(crate) fn ensure_daemon_dir(root: &std::path::Path) -> io::Result<PathBuf> {
    let dir = root.join("daemon");
    if !dir.exists() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(&dir)?;
        }
        #[cfg(not(unix))]
        std::fs::create_dir_all(&dir)?;
    }
    let metadata = std::fs::metadata(&dir)?;
    if !metadata.is_dir() {
        return Err(io::Error::other(format!(
            "{} exists and is not a directory",
            dir.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

/// What the flock probe on `managed-start.lock` proved.
pub(crate) enum StartGate {
    /// WouldBlock: a live shell holds the lock — this is an explicit,
    /// human-requested start; skip the login gate.
    ExplicitStart,
    /// Lock acquired and released: no explicit starter; the login gate decides.
    LoginBoot,
}

/// Probes the start-authorization lock. Only `WouldBlock` means "held";
/// every other error is fatal (fail closed).
#[cfg(unix)]
pub(crate) fn probe_start_lock(dir: &std::path::Path) -> io::Result<StartGate> {
    use std::os::unix::io::AsRawFd;
    let path = dir.join("managed-start.lock");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(&path)?;
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result == 0 {
        // Acquired: nobody holds it. Release immediately — this process
        // must never become the authorization it is probing for.
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        return Ok(StartGate::LoginBoot);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
        return Ok(StartGate::ExplicitStart);
    }
    Err(io::Error::other(format!(
        "cannot probe {}: {error}",
        path.display()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_home_env_conflict_refuses() {
        let prefs = ManagedPrefs {
            version: 1,
            launch_at_login: true,
            home_override: Some("/tmp/ruagent-test-bound".to_owned()),
            management: None,
        };
        let result = resolve_home_with(
            Some(std::ffi::OsStr::new("/tmp/ruagent-test-other")),
            &prefs,
        );
        assert!(result.is_err(), "conflicting env must refuse");
    }

    #[test]
    fn resolve_home_prefers_bound_when_no_env() {
        let prefs = ManagedPrefs {
            version: 1,
            launch_at_login: true,
            home_override: Some("/tmp/ruagent-test-bound".to_owned()),
            management: None,
        };
        let home = resolve_home_with(None, &prefs).unwrap();
        assert_eq!(home.root, PathBuf::from("/tmp/ruagent-test-bound"));
    }

    #[test]
    fn resolve_home_env_agreeing_with_binding_passes() {
        let prefs = ManagedPrefs {
            version: 1,
            launch_at_login: true,
            home_override: Some("/tmp/ruagent-test-bound".to_owned()),
            management: None,
        };
        let home = resolve_home_with(
            Some(std::ffi::OsStr::new("/tmp/ruagent-test-bound")),
            &prefs,
        )
        .unwrap();
        assert_eq!(home.root, PathBuf::from("/tmp/ruagent-test-bound"));
    }

    #[test]
    #[cfg(unix)]
    fn start_lock_wouldblock_means_held() {
        use std::os::unix::io::AsRawFd;
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-fx/unit")
            .join(format!("gate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Nobody holds it: LoginBoot.
        assert!(matches!(
            probe_start_lock(&dir).unwrap(),
            StartGate::LoginBoot
        ));
        // Hold it in this process: WouldBlock → ExplicitStart.
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.join("managed-start.lock"))
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(holder.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        assert!(matches!(
            probe_start_lock(&dir).unwrap(),
            StartGate::ExplicitStart
        ));
        unsafe { libc::flock(holder.as_raw_fd(), libc::LOCK_UN) };
        assert!(matches!(
            probe_start_lock(&dir).unwrap(),
            StartGate::LoginBoot
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
