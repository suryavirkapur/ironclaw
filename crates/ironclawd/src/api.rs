use axum::body::{Body, Bytes};
use axum::extract::{Extension, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Request, Response, StatusCode};
use axum::middleware::{self, Next};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Component, Path as FsPath, PathBuf};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};
use utoipa::{IntoParams, OpenApi, ToSchema};
use utoipa_scalar::{Scalar, Servable};

use crate::AppState;

/// openapi doc aggregator
#[derive(OpenApi)]
#[openapi(
    info(
        title = "ironclaw host api",
        version = "0.10.0",
        description = "ironclaw security-first ai agent runtime — host daemon api"
    ),
    tags(
        (name = "channels", description = "channel webhook receivers"),
        (name = "gateway", description = "gateway pairing and status"),
        (name = "admin", description = "admin panel endpoints"),
        (name = "memory", description = "host-side memory management"),
        (name = "soul-guard", description = "soul change approval"),
        (name = "heartbeat", description = "proactive heartbeat status"),
        (name = "health", description = "health and readiness")
    ),
    paths(
        health_handler,
        readiness_handler,
        channel_telegram_webhook,
        channel_whatsapp_webhook,
        channel_whatsapp_verify,
        admin_vms_list,
        admin_vm_detail,
        admin_vm_stop,
        admin_keys_list,
        admin_key_set,
        admin_key_delete,
        admin_memory_list,
        admin_memory_detail,
        admin_heartbeat_status,
    ),
    components(
        schemas(
            HealthResponse,
            ReadinessResponse,
            channels::telegram::TelegramUpdate,
            channels::telegram::TelegramMessage,
            channels::telegram::TelegramChat,
            channels::whatsapp::WhatsAppWebhook,
            channels::whatsapp::WhatsAppEntry,
            channels::whatsapp::WhatsAppChange,
            channels::whatsapp::WhatsAppValue,
            channels::whatsapp::WhatsAppMetadata,
            channels::whatsapp::WhatsAppInboundMessage,
            channels::whatsapp::WhatsAppText,
            channels::whatsapp::WhatsAppContact,
            channels::whatsapp::WhatsAppProfile,
            channels::whatsapp::WhatsAppStatus,
            channels::whatsapp::WhatsAppMedia,
            channels::whatsapp::WhatsAppLocation,
            channels::whatsapp::WhatsAppInteractive,
            channels::whatsapp::WhatsAppButtonReply,
            channels::whatsapp::WhatsAppListReply,
            channels::whatsapp::WhatsAppReaction,
            channels::whatsapp::WhatsAppMessageContext,
            WhatsAppVerifyQuery,
            VmSummary,
            VmDetail,
            ApiKeyEntry,
            ApiKeySetRequest,
            MemorySummary,
            MemoryDetail,
            HeartbeatStatus,
            ApiError,
        )
    ),
)]
pub struct ApiDoc;

/// build the complete router with openapi + scalar ui
pub fn build_router(state: AppState) -> Router {
    let public_routes = Router::new()
        // health
        .route("/api/health", get(health_handler))
        .route("/api/ready", get(readiness_handler))
        // channel webhooks
        .route(
            "/api/channels/telegram/webhook",
            post(channel_telegram_webhook),
        )
        .route(
            "/api/channels/whatsapp/webhook",
            get(channel_whatsapp_verify).post(channel_whatsapp_webhook),
        )
        .route(
            "/a2a/{agent_id}/.well-known/agent-card.json",
            get(farm_agent_card),
        );
    let protected_routes = Router::new()
        .route("/api/auth/ws-ticket", post(create_ws_ticket))
        // admin: vms
        .route("/api/admin/vms", get(admin_vms_list))
        .route("/api/admin/vms/{vm_id}", get(admin_vm_detail))
        .route("/api/admin/vms/{vm_id}/stop", post(admin_vm_stop))
        // admin: api keys
        .route("/api/admin/keys", get(admin_keys_list))
        .route(
            "/api/admin/keys/{key_name}",
            post(admin_key_set).delete(admin_key_delete),
        )
        // admin: memory
        .route("/api/admin/memory", get(admin_memory_list))
        .route("/api/admin/memory/{memory_id}", get(admin_memory_detail))
        // heartbeat
        .route("/api/admin/heartbeat", get(admin_heartbeat_status))
        // agent farm control plane
        .route("/api/farm/agents", get(farm_agents_list))
        .route("/api/farm/marketplace", get(farm_marketplace))
        .route(
            "/api/farm/agents/{agent_id}/capabilities",
            get(farm_agent_capabilities),
        )
        .route(
            "/api/farm/agents/{agent_id}/source",
            get(farm_agent_source).put(farm_agent_source_update),
        )
        .route(
            "/api/farm/agents/{agent_id}/wasm-tools/{tool_id}/module",
            put(farm_agent_wasm_module_update),
        )
        .route(
            "/api/farm/tasks",
            get(farm_tasks_list).post(farm_task_create),
        )
        .route("/api/farm/tasks/{task_id}", get(farm_task_detail))
        .route(
            "/api/farm/artifacts/{artifact_id}",
            get(farm_artifact_download),
        )
        .route(
            "/api/farm/artifacts/{artifact_id}/metadata",
            get(farm_artifact_metadata),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            control_plane_auth,
        ));
    public_routes
        .merge(protected_routes)
        .with_state(state)
        .merge(Scalar::with_url("/api/docs", ApiDoc::openapi()))
}

#[derive(Deserialize)]
struct CreateWsTicketRequest {
    agent_id: String,
}

#[derive(Serialize)]
struct CreateWsTicketResponse {
    ticket: String,
    expires_at_ms: u64,
}

async fn create_ws_ticket(
    State(state): State<AppState>,
    Extension(principal): Extension<security::ControlPlanePrincipal>,
    Json(request): Json<CreateWsTicketRequest>,
) -> Result<Json<CreateWsTicketResponse>, (StatusCode, Json<ApiError>)> {
    require_agent_access(&principal, &request.agent_id)?;
    let (ticket, expires_at_ms) = state
        .issue_ws_ticket(principal, &request.agent_id)
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiError::new(error.to_string())),
            )
        })?;
    Ok(Json(CreateWsTicketResponse {
        ticket,
        expires_at_ms,
    }))
}

