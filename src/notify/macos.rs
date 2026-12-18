//! The macOS banner channel: the daemon spawns the desktop bundle's own
//! main executable in its one-shot poster mode (`ruagent-desktop
//! --notify-post <json>`). The poster posts through the public
//! UserNotifications API with the desktop app's own bundle identity — the
//! same identity the GUI uses for the explicit authorization request — so
//! delivery works while the desktop app is not running, clicks activate
//! the real app, and nothing grabs focus (no LaunchServices activation,
//! no AppKit in the poster). A daemon that is NOT inside the desktop
//! bundle (the bare CLI install) has no identity to use: the channel is
//! honestly unavailable instead of impersonating anything.
//!
//! `RUAGENT_NOTIFY_POSTER` overrides the poster binary path. It exists
//! for the test suite only (a recording stub is a local test transport,
//! not a production switch) and is not documented for users.

use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::Notice;

/// The poster invocation payload: generic body text plus the opaque
/// locator ids the click routes on. No user content crosses this boundary.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PosterPost {
    pub(crate) notice_id: String,
    pub(crate) body: String,
    pub(crate) session_id: String,
    pub(crate) project_key: String,
    pub(crate) kind: String,
    pub(crate) thread_id: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PosterRetract {
    pub(crate) notice_ids: Vec<String>,
}

pub(crate) enum MacChannel {
    /// The daemon binary lives inside `ruagent.app` and the poster
    /// (the bundle's main executable) exists next to it.
    Poster { executable: PathBuf },
    /// The daemon is a bare CLI install: no bundle identity, no banners.
    UnavailableCli,
}

impl MacChannel {
    /// Resolves the poster for THIS daemon binary. The bundle layout the
    /// desktop build produces (desktop/scripts/build.sh +
    /// launchagents/ru.agent.daemon.plist) is
    /// `ruagent.app/Contents/MacOS/{ruagent,ruagent-desktop}`; anything
    /// else is the CLI install.
    /// Expected bundle identity of the desktop app. Compiled in — never
    /// read from the environment: the identity check is meaningful only
    /// when it cannot be trivially re-pointed.
    const DESKTOP_BUNDLE_ID: &str = "dev.ruagent.desktop";

    pub(crate) fn detect() -> Self {
        // There is deliberately NO environment override here, in any
        // build flavor: an env-chosen poster path would let any process
        // environment turn notification delivery into arbitrary-code
        // execution under the desktop app's notification identity. The
        // integration tests exercise the REAL production path instead:
        // they stage a fixture bundle (correct layout + Info.plist +
        // a stub poster) and spawn the daemon binary from inside it.
        let Ok(exe) = std::env::current_exe() else {
            return Self::UnavailableCli;
        };
        // Canonicalize: the LaunchAgent may be invoked through symlinks.
        let exe = exe.canonicalize().unwrap_or(exe);
        let Some(macos_dir) = exe.parent() else {
            return Self::UnavailableCli;
        };
        let Some(contents) = macos_dir.parent() else {
            return Self::UnavailableCli;
        };
        let is_bundle_layout = contents.file_name().is_some_and(|name| name == "Contents")
            && contents
                .parent()
                .is_some_and(|app| app.extension().is_some_and(|ext| ext == "app"));
        if !is_bundle_layout {
            return Self::UnavailableCli;
        }
        // The REAL bundle identity proof: `Contents/Info.plist` must
        // declare the desktop app's bundle id. A binary merely dropped
        // into some "*.app"-named directory (or a foreign app's bundle)
        // does NOT gain the desktop's notification identity — clicking
        // its banners would activate the wrong app or none.
        let info_plist = contents.join("Info.plist");
        // The identity must parse through the real plist machinery —
        // XML or binary — and the declared CFBundleExecutable must be
        // exactly the poster binary that actually exists in MacOS/:
        // a plist naming anything else (or nothing) never grants the
        // desktop's notification identity to whatever sits on disk.
        let bundle_id_matches = plist_value_string(&info_plist, "CFBundleIdentifier")
            .is_some_and(|id| id == Self::DESKTOP_BUNDLE_ID);
        let poster = macos_dir.join("ruagent-desktop");
        let executable_matches = plist_value_string(&info_plist, "CFBundleExecutable")
            .is_some_and(|name| name == "ruagent-desktop");
        // The daemon itself must be the bundle's `ruagent` binary (the
        // name the LaunchAgent plist references), the poster must exist,
        // and the bundle identity must match — all three, otherwise
        // delivery is honestly unavailable rather than impersonating.
        let is_daemon_binary = exe.file_name().is_some_and(|name| name == "ruagent");
        if poster.exists() && is_daemon_binary && bundle_id_matches && executable_matches {
            Self::Poster { executable: poster }
        } else {
            Self::UnavailableCli
        }
    }

