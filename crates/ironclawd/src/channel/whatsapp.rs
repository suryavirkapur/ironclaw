use super::{Channel, IncomingMessage, ReplyReference};
use crate::settings::LiveSettings;
use crate::settings_tools::{ChatDirectory, GroupInfo, JoinedGroup};
use crate::state::{AppState, IronclawError};
use crate::storage::MAX_INBOUND_FILE_BYTES;
use crate::whatsapp::{
    markdown_to_whatsapp, send_whatsapp_artifact, send_whatsapp_message_with_reply,
    send_whatsapp_reaction, send_whatsapp_typing, start_whatsapp_bot, IncomingWhatsAppMessage,
    WhatsAppConnection,
};
use crate::whatsapp_contacts::{Contact, ContactBook};
use common::config::{same_whatsapp_id, whatsapp_id_key, HostWhatsAppConfig};
use common::proto::ironclaw::Artifact;
use std::collections::HashMap;
use std::path::Path as StdPath;
use std::sync::Arc;
use tokio::sync::{mpsc, watch};
use wacore_binary::jid::{Jid, JidExt};
use whatsapp_rust::Client;

pub(crate) struct WhatsAppChannel {
    client: Arc<Client>,
    /// Incoming messages, and whether the client has stopped for good.
    rx: tokio::sync::Mutex<(
        mpsc::Receiver<IncomingWhatsAppMessage>,
        watch::Receiver<bool>,
    )>,
    settings: Arc<LiveSettings>,
    /// User keys (phone number and LID) of the linked account, used to tell the
    /// owner's self-chat apart from contacts. Empty until the client reports them.
    own_user_keys: std::sync::Mutex<Vec<String>>,
    /// Phone number and LID behind each direct conversation. WhatsApp may
    /// address a chat by either, while the config usually has the number.
    peers: std::sync::Mutex<HashMap<String, Vec<String>>>,
}

/// The linked account's groups and contacts, for the settings tools.
struct WhatsAppDirectory {
    client: Arc<Client>,
    contacts: Arc<ContactBook>,
}

#[async_trait::async_trait]
impl ChatDirectory for WhatsAppDirectory {
    fn account(&self) -> Option<String> {
        self.client.pn().map(|jid| format!("+{}", jid.user_base()))
    }

    async fn groups(&self) -> Result<Vec<GroupInfo>, String> {
        let groups = self
            .client
            .groups()
            .list_participating()
            .await
            .map_err(|err| format!("reading WhatsApp groups failed: {err}"))?;
        Ok(groups
            .into_iter()
            // A community's parent is a container, not a chat.
            .filter(|group| !group.is_parent_group())
            .map(|group| GroupInfo {
                id: group.id.to_non_ad().to_string(),
                name: group.subject.unwrap_or_default(),
                members: group.participant_count,
            })
            .collect())
    }

    async fn join(&self, invite: &str) -> Result<JoinedGroup, String> {
        let groups = self.client.groups();
        let name = groups
            .get_invite_info(invite)
            .await
            .map_err(|err| format!("that invite link does not work: {err}"))?
            .subject
            .unwrap_or_default();
        let joined = groups
            .join_with_invite_code(invite)
            .await
            .map_err(|err| format!("joining the group failed: {err}"))?;
        Ok(JoinedGroup {
            id: joined.group_jid().to_non_ad().to_string(),
            name,
            waiting_for_approval: matches!(
                joined,
                whatsapp_rust::JoinGroupResult::PendingApproval(_)
            ),
        })
    }

    fn contacts(&self, query: &str) -> Vec<Contact> {
        self.contacts.find(query)
    }
}

impl WhatsAppChannel {
    pub(crate) async fn start(
        config: HostWhatsAppConfig,
        settings: Arc<LiveSettings>,
    ) -> Result<Self, IronclawError> {
        let WhatsAppConnection {
            client,
            messages,
            stopped,
            contacts,
        } = start_whatsapp_bot(&config, settings.clone()).await?;
        settings.set_directory(Arc::new(WhatsAppDirectory {
            client: client.clone(),
            contacts,
        }));
        Ok(Self {
            client,
            rx: tokio::sync::Mutex::new((messages, stopped)),
            settings,
            own_user_keys: std::sync::Mutex::new(Vec::new()),
            peers: std::sync::Mutex::new(HashMap::new()),
        })
    }