pub(crate) async fn control_plane_auth(
    State(state): State<AppState>,
    mut request: Request<Body>,
    next: Next,
) -> Response<Body> {
    let request_id = format!("req-{:016x}", rand::random::<u64>());
    let method = request.method().as_str().to_string();
    let path = request.uri().path().to_string();
    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().strip_prefix("Bearer "));
    let principal = if state.host_config.security.control_plane.enabled {
        token.and_then(|value| state.control_plane_authorizer.authenticate(value))
    } else {
        Some(security::ControlPlanePrincipal::new(
            "local-development",
            "local-development",
            security::ControlPlaneRole::Admin,
            state
                .host_config
                .farm
                .entry_agent
                .clone()
                .unwrap_or_else(|| "cli".to_string()),
            Vec::new(),
        ))
    };
    let Some(principal) = principal else {
        let response = api_auth_error(StatusCode::UNAUTHORIZED, "valid bearer token required");
        audit_control_plane(
            &state,
            &request_id,
            None,
            &method,
            &path,
            "authenticate",
            "control-plane",
            "deny",
            response.status().as_u16(),
        );
        return response;
    };
    let write = !matches!(
        request.method(),
        &axum::http::Method::GET | &axum::http::Method::HEAD
    );
    let admin_route = path.starts_with("/api/admin/") || path.starts_with("/api/soul-guard/");
    let authorized = if admin_route {
        principal.role == security::ControlPlaneRole::Admin
    } else if write {
        principal.role.can_write()
    } else {
        true
    };
    if !authorized {
        let response = api_auth_error(
            StatusCode::FORBIDDEN,
            "principal role does not permit this action",
        );
        audit_control_plane(
            &state,
            &request_id,
            Some(&principal),
            &method,
            &path,
            if write { "write" } else { "read" },
            &path,
            "deny",
            response.status().as_u16(),
        );
        return response;
    }
    if state.host_config.security.control_plane.enabled {
        let rate_limit_identity = format!("organization:{}", principal.organization_id);
        if let Err(error) =
            crate::enforce_rate_limit(&state, &rate_limit_identity, "control-plane", 0)
        {
            let response = api_auth_error(StatusCode::TOO_MANY_REQUESTS, &error.to_string());
            audit_control_plane(
                &state,
                &request_id,
                Some(&principal),
                &method,
                &path,
                "rate_limit",
                &path,
                "deny",
                response.status().as_u16(),
            );
            return response;
        }
    }
    request.extensions_mut().insert(principal.clone());
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        "x-request-id",
        HeaderValue::from_str(&request_id).expect("request id is a valid header"),
    );
    audit_control_plane(
        &state,
        &request_id,
        Some(&principal),
        &method,
        &path,
        if write { "write" } else { "read" },
        &path,
        if response.status().is_success() {
            "allow"
        } else {
            "error"
        },
        response.status().as_u16(),
    );
    response
}

fn api_auth_error(status: StatusCode, message: &str) -> Response<Body> {
    let body = serde_json::to_vec(&ApiError::new(message)).unwrap_or_default();
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::WWW_AUTHENTICATE, "Bearer")
        .body(Body::from(body))
        .expect("static authentication response is valid")
}

#[allow(clippy::too_many_arguments)]
fn audit_control_plane(
    state: &AppState,
    request_id: &str,
    principal: Option<&security::ControlPlanePrincipal>,
    method: &str,
    path: &str,
    action: &str,
    resource: &str,
    decision: &str,
    status_code: u16,
) {
    let result = crate::open_security_db(state).and_then(|connection| {
        security::append_audit_event(
            &connection,
            &security::AuditEvent {
                request_id,
                occurred_at_ms: now_ms().unwrap_or_default() as i64,
                principal,
                method,
                path,
                action,
                resource,
                decision,
                status_code,
            },
        )
        .map_err(crate::IronclawError::new)
    });
    if let Err(error) = result {
        tracing::error!(request_id, "control-plane audit failed: {error}");
    }
}

// ---------------------------------------------------------------------------
// shared response types
// ---------------------------------------------------------------------------

/// standard api error envelope
#[derive(Debug, Serialize, ToSchema)]
pub struct ApiError {
    pub error: String,
}

impl ApiError {
    fn new(msg: impl Into<String>) -> Self {
        Self { error: msg.into() }
    }
}

/// health check response
#[derive(Debug, Serialize, ToSchema)]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
}

/// readiness probe response
#[derive(Debug, Serialize, ToSchema)]
pub struct ReadinessResponse {
    pub ready: bool,
    pub postgres: bool,
    pub firecracker: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct FarmAgentSummary {
    pub id: String,
    pub name: String,
    pub role: String,
    pub reports_to: Option<String>,
    pub enabled: bool,
    pub memory_engine: String,
    pub revision: String,
    pub wasm_tools: usize,
    pub mcp_servers: usize,
    pub a2a_skills: usize,
}

#[derive(Debug, Deserialize)]
struct CreateFarmTaskRequest {
    assignee: String,
    skill: String,
    #[serde(default)]
    context_id: Option<String>,
    #[serde(default)]
    parent_task_id: Option<String>,
    #[serde(default)]
    input: Value,
}

#[derive(Debug, Serialize)]
struct FarmAgentSourceResponse {
    agent_id: String,
    manifest_path: String,
    manifest_toml: String,
    wasm_tools: Vec<FarmWasmSource>,
    restart_required_after_save: bool,
}

#[derive(Debug, Serialize)]
struct FarmWasmSource {
    id: String,
    module: String,
    editable: bool,
}

#[derive(Debug, Deserialize)]
struct UpdateFarmAgentSourceRequest {
    manifest_toml: String,
}

#[derive(Debug, Serialize)]
struct UpdateFarmAgentSourceResponse {
    agent_id: String,
    status: String,
    restart_required: bool,
}

#[derive(Debug, Deserialize)]
struct UpdateWasmModuleRequest {
    base64: String,
}

#[derive(Debug, Serialize)]
struct UpdateWasmModuleResponse {
    agent_id: String,
    tool_id: String,
    module: String,
    bytes_written: usize,
    status: String,
}

// ---------------------------------------------------------------------------
// health endpoints
// ---------------------------------------------------------------------------

#[utoipa::path(
    get,
    path = "/api/health",
    tag = "health",
    responses(
        (status = 200, description = "service healthy", body = HealthResponse)
    )
)]
async fn health_handler() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".into(),
        version: env!("CARGO_PKG_VERSION").into(),
    })
}

#[utoipa::path(
    get,
    path = "/api/ready",
    tag = "health",
    responses(
        (status = 200, description = "readiness status", body = ReadinessResponse)
    )
)]
async fn readiness_handler(State(state): State<AppState>) -> Json<ReadinessResponse> {
    let firecracker_ok = state.host_config.firecracker.enabled;
    Json(ReadinessResponse {
        ready: true,
        postgres: false,
        firecracker: firecracker_ok,
    })
}

// ---------------------------------------------------------------------------
// agent farm control plane
// ---------------------------------------------------------------------------

async fn farm_agents_list(
    State(state): State<AppState>,
    Extension(principal): Extension<security::ControlPlanePrincipal>,
) -> Json<Vec<FarmAgentSummary>> {
    Json(
        state
            .farm_registry
            .agents()
            .filter(|record| principal.allows_agent(&record.manifest.id))
            .map(|record| FarmAgentSummary {
                id: record.manifest.id.clone(),
                name: record.manifest.name.clone(),
                role: record.manifest.role.clone(),
                reports_to: record.manifest.reports_to.clone(),
                enabled: record.manifest.enabled,
                memory_engine: record.manifest.memory.engine.clone(),
                revision: record.revision.clone(),
                wasm_tools: record.manifest.wasm_tools.len(),
                mcp_servers: record.manifest.mcp.len(),
                a2a_skills: record.manifest.skills.len(),
            })
            .collect(),
    )
}

async fn farm_marketplace(
    State(state): State<AppState>,
    Extension(principal): Extension<security::ControlPlanePrincipal>,
) -> Json<Vec<farm::MarketplaceItem>> {
    Json(
        farm::marketplace::catalog(&state.farm_registry)
            .into_iter()
            .filter(|item| principal.allows_agent(&item.agent_id))
            .collect(),
    )
}

async fn farm_agent_capabilities(
    State(state): State<AppState>,
    Extension(principal): Extension<security::ControlPlanePrincipal>,
    Path(agent_id): Path<String>,
) -> Result<Json<Vec<farm::Capability>>, (StatusCode, Json<ApiError>)> {
    require_agent_access(&principal, &agent_id)?;
    state
        .farm_registry
        .capabilities_for(&agent_id)
        .map(Json)
        .map_err(|err| (StatusCode::NOT_FOUND, Json(ApiError::new(err.to_string()))))
}

