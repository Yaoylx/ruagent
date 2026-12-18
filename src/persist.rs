use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

fn temporary_path(path: &Path) -> io::Result<PathBuf> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "atomic write target has no parent directory",
        )
    })?;
    temporary_path_in(parent, path)
}

/// A fresh temp path for `target`, placed in `dir`.
fn temporary_path_in(dir: &Path, target: &Path) -> io::Result<PathBuf> {
    let file_name = target.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "atomic write target has no file name",
        )
    })?;

    let temp_id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);

    Ok(dir.join(format!(
        ".{}.agent-tmp-{}-{}",
        file_name.to_string_lossy(),
        std::process::id(),
        temp_id
    )))
}

/// Whether a path is a leftover atomic-write temp file in `dir`.
pub(crate) fn is_temp_file(path: &Path) -> bool {
    path.file_name()
        .map(|name| {
            let name = name.to_string_lossy();
            name.starts_with('.') && name.contains(".agent-tmp-")
        })
        .unwrap_or(false)
}

fn write_atomic_candidate(
    path: &Path,
    content: &str,
    permissions: Option<fs::Permissions>,
    create_mode: Option<u32>,
) -> io::Result<PathBuf> {
    let temp_path = temporary_path(path)?;
    write_temp_file(&temp_path, content.as_bytes(), permissions, create_mode)?;
    Ok(temp_path)
}

/// Creates `temp_path` with `content`, synced; removed again on failure.
fn write_temp_file(
    temp_path: &Path,
    content: &[u8],
    permissions: Option<fs::Permissions>,
    create_mode: Option<u32>,
) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if let Some(mode) = create_mode {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    let _ = create_mode; // unused on non-unix
    // The temp file is born with the requested mode — sensitive content
    // is never briefly written to a world-readable inode.
    let mut temp_file = options.open(temp_path)?;
    let result = (|| -> io::Result<()> {
        temp_file.write_all(content)?;
        temp_file.sync_all()?;

        if let Some(permissions) = permissions {
            fs::set_permissions(temp_path, permissions)?;
        }

        Ok(())
    })();

    if let Err(error) = result {
        let _ = fs::remove_file(temp_path);
        return Err(error);
    }
    Ok(())
}

/// Publishes `content` at `target` only when nothing is there yet. The
/// complete file is written and synced as a temp in `temp_dir` — never in
/// the target's own directory, where temp files read as crash leftovers
/// to session recovery — and hard-linked into place, which refuses rather
/// than replaces an existing file. `temp_dir` must be on the target's
/// filesystem. The temp is removed whatever the link answered; the
/// target's directory is synced only when the link created the target.
/// `Ok(false)`: the target already existed and was left untouched.
pub(crate) fn publish_new_in(temp_dir: &Path, target: &Path, content: &str) -> io::Result<bool> {
    let temp_path = temporary_path_in(temp_dir, target)?;
    write_temp_file(&temp_path, content.as_bytes(), None, None)?;
    link_published_temp(&temp_path, target)
}

/// Hard-links a fully written and synced temp into place, removing the
/// temp whatever the link answered and syncing the target's directory
/// only when the link created the target. `Ok(false)`: the target
/// already existed and was left untouched — the link refuses rather than
/// replaces, so a crash mid-write can only ever leave a temp file, never
/// a partial file at the target path.
fn link_published_temp(temp_path: &Path, target: &Path) -> io::Result<bool> {
    let linked = fs::hard_link(temp_path, target);
    if let Err(remove_error) = fs::remove_file(temp_path) {
        let leftover = format!(
            "cannot remove publish temp {}: {remove_error}",
            temp_path.display()
        );
        return Err(match linked {
            // The link's own failure keeps its kind; the leftover temp is
            // reported with it, never instead of it.
            Err(link_error) => io::Error::new(
                link_error.kind(),
                format!(
                    "cannot link {} to {}: {link_error}; {leftover}",
                    temp_path.display(),
                    target.display()
                ),
            ),
            Ok(()) => io::Error::new(
                remove_error.kind(),
                format!("{} was published, but {leftover}", target.display()),
            ),
        });
    }
    match linked {
        Ok(()) => {
            let parent = target.parent().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "publish target has no parent")
            })?;
            fs::File::open(parent)?.sync_all()?;
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

/// Publishes `bytes` at `target` only when nothing is there yet, with the
/// temp file in the target's own directory: the hard link then never
/// crosses filesystems, and the byte content needs no UTF-8 assumption.
/// Unlike `publish_new_in` the temp is placed where crash recovery can
/// see it — for session files that means a leftover temp is listed as
/// recovery evidence rather than hidden. `Ok(false)`: the target already
/// existed and was left untouched.
pub(crate) fn publish_bytes_in_place(target: &Path, bytes: &[u8]) -> io::Result<bool> {
    let temp_path = temporary_path(target)?;
    write_temp_file(&temp_path, bytes, None, None)?;
    link_published_temp(&temp_path, target)
}

