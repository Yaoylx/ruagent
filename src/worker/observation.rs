use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct GitObservation {
    pub(crate) head: CommandObservation,
    pub(crate) status: CommandObservation,
    pub(crate) diff_stat: CommandObservation,
    pub(crate) attribution: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CommandObservation {
    pub(crate) text: String,
    pub(crate) truncated: bool,
    pub(crate) error: Option<String>,
}

impl GitObservation {
    pub(crate) async fn capture(cwd: &Path) -> Self {
        let (head, status, diff_stat) = tokio::join!(
            observe(cwd, &["rev-parse", "--verify", "HEAD"]),
            observe(cwd, &["status", "--porcelain=v1", "--untracked-files=all"]),
            observe(cwd, &["diff", "--no-ext-diff", "--stat"]),
        );
        Self { head, status, diff_stat, attribution: "Observed checkout state; external edits may also contribute. This is not exclusive attribution to the worker.".into() }
    }
}

async fn observe(cwd: &Path, args: &[&str]) -> CommandObservation {
    const LIMIT: u64 = 256 * 1024;
    let work = async {
        let mut child = tokio::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut stdout = child.stdout.take().expect("piped stdout").take(LIMIT + 1);
        let mut stderr = child.stderr.take().expect("piped stderr").take(4097);
        let mut bytes = Vec::new();
        let mut errors = Vec::new();
        let (out, err) = tokio::join!(
            stdout.read_to_end(&mut bytes),
            stderr.read_to_end(&mut errors)
        );
        out?;
        err?;
        let truncated = bytes.len() > LIMIT as usize;
        if truncated || errors.len() > 4096 {
            let _ = child.start_kill();
        }
        let status = child.wait().await?;
        bytes.truncate(LIMIT as usize);
        errors.truncate(4096);
        Ok::<_, std::io::Error>(CommandObservation {
            text: String::from_utf8_lossy(&bytes).into_owned(),
            truncated,
            error: (!status.success()).then(|| {
                format!(
                    "git {}: {}",
                    args.join(" "),
                    String::from_utf8_lossy(&errors).trim()
                )
            }),
        })
    };
    match tokio::time::timeout(Duration::from_secs(10), work).await {
        Ok(Ok(observation)) => observation,
        Ok(Err(error)) => CommandObservation {
            text: String::new(),
            truncated: false,
            error: Some(error.to_string()),
        },
        Err(_) => CommandObservation {
            text: String::new(),
            truncated: true,
            error: Some("Git observation exceeded 10 seconds".into()),
        },
    }
}
