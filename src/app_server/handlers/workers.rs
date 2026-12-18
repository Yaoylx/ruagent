use super::host_error;
use crate::app_server::connection::{Connection, strip_task_detail, strip_task_summary};

use crate::app_server::convert;
use crate::app_server::server::Server;
use crate::host::SessionHost;
use crate::protocol::*;
use crate::worker::runtime::{WorkerAnswer as HostAnswer, WorkerControl as HostControl};
use crate::worker::task::WorkTaskRecord;
use std::sync::Arc;

fn host(connection: &Connection, session_id: &str) -> Result<SessionHost, RpcError> {
    Ok(connection.hosted_scoped(session_id)?.host.clone())
}

/// The ownership data the session-task rule needs, copied out under a
/// brief context lock — the guard lives only inside this function. All
/// task FILE reads happen afterwards, off-lock, through the returned
/// membership.
fn task_membership(
    host: &SessionHost,
) -> Result<crate::worker::membership::TaskMembership, RpcError> {
    let started = host.worker_task_ids();
    Ok(host
        .context()
        .lock()
        .map_err(|_| RpcError::kernel("context lock poisoned"))?
        .task_membership(started))
}

/// Direct single-record read: same ownership rules as the list
/// (id ∈ called ∪ started, then lineage/legacy intersection), but only
/// this task's file is read — `worker/get` no longer costs a read of
/// every task of the session. The read itself happens after the context
/// lock is released.
fn session_task(host: &SessionHost, task_id: &str) -> Result<WorkTaskRecord, RpcError> {
    task_membership(host)?
        .record(task_id)
        .map_err(RpcError::kernel)?
        .ok_or_else(|| {
            RpcError::invalid_params(format!("task {task_id} is not a task of this session"))
        })
}

/// The session's task records, read by id (never the whole task
/// directory): the tasks its lineage's messages called and the tasks this
/// host queued (`worker/run` makes no model call). A task started by
/// `worker/run` before the session was last opened is not included. Runs
/// on the blocking pool under a bulk-read permit: every id is read
/// through its own short-lived store, projected to a summary and
/// dropped, so complete records never accumulate across ids.
pub(crate) async fn list(
    connection: &Connection,
    params: SessionIdParams,
) -> Result<Vec<TaskSummary>, RpcError> {
    let host = host(connection, &params.session_id)?;
    let mut summaries = connection
        .server
        .bounded_read("worker list task", move || {
            // The membership snapshot is taken AFTER the permit: a queued
            // scan never works from data that grew stale while waiting.
            let membership = task_membership(&host)?;
            let mut summaries = Vec::new();
            membership
                .for_each_record(|record| summaries.push(convert::task_summary(&record)))
                .map_err(RpcError::kernel)?;
            // Stable sort over the same input order the old
            // implementation produced.
            summaries.sort_by_key(|summary| summary.created_at_ms);
            Ok(summaries)
        })
        .await?;
    if connection.is_remote() {
        for summary in &mut summaries {
            strip_task_summary(summary);
        }
    }
    Ok(summaries)
}

/// The scan of `worker/window`, the narrow production entry shared by
/// the RPC handler and offline tests. ONE pass either way: membership
/// and lineage are judged while each record is loaded and the complete
/// record is dropped before the next file opens — no record is ever
/// read twice and none accumulate. The scan input order is the
/// membership's candidate order (BTreeSet of ids), never the display
/// order: the ordering keys are the record's own fields, no shadow
/// copy.
///
/// `take: 0` is a pure id check: only the key and the id move forward,
/// no row is built at all. `take > 0` keeps the row (already final for
/// its audience — `convert::worker_row` applies the remote display
/// classification at materialization, there is no second strip pass)
/// and sorts by the row's own `createdAtMs`/`taskId` fields. Only the
/// leading `take` positions clone their id — one copy for `ids` next
/// to the copy inside the returned row; every later id moves into
/// `ids` unduplicated.
pub(crate) fn scan_window_rows(
    membership: &crate::worker::membership::TaskMembership,
    take: usize,
    remote: bool,
) -> Result<(Vec<String>, Vec<WorkerRow>), RpcError> {
    if take == 0 {
        let mut keys = Vec::new();
        membership
            .for_each_record(|record| keys.push((record.created_at_ms, record.task_id)))
            .map_err(RpcError::kernel)?;
        keys.sort_by(|(a_ms, a_id), (b_ms, b_id)| b_ms.cmp(a_ms).then_with(|| b_id.cmp(a_id)));
        let ids = keys.into_iter().map(|(_, task_id)| task_id).collect();
        return Ok((ids, Vec::new()));
    }
    let mut rows = Vec::new();
    membership
        .for_each_record(|record| rows.push(convert::worker_row(&record, remote)))
        .map_err(RpcError::kernel)?;
    rows.sort_by(|a, b| {
        b.created_at_ms
            .cmp(&a.created_at_ms)
            .then_with(|| b.task_id.cmp(&a.task_id))
    });
    let mut ids = Vec::with_capacity(rows.len());
    let mut taken = Vec::with_capacity(rows.len().min(take));
    for (index, row) in rows.into_iter().enumerate() {
        if index < take {
            ids.push(row.task_id.clone());
            taken.push(row);
        } else {
            ids.push(row.task_id);
        }
    }
    Ok((ids, taken))
}

