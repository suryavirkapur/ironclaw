use common::config::{HostConfig, HostExecutionMode, SandboxBackend};
#[cfg(feature = "firecracker")]
use common::firecracker::{FirecrackerManager, FirecrackerManagerConfig};
use common::firecracker::{StubVmManager, VmManager};
use farm::{FarmRegistry, TaskLedger};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use crate::host_runtime::load_guest_tool_flags;
use crate::llm_client::LlmClient;
use crate::soul_guard::soul_guard_db_path;
use crate::storage::{guest_config_path, now_ms, security_db_path};
use crate::{
    assistant, confirmations, followups, mcp, mcp_admin, oauth, owner_notifications, permissions,
    routines, settings, traces, whatsapp_cloud,
};

#[derive(Clone)]
pub(crate) struct AppState {
    /// Snapshot of the live config; see [`AppState::refresh_settings`].
    pub(crate) host_config: Arc<HostConfig>,
    pub(crate) settings: Arc<settings::LiveSettings>,
    pub(crate) llm_client: Arc<LlmClient>,
    pub(crate) vm_manager: Arc<dyn VmManager>,
    pub(crate) guest_config_path: Arc<PathBuf>,
    pub(crate) local_guest: bool,
    pub(crate) stub_vm_manager: Option<Arc<StubVmManager>>,
    pub(crate) execution_mode: RuntimeExecutionMode,
    pub(crate) guest_allow_bash: bool,
    pub(crate) guest_allow_browser: bool,
    pub(crate) soul_guard_db_path: Arc<PathBuf>,
    pub(crate) security_db_path: Arc<PathBuf>,
    pub(crate) farm_registry: Arc<RwLock<FarmRegistry>>,
    pub(crate) farm_tasks: TaskLedger,
    pub(crate) farm_artifacts: farm::ArtifactStore,
    pub(crate) traces: Arc<traces::TraceStore>,
    pub(crate) control_plane_authorizer: Arc<security::ControlPlaneAuthorizer>,
    pub(crate) ws_tickets: Arc<std::sync::Mutex<HashMap<String, WsTicketRecord>>>,
    pub(crate) mcp_gateway: Arc<mcp::McpGateway>,
    pub(crate) mcp_sign_ins: Arc<mcp_admin::SignIns>,
    pub(crate) pending_mcp_actions: Arc<confirmations::PendingActionStore>,
    pub(crate) routine_store: Arc<routines::RoutineStore>,
    pub(crate) followup_store: Arc<followups::FollowupStore>,
    pub(crate) owner_notifications: Arc<owner_notifications::OwnerNotificationStore>,
    pub(crate) farm_agent_locks:
        Arc<tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    pub(crate) whatsapp_cloud: Option<whatsapp_cloud::WhatsAppCloudRuntime>,
    /// When the owner last wrote on any channel; check-ins wait while they chat.
    pub(crate) owner_last_seen_ms: Arc<std::sync::atomic::AtomicU64>,
}

impl AppState {
    #[cfg(test)]
    pub(crate) fn new(config: HostConfig) -> Result<Self, IronclawError> {
        Self::with_config_path(config, None)
    }

