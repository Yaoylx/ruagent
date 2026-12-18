use super::host_error;
use crate::app_server::connection::Connection;
use crate::app_server::convert;
use crate::host::{SessionHost, WorkerCancel as HostCancel};
use crate::protocol::*;

fn host(connection: &Connection, session_id: &str) -> Result<SessionHost, RpcError> {
    Ok(connection.hosted_scoped(session_id)?.host.clone())
}

pub(crate) fn start(
    connection: &Connection,
    params: TurnStartParams,
) -> Result<TurnStartResult, RpcError> {
    if params.text.trim().is_empty() {
        return Err(RpcError::invalid_params("text must not be empty"));
    }
    let host = host(connection, &params.session_id)?;
    let turn = host.start_turn(params.text).map_err(host_error)?;
    Ok(TurnStartResult {
        turn_id: convert::turn_id(host.run_id(), turn),
    })
}

/// D2 + plan §8.2: the stop target is verified inside the host's busy lock
/// so a late stop can never hit a later turn or admin operation.
pub(crate) fn stop(
    connection: &Connection,
    params: TurnStopParams,
) -> Result<TurnStopResult, RpcError> {
    let target = match params.target {
        StopTarget::Turn(target) => crate::host::StopTarget::TurnId(target.turn_id.to_string()),
        StopTarget::Admin(target) => {
            if connection.is_remote() {
                return Err(RpcError::invalid_params(
                    "admin operations are not visible to remote clients",
                ));
            }
            crate::host::StopTarget::AdminOpId(target.admin_op_id)
        }
    };
    let report = host(connection, &params.session_id)?
        .stop_targeted(crate::stop_gate::StopCause::ManualStop, target)
        .map_err(host_error)?;
    Ok(TurnStopResult {
        worker_cancels: report
            .worker_cancels
            .into_iter()
            .map(|cancel| match cancel {
                HostCancel::Sent(address) => WorkerCancel::Sent {
                    address: convert::address(&address),
                },
                HostCancel::AlreadySent(address) => WorkerCancel::AlreadySent {
                    address: convert::address(&address),
                },
                HostCancel::Failed { address, error } => WorkerCancel::Failed {
                    address: convert::address(&address),
                    error,
                },
                // Produced only by remote clients decoding a malformed
                // wire address; the daemon never emits it.
                HostCancel::Malformed { task_id } => WorkerCancel::Failed {
                    address: crate::protocol::WorkerAddress {
                        task_id,
                        generation: String::new(),
                    },
                    error: "cancel address was not decodable".into(),
                },
            })
            .collect(),
    })
}

/// Goes back to before the latest turn; the kernel decides whether it may.
/// A pinned `targetTurnId` must belong to this host's own run and be the
/// exact turn the undo point is for — validated atomically inside the
/// undo lock, so a turn that started or finished in the confirm window is
/// never undone in the pinned turn's place.
pub(crate) fn undo(
    connection: &Connection,
    params: TurnUndoParams,
) -> Result<TurnUndoResult, RpcError> {
    let host = host(connection, &params.session_id)?;
    let target = match &params.target_turn_id {
        Some(pinned) => {
            let Some((run_id, turn_id)) = pinned.rsplit_once(':') else {
                return Err(RpcError::invalid_params(
                    "targetTurnId must be `<runId>:<turnId>`",
                ));
            };
            if run_id != host.run_id() {
                return Err(RpcError::invalid_params(
                    "targetTurnId belongs to another run",
                ));
            }
            let turn_id: u64 = turn_id
                .parse()
                .map_err(|_| RpcError::invalid_params("targetTurnId must be `<runId>:<turnId>`"))?;
            Some(turn_id)
        }
        None => None,
    };
    let report = host.undo_turn(target).map_err(host_error)?;
    Ok(TurnUndoResult {
        turn_id: convert::turn_id(host.run_id(), report.turn_id),
        text: report.text,
        message_ids: report.messages.map(|(from, to)| MessageRange { from, to }),
    })
}

pub(crate) fn clear(
    connection: &Connection,
    params: SessionIdParams,
) -> Result<SessionIdResult, RpcError> {
    host(connection, &params.session_id)?
        .clear()
        .map_err(host_error)?;
    Ok(SessionIdResult {
        session_id: params.session_id,
    })
}

