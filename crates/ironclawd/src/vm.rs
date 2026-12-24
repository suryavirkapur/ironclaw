use common::firecracker::{VmConfig, VmInstance, VmManager};
use common::proto::ironclaw::{agent_control, message_envelope, AgentControl, MessageEnvelope};
use farm::{FarmTask, TaskState};
use std::sync::Arc;

use crate::auth_transport::AuthenticatedTransport;
use crate::host_runtime::{
    agent_manifest_toml_for, allowed_tools_for_agent, send_guest_auth_challenge,
};
use crate::host_tools_impl::execute_and_respond_host_tool;
use crate::state::{AppState, IronclawError};
use crate::storage::{brain_ext4_path, now_ms};

pub(crate) struct ScheduledJobRun {
    pub(crate) ok: bool,
    pub(crate) output: String,
    pub(crate) triggered_jobs: Vec<common::proto::ironclaw::JobTrigger>,
}

pub(crate) async fn run_scheduled_job_via_guest(
    transport: &mut dyn common::transport::Transport,
    user_id: &str,
    session_id: &str,
    call_id: u64,
    job_id: &str,
) -> Result<ScheduledJobRun, IronclawError> {
    transport
        .send(MessageEnvelope {
            user_id: user_id.to_string(),
            session_id: session_id.to_string(),
            msg_id: call_id,
            timestamp_ms: now_ms().unwrap_or(0),
            cap_token: String::new(),
            payload: Some(message_envelope::Payload::ToolCallRequest(
                common::proto::ironclaw::ToolCallRequest {
                    call_id,
                    tool: "run_scheduled_job".to_string(),
                    input: job_id.to_string(),
                },
            )),
        })
        .await
        .map_err(|err| IronclawError::new(format!("scheduled job send failed: {err}")))?;

    let mut triggered_jobs = Vec::new();
    loop {
        let message = transport
            .recv()
            .await
            .map_err(|err| IronclawError::new(format!("scheduled job recv failed: {err}")))?;
        let Some(envelope) = message else {
            return Err(IronclawError::new("scheduled job channel closed"));
        };
        match envelope.payload {
            Some(message_envelope::Payload::ToolCallResponse(resp)) if resp.call_id == call_id => {
                return Ok(ScheduledJobRun {
                    ok: resp.ok,
                    output: resp.output,
                    triggered_jobs,
                });
            }
            Some(message_envelope::Payload::JobTrigger(trigger)) => {
                triggered_jobs.push(trigger);
            }
            Some(other) => {
                tracing::warn!("ignored unexpected payload while scheduled job ran: {other:?}");
            }
            None => {}
        }
    }
}

pub(crate) async fn send_agent_control(
    transport: &mut dyn common::transport::Transport,
    user_id: &str,
    session_id: &str,
    msg_id: u64,
    command: agent_control::Command,
    reason: &str,
) -> Result<(), IronclawError> {
    transport
        .send(MessageEnvelope {
            user_id: user_id.to_string(),
            session_id: session_id.to_string(),
            msg_id,
            timestamp_ms: now_ms().unwrap_or(0),
            cap_token: String::new(),
            payload: Some(message_envelope::Payload::AgentControl(AgentControl {
                command: command as i32,
                reason: reason.to_string(),
            })),
        })
        .await
        .map_err(|err| IronclawError::new(format!("agent control send failed: {err}")))
}