/// The targeted batch of `worker/rows`, the narrow production entry
/// shared by the RPC handler and offline tests: exactly `worker/get`'s
/// membership rule (`TaskMembership::record`), one read per unique id,
/// the request order of first occurrences, non-members absent. A read
/// error fails the batch and is bound to the validated task id in
/// `data.taskId` — the id survives the remote error projection while
/// the local diagnostic (paths and all) never leaves the daemon.
pub(crate) fn targeted_rows(
    membership: &crate::worker::membership::TaskMembership,
    task_ids: &[String],
    remote: bool,
) -> Result<Vec<WorkerRow>, RpcError> {
    let mut rows = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for task_id in task_ids {
        // A repeated id neither reads nor answers twice; the request
        // order is the order of first occurrences.
        if !seen.insert(task_id.clone()) {
            continue;
        }
        let record = membership.record(task_id).map_err(|error| {
            RpcError::kernel(format!("task {task_id}: {error}")).with_task_id(task_id)
        })?;
        if let Some(record) = record {
            rows.push(convert::worker_row(&record, remote));
        }
    }
    Ok(rows)
}

pub(crate) async fn window(
    connection: &Connection,
    params: WorkerWindowParams,
) -> Result<WorkerWindowResult, RpcError> {
    if params.rows > 50 {
        return Err(RpcError::invalid_params("rows must be 0 to 50"));
    }
    let host = host(connection, &params.session_id)?;
    let take = params.rows as usize;
    let remote = connection.is_remote();
    let (ids, rows) = connection
        .server
        .bounded_read("worker window scan", move || {
            // The membership snapshot is taken AFTER the permit: a queued
            // scan never works from data that grew stale while waiting.
            scan_window_rows(&task_membership(&host)?, take, remote)
        })
        .await?;
    Ok(WorkerWindowResult { ids, rows })
}

pub(crate) async fn rows(
    connection: &Connection,
    params: WorkerRowsParams,
) -> Result<Vec<WorkerRow>, RpcError> {
    if params.task_ids.len() > 50 {
        return Err(RpcError::invalid_params("taskIds is limited to 50"));
    }
    let host = host(connection, &params.session_id)?;
    let remote = connection.is_remote();
    connection
        .server
        .bounded_read("worker rows read", move || {
            targeted_rows(&task_membership(&host)?, &params.task_ids, remote)
        })
        .await
}

/// The `worker/activity`-specific budget verdict: `None` defaults to
/// the page maximum; every wire-expressible integer (negative or
/// beyond i64::MAX alike) is either exact or yields the typed range
/// error with both bounds and the valid task id — the same shape the
/// pipeline's own in-range check produces, so the verdict is
/// identical however the value arrived.
pub(crate) fn activity_budget_bytes(
    budget: Option<crate::protocol::ActivityBudget>,
    task_id: &str,
) -> Result<u64, RpcError> {
    use crate::worker::lookback::derived::{FRAGMENT_LINE_BYTES, PAGE_MAX_BYTES};
    match budget {
        None => Ok(PAGE_MAX_BYTES as u64),
        Some(budget) => budget.as_u64().ok_or_else(|| {
            RpcError::invalid_params_typed(
                format!("maxBytes {budget} is outside [{FRAGMENT_LINE_BYTES}, {PAGE_MAX_BYTES}]"),
                Some((FRAGMENT_LINE_BYTES as u64, PAGE_MAX_BYTES as u64)),
            )
            .with_task_id(task_id)
        }),
    }
}

/// `worker/activity` (iphone-loading-design-20261203 §6): one backwards
/// page of the task's derived lookback generation. See
/// `activity_pipeline` for the shape — this handler is only the glue
/// binding it to the real host.
pub(crate) async fn activity(
    connection: &Connection,
    params: WorkerActivityParams,
) -> Result<WorkerActivityResult, RpcError> {
    let host = host(connection, &params.session_id)?;
    let registry = Arc::clone(&connection.server.activity);
    let project = host.project().clone();
    let task_id = params.task_id.clone();
    let before = params.before;
    // The signed/unsigned-exact budget conversion: anything wire-
    // expressible as an integer reaches this typed activity-specific
    // range verdict — negative values included, never the shapeless
    // deserialization failure of an unsigned type.
    let max_bytes = activity_budget_bytes(params.max_bytes, &task_id)?;
    // The host pieces the pipeline drives: the real membership source
    // (context lock taken inside the blocking closure, never on the
    // runtime worker), the real entry table and the real live-op
    // ticket admission.
    let membership_source = {
        let host = host.clone();
        move || task_membership(&host)
    };
    let entries = {
        let host = host.clone();
        let registry = Arc::clone(&registry);
        move |task: &str| host.lookback_entry(&registry, task)
    };
    let admit = {
        let host = host.clone();
        move || host.begin_live_op().map_err(host_error)
    };
    activity_pipeline(
        registry,
        project,
        entries,
        membership_source,
        admit,
        &task_id,
        before,
        max_bytes,
    )
    .await
}