    async fn refresh_own_user_keys(&self) {
        let missing = self
            .own_user_keys
            .lock()
            .map(|keys| keys.is_empty())
            .unwrap_or(false);
        if !missing {
            return;
        }
        let keys = [self.client.pn(), self.client.lid()]
            .into_iter()
            .flatten()
            .map(|jid| crate::state::whatsapp_user_key(&jid.to_string()))
            .filter(|key| !key.is_empty())
            .collect::<Vec<_>>();
        if keys.is_empty() {
            tracing::warn!(
                "whatsapp own identity unavailable; self-chat personal assistant access stays disabled"
            );
            return;
        }
        if let Ok(mut own) = self.own_user_keys.lock() {
            *own = keys;
        }
    }

    fn is_self_chat(&self, conversation_id: &str) -> bool {
        self.own_user_keys
            .lock()
            .map(|keys| crate::state::whatsapp_is_self_chat(conversation_id, &keys))
            .unwrap_or(false)
    }

    fn remember_peer(&self, conversation_id: &str, ids: Vec<String>) {
        if ids.is_empty() {
            return;
        }
        if let Ok(mut peers) = self.peers.lock() {
            let known = peers.entry(conversation_id.to_string()).or_default();
            for id in ids {
                if !known.contains(&id) {
                    known.push(id);
                }
            }
        }
    }

    /// Every id a conversation is known under, its own JID included.
    fn conversation_ids(&self, conversation_id: &str) -> Vec<String> {
        let mut ids = vec![conversation_id.to_string()];
        if let Ok(peers) = self.peers.lock() {
            ids.extend(peers.get(conversation_id).into_iter().flatten().cloned());
        }
        ids
    }

    /// Learn the other id (number or LID) of a direct chat from WhatsApp's own
    /// mapping, which survives restarts.
    async fn resolve_peer(&self, conversation_id: &str) {
        let Ok(jid) = conversation_id.parse::<Jid>() else {
            return;
        };
        if jid.is_group() {
            return;
        }
        match self.client.get_lid_pn_entry(&jid).await {
            Ok(Some(entry)) => self.remember_peer(
                conversation_id,
                vec![entry.phone_number.to_string(), entry.lid.to_string()],
            ),
            Ok(None) => {}
            Err(err) => tracing::warn!("whatsapp number lookup failed: {err}"),
        }
    }

    /// The chat with `number`: an open one if there is one, else the address
    /// WhatsApp would use for it.
    async fn direct_conversation(&self, number: &str) -> Option<String> {
        let open = self
            .peers
            .lock()
            .ok()
            .and_then(|peers| open_conversation_with(&peers, number));
        if open.is_some() {
            return open;
        }
        let user = whatsapp_id_key(number);
        if user.is_empty() {
            return None;
        }
        let address = if number.trim().ends_with("@lid") {
            format!("{user}@lid")
        } else {
            format!("{user}@s.whatsapp.net")
        };
        let conversation = match address.parse::<Jid>() {
            Ok(jid) => match self.client.get_lid_pn_entry(&jid).await {
                Ok(Some(entry)) => format!("{}@lid", entry.lid),
                _ => address,
            },
            Err(_) => return None,
        };
        self.remember_peer(&conversation, vec![user]);
        Some(conversation)
    }
}

fn open_conversation_with(peers: &HashMap<String, Vec<String>>, number: &str) -> Option<String> {
    peers
        .iter()
        .filter(|(conversation, ids)| {
            same_whatsapp_id(conversation, number)
                || ids.iter().any(|id| same_whatsapp_id(id, number))
        })
        // WhatsApp is moving direct chats to LIDs; prefer that one.
        .max_by_key(|(conversation, _)| (conversation.ends_with("@lid"), *conversation))
        .map(|(conversation, _)| conversation.clone())
}

/// The next message, or `None` once the client has stopped for good. Ending
/// the channel ends the daemon, so its supervisor can start a fresh session
/// instead of leaving a process that looks alive but hears nothing.
async fn next_message<T>(
    messages: &mut mpsc::Receiver<T>,
    stopped: &mut watch::Receiver<bool>,
) -> Option<T> {
    tokio::select! {
        biased;
        message = messages.recv() => message,
        _ = stopped.wait_for(|stopped| *stopped) => {
            tracing::error!("whatsapp: client stopped permanently; ending the channel");
            None
        }
    }
}

