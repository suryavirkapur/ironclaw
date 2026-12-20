//! WhatsApp integration using the whatsapp-rust crate (Baileys/Whatsmeow protocol).
//!
//! Event-driven: the bot connects as a linked device and forwards admitted
//! messages through a tokio mpsc channel to the channel processing loop.

use crate::channel::ReplyReference;
use crate::{IronclawError, MAX_INBOUND_FILE_BYTES};
use common::config::{HostWhatsAppConfig, HostWhatsAppTranscriptionConfig};
use common::proto::ironclaw::{Artifact, UploadedFile};
use std::collections::{HashMap, VecDeque};
use std::path::{Path as StdPath, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio::sync::Semaphore;
use wacore::proto_helpers::MessageExt;
use wacore::types::events::Event;
use wacore::types::message::MessageInfo;
use wacore_binary::builder::NodeBuilder;
use wacore_binary::jid::{Jid, JidExt};
use wacore_binary::node::Node;
use waproto::whatsapp as wa;
use whatsapp_rust::bot::Bot;
use whatsapp_rust::download::MediaType;
use whatsapp_rust::Client;

/// An incoming WhatsApp message forwarded from the event handler.
///
/// `sender_jid` is the conversation JID that replies are sent to (the self
/// chat, an allowlisted direct chat, or an allowlisted group). `author_jid` is
/// the participant who authored the message.
#[derive(Clone, Debug)]
pub struct IncomingWhatsAppMessage {
    pub sender_jid: String,
    pub author_jid: String,
    pub text: String,
    pub timestamp_ms: u64,
    pub message_id: String,
    pub upload: Option<UploadedFile>,
    /// Text quoted by the sender's message, when the inbound message itself was a reply.
    pub quoted_text: Option<String>,
    /// Representation of this incoming message to embed when the bot quote-replies to it.
    pub quote_text: Option<String>,
    /// Direct message from one of `whatsapp.owner_numbers`.
    pub from_owner: bool,
    /// Structured details when the inbound message is an emoji reaction.
    pub reaction: Option<WhatsAppReactionInfo>,
}

/// An inbound emoji reaction to an earlier message in the conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WhatsAppReactionInfo {
    /// ID of the message the reaction targets.
    pub target_message_id: String,
    /// Reaction emoji; empty when the sender removed their reaction.
    pub emoji: String,
}

impl WhatsAppReactionInfo {
    pub fn is_removal(&self) -> bool {
        self.emoji.trim().is_empty()
    }

    /// Compact text representation forwarded to the agent.
    pub fn agent_text(&self) -> String {
        if self.is_removal() {
            format!("[Removed reaction on message {}]", self.target_message_id)
        } else {
            format!(
                "[Reacted with {} to message {}]",
                self.emoji.trim(),
                self.target_message_id
            )
        }
    }
}

/// IDs of messages this bot sent recently, so they are never fed back in.
static RECENT_SENT_IDS: LazyLock<Mutex<VecDeque<String>>> =
    LazyLock::new(|| Mutex::new(VecDeque::new()));
const RECENT_SENT_IDS_MAX: usize = 512;
// Downloaded media is memory resident until the channel loop consumes it. Keep
// the ingress queue shallow and cap concurrent media preparation so a burst of
// maximum-size attachments cannot exhaust host memory before rate limiting runs.
const INCOMING_QUEUE_CAPACITY: usize = 8;
const CONCURRENT_MEDIA_PREPARATIONS: usize = 2;
static MEDIA_PREPARE_SEMAPHORE: LazyLock<Semaphore> =
    LazyLock::new(|| Semaphore::new(CONCURRENT_MEDIA_PREPARATIONS));

fn remember_sent_id(id: String) {
    if let Ok(mut ids) = RECENT_SENT_IDS.lock() {
        ids.push_back(id);
        while ids.len() > RECENT_SENT_IDS_MAX {
            ids.pop_front();
        }
    }
}

fn was_sent_by_bot(id: &str) -> bool {
    RECENT_SENT_IDS
        .lock()
        .map(|ids| ids.iter().any(|sent| sent == id))
        .unwrap_or(false)
}

/// Start the WhatsApp bot and return the client + incoming message receiver.
///
/// On first run a QR code is printed to the terminal for pairing.
/// Subsequent runs restore the session from the SQLite database.
pub async fn start_whatsapp_bot(
    config: &HostWhatsAppConfig,
) -> Result<(Arc<Client>, mpsc::Receiver<IncomingWhatsAppMessage>), IronclawError> {
    if !config.auth_method.eq_ignore_ascii_case("md5") {
        return Err(IronclawError::new(format!(
            "unsupported whatsapp auth method: {}",
            config.auth_method
        )));
    }

    let (tx, rx) = mpsc::channel::<IncomingWhatsAppMessage>(INCOMING_QUEUE_CAPACITY);
    let (auth_tx, mut auth_rx) = watch::channel(AuthState::Starting);

    let session_dir = resolve_session_dir(config);
    let db_path = session_db_path(&session_dir);
    if db_path == session_dir {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| {
                IronclawError::new(format!("whatsapp session dir create failed: {err}"))
            })?;
        }
    } else {
        std::fs::create_dir_all(&session_dir).map_err(|err| {
            IronclawError::new(format!("whatsapp session dir create failed: {err}"))
        })?;
        set_private_permissions(&session_dir, 0o700);
    }

    let db_path_str = db_path
        .to_str()
        .ok_or_else(|| IronclawError::new("whatsapp session path is not valid utf-8"))?;
    let backend = Arc::new(
        whatsapp_rust::store::SqliteStore::new(db_path_str)
            .await
            .map_err(|err| IronclawError::new(format!("whatsapp sqlite store failed: {err}")))?,
    );
    for suffix in ["", "-wal", "-shm"] {
        let path = PathBuf::from(format!("{}{}", db_path.display(), suffix));
        if path.exists() {
            set_private_permissions(&path, 0o600);
        }
    }

    let event_tx = tx.clone();
    let auth_event_tx = auth_tx.clone();
    let filter_config = config.clone();
    let event_transcriber = WhatsAppTranscriber::from_config(&config.transcription);
    let qr_file = if db_path == session_dir {
        session_dir
            .parent()
            .unwrap_or_else(|| StdPath::new("."))
            .join("pairing-qr.txt")
    } else {
        session_dir.join("pairing-qr.txt")
    };

    let qr_file_cleanup = qr_file.clone();
    let code_file = qr_file.with_file_name("pairing-code.txt");
    let code_file_cleanup = code_file.clone();
    let mut builder = Bot::builder()
        .with_backend(backend)
        .with_transport_factory(whatsapp_rust::transport::TokioWebSocketTransportFactory::new())
        .with_http_client(whatsapp_rust::transport::UreqHttpClient::new());
    if let Some(phone_number) = resolve_pair_phone_number(config) {
        tracing::info!("whatsapp: requesting a phone-number pairing code");
        builder = builder.with_pair_code(whatsapp_rust::pair_code::PairCodeOptions {
            phone_number,
            ..Default::default()
        });
    }
    let mut bot = builder
        .on_event(move |event, client| {
            let tx = event_tx.clone();
            let auth_tx = auth_event_tx.clone();
            let filter_config = filter_config.clone();
            let qr_file = qr_file.clone();
            let code_file = code_file.clone();
            let transcriber = event_transcriber.clone();
            async move {
                match event {
                    Event::PairingCode { code, timeout } => {
                        let _ = auth_tx.send(AuthState::QrShown);
                        write_private_file(&code_file, &code);
                        tracing::info!(
                            "whatsapp: pairing code {} (valid ~{}s). On your phone: WhatsApp > \
                             Linked devices > Link a device > Link with phone number instead",
                            format_pairing_code(&code),
                            timeout.as_secs()
                        );
                    }
                    Event::PairingQrCode { code, .. } => {
                        let _ = auth_tx.send(AuthState::QrShown);
                        tracing::info!(
                            "whatsapp: scan this qr code to login (raw data in {})",
                            qr_file.display()
                        );
                        write_private_file(&qr_file, &code);
                        if let Err(err) = qr2term::print_qr(&code) {
                            tracing::error!("whatsapp qr render failed: {err}");
                            println!(
                                "QR rendering failed; raw pairing data is in {}",
                                qr_file.display()
                            );
                        }
                    }
                    Event::PairSuccess(ref pair_success) => {
                        let _ = auth_tx.send(AuthState::Paired);
                        let _ = std::fs::remove_file(&qr_file);
                        let _ = std::fs::remove_file(&code_file);
                        tracing::info!(
                            "whatsapp: paired successfully with {} ({})",
                            pair_success.id,
                            pair_success.platform
                        );
                    }
                    Event::PairError(ref error) => {
                        let _ = auth_tx.send(AuthState::PairFailed(error.error.clone()));
                        tracing::error!("whatsapp pairing failed: {}", error.error);
                    }
                    Event::Connected(_) => {
                        let _ = auth_tx.send(AuthState::Connected);
                        tracing::info!("whatsapp: connected");
                    }
                    Event::Message(ref msg, ref info) => {
                        if was_sent_by_bot(&info.id) {
                            return;
                        }
                        if let Some((target_message_id, emoji)) = extract_reaction_from_message(msg)
                        {
                            let own_pn = client.get_pn().await;
                            let own_lid = client.get_lid().await;
                            let Some(reply_jid) = admit_message(
                                &filter_config,
                                msg,
                                info,
                                own_pn.as_ref(),
                                own_lid.as_ref(),
                            ) else {
                                return;
                            };
                            let reaction = WhatsAppReactionInfo {
                                target_message_id,
                                emoji,
                            };
                            let incoming = IncomingWhatsAppMessage {
                                sender_jid: reply_jid,
                                author_jid: info.source.sender.to_non_ad().to_string(),
                                text: reaction.agent_text(),
                                timestamp_ms: u64::try_from(info.timestamp.timestamp_millis())
                                    .unwrap_or(0),
                                message_id: info.id.clone(),
                                upload: None,
                                quoted_text: None,
                                quote_text: None,
                                from_owner: is_owner_sender(&filter_config, info),
                                reaction: Some(reaction),
                            };
                            if tx.send(incoming).await.is_err() {
                                tracing::warn!("whatsapp message channel closed");
                            }
                            return;
                        }
                        let media = extract_media_from_message(msg);
                        let media_kind = media.as_ref().map(|media| media.kind());
                        let caption = extract_text_from_message(msg);
                        let caption_quote = caption
                            .as_deref()
                            .filter(|text| !text.trim().is_empty())
                            .map(|text| text.chars().take(500).collect::<String>());
                        if caption.is_none() && media.is_none() {
                            return;
                        }
                        let own_pn = client.get_pn().await;
                        let own_lid = client.get_lid().await;
                        let Some(reply_jid) = admit_message(
                            &filter_config,
                            msg,
                            info,
                            own_pn.as_ref(),
                            own_lid.as_ref(),
                        ) else {
                            return;
                        };

                        if let Err(err) = mark_whatsapp_read(&client, info).await {
                            tracing::debug!("whatsapp read receipt failed: {err}");
                        }
                        // Media download and transcription can take seconds. Start composing at
                        // the ingress edge; the shared channel loop refreshes the same state while
                        // the agent turn runs, and WhatsApp expires it automatically if ingress fails.
                        if let Err(err) = send_whatsapp_typing(&client, &reply_jid, true).await {
                            tracing::debug!("whatsapp initial composing presence failed: {err}");
                        }

                        let _media_permit = if media.is_some() {
                            MEDIA_PREPARE_SEMAPHORE.acquire().await.ok()
                        } else {
                            None
                        };
                        let mut upload = None;
                        if let Some(media) = media {
                            let prompt = caption
                                .as_deref()
                                .filter(|text| !text.trim().is_empty())
                                .unwrap_or(default_media_prompt(media.kind()));
                            match download_incoming_media(
                                &client,
                                &media,
                                prompt,
                                filter_config
                                    .max_media_bytes
                                    .min(MAX_INBOUND_FILE_BYTES as u64),
                            )
                            .await
                            {
                                Ok(file) => upload = Some(file),
                                Err(err) => {
                                    tracing::warn!("whatsapp media download rejected: {err}");
                                    let _ = send_whatsapp_typing(&client, &reply_jid, false).await;
                                    let notice = format!("warning: {}", user_error_detail(&err));
                                    let _ =
                                        send_whatsapp_message(&client, &reply_jid, &notice).await;
                                    return;
                                }
                            }
                        }

                        let mut message_text = caption.unwrap_or_default();
                        let mut drop_upload = false;
                        if let Some(file) = upload.as_mut() {
                            let (prepared_text, keep_upload) =
                                prepare_audio_upload(file, message_text, transcriber.as_ref())
                                    .await;
                            message_text = prepared_text;
                            drop_upload = !keep_upload;
                        }
                        if drop_upload {
                            upload = None;
                        }
                        let quote_text = caption_quote
                            .or_else(|| media_kind.map(media_quote_placeholder))
                            .or_else(|| {
                                (!message_text.trim().is_empty())
                                    .then(|| message_text.chars().take(500).collect::<String>())
                            });
                        let quoted_text = extract_quoted_text_from_message(msg);
                        let incoming = IncomingWhatsAppMessage {
                            sender_jid: reply_jid,
                            author_jid: info.source.sender.to_non_ad().to_string(),
                            text: message_text,
                            timestamp_ms: u64::try_from(info.timestamp.timestamp_millis())
                                .unwrap_or(0),
                            message_id: info.id.clone(),
                            upload,
                            quoted_text,
                            quote_text,
                            from_owner: is_owner_sender(&filter_config, info),
                            reaction: None,
                        };
                        if tx.send(incoming).await.is_err() {
                            tracing::warn!("whatsapp message channel closed");
                        }
                    }
                    _ => {}
                }
            }
        })
        .build()
        .await
        .map_err(|err| IronclawError::new(format!("whatsapp bot build failed: {err}")))?;

    let client = bot.client();

    // Spawn the bot event loop in the background.
    tokio::spawn(async move {
        match bot.run().await {
            Ok(handle) => {
                if let Err(err) = handle.await {
                    tracing::error!("whatsapp bot run handle failed: {err}");
                }
            }
            Err(err) => {
                tracing::error!("whatsapp bot run failed: {err}");
            }
        }
    });

    let qr_timeout = std::time::Duration::from_millis(config.qr_timeout_ms);
    let ready = tokio::time::timeout(qr_timeout, async {
        loop {
            let current = auth_rx.borrow().clone();
            match current {
                AuthState::Connected | AuthState::Paired => break Ok(()),
                AuthState::PairFailed(reason) => {
                    break Err(IronclawError::new(format!(
                        "whatsapp pairing failed: {reason}"
                    )));
                }
                AuthState::Starting | AuthState::QrShown => {
                    if auth_rx.changed().await.is_err() {
                        break Err(IronclawError::new("whatsapp auth event channel closed"));
                    }
                }
            }
        }
    })
    .await;

    match ready {
        Ok(result) => result?,
        Err(_) => {
            let _ = std::fs::remove_file(&qr_file_cleanup);
            let _ = std::fs::remove_file(&code_file_cleanup);
            return Err(IronclawError::new(format!(
                "whatsapp qr login timed out after {} ms",
                config.qr_timeout_ms
            )));
        }
    }

    Ok((client, rx))
}