/// The whole server-side pipeline of one `worker/activity` request,
/// driven exactly the same way by the RPC handler (real host pieces)
/// and by the offline tests (hostless pieces of the same shape):
///
/// 1. `maxBytes` validation before anything, typed bounds included.
/// 2. ONE blocking closure — holding its admission ticket from enqueue
///    to exit — that takes the membership snapshot INSIDE the pool
///    (the runtime thread never scans the context and never reads a
///    task file), decides membership before any source or cache IO,
///    claims the server-wide singleflight slot, and — for the leader —
///    runs the build and this request's own page.
/// 3. A follower waits for the leader's outcome on the async runtime
///    (`Notify`): no blocking-pool thread is ever parked on a
///    singleflight wait, so lookback can never starve cold reads.
/// 4. This request's own page is a second bounded blocking read with
///    its own ticket — admission spans the real IO, never the async
///    waiting around it.
///
/// `entries` supplies the host-side anchor admission
/// (`host.lookback_entry` in production, the same `anchor_entry`
/// mechanics hostless in tests); `admit` supplies one admission ticket
/// per blocking closure — production's live-op ticket, which keeps
/// `session/close` waiting for the real work itself.
pub(crate) async fn activity_pipeline<T>(
    registry: Arc<crate::worker::lookback::cache::ActivityRegistry>,
    project: crate::project::ProjectIdentity,
    entries: impl Fn(&str) -> Arc<crate::worker::lookback::cache::Entry> + Send + Sync + 'static,
    membership_source: impl FnOnce() -> Result<crate::worker::membership::TaskMembership, RpcError>
    + Send
    + 'static,
    admit: impl Fn() -> Result<T, RpcError> + Send + Sync + 'static,
    task_id: &str,
    before: Option<u64>,
    max_bytes: u64,
) -> Result<WorkerActivityResult, RpcError>
where
    T: Send + 'static,
{
    use crate::worker::lookback::derived::{FRAGMENT_LINE_BYTES, PAGE_MAX_BYTES};
    if !(FRAGMENT_LINE_BYTES as u64..=PAGE_MAX_BYTES as u64).contains(&max_bytes) {
        return Err(RpcError::invalid_params_typed(
            format!("maxBytes {max_bytes} is outside [{FRAGMENT_LINE_BYTES}, {PAGE_MAX_BYTES}]"),
            Some((FRAGMENT_LINE_BYTES as u64, PAGE_MAX_BYTES as u64)),
        )
        .with_task_id(task_id));
    }
    let entries = Arc::new(entries);
    let admit = Arc::new(admit);
    let ticket = admit()?;
    let task = task_id.to_owned();
    let first_task = task.clone();
    // The outcome of the first closure carries NO file descriptor out:
    // `Done` is already the pure wire shape because the leader/hit
    // page is converted inside the closure it was read in. Only a
    // follower decision escapes — and the admission ticket covering
    // its share of the outcome was already taken INSIDE the closure,
    // so the FD-bearing shared slot never survives unticketed in an
    // unconsumed future either.
    enum Stage1<T> {
        Done(WorkerActivityResult),
        NotMember,
        Failed(Arc<crate::worker::lookback::cache::LookbackError>),
        /// Declaration order is load-bearing: `shared` — which may
        /// already hold the FD-carrying outcome — drops BEFORE the
        /// ticket, so the file handle never outlives the count that
        /// `session/close` waits on, however the future is dropped.
        Follower {
            shared: Arc<crate::worker::lookback::cache::SharedBuild>,
            ticket: T,
        },
    }
    let first_entries = Arc::clone(&entries);
    let first_admit = Arc::clone(&admit);
    let first = tokio::task::spawn_blocking(move || {
        let _ticket = ticket;
        // The membership snapshot inside the blocking work: the context
        // lock is taken and released here, never on the runtime worker.
        let membership = membership_source()?;
        let anchor_task = first_task.clone();
        let outcome = crate::worker::lookback::cache::activity_first_pass(
            &registry,
            &project,
            &membership,
            &first_task,
            before,
            max_bytes,
            move || first_entries(&anchor_task),
        );
        use crate::worker::lookback::cache::FirstPass;
        Ok(match outcome {
            FirstPass::Done { built, page } => Stage1::Done(activity_wire(&built, page)),
            FirstPass::NotMember => Stage1::NotMember,
            FirstPass::Failed(error) => Stage1::Failed(error),
            FirstPass::Follower(shared) => {
                // The async lease of the wait is admitted HERE, inside
                // the closure that decided to follow: the shared slot
                // may already carry the finished (FD-holding) outcome,
                // so it must be counted from the moment it escapes.
                Stage1::Follower {
                    shared,
                    ticket: first_admit()?,
                }
            }
        })
    })
    .await
    .map_err(|error| RpcError::kernel(format!("activity: {error}")))?
    .map_err(|error: RpcError| error)?;

    // Declared BEFORE everything it protects — locals drop in reverse
    // declaration order, so this lease is always the LAST reference to
    // go: the count `session/close` waits on never falls to zero while
    // any FD-carrying reference it covers (the shared outcome, the
    // extracted build) still lives in this future — on completion, on
    // an error return, or on the future being dropped unconsumed.
    let mut lease_slot: Option<T> = None;
    let built = match first {
        Stage1::Done(result) => return Ok(result),
        Stage1::NotMember => {
            return Err(RpcError::invalid_params_typed(
                format!("task {task} is not a task of this session"),
                None,
            )
            .with_task_id(&task));
        }
        Stage1::Failed(error) => return Err(activity_error(&task, &error)),
        Stage1::Follower { shared, ticket } => {
            lease_slot = Some(ticket);
            #[cfg(test)]
            crate::worker::lookback::source::fire_test_effect("follower", &task);
            // The async wait parks no blocking-pool thread; the
            // leader's outcome IS this request's outcome.
            match shared.wait().await {
                Ok(built) => built,
                Err(error) => return Err(activity_error(&task, &error)),
            }
        }
    };
    let ticket = admit()?;
    let page_entry = entries(&task);
    let page_built = Arc::clone(&built);
    let page = tokio::task::spawn_blocking(move || {
        // Declared FIRST, so it drops LAST: locals drop in reverse
        // declaration order on return and unwind alike. The two
        // FD-carrying captures are moved OUT of the closure
        // environment into locals declared after the ticket, so the
        // environment itself no longer holds them when it is dropped:
        // entry and generation are released strictly before the
        // ticket on completion AND on unwind. The admission count
        // `session/close` waits on therefore never reaches zero while
        // the FD-carrying entry and generation of this very page are
        // still alive — including the abandon window where the
        // frontend future was dropped but this queued closure still
        // runs to completion.
        let _ticket = ticket;
        let page_entry = page_entry;
        let page_built = page_built;
        crate::worker::lookback::cache::paginate_guarded(
            &page_entry,
            &page_built,
            before,
            max_bytes,
        )
    })
    .await
    .map_err(|error| RpcError::kernel(format!("activity page: {error}")))?
    .map_err(|error| activity_error(&task, &error))?;
    Ok(activity_wire(&built, page))
}

