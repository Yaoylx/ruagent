//! Request handlers, grouped by area. They take typed params and return
//! typed results; `connection::dispatch` does the encoding.

pub(crate) mod daemon;
pub(crate) mod dream;
pub(crate) mod notify;
pub(crate) mod sessions;
pub(crate) mod turns;
pub(crate) mod workers;

use crate::host::HostError;
use crate::protocol::{ErrorCode, RpcError};

/// Host refusals as protocol errors.
pub(crate) fn host_error(error: HostError) -> RpcError {
    let code = match &error {
        HostError::TurnRunning | HostError::AdminRunning | HostError::Busy => {
            ErrorCode::TurnRunning
        }
        HostError::NotRunning => ErrorCode::NotRunning,
        HostError::TurnMismatch { .. } => ErrorCode::TurnMismatch,
        HostError::UndoRefused(_) => ErrorCode::UndoRefused,
        HostError::ConfirmationRequired { .. } => ErrorCode::ConfirmationRequired,
        HostError::Closing => ErrorCode::SessionNotHosted,
        HostError::Failed | HostError::Other(_) => ErrorCode::KernelError,
    };
    let mut rpc = RpcError::server(code, error.to_string());
    if let HostError::TurnMismatch {
        current_turn_id,
        current_admin_op_id,
    } = error
        && let Some(data) = rpc.data.as_mut()
    {
        data.current_turn_id = current_turn_id;
        data.current_admin_op_id = current_admin_op_id;
    }
    rpc
}

/// `InvalidInput` (a malformed key or id) as `INVALID_PARAMS`, anything else
/// as `KERNEL_ERROR` with the original text.
pub(crate) fn io_error(error: std::io::Error) -> RpcError {
    if error.kind() == std::io::ErrorKind::InvalidInput {
        RpcError::invalid_params(error.to_string())
    } else {
        RpcError::kernel(error)
    }
}
