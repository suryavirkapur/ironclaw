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