pub(crate) async fn handle_guest_job_trigger(
    transport: &mut dyn common::transport::Transport,
    user_id: &str,
    session_id: &str,
    msg_id: &mut u64,
    guest_sleeping: &mut bool,
    trigger: common::proto::ironclaw::JobTrigger,
    source: &str,
) -> Result<String, IronclawError> {
    if *guest_sleeping {
        tracing::debug!(
            "job trigger route source={} user_id={} session_id={} action=wake",
            source,
            user_id,
            session_id
        );
        send_agent_control(
            transport,
            user_id,
            session_id,
            *msg_id,
            agent_control::Command::Wake,
            "scheduled_job",
        )
        .await?;
        *msg_id = msg_id.saturating_add(1);
        *guest_sleeping = false;
    }

    let mut pending_triggers = std::collections::VecDeque::from([trigger]);
    let mut notifications = Vec::new();
    while let Some(trigger) = pending_triggers.pop_front() {
        tracing::debug!(
            "job trigger route source={} user_id={} session_id={} job_id={} guest_sleeping={}",
            source,
            user_id,
            session_id,
            trigger.job_id,
            *guest_sleeping
        );
        let call_id = *msg_id;
        *msg_id = msg_id.saturating_add(1);
        tracing::debug!(
            "job trigger route source={} user_id={} session_id={} action=run_scheduled_job job_id={} call_id={}",
            source,
            user_id,
            session_id,
            trigger.job_id,
            call_id
        );
        let (status_text, notification) = match run_scheduled_job_via_guest(
            transport,
            user_id,
            session_id,
            call_id,
            &trigger.job_id,
        )
        .await
        {
            Ok(run) => {
                pending_triggers.extend(run.triggered_jobs);
                let status = if run.ok { "success" } else { "failed" };
                let output = if run.output.trim().is_empty() && !run.ok {
                    "scheduled job failed".to_string()
                } else {
                    run.output
                };
                (status, output)
            }
            Err(err) => {
                tracing::error!("scheduled job execution failed: {err}");
                ("failed", "scheduled job failed".to_string())
            }
        };

        let status_envelope = MessageEnvelope {
            user_id: user_id.to_string(),
            session_id: session_id.to_string(),
            msg_id: *msg_id,
            timestamp_ms: now_ms().unwrap_or(0),
            cap_token: String::new(),
            payload: Some(message_envelope::Payload::JobStatus(
                common::proto::ironclaw::JobStatus {
                    job_id: trigger.job_id,
                    status: status_text.to_string(),
                },
            )),
        };
        *msg_id = msg_id.saturating_add(1);
        transport
            .send(status_envelope)
            .await
            .map_err(|err| IronclawError::new(format!("job status send failed: {err}")))?;
        tracing::debug!(
            "job trigger route source={} user_id={} session_id={} action=status_sent",
            source,
            user_id,
            session_id
        );
        if !notification.trim().is_empty() {
            notifications.push(notification);
        }
    }
    Ok(notifications.join("\n\n"))
}

pub(crate) async fn start_vm_pair(
    state: &AppState,
    user_id: &str,
    runtime_id: &str,
) -> Result<(VmInstance, Option<common::transport::LocalTransport>), IronclawError> {
    let vm_running = state
        .vm_manager
        .is_vm_running(runtime_id)
        .await
        .map_err(|err| IronclawError::new(err.to_string()))?;
    tracing::debug!(
        "channel route runtime_id={} event=vm_lookup running={}",
        runtime_id,
        vm_running
    );
    let brain_path = brain_ext4_path(&state.host_config.storage.users_root, runtime_id)?;
    let allowed_domains = state.host_config.security.network.allowed_domains.clone();
    let config = VmConfig {
        user_id: runtime_id.to_string(),
        brain_path,
        allowed_domains,
    };
    if state.local_guest {
        if let Some(manager) = &state.stub_vm_manager {
            let (instance, guest) = manager
                .start_vm_with_guest(config)
                .map_err(|err| IronclawError::new(err.to_string()))?;
            tracing::debug!(
                "channel route user_id={} runtime_id={} event=vm_spawned mode=local_guest",
                user_id,
                runtime_id
            );
            return Ok((instance, Some(guest)));
        }
    }
    let instance = state
        .vm_manager
        .start_vm(config)
        .await
        .map_err(|err| IronclawError::new(err.to_string()))?;
    tracing::debug!(
        "channel route user_id={} runtime_id={} event=vm_spawned mode=sandbox",
        user_id,
        runtime_id
    );
    Ok((instance, None))
}

pub(crate) fn spawn_farm_task_dispatch(state: AppState, task: FarmTask) {
    tokio::spawn(async move {
        if let Err(error) = dispatch_farm_task(&state, &task).await {
            tracing::error!(task_id = %task.id, assignee = %task.assignee, "A2A task failed: {error}");
            let current = state.farm_tasks.get(&task.id).ok().flatten();
            if current.is_some_and(|current| !current.state.terminal()) {
                let _ = state.farm_tasks.transition(
                    &task.id,
                    TaskState::Failed,
                    Some(serde_json::json!({"error": error.to_string()})),
                    now_ms().unwrap_or(task.updated_at_ms),
                );
            }
        }
        crate::traces::finish_task(&state, &task.id);
    });
}

pub(crate) struct FarmVmStopGuard {
    manager: Arc<dyn VmManager>,
    agent_id: Option<String>,
}

