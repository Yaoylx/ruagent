//! Notification capability and registration methods (protocol v7, plan
//! stop-notifications). `notify/status` is the single honest source both
//! settings UIs render; `notify/setMacBanner` is local-only, the device
//! push methods remote-only. Everything reported here is derived from the
//! live state — never cached capability guesses.

use crate::app_server::connection::{Auth, Connection};
use crate::notify::apns::ApnsReadiness;
use crate::protocol::*;

fn center(connection: &Connection) -> Option<std::sync::Arc<crate::notify::deliver::NotifyCenter>> {
    connection.server.notify_center()
}

/// The macOS banner state as this connection should present it.
fn mac_banner_state(connection: &Connection) -> MacBannerState {
    if connection.is_remote() {
        return MacBannerState::Remote;
    }
    let Some(center) = center(connection) else {
        // No notifier at all (stdio sidecar): same honest reporting as a
        // CLI install — there is no daemon-backed banner delivery.
        return MacBannerState::UnavailableCli;
    };
    if center.state.is_none() {
        return MacBannerState::StateCorrupt;
    }
    if !center.mac_available {
        return MacBannerState::UnavailableCli;
    }
    let enabled = center
        .state
        .as_ref()
        .map(|state| state.mac_banner_enabled())
        .unwrap_or(false);
    if enabled {
        MacBannerState::Enabled
    } else {
        MacBannerState::Disabled
    }
}

fn apns_status(connection: &Connection) -> crate::protocol::ApnsState {
    use crate::protocol::ApnsState;
    let Some(center) = center(connection) else {
        return ApnsState::Unconfigured;
    };
    // Section-level parse problems surface as error even before any
    // field inspection; otherwise the sender's shape decides.
    if let Some(error) = &center.apns_config_error {
        return ApnsState::Error {
            detail: error.clone(),
        };
    }
    match &center.apns {
        None => ApnsState::Unconfigured,
        Some(sender) => {
            // A deterministic failure observed at send time outranks the
            // static shape: the configuration is complete but KNOWN
            // broken for this daemon run.
            if let Some(error) = sender.fatal_error() {
                return ApnsState::Error {
                    // The failure is deterministic for this process
                    // (the key content was read once and failed) —
                    // fixing the file cannot un-break the running
                    // daemon, so the detail says exactly what does.
                    detail: format!(
                        "{error} — after fixing the key, restart the service the way it was originally started (a managed desktop install: 设置 → 后台服务 → 正常重启) for it to take effect"
                    ),
                };
            }
            match sender.readiness() {
                ApnsReadiness::Ready => ApnsState::Ready,
                ApnsReadiness::Unconfigured => ApnsState::Unconfigured,
                ApnsReadiness::Incomplete { missing } => ApnsState::Incomplete {
                    missing: missing.iter().map(|field| field.to_string()).collect(),
                },
                // The detail describes the problem class only; it never
                // carries key material, tokens or paths.
                ApnsReadiness::Error(error) => ApnsState::Error { detail: error },
            }
        }
    }
}

/// The machine-level capability object of `access/status.notify`.
pub(crate) fn access_notify(connection: &Connection) -> AccessNotifyStatus {
    AccessNotifyStatus {
        mac_banner: mac_banner_state(connection),
        apns: apns_status(connection),
    }
}

fn push_state(connection: &Connection) -> (Option<bool>, Option<bool>) {
    let device_id = match connection.auth() {
        Some(Auth::Remote { device_id }) => device_id,
        _ => return (None, None),
    };
    let Some(center) = center(connection) else {
        return (Some(false), Some(false));
    };
    let Some(state) = &center.state else {
        return (Some(false), Some(false));
    };
    match state.device(&device_id) {
        // "Registered" means a CARRIER exists — a tokenless row (never
        // registered, unregistered, dead token, capability-only
        // refresh) is not a registration, though its preference facts
        // still answer truthfully.
        Some(push) => (Some(push.token.is_some()), Some(push.enabled)),
        None => (Some(false), Some(false)),
    }
}

pub(crate) fn notify_status(connection: &Connection) -> Result<NotifyStatusResult, RpcError> {
    let (push_registered, push_enabled) = push_state(connection);
    Ok(NotifyStatusResult {
        mac_banner: mac_banner_state(connection),
        apns: apns_status(connection),
        push_registered,
        push_enabled,
    })
}

/// `notify/setMacBanner` (local-only; the remote whitelist lacks it):
/// the machine-wide banner switch, persisted in notify-state.json.
pub(crate) fn set_mac_banner(
    connection: &Connection,
    params: NotifySetMacBannerParams,
) -> Result<NotifyStatusResult, RpcError> {
    let center = center(connection).ok_or_else(|| {
        RpcError::server(
            ErrorCode::KernelError,
            "this server has no notification state",
        )
    })?;
    let state = center.state.as_ref().ok_or_else(|| {
        RpcError::server(
            ErrorCode::KernelError,
            "the notification state file is corrupt; repair or remove notify-state.json first",
        )
    })?;
    state
        .set_mac_banner(params.enabled)
        .map_err(RpcError::kernel)?;
    notify_status(connection)
}

