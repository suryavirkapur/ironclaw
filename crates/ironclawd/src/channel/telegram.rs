use super::{channel_transcript_path, Channel, IncomingMessage, ReplyReference, Session};
use crate::host_runtime::create_channel_farm_task;
use crate::state::{AppState, IronclawError};
use crate::storage::{now_ms, validate_inbound_upload, MAX_INBOUND_FILE_BYTES};
use common::proto::ironclaw::{Artifact, UploadedFile};
use serde::{Deserialize, Serialize};
use std::cmp::min;
use std::collections::VecDeque;
use std::path::{Path as StdPath, PathBuf};
use tokio::sync::mpsc;

const TELEGRAM_CHUNK_MAX_CHARS: usize = 4096;

pub(crate) fn should_enable_telegram(config: &common::config::HostConfig) -> bool {
    if std::env::args().any(|arg| arg == "--telegram") {
        return true;
    }
    config.telegram.enabled
}

#[derive(Clone)]
pub(crate) struct TelegramSettings {
    bot_token: String,
    owner_chat_id: i64,
    poll_timeout_seconds: u64,
    offset_file: PathBuf,
}

impl TelegramSettings {
    pub(crate) fn from_config(config: &common::config::HostConfig) -> Result<Self, IronclawError> {
        let bot_token = std::env::var("TELEGRAM_BOT_TOKEN")
            .ok()
            .or_else(|| config.telegram.bot_token.clone())
            .ok_or_else(|| IronclawError::new("telegram enabled but bot token is missing"))?;
        let owner_chat_id = std::env::var("OWNER_TELEGRAM_CHAT_ID")
            .ok()
            .and_then(|value| value.parse::<i64>().ok())
            .or(config.telegram.owner_chat_id)
            .ok_or_else(|| {
                IronclawError::new("telegram enabled but owner telegram chat id is missing")
            })?;
        let poll_timeout_seconds = if config.telegram.poll_timeout_seconds == 0 {
            30
        } else {
            config.telegram.poll_timeout_seconds
        };
        Ok(Self {
            bot_token,
            owner_chat_id,
            poll_timeout_seconds,
            offset_file: PathBuf::from("data/telegram.offset"),
        })
    }
}

#[derive(Clone)]
struct TelegramClient {
    bot_token: String,
    client: reqwest::Client,
}

#[derive(Deserialize)]
pub(crate) struct TelegramApiResponse<T> {
    pub(crate) ok: bool,
    pub(crate) result: T,
}

#[derive(Clone, Deserialize)]
pub(crate) struct TelegramUpdate {
    pub(crate) update_id: i64,
    pub(crate) message: Option<TelegramMessage>,
}

#[derive(Clone, Deserialize)]
pub(crate) struct TelegramMessage {
    pub(crate) text: Option<String>,
    pub(crate) caption: Option<String>,
    pub(crate) document: Option<TelegramDocument>,
    pub(crate) date: Option<i64>,
    pub(crate) chat: TelegramChat,
}

#[derive(Clone, Deserialize)]
pub(crate) struct TelegramDocument {
    pub(crate) file_id: String,
    pub(crate) file_name: Option<String>,
    pub(crate) mime_type: Option<String>,
    pub(crate) file_size: Option<u64>,
}

#[derive(Clone, Deserialize)]
pub(crate) struct TelegramChat {
    pub(crate) id: i64,
}

#[derive(Deserialize)]
struct TelegramFile {
    file_path: Option<String>,
}

#[derive(Serialize)]
struct TelegramGetUpdatesRequest<'a> {
    offset: i64,
    timeout: u64,
    allowed_updates: &'a [&'a str],
}

#[derive(Serialize)]
pub(crate) struct TelegramSendMessageRequest<'a> {
    pub(crate) chat_id: i64,
    pub(crate) text: &'a str,
    pub(crate) parse_mode: &'static str,
}

impl TelegramClient {
    fn new(bot_token: String) -> Self {
        Self {
            bot_token,
            client: reqwest::Client::new(),
        }
    }

    async fn get_updates(
        &self,
        offset: i64,
        timeout: u64,
    ) -> Result<Vec<TelegramUpdate>, IronclawError> {
        let request = TelegramGetUpdatesRequest {
            offset,
            timeout,
            allowed_updates: &["message"],
        };
        let response = self
            .client
            .post(self.url("getUpdates"))
            .json(&request)
            .send()
            .await
            .map_err(|err| {
                IronclawError::new(format!("telegram getupdates request failed: {err}"))
            })?;
        let response = response
            .error_for_status()
            .map_err(|err| IronclawError::new(format!("telegram getupdates failed: {err}")))?;
        let body: TelegramApiResponse<Vec<TelegramUpdate>> =
            response.json().await.map_err(|err| {
                IronclawError::new(format!("telegram getupdates decode failed: {err}"))
            })?;
        if !body.ok {
            return Err(IronclawError::new("telegram getupdates returned not ok"));
        }
        Ok(body.result)
    }

