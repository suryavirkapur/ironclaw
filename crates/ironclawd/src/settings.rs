//! Settings the owner can change by asking, applied without a restart.
//!
//! The config file stays the source of truth. A change edits the file in place
//! (comments survive), is validated as a whole, and is then swapped into the
//! running daemon: every loop picks up the new snapshot before its next
//! message or tick. Parts of the config that are wired once at startup are
//! never touched here.

use crate::llm_client::LlmClient;
use crate::private_store::{read_private_json, write_private_json};
use crate::settings_tools::ChatDirectory;
use crate::state::AppState;
use common::config::{same_whatsapp_id, HostConfig};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use toml_edit::{DocumentMut, Item, TableLike};

/// Changes kept for `settings_undo`.
const HISTORY_KEPT: usize = 50;
const MODEL_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);

/// One edit to the config file: `None` removes the key.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub(crate) struct Change {
    pub path: Vec<String>,
    pub value: Option<Json>,
}

impl Change {
    pub fn new(path: &[&str], value: Option<Json>) -> Self {
        Self {
            path: path.iter().map(|part| (*part).to_string()).collect(),
            value,
        }
    }
}

/// A change that was applied, with what the file held before.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub(crate) struct Applied {
    pub path: Vec<String>,
    pub before: Option<Json>,
    pub after: Option<Json>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct HistoryEntry {
    at_ms: u64,
    changes: Vec<Applied>,
}

#[derive(Default, Deserialize, Serialize)]
struct History {
    entries: Vec<HistoryEntry>,
}

#[derive(Clone)]
pub(crate) struct Snapshot {
    pub config: Arc<HostConfig>,
    pub llm: Arc<LlmClient>,
}

pub(crate) struct LiveSettings {
    /// The file behind the running config; `None` makes settings read-only.
    config_path: Option<PathBuf>,
    history_path: PathBuf,
    live: RwLock<Snapshot>,
    editing: tokio::sync::Mutex<()>,
    directory: OnceLock<Arc<dyn ChatDirectory>>,
}