/// Validates the APNs device token shape: hex, 32–200 bytes worth of
/// digits. Anything else is a client bug, not a registration.
fn valid_token(token: &str) -> bool {
    (64..=400).contains(&token.len())
        && token.len() % 2 == 0
        && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// `device/pushRegister` (remote): registers or rotates the calling
/// device's APNs token. The device identity is the connection's
/// authenticated id — a token can never be registered for another device.
pub(crate) fn push_register(
    connection: &Connection,
    params: DevicePushRegisterParams,
) -> Result<NotifyStatusResult, RpcError> {
    let device_id = match connection.auth() {
        Some(Auth::Remote { device_id }) => device_id,
        _ => {
            return Err(RpcError::server(
                ErrorCode::NotAuthorized,
                "push registration is a remote-device method",
            ));
        }
    };
    if let Some(token) = params.token.as_deref()
        && !valid_token(token)
    {
        return Err(RpcError::invalid_params("invalid APNs device token"));
    }
    let center = center(connection).ok_or_else(|| {
        RpcError::server(
            ErrorCode::KernelError,
            "this server has no notification state",
        )
    })?;
    let state = center.state.as_ref().ok_or_else(|| {
        RpcError::server(
            ErrorCode::KernelError,
            "the notification state file is corrupt; repair or remove notify-state.json first",
        )
    })?;
    if let Some(token) = params.token.as_deref() {
        state
            .register_device(
                &device_id,
                token,
                params.enabled,
                params.push_capable,
                crate::notify::notify_clock().map_err(RpcError::kernel)?,
            )
            .map_err(RpcError::kernel)?;
    } else {
        // Capability-only: a plain build overwriting a push-capable
        // install reports the fact — the carrier token (and the user's
        // preference) stay exactly as they were.
        state
            .refresh_capability(&device_id, params.push_capable)
            .map_err(RpcError::kernel)?;
    }
    // Close the revoke/register race with the truth being authoritative:
    // if this device was revoked WHILE the write above was in flight,
    // the revoke's own deletion may have run before the row existed.
    // Re-checking AFTER the write catches exactly that interleaving —
    // and the revoke path re-checking after ITS delete covers the
    // opposite one, so no zombie registration survives either order.
    if let Some(daemon) = connection.server.daemon()
        && daemon.is_revoked(&device_id)
    {
        let _ = state.remove_device(&device_id);
    }
    notify_status(connection)
}

/// `device/pushUnregister` (remote): the explicit end of push delivery
/// for this connection's own device — the registration row is removed,
/// NOT the preference flipped. After it there is no carrier token at
/// all: the device receives the live foreground channel when connected,
/// exactly like a never-registered one.
pub(crate) fn push_unregister(connection: &Connection) -> Result<NotifyStatusResult, RpcError> {
    if !matches!(connection.auth(), Some(Auth::Remote { .. })) {
        return Err(RpcError::server(
            ErrorCode::NotAuthorized,
            "push unregistration is a remote-device method",
        ));
    }
    let center = center(connection).ok_or_else(|| {
        RpcError::server(
            ErrorCode::KernelError,
            "this server has no notification state",
        )
    })?;
    let state = center.state.as_ref().ok_or_else(|| {
        RpcError::server(
            ErrorCode::KernelError,
            "the notification state file is corrupt; repair or remove notify-state.json first",
        )
    })?;
    let device_id = match connection.auth() {
        Some(Auth::Remote { device_id }) => device_id,
        _ => unreachable!("checked above"),
    };
    state
        .unregister_device(&device_id)
        .map_err(RpcError::kernel)?;
    notify_status(connection)
}

/// `device/pushEnabled` (remote): the device owner's own push switch,
/// persisted server-side so the choice survives reinstalls.
pub(crate) fn push_enabled(
    connection: &Connection,
    params: DevicePushEnabledParams,
) -> Result<NotifyStatusResult, RpcError> {
    if !matches!(connection.auth(), Some(Auth::Remote { .. })) {
        return Err(RpcError::server(
            ErrorCode::NotAuthorized,
            "the push switch is a remote-device method",
        ));
    }
    let center = center(connection).ok_or_else(|| {
        RpcError::server(
            ErrorCode::KernelError,
            "this server has no notification state",
        )
    })?;
    let state = center.state.as_ref().ok_or_else(|| {
        RpcError::server(
            ErrorCode::KernelError,
            "the notification state file is corrupt; repair or remove notify-state.json first",
        )
    })?;
    state
        .set_device_enabled(
            &match connection.auth() {
                Some(Auth::Remote { device_id }) => device_id,
                _ => unreachable!("checked above"),
            },
            params.enabled,
        )
        .map_err(RpcError::kernel)?;
    notify_status(connection)
}
