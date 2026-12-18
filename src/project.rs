use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use tokio::process::Command;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct ProjectIdentity {
    pub(crate) root: PathBuf,
    pub(crate) key: String,
    pub(crate) display_name: String,
    #[serde(default = "default_git_project")]
    pub(crate) is_git: bool,
}

fn default_git_project() -> bool {
    true
}

impl ProjectIdentity {
    pub(crate) fn from_recorded_root(root: &Path, is_git: bool) -> io::Result<Self> {
        let mut identity = Self::from_historical_root(root)?;
        if !is_git {
            identity.key =
                crate::persist::sha256_hex(format!("directory:{}", root.display()).as_bytes());
            identity.is_git = false;
        }
        Ok(identity)
    }
    pub(crate) fn from_historical_root(root: &Path) -> io::Result<Self> {
        if !root.is_absolute()
            || root.components().any(|component| {
                matches!(
                    component,
                    std::path::Component::CurDir | std::path::Component::ParentDir
                )
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "historical Git root must be an absolute normalized path",
            ));
        }
        let root_text = root.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "historical Git root must be valid UTF-8",
            )
        })?;
        let key = crate::persist::sha256_hex(root_text.as_bytes());
        let display_name = project_display_name(root)?;
        Ok(Self {
            root: root.to_path_buf(),
            key,
            display_name,
            is_git: true,
        })
    }

    pub(crate) async fn discover(start_directory: &Path) -> io::Result<Self> {
        let start = fs::canonicalize(start_directory)?;

        if !start.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("project start path is not a directory: {}", start.display()),
            ));
        }

        let Some(directory) = find_git_directory(&start)? else {
            return Self::from_recorded_root(&start, false);
        };
        let root = git_worktree_root(&directory).await?;

        Self::from_historical_root(&root)
    }
}

fn find_git_directory(start: &Path) -> io::Result<Option<PathBuf>> {
    for directory in start.ancestors() {
        let marker = directory.join(".git");
        match fs::symlink_metadata(&marker) {
            Ok(_) => return Ok(Some(directory.to_path_buf())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

async fn git_worktree_root(directory: &Path) -> io::Result<PathBuf> {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .arg("rev-parse")
        .arg("--show-toplevel")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .kill_on_drop(true)
        .output()
        .await?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "failed to discover Git root from {} ({}): {}",
            directory.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim(),
        )));
    }

    let text = String::from_utf8(output.stdout).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Git returned a non-UTF-8 project root: {error}"),
        )
    })?;

    let root_text = text.strip_suffix('\n').unwrap_or(&text);
    let root_text = if cfg!(windows) {
        root_text.strip_suffix('\r').unwrap_or(root_text)
    } else {
        root_text
    };

    let root = Path::new(root_text);
    if !root.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Git did not return an absolute project root",
        ));
    }
    fs::canonicalize(root)
}

fn project_display_name(root: &Path) -> io::Result<String> {
    let name = root.file_name().unwrap_or_else(|| root.as_os_str());
    let name = name.to_string_lossy();
    let sanitized: String = name
        .chars()
        .map(|character| {
            if character.is_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "project name is empty after sanitization",
        ));
    }
    Ok(sanitized)
}

#[derive(Debug, Clone)]
pub(crate) struct RuagentPaths {
    pub(crate) root: PathBuf,
}

impl RuagentPaths {
    #[cfg(test)]
    pub(crate) fn from_root_for_test(root: PathBuf) -> Self {
        Self { root }
    }

    pub(crate) fn discover() -> io::Result<Self> {
        let root = match std::env::var_os("RUAGENT_HOME") {
            Some(value) => PathBuf::from(value),
            None => {
                let home = std::env::var_os("HOME")
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::NotFound,
                            "HOME is not set; configure RUAGENT_HOME",
                        )
                    })?;
                PathBuf::from(home).join(".ruagent")
            }
        };
        if !root.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ruagent home must be a non-empty absolute path",
            ));
        }
        Ok(Self { root })
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn project_dir(&self, project: &ProjectIdentity) -> PathBuf {
        self.root.join("projects").join(&project.key)
    }

    pub(crate) fn task_dir(&self, project: &ProjectIdentity) -> PathBuf {
        self.project_dir(project).join("tasks")
    }

    /// Shared plan directory of the project (shared by all its sessions):
    /// workers write plan documents here and the main agent reads them directly.
    pub(crate) fn files_dir(&self, project: &ProjectIdentity) -> PathBuf {
        self.project_dir(project).join("files")
    }

    pub(crate) fn session_dir(&self, project: &ProjectIdentity, session_id: &str) -> PathBuf {
        self.project_dir(project).join("sessions").join(session_id)
    }

    pub(crate) fn ensure_project(&self, project: &ProjectIdentity) -> io::Result<()> {
        let directory = self.project_dir(project);
        fs::create_dir_all(&directory)?;
        // Blocking, not try: the critical section is one small file
        // write, and concurrent same-project initialization (a worker
        // task and an RPC handler opening stores for one project) must
        // serialize, never spuriously fail — the lock exists exactly to
        // order these writers.
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join(".project.lock"))?;
        lock.lock()?;

        let path = directory.join("project.json");
        match fs::read(&path) {
            Ok(bytes) => {
                let saved: ProjectIdentity = serde_json::from_slice(&bytes)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                if saved.key != project.key || saved.root != project.root {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("project identity mismatch at {}", path.display()),
                    ));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let json = serde_json::to_string_pretty(project).map_err(io::Error::other)?;
                crate::persist::atomic_write(&path, &json)?;
            }
            Err(error) => return Err(error),
        }
        fs::create_dir_all(self.task_dir(project))
    }
}
