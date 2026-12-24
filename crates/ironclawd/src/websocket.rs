use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use common::proto::ironclaw::{agent_control, message_envelope, MessageEnvelope};
use futures::{SinkExt, StreamExt};
use serde::Deserialize;

use crate::auth_transport::AuthenticatedTransport;
use crate::gateway::{
    enforce_rate_limit, ensure_channel_allowed, ensure_gateway_request_authorized,
    extract_bearer_token,
};
use crate::host_planner::run_host_turn;
use crate::host_runtime::{
    agent_manifest_toml_for, allowed_tools_for_agent, should_enter_idle_sleep,
};
use crate::host_tools_impl::{
    execute_and_respond_host_tool, mcp_confirmation_response_for_user_message,
};
use crate::soul_guard::has_pending_approval_for_user;
use crate::state::{websocket_user_id, AppState, RuntimeExecutionMode};
use crate::storage::{
    brave_api_key_for_guest, decode_websocket_upload, now_ms, ws_text_to_guest_payload,
};
use crate::vm::{handle_guest_job_trigger, send_agent_control, start_vm_pair};

pub(crate) const IDLE_CHECK_SECONDS: u64 = 10;

#[derive(Deserialize)]
pub(crate) struct WsQuery {
    pub(crate) user_id: Option<String>,
    pub(crate) session_id: Option<String>,
    pub(crate) node_id: Option<String>,
    pub(crate) ticket: Option<String>,
}

pub(crate) async fn ws_handler(
    ws: WebSocketUpgrade,
    State(mut state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<WsQuery>,
) -> Response {
    state.refresh_settings();
    if state.local_guest || state.execution_mode == RuntimeExecutionMode::HostOnly {
        tracing::warn!("websocket denied: sandboxed guest execution is required");
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "Sandboxed guest execution (Firecracker or bubblewrap) is required",
        )
            .into_response();
    }
    if let Err(err) = ensure_channel_allowed(&state, "websocket") {
        tracing::warn!("websocket denied by channel allowlist: {err}");
        return (StatusCode::FORBIDDEN, "channel not allowed").into_response();
    }
    if let Err(err) = ensure_gateway_request_authorized(&state, &query, Some(&headers)) {
        tracing::warn!("websocket denied by gateway auth: {err}");
        return (StatusCode::UNAUTHORIZED, "unauthorized gateway").into_response();
    }
    let user_id = websocket_user_id(&state.host_config, query.user_id.as_deref());
    let control_principal = if state.host_config.security.control_plane.enabled {
        let principal = extract_bearer_token(&headers)
            .and_then(|token| state.control_plane_authorizer.authenticate(token))
            .or_else(|| {
                query
                    .ticket
                    .as_deref()
                    .and_then(|ticket| state.consume_ws_ticket(ticket, &user_id))
            });
        let Some(principal) = principal else {
            return (
                StatusCode::UNAUTHORIZED,
                "valid control-plane bearer token required",
            )
                .into_response();
        };
        if !principal.allows_agent(&user_id) {
            return (StatusCode::NOT_FOUND, "agent not found").into_response();
        }
        Some(principal)
    } else {
        None
    };
    let rate_limit_identity = control_principal
        .as_ref()
        .map(|principal| format!("organization:{}", principal.organization_id))
        .unwrap_or_else(|| user_id.clone());
    if let Err(err) = enforce_rate_limit(&state, &rate_limit_identity, "websocket", 0) {
        tracing::warn!(
            "rate limit hit user_id={} channel=websocket err={}",
            user_id,
            err
        );
        return (StatusCode::TOO_MANY_REQUESTS, "429 too many requests").into_response();
    }
    ws.on_upgrade(move |socket| handle_socket(socket, state, query))
        .into_response()
}