async fn farm_agent_source(
    State(state): State<AppState>,
    Extension(principal): Extension<security::ControlPlanePrincipal>,
    Path(agent_id): Path<String>,
) -> Result<Json<FarmAgentSourceResponse>, (StatusCode, Json<ApiError>)> {
    require_agent_access(&principal, &agent_id)?;
    let record = state.farm_registry.get(&agent_id).ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            Json(ApiError::new(format!("agent not found: {agent_id}"))),
        )
    })?;
    let manifest_toml =
        std::fs::read_to_string(&record.manifest_path).map_err(|err| manifest_io_error(err))?;
    Ok(Json(FarmAgentSourceResponse {
        agent_id,
        manifest_path: display_path(&record.manifest_path),
        manifest_toml,
        wasm_tools: record
            .manifest
            .wasm_tools
            .iter()
            .map(|tool| FarmWasmSource {
                id: tool.id.clone(),
                module: tool.module.display().to_string(),
                editable: record.manifest.wasm.may_create || record.manifest.wasm.may_publish,
            })
            .collect(),
        restart_required_after_save: true,
    }))
}

async fn farm_agent_source_update(
    State(state): State<AppState>,
    Extension(principal): Extension<security::ControlPlanePrincipal>,
    Path(agent_id): Path<String>,
    Json(request): Json<UpdateFarmAgentSourceRequest>,
) -> Result<Json<UpdateFarmAgentSourceResponse>, (StatusCode, Json<ApiError>)> {
    require_agent_access(&principal, &agent_id)?;
    let record = state.farm_registry.get(&agent_id).ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            Json(ApiError::new(format!("agent not found: {agent_id}"))),
        )
    })?;
    let manifest = farm::AgentManifest::from_toml(&request.manifest_toml).map_err(|err| {
        (
            StatusCode::BAD_REQUEST,
            Json(ApiError::new(format!("manifest is invalid: {err}"))),
        )
    })?;
    if manifest.id != agent_id {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ApiError::new(format!(
                "manifest id {} does not match route agent {agent_id}",
                manifest.id
            ))),
        ));
    }
    write_atomic_text(&record.manifest_path, &request.manifest_toml).map_err(manifest_io_error)?;
    Ok(Json(UpdateFarmAgentSourceResponse {
        agent_id,
        status: "saved".to_string(),
        restart_required: true,
    }))
}

async fn farm_agent_wasm_module_update(
    State(state): State<AppState>,
    Extension(principal): Extension<security::ControlPlanePrincipal>,
    Path((agent_id, tool_id)): Path<(String, String)>,
    Json(request): Json<UpdateWasmModuleRequest>,
) -> Result<Json<UpdateWasmModuleResponse>, (StatusCode, Json<ApiError>)> {
    require_agent_access(&principal, &agent_id)?;
    let record = state.farm_registry.get(&agent_id).ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            Json(ApiError::new(format!("agent not found: {agent_id}"))),
        )
    })?;
    if !(record.manifest.wasm.may_create || record.manifest.wasm.may_publish) {
        return Err((
            StatusCode::FORBIDDEN,
            Json(ApiError::new("agent manifest does not permit Wasm editing")),
        ));
    }
    let tool = record
        .manifest
        .wasm_tools
        .iter()
        .find(|candidate| candidate.id == tool_id)
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(ApiError::new(format!("Wasm tool not found: {tool_id}"))),
            )
        })?;
    let bytes = BASE64.decode(request.base64.trim()).map_err(|err| {
        (
            StatusCode::BAD_REQUEST,
            Json(ApiError::new(format!("Wasm module must be base64: {err}"))),
        )
    })?;
    if !bytes.starts_with(b"\0asm") {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ApiError::new(
                "Wasm module is missing the standard magic header",
            )),
        ));
    }
    let tools_root = safe_child_path(
        record
            .manifest_path
            .parent()
            .unwrap_or_else(|| FsPath::new(".")),
        &record.manifest.wasm.tools_dir,
    )?;
    let module_path = safe_child_path(&tools_root, &tool.module)?;
    if let Some(parent) = module_path.parent() {
        std::fs::create_dir_all(parent).map_err(manifest_io_error)?;
    }
    std::fs::write(&module_path, &bytes).map_err(manifest_io_error)?;
    Ok(Json(UpdateWasmModuleResponse {
        agent_id,
        tool_id,
        module: tool.module.display().to_string(),
        bytes_written: bytes.len(),
        status: "saved".to_string(),
    }))
}

async fn farm_agent_card(
    State(state): State<AppState>,
    Path(agent_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let base_url = state
        .host_config
        .farm
        .public_base_url
        .clone()
        .unwrap_or_else(|| {
            format!(
                "http://{}:{}",
                state.host_config.server.bind, state.host_config.server.port
            )
        });
    state
        .farm_registry
        .agent_card(&agent_id, &base_url)
        .map(Json)
        .map_err(|err| (StatusCode::NOT_FOUND, Json(ApiError::new(err.to_string()))))
}

async fn farm_tasks_list(
    State(state): State<AppState>,
    Extension(principal): Extension<security::ControlPlanePrincipal>,
) -> Result<Json<Vec<farm::FarmTask>>, (StatusCode, Json<ApiError>)> {
    state
        .farm_tasks
        .list()
        .map(|tasks| {
            Json(
                tasks
                    .into_iter()
                    .filter(|task| task_visible(&principal, task))
                    .collect(),
            )
        })
        .map_err(internal_farm_error)
}

async fn farm_task_detail(
    State(state): State<AppState>,
    Extension(principal): Extension<security::ControlPlanePrincipal>,
    Path(task_id): Path<String>,
) -> Result<Json<farm::FarmTask>, (StatusCode, Json<ApiError>)> {
    match state
        .farm_tasks
        .get(&task_id)
        .map_err(internal_farm_error)?
    {
        Some(task) if task_visible(&principal, &task) => Ok(Json(task)),
        Some(_) => Err((
            StatusCode::NOT_FOUND,
            Json(ApiError::new(format!("task not found: {task_id}"))),
        )),
        None => Err((
            StatusCode::NOT_FOUND,
            Json(ApiError::new(format!("task not found: {task_id}"))),
        )),
    }
}

async fn farm_artifact_metadata(
    State(state): State<AppState>,
    Extension(principal): Extension<security::ControlPlanePrincipal>,
    Path(artifact_id): Path<String>,
) -> Result<Json<farm::ArtifactRecord>, (StatusCode, Json<ApiError>)> {
    let (records, _) = state
        .farm_artifacts
        .get_records(&artifact_id)
        .map_err(artifact_api_error)?;
    records
        .into_iter()
        .rev()
        .find(|record| artifact_record_visible(&state, &principal, record))
        .map(Json)
        .ok_or_else(|| hidden_artifact(&artifact_id))
}

async fn farm_artifact_download(
    State(state): State<AppState>,
    Extension(principal): Extension<security::ControlPlanePrincipal>,
    Path(artifact_id): Path<String>,
) -> Result<Response<Body>, (StatusCode, Json<ApiError>)> {
    let (records, data) = state
        .farm_artifacts
        .get_records(&artifact_id)
        .map_err(artifact_api_error)?;
    let record = records
        .into_iter()
        .rev()
        .find(|record| artifact_record_visible(&state, &principal, record))
        .ok_or_else(|| hidden_artifact(&artifact_id))?;
    let mut response = Response::new(Body::from(data));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&record.mime_type)
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
    );
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!("attachment; filename=\"{}\"", record.filename)).map_err(
            |_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ApiError::new(
                        "artifact filename is not a valid HTTP header",
                    )),
                )
            },
        )?,
    );
    response.headers_mut().insert(
        "x-artifact-sha256",
        HeaderValue::from_str(&record.sha256).expect("validated SHA-256 is an HTTP header"),
    );
    Ok(response)
}

