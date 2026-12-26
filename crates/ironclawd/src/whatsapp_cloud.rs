//! Official WhatsApp Business Cloud API channel.
//!
//! Meta delivers inbound messages to `/api/channels/whatsapp/webhook`. The
//! webhook handler verifies the signature and hands the parsed batch to
//! [`spawn_message_batch`], which dedupes, enforces the allowlist, marks the
//! message read and downloads media off the hot path. Ready messages are queued
//! for [`WhatsAppCloudChannel`], which plugs into the shared channel loop in
//! `crate::channel` (sessions, retries, proactive delivery, idle sleep).

use channels::whatsapp::{
    WhatsAppMedia, WhatsAppMediaKind, WhatsAppMessageContent, WhatsAppMessageDeduper,
    WhatsAppParsedMessage,
};
use channels::whatsapp_cloud::WhatsAppCloudClient;
use channels::ChannelError;
use common::config::{HostConfig, HostWhatsAppProvider};
use common::proto::ironclaw::{Artifact, UploadedFile};
use std::path::Path as StdPath;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

use crate::channel::{Channel, IncomingMessage, ReplyReference};
use crate::state::{AppState, IronclawError};
use crate::storage::{now_ms, validate_inbound_upload_within, MAX_INBOUND_FILE_BYTES};
use crate::whatsapp;

const CLOUD_QUEUE_CAPACITY: usize = 256;

#[derive(Clone)]
pub(crate) struct WhatsAppCloudRuntime {
    inner: Arc<WhatsAppCloudRuntimeInner>,
}

struct WhatsAppCloudRuntimeInner {
    client: WhatsAppCloudClient,
    app_secret: String,
    verify_token: String,
    allowlist: Vec<String>,
    max_media_bytes: u64,
    deduper: Mutex<WhatsAppMessageDeduper>,
    tx: mpsc::Sender<IncomingMessage>,
    rx: Mutex<Option<mpsc::Receiver<IncomingMessage>>>,
}

impl WhatsAppCloudRuntime {
    pub(crate) fn from_config(config: &HostConfig) -> Result<Option<Self>, IronclawError> {
        let whatsapp_config = &config.whatsapp;
        if whatsapp_config.provider != HostWhatsAppProvider::CloudApi
            || !whatsapp::should_enable_whatsapp(config)
        {
            return Ok(None);
        }
        let phone_number_id = whatsapp_config
            .phone_number_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                IronclawError::new("whatsapp cloud api is enabled but phone_number_id is missing")
            })?;
        if phone_number_id.len() > 64 || !phone_number_id.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Err(IronclawError::new(
                "whatsapp cloud api phone_number_id must contain only decimal digits",
            ));
        }
        let graph_api_version = whatsapp_config.graph_api_version.trim();
        if !valid_graph_api_version(graph_api_version) {
            return Err(IronclawError::new(
                "whatsapp cloud api graph_api_version must look like v24.0 or 24.0",
            ));
        }
        let access_token = read_required_secret_env(
            &whatsapp_config.access_token_env,
            "whatsapp cloud api access token",
        );
        let app_secret = read_required_secret_env(
            &whatsapp_config.app_secret_env,
            "whatsapp cloud api app secret",
        );
        let verify_token_from_env = read_optional_secret_env(&whatsapp_config.verify_token_env);
        remove_secret_env_vars([
            &whatsapp_config.access_token_env,
            &whatsapp_config.app_secret_env,
            &whatsapp_config.verify_token_env,
        ]);
        let access_token = access_token?;
        let app_secret = app_secret?;
        let verify_token = verify_token_from_env
            .or_else(|| {
                whatsapp_config
                    .verify_token
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
            })
            .or_else(|| {
                let fallback = config.security.webhook_secret.trim();
                (!fallback.is_empty()).then(|| fallback.to_string())
            })
            .ok_or_else(|| {
                IronclawError::new(format!(
                    "whatsapp cloud api is enabled but no verify token is configured; set \
                     {}, whatsapp.verify_token, or security.webhook_secret",
                    whatsapp_config.verify_token_env.trim()
                ))
            })?;
        let (tx, rx) = mpsc::channel(CLOUD_QUEUE_CAPACITY);
        Ok(Some(Self {
            inner: Arc::new(WhatsAppCloudRuntimeInner {
                client: WhatsAppCloudClient::new(access_token, phone_number_id, graph_api_version),
                app_secret,
                verify_token,
                allowlist: whatsapp_config.allowlist.clone(),
                max_media_bytes: whatsapp_config
                    .max_media_bytes
                    .min(MAX_INBOUND_FILE_BYTES as u64),
                deduper: Mutex::new(WhatsAppMessageDeduper::default()),
                tx,
                rx: Mutex::new(Some(rx)),
            }),
        }))
    }

    pub(crate) fn phone_number_id(&self) -> &str {
        self.inner.client.phone_number_id()
    }

    pub(crate) fn verify_signature(&self, body: &[u8], signature_header: Option<&str>) -> bool {
        channels::whatsapp_cloud::verify_webhook_signature(
            &self.inner.app_secret,
            body,
            signature_header,
        )
    }

    pub(crate) fn verify_token_matches(&self, provided: &str) -> bool {
        !self.inner.verify_token.is_empty()
            && security::auth::validate_webhook_secret(&self.inner.verify_token, Some(provided))
    }

    /// Hand the inbound queue to the channel loop. Only the first caller gets it.
    pub(crate) fn take_channel(&self) -> Option<WhatsAppCloudChannel> {
        let rx = self.inner.rx.lock().ok()?.take()?;
        Some(WhatsAppCloudChannel {
            runtime: self.clone(),
            rx: rx.into(),
        })
    }

    fn is_duplicate(&self, message_id: &str) -> bool {
        self.inner
            .deduper
            .lock()
            .map(|mut deduper| deduper.is_duplicate(message_id))
            .unwrap_or_else(|err| {
                tracing::warn!("whatsapp cloud dedupe lock poisoned: {err}");
                false
            })
    }
}

