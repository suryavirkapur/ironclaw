use super::{Channel, IncomingMessage, ReplyReference};
use crate::whatsapp::{
    markdown_to_whatsapp, send_whatsapp_artifact, send_whatsapp_message_with_reply,
    send_whatsapp_typing, start_whatsapp_bot, IncomingWhatsAppMessage,
};
use crate::{IronclawError, MAX_INBOUND_FILE_BYTES};
use common::config::HostWhatsAppConfig;
use common::proto::ironclaw::Artifact;
use std::path::Path as StdPath;
use std::sync::Arc;
use tokio::sync::mpsc;
use wacore_binary::jid::{Jid, JidExt};
use whatsapp_rust::Client;

pub(crate) struct WhatsAppChannel {
    client: Arc<Client>,
    rx: mpsc::Receiver<IncomingWhatsAppMessage>,
    config: HostWhatsAppConfig,
    /// User keys (phone number and LID) of the linked account, used to tell the
    /// owner's self-chat apart from contacts. Empty until the client reports them.
    own_user_keys: std::sync::Mutex<Vec<String>>,
}

impl WhatsAppChannel {
    pub(crate) async fn start(config: HostWhatsAppConfig) -> Result<Self, IronclawError> {
        let (client, rx) = start_whatsapp_bot(&config).await?;
        Ok(Self::new(client, rx, config))
    }

    pub(crate) fn new(
        client: Arc<Client>,
        rx: mpsc::Receiver<IncomingWhatsAppMessage>,
        config: HostWhatsAppConfig,
    ) -> Self {
        Self {
            client,
            rx,
            config,
            own_user_keys: std::sync::Mutex::new(Vec::new()),
        }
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
        let keys = [self.client.get_pn().await, self.client.get_lid().await]
            .into_iter()
            .flatten()
            .map(|jid| crate::whatsapp_user_key(&jid.to_string()))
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
            .map(|keys| crate::whatsapp_is_self_chat(conversation_id, &keys))
            .unwrap_or(false)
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
        self.config
            .max_media_bytes
            .min(MAX_INBOUND_FILE_BYTES as u64)
    }

    async fn recv(&mut self) -> Option<IncomingMessage> {
        let incoming = self.rx.recv().await?;
        self.refresh_own_user_keys().await;
        let inbound_reply_context = incoming
            .quoted_text
            .as_deref()
            .and_then(format_inbound_reply_context);
        let reply = ReplyReference {
            message_id: incoming.message_id.clone(),
            sender_id: incoming.author_jid.clone(),
            conversation_id: incoming.sender_jid.clone(),
            quoted_text: incoming.quote_text.clone(),
        };
        let converted = IncomingMessage {
            sender_id: incoming.author_jid,
            conversation_id: incoming.sender_jid,
            text: incoming.text,
            timestamp_ms: incoming.timestamp_ms,
            upload: incoming.upload,
            reply_context: inbound_reply_context,
            reply: Some(reply),
        };
        Some(converted)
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
            self.config.max_media_bytes,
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

    fn initial_user_id(&self, state: &crate::AppState, conversation_id: &str) -> String {
        // The owner's self-chat gets the personal assistant; allowlisted contacts
        // and groups get their own identity once personal MCP grants exist.
        crate::whatsapp_channel_agent(
            &state.host_config,
            conversation_id,
            self.is_self_chat(conversation_id),
        )
    }

    fn session_id(&self, conversation_id: &str, user_id: &str) -> String {
        format!("{}-{}", whatsapp_jid_session_id(conversation_id), user_id)
    }

    async fn seed_conversation_ids(&self, state: &crate::AppState) -> Vec<String> {
        self.refresh_own_user_keys().await;
        let user_id = crate::whatsapp_default_agent(&state.host_config);
        let own_pn = self.client.get_pn().await;
        let own_lid = self.client.get_lid().await;
        let mut conversations =
            seeded_whatsapp_conversation_ids(&state.host_config.storage.users_root, &user_id)
                .into_iter()
                .filter(|jid| {
                    seeded_conversation_is_allowed(
                        &self.config,
                        jid,
                        own_pn.as_ref(),
                        own_lid.as_ref(),
                    )
                })
                .collect::<Vec<_>>();
        // Proactive owner delivery must work even before the first inbound
        // assistant message has created a transcript. The owner's linked-device
        // identity is itself a direct-chat JID, so seed it as the self-chat when
        // self-chat access is enabled.
        if self.config.self_chat_enabled {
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
    let raw = err.to_string();
    let detail = raw.strip_prefix("ironclawd error: ").unwrap_or(&raw);
    let first_line = detail.lines().next().unwrap_or(detail).trim();
    let truncated = first_line.chars().take(220).collect::<String>();
    if truncated.is_empty() {
        "request failed while processing this message".to_string()
    } else {
        format!("request failed: {truncated}")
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
    crate::whatsapp::is_allowlisted(config, jid.user_base())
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

    #[test]
    fn whatsapp_error_is_short_single_line_and_useful() {
        let err = IronclawError::new(format!("{}\nhidden detail", "x".repeat(260)));
        let rendered = whatsapp_error_message(&err);
        assert!(rendered.starts_with("request failed: "));
        assert!(!rendered.contains('\n'));
        assert_eq!(
            rendered.chars().count(),
            "request failed: ".chars().count() + 220
        );
        assert_eq!(
            whatsapp_error_message(&IronclawError::new("")),
            "request failed while processing this message"
        );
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
            Some(&own_pn),
            Some(&own_lid),
        ));
        assert!(seeded_conversation_is_allowed(
            &config,
            "120363000000000000@g.us",
            Some(&own_pn),
            Some(&own_lid),
        ));
        assert!(seeded_conversation_is_allowed(
            &config,
            "15550000000@s.whatsapp.net",
            Some(&own_pn),
            Some(&own_lid),
        ));
        assert!(!seeded_conversation_is_allowed(
            &config,
            "19999999999@s.whatsapp.net",
            Some(&own_pn),
            Some(&own_lid),
        ));
        assert!(!seeded_conversation_is_allowed(
            &config,
            "120363999999999999@g.us",
            Some(&own_pn),
            Some(&own_lid),
        ));
        let self_chat_disabled = HostWhatsAppConfig {
            self_chat_enabled: false,
            ..config
        };
        assert!(!seeded_conversation_is_allowed(
            &self_chat_disabled,
            "15550000000@s.whatsapp.net",
            Some(&own_pn),
            Some(&own_lid),
        ));
    }
}
