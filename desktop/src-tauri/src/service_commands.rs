//! Tauri commands for the managed-daemon service (plan nov29-mac-service).
//! Destructive actions (stop/restart/reregister) ALWAYS
//! pass through a native confirmation dialog — the WebView cannot skip it,
//! and `daemon/shutdown` itself is blocked in `kernel_request`.
//!
//! Confirmation semantics: the object being confirmed is bound (the pinned
//! connection for stops and re-registration) and
//! re-verified AFTER the dialog — consent never travels across instances
//! or facts. Counts are never defaulted to zero: unknown is displayed as
//! unknown. The op lock serializes the mutating half natively.

use serde_json::{Value, json};
use std::sync::Mutex;
use tauri::{AppHandle, Manager, State};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

use crate::control::ControlConn;
use crate::service::{ActivitySnapshot, Service, ServiceState};

fn shell_error(code: &str, message: impl Into<String>) -> Value {
    json!({"code": -32000, "message": message.into(), "data": {"code": code}})
}

/// Native confirmation; returns true only on the confirm button.
async fn confirm(
    app: &AppHandle,
    title: &str,
    message: &str,
    confirm_label: &str,
) -> Result<bool, Value> {
    let (answer, answered) = tokio::sync::oneshot::channel();
    let mut dialog = app
        .dialog()
        .message(message.to_owned())
        .title(title.to_owned())
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom(
            confirm_label.to_owned(),
            crate::lang::tr("取消"),
        ));
    if let Some(window) = app.get_webview_window("main") {
        dialog = dialog.parent(&window);
    }
    dialog.show(move |confirmed| {
        let _waiter_gone = answer.send(confirmed);
    });
    answered
        .await
        .map_err(|_| shell_error("SHELL_REFUSED", crate::lang::tr("确认框没有返回结果")))
}

/// Runs a service operation on a blocking thread (SMAppService and
/// launchctl calls are synchronous; the daemon socket is blocking).
async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, Value> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|error| shell_error("SERVICE_ERROR", crate::lang::tr_args("服务操作线程失败：{{v0}}", &[&error.to_string()])))?
        .map_err(|error| shell_error("SERVICE_ERROR", error))
}

#[tauri::command]
pub async fn service_get_state(service: State<'_, Service>) -> Result<ServiceState, Value> {
    blocking({
        let service = service.inner().clone_handle();
        move || Ok::<ServiceState, String>(service.collect_state())
    })
    .await
}

#[tauri::command]
pub async fn service_open_login_items(service: State<'_, Service>) -> Result<(), Value> {
    service.open_login_items();
    Ok(())
}

#[tauri::command]
pub async fn service_set_launch_at_login(
    service: State<'_, Service>,
    enabled: bool,
) -> Result<ServiceState, Value> {
    blocking({
        let service = service.inner().clone_handle();
        move || service.set_launch_at_login(enabled)
    })
    .await
}

#[tauri::command]
pub async fn service_request_start(service: State<'_, Service>) -> Result<ServiceState, Value> {
    blocking({
        let service = service.inner().clone_handle();
        move || service.start()
    })
    .await
}

fn activity_text(snapshot: &ActivitySnapshot) -> String {
    let tr = crate::lang::tr_args;
    let mut message = String::new();
    if snapshot.active_sessions > 0 {
        message.push_str(&tr(
            "确认时点有 {{v0}} 个会话存在真实活动：\n",
            &[&snapshot.active_sessions.to_string()],
        ));
        for line in snapshot.details.iter().take(8) {
            message.push_str(&format!("· {line}\n"));
        }
    } else {
        message.push_str(&tr("确认时点没有会话在运行任务。\n", &[]));
    }
    if snapshot.starting_sessions > 0 {
        message.push_str(&tr(
            "另有 {{v0}} 个会话正在创建中（创建中的会话单独计数，不算在上面 {{v1}} 个内）。\n",
            &[
                &snapshot.starting_sessions.to_string(),
                &snapshot.active_sessions.to_string(),
            ],
        ));
    }
    if snapshot.remote_connections > 0 {
        message.push_str(&tr(
            "当前有 {{v0}} 台设备连接。\n",
            &[&snapshot.remote_connections.to_string()],
        ));
    }
    message
}

