use super::{
    ConcurrencyGroup, ParameterType, StopClass, Tool, ToolFuture, ToolParameter, file_walk,
};
use crate::tool::ToolError;
use crate::tool::workspace::Workspace;
use globset::Glob;
use serde::Deserialize;
const MAX_RESULTS: usize = 500;
const MAX_OUTPUT: usize = 64 * 1024;
const FOOTER_RESERVE: usize = 256;
pub(crate) struct ListFilesTool {
    workspace: Workspace,
    context: Option<crate::context::SharedContext>,
}
impl ListFilesTool {
    pub(crate) fn new(workspace: Workspace) -> Self {
        Self {
            workspace,
            context: None,
        }
    }
    pub(crate) fn with_context(mut self, context: crate::context::SharedContext) -> Self {
        self.context = Some(context);
        self
    }
}
#[derive(Deserialize)]
struct Arguments {
    path: Option<String>,
    pattern: Option<String>,
    recursive: Option<bool>,
    include_hidden: Option<bool>,
    include_ignored: Option<bool>,
    limit: Option<usize>,
}
impl Tool for ListFilesTool {
    fn name(&self) -> &str {
        "list_files"
    }
    fn description(&self) -> &str {
        "Browse a directory and return absolute paths. Honors .ignore, .gitignore, repository excludes and parent ignore files by default (global ignore disabled); use include_hidden/include_ignored to opt in. Directly specified symlinks resolve; descendant symlinks are skipped. Reports incomplete results when capped."
    }
    fn parameters(&self) -> Vec<ToolParameter> {
        vec![
            ToolParameter {
                name: "path".into(),
                description: "Directory path (absolute or workspace-relative, default .).".into(),
                parameter_type: ParameterType::String,
                required: false,
            },
            ToolParameter {
                name: "pattern".into(),
                description: "Optional glob, for example **/*.rs.".into(),
                parameter_type: ParameterType::String,
                required: false,
            },
            ToolParameter {
                name: "recursive".into(),
                description: "Include descendants.".into(),
                parameter_type: ParameterType::Boolean,
                required: false,
            },
            ToolParameter {
                name: "include_hidden".into(),
                description: "Include hidden files and directories.".into(),
                parameter_type: ParameterType::Boolean,
                required: false,
            },
            ToolParameter {
                name: "include_ignored".into(),
                description: "Include .gitignore-excluded files.".into(),
                parameter_type: ParameterType::Boolean,
                required: false,
            },
            ToolParameter {
                name: "limit".into(),
                description: "Positive maximum result count.".into(),
                parameter_type: ParameterType::Integer,
                required: false,
            },
        ]
    }
    fn stop_class(&self, _tool_call: &crate::context::exchange::ToolCall) -> StopClass {
        StopClass::Abandonable
    }

    fn concurrency_group(&self) -> Option<ConcurrencyGroup> {
        Some(ConcurrencyGroup::ReadOnly)
    }

    fn execute_cancellable<'a>(
        &'a self,
        tool_call: &'a crate::context::exchange::ToolCall,
        claim: crate::stop_gate::AbandonClaim,
    ) -> ToolFuture<'a> {
        Box::pin(async move {
            let workspace = self.workspace.clone();
            let arguments = tool_call.arguments.clone();
            // Cap evaluation before the blocking thread starts; the thread
            // itself never touches the context lock.
            let cap = super::result_output_cap(self.context.as_ref(), MAX_OUTPUT)?;
            let cancel = claim.cancel.clone();
            tokio::task::spawn_blocking(move || {
                let _claim = claim;
                Self::list(&workspace, &arguments, Some(&cancel), cap)
            })
            .await
            .map_err(|e| ToolError::Execution(format!("list_files task failed: {e}")))?
        })
    }

    fn execute<'a>(&'a self, arguments: &'a str) -> ToolFuture<'a> {
        Box::pin(async move {
            let cap = super::result_output_cap(self.context.as_ref(), MAX_OUTPUT)?;
            Self::list(&self.workspace, arguments, None, cap)
        })
    }
}