/// The wire's `ModelOption` list of a registry, `current` marking
/// `identity`. Shared by `model/list` (a hosted session's identity) and
/// `kernel/config` (the project's configured default, for drafts).
pub(crate) fn model_options(
    registry: &crate::config::ModelRegistry,
    current: &crate::config::ModelIdentity,
) -> Result<Vec<ModelOption>, RpcError> {
    registry
        .list_models()
        .into_iter()
        .map(|option| {
            let efforts = registry
                .effort_options(&option.provider_id, &option.model_id)
                .map_err(RpcError::kernel)?;
            Ok(ModelOption {
                current: option.provider_id == current.provider_id
                    && option.model_id == current.model_id,
                provider_id: option.provider_id,
                model_id: option.model_id,
                name: option.name,
                context_window: option.context_window,
                efforts,
                default_effort: option.default_effort,
            })
        })
        .collect()
}

pub(crate) fn model_list(
    connection: &Connection,
    params: SessionIdParams,
) -> Result<Vec<ModelOption>, RpcError> {
    let host = host(connection, &params.session_id)?;
    model_options(host.registry(), &host.identity())
}

/// The terminal's `/model` rules: refused during a turn; a switch that
/// hides thinking or reasoning records needs confirmation.
pub(crate) fn model_switch(
    connection: &Connection,
    params: ModelSwitchParams,
) -> Result<ModelChangeResult, RpcError> {
    let host = host(connection, &params.session_id)?;
    if host.is_running() {
        return Err(host_error(crate::host::HostError::Busy));
    }
    let current = host.identity();
    if current.provider_id == params.provider_id && current.model_id == params.model_id {
        return Ok(ModelChangeResult {
            identity: convert::identity(&current),
        });
    }
    let (target, _) = host
        .registry()
        .resolve_model(&params.provider_id, &params.model_id)
        .map_err(RpcError::kernel)?;
    let impact = crate::model::validate_target_projection(host.context(), target.api)
        .map_err(RpcError::kernel)?;
    if impact.has_warnings() && !params.confirmed {
        let mut error = RpcError::server(
            ErrorCode::ConfirmationRequired,
            format!(
                "switch would hide {} thinking and {} reasoning records",
                impact.hidden_thinking, impact.hidden_reasoning
            ),
        );
        if let Some(data) = error.data.as_mut() {
            data.hidden_thinking = Some(impact.hidden_thinking as u32);
            data.hidden_reasoning = Some(impact.hidden_reasoning as u32);
        }
        return Err(error);
    }
    let identity = host
        .switch_model(&params.provider_id, &params.model_id)
        .map_err(host_error)?;
    Ok(ModelChangeResult {
        identity: convert::identity(&identity),
    })
}

pub(crate) fn set_effort(
    connection: &Connection,
    params: ModelSetEffortParams,
) -> Result<ModelChangeResult, RpcError> {
    let host = host(connection, &params.session_id)?;
    let current = host.identity();
    if current.effort == params.effort {
        return Ok(ModelChangeResult {
            identity: convert::identity(&current),
        });
    }
    let identity = host.switch_effort(params.effort).map_err(host_error)?;
    Ok(ModelChangeResult {
        identity: convert::identity(&identity),
    })
}

/// The remote projection of a context report: pure state — never
/// prediction — assembled once for the remote branch of `context_report`.
/// `blockCounts` is camelCase, a plain count, and a missing field would
/// mean no data, distinct from 0.
/// The cached facts a remote device may inspect, projected from the
/// runtime alone — the handler adds only the session lookup. Reading
/// never predicts, never retries, never publishes.
pub(crate) fn context_summary_projection(
    runtime: &crate::context::runtime::ContextRuntime,
) -> crate::protocol::ContextSummaryResult {
    let status = runtime.context_status();
    let map = runtime.context_map();
    let (active_blocks, inactive_blocks) = runtime.block_counts();
    crate::protocol::ContextSummaryResult {
        block_counts: crate::protocol::BlockCounts {
            active: active_blocks as u64,
            inactive: inactive_blocks as u64,
        },
        occupancy: status.occupancy,
        zone: status.zone,
        cache_read_ratio: status.cache_read_ratio,
        prediction_status: Some(status.prediction_status),
        calibration_status: status.calibration_status,
        limits: status
            .limits
            .as_ref()
            .map(|limits| crate::protocol::ContextSummaryLimits {
                context_window: limits.context_window,
                max_input_tokens: limits.max_input_tokens,
                max_output_tokens: limits.max_output_tokens,
            }),
        last_sent: status
            .last_sent
            .as_ref()
            .map(|sent| crate::protocol::ContextSummaryLastSent {
                model: sent.model.clone(),
                actual_input: sent.actual_input,
                cached_read: sent.cached_read,
                cached_created: sent.cached_created,
                same_config: sent.same_config,
            }),
        context_map: map,
    }
}