impl FarmVmStopGuard {
    fn new(manager: Arc<dyn VmManager>, agent_id: String) -> Self {
        Self {
            manager,
            agent_id: Some(agent_id),
        }
    }

    async fn stop(mut self) {
        if let Some(agent_id) = self.agent_id.take() {
            let _ = self.manager.stop_vm(&agent_id).await;
        }
    }
}

impl Drop for FarmVmStopGuard {
    fn drop(&mut self) {
        let Some(agent_id) = self.agent_id.take() else {
            return;
        };
        let manager = self.manager.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = manager.stop_vm(&agent_id).await;
            });
        }
    }
}

pub(crate) async fn dispatch_farm_task(
    state: &AppState,
    task: &FarmTask,
) -> Result<(), IronclawError> {
    let agent_lock = {
        let mut locks = state.farm_agent_locks.lock().await;
        locks
            .entry(task.assignee.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    };
    let _agent_guard = agent_lock.lock().await;
    if state
        .vm_manager
        .is_vm_running(&task.assignee)
        .await
        .map_err(|err| IronclawError::new(err.to_string()))?
    {
        return Err(IronclawError::new(format!(
            "agent {} VM transport is already owned by another session",
            task.assignee
        )));
    }

    let (vm_instance, guest_transport) =
        start_vm_pair(state, &task.assignee, &task.assignee).await?;
    let vm_guard = FarmVmStopGuard::new(state.vm_manager.clone(), task.assignee.clone());
    let mut transport = vm_instance.transport;
    if state.local_guest {
        if let Some(guest_transport) = guest_transport {
            let brain_root = state
                .host_config
                .storage
                .users_root
                .join(&task.assignee)
                .join("guest");
            let guest_config_path = (*state.guest_config_path).clone();
            std::fs::create_dir_all(&brain_root)
                .map_err(|err| IronclawError::new(format!("create brain root failed: {err}")))?;
            tokio::spawn(async move {
                if let Err(err) = irowclaw::runtime::run_with_transport_in_brain_root(
                    guest_transport,
                    guest_config_path,
                    brain_root,
                )
                .await
                {
                    tracing::error!("farm guest runtime failed: {err}");
                }
            });
        }
    }

    let allowed_tools = allowed_tools_for_agent(state, &task.assignee);
    let cap_token = {
        use rand::Rng;
        let mut bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut bytes);
        hex::encode(bytes)
    };
    send_guest_auth_challenge(
        &mut transport,
        &task.assignee,
        &task.context_id,
        &cap_token,
        &allowed_tools,
        state.execution_mode,
        agent_manifest_toml_for(state, &task.assignee),
    )
    .await?;
    let mut transport: Box<dyn common::transport::Transport> =
        Box::new(AuthenticatedTransport::new(transport, cap_token));
    transport
        .send(MessageEnvelope {
            user_id: task.assignee.clone(),
            session_id: task.context_id.clone(),
            msg_id: task.created_at_ms,
            timestamp_ms: now_ms().unwrap_or(task.created_at_ms),
            cap_token: String::new(),
            payload: Some(message_envelope::Payload::AgentTaskRequest(
                common::proto::ironclaw::AgentTaskRequest {
                    task_id: task.id.clone(),
                    context_id: task.context_id.clone(),
                    parent_task_id: task.parent_task_id.clone().unwrap_or_default(),
                    requester: task.requester.clone(),
                    skill: task.skill.clone(),
                    input_json: serde_json::to_string(&task.input)
                        .map_err(|err| IronclawError::new(err.to_string()))?,
                    delegation_depth: u32::from(task.delegation_depth),
                },
            )),
        })
        .await
        .map_err(|err| IronclawError::new(format!("A2A task send failed: {err}")))?;

    let run = async {
        let mut persisted_artifact_ids = Vec::new();
        loop {
            let envelope = transport
                .recv()
                .await
                .map_err(|err| IronclawError::new(format!("A2A task receive failed: {err}")))?
                .ok_or_else(|| IronclawError::new("A2A agent transport closed"))?;
            match envelope.payload.clone() {
                Some(message_envelope::Payload::ToolCallRequest(request)) => {
                    execute_and_respond_host_tool(
                        transport.as_mut(),
                        state,
                        &task.assignee,
                        &task.context_id,
                        &envelope,
                        &request,
                        &allowed_tools,
                        None,
                        Some(&task.id),
                    )
                    .await?;
                }
                Some(message_envelope::Payload::Artifact(artifact)) => {
                    let record = state
                        .farm_artifacts
                        .put(
                            &task.id,
                            &task.assignee,
                            &artifact.filename,
                            &artifact.mime_type,
                            &artifact.caption,
                            &artifact.data,
                            now_ms().unwrap_or(task.updated_at_ms),
                        )
                        .map_err(|err| {
                            IronclawError::new(format!("persist A2A artifact failed: {err}"))
                        })?;
                    if !persisted_artifact_ids.contains(&record.id) {
                        persisted_artifact_ids.push(record.id);
                    }
                }
                Some(message_envelope::Payload::AgentTaskUpdate(update)) => {
                    let next = match update.state.as_str() {
                        "working" => TaskState::Working,
                        "input_required" => TaskState::InputRequired,
                        "completed" => TaskState::Completed,
                        "failed" => TaskState::Failed,
                        "canceled" => TaskState::Canceled,
                        "rejected" => TaskState::Rejected,
                        other => {
                            return Err(IronclawError::new(format!(
                                "invalid A2A task state: {other}"
                            )))
                        }
                    };
                    let mut output = if update.output_json.trim().is_empty() {
                        None
                    } else {
                        Some(serde_json::from_str(&update.output_json).map_err(|err| {
                            IronclawError::new(format!("A2A output JSON failed: {err}"))
                        })?)
                    };
                    if next == TaskState::Failed && !update.error.trim().is_empty() {
                        output = Some(serde_json::json!({"error": update.error}));
                    }
                    let artifact_ids = if persisted_artifact_ids.is_empty() {
                        update.artifact_ids
                    } else {
                        persisted_artifact_ids.clone()
                    };
                    state
                        .farm_tasks
                        .transition_with_artifacts(
                            &task.id,
                            next,
                            output,
                            Some(artifact_ids),
                            now_ms().unwrap_or(task.updated_at_ms),
                        )
                        .map_err(|err| IronclawError::new(err.to_string()))?;
                    if next.terminal() {
                        return Ok(());
                    }
                }
                Some(message_envelope::Payload::JobTrigger(_)) => {
                    tracing::debug!(agent_id = %task.assignee, "deferred scheduled job during A2A task");
                }
                _ => {}
            }
        }
    };
    // Engineering workflows can contain several sequential child tasks plus local
    // implementation and verification. Keep the watchdog finite, but large enough
    // for a real team delivery rather than a single chat turn.
    let result = tokio::time::timeout(std::time::Duration::from_secs(1_800), run)
        .await
        .map_err(|_| IronclawError::new("A2A task timed out"))?;
    vm_guard.stop().await;
    result
}

