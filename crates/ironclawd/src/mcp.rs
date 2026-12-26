use crate::oauth::CredentialBroker;
use common::config::{HostAssistantConfig, HostFarmConfig, HostMcpGrant};
use farm::FarmRegistry;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, WWW_AUTHENTICATE};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, RwLock};
use tokio::sync::Mutex;

/// Offered to servers that are not configured yet; they may answer with an
/// older version, which is then used from there on.
const PROTOCOL_VERSION: &str = "2025-06-18";
/// Safety stop for servers whose tool list never ends.
const MAX_TOOL_PAGES: usize = 50;

type McpSessionKey = (String, String);
type McpSessionCache = HashMap<McpSessionKey, Option<String>>;

#[derive(Clone)]
pub struct McpGateway {
    client: reqwest::Client,
    registry: Arc<RwLock<FarmRegistry>>,
    config: Arc<HostFarmConfig>,
    /// The owner's own MCP servers. Replaced when they add or change one.
    personal: Arc<RwLock<Arc<Vec<HostMcpGrant>>>>,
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

    /// A server that is not configured yet.
    fn candidate(url: &str) -> Self {
        Self {
            source: McpGrantSource::Personal,
            id: String::new(),
            server: url.to_string(),
            protocol_version: PROTOCOL_VERSION.to_string(),
            credential: None,
            tools: Vec::new(),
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
    /// 401, with the `WWW-Authenticate` header if there was one.
    Unauthorized(Option<String>),
    /// 404 for a request in a session: the server has forgotten it.
    SessionGone,
    Other(String),
}

/// A tool as its server describes it.
#[derive(Clone, Debug, PartialEq)]
pub struct McpTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    /// The server says the tool changes nothing.
    pub read_only: bool,
}

#[derive(Debug)]
pub struct DiscoveredServer {
    pub protocol_version: String,
    pub tools: Vec<McpTool>,
}

#[derive(Debug)]
pub enum DiscoverError {
    /// The server wants a sign-in; carries its `WWW-Authenticate` header.
    SignInNeeded(Option<String>),
    Failed(String),
}

impl From<McpPostError> for DiscoverError {
    fn from(err: McpPostError) -> Self {
        match err {
            McpPostError::Unauthorized(challenge) => Self::SignInNeeded(challenge),
            other => Self::Failed(other.into_message()),
        }
    }
}

impl McpPostError {
    fn into_message(self) -> String {
        match self {
            Self::Unauthorized(_) => "MCP server returned 401 UNAUTHORIZED; if this keeps happening the owner has to sign in to it again".to_string(),
            Self::SessionGone => "MCP server dropped the session".to_string(),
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
            personal: Arc::new(RwLock::new(Arc::new(assistant.mcp))),
            personal_agent_id,
            credential_broker,
            sessions: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    fn personal(&self) -> Arc<Vec<HostMcpGrant>> {
        self.personal
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    /// Swap in changed servers. Sessions are dropped with them: they may
    /// belong to another server or sign-in now.
    pub async fn set_personal_grants(&self, grants: Vec<HostMcpGrant>) {
        let grants = Arc::new(grants);
        *self.personal.write().unwrap_or_else(|err| err.into_inner()) = grants;
        self.sessions.lock().await.clear();
    }

    /// The same gateway for one message the owner wrote in a group: the
    /// group's agent may use the named servers. `None` if there are none.
    pub fn lent_to(&self, agent_id: &str, servers: &[String]) -> Option<Self> {
        if agent_id == self.personal_agent_id {
            return None;
        }
        let lent = self
            .personal()
            .iter()
            .filter(|grant| servers.contains(&grant.id))
            .cloned()
            .collect::<Vec<_>>();
        (!lent.is_empty()).then(|| Self {
            personal: Arc::new(RwLock::new(Arc::new(lent))),
            personal_agent_id: agent_id.to_string(),
            ..self.clone()
        })
    }

    pub fn credentials(&self) -> &CredentialBroker {
        &self.credential_broker
    }

    pub fn has_personal_grants(&self, subject: &str) -> bool {
        subject == self.personal_agent_id && !self.personal().is_empty()
    }

    pub fn personal_grants_for(&self, subject: &str) -> Arc<Vec<HostMcpGrant>> {
        if subject == self.personal_agent_id {
            self.personal()
        } else {
            Arc::default()
        }
    }

    /// Whether the owner still has to sign in before this server answers.
    pub fn needs_sign_in(&self, grant: &HostMcpGrant) -> bool {
        grant.credential.as_deref().is_some_and(|credential| {
            !self.config.mcp_credential_env.contains_key(credential)
                && !self.credential_broker.has_credential(credential)
        })
    }

    /// Whether the owner listed this tool as one that only reads.
    pub fn is_read_only(&self, subject: &str, server_id: &str, tool: &str) -> bool {
        self.resolve_access_for_tool(subject, server_id, tool)
            .is_ok_and(|server| server.source == McpGrantSource::Personal)
            && self.personal().iter().any(|grant| {
                grant.id == server_id && grant.read_only.iter().any(|listed| listed == tool)
            })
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
        self.request(
            subject,
            &server,
            "tools/call",
            json!({"name": tool, "arguments": arguments}),
            request_id,
        )
        .await
    }

    /// What the tools `subject` may use on a server do and take.
    pub async fn describe_tools(
        &self,
        subject: &str,
        server_id: &str,
    ) -> Result<Vec<McpTool>, String> {
        let server = self.resolve_access(subject, server_id)?;
        let mut tools = Vec::new();
        let mut cursor = None;
        for page in 0..MAX_TOOL_PAGES {
            let result = self
                .request(
                    subject,
                    &server,
                    "tools/list",
                    list_tools_params(cursor.as_deref()),
                    &format!("tools-{page}"),
                )
                .await?;
            cursor = take_tool_page(&result, &mut tools);
            if cursor.is_none() {
                break;
            }
        }
        tools.retain(|tool| server.tools.contains(&tool.name));
        Ok(tools)
    }

    /// Say hello to a server that is not configured yet and list its tools.
    pub async fn discover(
        &self,
        url: &str,
        token: Option<&str>,
    ) -> Result<DiscoveredServer, DiscoverError> {
        let mut server = ResolvedMcpServer::candidate(url);
        let hello = self
            .post(&server, token, None, initialize_body(&server, "connect"))
            .await?;
        reject_jsonrpc_error(&hello.payload).map_err(DiscoverError::Failed)?;
        let Some(result) = hello.payload.get("result") else {
            return Err(DiscoverError::Failed(
                "the address answered, but not as an MCP server".to_string(),
            ));
        };
        if let Some(version) = result.get("protocolVersion").and_then(Value::as_str) {
            server.protocol_version = version.to_string();
        }
        let session = hello.session.as_deref();
        self.post(&server, token, session, initialized_body())
            .await?;
        let mut tools = Vec::new();
        let mut cursor = None;
        for page in 0..MAX_TOOL_PAGES {
            let body = json!({
                "jsonrpc": "2.0",
                "id": format!("connect-tools-{page}"),
                "method": "tools/list",
                "params": list_tools_params(cursor.as_deref()),
            });
            let answer = self.post(&server, token, session, body).await?;
            reject_jsonrpc_error(&answer.payload).map_err(DiscoverError::Failed)?;
            let result = answer.payload.get("result").unwrap_or(&Value::Null);
            cursor = take_tool_page(result, &mut tools);
            if cursor.is_none() {
                break;
            }
        }
        Ok(DiscoveredServer {
            protocol_version: server.protocol_version,
            tools,
        })
    }

    /// One request in the subject's session. Servers forget sessions when they
    /// restart, so a request that finds its session gone starts a new one.
    async fn request(
        &self,
        subject: &str,
        server: &ResolvedMcpServer,
        method: &str,
        params: Value,
        request_id: &str,
    ) -> Result<Value, String> {
        let mut auth = self.resolve_auth(server).await?;
        let body = json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": method,
            "params": params,
        });
        let mut retried = false;
        loop {
            let session = self
                .ensure_session(subject, server, &mut auth, request_id)
                .await?;
            match self
                .post_authorized(server, &mut auth, session.as_deref(), body.clone())
                .await
            {
                Ok(response) => {
                    reject_jsonrpc_error(&response.payload)?;
                    return Ok(response
                        .payload
                        .get("result")
                        .cloned()
                        .unwrap_or(Value::Null));
                }
                Err(McpPostError::SessionGone) if !retried => {
                    retried = true;
                    self.sessions
                        .lock()
                        .await
                        .remove(&(subject.to_string(), server.id.clone()));
                }
                Err(err) => return Err(err.into_message()),
            }
        }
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
            if let Some(server) = self.personal().iter().find(|server| server.id == server_id) {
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
            "MCP credential {credential} is not connected; the owner has to sign in to {} first",
            server.id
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
            .post_authorized(server, auth, None, initialize_body(server, request_id))
            .await
            .map_err(McpPostError::into_message)?;
        reject_jsonrpc_error(&initialize.payload)?;
        let session = initialize.session;
        self.post_authorized(server, auth, session.as_deref(), initialized_body())
            .await
            .map_err(McpPostError::into_message)?;
        self.sessions.lock().await.insert(key, session.clone());
        Ok(session)
    }

    async fn post_authorized(
        &self,
        server: &ResolvedMcpServer,
        auth: &mut McpAuth,
        session: Option<&str>,
        body: Value,
    ) -> Result<McpPostSuccess, McpPostError> {
        let challenge = match self.post(server, auth.token(), session, body.clone()).await {
            Err(McpPostError::Unauthorized(challenge)) => challenge,
            other => return other,
        };
        let Some(credential) = auth.oauth_credential() else {
            return Err(McpPostError::Unauthorized(challenge));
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
        let Some(access_token) = self
            .credential_broker
            .access_token(credential)
            .await
            .map_err(McpPostError::Other)?
        else {
            return Err(McpPostError::Other(format!(
                "OAuth credential {credential} is no longer connected"
            )));
        };
        if let McpAuth::OAuth {
            access_token: cached,
            ..
        } = auth
        {
            *cached = access_token.clone();
        }
        self.post(server, Some(&access_token), session, body).await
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
        let challenge = response
            .headers()
            .get(WWW_AUTHENTICATE)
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
            return Err(McpPostError::Unauthorized(challenge));
        }
        if status == reqwest::StatusCode::NOT_FOUND && session.is_some() {
            return Err(McpPostError::SessionGone);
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

fn initialize_body(server: &ResolvedMcpServer, request_id: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": format!("init-{request_id}"),
        "method": "initialize",
        "params": {
            "protocolVersion": server.protocol_version,
            "capabilities": {},
            "clientInfo": {"name": "ironclaw", "version": env!("CARGO_PKG_VERSION")}
        }
    })
}

fn initialized_body() -> Value {
    json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
}

fn list_tools_params(cursor: Option<&str>) -> Value {
    match cursor {
        Some(cursor) => json!({"cursor": cursor}),
        None => json!({}),
    }
}

/// Collect one `tools/list` page and return the cursor of the next. Names end
/// up in the prompt, so anything that is not a plain name is left out.
fn take_tool_page(result: &Value, tools: &mut Vec<McpTool>) -> Option<String> {
    for tool in result
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let name = tool.get("name").and_then(Value::as_str).unwrap_or_default();
        let plain = !name.is_empty()
            && name.len() <= 128
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':'));
        if !plain || tools.iter().any(|known| known.name == name) {
            continue;
        }
        tools.push(McpTool {
            name: name.to_string(),
            description: tool
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            input_schema: tool.get("inputSchema").cloned().unwrap_or(Value::Null),
            read_only: tool
                .pointer("/annotations/readOnlyHint")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        });
    }
    result
        .get("nextCursor")
        .and_then(Value::as_str)
        .filter(|cursor| !cursor.is_empty())
        .map(str::to_string)
}

fn redact_bearer_token<'a>(text: &'a str, token: Option<&str>) -> std::borrow::Cow<'a, str> {
    match token.filter(|token| !token.is_empty()) {
        Some(token) if text.contains(token) => {
            std::borrow::Cow::Owned(text.replace(token, "<redacted>"))
        }
        _ => std::borrow::Cow::Borrowed(text),
    }
}