    pub(crate) fn available(&self) -> bool {
        matches!(self, Self::Poster { .. })
    }
}

/// Reads a string value out of a plist — ANY plist — through `plutil`,
/// the platform's own parser. Scanning raw bytes fails on binary plists
/// (the usual signed-app form), whitespace variants and reordering;
/// `plutil -extract <key> raw` handles both XML and binary and is part
/// of the base macOS install. A missing/unparseable key is a non-match:
/// the identity check fails closed.
fn plist_value_string(path: &Path, key: &str) -> Option<String> {
    let output = std::process::Command::new("/usr/bin/plutil")
        .args(["-extract", key, "raw", "-o", "-"])
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if value.is_empty() { None } else { Some(value) }
}

/// One unit of poster work. Commands execute strictly in queue order —
/// a retract can never overtake the post it withdraws.
#[derive(Debug)]
pub(crate) enum PosterCommand {
    Post(Notice),
    Retract(Vec<String>),
}

impl PosterCommand {
    fn argv(&self) -> Option<Vec<String>> {
        match self {
            Self::Post(notice) => {
                let kind = serde_json::to_value(notice.kind)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_else(|| "unknown".to_owned());
                let payload = PosterPost {
                    notice_id: notice.id.clone(),
                    body: notice.body().to_owned(),
                    session_id: notice.session_id.clone(),
                    project_key: notice.project_key.clone(),
                    kind,
                    thread_id: notice.session_id.clone(),
                };
                serde_json::to_string(&payload)
                    .ok()
                    .map(|json| vec!["--notify-post".to_owned(), json])
            }
            Self::Retract(notice_ids) => {
                let payload = PosterRetract {
                    notice_ids: notice_ids.clone(),
                };
                serde_json::to_string(&payload)
                    .ok()
                    .map(|json| vec!["--notify-retract".to_owned(), json])
            }
        }
    }
}

/// The serial poster executor: one worker task owns the ordering, awaits
/// every child to completion before starting the next (no overlapping
/// posters, no post/retract reordering, no zombie children), and every
/// non-zero exit or spawn failure lands in the daemon's actual log —
/// the poster's stderr is inherited for the same reason.
/// Progress of the serial poster queue, shared with the fan-out flush:
/// `submitted` counts commands handed to the worker, `completed` counts
/// commands whose poster process has exited or been reaped. Equality
/// means the poster pipeline is empty — the normal-drain flush waits
/// for it (Codex errata round 4: the drain must not observe zero before
/// any poster even ran).
#[derive(Clone, Default)]
pub(crate) struct PosterProgress {
    pub(crate) submitted: Arc<std::sync::atomic::AtomicUsize>,
    pub(crate) completed: Arc<std::sync::atomic::AtomicUsize>,
    /// Signalled whenever `completed` advances — the flush's wakeup.
    pub(crate) advanced: Arc<tokio::sync::Notify>,
}