    async fn download_document(
        &self,
        document: &TelegramDocument,
        prompt: &str,
    ) -> Result<UploadedFile, IronclawError> {
        if document
            .file_size
            .is_some_and(|size| size > MAX_INBOUND_FILE_BYTES as u64)
        {
            return Err(IronclawError::new(format!(
                "file exceeds {} byte upload limit",
                MAX_INBOUND_FILE_BYTES
            )));
        }
        let response = self
            .client
            .post(self.url("getFile"))
            .json(&serde_json::json!({"file_id": document.file_id}))
            .send()
            .await
            .map_err(|err| IronclawError::new(format!("telegram getfile request failed: {err}")))?
            .error_for_status()
            .map_err(|err| IronclawError::new(format!("telegram getfile failed: {err}")))?;
        let body: TelegramApiResponse<TelegramFile> = response
            .json()
            .await
            .map_err(|err| IronclawError::new(format!("telegram getfile decode failed: {err}")))?;
        if !body.ok {
            return Err(IronclawError::new("telegram getfile returned not ok"));
        }
        let file_path = body
            .result
            .file_path
            .ok_or_else(|| IronclawError::new("telegram getfile omitted file path"))?;
        let response = self
            .client
            .get(format!(
                "https://api.telegram.org/file/bot{}/{}",
                self.bot_token, file_path
            ))
            .send()
            .await
            .map_err(|err| IronclawError::new(format!("telegram file download failed: {err}")))?
            .error_for_status()
            .map_err(|err| IronclawError::new(format!("telegram file download failed: {err}")))?;
        if response
            .content_length()
            .is_some_and(|size| size > MAX_INBOUND_FILE_BYTES as u64)
        {
            return Err(IronclawError::new(format!(
                "file exceeds {} byte upload limit",
                MAX_INBOUND_FILE_BYTES
            )));
        }
        let data = response
            .bytes()
            .await
            .map_err(|err| IronclawError::new(format!("telegram file read failed: {err}")))?
            .to_vec();
        let filename = document
            .file_name
            .as_deref()
            .or_else(|| {
                StdPath::new(&file_path)
                    .file_name()
                    .and_then(|name| name.to_str())
            })
            .unwrap_or("upload.bin")
            .to_string();
        let upload = UploadedFile {
            filename,
            mime_type: document
                .mime_type
                .clone()
                .unwrap_or_else(|| "application/octet-stream".to_string()),
            data,
            prompt: prompt.to_string(),
        };
        validate_inbound_upload(&upload)?;
        Ok(upload)
    }

    async fn send_message(&self, chat_id: i64, text: &str) -> Result<(), IronclawError> {
        let request = TelegramSendMessageRequest {
            chat_id,
            text,
            parse_mode: "HTML",
        };
        let response = self
            .client
            .post(self.url("sendMessage"))
            .json(&request)
            .send()
            .await
            .map_err(|err| {
                IronclawError::new(format!("telegram sendmessage request failed: {err}"))
            })?;
        let response = response
            .error_for_status()
            .map_err(|err| IronclawError::new(format!("telegram sendmessage failed: {err}")))?;
        let body: TelegramApiResponse<serde_json::Value> =
            response.json().await.map_err(|err| {
                IronclawError::new(format!("telegram sendmessage decode failed: {err}"))
            })?;
        if !body.ok {
            return Err(IronclawError::new("telegram sendmessage returned not ok"));
        }
        Ok(())
    }

    async fn send_artifact(&self, chat_id: i64, artifact: &Artifact) -> Result<(), IronclawError> {
        const TELEGRAM_ARTIFACT_MAX_BYTES: usize = 8 * 1024 * 1024;
        if artifact.data.len() > TELEGRAM_ARTIFACT_MAX_BYTES {
            return Err(IronclawError::new("artifact exceeds Telegram size limit"));
        }
        let is_photo = matches!(artifact.mime_type.as_str(), "image/png" | "image/jpeg");
        let method = if is_photo {
            "sendPhoto"
        } else {
            "sendDocument"
        };
        let field = if is_photo { "photo" } else { "document" };
        let filename = StdPath::new(&artifact.filename)
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .ok_or_else(|| IronclawError::new("artifact filename is invalid"))?;
        let part = reqwest::multipart::Part::bytes(artifact.data.clone())
            .file_name(filename.to_string())
            .mime_str(&artifact.mime_type)
            .map_err(|err| IronclawError::new(format!("artifact MIME failed: {err}")))?;
        let mut form = reqwest::multipart::Form::new()
            .text("chat_id", chat_id.to_string())
            .part(field, part);
        if !artifact.caption.trim().is_empty() {
            form = form.text(
                "caption",
                artifact.caption.chars().take(1024).collect::<String>(),
            );
        }
        let response = self
            .client
            .post(self.url(method))
            .multipart(form)
            .send()
            .await
            .map_err(|err| IronclawError::new(format!("telegram artifact request failed: {err}")))?
            .error_for_status()
            .map_err(|err| IronclawError::new(format!("telegram artifact failed: {err}")))?;
        let body: TelegramApiResponse<serde_json::Value> = response
            .json()
            .await
            .map_err(|err| IronclawError::new(format!("telegram artifact decode failed: {err}")))?;
        if !body.ok {
            return Err(IronclawError::new("telegram artifact returned not ok"));
        }
        Ok(())
    }

