use std::fmt;
#[derive(Debug)]
pub(crate) enum ToolError {
    UnknownTool,
    InvalidArguments(String),
    Execution(String),
    Denied,
    /// The call never ran: the user stopped the turn before it started.
    StoppedByUser(Option<crate::stop_gate::StopCause>),
    /// A read-only call was running when the stop arrived: it was left in
    /// the background at its next cooperative checkpoint; nothing was
    /// persisted for it.
    Abandoned(crate::stop_gate::StopCause),
    /// Another abandoned read-only call is still in the background; this
    /// call did not run at all.
    AbandonedBusy,
}
impl fmt::Display for ToolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ToolError::UnknownTool => {
                write!(formatter, "unknown tool")
            }
            ToolError::InvalidArguments(message) => {
                write!(formatter, "{}", message)
            }
            ToolError::Execution(message) => {
                write!(formatter, "{}", message)
            }
            ToolError::Denied => {
                write!(formatter, "tool call denied by user")
            }
            ToolError::StoppedByUser(cause) => {
                // Structured like every stopped-result payload: the
                // result writer embeds this JSON as the call's output
                // (§3.3: a call that never started, cause and stage).
                write!(
                    formatter,
                    "{{\"error\":\"StoppedByUser\",\"cause\":\"{}\",\"stage\":\"not_started\",\"executed\":false,\"committed\":false,\"message\":\"the user stopped the turn before this tool call ran; it was not executed\"}}",
                    cause.map_or("unknown", crate::stop_gate::StopCause::as_str)
                )
            }
            ToolError::Abandoned(cause) => {
                write!(
                    formatter,
                    "{{\"error\":\"StoppedByUser\",\"cause\":\"{}\",\"stage\":\"abandoned_running\",\"read_only\":true,\"committed\":false}}",
                    cause.as_str()
                )
            }
            ToolError::AbandonedBusy => {
                write!(
                    formatter,
                    "{{\"error\":\"StoppedByUser\",\"stage\":\"abandoned_still_running\",\"message\":\"an earlier abandoned read-only call is still in the background; this call was not executed\"}}"
                )
            }
        }
    }
}

impl std::error::Error for ToolError {}