/// The wire projection of one page: byte-exact raw lines, positions,
/// and the shared build facts.
fn activity_wire(
    built: &crate::worker::lookback::cache::Built,
    page: crate::worker::lookback::derived::Page,
) -> WorkerActivityResult {
    let step = &built.step;
    WorkerActivityResult {
        lines: page
            .lines
            .into_iter()
            .map(|line| WorkerActivityLine {
                position: line.offset,
                // Every fragment line is JSON plus a newline terminator:
                // valid UTF-8 by construction, so the lossless conversion
                // is exact, never a replacement.
                raw: String::from_utf8_lossy(&line.raw).into_owned(),
            })
            .collect(),
        b: page.b,
        e: page.e,
        end: page.end,
        derived: built.generation.uuid().to_owned(),
        read_through: step.read_through_ms,
        complete: step.complete,
        source_missing: step.source_missing,
        never_started: step.never_started,
        source_len: step.source_len,
        trailing_partial: step.trailing_partial,
        events_truncated: step.events_truncated,
        source_gap: step.source_gap.map(|gap| match gap {
            crate::worker::lookback::source::SourceGap::SkippedLines => {
                WorkerSourceGap::SkippedLines
            }
            crate::worker::lookback::source::SourceGap::StoppedSaving => {
                WorkerSourceGap::StoppedSaving
            }
        }),
    }
}

/// The error mapping of `worker/activity`: budget and `before`
/// violations are typed parameter errors; everything else is a kernel
/// diagnostic whose local detail (positions, record facts) the remote
/// projection re-templates before anything leaves the daemon.
fn activity_error(
    task_id: &str,
    error: &crate::worker::lookback::cache::LookbackError,
) -> RpcError {
    use crate::worker::lookback::cache::LookbackError;
    use crate::worker::lookback::derived::PageError;
    match error {
        LookbackError::Page(PageError::BudgetOutOfRange { .. })
        | LookbackError::Page(PageError::BeforeNotALineStart { .. }) => {
            RpcError::invalid_params_typed(error.to_string(), None).with_task_id(task_id)
        }
        other => RpcError::kernel(other.to_string()).with_task_id(task_id),
    }
}

pub(crate) fn get(
    connection: &Connection,
    params: WorkerTaskParams,
) -> Result<TaskDetail, RpcError> {
    let host = host(connection, &params.session_id)?;
    let mut detail =
        convert::task_detail(&session_task(&host, &params.task_id)?).map_err(RpcError::kernel)?;
    if connection.is_remote() {
        strip_task_detail(&mut detail);
    }
    Ok(detail)
}

/// The terminal's `/worker run`, in the session's working directory.
pub(crate) fn run(
    connection: &Connection,
    params: WorkerRunParams,
) -> Result<ControlSent, RpcError> {
    let host = host(connection, &params.session_id)?;
    let runner = host.runner().clone();
    let cwd = host.cwd().to_path_buf();
    let WorkerRunParams {
        profile,
        task_id,
        prompt,
        ..
    } = params;
    // The task id is normalized ONCE, here at the protocol entry: the
    // work_agent tool trims its arguments, so a padded id reaches the
    // SAME worker — and the notification op↔task association must use
    // the same canonical spelling or dedupe/tracking keys diverge
    // (Codex errata round 4: `" task "` must produce exactly one
    // terminal notice). Registration, execution and the reply all use
    // the canonical form.
    let task_id = task_id.trim().to_owned();
    let hook_task = task_id.clone();
    let result_task = task_id.clone();
    // The delivery result of THIS run is a user-facing terminal state
    // (plan stop-notifications): the op ↔ task association must be in
    // place BEFORE `AdminStarted` publishes — the classifier reads the
    // ordered event stream, and the started event is inside `run_admin_op`.
    // The hook runs after the claim, before the publish, so no ordering
    // hole exists. Mid-turn sub-workers never register here: exempt.
    let center = connection.server.notify_center();
    let session_id_owned = host.session_id().to_owned();
    host.run_admin_op_hooked(
        "Starting selected worker",
        move |op_id| {
            if let Some(center) = &center {
                center
                    .notifier
                    .register_worker_run(&session_id_owned, op_id, &hook_task);
            }
        },
        async move { crate::host::run_worker(runner, &cwd, &profile, &task_id, &prompt).await },
    )
    .map_err(host_error)?;
    Ok(ControlSent {
        task_id: result_task,
    })
}

/// Sends a control to the worker at `address`, checking the address first
/// so a stale one gets its own error code.
fn send_control(
    host: &SessionHost,
    address: &WorkerAddress,
    control: HostControl,
) -> Result<ControlSent, RpcError> {
    // Live ticket held until `runtime.send` returns (plan §9.3 `gate_send`).
    let _ticket = host.begin_live_op().map_err(host_error)?;
    let runtime = host.worker_runtime();
    let active = runtime
        .active()
        .into_iter()
        .find(|active| active.task_id == address.task_id)
        .ok_or_else(|| {
            RpcError::server(
                ErrorCode::WorkerNotActive,
                format!("worker {} has no active control channel", address.task_id),
            )
        })?;
    if active.generation.to_string() != address.generation {
        return Err(RpcError::server(
            ErrorCode::WorkerGenerationChanged,
            format!(
                "the active worker is {} generation {}; refresh before sending",
                active.task_id, active.generation
            ),
        ));
    }
    runtime.send(&active, control).map_err(RpcError::kernel)?;
    Ok(ControlSent {
        task_id: active.task_id,
    })
}

