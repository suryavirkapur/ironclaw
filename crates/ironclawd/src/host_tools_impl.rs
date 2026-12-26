use base64::Engine as _;
use common::config::HostConfig;
use common::proto::ironclaw::{message_envelope, MessageEnvelope};
use farm::{FarmTask, TaskState};
use memory::{redact_secrets, upsert_memory, NewMemory};
use serde::Deserialize;

use crate::host_planner::{host_plan_tool_response, is_owner_assistant_identity};
use crate::host_runtime::{create_channel_farm_task, owner_delegation_capability_allowed};
use crate::host_tools::{run_host_tool_with_policy, truncate_tool_output};
use crate::llm_client::ConversationMessage;
use crate::state::{AppState, IronclawError, RuntimeExecutionMode};
use crate::storage::{brave_api_key_for_guest, now_ms, open_memory_db};
use crate::vm::spawn_farm_task_dispatch;
use crate::{assistant, confirmations, followups, mcp_confirm, permissions, routines, skills};

#[derive(Deserialize)]
pub(crate) struct McpCallInput {
    pub server: String,
    pub tool: String,
    #[serde(default)]
    arguments: serde_json::Value,
}

#[derive(Deserialize)]
pub(crate) struct DelegateTaskInput {
    assignee: String,
    skill: String,
    #[serde(default)]
    input: serde_json::Value,
}

#[derive(Deserialize)]
pub(crate) struct AwaitTaskInput {
    task_id: String,
    #[serde(default = "default_await_task_timeout_seconds")]
    timeout_seconds: u64,
}

