use axum::http::{HeaderValue, Request};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use common::config::{HostConfig, HostWhatsAppProvider};
use common::logging::LoggingHandle;
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::gateway::{
    ensure_channel_allowed, gateway_pair_start_handler, gateway_pair_verify_handler,
    gateway_status_handler, soul_guard_decision_handler, soul_guard_pending_handler,
    webhook_handler,
};
use crate::soul_guard::run_monitor;
use crate::state::{AppState, IronclawError};
use crate::websocket::ws_handler;
use crate::whatsapp::should_enable_whatsapp;
use crate::{api, channel, daemon, host_home, routines};

pub(crate) async fn run_server(
    config: HostConfig,
    config_path: PathBuf,
    logging: LoggingHandle,
) -> Result<(), IronclawError> {
    let graceful_timeout = Duration::from_millis(config.daemon.graceful_timeout_ms);
    spawn_reload_signal_task(config_path.clone(), logging);
    if test_no_bind_enabled() {
        return run_no_bind_daemon().await;
    }

    let run_telegram = channel::telegram::should_enable_telegram(&config);
    let telegram_settings = if run_telegram {
        Some(channel::telegram::TelegramSettings::from_config(&config)?)
    } else {
        None
    };
    let whatsapp_enabled = should_enable_whatsapp(&config);
    let run_whatsapp =
        whatsapp_enabled && config.whatsapp.provider == HostWhatsAppProvider::LinkedDevice;
    let run_whatsapp_cloud =
        whatsapp_enabled && config.whatsapp.provider == HostWhatsAppProvider::CloudApi;
    let whatsapp_config = if run_whatsapp {
        Some(config.whatsapp.clone())
    } else {
        None
    };
    let addr = format!("{}:{}", config.server.bind, config.server.port);
    let state = AppState::with_config_path(config, Some(config_path))?;
    let public_legacy_routes = Router::new()
        .route("/ws", get(ws_handler))
        .route("/api/gateway/pair/start", post(gateway_pair_start_handler))
        .route(
            "/api/gateway/pair/verify",
            post(gateway_pair_verify_handler),
        )
        .route("/api/gateway/status", get(gateway_status_handler))
        .route("/webhooks/{channel}", post(webhook_handler))
        .route(
            crate::mcp_admin::CALLBACK_PATH,
            get(crate::mcp_admin::callback_handler),
        )
        .with_state(state.clone());
    let protected_legacy_routes = Router::new()
        .route("/api/soul-guard/pending", get(soul_guard_pending_handler))
        .route(
            "/api/soul-guard/decision",
            post(soul_guard_decision_handler),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            api::control_plane_auth,
        ))
        .with_state(state.clone());

    let api_routes = api::build_router(state.clone());
    let app = public_legacy_routes
        .merge(protected_legacy_routes)
        .merge(api_routes)
        .merge(crate::harness_mcp::router(state.clone()).map_err(IronclawError::new)?)
        .layer(middleware::from_fn(security_response_headers));

    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|err| IronclawError::new(format!("bind failed: {err}")))?;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let shutdown_server_rx = shutdown_rx.clone();
    let _routine_scheduler_task =
        routines::spawn_routine_scheduler(state.clone(), shutdown_rx.clone());
    let _heartbeat_task = crate::heartbeat::spawn_heartbeat(state.clone(), shutdown_rx.clone());
    let soul_guard_state = state.clone();
    let soul_guard_shutdown = shutdown_rx.clone();
    tokio::spawn(async move {
        let users_root = soul_guard_state.host_config.storage.users_root.clone();
        let db_path = soul_guard_state.soul_guard_db_path.as_ref().clone();
        if let Err(err) = run_monitor(users_root, db_path, soul_guard_shutdown).await {
            tracing::error!("soul guard monitor failed: {err}");
        }
    });

    let mut server_task = tokio::spawn(async move {
        let mut rx = shutdown_server_rx;
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                loop {
                    if *rx.borrow() {
                        break;
                    }
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await
            .map_err(|err| IronclawError::new(format!("server failed: {err}")))
    });

    let mut telegram_task = if let Some(settings) = telegram_settings {
        if let Err(err) = ensure_channel_allowed(&state, "telegram") {
            tracing::warn!("telegram disabled by channel allowlist: {err}");
            None
        } else {
            let telegram_state = state.clone();
            let rx = shutdown_rx.clone();
            Some(tokio::spawn(async move {
                let channel = channel::telegram::TelegramChannel::new(settings)?;
                channel::run_channel_loop(telegram_state, channel, rx).await
            }))
        }
    } else {
        None
    };

    let mut whatsapp_task = if let Some(wa_config) = whatsapp_config {
        if let Err(err) = ensure_channel_allowed(&state, "whatsapp") {
            tracing::warn!("whatsapp disabled by channel allowlist: {err}");
            None
        } else {
            let whatsapp_state = state.clone();
            let rx = shutdown_rx.clone();
            Some(tokio::spawn(async move {
                let channel = channel::whatsapp::WhatsAppChannel::start(
                    wa_config,
                    whatsapp_state.settings.clone(),
                )
                .await?;
                channel::run_channel_loop(whatsapp_state, channel, rx).await
            }))
        }
    } else if run_whatsapp_cloud {
        match state
            .whatsapp_cloud
            .as_ref()
            .and_then(|runtime| runtime.take_channel())
        {
            Some(channel) => {
                let whatsapp_state = state.clone();
                let rx = shutdown_rx.clone();
                Some(tokio::spawn(async move {
                    channel::run_channel_loop(whatsapp_state, channel, rx).await
                }))
            }
            None => {
                tracing::warn!("whatsapp cloud api enabled but its runtime is unavailable");
                None
            }
        }
    } else {
        None
    };

    #[cfg(unix)]
    let mut sigterm_stream =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .map_err(|err| IronclawError::new(format!("sigterm signal setup failed: {err}")))?;

    let result = tokio::select! {
        result = &mut server_task => {
            let _ = shutdown_tx.send(true);
            join_server_task_result(result)
        }
        result = join_optional_task(&mut telegram_task, "telegram") => {
            let _ = shutdown_tx.send(true);
            result
        }
        result = join_optional_task(&mut whatsapp_task, "whatsapp") => {
            let _ = shutdown_tx.send(true);
            result
        }
        signal = tokio::signal::ctrl_c() => {
            let _ = signal;
            let _ = shutdown_tx.send(true);
            await_shutdown(
                &mut server_task,
                &mut telegram_task,
                &mut whatsapp_task,
                graceful_timeout,
            )
            .await
        }
        _ = async {
            #[cfg(unix)]
            {
                let _ = sigterm_stream.recv().await;
            }
            #[cfg(not(unix))]
            {
                std::future::pending::<()>().await;
            }
        } => {
            let _ = shutdown_tx.send(true);
            await_shutdown(
                &mut server_task,
                &mut telegram_task,
                &mut whatsapp_task,
                graceful_timeout,
            )
            .await
        }
    };
    if let Err(err) = state.vm_manager.stop_all().await {
        tracing::warn!("vm shutdown cleanup failed: {err}");
    }
    result
}