impl ListFilesTool {
    pub(crate) fn list(
        workspace: &Workspace,
        arguments: &str,
        cancel: Option<&std::sync::atomic::AtomicBool>,
        cap: usize,
    ) -> Result<String, ToolError> {
        let a: Arguments = serde_json::from_str(arguments).map_err(|e| {
            ToolError::InvalidArguments(format!("invalid list_files arguments: {e}"))
        })?;
        let requested = a.path.as_deref().unwrap_or(".");
        let root = workspace.resolve_existing_path(requested)?;
        if !root.is_dir() {
            return Err(ToolError::InvalidArguments(format!(
                "path is not a directory: {requested}"
            )));
        }
        let count_limit = a.limit.unwrap_or(200);
        if count_limit == 0 {
            return Err(ToolError::InvalidArguments("limit must be positive".into()));
        }
        let count_limit = count_limit.min(MAX_RESULTS);
        let matcher = a
            .pattern
            .as_deref()
            .map(|p| {
                Glob::new(p)
                    .map(|g| g.compile_matcher())
                    .map_err(|e| ToolError::InvalidArguments(format!("invalid glob: {e}")))
            })
            .transpose()?;
        let (all, scan_truncated) = file_walk::collect(
            &root,
            a.include_hidden.unwrap_or(false),
            a.include_ignored.unwrap_or(false),
            a.recursive.unwrap_or(false),
            cancel,
        )?;
        let mut items = Vec::new();
        for p in all {
            let rel = p.strip_prefix(&root).unwrap_or(&p);
            if !a.recursive.unwrap_or(false) && rel.components().count() > 1 {
                continue;
            }
            let text = rel.to_string_lossy().replace('\\', "/");
            if matcher.as_ref().is_some_and(|g| !g.is_match(&text)) {
                continue;
            }
            let meta = std::fs::symlink_metadata(&p).map_err(|e| {
                ToolError::Execution(format!("failed to inspect {}: {e}", p.display()))
            })?;
            items.push(format!(
                "{}{}",
                p.display(),
                if meta.is_dir() { "/" } else { "" }
            ));
        }
        let result_truncated = items.len() > count_limit;
        items.truncate(count_limit);
        let mut out = format!("Entries under {}:\n", root.display());
        let mut used = out.len();
        let mut shown = 0;
        let mut output_truncated = false;
        for item in items {
            let add = format!("{item}\n");
            if used + add.len() + FOOTER_RESERVE > cap {
                // One entry that cannot fit even an empty listing is a
                // budget failure, never a truncated fragment nor the
                // empty-result illusion.
                if shown == 0 {
                    return Err(ToolError::Execution(format!(
                        "BudgetExceeded: the first entry needs {} bytes but this result may take {cap}; compress context first",
                        used + add.len() + FOOTER_RESERVE
                    )));
                }
                output_truncated = true;
                break;
            }
            used += add.len();
            out.push_str(&add);
            shown += 1;
        }
        if shown == 0 {
            out.push_str("No entries found.\n");
        }
        if scan_truncated || result_truncated || output_truncated {
            out.push_str(&format!(
                    "[truncated: scan_limit={}, result_limit={}, output_limit={} bytes; narrow path or pattern]\n",
                    scan_truncated, result_truncated, output_truncated
                ));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    /// Temp trees are removed even when an assertion panics midway.
    struct TempTree(std::path::PathBuf);
    impl TempTree {
        fn create(prefix: &str) -> Self {
            let base = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&base).unwrap();
            // The workspace canonicalizes its root (on macOS /tmp and /var
            // are symlinks), so byte arithmetic uses the canonical path.
            Self(std::fs::canonicalize(&base).unwrap())
        }
    }
    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// One entry that cannot fit even an empty listing is a budget
    /// failure, never a truncated fragment nor the empty-result illusion.
    #[test]
    fn first_entry_exceeding_cap_errors_instead_of_empty_listing() {
        let tree = TempTree::create("ruagent-list-t");
        let root = tree.0.clone();
        // One flat entry whose NAME alone (255 bytes, the filesystem's
        // NAME_MAX) already dwarfs the 512-byte cap. The budget check
        // totals header + entry + footer reserve = 529 + 2 * root.len()
        // bytes, which exceeds 512 for EVERY root — even a one-byte root —
        // so the outcome cannot depend on the length of $TMPDIR.
        let name = "f".repeat(255);
        std::fs::write(root.join(&name), "x").unwrap();
        let workspace = crate::tool::workspace::Workspace::new(&root).unwrap();
        let err = super::ListFilesTool::list(&workspace, r#"{"path":"."}"#, None, 512)
            .expect_err("the first entry cannot fit the page");
        let message = err.to_string();
        assert!(
            message.contains("BudgetExceeded"),
            "the failure names the budget: {message}"
        );
        // The reported requirement is exact: one "Entries under {root}:\n"
        // header, one "{root}/{name}\n" entry, 256 bytes of footer reserve.
        let needed =
            "Entries under :\n".len() + root.as_os_str().len() * 2 + name.len() + "/\n".len() + 256;
        assert!(needed > 512, "the cap is exceeded for any root: {needed}");
        assert!(
            message.contains(&format!("needs {needed} bytes")),
            "the failure reports the exact requirement {needed}: {message}"
        );
    }

    /// Normal small listings are unaffected: everything fits, footer absent.
    #[test]
    fn small_listing_complete() {
        let tree = TempTree::create("ruagent-list-ok");
        let root = tree.0.clone();
        std::fs::write(root.join("a.txt"), "x").unwrap();
        let workspace = crate::tool::workspace::Workspace::new(&root).unwrap();
        let out =
            super::ListFilesTool::list(&workspace, r#"{"path":"."}"#, None, 64 * 1024).unwrap();
        assert!(out.contains("a.txt"), "{out}");
        assert!(!out.contains("output_limit=true"), "{out}");
    }
}
