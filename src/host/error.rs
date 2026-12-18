use super::undo::UndoRefusal;

/// Why a `SessionHost` call was refused or failed. The messages are the
/// terminal's existing texts; the app-server maps the variants to protocol
/// error codes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HostError {
    TurnRunning,
    AdminRunning,
    /// A turn or worker operation is running (calls that need the idle model).
    Busy,
    /// A turn task failed; the model and tools are gone.
    Failed,
    /// `stop` with nothing running.
    NotRunning,
    /// `turn/stop` target did not match the currently running turn/admin op.
    TurnMismatch {
        current_turn_id: Option<String>,
        current_admin_op_id: Option<String>,
    },
    /// The operation needs the user's explicit confirmation; the counts
    /// of records it would hide come from the daemon's error data (T3).
    ConfirmationRequired {
        hidden_thinking: usize,
        hidden_reasoning: usize,
    },
    /// `close` began or finished.
    Closing,
    /// The latest turn cannot be undone.
    UndoRefused(UndoRefusal),
    Other(String),
}

impl std::fmt::Display for HostError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::TurnRunning => "a turn is running",
            Self::AdminRunning => "a worker operation is running",
            Self::Busy => "a turn or worker operation is running",
            Self::Failed => "the session failed and cannot continue",
            Self::NotRunning => "no turn or worker operation is running",
            Self::TurnMismatch { .. } => "stop target does not match the active operation",
            Self::ConfirmationRequired { .. } => {
                "the switch needs confirmation (it would hide records)"
            }
            Self::Closing => "the session is closing",
            Self::UndoRefused(refusal) => return write!(formatter, "{refusal}"),
            Self::Other(message) => message,
        })
    }
}

impl std::error::Error for HostError {}
