use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use common::config::HostConfig;
use common::slack::{parse_slack_message, SlackResponse, SlackUrlVerification};
use security::auth::{channel_allowed, validate_webhook_secret};
use security::pairing::PairingManager;
use security::rate_limiter::{RateLimitConfig, RateLimiter};
use serde::Deserialize;
use serde::Serialize;

use crate::daemon::GatewayCommand;
use crate::soul_guard;
use crate::soul_guard::{decide_approval, list_pending_approvals, SoulDecision};
use crate::state::{AppState, IronclawError};
use crate::storage::{
    now_epoch_seconds, open_security_db, open_security_db_path, security_db_path,
};
use crate::websocket::WsQuery;

#[derive(Deserialize)]
pub(crate) struct SoulGuardDecisionRequest {
    id: i64,
    decision: SoulDecision,
    note: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct SoulGuardDecisionResponse {
    updated: bool,
}

pub(crate) async fn soul_guard_pending_handler(
    State(state): State<AppState>,
) -> Result<Json<Vec<soul_guard::PendingSoulApproval>>, (StatusCode, String)> {
    list_pending_approvals(&state.soul_guard_db_path)
        .map(Json)
        .map_err(|err| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("soul guard list failed: {err}"),
            )
        })
}

pub(crate) async fn soul_guard_decision_handler(
    State(state): State<AppState>,
    Json(request): Json<SoulGuardDecisionRequest>,
) -> Result<Json<SoulGuardDecisionResponse>, (StatusCode, String)> {
    let updated = decide_approval(
        &state.soul_guard_db_path,
        request.id,
        request.decision,
        request.note,
    )
    .map_err(|err| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("soul guard decision failed: {err}"),
        )
    })?;
    Ok(Json(SoulGuardDecisionResponse { updated }))
}

#[derive(Deserialize)]
pub(crate) struct GatewayPairStartRequest {
    node_id: String,
}

#[derive(Serialize)]
pub(crate) struct GatewayPairStartResponse {
    node_id: String,
    otp: String,
    expires_at: i64,
}

#[derive(Deserialize)]
pub(crate) struct GatewayPairVerifyRequest {
    node_id: String,
    otp: String,
}

#[derive(Serialize)]
pub(crate) struct GatewayPairVerifyResponse {
    node_id: String,
    bearer_token: String,
}

#[derive(Deserialize)]
pub(crate) struct GatewayStatusQuery {
    node_id: String,
}

#[derive(Serialize)]
pub(crate) struct GatewayStatusResponse {
    node_id: String,
    status: String,
}

#[derive(Serialize)]
pub(crate) struct WebhookResponse {
    accepted: bool,
}

pub(crate) async fn gateway_pair_start_handler(
    State(state): State<AppState>,
    Json(request): Json<GatewayPairStartRequest>,
) -> Result<Json<GatewayPairStartResponse>, (StatusCode, String)> {
    if !state.host_config.gateway.pairing.enabled {
        return Err((
            StatusCode::FORBIDDEN,
            "gateway pairing disabled".to_string(),
        ));
    }
    enforce_rate_limit(&state, &request.node_id, "gateway", 0).map_err(|_| {
        (
            StatusCode::TOO_MANY_REQUESTS,
            "429 too many requests".to_string(),
        )
    })?;
    let now_seconds =
        now_epoch_seconds().map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?;
    let conn = open_security_db(&state)
        .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?;
    let manager = PairingManager::new(state.host_config.gateway.pairing.otp_expiry_seconds);
    let otp = manager
        .begin_pairing(&conn, &request.node_id, now_seconds)
        .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err))?;
    let expires_at =
        now_seconds.saturating_add(state.host_config.gateway.pairing.otp_expiry_seconds as i64);
    Ok(Json(GatewayPairStartResponse {
        node_id: request.node_id,
        otp,
        expires_at,
    }))
}