/// Shared stop/restart flow: observe on one pinned control connection →
/// native confirmation with the real counts (or an explicit "unknown",
/// never zero) → SAME connection commands. The connection is the bound
/// object of the consent: `stop_with_conn` re-verifies instance identity
/// on it after the dialog, so approval never crosses instances.
async fn stop_flow(
    app: &AppHandle,
    service: &Service,
    restart: bool,
) -> Result<ServiceState, Value> {
    let observed = blocking({
        let service = service.clone_handle();
        move || service.observe_for_stop()
    })
    .await;
    let (conn, snapshot) = match observed {
        Ok(pair) => pair,
        Err(error) => {
            // No connection at all: there is no object to bind consent
            // to. The correct behavior is to abort with guidance — never
            // to confirm-and-reconnect (a fresh connection could be a
            // different instance than the one the user consented to).
            return Err(error);
        }
    };
    let action = crate::lang::tr(if restart { "仍然重启" } else { "仍然停止" });
    let (title, message) = match &snapshot {
        Some(snapshot) => {
            let title = if snapshot.active_sessions > 0 {
                crate::lang::tr_args("还有 {{v0}} 个会话有任务在运行", &[&snapshot.active_sessions.to_string()])
            } else if snapshot.starting_sessions > 0 {
                crate::lang::tr_args("有 {{v0}} 个会话正在创建中", &[&snapshot.starting_sessions.to_string()])
            } else {
                crate::lang::tr("停止后台")
            };
            let mut message = activity_text(snapshot);
            message.push_str(&crate::lang::tr(
                "停止期间，已连接的 iPhone 将暂时断开，重连后恢复；也会停止确认期间新开始的任务。",
            ));
            (title, message)
        }
        None => (
            crate::lang::tr("无法确认是否有任务在运行"),
            crate::lang::tr_args(
                "后台连接正常，但活动普查应答不可用。计数未知——这不是零。{{v0}}将正常关闭后台（取消 worker 并等待收尾），手机将暂时断开。",
                &[&action],
            ),
        ),
    };
    if !confirm(app, &title, &message, &action).await? {
        return Err(shell_error("SHELL_CANCELLED", crate::lang::tr("已取消")));
    }
    // The pinned connection travels into the blocking operation; identity
    // re-verification on THIS connection happens inside stop_with_conn.
    let cell: Mutex<Option<ControlConn>> = Mutex::new(Some(conn));
    blocking({
        let service = service.clone_handle();
        move || {
            let conn = cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .ok_or_else(|| crate::lang::tr("内部错误：控制连接丢失"))?;
            service.stop_with_conn(conn, restart)
        }
    })
    .await
}

#[tauri::command]
pub async fn service_request_stop(
    app: AppHandle,
    service: State<'_, Service>,
) -> Result<ServiceState, Value> {
    stop_flow(&app, &service, false).await
}

#[tauri::command]
pub async fn service_request_restart(
    app: AppHandle,
    service: State<'_, Service>,
) -> Result<ServiceState, Value> {
    stop_flow(&app, &service, true).await
}

#[tauri::command]
pub async fn service_repair_prefs(
    app: AppHandle,
    service: State<'_, Service>,
) -> Result<ServiceState, Value> {
    let confirmed = confirm(
        &app,
        &crate::lang::tr("修复后台服务配置"),
        &crate::lang::tr("配置文件已损坏。修复将重置为默认配置（丢失登记记录；不影响后台数据目录本身）。继续吗？"),
        &crate::lang::tr("修复"),
    )
    .await?;
    if !confirmed {
        return Err(shell_error("SHELL_CANCELLED", crate::lang::tr("已取消")));
    }
    blocking({
        let service = service.inner().clone_handle();
        move || service.repair_prefs()
    })
    .await
}

#[tauri::command]
pub async fn service_reregister(
    app: AppHandle,
    service: State<'_, Service>,
) -> Result<ServiceState, Value> {
    // The confirmation is bound to THE observed instance: the pinned
    // connection itself travels into the locked operation — the re-check
    // and the stop run on exactly the connection the user consented to,
    // never a freshly connected (possibly different) instance. An
    // observation FAILURE is unknown, never "not running".
    let (observed, home) = blocking({
        let service = service.inner().clone_handle();
        move || {
            let observed = service.observe_for_update()?;
            Ok((observed, service.collect_state().home))
        }
    })
    .await?;
    let mut message = crate::lang::tr(
        "更新会重新登记并启动当前应用内的后台，手机将暂时断开，空闲会话将关闭。确认后会再次检查活动。旧后台没有原子空闲关闭能力，最后一次检查后新启动的并发任务仍有中断风险。\n",
    );
    if let Some((conn, snapshot)) = &observed {
        message.push_str(&crate::lang::tr_args(
            "后台 {{v0}} / 构建 {{v1}} / 协议 {{v2}} / pid {{v3}}\n桌面构建 {{v4}} / 协议 {{v5}}\n",
            &[
                &conn.kernel_version,
                &crate::control::short_build(conn.build_id.as_deref()),
                &conn.protocol_version.to_string(),
                &conn.pid.to_string(),
                &crate::control::short_build(crate::service::expected_build()),
                &crate::protocol_generated::PROTOCOL_VERSION.to_string(),
            ],
        ));
        message.push_str(&activity_text(snapshot));
    } else {
        message.push_str(&crate::lang::tr("已确认后台无服务、实例锁空闲且 launchd 无 pid。将修复登记并启动。\n"));
    }
    message.push_str(&crate::lang::tr_args(
        "数据目录 {{v0}}",
        &[home.as_deref().unwrap_or(&crate::lang::tr("未知"))],
    ));
    if !confirm(&app, &crate::lang::tr("更新并启动后台"), &message, &crate::lang::tr("更新并启动")).await? {
        return Err(shell_error("SHELL_CANCELLED", crate::lang::tr("已取消")));
    }
    blocking({
        let service = service.inner().clone_handle();
        move || {
            service.reregister_with_conn(observed.map(|(conn, _)| {
                let pid = conn.pid;
                (conn, pid)
            }))
        }
    })
    .await
}