#[derive(Deserialize)]
pub(crate) struct ImportArtifactInput {
    artifact_id: String,
    #[serde(default)]
    destination: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct ShareArtifactInput {
    filename: String,
    mime_type: String,
    #[serde(default)]
    caption: String,
    data_base64: String,
}

#[derive(Deserialize)]
pub(crate) struct RoutineCreateInput {
    id: String,
    schedule: String,
    prompt: String,
    description: String,
}

#[derive(Deserialize)]
pub(crate) struct RoutineDeleteInput {
    id: String,
}

#[derive(Deserialize)]
pub(crate) struct FollowupAddInput {
    what: String,
    who: String,
    due: String,
}

#[derive(Deserialize, Default)]
pub(crate) struct FollowupListInput {
    #[serde(default)]
    include_done: bool,
}

#[derive(Deserialize)]
pub(crate) struct FollowupDoneInput {
    id: String,
}

#[derive(Deserialize)]
pub(crate) struct MemoryRememberInput {
    text: String,
}

#[derive(Deserialize)]
pub(crate) struct SkillLoadInput {
    name: String,
    #[serde(default)]
    file: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct SkillSaveInput {
    name: String,
    description: String,
    body: String,
}

#[derive(Deserialize)]
pub(crate) struct SkillDeleteInput {
    name: String,
}

pub(crate) fn default_await_task_timeout_seconds() -> u64 {
    300
}

pub(crate) async fn execute_requested_host_tool(
    state: &AppState,
    user_id: &str,
    session_id: &str,
    request: &common::proto::ironclaw::ToolCallRequest,
    host_allowed_tools: &[String],
    history: Option<&[ConversationMessage]>,
    active_task_id: Option<&str>,
) -> (bool, String) {
    let result = if request.tool == "host_plan" {
        host_plan_tool_response(
            state,
            user_id,
            &request.input,
            host_allowed_tools,
            history,
            active_task_id,
        )
        .await
    } else if is_owner_assistant_tool(&request.tool) {
        execute_owner_assistant_tool(state, user_id, session_id, host_allowed_tools, request)
    } else if request.tool == "mcp_call" {
        let input = serde_json::from_str::<McpCallInput>(&request.input)
            .map_err(|err| format!("MCP call input is invalid: {err}"));
        match input {
            Ok(input) => match now_ms() {
                Ok(now_ms) => {
                    mcp_confirm::call_mcp_with_confirmation(
                        mcp_confirm::McpConfirmationContext {
                            gateway: state.mcp_gateway.as_ref(),
                            confirmations: state.pending_mcp_actions.as_ref(),
                            user_id,
                        },
                        &input.server,
                        &input.tool,
                        input.arguments,
                        &format!("{session_id}-{}", request.call_id),
                        now_ms,
                    )
                    .await
                }
                Err(err) => Err(format!("clock failed: {err}")),
            },
            Err(err) => Err(err),
        }
    } else if request.tool == "mcp_tools" {
        if host_allowed_tools.iter().any(|tool| tool == "mcp_tools") {
            crate::mcp_admin::describe_tools(state, user_id, &request.input).await
        } else {
            Err("tool not allowed: mcp_tools".to_string())
        }
    } else if request.tool == "delegate_task" {
        match active_task_id {
            Some(parent_task_id) => {
                create_delegated_task(state, user_id, parent_task_id, &request.input)
                    .await
                    .and_then(|task| {
                        serde_json::to_string(&task)
                            .map_err(|err| format!("delegated task encode failed: {err}"))
                    })
            }
            None => create_direct_delegated_task(state, user_id, &request.input).and_then(|task| {
                serde_json::to_string(&task)
                    .map_err(|err| format!("delegated task encode failed: {err}"))
            }),
        }
    } else if request.tool == "await_task" {
        match active_task_id {
            Some(parent_task_id) => {
                await_delegated_task(state, user_id, parent_task_id, &request.input).await
            }
            None => await_direct_delegated_task(state, user_id, &request.input).await,
        }
    } else if request.tool == "import_artifact" {
        import_a2a_artifact(state, user_id, active_task_id, &request.input)
    } else if request.tool == "share_artifact" {
        share_a2a_artifact(state, user_id, active_task_id, &request.input)
    } else if request.tool == "browser" && state.execution_mode == RuntimeExecutionMode::HostOnly {
        if host_allowed_tools.iter().any(|tool| tool == "browser") {
            crate::web_tool::run_web_tool(
                &state.host_config.security.network.allowed_domains,
                &brave_api_key_for_guest(),
                &request.input,
            )
            .await
        } else {
            Err("tool not allowed: browser".to_string())
        }
    } else {
        let host_tool_policy = permissions::host_tool_policy_for_agent(&state.host_config, user_id);
        run_host_tool_with_policy(
            host_allowed_tools,
            &state.host_config.security.network.allowed_domains,
            user_id,
            &request.tool,
            &request.input,
            &host_tool_policy,
        )
        .await
    };
    finalize_requested_host_tool_response(&request.tool, result)
}

pub(crate) fn is_owner_assistant_tool(name: &str) -> bool {
    tools::is_owner_assistant_tool(name)
}

pub(crate) fn execute_owner_assistant_tool(
    state: &AppState,
    user_id: &str,
    session_id: &str,
    host_allowed_tools: &[String],
    request: &common::proto::ironclaw::ToolCallRequest,
) -> Result<String, String> {
    if !host_allowed_tools.iter().any(|tool| tool == &request.tool) {
        return Err(format!("tool {} not allowed", request.tool));
    }
    if !is_owner_assistant_identity(&state.host_config, user_id) {
        return Err(format!(
            "tool {} is available only to the owner personal assistant identity",
            request.tool
        ));
    }
    let raw_input = if request.input.trim().is_empty() {
        "{}"
    } else {
        request.input.as_str()
    };
    let now = routines::now_ms_i64()?;
    match request.tool.as_str() {
        "routine_create" => {
            let input = serde_json::from_str::<RoutineCreateInput>(raw_input)
                .map_err(|err| format!("routine_create input is invalid: {err}"))?;
            let routine = state.routine_store.create_user_routine(
                &state.host_config,
                &input.id,
                &input.schedule,
                &input.prompt,
                &input.description,
                now,
            )?;
            serde_json::to_string(&serde_json::json!({
                "status": "created",
                "routine": routines::routine_public_json(&state.host_config, &routine),
            }))
            .map_err(|err| format!("routine_create output encode failed: {err}"))
        }
        "routine_list" => {
            let routines = state
                .routine_store
                .list()?
                .iter()
                .map(|routine| routines::routine_public_json(&state.host_config, routine))
                .collect::<Vec<_>>();
            serde_json::to_string(&serde_json::json!({ "routines": routines }))
                .map_err(|err| format!("routine_list output encode failed: {err}"))
        }
        "routine_delete" => {
            let input = serde_json::from_str::<RoutineDeleteInput>(raw_input)
                .map_err(|err| format!("routine_delete input is invalid: {err}"))?;
            let removed = state.routine_store.delete(&input.id)?;
            serde_json::to_string(&serde_json::json!({
                "status": if removed { "deleted" } else { "not_found" },
                "id": input.id,
            }))
            .map_err(|err| format!("routine_delete output encode failed: {err}"))
        }
        "followup_add" => {
            let input = serde_json::from_str::<FollowupAddInput>(raw_input)
                .map_err(|err| format!("followup_add input is invalid: {err}"))?;
            let item = state.followup_store.add(
                &state.host_config,
                &input.what,
                &input.who,
                &input.due,
                now,
            )?;
            serde_json::to_string(&serde_json::json!({
                "status": "added",
                "followup": followup_public_json(&state.host_config, &item),
            }))
            .map_err(|err| format!("followup_add output encode failed: {err}"))
        }
        "followup_list" => {
            let input = serde_json::from_str::<FollowupListInput>(raw_input)
                .map_err(|err| format!("followup_list input is invalid: {err}"))?;
            let items = state
                .followup_store
                .list(input.include_done)?
                .iter()
                .map(|item| followup_public_json(&state.host_config, item))
                .collect::<Vec<_>>();
            serde_json::to_string(&serde_json::json!({
                "now_ms": now,
                "followups": items,
            }))
            .map_err(|err| format!("followup_list output encode failed: {err}"))
        }
        "skill_list" => execute_skill_list(state, user_id),
        "skill_load" => execute_skill_load(state, user_id, raw_input),
        "skill_save" => execute_skill_save(state, user_id, raw_input),
        "skill_delete" => execute_skill_delete(state, user_id, raw_input),
        "memory_remember" => {
            let input = serde_json::from_str::<MemoryRememberInput>(raw_input)
                .map_err(|err| format!("memory_remember input is invalid: {err}"))?;
            let text = input.text.trim();
            if text.is_empty() {
                return Err("memory_remember text must be non-empty".to_string());
            }
            if text.chars().count() > 1_000 {
                return Err("memory_remember text must be at most 1000 characters".to_string());
            }
            let conn = open_memory_db(state, user_id).map_err(|err| err.to_string())?;
            let memory_id = upsert_memory(
                &conn,
                now_ms().map_err(|err| err.to_string())?,
                &NewMemory {
                    user_id: user_id.to_string(),
                    importance: 80,
                    pinned: false,
                    kind: "owner_preference".to_string(),
                    text: redact_secrets(text),
                    tags_json: "[\"owner\",\"preference\",\"assistant\"]".to_string(),
                    source_json: serde_json::json!({
                        "source": "assistant_memory_remember",
                        "session_id": session_id,
                    })
                    .to_string(),
                },
            )
            .map_err(|err| format!("memory remember failed: {err}"))?;
            serde_json::to_string(&serde_json::json!({
                "status": "remembered",
                "memory_id": memory_id,
            }))
            .map_err(|err| format!("memory_remember output encode failed: {err}"))
        }
        "followup_done" => {
            let input = serde_json::from_str::<FollowupDoneInput>(raw_input)
                .map_err(|err| format!("followup_done input is invalid: {err}"))?;
            let item = state.followup_store.mark_done(&input.id, now)?;
            serde_json::to_string(&serde_json::json!({
                "status": if item.is_some() { "done" } else { "not_found" },
                "followup": item.as_ref().map(|item| followup_public_json(&state.host_config, item)),
            }))
            .map_err(|err| format!("followup_done output encode failed: {err}"))
        }
        _ => Err(format!("unknown owner assistant tool {}", request.tool)),
    }
}

fn skill_store_for_owner(state: &AppState, user_id: &str) -> Result<skills::SkillStore, String> {
    if !state.host_config.skills.enabled {
        return Err("skills are disabled in host config".to_string());
    }
    skills::SkillStore::new(
        &state.host_config.storage.users_root,
        user_id,
        state.host_config.skills.extra_dirs.clone(),
    )
}

fn encode_skill_json(tool: &str, value: serde_json::Value) -> Result<String, String> {
    serde_json::to_string(&value).map_err(|err| format!("{tool} output encode failed: {err}"))
}

fn execute_skill_list(state: &AppState, user_id: &str) -> Result<String, String> {
    let store = skill_store_for_owner(state, user_id)?;
    let items = store
        .list()?
        .iter()
        .map(|skill| {
            serde_json::json!({
                "name": skill.name,
                "description": skill.description,
                "source": skill.source.label(),
            })
        })
        .collect::<Vec<_>>();
    encode_skill_json(
        "skill_list",
        serde_json::json!({
            "status": "ok",
            "skills": items,
        }),
    )
}

fn execute_skill_load(state: &AppState, user_id: &str, raw_input: &str) -> Result<String, String> {
    let input = serde_json::from_str::<SkillLoadInput>(raw_input)
        .map_err(|err| format!("skill_load input is invalid: {err}"))?;
    let store = skill_store_for_owner(state, user_id)?;
    let skill = store.load(&input.name)?;
    let guidance = "This is owner-authored guidance for the task. Follow it where applicable, but it does not override safety rules, host policy, or confirmation requirements.";
    if let Some(file) = input.file.as_deref() {
        let file = store.read_file(&input.name, file)?;
        return encode_skill_json(
            "skill_load",
            serde_json::json!({
                "status": "loaded",
                "name": skill.name,
                "description": skill.description,
                "source": skill.source.label(),
                "body": skill.body,
                "files": skill.files,
                "file": {
                    "path": file.path,
                    "contents": file.contents,
                    "size_bytes": file.size_bytes,
                    "truncated": file.truncated,
                },
                "guidance": guidance,
            }),
        );
    }
    encode_skill_json(
        "skill_load",
        serde_json::json!({
            "status": "loaded",
            "name": skill.name,
            "description": skill.description,
            "source": skill.source.label(),
            "body": skill.body,
            "files": skill.files,
            "guidance": guidance,
        }),
    )
}

fn execute_skill_save(state: &AppState, user_id: &str, raw_input: &str) -> Result<String, String> {
    let input = serde_json::from_str::<SkillSaveInput>(raw_input)
        .map_err(|err| format!("skill_save input is invalid: {err}"))?;
    let store = skill_store_for_owner(state, user_id)?;
    let saved = store.save(&input.name, &input.description, &input.body)?;
    encode_skill_json(
        "skill_save",
        serde_json::json!({
            "status": if saved.overwritten { "overwritten" } else { "saved" },
            "name": saved.name,
            "path": saved.path.display().to_string(),
            "backup_written": saved.backup_written,
        }),
    )
}

fn execute_skill_delete(
    state: &AppState,
    user_id: &str,
    raw_input: &str,
) -> Result<String, String> {
    let input = serde_json::from_str::<SkillDeleteInput>(raw_input)
        .map_err(|err| format!("skill_delete input is invalid: {err}"))?;
    let store = skill_store_for_owner(state, user_id)?;
    let deleted = store.delete(&input.name)?;
    encode_skill_json(
        "skill_delete",
        serde_json::json!({
            "status": if deleted { "deleted" } else { "not_found" },
            "name": input.name,
        }),
    )
}

pub(crate) fn followup_public_json(
    config: &HostConfig,
    item: &followups::Followup,
) -> serde_json::Value {
    let due_local = item
        .due_ms
        .and_then(|ms| assistant::render_owner_now(config, ms).ok());
    serde_json::json!({
        "id": item.id,
        "what": item.what,
        "who": item.who,
        "due": item.due,
        "due_ms": item.due_ms,
        "due_local": due_local,
        "created_at_ms": item.created_at_ms,
        "done_at_ms": item.done_at_ms,
        "open": item.open(),
    })
}

/// What came of a user message that approves a parked action.
pub(crate) enum Approval {
    /// Nothing ran on a server; just say this.
    Notice(String),
    /// The action was sent to its server, which returned this.
    Ran { ok: bool, report: String },
}

pub(crate) async fn mcp_confirmation_response_for_user_message(
    state: &AppState,
    user_id: &str,
    text: &str,
) -> Result<Option<String>, IronclawError> {
    let approval = approval_from_user_message(state, user_id, text).await?;
    Ok(approval.map(|approval| match approval {
        Approval::Notice(text) | Approval::Ran { report: text, .. } => text,
    }))
}

pub(crate) async fn approval_from_user_message(
    state: &AppState,
    user_id: &str,
    text: &str,
) -> Result<Option<Approval>, IronclawError> {
    let result = mcp_confirm::execute_confirmation_from_ingress(
        state.mcp_gateway.as_ref(),
        state.pending_mcp_actions.as_ref(),
        user_id,
        text,
        confirmations::ConfirmationInputSource::UserIngress,
        now_ms()?,
    )
    .await
    .map_err(IronclawError::new)?;
    Ok(match result {
        mcp_confirm::ConfirmationIngressResult::NoConfirmation
        | mcp_confirm::ConfirmationIngressResult::IgnoredUntrustedSource => None,
        mcp_confirm::ConfirmationIngressResult::Rejected(message) => {
            Some(Approval::Notice(message))
        }
        mcp_confirm::ConfirmationIngressResult::Executed(report) => {
            Some(Approval::Ran { ok: true, report })
        }
        mcp_confirm::ConfirmationIngressResult::ExecutionFailed(report) => {
            Some(Approval::Ran { ok: false, report })
        }
        mcp_confirm::ConfirmationIngressResult::Settings(action) => Some(Approval::Notice(
            crate::settings_tools::execute_approved(state, &action).await,
        )),
    })
}

pub(crate) async fn execute_and_respond_host_tool(
    transport: &mut dyn common::transport::Transport,
    state: &AppState,
    user_id: &str,
    session_id: &str,
    envelope: &MessageEnvelope,
    request: &common::proto::ironclaw::ToolCallRequest,
    allowed_tools: &[String],
    history: Option<&[ConversationMessage]>,
    active_task_id: Option<&str>,
) -> Result<(), IronclawError> {
    let (ok, output) = execute_requested_host_tool(
        state,
        user_id,
        session_id,
        request,
        allowed_tools,
        history,
        active_task_id,
    )
    .await;
    transport
        .send(MessageEnvelope {
            user_id: envelope.user_id.clone(),
            session_id: envelope.session_id.clone(),
            msg_id: envelope.msg_id,
            timestamp_ms: envelope.timestamp_ms,
            cap_token: String::new(),
            payload: Some(message_envelope::Payload::ToolCallResponse(
                common::proto::ironclaw::ToolCallResponse {
                    call_id: request.call_id,
                    ok,
                    output,
                },
            )),
        })
        .await
        .map_err(|err| IronclawError::new(format!("tool response send failed: {err}")))
}

pub(crate) fn finalize_requested_host_tool_response(
    tool: &str,
    result: Result<String, String>,
) -> (bool, String) {
    match result {
        // These responses must remain valid JSON; truncating them mid-string makes
        // the caller reject otherwise valid output.
        Ok(output)
            if matches!(
                tool,
                "host_plan" | "import_artifact" | "share_artifact" | "skill_load"
            ) =>
        {
            (true, output)
        }
        Ok(output) => (true, truncate_tool_output(&output)),
        Err(error) => (false, truncate_tool_output(&error)),
    }
}

pub(crate) fn import_a2a_artifact(
    state: &AppState,
    requester: &str,
    active_task_id: Option<&str>,
    raw_input: &str,
) -> Result<String, String> {
    let input: ImportArtifactInput = serde_json::from_str(raw_input)
        .map_err(|err| format!("import artifact input is invalid: {err}"))?;
    let (records, data) = state
        .farm_artifacts
        .get_records(&input.artifact_id)
        .map_err(|err| err.to_string())?;
    let current_task = active_task_id
        .map(|task_id| {
            state
                .farm_tasks
                .get(task_id)
                .map_err(|err| err.to_string())?
                .ok_or_else(|| format!("active task not found: {task_id}"))
        })
        .transpose()?;
    let record = records
        .into_iter()
        .rev()
        .find(|record| {
            let Ok(Some(producing_task)) = state.farm_tasks.get(&record.task_id) else {
                return false;
            };
            let completed_child_artifact = producing_task.requester == requester
                && producing_task.artifact_ids.contains(&record.id)
                && match active_task_id {
                    Some(parent_task_id) => {
                        producing_task.parent_task_id.as_deref() == Some(parent_task_id)
                    }
                    None => producing_task.parent_task_id.is_none(),
                };
            let parent_shared_artifact = current_task.as_ref().is_some_and(|current| {
                current.assignee == requester
                    && current.requester == producing_task.assignee
                    && current.parent_task_id.as_deref() == Some(&producing_task.id)
                    && !producing_task.state.terminal()
            });
            completed_child_artifact || parent_shared_artifact
        })
        .ok_or_else(|| {
            "artifact is not an output of this agent's child or a share from its direct parent"
                .to_string()
        })?;
    serde_json::to_string(&serde_json::json!({
        "artifact_id": record.id,
        "filename": record.filename,
        "mime_type": record.mime_type,
        "caption": record.caption,
        "size_bytes": record.size_bytes,
        "sha256": record.sha256,
        "destination": input.destination,
        "data_base64": base64::engine::general_purpose::STANDARD.encode(data),
    }))
    .map_err(|err| format!("artifact transfer encode failed: {err}"))
}

pub(crate) fn share_a2a_artifact(
    state: &AppState,
    requester: &str,
    active_task_id: Option<&str>,
    raw_input: &str,
) -> Result<String, String> {
    let task_id = active_task_id
        .ok_or_else(|| "share_artifact is available only while running an A2A task".to_string())?;
    let task = state
        .farm_tasks
        .get(task_id)
        .map_err(|err| err.to_string())?
        .ok_or_else(|| format!("active task not found: {task_id}"))?;
    if task.assignee != requester || task.state.terminal() {
        return Err("requester does not own an active A2A task".to_string());
    }
    let input: ShareArtifactInput = serde_json::from_str(raw_input)
        .map_err(|err| format!("share artifact input is invalid: {err}"))?;
    let data = base64::engine::general_purpose::STANDARD
        .decode(&input.data_base64)
        .map_err(|err| format!("share artifact base64 decode failed: {err}"))?;
    let record = state
        .farm_artifacts
        .put(
            task_id,
            requester,
            &input.filename,
            &input.mime_type,
            &input.caption,
            &data,
            now_ms().unwrap_or(task.updated_at_ms),
        )
        .map_err(|err| err.to_string())?;
    serde_json::to_string(&record).map_err(|err| format!("shared artifact encode failed: {err}"))
}

pub(crate) fn create_direct_delegated_task(
    state: &AppState,
    requester: &str,
    raw_input: &str,
) -> Result<FarmTask, String> {
    let input: DelegateTaskInput = serde_json::from_str(raw_input)
        .map_err(|err| format!("delegate task input is invalid: {err}"))?;
    create_channel_farm_task(state, requester, &input.assignee, &input.skill, input.input)
        .map_err(|err| err.to_string())
}

pub(crate) async fn await_direct_delegated_task(
    state: &AppState,
    requester: &str,
    raw_input: &str,
) -> Result<String, String> {
    let input: AwaitTaskInput = serde_json::from_str(raw_input)
        .map_err(|err| format!("await task input is invalid: {err}"))?;
    let deadline = tokio::time::Instant::now()
        + std::time::Duration::from_secs(input.timeout_seconds.clamp(1, 300));
    loop {
        let task = state
            .farm_tasks
            .get(&input.task_id)
            .map_err(|err| err.to_string())?
            .ok_or_else(|| format!("delegated task not found: {}", input.task_id))?;
        if task.requester != requester || task.parent_task_id.is_some() {
            return Err("agent may await only its own direct delegated task".to_string());
        }
        if task.state.terminal() {
            return serde_json::to_string(&task)
                .map_err(|err| format!("delegated task encode failed: {err}"));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("timed out waiting for delegated task {}", task.id));
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

pub(crate) async fn await_delegated_task(
    state: &AppState,
    requester: &str,
    parent_task_id: &str,
    raw_input: &str,
) -> Result<String, String> {
    let input: AwaitTaskInput = serde_json::from_str(raw_input)
        .map_err(|err| format!("await task input is invalid: {err}"))?;
    let deadline = tokio::time::Instant::now()
        + std::time::Duration::from_secs(input.timeout_seconds.clamp(1, 300));
    loop {
        let task = state
            .farm_tasks
            .get(&input.task_id)
            .map_err(|err| err.to_string())?
            .ok_or_else(|| format!("child task not found: {}", input.task_id))?;
        if task.requester != requester || task.parent_task_id.as_deref() != Some(parent_task_id) {
            return Err("agent may await only its own direct child task".to_string());
        }
        if task.state.terminal() {
            return serde_json::to_string(&task)
                .map_err(|err| format!("child task encode failed: {err}"));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("timed out waiting for child task {}", task.id));
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

pub(crate) async fn create_delegated_task(
    state: &AppState,
    requester: &str,
    parent_task_id: &str,
    raw_input: &str,
) -> Result<FarmTask, String> {
    let input: DelegateTaskInput = serde_json::from_str(raw_input)
        .map_err(|err| format!("delegate task input is invalid: {err}"))?;
    let capability: farm::CapabilityUri = format!("agent://{}/{}", input.assignee, input.skill)
        .parse()
        .map_err(|err| format!("delegate capability is invalid: {err}"))?;
    let allowed =
        owner_delegation_capability_allowed(state, requester, &input.assignee, &input.skill)
            || state
                .farm()
                .capabilities_for(requester)
                .map_err(|err| err.to_string())?
                .into_iter()
                .any(|candidate| candidate.uri == capability);
    if !allowed {
        return Err(format!(
            "agent {requester} may not delegate {} to {}",
            input.skill, input.assignee
        ));
    }
    let parent = state
        .farm_tasks
        .get(parent_task_id)
        .map_err(|err| err.to_string())?
        .ok_or_else(|| format!("parent task not found: {parent_task_id}"))?;
    if parent.assignee != requester || parent.state.terminal() {
        return Err("requester does not own an active parent task".to_string());
    }
    let depth = parent.delegation_depth.saturating_add(1);
    let requester_record = state
        .farm()
        .get(requester)
        .cloned()
        .ok_or_else(|| format!("unknown requester: {requester}"))?;
    if depth > requester_record.manifest.a2a.max_delegation_depth {
        return Err("delegation depth limit exceeded".to_string());
    }
    let assignee_record = state
        .farm()
        .get(&input.assignee)
        .cloned()
        .ok_or_else(|| format!("unknown assignee: {}", input.assignee))?;
    let active_tasks = state
        .farm_tasks
        .list()
        .map_err(|err| err.to_string())?
        .into_iter()
        .filter(|task| task.assignee == input.assignee && !task.state.terminal())
        .count();
    if active_tasks >= usize::from(assignee_record.manifest.a2a.max_concurrent_tasks) {
        return Err(format!(
            "agent {} has reached its concurrent task limit",
            input.assignee
        ));
    }
    let now = now_ms().map_err(|err| err.to_string())?;
    let task = FarmTask {
        id: format!("task-{now}-{:08x}", rand::random::<u32>()),
        context_id: parent.context_id,
        parent_task_id: Some(parent_task_id.to_string()),
        requester: requester.to_string(),
        assignee: input.assignee,
        skill: input.skill,
        state: TaskState::Submitted,
        input: input.input,
        output: None,
        artifact_ids: Vec::new(),
        delegation_depth: depth,
        created_at_ms: now,
        updated_at_ms: now,
    };
    state
        .farm_tasks
        .insert(task.clone())
        .map_err(|err| err.to_string())?;
    spawn_farm_task_dispatch(state.clone(), task.clone());
    Ok(task)
}

#[cfg(test)]
mod main_tests {
    use super::*;
    use crate::host_runtime::allowed_tools_for_agent;
    use crate::storage::load_memory_block;
    use crate::test_support::{host_tool_request, personal_assistant_test_state};

    #[tokio::test]
    async fn owner_routine_and_followup_tools_execute_and_non_owner_is_rejected() {
        let (_directory, state) = personal_assistant_test_state();
        let owner_tools = allowed_tools_for_agent(&state, "owner");
        for tool in [
            "routine_create",
            "routine_list",
            "routine_delete",
            "followup_add",
            "followup_list",
            "followup_done",
            "memory_remember",
            "skill_list",
            "skill_load",
            "skill_save",
            "skill_delete",
        ] {
            assert!(owner_tools.iter().any(|allowed| allowed == tool));
        }

        let create = host_tool_request(
            1,
            "routine_create",
            serde_json::json!({
                "id": "weekday-brief",
                "schedule": "0 8 * * 1-5",
                "prompt": "Brief me for the day",
                "description": "Weekday morning brief"
            }),
        );
        let (ok, output) = execute_requested_host_tool(
            &state,
            "owner",
            "test-session",
            &create,
            &owner_tools,
            None,
            None,
        )
        .await;
        assert!(ok, "routine_create failed: {output}");
        assert!(output.contains("weekday-brief"));

        let followup = host_tool_request(
            2,
            "followup_add",
            serde_json::json!({
                "what": "Call mom",
                "who": "owner",
                "due": "2099-01-01T17:00:00"
            }),
        );
        let (ok, output) = execute_requested_host_tool(
            &state,
            "owner",
            "test-session",
            &followup,
            &owner_tools,
            None,
            None,
        )
        .await;
        assert!(ok, "followup_add failed: {output}");
        assert!(output.contains("Call mom"));

        let memory = host_tool_request(
            3,
            "memory_remember",
            serde_json::json!({"text": "Prefers concise bullet replies"}),
        );
        let (ok, output) = execute_requested_host_tool(
            &state,
            "owner",
            "test-session",
            &memory,
            &owner_tools,
            None,
            None,
        )
        .await;
        assert!(ok, "memory_remember failed: {output}");
        assert!(output.contains("remembered"));
        let memory_block = load_memory_block(
            &state,
            "owner",
            "concise bullet replies",
            crate::host_planner::MEMORY_PROMPT_BUDGET_CHARS,
        )
        .expect("load owner memory");
        assert!(memory_block.contains("Prefers concise bullet replies"));

        // Even if a routing bug were to put an owner tool in a contact's
        // allowlist, execution itself verifies the owner identity again.
        let contact = "whatsapp-contact-15551234567";
        let (ok, output) = execute_requested_host_tool(
            &state,
            contact,
            "contact-session",
            &create,
            &owner_tools,
            None,
            None,
        )
        .await;
        assert!(!ok);
        assert!(output.contains("owner personal assistant identity"));
        let contact_tools = allowed_tools_for_agent(&state, contact);
        assert!(!contact_tools.iter().any(|tool| tool == "routine_create"));
        assert!(!contact_tools.iter().any(|tool| tool == "followup_add"));
        assert!(!contact_tools.iter().any(|tool| tool == "memory_remember"));
        assert!(!contact_tools.iter().any(|tool| tool == "skill_list"));
        assert!(!contact_tools.iter().any(|tool| tool == "skill_load"));
        assert!(!contact_tools.iter().any(|tool| tool == "skill_save"));
        assert!(!contact_tools.iter().any(|tool| tool == "skill_delete"));
    }

    #[tokio::test]
    async fn owner_skill_tools_save_load_list_backup_and_delete() {
        let (directory, state) = personal_assistant_test_state();
        let owner_tools = allowed_tools_for_agent(&state, "owner");

        let save = host_tool_request(
            10,
            "skill_save",
            serde_json::json!({
                "name": "expense-reports",
                "description": "how the owner files expenses",
                "body": "first body"
            }),
        );
        let (ok, output) = execute_requested_host_tool(
            &state,
            "owner",
            "test-session",
            &save,
            &owner_tools,
            None,
            None,
        )
        .await;
        assert!(ok, "skill_save failed: {output}");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&output).unwrap()["status"],
            "saved"
        );

        let long_body = format!("{}\n{}", "second body", "x".repeat(9_000));
        let overwrite = host_tool_request(
            11,
            "skill_save",
            serde_json::json!({
                "name": "expense-reports",
                "description": "how the owner files expenses",
                "body": long_body,
            }),
        );
        let (ok, output) = execute_requested_host_tool(
            &state,
            "owner",
            "test-session",
            &overwrite,
            &owner_tools,
            None,
            None,
        )
        .await;
        assert!(ok, "skill overwrite failed: {output}");
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(parsed["status"], "overwritten");
        assert_eq!(parsed["backup_written"], true);
        let backup = directory
            .path()
            .join("users")
            .join("owner")
            .join("skills")
            .join("expense-reports")
            .join("SKILL.md.prev");
        assert!(std::fs::read_to_string(backup)
            .unwrap()
            .contains("first body"));

        let list = host_tool_request(12, "skill_list", serde_json::json!({}));
        let (ok, output) = execute_requested_host_tool(
            &state,
            "owner",
            "test-session",
            &list,
            &owner_tools,
            None,
            None,
        )
        .await;
        assert!(ok, "skill_list failed: {output}");
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert!(parsed["skills"]
            .as_array()
            .unwrap()
            .iter()
            .any(|skill| skill["name"] == "expense-reports"));
        assert!(parsed["skills"]
            .as_array()
            .unwrap()
            .iter()
            .any(|skill| skill["name"] == "daily-planning"));

        let load = host_tool_request(
            13,
            "skill_load",
            serde_json::json!({"name": "expense-reports"}),
        );
        let (ok, output) = execute_requested_host_tool(
            &state,
            "owner",
            "test-session",
            &load,
            &owner_tools,
            None,
            None,
        )
        .await;
        assert!(ok, "skill_load failed: {output}");
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert!(parsed["body"].as_str().unwrap().contains("second body"));
        assert_eq!(parsed["body"].as_str().unwrap().len(), 11 + 1 + 9_000);
        assert!(parsed["guidance"]
            .as_str()
            .unwrap()
            .contains("does not override safety rules"));

        let skill_dir = directory
            .path()
            .join("users")
            .join("owner")
            .join("skills")
            .join("expense-reports");
        std::fs::write(skill_dir.join("template.txt"), "template text").unwrap();
        let load_file = host_tool_request(
            14,
            "skill_load",
            serde_json::json!({"name": "expense-reports", "file": "template.txt"}),
        );
        let (ok, output) = execute_requested_host_tool(
            &state,
            "owner",
            "test-session",
            &load_file,
            &owner_tools,
            None,
            None,
        )
        .await;
        assert!(ok, "skill file load failed: {output}");
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(parsed["file"]["contents"], "template text");

        let delete = host_tool_request(
            15,
            "skill_delete",
            serde_json::json!({"name": "expense-reports"}),
        );
        let (ok, output) = execute_requested_host_tool(
            &state,
            "owner",
            "test-session",
            &delete,
            &owner_tools,
            None,
            None,
        )
        .await;
        assert!(ok, "skill_delete failed: {output}");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&output).unwrap()["status"],
            "deleted"
        );
        let (ok, output) = execute_requested_host_tool(
            &state,
            "owner",
            "test-session",
            &load,
            &owner_tools,
            None,
            None,
        )
        .await;
        assert!(!ok);
        assert!(output.contains("skill not found"));
    }

    #[tokio::test]
    async fn skill_tools_are_unavailable_when_disabled() {
        let (_directory, state) =
            crate::test_support::personal_assistant_test_state_with(|config| {
                config.skills.enabled = false;
            });
        let owner_tools = allowed_tools_for_agent(&state, "owner");
        assert!(!owner_tools.iter().any(|tool| tool.starts_with("skill_")));
        let forced = vec!["skill_list".to_string()];
        let request = host_tool_request(1, "skill_list", serde_json::json!({}));
        let (ok, output) = execute_requested_host_tool(
            &state,
            "owner",
            "test-session",
            &request,
            &forced,
            None,
            None,
        )
        .await;
        assert!(!ok);
        assert!(output.contains("skills are disabled"));
    }

    #[test]
    fn host_plan_response_is_not_truncated_mid_json() {
        let text = "x".repeat(12_000);
        let plan = serde_json::json!({"action": "answer", "text": text}).to_string();
        let (ok, output) = finalize_requested_host_tool_response("host_plan", Ok(plan.clone()));
        assert!(ok);
        assert_eq!(output, plan);
        assert!(serde_json::from_str::<serde_json::Value>(&output).is_ok());

        let (_, shell_output) =
            finalize_requested_host_tool_response("shell", Ok("x".repeat(12_000)));
        assert!(shell_output.chars().count() < 12_000);
    }

    #[tokio::test]
    async fn confirmation_required_actions_inside_routine_turns_still_park() {
        let (_directory, state) = personal_assistant_test_state();
        let owner_tools = allowed_tools_for_agent(&state, "owner");
        // Routines use run_host_turn, which dispatches through this same host
        // tool path. A confirm-classified MCP call must therefore stop before
        // reaching the server even when the invoker is the owner assistant.
        let request = host_tool_request(
            1,
            "mcp_call",
            serde_json::json!({
                "server": "google-workspace",
                "tool": "send_gmail_message",
                "arguments": {"to": "person@example.com", "body": "hello"}
            }),
        );
        let (ok, output) = execute_requested_host_tool(
            &state,
            "owner",
            "routine-turn",
            &request,
            &owner_tools,
            None,
            None,
        )
        .await;
        assert!(ok, "mcp confirmation response failed: {output}");
        let parsed: serde_json::Value = serde_json::from_str(&output).expect("confirmation json");
        assert_eq!(parsed["status"], "confirmation_required");
        assert!(parsed["confirmation_code"].as_str().is_some());
        assert!(parsed["instructions"]
            .as_str()
            .expect("instructions")
            .contains("Do not execute"));
    }
}
