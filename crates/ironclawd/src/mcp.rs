use crate::oauth::CredentialBroker;
use common::config::{HostAssistantConfig, HostFarmConfig, HostMcpGrant};
use farm::FarmRegistry;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, RwLock};
use tokio::sync::Mutex;

type McpSessionKey = (String, String);
type McpSessionCache = HashMap<McpSessionKey, Option<String>>;

#[derive(Clone)]
pub struct McpGateway {
    client: reqwest::Client,
    registry: Arc<RwLock<FarmRegistry>>,
    config: Arc<HostFarmConfig>,
    assistant: Arc<HostAssistantConfig>,
    personal_agent_id: String,
    credential_broker: CredentialBroker,
    sessions: Arc<Mutex<McpSessionCache>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpToolPolicy {
    /// The call may execute immediately. For personal grants this means the
    /// operator did not mark the tool as side-effecting (read-only/direct).
    Direct,
    /// The call must be parked until the host receives a user-ingressed
    /// confirmation code.
    Confirm,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum McpGrantSource {
    Farm,
    Personal,
}

#[derive(Clone, Debug)]
struct ResolvedMcpServer {
    source: McpGrantSource,
    id: String,
    server: String,
    protocol_version: String,
    credential: Option<String>,
    tools: Vec<String>,
    confirm: Vec<String>,
}

impl ResolvedMcpServer {
    fn from_farm(server: &farm::manifest::McpServerAccess) -> Self {
        Self {
            source: McpGrantSource::Farm,
            id: server.id.clone(),
            server: server.server.clone(),
            protocol_version: server.protocol_version.clone(),
            credential: server.credential.clone(),
            tools: server.tools.clone(),
            confirm: Vec::new(),
        }
    }

    fn from_personal(server: &HostMcpGrant) -> Self {
        Self {
            source: McpGrantSource::Personal,
            id: server.id.clone(),
            server: server.server.clone(),
            protocol_version: server.protocol_version.clone(),
            credential: server.credential.clone(),
            tools: server.tools.clone(),
            confirm: server.confirm.clone(),
        }
    }
}

#[derive(Clone)]
enum McpAuth {
    None,
    Static(String),
    OAuth {
        credential: String,
        access_token: String,
    },
}

impl std::fmt::Debug for McpAuth {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => formatter.write_str("McpAuth::None"),
            Self::Static(_) => formatter.write_str("McpAuth::Static(<redacted>)"),
            Self::OAuth { credential, .. } => formatter
                .debug_struct("McpAuth::OAuth")
                .field("credential", credential)
                .field("access_token", &"<redacted>")
                .finish(),
        }
    }
}

impl McpAuth {
    fn token(&self) -> Option<&str> {
        match self {
            Self::None => None,
            Self::Static(token) => Some(token),
            Self::OAuth { access_token, .. } => Some(access_token),
        }
    }

    fn oauth_credential(&self) -> Option<&str> {
        match self {
            Self::OAuth { credential, .. } => Some(credential),
            _ => None,
        }
    }
}

struct McpPostSuccess {
    payload: Value,
    session: Option<String>,
}

#[derive(Debug)]
enum McpPostError {
    Unauthorized,
    Other(String),
}

impl McpPostError {
    fn into_message(self) -> String {
        match self {
            Self::Unauthorized => "MCP server returned 401 UNAUTHORIZED".to_string(),
            Self::Other(message) => message,
        }
    }
}