pub(crate) fn context_summary(
    connection: &Connection,
    params: SessionIdParams,
) -> Result<crate::protocol::ContextSummaryResult, RpcError> {
    let host = host(connection, &params.session_id)?;
    let runtime = host
        .context()
        .lock()
        .map_err(|_| RpcError::kernel("context lock poisoned"))?;
    Ok(context_summary_projection(&runtime))
}

pub(crate) fn context_report(
    connection: &Connection,
    params: ContextReportParams,
) -> Result<ContextReportResult, RpcError> {
    // Local-only since v8 (remote reads `context/summary`): the report
    // carries warnings, paths and host details a remote device never
    // inspects. The display transform stays exactly what the pre-v8
    // report emitted — typed at the boundary, never reshaped.
    if connection.is_remote() {
        return Err(RpcError::server(
            ErrorCode::NotAuthorized,
            "context/report is a local method; remote clients use context/summary",
        ));
    }
    let hosted = connection.hosted_scoped(&params.session_id)?;
    let host = hosted.host.clone();
    let mut runtime = host
        .context()
        .lock()
        .map_err(|_| RpcError::kernel("context lock poisoned"))?;
    let before = runtime.context_status();
    if params.retry_failed == Some(true) {
        runtime.retry_failed_prediction();
    }
    // The domain report plus the map the report itself never carries —
    // converted field by field into the wire answer; nothing parses its
    // own output back, so a shape mismatch is a compile error, never a
    // post-write kernel error.
    let report = runtime
        .context_report()
        .map_err(RpcError::kernel)
        .map(|report| convert::context_report_result(&report, runtime.context_map()));
    let changed = before != runtime.context_status();
    drop(runtime);
    // Only a new prediction publishes an event; repeated reads must not create
    // an event -> report -> event refresh loop in the desktop.
    if changed {
        host.publish_status();
    }
    report
}

pub(crate) fn working_state(
    connection: &Connection,
    params: SessionIdParams,
) -> Result<WorkingState, RpcError> {
    let host = host(connection, &params.session_id)?;
    let runtime = host
        .context()
        .lock()
        .map_err(|_| RpcError::kernel("context lock poisoned"))?;
    Ok(convert::working_state(runtime.working_state()))
}

/// `context/projection`: the read-only overview of one hosted session's
/// canonical history. Everything — version, projection, pieces, blocks,
/// commit receipts — is derived inside ONE hold of the context lock; the
/// method never predicts, publishes events or writes the file. Remote
/// clients never reach here (the method is absent from REMOTE_METHODS).
pub(crate) async fn context_projection(
    connection: &Connection,
    params: ContextProjectionParams,
) -> Result<crate::context::projection_view::ContextProjection, RpcError> {
    let host = host(connection, &params.session_id)?;
    tokio::task::spawn_blocking(move || {
        // Snapshot under the lock (a struct clone, tens of milliseconds
        // even for a 50MB history), then analyze the immutable snapshot
        // WITHOUT holding the lock: a 4,000-message analysis is real
        // serialization work, and streaming turns must never stall
        // behind a read-only page. The snapshot is taken inside the lock,
        // so the derived projection is exactly one consistent content
        // version — never a mix.
        let snapshot = {
            let runtime = host
                .context()
                .lock()
                .map_err(|_| RpcError::kernel("context lock poisoned"))?;
            runtime.loaded_state().clone()
        };
        crate::context::projection_view::overview(&snapshot).map_err(RpcError::kernel)
    })
    .await
    .map_err(|error| RpcError::kernel(format!("context projection task: {error}")))?
}

