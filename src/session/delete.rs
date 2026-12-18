use super::lock::GuardDeleteOutcome;
use super::*;

// ---------- session deletion (§2.5) ----------

/// What a delete call asks for: inspection only, a confirmed deletion
/// bound to the inspected digest, or a bare deletion. Bare deletion is
/// honored for v1 sessions (the pre-existing behavior) and refused for
/// isolated v2 sessions, which always require one confirmation round.

#[derive(Debug, Clone)]
pub(crate) enum DeleteRequest {
    Inspect,
    Bare,
    Confirm {
        digest: String,
        branch: Option<DeleteBranchChoice>,
    },
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeleteOutcome {
    pub(crate) deleted: bool,
    pub(crate) report: Option<DeleteReport>,
    pub(crate) retained_branch: Option<RetainedBranch>,
    /// Path of surviving session content when the post-rename sweep
    /// failed (the session is deleted, this is leftover garbage).
    pub(crate) leftover: Option<String>,
    /// Non-fatal warnings of an otherwise successful deletion — a
    /// leftover sweep error, an unremovable upstream config section —
    /// reported instead of swallowed (plan §2.5).
    pub(crate) warnings: Vec<String>,
}

#[derive(Debug)]
pub(crate) enum DeleteError {
    Io(io::Error),
    /// The confirmation digest did not match (or none was given for a v2
    /// session); the report carries the current facts. Nothing was deleted.
    /// Boxed so every error stays small (baseline clippy parity).
    ConfirmationRequired {
        report: Box<DeleteReport>,
    },
    /// Parameters inconsistent with the report: branch chosen when not
    /// applicable, missing when required, both inspect and confirm…
    InvalidParams(String),
}

impl DeleteError {
    fn io(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<io::Error> for DeleteError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// The digest binds the dirty paths and their Git status codes — not file
/// bytes. The same dirty file edited again keeps the same digest.
// The digest input is exactly the inspect-report fact set; grouping it
// into a struct would only rename the same arity.
#[allow(clippy::too_many_arguments)]
fn delete_digest(
    id: &str,
    state: DeleteCheckoutState,
    head: Option<&str>,
    branch_tip: Option<&str>,
    target: Option<&DeleteTarget>,
    proven: bool,
    upstream_set: bool,
    status_sha256: Option<String>,
) -> String {
    let canonical = serde_json::json!({
        "v": 1,
        "id": id,
        "state": match state {
            DeleteCheckoutState::Present => "present",
            DeleteCheckoutState::Gone => "gone",
        },
        "head": head,
        "branch_tip": branch_tip,
        "target": target.map(|target| serde_json::json!({"name": target.name, "oid": target.oid})),
        "proven": proven,
        "upstream_set": upstream_set,
        "status_sha256": status_sha256,
    });
    crate::persist::sha256_hex(canonical.to_string().as_bytes())
}

/// Facts of one isolated session relevant to deletion, collected under
/// the session lock and the checkout hold. Git failures while probing
/// propagate: a report built on guesses would confirm the wrong thing.
fn collect_delete_facts(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    id: &str,
    metadata: &SessionMetadata,
) -> io::Result<(DeleteCheckoutReport, Option<String>)> {
    let checkout = metadata
        .checkout
        .as_ref()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "v2 session without checkout"))?;
    let state = crate::session::checkout::verify(paths, project, id, checkout)?;
    let branch = crate::session::checkout::branch_ref(id);
    let root = &project.root;
    let tip = crate::session::checkout::branch_tip(root, id)?;
    let main_head = crate::session::checkout::main_head_state(root)?;
    let target = match &main_head {
        crate::session::checkout::MainHead::Branch { name, oid } => Some(DeleteTarget {
            name: name.clone(),
            oid: oid.clone(),
        }),
        crate::session::checkout::MainHead::Detached
        | crate::session::checkout::MainHead::Unborn { .. } => None,
    };
    let upstream_set = crate::session::checkout::branch_upstream_set(root, id)?;
    let (head, mut dirty, mut ignored, status_sha256) = match &state {
        crate::session::checkout::CheckoutState::Present { head } => {
            let p = Path::new(&checkout.path);
            let status_bytes = crate::session::checkout::status_bytes_of(p)?;
            let status_sha256 = Some(crate::persist::sha256_hex(&status_bytes));
            let dirty = if status_bytes.is_empty() {
                Vec::new()
            } else {
                crate::session::checkout::status_short(p)?
            };
            let ignored = crate::session::checkout::ignored_entries(p)?;
            (Some(head.clone()), dirty, ignored, status_sha256)
        }
        crate::session::checkout::CheckoutState::Gone => (None, Vec::new(), Vec::new(), None),
    };
    // An in-progress Git operation or a locked tree blocks the deletion
    // before facts mean anything: verify already excludes `locked`; the
    // operation check needs the live tree.
    let proven = match (&tip, &target) {
        (Some(tip), Some(target)) => {
            crate::session::checkout::is_ancestor(root, tip, &target.oid)? && !upstream_set
        }
        _ => false,
    };
    let unproven_reason = if proven || tip.is_none() {
        None
    } else if target.is_none() {
        Some(match &main_head {
            crate::session::checkout::MainHead::Unborn { .. } => {
                "主目录还没有任何提交，没有可对照的合入目标".to_owned()
            }
            _ => "主目录处于 detached HEAD，没有合入目标".to_owned(),
        })
    } else if upstream_set {
        Some("分支配置了 upstream，可能已推送或未按主目录合入".to_owned())
    } else {
        Some("分支的提交尚未合入主目录当前分支".to_owned())
    };
    let ahead = match (&tip, &target) {
        (Some(tip), Some(target)) => crate::session::checkout::ahead_count(root, &target.oid, tip)?,
        _ => None,
    };
    let dirty_total = dirty.len();
    dirty.truncate(20);
    let ignored_total = ignored.len();
    ignored.truncate(20);
    Ok((
        DeleteCheckoutReport {
            state: match state {
                crate::session::checkout::CheckoutState::Present { .. } => {
                    DeleteCheckoutState::Present
                }
                crate::session::checkout::CheckoutState::Gone => DeleteCheckoutState::Gone,
            },
            path: checkout.path.clone(),
            branch,
            base: checkout.base.clone(),
            head,
            tip,
            target,
            ahead,
            proven,
            upstream_set,
            unproven_reason,
            dirty,
            dirty_total,
            ignored,
            ignored_total,
        },
        status_sha256,
    ))
}

/// Deletes one session — the single kernel entry of RPC and CLI (§2.5).
///
/// v1: bare and confirmed requests delete; inspection reports `Plain`.
/// v2: the checkout hold is taken first, `verify` must be cleanly Present
/// or Gone, in-progress Git operations and locked trees refuse; the
/// answer binds the digest of the collected facts; only then removal
/// proceeds — worktree (native, `--force` only for a dirty tree), branch
/// by OID-conditional delete, session last. Any anomaly stops everything.
pub(crate) fn delete(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    id: &str,
    request: DeleteRequest,
) -> Result<DeleteOutcome, DeleteError> {
    let (guard, _recovery) = acquire(paths, project, id).map_err(DeleteError::io)?;
    // Re-read under the lock: anything learned before acquiring it may be
    // stale.
    let metadata = load(paths, project, id).map_err(DeleteError::io)?;
    if metadata.schema_version != ISOLATED_SESSION_SCHEMA_VERSION {
        return delete_plain(guard, metadata, request);
    }
    delete_isolated(paths, project, guard, metadata, request)
}

/// Post-removal re-check of one path by a non-following stat: `Gone`
/// only for a real NotFound — a dangling symlink, a regular file or an
/// I/O failure are never "gone".
enum RemovalState {
    Gone,
    Present,
    Unknown,
}

impl RemovalState {
    fn describe(&self) -> &'static str {
        match self {
            Self::Gone => "is gone",
            Self::Present => "still exists",
            Self::Unknown => "cannot be inspected",
        }
    }
}