pub(crate) fn control(
    connection: &Connection,
    params: WorkerControlParams,
) -> Result<ControlSent, RpcError> {
    let host = host(connection, &params.session_id)?;
    let text = || {
        params
            .text
            .clone()
            .filter(|text| !text.is_empty())
            .ok_or_else(|| RpcError::invalid_params("steer and followUp require text"))
    };
    let control = match params.kind {
        // An explicit cancel from a user-operable entry (the desktop
        // TaskDetail cancel button or a remote /worker cancel) IS a
        // manual stop: stamp the cause so the terminal can carry the
        // invocation-scoped evidence the notification rule needs.
        WorkerControlKind::Cancel => HostControl::Cancel {
            cause: Some(crate::stop_gate::StopCause::ManualStop),
        },
        WorkerControlKind::Steer => HostControl::Steer(text()?),
        WorkerControlKind::FollowUp => HostControl::FollowUp(text()?),
    };
    send_control(&host, &params.address, control)
}

/// Delivers an answer; `worker/inputResolved` reports whether the question
/// was resolved.
pub(crate) fn answer(
    connection: &Connection,
    params: WorkerAnswerParams,
) -> Result<ControlSent, RpcError> {
    let host = host(connection, &params.session_id)?;
    let answer = match params.answer {
        WorkerAnswer::Selected { option_id } => HostAnswer::Selected { option_id },
        WorkerAnswer::Text { value } => HostAnswer::Text { value },
        WorkerAnswer::Cancelled => HostAnswer::Cancelled,
    };
    send_control(
        &host,
        &params.address,
        HostControl::Answer {
            request_id: params.request_id,
            answer,
        },
    )
}

/// The terminal's `/worker recover` for a task this session ran with a
/// resumable worker backend.
pub(crate) fn recover(
    connection: &Connection,
    params: WorkerTaskParams,
) -> Result<TaskDetail, RpcError> {
    let host = host(connection, &params.session_id)?;
    // Live ticket: `recover` is a synchronous dispatch; close waits for
    // it (plan §9.3 `gate_send`).
    let _ticket = host.begin_live_op().map_err(host_error)?;
    session_task(&host, &params.task_id)?;
    // The wire method re-reads the record through the validating store
    // load — exactly what `worker/get` renders (v8), so both methods
    // answer the one honest TaskDetail.
    let _ = host
        .runner()
        .recover(&params.task_id)
        .map_err(RpcError::kernel)?;
    let record = session_task(&host, &params.task_id)?;
    convert::task_detail(&record).map_err(RpcError::kernel)
}

/// The project's shared plan directory (`files/`), found through its
/// sessions; no project directory is created. The directory itself must
/// be a real directory: a symlink in its place is refused so a remote
/// reader can never be redirected outside the project's files (iphone-
/// chat-mac-parity-1126 errata §4).
fn plans_dir(server: &Server, project_key: &str) -> Result<std::path::PathBuf, RpcError> {
    // Remote access resolves through the daemon's imported project
    // identity (grants) first: no per-RPC enumeration of the session
    // catalog. The catalog remains the fallback for projects the daemon
    // does not know yet (local use, pre-import).
    let project = if let Some(daemon) = server.daemon() {
        if let Some(identity) = daemon.project_by_key(project_key) {
            identity
        } else {
            project_by_key(server, project_key)?
        }
    } else {
        project_by_key(server, project_key)?
    };
    let (project, _) = (project, ());
    let dir = server.paths.files_dir(&project);
    match std::fs::symlink_metadata(&dir) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(RpcError::server(
                ErrorCode::InvalidPath,
                "the plan directory is a symbolic link",
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(RpcError::kernel(error)),
    }
    Ok(dir)
}

/// A regular file directly in `dir`; symbolic links are refused.
fn regular_file(path: &std::path::Path) -> Result<Option<std::fs::Metadata>, RpcError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => Ok(Some(metadata)),
        Ok(_) => Ok(None),
        Err(error) => Err(RpcError::kernel(error)),
    }
}