/// `context/projectionItems`: version-checked paged entries and precise
/// details. The expected revision is compared inside the SAME lock hold
/// that then locates the target and reads it — a mismatch answers
/// `stale` with the current revision and nothing else.
pub(crate) async fn context_projection_items(
    connection: &Connection,
    params: ContextProjectionItemsParams,
) -> Result<ContextProjectionItemsResult, RpcError> {
    let host = host(connection, &params.session_id)?;
    tokio::task::spawn_blocking(move || {
        // The expected revision is validated inside the lock and the
        // state is cloned in the same hold: everything the request then
        // reads belongs to exactly that validated content version. The
        // heavy reads run on the snapshot, off-lock.
        let state = {
            let runtime = host
                .context()
                .lock()
                .map_err(|_| RpcError::kernel("context lock poisoned"))?;
            let revision = crate::context::projection_view::revision(runtime.loaded_state())
                .map_err(RpcError::kernel)?;
            if params.expected_revision != revision {
                return Ok(ContextProjectionItemsResult::Stale { revision });
            }
            runtime.loaded_state().clone()
        };
        let revision =
            crate::context::projection_view::revision(&state).map_err(RpcError::kernel)?;
        let invalid = |error: crate::context::projection_view::ItemsError| match error {
            crate::context::projection_view::ItemsError::InvalidTarget(message) => {
                RpcError::invalid_params(message)
            }
            crate::context::projection_view::ItemsError::Internal(error) => RpcError::kernel(error),
        };
        // The rows of the message owning `call_id`, focused on that
        // call — shared by the `Call` request and the validated
        // lone-result fallback of the `Message` request.
        let call_rows = |revision: &str,
                         call_id: &str|
         -> Result<ContextProjectionItemsResult, RpcError> {
            let (call_message, paired_result) =
                crate::context::projection_view::call_target(&state, call_id).map_err(invalid)?;
            let rows =
                crate::host::message_rows(&state, call_message.value()).ok_or_else(|| {
                    RpcError::kernel(format!("paired call message {:?} is missing", call_message))
                })?;
            // The row-level pairing must agree with the index the
            // answer was targeted by: a result the call row displays
            // is the SAME message the pair index recorded. Anything
            // else is corrupted history, a kernel error — never a
            // silently wrong jump target.
            for row in &rows {
                if let crate::host::HistoryRow::ToolCall {
                    call_id: row_call,
                    result: Some(result),
                    ..
                } = row
                    && row_call == call_id
                    && paired_result.is_some_and(|id| id.value() != result.message_id)
                {
                    return Err(RpcError::kernel(format!(
                        "tool call `{call_id}` row pairs result {} but the index pairs {:?}",
                        result.message_id, paired_result
                    )));
                }
            }
            Ok(ContextProjectionItemsResult::Rows {
                revision: revision.to_owned(),
                message_id: call_message.value(),
                focus_call_id: Some(call_id.to_owned()),
                rows: rows.into_iter().map(convert::history_row).collect(),
            })
        };
        match params.request {
            ItemsRequest::Page {
                scope,
                cursor,
                limit,
            } => {
                let (items, has_before, has_after) =
                    crate::context::projection_view::page(&state, &scope, &cursor, limit)
                        .map_err(invalid)?;
                Ok(ContextProjectionItemsResult::Page {
                    revision,
                    items,
                    has_before,
                    has_after,
                })
            }
            ItemsRequest::Message {
                message_id,
                fallback_call_id,
            } => {
                let rows = crate::host::message_rows(&state, message_id).ok_or_else(|| {
                    RpcError::invalid_params(format!("unknown message id {message_id}"))
                })?;
                if rows.is_empty()
                    && let Some(fallback) = fallback_call_id.as_deref()
                    && crate::context::projection_view::fallback_call_valid(
                        &state, message_id, fallback,
                    )
                    .map_err(invalid)?
                {
                    // A pure paired ToolResult projects to zero rows of
                    // its own — its content is displayed with the call.
                    // The fallback is validated against the real blocks
                    // and the pair index, never inferred from item
                    // shapes; anything else stays the message's own
                    // (empty) rows instead of guessing a target.
                    return call_rows(&revision, fallback);
                }
                Ok(ContextProjectionItemsResult::Rows {
                    revision,
                    message_id,
                    focus_call_id: None,
                    rows: rows.into_iter().map(convert::history_row).collect(),
                })
            }
            ItemsRequest::Call { call_id } => call_rows(&revision, &call_id),
            ItemsRequest::Summary { block_id } => {
                let (topic, summary, covered_messages, active) =
                    crate::context::projection_view::summary(&state, &block_id).map_err(invalid)?;
                Ok(ContextProjectionItemsResult::Summary {
                    revision,
                    block_id,
                    topic,
                    summary,
                    covered_messages,
                    active,
                })
            }
        }
    })
    .await
    .map_err(|error| RpcError::kernel(format!("context projection items task: {error}")))?
}