fn artifact_api_error(error: farm::ArtifactError) -> (StatusCode, Json<ApiError>) {
    let status = match &error {
        farm::ArtifactError::Io { message, .. }
            if message.contains("No such file") || message.contains("not found") =>
        {
            StatusCode::NOT_FOUND
        }
        farm::ArtifactError::Invalid(_) => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, Json(ApiError::new(error.to_string())))
}

fn require_agent_access(
    principal: &security::ControlPlanePrincipal,
    agent_id: &str,
) -> Result<(), (StatusCode, Json<ApiError>)> {
    if principal.allows_agent(agent_id) {
        Ok(())
    } else {
        // Do not reveal whether an agent exists across an organization boundary.
        Err((
            StatusCode::NOT_FOUND,
            Json(ApiError::new(format!("agent not found: {agent_id}"))),
        ))
    }
}

fn task_visible(principal: &security::ControlPlanePrincipal, task: &farm::FarmTask) -> bool {
    principal.allows_agent(&task.requester) && principal.allows_agent(&task.assignee)
}

fn artifact_record_visible(
    state: &AppState,
    principal: &security::ControlPlanePrincipal,
    record: &farm::ArtifactRecord,
) -> bool {
    state
        .farm_tasks
        .get(&record.task_id)
        .ok()
        .flatten()
        .is_some_and(|task| task_visible(principal, &task))
}

fn hidden_artifact(artifact_id: &str) -> (StatusCode, Json<ApiError>) {
    (
        StatusCode::NOT_FOUND,
        Json(ApiError::new(format!("artifact not found: {artifact_id}"))),
    )
}

fn display_path(path: &FsPath) -> String {
    path.to_string_lossy().into_owned()
}

fn write_atomic_text(path: &FsPath, contents: &str) -> Result<(), std::io::Error> {
    let temporary = path.with_extension(format!(
        "{}.tmp",
        path.extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or("toml")
    ));
    std::fs::write(&temporary, contents)?;
    std::fs::rename(temporary, path)
}

fn safe_child_path(
    root: &FsPath,
    relative: &FsPath,
) -> Result<PathBuf, (StatusCode, Json<ApiError>)> {
    if relative.as_os_str().is_empty()
        || relative.is_absolute()
        || relative.components().any(|part| {
            matches!(
                part,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ApiError::new(
                "path must be relative and stay inside the agent directory",
            )),
        ));
    }
    Ok(root.join(relative))
}

fn manifest_io_error(error: std::io::Error) -> (StatusCode, Json<ApiError>) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ApiError::new(format!(
            "manifest source I/O failed: {error}"
        ))),
    )
}

async fn farm_task_create(
    State(state): State<AppState>,
    Extension(principal): Extension<security::ControlPlanePrincipal>,
    Json(request): Json<CreateFarmTaskRequest>,
) -> Result<(StatusCode, Json<farm::FarmTask>), (StatusCode, Json<ApiError>)> {
    let capability_name = format!("agent://{}/{}", request.assignee, request.skill);
    let capability_uri = farm::CapabilityUri::from_str(&capability_name).map_err(|err| {
        (
            StatusCode::BAD_REQUEST,
            Json(ApiError::new(err.to_string())),
        )
    })?;
    let requester_agent = principal.default_agent.clone();
    require_agent_access(&principal, &requester_agent)?;
    require_agent_access(&principal, &request.assignee)?;
    let allowed = state
        .farm_registry
        .capabilities_for(&requester_agent)
        .map_err(|err| (StatusCode::FORBIDDEN, Json(ApiError::new(err.to_string()))))?
        .into_iter()
        .any(|capability| capability.uri == capability_uri);
    if !allowed {
        return Err((
            StatusCode::FORBIDDEN,
            Json(ApiError::new(format!(
                "agent {} may not delegate {} to {}",
                requester_agent, request.skill, request.assignee
            ))),
        ));
    }

    let now = now_ms().map_err(internal_farm_error)?;
    let parent = match request.parent_task_id.as_deref() {
        Some(parent_id) => Some(
            state
                .farm_tasks
                .get(parent_id)
                .map_err(internal_farm_error)?
                .ok_or_else(|| {
                    (
                        StatusCode::BAD_REQUEST,
                        Json(ApiError::new(format!("parent task not found: {parent_id}"))),
                    )
                })?,
        ),
        None => None,
    };
    if let Some(parent) = &parent {
        if parent.state.terminal() {
            return Err((
                StatusCode::CONFLICT,
                Json(ApiError::new("cannot delegate from a terminal parent task")),
            ));
        }
        if !task_visible(&principal, parent) || parent.assignee != requester_agent {
            return Err((
                StatusCode::FORBIDDEN,
                Json(ApiError::new(
                    "only the assignee of a parent task may delegate its child task",
                )),
            ));
        }
        if request
            .context_id
            .as_deref()
            .is_some_and(|context_id| context_id != parent.context_id)
        {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(ApiError::new(
                    "child task context_id must match its parent task",
                )),
            ));
        }
    }
    let depth = parent
        .as_ref()
        .map(|task| task.delegation_depth.saturating_add(1))
        .unwrap_or(0);
    let requester = state
        .farm_registry
        .get(&requester_agent)
        .expect("capability lookup proved requester exists");
    if depth > requester.manifest.a2a.max_delegation_depth {
        return Err((
            StatusCode::FORBIDDEN,
            Json(ApiError::new("delegation depth limit exceeded")),
        ));
    }

    let assignee = state
        .farm_registry
        .get(&request.assignee)
        .expect("capability lookup proved assignee exists");
    let active_tasks = state
        .farm_tasks
        .list()
        .map_err(internal_farm_error)?
        .into_iter()
        .filter(|task| task.assignee == request.assignee && !task.state.terminal())
        .count();
    if active_tasks >= usize::from(assignee.manifest.a2a.max_concurrent_tasks) {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            Json(ApiError::new(format!(
                "agent {} has reached its concurrent task limit",
                request.assignee
            ))),
        ));
    }

    let task_id = format!("task-{now}-{:08x}", rand::random::<u32>());
    let context_id = parent
        .as_ref()
        .map(|task| task.context_id.clone())
        .or(request.context_id)
        .unwrap_or_else(|| format!("context-{now}-{:08x}", rand::random::<u32>()));
    let task = farm::FarmTask {
        id: task_id.clone(),
        context_id,
        parent_task_id: request.parent_task_id,
        requester: requester_agent,
        assignee: request.assignee,
        skill: request.skill,
        state: farm::TaskState::Submitted,
        input: request.input,
        output: None,
        artifact_ids: Vec::new(),
        delegation_depth: depth,
        created_at_ms: now,
        updated_at_ms: now,
    };
    state
        .farm_tasks
        .insert(task.clone())
        .map_err(internal_farm_error)?;
    crate::spawn_farm_task_dispatch(state.clone(), task.clone());
    Ok((StatusCode::CREATED, Json(task)))
}

fn now_ms() -> Result<u64, farm::TaskError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .map_err(|err| farm::TaskError::Invalid(format!("system clock error: {err}")))
}

fn internal_farm_error(error: farm::TaskError) -> (StatusCode, Json<ApiError>) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ApiError::new(error.to_string())),
    )
}

// ---------------------------------------------------------------------------
// channel webhook endpoints
// ---------------------------------------------------------------------------