fn removal_state(path: &Path) -> RemovalState {
    match fs::symlink_metadata(path) {
        Ok(_) => RemovalState::Present,
        Err(error) if error.kind() == io::ErrorKind::NotFound => RemovalState::Gone,
        Err(_) => RemovalState::Unknown,
    }
}

fn delete_plain(
    guard: SessionGuard,
    metadata: SessionMetadata,
    request: DeleteRequest,
) -> Result<DeleteOutcome, DeleteError> {
    match request {
        DeleteRequest::Inspect => Ok(DeleteOutcome {
            deleted: false,
            report: Some(DeleteReport {
                kind: DeleteReportKind::Plain,
                title: metadata.title.clone(),
                changed: false,
                digest: None,
                checkout: None,
            }),
            retained_branch: None,
            leftover: None,
            warnings: Vec::new(),
        }),
        DeleteRequest::Bare | DeleteRequest::Confirm { .. } => {
            // A failure before the rename keeps the session intact and is
            // retriable — that is the Err path. A sweep failure after the
            // rename is a successful deletion with a leftover directory:
            // the session is unreachable either way.
            match guard.delete().map_err(DeleteError::io)? {
                GuardDeleteOutcome::Removed => Ok(DeleteOutcome {
                    deleted: true,
                    report: None,
                    retained_branch: None,
                    leftover: None,
                    warnings: Vec::new(),
                }),
                GuardDeleteOutcome::Leftover { path, error } => Ok(DeleteOutcome {
                    deleted: true,
                    report: None,
                    retained_branch: None,
                    leftover: Some(path.to_string_lossy().into_owned()),
                    warnings: vec![format!(
                        "session content survives at {}: {error}",
                        path.display()
                    )],
                }),
            }
        }
    }
}

