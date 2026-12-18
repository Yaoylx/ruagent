use crate::config::ConfigError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkersConfig {
    #[serde(default)]
    pub(crate) default_profile: Option<String>,
    #[serde(default)]
    pub(crate) profiles: BTreeMap<String, WorkerProfile>,
}

#[derive(Clone, Deserialize)]
#[serde(tag = "backend", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum WorkerProfile {
    Grok {
        command: PathBuf,
    },
    GenericAgent {
        command: PathBuf,
        #[serde(default)]
        args: Vec<String>,
        #[serde(rename = "launchDirectory")]
        launch_directory: PathBuf,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default)]
        description: String,
        #[serde(default = "default_browser_resource", rename = "browserResource")]
        browser_resource: String,
    },
    Pi {
        #[serde(rename = "buildManifest")]
        build_manifest: PathBuf,
        #[serde(rename = "piCommand")]
        pi_command: PathBuf,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default = "cancel_grace", rename = "cancelGraceSecs")]
        cancel_grace_secs: u64,
    },
    ClaudeCode {
        command: PathBuf,
        #[serde(default, rename = "permissionMode")]
        permission_mode: ClaudePermissionMode,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    Codex {
        command: PathBuf,
        /// CODEX_HOME of this worker. A dedicated directory or the user's
        /// own `~/.codex` are both accepted — it is the user's configuration
        /// choice. Threads go to whichever home is configured and are
        /// visible to any other Codex client reading the same home.
        #[serde(rename = "codexHome")]
        codex_home: PathBuf,
        #[serde(default)]
        mode: CodexMode,
        #[serde(default)]
        description: String,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    Antigravity {
        /// The installed `agy` executable, started as `agy acp`.
        command: PathBuf,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default)]
        description: String,
        #[serde(default)]
        sandbox: bool,
        /// `true` appends `--dangerously-skip-permissions` to every `agy acp`
        /// launch: tool auto-approval is delegated to `agy`. Any permission
        /// request the CLI still emits is forwarded as usual. Independent of
        /// `sandbox`.
        #[serde(default, rename = "dangerouslySkipPermissions")]
        dangerously_skip_permissions: bool,
    },
}

/// codex-acp session mode (approval and sandbox preset) that ruagent sets on
/// every session; new and resumed sessions start from the adapter default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub(crate) enum CodexMode {
    #[serde(rename = "read-only")]
    ReadOnly,
    #[serde(rename = "workspace-write")]
    WorkspaceWrite,
    #[serde(rename = "agent")]
    Agent,
    #[default]
    #[serde(rename = "agent-full-access")]
    AgentFullAccess,
}

impl CodexMode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::Agent => "agent",
            Self::AgentFullAccess => "agent-full-access",
        }
    }
}

/// Environment that would replace the pinned Codex, its home or its mode.
pub(crate) const CODEX_RESERVED_ENV: [&str; 4] = [
    "CODEX_HOME",
    "CODEX_CONFIG",
    "CODEX_PATH",
    "INITIAL_AGENT_MODE",
];

/// Claude Code permission mode that ruagent sets on every session. `plan` is
/// absent on purpose: leaving plan mode can rotate the native session id,
/// which the adapter does not report (claude-agent-acp issue #906).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ClaudePermissionMode {
    #[default]
    BypassPermissions,
    Default,
    AcceptEdits,
    Auto,
}

impl ClaudePermissionMode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::BypassPermissions => "bypassPermissions",
            Self::Default => "default",
            Self::AcceptEdits => "acceptEdits",
            Self::Auto => "auto",
        }
    }
}

fn cancel_grace() -> u64 {
    5
}

fn default_browser_resource() -> String {
    "tmwebdriver:127.0.0.1:18766".into()
}

impl std::fmt::Debug for WorkerProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Grok { command } => f.debug_struct("Grok").field("command", command).finish(),
            Self::GenericAgent {
                command,
                args,
                launch_directory,
                env,
                description,
                browser_resource,
            } => f
                .debug_struct("GenericAgent")
                .field("command", command)
                .field("argument_count", &args.len())
                .field("launch_directory", launch_directory)
                .field("env_keys", &env.keys().collect::<Vec<_>>())
                .field("description", description)
                .field("browser_resource", browser_resource)
                .finish(),
            Self::Pi {
                build_manifest,
                pi_command,
                env,
                cancel_grace_secs,
            } => f
                .debug_struct("Pi")
                .field("build_manifest", build_manifest)
                .field("pi_command", pi_command)
                .field("env_keys", &env.keys().collect::<Vec<_>>())
                .field("cancel_grace_secs", cancel_grace_secs)
                .finish(),
            Self::ClaudeCode {
                command,
                permission_mode,
                env,
            } => f
                .debug_struct("ClaudeCode")
                .field("command", command)
                .field("permission_mode", permission_mode)
                .field("env_keys", &env.keys().collect::<Vec<_>>())
                .finish(),
            Self::Codex {
                command,
                codex_home,
                mode,
                description,
                env,
            } => f
                .debug_struct("Codex")
                .field("command", command)
                .field("codex_home", codex_home)
                .field("mode", mode)
                .field("description", description)
                .field("env_keys", &env.keys().collect::<Vec<_>>())
                .finish(),
            Self::Antigravity {
                command,
                env,
                description,
                sandbox,
                dangerously_skip_permissions,
            } => f
                .debug_struct("Antigravity")
                .field("command", command)
                .field("description", description)
                .field("sandbox", sandbox)
                .field("dangerously_skip_permissions", dangerously_skip_permissions)
                .field("env_keys", &env.keys().collect::<Vec<_>>())
                .finish(),
        }
    }
}

