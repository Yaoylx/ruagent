//! Managed-service preferences (plan nov29-mac-service): the ONLY
//! persistent state of the desktop-managed daemon service. Fixed path —
//! it is the bootstrap that lets a launchd-spawned daemon (no inherited
//! environment) find a custom ruagent home. Atomic writes; corruption is
//! fatal-visible, never silently defaulted.

use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Prefs {
    pub version: u32,
    #[serde(default = "default_true")]
    pub launch_at_login: bool,
    #[serde(default)]
    pub home_override: Option<String>,
    #[serde(default)]
    pub management: Option<Management>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Management {
    pub phase: String,
    #[serde(default)]
    pub attempted_at: Option<String>,
    #[serde(default)]
    pub diagnostic: Option<String>,
}

pub mod phase {
    pub const FIRST_ATTEMPT: &str = "firstAttempt";
    pub const FIRST_FAILED: &str = "firstFailed";
    pub const FIRST_APPROVAL_PENDING: &str = "firstApprovalPending";
    pub const ESTABLISHED: &str = "established";
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            version: 1,
            launch_at_login: true,
            home_override: None,
            management: None,
        }
    }
}

pub fn prefs_path() -> io::Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, crate::lang::tr("HOME 未设置")))?;
    Ok(PathBuf::from(home)
        .join("Library/Application Support/dev.ruagent.desktop/daemon-prefs.json"))
}

pub enum PrefsRead {
    Absent,
    Present(Prefs),
    Corrupt(String),
}

pub fn read() -> PrefsRead {
    let path = match prefs_path() {
        Ok(path) => path,
        Err(error) => return PrefsRead::Corrupt(crate::lang::tr_args("无法定位 prefs：{{v0}}", &[&error.to_string()])),
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return PrefsRead::Absent,
        Err(error) => return PrefsRead::Corrupt(crate::lang::tr_args("无法读取 {{v0}}：{{v1}}", &[&path.display().to_string(), &error.to_string()])),
    };
    match serde_json::from_str::<Prefs>(&text) {
        Ok(prefs) => match validate(&prefs) {
            Ok(()) => PrefsRead::Present(prefs),
            Err(detail) => PrefsRead::Corrupt(crate::lang::tr_args("prefs 损坏（{{v0}}）：{{v1}}", &[&path.display().to_string(), &detail])),
        },
        Err(error) => PrefsRead::Corrupt(crate::lang::tr_args("prefs 损坏（{{v0}}）：{{v1}}", &[&path.display().to_string(), &error.to_string()])),
    }
}

/// The shared validation contract — identical to the kernel's managed
/// entry (src/daemon/managed.rs): unknown versions and non-absolute
/// overrides are corruption, not something to interpret charitably.
fn validate(prefs: &Prefs) -> Result<(), String> {
    if prefs.version != 1 {
        return Err(crate::lang::tr_args("未知 version {{v0}}", &[&prefs.version.to_string()]));
    }
    if let Some(override_path) = &prefs.home_override
        && !std::path::Path::new(override_path).is_absolute()
    {
        return Err(crate::lang::tr("homeOverride 不是绝对路径"));
    }
    Ok(())
}

/// Atomic write: temp file in the same directory, fsync, rename, dir sync.
pub fn write(prefs: &Prefs) -> io::Result<()> {
    let path = prefs_path()?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text = serde_json::to_string_pretty(prefs)
        .map_err(|error| io::Error::other(crate::lang::tr_args("prefs 序列化失败：{{v0}}", &[&error.to_string()])))?;
    atomic_write(&path, text.as_bytes())
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write as _;
    let temp = path.with_extension(format!(
        "tmp-{}",
        uuid_simple()
    ));
    let write_result = (|| -> io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, path)?;
        if let Some(dir) = path.parent() {
            let dir = std::fs::File::open(dir)?;
            dir.sync_all()?;
        }
        Ok(())
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    write_result
}

fn uuid_simple() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{nanos}", std::process::id())
}

/// The managed-home resolution shared by every shell connection, lock
/// path and exit-evidence probe (plan §1). `Conflict` refuses everything.
pub enum HomeResolution {
    Home(PathBuf),
    /// env RUAGENT_HOME disagrees with the bound managed home.
    Conflict(String),
}

/// The production resolution logic with the environment value passed in:
/// one implementation, called by `resolve_home` (process env) and by tests
/// (injected values). No test-only duplicates of production logic.
///
/// Binding rule: `management` presence binds, and so does a written
/// `homeOverride` (the first-install flow writes it in the same atomic
/// write as `firstAttempt`). An explicit override wins; without one the
/// DEFAULT home is what got bound.
pub fn resolve_home_with_env(env: Option<PathBuf>, prefs: Option<&Prefs>) -> HomeResolution {
    resolve_home_inner(env, prefs, default_home())
}

