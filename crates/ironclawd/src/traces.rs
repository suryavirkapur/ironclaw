//! Finished agent turns saved as training examples for later, narrower models.
//!
//! One JSON object per line in
//! `<users_root>/_farm/traces/<agent_id>/trajectories.jsonl`. `messages` is in
//! OpenAI chat fine-tuning format, so the file converts with a one-line `jq`.
//! The files hold whatever the agent saw, so they stay on this computer,
//! readable only by its owner, and personal chats are recorded only on request.

use crate::llm_client::ConversationMessage;
use crate::state::AppState;
use crate::storage::{brain_ext4_path, now_ms};
use common::agent::ToolObservation;
use serde_json::{json, Value as Json};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const MAX_FIELD_CHARS: usize = 16_384;

pub(crate) struct TraceStore {
    root: PathBuf,
    /// The latest state of each running task, by task id. A task is written
    /// once, when it ends, because only then is its outcome known.
    running: Mutex<HashMap<String, Json>>,
    /// Keeps lines whole when agents finish at the same time.
    writing: Mutex<()>,
}

/// One turn so far: what the model saw, did and answered.
pub(crate) struct Turn<'a> {
    pub agent_id: &'a str,
    /// Set when the turn is delegated work, not a chat.
    pub task_id: Option<&'a str>,
    pub started_ms: u64,
    /// `llm`, or what answered instead of the model.
    pub planner: &'a str,
    pub system: &'a str,
    pub history: Option<&'a [ConversationMessage]>,
    pub user: &'a str,
    pub steps: &'a [ToolObservation],
    /// `None` while the agent is still working.
    pub result: Option<Result<&'a str, &'a str>>,
}

impl TraceStore {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            running: Mutex::default(),
            writing: Mutex::new(()),
        }
    }

    fn append(&self, agent_id: &str, line: &Json) -> Result<(), String> {
        let _writing = self.writing.lock().unwrap_or_else(|err| err.into_inner());
        append_private(
            &self.root.join(agent_id).join("trajectories.jsonl"),
            format!("{line}\n").as_bytes(),
        )
        .map_err(|err| err.to_string())
    }
}

fn append_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut dir = std::fs::DirBuilder::new();
    dir.recursive(true);
    let mut file = std::fs::OpenOptions::new();
    file.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        dir.mode(0o700);
        file.mode(0o600);
    }
    if let Some(parent) = path.parent() {
        dir.create(parent)?;
    }
    file.open(path)?.write_all(bytes)
}

/// Record a turn if that is switched on. Never fails the turn itself.
pub(crate) fn record(state: &AppState, turn: &Turn<'_>) {
    let wanted = &state.host_config.traces;
    match turn.task_id {
        Some(task_id) if wanted.tasks => {
            state
                .traces
                .running
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .insert(task_id.to_string(), trajectory(state, turn));
        }
        None if wanted.chats && turn.result.is_some() => {
            save(state, turn.agent_id, &trajectory(state, turn));
        }
        _ => {}
    }
}

/// Write down a task's work now that it is over.
pub(crate) fn finish_task(state: &AppState, task_id: &str) {
    let recorded = state
        .traces
        .running
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .remove(task_id);
    let Some(mut recorded) = recorded else {
        return;
    };
    if let Ok(Some(task)) = state.farm_tasks.get(task_id) {
        recorded["outcome"] = json!(task.state);
        save(state, &task.assignee, &recorded);
    }
}

fn save(state: &AppState, agent_id: &str, trajectory: &Json) {
    // Same rule as every other per-agent directory.
    let saved = brain_ext4_path(&state.host_config.storage.users_root, agent_id)
        .map_err(|err| err.to_string())
        .and_then(|_| state.traces.append(agent_id, trajectory));
    if let Err(err) = saved {
        tracing::warn!(agent_id = %agent_id, "turn could not be saved for training: {err}");
    }
}

fn trajectory(state: &AppState, turn: &Turn<'_>) -> Json {
    let role = state
        .farm()
        .get(turn.agent_id)
        .map(|record| record.manifest.role.clone());
    let task = turn
        .task_id
        .and_then(|id| state.farm_tasks.get(id).ok().flatten());
    json!({
        "version": 1,
        "agent": turn.agent_id,
        "role": role,
        "task": turn.task_id,
        "skill": task.map(|task| task.skill),
        "model": state.host_config.llm.model,
        "planner": turn.planner,
        "started_ms": turn.started_ms,
        "finished_ms": now_ms().unwrap_or(turn.started_ms),
        "outcome": match turn.result {
            None => "working",
            Some(Ok(_)) => "completed",
            Some(Err(_)) => "failed",
        },
        "error": turn.result.and_then(Result::err).map(clean),
        "failed_steps": turn.steps.iter().filter(|step| !step.ok).count(),
        "messages": messages(turn),
    })
}

fn messages(turn: &Turn<'_>) -> Vec<Json> {
    let mut messages = vec![json!({"role": "system", "content": clean(turn.system)})];
    messages.extend(
        turn.history
            .unwrap_or_default()
            .iter()
            .map(|message| json!({"role": message.role, "content": clean(&message.text)})),
    );
    messages.push(json!({"role": "user", "content": clean(turn.user)}));
    for (index, step) in turn.steps.iter().enumerate() {
        let id = format!("call_{index}");
        messages.push(json!({
            "role": "assistant",
            "tool_calls": [{
                "id": id,
                "type": "function",
                "function": {"name": step.tool, "arguments": clean(&step.input)},
            }],
        }));
        messages.push(json!({
            "role": "tool",
            "tool_call_id": id,
            "content": clean(&step.output),
        }));
    }
    if let Some(Ok(answer)) = turn.result {
        messages.push(json!({"role": "assistant", "content": clean(answer)}));
    }
    messages
}