fn modified_ms(metadata: &std::fs::Metadata) -> Result<u64, RpcError> {
    let modified = metadata.modified().map_err(RpcError::kernel)?;
    let elapsed = modified
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(RpcError::kernel)?;
    Ok(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
}

pub(crate) fn plans_list(
    connection: &Connection,
    params: PlansListParams,
) -> Result<Vec<PlanFile>, RpcError> {
    // Remote devices reach only granted projects (iphone-chat-mac-
    // parity-1126 errata §4): without this check a remote client could
    // list the plan directory of any project the daemon knows.
    connection.require_project(&params.project_key)?;
    let server = &connection.server;
    let dir = plans_dir(server, &params.project_key)?;
    // Enumeration and reads are bound to one verified directory HANDLE
    // (errata §5): opening it with O_NOFOLLOW|O_DIRECTORY pins the
    // directory itself, so replacing the parent or the dir mid-listing
    // can never redirect the listing at another location.
    let handle = match PlanDirHandle::open(&dir) {
        Ok(handle) => handle,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(RpcError::kernel(error)),
    };
    // The remote listing is capped; the local terminal/desktop listing
    // keeps its original unbounded behavior (errata §5: 保持Mac本地原有
    // 读取范围不受新增远端大小限制).
    const PLAN_LIST_LIMIT: usize = 512;
    const PLAN_LIST_BYTES: u64 = 64 * 1024 * 1024;
    let remote = connection.is_remote();
    let mut files = Vec::new();
    let mut total_bytes: u64 = 0;
    for entry in handle.entries().map_err(RpcError::kernel)? {
        let name = entry
            .into_string()
            .map_err(|name| RpcError::kernel(format!("plan file name {name:?} is not UTF-8")))?;
        // fstatat with AT_SYMLINK_NOFOLLOW against the pinned fd: a
        // symlink entry yields its own type and is skipped — never
        // followed, never opened.
        let Some(metadata) = handle.stat(&name).map_err(RpcError::kernel)? else {
            continue;
        };
        if remote {
            total_bytes += metadata.len();
            if files.len() + 1 > PLAN_LIST_LIMIT || total_bytes > PLAN_LIST_BYTES {
                // Bounded enumeration stops HERE (errata §5): not a full
                // collect followed by a size sum over everything.
                return Err(RpcError::server(
                    ErrorCode::LimitExceeded,
                    format!(
                        "the plan directory exceeds the remote list limit ({} files or {} bytes)",
                        PLAN_LIST_LIMIT, PLAN_LIST_BYTES
                    ),
                ));
            }
        }
        // Milliseconds from the raw stat; a negative mtime (pre-1970)
        // saturates to 0 rather than erroring the whole listing.
        let modified = metadata
            .mtime_sec
            .saturating_mul(1000)
            .saturating_add(metadata.mtime_nsec / 1_000_000)
            .max(0) as u64;
        files.push(PlanFile {
            name,
            bytes: metadata.len(),
            modified_ms: modified,
        });
    }
    files.sort_by(|a, b| b.modified_ms.cmp(&a.modified_ms));
    Ok(files)
}

/// A pinned handle to the plan directory: opened with O_NOFOLLOW +
/// O_DIRECTORY, every later operation is *at*-relative to its fd, so
/// renaming/replacing the directory or its parents mid-operation can
/// never redirect reads outside the verified directory (errata §5).
struct PlanDirHandle {
    fd: std::os::unix::io::RawFd,
}

#[cfg(target_os = "macos")]
unsafe fn errno_get() -> i32 {
    *libc::__error()
}
#[cfg(target_os = "macos")]
unsafe fn errno_set(value: i32) {
    *libc::__error() = value;
}
#[cfg(not(target_os = "macos"))]
unsafe fn errno_get() -> i32 {
    *libc::__errno_location()
}
#[cfg(not(target_os = "macos"))]
unsafe fn errno_set(value: i32) {
    *libc::__errno_location() = value;
}

impl PlanDirHandle {
    fn open(path: &std::path::Path) -> std::io::Result<PlanDirHandle> {
        use std::os::unix::ffi::OsStrExt;
        let mut bytes = path.as_os_str().as_bytes().to_vec();
        bytes.push(0);
        let fd = unsafe {
            libc::open(
                bytes.as_ptr() as *const libc::c_char,
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(PlanDirHandle { fd })
    }

    /// Enumerate entry names through fdopendir on a DUPLICATE fd: the
    /// handle owns its fd, the DIR owns the duplicate, so a premature
    /// close can't corrupt either side. Enumeration is therefore bound
    /// to the verified directory itself.
    fn entries(&self) -> std::io::Result<Vec<std::ffi::OsString>> {
        use std::os::unix::ffi::OsStringExt;
        let dup = unsafe { libc::dup(self.fd) };
        if dup < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let dir = unsafe { libc::fdopendir(dup) };
        if dir.is_null() {
            let error = std::io::Error::last_os_error();
            unsafe { libc::close(dup) };
            return Err(error);
        }
        let mut names = Vec::new();
        loop {
            // errno must be cleared before readdir: a null return with
            // errno 0 is end-of-stream, with errno set an error.
            unsafe { errno_set(0) };
            let entry = unsafe { libc::readdir(dir) };
            if entry.is_null() {
                let errno = unsafe { errno_get() };
                unsafe { libc::closedir(dir) };
                if errno != 0 {
                    return Err(std::io::Error::from_raw_os_error(errno));
                }
                return Ok(names);
            }
            let cname = unsafe { &(*entry).d_name };
            let len = cname
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(cname.len());
            let bytes: Vec<u8> = cname[..len].iter().map(|byte| *byte as u8).collect();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            names.push(std::ffi::OsString::from_vec(bytes));
        }
    }

    /// fstatat(AT_SYMLINK_NOFOLLOW) against the pinned fd. `None` for
    /// anything that is not a plain regular file — symlinks are never
    /// followed.
    fn stat(&self, name: &str) -> std::io::Result<Option<StatMetadata>> {
        let mut bytes = name.as_bytes().to_vec();
        bytes.push(0);
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::fstatat(
                self.fd,
                bytes.as_ptr() as *const libc::c_char,
                &mut stat,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if result < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(error);
        }
        if (stat.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Ok(None);
        }
        Ok(Some(StatMetadata {
            len: stat.st_size as u64,
            mtime_sec: stat.st_mtime,
            mtime_nsec: stat.st_mtime_nsec,
        }))
    }

    /// openat(O_NOFOLLOW | O_NONBLOCK) relative to the pinned fd. The
    /// NONBLOCK flag keeps a mis-typed node (FIFO) from blocking the
    /// open; the post-open regular-file check rejects it immediately,
    /// and reading a regular file is never affected by the flag.
    fn open_file(&self, name: &str) -> std::io::Result<std::fs::File> {
        use std::os::unix::io::FromRawFd;
        let mut bytes = name.as_bytes().to_vec();
        bytes.push(0);
        let fd = unsafe {
            libc::openat(
                self.fd,
                bytes.as_ptr() as *const libc::c_char,
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { std::fs::File::from_raw_fd(fd) })
    }
}

impl Drop for PlanDirHandle {
    fn drop(&mut self) {
        unsafe { libc::close(self.fd) };
    }
}

/// The two metadata fields the plan listing uses, taken from the raw
/// fstatat result (std::fs::Metadata has no public constructor).
struct StatMetadata {
    len: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
}

impl StatMetadata {
    fn len(&self) -> u64 {
        self.len
    }
}

/// Remote reads are capped at 2 MiB; the local desktop/terminal read
/// range is unchanged (errata §5).
const PLAN_READ_LIMIT: u64 = 2 * 1024 * 1024;

pub(crate) fn plans_read(
    connection: &Connection,
    params: PlansReadParams,
) -> Result<PlanText, RpcError> {
    connection.require_project(&params.project_key)?;
    let server = &connection.server;
    let name = params.name;
    let mut components = std::path::Path::new(&name).components();
    let plain = matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(_)), None)
    );
    if !plain || name.contains('/') || name.contains('\\') {
        return Err(RpcError::server(
            ErrorCode::InvalidPath,
            format!("{name:?} is not a file name in the plan directory"),
        ));
    }
    let dir = plans_dir(server, &params.project_key)?;
    // Same pinned handle as the listing: the path between the verified
    // directory and the file can never be swapped underneath us.
    let handle = PlanDirHandle::open(&dir).map_err(RpcError::kernel)?;
    let mut file = match handle.open_file(&name) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(RpcError::server(
                ErrorCode::InvalidPath,
                format!("{name:?} is not a regular file"),
            ));
        }
        Err(error) => {
            return Err(RpcError::server(
                ErrorCode::InvalidPath,
                format!("{name:?} cannot be opened as a regular file: {error}"),
            ));
        }
    };
    let metadata = file.metadata().map_err(RpcError::kernel)?;
    if !metadata.file_type().is_file() {
        return Err(RpcError::server(
            ErrorCode::InvalidPath,
            format!("{name:?} is not a regular file"),
        ));
    }
    let remote = connection.is_remote();
    // The byte caps apply to REMOTE reads only; the local desktop and
    // terminal keep their original read range (errata §5).
    if remote && metadata.len() > PLAN_READ_LIMIT {
        return Err(RpcError::server(
            ErrorCode::LimitExceeded,
            format!(
                "{name:?} is {} bytes, over the remote plan read limit",
                metadata.len()
            ),
        ));
    }
    use std::io::Read;
    let mut bytes = Vec::new();
    if remote {
        file.take(PLAN_READ_LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(RpcError::kernel)?;
        if bytes.len() as u64 > PLAN_READ_LIMIT {
            return Err(RpcError::server(
                ErrorCode::LimitExceeded,
                format!("{name:?} grew past the remote plan read limit while reading"),
            ));
        }
    } else {
        file.read_to_end(&mut bytes).map_err(RpcError::kernel)?;
    }
    let text = String::from_utf8(bytes)
        .map_err(|error| RpcError::kernel(format!("{name:?} is not UTF-8: {error}")))?;
    Ok(PlanText { name, text })
}