pub(crate) async fn gateway_pair_verify_handler(
    State(state): State<AppState>,
    Json(request): Json<GatewayPairVerifyRequest>,
) -> Result<Json<GatewayPairVerifyResponse>, (StatusCode, String)> {
    if !state.host_config.gateway.pairing.enabled {
        return Err((
            StatusCode::FORBIDDEN,
            "gateway pairing disabled".to_string(),
        ));
    }
    enforce_rate_limit(&state, &request.node_id, "gateway", 0).map_err(|_| {
        (
            StatusCode::TOO_MANY_REQUESTS,
            "429 too many requests".to_string(),
        )
    })?;
    let now_seconds =
        now_epoch_seconds().map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?;
    let conn = open_security_db(&state)
        .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?;
    let manager = PairingManager::new(state.host_config.gateway.pairing.otp_expiry_seconds);
    let token = manager
        .verify_otp_and_issue_bearer(&conn, &request.node_id, &request.otp, now_seconds)
        .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err))?;
    let Some(bearer_token) = token else {
        return Err((StatusCode::UNAUTHORIZED, "invalid otp".to_string()));
    };
    Ok(Json(GatewayPairVerifyResponse {
        node_id: request.node_id,
        bearer_token,
    }))
}

pub(crate) async fn gateway_status_handler(
    State(state): State<AppState>,
    Query(query): Query<GatewayStatusQuery>,
) -> Result<Json<GatewayStatusResponse>, (StatusCode, String)> {
    enforce_rate_limit(&state, &query.node_id, "gateway", 0).map_err(|_| {
        (
            StatusCode::TOO_MANY_REQUESTS,
            "429 too many requests".to_string(),
        )
    })?;
    let now_seconds =
        now_epoch_seconds().map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?;
    let conn = open_security_db(&state)
        .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?;
    let manager = PairingManager::new(state.host_config.gateway.pairing.otp_expiry_seconds);
    let status = manager
        .current_status(&conn, &query.node_id, now_seconds)
        .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err))?;
    Ok(Json(GatewayStatusResponse {
        node_id: query.node_id,
        status: pairing_status_name(status).to_string(),
    }))
}

pub(crate) async fn webhook_handler(
    Path(channel): Path<String>,
    State(state): State<AppState>,
    headers: HeaderMap,
    body: String,
) -> Result<Response, (StatusCode, String)> {
    ensure_channel_allowed(&state, &channel)
        .map_err(|_| (StatusCode::FORBIDDEN, "channel not allowed".to_string()))?;

    let secret = headers
        .get("x-webhook-secret")
        .and_then(|value| value.to_str().ok());
    if !validate_webhook_secret(&state.host_config.security.webhook_secret, secret) {
        return Err((
            StatusCode::UNAUTHORIZED,
            "invalid webhook secret".to_string(),
        ));
    }

    enforce_rate_limit(&state, "webhook", &channel, 0).map_err(|_| {
        (
            StatusCode::TOO_MANY_REQUESTS,
            "429 too many requests".to_string(),
        )
    })?;

    match channel.as_str() {
        "slack" => handle_slack_webhook(&body).await,
        _ => Ok(Json(WebhookResponse { accepted: true }).into_response()),
    }
}

pub(crate) async fn handle_slack_webhook(body: &str) -> Result<Response, (StatusCode, String)> {
    if let Ok(url_verification) = serde_json::from_str::<SlackUrlVerification>(body) {
        if url_verification.type_ == "url_verification" {
            return Ok(Json(serde_json::json!({
                "challenge": url_verification.challenge
            }))
            .into_response());
        }
    }

    match parse_slack_message(body) {
        Ok(payload) => {
            let user_id = payload
                .user_id
                .clone()
                .unwrap_or_else(|| "unknown".to_string());
            let text = payload.text.clone().unwrap_or_default();

            tracing::info!(
                "slack webhook: user_id={} channel={} text={}",
                user_id,
                payload.channel_id.as_deref().unwrap_or("unknown"),
                text
            );

            if text.is_empty() {
                return Ok(Json(SlackResponse::new("No message text provided")).into_response());
            }

            Ok(Json(SlackResponse::new(&format!(
                "Received: {}. Processing via agent...",
                text
            )))
            .into_response())
        }
        Err(e) => {
            tracing::warn!("slack parse error: {}", e);
            Ok(Json(SlackResponse::new("Error processing message")).into_response())
        }
    }
}