    /// `config_path` is the file `config` was loaded from; settings changes
    /// are written back to it.
    pub(crate) fn with_config_path(
        config: HostConfig,
        config_path: Option<PathBuf>,
    ) -> Result<Self, IronclawError> {
        assistant::validate_assistant_config(&config)
            .map_err(|err| IronclawError::new(format!("assistant config invalid: {err}")))?;
        let control_plane_authorizer = build_control_plane_authorizer(&config)?;
        let farm_registry = if config.farm.enabled {
            FarmRegistry::load_dir(&config.farm.manifests_dir).map_err(|err| {
                IronclawError::new(format!("agent farm manifest load failed: {err}"))
            })?
        } else {
            FarmRegistry::default()
        };
        if let Some(entry_agent) = config.farm.entry_agent.as_deref() {
            if farm_registry.get(entry_agent).is_none() {
                return Err(IronclawError::new(format!(
                    "farm entry agent is not registered: {entry_agent}"
                )));
            }
        }
        let farm_registry = Arc::new(RwLock::new(farm_registry));
        let credential_broker = oauth::CredentialBroker::open(&config.credentials.store)
            .map_err(|err| IronclawError::new(format!("credential broker init failed: {err}")))?;
        let mcp_gateway = Arc::new(
            mcp::McpGateway::new(
                farm_registry.clone(),
                config.farm.clone(),
                config.assistant.clone(),
                credential_broker,
            )
            .map_err(|err| IronclawError::new(format!("MCP gateway init failed: {err}")))?,
        );
        let owner_state_dir = config.storage.users_root.join("_owner");
        let mcp_sign_ins = Arc::new(
            mcp_admin::SignIns::open(owner_state_dir.join("mcp-sign-ins.json"))
                .map_err(IronclawError::new)?,
        );
        let pending_action_path = config
            .credentials
            .store
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(config.storage.users_root.as_path())
            .join("pending-mcp-actions.json");
        let pending_mcp_actions = Arc::new(
            confirmations::PendingActionStore::open(
                &pending_action_path,
                confirmations::DEFAULT_CONFIRMATION_TTL_MS,
            )
            .map_err(|err| {
                IronclawError::new(format!("pending MCP action store init failed: {err}"))
            })?,
        );
        let llm_client = Arc::new(
            LlmClient::new(config.llm.clone())
                .map_err(|err| IronclawError::new(format!("llm client init failed: {err}")))?,
        );
        let firecracker_runtime_enabled =
            config.firecracker.enabled && cfg!(feature = "firecracker");
        if config.firecracker.enabled && !cfg!(feature = "firecracker") {
            return Err(IronclawError::new(
                "firecracker is enabled in config but this binary was built without the \
                 firecracker feature",
            ));
        }
        let bubblewrap = config.sandbox.backend == SandboxBackend::Bubblewrap;
        if bubblewrap && config.firecracker.enabled {
            return Err(IronclawError::new(
                "choose one sandbox: [firecracker] enabled = true or [sandbox] backend = \"bubblewrap\"",
            ));
        }
        let local_guest = !firecracker_runtime_enabled && !bubblewrap;
        let guest_config_path = Arc::new(guest_config_path());
        let (guest_allow_bash, guest_allow_browser) = load_guest_tool_flags(&guest_config_path);
        let (vm_manager, stub_vm_manager) = if bubblewrap {
            (bubblewrap_manager(&config, &guest_config_path)?, None)
        } else if firecracker_runtime_enabled {
            #[cfg(feature = "firecracker")]
            {
                let manager = FirecrackerManager::new(FirecrackerManagerConfig {
                    firecracker_bin: PathBuf::from("firecracker"),
                    kernel_path: config.firecracker.kernel_path.clone(),
                    rootfs_path: config.firecracker.rootfs_path.clone(),
                    api_socket_dir: config.firecracker.api_socket_dir.clone(),
                    vsock_uds_dir: config
                        .firecracker
                        .vsock_uds_dir
                        .clone()
                        .unwrap_or_else(|| PathBuf::from("/tmp/ironclaw/vsock")),
                    vsock_port: config
                        .firecracker
                        .vsock_port
                        .unwrap_or_else(common::firecracker::default_vsock_port),
                    vcpus: config.firecracker.vcpus,
                    memory_mib: config.firecracker.memory_mib,
                    enable_network: config.firecracker.enable_network,
                });
                (Arc::new(manager) as Arc<dyn VmManager>, None)
            }
            #[cfg(not(feature = "firecracker"))]
            {
                let stub_vm_manager = Arc::new(StubVmManager::new(32));
                let vm_manager: Arc<dyn VmManager> = stub_vm_manager.clone();
                (vm_manager, Some(stub_vm_manager))
            }
        } else {
            let stub_vm_manager = Arc::new(StubVmManager::new(32));
            let vm_manager: Arc<dyn VmManager> = stub_vm_manager.clone();
            (vm_manager, Some(stub_vm_manager))
        };
        let execution_mode = RuntimeExecutionMode::from_config(&config);
        let soul_guard_db = soul_guard_db_path(&config.storage.users_root);
        let security_db = security_db_path(&config.storage.users_root);
        let farm_tasks = TaskLedger::open(
            config.storage.users_root.join("_farm").join("tasks.json"),
        )
        .map_err(|err| IronclawError::new(format!("farm task ledger init failed: {err}")))?;
        let recovered_tasks = farm_tasks
            .fail_incomplete_on_startup(
                "task execution was interrupted by a daemon restart",
                now_ms()?,
            )
            .map_err(|err| IronclawError::new(format!("farm task recovery failed: {err}")))?;
        if recovered_tasks > 0 {
            tracing::warn!(
                recovered_tasks,
                "marked interrupted farm tasks failed during startup"
            );
        }
        let farm_artifacts =
            farm::ArtifactStore::open(config.storage.users_root.join("_farm").join("artifacts"))
                .map_err(|err| {
                    IronclawError::new(format!("farm artifact store init failed: {err}"))
                })?;
        let traces = Arc::new(traces::TraceStore::new(
            config.storage.users_root.join("_farm").join("traces"),
        ));
        let routine_store = Arc::new(
            routines::RoutineStore::open(&owner_state_dir.join("routines.json"))
                .map_err(|err| IronclawError::new(format!("routine store init failed: {err}")))?,
        );
        let interrupted = routine_store
            .recover_interrupted(now_ms()? as i64)
            .map_err(|err| IronclawError::new(format!("routine recovery failed: {err}")))?;
        if interrupted > 0 {
            tracing::warn!(interrupted, "recovered interrupted assistant routines");
        }
        routines::sync_config_presets(&routine_store, &config, now_ms()? as i64)
            .map_err(|err| IronclawError::new(format!("routine preset sync failed: {err}")))?;
        let followup_store = Arc::new(
            followups::FollowupStore::open(&owner_state_dir.join("followups.json"))
                .map_err(|err| IronclawError::new(format!("follow-up store init failed: {err}")))?,
        );
        let owner_notifications = Arc::new(
            owner_notifications::OwnerNotificationStore::open(
                &owner_state_dir.join("notifications.json"),
            )
            .map_err(|err| {
                IronclawError::new(format!("owner notification store init failed: {err}"))
            })?,
        );
        let whatsapp_cloud = whatsapp_cloud::WhatsAppCloudRuntime::from_config(&config)?;
        let host_config = Arc::new(config);
        let settings = Arc::new(settings::LiveSettings::new(
            config_path,
            host_config.clone(),
            llm_client.clone(),
        ));
        Ok(Self {
            host_config,
            settings,
            llm_client,
            vm_manager,
            guest_config_path,
            local_guest,
            stub_vm_manager,
            execution_mode,
            guest_allow_bash,
            guest_allow_browser,
            soul_guard_db_path: Arc::new(soul_guard_db),
            security_db_path: Arc::new(security_db),
            farm_registry,
            farm_tasks,
            farm_artifacts,
            traces,
            control_plane_authorizer: Arc::new(control_plane_authorizer),
            ws_tickets: Arc::new(std::sync::Mutex::new(HashMap::new())),
            mcp_gateway,
            mcp_sign_ins,
            pending_mcp_actions,
            routine_store,
            followup_store,
            owner_notifications,
            farm_agent_locks: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            whatsapp_cloud,
            owner_last_seen_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        })
    }