    fn url(&self, method: &str) -> String {
        format!("https://api.telegram.org/bot{}/{}", self.bot_token, method)
    }
}

pub(crate) struct TelegramChannel {
    settings: TelegramSettings,
    client: TelegramClient,
    rx: tokio::sync::Mutex<mpsc::Receiver<IncomingMessage>>,
    ingress_task: tokio::task::JoinHandle<()>,
}

impl TelegramChannel {
    pub(crate) fn new(settings: TelegramSettings) -> Result<Self, IronclawError> {
        let offset = load_telegram_offset(&settings.offset_file)?;
        let client = TelegramClient::new(settings.bot_token.clone());
        let (tx, rx) = mpsc::channel(64);
        let ingress_settings = settings.clone();
        let ingress_client = client.clone();
        let runtime = tokio::runtime::Handle::try_current().map_err(|err| {
            IronclawError::new(format!("telegram ingress requires a tokio runtime: {err}"))
        })?;
        let ingress_task = runtime.spawn(async move {
            telegram_ingress_loop(ingress_settings, ingress_client, offset, tx).await;
        });
        Ok(Self {
            settings,
            client,
            rx: rx.into(),
            ingress_task,
        })
    }
}

impl Drop for TelegramChannel {
    fn drop(&mut self) {
        self.ingress_task.abort();
    }
}

/// Long-poll Telegram independently of the channel-processing loop. Keeping
/// the HTTP request in this task is important: the shared loop briefly cancels
/// `recv` whenever a background-maintenance tick fires, and cancelling a
/// reqwest long poll would prevent Telegram updates from ever arriving.
async fn telegram_ingress_loop(
    settings: TelegramSettings,
    client: TelegramClient,
    initial_offset: i64,
    tx: mpsc::Sender<IncomingMessage>,
) {
    let mut offset = initial_offset;
    let mut pending_updates = VecDeque::new();
    loop {
        if pending_updates.is_empty() {
            let updates = match client
                .get_updates(offset, settings.poll_timeout_seconds)
                .await
            {
                Ok(updates) => updates,
                Err(err) => {
                    tracing::error!("telegram polling failed: {err}");
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    continue;
                }
            };
            pending_updates.extend(updates);
            continue;
        }

        let Some(update) = pending_updates.pop_front() else {
            continue;
        };
        offset = min(i64::MAX - 1, update.update_id.saturating_add(1));
        if let Err(err) = save_telegram_offset(&settings.offset_file, offset) {
            tracing::warn!("telegram offset save failed: {err}");
        }
        let Some(message) = update.message else {
            continue;
        };
        let chat_id = message.chat.id;
        if chat_id != settings.owner_chat_id {
            tracing::warn!("telegram message denied from chat {}", chat_id);
            continue;
        }
        let prompt = message
            .caption
            .as_deref()
            .filter(|caption| !caption.trim().is_empty())
            .unwrap_or("Analyze this file and report the important findings.");
        let upload = if let Some(document) = message.document.as_ref() {
            match client.download_document(document, prompt).await {
                Ok(upload) => Some(upload),
                Err(err) => {
                    tracing::warn!("telegram document download rejected: {err}");
                    let html = render_telegram_html(&err.to_string());
                    let _ = client.send_message(chat_id, &html).await;
                    continue;
                }
            }
        } else {
            None
        };
        let text = if message.document.is_some() {
            prompt.to_string()
        } else {
            message.text.clone().unwrap_or_default()
        };
        let timestamp_ms = message
            .date
            .and_then(|seconds| u64::try_from(seconds.saturating_mul(1000)).ok())
            .unwrap_or_else(|| now_ms().unwrap_or(0));
        if tx
            .send(IncomingMessage {
                sender_id: chat_id.to_string(),
                conversation_id: chat_id.to_string(),
                text,
                timestamp_ms,
                upload,
                reply_context: None,
                reply: None,
                reacted_to: None,
                group_addressed: None,
                from_group_owner: false,
            })
            .await
            .is_err()
        {
            break;
        }
    }
}