/// Result of `commit_atomic_candidate`: the `committed` flag records the
/// physical truth — `false` means the rename never happened (disk still
/// holds the old content, temp was cleaned), `true` means the new file
/// already occupies the target path (only the parent-dir sync failed),
/// so callers must treat the new value as live and may NOT roll back to
/// the old state.
pub(crate) struct AtomicCommitError {
    pub committed: bool,
    pub error: io::Error,
}

impl From<AtomicCommitError> for io::Error {
    fn from(value: AtomicCommitError) -> Self {
        if value.committed {
            io::Error::new(
                value.error.kind(),
                format!(
                    "source_committed=true: rename succeeded but commit failed: {}",
                    value.error
                ),
            )
        } else {
            value.error
        }
    }
}

fn commit_atomic_candidate(temp_path: &Path, path: &Path) -> Result<(), AtomicCommitError> {
    let temp_path = temp_path.to_path_buf();
    // Fault injection exists ONLY in test builds: the shipped binary
    // cannot be steered by test knobs (review: env seams in production
    // commit paths are not acceptable).
    #[cfg(test)]
    if atomic_fail_rename(path) {
        let _ = fs::remove_file(temp_path);
        return Err(AtomicCommitError {
            committed: false,
            error: io::Error::other("injected rename failure"),
        });
    }
    if let Err(error) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(temp_path);
        return Err(AtomicCommitError {
            committed: false,
            error,
        });
    }
    #[cfg(test)]
    if atomic_fail_dirsync(path) {
        return Err(AtomicCommitError {
            committed: true,
            error: io::Error::other("injected post-rename sync failure"),
        });
    }
    let parent = path.parent().ok_or_else(|| AtomicCommitError {
        committed: true,
        error: io::Error::new(io::ErrorKind::InvalidInput, "atomic target has no parent"),
    })?;
    fs::File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| AtomicCommitError {
            committed: true,
            error,
        })?;
    Ok(())
}

/// `atomic_write` with the commit outcome exposed, like
/// `atomic_write_private_commit` but keeping the existing file's
/// permissions: callers that mutate shared state after persisting need
/// `committed` to decide between "persist failed, old state still on
/// disk" and "new state already on disk, only durability unsure" — by
/// the typed field, never by parsing the error text.
pub(crate) fn atomic_write_commit(path: &Path, content: &str) -> Result<(), AtomicCommitError> {
    let permissions = match fs::metadata(path) {
        Ok(metadata) => Some(metadata.permissions()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(AtomicCommitError {
                committed: false,
                error,
            });
        }
    };
    let temp_path = write_atomic_candidate(path, content, permissions, None).map_err(|error| {
        AtomicCommitError {
            committed: false,
            error,
        }
    })?;
    commit_atomic_candidate(&temp_path, path)
}

pub(crate) fn atomic_write(path: &Path, content: &str) -> io::Result<()> {
    atomic_write_commit(path, content).map_err(io::Error::from)
}

/// `atomic_write` with mode-`0600` temp files and the commit outcome
/// exposed: sensitive files (device tokens, access grants) are created
/// private at the inode level, and callers that mutate shared state
/// AFTER persisting need `committed` to decide between "persist failed,
/// old state still on disk" and "new state already on disk, only
/// durability unsure".
pub(crate) fn atomic_write_private_commit(
    path: &Path,
    content: &str,
) -> Result<(), AtomicCommitError> {
    #[cfg(unix)]
    let (permissions, create_mode) = {
        use std::os::unix::fs::PermissionsExt;
        (Some(fs::Permissions::from_mode(0o600)), Some(0o600))
    };
    #[cfg(not(unix))]
    let (permissions, create_mode) = (None, None);
    let temp_path =
        write_atomic_candidate(path, content, permissions, create_mode).map_err(|error| {
            AtomicCommitError {
                committed: false,
                error,
            }
        })?;
    commit_atomic_candidate(&temp_path, path)
}

/// Test-only commit fault injection (never compiled into the shipped
/// binary): faults are keyed BY TARGET PATH, so a concurrent test writing
/// a different file can never consume this test's arm — parallel cases
/// are isolated without a global lock.
#[cfg(test)]
static ATOMIC_FAULTS: std::sync::Mutex<std::collections::BTreeMap<PathBuf, (bool, bool)>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

#[cfg(test)]
fn consume_atomic_fail(path: &Path, rename: bool) -> bool {
    let mut faults = ATOMIC_FAULTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(armed) = faults.get_mut(path) else {
        return false;
    };
    if rename {
        let take = armed.0;
        armed.0 = false;
        take
    } else {
        let take = armed.1;
        armed.1 = false;
        take
    }
}