fn delete_isolated(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    guard: SessionGuard,
    metadata: SessionMetadata,
    request: DeleteRequest,
) -> Result<DeleteOutcome, DeleteError> {
    let id = metadata.id.clone();
    let checkout = metadata
        .checkout
        .clone()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "v2 session without checkout"))
        .map_err(DeleteError::io)?;
    let slot = crate::worker::checkout::CheckoutSlot::Isolated {
        session_id: id.clone(),
        root: PathBuf::from(&checkout.path),
    };
    // The checkout hold is taken before anything is evaluated, so no
    // worker can claim the tree while it is being deleted.
    let store = crate::worker::task::WorkTaskStore::open(paths, project.clone(), Some(id.clone()))
        .map_err(DeleteError::io)?;
    let hold = crate::worker::checkout::hold_stopped(
        &paths.project_dir(project),
        &slot,
        |task, claimed_at| crate::worker::stop::confirm_stopped(&store, task, claimed_at),
    )
    .map_err(DeleteError::io)?;

    let build_report = |changed: bool| -> Result<DeleteReport, DeleteError> {
        let (checkout_report, status_sha256) =
            collect_delete_facts(paths, project, &id, &metadata).map_err(DeleteError::io)?;
        let digest = delete_digest(
            &id,
            checkout_report.state,
            checkout_report.head.as_deref(),
            checkout_report.tip.as_deref(),
            checkout_report.target.as_ref(),
            checkout_report.proven,
            checkout_report.upstream_set,
            status_sha256,
        );
        let kind = match checkout_report.state {
            DeleteCheckoutState::Present if checkout_report.dirty_total > 0 => {
                DeleteReportKind::Dirty
            }
            _ if checkout_report.proven || checkout_report.tip.is_none() => DeleteReportKind::Ready,
            _ => DeleteReportKind::Unmerged,
        };
        Ok(DeleteReport {
            kind,
            title: metadata.title.clone(),
            changed,
            digest: Some(digest),
            checkout: Some(checkout_report),
        })
    };

    // In-progress Git operations block everything while the tree exists.
    if Path::new(&checkout.path).is_dir()
        && let Some(operation) =
            crate::session::checkout::git_operation_in_progress(Path::new(&checkout.path))
                .map_err(DeleteError::io)?
    {
        return Err(DeleteError::io(io::Error::other(format!(
            "a Git operation ({operation}) is in progress in {}; finish or abort it before deleting the session",
            checkout.path
        ))));
    }

    let report = build_report(false)?;
    let confirm = match request {
        DeleteRequest::Inspect => {
            return Ok(DeleteOutcome {
                deleted: false,
                report: Some(report),
                retained_branch: None,
                leftover: None,
                warnings: Vec::new(),
            });
        }
        DeleteRequest::Bare => {
            return Err(DeleteError::ConfirmationRequired {
                report: Box::new(report),
            });
        }
        DeleteRequest::Confirm { digest, branch } => {
            let expected = report.digest.clone().unwrap_or_default();
            if digest != expected {
                return Err(DeleteError::ConfirmationRequired {
                    report: Box::new(build_report(true)?),
                });
            }
            branch
        }
    };
    // Parameter consistency: a branch choice only where the branch is
    // unproven (Unmerged or unproven Dirty); required exactly there.
    let checkout_report = report.checkout.as_ref().expect("v2 report");
    let needs_choice = checkout_report.tip.is_some() && !checkout_report.proven;
    match (needs_choice, confirm) {
        (true, None) => {
            return Err(DeleteError::InvalidParams(
                "the branch is not proven merged; choose keep or delete".into(),
            ));
        }
        (false, Some(_)) => {
            return Err(DeleteError::InvalidParams(
                "a branch choice only applies to an unproven branch".into(),
            ));
        }
        _ => {}
    }

    let mut warnings: Vec<String> = Vec::new();
    let p = PathBuf::from(&checkout.path);
    let root = project.root.clone();
    let branch_name = crate::session::checkout::branch_ref(&id);
    let confirmed_tip = checkout_report.tip.clone();
    // 1. Worktree removal. Dirty trees need the single `--force`; ignored
    //    files go with the directory. Gone skips removal entirely.
    let mut retained: Option<RetainedBranch> = None;
    if checkout_report.state == DeleteCheckoutState::Present {
        let force = report.kind == DeleteReportKind::Dirty;
        if let Err(error) = crate::session::checkout::worktree_remove(&root, &p, force) {
            // (a) re-check what is still there and report honestly.
            let path_left = removal_state(&p);
            let registered = crate::session::checkout::registrations(&root)
                .map(|records| records.iter().any(|record| record.path == p))
                .unwrap_or(true);
            return Err(DeleteError::io(io::Error::other(format!(
                "git worktree remove failed: {error}; the directory {} {} and its registration {} — \
                 the branch and the session are untouched",
                p.display(),
                path_left.describe(),
                if registered {
                    "still exists"
                } else {
                    "is gone"
                },
            ))));
        }
        // The removal must be complete: path, admin entry and registration
        // all gone — proven gone by a non-following stat, not merely not
        // found through a dangling link.
        let registration_left = crate::session::checkout::registrations(&root)
            .map(|records| records.iter().any(|record| record.path == p))
            .unwrap_or(true);
        let path_state = removal_state(&p);
        let admin_state = removal_state(Path::new(&checkout.git_dir));
        if !matches!(path_state, RemovalState::Gone)
            || registration_left
            || !matches!(admin_state, RemovalState::Gone)
        {
            return Err(DeleteError::io(io::Error::other(format!(
                "git worktree remove reported success but the checkout is not fully gone \
                 (path {}, registered {}, admin entry {}); \
                 the branch and the session are untouched",
                path_state.describe(),
                registration_left,
                admin_state.describe(),
            ))));
        }
    }
    // 2. The branch. Deleted only by OID-conditional update-ref after no
    //    worktree has it checked out; otherwise retained with the reason.
    if let Some(tip) = confirmed_tip.clone() {
        let delete_it = match confirm {
            Some(DeleteBranchChoice::Delete) => Some(tip.clone()),
            Some(DeleteBranchChoice::Keep) => None,
            None if checkout_report.proven => {
                // Proven branches are re-verified before the conditional
                // delete: ancestry, no upstream, no checkout anywhere.
                let still_proven = crate::session::checkout::main_checkout_target(&root)
                    .ok()
                    .flatten()
                    .is_some_and(|(_, oid)| {
                        crate::session::checkout::is_ancestor(&root, &tip, &oid).unwrap_or(false)
                    })
                    && !crate::session::checkout::branch_upstream_set(&root, &id).unwrap_or(true);
                if still_proven {
                    Some(tip.clone())
                } else {
                    None
                }
            }
            None => None,
        };
        let checked_out = crate::session::checkout::branch_checked_out(&root, &branch_name)
            .map_err(DeleteError::io)?;
        match (delete_it, checked_out) {
            (Some(expected), false) => {
                let conditional =
                    crate::session::checkout::delete_branch_conditional(&root, &id, &expected)
                        .map_err(DeleteError::io)?;
                if conditional.deleted {
                    if checkout_report.upstream_set
                        && let Err(error) =
                            crate::session::checkout::remove_branch_config(&root, &id)
                    {
                        // The branch is already gone; the stale config
                        // section is a reported warning, not a swallowed
                        // log line.
                        warnings.push(format!(
                            "branch {branch_name} was deleted but its upstream config section could not be removed: {error}"
                        ));
                    }
                } else {
                    // (b) the conditional delete failed: someone moved the
                    // tip or a lock file is in the way. The new tip is
                    // never deleted; the branch is retained and reported.
                    let current_tip =
                        crate::session::checkout::branch_tip(&root, &id).unwrap_or(None);
                    let detail = if conditional.stderr.is_empty() {
                        String::new()
                    } else {
                        format!("（git: {}）", conditional.stderr)
                    };
                    retained = Some(RetainedBranch {
                        name: branch_name.clone(),
                        tip: current_tip,
                        reason: format!(
                            "按 OID 条件删除失败{detail}：分支 tip 已被外部改写或引用被锁定；新 tip 没有被删除"
                        ),
                        title: metadata.title.clone(),
                    });
                }
            }
            (Some(_), true) => {
                retained = Some(RetainedBranch {
                    name: branch_name.clone(),
                    tip: crate::session::checkout::branch_tip(&root, &id).unwrap_or(None),
                    reason: "分支仍被其他 worktree 检出，未删除".into(),
                    title: metadata.title.clone(),
                });
            }
            (None, _) => {
                let reason = if confirm == Some(DeleteBranchChoice::Keep) {
                    Some("按要求保留分支")
                } else if !checkout_report.proven {
                    Some("分支未证明已合入且未选择删除，保留")
                } else {
                    // A proven branch whose re-verification failed: the
                    // ancestry, upstream or checkout facts changed since
                    // the digest was confirmed.
                    Some(
                        "删除前复查不再满足已合入条件（祖先关系、upstream 或检出状态已变化），保留",
                    )
                };
                if let Some(reason) = reason {
                    retained = Some(RetainedBranch {
                        name: branch_name.clone(),
                        tip: crate::session::checkout::branch_tip(&root, &id).unwrap_or(None),
                        reason: reason.into(),
                        title: metadata.title.clone(),
                    });
                }
            }
        }
    }
    // 3. The session itself. `SessionGuard::delete` renames before
    //    sweeping; a rename failure leaves the session retryable, a sweep
    //    failure reports the leftover path.
    match guard.delete() {
        Ok(GuardDeleteOutcome::Removed) => {
            let _hold = hold;
            Ok(DeleteOutcome {
                deleted: true,
                report: None,
                retained_branch: retained,
                leftover: None,
                warnings,
            })
        }
        Ok(GuardDeleteOutcome::Leftover { path, error }) => {
            warnings.push(format!(
                "session content survives at {}: {error}",
                path.display()
            ));
            let _hold = hold;
            Ok(DeleteOutcome {
                deleted: true,
                report: None,
                retained_branch: retained,
                leftover: Some(path.to_string_lossy().into_owned()),
                warnings,
            })
        }
        Err(error) => Err(DeleteError::io(io::Error::other(format!(
            "the checkout is gone but the session itself could not be deleted: {error}; \
             retry the deletion — the next inspection will report the checkout as gone"
        )))),
    }
}