#[async_trait::async_trait]
impl Channel for TelegramChannel {
    fn name(&self) -> &'static str {
        "telegram"
    }

    fn max_message_len(&self) -> usize {
        TELEGRAM_CHUNK_MAX_CHARS
    }

    async fn recv(&self) -> Option<IncomingMessage> {
        self.rx.lock().await.recv().await
    }

    async fn send_text(
        &self,
        conversation_id: &str,
        text: &str,
        _reply: Option<&ReplyReference>,
    ) -> Result<(), IronclawError> {
        let chat_id = conversation_id
            .parse::<i64>()
            .map_err(|err| IronclawError::new(format!("telegram chat id parse failed: {err}")))?;
        let html = render_telegram_html(text);
        self.client.send_message(chat_id, &html).await
    }

    async fn send_artifact(
        &self,
        conversation_id: &str,
        artifact: &Artifact,
        _reply: Option<&ReplyReference>,
    ) -> Result<(), IronclawError> {
        let chat_id = conversation_id
            .parse::<i64>()
            .map_err(|err| IronclawError::new(format!("telegram chat id parse failed: {err}")))?;
        self.client.send_artifact(chat_id, artifact).await
    }

    fn is_allowed(&self, sender_id: &str) -> bool {
        sender_id
            .parse::<i64>()
            .is_ok_and(|chat_id| chat_id == self.settings.owner_chat_id)
    }

    fn transcript_file_name(&self) -> &'static str {
        "telegram.transcript.json"
    }

    fn session_id(&self, conversation_id: &str, user_id: &str) -> String {
        let chat_id = conversation_id.parse::<i64>().unwrap_or_default();
        telegram_agent_session_id(chat_id, user_id)
    }

    fn initial_user_id(&self, state: &AppState, _conversation_id: &str) -> String {
        // Telegram admits only the owner chat, so it always gets the owner's
        // (personal assistant) identity.
        crate::state::telegram_default_agent(&state.host_config)
    }

    async fn seed_conversation_ids(&self, _state: &AppState) -> Vec<String> {
        vec![self.settings.owner_chat_id.to_string()]
    }

    fn runtime_banner(&self, local_guest: bool) -> Option<&'static str> {
        Some(if local_guest {
            "tools disabled: no sandbox enabled"
        } else {
            "running in a sandbox"
        })
    }

    async fn handle_command(
        &self,
        state: &AppState,
        session: &mut Session,
        text: &str,
    ) -> Result<Option<String>, IronclawError> {
        let Some(command) = parse_telegram_team_command(text) else {
            return Ok(None);
        };
        execute_telegram_team_command(state, session, command)
            .await
            .map(Some)
    }

    fn error_message(&self, err: &IronclawError) -> String {
        let raw = err.to_string();
        let detail = raw.strip_prefix("ironclawd error: ").unwrap_or(&raw);
        format!("request failed: {detail}")
    }
}

pub(crate) fn load_telegram_offset(path: &StdPath) -> Result<i64, IronclawError> {
    if !path.exists() {
        return Ok(0);
    }
    let value = std::fs::read_to_string(path)
        .map_err(|err| IronclawError::new(format!("telegram offset read failed: {err}")))?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    trimmed
        .parse::<i64>()
        .map_err(|err| IronclawError::new(format!("telegram offset parse failed: {err}")))
}

pub(crate) fn save_telegram_offset(path: &StdPath, offset: i64) -> Result<(), IronclawError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            IronclawError::new(format!("telegram offset dir create failed: {err}"))
        })?;
    }
    std::fs::write(path, format!("{offset}\n"))
        .map_err(|err| IronclawError::new(format!("telegram offset write failed: {err}")))
}

pub(crate) fn telegram_transcript_path(users_root: &StdPath, session_id: &str) -> PathBuf {
    channel_transcript_path(users_root, session_id, "telegram.transcript.json")
}

