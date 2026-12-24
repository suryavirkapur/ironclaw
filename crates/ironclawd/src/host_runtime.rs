use common::config::{GuestConfig, HostConfig};
use common::proto::ironclaw::{message_envelope, MessageEnvelope};
use farm::{FarmTask, TaskState};
use std::path::Path as StdPath;

use crate::auth_transport::AuthenticatedTransport;
use crate::host_planner::is_owner_assistant_identity;
use crate::permissions;
use crate::state::{whatsapp_default_agent, AppState, IronclawError, RuntimeExecutionMode};
use crate::storage::{brave_api_key_for_guest, now_ms};
use crate::vm::{spawn_farm_task_dispatch, start_vm_pair};

pub(crate) fn create_channel_farm_task(
    state: &AppState,
    requester: &str,
    assignee: &str,
    skill: &str,
    input: serde_json::Value,
) -> Result<FarmTask, IronclawError> {
    let capability: farm::CapabilityUri = format!("agent://{assignee}/{skill}")
        .parse()
        .map_err(|err| IronclawError::new(format!("invalid task capability: {err}")))?;
    let allowed = owner_delegation_capability_allowed(state, requester, assignee, skill)
        || state
            .farm()
            .capabilities_for(requester)
            .map_err(|err| IronclawError::new(err.to_string()))?
            .into_iter()
            .any(|candidate| candidate.uri == capability);
    if !allowed {
        return Err(IronclawError::new(format!(
            "{requester} may not assign {skill} to {assignee}"
        )));
    }
    let assignee_record = state
        .farm()
        .get(assignee)
        .cloned()
        .ok_or_else(|| IronclawError::new(format!("unknown assignee: {assignee}")))?;
    let active_tasks = state
        .farm_tasks
        .list()
        .map_err(|err| IronclawError::new(err.to_string()))?
        .into_iter()
        .filter(|task| task.assignee == assignee && !task.state.terminal())
        .count();
    if active_tasks >= usize::from(assignee_record.manifest.a2a.max_concurrent_tasks) {
        return Err(IronclawError::new(format!(
            "agent {assignee} has reached its concurrent task limit"
        )));
    }
    let now = now_ms()?;
    let task = FarmTask {
        id: format!("task-{now}-{:08x}", rand::random::<u32>()),
        context_id: format!("context-{now}-{:08x}", rand::random::<u32>()),
        parent_task_id: None,
        requester: requester.to_string(),
        assignee: assignee.to_string(),
        skill: skill.to_string(),
        state: TaskState::Submitted,
        input,
        output: None,
        artifact_ids: Vec::new(),
        delegation_depth: 0,
        created_at_ms: now,
        updated_at_ms: now,
    };
    state
        .farm_tasks
        .insert(task.clone())
        .map_err(|err| IronclawError::new(err.to_string()))?;
    spawn_farm_task_dispatch(state.clone(), task.clone());
    Ok(task)
}

pub(crate) async fn send_guest_auth_challenge(
    transport: &mut Box<dyn common::transport::Transport>,
    user_id: &str,
    session_id: &str,
    cap_token: &str,
    guest_allowed_tools: &[String],
    execution_mode: RuntimeExecutionMode,
    agent_manifest_toml: String,
) -> Result<(), IronclawError> {
    let challenge = MessageEnvelope {
        user_id: user_id.to_string(),
        session_id: session_id.to_string(),
        msg_id: 0,
        timestamp_ms: now_ms().unwrap_or(0),
        cap_token: cap_token.to_string(),
        payload: Some(message_envelope::Payload::AuthChallenge(
            common::proto::ironclaw::AuthChallenge {
                cap_token: cap_token.to_string(),
                allowed_tools: guest_allowed_tools.to_vec(),
                execution_mode: execution_mode.to_wire().to_string(),
                brave_api_key: brave_api_key_for_guest(),
                agent_manifest_toml,
            },
        )),
    };
    transport
        .send(challenge)
        .await
        .map_err(|err| IronclawError::new(format!("auth challenge send failed: {err}")))?;
    match tokio::time::timeout(std::time::Duration::from_secs(5), transport.recv()).await {
        Ok(Ok(Some(msg))) => match msg.payload {
            Some(message_envelope::Payload::AuthAck(ack)) if ack.cap_token == cap_token => Ok(()),
            _ => Err(IronclawError::new("invalid auth ack")),
        },
        Ok(Ok(None)) => Err(IronclawError::new(
            "guest closed while waiting for auth ack",
        )),
        Ok(Err(err)) => Err(IronclawError::new(format!("auth ack recv failed: {err}"))),
        Err(_) => Err(IronclawError::new("auth ack timed out")),
    }
}