impl LiveSettings {
    pub fn new(config_path: Option<PathBuf>, config: Arc<HostConfig>, llm: Arc<LlmClient>) -> Self {
        let history_path = config
            .storage
            .users_root
            .join("_owner")
            .join("settings-history.json");
        Self {
            config_path,
            history_path,
            live: RwLock::new(Snapshot { config, llm }),
            editing: tokio::sync::Mutex::new(()),
            directory: OnceLock::new(),
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        self.live
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    pub fn config(&self) -> Arc<HostConfig> {
        self.snapshot().config
    }

    /// Called once the WhatsApp account is connected.
    pub fn set_directory(&self, directory: Arc<dyn ChatDirectory>) {
        let _ = self.directory.set(directory);
    }

    pub fn directory(&self) -> Option<&Arc<dyn ChatDirectory>> {
        self.directory.get()
    }

    /// Edit the file and apply the result. `build` sees the config as the file
    /// currently defines it and returns the edits. Nothing is written unless
    /// the whole resulting config is valid.
    pub async fn apply(
        &self,
        state: &AppState,
        build: impl FnOnce(&Json) -> Result<Vec<Change>, String> + Send,
    ) -> Result<Vec<Applied>, String> {
        let _editing = self.editing.lock().await;
        let applied = self.apply_locked(state, build).await?;
        if !applied.is_empty() {
            let mut history: History = read_private_json(&self.history_path)?.unwrap_or_default();
            history.entries.push(HistoryEntry {
                at_ms: crate::storage::now_ms().unwrap_or(0),
                changes: applied.clone(),
            });
            let excess = history.entries.len().saturating_sub(HISTORY_KEPT);
            history.entries.drain(0..excess);
            write_private_json(&self.history_path, &history)?;
        }
        Ok(applied)
    }

    /// What `undo` would put back.
    pub fn last_change(&self) -> Result<Option<Vec<Applied>>, String> {
        let history: History = read_private_json(&self.history_path)?.unwrap_or_default();
        Ok(history.entries.last().map(|entry| entry.changes.clone()))
    }

    /// Put back what the latest remembered change replaced.
    pub async fn undo(&self, state: &AppState) -> Result<Vec<Applied>, String> {
        let _editing = self.editing.lock().await;
        let mut history: History = read_private_json(&self.history_path)?.unwrap_or_default();
        let Some(last) = history.entries.pop() else {
            return Err("there is no settings change to undo".to_string());
        };
        let applied = self
            .apply_locked(state, |_| {
                Ok(last
                    .changes
                    .into_iter()
                    .rev()
                    .map(|change| Change {
                        path: change.path,
                        value: change.before,
                    })
                    .collect())
            })
            .await?;
        write_private_json(&self.history_path, &history)?;
        Ok(applied)
    }

    async fn apply_locked(
        &self,
        state: &AppState,
        build: impl FnOnce(&Json) -> Result<Vec<Change>, String> + Send,
    ) -> Result<Vec<Applied>, String> {
        let path = self
            .config_path
            .as_deref()
            .ok_or("this assistant was started without a config file, so settings are read-only")?;
        let path = path
            .canonicalize()
            .map_err(|err| format!("open config file failed: {err}"))?;
        let original = std::fs::read_to_string(&path)
            .map_err(|err| format!("read config file failed: {err}"))?;
        let parse = |text: &str| {
            crate::host_home::parse_host_config(text, &path).map_err(|err| err.to_string())
        };
        let changes = build(&to_json(&parse(&original)?)?)?;
        let (edited, applied) = edit_document(&original, &changes)?;
        if applied.is_empty() {
            return Ok(applied);
        }

        let current = self.snapshot();
        let next = merge_live(&current.config, parse(&edited)?);
        validate(&next)?;
        keep_owner_access(&current.config, &next)?;
        let llm = if next.llm.model == current.config.llm.model
            && next.llm.vision == current.config.llm.vision
        {
            current.llm
        } else {
            check_model(&next).await?
        };

        replace_file(&path, &edited)?;
        let next = Arc::new(next);
        *self.live.write().unwrap_or_else(|err| err.into_inner()) = Snapshot {
            config: next.clone(),
            llm,
        };
        if next.assistant.mcp != current.config.assistant.mcp {
            state
                .mcp_gateway
                .set_personal_grants(next.assistant.mcp.clone())
                .await;
        }
        let now_ms = crate::routines::now_ms_i64()?;
        crate::routines::sync_config_presets(&state.routine_store, &next, now_ms)?;
        // Names only: values can be personal.
        tracing::info!(
            keys = ?applied.iter().map(|change| change.path.join(".")).collect::<Vec<_>>(),
            "settings changed by the owner"
        );
        Ok(applied)
    }
}

pub(crate) fn to_json(config: &HostConfig) -> Result<Json, String> {
    serde_json::to_value(config).map_err(|err| format!("encode config failed: {err}"))
}

/// The running config with everything that can change live taken from `file`.
/// Startup-only parts (network, storage, credentials, channels) keep
/// their running values even if the file was edited by hand meanwhile.
pub(crate) fn merge_live(running: &HostConfig, file: HostConfig) -> HostConfig {
    let mut next = running.clone();

    let mut assistant = file.assistant;
    assistant.agent = running.assistant.agent.clone();
    next.assistant = assistant;

    let live = file.whatsapp;
    let whatsapp = &mut next.whatsapp;
    whatsapp.allowlist = live.allowlist;
    whatsapp.self_chat_enabled = live.self_chat_enabled;
    whatsapp.owner_numbers = live.owner_numbers;
    whatsapp.home_chat = live.home_chat;
    whatsapp.chats = live.chats;
    whatsapp.burst_window_ms = live.burst_window_ms;
    whatsapp.progress_note_seconds = live.progress_note_seconds;
    whatsapp.groups = live.groups;
    whatsapp.require_mention = live.require_mention;
    whatsapp.group_replies = live.group_replies;
    whatsapp.max_media_bytes = live.max_media_bytes;
    whatsapp.roles = live.roles;
    whatsapp.default_group_role = live.default_group_role;
    whatsapp.default_allowlist_role = live.default_allowlist_role;

    next.llm.model = file.llm.model;
    next.llm.vision = file.llm.vision;
    next.permissions = file.permissions;
    next.computer = file.computer;
    next.memory = file.memory;
    next.skills = file.skills;
    next.traces = file.traces;
    next
}

fn validate(config: &HostConfig) -> Result<(), String> {
    crate::assistant::validate_assistant_config(config)?;
    crate::mcp::validate_assistant_grants(&config.assistant)?;
    let heartbeat = &config.assistant.heartbeat;
    for (key, value) in [
        ("active_from", &heartbeat.active_from),
        ("active_until", &heartbeat.active_until),
    ] {
        if chrono::NaiveTime::parse_from_str(value.trim(), "%H:%M").is_err() {
            return Err(format!(
                "assistant.heartbeat.{key} must be a 24-hour time like 08:00, got {value}"
            ));
        }
    }
    if config.llm.model.trim().is_empty() {
        return Err("llm.model must not be empty".to_string());
    }
    let whatsapp = &config.whatsapp;
    if let Some(home) = whatsapp.home_chat.as_deref() {
        if !whatsapp
            .owner_numbers
            .iter()
            .any(|owner| same_whatsapp_id(owner, home))
        {
            return Err(format!(
                "whatsapp.home_chat {home} must be one of whatsapp.owner_numbers"
            ));
        }
    }
    Ok(())
}

/// Refuse to drop the owner's home chat by accident: that would cut them off
/// from the assistant they are talking to.
fn keep_owner_access(running: &HostConfig, next: &HostConfig) -> Result<(), String> {
    let Some(home) = running.whatsapp.home_number() else {
        return Ok(());
    };
    let owners = &next.whatsapp.owner_numbers;
    if owners.iter().any(|owner| same_whatsapp_id(owner, home)) || next.whatsapp.home_chat.is_some()
    {
        return Ok(());
    }
    Err(format!(
        "{home} is the owner's home chat; set whatsapp.home_chat to another owner number first"
    ))
}

/// A model that cannot answer or call tools would leave the owner with a dead
/// assistant and no way to ask for the old one back, so try it first.
async fn check_model(config: &HostConfig) -> Result<Arc<LlmClient>, String> {
    let model = &config.llm.model;
    let client = LlmClient::new(config.llm.clone())
        .map_err(|err| format!("model {model} cannot be used: {err}"))?;
    let probe_tools = [tools::tool_spec("settings_get")];
    let probe = client.plan_tool_or_answer(
        "Reply with the single word OK.",
        &probe_tools,
        None,
        None,
        None,
    );
    match tokio::time::timeout(MODEL_CHECK_TIMEOUT, probe).await {
        Ok(Ok(_)) => Ok(Arc::new(client)),
        Ok(Err(err)) => Err(format!(
            "kept the old model: a test request to {model} failed: {err}"
        )),
        Err(_) => Err(format!(
            "kept the old model: {model} did not answer a test request within {}s",
            MODEL_CHECK_TIMEOUT.as_secs()
        )),
    }
}

/// Apply `changes` to TOML text. Returns the new text and the changes that
/// made a difference.
fn edit_document(text: &str, changes: &[Change]) -> Result<(String, Vec<Applied>), String> {
    let mut document = text
        .parse::<DocumentMut>()
        .map_err(|err| format!("config file is not valid TOML: {err}"))?;
    let mut applied = Vec::new();
    for change in changes {
        let before = read_path(&document, &change.path)?;
        if before == change.value {
            continue;
        }
        write_path(&mut document, &change.path, change.value.as_ref())?;
        applied.push(Applied {
            path: change.path.clone(),
            before,
            after: change.value.clone(),
        });
    }
    Ok((document.to_string(), applied))
}

fn read_path(document: &DocumentMut, path: &[String]) -> Result<Option<Json>, String> {
    let root = toml::from_str::<toml::Value>(&document.to_string())
        .map_err(|err| format!("config file is not valid TOML: {err}"))?;
    let mut value = &root;
    for part in path {
        // MCP servers are a list of tables; address them by id.
        let next = match value.as_array() {
            Some(items) => items
                .iter()
                .find(|item| item.get("id").and_then(toml::Value::as_str) == Some(part)),
            None => value.get(part),
        };
        match next {
            Some(next) => value = next,
            None => return Ok(None),
        }
    }
    serde_json::to_value(value)
        .map(Some)
        .map_err(|err| format!("read setting failed: {err}"))
}

fn write_path(
    document: &mut DocumentMut,
    path: &[String],
    value: Option<&Json>,
) -> Result<(), String> {
    if let [section, list, id] = path {
        if section == "assistant" && list == "mcp" {
            return write_mcp_server(document, id, value);
        }
    }
    let (last, parents) = path.split_last().ok_or("empty setting name")?;
    let mut table: &mut dyn TableLike = document.as_table_mut();
    let mut inline = false;
    for part in parents {
        if !table.contains_key(part) {
            if value.is_none() {
                return Ok(());
            }
            let fresh = if inline {
                Item::Value(toml_edit::InlineTable::new().into())
            } else {
                Item::Table(toml_edit::Table::new())
            };
            table.insert(part, fresh);
        }
        let item = table
            .get_mut(part)
            .ok_or_else(|| format!("setting {part} is missing"))?;
        inline = item.is_inline_table();
        table = item
            .as_table_like_mut()
            .ok_or_else(|| format!("{part} is not a settings section"))?;
    }
    let Some(value) = value else {
        table.remove(last);
        return Ok(());
    };
    let mut fresh = json_to_toml(value)?;
    match table.get_mut(last) {
        Some(Item::Value(existing)) => {
            // Keeps a trailing comment on the line.
            *fresh.decor_mut() = existing.decor().clone();
            *existing = fresh;
        }
        Some(item) => *item = Item::Value(fresh),
        None => {
            table.insert(last, Item::Value(fresh));
        }
    }
    Ok(())
}

/// Add, update or remove the `[[assistant.mcp]]` table with this id, in place
/// so that comments survive.
fn write_mcp_server(
    document: &mut DocumentMut,
    id: &str,
    value: Option<&Json>,
) -> Result<(), String> {
    let assistant = document
        .entry("assistant")
        .or_insert(Item::Table(toml_edit::Table::new()))
        .as_table_mut()
        .ok_or("assistant is not a settings section")?;
    let item = assistant
        .entry("mcp")
        .or_insert(Item::ArrayOfTables(toml_edit::ArrayOfTables::new()));
    if item.as_array().is_some_and(toml_edit::Array::is_empty) {
        *item = Item::ArrayOfTables(toml_edit::ArrayOfTables::new());
    } else if item.is_value() {
        *item = Item::ArrayOfTables(
            std::mem::take(item)
                .into_array_of_tables()
                .map_err(|_| "assistant.mcp is not a list of servers")?,
        );
    }
    let servers = item
        .as_array_of_tables_mut()
        .ok_or("assistant.mcp is not a list of servers")?;
    let position = servers
        .iter()
        .position(|server| server.get("id").and_then(Item::as_str) == Some(id));
    let Some(fields) = value else {
        if let Some(position) = position {
            servers.remove(position);
        }
        if servers.is_empty() {
            assistant.remove("mcp");
        }
        return Ok(());
    };
    let fields = fields.as_object().ok_or("an MCP server must be a table")?;
    if position.is_none() {
        servers.push(toml_edit::Table::new());
    }
    let index = position.unwrap_or(servers.len() - 1);
    let server = servers.get_mut(index).ok_or("MCP server is missing")?;
    let stale = server
        .iter()
        .map(|(key, _)| key.to_string())
        .filter(|key| !fields.contains_key(key))
        .collect::<Vec<_>>();
    for key in stale {
        server.remove(&key);
    }
    for (key, field) in fields {
        server.insert(key, Item::Value(json_to_toml(field)?));
    }
    Ok(())
}

fn json_to_toml(value: &Json) -> Result<toml_edit::Value, String> {
    Ok(match value {
        Json::Bool(value) => (*value).into(),
        Json::String(value) => value.as_str().into(),
        Json::Number(value) => match value.as_i64() {
            Some(integer) => integer.into(),
            None => value.as_f64().ok_or("number is out of range")?.into(),
        },
        Json::Array(items) => {
            let mut array = toml_edit::Array::new();
            for item in items {
                array.push(json_to_toml(item)?);
            }
            array.into()
        }
        Json::Object(fields) => {
            let mut table = toml_edit::InlineTable::new();
            for (key, field) in fields.iter().filter(|(_, field)| !field.is_null()) {
                table.insert(key, json_to_toml(field)?);
            }
            table.into()
        }
        Json::Null => return Err("a setting cannot be null".to_string()),
    })
}

/// Atomic replace that keeps the file's permissions, so a crash cannot leave
/// a half-written config.
fn replace_file(path: &Path, contents: &str) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let fail = |err: std::io::Error| format!("write config file failed: {err}");
    let permissions = std::fs::metadata(path).map_err(fail)?.permissions();
    let temporary = path.with_extension(format!("toml.tmp-{:016x}", rand::random::<u64>()));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .and_then(|mut file| {
            file.write_all(contents.as_bytes())?;
            file.sync_all()
        })
        .and_then(|()| std::fs::set_permissions(&temporary, permissions))
        .and_then(|()| std::fs::rename(&temporary, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written.map_err(fail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::settings_test_state;
    use serde_json::json;

    #[test]
    fn edits_keep_comments_and_reach_nested_and_inline_tables() {
        let text = r#"# top
[whatsapp]
# who may write
allowlist = [] # none yet
roles = { "+15550000001" = "family" }

[assistant]
timezone = "UTC"
"#;
        let (edited, applied) = edit_document(
            text,
            &[
                Change::new(&["whatsapp", "allowlist"], Some(json!(["+15551234567"]))),
                Change::new(&["whatsapp", "roles", "+15550000002"], Some(json!("guest"))),
                Change::new(
                    &["whatsapp", "chats", "1203@g.us"],
                    Some(json!({"name": "Fam \"A\"", "replies": null})),
                ),
                Change::new(
                    &["assistant", "routines", "morning_brief", "time"],
                    Some(json!("07:15")),
                ),
                Change::new(&["assistant", "timezone"], Some(json!("UTC"))),
                Change::new(&["assistant", "nothing", "here"], None),
            ],
        )
        .expect("edit");
        assert_eq!(applied.len(), 4, "no-op edits are not reported");
        assert!(edited.contains("# who may write\nallowlist = [\"+15551234567\"] # none yet"));
        let parsed: toml::Value = toml::from_str(&edited).expect("still toml");
        assert_eq!(
            parsed["whatsapp"]["chats"]["1203@g.us"]["name"].as_str(),
            Some("Fam \"A\"")
        );
        assert_eq!(
            parsed["whatsapp"]["roles"]["+15550000002"].as_str(),
            Some("guest")
        );
        assert_eq!(
            parsed["assistant"]["routines"]["morning_brief"]["time"].as_str(),
            Some("07:15")
        );
    }

    #[tokio::test]
    async fn changes_go_live_without_restart_and_undo_puts_them_back() {
        let (_dir, mut state, path) = settings_test_state("");
        let original = std::fs::read_to_string(&path).expect("config");
        for time in ["07:15", "06:45"] {
            state
                .settings
                .apply(&state, |_| {
                    Ok(vec![
                        Change::new(
                            &["assistant", "routines", "morning_brief", "enabled"],
                            Some(json!(true)),
                        ),
                        Change::new(
                            &["assistant", "routines", "morning_brief", "time"],
                            Some(json!(time)),
                        ),
                    ])
                })
                .await
                .expect("apply");
        }
        assert!(state.refresh_settings());
        assert!(!state.refresh_settings(), "nothing new the second time");
        let brief = || {
            state
                .settings
                .config()
                .assistant
                .routines
                .morning_brief
                .clone()
        };
        assert_eq!(brief().time, "06:45");
        assert_eq!(state.host_config.assistant.routines.morning_brief, brief());
        assert_eq!(state.routine_store.list().expect("routines").len(), 1);

        state.settings.undo(&state).await.expect("undo");
        assert_eq!(brief().time, "07:15");
        state.settings.undo(&state).await.expect("undo");
        assert!(!brief().enabled);
        assert!(state.routine_store.list().expect("routines").is_empty());
        assert!(state.settings.undo(&state).await.is_err());

        let parse = |text: &str| toml::from_str::<HostConfig>(text).expect("config");
        assert_eq!(
            to_json(&parse(&original)).expect("json"),
            to_json(&parse(&std::fs::read_to_string(&path).expect("config"))).expect("json")
        );
    }

    #[tokio::test]
    async fn invalid_or_rejected_changes_leave_file_and_daemon_untouched() {
        let (_dir, state, path) = settings_test_state("");
        let original = std::fs::read_to_string(&path).expect("config");
        for (key, value) in [
            ("timezone", json!("Mars/Base")),
            ("heartbeat", json!({"active_from": "late"})),
            ("priorities", json!(7)),
        ] {
            state
                .settings
                .apply(&state, |_| {
                    Ok(vec![Change::new(&["assistant", key], Some(value))])
                })
                .await
                .expect_err(key);
        }
        let home = state
            .settings
            .apply(&state, |_| {
                Ok(vec![Change::new(
                    &["whatsapp", "home_chat"],
                    Some(json!("+15559999999")),
                )])
            })
            .await
            .expect_err("home chat must be the owner's");
        assert!(home.contains("owner_numbers"));
        assert_eq!(std::fs::read_to_string(&path).expect("config"), original);
        assert_eq!(state.settings.config().assistant.timezone, "UTC");
        assert!(state.settings.undo(&state).await.is_err());
    }

    #[test]
    fn startup_only_settings_never_change_live() {
        let running = HostConfig::default_for_local(PathBuf::from("users"));
        let mut file = running.clone();
        file.storage.users_root = PathBuf::from("elsewhere");
        file.llm.base_url = "https://example.com".to_string();
        file.whatsapp.session_dir = "other".to_string();
        file.assistant.agent = Some("someone".to_string());
        file.whatsapp.groups = vec!["1@g.us".to_string()];
        let merged = merge_live(&running, file);
        assert_eq!(merged.storage.users_root, running.storage.users_root);
        assert_eq!(merged.llm.base_url, running.llm.base_url);
        assert_eq!(merged.whatsapp.session_dir, running.whatsapp.session_dir);
        assert_eq!(merged.assistant.agent, running.assistant.agent);
        assert_eq!(merged.whatsapp.groups, vec!["1@g.us".to_string()]);
    }
}