pub(crate) async fn security_response_headers(
    request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    for (name, value) in [
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
        ("referrer-policy", "no-referrer"),
        ("permissions-policy", "camera=(), microphone=(), geolocation=()"),
        ("strict-transport-security", "max-age=31536000; includeSubDomains"),
        (
            "content-security-policy",
            "default-src 'self'; base-uri 'none'; frame-ancestors 'none'; object-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data: blob:; connect-src 'self' ws: wss:",
        ),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

pub(crate) fn test_no_bind_enabled() -> bool {
    std::env::var("IRONCLAWD_TEST_NO_BIND")
        .ok()
        .as_deref()
        .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

pub(crate) async fn run_no_bind_daemon() -> Result<(), IronclawError> {
    #[cfg(unix)]
    {
        let mut sigterm_stream =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .map_err(|err| IronclawError::new(format!("sigterm signal setup failed: {err}")))?;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => Ok(()),
            _ = sigterm_stream.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c()
            .await
            .map_err(|err| IronclawError::new(format!("ctrl_c failed: {err}")))?;
        Ok(())
    }
}

#[cfg(unix)]
pub(crate) fn spawn_reload_signal_task(config_path: PathBuf, logging: LoggingHandle) {
    tokio::spawn(async move {
        let hup_result = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup());
        let usr1_result =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1());
        let mut hup = match hup_result {
            Ok(stream) => stream,
            Err(err) => {
                tracing::error!("sighup signal setup failed: {err}");
                return;
            }
        };
        let mut usr1 = match usr1_result {
            Ok(stream) => stream,
            Err(err) => {
                tracing::error!("sigusr1 signal setup failed: {err}");
                return;
            }
        };
        loop {
            tokio::select! {
                _ = hup.recv() => {
                    match host_home::load_host_config_from_path(&config_path) {
                        Ok(reloaded) => {
                            if let Err(err) = logging.set_level(reloaded.log_level) {
                                tracing::error!("sighup logging reload failed: {err}");
                            } else {
                                tracing::info!("sighup reloaded logging level");
                            }
                        }
                        Err(err) => tracing::error!("sighup config reload failed: {err}"),
                    }
                }
                _ = usr1.recv() => {
                    if let Err(err) = logging.rotate_logs() {
                        tracing::error!("sigusr1 log rotation failed: {err}");
                    } else {
                        tracing::info!("sigusr1 rotated logs");
                    }
                }
            }
        }
    });
}

#[cfg(not(unix))]
pub(crate) fn spawn_reload_signal_task(_config_path: PathBuf, _logging: LoggingHandle) {}

pub(crate) fn resolve_pid_file(
    cli: &daemon::CliArgs,
    config: &HostConfig,
) -> Result<PathBuf, IronclawError> {
    if let Some(path) = &cli.pid_file {
        return Ok(path.clone());
    }
    if let Some(path) = &config.daemon.pid_file {
        return Ok(path.clone());
    }
    let runtime_dir = daemon::default_runtime_dir()?;
    Ok(runtime_dir.join("ironclawd.pid"))
}

pub(crate) fn join_server_task_result(
    result: Result<Result<(), IronclawError>, tokio::task::JoinError>,
) -> Result<(), IronclawError> {
    match result {
        Ok(value) => value,
        Err(err) => Err(IronclawError::new(format!(
            "server task join failed: {err}"
        ))),
    }
}

pub(crate) async fn join_optional_task(
    task: &mut Option<JoinHandle<Result<(), IronclawError>>>,
    name: &str,
) -> Result<(), IronclawError> {
    if task.is_none() {
        return std::future::pending::<Result<(), IronclawError>>().await;
    }
    let result = match task.as_mut().expect("task presence checked").await {
        Ok(value) => value,
        Err(err) => Err(IronclawError::new(format!(
            "{name} task join failed: {err}"
        ))),
    };
    task.take();
    result
}

pub(crate) async fn await_shutdown(
    server_task: &mut JoinHandle<Result<(), IronclawError>>,
    telegram_task: &mut Option<JoinHandle<Result<(), IronclawError>>>,
    whatsapp_task: &mut Option<JoinHandle<Result<(), IronclawError>>>,
    graceful_timeout: Duration,
) -> Result<(), IronclawError> {
    let wait_all = async {
        let server_result = server_task.await;
        let _ = join_server_task_result(server_result);
        if let Some(handle) = telegram_task.take() {
            let _ = handle.await;
        }
        if let Some(handle) = whatsapp_task.take() {
            let _ = handle.await;
        }
    };

    match tokio::time::timeout(graceful_timeout, wait_all).await {
        Ok(_) => Ok(()),
        Err(_) => Err(IronclawError::new(
            "graceful shutdown timed out before tasks completed",
        )),
    }
}

#[cfg(test)]
mod main_tests {
    use super::*;

    #[tokio::test]
    async fn join_optional_task_keeps_handle_when_select_branch_is_cancelled() {
        let mut task = Some(tokio::spawn(async move {
            std::future::pending::<Result<(), IronclawError>>().await
        }));
        tokio::select! {
            _ = join_optional_task(&mut task, "test") => unreachable!("pending task completed"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(5)) => {}
        }
        assert!(task.is_some());
        if let Some(handle) = task.take() {
            handle.abort();
        }
    }
}