/// Runs one typed memory command (`memory::commands`) the way the
/// terminal's `/memory` does — same validation, same service — and
/// invalidates the prediction cache afterwards. The answer is the
/// typed outcome directly: no serialization round trip, so a shape
/// change is a compile error, never a kernel error reported AFTER the
/// write already landed. `confirmed` is the terminal flag of the
/// decision verbs; reads pass false exactly like the RPC always did.
fn memory_command<T>(
    host: &SessionHost,
    action: &str,
    scope: Option<MemoryScope>,
    rest: &[&str],
    confirmed: bool,
    run: impl FnOnce(&crate::memory::MemoryService, &[&str], bool) -> Result<T, String>,
) -> Result<T, RpcError> {
    // Every memory operation runs under a live ticket so
    // `session/close` waits for it (plan §9.3).
    let _ticket = host.begin_live_op().map_err(host_error)?;
    let context = host.context();
    let poisoned = || RpcError::kernel("context lock poisoned");
    let service = context
        .lock()
        .map_err(|_| poisoned())?
        .memory_service()
        .ok_or_else(|| RpcError::kernel("memory service unavailable"))?;
    let mut words = vec![action];
    if let Some(scope) = scope {
        words.push("--scope");
        words.push(match scope {
            MemoryScope::Global => "global",
            MemoryScope::Project => "project",
        });
    }
    words.extend_from_slice(rest);
    let result = run(&service, &words, confirmed).map_err(RpcError::kernel)?;
    // Memory commands may have written entries: drop the cached
    // prediction so the next forecast re-reads them.
    context
        .lock()
        .map_err(|_| poisoned())?
        .invalidate_prediction_pub();
    Ok(result)
}

// MARK: remote memory read projection (iphone-chat-mac-parity-1126
// errata §4). Reads come ONLY from the session host's project memory
// service (`MemoryService::read(Scope::Project)`): never the CLI scope
// parser, never `for_user_reference`, never `memory_command` — so no
// `refresh_memory` write, no review status, no global or other-project
// entries. `list`/`search` return the minimal fields (ref/kind/title/
// status); `show` is the only one carrying a body. The id must be the
// full `project:<key>:<id>` reference or the bare short id of THIS
// project's entry; anything else — including `global:` refs — is
// refused before any lookup. Sources/evidence/quotes never leave the
// host.
fn project_memory_entries(
    connection: &Connection,
    session_id: &str,
) -> Result<(String, Vec<crate::memory::MemoryRow>), RpcError> {
    let host = host(connection, session_id)?;
    let project_key = host.project().key.clone();
    let service = host
        .context()
        .lock()
        .map_err(|_| RpcError::kernel("context lock poisoned"))?
        .memory_service()
        .ok_or_else(|| RpcError::kernel("memory service unavailable"))?;
    let (rows, _) = service
        .projection(crate::memory::Scope::Project, None)
        .map_err(RpcError::kernel)?;
    let prefix = format!("project:{project_key}:");
    let rows = rows
        .into_iter()
        .filter(|row| row.reference.starts_with(&prefix))
        .collect();
    // Read failures of individual files are warnings on the host, not
    // content a remote device may inspect; rows that did load are the
    // answer.
    Ok((prefix, rows))
}