impl WorkersConfig {
    pub(crate) fn from_toml(value: Option<&toml::Value>) -> Result<Self, ConfigError> {
        let config: Self = match value {
            Some(value) => value
                .clone()
                .try_into()
                .map_err(|error| ConfigError(format!("invalid workers config: {error}")))?,
            None => Self::default(),
        };
        match config.default_profile.as_deref() {
            Some(default) if !config.profiles.contains_key(default) => {
                return Err(ConfigError(
                    "workers.defaultProfile must name a configured worker profile".into(),
                ));
            }
            None if !config.profiles.is_empty() => {
                return Err(ConfigError(
                    "workers.defaultProfile is required when worker profiles are configured".into(),
                ));
            }
            _ => {}
        }
        for (id, profile) in &config.profiles {
            if id.is_empty()
                || id.len() > 64
                || !id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            {
                return Err(ConfigError(
                    "worker profile ids must contain 1..64 ASCII letters, digits, '-' or '_'"
                        .into(),
                ));
            }
            match profile {
                WorkerProfile::GenericAgent {
                    command,
                    args,
                    launch_directory,
                    env,
                    browser_resource,
                    ..
                } => {
                    if command.as_os_str().is_empty()
                        || !launch_directory.is_absolute()
                        || args.iter().any(|v| v.contains('\0'))
                        || browser_resource.is_empty()
                        || browser_resource.len() > 256
                        || env.iter().any(|(key, value)| {
                            key.is_empty() || key.contains(['=', '\0']) || value.contains('\0')
                        })
                    {
                        return Err(ConfigError(format!(
                            "GenericAgent worker {id} requires a command, absolute launchDirectory and valid arguments/environment"
                        )));
                    }
                }
                WorkerProfile::Grok { command } if command.as_os_str().is_empty() => {
                    return Err(ConfigError(format!("worker {id} has an empty command")));
                }
                WorkerProfile::Pi {
                    build_manifest,
                    pi_command,
                    env,
                    cancel_grace_secs,
                } => {
                    if !build_manifest.is_absolute() || !pi_command.is_absolute() {
                        return Err(ConfigError(format!(
                            "Pi worker {id} requires absolute buildManifest and piCommand paths"
                        )));
                    }
                    if !(1..=60).contains(cancel_grace_secs) {
                        return Err(ConfigError(format!(
                            "Pi worker {id} cancelGraceSecs must be 1..60"
                        )));
                    }
                    if env.iter().any(|(key, value)| {
                        key.is_empty() || key.contains(['=', '\0']) || value.contains('\0')
                    }) {
                        return Err(ConfigError(format!(
                            "Pi worker {id} has an invalid environment entry"
                        )));
                    }
                    for key in ["PI_CODING_AGENT_DIR", "PI_ACP_DATA_DIR"] {
                        if let Some(value) = env.get(key) {
                            if !Path::new(value).is_absolute() {
                                return Err(ConfigError(format!(
                                    "Pi worker {id} {key} must be absolute"
                                )));
                            }
                        }
                    }
                }
                WorkerProfile::ClaudeCode { command, env, .. } => {
                    if !command.is_absolute() {
                        return Err(ConfigError(format!(
                            "Claude Code worker {id} requires an absolute command path"
                        )));
                    }
                    if env.iter().any(|(key, value)| {
                        key.is_empty() || key.contains(['=', '\0']) || value.contains('\0')
                    }) {
                        return Err(ConfigError(format!(
                            "Claude Code worker {id} has an invalid environment entry"
                        )));
                    }
                    if env.contains_key("CLAUDE_CODE_EXECUTABLE") {
                        return Err(ConfigError(format!(
                            "Claude Code worker {id} must not set CLAUDE_CODE_EXECUTABLE; the pinned adapter runs its bundled Claude Code"
                        )));
                    }
                    if env
                        .get("CLAUDE_CONFIG_DIR")
                        .is_some_and(|value| !Path::new(value).is_absolute())
                    {
                        return Err(ConfigError(format!(
                            "Claude Code worker {id} CLAUDE_CONFIG_DIR must be absolute"
                        )));
                    }
                }
                WorkerProfile::Codex {
                    command,
                    codex_home,
                    env,
                    ..
                } => {
                    if !command.is_absolute() || !codex_home.is_absolute() {
                        return Err(ConfigError(format!(
                            "Codex worker {id} requires absolute command and codexHome paths"
                        )));
                    }
                    if env.iter().any(|(key, value)| {
                        key.is_empty() || key.contains(['=', '\0']) || value.contains('\0')
                    }) {
                        return Err(ConfigError(format!(
                            "Codex worker {id} has an invalid environment entry"
                        )));
                    }
                    if let Some(key) = CODEX_RESERVED_ENV
                        .iter()
                        .find(|key| env.contains_key(**key))
                    {
                        return Err(ConfigError(format!(
                            "Codex worker {id} must not set {key} in env; ruagent sets CODEX_HOME from codexHome and CODEX_CONFIG itself, and runs the pinned adapter's Codex"
                        )));
                    }
                }
                WorkerProfile::Antigravity { command, env, .. } => {
                    if !command.is_absolute() || command.as_os_str().is_empty() {
                        return Err(ConfigError(format!(
                            "Antigravity worker {id} requires an absolute command path"
                        )));
                    }
                    if env.iter().any(|(key, value)| {
                        key.is_empty() || key.contains(['=', '\0']) || value.contains('\0')
                    }) {
                        return Err(ConfigError(format!(
                            "Antigravity worker {id} has an invalid environment entry"
                        )));
                    }
                }
                _ => {}
            }
        }
        Ok(config)
    }

