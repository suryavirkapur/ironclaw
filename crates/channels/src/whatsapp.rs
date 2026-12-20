use serde::Deserialize;
use std::collections::{HashSet, VecDeque};
use utoipa::ToSchema;

use crate::ChannelError;

#[derive(Debug, Deserialize, ToSchema)]
pub struct WhatsAppWebhook {
    pub object: String,
    pub entry: Vec<WhatsAppEntry>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct WhatsAppEntry {
    pub id: String,
    pub changes: Vec<WhatsAppChange>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct WhatsAppChange {
    pub field: String,
    pub value: WhatsAppValue,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct WhatsAppValue {
    #[serde(default)]
    pub messaging_product: String,
    #[serde(default)]
    pub metadata: WhatsAppMetadata,
    #[serde(default)]
    pub contacts: Vec<WhatsAppContact>,
    #[serde(default)]
    pub messages: Vec<WhatsAppInboundMessage>,
    #[serde(default)]
    pub statuses: Vec<WhatsAppStatus>,
}

#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct WhatsAppMetadata {
    pub display_phone_number: String,
    pub phone_number_id: String,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct WhatsAppContact {
    #[serde(default)]
    pub profile: Option<WhatsAppProfile>,
    #[serde(default)]
    pub wa_id: Option<String>,
    #[serde(default)]
    pub user_id: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct WhatsAppProfile {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct WhatsAppStatus {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub timestamp: String,
    #[serde(default)]
    pub recipient_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct WhatsAppInboundMessage {
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub from_user_id: Option<String>,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub timestamp: String,
    #[serde(default, rename = "type")]
    pub msg_type: String,
    #[serde(default)]
    pub text: Option<WhatsAppText>,
    #[serde(default)]
    pub image: Option<WhatsAppMedia>,
    #[serde(default)]
    pub audio: Option<WhatsAppMedia>,
    #[serde(default)]
    pub document: Option<WhatsAppMedia>,
    #[serde(default)]
    pub video: Option<WhatsAppMedia>,
    #[serde(default)]
    pub sticker: Option<WhatsAppMedia>,
    #[serde(default)]
    pub location: Option<WhatsAppLocation>,
    #[serde(default)]
    pub interactive: Option<WhatsAppInteractive>,
    #[serde(default)]
    pub reaction: Option<WhatsAppReaction>,
    #[serde(default)]
    pub context: Option<WhatsAppMessageContext>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct WhatsAppText {
    #[serde(default)]
    pub body: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, ToSchema)]
pub struct WhatsAppMedia {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub caption: Option<String>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub voice: Option<bool>,
    #[serde(default)]
    pub animated: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct WhatsAppLocation {
    pub latitude: f64,
    pub longitude: f64,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub address: Option<String>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct WhatsAppInteractive {
    #[serde(rename = "type")]
    pub interactive_type: String,
    #[serde(default)]
    pub button_reply: Option<WhatsAppButtonReply>,
    #[serde(default)]
    pub list_reply: Option<WhatsAppListReply>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct WhatsAppButtonReply {
    pub id: String,
    pub title: String,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct WhatsAppListReply {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct WhatsAppReaction {
    pub message_id: String,
    #[serde(default)]
    pub emoji: String,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct WhatsAppMessageContext {
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WhatsAppMediaKind {
    Image,
    Audio,
    Document,
    Video,
    Sticker,
}

impl WhatsAppMediaKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Audio => "audio",
            Self::Document => "document",
            Self::Video => "video",
            Self::Sticker => "sticker",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum WhatsAppMessageContent {
    Text {
        body: String,
    },
    Media {
        kind: WhatsAppMediaKind,
        media: WhatsAppMedia,
    },
    Location {
        latitude: f64,
        longitude: f64,
        name: Option<String>,
        address: Option<String>,
    },
    InteractiveReply {
        reply_type: String,
        id: String,
        title: String,
        description: Option<String>,
    },
    Reaction {
        message_id: String,
        emoji: String,
    },
    Unsupported {
        message_type: String,
    },
}

impl WhatsAppMessageContent {
    pub fn media(kind: WhatsAppMediaKind, media: WhatsAppMedia) -> Self {
        Self::Media { kind, media }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct WhatsAppParsedMessage {
    pub id: String,
    pub sender_id: String,
    pub business_phone_number_id: String,
    pub timestamp: i64,
    pub content: WhatsAppMessageContent,
    pub reply_to_message_id: Option<String>,
}

pub fn parse_webhook_messages(webhook: WhatsAppWebhook) -> Vec<WhatsAppParsedMessage> {
    if webhook.object != "whatsapp_business_account" {
        return Vec::new();
    }
    let mut parsed = Vec::new();
    for entry in webhook.entry {
        for change in entry.changes {
            if change.field != "messages" {
                continue;
            }
            let business_phone_number_id = change.value.metadata.phone_number_id;
            for message in change.value.messages {
                let mut message = parse_inbound_message(message);
                message.business_phone_number_id = business_phone_number_id.clone();
                parsed.push(message);
            }
        }
    }
    parsed
}

fn parse_inbound_message(message: WhatsAppInboundMessage) -> WhatsAppParsedMessage {
    let timestamp = message.timestamp.parse().unwrap_or(0);
    let reply_to_message_id = message
        .context
        .as_ref()
        .and_then(|context| context.id.clone());
    let content = match message.msg_type.as_str() {
        "text" => message.text.map_or_else(
            || unsupported_content(&message.msg_type),
            |text| WhatsAppMessageContent::Text { body: text.body },
        ),
        "image" => media_content(&message.msg_type, message.image, WhatsAppMediaKind::Image),
        "audio" => media_content(&message.msg_type, message.audio, WhatsAppMediaKind::Audio),
        "document" => media_content(
            &message.msg_type,
            message.document,
            WhatsAppMediaKind::Document,
        ),
        "video" => media_content(&message.msg_type, message.video, WhatsAppMediaKind::Video),
        "sticker" => media_content(
            &message.msg_type,
            message.sticker,
            WhatsAppMediaKind::Sticker,
        ),
        "location" => message.location.map_or_else(
            || unsupported_content(&message.msg_type),
            |location| WhatsAppMessageContent::Location {
                latitude: location.latitude,
                longitude: location.longitude,
                name: location.name,
                address: location.address,
            },
        ),
        "interactive" => message
            .interactive
            .as_ref()
            .and_then(parse_interactive_reply)
            .unwrap_or_else(|| unsupported_content(&message.msg_type)),
        "reaction" => message.reaction.map_or_else(
            || unsupported_content(&message.msg_type),
            |reaction| WhatsAppMessageContent::Reaction {
                message_id: reaction.message_id,
                emoji: reaction.emoji,
            },
        ),
        _ => unsupported_content(&message.msg_type),
    };
    let sender_id = message
        .from
        .filter(|sender| !sender.trim().is_empty())
        .or(message.from_user_id)
        .unwrap_or_default();
    WhatsAppParsedMessage {
        id: message.id,
        sender_id,
        business_phone_number_id: String::new(),
        timestamp,
        content,
        reply_to_message_id,
    }
}

fn media_content(
    message_type: &str,
    media: Option<WhatsAppMedia>,
    kind: WhatsAppMediaKind,
) -> WhatsAppMessageContent {
    media.map_or_else(
        || unsupported_content(message_type),
        |media| WhatsAppMessageContent::media(kind, media),
    )
}

fn parse_interactive_reply(interactive: &WhatsAppInteractive) -> Option<WhatsAppMessageContent> {
    if let Some(reply) = interactive.button_reply.as_ref() {
        return Some(WhatsAppMessageContent::InteractiveReply {
            reply_type: interactive.interactive_type.clone(),
            id: reply.id.clone(),
            title: reply.title.clone(),
            description: None,
        });
    }
    interactive
        .list_reply
        .as_ref()
        .map(|reply| WhatsAppMessageContent::InteractiveReply {
            reply_type: interactive.interactive_type.clone(),
            id: reply.id.clone(),
            title: reply.title.clone(),
            description: reply.description.clone(),
        })
}

fn unsupported_content(message_type: &str) -> WhatsAppMessageContent {
    WhatsAppMessageContent::Unsupported {
        message_type: message_type.to_string(),
    }
}

/// parse whatsapp cloud api webhook text messages into the shared inbound shape
///
/// This is a text-only compatibility wrapper. Use [`parse_webhook_messages`] to
/// preserve media, location, interactive, reaction, and unsupported message metadata.
pub fn parse_webhook(
    webhook: WhatsAppWebhook,
) -> Result<Vec<super::telegram::InboundMessage>, ChannelError> {
    let messages = parse_webhook_messages(webhook)
        .into_iter()
        .filter_map(|message| match message.content {
            WhatsAppMessageContent::Text { body } => Some(super::telegram::InboundMessage {
                channel: "whatsapp".into(),
                sender_id: message.sender_id,
                text: body,
                timestamp: message.timestamp,
            }),
            _ => None,
        })
        .collect::<Vec<_>>();
    Ok(messages)
}

pub struct WhatsAppMessageDeduper {
    capacity: usize,
    seen: HashSet<String>,
    order: VecDeque<String>,
}

impl WhatsAppMessageDeduper {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            seen: HashSet::new(),
            order: VecDeque::new(),
        }
    }

    pub fn is_duplicate(&mut self, message_id: &str) -> bool {
        if message_id.is_empty() {
            return false;
        }
        if !self.seen.insert(message_id.to_string()) {
            return true;
        }
        self.order.push_back(message_id.to_string());
        while self.order.len() > self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.seen.remove(&oldest);
            }
        }
        false
    }
}

impl Default for WhatsAppMessageDeduper {
    fn default() -> Self {
        Self::with_capacity(2048)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse_single(message: serde_json::Value) -> WhatsAppParsedMessage {
        parse_single_with_contacts(
            message,
            json!([{
                "profile": {"name": "Ada Lovelace"},
                "wa_id": "15551234567",
                "user_id": "US.13491208655302741918"
            }]),
        )
    }

    fn parse_single_with_contacts(
        message: serde_json::Value,
        contacts: serde_json::Value,
    ) -> WhatsAppParsedMessage {
        let payload = json!({
            "object": "whatsapp_business_account",
            "entry": [{
                "id": "123456789012345",
                "changes": [{
                    "field": "messages",
                    "value": {
                        "messaging_product": "whatsapp",
                        "metadata": {
                            "display_phone_number": "15550001111",
                            "phone_number_id": "109876543210987"
                        },
                        "contacts": contacts,
                        "messages": [message]
                    }
                }]
            }]
        });
        let webhook: WhatsAppWebhook = serde_json::from_value(payload).expect("webhook fixture");
        let mut messages = parse_webhook_messages(webhook);
        assert_eq!(messages.len(), 1);
        messages.remove(0)
    }

    fn media_fixture() -> serde_json::Value {
        json!({
            "id": "media-id-1",
            "mime_type": "image/jpeg",
            "sha256": "abc123",
            "caption": "look at this"
        })
    }

    #[test]
    fn parses_text_message() {
        let parsed = parse_single(json!({
            "from": "15551234567",
            "id": "wamid.text",
            "timestamp": "1735689600",
            "type": "text",
            "text": {"body": "hello agent"}
        }));
        assert_eq!(parsed.sender_id, "15551234567");
        assert_eq!(parsed.business_phone_number_id, "109876543210987");
        assert_eq!(parsed.timestamp, 1735689600);
        assert_eq!(
            parsed.content,
            WhatsAppMessageContent::Text {
                body: "hello agent".to_string()
            }
        );
    }

    #[test]
    fn parses_business_scoped_sender_when_phone_number_is_omitted() {
        let parsed = parse_single_with_contacts(
            json!({
                "from_user_id": "US.13491208655302741918",
                "id": "wamid.bsuid",
                "timestamp": "1735689600",
                "type": "text",
                "text": {"body": "hello from a username"}
            }),
            json!([{
                "profile": {"username": "ada_lovelace"},
                "user_id": "US.13491208655302741918"
            }]),
        );
        assert_eq!(parsed.sender_id, "US.13491208655302741918");
        assert!(matches!(
            parsed.content,
            WhatsAppMessageContent::Text { .. }
        ));
    }

    #[test]
    fn parses_image_message() {
        let mut image = media_fixture();
        image["caption"] = json!("please inspect");
        let parsed = parse_single(json!({
            "from": "15551234567",
            "id": "wamid.image",
            "timestamp": "1735689601",
            "type": "image",
            "image": image
        }));
        let WhatsAppMessageContent::Media { kind, media } = parsed.content else {
            panic!("expected media");
        };
        assert_eq!(kind, WhatsAppMediaKind::Image);
        assert_eq!(media.id, "media-id-1");
        assert_eq!(media.caption.as_deref(), Some("please inspect"));
    }

    #[test]
    fn parses_voice_audio_message() {
        let parsed = parse_single(json!({
            "from": "15551234567",
            "id": "wamid.audio",
            "timestamp": "1735689602",
            "type": "audio",
            "audio": {
                "id": "audio-id",
                "mime_type": "audio/ogg; codecs=opus",
                "sha256": "audio-sha",
                "voice": true
            }
        }));
        let WhatsAppMessageContent::Media { kind, media } = parsed.content else {
            panic!("expected media");
        };
        assert_eq!(kind, WhatsAppMediaKind::Audio);
        assert_eq!(media.voice, Some(true));
    }

    #[test]
    fn parses_document_message() {
        let parsed = parse_single(json!({
            "from": "15551234567",
            "id": "wamid.document",
            "timestamp": "1735689603",
            "type": "document",
            "document": {
                "id": "document-id",
                "mime_type": "application/pdf",
                "sha256": "document-sha",
                "filename": "quarterly report.pdf",
                "caption": "summarize this"
            }
        }));
        let WhatsAppMessageContent::Media { kind, media } = parsed.content else {
            panic!("expected media");
        };
        assert_eq!(kind, WhatsAppMediaKind::Document);
        assert_eq!(media.filename.as_deref(), Some("quarterly report.pdf"));
    }

    #[test]
    fn parses_video_and_sticker_messages() {
        let video = parse_single(json!({
            "from": "15551234567",
            "id": "wamid.video",
            "timestamp": "1735689604",
            "type": "video",
            "video": {
                "id": "video-id",
                "mime_type": "video/mp4",
                "sha256": "video-sha"
            }
        }));
        assert!(matches!(
            video.content,
            WhatsAppMessageContent::Media {
                kind: WhatsAppMediaKind::Video,
                ..
            }
        ));

        let sticker = parse_single(json!({
            "from": "15551234567",
            "id": "wamid.sticker",
            "timestamp": "1735689605",
            "type": "sticker",
            "sticker": {
                "id": "sticker-id",
                "mime_type": "image/webp",
                "sha256": "sticker-sha",
                "animated": false
            }
        }));
        let WhatsAppMessageContent::Media { kind, media } = sticker.content else {
            panic!("expected media");
        };
        assert_eq!(kind, WhatsAppMediaKind::Sticker);
        assert_eq!(media.animated, Some(false));
    }

    #[test]
    fn parses_location_message() {
        let parsed = parse_single(json!({
            "from": "15551234567",
            "id": "wamid.location",
            "timestamp": "1735689606",
            "type": "location",
            "location": {
                "latitude": 37.4220,
                "longitude": -122.0841,
                "name": "Googleplex",
                "address": "1600 Amphitheatre Parkway"
            }
        }));
        assert_eq!(
            parsed.content,
            WhatsAppMessageContent::Location {
                latitude: 37.4220,
                longitude: -122.0841,
                name: Some("Googleplex".to_string()),
                address: Some("1600 Amphitheatre Parkway".to_string()),
            }
        );
    }

    #[test]
    fn parses_interactive_button_and_list_replies() {
        let button = parse_single(json!({
            "from": "15551234567",
            "id": "wamid.button",
            "timestamp": "1735689607",
            "type": "interactive",
            "interactive": {
                "type": "button_reply",
                "button_reply": {"id": "approve", "title": "Approve"}
            }
        }));
        assert_eq!(
            button.content,
            WhatsAppMessageContent::InteractiveReply {
                reply_type: "button_reply".to_string(),
                id: "approve".to_string(),
                title: "Approve".to_string(),
                description: None,
            }
        );

        let list = parse_single(json!({
            "from": "15551234567",
            "id": "wamid.list",
            "timestamp": "1735689608",
            "type": "interactive",
            "interactive": {
                "type": "list_reply",
                "list_reply": {
                    "id": "option-2",
                    "title": "Second option",
                    "description": "The second choice"
                }
            }
        }));
        assert_eq!(
            list.content,
            WhatsAppMessageContent::InteractiveReply {
                reply_type: "list_reply".to_string(),
                id: "option-2".to_string(),
                title: "Second option".to_string(),
                description: Some("The second choice".to_string()),
            }
        );
    }

    #[test]
    fn parses_reaction_message() {
        let parsed = parse_single(json!({
            "from": "15551234567",
            "id": "wamid.reaction",
            "timestamp": "1735689609",
            "type": "reaction",
            "reaction": {"message_id": "wamid.original", "emoji": "👍"}
        }));
        assert_eq!(
            parsed.content,
            WhatsAppMessageContent::Reaction {
                message_id: "wamid.original".to_string(),
                emoji: "👍".to_string(),
            }
        );
    }

    #[test]
    fn status_updates_are_ignored_without_error() {
        let payload = json!({
            "object": "whatsapp_business_account",
            "entry": [{
                "id": "123456789012345",
                "changes": [{
                    "field": "messages",
                    "value": {
                        "messaging_product": "whatsapp",
                        "metadata": {
                            "display_phone_number": "15550001111",
                            "phone_number_id": "109876543210987"
                        },
                        "statuses": [{
                            "id": "wamid.sent",
                            "status": "sent",
                            "timestamp": "1735689610",
                            "recipient_id": "15551234567",
                            "conversation": {
                                "id": "conversation-id",
                                "origin": {"type": "user_initiated"}
                            },
                            "pricing": {
                                "billable": true,
                                "pricing_model": "CBP",
                                "category": "service"
                            }
                        }]
                    }
                }]
            }]
        });
        let webhook: WhatsAppWebhook = serde_json::from_value(payload).expect("status fixture");
        assert!(parse_webhook_messages(webhook).is_empty());
    }

    #[test]
    fn unknown_or_malformed_message_types_do_not_fail_the_batch() {
        let parsed = parse_single(json!({
            "from": "15551234567",
            "id": "wamid.unknown",
            "timestamp": "1735689611",
            "type": "order",
            "order": {"catalog_id": "catalog", "product_items": []}
        }));
        assert_eq!(
            parsed.content,
            WhatsAppMessageContent::Unsupported {
                message_type: "order".to_string()
            }
        );
    }

    #[test]
    fn non_message_webhook_fields_are_skipped_without_blocking_messages() {
        let payload = json!({
            "object": "whatsapp_business_account",
            "entry": [{
                "id": "123456789012345",
                "changes": [
                    {
                        "field": "account_update",
                        "value": {"event": "PARTNER_ADDED"}
                    },
                    {
                        "field": "messages",
                        "value": {
                            "messaging_product": "whatsapp",
                            "metadata": {
                                "display_phone_number": "15550001111",
                                "phone_number_id": "109876543210987"
                            },
                            "messages": [{
                                "from": "15551234567",
                                "id": "wamid.text",
                                "timestamp": "1735689600",
                                "type": "text",
                                "text": {"body": "hello agent"}
                            }]
                        }
                    }
                ]
            }]
        });
        let webhook: WhatsAppWebhook = serde_json::from_value(payload).expect("webhook fixture");
        let messages = parse_webhook_messages(webhook);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].sender_id, "15551234567");
    }

    #[test]
    fn deduper_rejects_retries_and_evicts_old_ids() {
        let mut deduper = WhatsAppMessageDeduper::with_capacity(2);
        assert!(!deduper.is_duplicate("one"));
        assert!(deduper.is_duplicate("one"));
        assert!(!deduper.is_duplicate("two"));
        assert!(!deduper.is_duplicate("three"));
        assert!(!deduper.is_duplicate("one"));
        assert!(deduper.is_duplicate("three"));
    }
}