    /// Pick up settings changed since this snapshot was taken. Long-running
    /// loops call it between messages or ticks, so one turn always sees one
    /// consistent config. Returns whether anything changed.
    pub(crate) fn refresh_settings(&mut self) -> bool {
        let live = self.settings.snapshot();
        if Arc::ptr_eq(&live.config, &self.host_config) {
            return false;
        }
        self.host_config = live.config;
        self.llm_client = live.llm;
        true
    }

    /// State for a message the owner wrote in a group: adds the MCP servers
    /// they allowed there. `None` leaves the group's normal tools.
    pub(crate) fn for_owner_in_group(&self, agent_id: &str, group: &str) -> Option<Self> {
        let chat = self.host_config.whatsapp.chat_settings(&[group])?;
        let gateway = self.mcp_gateway.lent_to(agent_id, &chat.owner_servers)?;
        Some(Self {
            mcp_gateway: Arc::new(gateway),
            ..self.clone()
        })
    }

    pub(crate) fn idle_timeout_duration(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.host_config.idle_timeout_minutes.saturating_mul(60))
    }

    pub(crate) fn farm(&self) -> std::sync::RwLockReadGuard<'_, FarmRegistry> {
        self.farm_registry
            .read()
            .unwrap_or_else(|err| err.into_inner())
    }

    pub(crate) fn replace_farm(&self, registry: FarmRegistry) {
        *self
            .farm_registry
            .write()
            .unwrap_or_else(|err| err.into_inner()) = registry;
    }

    pub(crate) fn persist_farm(&self, manifests: &[farm::AgentManifest]) -> Result<(), String> {
        if !self.host_config.farm.enabled {
            return Err("agent farm is disabled in host config".into());
        }
        let snapshot = self.farm().clone();
        let reloaded = FarmRegistry::persist_and_reload(
            &self.host_config.farm.manifests_dir,
            &snapshot,
            manifests,
        )
        .map_err(|err| err.to_string())?;
        self.replace_farm(reloaded);
        Ok(())
    }

    pub(crate) fn issue_ws_ticket(
        &self,
        principal: security::ControlPlanePrincipal,
        agent_id: &str,
    ) -> Result<(String, u64), IronclawError> {
        if !principal.allows_agent(agent_id) {
            return Err(IronclawError::new("agent not found"));
        }
        use rand::Rng;
        let mut bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut bytes);
        let ticket = hex::encode(bytes);
        let expires_at_ms = now_ms()?.saturating_add(60_000);
        self.ws_tickets
            .lock()
            .map_err(|_| IronclawError::new("WebSocket ticket store lock poisoned"))?
            .insert(
                ticket.clone(),
                WsTicketRecord {
                    principal,
                    agent_id: agent_id.to_string(),
                    expires_at_ms,
                },
            );
        Ok((ticket, expires_at_ms))
    }

    pub(crate) fn consume_ws_ticket(
        &self,
        ticket: &str,
        agent_id: &str,
    ) -> Option<security::ControlPlanePrincipal> {
        let record = self.ws_tickets.lock().ok()?.remove(ticket)?;
        (record.agent_id == agent_id
            && record.expires_at_ms >= now_ms().ok()?
            && record.principal.allows_agent(agent_id))
        .then_some(record.principal)
    }
}

