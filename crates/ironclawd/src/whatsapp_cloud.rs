use channels::whatsapp::{
    WhatsAppMedia, WhatsAppMediaKind, WhatsAppMessageContent, WhatsAppMessageDeduper,
    WhatsAppParsedMessage,
};
use channels::whatsapp_cloud::WhatsAppCloudClient;
use channels::ChannelError;
use common::config::{HostConfig, HostWhatsAppProvider};
use common::proto::ironclaw::{agent_control, Artifact, UploadedFile};
use std::collections::HashMap;
use std::path::Path as StdPath;
use std::sync::{Arc, Mutex};
use tokio::sync::{watch, Mutex as TokioMutex};

use crate::{
    enforce_rate_limit, handle_whatsapp_text, now_ms, resolve_owner_user_id, send_agent_control,
    validate_inbound_upload, whatsapp, AppState, ChannelSink, ChannelSource, IronclawError,
    RuntimeExecutionMode, IDLE_CHECK_SECONDS,
};

#[derive(Clone)]
pub(crate) struct WhatsAppCloudRuntime {
    inner: Arc<WhatsAppCloudRuntimeInner>,
}

struct WhatsAppCloudRuntimeInner {
    client: WhatsAppCloudClient,
    app_secret: String,
    verify_token: String,
    sessions: TokioMutex<HashMap<String, Arc<TokioMutex<whatsapp::WhatsAppSession>>>>,
    deduper: Mutex<WhatsAppMessageDeduper>,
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
        Ok(Some(Self {
            inner: Arc::new(WhatsAppCloudRuntimeInner {
                client: WhatsAppCloudClient::new(access_token, phone_number_id, graph_api_version),
                app_secret,
                verify_token,
                sessions: TokioMutex::new(HashMap::new()),
                deduper: Mutex::new(WhatsAppMessageDeduper::default()),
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

    async fn session_for(
        &self,
        state: &AppState,
        sender_id: &str,
    ) -> Result<Arc<TokioMutex<whatsapp::WhatsAppSession>>, IronclawError> {
        let mut sessions = self.inner.sessions.lock().await;
        if let Some(session) = sessions.get(sender_id) {
            return Ok(session.clone());
        }
        let users_root = StdPath::new(&state.host_config.storage.users_root);
        let mut session = whatsapp::WhatsAppSession::load(sender_id, users_root)?;
        session.user_id = resolve_owner_user_id(ChannelSource::WhatsApp, Some(sender_id));
        let session = Arc::new(TokioMutex::new(session));
        sessions.insert(sender_id.to_string(), session.clone());
        Ok(session)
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
    tokio::spawn(async move {
        for message in messages {
            process_message(&state, message).await;
        }
    });
}

async fn process_message(state: &AppState, message: WhatsAppParsedMessage) {
    let Some(runtime) = state.whatsapp_cloud.clone() else {
        tracing::warn!("whatsapp cloud webhook reached without a configured runtime");
        return;
    };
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
    if !cloud_sender_allowed(state, &sender_id) {
        tracing::warn!(
            "whatsapp cloud message ignored from {} (not on allowlist)",
            sender_id
        );
        return;
    }

    let sink = WhatsAppCloudSink {
        client: runtime.inner.client.clone(),
        recipient: sender_id.clone(),
    };
    if let Err(err) = runtime.inner.client.mark_as_read(&message.id).await {
        tracing::warn!(
            "whatsapp cloud mark-as-read failed id={} err={}",
            message.id,
            err
        );
    }

    let session = match runtime.session_for(state, &sender_id).await {
        Ok(session) => session,
        Err(err) => {
            tracing::error!("whatsapp cloud session load failed: {err}");
            return;
        }
    };
    let mut session = session.lock().await;
    let input = match agent_input_for_message(&runtime.inner.client, &message).await {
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
                    crate::MAX_INBOUND_FILE_BYTES / (1024 * 1024)
                )
            } else {
                "I could not download that WhatsApp attachment.".to_string()
            };
            let _ = sink.send_text(&user_message).await;
            return;
        }
    };
    let (text, upload) = input;
    let request_cost = upload.as_ref().map_or(0, |file| file.data.len() as u64);
    if let Err(err) = enforce_rate_limit(state, &session.user_id, "whatsapp", request_cost) {
        tracing::warn!(
            "rate limit hit user_id={} channel=whatsapp-cloud err={}",
            session.user_id,
            err
        );
        let _ = sink.send_text("429 too many requests").await;
        return;
    }
    tracing::debug!(
        "channel route source=whatsapp-cloud sender={} user_id={} session_id={} event=ingress",
        sender_id,
        session.user_id,
        session.session_id
    );
    if let Err(err) = handle_whatsapp_text(state, &sink, &mut session, &text, upload.as_ref()).await
    {
        tracing::error!("whatsapp cloud message handling failed: {err}");
        let _ = session.append_assistant_message("request failed", now_ms().unwrap_or(0));
        let _ = sink.send_text("request failed").await;
    }
}

fn cloud_sender_allowed(state: &AppState, sender_id: &str) -> bool {
    let sender = normalize_cloud_number(sender_id);
    !sender.is_empty()
        && state
            .host_config
            .whatsapp
            .allowlist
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
) -> Result<Option<(String, Option<UploadedFile>)>, IronclawError> {
    match &message.content {
        WhatsAppMessageContent::Text { body } => Ok(Some((body.clone(), None))),
        WhatsAppMessageContent::Media { kind, media } => {
            download_media_input(client, *kind, media).await.map(Some)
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
) -> Result<(String, Option<UploadedFile>), IronclawError> {
    if media.id.trim().is_empty() {
        return Err(IronclawError::new("whatsapp media id is empty"));
    }
    let downloaded = client
        .download_media(&media.id, crate::MAX_INBOUND_FILE_BYTES)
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
    validate_inbound_upload(&upload)?;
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

pub(crate) struct WhatsAppCloudSink {
    client: WhatsAppCloudClient,
    recipient: String,
}

#[async_trait::async_trait]
impl ChannelSink for WhatsAppCloudSink {
    async fn send_text(&self, text: &str) -> Result<(), IronclawError> {
        self.client
            .send_text(&self.recipient, text)
            .await
            .map(|_| ())
            .map_err(|err| cloud_send_error(&self.recipient, err))
    }

    async fn send_artifact(&self, artifact: &Artifact) -> Result<(), IronclawError> {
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
        self.client
            .send_media(
                &self.recipient,
                kind,
                filename,
                mime_type,
                &artifact.data,
                Some(&artifact.caption),
            )
            .await
            .map(|_| ())
            .map_err(|err| cloud_send_error(&self.recipient, err))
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

pub(crate) async fn run_whatsapp_cloud_loop(
    state: AppState,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), IronclawError> {
    if state.whatsapp_cloud.is_none() {
        return Ok(());
    }
    tracing::info!("whatsapp cloud api: webhook runtime started");
    loop {
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_secs(IDLE_CHECK_SECONDS)) => {
                if let Err(err) = enforce_cloud_idle_timeouts(&state).await {
                    tracing::warn!("whatsapp cloud idle timeout check failed: {err}");
                }
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    tracing::info!("whatsapp cloud api: shutdown signal received");
                    break;
                }
            }
        }
    }
    Ok(())
}

async fn enforce_cloud_idle_timeouts(state: &AppState) -> Result<(), IronclawError> {
    if state.execution_mode == RuntimeExecutionMode::HostOnly {
        return Ok(());
    }
    let Some(runtime) = state.whatsapp_cloud.clone() else {
        return Ok(());
    };
    let timeout_ms = state
        .host_config
        .idle_timeout_minutes
        .saturating_mul(60_000);
    let now = now_ms()?;
    let sessions = runtime
        .inner
        .sessions
        .lock()
        .await
        .values()
        .cloned()
        .collect::<Vec<_>>();
    for session in sessions {
        let mut session = session.lock().await;
        if session.guest_sleeping || session.last_user_message_ms == 0 {
            continue;
        }
        if now.saturating_sub(session.last_user_message_ms) < timeout_ms {
            continue;
        }
        let user_id = session.user_id.clone();
        let session_id = session.session_id.clone();
        let msg_id = session.msg_id;
        if let Some(transport) = session.transport.as_mut() {
            tracing::debug!(
                "channel route source=whatsapp-cloud user_id={} session_id={} action=sleep reason=idle_timeout",
                user_id,
                session_id
            );
            send_agent_control(
                transport.as_mut(),
                &user_id,
                &session_id,
                msg_id,
                agent_control::Command::Sleep,
                "idle_timeout",
            )
            .await?;
            session.msg_id = session.msg_id.saturating_add(1);
            session.guest_sleeping = true;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