    pub(crate) fn profile(&self, id: &str) -> Result<WorkerProfile, String> {
        self.profiles
            .get(id)
            .cloned()
            .ok_or_else(|| format!("worker profile {id} is not configured"))
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AdapterBuild {
    pub(crate) build_id: String,
    pub(crate) command: PathBuf,
    pub(crate) args: Vec<String>,
    pub(crate) artifact_sha256: String,
    pub(crate) support_files: BTreeMap<PathBuf, String>,
    pub(crate) upstream: AdapterUpstream,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AdapterUpstream {
    pub(crate) pi_version: String,
}

impl AdapterBuild {
    pub(crate) fn load(path: &Path) -> Result<Self, String> {
        let bytes = std::fs::read(path)
            .map_err(|error| format!("cannot read adapter build {}: {error}", path.display()))?;
        let build: Self = serde_json::from_slice(&bytes)
            .map_err(|error| format!("invalid adapter build: {error}"))?;
        if build.build_id.is_empty()
            || !build.command.is_absolute()
            || build.args.len() != 1
            || !Path::new(&build.args[0]).is_absolute()
        {
            return Err(
                "adapter build must identify an absolute Node command and one absolute script path"
                    .into(),
            );
        }
        let script = std::fs::read(&build.args[0])
            .map_err(|error| format!("cannot read built adapter: {error}"))?;
        let digest = crate::persist::sha256_hex(script);
        if digest != build.artifact_sha256 {
            return Err(
                "adapter artifact differs from its build manifest; rebuild before executing".into(),
            );
        }
        if build.support_files.is_empty() {
            return Err("adapter build lacks ownership support artifacts; rebuild it".into());
        }
        for (path, digest) in &build.support_files {
            if !path.is_absolute() {
                return Err("adapter support artifact path must be absolute".into());
            }
            let bytes = std::fs::read(path)
                .map_err(|error| format!("cannot read adapter support artifact: {error}"))?;
            if crate::persist::sha256_hex(bytes) != *digest {
                return Err("adapter support artifact differs from its manifest".into());
            }
        }
        Ok(build)
    }
}

/// Stable, non-secret identity saved with native session bindings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct PiProfileIdentity {
    pub(crate) profile_id: String,
    pub(crate) build_id: String,
    pub(crate) pi_command: PathBuf,
    pub(crate) agent_dir: PathBuf,
    pub(crate) adapter_data_dir: PathBuf,
    #[serde(default)]
    pub(crate) pi_version: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workers_are_explicit_and_need_a_default_when_configured() {
        let empty = WorkersConfig::from_toml(None).unwrap();
        assert_eq!(empty.default_profile, None);
        assert!(empty.profiles.is_empty());
        assert_eq!(
            empty.profile("grok").unwrap_err(),
            "worker profile grok is not configured"
        );

        let missing_default: toml::Value = toml::from_str(
            r#"
            [profiles.grok]
            backend = "grok"
            command = "/bin/grok"
            "#,
        )
        .unwrap();
        assert!(matches!(
            WorkersConfig::from_toml(Some(&missing_default)),
            Err(ConfigError(message))
                if message == "workers.defaultProfile is required when worker profiles are configured"
        ));

        let unconfigured_default: toml::Value = toml::from_str(
            r#"
            defaultProfile = "grok"
            "#,
        )
        .unwrap();
        assert!(matches!(
            WorkersConfig::from_toml(Some(&unconfigured_default)),
            Err(ConfigError(message))
                if message == "workers.defaultProfile must name a configured worker profile"
        ));

        let configured: toml::Value = toml::from_str(
            r#"
            defaultProfile = "grok"
            [profiles.grok]
            backend = "grok"
            command = "/bin/grok"
            "#,
        )
        .unwrap();
        let workers = WorkersConfig::from_toml(Some(&configured)).unwrap();
        assert_eq!(workers.default_profile.as_deref(), Some("grok"));
        assert!(matches!(
            workers.profile("grok").unwrap(),
            WorkerProfile::Grok { command } if command == Path::new("/bin/grok")
        ));
    }
}
