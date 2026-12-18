use crate::tool::{Tool, WorkAgentRunner, WorkAgentTool};
use std::path::Path;
use std::sync::Arc;

/// Starts a worker directly, as the terminal's `/worker run` and the
/// protocol's `worker/run` do: the same `work_agent` tool the model calls,
/// in the session's working directory.
pub(crate) async fn run_worker(
    runner: Arc<WorkAgentRunner>,
    cwd: &Path,
    profile: &str,
    task_id: &str,
    prompt: &str,
) -> Result<String, String> {
    let workspace =
        crate::tool::workspace::Workspace::new(cwd).map_err(|error| error.to_string())?;
    let tool = WorkAgentTool::new(runner, workspace);
    let arguments = serde_json::json!({
        "worker_profile": profile,
        "task_id": task_id,
        "prompt": prompt,
    });
    tool.execute(&arguments.to_string())
        .await
        .map_err(|error| error.to_string())
}