#[cfg(test)]
mod main_tests {
    use super::*;
    use common::transport::{LocalTransport, Transport};

    #[tokio::test]
    async fn cron_job_trigger_wakes_agent_and_reports_status() {
        let (host, mut guest) = LocalTransport::pair(16);
        let mut host_box: Box<dyn Transport> = Box::new(host);
        let guest_task = tokio::spawn(async move {
            // host should wake sleeping agent before scheduling the job
            let wake = guest
                .recv()
                .await
                .expect("wake recv")
                .expect("wake envelope");
            assert!(matches!(
                wake.payload,
                Some(message_envelope::Payload::AgentControl(_))
            ));
            // host requests scheduled job execution
            let run = guest.recv().await.expect("run recv").expect("run envelope");
            let call_id = match run.payload {
                Some(message_envelope::Payload::ToolCallRequest(req)) => {
                    assert_eq!(req.tool, "run_scheduled_job".to_string());
                    assert_eq!(req.input, "cron-test".to_string());
                    req.call_id
                }
                _ => panic!("expected run_scheduled_job call"),
            };
            guest
                .send(MessageEnvelope {
                    user_id: "owner".to_string(),
                    session_id: "session".to_string(),
                    msg_id: 77,
                    timestamp_ms: 1,
                    cap_token: String::new(),
                    payload: Some(message_envelope::Payload::ToolCallResponse(
                        common::proto::ironclaw::ToolCallResponse {
                            call_id,
                            ok: true,
                            output: "ok".to_string(),
                        },
                    )),
                })
                .await
                .expect("send tool response");
            let status = guest
                .recv()
                .await
                .expect("status recv")
                .expect("status envelope");
            match status.payload {
                Some(message_envelope::Payload::JobStatus(job)) => {
                    assert_eq!(job.job_id, "cron-test".to_string());
                    assert_eq!(job.status, "success".to_string());
                }
                _ => panic!("expected job status"),
            }
        });

        let mut msg_id = 2u64;
        let mut guest_sleeping = true;
        let notification = handle_guest_job_trigger(
            host_box.as_mut(),
            "owner",
            "session",
            &mut msg_id,
            &mut guest_sleeping,
            common::proto::ironclaw::JobTrigger {
                job_id: "cron-test".to_string(),
            },
            "test",
        )
        .await
        .expect("handle job trigger");
        assert_eq!(notification, "ok");
        assert!(!guest_sleeping);
        assert_eq!(msg_id, 5);
        guest_task.await.expect("guest task");
    }