/// The remote row shape (§1.3) is `MemoryEntry` with body/sources/
/// revision absent; show alone adds `body`. Sources, evidence and
/// quotes never leave the host.
fn memory_row_error(error: impl std::fmt::Display) -> RpcError {
    RpcError::kernel(error.to_string())
}

pub(crate) fn memory_list(
    connection: &Connection,
    params: MemoryListParams,
) -> Result<MemoryListResult, RpcError> {
    if connection.is_remote() {
        if matches!(params.scope, Some(MemoryScope::Global)) {
            return Err(RpcError::server(
                ErrorCode::NotAuthorized,
                "remote memory reads are project-scope only",
            ));
        }
        let (_, entries) = project_memory_entries(connection, &params.session_id)?;
        let mut rows = entries
            .iter()
            .map(|row| crate::memory::commands::entry_from_row(row, false))
            .collect::<Vec<_>>();
        rows.sort_by(|a, b| a.reference.cmp(&b.reference));
        // Remote rows are exactly the pre-v8 whitelist: entries only,
        // sorted by ref. The proposal counters and warnings are local
        // facts the remote answer never carried — absent, not zeroed.
        return Ok(MemoryListResult {
            entries: rows,
            pending_proposals: None,
            warnings: None,
        });
    }
    let outcome = memory_command(
        &host(connection, &params.session_id)?,
        "list",
        params.scope,
        &[],
        false,
        |service, words, _| crate::memory::commands::list(service, words),
    )?;
    Ok(MemoryListResult {
        entries: outcome.entries,
        pending_proposals: Some(outcome.pending_proposals),
        warnings: Some(outcome.warnings),
    })
}

pub(crate) fn memory_show(
    connection: &Connection,
    params: MemoryShowParams,
) -> Result<MemoryEntry, RpcError> {
    if connection.is_remote() {
        if matches!(params.scope, Some(MemoryScope::Global)) {
            return Err(RpcError::server(
                ErrorCode::NotAuthorized,
                "remote memory reads are project-scope only",
            ));
        }
        if params.id.starts_with("global:") {
            return Err(RpcError::server(
                ErrorCode::NotAuthorized,
                "remote memory reads are project-scope only",
            ));
        }
        let host = host(connection, &params.session_id)?;
        let project_key = host.project().key.clone();
        let service = host
            .context()
            .lock()
            .map_err(|_| RpcError::kernel("context lock poisoned"))?
            .memory_service()
            .ok_or_else(|| RpcError::kernel("memory service unavailable"))?;
        let prefix = format!("project:{project_key}:");
        // Cross-project refs never resolve before any content leaves
        // the host; scope validation comes first, exactly like the
        // local CLI — then the read itself is precise, immune to
        // corruption in unrelated directories.
        if params.id.starts_with("project:") && !params.id.starts_with(&prefix) {
            return Err(RpcError::server(
                ErrorCode::NotAuthorized,
                "memory entry belongs to another project",
            ));
        }
        // read_exact validates the scope first and reads precisely: a
        // bare short id resolves with the ambiguity check inside this
        // project's scope, a full reference reads off the current bytes
        // alone — immune to corruption in unrelated directories.
        let row = service
            .read_exact(&params.id, &[crate::memory::Scope::Project])
            .map_err(memory_row_error)?;
        return Ok(MemoryEntry {
            reference: row.reference,
            kind: row.kind,
            title: row.title,
            status: row.status,
            updated: row.updated,
            body: Some(row.body),
            // The remote projection has never carried sources or a
            // revision: the keys stay absent, exactly the whitelist
            // shape the pre-v8 wire emitted.
            sources: None,
            revision: None,
        });
    }
    memory_command(
        &host(connection, &params.session_id)?,
        "show",
        params.scope,
        &[params.id.as_str()],
        false,
        |service, words, _| crate::memory::commands::show(service, words),
    )
}