pub(crate) async fn create_channel_session_transport(
    state: &AppState,
    source: &str,
    user_id: &str,
    session_id: &str,
    runtime_id: &str,
) -> Result<Box<dyn common::transport::Transport>, IronclawError> {
    if state.local_guest && state.execution_mode != RuntimeExecutionMode::HostOnly {
        return Err(IronclawError::new(
            "A sandbox (Firecracker or bubblewrap) is required for guest tool execution",
        ));
    }
    let (vm_instance, guest_transport) = start_vm_pair(state, user_id, runtime_id).await?;
    tracing::debug!(
        "channel route source={} user_id={} session_id={} event=transport_create",
        source,
        user_id,
        session_id
    );
    let cap_token = {
        use rand::Rng;
        let mut bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut bytes);
        hex::encode(bytes)
    };
    let mut transport = vm_instance.transport;
    if state.local_guest {
        if let Some(guest_transport) = guest_transport {
            let guest_runtime_id = runtime_id.to_string();
            let users_root = state.host_config.storage.users_root.clone();
            let guest_config_path = (*state.guest_config_path).clone();
            tokio::spawn(async move {
                let brain_root = users_root.join(&guest_runtime_id).join("guest");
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
    let allowed_tools = allowed_tools_for_agent(state, user_id);
    if let Err(err) = send_guest_auth_challenge(
        &mut transport,
        user_id,
        session_id,
        &cap_token,
        &allowed_tools,
        state.execution_mode,
        agent_manifest_toml_for(state, user_id),
    )
    .await
    {
        let _ = state.vm_manager.stop_vm(runtime_id).await;
        return Err(err);
    }
    Ok(Box::new(AuthenticatedTransport::new(transport, cap_token)))
}

pub(crate) fn is_transport_failure(err: &IronclawError) -> bool {
    let msg = err.to_string();
    msg.contains("send to guest failed")
        || msg.contains("transport recv failed")
        || msg.contains("guest transport closed")
        || msg.contains("tool response send failed")
        || msg.contains("job status send failed")
        || msg.contains("agent control send failed")
        || msg.contains("scheduled job send failed")
        || msg.contains("scheduled job recv failed")
        || msg.contains("scheduled job channel closed")
        || msg.contains("auth challenge send failed")
        || msg.contains("auth ack recv failed")
        || msg.contains("auth ack timed out")
        || msg.contains("invalid auth ack")
        || msg.contains("vm start failed")
}

pub(crate) fn should_enter_idle_sleep(
    execution_mode: RuntimeExecutionMode,
    guest_sleeping: bool,
    last_user_activity: std::time::Instant,
    idle_timeout: std::time::Duration,
) -> bool {
    if execution_mode == RuntimeExecutionMode::HostOnly || guest_sleeping {
        return false;
    }
    last_user_activity.elapsed() >= idle_timeout
}

pub(crate) fn load_guest_tool_flags(config_path: &StdPath) -> (bool, bool) {
    let raw = match std::fs::read_to_string(config_path) {
        Ok(value) => value,
        Err(err) => {
            tracing::warn!(
                "guest config read failed at {}: {}",
                config_path.display(),
                err
            );
            return (false, false);
        }
    };
    match toml::from_str::<GuestConfig>(&raw) {
        Ok(config) => (config.tools.allow_bash, config.tools.allow_browser),
        Err(err) => {
            tracing::warn!(
                "guest config parse failed at {}: {}",
                config_path.display(),
                err
            );
            (false, false)
        }
    }
}

pub(crate) fn allowed_tools_for_runtime(
    local_guest: bool,
    guest_allow_bash: bool,
    guest_allow_browser: bool,
) -> Vec<String> {
    tools::builtin_tool_names(
        true,
        bash_allowed(local_guest, guest_allow_bash),
        guest_allow_browser,
    )
}

pub(crate) fn owner_subagents_allowed(config: &HostConfig, agent_id: &str) -> bool {
    config.permissions.owner_subagents_enabled && agent_id == whatsapp_default_agent(config)
}

/// The owner sub-agent escape hatch is still limited to skills explicitly
/// published by a registered assignee; it does not make arbitrary task shapes valid.
pub(crate) fn owner_delegation_capability_allowed(
    state: &AppState,
    requester: &str,
    assignee: &str,
    skill: &str,
) -> bool {
    owner_subagents_allowed(&state.host_config, requester)
        && state.farm().get(assignee).is_some_and(|record| {
            record
                .manifest
                .skills
                .iter()
                .any(|candidate| candidate.id == skill)
        })
}

pub(crate) fn add_owner_assistant_tools(state: &AppState, agent_id: &str, tools: &mut Vec<String>) {
    if is_owner_assistant_identity(&state.host_config, agent_id) {
        tools.extend(
            tools::OWNER_ASSISTANT_TOOL_NAMES
                .iter()
                .filter(|tool| !tool.starts_with("skill_") || state.host_config.skills.enabled)
                .map(|tool| (*tool).to_string()),
        );
    }
}

/// Tools implemented only by the guest runtime. Offering them without a guest
/// makes the model retry calls that can never work. Channels that can carry
/// attachments add `publish_artifact` back for their own turns.
const GUEST_ONLY_TOOL_NAMES: [&str; 7] = [
    "code_exec",
    "tool_install",
    "tool_call",
    "schedule_job",
    "list_jobs",
    "browser_action",
    "publish_artifact",
];

/// In host-only mode there is no guest, so whether `bash` is offered to the
/// owner assistant and to WhatsApp contacts comes from the host permission
/// tiers, not the guest config. Other agents keep their historic tool set.
pub(crate) fn apply_host_only_shell(state: &AppState, agent_id: &str, tools: &mut Vec<String>) {
    if state.execution_mode != RuntimeExecutionMode::HostOnly {
        return;
    }
    tools.retain(|tool| !GUEST_ONLY_TOOL_NAMES.contains(&tool.as_str()));
    let tiered = agent_id == whatsapp_default_agent(&state.host_config)
        || agent_id.starts_with("whatsapp-contact-")
        || agent_id.starts_with("whatsapp-group-");
    if !tiered {
        return;
    }
    tools.retain(|tool| tool != "bash");
    if permissions::host_tool_policy_for_agent(&state.host_config, agent_id).allow_bash {
        tools.push("bash".to_string());
    }
    if state.host_config.llm.vision {
        tools.push("view_image".to_string());
        if state.host_config.permissions.owner_computer_use
            && agent_id == whatsapp_default_agent(&state.host_config)
        {
            tools.push("computer".to_string());
        }
    }
}

pub(crate) fn allowed_tools_for_agent(state: &AppState, agent_id: &str) -> Vec<String> {
    let mut tools = allowed_tools_for_runtime(
        state.local_guest,
        state.guest_allow_bash,
        state.guest_allow_browser,
    );
    let owner_subagents = owner_subagents_allowed(&state.host_config, agent_id);
    let record = state.farm().get(agent_id).cloned();
    let Some(record) = record else {
        if state.mcp_gateway.has_personal_grants(agent_id) {
            tools.push("mcp_call".to_string());
            tools.push("mcp_tools".to_string());
        }
        if owner_subagents {
            tools.push("delegate_task".to_string());
            tools.push("await_task".to_string());
        }
        add_owner_assistant_tools(state, agent_id, &mut tools);
        apply_host_only_shell(state, agent_id, &mut tools);
        tools.sort();
        tools.dedup();
        return tools;
    };
    // Farm agents install reusable tools exclusively as Wasm modules.
    tools.retain(|tool| !matches!(tool.as_str(), "tool_install" | "tool_call"));
    tools.extend(
        record
            .manifest
            .wasm_tools
            .iter()
            .map(|tool| tool.id.clone()),
    );
    if !record.manifest.mcp.is_empty() || state.mcp_gateway.has_personal_grants(agent_id) {
        tools.push("mcp_call".to_string());
        tools.push("mcp_tools".to_string());
    }
    tools.push("share_artifact".to_string());
    tools.push("import_artifact".to_string());
    if owner_subagents || !record.manifest.a2a.delegate_to.is_empty() {
        tools.push("delegate_task".to_string());
        tools.push("await_task".to_string());
    }
    add_owner_assistant_tools(state, agent_id, &mut tools);
    apply_host_only_shell(state, agent_id, &mut tools);
    tools.sort();
    tools.dedup();
    tools
}

pub(crate) fn tool_specs_for_agent(
    state: &AppState,
    agent_id: &str,
    allowed_tools: &[String],
) -> Vec<tools::ToolSpec> {
    let manifest = state
        .farm()
        .get(agent_id)
        .map(|record| record.manifest.clone());
    tool_specs(allowed_tools, manifest.as_ref())
}

pub(crate) fn tool_specs(
    allowed_tools: &[String],
    manifest: Option<&farm::AgentManifest>,
) -> Vec<tools::ToolSpec> {
    allowed_tools
        .iter()
        .map(|name| {
            manifest
                .and_then(|manifest| manifest.wasm_tools.iter().find(|tool| tool.id == *name))
                .map(|tool| {
                    tools::ToolSpec::new(&tool.id, &tool.description, tool.input_schema.clone())
                })
                .unwrap_or_else(|| tools::tool_spec(name))
        })
        .collect()
}

pub(crate) fn agent_manifest_toml_for(state: &AppState, agent_id: &str) -> String {
    state
        .farm()
        .get(agent_id)
        .and_then(|record| toml::to_string(&record.manifest).ok())
        .unwrap_or_default()
}

pub(crate) fn bash_allowed(local_guest: bool, guest_allow_bash: bool) -> bool {
    !local_guest && guest_allow_bash
}

#[cfg(test)]
mod main_tests {
    use super::*;
    use crate::host_planner::host_execution_environment;
    use crate::test_support::{personal_assistant_test_state, personal_assistant_test_state_with};

    #[test]
    fn computer_use_is_owner_only_and_opt_in() {
        let (_directory, state) = personal_assistant_test_state();
        assert!(!allowed_tools_for_agent(&state, "owner")
            .iter()
            .any(|tool| tool == "computer"));
        let (_directory, state) = personal_assistant_test_state_with(|config| {
            config.permissions.owner_computer_use = true;
        });
        let owner_tools = allowed_tools_for_agent(&state, "owner");
        assert!(owner_tools.iter().any(|tool| tool == "computer"));
        assert!(owner_tools.iter().any(|tool| tool == "view_image"));
        assert!(
            !allowed_tools_for_agent(&state, "whatsapp-contact-15551234567")
                .iter()
                .any(|tool| tool == "computer")
        );
        let specs = tool_specs_for_agent(&state, "owner", &owner_tools);
        assert!(
            host_execution_environment(&state.host_config, "owner", &specs)
                .contains("computer tool")
        );
    }

    #[test]
    fn host_only_shell_follows_permission_tiers() {
        let (_directory, state) = personal_assistant_test_state_with(|config| {
            config.permissions.owner_unrestricted_host = true;
        });
        let owner_tools = allowed_tools_for_agent(&state, "owner");
        assert!(owner_tools.iter().any(|tool| tool == "bash"));
        for guest_only in GUEST_ONLY_TOOL_NAMES {
            assert!(!owner_tools.iter().any(|tool| tool == guest_only));
        }
        let contact_tools = allowed_tools_for_agent(&state, "whatsapp-contact-15551234567");
        assert!(!contact_tools.iter().any(|tool| tool == "bash"));

        let specs = tool_specs_for_agent(&state, "owner", &owner_tools);
        let environment = host_execution_environment(&state.host_config, "owner", &specs);
        assert!(environment.contains("bash runs real commands"));
        assert!(environment.contains("any path"));
        let contact_specs =
            tool_specs_for_agent(&state, "whatsapp-contact-15551234567", &contact_tools);
        let contact_environment = host_execution_environment(
            &state.host_config,
            "whatsapp-contact-15551234567",
            &contact_specs,
        );
        assert!(contact_environment.contains("There is no shell"));
    }

    #[test]
    fn owner_subagent_tools_are_explicitly_config_gated() {
        let (_directory, state) = personal_assistant_test_state();
        let owner_tools = allowed_tools_for_agent(&state, "owner");
        assert!(!owner_tools.iter().any(|tool| tool == "delegate_task"));
        assert!(!owner_tools.iter().any(|tool| tool == "await_task"));

        let (_directory, state) = personal_assistant_test_state_with(|config| {
            config.permissions.owner_subagents_enabled = true;
        });
        let owner_tools = allowed_tools_for_agent(&state, "owner");
        assert!(owner_tools.iter().any(|tool| tool == "delegate_task"));
        assert!(owner_tools.iter().any(|tool| tool == "await_task"));

        let contact_tools = allowed_tools_for_agent(&state, "whatsapp-contact-15551234567");
        assert!(!contact_tools.iter().any(|tool| tool == "delegate_task"));
        assert!(!contact_tools.iter().any(|tool| tool == "await_task"));
    }

    #[test]
    fn owner_subagent_delegation_is_limited_to_registered_published_skills() {
        let (_directory, state) = personal_assistant_test_state_with(|config| {
            config.permissions.owner_subagents_enabled = true;
        });
        let worker = farm::AgentManifest::from_toml(
            r#"
    id = "worker"
    name = "Worker"
    role = "worker"
    
    [[skills]]
    id = "research"
    description = "Research a topic"
    "#,
        )
        .expect("worker manifest");
        state.replace_farm(
            farm::FarmRegistry::from_manifests(vec![worker]).expect("worker registry"),
        );

        assert!(owner_delegation_capability_allowed(
            &state, "owner", "worker", "research"
        ));
        assert!(!owner_delegation_capability_allowed(
            &state,
            "owner",
            "worker",
            "undeclared"
        ));
        assert!(!owner_delegation_capability_allowed(
            &state,
            "whatsapp-contact-15551234567",
            "worker",
            "research"
        ));
    }

    #[test]
    fn telegram_guest_modes_require_firecracker_without_local_guest_fallback() {
        let guest_tools = crate::channel::channel_firecracker_requirement_error(
            RuntimeExecutionMode::GuestTools,
            true,
            "telegram",
        );
        assert_eq!(
            guest_tools,
            Some(
                "A sandbox (Firecracker or bubblewrap) is required for Telegram tool execution"
                    .to_string()
            )
        );

        let guest_autonomous = crate::channel::channel_firecracker_requirement_error(
            RuntimeExecutionMode::GuestAutonomous,
            true,
            "telegram",
        );
        assert_eq!(
            guest_autonomous,
            Some(
                "A sandbox (Firecracker or bubblewrap) is required for Telegram tool execution"
                    .to_string()
            )
        );

        let host_only = crate::channel::channel_firecracker_requirement_error(
            RuntimeExecutionMode::HostOnly,
            true,
            "telegram",
        );
        assert_eq!(host_only, None);
    }

    #[test]
    fn local_runtime_never_offers_bash_tool() {
        let local_tools = allowed_tools_for_runtime(true, true, true);
        assert!(!local_tools.iter().any(|tool| tool == "bash"));
        assert!(local_tools.iter().any(|tool| tool == "browser"));

        let firecracker_without_bash = allowed_tools_for_runtime(false, false, false);
        assert!(!firecracker_without_bash.iter().any(|tool| tool == "bash"));
        assert!(!firecracker_without_bash
            .iter()
            .any(|tool| tool == "browser"));

        let firecracker_with_bash = allowed_tools_for_runtime(false, true, true);
        assert!(firecracker_with_bash.iter().any(|tool| tool == "bash"));
        assert!(firecracker_with_bash.iter().any(|tool| tool == "browser"));
    }

    #[test]
    fn idle_timeout_trigger_only_for_guest_modes() {
        let now = std::time::Instant::now();
        let timeout = std::time::Duration::from_secs(300);
        assert!(!should_enter_idle_sleep(
            RuntimeExecutionMode::HostOnly,
            false,
            now.checked_sub(timeout).unwrap_or(now),
            timeout,
        ));
        assert!(!should_enter_idle_sleep(
            RuntimeExecutionMode::GuestTools,
            true,
            now.checked_sub(timeout).unwrap_or(now),
            timeout,
        ));
        assert!(should_enter_idle_sleep(
            RuntimeExecutionMode::GuestTools,
            false,
            now.checked_sub(timeout + std::time::Duration::from_secs(1))
                .unwrap_or(now),
            timeout,
        ));
    }
}