fn legacy_whatsapp_transcript_path(
    users_root: &std::path::Path,
    conversation_id: &str,
    user_id: &str,
) -> Option<std::path::PathBuf> {
    if user_id != "owner" {
        return None;
    }
    let user = conversation_id.split('@').next().unwrap_or(conversation_id);
    let slug = user.replace([' ', '-', '+'], "");
    if slug.is_empty() {
        return None;
    }
    Some(
        users_root
            .join(format!("whatsapp-{slug}"))
            .join("whatsapp.transcript.json"),
    )
}

#[async_trait::async_trait]
impl Channel for WhatsAppChannel {
    fn name(&self) -> &'static str {
        "whatsapp"
    }

    fn max_message_len(&self) -> usize {
        4096
    }

    fn max_upload_bytes(&self) -> u64 {
        // The guest runtime has an independent 8 MiB upload ceiling. Operators can
        // lower the channel limit with max_media_bytes, but raising it cannot
        // exceed the payload size the guest is willing to receive.
        self.settings
            .config()
            .whatsapp
            .max_media_bytes
            .min(MAX_INBOUND_FILE_BYTES as u64)
    }

    fn turn_guidance(&self, incoming: &IncomingMessage) -> Option<String> {
        let config = &self.settings.config().whatsapp;
        let guidance = match incoming.group_addressed {
            Some(addressed) => crate::channel::group_chat_guidance(
                addressed,
                config.group_replies_for(&incoming.conversation_id)
                    == common::config::WhatsAppGroupReplies::Smart,
            ),
            None => crate::channel::direct_chat_guidance(),
        };
        let chat = config.chat_settings(&self.conversation_ids(&incoming.conversation_id));
        let guidance = if incoming.group_addressed.is_some() {
            let servers = chat.map_or(&[][..], |chat| &chat.owner_servers);
            let servers =
                crate::channel::group_servers_guidance(incoming.from_group_owner, servers);
            format!("{guidance}\n{servers}").trim_end().to_string()
        } else {
            guidance
        };
        let instructions = chat
            .and_then(|chat| chat.instructions.as_deref())
            .map(str::trim)
            .filter(|instructions| !instructions.is_empty());
        Some(match instructions {
            Some(instructions) => {
                format!("{guidance}\n[The owner's instructions for this chat: {instructions}]")
            }
            None => guidance,
        })
    }

    fn burst_window(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.settings.config().whatsapp.burst_window_ms)
    }

    fn progress_note_after(&self) -> Option<std::time::Duration> {
        let seconds = self.settings.config().whatsapp.progress_note_seconds;
        (seconds > 0).then(|| std::time::Duration::from_secs(seconds))
    }

    async fn recv(&self) -> Option<IncomingMessage> {
        let incoming = {
            let mut rx = self.rx.lock().await;
            let (messages, stopped) = &mut *rx;
            next_message(messages, stopped).await?
        };
        self.refresh_own_user_keys().await;
        self.remember_peer(&incoming.sender_jid, incoming.peer_ids.clone());
        Some(incoming_channel_message(incoming))
    }

    async fn send_text(
        &self,
        conversation_id: &str,
        text: &str,
        reply: Option<&ReplyReference>,
    ) -> Result<(), IronclawError> {
        let formatted = markdown_to_whatsapp(text);
        send_whatsapp_message_with_reply(&self.client, conversation_id, &formatted, reply).await
    }

    async fn send_artifact(
        &self,
        conversation_id: &str,
        artifact: &Artifact,
        reply: Option<&ReplyReference>,
    ) -> Result<(), IronclawError> {
        send_whatsapp_artifact(
            &self.client,
            conversation_id,
            artifact,
            reply,
            self.settings.config().whatsapp.max_media_bytes,
        )
        .await
    }

    async fn send_reaction(
        &self,
        conversation_id: &str,
        reply: &ReplyReference,
        emoji: &str,
    ) -> Result<(), IronclawError> {
        self.refresh_own_user_keys().await;
        let own_keys = self
            .own_user_keys
            .lock()
            .map(|keys| keys.clone())
            .unwrap_or_default();
        let target = reaction_target(conversation_id, reply, &own_keys);
        send_whatsapp_reaction(
            &self.client,
            conversation_id,
            &target.message_id,
            target.participant_jid.as_deref(),
            target.is_from_me,
            emoji,
        )
        .await
    }

    fn is_allowed(&self, _sender_id: &str) -> bool {
        // Admission is intentionally done at the WhatsApp event edge, where the
        // original MessageInfo and protobuf context (groups, mentions, LIDs) are available.
        true
    }

    fn transcript_file_name(&self) -> &'static str {
        "whatsapp.transcript.json"
    }

    fn initial_user_id(&self, state: &crate::state::AppState, conversation_id: &str) -> String {
        // The owner's self-chat gets the personal assistant; allowlisted contacts
        // and groups get their own identity once personal MCP grants exist.
        let is_owner_chat = self.is_self_chat(conversation_id)
            || (!conversation_id.ends_with("@g.us")
                && self
                    .conversation_ids(conversation_id)
                    .iter()
                    .any(|id| crate::whatsapp::is_owner_number(&state.host_config.whatsapp, id)));
        crate::state::whatsapp_channel_agent(&state.host_config, conversation_id, is_owner_chat)
    }

    fn session_id(&self, conversation_id: &str, user_id: &str) -> String {
        format!("{}-{}", whatsapp_jid_session_id(conversation_id), user_id)
    }

    async fn home_conversation(&self, state: &AppState) -> Option<String> {
        let number = state.host_config.whatsapp.home_number()?;
        self.direct_conversation(number).await
    }

    async fn seed_conversation_ids(&self, state: &crate::state::AppState) -> Vec<String> {
        self.refresh_own_user_keys().await;
        let user_id = crate::state::whatsapp_default_agent(&state.host_config);
        let own_pn = self.client.pn();
        let own_lid = self.client.lid();
        let config = &state.host_config.whatsapp;
        let mut conversations = Vec::new();
        for jid in seeded_whatsapp_conversation_ids(&state.host_config.storage.users_root, &user_id)
        {
            self.resolve_peer(&jid).await;
            if seeded_conversation_is_allowed(
                config,
                &jid,
                &self.conversation_ids(&jid),
                own_pn.as_ref(),
                own_lid.as_ref(),
            ) {
                conversations.push(jid);
            }
        }
        // Proactive owner delivery must work even before the first inbound
        // assistant message has created a transcript. The owner's linked-device
        // identity is itself a direct-chat JID, so seed it as the self-chat when
        // self-chat access is enabled.
        if config.self_chat_enabled {
            if let Some(own_jid) = own_pn.as_ref().or(own_lid.as_ref()) {
                conversations.push(own_jid.to_non_ad().to_string());
            }
        }
        conversations.sort();
        conversations.dedup();
        conversations
    }

    fn runtime_id(&self, _conversation_id: &str, _user_id: &str, session_id: &str) -> String {
        session_id.to_string()
    }

    fn legacy_transcript_path(
        &self,
        users_root: &std::path::Path,
        conversation_id: &str,
        user_id: &str,
    ) -> Option<std::path::PathBuf> {
        legacy_whatsapp_transcript_path(users_root, conversation_id, user_id)
    }

    async fn set_typing(&self, conversation_id: &str, active: bool) -> Result<(), IronclawError> {
        send_whatsapp_typing(&self.client, conversation_id, active).await
    }

    fn error_message(&self, err: &IronclawError) -> String {
        whatsapp_error_message(err)
    }
}

