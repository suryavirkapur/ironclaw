use crate::state::AppState;

pub(crate) fn personal_assistant_test_state() -> (tempfile::TempDir, AppState) {
    personal_assistant_test_state_with(|_| {})
}

pub(crate) fn personal_assistant_test_state_with(
    configure: impl FnOnce(&mut common::config::HostConfig),
) -> (tempfile::TempDir, AppState) {
    std::env::set_var("OPENAI_API_KEY", "test-only-api-key");
    let directory = tempfile::tempdir().expect("tempdir");
    let mut config = common::config::HostConfig::default_for_local(directory.path().join("users"));
    config.execution_mode = common::config::HostExecutionMode::HostOnly;
    config.credentials.store = directory.path().join("credentials").join("oauth.json");
    config.assistant.agent = Some("owner".to_string());
    config.assistant.mcp = vec![common::config::HostMcpGrant {
        id: "google-workspace".to_string(),
        server: "http://127.0.0.1:8000/mcp".to_string(),
        protocol_version: "2025-06-18".to_string(),
        credential: Some("google-workspace".to_string()),
        tools: vec![
            "search_gmail_messages".to_string(),
            "send_gmail_message".to_string(),
        ],
        resources: Vec::new(),
        scopes: vec!["gmail.readonly".to_string()],
        data_classes: vec!["mail".to_string()],
        confirm: vec!["send_gmail_message".to_string()],
        read_only: vec!["search_gmail_messages".to_string()],
    }];
    configure(&mut config);
    let state = AppState::new(config).expect("assistant app state");
    (directory, state)
}

/// An MCP server whose tools all answer through `answer(tool name)`.
pub(crate) async fn mcp_server<F, R>(answer: F) -> String
where
    F: Fn(String) -> R + Clone + Send + Sync + 'static,
    R: std::future::Future<Output = serde_json::Value> + Send + 'static,
{
    use axum::response::IntoResponse;
    let handle = move |axum::Json(body): axum::Json<serde_json::Value>| {
        let answer = answer.clone();
        async move {
            let result = match body["method"].as_str() {
                Some("initialize") => serde_json::json!({
                    "protocolVersion": "2025-06-18", "capabilities": {}
                }),
                Some("tools/call") => {
                    answer(body["params"]["name"].as_str().unwrap_or("").to_string()).await
                }
                _ => return axum::http::StatusCode::OK.into_response(),
            };
            axum::Json(serde_json::json!({
                "jsonrpc": "2.0", "id": body["id"], "result": result
            }))
            .into_response()
        }
    };
    let router = axum::Router::new().route("/mcp", axum::routing::post(handle));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mcp stub");
    let address = listener.local_addr().expect("addr");
    tokio::spawn(async move { axum::serve(listener, router).await });
    format!("http://{address}/mcp")
}

pub(crate) fn host_tool_request(
    call_id: u64,
    tool: &str,
    input: serde_json::Value,
) -> common::proto::ironclaw::ToolCallRequest {
    common::proto::ironclaw::ToolCallRequest {
        call_id,
        tool: tool.to_string(),
        input: input.to_string(),
    }
}

/// Assistant state backed by a real config file, so settings can be changed.
/// `extra` is appended to the file.
pub(crate) fn settings_test_state(
    extra: &str,
) -> (tempfile::TempDir, AppState, std::path::PathBuf) {
    std::env::set_var("OPENAI_API_KEY", "test-only-api-key");
    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join("ironclawd.toml");
    let text = format!(
        r#"# test config
execution_mode = "host_only"
[server]
bind = "127.0.0.1"
port = 9938
[storage]
users_root = "users"
[llm]
model = "test/model"
base_url = "http://127.0.0.1:9"
api = "chat_completions"
[firecracker]
enabled = false
kernel_path = "k"
rootfs_path = "r"
api_socket_dir = "s"
[credentials]
store = "credentials/oauth.json"
[assistant]
agent = "owner"
{extra}
"#
    );
    std::fs::write(&path, &text).expect("write config");
    let config = crate::host_home::parse_host_config(&text, &path).expect("test config");
    let state = AppState::with_config_path(config, Some(path.clone())).expect("state");
    (directory, state, path)
}