/// Long fields are cut and access keys blanked out; everything else is kept
/// exactly, line breaks included.
fn clean(text: &str) -> String {
    let mut cleaned = String::with_capacity(text.len().min(MAX_FIELD_CHARS));
    let mut word = String::new();
    let mut after_bearer = false;
    let mut chars = text.chars();
    for character in chars.by_ref().take(MAX_FIELD_CHARS) {
        if character.is_alphanumeric() || matches!(character, '-' | '_' | '.' | '+' | '/' | '~') {
            word.push(character);
            continue;
        }
        push_word(&mut cleaned, &mut word, &mut after_bearer);
        cleaned.push(character);
    }
    push_word(&mut cleaned, &mut word, &mut after_bearer);
    if chars.next().is_some() {
        cleaned.push_str("…[cut]");
    }
    cleaned
}

fn push_word(cleaned: &mut String, word: &mut String, after_bearer: &mut bool) {
    if word.is_empty() {
        return;
    }
    let key_prefix = [
        "sk-",
        "rk-",
        "ghp_",
        "gho_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "ya29.",
        "AKIA",
        "AIza",
    ]
    .iter()
    .any(|prefix| word.starts_with(prefix));
    if word.len() >= 16 && (key_prefix || *after_bearer) {
        cleaned.push_str("[redacted]");
    } else {
        cleaned.push_str(word);
    }
    *after_bearer = word.eq_ignore_ascii_case("bearer");
    word.clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::personal_assistant_test_state_with;

    fn read(state: &AppState, agent: &str) -> Vec<Json> {
        let path = state.traces.root.join(agent).join("trajectories.jsonl");
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).expect("json line"))
            .collect()
    }

    fn turn<'a>(steps: &'a [ToolObservation], task_id: Option<&'a str>) -> Turn<'a> {
        Turn {
            agent_id: "owner",
            task_id,
            started_ms: 1,
            planner: "llm",
            system: "You are Nora.",
            history: None,
            user: "Run the tests",
            steps,
            result: Some(Ok("All green.")),
        }
    }

    fn task(id: &str) -> farm::FarmTask {
        farm::FarmTask {
            id: id.to_string(),
            context_id: "context".to_string(),
            parent_task_id: None,
            requester: "lead".to_string(),
            assignee: "owner".to_string(),
            skill: "test_it".to_string(),
            state: farm::TaskState::Submitted,
            input: json!({}),
            output: None,
            artifact_ids: Vec::new(),
            delegation_depth: 0,
            created_at_ms: 1,
            updated_at_ms: 1,
        }
    }

    #[test]
    fn a_task_becomes_one_private_fine_tuning_example() {
        let (_dir, state) = personal_assistant_test_state_with(|_| {});
        let mut task = task("task-1");
        state.farm_tasks.insert(task.clone()).expect("task");
        let steps = [ToolObservation {
            iteration: 1,
            tool: "bash".to_string(),
            input: "{\"command\":\"cargo test\"}".to_string(),
            ok: true,
            output: "line one\n  line two".to_string(),
            ..Default::default()
        }];
        record(&state, &turn(&[], Some("task-1")));
        record(&state, &turn(&steps, Some("task-1")));
        assert!(read(&state, "owner").is_empty(), "still working");
        for next in [farm::TaskState::Working, farm::TaskState::Failed] {
            task = state
                .farm_tasks
                .transition(&task.id, next, None, 2)
                .expect("transition");
        }
        finish_task(&state, "task-1");
        finish_task(&state, "task-1");
        let saved = read(&state, "owner");
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0]["outcome"], "failed", "the task decides");
        assert_eq!(saved[0]["skill"], "test_it");
        let messages = saved[0]["messages"].as_array().expect("messages");
        let roles = messages.iter().map(|m| m["role"].as_str().expect("role"));
        assert_eq!(
            roles.collect::<Vec<_>>(),
            ["system", "user", "assistant", "tool", "assistant"]
        );
        assert_eq!(
            messages[2]["tool_calls"][0]["id"],
            messages[3]["tool_call_id"]
        );
        assert_eq!(messages[3]["content"], "line one\n  line two");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = state.traces.root.join("owner");
            for (path, mode) in [(dir.join("trajectories.jsonl"), 0o600), (dir, 0o700)] {
                let found = std::fs::metadata(&path).expect("meta").permissions().mode();
                assert_eq!(found & 0o777, mode, "{}", path.display());
            }
        }
    }

    #[test]
    fn chats_are_recorded_only_when_switched_on() {
        let (_dir, state) = personal_assistant_test_state_with(|_| {});
        record(&state, &turn(&[], None));
        assert!(read(&state, "owner").is_empty());
        let (_dir, state) = personal_assistant_test_state_with(|config| {
            config.traces.chats = true;
            config.traces.tasks = false;
        });
        record(&state, &turn(&[], None));
        state.farm_tasks.insert(task("task-1")).expect("task");
        record(&state, &turn(&[], Some("task-1")));
        finish_task(&state, "task-1");
        let saved = read(&state, "owner");
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0]["outcome"], "completed");
    }

    #[test]
    fn keys_are_blanked_and_other_text_survives() {
        assert_eq!(
            clean(
                "{\"key\":\"sk-proj-abcdefghijklmnop\"}\nAuthorization: Bearer abcdefghijklmnop1"
            ),
            "{\"key\":\"[redacted]\"}\nAuthorization: Bearer [redacted]"
        );
        let ordinary = "task-1234567890abcdef é🙂 the bearer of news\n\tindented";
        assert_eq!(clean(ordinary), ordinary);
        assert!(clean(&"🙂".repeat(MAX_FIELD_CHARS + 1)).ends_with("[cut]"));
    }
}