#[derive(Clone)]
pub(crate) struct WsTicketRecord {
    principal: security::ControlPlanePrincipal,
    agent_id: String,
    expires_at_ms: u64,
}

pub(crate) fn build_control_plane_authorizer(
    config: &HostConfig,
) -> Result<security::ControlPlaneAuthorizer, IronclawError> {
    if !config.security.control_plane.enabled {
        if !matches!(
            config.server.bind.as_str(),
            "127.0.0.1" | "::1" | "localhost"
        ) {
            return Err(IronclawError::new(
                "control-plane authentication must be enabled for a non-loopback server bind",
            ));
        }
        return Ok(security::ControlPlaneAuthorizer::default());
    }
    if config.security.control_plane.principals.is_empty() {
        return Err(IronclawError::new(
            "control-plane authentication is enabled but no principals are configured",
        ));
    }
    let mut entries = Vec::new();
    let mut principal_ids = std::collections::HashSet::new();
    let mut token_env_names = std::collections::HashSet::new();
    let validation_registry = config
        .farm
        .enabled
        .then(|| {
            FarmRegistry::load_dir(&config.farm.manifests_dir).map_err(|err| {
                IronclawError::new(format!("agent farm manifest load failed: {err}"))
            })
        })
        .transpose()?;
    for configured in &config.security.control_plane.principals {
        if configured.id.trim().is_empty()
            || configured.organization_id.trim().is_empty()
            || configured.default_agent.trim().is_empty()
            || configured.token_env.trim().is_empty()
        {
            return Err(IronclawError::new(
                "control-plane principal id, organization_id, default_agent, and token_env must be non-empty",
            ));
        }
        if !principal_ids.insert(configured.id.clone()) {
            return Err(IronclawError::new(format!(
                "duplicate control-plane principal id: {}",
                configured.id
            )));
        }
        if !token_env_names.insert(configured.token_env.clone()) {
            return Err(IronclawError::new(format!(
                "control-plane token environment variable is reused: {}",
                configured.token_env
            )));
        }
        if let Some(manifests) = &validation_registry {
            if manifests.get(&configured.default_agent).is_none() {
                return Err(IronclawError::new(format!(
                    "control-plane principal {} has unknown default_agent {}",
                    configured.id, configured.default_agent
                )));
            }
            for agent_id in &configured.allowed_agents {
                if manifests.get(agent_id).is_none() {
                    return Err(IronclawError::new(format!(
                        "control-plane principal {} allows unknown agent {}",
                        configured.id, agent_id
                    )));
                }
            }
        }
        let token = std::env::var(&configured.token_env).map_err(|_| {
            IronclawError::new(format!(
                "control-plane token environment variable {} is unavailable",
                configured.token_env
            ))
        })?;
        std::env::remove_var(&configured.token_env);
        let role = match configured.role {
            common::config::HostControlPlaneRole::Admin => security::ControlPlaneRole::Admin,
            common::config::HostControlPlaneRole::Operator => security::ControlPlaneRole::Operator,
            common::config::HostControlPlaneRole::Viewer => security::ControlPlaneRole::Viewer,
        };
        entries.push((
            token,
            security::ControlPlanePrincipal::new(
                &configured.id,
                &configured.organization_id,
                role,
                &configured.default_agent,
                configured.allowed_agents.clone(),
            ),
        ));
    }
    security::ControlPlaneAuthorizer::new(entries)
        .map_err(|err| IronclawError::new(format!("control-plane auth init failed: {err}")))
}

