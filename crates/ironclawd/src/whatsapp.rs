//! WhatsApp integration using the whatsapp-rust crate (Baileys/Whatsmeow protocol).
//!
//! Event-driven: Bot connects via WebSocket, incoming messages are forwarded
//! through a tokio mpsc channel to the main processing loop.

use crate::{load_channel_transcript, save_channel_transcript, ChannelTranscript, IronclawError};
use common::config::HostWhatsAppConfig;
use common::transport::Transport;
use std::collections::VecDeque;
use std::path::{Path as StdPath, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use tokio::sync::mpsc;
use tokio::sync::watch;
use wacore::types::events::Event;
use wacore::types::message::MessageInfo;
use wacore_binary::jid::{Jid, JidExt};
use waproto::whatsapp as wa;
use whatsapp_rust::bot::Bot;
use whatsapp_rust::Client;

/// An incoming WhatsApp text message forwarded from the event handler.
///
/// Only messages that passed [`admit_message`] are forwarded. `sender_jid` is
/// the conversation JID that replies are sent to (the self chat, or the
/// allowlisted contact's direct chat).
#[derive(Clone, Debug)]
pub struct IncomingWhatsAppMessage {
    pub sender_jid: String,
    pub text: String,
}

/// IDs of messages this bot sent recently, so they are never fed back in.
static RECENT_SENT_IDS: LazyLock<Mutex<VecDeque<String>>> =
    LazyLock::new(|| Mutex::new(VecDeque::new()));
const RECENT_SENT_IDS_MAX: usize = 512;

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

    let (tx, rx) = mpsc::channel::<IncomingWhatsAppMessage>(256);
    let (auth_tx, mut auth_rx) = watch::channel(AuthState::Starting);

    let session_dir = resolve_session_dir(config);
    std::fs::create_dir_all(&session_dir)
        .map_err(|err| IronclawError::new(format!("whatsapp session dir create failed: {err}")))?;
    let db_path = session_db_path(&session_dir);

    if let Some(parent) = StdPath::new(&db_path).parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            IronclawError::new(format!("whatsapp session dir create failed: {err}"))
        })?;
    }

    let db_path_str = db_path
        .to_str()
        .ok_or_else(|| IronclawError::new("whatsapp session path is not valid utf-8"))?;
    let backend = Arc::new(
        whatsapp_rust::store::SqliteStore::new(db_path_str)
            .await
            .map_err(|err| IronclawError::new(format!("whatsapp sqlite store failed: {err}")))?,
    );

    let event_tx = tx.clone();
    let auth_event_tx = auth_tx.clone();
    let filter_config = config.clone();
    let qr_file = session_dir.join("pairing-qr.txt");

    let mut bot = Bot::builder()
        .with_backend(backend)
        .with_transport_factory(whatsapp_rust::transport::TokioWebSocketTransportFactory::new())
        .with_http_client(whatsapp_rust::transport::UreqHttpClient::new())
        .on_event(move |event, client| {
            let tx = event_tx.clone();
            let auth_tx = auth_event_tx.clone();
            let filter_config = filter_config.clone();
            let qr_file = qr_file.clone();
            async move {
                match event {
                    Event::PairingQrCode { code, .. } => {
                        let _ = auth_tx.send(AuthState::QrShown);
                        tracing::info!(
                            "whatsapp: scan this qr code to login (raw data in {})",
                            qr_file.display()
                        );
                        write_private_file(&qr_file, &code);
                        if let Err(err) = qr2term::print_qr(&code) {
                            tracing::error!("whatsapp qr render failed: {err}");
                            println!("QR data (scan manually): {code}");
                        }
                    }
                    Event::PairSuccess(ref pair_success) => {
                        let _ = auth_tx.send(AuthState::Paired);
                        let _ = std::fs::remove_file(&qr_file);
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
                        let text = extract_text_from_message(msg);
                        if let Some(text) = text {
                            let own_pn = client.get_pn().await;
                            let own_lid = client.get_lid().await;
                            let Some(reply_jid) = admit_message(
                                &filter_config,
                                info,
                                own_pn.as_ref(),
                                own_lid.as_ref(),
                            ) else {
                                return;
                            };
                            let incoming = IncomingWhatsAppMessage {
                                sender_jid: reply_jid,
                                text,
                            };
                            if tx.send(incoming).await.is_err() {
                                tracing::warn!("whatsapp message channel closed");
                            }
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
            return Err(IronclawError::new(format!(
                "whatsapp qr login timed out after {} ms",
                config.qr_timeout_ms
            )))
        }
    }

    Ok((client, rx))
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
    }
}

/// Extract text content from a WhatsApp message.
fn extract_text_from_message(msg: &wa::Message) -> Option<String> {
    if let Some(ref text) = msg.conversation {
        return Some(text.clone());
    }
    if let Some(ref ext) = msg.extended_text_message {
        if let Some(ref text) = ext.text {
            return Some(text.clone());
        }
    }
    None
}

/// Send a text message to a WhatsApp JID.
pub async fn send_whatsapp_message(
    client: &Client,
    recipient_jid: &str,
    text: &str,
) -> Result<(), IronclawError> {
    let jid: Jid = recipient_jid
        .parse()
        .map_err(|err| IronclawError::new(format!("whatsapp jid parse failed: {err}")))?;

    let chunks = split_whatsapp_chunks(text, 4096);
    for chunk in chunks {
        let message = wa::Message {
            conversation: Some(chunk),
            ..Default::default()
        };
        let id = client
            .send_message(jid.clone(), message)
            .await
            .map_err(|err| IronclawError::new(format!("whatsapp send failed: {err}")))?;
        remember_sent_id(id);
    }
    Ok(())
}

/// Decide whether an incoming message should reach the agent, and if so
/// return the conversation JID to reply to.
///
/// The bot runs as a linked device on a personal account, so it sees every
/// chat. Only two kinds of message are admitted:
/// - the owner's own "Message yourself" chat, when `self_chat_enabled`;
/// - direct (non-group) messages from a sender on `allowlist`.
///
/// Groups, broadcasts, status updates, and the owner's messages to other
/// people are always ignored.
pub fn admit_message(
    config: &HostWhatsAppConfig,
    info: &MessageInfo,
    own_pn: Option<&Jid>,
    own_lid: Option<&Jid>,
) -> Option<String> {
    let source = &info.source;
    let chat = &source.chat;
    if source.is_group
        || chat.is_group()
        || chat.is_broadcast_list()
        || chat.is_status_broadcast()
        || source.broadcast_list_owner.is_some()
    {
        return None;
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
    if candidates
        .into_iter()
        .flatten()
        .any(|jid| is_allowlisted(config, jid.user_base()))
    {
        return Some(chat.to_non_ad().to_string());
    }
    tracing::debug!(
        "whatsapp message ignored from {} (not on allowlist)",
        source.sender
    );
    None
}

/// Exact match of a JID user part against the allowlist. Entries may be
/// phone numbers in any common format ("+1 555-123-4567") or LID user ids.
fn is_allowlisted(config: &HostWhatsAppConfig, user: &str) -> bool {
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

// ---------------------------------------------------------------------------
// Session & transcript persistence
// ---------------------------------------------------------------------------

/// WhatsApp conversation session.
pub struct WhatsAppSession {
    pub sender_jid: String,
    pub user_id: String,
    pub session_id: String,
    pub msg_id: u64,
    pub transport: Option<Box<dyn Transport>>,
    pub transcript: WhatsAppTranscript,
    pub transcript_path: PathBuf,
    pub guest_sleeping: bool,
    pub transport_failures: u32,
    pub last_user_message_ms: u64,
}

impl WhatsAppSession {
    pub fn load(sender_jid: &str, users_root: &StdPath) -> Result<Self, IronclawError> {
        let session_id = jid_to_session_id(sender_jid);
        let transcript_path = whatsapp_transcript_path(users_root, &session_id);
        let transcript = load_channel_transcript(&transcript_path)?;
        Ok(Self {
            sender_jid: sender_jid.to_string(),
            user_id: "owner".to_string(),
            session_id,
            msg_id: 1,
            transport: None,
            transcript,
            transcript_path,
            guest_sleeping: false,
            transport_failures: 0,
            last_user_message_ms: 0,
        })
    }

    pub fn append_user_message(
        &mut self,
        text: &str,
        timestamp_ms: u64,
    ) -> Result<(), IronclawError> {
        self.transcript.push("user", text, timestamp_ms);
        save_channel_transcript(&self.transcript_path, &self.transcript)
    }

    pub fn append_assistant_message(
        &mut self,
        text: &str,
        timestamp_ms: u64,
    ) -> Result<(), IronclawError> {
        self.transcript.push("assistant", text, timestamp_ms);
        save_channel_transcript(&self.transcript_path, &self.transcript)
    }

    pub fn transport_backoff(&self) -> std::time::Duration {
        let shifted = self.transport_failures.min(6);
        let delay_ms = 250u64.saturating_mul(1u64 << shifted);
        std::time::Duration::from_millis(delay_ms)
    }
}

/// Convert a JID to a session ID slug.
fn jid_to_session_id(jid: &str) -> String {
    let slug = jid
        .split('@')
        .next()
        .unwrap_or(jid)
        .replace([' ', '-', '+'], "");
    format!("whatsapp-{slug}")
}

pub type WhatsAppTranscript = ChannelTranscript;

fn whatsapp_transcript_path(users_root: &StdPath, session_id: &str) -> PathBuf {
    users_root.join(session_id).join("whatsapp.transcript.json")
}

/// Split a long message into chunks.
fn split_whatsapp_chunks(text: &str, max_chars: usize) -> Vec<String> {
    if text.is_empty() {
        return vec![String::new()];
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    for c in text.chars() {
        if current.len() + c.len_utf8() > max_chars && !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
        }
        current.push(c);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_keeps_last_100_messages() {
        let mut transcript = WhatsAppTranscript::default();
        for idx in 0..120u64 {
            transcript.push("user", &format!("u{idx}"), idx);
            transcript.push("assistant", &format!("a{idx}"), idx);
        }
        let max = crate::CHANNEL_TRANSCRIPT_MAX_TURNS * 2;
        assert_eq!(transcript.messages.len(), max);
        assert_eq!(
            transcript.messages.first().map(|m| m.text.clone()),
            Some("u70".to_string())
        );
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

    #[test]
    fn admits_self_chat_only_when_enabled() {
        let msg = info(
            "15550000000@s.whatsapp.net",
            "15550000000:3@s.whatsapp.net",
            true,
            false,
        );
        let enabled = HostWhatsAppConfig::default();
        assert_eq!(
            admit_message(&enabled, &msg, Some(&own_pn()), None),
            Some("15550000000@s.whatsapp.net".to_string())
        );
        let disabled = HostWhatsAppConfig {
            self_chat_enabled: false,
            ..Default::default()
        };
        assert_eq!(admit_message(&disabled, &msg, Some(&own_pn()), None), None);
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
        assert_eq!(admit_message(&config, &msg, Some(&own_pn()), None), None);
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
        assert_eq!(admit_message(&config, &msg, Some(&own_pn()), None), None);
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
            admit_message(&config, &msg, Some(&own_pn()), None),
            Some("15551234567@s.whatsapp.net".to_string())
        );
        let prefix_only = HostWhatsAppConfig {
            allowlist: vec!["1555".to_string()],
            ..Default::default()
        };
        assert_eq!(
            admit_message(&prefix_only, &msg, Some(&own_pn()), None),
            None
        );
    }

    #[test]
    fn ignores_groups_even_from_allowlisted_senders() {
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
        assert_eq!(admit_message(&config, &msg, Some(&own_pn()), None), None);
    }

    #[test]
    fn jid_to_session_id_strips_domain() {
        assert_eq!(
            jid_to_session_id("15551234567@s.whatsapp.net"),
            "whatsapp-15551234567"
        );
    }

    #[test]
    fn split_chunks_large_text() {
        let text = "x".repeat(9000);
        let chunks = split_whatsapp_chunks(&text, 4096);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].len(), 4096);
        assert_eq!(chunks[1].len(), 4096);
        assert_eq!(chunks[2].len(), 808);
    }

    #[test]
    fn parse_message_conversation_text() {
        let msg = wa::Message {
            conversation: Some("hello".to_string()),
            ..Default::default()
        };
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
}