fn set_private_permissions(path: &StdPath, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    if let Err(err) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)) {
        tracing::warn!(
            "whatsapp private permissions failed for {}: {err}",
            path.display()
        );
    }
}

/// Write the current pairing QR payload so headless runs can render it.
fn write_private_file(path: &StdPath, contents: &str) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let result = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut file| file.write_all(contents.as_bytes()));
    if let Err(err) = result {
        tracing::warn!("whatsapp qr file write failed: {err}");
    } else {
        set_private_permissions(path, 0o600);
    }
}

fn audio_prompt_with_note(existing: &str, note: &str) -> String {
    if existing.trim().is_empty() {
        format!("{note}\nTranscribe or inspect the attached audio and respond to it.")
    } else {
        format!(
            "{}\n\n{}\nTranscribe or inspect the attached audio and respond to it.",
            existing.trim(),
            note
        )
    }
}

async fn prepare_audio_upload(
    upload: &mut UploadedFile,
    text: String,
    transcriber: Option<&WhatsAppTranscriber>,
) -> (String, bool) {
    if !upload.mime_type.to_ascii_lowercase().starts_with("audio/") {
        return (text, true);
    }
    if let Some(transcriber) = transcriber {
        match transcriber.transcribe(upload).await {
            Ok(transcript) if !transcript.trim().is_empty() => {
                let transcript = transcript.trim().to_string();
                let text = if text.trim().is_empty() {
                    transcript
                } else {
                    format!("{}\n\nVoice transcript:\n{}", text.trim(), transcript)
                };
                return (text, false);
            }
            Ok(_) => {
                let combined = audio_prompt_with_note(
                    &text,
                    "Voice transcription returned an empty result; inspect the attached audio file.",
                );
                upload.prompt = combined.clone();
                return (combined, true);
            }
            Err(err) => {
                tracing::warn!("whatsapp voice transcription failed: {err}");
                let combined = audio_prompt_with_note(
                    &text,
                    "Voice transcription is unavailable; inspect the attached audio file.",
                );
                upload.prompt = combined.clone();
                return (combined, true);
            }
        }
    }
    let combined = audio_prompt_with_note(
        &text,
        "Voice transcription is not configured; inspect the attached audio file.",
    );
    upload.prompt = combined.clone();
    (combined, true)
}

#[derive(Clone)]
pub(crate) struct WhatsAppTranscriber {
    client: reqwest::Client,
    endpoint: String,
    model: String,
    api_key: Option<String>,
}

impl WhatsAppTranscriber {
    pub(crate) fn from_config(config: &HostWhatsAppTranscriptionConfig) -> Option<Self> {
        let base_url = config.base_url.trim();
        if base_url.is_empty() {
            return None;
        }
        let api_key = std::env::var(&config.api_key_env)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .map_err(|err| {
                tracing::warn!("whatsapp transcription client setup failed: {err}");
                err
            })
            .ok()?;
        Some(Self {
            client,
            endpoint: transcription_endpoint(base_url),
            model: config.model.clone(),
            api_key,
        })
    }

    pub(crate) async fn transcribe(&self, upload: &UploadedFile) -> Result<String, IronclawError> {
        let part = reqwest::multipart::Part::bytes(upload.data.clone())
            .file_name(upload.filename.clone())
            .mime_str(&upload.mime_type)
            .map_err(|err| IronclawError::new(format!("transcription MIME invalid: {err}")))?;
        let form = reqwest::multipart::Form::new()
            .text("model", self.model.clone())
            .part("file", part);
        let mut request = self.client.post(&self.endpoint).multipart(form);
        if let Some(api_key) = self.api_key.as_ref() {
            request = request.bearer_auth(api_key);
        }
        let response = request
            .send()
            .await
            .map_err(|err| IronclawError::new(format!("transcription request failed: {err}")))?;
        let status = response.status();
        let body = response.text().await.map_err(|err| {
            IronclawError::new(format!("transcription response read failed: {err}"))
        })?;
        if !status.is_success() {
            let excerpt = body.chars().take(240).collect::<String>();
            return Err(IronclawError::new(format!(
                "transcription endpoint returned {}: {}",
                status.as_u16(),
                excerpt
            )));
        }
        parse_transcription_text(&body)
            .ok_or_else(|| IronclawError::new("transcription response did not contain text"))
    }
}

pub(crate) fn transcription_endpoint(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/audio/transcriptions") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/audio/transcriptions")
    }
}

pub(crate) fn parse_transcription_text(body: &str) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(body).ok()?;
    value
        .get("text")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WhatsAppMediaKind {
    Image,
    Video,
    Audio,
    Document,
    Sticker,
}