#[utoipa::path(
    post,
    path = "/api/channels/telegram/webhook",
    tag = "channels",
    request_body = channels::telegram::TelegramUpdate,
    responses(
        (status = 200, description = "update accepted"),
        (status = 400, description = "parse error", body = ApiError),
        (status = 401, description = "invalid signature", body = ApiError)
    )
)]
async fn channel_telegram_webhook(
    State(state): State<AppState>,
    Json(update): Json<channels::telegram::TelegramUpdate>,
) -> Result<StatusCode, (StatusCode, Json<ApiError>)> {
    let inbound = channels::telegram::parse_update(update).map_err(|err| {
        (
            StatusCode::BAD_REQUEST,
            Json(ApiError::new(err.to_string())),
        )
    })?;
    tracing::info!(
        "telegram webhook sender={} text_len={}",
        inbound.sender_id,
        inbound.text.len(),
    );
    // todo: route inbound message to guest via vsock/ipc
    let _ = (state, inbound);
    Ok(StatusCode::OK)
}

/// whatsapp verification query params
#[derive(Debug, Deserialize, IntoParams, ToSchema)]
pub struct WhatsAppVerifyQuery {
    #[serde(rename = "hub.mode")]
    pub hub_mode: Option<String>,
    #[serde(rename = "hub.verify_token")]
    pub hub_verify_token: Option<String>,
    #[serde(rename = "hub.challenge")]
    pub hub_challenge: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/channels/whatsapp/webhook",
    tag = "channels",
    params(WhatsAppVerifyQuery),
    responses(
        (status = 200, description = "verification challenge echoed"),
        (status = 403, description = "token mismatch or channel disallowed"),
        (status = 503, description = "whatsapp cloud api is not configured")
    )
)]
async fn channel_whatsapp_verify(
    State(state): State<AppState>,
    Query(query): Query<WhatsAppVerifyQuery>,
) -> Result<String, StatusCode> {
    let mode = query.hub_mode.as_deref().unwrap_or("");
    let token = query.hub_verify_token.as_deref().unwrap_or("");
    let challenge = query.hub_challenge.unwrap_or_default();

    if !security::auth::channel_allowed(&state.host_config.security.allowed_channels, "whatsapp") {
        return Err(StatusCode::FORBIDDEN);
    }
    if mode != "subscribe" {
        return Err(StatusCode::FORBIDDEN);
    }

    let Some(runtime) = state.whatsapp_cloud.clone() else {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    if !runtime.verify_token_matches(token) {
        return Err(StatusCode::FORBIDDEN);
    }

    Ok(challenge)
}

#[utoipa::path(
    post,
    path = "/api/channels/whatsapp/webhook",
    tag = "channels",
    request_body = channels::whatsapp::WhatsAppWebhook,
    responses(
        (status = 200, description = "webhook accepted"),
        (status = 400, description = "parse error", body = ApiError),
        (status = 401, description = "invalid signature", body = ApiError),
        (status = 403, description = "whatsapp channel is not allowed", body = ApiError),
        (status = 503, description = "whatsapp cloud api is not configured", body = ApiError)
    )
)]
async fn channel_whatsapp_webhook(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, (StatusCode, Json<ApiError>)> {
    if !security::auth::channel_allowed(&state.host_config.security.allowed_channels, "whatsapp") {
        return Err((
            StatusCode::FORBIDDEN,
            Json(ApiError::new("whatsapp channel is not allowed")),
        ));
    }
    let Some(runtime) = state.whatsapp_cloud.clone() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ApiError::new("whatsapp cloud api is not configured")),
        ));
    };
    let signature = headers
        .get("x-hub-signature-256")
        .and_then(|value| value.to_str().ok());
    if !runtime.verify_signature(&body, signature) {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(ApiError::new("invalid whatsapp webhook signature")),
        ));
    }
    let webhook: channels::whatsapp::WhatsAppWebhook =
        serde_json::from_slice(&body).map_err(|err| {
            (
                StatusCode::BAD_REQUEST,
                Json(ApiError::new(format!(
                    "whatsapp webhook parse failed: {err}"
                ))),
            )
        })?;
    let parsed_count = webhook.entry.len();
    let messages = channels::whatsapp::parse_webhook_messages(webhook);
    let expected_phone_number_id = runtime.phone_number_id().to_string();
    let before_filter = messages.len();
    let messages = messages
        .into_iter()
        .filter(|message| message.business_phone_number_id == expected_phone_number_id)
        .collect::<Vec<_>>();
    let wrong_number_count = before_filter.saturating_sub(messages.len());
    if wrong_number_count > 0 {
        tracing::warn!(
            "whatsapp cloud webhook ignored {} messages for unconfigured phone number ids",
            wrong_number_count
        );
    }
    tracing::info!(
        "whatsapp cloud webhook entries={} messages_count={}",
        parsed_count,
        messages.len()
    );
    if !messages.is_empty() {
        crate::whatsapp_cloud::spawn_message_batch(state, messages);
    }
    Ok(StatusCode::OK)
}

// ---------------------------------------------------------------------------
// admin: vm management
// ---------------------------------------------------------------------------

/// summary of an active microvm
#[derive(Debug, Serialize, ToSchema)]
pub struct VmSummary {
    pub vm_id: String,
    pub user_id: String,
    pub status: String,
    pub uptime_seconds: u64,
}

/// detailed microvm information
#[derive(Debug, Serialize, ToSchema)]
pub struct VmDetail {
    pub vm_id: String,
    pub user_id: String,
    pub status: String,
    pub uptime_seconds: u64,
    pub brain_path: String,
    pub memory_mb: u64,
    pub vcpu_count: u32,
}

#[utoipa::path(
    get,
    path = "/api/admin/vms",
    tag = "admin",
    responses(
        (status = 200, description = "list of active vms", body = Vec<VmSummary>)
    )
)]
async fn admin_vms_list(State(_state): State<AppState>) -> Json<Vec<VmSummary>> {
    // todo: query vm manager for running instances
    Json(vec![])
}

#[utoipa::path(
    get,
    path = "/api/admin/vms/{vm_id}",
    tag = "admin",
    params(("vm_id" = String, Path, description = "vm identifier")),
    responses(
        (status = 200, description = "vm details", body = VmDetail),
        (status = 404, description = "vm not found", body = ApiError)
    )
)]
async fn admin_vm_detail(
    State(_state): State<AppState>,
    Path(vm_id): Path<String>,
) -> Result<Json<VmDetail>, (StatusCode, Json<ApiError>)> {
    // todo: look up vm by id
    Err((
        StatusCode::NOT_FOUND,
        Json(ApiError::new(format!("vm not found: {vm_id}"))),
    ))
}

#[utoipa::path(
    post,
    path = "/api/admin/vms/{vm_id}/stop",
    tag = "admin",
    params(("vm_id" = String, Path, description = "vm identifier")),
    responses(
        (status = 200, description = "vm stopped"),
        (status = 404, description = "vm not found", body = ApiError)
    )
)]
async fn admin_vm_stop(
    State(_state): State<AppState>,
    Path(vm_id): Path<String>,
) -> Result<StatusCode, (StatusCode, Json<ApiError>)> {
    // todo: stop vm via vm_manager
    tracing::info!("admin stop vm={vm_id}");
    Err((
        StatusCode::NOT_FOUND,
        Json(ApiError::new(format!("vm not found: {vm_id}"))),
    ))
}

// ---------------------------------------------------------------------------
// admin: api key management (host-side only, never leaves host)
// ---------------------------------------------------------------------------

