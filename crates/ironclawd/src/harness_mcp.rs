//! The assistant's own settings as an MCP server, so other agents on this
//! computer can reconfigure it with the same tools the owner's chat has.
//!
//! Streamable HTTP without sessions or streams: every request is answered
//! with one JSON object. Access needs the bearer token from an owner-only
//! file. Changes that widen access still wait for the owner's `YES <code>`.

use crate::settings_tools;
use crate::state::AppState;
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use common::config::HostConfig;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

const PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2025-11-25"];
const INSTRUCTIONS: &str = "Settings of the owner's Ironclaw WhatsApp assistant. Changes apply at \
once and settings_undo reverts the last one. If a tool returns confirmation_required, the owner has \
to answer YES <code> in their own chat with the assistant; you cannot approve it.";

#[derive(Clone)]
struct Harness {
    state: AppState,
    token: Arc<str>,
}

pub(crate) fn token_path(config: &HostConfig) -> PathBuf {
    config
        .storage
        .users_root
        .join("_owner")
        .join("harness-mcp-token.json")
}

/// The token is made once; delete the file and restart to replace it.
fn load_token(config: &HostConfig) -> Result<String, String> {
    let path = token_path(config);
    if let Some(token) = crate::private_store::read_private_json::<String>(&path)? {
        if token.len() >= 32 {
            return Ok(token);
        }
    }
    let token = hex::encode(rand::random::<[u8; 32]>());
    crate::private_store::write_private_json(&path, &token)?;
    Ok(token)
}

pub(crate) fn router(state: AppState) -> Result<Router, String> {
    let token = load_token(&state.host_config)?.into();
    Ok(Router::new()
        .route("/mcp", post(handle))
        .with_state(Harness { state, token }))
}

async fn handle(State(harness): State<Harness>, headers: HeaderMap, body: String) -> Response {
    let supplied = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or_default();
    if !security::pairing::constant_time_eq(harness.token.as_bytes(), supplied.trim().as_bytes()) {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
        )
            .into_response();
    }
    let Ok(request) = serde_json::from_str::<Value>(&body) else {
        return failure(Value::Null, -32700, "body is not JSON");
    };
    let method = request["method"].as_str().unwrap_or_default();
    let Some(id) = request.get("id").cloned() else {
        // Notifications get no answer.
        return StatusCode::ACCEPTED.into_response();
    };
    let params = &request["params"];
    let result = match method {
        "initialize" => {
            let wanted = params["protocolVersion"].as_str().unwrap_or_default();
            let version = PROTOCOL_VERSIONS
                .into_iter()
                .find(|known| *known == wanted)
                .unwrap_or(PROTOCOL_VERSIONS[0]);
            json!({
                "protocolVersion": version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "ironclaw", "version": env!("CARGO_PKG_VERSION")},
                "instructions": INSTRUCTIONS,
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({"tools": settings_tools::available(&harness.state)
            .iter()
            .map(|name| tools::tool_spec(name))
            .map(|spec| json!({
                "name": spec.name,
                "description": spec.description,
                "inputSchema": spec.parameters,
                "annotations": {
                    "readOnlyHint": matches!(spec.name.as_str(), "settings_get" | "whatsapp_chats"),
                },
            }))
            .collect::<Vec<_>>()}),
        "tools/call" => {
            let mut state = harness.state.clone();
            state.refresh_settings();
            let tool = params["name"].as_str().unwrap_or_default();
            if !settings_tools::available(&state)
                .iter()
                .any(|name| name == tool)
            {
                return failure(id, -32602, &format!("unknown tool {tool}"));
            }
            tracing::info!(tool, "settings tool called over MCP");
            let arguments = match &params["arguments"] {
                Value::Null => "{}".to_string(),
                arguments => arguments.to_string(),
            };
            let (text, is_error) = match settings_tools::execute(&state, tool, &arguments).await {
                Ok(text) => (text, false),
                Err(err) => (err, true),
            };
            json!({"content": [{"type": "text", "text": text}], "isError": is_error})
        }
        _ => return failure(id, -32601, &format!("unknown method {method}")),
    };
    Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}

fn failure(id: Value, code: i32, message: &str) -> Response {
    Json(json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message},
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::DiscoverError;
    use crate::test_support::settings_test_state;

    #[tokio::test]
    async fn other_agents_need_the_token_and_change_the_same_settings() {
        let (_dir, state, _) = settings_test_state("");
        let app = router(state.clone()).expect("router");
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind");
        let url = format!("http://{}/mcp", listener.local_addr().expect("address"));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let token = load_token(&state.host_config).expect("token");
        assert_eq!(token, load_token(&state.host_config).expect("same token"));

        // The daemon's own MCP client doubles as a protocol check.
        for wrong in [None, Some("nope")] {
            let refused = state.mcp_gateway.discover(&url, wrong).await;
            assert!(matches!(refused, Err(DiscoverError::SignInNeeded(_))));
        }
        let found = state
            .mcp_gateway
            .discover(&url, Some(&token))
            .await
            .expect("discover");
        let read_only = |name: &str| {
            let tool = found.tools.iter().find(|tool| tool.name == name);
            tool.map(|tool| tool.read_only)
        };
        assert_eq!(read_only("settings_get"), Some(true));
        assert_eq!(read_only("settings_set"), Some(false));
        assert_eq!(
            read_only("whatsapp_chat_set"),
            None,
            "WhatsApp is not linked"
        );
        assert_eq!(read_only("bash"), None);

        let call = |name: &'static str, arguments: Value| {
            let request = reqwest::Client::new()
                .post(&url)
                .bearer_auth(&token)
                .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {"name": name, "arguments": arguments}}));
            async move {
                let response = request.send().await.expect("send");
                response.json::<Value>().await.expect("json")
            }
        };
        let changes = json!({"changes": [{"key": "assistant.owner_name", "value": "Robin"}]});
        let done = call("settings_set", changes).await;
        assert_eq!(done["result"]["isError"], false, "{done}");
        assert_eq!(
            state.settings.config().assistant.owner_name.as_deref(),
            Some("Robin")
        );
        let bad = json!({"changes": [{"key": "nothing.here", "value": 1}]});
        assert_eq!(call("settings_set", bad).await["result"]["isError"], true);
        assert!(call("bash", json!({"command": "id"})).await["error"].is_object());
    }
}