fn incoming_channel_message(incoming: IncomingWhatsAppMessage) -> IncomingMessage {
    let inbound_reply_context = incoming
        .quoted_text
        .as_deref()
        .and_then(format_inbound_reply_context);
    // A reaction is not a quotable message: replying to its stanza id would
    // render as an unavailable quote, so reaction turns answer unquoted.
    let reply = incoming.reaction.is_none().then(|| ReplyReference {
        message_id: incoming.message_id.clone(),
        sender_id: incoming.author_jid.clone(),
        conversation_id: incoming.sender_jid.clone(),
        quoted_text: incoming.quote_text.clone(),
    });
    let reacted_to = incoming.reaction.as_ref().map(|reaction| ReplyReference {
        message_id: reaction.target_message_id.clone(),
        sender_id: reaction.target_author.clone(),
        conversation_id: incoming.sender_jid.clone(),
        quoted_text: None,
    });
    let from_group_owner = incoming
        .group
        .as_ref()
        .is_some_and(|group| group.from_owner);
    let (text, group_addressed) = match incoming.group.as_ref() {
        Some(group) => (
            format!("{}: {}", group.sender_name, incoming.text),
            Some(group.addressed),
        ),
        None => (incoming.text, None),
    };
    IncomingMessage {
        sender_id: incoming.author_jid,
        conversation_id: incoming.sender_jid,
        text,
        timestamp_ms: incoming.timestamp_ms,
        upload: incoming.upload,
        reply_context: inbound_reply_context,
        reply,
        reacted_to,
        group_addressed,
        from_group_owner,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ReactionTarget {
    message_id: String,
    participant_jid: Option<String>,
    is_from_me: bool,
}

/// Resolve the `MessageKey` details for reacting to `reply` in `conversation_id`.
///
/// Mirrors WhatsApp's key rules: a message authored by the linked account is
/// `from_me` with no participant; another author's message in a group carries
/// that author as the participant; direct-chat messages never set one.
fn reaction_target(
    conversation_id: &str,
    reply: &ReplyReference,
    own_user_keys: &[String],
) -> ReactionTarget {
    let author = reply.sender_id.trim();
    let author_key = crate::state::whatsapp_user_key(author);
    let is_from_me = !author_key.is_empty() && own_user_keys.contains(&author_key);
    let is_group = conversation_id
        .parse::<Jid>()
        .map(|jid| jid.is_group())
        .unwrap_or_else(|_| conversation_id.ends_with("@g.us"));
    let participant_jid =
        (is_group && !is_from_me && !author.is_empty()).then(|| author.to_string());
    ReactionTarget {
        message_id: reply.message_id.trim().to_string(),
        participant_jid,
        is_from_me,
    }
}

fn format_inbound_reply_context(quoted: &str) -> Option<String> {
    let compact = quoted.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        return None;
    }
    let truncated = compact.chars().take(300).collect::<String>();
    Some(format!(
        "[Replying to an earlier WhatsApp message: {truncated}]"
    ))
}

pub(crate) fn whatsapp_error_message(err: &IronclawError) -> String {
    if err.is_model_unreachable() {
        return "I can't reach my language model right now, so I couldn't answer. Please try again \
in a few minutes."
            .to_string();
    }
    let raw = err.to_string();
    let detail = raw.strip_prefix("ironclawd error: ").unwrap_or(&raw);
    let first_line = detail.lines().next().unwrap_or(detail).trim();
    let truncated = first_line.chars().take(220).collect::<String>();
    if truncated.is_empty() {
        "Sorry, something went wrong with this message.".to_string()
    } else {
        format!("Sorry, that didn't work: {truncated}")
    }
}

pub(crate) fn whatsapp_jid_session_id(jid: &str) -> String {
    // VM/workspace ids only accept ASCII alphanumerics, '-' and '_'. Encode the
    // complete JID rather than stripping punctuation or the domain: stripping is
    // lossy and can make two different conversations share one guest workspace.
    // '_' is the escape character: a literal '_' becomes '__' and every other
    // unsupported byte becomes '_xx' hexadecimal. The result is deterministic
    // and collision-free for distinct inputs.
    let mut encoded = String::new();
    for byte in jid.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'-' {
            encoded.push(char::from(byte));
        } else if byte == b'_' {
            encoded.push_str("__");
        } else {
            encoded.push_str(&format!("_{byte:02x}"));
        }
    }
    format!("whatsapp-{encoded}")
}