/// api key entry visible in admin panel
#[derive(Debug, Serialize, ToSchema)]
pub struct ApiKeyEntry {
    pub name: String,
    pub masked_value: String,
    pub updated_at: String,
}

/// set an api key
#[derive(Debug, Deserialize, ToSchema)]
pub struct ApiKeySetRequest {
    pub value: String,
}

#[utoipa::path(
    get,
    path = "/api/admin/keys",
    tag = "admin",
    responses(
        (status = 200, description = "list of api keys", body = Vec<ApiKeyEntry>)
    )
)]
async fn admin_keys_list(State(_state): State<AppState>) -> Json<Vec<ApiKeyEntry>> {
    // todo: read from postgres host key store
    Json(vec![])
}

#[utoipa::path(
    post,
    path = "/api/admin/keys/{key_name}",
    tag = "admin",
    params(("key_name" = String, Path, description = "key identifier")),
    request_body = ApiKeySetRequest,
    responses(
        (status = 200, description = "key stored"),
        (status = 400, description = "invalid request", body = ApiError)
    )
)]
async fn admin_key_set(
    State(_state): State<AppState>,
    Path(key_name): Path<String>,
    Json(req): Json<ApiKeySetRequest>,
) -> Result<StatusCode, (StatusCode, Json<ApiError>)> {
    if req.value.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ApiError::new("key value must not be empty")),
        ));
    }
    // todo: store in postgres, never expose raw value again
    tracing::info!("admin key set name={key_name}");
    Ok(StatusCode::OK)
}

#[utoipa::path(
    delete,
    path = "/api/admin/keys/{key_name}",
    tag = "admin",
    params(("key_name" = String, Path, description = "key identifier")),
    responses(
        (status = 200, description = "key deleted"),
        (status = 404, description = "key not found", body = ApiError)
    )
)]
async fn admin_key_delete(
    State(_state): State<AppState>,
    Path(key_name): Path<String>,
) -> Result<StatusCode, (StatusCode, Json<ApiError>)> {
    // todo: delete from postgres
    tracing::info!("admin key delete name={key_name}");
    Err((
        StatusCode::NOT_FOUND,
        Json(ApiError::new(format!("key not found: {key_name}"))),
    ))
}

// ---------------------------------------------------------------------------
// admin: memory management (host-side, injected into guest per execution)
// ---------------------------------------------------------------------------

/// summary of a memory entry
#[derive(Debug, Serialize, ToSchema)]
pub struct MemorySummary {
    pub id: String,
    pub kind: String,
    pub preview: String,
    pub updated_at: String,
}

/// detailed memory entry
#[derive(Debug, Serialize, ToSchema)]
pub struct MemoryDetail {
    pub id: String,
    pub kind: String,
    pub content: String,
    pub metadata: serde_json::Value,
    pub created_at: String,
    pub updated_at: String,
}

#[utoipa::path(
    get,
    path = "/api/admin/memory",
    tag = "memory",
    responses(
        (status = 200, description = "list of memory entries", body = Vec<MemorySummary>)
    )
)]
async fn admin_memory_list(State(_state): State<AppState>) -> Json<Vec<MemorySummary>> {
    // todo: query postgres memory store
    Json(vec![])
}

#[utoipa::path(
    get,
    path = "/api/admin/memory/{memory_id}",
    tag = "memory",
    params(("memory_id" = String, Path, description = "memory entry id")),
    responses(
        (status = 200, description = "memory detail", body = MemoryDetail),
        (status = 404, description = "not found", body = ApiError)
    )
)]
async fn admin_memory_detail(
    State(_state): State<AppState>,
    Path(memory_id): Path<String>,
) -> Result<Json<MemoryDetail>, (StatusCode, Json<ApiError>)> {
    // todo: query postgres memory store
    Err((
        StatusCode::NOT_FOUND,
        Json(ApiError::new(format!("memory not found: {memory_id}"))),
    ))
}

// ---------------------------------------------------------------------------
// heartbeat status
// ---------------------------------------------------------------------------

/// heartbeat scheduler status
#[derive(Debug, Serialize, ToSchema)]
pub struct HeartbeatStatus {
    pub running: bool,
    pub interval_seconds: u64,
    pub last_tick_at: Option<String>,
    pub total_ticks: u64,
}

#[utoipa::path(
    get,
    path = "/api/admin/heartbeat",
    tag = "heartbeat",
    responses(
        (status = 200, description = "heartbeat status", body = HeartbeatStatus)
    )
)]
async fn admin_heartbeat_status(State(_state): State<AppState>) -> Json<HeartbeatStatus> {
    // todo: read from heartbeat scheduler state
    Json(HeartbeatStatus {
        running: false,
        interval_seconds: 30 * 60,
        last_tick_at: None,
        total_ticks: 0,
    })
}

#[cfg(test)]
mod api_test {
    use super::*;
    use axum::body::to_bytes;
    use common::config::{
        HostControlPlanePrincipalConfig, HostControlPlaneRole, HostExecutionMode,
        HostWhatsAppProvider,
    };
    use tower::ServiceExt;

    static AUTH_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn secured_test_state() -> (tempfile::TempDir, AppState, String, String, String) {
        let temp = tempfile::tempdir().unwrap();
        let token_a = "org-a-control-plane-token-00000001".to_string();
        let token_b = "org-b-control-plane-token-00000002".to_string();
        std::env::set_var("IRONCLAW_TEST_ORG_A_TOKEN", &token_a);
        std::env::set_var("IRONCLAW_TEST_ORG_B_TOKEN", &token_b);
        std::env::set_var("OPENAI_API_KEY", "test-only-api-key");
        let mut config = common::config::HostConfig::default_for_local(temp.path().join("users"));
        config.execution_mode = HostExecutionMode::HostOnly;
        config.farm.enabled = true;
        config.farm.manifests_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/engineering-team/agents");
        config.farm.entry_agent = Some("product-manager".to_string());
        config.security.control_plane.enabled = true;
        config.security.control_plane.principals = vec![
            HostControlPlanePrincipalConfig {
                id: "alice".to_string(),
                organization_id: "org-a".to_string(),
                role: HostControlPlaneRole::Operator,
                token_env: "IRONCLAW_TEST_ORG_A_TOKEN".to_string(),
                default_agent: "product-manager".to_string(),
                allowed_agents: vec![
                    "product-manager".to_string(),
                    "engineering-lead".to_string(),
                ],
            },
            HostControlPlanePrincipalConfig {
                id: "bob".to_string(),
                organization_id: "org-b".to_string(),
                role: HostControlPlaneRole::Viewer,
                token_env: "IRONCLAW_TEST_ORG_B_TOKEN".to_string(),
                default_agent: "backend-engineer".to_string(),
                allowed_agents: vec!["backend-engineer".to_string()],
            },
        ];
        let state = AppState::new(config).unwrap();
        let artifact = state
            .farm_artifacts
            .put(
                "org-a-task",
                "engineering-lead",
                "private.txt",
                "text/plain",
                "org a only",
                b"org-a-private-artifact",
                2,
            )
            .unwrap();
        state
            .farm_tasks
            .insert(farm::FarmTask {
                id: "org-a-task".to_string(),
                context_id: "org-a-context".to_string(),
                parent_task_id: None,
                requester: "product-manager".to_string(),
                assignee: "engineering-lead".to_string(),
                skill: "lead_delivery".to_string(),
                state: farm::TaskState::Completed,
                input: serde_json::json!({"secret": "org-a-only"}),
                output: Some(serde_json::json!({"result": "done"})),
                artifact_ids: vec![artifact.id.clone()],
                delegation_depth: 0,
                created_at_ms: 1,
                updated_at_ms: 2,
            })
            .unwrap();
        (temp, state, token_a, token_b, artifact.id)
    }