pub(crate) async fn handle_socket(socket: WebSocket, state: AppState, query: WsQuery) {
    let user_id = websocket_user_id(&state.host_config, query.user_id.as_deref());
    let session_id = query.session_id.unwrap_or_else(|| "session".to_string());
    tracing::debug!(
        "channel route source=websocket user_id={} session_id={} event=ingress",
        user_id,
        session_id
    );
    let (vm_instance, guest_transport) = match start_vm_pair(&state, &user_id, &user_id).await {
        Ok(pair) => pair,
        Err(err) => {
            tracing::error!("vm start failed: {err}");
            return;
        }
    };

    // host tools used only in host-only mode and explicit host fallbacks.
    let host_allowed_tools = allowed_tools_for_agent(&state, &user_id);
    let guest_allowed_tools = allowed_tools_for_agent(&state, &user_id);

    let cap_token = {
        use rand::Rng;
        let mut bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut bytes);
        hex::encode(bytes)
    };

    let mut transport = vm_instance.transport;
    tracing::debug!(
        "channel route source=websocket user_id={} event=vm_ready",
        user_id
    );

    if state.local_guest {
        if let Some(guest_transport) = guest_transport {
            let guest_user_id = user_id.clone();
            let users_root = state.host_config.storage.users_root.clone();
            let brain_root = users_root.join(&guest_user_id).join("guest");
            let guest_config_path = brain_root.join("config").join("irowclaw.toml");
            tokio::spawn(async move {
                if let Err(err) = std::fs::create_dir_all(&brain_root) {
                    tracing::warn!("create brain root failed: {err}");
                }
                if let Err(err) = irowclaw::runtime::run_with_transport_in_brain_root(
                    guest_transport,
                    guest_config_path,
                    brain_root,
                )
                .await
                {
                    tracing::error!("guest runtime failed: {err}");
                }
            });
        }
    }

    let (mut sender, mut receiver) = socket.split();

    // Send AuthChallenge to client and wait for AuthAck.
    {
        use common::proto::ironclaw::AuthChallenge;
        let challenge = MessageEnvelope {
            user_id: user_id.clone(),
            session_id: session_id.clone(),
            msg_id: 0,
            timestamp_ms: now_ms().unwrap_or(0),
            cap_token: cap_token.clone(),
            payload: Some(message_envelope::Payload::AuthChallenge(AuthChallenge {
                cap_token: cap_token.clone(),
                allowed_tools: guest_allowed_tools.clone(),
                execution_mode: state.execution_mode.to_wire().to_string(),
                brave_api_key: String::new(),
                agent_manifest_toml: String::new(),
            })),
        };
        let challenge_json = match serde_json::to_string(&challenge) {
            Ok(value) => value,
            Err(err) => {
                tracing::error!("auth challenge serialize failed: {err}");
                return;
            }
        };
        if let Err(err) = sender.send(Message::Text(challenge_json.into())).await {
            tracing::error!("auth challenge send failed: {err}");
            return;
        }

        let auth_ack =
            tokio::time::timeout(std::time::Duration::from_secs(5), receiver.next()).await;
        match auth_ack {
            Ok(Some(Ok(Message::Text(text)))) => {
                let ack: MessageEnvelope = match serde_json::from_str(text.as_ref()) {
                    Ok(value) => value,
                    Err(err) => {
                        tracing::error!("auth ack parse failed: {err}");
                        return;
                    }
                };
                match ack.payload {
                    Some(message_envelope::Payload::AuthAck(ack)) if ack.cap_token == cap_token => {
                    }
                    other => {
                        tracing::error!("invalid auth ack: {other:?}");
                        return;
                    }
                }
            }
            Ok(Some(Ok(Message::Close(_)))) => {
                tracing::debug!("client closed connection during auth");
                return;
            }
            Ok(Some(Ok(other))) => {
                tracing::error!("unexpected message type during auth: {other:?}");
                return;
            }
            Ok(Some(Err(err))) => {
                tracing::error!("auth ack recv failed: {err}");
                return;
            }
            Ok(None) => {
                tracing::error!("auth ack connection closed");
                return;
            }
            Err(_) => {
                tracing::error!("auth ack timed out");
                return;
            }
        }
    }

    // Now do internal auth with guest.
    {
        use common::proto::ironclaw::AuthChallenge;
        let challenge = MessageEnvelope {
            user_id: user_id.clone(),
            session_id: session_id.clone(),
            msg_id: 0,
            timestamp_ms: now_ms().unwrap_or(0),
            cap_token: cap_token.clone(),
            payload: Some(message_envelope::Payload::AuthChallenge(AuthChallenge {
                cap_token: cap_token.clone(),
                allowed_tools: guest_allowed_tools.clone(),
                execution_mode: state.execution_mode.to_wire().to_string(),
                brave_api_key: brave_api_key_for_guest(),
                agent_manifest_toml: agent_manifest_toml_for(&state, &user_id),
            })),
        };
        if let Err(err) = transport.send(challenge).await {
            tracing::error!("guest auth challenge send failed: {err}");
            return;
        }

        match tokio::time::timeout(std::time::Duration::from_secs(5), transport.recv()).await {
            Ok(Ok(Some(msg))) => match msg.payload {
                Some(message_envelope::Payload::AuthAck(ack)) if ack.cap_token == cap_token => {}
                other => {
                    tracing::error!("invalid guest auth ack: {other:?}");
                    return;
                }
            },
            Ok(Ok(None)) => return,
            Ok(Err(err)) => {
                tracing::error!("guest auth ack recv failed: {err}");
                return;
            }
            Err(_) => {
                tracing::error!("guest auth ack timed out");
                return;
            }
        }

        transport = Box::new(AuthenticatedTransport::new(transport, cap_token.clone()));
    }

    // host tool policy.
    let tool_user_id = user_id.clone();

    // Single-loop bridge.
    // Avoid holding a mutex across `.await` on `Transport::recv()`.
    let mut transport = transport;
    let mut msg_id = 1u64;
    let mut guest_sleeping = false;
    let idle_timeout = state.idle_timeout_duration();
    let mut last_user_activity = std::time::Instant::now();

    loop {
        tokio::select! {
            ws_msg = receiver.next() => {
                let Some(Ok(message)) = ws_msg else { break; };
                if let Message::Text(text) = message {
                    if let Err(err) = enforce_rate_limit(&state, &user_id, "websocket", 0) {
                        tracing::warn!(
                            "rate limit hit user_id={} channel=websocket err={}",
                            user_id,
                            err
                        );
                        let _ = sender
                            .send(Message::Text("429 too many requests".to_string().into()))
                            .await;
                        break;
                    }
                    last_user_activity = std::time::Instant::now();
                    match has_pending_approval_for_user(&state.soul_guard_db_path, &user_id) {
                        Ok(true) => {
                            let envelope = MessageEnvelope {
                                user_id: user_id.clone(),
                                session_id: session_id.clone(),
                                msg_id,
                                timestamp_ms: now_ms().unwrap_or(0),
                                cap_token: String::new(),
                                payload: Some(message_envelope::Payload::StreamDelta(
                                    common::proto::ironclaw::StreamDelta {
                                        delta: "security halt: pending soul.md approval".to_string(),
                                        done: true,
                                    },
                                )),
                            };
                            msg_id = msg_id.saturating_add(1);
                            let payload = match serde_json::to_string(&envelope) {
                                Ok(value) => value,
                                Err(err) => {
                                    tracing::error!("serialize ws message failed: {err}");
                                    break;
                                }
                            };
                            if sender.send(Message::Text(payload.into())).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        Ok(false) => {}
                        Err(err) => {
                            tracing::warn!("soul guard pending check failed: {err}");
                        }
                    }

                    let timestamp_ms = match now_ms() {
                        Ok(value) => value,
                        Err(err) => {
                            tracing::warn!("time error: {err}");
                            0
                        }
                    };
                    let confirmation_response = match mcp_confirmation_response_for_user_message(
                        &state,
                        &user_id,
                        text.as_str(),
                    )
                    .await
                    {
                        Ok(response) => response,
                        Err(err) => {
                            tracing::error!("MCP confirmation ingress failed: {err}");
                            Some(
                                "confirmation handling failed; the pending action was not executed"
                                    .to_string(),
                            )
                        }
                    };
                    if let Some(response_text) = confirmation_response {
                        let envelope = MessageEnvelope {
                            user_id: user_id.clone(),
                            session_id: session_id.clone(),
                            msg_id,
                            timestamp_ms,
                            cap_token: String::new(),
                            payload: Some(message_envelope::Payload::StreamDelta(
                                common::proto::ironclaw::StreamDelta {
                                    delta: response_text,
                                    done: true,
                                },
                            )),
                        };
                        msg_id = msg_id.saturating_add(1);
                        let payload = match serde_json::to_string(&envelope) {
                            Ok(value) => value,
                            Err(err) => {
                                tracing::error!("serialize ws message failed: {err}");
                                break;
                            }
                        };
                        if sender.send(Message::Text(payload.into())).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    if state.execution_mode == RuntimeExecutionMode::HostOnly {
                        let response_text = match run_host_turn(
                            &state,
                            &tool_user_id,
                            &host_allowed_tools,
                            text.as_str(),
                            None,
                            None,
                        )
                        .await
                        {
                            Ok(value) => value,
                            Err(err) => {
                                tracing::error!("host turn failed: {err}");
                                "llm request failed".to_string()
                            }
                        };
                        let envelope = MessageEnvelope {
                            user_id: user_id.clone(),
                            session_id: session_id.clone(),
                            msg_id,
                            timestamp_ms,
                            cap_token: String::new(),
                            payload: Some(message_envelope::Payload::StreamDelta(
                                common::proto::ironclaw::StreamDelta {
                                    delta: response_text,
                                    done: true,
                                },
                            )),
                        };
                        msg_id += 1;
                        let payload = match serde_json::to_string(&envelope) {
                            Ok(value) => value,
                            Err(err) => {
                                tracing::error!("serialize ws message failed: {err}");
                                break;
                            }
                        };
                        if sender.send(Message::Text(payload.into())).await.is_err() {
                            break;
                        }
                    } else {
                        if guest_sleeping {
                            tracing::debug!(
                                "channel route source=websocket user_id={} session_id={} action=wake reason=user_message",
                                user_id,
                                session_id
                            );
                            let wake_result = send_agent_control(
                                transport.as_mut(),
                                &user_id,
                                &session_id,
                                msg_id,
                                agent_control::Command::Wake,
                                "user_message",
                            )
                            .await;
                            if wake_result.is_err() {
                                break;
                            }
                            msg_id = msg_id.saturating_add(1);
                            guest_sleeping = false;
                        }
                        let (payload, outbound_msg_id) = ws_text_to_guest_payload(
                            text.as_str(),
                            msg_id,
                        );
                        let envelope = MessageEnvelope {
                            user_id: user_id.clone(),
                            session_id: session_id.clone(),
                            msg_id,
                            timestamp_ms,
                            cap_token: String::new(),
                            payload: Some(payload),
                        };
                        msg_id = outbound_msg_id;
                        if let Err(err) = transport.send(envelope).await {
                            tracing::error!("send to guest failed: {err}");
                            break;
                        }
                    }
                } else if let Message::Binary(data) = message {
                    let upload = match decode_websocket_upload(data.as_ref()) {
                        Ok(upload) => upload,
                        Err(err) => {
                            let envelope = MessageEnvelope {
                                user_id: user_id.clone(),
                                session_id: session_id.clone(),
                                msg_id,
                                timestamp_ms: now_ms().unwrap_or(0),
                                cap_token: String::new(),
                                payload: Some(message_envelope::Payload::StreamDelta(
                                    common::proto::ironclaw::StreamDelta {
                                        delta: err.to_string(),
                                        done: true,
                                    },
                                )),
                            };
                            msg_id = msg_id.saturating_add(1);
                            let Ok(payload) = serde_json::to_string(&envelope) else {
                                break;
                            };
                            if sender.send(Message::Text(payload.into())).await.is_err() {
                                break;
                            }
                            continue;
                        }
                    };
                    if let Err(err) = enforce_rate_limit(
                        &state,
                        &user_id,
                        "websocket",
                        upload.data.len() as u64,
                    ) {
                        tracing::warn!(
                            "rate limit hit user_id={} channel=websocket upload err={}",
                            user_id,
                            err
                        );
                        break;
                    }
                    let confirmation_response = match mcp_confirmation_response_for_user_message(
                        &state,
                        &user_id,
                        &upload.prompt,
                    )
                    .await
                    {
                        Ok(response) => response,
                        Err(err) => {
                            tracing::error!("MCP confirmation ingress failed: {err}");
                            Some(
                                "confirmation handling failed; the pending action was not executed"
                                    .to_string(),
                            )
                        }
                    };
                    if let Some(response_text) = confirmation_response {
                        let envelope = MessageEnvelope {
                            user_id: user_id.clone(),
                            session_id: session_id.clone(),
                            msg_id,
                            timestamp_ms: now_ms().unwrap_or(0),
                            cap_token: String::new(),
                            payload: Some(message_envelope::Payload::StreamDelta(
                                common::proto::ironclaw::StreamDelta {
                                    delta: response_text,
                                    done: true,
                                },
                            )),
                        };
                        msg_id = msg_id.saturating_add(1);
                        let Ok(payload) = serde_json::to_string(&envelope) else {
                            break;
                        };
                        if sender.send(Message::Text(payload.into())).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    if state.execution_mode == RuntimeExecutionMode::HostOnly {
                        tracing::warn!("websocket upload denied outside Firecracker");
                        break;
                    }
                    last_user_activity = std::time::Instant::now();
                    if guest_sleeping {
                        if send_agent_control(
                            transport.as_mut(),
                            &user_id,
                            &session_id,
                            msg_id,
                            agent_control::Command::Wake,
                            "uploaded_file",
                        )
                        .await
                        .is_err()
                        {
                            break;
                        }
                        msg_id = msg_id.saturating_add(1);
                        guest_sleeping = false;
                    }
                    let envelope = MessageEnvelope {
                        user_id: user_id.clone(),
                        session_id: session_id.clone(),
                        msg_id,
                        timestamp_ms: now_ms().unwrap_or(0),
                        cap_token: String::new(),
                        payload: Some(message_envelope::Payload::UploadedFile(upload)),
                    };
                    msg_id = msg_id.saturating_add(1);
                    if let Err(err) = transport.send(envelope).await {
                        tracing::error!("send uploaded file to guest failed: {err}");
                        break;
                    }
                }
            }

            transport_msg = transport.recv() => {
                match transport_msg {
                    Ok(Some(envelope)) => {
                        if let Some(message_envelope::Payload::JobTrigger(trigger)) =
                            envelope.payload.clone()
                        {
                            if let Err(err) = handle_guest_job_trigger(
                                transport.as_mut(),
                                &user_id,
                                &session_id,
                                &mut msg_id,
                                &mut guest_sleeping,
                                trigger,
                                "websocket",
                            )
                            .await
                            {
                                tracing::error!("scheduled job handling failed: {err}");
                                break;
                            }
                            continue;
                        }

                        if matches!(
                            envelope.payload,
                            Some(message_envelope::Payload::AgentState(_))
                        ) {
                            continue;
                        }

                        // Handle host-side tools requested by the guest.
                        if let Some(message_envelope::Payload::ToolCallRequest(req)) =
                            envelope.payload.clone()
                        {
                            if let Err(err) = execute_and_respond_host_tool(
                                transport.as_mut(),
                                &state,
                                &tool_user_id,
                                &envelope.session_id,
                                &envelope,
                                &req,
                                &host_allowed_tools,
                                None,
                                None,
                            )
                            .await
                            {
                                tracing::error!("tool response send failed: {err}");
                                break;
                            }
                            continue;
                        }

                        let payload = match serde_json::to_string(&envelope) {
                            Ok(value) => value,
                            Err(err) => {
                                tracing::error!("serialize ws message failed: {err}");
                                break;
                            }
                        };
                        if sender.send(Message::Text(payload.into())).await.is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(err) => {
                        tracing::error!("transport recv failed: {err}");
                        break;
                    }
                }
            }
            _ = tokio::time::sleep(std::time::Duration::from_secs(IDLE_CHECK_SECONDS)) => {
                if should_enter_idle_sleep(
                    state.execution_mode,
                    guest_sleeping,
                    last_user_activity,
                    idle_timeout,
                ) {
                    tracing::debug!(
                        "channel route source=websocket user_id={} session_id={} action=sleep reason=idle_timeout",
                        user_id,
                        session_id
                    );
                    let sleep_result = send_agent_control(
                        transport.as_mut(),
                        &user_id,
                        &session_id,
                        msg_id,
                        agent_control::Command::Sleep,
                        "idle_timeout",
                    )
                    .await;
                    if sleep_result.is_err() {
                        break;
                    }
                    msg_id = msg_id.saturating_add(1);
                    guest_sleeping = true;
                }
            }
        }
    }

    let _ = send_agent_control(
        transport.as_mut(),
        &user_id,
        &session_id,
        msg_id,
        agent_control::Command::Shutdown,
        "websocket_closed",
    )
    .await;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), transport.recv()).await;
    drop(transport);
    if let Err(err) = state.vm_manager.stop_vm(&user_id).await {
        tracing::warn!("websocket vm cleanup failed for {}: {}", user_id, err);
    }
}