pub(crate) fn telegram_agent_session_id(chat_id: i64, agent_id: &str) -> String {
    format!("telegram-{chat_id}-{agent_id}")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TelegramTeamCommand {
    Help,
    Team,
    Agent(Option<String>),
    Assign {
        assignee: String,
        skill: String,
        request: String,
    },
    Tasks,
    Invalid(String),
}

pub(crate) fn parse_telegram_team_command(text: &str) -> Option<TelegramTeamCommand> {
    let trimmed = text.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let mut parts = trimmed.split_whitespace();
    let command = parts
        .next()
        .unwrap_or_default()
        .split('@')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    Some(match command.as_str() {
        "/start" | "/help" => TelegramTeamCommand::Help,
        "/team" => TelegramTeamCommand::Team,
        "/agent" => TelegramTeamCommand::Agent(parts.next().map(str::to_string)),
        "/tasks" => TelegramTeamCommand::Tasks,
        "/assign" | "/task" => {
            let assignee = parts.next().unwrap_or_default().to_string();
            let skill = parts.next().unwrap_or_default().to_string();
            let request = parts.collect::<Vec<_>>().join(" ");
            if assignee.is_empty() || skill.is_empty() || request.is_empty() {
                TelegramTeamCommand::Invalid(
                    "usage: /assign <agent-id> <skill-id> <request>".to_string(),
                )
            } else {
                TelegramTeamCommand::Assign {
                    assignee,
                    skill,
                    request,
                }
            }
        }
        _ => TelegramTeamCommand::Invalid(
            "unknown command; use /help to see the engineering-team commands".to_string(),
        ),
    })
}

async fn execute_telegram_team_command(
    state: &AppState,
    session: &mut Session,
    command: TelegramTeamCommand,
) -> Result<String, IronclawError> {
    match command {
        TelegramTeamCommand::Help => Ok(format!(
            "Engineering team commands\n\n\
             /team — list the five agents and active work\n\
             /agent <agent-id> — switch who you are talking to\n\
             /assign <agent-id> <skill-id> <request> — assign A2A work as {}\n\
             /tasks — show recent work involving the selected agent\n\n\
             Plain messages go to the selected agent's private VM.",
            session.user_id
        )),
        TelegramTeamCommand::Team => {
            let tasks = state
                .farm_tasks
                .list()
                .map_err(|err| IronclawError::new(err.to_string()))?;
            let mut lines = vec!["Engineering team".to_string()];
            for record in state.farm().agents() {
                let active = tasks
                    .iter()
                    .filter(|task| task.assignee == record.manifest.id && !task.state.terminal())
                    .count();
                let selected = if record.manifest.id == session.user_id {
                    "→"
                } else {
                    "•"
                };
                lines.push(format!(
                    "{selected} {} — {} ({active} active)",
                    record.manifest.id, record.manifest.role
                ));
            }
            if lines.len() == 1 {
                lines.push("No farm agents are configured.".to_string());
            }
            Ok(lines.join("\n"))
        }
        TelegramTeamCommand::Agent(None) => Ok(format!(
            "Selected agent: {}\nUse /team to list available agents.",
            session.user_id
        )),
        TelegramTeamCommand::Agent(Some(agent_id)) => {
            let Some(record) = state.farm().get(&agent_id).cloned() else {
                return Ok(format!(
                    "Unknown agent: {agent_id}. Use /team to list agents."
                ));
            };
            let agent_name = record.manifest.name.clone();
            let agent_role = record.manifest.role.clone();
            if session.user_id == agent_id {
                return Ok(format!(
                    "Already talking to {} — {}.",
                    agent_name, agent_role
                ));
            }
            if session.transport.take().is_some() {
                let _ = state.vm_manager.stop_vm(&session.runtime_id).await;
            }
            let chat_id = session.conversation_id.parse::<i64>().unwrap_or_default();
            let session_id = telegram_agent_session_id(chat_id, &agent_id);
            let transcript_path =
                telegram_transcript_path(&state.host_config.storage.users_root, &session_id);
            session.switch_agent(&agent_id, session_id, agent_id.clone(), transcript_path)?;
            Ok(format!(
                "Now talking to {} — {}. This agent has a separate VM, transcript, workspace, and memory.",
                agent_name, agent_role
            ))
        }
        TelegramTeamCommand::Assign {
            assignee,
            skill,
            request,
        } => {
            let task = match create_channel_farm_task(
                state,
                &session.user_id,
                &assignee,
                &skill,
                serde_json::json!({"request": request, "source": "telegram"}),
            ) {
                Ok(task) => task,
                Err(err) => return Ok(format!("Task rejected: {err}")),
            };
            Ok(format!(
                "Task submitted\nID: {}\n{} → {} / {}\nUse /tasks to follow it.",
                task.id, task.requester, task.assignee, task.skill
            ))
        }
        TelegramTeamCommand::Tasks => {
            let mut tasks = state
                .farm_tasks
                .list()
                .map_err(|err| IronclawError::new(err.to_string()))?
                .into_iter()
                .filter(|task| {
                    task.requester == session.user_id || task.assignee == session.user_id
                })
                .collect::<Vec<_>>();
            tasks.sort_by_key(|task| std::cmp::Reverse(task.updated_at_ms));
            let mut lines = vec![format!("Recent tasks for {}", session.user_id)];
            for task in tasks.into_iter().take(10) {
                lines.push(format!(
                    "• {} [{}] {} → {} / {}",
                    task.id,
                    format!("{:?}", task.state).to_ascii_lowercase(),
                    task.requester,
                    task.assignee,
                    task.skill
                ));
            }
            if lines.len() == 1 {
                lines.push("No tasks yet.".to_string());
            }
            Ok(lines.join("\n"))
        }
        TelegramTeamCommand::Invalid(message) => Ok(message),
    }
}

pub(crate) fn render_telegram_html(markdown: &str) -> String {
    let mut output = String::new();
    let mut in_code_block = false;
    let lines = markdown.lines().collect::<Vec<_>>();
    let mut line_index = 0usize;

    while line_index < lines.len() {
        let line = lines[line_index];
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            if in_code_block {
                output.push_str("</code></pre>\n");
            } else {
                output.push_str("<pre><code>");
            }
            in_code_block = !in_code_block;
            line_index += 1;
            continue;
        }

        if in_code_block {
            output.push_str(&escape_telegram_html(line));
            output.push('\n');
            line_index += 1;
            continue;
        }

        if trimmed.is_empty() {
            output.push('\n');
            line_index += 1;
            continue;
        }

        if line_index + 1 < lines.len()
            && telegram_table_cells(line).is_some()
            && telegram_table_separator(lines[line_index + 1])
        {
            let mut table_rows = vec![telegram_table_cells(line).unwrap_or_default()];
            line_index += 2;
            while line_index < lines.len() {
                let Some(row) = telegram_table_cells(lines[line_index]) else {
                    break;
                };
                table_rows.push(row);
                line_index += 1;
            }
            output.push_str(&render_telegram_table(&table_rows));
            output.push('\n');
            continue;
        }

        if trimmed.chars().count() >= 3
            && trimmed
                .chars()
                .all(|character| matches!(character, '-' | '_'))
        {
            output.push_str("────────\n");
            line_index += 1;
            continue;
        }

        if let Some(heading) = trimmed
            .strip_prefix("### ")
            .or_else(|| trimmed.strip_prefix("## "))
            .or_else(|| trimmed.strip_prefix("# "))
        {
            output.push_str("<b>");
            output.push_str(&render_telegram_inline(heading));
            output.push_str("</b>\n");
            line_index += 1;
            continue;
        }

        if let Some(item) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            output.push_str("• ");
            output.push_str(&render_telegram_inline(item));
            output.push('\n');
            line_index += 1;
            continue;
        }

        if let Some((number, item)) = telegram_ordered_list_item(trimmed) {
            output.push_str(number);
            output.push_str(". ");
            output.push_str(&render_telegram_inline(item));
            output.push('\n');
            line_index += 1;
            continue;
        }

        if let Some(quote) = trimmed.strip_prefix("> ") {
            output.push_str("<blockquote>");
            output.push_str(&render_telegram_inline(quote));
            output.push_str("</blockquote>\n");
            line_index += 1;
            continue;
        }

        output.push_str(&render_telegram_inline(line));
        output.push('\n');
        line_index += 1;
    }

    if in_code_block {
        output.push_str("</code></pre>\n");
    }
    let output = output.trim_end();
    if output.is_empty() {
        " ".to_string()
    } else {
        output.to_string()
    }
}