    #[tokio::test]
    async fn simultaneous_job_triggers_are_executed_sequentially() {
        let (host, mut guest) = LocalTransport::pair(16);
        let mut host_box: Box<dyn Transport> = Box::new(host);
        let guest_task = tokio::spawn(async move {
            let run_one = guest.recv().await.expect("run one recv").expect("run one");
            let call_one = match run_one.payload {
                Some(message_envelope::Payload::ToolCallRequest(req)) => {
                    assert_eq!(req.input, "job-one");
                    req.call_id
                }
                other => panic!("expected first job request, got {other:?}"),
            };
            guest
                .send(MessageEnvelope {
                    user_id: "scheduler".to_string(),
                    session_id: "scheduler".to_string(),
                    msg_id: 0,
                    timestamp_ms: 1,
                    cap_token: String::new(),
                    payload: Some(message_envelope::Payload::JobTrigger(
                        common::proto::ironclaw::JobTrigger {
                            job_id: "job-two".to_string(),
                        },
                    )),
                })
                .await
                .expect("send second trigger");
            guest
                .send(MessageEnvelope {
                    user_id: "owner".to_string(),
                    session_id: "session".to_string(),
                    msg_id: 2,
                    timestamp_ms: 2,
                    cap_token: String::new(),
                    payload: Some(message_envelope::Payload::ToolCallResponse(
                        common::proto::ironclaw::ToolCallResponse {
                            call_id: call_one,
                            ok: true,
                            output: "one".to_string(),
                        },
                    )),
                })
                .await
                .expect("send first response");
            let status_one = guest
                .recv()
                .await
                .expect("status one recv")
                .expect("status one");
            match status_one.payload {
                Some(message_envelope::Payload::JobStatus(status)) => {
                    assert_eq!(status.job_id, "job-one");
                    assert_eq!(status.status, "success");
                }
                other => panic!("expected first job status, got {other:?}"),
            }
            let run_two = guest.recv().await.expect("run two recv").expect("run two");
            let call_two = match run_two.payload {
                Some(message_envelope::Payload::ToolCallRequest(req)) => {
                    assert_eq!(req.input, "job-two");
                    req.call_id
                }
                other => panic!("expected second job request, got {other:?}"),
            };
            guest
                .send(MessageEnvelope {
                    user_id: "owner".to_string(),
                    session_id: "session".to_string(),
                    msg_id: 3,
                    timestamp_ms: 3,
                    cap_token: String::new(),
                    payload: Some(message_envelope::Payload::ToolCallResponse(
                        common::proto::ironclaw::ToolCallResponse {
                            call_id: call_two,
                            ok: false,
                            output: "two failed".to_string(),
                        },
                    )),
                })
                .await
                .expect("send second response");
            let status_two = guest
                .recv()
                .await
                .expect("status two recv")
                .expect("status two");
            match status_two.payload {
                Some(message_envelope::Payload::JobStatus(status)) => {
                    assert_eq!(status.job_id, "job-two");
                    assert_eq!(status.status, "failed");
                }
                other => panic!("expected second job status, got {other:?}"),
            }
        });

        let mut msg_id = 1u64;
        let mut guest_sleeping = false;
        let notification = handle_guest_job_trigger(
            host_box.as_mut(),
            "owner",
            "session",
            &mut msg_id,
            &mut guest_sleeping,
            common::proto::ironclaw::JobTrigger {
                job_id: "job-one".to_string(),
            },
            "test",
        )
        .await
        .expect("handle job triggers");
        assert_eq!(notification, "one\n\ntwo failed");
        guest_task.await.expect("guest task");
    }
}