impl PosterProgress {
    pub(crate) fn submit(&self) {
        self.submitted
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    fn complete(&self) {
        self.completed
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        // notify_one stores a permit: a flush that creates its future
        // AFTER this completion still observes it — notify_waiters has
        // no stored permit and would lose exactly that race (the
        // pipeline settling before the waiter's first poll).
        self.advanced.notify_one();
    }

    pub(crate) fn drained(&self) -> bool {
        self.completed.load(std::sync::atomic::Ordering::Acquire)
            >= self.submitted.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// Consumes poster commands ONE AT A TIME, in queue order. Failures
/// are reported through the daemon's own log callback — in the managed
/// (LaunchAgent) world the daemon's stderr is /dev/null, so eprintln
/// here would report into the void; sensitive payload content (the
/// locator ids are not secrets, but argv is payload) never enters the
/// log — only the command kind and the exit fact. A wedged poster is
/// killed after the deadline: the exact child THIS worker spawned,
/// never a global process operation.
pub(crate) fn spawn_poster_worker(
    executable: PathBuf,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<PosterCommand>,
    progress: PosterProgress,
    log: std::sync::Arc<dyn Fn(&str) + Send + Sync>,
) {
    tokio::spawn(async move {
        while let Some(command) = rx.recv().await {
            let kind = match &command {
                PosterCommand::Post(_) => "post",
                PosterCommand::Retract(_) => "retract",
            };
            let Some(argv) = command.argv() else {
                log(
                    "[notify] cannot encode poster payload; the system notification may be missing",
                );
                progress.complete();
                continue;
            };
            let mut child = match tokio::process::Command::new(&executable)
                .args(&argv)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                // The poster's own stderr is drained and forwarded into
                // the daemon log in bounded form: it is the only useful
                // failure evidence in the managed world. The desktop
                // poster writes no user content there (its payload is
                // argv), but the cap still applies to whatever a future
                // poster might print.
                .stderr(std::process::Stdio::piped())
                // Safety net: if this worker task is dropped, the child
                // dies with it instead of leaking.
                .kill_on_drop(true)
                .spawn()
            {
                Ok(child) => child,
                Err(error) => {
                    log(&format!("[notify] cannot spawn poster ({kind}): {error}"));
                    progress.complete();
                    continue;
                }
            };
            let deadline = std::time::Duration::from_secs(15);
            match tokio::time::timeout(deadline, child.wait()).await {
                Ok(Ok(status)) if status.success() => {}
                Ok(Ok(status)) => log(&format!(
                    "[notify] poster {kind} exited with {status}; the system notification may be missing"
                )),
                Ok(Err(error)) => {
                    log(&format!("[notify] poster {kind} wait failed: {error}"));
                }
                Err(_) => {
                    // The deadline passed: kill THIS child — the exact
                    // process handle the worker spawned — reap it, then
                    // continue the queue. No pkill, no global operations.
                    if let Err(error) = child.kill().await {
                        log(&format!(
                            "[notify] cannot kill wedged poster {kind}: {error}"
                        ));
                    }
                    let _ = child.wait().await;
                    log(&format!(
                        "[notify] poster {kind} did not exit within {}s; killed and continuing the queue",
                        deadline.as_secs()
                    ));
                }
            }
            // Forward bounded stderr evidence, if any, into the daemon log.
            if let Some(mut stderr) = child.stderr.take() {
                use tokio::io::AsyncReadExt;
                let mut buf = vec![0u8; 2048];
                if let Ok(read) = stderr.read(&mut buf).await
                    && read > 0
                {
                    let text = String::from_utf8_lossy(&buf[..read]);
                    log(&format!("[notify] poster {kind} stderr: {}", text.trim()));
                }
            }
            progress.complete();
        }
    });
}

/// Test seam: the millisecond clock is re-exported for integration tests
/// that assert recency without sleeping.
#[cfg(test)]
pub(crate) fn test_now_ms() -> u64 {
    super::notify_clock().expect("the test clock is healthy unless a test fails it on purpose")
}