fn telegram_table_cells(line: &str) -> Option<Vec<String>> {
    let trimmed = line.trim();
    if !trimmed.starts_with('|') || !trimmed.ends_with('|') {
        return None;
    }
    let cells = trimmed
        .trim_matches('|')
        .split('|')
        .map(|cell| telegram_table_cell_text(cell.trim()))
        .collect::<Vec<_>>();
    (cells.len() >= 2).then_some(cells)
}

fn telegram_table_separator(line: &str) -> bool {
    let Some(cells) = telegram_table_cells(line) else {
        return false;
    };
    cells.iter().all(|cell| {
        !cell.is_empty()
            && cell
                .chars()
                .all(|character| matches!(character, '-' | ':' | ' '))
            && cell.contains('-')
    })
}

fn telegram_table_cell_text(cell: &str) -> String {
    cell.replace("**", "").replace('`', "")
}

fn render_telegram_table(rows: &[Vec<String>]) -> String {
    const MAX_CELL_CHARS: usize = 32;
    let column_count = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut widths = vec![0usize; column_count];
    let normalized = rows
        .iter()
        .map(|row| {
            (0..column_count)
                .map(|column| {
                    let cell = row.get(column).map(String::as_str).unwrap_or_default();
                    let truncated = truncate_telegram_table_cell(cell, MAX_CELL_CHARS);
                    widths[column] = widths[column].max(truncated.chars().count());
                    truncated
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();

    let mut table = String::from("<pre>");
    for (row_index, row) in normalized.iter().enumerate() {
        for (column, cell) in row.iter().enumerate() {
            if column > 0 {
                table.push_str(" | ");
            }
            table.push_str(&escape_telegram_html(cell));
            let padding = widths[column].saturating_sub(cell.chars().count());
            table.extend(std::iter::repeat_n(' ', padding));
        }
        table.push('\n');
        if row_index == 0 {
            for (column, width) in widths.iter().enumerate() {
                if column > 0 {
                    table.push_str("-+-");
                }
                table.extend(std::iter::repeat_n('-', *width));
            }
            table.push('\n');
        }
    }
    table.push_str("</pre>");
    table
}

fn truncate_telegram_table_cell(cell: &str, max_chars: usize) -> String {
    let count = cell.chars().count();
    if count <= max_chars {
        return cell.to_string();
    }
    cell.chars()
        .take(max_chars.saturating_sub(1))
        .chain(std::iter::once('…'))
        .collect()
}

fn telegram_ordered_list_item(line: &str) -> Option<(&str, &str)> {
    let (number, item) = line.split_once(". ")?;
    if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some((number, item))
}

fn render_telegram_inline(input: &str) -> String {
    let mut output = String::new();
    let mut remaining = input;

    while !remaining.is_empty() {
        if let Some(rest) = remaining.strip_prefix("**") {
            if let Some(end) = rest.find("**") {
                output.push_str("<b>");
                output.push_str(&render_telegram_inline(&rest[..end]));
                output.push_str("</b>");
                remaining = &rest[end + 2..];
                continue;
            }
        }
        if let Some(rest) = remaining.strip_prefix("~~") {
            if let Some(end) = rest.find("~~") {
                output.push_str("<s>");
                output.push_str(&render_telegram_inline(&rest[..end]));
                output.push_str("</s>");
                remaining = &rest[end + 2..];
                continue;
            }
        }
        if let Some(rest) = remaining.strip_prefix('`') {
            if let Some(end) = rest.find('`') {
                output.push_str("<code>");
                output.push_str(&escape_telegram_html(&rest[..end]));
                output.push_str("</code>");
                remaining = &rest[end + 1..];
                continue;
            }
        }
        if let Some(label) = remaining.strip_prefix('[') {
            if let Some(label_end) = label.find("](") {
                let url_start = label_end + 2;
                if let Some(url_end) = label[url_start..].find(')') {
                    let url = &label[url_start..url_start + url_end];
                    if url.starts_with("https://") || url.starts_with("http://") {
                        output.push_str("<a href=\"");
                        output.push_str(&escape_telegram_html(url));
                        output.push_str("\">");
                        output.push_str(&render_telegram_inline(&label[..label_end]));
                        output.push_str("</a>");
                        remaining = &label[url_start + url_end + 1..];
                        continue;
                    }
                }
            }
        }

        let Some(character) = remaining.chars().next() else {
            break;
        };
        match character {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            _ => output.push(character),
        }
        remaining = &remaining[character.len_utf8()..];
    }
    output
}

fn escape_telegram_html(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telegram_update_json_parses_text_message() {
        let body: TelegramApiResponse<Vec<TelegramUpdate>> = serde_json::from_str(
            r#"{"ok":true,"result":[{"update_id":42,"message":{"text":"hello","chat":{"id":7}}}]}"#,
        )
        .expect("telegram response parses");
        assert!(body.ok);
        assert_eq!(body.result[0].update_id, 42);
        assert_eq!(
            body.result[0]
                .message
                .as_ref()
                .and_then(|m| m.text.as_deref()),
            Some("hello")
        );
    }

    #[test]
    fn telegram_update_json_parses_pdf_document_and_caption() {
        let body: TelegramApiResponse<Vec<TelegramUpdate>> = serde_json::from_str(
            r#"{"ok":true,"result":[{"update_id":43,"message":{"caption":"inspect","document":{"file_id":"f","file_name":"a.pdf","mime_type":"application/pdf","file_size":12},"chat":{"id":7}}}]}"#,
        )
        .expect("telegram response parses");
        let message = body.result[0].message.as_ref().expect("message");
        assert_eq!(message.caption.as_deref(), Some("inspect"));
        assert_eq!(
            message
                .document
                .as_ref()
                .and_then(|d| d.file_name.as_deref()),
            Some("a.pdf")
        );
    }

    #[test]
    fn telegram_team_commands_parse_assignments_and_bot_suffixes() {
        assert_eq!(
            parse_telegram_team_command("/help@ironclaw_bot"),
            Some(TelegramTeamCommand::Help)
        );
        assert_eq!(
            parse_telegram_team_command("/assign backend-api implement tests for parser"),
            Some(TelegramTeamCommand::Assign {
                assignee: "backend-api".to_string(),
                skill: "implement".to_string(),
                request: "tests for parser".to_string(),
            })
        );
    }

    #[test]
    fn telegram_commonmark_is_rendered_as_safe_html() {
        let html = render_telegram_html(
            "# Title\n\n**bold** and `code` with <unsafe>\n\n- item\n\n[link](https://example.com)",
        );
        assert!(html.contains("<b>Title</b>"));
        assert!(html.contains("<b>bold</b>"));
        assert!(html.contains("<code>code</code>"));
        assert!(html.contains("&lt;unsafe&gt;"));
        assert!(html.contains("• item"));
        assert!(html.contains("<a href=\"https://example.com\">link</a>"));
    }

    #[test]
    fn telegram_markdown_tables_render_as_aligned_code_tables() {
        let html = render_telegram_html("| Name | Value |\n| --- | --- |\n| a | 1 |");
        assert!(html.contains("<pre>"));
        assert!(html.contains("Name"));
        assert!(html.contains("Value"));
    }
}

#[cfg(test)]
mod main_tests {
    use super::*;
    use crate::channel::session::{
        load_channel_transcript, save_channel_transcript, ChannelTranscript,
        ChannelTranscriptMessage,
    };

    #[test]
    fn telegram_team_commands_parse_assignments_and_bot_suffixes() {
        assert_eq!(
            parse_telegram_team_command(
                "/assign backend-engineer implement_backend Build the billing API"
            ),
            Some(TelegramTeamCommand::Assign {
                assignee: "backend-engineer".to_string(),
                skill: "implement_backend".to_string(),
                request: "Build the billing API".to_string(),
            })
        );
        assert_eq!(
            parse_telegram_team_command("/team@ironclaw_demo_bot"),
            Some(TelegramTeamCommand::Team)
        );
        assert_eq!(parse_telegram_team_command("hello"), None);
    }

    #[test]
    fn telegram_agents_get_separate_session_ids() {
        assert_eq!(
            telegram_agent_session_id(42, "engineering-lead"),
            "telegram-42-engineering-lead"
        );
        assert_ne!(
            telegram_agent_session_id(42, "backend-engineer"),
            telegram_agent_session_id(42, "frontend-engineer")
        );
    }

    #[test]
    fn telegram_commonmark_is_rendered_as_safe_html() {
        let markdown = r#"The IP address **5.32.57.218** appears to be from a cloud provider.
    
    ---
    
    Done! Here's what I did:
    
    1. **Cleared** the old cron schedule
    2. **Created** a new cron job
    
    - **ID**: thesis-reminder
    - **Schedule**: Every 30 minutes (`*/30 * * * *`)
    - **Message**: "<remind & notify>""#;
        let html = render_telegram_html(markdown);
        assert!(html.contains("<b>5.32.57.218</b>"));
        assert!(html.contains("1. <b>Cleared</b>"));
        assert!(html.contains("• <b>ID</b>: thesis-reminder"));
        assert!(html.contains("<code>*/30 * * * *</code>"));
        assert!(html.contains("&quot;&lt;remind &amp; notify&gt;&quot;"));
        assert!(!html.contains("**"));
    }

    #[test]
    fn telegram_markdown_tables_render_as_aligned_code_tables() {
        let markdown = r#"**Database Summary**
    
    | Table | Rows | Description |
    |-------|------|-------------|
    | users | 50,000 | Registered users |
    | order_items | 347,266 | Individual mod purchases |
    
    __________
    
    **Top Mod Buyer**
    
    | Metric | Value |
    |--------|-------|
    | Mods Purchased | 45 |
    | Total Spent | $107.10 |"#;
        let html = render_telegram_html(markdown);
        assert!(html.contains("<b>Database Summary</b>"));
        assert!(html.contains("<pre>Table"));
        assert!(html.contains("users"));
        assert!(html.contains("order_items"));
        assert!(html.contains("Metric"));
        assert!(html.contains("Total Spent"));
        assert!(html.contains("────────"));
        assert_eq!(html.matches("<pre>").count(), 2);
        assert_eq!(html.matches("</pre>").count(), 2);
        assert!(!html.contains("|-------|"));
        assert!(!html.contains("__________"));
    }

    #[test]
    fn telegram_send_message_selects_html_parse_mode() {
        let request = TelegramSendMessageRequest {
            chat_id: 42,
            text: "<b>formatted</b>",
            parse_mode: "HTML",
        };
        let json = serde_json::to_value(request).expect("serialize sendMessage request");
        assert_eq!(json["parse_mode"], "HTML");
    }

    #[test]
    fn telegram_offset_roundtrip() {
        let path = std::env::temp_dir().join("ironclaw-telegram-offset-test.txt");
        let _ = std::fs::remove_file(&path);
        save_telegram_offset(&path, 44).expect("save offset");
        let loaded = load_telegram_offset(&path).expect("load offset");
        assert_eq!(loaded, 44);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn telegram_transcript_path_and_persistence_roundtrip() {
        let root = std::env::temp_dir().join("ironclaw-transcript-test");
        let _ = std::fs::remove_dir_all(&root);
        let path = telegram_transcript_path(&root, "telegram-7");
        let transcript = ChannelTranscript {
            messages: vec![ChannelTranscriptMessage {
                role: "user".to_string(),
                text: "hello".to_string(),
                timestamp_ms: 1,
            }],
            ..Default::default()
        };
        let save = save_channel_transcript(&path, &transcript);
        assert!(save.is_ok());
        let loaded = load_channel_transcript(&path);
        assert!(loaded.is_ok());
        assert_eq!(loaded.unwrap_or_default().messages.len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn telegram_update_json_parses_text_message() {
        let json = r#"{
                "ok": true,
                "result": [
                    {
                        "update_id": 77,
                        "message": {
                            "text": "hello from telegram",
                            "chat": { "id": 12345 }
                        }
                    }
                ]
            }"#;
        let parsed: TelegramApiResponse<Vec<TelegramUpdate>> = match serde_json::from_str(json) {
            Ok(value) => value,
            Err(err) => panic!("telegram parse failed: {err}"),
        };

        assert!(parsed.ok);
        assert_eq!(parsed.result.len(), 1);
        let update = &parsed.result[0];
        assert_eq!(update.update_id, 77);
        let message = match &update.message {
            Some(value) => value,
            None => panic!("message missing"),
        };
        assert_eq!(message.chat.id, 12345);
        assert_eq!(message.text.as_deref(), Some("hello from telegram"));
    }

    #[test]
    fn telegram_update_json_parses_pdf_document_and_caption() {
        let json = r#"{
                "ok": true,
                "result": [{
                    "update_id": 78,
                    "message": {
                        "caption": "Summarize this draft",
                        "document": {
                            "file_id": "telegram-file-id",
                            "file_name": "thesis.tex",
                            "mime_type": "application/x-tex",
                            "file_size": 321
                        },
                        "chat": { "id": 12345 }
                    }
                }]
            }"#;
        let parsed: TelegramApiResponse<Vec<TelegramUpdate>> =
            serde_json::from_str(json).expect("parse document update");
        let message = parsed.result[0].message.as_ref().expect("message");
        let document = message.document.as_ref().expect("document");
        assert_eq!(message.caption.as_deref(), Some("Summarize this draft"));
        assert_eq!(document.file_name.as_deref(), Some("thesis.tex"));
        assert_eq!(document.mime_type.as_deref(), Some("application/x-tex"));
        assert_eq!(document.file_size, Some(321));
    }
}