pub enum WhatsAppMediaRef<'a> {
    Image(&'a wa::message::ImageMessage),
    Video(&'a wa::message::VideoMessage),
    Audio(&'a wa::message::AudioMessage),
    Document(&'a wa::message::DocumentMessage),
    Sticker(&'a wa::message::StickerMessage),
}

impl<'a> WhatsAppMediaRef<'a> {
    pub fn kind(&self) -> WhatsAppMediaKind {
        match self {
            Self::Image(_) => WhatsAppMediaKind::Image,
            Self::Video(_) => WhatsAppMediaKind::Video,
            Self::Audio(_) => WhatsAppMediaKind::Audio,
            Self::Document(_) => WhatsAppMediaKind::Document,
            Self::Sticker(_) => WhatsAppMediaKind::Sticker,
        }
    }

    pub fn as_downloadable(&self) -> &'a dyn whatsapp_rust::download::Downloadable {
        match self {
            Self::Image(message) => *message,
            Self::Video(message) => *message,
            Self::Audio(message) => *message,
            Self::Document(message) => *message,
            Self::Sticker(message) => *message,
        }
    }

    pub fn file_length(&self) -> Option<u64> {
        self.as_downloadable().file_length()
    }

    pub fn mime_type(&self) -> Option<&'a str> {
        match self {
            Self::Image(message) => message.mimetype.as_deref(),
            Self::Video(message) => message.mimetype.as_deref(),
            Self::Audio(message) => message.mimetype.as_deref(),
            Self::Document(message) => message.mimetype.as_deref(),
            Self::Sticker(message) => message.mimetype.as_deref(),
        }
    }

    pub fn caption(&self) -> Option<&'a str> {
        match self {
            Self::Image(message) => message.caption.as_deref(),
            Self::Video(message) => message.caption.as_deref(),
            Self::Document(message) => message.caption.as_deref(),
            Self::Audio(_) | Self::Sticker(_) => None,
        }
    }

    pub fn file_name(&self) -> Option<&'a str> {
        match self {
            Self::Document(message) => message.file_name.as_deref(),
            _ => None,
        }
    }

    pub fn context_info(&self) -> Option<&'a wa::ContextInfo> {
        match self {
            Self::Image(message) => message.context_info.as_deref(),
            Self::Video(message) => message.context_info.as_deref(),
            Self::Audio(message) => message.context_info.as_deref(),
            Self::Document(message) => message.context_info.as_deref(),
            Self::Sticker(message) => message.context_info.as_deref(),
        }
    }
}

/// Extract downloadable media from a WhatsApp message.
pub fn extract_media_from_message(msg: &wa::Message) -> Option<WhatsAppMediaRef<'_>> {
    let base = msg.get_base_message();
    if let Some(message) = base.image_message.as_deref() {
        return Some(WhatsAppMediaRef::Image(message));
    }
    if let Some(message) = base.document_message.as_deref() {
        return Some(WhatsAppMediaRef::Document(message));
    }
    if let Some(message) = base.audio_message.as_deref() {
        return Some(WhatsAppMediaRef::Audio(message));
    }
    if let Some(message) = base.video_message.as_deref() {
        return Some(WhatsAppMediaRef::Video(message));
    }
    if let Some(message) = base.ptv_message.as_deref() {
        return Some(WhatsAppMediaRef::Video(message));
    }
    if let Some(message) = base.sticker_message.as_deref() {
        return Some(WhatsAppMediaRef::Sticker(message));
    }
    None
}

/// Extract an emoji reaction from a WhatsApp message as `(target message id, emoji)`.
///
/// Ephemeral, view-once and device-sent wrappers are unwrapped first. An empty
/// emoji means the sender removed an earlier reaction.
pub fn extract_reaction_from_message(msg: &wa::Message) -> Option<(String, String)> {
    let reaction = msg.get_base_message().reaction_message.as_ref()?;
    let target = reaction
        .key
        .as_ref()?
        .id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())?;
    let emoji = reaction.text.as_deref().unwrap_or_default().trim();
    Some((target.to_string(), emoji.to_string()))
}

/// Extract text content from a WhatsApp message. Media captions count as text.
pub fn extract_text_from_message(msg: &wa::Message) -> Option<String> {
    let base = msg.get_base_message();
    if let Some(text) = base.conversation.as_ref().filter(|text| !text.is_empty()) {
        return Some(text.clone());
    }
    if let Some(ext) = base.extended_text_message.as_deref() {
        if let Some(text) = ext.text.as_ref().filter(|text| !text.is_empty()) {
            return Some(text.clone());
        }
    }
    extract_media_from_message(base)
        .and_then(|media| media.caption())
        .filter(|caption| !caption.is_empty())
        .map(str::to_string)
}

pub fn extract_context_info(msg: &wa::Message) -> Option<&wa::ContextInfo> {
    let base = msg.get_base_message();
    if let Some(context) = base
        .extended_text_message
        .as_deref()
        .and_then(|message| message.context_info.as_deref())
    {
        return Some(context);
    }
    extract_media_from_message(base).and_then(|media| media.context_info())
}

pub fn extract_quoted_text_from_message(msg: &wa::Message) -> Option<String> {
    let quoted = extract_context_info(msg)?.quoted_message.as_deref()?;
    if let Some(text) = extract_text_from_message(quoted).filter(|text| !text.trim().is_empty()) {
        return Some(text);
    }
    extract_media_from_message(quoted).map(|media| {
        match media.kind() {
            WhatsAppMediaKind::Image => "[image]",
            WhatsAppMediaKind::Video => "[video]",
            WhatsAppMediaKind::Audio => "[audio]",
            WhatsAppMediaKind::Document => "[document]",
            WhatsAppMediaKind::Sticker => "[sticker]",
        }
        .to_string()
    })
}

fn media_quote_placeholder(kind: WhatsAppMediaKind) -> String {
    match kind {
        WhatsAppMediaKind::Image => "[image]",
        WhatsAppMediaKind::Video => "[video]",
        WhatsAppMediaKind::Audio => "[audio]",
        WhatsAppMediaKind::Document => "[document]",
        WhatsAppMediaKind::Sticker => "[sticker]",
    }
    .to_string()
}

fn default_media_prompt(kind: WhatsAppMediaKind) -> &'static str {
    match kind {
        WhatsAppMediaKind::Audio => "Transcribe this voice note and respond to it.",
        WhatsAppMediaKind::Image => "Analyze this image and report the important findings.",
        WhatsAppMediaKind::Video => "Analyze this video and report the important findings.",
        WhatsAppMediaKind::Document | WhatsAppMediaKind::Sticker => {
            "Analyze this file and report the important findings."
        }
    }
}

pub async fn download_incoming_media(
    client: &Client,
    media: &WhatsAppMediaRef<'_>,
    prompt: &str,
    max_media_bytes: u64,
) -> Result<UploadedFile, IronclawError> {
    if media
        .file_length()
        .is_some_and(|size| size > max_media_bytes)
    {
        return Err(IronclawError::new(format!(
            "media exceeds {} byte upload limit",
            max_media_bytes
        )));
    }
    let data = client
        .download(media.as_downloadable())
        .await
        .map_err(|err| IronclawError::new(format!("whatsapp media download failed: {err}")))?;
    if data.len() as u64 > max_media_bytes {
        return Err(IronclawError::new(format!(
            "media exceeds {} byte upload limit",
            max_media_bytes
        )));
    }
    let mime_type = media
        .mime_type()
        .unwrap_or("application/octet-stream")
        .to_string();
    let filename = media
        .file_name()
        .and_then(|name| {
            StdPath::new(name)
                .file_name()
                .and_then(|name| name.to_str())
        })
        .map(str::to_string)
        .unwrap_or_else(|| {
            format!(
                "whatsapp-{}.{}",
                media_kind_slug(media.kind()),
                extension_for_mime(&mime_type)
            )
        });
    let upload = UploadedFile {
        filename,
        mime_type,
        data,
        prompt: prompt.to_string(),
    };
    validate_whatsapp_media_upload(&upload, max_media_bytes)?;
    Ok(upload)
}

fn validate_whatsapp_media_upload(
    upload: &UploadedFile,
    max_media_bytes: u64,
) -> Result<(), IronclawError> {
    if upload.data.len() as u64 > max_media_bytes {
        return Err(IronclawError::new(format!(
            "media exceeds {} byte upload limit",
            max_media_bytes
        )));
    }
    let valid_filename = StdPath::new(&upload.filename)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| !name.is_empty() && name != "." && name != "..");
    if !valid_filename {
        return Err(IronclawError::new("uploaded filename is invalid"));
    }
    Ok(())
}

fn media_kind_slug(kind: WhatsAppMediaKind) -> &'static str {
    match kind {
        WhatsAppMediaKind::Image => "image",
        WhatsAppMediaKind::Video => "video",
        WhatsAppMediaKind::Audio => "audio",
        WhatsAppMediaKind::Document => "document",
        WhatsAppMediaKind::Sticker => "sticker",
    }
}

fn extension_for_mime(mime_type: &str) -> &'static str {
    match mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "video/mp4" => "mp4",
        "video/quicktime" => "mov",
        "audio/ogg" | "audio/opus" => "ogg",
        "audio/mpeg" => "mp3",
        "audio/mp4" | "audio/aac" => "m4a",
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        _ => "bin",
    }
}

/// Decide whether an incoming message should reach the agent, and if so
/// return the conversation JID to reply to.
///
/// Default behavior is intentionally narrow because the bot runs as a linked
/// device on a personal account: the owner's self-chat and allowlisted direct
/// messages only. Groups are ignored unless their exact group JID appears in
/// `whatsapp.groups`; when `require_mention` is enabled, group messages must
/// mention the linked account or reply to one of its messages.
pub fn admit_message(
    config: &HostWhatsAppConfig,
    msg: &wa::Message,
    info: &MessageInfo,
    own_pn: Option<&Jid>,
    own_lid: Option<&Jid>,
) -> Option<String> {
    let source = &info.source;
    let chat = &source.chat;
    if chat.is_broadcast_list()
        || chat.is_status_broadcast()
        || source.broadcast_list_owner.is_some()
    {
        return None;
    }

    if source.is_group || chat.is_group() {
        if source.is_from_me {
            return None;
        }
        if !is_group_allowlisted(config, chat) {
            tracing::debug!(
                "whatsapp group message ignored from {} (group is not on whatsapp.groups)",
                chat.to_non_ad()
            );
            return None;
        }
        if config.require_mention {
            let context = extract_context_info(msg)?;
            if !context_mentions_or_replies_to_bot(context, own_pn, own_lid) {
                return None;
            }
        }
        return Some(chat.to_non_ad().to_string());
    }

    if source.is_from_me {
        let is_self_chat = own_pn.is_some_and(|pn| chat.is_same_user_as(pn))
            || own_lid.is_some_and(|lid| chat.is_same_user_as(lid));
        if is_self_chat && config.self_chat_enabled {
            return Some(chat.to_non_ad().to_string());
        }
        return None;
    }

    let candidates = [Some(&source.sender), source.sender_alt.as_ref()];
    if candidates.into_iter().flatten().any(|jid| {
        is_allowlisted(config, jid.user_base()) || is_owner_number(config, jid.user_base())
    }) {
        return Some(chat.to_non_ad().to_string());
    }
    tracing::debug!(
        "whatsapp message ignored from {} (not on allowlist)",
        source.sender
    );
    None
}