#[cfg(test)]
fn atomic_fail_rename(path: &Path) -> bool {
    consume_atomic_fail(path, true)
}

#[cfg(test)]
fn atomic_fail_dirsync(path: &Path) -> bool {
    consume_atomic_fail(path, false)
}

/// Arms the one-shot fault for ONE target path: the next commit to that
/// path consumes it; commits to other paths are unaffected.
#[cfg(test)]
pub(crate) fn arm_atomic_fail(path: &Path, rename: bool, dirsync: bool) {
    ATOMIC_FAULTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(path.to_path_buf(), (rename, dirsync));
}

// ---------- exclusive write locks ----------

/// A held exclusive file lock that explicitly unlocks BEFORE closing.
///
/// On macOS flock locks attach to the open file description, which is
/// SHARED with children across fork. Any process spawned while a save
/// holds the lock inherits a live reference to the locked description
/// for its whole fork-to-exec window, so the plain close-on-drop release
/// is NOT the end of the lock: the child keeps it locked beyond the
/// parent's close, and the writer's very next save on the same thread
/// fails try_lock with WouldBlock. Explicitly unlocking before close
/// bounds the lock to the actual hold period, no matter how many forked
/// children transiently reference the description. `File::unlock` is
/// `flock(LOCK_UN)` on Apple targets and on other unixes either the same
/// or the POSIX byte-range release; both are whole-file, matching
/// `try_lock`.
///
/// The unlock runs in Drop because every error path of a save must
/// release too. A failed unlock only ever fails on an already-invalid
/// descriptor, where close performs the same release — there is nothing
/// meaningful to propagate, so it is deliberately ignored.
#[derive(Debug)]
pub(crate) struct WriteLock(fs::File);

/// Failure of `WriteLock::acquire`, split at the one boundary callers
/// report differently: opening the lock file is the operating system's
/// own io failure (a missing directory, permissions, a directory
/// squatting on the path), while `TryLock` is the acquisition itself —
/// `WouldBlock` meaning a foreign holder. Funnelling both into
/// `TryLockError::Error` (as the pre-split version did) made an
/// unopenable lock file indistinguishable from lock contention.
#[derive(Debug)]
pub(crate) enum WriteLockError {
    Open(io::Error),
    TryLock(std::fs::TryLockError),
}

impl WriteLock {
    /// Opens `path` (creating it when absent) and takes the exclusive
    /// non-blocking lock. `Err` keeps the two failure classes apart:
    /// `WriteLockError::Open` for the open itself,
    /// `WriteLockError::TryLock` for `File::try_lock`'s own error —
    /// `TryLockError::WouldBlock` when another open description or
    /// process holds it.
    pub(crate) fn acquire(path: &Path) -> Result<Self, WriteLockError> {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(WriteLockError::Open)?;
        file.try_lock().map_err(WriteLockError::TryLock)?;
        Ok(WriteLock(file))
    }

    /// Raw access to the locked file's descriptor exists only for the
    /// fork-inheritance tests, which are macOS-only: on any other test
    /// build this method is absent, so no unix io type ever enters a
    /// Windows test compile.
    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn raw_fd(&self) -> std::os::unix::io::RawFd {
        use std::os::unix::io::AsRawFd;
        self.0.as_raw_fd()
    }
}

impl Drop for WriteLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

// ---------- SHA-256 as lowercase hex, the form every stored digest uses ----------

use sha2::{Digest, Sha256};
use std::fmt::Write as _;

pub(crate) fn sha256_hex(bytes: impl AsRef<[u8]>) -> String {
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        write!(hex, "{byte:02x}").expect("writing to a String cannot fail");
    }
    hex
}

/// The one wall-clock of the crate (M2 K7): fallible, honest. A system
/// clock before the epoch is a real error the caller decides about —
/// never a silently zeroed or clamped timestamp. Callers in io::Result
/// contexts pass it through; the few fallible-non-io callers translate
/// it explicitly at their boundary.
pub(crate) fn now_ms() -> io::Result<u64> {
    u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_millis(),
    )
    .map_err(io::Error::other)
}