pub(crate) fn run_gateway_cli(
    config: &HostConfig,
    command: GatewayCommand,
) -> Result<(), IronclawError> {
    if !config.gateway.pairing.enabled {
        return Err(IronclawError::new("gateway pairing disabled in config"));
    }
    let db_path = security_db_path(&config.storage.users_root);
    let conn = open_security_db_path(&db_path)?;
    let now_seconds = now_epoch_seconds()?;
    let manager = PairingManager::new(config.gateway.pairing.otp_expiry_seconds);

    match command {
        GatewayCommand::Pair { node_id, otp } => {
            if let Some(value) = otp {
                let token = manager
                    .verify_otp_and_issue_bearer(&conn, &node_id, &value, now_seconds)
                    .map_err(IronclawError::new)?;
                if let Some(bearer_token) = token {
                    println!("node_id={node_id}");
                    println!("status=paired");
                    println!("bearer_token={bearer_token}");
                    return Ok(());
                }
                return Err(IronclawError::new("invalid or expired otp"));
            }
            let issued = manager
                .begin_pairing(&conn, &node_id, now_seconds)
                .map_err(IronclawError::new)?;
            let expires_at =
                now_seconds.saturating_add(config.gateway.pairing.otp_expiry_seconds as i64);
            println!("node_id={node_id}");
            println!("status=pairing");
            println!("otp={issued}");
            println!("expires_at={expires_at}");
            Ok(())
        }
        GatewayCommand::Status { node_id } => {
            let status = manager
                .current_status(&conn, &node_id, now_seconds)
                .map_err(IronclawError::new)?;
            println!("node_id={node_id}");
            println!("status={}", pairing_status_name(status));
            Ok(())
        }
    }
}

pub(crate) fn pairing_status_name(status: security::pairing::PairingStatus) -> &'static str {
    match status {
        security::pairing::PairingStatus::Unpaired => "unpaired",
        security::pairing::PairingStatus::Pairing => "pairing",
        security::pairing::PairingStatus::Paired => "paired",
    }
}

pub(crate) fn ensure_channel_allowed(state: &AppState, channel: &str) -> Result<(), IronclawError> {
    if channel_allowed(&state.host_config.security.allowed_channels, channel) {
        return Ok(());
    }
    Err(IronclawError::new(format!("channel denied: {channel}")))
}

pub(crate) fn ensure_gateway_request_authorized(
    state: &AppState,
    query: &WsQuery,
    headers: Option<&HeaderMap>,
) -> Result<(), IronclawError> {
    if !state.host_config.gateway.pairing.enabled {
        return Ok(());
    }
    let node_id = query
        .node_id
        .as_ref()
        .map(|value| value.as_str())
        .or_else(|| {
            headers.and_then(|all| {
                all.get("x-gateway-node-id")
                    .and_then(|value| value.to_str().ok())
            })
        })
        .ok_or_else(|| IronclawError::new("missing gateway node id"))?;

    let bearer = headers.and_then(extract_bearer_token);
    let Some(token) = bearer else {
        return Err(IronclawError::new("missing bearer token"));
    };

    let conn = open_security_db(state)?;
    let manager = PairingManager::new(state.host_config.gateway.pairing.otp_expiry_seconds);
    let valid = manager
        .validate_bearer(&conn, node_id, token)
        .map_err(IronclawError::new)?;
    if valid {
        return Ok(());
    }
    Err(IronclawError::new("invalid bearer token"))
}

pub(crate) fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get("authorization")?.to_str().ok()?;
    let trimmed = value.trim();
    trimmed
        .strip_prefix("Bearer ")
        .or_else(|| trimmed.strip_prefix("bearer "))
}

pub(crate) fn enforce_rate_limit(
    state: &AppState,
    user_id: &str,
    channel: &str,
    request_cost: u64,
) -> Result<(), IronclawError> {
    let conn = open_security_db(state)?;
    let limiter = RateLimiter::new(RateLimitConfig {
        requests_per_minute: state.host_config.security.rate_limit.requests_per_minute,
        requests_per_hour: state.host_config.security.rate_limit.requests_per_hour,
        cost_per_day_cap: state.host_config.security.rate_limit.cost_per_day_cap,
    });
    let now_seconds = now_epoch_seconds()?;
    let decision = limiter
        .check_and_record(&conn, user_id, channel, now_seconds, request_cost)
        .map_err(IronclawError::new)?;
    if decision.allowed {
        return Ok(());
    }
    let reason = decision
        .reason
        .unwrap_or_else(|| "rate limit exceeded".to_string());
    Err(IronclawError::new(format!(
        "{reason}; retry_after_seconds={}",
        decision.retry_after_seconds
    )))
}