fn decode_whatsapp_jid_component(encoded: &str) -> Option<String> {
    let bytes = encoded.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte.is_ascii_alphanumeric() || byte == b'-' {
            decoded.push(byte);
            index += 1;
            continue;
        }
        if byte != b'_' {
            return None;
        }
        if bytes.get(index + 1) == Some(&b'_') {
            decoded.push(b'_');
            index += 2;
            continue;
        }
        let hi = bytes.get(index + 1).copied()?;
        let lo = bytes.get(index + 2).copied()?;
        let hi = hex_value(hi)?;
        let lo = hex_value(lo)?;
        decoded.push((hi << 4) | lo);
        index += 3;
    }
    String::from_utf8(decoded).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

fn whatsapp_session_conversation_id(session_id: &str, user_id: &str) -> Option<String> {
    let encoded = session_id.strip_prefix("whatsapp-")?;
    let suffix = format!("-{user_id}");
    let encoded = encoded.strip_suffix(&suffix)?;
    let jid = decode_whatsapp_jid_component(encoded)?;
    (!jid.is_empty()).then_some(jid)
}

fn seeded_conversation_is_allowed(
    config: &HostWhatsAppConfig,
    conversation_jid: &str,
    ids: &[String],
    own_pn: Option<&Jid>,
    own_lid: Option<&Jid>,
) -> bool {
    let Ok(jid) = conversation_jid.parse::<Jid>() else {
        return false;
    };
    if jid.is_group() {
        return crate::whatsapp::is_group_allowlisted(config, &jid);
    }
    if own_pn.is_some_and(|pn| jid.is_same_user_as(pn))
        || own_lid.is_some_and(|lid| jid.is_same_user_as(lid))
    {
        return config.self_chat_enabled;
    }
    ids.iter().any(|id| {
        crate::whatsapp::is_allowlisted(config, id) || crate::whatsapp::is_owner_number(config, id)
    })
}