    fn whatsapp_cloud_test_state() -> (tempfile::TempDir, AppState) {
        whatsapp_cloud_test_state_with_channels(&["whatsapp"])
    }

    fn whatsapp_cloud_test_state_with_channels(
        allowed_channels: &[&str],
    ) -> (tempfile::TempDir, AppState) {
        whatsapp_cloud_test_state_with_verify(allowed_channels, Some("test-verify-token"), None, "")
    }

    fn whatsapp_cloud_test_state_with_verify(
        allowed_channels: &[&str],
        verify_token_env_value: Option<&str>,
        config_verify_token: Option<&str>,
        webhook_secret: &str,
    ) -> (tempfile::TempDir, AppState) {
        let temp = tempfile::tempdir().unwrap();
        std::env::set_var("OPENAI_API_KEY", "test-only-api-key");
        std::env::set_var("IRONCLAWD_TEST_WA_ACCESS_TOKEN", "test-access-token");
        std::env::set_var("IRONCLAWD_TEST_WA_APP_SECRET", "test-app-secret");
        if let Some(verify_token) = verify_token_env_value {
            std::env::set_var("IRONCLAWD_TEST_WA_VERIFY_TOKEN", verify_token);
        } else {
            std::env::remove_var("IRONCLAWD_TEST_WA_VERIFY_TOKEN");
        }
        let mut config = common::config::HostConfig::default_for_local(temp.path().join("users"));
        config.execution_mode = HostExecutionMode::HostOnly;
        config.whatsapp.enabled = true;
        config.whatsapp.provider = HostWhatsAppProvider::CloudApi;
        config.whatsapp.phone_number_id = Some("109876543210987".to_string());
        config.whatsapp.allowlist = vec!["15551234567".to_string()];
        config.whatsapp.access_token_env = "IRONCLAWD_TEST_WA_ACCESS_TOKEN".to_string();
        config.whatsapp.app_secret_env = "IRONCLAWD_TEST_WA_APP_SECRET".to_string();
        config.whatsapp.verify_token_env = "IRONCLAWD_TEST_WA_VERIFY_TOKEN".to_string();
        config.whatsapp.verify_token = config_verify_token.map(str::to_string);
        config.security.webhook_secret = webhook_secret.to_string();
        config.security.allowed_channels = allowed_channels
            .iter()
            .map(|channel| channel.to_string())
            .collect();
        let state = AppState::new(config).unwrap();
        (temp, state)
    }

    const WHATSAPP_STATUS_BODY: &str = "{\"object\":\"whatsapp_business_account\",\"entry\":[{\"id\":\"123\",\"changes\":[{\"field\":\"messages\",\"value\":{\"messaging_product\":\"whatsapp\",\"metadata\":{\"display_phone_number\":\"15550001111\",\"phone_number_id\":\"109876543210987\"},\"statuses\":[{\"id\":\"wamid.sent\",\"status\":\"sent\",\"timestamp\":\"1735689610\",\"recipient_id\":\"15551234567\"}]}}]}]}";
    const WHATSAPP_STATUS_SIGNATURE: &str =
        "sha256=ff689249796432dc04a73a7203926c5b539a94c288fab0889a09a7b86dc49bdc";
    const WHATSAPP_MALFORMED_BODY: &str = "{invalid json";
    const WHATSAPP_MALFORMED_SIGNATURE: &str =
        "sha256=6a3812b276b7ba0ac5b5b237ae21d3144cc460399bdb14c89f5fef6db0aa652a";

    fn authorized_request(path: &str, token: &str) -> Request<Body> {
        Request::builder()
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap()
    }

    #[test]
    fn health_response_version() {
        let resp = HealthResponse {
            status: "ok".into(),
            version: "0.10.0".into(),
        };
        let json = serde_json::to_value(&resp).expect("serialize");
        assert_eq!(json["status"], "ok");
        assert_eq!(json["version"], "0.10.0");
    }

    #[test]
    fn api_error_serializes() {
        let err = ApiError::new("something failed");
        let json = serde_json::to_value(&err).expect("serialize");
        assert_eq!(json["error"], "something failed");
    }

    #[test]
    fn openapi_spec_generates() {
        let spec = ApiDoc::openapi();
        let json = serde_json::to_string(&spec).expect("serialize openapi");
        assert!(json.contains("ironclaw host api"));
        assert!(json.contains("/api/channels/telegram/webhook"));
        assert!(json.contains("/api/channels/whatsapp/webhook"));
        assert!(json.contains("/api/admin/vms"));
        assert!(json.contains("/api/admin/keys"));
        assert!(json.contains("/api/admin/memory"));
        assert!(json.contains("/api/admin/heartbeat"));
    }