fn valid_graph_api_version(version: &str) -> bool {
    let version = version.strip_prefix('v').unwrap_or(version);
    let Some((major, minor)) = version.split_once('.') else {
        return false;
    };
    !major.is_empty()
        && !minor.is_empty()
        && major.bytes().all(|byte| byte.is_ascii_digit())
        && minor.bytes().all(|byte| byte.is_ascii_digit())
}

fn read_required_secret_env(env_name: &str, purpose: &str) -> Result<String, IronclawError> {
    let env_name = env_name.trim();
    if env_name.is_empty() {
        return Err(IronclawError::new(format!(
            "{purpose} environment variable name is empty"
        )));
    }
    let value = std::env::var(env_name).map_err(|_| {
        IronclawError::new(format!(
            "{purpose} is missing; set the {env_name} environment variable"
        ))
    })?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(IronclawError::new(format!(
            "{purpose} environment variable {env_name} is empty"
        )));
    }
    Ok(trimmed.to_string())
}

fn read_optional_secret_env(env_name: &str) -> Option<String> {
    let env_name = env_name.trim();
    if env_name.is_empty() {
        return None;
    }
    std::env::var(env_name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn remove_secret_env_vars(env_names: [&str; 3]) {
    for env_name in env_names {
        let env_name = env_name.trim();
        if !env_name.is_empty() && std::env::var_os(env_name).is_some() {
            std::env::remove_var(env_name);
        }
    }
}

pub(crate) fn spawn_message_batch(state: AppState, messages: Vec<WhatsAppParsedMessage>) {
    let Some(runtime) = state.whatsapp_cloud.clone() else {
        tracing::warn!("whatsapp cloud webhook reached without a configured runtime");
        return;
    };
    tokio::spawn(async move {
        for message in messages {
            prepare_message(&runtime, message).await;
        }
    });
}

/// Validate one webhook message and queue it for the channel loop. Runs in the
/// webhook's background task so Meta gets its 200 before media is downloaded.
async fn prepare_message(runtime: &WhatsAppCloudRuntime, message: WhatsAppParsedMessage) {
    if message.id.is_empty() {
        tracing::warn!("whatsapp cloud message ignored because it has no id");
        return;
    }
    if runtime.is_duplicate(&message.id) {
        tracing::info!(
            "whatsapp cloud duplicate webhook message ignored id={}",
            message.id
        );
        return;
    }
    let Some(sender_id) = canonical_cloud_sender(&message.sender_id) else {
        tracing::warn!(
            "whatsapp cloud message ignored because sender id is malformed: {}",
            message.sender_id
        );
        return;
    };
    // Checked here as well as in the channel loop so media from strangers is
    // never downloaded.
    if !cloud_sender_allowed(&runtime.inner.allowlist, &sender_id) {
        tracing::warn!(
            "whatsapp cloud message ignored from {} (not on allowlist)",
            sender_id
        );
        return;
    }
    let client = &runtime.inner.client;
    if let Err(err) = client.mark_as_read(&message.id).await {
        tracing::warn!(
            "whatsapp cloud mark-as-read failed id={} err={}",
            message.id,
            err
        );
    }
    let (text, upload) = match agent_input_for_message(
        client,
        &message,
        runtime.inner.max_media_bytes,
    )
    .await
    {
        Ok(Some(input)) => input,
        Ok(None) => return,
        Err(err) => {
            tracing::error!(
                "whatsapp cloud inbound media preparation failed id={} err={}",
                message.id,
                err
            );
            let error_text = err.to_string();
            let user_message = if error_text.contains("download limit")
                || error_text.contains("upload limit")
            {
                format!(
                        "I could not download that WhatsApp attachment because it is larger than {} MiB.",
                        runtime.inner.max_media_bytes / (1024 * 1024)
                    )
            } else {
                "I could not download that WhatsApp attachment.".to_string()
            };
            let _ = client.send_text(&sender_id, &user_message).await;
            return;
        }
    };
    let incoming = IncomingMessage {
        sender_id: sender_id.clone(),
        conversation_id: sender_id.clone(),
        text,
        timestamp_ms: now_ms().unwrap_or(0),
        upload,
        reply_context: None,
        reply: Some(ReplyReference {
            message_id: message.id.clone(),
            sender_id: sender_id.clone(),
            conversation_id: sender_id,
            quoted_text: None,
        }),
        reacted_to: None,
        group_addressed: None,
        from_group_owner: false,
    };
    if runtime.inner.tx.send(incoming).await.is_err() {
        tracing::warn!("whatsapp cloud channel queue closed; message dropped");
    }
}

fn cloud_sender_allowed(allowlist: &[String], sender_id: &str) -> bool {
    let sender = normalize_cloud_number(sender_id);
    !sender.is_empty()
        && allowlist
            .iter()
            .any(|allowed| normalize_cloud_number(allowed) == sender)
}

fn normalize_cloud_number(value: &str) -> String {
    value
        .split('@')
        .next()
        .unwrap_or(value)
        .chars()
        .filter(|character| !matches!(character, ' ' | '-' | '+' | '(' | ')'))
        .collect()
}

fn canonical_cloud_sender(value: &str) -> Option<String> {
    let normalized = normalize_cloud_number(value);
    let plausible_phone = !normalized.is_empty()
        && normalized.len() <= 32
        && normalized.bytes().all(|byte| byte.is_ascii_digit());
    if plausible_phone || channels::whatsapp_cloud::is_business_scoped_user_id(&normalized) {
        Some(normalized)
    } else {
        None
    }
}

async fn agent_input_for_message(
    client: &WhatsAppCloudClient,
    message: &WhatsAppParsedMessage,
    max_media_bytes: u64,
) -> Result<Option<(String, Option<UploadedFile>)>, IronclawError> {
    match &message.content {
        WhatsAppMessageContent::Text { body } => Ok(Some((body.clone(), None))),
        WhatsAppMessageContent::Media { kind, media } => {
            download_media_input(client, *kind, media, max_media_bytes)
                .await
                .map(Some)
        }
        WhatsAppMessageContent::Location {
            latitude,
            longitude,
            name,
            address,
        } => {
            let mut text = format!("Shared location: {latitude},{longitude}");
            if let Some(name) = name.as_deref().filter(|value| !value.trim().is_empty()) {
                text.push_str(&format!("\nName: {name}"));
            }
            if let Some(address) = address.as_deref().filter(|value| !value.trim().is_empty()) {
                text.push_str(&format!("\nAddress: {address}"));
            }
            Ok(Some((text, None)))
        }
        WhatsAppMessageContent::InteractiveReply {
            id,
            title,
            description,
            ..
        } => {
            let mut text = if title.trim().is_empty() {
                format!("Selected interactive reply: {id}")
            } else {
                title.clone()
            };
            if let Some(description) = description
                .as_deref()
                .filter(|value| !value.trim().is_empty())
            {
                text.push_str(&format!("\n{description}"));
            }
            Ok(Some((text, None)))
        }
        WhatsAppMessageContent::Reaction { message_id, emoji } => {
            if emoji.is_empty() {
                Ok(Some((
                    format!("Removed a reaction from WhatsApp message {message_id}"),
                    None,
                )))
            } else {
                Ok(Some((
                    format!("Reacted with {emoji} to WhatsApp message {message_id}"),
                    None,
                )))
            }
        }
        WhatsAppMessageContent::Unsupported { message_type } => {
            tracing::debug!(
                "whatsapp cloud unsupported inbound message type ignored: {}",
                message_type
            );
            Ok(None)
        }
    }
}

async fn download_media_input(
    client: &WhatsAppCloudClient,
    kind: WhatsAppMediaKind,
    media: &WhatsAppMedia,
    max_media_bytes: u64,
) -> Result<(String, Option<UploadedFile>), IronclawError> {
    if media.id.trim().is_empty() {
        return Err(IronclawError::new("whatsapp media id is empty"));
    }
    let downloaded = client
        .download_media(&media.id, max_media_bytes as usize)
        .await
        .map_err(|err| IronclawError::new(format!("whatsapp media download failed: {err}")))?;
    let mime_type = media
        .mime_type
        .clone()
        .filter(|value| !value.trim().is_empty())
        .or(downloaded.mime_type)
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let filename = media
        .filename
        .as_deref()
        .and_then(|filename| {
            StdPath::new(filename)
                .file_name()
                .and_then(|name| name.to_str())
        })
        .filter(|filename| !filename.is_empty() && *filename != "." && *filename != "..")
        .map(str::to_string)
        .unwrap_or_else(|| fallback_media_filename(kind, &media.id, &mime_type));
    let caption = media
        .caption
        .as_deref()
        .map(str::trim)
        .filter(|caption| !caption.is_empty())
        .unwrap_or("");
    let prompt = if caption.is_empty() {
        format!("Analyze this WhatsApp {} attachment.", kind.as_str())
    } else {
        caption.to_string()
    };
    let upload = UploadedFile {
        filename: filename.clone(),
        mime_type,
        data: downloaded.data,
        prompt,
    };
    validate_inbound_upload_within(&upload, max_media_bytes)?;
    let text = if caption.is_empty() {
        format!("[WhatsApp {} attachment: {filename}]", kind.as_str())
    } else {
        format!(
            "{caption}\n[WhatsApp {} attachment: {filename}]",
            kind.as_str()
        )
    };
    Ok((text, Some(upload)))
}

fn fallback_media_filename(kind: WhatsAppMediaKind, media_id: &str, mime_type: &str) -> String {
    let extension = match mime_type.split(';').next().unwrap_or(mime_type).trim() {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        "audio/aac" => "aac",
        "audio/amr" => "amr",
        "audio/mpeg" => "mp3",
        "audio/ogg" => "ogg",
        "video/mp4" => "mp4",
        "video/3gpp" => "3gp",
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        _ => "bin",
    };
    let safe_id = media_id
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .take(80)
        .collect::<String>();
    format!("whatsapp-{}-{safe_id}.{extension}", kind.as_str())
}

pub(crate) struct WhatsAppCloudChannel {
    runtime: WhatsAppCloudRuntime,
    rx: tokio::sync::Mutex<mpsc::Receiver<IncomingMessage>>,
}

impl WhatsAppCloudChannel {
    fn client(&self) -> &WhatsAppCloudClient {
        &self.runtime.inner.client
    }
}

#[async_trait::async_trait]
impl Channel for WhatsAppCloudChannel {
    fn name(&self) -> &'static str {
        "whatsapp"
    }

    fn max_upload_bytes(&self) -> u64 {
        self.runtime.inner.max_media_bytes
    }

    fn turn_guidance(&self, _incoming: &IncomingMessage) -> Option<String> {
        Some(crate::channel::direct_chat_guidance())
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
        let formatted = whatsapp::markdown_to_whatsapp(text);
        self.client()
            .send_text(conversation_id, &formatted)
            .await
            .map(|_| ())
            .map_err(|err| cloud_send_error(conversation_id, err))
    }

    async fn send_artifact(
        &self,
        conversation_id: &str,
        artifact: &Artifact,
        _reply: Option<&ReplyReference>,
    ) -> Result<(), IronclawError> {
        let mime_type = if artifact.mime_type.trim().is_empty() {
            "application/octet-stream"
        } else {
            artifact.mime_type.as_str()
        };
        let kind = artifact_media_kind(mime_type);
        let filename = StdPath::new(&artifact.filename)
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty() && *name != "." && *name != "..")
            .unwrap_or("artifact.bin");
        self.client()
            .send_media(
                conversation_id,
                kind,
                filename,
                mime_type,
                &artifact.data,
                Some(&artifact.caption),
            )
            .await
            .map(|_| ())
            .map_err(|err| cloud_send_error(conversation_id, err))
    }

    fn is_allowed(&self, sender_id: &str) -> bool {
        cloud_sender_allowed(&self.runtime.inner.allowlist, sender_id)
    }

    fn transcript_file_name(&self) -> &'static str {
        "whatsapp-cloud.transcript.json"
    }

    fn initial_user_id(&self, state: &AppState, conversation_id: &str) -> String {
        // A business number has no "message yourself" chat: every sender is a
        // contact, so personal MCP grants are never shared over the Cloud API.
        crate::state::whatsapp_channel_agent(&state.host_config, conversation_id, false)
    }

    fn session_id(&self, conversation_id: &str, user_id: &str) -> String {
        format!(
            "cloud-{}-{}",
            crate::channel::whatsapp::whatsapp_jid_session_id(conversation_id),
            user_id
        )
    }

    fn runtime_id(&self, _conversation_id: &str, _user_id: &str, session_id: &str) -> String {
        session_id.to_string()
    }

    fn error_message(&self, err: &IronclawError) -> String {
        crate::channel::whatsapp::whatsapp_error_message(err)
    }
}

