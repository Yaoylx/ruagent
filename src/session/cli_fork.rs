//! CLI fork of an unmanaged source session: `acquire` the source, reject
//! sources whose recovery is still pending, take the read-only fork
//! snapshot and publish the child. Daemon-hosted sessions fail at the
//! lock — there is no daemon routing here; the desktop forks those.
use crate::project::{ProjectIdentity, RuagentPaths};
use crate::session::{
    ForkTarget, ForkedSession, SessionStatus, save_metadata_for_cli, timestamp_for_cli,
};
use std::io;

pub(crate) fn fork_unmanaged(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    source_id: &str,
    title: Option<&str>,
    target: ForkTarget,
) -> io::Result<ForkedSession> {
    let (guard, recovery) = match crate::session::acquire(paths, project, source_id) {
        Ok(acquired) => acquired,
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            return Err(io::Error::new(
                error.kind(),
                format!("{error}; 在桌面上分叉，或先关闭会话"),
            ));
        }
        Err(error) => return Err(error),
    };
    let dir = paths.session_dir(project, source_id);
    let metadata = crate::session::load(paths, project, source_id)?;
    // Recovery bookkeeping comes BEFORE every refusal: a stale-Active
    // metadata whose token names the dead opening is updated to the
    // live guard's token while the lock is held, so `guard.stop()`
    // passes its token check and truncates the lock record — the
    // explicit stop never fails for a token mismatch and no live-PID
    // record is left behind. This is bookkeeping reconciliation only;
    // the refusal still happens (the recovery itself completes on the
    // first real open), after which the source opens normally.
    let reconciled = if metadata.status == SessionStatus::Active
        && metadata.lock_token.as_deref() != Some(guard.token())
    {
        let mut reconciled = metadata.clone();
        reconciled.lock_token = Some(guard.token().to_owned());
        reconciled.updated_at = timestamp_for_cli()?;
        save_metadata_for_cli(&dir, &reconciled)?;
        true
    } else {
        false
    };
    // Sources with pending recovery refuse: open the source once first.
    // The guard is explicitly stopped either way — a failed truncation
    // would surface here instead of being swallowed by Drop.
    if recovery.unclean() || recovery.torn_events_bytes > 0 || recovery.newline_appended {
        guard.stop()?;
        return Err(io::Error::other(format!(
            "source session {source_id} has unfinished recovery; open it once so recovery completes, then fork"
        )));
    }
    // A stale-Active metadata (the kernel refuses it in `fork_source`,
    // because forking could publish a child whose own first inspect then
    // reports an anomaly) is refused AFTER the reconciliation above.
    if metadata.status == SessionStatus::Active {
        guard.stop()?;
        let note = if reconciled {
            "; its stale state was reconciled"
        } else {
            ""
        };
        return Err(io::Error::other(format!(
            "source session {source_id} is still marked active{note} — open it once so its recovery completes, then fork"
        )));
    }
    let fork = crate::session::fork_source(paths, project, &guard, source_id, None, target)?;
    // The source guard is released as soon as the independent snapshot
    // exists — before the publish, which can spend real time in Git
    // worktree operations. The source is immutable for the whole fork;
    // nothing after the snapshot needs the lock.
    guard.stop()?;
    let forked = crate::session::fork_publish(paths, project, fork, title, target)?;
    Ok(forked)
}