    #[tokio::test]
    async fn whatsapp_cloud_verification_uses_dedicated_token() {
        let _guard = AUTH_ENV_LOCK.lock().await;
        let (_temp, state) = whatsapp_cloud_test_state();
        for env_name in [
            "IRONCLAWD_TEST_WA_ACCESS_TOKEN",
            "IRONCLAWD_TEST_WA_APP_SECRET",
            "IRONCLAWD_TEST_WA_VERIFY_TOKEN",
        ] {
            assert!(std::env::var_os(env_name).is_none());
        }
        let router = build_router(state);
        let valid = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/channels/whatsapp/webhook?hub.mode=subscribe&hub.verify_token=test-verify-token&hub.challenge=challenge-1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(valid.status(), StatusCode::OK);
        let body = to_bytes(valid.into_body(), 1024).await.unwrap();
        assert_eq!(body.as_ref(), b"challenge-1");

        let invalid = router
            .oneshot(
                Request::builder()
                    .uri("/api/channels/whatsapp/webhook?hub.mode=subscribe&hub.verify_token=wrong&hub.challenge=challenge-1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(invalid.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn whatsapp_cloud_verification_falls_back_to_config_then_webhook_secret() {
        let _guard = AUTH_ENV_LOCK.lock().await;
        for (config_token, webhook_secret, expected_token) in [
            (Some("config-verify-token"), "", "config-verify-token"),
            (None, "fallback-webhook-secret", "fallback-webhook-secret"),
        ] {
            let (_temp, state) = whatsapp_cloud_test_state_with_verify(
                &["whatsapp"],
                None,
                config_token,
                webhook_secret,
            );
            let response = build_router(state)
                .oneshot(
                    Request::builder()
                        .uri(format!(
                            "/api/channels/whatsapp/webhook?hub.mode=subscribe&hub.verify_token={expected_token}&hub.challenge=fallback-test"
                        ))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = to_bytes(response.into_body(), 1024).await.unwrap();
            assert_eq!(body.as_ref(), b"fallback-test");
        }
    }

    #[tokio::test]
    async fn whatsapp_cloud_webhook_requires_valid_signature() {
        let _guard = AUTH_ENV_LOCK.lock().await;
        let (_temp, state) = whatsapp_cloud_test_state();
        let router = build_router(state);
        for (signature, expected) in [
            (None, StatusCode::UNAUTHORIZED),
            (Some("sha256=deadbeef"), StatusCode::UNAUTHORIZED),
            (Some(WHATSAPP_STATUS_SIGNATURE), StatusCode::OK),
        ] {
            let mut request = Request::builder()
                .method("POST")
                .uri("/api/channels/whatsapp/webhook")
                .header(header::CONTENT_TYPE, "application/json");
            if let Some(signature) = signature {
                request = request.header("x-hub-signature-256", signature);
            }
            let response = router
                .clone()
                .oneshot(request.body(Body::from(WHATSAPP_STATUS_BODY)).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
        }
    }

    #[tokio::test]
    async fn whatsapp_cloud_webhook_rejects_disallowed_channel() {
        let _guard = AUTH_ENV_LOCK.lock().await;
        let (_temp, state) = whatsapp_cloud_test_state_with_channels(&["telegram"]);
        let response = build_router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/channels/whatsapp/webhook")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("x-hub-signature-256", WHATSAPP_STATUS_SIGNATURE)
                    .body(Body::from(WHATSAPP_STATUS_BODY))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn whatsapp_cloud_webhook_rejects_signed_malformed_json() {
        let _guard = AUTH_ENV_LOCK.lock().await;
        let (_temp, state) = whatsapp_cloud_test_state();
        let response = build_router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/channels/whatsapp/webhook")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("x-hub-signature-256", WHATSAPP_MALFORMED_SIGNATURE)
                    .body(Body::from(WHATSAPP_MALFORMED_BODY))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn control_plane_auth_and_tenant_filters_fail_closed() {
        let _guard = AUTH_ENV_LOCK.lock().await;
        let (_temp, state, token_a, token_b, artifact_id) = secured_test_state();
        let router = build_router(state.clone());

        let public = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(public.status(), StatusCode::OK);

        let missing = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/farm/tasks")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);

        let org_a = router
            .clone()
            .oneshot(authorized_request("/api/farm/tasks", &token_a))
            .await
            .unwrap();
        assert_eq!(org_a.status(), StatusCode::OK);
        let org_a_body = to_bytes(org_a.into_body(), 64 * 1024).await.unwrap();
        assert!(String::from_utf8_lossy(&org_a_body).contains("org-a-task"));

        let org_b = router
            .clone()
            .oneshot(authorized_request("/api/farm/tasks", &token_b))
            .await
            .unwrap();
        assert_eq!(org_b.status(), StatusCode::OK);
        let org_b_body = to_bytes(org_b.into_body(), 64 * 1024).await.unwrap();
        assert!(!String::from_utf8_lossy(&org_b_body).contains("org-a-task"));

        let hidden = router
            .clone()
            .oneshot(authorized_request("/api/farm/tasks/org-a-task", &token_b))
            .await
            .unwrap();
        assert_eq!(hidden.status(), StatusCode::NOT_FOUND);

        let foreign_artifact = router
            .clone()
            .oneshot(authorized_request(
                &format!("/api/farm/artifacts/{artifact_id}"),
                &token_b,
            ))
            .await
            .unwrap();
        assert_eq!(foreign_artifact.status(), StatusCode::NOT_FOUND);

        let own_artifact = router
            .clone()
            .oneshot(authorized_request(
                &format!("/api/farm/artifacts/{artifact_id}"),
                &token_a,
            ))
            .await
            .unwrap();
        assert_eq!(own_artifact.status(), StatusCode::OK);

        let ticket_response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/auth/ws-ticket")
                    .header(header::AUTHORIZATION, format!("Bearer {token_a}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"agent_id":"product-manager"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ticket_response.status(), StatusCode::OK);
        let ticket_body = to_bytes(ticket_response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let ticket: serde_json::Value = serde_json::from_slice(&ticket_body).unwrap();
        let ticket = ticket["ticket"].as_str().unwrap();
        assert!(state.consume_ws_ticket(ticket, "product-manager").is_some());
        assert!(state.consume_ws_ticket(ticket, "product-manager").is_none());

        let admin_denied = router
            .clone()
            .oneshot(authorized_request("/api/admin/vms", &token_b))
            .await
            .unwrap();
        assert_eq!(admin_denied.status(), StatusCode::FORBIDDEN);

        let forged = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/farm/tasks")
                    .header(header::AUTHORIZATION, format!("Bearer {token_a}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "requester": "backend-engineer",
                            "assignee": "engineering-lead",
                            "skill": "lead_delivery",
                            "input": {"objective": "identity binding test"}
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(forged.status(), StatusCode::CREATED);
        let forged_body = to_bytes(forged.into_body(), 64 * 1024).await.unwrap();
        let forged_task: farm::FarmTask = serde_json::from_slice(&forged_body).unwrap();
        assert_eq!(forged_task.requester, "product-manager");

        let viewer_write = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/farm/tasks")
                    .header(header::AUTHORIZATION, format!("Bearer {token_b}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(viewer_write.status(), StatusCode::FORBIDDEN);

        let audit_count: i64 = crate::open_security_db(&state)
            .unwrap()
            .query_row("select count(*) from control_plane_audit", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(audit_count >= 5);
        std::env::remove_var("IRONCLAW_TEST_ORG_A_TOKEN");
        std::env::remove_var("IRONCLAW_TEST_ORG_B_TOKEN");
        std::env::remove_var("OPENAI_API_KEY");
    }

    #[tokio::test]
    async fn marketplace_source_and_wasm_edit_endpoints_work() {
        let _guard = AUTH_ENV_LOCK.lock().await;
        let temp = tempfile::tempdir().unwrap();
        std::env::set_var("OPENAI_API_KEY", "test-only-api-key");
        let agents_dir = temp.path().join("agents");
        std::fs::create_dir_all(&agents_dir).unwrap();
        let manifest_path = agents_dir.join("builder.agent.toml");
        let manifest = r#"
id = "builder"
name = "Builder"
role = "Builds tools"

[wasm]
may_create = true

[[wasm_tools]]
id = "lint"
module = "lint.wasm"
description = "Lint files"

[[skills]]
id = "ship_change"
description = "Ship a change"
"#;
        std::fs::write(&manifest_path, manifest).unwrap();

        let mut config = common::config::HostConfig::default_for_local(temp.path().join("users"));
        config.execution_mode = HostExecutionMode::HostOnly;
        config.farm.enabled = true;
        config.farm.manifests_dir = agents_dir.clone();
        config.farm.entry_agent = Some("builder".to_string());
        config.security.control_plane.enabled = false;
        let router = build_router(AppState::new(config).unwrap());

        let marketplace = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/farm/marketplace")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(marketplace.status(), StatusCode::OK);
        let marketplace_body = to_bytes(marketplace.into_body(), 64 * 1024).await.unwrap();
        let marketplace: serde_json::Value = serde_json::from_slice(&marketplace_body).unwrap();
        assert!(marketplace
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["kind"] == "wasm_tool"));

        let source = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/farm/agents/builder/source")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(source.status(), StatusCode::OK);

        let invalid_update = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/farm/agents/builder/source")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({"manifest_toml": manifest.replace("builder", "other")})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(invalid_update.status(), StatusCode::BAD_REQUEST);

        let updated = manifest.replace("Builds tools", "Builds marketplace tools");
        let valid_update = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/farm/agents/builder/source")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({"manifest_toml": updated}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(valid_update.status(), StatusCode::OK);
        assert!(std::fs::read_to_string(&manifest_path)
            .unwrap()
            .contains("Builds marketplace tools"));

        let module_update = router
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/farm/agents/builder/wasm-tools/lint/module")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({"base64": BASE64.encode(b"\0asm\x01\0\0\0")})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(module_update.status(), StatusCode::OK);
        assert_eq!(
            std::fs::read(agents_dir.join("tools").join("lint.wasm")).unwrap(),
            b"\0asm\x01\0\0\0"
        );
        std::env::remove_var("OPENAI_API_KEY");
    }
}