#[cfg(target_os = "linux")]
fn bubblewrap_manager(
    config: &HostConfig,
    guest_config: &std::path::Path,
) -> Result<Arc<dyn VmManager>, IronclawError> {
    common::bubblewrap::BubblewrapManager::new(&config.sandbox, guest_config.to_path_buf())
        .map(|manager| Arc::new(manager) as Arc<dyn VmManager>)
        .map_err(|err| IronclawError::new(err.to_string()))
}

#[cfg(not(target_os = "linux"))]
fn bubblewrap_manager(
    _config: &HostConfig,
    _guest_config: &std::path::Path,
) -> Result<Arc<dyn VmManager>, IronclawError> {
    Err(IronclawError::new(
        "the bubblewrap sandbox only works on Linux",
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RuntimeExecutionMode {
    HostOnly,
    GuestTools,
    GuestAutonomous,
}

impl RuntimeExecutionMode {
    pub(crate) fn from_config(config: &HostConfig) -> Self {
        match config.execution_mode {
            HostExecutionMode::HostOnly => Self::HostOnly,
            HostExecutionMode::GuestTools => Self::GuestTools,
            HostExecutionMode::GuestAutonomous => Self::GuestAutonomous,
            HostExecutionMode::Auto => {
                if config.firecracker.enabled
                    || config.sandbox.backend == SandboxBackend::Bubblewrap
                {
                    Self::GuestTools
                } else {
                    Self::HostOnly
                }
            }
        }
    }

    pub(crate) fn to_wire(self) -> &'static str {
        match self {
            Self::HostOnly => "host_only",
            Self::GuestTools => "guest_tools",
            Self::GuestAutonomous => "guest_autonomous",
        }
    }
}

#[derive(Debug)]
pub(crate) struct IronclawError {
    message: String,
    model_unreachable: bool,
}

impl std::fmt::Display for IronclawError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ironclawd error: {}", self.message)
    }
}