/// Cache observation only: equal-length external edits preserving mtime are
/// deliberately not detectable by this lightweight source version.
pub(crate) fn file_version(path: &std::path::Path) -> Result<String, String> {
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(format!(
            "{}:{}:{:?}",
            path.display(),
            metadata.len(),
            metadata.modified().map_err(|error| error.to_string())?
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(format!("{}:missing", path.display()))
        }
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(test)]
mod write_lock_tests {
    use super::*;

    /// errno of the calling thread, for the child's raw syscall error
    /// checks — the child cannot allocate, so `io::Error::last_os_error`
    /// (which builds an error value) stays parent-side.
    #[cfg(target_os = "macos")]
    unsafe fn errno() -> i32 {
        unsafe { *libc::__error() }
    }

    /// A forked child parked on a lifeline pipe plus the parent's ends
    /// of the plumbing. Cleanup is structural, not procedural: whether
    /// the test body completes, fails an assertion or panics midway,
    /// `drop` closes the lifeline (releasing the child at EOF), SIGKILLs
    /// it in case the close could not release it, and reaps it with
    /// waitpid — so no failure path of the parent can strand a child.
    /// `finish` is the checked end of the happy path: it releases the
    /// child the same way and then verifies waitpid really reaped THIS
    /// pid and the child exited 0, turning child-side defects (its raw
    /// syscalls fail loudly into non-zero exits or missing signal bytes)
    /// into hard parent-side failures.
    ///
    /// `reaped` is the one fact that decides whether the pid may ever be
    /// signaled again: an UNREAPED child — alive or zombie — still owns
    /// its pid, so a SIGKILL can never hit a recycled process; the
    /// instant waitpid reports the reap (or answers ECHILD, proving the
    /// child already gone) the same number is free for the system to
    /// hand to an unrelated process. Every waitpid this guard performs
    /// therefore records the reap BEFORE any assertion can panic — the
    /// invariant is `!reaped` implies the pid is unrecyclable.
    #[cfg(target_os = "macos")]
    struct WaitingChild {
        pid: libc::pid_t,
        lifeline_write: i32,
        signal_read: i32,
        reaped: bool,
    }

    #[cfg(target_os = "macos")]
    impl WaitingChild {
        /// The one report byte the child writes after `prepare`, before
        /// it parks on the lifeline. EOF instead of a byte means the
        /// child died before reporting — the assertion fails the parent
        /// loudly instead of ever waiting on the child's success.
        fn handshake(&mut self) -> u8 {
            assert!(self.signal_read >= 0, "the handshake is read once");
            let mut byte = [0u8; 1];
            let read =
                unsafe { libc::read(self.signal_read, byte.as_mut_ptr() as *mut libc::c_void, 1) };
            let fd = std::mem::replace(&mut self.signal_read, -1);
            assert_eq!(unsafe { libc::close(fd) }, 0, "close signal read end");
            assert_eq!(read, 1, "the child reports before it waits");
            byte[0]
        }

        /// A non-blocking proof the child is still parked inside its
        /// waiting window — combined with the handshake (which already
        /// places it past `prepare`) this pins down that the child
        /// holds whatever it locked or inherited while the parent
        /// probes. WNOHANG reaps a dead child as a side effect, so the
        /// four outcomes are handled distinctly: `0` is the liveness
        /// proof; this pid means the probe itself just reaped the child
        /// — `reaped` is recorded BEFORE the failure panics, or the
        /// drop would SIGKILL a pid the system is free to recycle; an
        /// EINTR is neither life nor death evidence and is retried; and
        /// ECHILD proves the child already reaped elsewhere, which is
        /// recorded the same way before the failure.
        fn assert_waiting(&mut self) {
            let mut status = 0i32;
            let rc = loop {
                let rc = unsafe { libc::waitpid(self.pid, &mut status, libc::WNOHANG) };
                if rc >= 0 {
                    break rc;
                }
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                if error.raw_os_error() == Some(libc::ECHILD) {
                    self.reaped = true;
                }
                panic!("probing the waiting child failed: {error}");
            };
            if rc == self.pid {
                self.reaped = true;
                panic!("the child exited inside its waiting window (status {status:#x})");
            }
            assert_eq!(
                rc, 0,
                "the child must be alive in its waiting window (rc {rc}, status {status:#x})"
            );
        }

        /// The checked end of the happy path: release the child through
        /// the lifeline EOF, then prove waitpid reaped exactly this pid
        /// and the child exited 0 — a child whose raw syscalls failed
        /// exits non-zero and fails the test here, never silently.
        fn finish(mut self) {
            self.close_lifeline();
            self.close_signal();
            let mut status = 0i32;
            let mut rc;
            loop {
                rc = unsafe { libc::waitpid(self.pid, &mut status, 0) };
                if rc >= 0 {
                    break;
                }
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                if error.raw_os_error() == Some(libc::ECHILD) {
                    // The child is already reaped (the probe may have
                    // collected it as a side effect): the reap is
                    // recorded BEFORE the panic, or the drop would
                    // SIGKILL a pid the system is free to recycle.
                    self.reaped = true;
                }
                panic!("waitpid of the waiting child failed: {error}");
            }
            self.reaped = true;
            assert_eq!(rc, self.pid, "waitpid reaps the waiting child itself");
            assert!(
                libc::WIFEXITED(status),
                "the child exits, not dies by signal (status {status:#x})"
            );
            assert_eq!(
                libc::WEXITSTATUS(status),
                0,
                "the child's raw syscalls all succeeded (status {status:#x})"
            );
        }

        fn close_lifeline(&mut self) {
            if self.lifeline_write >= 0 {
                let fd = std::mem::replace(&mut self.lifeline_write, -1);
                assert_eq!(unsafe { libc::close(fd) }, 0, "close lifeline write end");
            }
        }

        fn close_signal(&mut self) {
            if self.signal_read >= 0 {
                let fd = std::mem::replace(&mut self.signal_read, -1);
                assert_eq!(unsafe { libc::close(fd) }, 0, "close signal read end");
            }
        }
    }

    #[cfg(target_os = "macos")]
    impl Drop for WaitingChild {
        /// Panic-path cleanup — deliberately not a panic source itself:
        /// close results are unused (a failed lifeline close is covered
        /// by the SIGKILL right behind it) and a failed waitpid is
        /// ignored, because the alternative — panicking inside drop
        /// during an unwind — would abort the whole test binary and
        /// strand every OTHER running test instead. The happy path's
        /// syscall checking lives in `finish`.
        fn drop(&mut self) {
            if self.lifeline_write >= 0 {
                unsafe { libc::close(std::mem::replace(&mut self.lifeline_write, -1)) };
            }
            if self.signal_read >= 0 {
                unsafe { libc::close(std::mem::replace(&mut self.signal_read, -1)) };
            }
            if !self.reaped {
                // The lifeline EOF already released the child; the
                // SIGKILL is the belt-and-suspenders for the case the
                // close itself failed, and a no-op for a child already
                // exiting. Killing before waiting bounds the wait: the
                // child can never outlive this drop.
                unsafe { libc::kill(self.pid, libc::SIGKILL) };
                loop {
                    let mut status = 0i32;
                    let rc = unsafe { libc::waitpid(self.pid, &mut status, 0) };
                    if rc >= 0 {
                        break;
                    }
                    let error = std::io::Error::last_os_error();
                    if error.kind() != std::io::ErrorKind::Interrupted {
                        break;
                    }
                }
            }
        }
    }

    /// Post-fork child discipline for these tests: the parent process is
    /// multithreaded and the child inherits EVERY open descriptor —
    /// including pipes of tests running in parallel, whose writer ends
    /// would otherwise keep the child's own lifeline from ever ending
    /// and hang the suite. The child therefore strips all inherited
    /// descriptors except the three it actually uses, performs only raw
    /// syscalls — no allocation, no locks the fork could have frozen
    /// mid-use, no panics — and reports failures through its exit
    /// status (2: the report write failed, 3: the lifeline read failed)
    /// or a missing signal byte, so the parent fails loudly instead of
    /// hanging.
    ///
    /// The child waits on the lifeline pipe's read end — the parent
    /// closes its write end to release the child at EOF; the child
    /// reports one byte through the signal pipe after `prepare` (the
    /// byte's meaning is the test's own), then closes it. `prepare`
    /// runs INSIDE the child before the wait and must obey the same raw
    /// syscall discipline — failures are encoded in its report byte,
    /// never panicked. `preserve` is the one inherited descriptor the
    /// child keeps open besides the two pipe ends: the inherited lock
    /// fd of `drop_unlocks_despite_forked_inheritors`, or -1 when
    /// nothing must survive. All three survive the sweep under their
    /// original numbers — no dup2 remapping, so no number collision can
    /// overwrite one pipe end with another. Descriptor setup is
    /// fail-closed in reverse order of creation: when the second pipe
    /// fails the first pair is closed, when fork itself fails all four
    /// ends are closed before the panic.
    ///
    /// `prepare` must be a thin closure that OWNS nothing on the heap:
    /// the child consumes it, and dropping a heap capture (a CString,
    /// a PathBuf, a Box) inside the post-fork child would run the
    /// allocator with locks the fork may have frozen mid-use in another
    /// thread. Capture raw pointers or Copy data borrowed from the
    /// parent frame — the fork-shared memory keeps them valid — and let
    /// the parent own and drop every allocation.
    #[cfg(target_os = "macos")]
    unsafe fn fork_waiting_child(preserve: i32, prepare: impl FnOnce() -> u8) -> WaitingChild {
        let mut lifeline = [0i32; 2];
        let mut signal = [0i32; 2];
        if unsafe { libc::pipe(lifeline.as_mut_ptr()) } != 0 {
            panic!(
                "create the lifeline pipe: {}",
                std::io::Error::last_os_error()
            );
        }
        if unsafe { libc::pipe(signal.as_mut_ptr()) } != 0 {
            let error = std::io::Error::last_os_error();
            unsafe {
                libc::close(lifeline[0]);
                libc::close(lifeline[1]);
            }
            panic!("create the signal pipe: {error}");
        }
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            let error = std::io::Error::last_os_error();
            unsafe {
                libc::close(lifeline[0]);
                libc::close(lifeline[1]);
                libc::close(signal[0]);
                libc::close(signal[1]);
            }
            panic!("fork the waiting child: {error}");
        }
        if pid == 0 {
            // Child: every inherited descriptor goes away except the
            // lifeline read end, the signal write end and the one fd to
            // preserve — each kept under its own number, so no dup2
            // juggling can overwrite one pipe end with another. The
            // sweep IS the point: pipes and fixture files of tests
            // running in parallel are inherited at fork, and any
            // surviving writer end would keep the lifeline of THAT
            // other test from ever ending.
            unsafe {
                let top = libc::getdtablesize();
                for fd in 3..top {
                    if fd != lifeline[0] && fd != signal[1] && fd != preserve {
                        libc::close(fd);
                    }
                }
                let report = [prepare()];
                loop {
                    let written = libc::write(signal[1], report.as_ptr() as *const libc::c_void, 1);
                    if written == 1 {
                        break;
                    }
                    if written < 0 && errno() == libc::EINTR {
                        continue;
                    }
                    libc::_exit(2);
                }
                libc::close(signal[1]);
                let mut byte = [0u8; 1];
                loop {
                    let got = libc::read(lifeline[0], byte.as_mut_ptr() as *mut libc::c_void, 1);
                    if got == 0 {
                        libc::_exit(0);
                    }
                    if got < 0 && errno() != libc::EINTR {
                        libc::_exit(3);
                    }
                }
            }
        }
        // Parent: the ends only the child uses die here — keeping the
        // lifeline read end open in the parent would not break EOF
        // (only writers matter), but keeping the signal write end open
        // would hide a dead child behind the parent's own writer. close
        // of a valid fresh descriptor cannot fail on macOS, so nothing
        // is asserted here; the observable consequences of a leaked fd
        // are exactly what handshake/finish check downstream.
        unsafe {
            libc::close(lifeline[0]);
            libc::close(signal[1]);
        }
        WaitingChild {
            pid,
            lifeline_write: lifeline[1],
            signal_read: signal[0],
            reaped: false,
        }
    }

    /// macOS shares flock file descriptions across fork: a child forked
    /// while the parent holds the lock inherits a live reference, so the
    /// plain close-on-drop release would leave the description locked
    /// for as long as the child lives — and the parent's very next
    /// acquisition on the same file fails try_lock even on a single
    /// thread. WriteLock must instead bound the lock to the hold: after
    /// drop, a fresh acquisition succeeds even while the forked child
    /// still references the inherited description.
    #[cfg(target_os = "macos")]
    #[test]
    fn drop_unlocks_despite_forked_inheritors() {
        let root = std::env::temp_dir().join(format!("ruagent-wlock-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("write.lock");
        let mut child;
        {
            let held = WriteLock::acquire(&path).expect("the first acquisition succeeds");
            child = unsafe { fork_waiting_child(held.raw_fd(), || 0) };
            // The parent drops the guard here: explicit unlock, then close.
            drop(held);
        }
        // The child is alive and waiting before the probe: its prepare
        // is empty, so the first signal byte is the child having
        // finished its setup, and the WNOHANG assertion pins it inside
        // its waiting window — a hard guarantee it still references the
        // inherited description while the parent probes.
        assert_eq!(child.handshake(), 0, "the child set up");
        child.assert_waiting();
        // The child can only keep the file locked through its inherited
        // description reference if the drop failed to unlock — exactly
        // what this probe detects, with the child provably alive and
        // waiting on its lifeline. The probe is checked BEFORE finish:
        // a failing probe must panic through the guard's drop, which
        // releases and reaps the child — no assertion path can strand it.
        let reacquired = WriteLock::acquire(&path).expect(
            "the lock must end with the guard even though a forked child still references the inherited description",
        );
        child.finish();
        drop(reacquired);
        let _ = fs::remove_dir_all(&root);
    }

    /// A really held lock — the cross-process case the non-blocking
    /// acquisition exists for — still fails fast: a forked child opens
    /// and locks the file on its own, and the parent's acquisition
    /// reports WouldBlock while the child is alive.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_foreign_holder_still_contends() {
        let root = std::env::temp_dir().join(format!("ruagent-wlock-f-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("write.lock");
        // The child must lock the file BEFORE the parent probes: its
        // prepare opens and locks the file, then the signal byte — L
        // for locked, F for a failed acquisition — gates the parent's
        // own attempt. A child that dies before reporting closes the
        // pipe instead, which handshake reads as a loud failure, so
        // nothing here waits on the child's success.
        let c_path =
            std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).expect("no interior nul");
        // The CString is owned HERE in the parent frame and outlives
        // the child: the closure captures only the raw pointer, valid
        // in the child through the fork-shared memory. Moving the
        // CString itself into the closure would have the child free()
        // a heap allocation when it drops the consumed closure — inside
        // the post-fork child the allocator's locks may be frozen
        // mid-use by whichever thread the fork interrupted.
        let path_ptr = c_path.as_ptr();
        let mut child = unsafe {
            fork_waiting_child(-1, move || {
                let fd = libc::open(path_ptr, libc::O_RDWR | libc::O_CREAT, 0o600);
                if fd >= 0 && libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) == 0 {
                    b'L'
                } else {
                    b'F'
                }
            })
        };
        assert_eq!(child.handshake(), b'L', "the child holds the lock");
        child.assert_waiting();
        let contention = WriteLock::acquire(&path);
        // The classification is checked before the child is finished:
        // a regression here panics through the guard's drop, which
        // still releases and reaps the foreign holder.
        match &contention {
            Err(WriteLockError::TryLock(std::fs::TryLockError::WouldBlock)) => {}
            other => panic!(
                "a live foreign holder still fails the acquisition fast as WouldBlock, not {other:?}"
            ),
        }
        child.finish();
        drop(contention);
        let _ = fs::remove_dir_all(&root);
    }

    /// The probe must never let the guard SIGKILL a pid it no longer
    /// owns: when waitpid itself reaps the child (the exact audit
    /// scenario — the child died inside its waiting window), the probe
    /// panics AND the reap is already recorded, so the guard's drop
    /// skips the kill and the double wait entirely. Deterministic
    /// ordering: the parent releases the child, then waitid(WNOWAIT)
    /// BLOCKS until the child is a zombie — without reaping it — so the
    /// probe's own WNOHANG waitpid is provably the reaper, never racing
    /// the child's teardown.
    #[cfg(target_os = "macos")]
    #[test]
    fn probe_reaping_the_dead_child_records_the_reap_before_panicking() {
        let mut child = unsafe { fork_waiting_child(-1, || 0) };
        assert_eq!(child.handshake(), 0, "the child set up");
        let pid = child.pid;
        child.close_lifeline();
        // Block until the child exits, WITHOUT reaping it: the zombie
        // still owns the pid, so the probe's waitpid below is the one
        // and only reaper — the ordering this test pins down.
        loop {
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let rc = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if rc == 0 {
                break;
            }
            let error = std::io::Error::last_os_error();
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::Interrupted,
                "waitid of the exiting child failed: {error}"
            );
        }
        let probe =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| child.assert_waiting()));
        assert!(
            probe.is_err(),
            "a dead child in the waiting window fails the probe"
        );
        assert!(
            child.reaped,
            "the probe's own reap is recorded BEFORE its panic — the drop must never signal this pid"
        );
        drop(child);
        let mut status = 0i32;
        let rc = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        assert_eq!(rc, -1, "the child is fully reaped, no zombie leaked");
        assert_eq!(
            unsafe { errno() },
            libc::ECHILD,
            "the reap is complete: waitpid answers ECHILD"
        );
    }

    /// The ECHILD arm of the same recording discipline: whatever reaped
    /// the child outside the guard, a probe that finds ECHILD records
    /// the already-gone state BEFORE panicking, so the drop never
    /// signals a pid the system is free to recycle.
    #[cfg(target_os = "macos")]
    #[test]
    fn probe_after_an_external_reap_records_echild_before_panicking() {
        let mut child = unsafe { fork_waiting_child(-1, || 0) };
        assert_eq!(child.handshake(), 0, "the child set up");
        let pid = child.pid;
        child.close_lifeline();
        // Reap the child OUTSIDE the guard: the blocking waitpid
        // returns exactly when the child is collected, so the probe
        // below deterministically observes ECHILD.
        let mut status = 0i32;
        let rc = unsafe { libc::waitpid(pid, &mut status, 0) };
        assert_eq!(rc, pid, "the external reap collects the child itself");
        let probe =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| child.assert_waiting()));
        assert!(probe.is_err(), "an already-reaped child fails the probe");
        assert!(
            child.reaped,
            "ECHILD is already-gone proof: it is recorded BEFORE the panic"
        );
        drop(child);
    }

    /// The panic path of any test body must strand no child: an
    /// unwinding panic between the handshake and `finish` runs the
    /// guard's drop, which closes the lifeline, SIGKILLs the still
    /// owned pid and reaps — afterwards waitpid answers ECHILD, proving
    /// no zombie survived the failure.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_panicking_test_body_still_reaps_the_parked_child() {
        let pid_cell = std::cell::Cell::new(0 as libc::pid_t);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut child = unsafe { fork_waiting_child(-1, || 0) };
            assert_eq!(child.handshake(), 0, "the child set up");
            child.assert_waiting();
            pid_cell.set(child.pid);
            panic!("the simulated mid-test assertion failure");
        }));
        assert!(panicked.is_err(), "the simulated failure propagates");
        let pid = pid_cell.get();
        assert_ne!(pid, 0, "the probe ran before the panic");
        let mut status = 0i32;
        let rc = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        assert_eq!(rc, -1, "the drop reaped the child, no zombie leaked");
        assert_eq!(
            unsafe { errno() },
            libc::ECHILD,
            "the child is fully reaped after the unwinding drop"
        );
    }

    /// The acquire error is split at the open/try-lock boundary: a lock
    /// path that cannot be opened (a directory squats on it) is the
    /// operating system's own Open failure — never misreported as lock
    /// contention — while genuine contention on an openable file stays
    /// TryLock(WouldBlock). Portable: no fork, no unix assumptions, the
    /// same-process open description conflicts on every platform.
    #[test]
    fn acquisition_errors_split_open_from_try_lock() {
        let root = std::env::temp_dir().join(format!("ruagent-wlock-cls-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("write.lock");
        fs::create_dir(&path).expect("a directory squats on the lock path");
        let opened = WriteLock::acquire(&path);
        match &opened {
            Err(WriteLockError::Open(_)) => {}
            other => panic!("an unopenable lock path is the open failure, not {other:?}"),
        }
        fs::remove_dir(&path).unwrap();

        let held = WriteLock::acquire(&path).expect("the first acquisition succeeds");
        let second = WriteLock::acquire(&path);
        match &second {
            Err(WriteLockError::TryLock(std::fs::TryLockError::WouldBlock)) => {}
            other => panic!("contention is the try-lock failure, not {other:?}"),
        }
        drop(second);
        drop(held);
        drop(opened);
        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod publish_new_tests {
    use super::*;

    struct Dirs {
        root: PathBuf,
        temp: PathBuf,
        target_dir: PathBuf,
    }

    impl Drop for Dirs {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn dirs() -> Dirs {
        let root =
            std::env::temp_dir().join(format!("ruagent-publish-new-{}", uuid::Uuid::new_v4()));
        let temp = root.join("project");
        let target_dir = temp.join("sessions").join("s");
        fs::create_dir_all(&target_dir).unwrap();
        Dirs {
            root,
            temp,
            target_dir,
        }
    }

    /// Only the given temp directory ever holds the temp, and only while
    /// the call runs: the project directory is back to its one entry.
    fn temp_left(dirs: &Dirs) -> Vec<String> {
        fs::read_dir(&dirs.temp)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name != "sessions")
            .collect()
    }

    #[test]
    fn creates_a_missing_target_without_touching_its_directory() {
        let dirs = dirs();
        let target = dirs.target_dir.join("index.json");
        assert!(publish_new_in(&dirs.temp, &target, "first").unwrap());
        assert_eq!(fs::read_to_string(&target).unwrap(), "first");
        assert!(temp_left(&dirs).is_empty(), "{:?}", temp_left(&dirs));
        let names: Vec<_> = fs::read_dir(&dirs.target_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("index.json")]);
    }

    #[test]
    fn never_replaces_an_existing_target() {
        let dirs = dirs();
        let target = dirs.target_dir.join("index.json");
        fs::write(&target, "newer").unwrap();
        assert!(!publish_new_in(&dirs.temp, &target, "older").unwrap());
        assert_eq!(fs::read_to_string(&target).unwrap(), "newer");
        assert!(temp_left(&dirs).is_empty(), "{:?}", temp_left(&dirs));
    }

    #[test]
    fn a_vanished_target_directory_is_not_found_and_leaves_no_temp() {
        let dirs = dirs();
        let target = dirs.target_dir.join("gone").join("index.json");
        let error = publish_new_in(&dirs.temp, &target, "x").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(temp_left(&dirs).is_empty(), "{:?}", temp_left(&dirs));
    }

    /// `publish_bytes_in_place` writes raw bytes — including invalid
    /// UTF-8, which quarantine copies need — through a temp in the
    /// target's own directory: nothing but the target remains there, and
    /// an existing target is reported and never replaced.
    #[test]
    fn publish_bytes_in_place_writes_raw_bytes_without_leftovers() {
        let dirs = dirs();
        let target = dirs.target_dir.join("events.jsonl.torn-deadbeef");
        let bytes: Vec<u8> = vec![0xff, 0xfe, b'{', b'\'', 0x80];
        assert!(publish_bytes_in_place(&target, &bytes).unwrap());
        assert_eq!(fs::read(&target).unwrap(), bytes);
        let names: Vec<_> = fs::read_dir(&dirs.target_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            names,
            vec![std::ffi::OsString::from("events.jsonl.torn-deadbeef")],
            "no temp survives in the target directory"
        );
        assert!(
            !publish_bytes_in_place(&target, b"other").unwrap(),
            "an existing target is reported"
        );
        assert_eq!(
            fs::read(&target).unwrap(),
            bytes,
            "the existing target is never replaced"
        );
    }
}