pub(crate) fn memory_search(
    connection: &Connection,
    params: MemorySearchParams,
) -> Result<MemorySearchResult, RpcError> {
    if params.query.trim().is_empty() {
        return Err(RpcError::invalid_params("query must not be empty"));
    }
    if connection.is_remote() {
        if matches!(params.scope, Some(MemoryScope::Global)) {
            return Err(RpcError::server(
                ErrorCode::NotAuthorized,
                "remote memory reads are project-scope only",
            ));
        }
        let host = host(connection, &params.session_id)?;
        let project_key = host.project().key.clone();
        let service = host
            .context()
            .lock()
            .map_err(|_| RpcError::kernel("context lock poisoned"))?
            .memory_service()
            .ok_or_else(|| RpcError::kernel("memory service unavailable"))?;
        let prefix = format!("project:{project_key}:");
        // Remote search follows the default searchable projection
        // (§1.3): archived, invalid and digested entries never match.
        let rows = service
            .search_rows(crate::memory::Scope::Project, None)
            .map_err(RpcError::kernel)?
            .into_iter()
            .filter(|row| row.reference.starts_with(&prefix))
            .collect::<Vec<_>>();
        // Remote rows expose no warnings channel; the scan warnings
        // themselves stay on the local surfaces.
        let terms = params
            .query
            .split_whitespace()
            .map(str::to_lowercase)
            .collect::<Vec<_>>();
        let rows = rows
            .iter()
            .filter(|row| {
                // title/body plus the entry's applies/quote or the wiki
                // page's summary — the same searchable text everywhere.
                let haystack =
                    format!("{}\n{}\n{}", row.title, row.body, row.search_text).to_lowercase();
                terms.iter().all(|term| haystack.contains(term))
            })
            .map(|row| crate::memory::commands::entry_from_row(row, false))
            .collect::<Vec<_>>();
        return Ok(MemorySearchResult {
            entries: rows,
            warnings: None,
        });
    }
    let terms = params.query.split_whitespace().collect::<Vec<_>>();
    let outcome = memory_command(
        &host(connection, &params.session_id)?,
        "search",
        params.scope,
        &terms,
        false,
        |service, words, _| crate::memory::commands::search(service, words),
    )?;
    Ok(MemorySearchResult {
        entries: outcome.entries,
        warnings: Some(outcome.warnings),
    })
}

/// `memory/decide` and `memory/revoke` (D3). Without `userConfirmed: true`
/// nothing changes; the desktop shell sets it only after its native dialog.
pub(crate) fn memory_decide(
    connection: &Connection,
    params: MemoryDecideParams,
) -> Result<MemoryDecideResult, RpcError> {
    if params.accept.is_none() {
        return Err(RpcError::invalid_params("memory/decide requires accept"));
    }
    let accept = params.accept == Some(true);
    if !params.user_confirmed {
        return Err(RpcError::server(
            ErrorCode::ConfirmationRequired,
            format!(
                "{} changes long-term memory; it requires userConfirmed: true",
                if accept { "accept" } else { "reject" }
            ),
        ));
    }
    let outcome = memory_command(
        &host(connection, &params.session_id)?,
        if accept { "accept" } else { "reject" },
        params.scope,
        &[params.id.as_str()],
        true,
        |service, words, terminal| {
            crate::memory::commands::decide(service, words, accept, terminal)
        },
    )?;
    Ok(MemoryDecideResult {
        accepted: outcome.accepted,
        lesson_ref: outcome.lesson_ref,
        proposal_ref: outcome.proposal_ref,
    })
}

pub(crate) fn memory_revoke(
    connection: &Connection,
    params: MemoryDecideParams,
) -> Result<MemoryRevokeResult, RpcError> {
    if params.accept.is_some() {
        return Err(RpcError::invalid_params("memory/revoke takes no accept"));
    }
    if !params.user_confirmed {
        return Err(RpcError::server(
            ErrorCode::ConfirmationRequired,
            "revoke changes long-term memory; it requires userConfirmed: true",
        ));
    }
    let outcome = memory_command(
        &host(connection, &params.session_id)?,
        "revoke",
        params.scope,
        &[params.id.as_str()],
        true,
        crate::memory::commands::revoke,
    )?;
    Ok(MemoryRevokeResult {
        state: match outcome.state {
            crate::memory::MemoryRevokeState::Unchanged => MemoryRevokeState::Unchanged,
            crate::memory::MemoryRevokeState::Revoked => MemoryRevokeState::Revoked,
        },
        reference: outcome.reference,
    })
}