fn seeded_whatsapp_conversation_ids(users_root: &StdPath, user_id: &str) -> Vec<String> {
    let mut conversations = Vec::new();
    let Ok(entries) = std::fs::read_dir(users_root) else {
        return conversations;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(session_id) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !path.join("whatsapp.transcript.json").is_file() {
            continue;
        }
        if let Some(conversation) = whatsapp_session_conversation_id(&session_id, user_id) {
            conversations.push(conversation);
        }
    }
    conversations.sort();
    conversations.dedup();
    conversations
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stopped_client_ends_the_channel_after_queued_messages() {
        let (tx, mut messages) = mpsc::channel::<u8>(2);
        let (stopped_tx, mut stopped) = watch::channel(false);
        tx.send(1).await.expect("queue");
        stopped_tx.send(true).expect("stop");
        assert_eq!(next_message(&mut messages, &mut stopped).await, Some(1));
        assert_eq!(next_message(&mut messages, &mut stopped).await, None);
    }

    #[test]
    fn whatsapp_error_is_short_single_line_and_useful() {
        let err = IronclawError::new(format!("{}\nhidden detail", "x".repeat(260)));
        let rendered = whatsapp_error_message(&err);
        assert!(rendered.starts_with("Sorry, that didn't work: "));
        assert!(!rendered.contains('\n'));
        assert_eq!(
            rendered.chars().count(),
            "Sorry, that didn't work: ".chars().count() + 220
        );
        assert_eq!(
            whatsapp_error_message(&IronclawError::new("")),
            "Sorry, something went wrong with this message."
        );
        let unreachable = whatsapp_error_message(&IronclawError::model_unreachable("dns error"));
        assert!(!unreachable.contains("dns"));
    }

    #[test]
    fn jid_session_id_encodes_complete_jid_without_collisions() {
        assert_eq!(
            whatsapp_jid_session_id("15551234567@s.whatsapp.net"),
            "whatsapp-15551234567_40s_2ewhatsapp_2enet"
        );
        assert_eq!(
            whatsapp_jid_session_id("120363000000000000@g.us"),
            "whatsapp-120363000000000000_40g_2eus"
        );
        assert_ne!(
            whatsapp_jid_session_id("12345-67890@g.us"),
            whatsapp_jid_session_id("1234567890@g.us")
        );
        assert_eq!(
            whatsapp_jid_session_id("abc_def@s.whatsapp.net"),
            "whatsapp-abc__def_40s_2ewhatsapp_2enet"
        );
        for jid in [
            "15551234567@s.whatsapp.net",
            "120363000000000000@g.us",
            "123456789012345@lid",
        ] {
            assert!(whatsapp_jid_session_id(jid)
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')));
        }
    }

    #[test]
    fn session_conversation_id_roundtrips_encoded_jid() {
        for jid in [
            "15551234567@s.whatsapp.net",
            "120363000000000000@g.us",
            "abc_def@lid",
        ] {
            let session_id = format!("{}-owner", whatsapp_jid_session_id(jid));
            assert_eq!(
                whatsapp_session_conversation_id(&session_id, "owner").as_deref(),
                Some(jid)
            );
        }
        assert_eq!(
            whatsapp_session_conversation_id("whatsapp-invalid_zz-owner", "owner"),
            None
        );
    }

    #[test]
    fn legacy_transcript_path_matches_original_session_slug() {
        let path = legacy_whatsapp_transcript_path(
            std::path::Path::new("/tmp/users"),
            "+1 555-123-4567@s.whatsapp.net",
            "owner",
        )
        .expect("legacy path");
        assert_eq!(
            path,
            std::path::Path::new("/tmp/users")
                .join("whatsapp-15551234567")
                .join("whatsapp.transcript.json")
        );
        assert!(legacy_whatsapp_transcript_path(
            std::path::Path::new("/tmp/users"),
            "15551234567@s.whatsapp.net",
            "other-agent",
        )
        .is_none());
    }

    fn reply(message_id: &str, sender_id: &str, conversation_id: &str) -> ReplyReference {
        ReplyReference {
            message_id: message_id.to_string(),
            sender_id: sender_id.to_string(),
            conversation_id: conversation_id.to_string(),
            quoted_text: None,
        }
    }

    #[test]
    fn reaction_target_sets_participant_only_for_others_in_groups() {
        let own = vec!["15550000000".to_string(), "99999".to_string()];
        let group = "120363000000000000@g.us";
        assert_eq!(
            reaction_target(
                group,
                &reply("M1", "15551234567@s.whatsapp.net", group),
                &own
            ),
            ReactionTarget {
                message_id: "M1".to_string(),
                participant_jid: Some("15551234567@s.whatsapp.net".to_string()),
                is_from_me: false,
            }
        );
        assert_eq!(
            reaction_target(group, &reply("M2", "99999@lid", group), &own),
            ReactionTarget {
                message_id: "M2".to_string(),
                participant_jid: None,
                is_from_me: true,
            }
        );
        let direct = "15551234567@s.whatsapp.net";
        assert_eq!(
            reaction_target(direct, &reply("M3", direct, direct), &own),
            ReactionTarget {
                message_id: "M3".to_string(),
                participant_jid: None,
                is_from_me: false,
            }
        );
        let self_chat = "15550000000@s.whatsapp.net";
        assert!(reaction_target(self_chat, &reply("M4", self_chat, self_chat), &own).is_from_me);
    }

    #[test]
    fn reaction_messages_pass_through_recv_without_quote_reference() {
        let reaction = crate::whatsapp::WhatsAppReactionInfo {
            target_message_id: "ABC".to_string(),
            target_author: "15550000000@s.whatsapp.net".to_string(),
            emoji: "👍".to_string(),
        };
        let incoming = IncomingWhatsAppMessage {
            sender_jid: "15551234567@s.whatsapp.net".to_string(),
            author_jid: "15551234567@s.whatsapp.net".to_string(),
            text: reaction.agent_text(),
            timestamp_ms: 1,
            message_id: "R1".to_string(),
            upload: None,
            quoted_text: None,
            quote_text: None,
            peer_ids: Vec::new(),
            reaction: Some(reaction),
            group: None,
        };
        let converted = incoming_channel_message(incoming);
        assert_eq!(converted.text, "[Reacted with 👍 to message ABC]");
        assert!(converted.reply.is_none());
        let reacted_to = converted.reacted_to.expect("reacted message");
        assert_eq!(reacted_to.message_id, "ABC");
        assert_eq!(reacted_to.sender_id, "15550000000@s.whatsapp.net");
        assert!(converted.upload.is_none());
        assert_eq!(converted.conversation_id, "15551234567@s.whatsapp.net");
    }

    #[test]
    fn inbound_reply_context_is_compact() {
        let context =
            format_inbound_reply_context(" first line\n\nsecond column ").expect("reply context");
        assert_eq!(
            context,
            "[Replying to an earlier WhatsApp message: first line second column]"
        );
        assert!(format_inbound_reply_context(" \n\t ").is_none());
    }

    #[test]
    fn seeded_conversations_are_recovered_from_whatsapp_transcripts() {
        let temp = tempfile::tempdir().expect("tempdir");
        let users_root = temp.path();
        let direct = "15551234567@s.whatsapp.net";
        let group = "120363000000000000@g.us";
        for jid in [direct, group] {
            let session_id = format!("{}-owner", whatsapp_jid_session_id(jid));
            let dir = users_root.join(session_id);
            std::fs::create_dir_all(&dir).expect("session dir");
            std::fs::write(dir.join("whatsapp.transcript.json"), "{}").expect("transcript");
        }
        let other_user = format!(
            "{}-other-agent",
            whatsapp_jid_session_id("19999999999@s.whatsapp.net")
        );
        let other_dir = users_root.join(other_user);
        std::fs::create_dir_all(&other_dir).expect("other session dir");
        std::fs::write(other_dir.join("whatsapp.transcript.json"), "{}").expect("other transcript");
        std::fs::create_dir_all(users_root.join("unrelated")).expect("unrelated dir");

        assert_eq!(
            seeded_whatsapp_conversation_ids(users_root, "owner"),
            vec![direct.to_string(), group.to_string()]
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn seeded_conversations_follow_current_admission_policy() {
        let own_pn: Jid = "15550000000@s.whatsapp.net".parse().expect("own pn");
        let own_lid: Jid = "123456789012345@lid".parse().expect("own lid");
        let config = HostWhatsAppConfig {
            allowlist: vec!["+1 555-123-4567".to_string()],
            groups: vec!["120363000000000000@g.us".to_string()],
            self_chat_enabled: true,
            ..Default::default()
        };
        assert!(seeded_conversation_is_allowed(
            &config,
            "15551234567@s.whatsapp.net",
            &["15551234567@s.whatsapp.net".to_string()],
            Some(&own_pn),
            Some(&own_lid),
        ));
        assert!(seeded_conversation_is_allowed(
            &config,
            "120363000000000000@g.us",
            &["120363000000000000@g.us".to_string()],
            Some(&own_pn),
            Some(&own_lid),
        ));
        assert!(seeded_conversation_is_allowed(
            &config,
            "15550000000@s.whatsapp.net",
            &["15550000000@s.whatsapp.net".to_string()],
            Some(&own_pn),
            Some(&own_lid),
        ));
        assert!(!seeded_conversation_is_allowed(
            &config,
            "19999999999@s.whatsapp.net",
            &["19999999999@s.whatsapp.net".to_string()],
            Some(&own_pn),
            Some(&own_lid),
        ));
        assert!(!seeded_conversation_is_allowed(
            &config,
            "120363999999999999@g.us",
            &["120363999999999999@g.us".to_string()],
            Some(&own_pn),
            Some(&own_lid),
        ));
        // The owner's chat is stored under its LID, the config has the number.
        let owner = HostWhatsAppConfig {
            owner_numbers: vec!["+1 555-777-0000".to_string()],
            ..config.clone()
        };
        let ids = ["888@lid".to_string(), "15557770000".to_string()];
        for (config, allowed) in [(&owner, true), (&config, false)] {
            assert_eq!(
                seeded_conversation_is_allowed(
                    config,
                    "888@lid",
                    &ids,
                    Some(&own_pn),
                    Some(&own_lid)
                ),
                allowed
            );
        }
        let self_chat_disabled = HostWhatsAppConfig {
            self_chat_enabled: false,
            ..config
        };
        assert!(!seeded_conversation_is_allowed(
            &self_chat_disabled,
            "15550000000@s.whatsapp.net",
            &["15550000000@s.whatsapp.net".to_string()],
            Some(&own_pn),
            Some(&own_lid),
        ));
    }
    #[test]
    fn open_chat_is_found_by_number_and_prefers_the_lid_address() {
        let peers = HashMap::from([
            (
                "15557770000@s.whatsapp.net".to_string(),
                vec!["15557770000".to_string()],
            ),
            (
                "888@lid".to_string(),
                vec!["15557770000".to_string(), "888".to_string()],
            ),
            ("999@lid".to_string(), vec!["15551112222".to_string()]),
        ]);
        assert_eq!(
            open_conversation_with(&peers, "+1 555-777-0000").as_deref(),
            Some("888@lid")
        );
        assert!(open_conversation_with(&peers, "+15550009999").is_none());
    }
}