pub(crate) fn is_group_allowlisted(config: &HostWhatsAppConfig, chat: &Jid) -> bool {
    let full = normalize_group_reference(&chat.to_non_ad().to_string());
    let bare = normalize_group_reference(chat.user_base());
    config.groups.iter().any(|allowed| {
        let normalized = normalize_group_reference(allowed);
        !normalized.is_empty() && (normalized == full || normalized == bare)
    })
}

fn normalize_group_reference(value: &str) -> String {
    value
        .trim()
        .to_ascii_lowercase()
        .trim_end_matches("@g.us")
        .trim()
        .to_string()
}

fn context_mentions_or_replies_to_bot(
    context: &wa::ContextInfo,
    own_pn: Option<&Jid>,
    own_lid: Option<&Jid>,
) -> bool {
    context
        .mentioned_jid
        .iter()
        .any(|mentioned| jid_or_user_matches_owner(mentioned, own_pn, own_lid))
        || context
            .participant
            .as_deref()
            .is_some_and(|participant| jid_or_user_matches_owner(participant, own_pn, own_lid))
}

fn jid_or_user_matches_owner(value: &str, own_pn: Option<&Jid>, own_lid: Option<&Jid>) -> bool {
    if let Ok(jid) = value.parse::<Jid>() {
        return own_pn.is_some_and(|pn| jid.is_same_user_as(pn))
            || own_lid.is_some_and(|lid| jid.is_same_user_as(lid));
    }
    let normalized = normalize_number(value);
    own_pn.is_some_and(|pn| normalize_number(pn.user_base()) == normalized)
        || own_lid.is_some_and(|lid| normalize_number(lid.user_base()) == normalized)
}

/// Exact match of a JID user part against the allowlist. Entries may be
/// phone numbers in any common format ("+1 555-123-4567") or LID user ids.
pub(crate) fn is_owner_number(config: &HostWhatsAppConfig, user: &str) -> bool {
    let user = normalize_number(user);
    !user.is_empty()
        && config
            .owner_numbers
            .iter()
            .any(|owner| normalize_number(owner) == user)
}

/// True for a direct (non-group) message sent by one of the owner's other
/// numbers. Checks both the phone-number and LID forms of the sender.
pub(crate) fn is_owner_sender(config: &HostWhatsAppConfig, info: &MessageInfo) -> bool {
    let source = &info.source;
    if source.is_from_me || source.is_group || source.chat.is_group() {
        return false;
    }
    [Some(&source.sender), source.sender_alt.as_ref()]
        .into_iter()
        .flatten()
        .any(|jid| is_owner_number(config, jid.user_base()))
}

pub(crate) fn is_allowlisted(config: &HostWhatsAppConfig, user: &str) -> bool {
    let user = normalize_number(user);
    !user.is_empty()
        && config
            .allowlist
            .iter()
            .any(|allowed| normalize_number(allowed) == user)
}

fn normalize_number(value: &str) -> String {
    value
        .split('@')
        .next()
        .unwrap_or(value)
        .chars()
        .filter(|c| !matches!(c, ' ' | '-' | '+' | '(' | ')'))
        .collect()
}

/// Check if WhatsApp should be enabled.
pub fn should_enable_whatsapp(config: &common::config::HostConfig) -> bool {
    if std::env::args().any(|arg| arg == "--whatsapp") {
        return true;
    }
    config.whatsapp.enabled
}

/// Phone number for code pairing, digits only. `WHATSAPP_PAIR_PHONE` wins over
/// `whatsapp.pair_phone_number`; anything shorter than 8 digits is ignored.
fn resolve_pair_phone_number(config: &HostWhatsAppConfig) -> Option<String> {
    let raw = std::env::var("WHATSAPP_PAIR_PHONE")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| config.pair_phone_number.clone())?;
    let digits = raw.chars().filter(char::is_ascii_digit).collect::<String>();
    if digits.len() < 8 {
        tracing::warn!("whatsapp pair phone number ignored: too short");
        return None;
    }
    Some(digits)
}

fn format_pairing_code(code: &str) -> String {
    if code.len() == 8 && code.is_ascii() {
        format!("{}-{}", &code[..4], &code[4..])
    } else {
        code.to_string()
    }
}

fn resolve_session_dir(config: &HostWhatsAppConfig) -> PathBuf {
    if let Ok(value) = std::env::var("WHATSAPP_SESSION_PATH") {
        if !value.trim().is_empty() {
            return PathBuf::from(value);
        }
    }
    PathBuf::from(&config.session_dir)
}

fn session_db_path(session_dir: &StdPath) -> PathBuf {
    if session_dir.extension().is_some_and(|ext| ext == "db") {
        return session_dir.to_path_buf();
    }
    session_dir.join("session.db")
}

#[derive(Clone, Debug)]
enum AuthState {
    Starting,
    QrShown,
    Paired,
    Connected,
    PairFailed(String),
}

/// Convert model-flavored markdown into WhatsApp's small formatting set.
pub fn markdown_to_whatsapp(markdown: &str) -> String {
    let mut output = Vec::new();
    let mut in_code_block = false;
    for line in markdown.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            output.push("```".to_string());
            in_code_block = !in_code_block;
            continue;
        }
        if in_code_block {
            output.push(line.to_string());
            continue;
        }
        if let Some(heading) = trimmed
            .strip_prefix("### ")
            .or_else(|| trimmed.strip_prefix("## "))
            .or_else(|| trimmed.strip_prefix("# "))
        {
            output.push(format!("*{}*", convert_inline_markup(heading)));
            continue;
        }
        output.push(convert_inline_markup(line));
    }
    let mut rendered = output.join("\n");
    if in_code_block && !rendered.ends_with("```") {
        rendered.push_str("\n```");
    }
    rendered
}

fn convert_inline_markup(input: &str) -> String {
    let mut output = String::new();
    let mut remaining = input;
    while !remaining.is_empty() {
        if let Some(rest) = remaining.strip_prefix("**") {
            if let Some(end) = rest.find("**") {
                output.push('*');
                output.push_str(&convert_inline_markup(&rest[..end]));
                output.push('*');
                remaining = &rest[end + 2..];
                continue;
            }
        }
        if let Some(rest) = remaining.strip_prefix("~~") {
            if let Some(end) = rest.find("~~") {
                output.push('~');
                output.push_str(&convert_inline_markup(&rest[..end]));
                output.push('~');
                remaining = &rest[end + 2..];
                continue;
            }
        }
        if let Some(rest) = remaining.strip_prefix('`') {
            if let Some(end) = rest.find('`') {
                output.push('`');
                output.push_str(&rest[..end]);
                output.push('`');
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
                        output.push_str(&convert_inline_markup(&label[..label_end]));
                        output.push_str(" (");
                        output.push_str(url);
                        output.push(')');
                        remaining = &label[url_start + url_end + 1..];
                        continue;
                    }
                }
            }
        }
        if let Some(rest) = remaining.strip_prefix('*') {
            if !rest.starts_with('*') {
                if let Some(end) = rest.find('*') {
                    output.push('_');
                    output.push_str(&convert_inline_markup(&rest[..end]));
                    output.push('_');
                    remaining = &rest[end + 1..];
                    continue;
                }
            }
        }
        if let Some(rest) = remaining.strip_prefix('_') {
            if let Some(end) = rest.find('_') {
                output.push('_');
                output.push_str(&convert_inline_markup(&rest[..end]));
                output.push('_');
                remaining = &rest[end + 1..];
                continue;
            }
        }
        let Some(character) = remaining.chars().next() else {
            break;
        };
        output.push(character);
        remaining = &remaining[character.len_utf8()..];
    }
    output
}

/// Send a text message to a WhatsApp JID.
pub async fn send_whatsapp_message(
    client: &Client,
    recipient_jid: &str,
    text: &str,
) -> Result<(), IronclawError> {
    send_whatsapp_message_with_reply(client, recipient_jid, text, None).await
}

pub async fn send_whatsapp_message_with_reply(
    client: &Client,
    recipient_jid: &str,
    text: &str,
    reply: Option<&ReplyReference>,
) -> Result<(), IronclawError> {
    let jid: Jid = recipient_jid
        .parse()
        .map_err(|err| IronclawError::new(format!("whatsapp jid parse failed: {err}")))?;
    let message = build_whatsapp_text_message(text, reply);
    let id = client
        .send_message(jid, message)
        .await
        .map_err(|err| IronclawError::new(format!("whatsapp send failed: {err}")))?;
    remember_sent_id(id);
    Ok(())
}

fn build_whatsapp_text_message(text: &str, reply: Option<&ReplyReference>) -> wa::Message {
    if let Some(reply) = reply {
        return wa::Message {
            extended_text_message: Some(Box::new(wa::message::ExtendedTextMessage {
                text: Some(text.to_string()),
                context_info: Some(Box::new(reply_context_info(reply))),
                ..Default::default()
            })),
            ..Default::default()
        };
    }
    wa::Message {
        conversation: Some(text.to_string()),
        ..Default::default()
    }
}

fn reply_context_info(reply: &ReplyReference) -> wa::ContextInfo {
    wa::ContextInfo {
        stanza_id: non_empty(reply.message_id.clone()),
        participant: non_empty(reply.sender_id.clone()),
        remote_jid: non_empty(reply.conversation_id.clone()),
        quoted_message: reply.quoted_text.as_ref().map(|text| {
            Box::new(wa::Message {
                conversation: Some(text.clone()),
                ..Default::default()
            })
        }),
        ..Default::default()
    }
}