fn artifact_media_kind(mime_type: &str) -> WhatsAppMediaKind {
    let base_mime_type = mime_type
        .split(';')
        .next()
        .unwrap_or(mime_type)
        .trim()
        .to_ascii_lowercase();
    match base_mime_type.as_str() {
        "image/jpeg" | "image/png" => WhatsAppMediaKind::Image,
        "image/webp" => WhatsAppMediaKind::Sticker,
        "video/mp4" | "video/3gpp" => WhatsAppMediaKind::Video,
        "audio/aac" | "audio/amr" | "audio/mpeg" | "audio/mp4" => WhatsAppMediaKind::Audio,
        "audio/ogg" if ogg_mime_type_uses_opus(mime_type) => WhatsAppMediaKind::Audio,
        _ => WhatsAppMediaKind::Document,
    }
}

fn ogg_mime_type_uses_opus(mime_type: &str) -> bool {
    mime_type.split(';').skip(1).any(|parameter| {
        let Some((name, value)) = parameter.split_once('=') else {
            return false;
        };
        name.trim().eq_ignore_ascii_case("codecs")
            && value.trim().trim_matches('"').eq_ignore_ascii_case("opus")
    })
}

fn cloud_send_error(recipient: &str, err: ChannelError) -> IronclawError {
    match err {
        ChannelError::OutsideCustomerServiceWindow(message) => {
            tracing::warn!(
                "whatsapp cloud send outside 24-hour customer service window recipient={} err={}",
                recipient,
                message
            );
            IronclawError::new(format!(
                "whatsapp cloud send failed because the 24-hour customer service window is \
                 closed; approved template messages are not implemented yet: {message}"
            ))
        }
        other => IronclawError::new(format!("whatsapp cloud send failed: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_runtime(allowlist: &[&str]) -> WhatsAppCloudRuntime {
        let (tx, rx) = mpsc::channel(8);
        WhatsAppCloudRuntime {
            inner: Arc::new(WhatsAppCloudRuntimeInner {
                // Unroutable base URL: mark-as-read fails fast and is only logged.
                client: WhatsAppCloudClient::with_base_url(
                    "token",
                    "123456",
                    "v24.0",
                    "http://127.0.0.1:1",
                ),
                app_secret: "secret".to_string(),
                verify_token: "verify".to_string(),
                allowlist: allowlist.iter().map(|value| value.to_string()).collect(),
                max_media_bytes: MAX_INBOUND_FILE_BYTES as u64,
                deduper: Mutex::new(WhatsAppMessageDeduper::default()),
                tx,
                rx: Mutex::new(Some(rx)),
            }),
        }
    }

    fn text_message(id: &str, sender: &str, body: &str) -> WhatsAppParsedMessage {
        WhatsAppParsedMessage {
            id: id.to_string(),
            sender_id: sender.to_string(),
            business_phone_number_id: "123456".to_string(),
            timestamp: 0,
            content: WhatsAppMessageContent::Text {
                body: body.to_string(),
            },
            reply_to_message_id: None,
        }
    }

    #[tokio::test]
    async fn prepared_messages_reach_the_channel_once_and_only_from_allowlisted_senders() {
        let runtime = test_runtime(&["+1 555 123 4567"]);
        let mut channel = runtime.take_channel().expect("channel");
        assert!(runtime.take_channel().is_none(), "queue is handed out once");

        prepare_message(&runtime, text_message("wamid.1", "15551234567", "hello")).await;
        prepare_message(&runtime, text_message("wamid.1", "15551234567", "hello")).await;
        prepare_message(&runtime, text_message("wamid.2", "15559999999", "spam")).await;
        prepare_message(&runtime, text_message("wamid.3", "15551234567", "again")).await;

        let first = channel.recv().await.expect("first message");
        assert_eq!(first.conversation_id, "15551234567");
        assert_eq!(first.text, "hello");
        assert_eq!(
            first.reply.as_ref().map(|reply| reply.message_id.as_str()),
            Some("wamid.1")
        );
        let second = channel.recv().await.expect("second message");
        assert_eq!(second.text, "again");
        assert!(
            channel.rx.get_mut().try_recv().is_err(),
            "duplicate and stranger dropped"
        );

        assert!(channel.is_allowed("15551234567"));
        assert!(!channel.is_allowed("15559999999"));
        assert_ne!(
            channel.session_id("US.1", "owner"),
            channel.session_id("US_1", "owner")
        );
    }

    #[test]
    fn graph_api_version_validation_accepts_graph_versions_only() {
        assert!(valid_graph_api_version("v24.0"));
        assert!(valid_graph_api_version("24.0"));
        assert!(!valid_graph_api_version(""));
        assert!(!valid_graph_api_version("v"));
        assert!(!valid_graph_api_version("latest"));
        assert!(!valid_graph_api_version("v24.0/extra"));
    }

    #[test]
    fn cloud_allowlist_normalizes_phone_numbers() {
        assert_eq!(normalize_cloud_number("+1 (555) 123-4567"), "15551234567");
        assert_eq!(
            normalize_cloud_number("15551234567@s.whatsapp.net"),
            "15551234567"
        );
    }

    #[test]
    fn canonical_sender_accepts_phone_and_bsuid_but_rejects_path_input() {
        assert_eq!(
            canonical_cloud_sender("+1 (555) 123-4567"),
            Some("15551234567".to_string())
        );
        assert_eq!(
            canonical_cloud_sender("US.13491208655302741918"),
            Some("US.13491208655302741918".to_string())
        );
        assert_eq!(
            canonical_cloud_sender("US.ENT.11815799212886844830"),
            Some("US.ENT.11815799212886844830".to_string())
        );
        assert_eq!(canonical_cloud_sender("../owner"), None);
        assert_eq!(canonical_cloud_sender("1555/1286"), None);
        assert_eq!(canonical_cloud_sender(""), None);
    }

    #[test]
    fn fallback_media_filename_is_safe_and_typed() {
        assert_eq!(
            fallback_media_filename(WhatsAppMediaKind::Document, "media/id", "application/pdf"),
            "whatsapp-document-media_id.pdf"
        );
        assert_eq!(
            fallback_media_filename(WhatsAppMediaKind::Audio, "voice", "audio/ogg; codecs=opus"),
            "whatsapp-audio-voice.ogg"
        );
    }

    #[test]
    fn artifact_media_kind_uses_whatsapp_supported_categories() {
        assert_eq!(artifact_media_kind("image/png"), WhatsAppMediaKind::Image);
        assert_eq!(
            artifact_media_kind("image/webp"),
            WhatsAppMediaKind::Sticker
        );
        assert_eq!(artifact_media_kind("audio/mpeg"), WhatsAppMediaKind::Audio);
        assert_eq!(
            artifact_media_kind("audio/ogg; codecs=opus"),
            WhatsAppMediaKind::Audio
        );
        assert_eq!(
            artifact_media_kind("audio/ogg; codecs=\"opus\""),
            WhatsAppMediaKind::Audio
        );
        assert_eq!(artifact_media_kind("video/mp4"), WhatsAppMediaKind::Video);
        assert_eq!(
            artifact_media_kind("audio/ogg"),
            WhatsAppMediaKind::Document
        );
        assert_eq!(
            artifact_media_kind("audio/webm"),
            WhatsAppMediaKind::Document
        );
        assert_eq!(
            artifact_media_kind("application/pdf"),
            WhatsAppMediaKind::Document
        );
    }
}