impl McpGateway {
    pub fn new(
        registry: Arc<RwLock<FarmRegistry>>,
        config: HostFarmConfig,
        assistant: HostAssistantConfig,
        credential_broker: CredentialBroker,
    ) -> Result<Self, String> {
        validate_assistant_grants(&assistant)?;
        let personal_agent_id = assistant
            .agent
            .as_deref()
            .map(str::trim)
            .filter(|agent| !agent.is_empty())
            .map(str::to_string)
            .or_else(|| {
                config
                    .entry_agent
                    .as_deref()
                    .map(str::trim)
                    .filter(|agent| !agent.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "owner".to_string());
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .map_err(|err| format!("MCP HTTP client failed: {err}"))?;
        Ok(Self {
            client,
            registry,
            config: Arc::new(config),
            assistant: Arc::new(assistant),
            personal_agent_id,
            credential_broker,
            sessions: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn has_personal_grants(&self, subject: &str) -> bool {
        subject == self.personal_agent_id && !self.assistant.mcp.is_empty()
    }

    pub fn personal_grants_for(&self, subject: &str) -> &[HostMcpGrant] {
        if subject == self.personal_agent_id {
            self.assistant.mcp.as_slice()
        } else {
            &[]
        }
    }

    pub fn tool_policy(
        &self,
        subject: &str,
        server_id: &str,
        tool: &str,
    ) -> Result<McpToolPolicy, String> {
        let server = self.resolve_access_for_tool(subject, server_id, tool)?;
        if server.source == McpGrantSource::Personal
            && server.confirm.iter().any(|candidate| candidate == tool)
        {
            Ok(McpToolPolicy::Confirm)
        } else {
            Ok(McpToolPolicy::Direct)
        }
    }

    pub async fn call(
        &self,
        subject: &str,
        server_id: &str,
        tool: &str,
        arguments: Value,
        request_id: &str,
    ) -> Result<Value, String> {
        let server = self.resolve_access_for_tool(subject, server_id, tool)?;
        let mut auth = self.resolve_auth(&server).await?;
        let session = self
            .ensure_session(subject, &server, &mut auth, request_id)
            .await?;
        let response = self
            .post_authorized(
                &server,
                &mut auth,
                session.as_deref(),
                json!({
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "method": "tools/call",
                    "params": {"name": tool, "arguments": arguments}
                }),
            )
            .await?;
        reject_jsonrpc_error(&response.payload)?;
        Ok(response
            .payload
            .get("result")
            .cloned()
            .unwrap_or(Value::Null))
    }

    fn resolve_access_for_tool(
        &self,
        subject: &str,
        server_id: &str,
        tool: &str,
    ) -> Result<ResolvedMcpServer, String> {
        let server = self.resolve_access(subject, server_id)?;
        if !server.tools.iter().any(|allowed| allowed == tool) {
            return Err(format!(
                "MCP tool {server_id}/{tool} is not exposed to {subject}"
            ));
        }
        Ok(server)
    }

    fn resolve_access(&self, subject: &str, server_id: &str) -> Result<ResolvedMcpServer, String> {
        let registry = self.registry.read().unwrap_or_else(|err| err.into_inner());
        let farm_record = registry.get(subject);
        if let Some(record) = farm_record {
            if let Some(server) = record
                .manifest
                .mcp
                .iter()
                .find(|server| server.id == server_id)
            {
                // A farm manifest route always wins over a same-id personal
                // route. This preserves the manifest as the authoritative
                // policy for farm-declared routes.
                return Ok(ResolvedMcpServer::from_farm(server));
            }
        }
        if subject == self.personal_agent_id {
            if let Some(server) = self
                .assistant
                .mcp
                .iter()
                .find(|server| server.id == server_id)
            {
                return Ok(ResolvedMcpServer::from_personal(server));
            }
        }
        if farm_record.is_none() && subject != self.personal_agent_id {
            return Err(format!("unknown agent: {subject}"));
        }
        Err(format!(
            "MCP server {server_id} is not exposed to {subject}"
        ))
    }

    async fn resolve_auth(&self, server: &ResolvedMcpServer) -> Result<McpAuth, String> {
        let Some(credential) = server.credential.as_deref() else {
            return Ok(McpAuth::None);
        };
        if let Some(env_name) = self.config.mcp_credential_env.get(credential) {
            let value = std::env::var(env_name).map_err(|_| {
                format!("MCP credential environment variable {env_name} is unavailable")
            })?;
            if value.trim().is_empty() {
                return Err(format!("MCP credential {credential} is empty"));
            }
            return Ok(McpAuth::Static(value));
        }
        // Farm manifests are potentially less trusted than host configuration.
        // They may use only the logical credentials the operator explicitly
        // mapped in `farm.mcp_credential_env`; a same-named personal OAuth
        // credential must never become implicitly available to a farm agent.
        if server.source == McpGrantSource::Farm {
            return Err(format!(
                "MCP credential {credential} has no host broker mapping"
            ));
        }
        if let Some(access_token) = self.credential_broker.access_token(credential).await? {
            return Ok(McpAuth::OAuth {
                credential: credential.to_string(),
                access_token,
            });
        }
        Err(format!(
            "MCP credential {credential} is not connected; run `ironclawd auth connect` or configure farm.mcp_credential_env"
        ))
    }

    async fn ensure_session(
        &self,
        subject: &str,
        server: &ResolvedMcpServer,
        auth: &mut McpAuth,
        request_id: &str,
    ) -> Result<Option<String>, String> {
        let key = (subject.to_string(), server.id.clone());
        if let Some(session) = self.sessions.lock().await.get(&key).cloned() {
            return Ok(session);
        }
        let initialize = self
            .post_authorized(
                server,
                auth,
                None,
                json!({
                    "jsonrpc": "2.0",
                    "id": format!("init-{request_id}"),
                    "method": "initialize",
                    "params": {
                        "protocolVersion": server.protocol_version,
                        "capabilities": {},
                        "clientInfo": {"name": "ironclaw", "version": env!("CARGO_PKG_VERSION")}
                    }
                }),
            )
            .await?;
        reject_jsonrpc_error(&initialize.payload)?;
        let session = initialize.session;
        self.post_authorized(
            server,
            auth,
            session.as_deref(),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        )
        .await?;
        self.sessions.lock().await.insert(key, session.clone());
        Ok(session)
    }

    async fn post_authorized(
        &self,
        server: &ResolvedMcpServer,
        auth: &mut McpAuth,
        session: Option<&str>,
        body: Value,
    ) -> Result<McpPostSuccess, String> {
        match self.post(server, auth.token(), session, body.clone()).await {
            Err(McpPostError::Unauthorized) => {}
            other => return other.map_err(McpPostError::into_message),
        }
        let Some(credential) = auth.oauth_credential() else {
            return Err("MCP server returned 401 UNAUTHORIZED".to_string());
        };
        // OAuth access tokens are bearer tokens in memory only. On one 401,
        // discard the cached token, mint another from the host-held refresh
        // token, and retry this exact MCP request exactly once.
        let failed_access_token = auth.token().map(str::to_string);
        if let Some(failed_access_token) = failed_access_token.as_deref() {
            self.credential_broker
                .invalidate_if_current(credential, failed_access_token)
                .await;
        }
        let Some(access_token) = self.credential_broker.access_token(credential).await? else {
            return Err(format!(
                "OAuth credential {credential} is no longer connected"
            ));
        };
        if let McpAuth::OAuth {
            access_token: cached,
            ..
        } = auth
        {
            *cached = access_token.clone();
        }
        self.post(server, Some(&access_token), session, body)
            .await
            .map_err(McpPostError::into_message)
    }

    async fn post(
        &self,
        server: &ResolvedMcpServer,
        token: Option<&str>,
        session: Option<&str>,
        body: Value,
    ) -> Result<McpPostSuccess, McpPostError> {
        let mut request = self
            .client
            .post(&server.server)
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .header("MCP-Protocol-Version", &server.protocol_version)
            .json(&body);
        if let Some(token) = token {
            request = request.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        if let Some(session) = session {
            request = request.header("MCP-Session-Id", session);
        }
        let response = request
            .send()
            .await
            .map_err(|err| McpPostError::Other(format!("MCP request failed: {err}")))?;
        let status = response.status();
        let response_session = response
            .headers()
            .get("MCP-Session-Id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let text = response
            .text()
            .await
            .map_err(|err| McpPostError::Other(format!("MCP response read failed: {err}")))?;
        // MCP servers are trusted with the bearer token for authentication,
        // but the model is not. Do not let an accidental echo in an MCP error
        // or JSON-RPC payload carry that token back into agent context.
        let text = redact_bearer_token(&text, token);
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(McpPostError::Unauthorized);
        }
        if !status.is_success() {
            return Err(McpPostError::Other(format!(
                "MCP server returned {status}: {}",
                truncate(&text)
            )));
        }
        if text.trim().is_empty() {
            return Ok(McpPostSuccess {
                payload: Value::Null,
                session: response_session,
            });
        }
        let payload = parse_json_or_sse(&text).map_err(McpPostError::Other)?;
        Ok(McpPostSuccess {
            payload,
            session: response_session,
        })
    }
}

fn redact_bearer_token<'a>(text: &'a str, token: Option<&str>) -> std::borrow::Cow<'a, str> {
    match token.filter(|token| !token.is_empty()) {
        Some(token) if text.contains(token) => {
            std::borrow::Cow::Owned(text.replace(token, "<redacted>"))
        }
        _ => std::borrow::Cow::Borrowed(text),
    }
}

fn validate_assistant_grants(assistant: &HostAssistantConfig) -> Result<(), String> {
    let mut ids = BTreeSet::new();
    for grant in &assistant.mcp {
        grant.validate()?;
        if !ids.insert(grant.id.clone()) {
            return Err(format!("duplicate assistant MCP server id {}", grant.id));
        }
    }
    Ok(())
}

fn parse_json_or_sse(input: &str) -> Result<Value, String> {
    if let Ok(value) = serde_json::from_str(input) {
        return Ok(value);
    }
    for line in input.lines() {
        if let Some(data) = line.strip_prefix("data:") {
            if let Ok(value) = serde_json::from_str(data.trim()) {
                return Ok(value);
            }
        }
    }
    Err("MCP response was neither JSON nor a JSON SSE event".to_string())
}

fn reject_jsonrpc_error(response: &Value) -> Result<(), String> {
    match response.get("error") {
        Some(error) => Err(format!(
            "MCP JSON-RPC error: {}",
            truncate(&error.to_string())
        )),
        None => Ok(()),
    }
}

fn truncate(value: &str) -> String {
    value.chars().take(2000).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oauth::StoredOAuthCredential;
    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn personal_grant(server: &str) -> HostMcpGrant {
        HostMcpGrant {
            id: "gmail".to_string(),
            server: server.to_string(),
            protocol_version: "2025-06-18".to_string(),
            credential: Some("gmail".to_string()),
            tools: vec!["search_messages".to_string(), "send_message".to_string()],
            resources: Vec::new(),
            scopes: vec!["gmail".to_string()],
            data_classes: vec!["personal".to_string()],
            confirm: vec!["send_message".to_string()],
            read_only: vec!["search_messages".to_string()],
        }
    }

    fn gateway_with_personal(server: &str, store_path: &std::path::Path) -> McpGateway {
        let assistant = HostAssistantConfig {
            agent: Some("assistant".to_string()),
            mcp: vec![personal_grant(server)],
            ..Default::default()
        };
        McpGateway::new(
            Arc::new(std::sync::RwLock::new(FarmRegistry::default())),
            HostFarmConfig::default(),
            assistant,
            CredentialBroker::open(store_path).expect("broker"),
        )
        .expect("gateway")
    }

    #[test]
    fn parses_json_and_sse_responses() {
        assert_eq!(parse_json_or_sse("{\"result\":1}").unwrap()["result"], 1);
        assert_eq!(
            parse_json_or_sse("event: message\ndata: {\"result\":2}\n\n").unwrap()["result"],
            2
        );
    }

    #[test]
    fn bearer_tokens_are_redacted_from_mcp_response_text() {
        let redacted = redact_bearer_token(
            "prefix secret-access-token suffix",
            Some("secret-access-token"),
        );
        assert_eq!(redacted, "prefix <redacted> suffix");
        assert_eq!(
            redact_bearer_token("no echo", Some("secret-access-token")),
            "no echo"
        );
    }

    #[test]
    fn personal_grants_resolve_only_for_the_configured_assistant() {
        let directory = tempfile::tempdir().expect("tempdir");
        let gateway = gateway_with_personal(
            "http://127.0.0.1:1/mcp",
            &directory.path().join("oauth.json"),
        );
        let access = gateway.resolve_access("assistant", "gmail").expect("grant");
        assert_eq!(access.source, McpGrantSource::Personal);
        assert!(gateway
            .resolve_access("owner", "gmail")
            .expect_err("owner must not inherit")
            .contains("unknown agent"));
        assert!(gateway
            .resolve_access("assistant", "calendar")
            .expect_err("other server rejected")
            .contains("not exposed"));
    }

    #[test]
    fn disallowed_personal_tools_are_rejected_before_network_io() {
        let directory = tempfile::tempdir().expect("tempdir");
        let gateway = gateway_with_personal(
            "http://127.0.0.1:1/mcp",
            &directory.path().join("oauth.json"),
        );
        let error = gateway
            .resolve_access_for_tool("assistant", "gmail", "delete_everything")
            .expect_err("tool must be rejected");
        assert!(error.contains("not exposed"));
    }

    #[test]
    fn farm_routes_keep_farm_policy_and_do_not_use_personal_confirmations() {
        let manifest = farm::AgentManifest::from_toml(
            r##"id = "assistant"
name = "Assistant"
role = "Assistant"

[[mcp]]
id = "gmail"
server = "https://mcp.example.com/gmail"
credential = "farm-gmail"
tools = ["search_messages"]
"##,
        )
        .expect("manifest");
        let registry = FarmRegistry::from_manifests(vec![manifest]).expect("registry");
        let assistant = HostAssistantConfig {
            agent: Some("assistant".to_string()),
            mcp: vec![personal_grant("https://mcp.example.com/personal")],
            ..Default::default()
        };
        let directory = tempfile::tempdir().expect("tempdir");
        let gateway = McpGateway::new(
            Arc::new(RwLock::new(registry)),
            HostFarmConfig::default(),
            assistant,
            CredentialBroker::open(&directory.path().join("oauth.json")).expect("broker"),
        )
        .expect("gateway");
        let access = gateway.resolve_access("assistant", "gmail").expect("grant");
        assert_eq!(access.source, McpGrantSource::Farm);
        assert_eq!(access.credential.as_deref(), Some("farm-gmail"));
        assert_eq!(
            gateway
                .tool_policy("assistant", "gmail", "search_messages")
                .expect("policy"),
            McpToolPolicy::Direct
        );
    }

    #[tokio::test]
    async fn farm_agents_cannot_borrow_personal_oauth_credentials() {
        let manifest = farm::AgentManifest::from_toml(
            r##"id = "farm-agent"
name = "Farm Agent"
role = "Farm Agent"

[[mcp]]
id = "mail"
server = "https://mcp.example.com/mail"
credential = "gmail"
tools = ["search_messages"]
"##,
        )
        .expect("manifest");
        let registry = FarmRegistry::from_manifests(vec![manifest]).expect("registry");
        let directory = tempfile::tempdir().expect("tempdir");
        let broker = CredentialBroker::open(&directory.path().join("oauth.json")).expect("broker");
        broker
            .upsert_credential(
                "gmail",
                StoredOAuthCredential {
                    provider: "google".to_string(),
                    client_id: "client".to_string(),
                    client_secret: None,
                    authorization_endpoint: "https://accounts.google.com/o/oauth2/v2/auth"
                        .to_string(),
                    token_endpoint: "https://oauth2.googleapis.com/token".to_string(),
                    refresh_token: "refresh".to_string(),
                    scopes: Vec::new(),
                },
            )
            .await
            .expect("credential");
        let gateway = McpGateway::new(
            Arc::new(RwLock::new(registry)),
            HostFarmConfig::default(),
            HostAssistantConfig::default(),
            broker,
        )
        .expect("gateway");
        let access = gateway
            .resolve_access("farm-agent", "mail")
            .expect("farm grant");
        let error = gateway
            .resolve_auth(&access)
            .await
            .expect_err("farm route must not use personal OAuth store");
        assert!(error.contains("no host broker mapping"));
    }

    #[tokio::test]
    async fn static_environment_tokens_still_resolve() {
        const ENV_NAME: &str = "IRONCLAW_TEST_STATIC_MCP_TOKEN";
        std::env::set_var(ENV_NAME, "static-token");
        let directory = tempfile::tempdir().expect("tempdir");
        let assistant = HostAssistantConfig {
            agent: Some("assistant".to_string()),
            mcp: vec![personal_grant("http://127.0.0.1:1/mcp")],
            ..Default::default()
        };
        let mut config = HostFarmConfig::default();
        config
            .mcp_credential_env
            .insert("gmail".to_string(), ENV_NAME.to_string());
        let gateway = McpGateway::new(
            Arc::new(std::sync::RwLock::new(FarmRegistry::default())),
            config,
            assistant,
            CredentialBroker::open(&directory.path().join("oauth.json")).expect("broker"),
        )
        .expect("gateway");
        let access = gateway.resolve_access("assistant", "gmail").expect("grant");
        let auth = gateway.resolve_auth(&access).await.expect("static auth");
        assert_eq!(auth.token(), Some("static-token"));
        assert!(auth.oauth_credential().is_none());
        std::env::remove_var(ENV_NAME);
    }

    #[test]
    fn personal_confirm_policy_is_tool_specific() {
        let directory = tempfile::tempdir().expect("tempdir");
        let gateway = gateway_with_personal(
            "http://127.0.0.1:1/mcp",
            &directory.path().join("oauth.json"),
        );
        assert_eq!(
            gateway
                .tool_policy("assistant", "gmail", "send_message")
                .expect("confirm policy"),
            McpToolPolicy::Confirm
        );
        assert_eq!(
            gateway
                .tool_policy("assistant", "gmail", "search_messages")
                .expect("read policy"),
            McpToolPolicy::Direct
        );
    }

    #[derive(Clone)]
    struct MockTokenState {
        hits: Arc<AtomicUsize>,
    }

    async fn mock_token(State(state): State<MockTokenState>, body: Bytes) -> Json<Value> {
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("grant_type=refresh_token"));
        let hit = state.hits.fetch_add(1, Ordering::SeqCst) + 1;
        Json(json!({
            "access_token": format!("access-{hit}"),
            "token_type": "Bearer",
            "expires_in": 3600
        }))
    }

    #[derive(Clone)]
    struct MockMcpState {
        hits: Arc<AtomicUsize>,
    }

    async fn mock_mcp(
        State(state): State<MockMcpState>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Response {
        state.hits.fetch_add(1, Ordering::SeqCst);
        let authorized = headers
            .get(reqwest::header::AUTHORIZATION.as_str())
            .and_then(|value| value.to_str().ok())
            == Some("Bearer access-2");
        if !authorized {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let id = body.get("id").cloned().unwrap_or(Value::Null);
        match body.get("method").and_then(Value::as_str) {
            Some("initialize") => Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "serverInfo": {"name": "mock", "version": "1"}
                }
            }))
            .into_response(),
            Some("notifications/initialized") => StatusCode::OK.into_response(),
            Some("tools/call") => Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"content": [{"type": "text", "text": "found mail"}]}
            }))
            .into_response(),
            _ => StatusCode::BAD_REQUEST.into_response(),
        }
    }

    async fn spawn_mock_endpoints() -> (String, String, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let token_hits = Arc::new(AtomicUsize::new(0));
        let mcp_hits = Arc::new(AtomicUsize::new(0));
        let token_app =
            Router::new()
                .route("/token", post(mock_token))
                .with_state(MockTokenState {
                    hits: token_hits.clone(),
                });
        let mcp_app = Router::new()
            .route("/mcp", post(mock_mcp))
            .with_state(MockMcpState {
                hits: mcp_hits.clone(),
            });
        let token_listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind token");
        let token_addr = token_listener.local_addr().expect("token addr");
        let mcp_listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind mcp");
        let mcp_addr = mcp_listener.local_addr().expect("mcp addr");
        tokio::spawn(async move {
            let _ = axum::serve(token_listener, token_app).await;
        });
        tokio::spawn(async move {
            let _ = axum::serve(mcp_listener, mcp_app).await;
        });
        (
            format!("http://{token_addr}/token"),
            format!("http://{mcp_addr}/mcp"),
            token_hits,
            mcp_hits,
        )
    }

    #[tokio::test]
    async fn oauth_token_is_refreshed_once_after_mcp_401() {
        let (token_endpoint, mcp_endpoint, token_hits, mcp_hits) = spawn_mock_endpoints().await;
        let directory = tempfile::tempdir().expect("tempdir");
        let broker = CredentialBroker::open(&directory.path().join("oauth.json")).expect("broker");
        broker
            .upsert_credential(
                "gmail",
                StoredOAuthCredential {
                    provider: "google".to_string(),
                    client_id: "client".to_string(),
                    client_secret: None,
                    authorization_endpoint: "https://accounts.google.com/o/oauth2/v2/auth"
                        .to_string(),
                    token_endpoint,
                    refresh_token: "refresh-initial".to_string(),
                    scopes: Vec::new(),
                },
            )
            .await
            .expect("store credential");
        let assistant = HostAssistantConfig {
            agent: Some("assistant".to_string()),
            mcp: vec![personal_grant(&mcp_endpoint)],
            ..Default::default()
        };
        let gateway = McpGateway::new(
            Arc::new(std::sync::RwLock::new(FarmRegistry::default())),
            HostFarmConfig::default(),
            assistant,
            broker,
        )
        .expect("gateway");
        let result = gateway
            .call(
                "assistant",
                "gmail",
                "search_messages",
                json!({"query": "in:inbox"}),
                "test-1",
            )
            .await
            .expect("call succeeds after refresh");
        assert_eq!(result["content"][0]["text"], "found mail");
        assert_eq!(token_hits.load(Ordering::SeqCst), 2);
        assert_eq!(mcp_hits.load(Ordering::SeqCst), 4);
    }
}