impl std::error::Error for IronclawError {}

impl IronclawError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            model_unreachable: false,
        }
    }

    /// The model failed before the agent did anything, so running the whole
    /// turn again later is safe.
    pub(crate) fn model_unreachable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            model_unreachable: true,
        }
    }

    pub(crate) fn is_model_unreachable(&self) -> bool {
        self.model_unreachable
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChannelSource {
    WebSocket,
    Telegram,
    WhatsApp,
}

pub(crate) fn resolve_owner_user_id(
    source: ChannelSource,
    inbound_user_id: Option<&str>,
) -> String {
    match source {
        ChannelSource::WebSocket => inbound_user_id.unwrap_or("local").to_string(),
        ChannelSource::Telegram | ChannelSource::WhatsApp => "owner".to_string(),
    }
}

pub(crate) fn personal_assistant_agent(config: &HostConfig) -> &str {
    config
        .assistant
        .agent
        .as_deref()
        .map(str::trim)
        .filter(|agent| !agent.is_empty())
        .or(config
            .farm
            .entry_agent
            .as_deref()
            .map(str::trim)
            .filter(|agent| !agent.is_empty()))
        .unwrap_or("owner")
}

pub(crate) fn websocket_user_id(config: &HostConfig, inbound_user_id: Option<&str>) -> String {
    if let Some(user_id) = inbound_user_id {
        return user_id.to_string();
    }
    if config.assistant.owner_features_configured() {
        return personal_assistant_agent(config).to_string();
    }
    resolve_owner_user_id(ChannelSource::WebSocket, None)
}

pub(crate) fn telegram_default_agent(config: &HostConfig) -> String {
    if config.assistant.owner_features_configured() {
        return personal_assistant_agent(config).to_string();
    }
    config
        .farm
        .entry_agent
        .clone()
        .unwrap_or_else(|| resolve_owner_user_id(ChannelSource::Telegram, None))
}

pub(crate) fn whatsapp_default_agent(config: &HostConfig) -> String {
    if config.assistant.owner_features_configured() {
        return personal_assistant_agent(config).to_string();
    }
    config
        .farm
        .entry_agent
        .clone()
        .unwrap_or_else(|| resolve_owner_user_id(ChannelSource::WhatsApp, None))
}

pub(crate) fn whatsapp_user_key(jid: &str) -> String {
    jid.split('@')
        .next()
        .unwrap_or(jid)
        .split(':')
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
        .take(96)
        .collect::<String>()
        .to_ascii_lowercase()
}

pub(crate) fn whatsapp_is_self_chat(sender_jid: &str, own_user_keys: &[String]) -> bool {
    let sender = whatsapp_user_key(sender_jid);
    !sender.is_empty() && own_user_keys.iter().any(|own| own == &sender)
}

pub(crate) fn whatsapp_channel_agent(
    config: &HostConfig,
    sender_jid: &str,
    is_self_chat: bool,
) -> String {
    // Allowlisted WhatsApp contacts are distinct channel users. They must not
    // inherit the owner's personal MCP grants merely because they share the
    // historic owner-facing assistant runtime.
    permissions::agent_id_for_whatsapp(config, sender_jid, is_self_chat)
}

#[cfg(test)]
mod main_tests {
    use super::*;
    use crate::host_planner::agent_prompt_context;
    use crate::host_runtime::allowed_tools_for_agent;
    use crate::test_support::personal_assistant_test_state;

    #[test]
    fn personal_assistant_identity_is_consistent_across_channel_defaults() {
        let (_directory, state) = personal_assistant_test_state();
        let config = state.host_config.as_ref();
        assert_eq!(websocket_user_id(config, None), "owner");
        assert_eq!(telegram_default_agent(config), "owner");
        assert_eq!(whatsapp_default_agent(config), "owner");
        assert_eq!(
            websocket_user_id(config, Some("other-agent")),
            "other-agent"
        );

        let mut fallback_config = config.clone();
        fallback_config.assistant.agent = None;
        fallback_config.farm.entry_agent = Some(" entry-agent ".to_string());
        assert_eq!(websocket_user_id(&fallback_config, None), "entry-agent");
        assert_eq!(telegram_default_agent(&fallback_config), "entry-agent");
        assert_eq!(whatsapp_default_agent(&fallback_config), "entry-agent");

        let owner_jid = "15550000000@s.whatsapp.net";
        let contact_jid = "15551234567:8@s.whatsapp.net";
        let own_keys = vec![whatsapp_user_key(owner_jid)];
        assert!(whatsapp_is_self_chat(owner_jid, &own_keys));
        assert!(!whatsapp_is_self_chat(contact_jid, &own_keys));
        assert_eq!(whatsapp_channel_agent(config, owner_jid, true), "owner");
        assert_eq!(
            whatsapp_channel_agent(config, contact_jid, false),
            "whatsapp-contact-15551234567"
        );
        let contact_tools = allowed_tools_for_agent(&state, "whatsapp-contact-15551234567");
        assert!(!contact_tools.iter().any(|tool| tool == "mcp_call"));
        assert!(!contact_tools.iter().any(|tool| tool == "routine_create"));
        assert!(!contact_tools.iter().any(|tool| tool == "followup_add"));

        // Groups and Cloud API senders never take the self-chat path, so they
        // remain isolated even when the owner assistant is configured.
        let group_jid = "120363000000000000@g.us";
        let group_agent = whatsapp_channel_agent(config, group_jid, false);
        assert_ne!(group_agent, "owner");
        assert!(group_agent.starts_with("whatsapp-group-"));
        let cloud_sender_agent = whatsapp_channel_agent(config, contact_jid, false);
        assert_ne!(cloud_sender_agent, "owner");
        for identity in [group_agent.as_str(), cloud_sender_agent.as_str()] {
            assert!(
                !agent_prompt_context(&state, identity).contains("Owner Chief of Staff persona")
            );
        }

        let group_jid = "120363000000000000@g.us";
        assert_eq!(
            whatsapp_channel_agent(config, group_jid, false),
            "whatsapp-group-120363000000000000"
        );

        let mut legacy_config = config.clone();
        legacy_config.assistant.agent = None;
        legacy_config.assistant.mcp.clear();
        assert!(!legacy_config.assistant.owner_features_configured());
        assert_eq!(
            whatsapp_channel_agent(&legacy_config, contact_jid, false),
            "whatsapp-contact-15551234567"
        );
        assert_eq!(
            whatsapp_channel_agent(&legacy_config, group_jid, false),
            "whatsapp-group-120363000000000000"
        );
    }

    #[test]
    fn channel_owner_identity_routes_across_sources() {
        assert_eq!(
            resolve_owner_user_id(ChannelSource::Telegram, None),
            "owner".to_string()
        );
        assert_eq!(
            resolve_owner_user_id(ChannelSource::Telegram, Some("123456")),
            "owner".to_string()
        );
        assert_eq!(
            resolve_owner_user_id(ChannelSource::WhatsApp, None),
            "owner".to_string()
        );
        assert_eq!(
            resolve_owner_user_id(ChannelSource::WhatsApp, Some("15551234567@s.whatsapp.net")),
            "owner".to_string()
        );
        assert_eq!(
            resolve_owner_user_id(ChannelSource::WebSocket, Some("owner")),
            "owner".to_string()
        );
        assert_eq!(
            resolve_owner_user_id(ChannelSource::WebSocket, Some("alice")),
            "alice".to_string()
        );
    }

    #[test]
    fn public_bind_requires_control_plane_authentication() {
        let mut config = common::config::HostConfig::default_for_local(std::env::temp_dir());
        config.server.bind = "0.0.0.0".to_string();
        config.security.control_plane.enabled = false;
        let error = match crate::state::build_control_plane_authorizer(&config) {
            Ok(_) => panic!("public bind unexpectedly accepted without authentication"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("non-loopback"));
    }
}