fn non_empty(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

/// Build an emoji reaction to `message_id` in `chat_jid`. An empty `emoji`
/// removes the linked account's earlier reaction to that message.
///
/// `participant_jid` is the original author and is only meaningful for
/// messages authored by someone else in a group chat; WhatsApp ignores it otherwise.
pub(crate) fn build_reaction_message(
    chat_jid: &str,
    message_id: &str,
    participant_jid: Option<&str>,
    is_from_me: bool,
    emoji: &str,
    sender_timestamp_ms: i64,
) -> wa::Message {
    let participant = participant_jid
        .map(str::trim)
        .filter(|jid| !jid.is_empty() && !is_from_me)
        .map(str::to_string);
    wa::Message {
        reaction_message: Some(wa::message::ReactionMessage {
            key: Some(wa::MessageKey {
                remote_jid: Some(chat_jid.to_string()),
                from_me: Some(is_from_me),
                id: Some(message_id.to_string()),
                participant,
            }),
            text: Some(emoji.trim().to_string()),
            sender_timestamp_ms: Some(sender_timestamp_ms),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Send (or, with an empty emoji, remove) an emoji reaction to a message.
pub async fn send_whatsapp_reaction(
    client: &Client,
    recipient_jid: &str,
    message_id: &str,
    participant_jid: Option<&str>,
    is_from_me: bool,
    emoji: &str,
) -> Result<(), IronclawError> {
    if message_id.trim().is_empty() {
        return Err(IronclawError::new(
            "whatsapp reaction requires a target message id",
        ));
    }
    let jid: Jid = recipient_jid
        .parse()
        .map_err(|err| IronclawError::new(format!("whatsapp jid parse failed: {err}")))?;
    let message = build_reaction_message(
        &jid.to_non_ad().to_string(),
        message_id.trim(),
        participant_jid,
        is_from_me,
        emoji,
        chrono::Utc::now().timestamp_millis(),
    );
    let id = client
        .send_message(jid, message)
        .await
        .map_err(|err| IronclawError::new(format!("whatsapp reaction failed: {err}")))?;
    remember_sent_id(id);
    Ok(())
}

pub async fn send_whatsapp_typing(
    client: &Client,
    recipient_jid: &str,
    active: bool,
) -> Result<(), IronclawError> {
    let jid: Jid = recipient_jid
        .parse()
        .map_err(|err| IronclawError::new(format!("whatsapp jid parse failed: {err}")))?;
    if active {
        client
            .chatstate()
            .send_composing(&jid)
            .await
            .map_err(|err| IronclawError::new(format!("whatsapp composing presence failed: {err}")))
    } else {
        client
            .chatstate()
            .send_paused(&jid)
            .await
            .map_err(|err| IronclawError::new(format!("whatsapp paused presence failed: {err}")))
    }
}

fn build_read_receipt_node(info: &MessageInfo) -> Option<Node> {
    if info.source.is_from_me {
        return None;
    }
    let mut attrs = HashMap::new();
    attrs.insert("to".to_string(), info.source.chat.to_non_ad().to_string());
    attrs.insert("type".to_string(), "read".to_string());
    attrs.insert("id".to_string(), info.id.clone());
    attrs.insert("t".to_string(), chrono::Utc::now().timestamp().to_string());
    if info.source.is_group {
        attrs.insert(
            "participant".to_string(),
            info.source.sender.to_non_ad().to_string(),
        );
    }
    Some(NodeBuilder::new("receipt").attrs(attrs).build())
}

pub async fn mark_whatsapp_read(client: &Client, info: &MessageInfo) -> Result<(), IronclawError> {
    let Some(node) = build_read_receipt_node(info) else {
        return Ok(());
    };
    client
        .send_node(node)
        .await
        .map_err(|err| IronclawError::new(format!("whatsapp read receipt failed: {err}")))
}

fn normalized_mime(mime_type: &str) -> String {
    mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// WebP images are sent as WhatsApp stickers.
pub fn is_sticker_mime(mime_type: &str) -> bool {
    normalized_mime(mime_type) == "image/webp"
}

pub fn whatsapp_media_type_for_mime(mime_type: &str) -> MediaType {
    let mime = normalized_mime(mime_type);
    if is_sticker_mime(&mime) {
        MediaType::Sticker
    } else if matches!(mime.as_str(), "image/jpeg" | "image/png") {
        MediaType::Image
    } else if mime.starts_with("video/") {
        MediaType::Video
    } else if mime.starts_with("audio/") {
        MediaType::Audio
    } else {
        // WhatsApp image messages are reliably rendered as JPEG/PNG and
        // stickers as WebP. Other image formats (notably SVG) are safer as
        // document attachments.
        MediaType::Document
    }
}

fn validate_outbound_artifact(
    artifact: &Artifact,
    max_media_bytes: u64,
) -> Result<String, IronclawError> {
    if artifact.data.len() as u64 > max_media_bytes {
        return Err(IronclawError::new(format!(
            "artifact exceeds {} byte WhatsApp media limit",
            max_media_bytes
        )));
    }
    StdPath::new(&artifact.filename)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty() && *name != "." && *name != "..")
        .map(str::to_string)
        .ok_or_else(|| IronclawError::new("artifact filename is invalid"))
}

pub async fn send_whatsapp_artifact(
    client: &Client,
    recipient_jid: &str,
    artifact: &Artifact,
    reply: Option<&ReplyReference>,
    max_media_bytes: u64,
) -> Result<(), IronclawError> {
    let filename = validate_outbound_artifact(artifact, max_media_bytes)?;
    let jid: Jid = recipient_jid
        .parse()
        .map_err(|err| IronclawError::new(format!("whatsapp jid parse failed: {err}")))?;
    let media_type = whatsapp_media_type_for_mime(&artifact.mime_type);
    let upload = client
        .upload(artifact.data.clone(), media_type)
        .await
        .map_err(|err| IronclawError::new(format!("whatsapp media upload failed: {err}")))?;
    let caption = markdown_to_whatsapp(&artifact.caption)
        .chars()
        .take(1024)
        .collect::<String>();
    let context_info = reply.map(|reply| Box::new(reply_context_info(reply)));
    let mime_type = if artifact.mime_type.trim().is_empty() {
        "application/octet-stream".to_string()
    } else {
        artifact.mime_type.clone()
    };
    let message = build_artifact_media_message(
        media_type,
        upload,
        mime_type,
        filename,
        &caption,
        context_info,
    );
    let id = client
        .send_message(jid, message)
        .await
        .map_err(|err| IronclawError::new(format!("whatsapp media send failed: {err}")))?;
    remember_sent_id(id);
    // Audio notes and stickers cannot carry a caption; send it as a follow-up.
    if matches!(media_type, MediaType::Audio | MediaType::Sticker)
        && !artifact.caption.trim().is_empty()
    {
        send_whatsapp_message_with_reply(client, recipient_jid, &caption, reply).await?;
    }
    Ok(())
}

fn build_artifact_media_message(
    media_type: MediaType,
    upload: whatsapp_rust::upload::UploadResponse,
    mime_type: String,
    filename: String,
    caption: &str,
    context_info: Option<Box<wa::ContextInfo>>,
) -> wa::Message {
    match media_type {
        MediaType::Image => wa::Message {
            image_message: Some(Box::new(wa::message::ImageMessage {
                url: Some(upload.url),
                direct_path: Some(upload.direct_path),
                media_key: Some(upload.media_key),
                file_enc_sha256: Some(upload.file_enc_sha256),
                file_sha256: Some(upload.file_sha256),
                file_length: Some(upload.file_length),
                mimetype: Some(mime_type),
                caption: non_empty(caption.to_string()),
                context_info,
                ..Default::default()
            })),
            ..Default::default()
        },
        MediaType::Video => wa::Message {
            video_message: Some(Box::new(wa::message::VideoMessage {
                url: Some(upload.url),
                direct_path: Some(upload.direct_path),
                media_key: Some(upload.media_key),
                file_enc_sha256: Some(upload.file_enc_sha256),
                file_sha256: Some(upload.file_sha256),
                file_length: Some(upload.file_length),
                mimetype: Some(mime_type),
                caption: non_empty(caption.to_string()),
                context_info,
                ..Default::default()
            })),
            ..Default::default()
        },
        MediaType::Audio => wa::Message {
            audio_message: Some(Box::new(wa::message::AudioMessage {
                url: Some(upload.url),
                direct_path: Some(upload.direct_path),
                media_key: Some(upload.media_key),
                file_enc_sha256: Some(upload.file_enc_sha256),
                file_sha256: Some(upload.file_sha256),
                file_length: Some(upload.file_length),
                mimetype: Some(mime_type),
                ptt: Some(false),
                context_info,
                ..Default::default()
            })),
            ..Default::default()
        },
        MediaType::Sticker => wa::Message {
            sticker_message: Some(Box::new(wa::message::StickerMessage {
                url: Some(upload.url),
                direct_path: Some(upload.direct_path),
                media_key: Some(upload.media_key),
                file_enc_sha256: Some(upload.file_enc_sha256),
                file_sha256: Some(upload.file_sha256),
                file_length: Some(upload.file_length),
                mimetype: Some("image/webp".to_string()),
                media_key_timestamp: Some(chrono::Utc::now().timestamp()),
                context_info,
                ..Default::default()
            })),
            ..Default::default()
        },
        _ => wa::Message {
            document_message: Some(Box::new(wa::message::DocumentMessage {
                url: Some(upload.url),
                direct_path: Some(upload.direct_path),
                media_key: Some(upload.media_key),
                file_enc_sha256: Some(upload.file_enc_sha256),
                file_sha256: Some(upload.file_sha256),
                file_length: Some(upload.file_length),
                mimetype: Some(mime_type),
                file_name: Some(filename),
                caption: non_empty(caption.to_string()),
                context_info,
                ..Default::default()
            })),
            ..Default::default()
        },
    }
}

fn user_error_detail(err: &IronclawError) -> String {
    let raw = err.to_string();
    raw.strip_prefix("ironclawd error: ")
        .unwrap_or(&raw)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pair_phone_number_is_digits_only_and_formats_code() {
        let config = HostWhatsAppConfig {
            pair_phone_number: Some("+91 98765-43210".to_string()),
            ..Default::default()
        };
        std::env::remove_var("WHATSAPP_PAIR_PHONE");
        assert_eq!(
            resolve_pair_phone_number(&config).as_deref(),
            Some("919876543210")
        );
        let short = HostWhatsAppConfig {
            pair_phone_number: Some("12345".to_string()),
            ..Default::default()
        };
        assert_eq!(resolve_pair_phone_number(&short), None);
        assert_eq!(format_pairing_code("ABCD1234"), "ABCD-1234");
    }

    fn info(chat: &str, sender: &str, is_from_me: bool, is_group: bool) -> MessageInfo {
        let mut info = MessageInfo::default();
        info.source.chat = chat.parse().expect("chat jid");
        info.source.sender = sender.parse().expect("sender jid");
        info.source.is_from_me = is_from_me;
        info.source.is_group = is_group;
        info
    }

    fn own_pn() -> Jid {
        "15550000000@s.whatsapp.net".parse().expect("own jid")
    }

    fn own_lid() -> Jid {
        "123456789012345@lid".parse().expect("own lid")
    }

    fn text_message(text: &str) -> wa::Message {
        wa::Message {
            conversation: Some(text.to_string()),
            ..Default::default()
        }
    }

    fn mention_message(mentioned: &str) -> wa::Message {
        wa::Message {
            extended_text_message: Some(Box::new(wa::message::ExtendedTextMessage {
                text: Some("hello".to_string()),
                context_info: Some(Box::new(wa::ContextInfo {
                    mentioned_jid: vec![mentioned.to_string()],
                    ..Default::default()
                })),
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    #[test]
    fn pairing_qr_file_is_private_even_when_rewritten() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("pairing-qr.txt");
        std::fs::write(&path, "old").expect("write existing qr file");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
            .expect("loosen permissions");
        write_private_file(&path, "qr-secret");
        let mode = std::fs::metadata(&path)
            .expect("qr metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(
            std::fs::read_to_string(&path).expect("qr contents"),
            "qr-secret"
        );
    }

    #[test]
    fn read_receipt_uses_chat_and_group_participant() {
        let mut direct = info(
            "15551234567@s.whatsapp.net",
            "15551234567:4@s.whatsapp.net",
            false,
            false,
        );
        direct.id = "message-1".to_string();
        let node = build_read_receipt_node(&direct).expect("direct receipt");
        assert_eq!(node.tag, "receipt");
        assert_eq!(
            node.attrs.get("to").map(String::as_str),
            Some("15551234567@s.whatsapp.net")
        );
        assert_eq!(node.attrs.get("type").map(String::as_str), Some("read"));
        assert_eq!(node.attrs.get("id").map(String::as_str), Some("message-1"));
        assert!(node.attrs.get("t").is_some_and(|value| !value.is_empty()));
        assert!(!node.attrs.contains_key("participant"));

        let mut group = info(
            "120363000000000000@g.us",
            "15551234567:4@s.whatsapp.net",
            false,
            true,
        );
        group.id = "message-2".to_string();
        let node = build_read_receipt_node(&group).expect("group receipt");
        assert_eq!(
            node.attrs.get("participant").map(String::as_str),
            Some("15551234567@s.whatsapp.net")
        );

        let own = info(
            "15550000000@s.whatsapp.net",
            "15550000000:3@s.whatsapp.net",
            true,
            false,
        );
        assert!(build_read_receipt_node(&own).is_none());
    }

    #[test]
    fn admits_self_chat_only_when_enabled() {
        let msg = info(
            "15550000000@s.whatsapp.net",
            "15550000000:3@s.whatsapp.net",
            true,
            false,
        );
        let message = text_message("hello");
        let enabled = HostWhatsAppConfig::default();
        assert_eq!(
            admit_message(&enabled, &message, &msg, Some(&own_pn()), None),
            Some("15550000000@s.whatsapp.net".to_string())
        );
        let disabled = HostWhatsAppConfig {
            self_chat_enabled: false,
            ..Default::default()
        };
        assert_eq!(
            admit_message(&disabled, &message, &msg, Some(&own_pn()), None),
            None
        );
    }

    #[test]
    fn ignores_owner_messages_to_other_people() {
        let msg = info(
            "15551234567@s.whatsapp.net",
            "15550000000@s.whatsapp.net",
            true,
            false,
        );
        let config = HostWhatsAppConfig {
            allowlist: vec!["+15551234567".to_string()],
            ..Default::default()
        };
        assert_eq!(
            admit_message(&config, &text_message("hello"), &msg, Some(&own_pn()), None),
            None
        );
    }

    #[test]
    fn owner_numbers_are_admitted_and_marked_as_owner() {
        let config = HostWhatsAppConfig {
            owner_numbers: vec!["+44 7700 900123".to_string()],
            ..Default::default()
        };
        let owner_dm = info(
            "447700900123@s.whatsapp.net",
            "447700900123@s.whatsapp.net",
            false,
            false,
        );
        assert_eq!(
            admit_message(
                &config,
                &text_message("hello"),
                &owner_dm,
                Some(&own_pn()),
                None
            ),
            Some("447700900123@s.whatsapp.net".to_string())
        );
        assert!(is_owner_sender(&config, &owner_dm));

        let stranger = info(
            "15551234567@s.whatsapp.net",
            "15551234567@s.whatsapp.net",
            false,
            false,
        );
        assert!(!is_owner_sender(&config, &stranger));
        assert_eq!(
            admit_message(
                &config,
                &text_message("hello"),
                &stranger,
                Some(&own_pn()),
                None
            ),
            None
        );
    }

    #[test]
    fn ignores_strangers_with_empty_allowlist() {
        let msg = info(
            "15551234567@s.whatsapp.net",
            "15551234567@s.whatsapp.net",
            false,
            false,
        );
        let config = HostWhatsAppConfig::default();
        assert_eq!(
            admit_message(&config, &text_message("hello"), &msg, Some(&own_pn()), None),
            None
        );
    }

    #[test]
    fn admits_allowlisted_direct_messages_exactly() {
        let msg = info(
            "15551234567@s.whatsapp.net",
            "15551234567@s.whatsapp.net",
            false,
            false,
        );
        let config = HostWhatsAppConfig {
            allowlist: vec!["+1 555-123-4567".to_string()],
            ..Default::default()
        };
        assert_eq!(
            admit_message(&config, &text_message("hello"), &msg, Some(&own_pn()), None),
            Some("15551234567@s.whatsapp.net".to_string())
        );
        let prefix_only = HostWhatsAppConfig {
            allowlist: vec!["1555".to_string()],
            ..Default::default()
        };
        assert_eq!(
            admit_message(
                &prefix_only,
                &text_message("hello"),
                &msg,
                Some(&own_pn()),
                None
            ),
            None
        );
    }

    #[test]
    fn groups_are_rejected_by_default_even_from_allowlisted_senders() {
        let msg = info(
            "120363000000000000@g.us",
            "15551234567@s.whatsapp.net",
            false,
            true,
        );
        let config = HostWhatsAppConfig {
            allowlist: vec!["15551234567".to_string()],
            ..Default::default()
        };
        assert_eq!(
            admit_message(&config, &text_message("hello"), &msg, Some(&own_pn()), None),
            None
        );
    }

    #[test]
    fn allowlisted_group_requires_own_mention() {
        let msg = info(
            "120363000000000000@g.us",
            "15551234567@s.whatsapp.net",
            false,
            true,
        );
        let config = HostWhatsAppConfig {
            groups: vec!["120363000000000000@g.us".to_string()],
            ..Default::default()
        };
        assert_eq!(
            admit_message(&config, &text_message("hello"), &msg, Some(&own_pn()), None),
            None
        );
        let mention = mention_message("15550000000@s.whatsapp.net");
        assert_eq!(
            admit_message(&config, &mention, &msg, Some(&own_pn()), None),
            Some("120363000000000000@g.us".to_string())
        );
    }

    #[test]
    fn allowlisted_group_accepts_reply_to_bot() {
        let msg = info(
            "120363000000000000@g.us",
            "15551234567@s.whatsapp.net",
            false,
            true,
        );
        let config = HostWhatsAppConfig {
            groups: vec!["120363000000000000".to_string()],
            ..Default::default()
        };
        let reply = wa::Message {
            extended_text_message: Some(Box::new(wa::message::ExtendedTextMessage {
                text: Some("reply".to_string()),
                context_info: Some(Box::new(wa::ContextInfo {
                    participant: Some("15550000000@s.whatsapp.net".to_string()),
                    ..Default::default()
                })),
                ..Default::default()
            })),
            ..Default::default()
        };
        assert_eq!(
            admit_message(&config, &reply, &msg, Some(&own_pn()), None),
            Some("120363000000000000@g.us".to_string())
        );
    }

    #[test]
    fn allowlisted_group_accepts_lid_mention_and_rejects_other_mentions() {
        let msg = info(
            "120363000000000000@g.us",
            "15551234567@s.whatsapp.net",
            false,
            true,
        );
        let config = HostWhatsAppConfig {
            groups: vec!["120363000000000000@g.us".to_string()],
            ..Default::default()
        };
        let lid_mention = mention_message("123456789012345@lid");
        assert_eq!(
            admit_message(
                &config,
                &lid_mention,
                &msg,
                Some(&own_pn()),
                Some(&own_lid())
            ),
            Some("120363000000000000@g.us".to_string())
        );
        let other_mention = mention_message("15559999999@s.whatsapp.net");
        assert_eq!(
            admit_message(
                &config,
                &other_mention,
                &msg,
                Some(&own_pn()),
                Some(&own_lid())
            ),
            None
        );
    }

    #[test]
    fn allowlisted_group_detects_mentions_on_media_context() {
        let msg = info(
            "120363000000000000@g.us",
            "15551234567@s.whatsapp.net",
            false,
            true,
        );
        let config = HostWhatsAppConfig {
            groups: vec!["120363000000000000@g.us".to_string()],
            ..Default::default()
        };
        let image_mention = wa::Message {
            image_message: Some(Box::new(wa::message::ImageMessage {
                caption: Some("look at this".to_string()),
                context_info: Some(Box::new(wa::ContextInfo {
                    mentioned_jid: vec!["15550000000@s.whatsapp.net".to_string()],
                    ..Default::default()
                })),
                ..Default::default()
            })),
            ..Default::default()
        };
        assert_eq!(
            admit_message(&config, &image_mention, &msg, Some(&own_pn()), None),
            Some("120363000000000000@g.us".to_string())
        );
    }

    #[test]
    fn direct_allowlist_checks_sender_alt_lid() {
        let mut msg = info(
            "123456789012345@lid",
            "15551234567@s.whatsapp.net",
            false,
            false,
        );
        msg.source.sender_alt = Some("123456789012345@lid".parse().expect("sender alt"));
        let config = HostWhatsAppConfig {
            allowlist: vec!["123456789012345".to_string()],
            ..Default::default()
        };
        assert_eq!(
            admit_message(&config, &text_message("hello"), &msg, Some(&own_pn()), None),
            Some("123456789012345@lid".to_string())
        );
    }

    #[test]
    fn allowlisted_group_never_admits_bot_echoes() {
        let config = HostWhatsAppConfig {
            groups: vec!["120363000000000000@g.us".to_string()],
            require_mention: false,
            ..Default::default()
        };
        let msg = wa::Message {
            conversation: Some("bot echo".to_string()),
            ..Default::default()
        };
        let own = own_pn();
        let info = info(
            "120363000000000000@g.us",
            "15550000000@s.whatsapp.net",
            true,
            true,
        );
        assert!(
            admit_message(&config, &msg, &info, Some(&own), None).is_none(),
            "bot-authored group echoes must never be re-ingested"
        );
    }

    #[test]
    fn group_require_mention_can_be_disabled() {
        let msg = info(
            "120363000000000000@g.us",
            "15551234567@s.whatsapp.net",
            false,
            true,
        );
        let config = HostWhatsAppConfig {
            groups: vec!["120363000000000000@g.us".to_string()],
            require_mention: false,
            ..Default::default()
        };
        assert_eq!(
            admit_message(&config, &text_message("hello"), &msg, Some(&own_pn()), None),
            Some("120363000000000000@g.us".to_string())
        );
    }

    #[test]
    fn parse_message_conversation_text() {
        let msg = text_message("hello");
        assert_eq!(extract_text_from_message(&msg), Some("hello".to_string()));
    }

    #[test]
    fn parse_message_extended_text() {
        let msg = wa::Message {
            extended_text_message: Some(Box::new(wa::message::ExtendedTextMessage {
                text: Some("hello ext".to_string()),
                ..Default::default()
            })),
            ..Default::default()
        };
        assert_eq!(
            extract_text_from_message(&msg),
            Some("hello ext".to_string())
        );
    }

    #[test]
    fn parse_media_caption_as_text() {
        let msg = wa::Message {
            image_message: Some(Box::new(wa::message::ImageMessage {
                caption: Some("caption".to_string()),
                ..Default::default()
            })),
            ..Default::default()
        };
        assert_eq!(extract_text_from_message(&msg), Some("caption".to_string()));
    }

    #[test]
    fn document_with_caption_wrapper_exposes_media_and_caption() {
        let message = wa::Message {
            document_with_caption_message: Some(Box::new(wa::message::FutureProofMessage {
                message: Some(Box::new(wa::Message {
                    document_message: Some(Box::new(wa::message::DocumentMessage {
                        caption: Some("quarterly report".to_string()),
                        mimetype: Some("application/pdf".to_string()),
                        title: Some("report.pdf".to_string()),
                        file_length: Some(128),
                        ..Default::default()
                    })),
                    ..Default::default()
                })),
            })),
            ..Default::default()
        };
        assert_eq!(
            extract_text_from_message(&message).as_deref(),
            Some("quarterly report")
        );
        let media = extract_media_from_message(&message).expect("document media");
        assert_eq!(media.kind(), WhatsAppMediaKind::Document);
        assert_eq!(media.caption(), Some("quarterly report"));
    }

    #[test]
    fn extracts_audio_media_metadata() {
        let msg = wa::Message {
            audio_message: Some(Box::new(wa::message::AudioMessage {
                mimetype: Some("audio/ogg; codecs=opus".to_string()),
                file_length: Some(1024),
                ptt: Some(true),
                ..Default::default()
            })),
            ..Default::default()
        };
        let media = extract_media_from_message(&msg).expect("audio media");
        assert_eq!(media.kind(), WhatsAppMediaKind::Audio);
        assert_eq!(media.mime_type(), Some("audio/ogg; codecs=opus"));
        assert_eq!(media.file_length(), Some(1024));
        assert_eq!(
            default_media_prompt(media.kind()),
            "Transcribe this voice note and respond to it."
        );
    }

    #[test]
    fn media_filename_validation_rejects_oversize_and_invalid_names() {
        let upload = UploadedFile {
            filename: "report.pdf".to_string(),
            mime_type: "application/pdf".to_string(),
            data: vec![0; 11],
            prompt: String::new(),
        };
        assert!(validate_whatsapp_media_upload(&upload, 10).is_err());
        assert!(validate_whatsapp_media_upload(&upload, 11).is_ok());
        for filename in ["", ".", ".."] {
            let invalid = UploadedFile {
                filename: filename.to_string(),
                ..upload.clone()
            };
            assert!(validate_whatsapp_media_upload(&invalid, 11).is_err());
        }
    }

    #[test]
    fn mime_extension_handles_parameters() {
        assert_eq!(extension_for_mime("audio/ogg; codecs=opus"), "ogg");
        assert_eq!(extension_for_mime("image/png"), "png");
        assert_eq!(extension_for_mime("application/octet-stream"), "bin");
    }

    #[test]
    fn extracts_video_note_media_metadata() {
        let msg = wa::Message {
            ptv_message: Some(Box::new(wa::message::VideoMessage {
                mimetype: Some("video/mp4".to_string()),
                file_length: Some(128),
                ..Default::default()
            })),
            ..Default::default()
        };
        let media = extract_media_from_message(&msg).expect("video note media");
        assert_eq!(media.kind(), WhatsAppMediaKind::Video);
        assert_eq!(media.mime_type(), Some("video/mp4"));
        assert_eq!(media.file_length(), Some(128));
    }

    #[test]
    fn extracts_document_media_metadata() {
        let msg = wa::Message {
            document_message: Some(Box::new(wa::message::DocumentMessage {
                file_name: Some("report.pdf".to_string()),
                mimetype: Some("application/pdf".to_string()),
                file_length: Some(42),
                ..Default::default()
            })),
            ..Default::default()
        };
        let media = extract_media_from_message(&msg).expect("document media");
        assert_eq!(media.kind(), WhatsAppMediaKind::Document);
        assert_eq!(media.file_name(), Some("report.pdf"));
        assert_eq!(media.mime_type(), Some("application/pdf"));
        assert_eq!(media.file_length(), Some(42));
    }

    #[test]
    fn parse_message_missing_text() {
        let msg = wa::Message::default();
        assert_eq!(extract_text_from_message(&msg), None);
    }

    #[test]
    fn session_db_path_from_dir_and_file() {
        assert_eq!(
            session_db_path(StdPath::new("data/whatsapp")),
            PathBuf::from("data/whatsapp/session.db")
        );
        assert_eq!(
            session_db_path(StdPath::new("data/whatsapp/session.db")),
            PathBuf::from("data/whatsapp/session.db")
        );
    }

    #[test]
    fn legacy_db_file_session_path_is_not_nested() {
        let configured = StdPath::new("data/whatsapp.db");
        assert_eq!(
            session_db_path(configured),
            PathBuf::from("data/whatsapp.db")
        );
    }

    #[test]
    fn markdown_is_converted_to_whatsapp_formatting() {
        let rendered = markdown_to_whatsapp(
            "# Title\n**bold** *italic* _also_ ~~gone~~ `code`\n[site](https://example.com)",
        );
        assert!(rendered.contains("*Title*"));
        assert!(rendered.contains("*bold*"));
        assert!(rendered.contains("_italic_"));
        assert!(rendered.contains("_also_"));
        assert!(rendered.contains("~gone~"));
        assert!(rendered.contains("`code`"));
        assert!(rendered.contains("site (https://example.com)"));
        assert_eq!(
            rendered,
            "*Title*\n*bold* _italic_ _also_ ~gone~ `code`\nsite (https://example.com)"
        );
    }

    #[test]
    fn markdown_multiline_bold_and_strikethrough_convert_recursively() {
        assert_eq!(markdown_to_whatsapp("**bold _inner_**"), "*bold _inner_*");
        assert_eq!(markdown_to_whatsapp("~~gone **inner**~~"), "~gone *inner*~");
    }

    #[test]
    fn markdown_code_fences_are_preserved_without_language() {
        let rendered = markdown_to_whatsapp("```rust\nfn main() {}\n```");
        assert_eq!(rendered, "```\nfn main() {}\n```");
    }

    #[test]
    fn quoted_message_text_is_extracted_from_context() {
        let msg = wa::Message {
            extended_text_message: Some(Box::new(wa::message::ExtendedTextMessage {
                text: Some("reply text".to_string()),
                context_info: Some(Box::new(wa::ContextInfo {
                    quoted_message: Some(Box::new(wa::Message {
                        conversation: Some("original text".to_string()),
                        ..Default::default()
                    })),
                    ..Default::default()
                })),
                ..Default::default()
            })),
            ..Default::default()
        };
        assert_eq!(
            extract_quoted_text_from_message(&msg).as_deref(),
            Some("original text")
        );
    }

    #[test]
    fn quoted_media_without_caption_uses_type_placeholder() {
        let msg = wa::Message {
            extended_text_message: Some(Box::new(wa::message::ExtendedTextMessage {
                text: Some("reply text".to_string()),
                context_info: Some(Box::new(wa::ContextInfo {
                    quoted_message: Some(Box::new(wa::Message {
                        image_message: Some(Box::new(wa::message::ImageMessage {
                            ..Default::default()
                        })),
                        ..Default::default()
                    })),
                    ..Default::default()
                })),
                ..Default::default()
            })),
            ..Default::default()
        };
        assert_eq!(
            extract_quoted_text_from_message(&msg).as_deref(),
            Some("[image]")
        );
    }

    #[test]
    fn quoted_reply_uses_extended_text_context() {
        let reply = ReplyReference {
            message_id: "msg-1".to_string(),
            sender_id: "15551234567@s.whatsapp.net".to_string(),
            conversation_id: "15551234567@s.whatsapp.net".to_string(),
            quoted_text: Some("original".to_string()),
        };
        let message = build_whatsapp_text_message("answer", Some(&reply));
        let extended = message.extended_text_message.expect("extended message");
        let context = extended.context_info.expect("context");
        assert_eq!(context.stanza_id.as_deref(), Some("msg-1"));
        assert_eq!(
            context.participant.as_deref(),
            Some("15551234567@s.whatsapp.net")
        );
        assert_eq!(
            context
                .quoted_message
                .as_ref()
                .and_then(|message| message.conversation.as_deref()),
            Some("original")
        );
    }

    #[test]
    fn outbound_artifact_validation_enforces_size_and_safe_basename() {
        let artifact = Artifact {
            filename: "nested/report.pdf".to_string(),
            mime_type: "application/pdf".to_string(),
            data: vec![0; 12],
            caption: String::new(),
        };
        assert_eq!(
            validate_outbound_artifact(&artifact, 12).expect("valid artifact"),
            "report.pdf"
        );
        assert!(validate_outbound_artifact(&artifact, 11).is_err());
        let invalid = Artifact {
            filename: "..".to_string(),
            ..artifact
        };
        assert!(validate_outbound_artifact(&invalid, 12).is_err());
    }

    #[test]
    fn artifact_media_type_follows_mime_family() {
        assert_eq!(whatsapp_media_type_for_mime("image/png"), MediaType::Image);
        assert_eq!(
            whatsapp_media_type_for_mime("image/svg+xml"),
            MediaType::Document
        );
        assert_eq!(whatsapp_media_type_for_mime("video/mp4"), MediaType::Video);
        assert_eq!(
            whatsapp_media_type_for_mime("audio/ogg; codecs=opus"),
            MediaType::Audio
        );
        assert_eq!(
            whatsapp_media_type_for_mime("application/pdf"),
            MediaType::Document
        );
    }

    #[test]
    fn webp_artifacts_are_sent_as_stickers() {
        assert!(is_sticker_mime("image/webp"));
        assert!(is_sticker_mime("IMAGE/WEBP; charset=binary"));
        assert!(!is_sticker_mime("image/png"));
        assert_eq!(
            whatsapp_media_type_for_mime("image/webp"),
            MediaType::Sticker
        );
        assert_eq!(whatsapp_media_type_for_mime("image/jpeg"), MediaType::Image);
        assert_eq!(
            whatsapp_media_type_for_mime("image/gif"),
            MediaType::Document
        );
    }

    fn fake_upload() -> whatsapp_rust::upload::UploadResponse {
        whatsapp_rust::upload::UploadResponse {
            url: "https://mmg.whatsapp.net/sticker".to_string(),
            direct_path: "/v/t62/sticker".to_string(),
            media_key: vec![1; 32],
            file_enc_sha256: vec![2; 32],
            file_sha256: vec![3; 32],
            file_length: 42,
        }
    }

    #[test]
    fn webp_sticker_message_carries_upload_metadata_and_reply_context() {
        let reply = ReplyReference {
            message_id: "MSG1".to_string(),
            sender_id: "15551234567@s.whatsapp.net".to_string(),
            conversation_id: "15551234567@s.whatsapp.net".to_string(),
            quoted_text: Some("hi".to_string()),
        };
        let message = build_artifact_media_message(
            MediaType::Sticker,
            fake_upload(),
            "image/webp".to_string(),
            "sticker.webp".to_string(),
            "ignored caption",
            Some(Box::new(reply_context_info(&reply))),
        );
        assert!(message.document_message.is_none());
        assert!(message.image_message.is_none());
        let sticker = message.sticker_message.as_deref().expect("sticker message");
        assert_eq!(sticker.mimetype.as_deref(), Some("image/webp"));
        assert_eq!(
            sticker.url.as_deref(),
            Some("https://mmg.whatsapp.net/sticker")
        );
        assert_eq!(sticker.direct_path.as_deref(), Some("/v/t62/sticker"));
        assert_eq!(sticker.media_key.as_deref(), Some(&[1_u8; 32][..]));
        assert_eq!(sticker.file_enc_sha256.as_deref(), Some(&[2_u8; 32][..]));
        assert_eq!(sticker.file_sha256.as_deref(), Some(&[3_u8; 32][..]));
        assert_eq!(sticker.file_length, Some(42));
        assert_eq!(
            sticker
                .context_info
                .as_deref()
                .and_then(|context| context.stanza_id.as_deref()),
            Some("MSG1")
        );
        // Round trip through inbound extraction sees it as a sticker.
        let inbound = extract_media_from_message(&message).expect("media");
        assert_eq!(inbound.kind(), WhatsAppMediaKind::Sticker);
    }

    #[test]
    fn svg_artifact_stays_a_document() {
        let media_type = whatsapp_media_type_for_mime("image/svg+xml");
        let message = build_artifact_media_message(
            media_type,
            fake_upload(),
            "image/svg+xml".to_string(),
            "logo.svg".to_string(),
            "a logo",
            None,
        );
        assert!(message.sticker_message.is_none());
        let document = message.document_message.as_deref().expect("document");
        assert_eq!(document.file_name.as_deref(), Some("logo.svg"));
        assert_eq!(document.caption.as_deref(), Some("a logo"));
    }

    #[test]
    fn reaction_message_targets_key_and_sets_timestamp() {
        let message = build_reaction_message(
            "120363000000000000@g.us",
            "TARGET1",
            Some("15551234567@s.whatsapp.net"),
            false,
            " 👍 ",
            1_700_000_000_000,
        );
        let reaction = message.reaction_message.expect("reaction");
        assert_eq!(reaction.text.as_deref(), Some("👍"));
        assert_eq!(reaction.sender_timestamp_ms, Some(1_700_000_000_000));
        let key = reaction.key.expect("key");
        assert_eq!(key.remote_jid.as_deref(), Some("120363000000000000@g.us"));
        assert_eq!(key.id.as_deref(), Some("TARGET1"));
        assert_eq!(key.from_me, Some(false));
        assert_eq!(
            key.participant.as_deref(),
            Some("15551234567@s.whatsapp.net")
        );
    }

    #[test]
    fn empty_emoji_reaction_removes_and_own_messages_have_no_participant() {
        let message = build_reaction_message(
            "15551234567@s.whatsapp.net",
            "TARGET2",
            Some("15550000000@s.whatsapp.net"),
            true,
            "",
            5,
        );
        let reaction = message.reaction_message.expect("reaction");
        assert_eq!(reaction.text.as_deref(), Some(""));
        let key = reaction.key.expect("key");
        assert_eq!(key.from_me, Some(true));
        assert_eq!(key.participant, None);
    }

    fn reaction_wrapper(id: Option<&str>, emoji: Option<&str>) -> wa::Message {
        wa::Message {
            reaction_message: Some(wa::message::ReactionMessage {
                key: Some(wa::MessageKey {
                    remote_jid: Some("15551234567@s.whatsapp.net".to_string()),
                    from_me: Some(true),
                    id: id.map(str::to_string),
                    participant: None,
                }),
                text: emoji.map(str::to_string),
                sender_timestamp_ms: Some(1),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn extracts_inbound_reactions_and_removals() {
        assert_eq!(
            extract_reaction_from_message(&reaction_wrapper(Some("ABC"), Some("❤️"))),
            Some(("ABC".to_string(), "❤️".to_string()))
        );
        assert_eq!(
            extract_reaction_from_message(&reaction_wrapper(Some("ABC"), Some(""))),
            Some(("ABC".to_string(), String::new()))
        );
        assert_eq!(
            extract_reaction_from_message(&reaction_wrapper(Some("ABC"), None)),
            Some(("ABC".to_string(), String::new()))
        );
        assert_eq!(
            extract_reaction_from_message(&reaction_wrapper(None, Some("👍"))),
            None
        );
        assert_eq!(extract_reaction_from_message(&text_message("hello")), None);
        // Ephemeral wrappers are unwrapped.
        let ephemeral = wa::Message {
            ephemeral_message: Some(Box::new(wa::message::FutureProofMessage {
                message: Some(Box::new(reaction_wrapper(Some("EPH"), Some("😂")))),
            })),
            ..Default::default()
        };
        assert_eq!(
            extract_reaction_from_message(&ephemeral),
            Some(("EPH".to_string(), "😂".to_string()))
        );
    }

    #[test]
    fn reaction_agent_text_describes_add_and_removal() {
        let added = WhatsAppReactionInfo {
            target_message_id: "ABC".to_string(),
            emoji: "👍".to_string(),
        };
        assert_eq!(added.agent_text(), "[Reacted with 👍 to message ABC]");
        let removed = WhatsAppReactionInfo {
            target_message_id: "ABC".to_string(),
            emoji: String::new(),
        };
        assert!(removed.is_removal());
        assert_eq!(removed.agent_text(), "[Removed reaction on message ABC]");
    }
    #[test]
    fn transcription_endpoint_appends_openai_compatible_path() {
        assert_eq!(
            transcription_endpoint("https://api.example.com/v1/"),
            "https://api.example.com/v1/audio/transcriptions"
        );
        assert_eq!(
            transcription_endpoint("https://api.example.com/v1/audio/transcriptions"),
            "https://api.example.com/v1/audio/transcriptions"
        );
    }

    #[test]
    fn transcription_response_parses_text() {
        assert_eq!(
            parse_transcription_text(r#"{"text":"hello voice"}"#).as_deref(),
            Some("hello voice")
        );
        assert_eq!(parse_transcription_text(r#"{"error":"bad"}"#), None);
    }

    #[tokio::test]
    async fn unconfigured_audio_transcription_passes_file_through_with_note() {
        let mut upload = UploadedFile {
            filename: "voice.ogg".to_string(),
            mime_type: "audio/ogg".to_string(),
            data: b"voice".to_vec(),
            prompt: String::new(),
        };
        let (text, keep_upload) = prepare_audio_upload(&mut upload, String::new(), None).await;
        assert!(keep_upload);
        assert!(text.contains("Voice transcription is not configured"));
        assert_eq!(upload.prompt, text);
    }

    #[tokio::test]
    async fn transcriber_posts_openai_compatible_multipart() {
        std::env::set_var("WHATSAPP_TRANSCRIPTION_TEST_KEY", "test-transcription-key");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock transcription server");
        let address = listener.local_addr().expect("local addr");
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut socket, _) = listener
                .accept()
                .await
                .expect("accept transcription request");
            let mut received = Vec::new();
            let mut chunk = [0_u8; 4096];
            let header_end = loop {
                if let Some(position) = received.windows(4).position(|window| window == b"\r\n\r\n")
                {
                    break position + 4;
                }
                let count = socket.read(&mut chunk).await.expect("read request headers");
                assert!(count > 0, "connection closed before headers");
                received.extend_from_slice(&chunk[..count]);
            };
            let headers = String::from_utf8_lossy(&received[..header_end]).to_string();
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().expect("content length"))
                })
                .expect("multipart request content length");
            while received.len() < header_end + content_length {
                let count = socket.read(&mut chunk).await.expect("read request body");
                assert!(count > 0, "connection closed before body");
                received.extend_from_slice(&chunk[..count]);
            }
            let body = r#"{"text":"transcribed words"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write transcription response");
            String::from_utf8_lossy(&received).to_string()
        });

        let transcriber = WhatsAppTranscriber::from_config(&HostWhatsAppTranscriptionConfig {
            base_url: format!("http://{address}/v1"),
            model: "whisper-test".to_string(),
            api_key_env: "WHATSAPP_TRANSCRIPTION_TEST_KEY".to_string(),
        })
        .expect("transcriber");
        let mut upload = UploadedFile {
            filename: "voice.ogg".to_string(),
            mime_type: "audio/ogg; codecs=opus".to_string(),
            data: b"voice-bytes".to_vec(),
            prompt: String::new(),
        };
        let (transcript, keep_upload) =
            prepare_audio_upload(&mut upload, String::new(), Some(&transcriber)).await;
        assert_eq!(transcript, "transcribed words");
        assert!(!keep_upload);
        let request = server.await.expect("server task");
        assert!(request.starts_with("POST /v1/audio/transcriptions HTTP/1.1"));
        assert!(request.contains("authorization: Bearer test-transcription-key"));
        assert!(request.contains("multipart/form-data; boundary="));
        assert!(request.contains("name=\"model\""));
        assert!(request.contains("whisper-test"));
        assert!(request.contains("name=\"file\"; filename=\"voice.ogg\""));
        assert!(request.contains("voice-bytes"));
    }
}