pub(crate) fn validate_assistant_grants(assistant: &HostAssistantConfig) -> Result<(), String> {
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
    // Progress notifications can come before the answer in the same stream.
    let mut first = None;
    for line in input.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(data.trim()) else {
            continue;
        };
        if value.get("result").is_some() || value.get("error").is_some() {
            return Ok(value);
        }
        first = first.or(Some(value));
    }
    if let Some(value) = first {
        return Ok(value);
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
    fn lent_servers_reach_only_the_named_agent_and_only_the_named_servers() {
        let directory = tempfile::tempdir().expect("tempdir");
        let gateway = gateway_with_personal(
            "http://127.0.0.1:1/mcp",
            &directory.path().join("oauth.json"),
        );
        let group = "whatsapp-group-1";
        let lent = gateway
            .lent_to(group, &["gmail".to_string()])
            .expect("lent");
        assert!(lent.has_personal_grants(group));
        assert!(lent.resolve_access(group, "gmail").is_ok());
        assert!(lent.resolve_access("whatsapp-group-2", "gmail").is_err());
        assert!(!gateway.has_personal_grants(group));
        assert!(gateway.resolve_access(group, "gmail").is_err());
        assert!(gateway.lent_to(group, &["other".to_string()]).is_none());
        assert!(gateway.lent_to(group, &[]).is_none());
        // The owner's own chats keep every server.
        assert!(gateway
            .lent_to("assistant", &["gmail".to_string()])
            .is_none());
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
                    ..Default::default()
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
                    ..Default::default()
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