/// The `backend` tag of a profile in config.toml.
fn backend_name(profile: &crate::config::workers::WorkerProfile) -> &'static str {
    use crate::config::workers::WorkerProfile;
    match profile {
        WorkerProfile::Grok { .. } => "grok",
        WorkerProfile::GenericAgent { .. } => "generic_agent",
        WorkerProfile::Pi { .. } => "pi",
        WorkerProfile::ClaudeCode { .. } => "claude_code",
        WorkerProfile::Codex { .. } => "codex",
        WorkerProfile::Antigravity { .. } => "antigravity",
    }
}

/// The configuration a session of `cwd`'s project would load, like
/// `ruagent config`; a load failure is the result's `error`.
pub(crate) async fn kernel_config(
    server: &Server,
    params: KernelConfigParams,
) -> Result<KernelConfig, RpcError> {
    let requested = std::path::Path::new(&params.cwd);
    if !requested.is_absolute() || !requested.is_dir() {
        return Err(RpcError::server(
            ErrorCode::InvalidPath,
            format!("{} is not an absolute directory", params.cwd),
        ));
    }
    let project = crate::project::ProjectIdentity::discover(requested)
        .await
        .map_err(|error| RpcError::kernel(format!("[project discovery] {error}")))?;
    let global = server.paths.root().join("config.toml");
    let project_config = project.root.join(".ruagent/config.toml");
    let (effective, error) = match server.configure(&project) {
        Ok(configured) => {
            let config = configured.config;
            let worker_profiles = config
                .workers
                .profiles
                .iter()
                .map(|(name, profile)| WorkerProfileSummary {
                    name: name.clone(),
                    backend: backend_name(profile).to_owned(),
                })
                .collect();
            let effective = EffectiveConfig {
                sources: config.sources,
                model: config.model_selection,
                models: super::turns::model_options(&config.registry, &configured.identity)?,
                default_worker: config.workers.default_profile,
                worker_profiles,
                model_request_timeout_secs: config.model_request_timeout.as_secs(),
                worker_run_timeout_secs: config.worker_run_timeout.as_secs(),
                max_agent_steps: config.max_agent_steps as u64,
                trace_file: config.trace_file_path.unwrap_or_else(|| {
                    "未配置：按会话写入 sessions/<session-id>/trace.jsonl".to_owned()
                }),
            };
            (Some(effective), None)
        }
        Err(error) => (None, Some(error.message)),
    };
    Ok(KernelConfig {
        home: server.paths.root().to_string_lossy().into_owned(),
        global_config_path: global.to_string_lossy().into_owned(),
        project_config_path: project_config.to_string_lossy().into_owned(),
        project_key: project.key,
        project_root: project.root.to_string_lossy().into_owned(),
        project_display_name: project.display_name,
        effective,
        error,
    })
}