fn resolve_home_inner(env: Option<PathBuf>, prefs: Option<&Prefs>, default: PathBuf) -> HomeResolution {
    // A relative env home is not a home at all: silently resolving it
    // against the process cwd is exactly how data lands in random places.
    if let Some(env) = &env
        && !env.is_absolute()
    {
        return HomeResolution::Conflict(crate::lang::tr_args(
            "RUAGENT_HOME（{{v0}}）不是绝对路径；拒绝一切",
            &[&env.display().to_string()],
        ));
    }
    let bound: Option<PathBuf> = prefs.and_then(|prefs| {
        if prefs.management.is_some() || prefs.home_override.is_some() {
            Some(
                prefs
                    .home_override
                    .as_ref()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| default_home()),
            )
        } else {
            None
        }
    });
    if let (Some(env), Some(bound)) = (&env, &bound) {
        if env != bound {
            return HomeResolution::Conflict(crate::lang::tr_args(
                "环境变量 RUAGENT_HOME（{{v0}}）与已绑定的受管 home（{{v1}}）不一致；不会启动、迁移或新建任何数据目录",
                &[&env.display().to_string(), &bound.display().to_string()],
            ));
        }
    }
    HomeResolution::Home(env.or(bound).unwrap_or(default))
}

pub fn resolve_home(prefs: Option<&Prefs>) -> HomeResolution {
    resolve_home_with_env(std::env::var_os("RUAGENT_HOME").map(PathBuf::from), prefs)
}

/// The default resolution before any binding exists (env or default).
pub fn unmanaged_home() -> PathBuf {
    std::env::var_os("RUAGENT_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(default_home)
}

fn default_home() -> PathBuf {
    std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".ruagent"))
        .unwrap_or_else(|| PathBuf::from(".ruagent"))
}

pub fn daemon_dir(home: &Path) -> PathBuf {
    home.join("daemon")
}

pub fn socket_path(home: &Path) -> PathBuf {
    daemon_dir(home).join("daemon.sock")
}

/// Creates the daemon directory with 0700 before any lock or launch
/// (plan §3 目录先行). Failure refuses — no half-created state.
pub fn ensure_daemon_dir(home: &Path) -> io::Result<PathBuf> {
    let dir = daemon_dir(home);
    if !dir.exists() {
        std::fs::create_dir_all(&dir)?;
    }
    let metadata = std::fs::metadata(&dir)?;
    if !metadata.is_dir() {
        return Err(io::Error::other(crate::lang::tr_args(
            "{{v0}} 已存在且不是目录",
            &[&dir.display().to_string()],
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn management_presence_binds_default_home_without_override() {
        let mut prefs = Prefs::default();
        prefs.management = Some(Management {
            phase: phase::ESTABLISHED.to_owned(),
            attempted_at: None,
            diagnostic: None,
        });
        match resolve_home_with_env(None, Some(&prefs)) {
            HomeResolution::Home(home) => assert_eq!(home, default_home()),
            HomeResolution::Conflict(_) => panic!("default binding is not a conflict"),
        }
    }

    #[test]
    fn conflicting_env_is_fatal() {
        let mut prefs = Prefs::default();
        prefs.home_override = Some("/tmp/bound-home".to_owned());
        prefs.management = Some(Management {
            phase: phase::ESTABLISHED.to_owned(),
            attempted_at: None,
            diagnostic: None,
        });
        match resolve_home_with_env(Some(PathBuf::from("/tmp/other-home")), Some(&prefs)) {
            HomeResolution::Conflict(_) => {}
            HomeResolution::Home(_) => panic!("conflict must refuse"),
        }
    }

    #[test]
    fn absent_management_does_not_bind() {
        let prefs = Prefs::default();
        match resolve_home_with_env(Some(PathBuf::from("/tmp/custom")), Some(&prefs)) {
            HomeResolution::Home(home) => assert_eq!(home, PathBuf::from("/tmp/custom")),
            HomeResolution::Conflict(_) => panic!("unbound env must win"),
        }
    }

    #[test]
    fn written_override_alone_binds() {
        // A written override binds even without a management record.
        let mut prefs = Prefs::default();
        prefs.home_override = Some("/tmp/bound-home".to_owned());
        match resolve_home_with_env(Some(PathBuf::from("/tmp/other")), Some(&prefs)) {
            HomeResolution::Conflict(_) => {}
            HomeResolution::Home(_) => panic!("written override must bind"),
        }
        match resolve_home_with_env(None, Some(&prefs)) {
            HomeResolution::Home(home) => assert_eq!(home, PathBuf::from("/tmp/bound-home")),
            HomeResolution::Conflict(_) => panic!(),
        }
    }
}