/// For the desktop's quit confirmation: what would be interrupted.
/// Hosted sessions a caller may observe: remote devices only see granted
/// projects; `Starting` sessions are invisible everywhere (plan §8.3).
pub(crate) fn kernel_status(connection: &Connection) -> Result<Vec<KernelSessionStatus>, RpcError> {
    let grants = connection.granted_projects();
    Ok(connection
        .server
        .all_visible()
        .into_iter()
        .filter(|hosted| {
            grants
                .as_ref()
                .is_none_or(|grants| grants.contains(&hosted.host.project().key))
        })
        .map(|hosted| KernelSessionStatus {
            session_id: hosted.host.session_id().to_owned(),
            project_key: hosted.host.project().key.clone(),
            daemon_managed: hosted.dream,
            turn_running: hosted.host.turn_running(),
            active_workers: hosted
                .host
                .worker_runtime()
                .active()
                .into_iter()
                .map(|address| address.task_id)
                .collect(),
            pending_questions: hosted.host.pending_questions() as u32,
        })
        .collect())
}

/// `worker/manage` (Local-only, plan §10.3): the TUI's `/worker
/// inspect|config|command|import` as a `claim_admin` operation so it can be
/// stopped with `turn/stop{adminOpId}` and waited on by `session/close`.
pub(crate) fn manage(
    connection: &Connection,
    params: WorkerManageParams,
) -> Result<AdminStartedResult, RpcError> {
    let host = host(connection, &params.session_id)?;
    let runner = host.runner().clone();
    let host_cwd = host.cwd().to_path_buf();
    type Op = std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send>>;
    let (label, operation): (&str, Op) = match params.op {
        WorkerManageOp::Inspect { task_id } => (
            "Opening native Pi session control",
            Box::pin(pi_manage(
                runner.clone(),
                task_id,
                crate::worker::backend::pi::PiOperation::Inspect,
            )),
        ),
        WorkerManageOp::Configure {
            task_id,
            config_id,
            value,
        } => (
            "Opening native Pi session control",
            Box::pin(pi_manage(
                runner.clone(),
                task_id,
                crate::worker::backend::pi::PiOperation::Configure { config_id, value },
            )),
        ),
        WorkerManageOp::Command { task_id, command } => (
            "Opening native Pi session control",
            Box::pin(pi_manage(
                runner.clone(),
                task_id,
                crate::worker::backend::pi::PiOperation::Command { command },
            )),
        ),
        WorkerManageOp::Import {
            profile,
            external_session_id,
            cwd,
        } => {
            let cwd = cwd.map(std::path::PathBuf::from).unwrap_or(host_cwd);
            (
                "Importing native Pi session",
                Box::pin(pi_import(runner.clone(), profile, external_session_id, cwd)),
            )
        }
    };
    let op_id = host.run_admin_op(label, operation).map_err(host_error)?;
    Ok(AdminStartedResult { admin_op_id: op_id })
}

fn pi_manage(
    runner: std::sync::Arc<crate::tool::WorkAgentRunner>,
    task_id: String,
    operation: crate::worker::backend::pi::PiOperation,
) -> impl std::future::Future<Output = Result<String, String>> + Send + 'static {
    async move {
        runner
            .manage_pi(&task_id, operation)
            .await
            .map_err(|error| error.to_string())
    }
}

fn pi_import(
    runner: std::sync::Arc<crate::tool::WorkAgentRunner>,
    profile: String,
    external_session_id: String,
    cwd: std::path::PathBuf,
) -> impl std::future::Future<Output = Result<String, String>> + Send + 'static {
    async move {
        runner
            .import_pi(&profile, &external_session_id, &cwd)
            .await
            .map_err(|error| error.to_string())
    }
}

/// `project/config` (plan §4.1): the remote-safe model view of a project —
/// models and the default worker, never local paths.
pub(crate) fn project_config(
    connection: &Connection,
    params: ProjectConfigParams,
) -> Result<RemoteProjectConfig, RpcError> {
    connection.require_project(&params.project_key)?;
    let server = &connection.server;
    let project = project_by_key(server, &params.project_key)?;
    match server.configure(&project) {
        Ok(configured) => Ok(RemoteProjectConfig {
            project_key: params.project_key,
            display_name: project.display_name,
            models: super::turns::model_options(&configured.config.registry, &configured.identity)?,
            default_worker: configured.config.workers.default_profile,
            error: None,
        }),
        Err(error) => Ok(RemoteProjectConfig {
            project_key: params.project_key,
            display_name: project.display_name,
            models: Vec::new(),
            default_worker: None,
            error: Some(error.message),
        }),
    }
}

/// Resolves a project key to its identity: the session catalog first, then
/// the daemon's imported projects (a grant can exist before any session).
pub(crate) fn project_by_key(
    server: &Server,
    project_key: &str,
) -> Result<crate::project::ProjectIdentity, RpcError> {
    if let Some((project, _)) = crate::session::read_sessions(&server.paths, Some(project_key))
        .map_err(RpcError::kernel)?
        .into_iter()
        .next()
    {
        return Ok(project);
    }
    if let Some(daemon) = server.daemon()
        && let Some(identity) = daemon.project_by_key(project_key)
    {
        return Ok(identity);
    }
    Err(RpcError::invalid_params(format!(
        "unknown project {project_key}"
    )))
}
