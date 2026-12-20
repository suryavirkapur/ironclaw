use base64::Engine as _;
use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::whatsapp::WhatsAppMediaKind;
use crate::ChannelError;

const GRAPH_BASE_URL: &str = "https://graph.facebook.com";
const WHATSAPP_TEXT_CHUNK_CHARS: usize = 4096;
const WHATSAPP_CAPTION_MAX_CHARS: usize = 1024;

type HmacSha256 = Hmac<Sha256>;

#[derive(Clone)]
pub struct WhatsAppCloudClient {
    client: reqwest::Client,
    access_token: String,
    phone_number_id: String,
    api_version: String,
    base_url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WhatsAppDownloadedMedia {
    pub mime_type: Option<String>,
    pub sha256: Option<String>,
    pub data: Vec<u8>,
}

impl WhatsAppCloudClient {
    pub fn new(
        access_token: impl Into<String>,
        phone_number_id: impl Into<String>,
        api_version: impl Into<String>,
    ) -> Self {
        Self::with_base_url(access_token, phone_number_id, api_version, GRAPH_BASE_URL)
    }

    pub fn with_base_url(
        access_token: impl Into<String>,
        phone_number_id: impl Into<String>,
        api_version: impl Into<String>,
        base_url: impl Into<String>,
    ) -> Self {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            client,
            access_token: access_token.into(),
            phone_number_id: phone_number_id.into(),
            api_version: normalize_api_version(api_version.into()),
            base_url: base_url.into().trim_end_matches('/').to_string(),
        }
    }

    pub fn phone_number_id(&self) -> &str {
        &self.phone_number_id
    }

    pub async fn send_text(&self, to: &str, text: &str) -> Result<Vec<String>, ChannelError> {
        let mut message_ids = Vec::new();
        for chunk in split_whatsapp_text(text, WHATSAPP_TEXT_CHUNK_CHARS) {
            let response = self
                .post_graph_json(&self.messages_url(), Self::text_request_body(to, &chunk))
                .await?;
            let ids = extract_message_ids(&response);
            if ids.is_empty() {
                return Err(ChannelError::UpstreamApi(
                    "text send response omitted message id".into(),
                ));
            }
            message_ids.extend(ids);
        }
        Ok(message_ids)
    }

    pub async fn mark_as_read(&self, message_id: &str) -> Result<(), ChannelError> {
        self.post_graph_json(
            &self.messages_url(),
            Self::mark_read_request_body(message_id),
        )
        .await?;
        Ok(())
    }

    pub async fn upload_media(
        &self,
        filename: &str,
        mime_type: &str,
        data: &[u8],
    ) -> Result<String, ChannelError> {
        let part = reqwest::multipart::Part::bytes(data.to_vec())
            .file_name(filename.to_string())
            .mime_str(mime_type)
            .map_err(|err| ChannelError::UpstreamApi(format!("invalid media MIME type: {err}")))?;
        let form = reqwest::multipart::Form::new()
            .text("messaging_product", "whatsapp")
            .text("type", mime_type.to_string())
            .part("file", part);
        let response = self
            .client
            .post(self.media_upload_url())
            .bearer_auth(&self.access_token)
            .multipart(form)
            .send()
            .await
            .map_err(|err| {
                ChannelError::UpstreamApi(format!("media upload request failed: {err}"))
            })?;
        let bytes = read_graph_response(response).await?;
        let body: serde_json::Value = serde_json::from_slice(&bytes).map_err(|err| {
            ChannelError::UpstreamApi(format!("media upload response decode failed: {err}"))
        })?;
        body.get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| ChannelError::UpstreamApi("media upload response omitted id".into()))
    }

    pub async fn send_media_by_id(
        &self,
        to: &str,
        kind: WhatsAppMediaKind,
        media_id: &str,
        caption: Option<&str>,
        filename: Option<&str>,
    ) -> Result<String, ChannelError> {
        let response = self
            .post_graph_json(
                &self.messages_url(),
                Self::media_request_body(to, kind, media_id, caption, filename),
            )
            .await?;
        extract_message_ids(&response)
            .into_iter()
            .next()
            .ok_or_else(|| {
                ChannelError::UpstreamApi("media send response omitted message id".into())
            })
    }

    pub async fn send_media(
        &self,
        to: &str,
        kind: WhatsAppMediaKind,
        filename: &str,
        mime_type: &str,
        data: &[u8],
        caption: Option<&str>,
    ) -> Result<String, ChannelError> {
        let media_id = self.upload_media(filename, mime_type, data).await?;
        self.send_media_by_id(to, kind, &media_id, caption, Some(filename))
            .await
    }

    pub async fn download_media(
        &self,
        media_id: &str,
        max_bytes: usize,
    ) -> Result<WhatsAppDownloadedMedia, ChannelError> {
        if media_id.is_empty()
            || media_id.len() > 256
            || !media_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(ChannelError::ParseFailed(
                "whatsapp media id is invalid".to_string(),
            ));
        }
        let info_body = self
            .get_graph_json(
                &self.media_info_url(media_id),
                &[("phone_number_id", self.phone_number_id.as_str())],
            )
            .await?;
        let info: WhatsAppMediaInfo = serde_json::from_value(info_body).map_err(|err| {
            ChannelError::UpstreamApi(format!("media metadata decode failed: {err}"))
        })?;
        if info.file_size.is_some_and(|size| size > max_bytes as u64) {
            return Err(ChannelError::UpstreamApi(format!(
                "media exceeds {max_bytes} byte download limit"
            )));
        }
        let mut response = self
            .client
            .get(&info.url)
            .bearer_auth(&self.access_token)
            .send()
            .await
            .map_err(|err| {
                ChannelError::UpstreamApi(format!("media download request failed: {err}"))
            })?;
        if response
            .content_length()
            .is_some_and(|size| size > max_bytes as u64)
        {
            return Err(ChannelError::UpstreamApi(format!(
                "media exceeds {max_bytes} byte download limit"
            )));
        }
        if !response.status().is_success() {
            let status = response.status();
            let bytes = response.bytes().await.map_err(|err| {
                ChannelError::UpstreamApi(format!("media download response read failed: {err}"))
            })?;
            return Err(graph_error(status, &bytes));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|err| {
            ChannelError::UpstreamApi(format!("media download response read failed: {err}"))
        })? {
            if bytes.len().saturating_add(chunk.len()) > max_bytes {
                return Err(ChannelError::UpstreamApi(format!(
                    "media exceeds {max_bytes} byte download limit"
                )));
            }
            bytes.extend_from_slice(&chunk);
        }
        let Some(expected_sha256) = info.sha256.as_deref() else {
            return Err(ChannelError::UpstreamApi(
                "media metadata omitted sha256".to_string(),
            ));
        };
        if !sha256_matches(expected_sha256, &bytes) {
            return Err(ChannelError::UpstreamApi(
                "media download sha256 mismatch".to_string(),
            ));
        }
        Ok(WhatsAppDownloadedMedia {
            mime_type: info.mime_type,
            sha256: info.sha256,
            data: bytes.to_vec(),
        })
    }

    fn messages_url(&self) -> String {
        format!(
            "{}/{}/{}/messages",
            self.base_url, self.api_version, self.phone_number_id
        )
    }

    fn media_upload_url(&self) -> String {
        format!(
            "{}/{}/{}/media",
            self.base_url, self.api_version, self.phone_number_id
        )
    }

    fn media_info_url(&self, media_id: &str) -> String {
        format!("{}/{}/{}", self.base_url, self.api_version, media_id)
    }

    fn text_request_body(to: &str, body: &str) -> serde_json::Value {
        let mut request = serde_json::json!({
            "messaging_product": "whatsapp",
            "recipient_type": "individual",
            "type": "text",
            "text": {
                "preview_url": false,
                "body": body,
            }
        });
        insert_recipient_field(&mut request, to);
        request
    }

    fn mark_read_request_body(message_id: &str) -> serde_json::Value {
        serde_json::json!({
            "messaging_product": "whatsapp",
            "status": "read",
            "message_id": message_id,
        })
    }

    fn media_request_body(
        to: &str,
        kind: WhatsAppMediaKind,
        media_id: &str,
        caption: Option<&str>,
        filename: Option<&str>,
    ) -> serde_json::Value {
        let mut media = serde_json::Map::new();
        media.insert("id".to_string(), media_id.into());
        if let Some(caption) = caption.filter(|caption| !caption.trim().is_empty()) {
            if matches!(
                kind,
                WhatsAppMediaKind::Image | WhatsAppMediaKind::Document | WhatsAppMediaKind::Video
            ) {
                media.insert(
                    "caption".to_string(),
                    caption
                        .chars()
                        .take(WHATSAPP_CAPTION_MAX_CHARS)
                        .collect::<String>()
                        .into(),
                );
            }
        }
        if kind == WhatsAppMediaKind::Document {
            if let Some(filename) = filename.filter(|filename| !filename.trim().is_empty()) {
                media.insert("filename".to_string(), filename.into());
            }
        }
        let mut request = serde_json::json!({
            "messaging_product": "whatsapp",
            "recipient_type": "individual",
            "type": kind.as_str(),
            kind.as_str(): serde_json::Value::Object(media),
        });
        insert_recipient_field(&mut request, to);
        request
    }

    async fn post_graph_json(
        &self,
        url: &str,
        body: serde_json::Value,
    ) -> Result<serde_json::Value, ChannelError> {
        let response = self
            .client
            .post(url)
            .bearer_auth(&self.access_token)
            .json(&body)
            .send()
            .await
            .map_err(|err| ChannelError::UpstreamApi(format!("graph api request failed: {err}")))?;
        let bytes = read_graph_response(response).await?;
        serde_json::from_slice(&bytes).map_err(|err| {
            ChannelError::UpstreamApi(format!("graph api response decode failed: {err}"))
        })
    }

    async fn get_graph_json(
        &self,
        url: &str,
        query: &[(&str, &str)],
    ) -> Result<serde_json::Value, ChannelError> {
        let response = self
            .client
            .get(url)
            .query(query)
            .bearer_auth(&self.access_token)
            .send()
            .await
            .map_err(|err| ChannelError::UpstreamApi(format!("graph api request failed: {err}")))?;
        let bytes = read_graph_response(response).await?;
        serde_json::from_slice(&bytes).map_err(|err| {
            ChannelError::UpstreamApi(format!("graph api response decode failed: {err}"))
        })
    }
}

fn insert_recipient_field(request: &mut serde_json::Value, recipient: &str) {
    let field = if is_business_scoped_user_id(recipient) {
        "recipient"
    } else {
        "to"
    };
    if let Some(object) = request.as_object_mut() {
        object.insert(field.to_string(), recipient.into());
    }
}

pub fn is_business_scoped_user_id(value: &str) -> bool {
    let Some((country, id)) = value.split_once('.') else {
        return false;
    };
    let id = id.strip_prefix("ENT.").unwrap_or(id);
    country.len() == 2
        && country.bytes().all(|byte| byte.is_ascii_uppercase())
        && !id.is_empty()
        && id.len() <= 128
        && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

pub fn verify_webhook_signature(
    app_secret: &str,
    body: &[u8],
    signature_header: Option<&str>,
) -> bool {
    if app_secret.is_empty() {
        return false;
    }
    let Some(provided) = signature_header.and_then(|header| header.strip_prefix("sha256=")) else {
        return false;
    };
    if provided.len() != 64 || !provided.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return false;
    }
    let Ok(mut mac) = HmacSha256::new_from_slice(app_secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    let expected = hex::encode(mac.finalize().into_bytes());
    expected.as_bytes().ct_eq(provided.as_bytes()).into()
}

pub fn split_whatsapp_text(text: &str, max_chars: usize) -> Vec<String> {
    if text.is_empty() {
        return vec![String::new()];
    }
    let max_chars = max_chars.max(1);
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_chars = 0usize;
    for character in text.chars() {
        if current_chars == max_chars {
            chunks.push(std::mem::take(&mut current));
            current_chars = 0;
        }
        current.push(character);
        current_chars += 1;
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn sha256_matches(expected: &str, data: &[u8]) -> bool {
    let digest = Sha256::digest(data);
    let expected = expected.trim();
    if expected.len() == 64 && expected.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        let actual_hex = hex::encode(digest);
        let expected_hex = expected.to_ascii_lowercase();
        return actual_hex.as_bytes().ct_eq(expected_hex.as_bytes()).into();
    }
    let actual_base64 = base64::engine::general_purpose::STANDARD.encode(digest);
    actual_base64.as_bytes().ct_eq(expected.as_bytes()).into()
}

#[derive(Deserialize)]
struct WhatsAppMediaInfo {
    url: String,
    #[serde(default)]
    mime_type: Option<String>,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default, deserialize_with = "deserialize_file_size")]
    file_size: Option<u64>,
}

fn deserialize_file_size<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| match value {
        serde_json::Value::Number(number) => number.as_u64(),
        serde_json::Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }))
}

#[derive(Deserialize)]
struct GraphErrorEnvelope {
    error: Option<GraphErrorBody>,
}

#[derive(Deserialize)]
struct GraphErrorBody {
    message: Option<String>,
    code: Option<i64>,
    error_subcode: Option<i64>,
}

async fn read_graph_response(response: reqwest::Response) -> Result<bytes::Bytes, ChannelError> {
    let status = response.status();
    let bytes = response.bytes().await.map_err(|err| {
        ChannelError::UpstreamApi(format!("graph api response read failed: {err}"))
    })?;
    if status.is_success() {
        return Ok(bytes);
    }
    Err(graph_error(status, &bytes))
}

fn graph_error(status: reqwest::StatusCode, bytes: &[u8]) -> ChannelError {
    let parsed = serde_json::from_slice::<GraphErrorEnvelope>(bytes).ok();
    let error = parsed.and_then(|envelope| envelope.error);
    let message = error
        .as_ref()
        .and_then(|body| body.message.clone())
        .unwrap_or_else(|| {
            let text = String::from_utf8_lossy(bytes);
            text.chars().take(300).collect()
        });
    let detail = format!("graph api returned {status}: {message}");
    let outside_window = error.as_ref().is_some_and(|body| {
        is_outside_customer_service_window(body.code, body.error_subcode, &message)
    });
    if outside_window {
        ChannelError::OutsideCustomerServiceWindow(detail)
    } else {
        ChannelError::UpstreamApi(detail)
    }
}

fn is_outside_customer_service_window(
    code: Option<i64>,
    _subcode: Option<i64>,
    message: &str,
) -> bool {
    if code == Some(131_047) {
        return true;
    }
    let lowercase = message.to_ascii_lowercase();
    lowercase.contains("customer service window")
        || (lowercase.contains("24-hour") || lowercase.contains("24 hour"))
            && lowercase.contains("window")
}

fn extract_message_ids(body: &serde_json::Value) -> Vec<String> {
    body.get("messages")
        .and_then(serde_json::Value::as_array)
        .map(|messages| {
            messages
                .iter()
                .filter_map(|message| {
                    message
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn normalize_api_version(version: String) -> String {
    let trimmed = version.trim().trim_matches('/');
    if trimmed.starts_with('v') {
        trimmed.to_string()
    } else {
        format!("v{trimmed}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_client() -> WhatsAppCloudClient {
        WhatsAppCloudClient::with_base_url(
            "token",
            "109876543210987",
            "24.0",
            "https://graph.example.test/",
        )
    }

    #[test]
    fn verifies_valid_signature_and_rejects_invalid_or_missing_signatures() {
        let body = br#"{"object":"whatsapp_business_account"}"#;
        let valid = "sha256=b6978b21c4467654c466607663db9b43fae44b71083568df403e0a077089208e";
        assert!(verify_webhook_signature(
            "test-app-secret",
            body,
            Some(valid)
        ));
        assert!(!verify_webhook_signature(
            "test-app-secret",
            body,
            Some("sha256=b6978b21c4467654c466607663db9b43fae44b71083568df403e0a077089208f")
        ));
        assert!(!verify_webhook_signature("test-app-secret", body, None));
        assert!(!verify_webhook_signature(
            "test-app-secret",
            body,
            Some("b6978b21c4467654c466607663db9b43fae44b71083568df403e0a077089208e")
        ));
        assert!(!verify_webhook_signature("", body, Some(valid)));
    }

    #[test]
    fn graph_urls_are_constructed_with_normalized_version() {
        let client = test_client();
        assert_eq!(
            client.messages_url(),
            "https://graph.example.test/v24.0/109876543210987/messages"
        );
        assert_eq!(
            client.media_upload_url(),
            "https://graph.example.test/v24.0/109876543210987/media"
        );
        assert_eq!(
            client.media_info_url("media-1"),
            "https://graph.example.test/v24.0/media-1"
        );
    }

    #[test]
    fn text_and_read_request_bodies_match_graph_api_shape() {
        let text = WhatsAppCloudClient::text_request_body("15551234567", "hello");
        assert_eq!(text["messaging_product"], "whatsapp");
        assert_eq!(text["recipient_type"], "individual");
        assert_eq!(text["to"], "15551234567");
        assert_eq!(text["type"], "text");
        assert_eq!(text["text"]["preview_url"], false);
        assert_eq!(text["text"]["body"], "hello");

        let read = WhatsAppCloudClient::mark_read_request_body("wamid.1");
        assert_eq!(
            read,
            serde_json::json!({
                "messaging_product": "whatsapp",
                "status": "read",
                "message_id": "wamid.1"
            })
        );
    }

    #[test]
    fn business_scoped_user_ids_use_recipient_instead_of_to() {
        let text = WhatsAppCloudClient::text_request_body("US.13491208655302741918", "hello");
        assert_eq!(text["recipient"], "US.13491208655302741918");
        assert!(text.get("to").is_none());

        assert!(is_business_scoped_user_id("US.13491208655302741918"));
        assert!(is_business_scoped_user_id("US.ENT.11815799212886844830"));
        assert!(!is_business_scoped_user_id("15551234567"));
        assert!(!is_business_scoped_user_id("us.13491208655302741918"));
        assert!(!is_business_scoped_user_id("US.bad/id"));
    }

    #[test]
    fn media_request_body_uses_media_id_and_supported_caption_fields() {
        let body = WhatsAppCloudClient::media_request_body(
            "15551234567",
            WhatsAppMediaKind::Document,
            "media-id",
            Some("caption"),
            Some("report.pdf"),
        );
        assert_eq!(body["type"], "document");
        assert_eq!(body["document"]["id"], "media-id");
        assert_eq!(body["document"]["caption"], "caption");
        assert_eq!(body["document"]["filename"], "report.pdf");

        let audio = WhatsAppCloudClient::media_request_body(
            "15551234567",
            WhatsAppMediaKind::Audio,
            "audio-id",
            Some("not supported"),
            None,
        );
        assert_eq!(audio["audio"]["id"], "audio-id");
        assert!(audio["audio"].get("caption").is_none());
    }

    #[test]
    fn text_chunks_are_unicode_safe_and_limited_to_4096_chars() {
        let text = "é".repeat(4097);
        let chunks = split_whatsapp_text(&text, 4096);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].chars().count(), 4096);
        assert_eq!(chunks[1], "é");
        assert_eq!(split_whatsapp_text("", 4096), vec![String::new()]);
    }

    #[test]
    fn graph_error_detects_outside_customer_service_window() {
        let body = serde_json::json!({
            "error": {
                "message": "Message failed to send because more than 24 hours have passed since the customer last replied",
                "type": "OAuthException",
                "code": 131047,
                "error_subcode": 0,
                "fbtrace_id": "trace"
            }
        });
        let error = graph_error(
            reqwest::StatusCode::BAD_REQUEST,
            body.to_string().as_bytes(),
        );
        assert!(matches!(
            error,
            ChannelError::OutsideCustomerServiceWindow(_)
        ));
        assert!(error
            .to_string()
            .contains("24-hour customer service window"));
    }

    #[test]
    fn sha256_accepts_meta_base64_and_hex_encodings() {
        let data = b"hello whatsapp media";
        let digest = Sha256::digest(data);
        let base64_hash = base64::engine::general_purpose::STANDARD.encode(digest);
        let hex_hash = hex::encode(digest);
        assert!(sha256_matches(&base64_hash, data));
        assert!(sha256_matches(&hex_hash, data));
        assert!(sha256_matches(&hex_hash.to_ascii_uppercase(), data));
        assert!(!sha256_matches(&base64_hash, b"different"));
        assert!(!sha256_matches("not-a-hash", data));
    }

    #[tokio::test]
    async fn download_media_enforces_hash_and_size_limits() {
        use axum::{routing::get, Json, Router};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock graph server");
        let address = listener.local_addr().expect("mock server address");
        let base_url = format!("http://{address}");
        let media_bytes = b"hello whatsapp media".to_vec();
        let media_sha256 =
            base64::engine::general_purpose::STANDARD.encode(Sha256::digest(&media_bytes));
        let download_url = format!("{base_url}/download/media");

        let ok_body = serde_json::json!({
            "url": download_url,
            "mime_type": "text/plain",
            "sha256": media_sha256,
            "file_size": media_bytes.len().to_string(),
        });
        let bad_sha_body = serde_json::json!({
            "url": format!("{base_url}/download/media"),
            "mime_type": "text/plain",
            "sha256": "0".repeat(64),
            "file_size": media_bytes.len(),
        });
        let large_body = serde_json::json!({
            "url": format!("{base_url}/download/media"),
            "mime_type": "text/plain",
            "sha256": hex::encode(Sha256::digest(&media_bytes)),
            "file_size": "2048",
        });
        let download_bytes = bytes::Bytes::from(media_bytes.clone());
        let app = Router::new()
            .route(
                "/v24.0/media-ok",
                get(move || {
                    let body = ok_body.clone();
                    async move { Json(body) }
                }),
            )
            .route(
                "/v24.0/media-bad-sha",
                get(move || {
                    let body = bad_sha_body.clone();
                    async move { Json(body) }
                }),
            )
            .route(
                "/v24.0/media-large",
                get(move || {
                    let body = large_body.clone();
                    async move { Json(body) }
                }),
            )
            .route(
                "/download/media",
                get(move || {
                    let body = download_bytes.clone();
                    async move { body }
                }),
            );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("mock graph server");
        });

        let client =
            WhatsAppCloudClient::with_base_url("token", "109876543210987", "v24.0", &base_url);
        let downloaded = client
            .download_media("media-ok", 1024)
            .await
            .expect("valid media download");
        assert_eq!(downloaded.data, media_bytes);
        assert_eq!(downloaded.mime_type.as_deref(), Some("text/plain"));
        assert_eq!(downloaded.sha256.as_deref(), Some(media_sha256.as_str()));

        let hash_error = client
            .download_media("media-bad-sha", 1024)
            .await
            .expect_err("sha mismatch must fail");
        assert!(hash_error.to_string().contains("sha256 mismatch"));
        let size_error = client
            .download_media("media-large", 1024)
            .await
            .expect_err("oversized media must fail");
        assert!(size_error.to_string().contains("download limit"));
        let invalid_id_error = client
            .download_media("../not-a-media-id", 1024)
            .await
            .expect_err("path-like media ids must fail before a request");
        assert!(invalid_id_error.to_string().contains("media id is invalid"));
        server.abort();
    }

    #[derive(Clone, Default)]
    struct CaptureState {
        requests: std::sync::Arc<tokio::sync::Mutex<Vec<CapturedRequest>>>,
    }

    struct CapturedRequest {
        kind: &'static str,
        content_type: String,
        authorization: String,
        body: bytes::Bytes,
    }

    async fn capture_upload(
        axum::extract::State(state): axum::extract::State<CaptureState>,
        headers: axum::http::HeaderMap,
        body: bytes::Bytes,
    ) -> axum::Json<serde_json::Value> {
        record_request(&state, "upload", &headers, body).await;
        axum::Json(serde_json::json!({"id": "uploaded-media-id"}))
    }

    async fn capture_message(
        axum::extract::State(state): axum::extract::State<CaptureState>,
        headers: axum::http::HeaderMap,
        body: bytes::Bytes,
    ) -> axum::Json<serde_json::Value> {
        record_request(&state, "message", &headers, body).await;
        axum::Json(serde_json::json!({
            "messaging_product": "whatsapp",
            "contacts": [{"input": "15551234567", "wa_id": "15551234567"}],
            "messages": [{"id": "wamid.outbound"}]
        }))
    }

    async fn record_request(
        state: &CaptureState,
        kind: &'static str,
        headers: &axum::http::HeaderMap,
        body: bytes::Bytes,
    ) {
        let content_type = headers
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        let authorization = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        state.requests.lock().await.push(CapturedRequest {
            kind,
            content_type,
            authorization,
            body,
        });
    }

    #[tokio::test]
    async fn send_media_uploads_multipart_then_sends_media_id() {
        use axum::{routing::post, Router};

        let state = CaptureState::default();
        let app = Router::new()
            .route("/v24.0/109876543210987/media", post(capture_upload))
            .route("/v24.0/109876543210987/messages", post(capture_message))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock graph server");
        let address = listener.local_addr().expect("mock server address");
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("mock graph server");
        });

        let client = WhatsAppCloudClient::with_base_url(
            "token",
            "109876543210987",
            "v24.0",
            format!("http://{address}"),
        );
        let message_id = client
            .send_media(
                "15551234567",
                WhatsAppMediaKind::Document,
                "report.pdf",
                "application/pdf",
                b"%PDF-1.7",
                Some("quarterly report"),
            )
            .await
            .expect("media upload and send");
        assert_eq!(message_id, "wamid.outbound");

        let requests = state.requests.lock().await;
        assert_eq!(requests.len(), 2);
        let upload = &requests[0];
        assert_eq!(upload.kind, "upload");
        assert_eq!(upload.authorization, "Bearer token");
        assert!(upload
            .content_type
            .starts_with("multipart/form-data; boundary="));
        let upload_body = String::from_utf8_lossy(&upload.body);
        assert!(upload_body.contains("name=\"messaging_product\""));
        assert!(upload_body.contains("whatsapp"));
        assert!(upload_body.contains("name=\"type\""));
        assert!(upload_body.contains("application/pdf"));
        assert!(upload_body.contains("filename=\"report.pdf\""));
        assert!(upload_body.contains("%PDF-1.7"));

        let message = &requests[1];
        assert_eq!(message.kind, "message");
        assert_eq!(message.authorization, "Bearer token");
        assert_eq!(message.content_type, "application/json");
        let message_body: serde_json::Value =
            serde_json::from_slice(&message.body).expect("message send json");
        assert_eq!(message_body["messaging_product"], "whatsapp");
        assert_eq!(message_body["to"], "15551234567");
        assert_eq!(message_body["type"], "document");
        assert_eq!(message_body["document"]["id"], "uploaded-media-id");
        assert_eq!(message_body["document"]["caption"], "quarterly report");
        assert_eq!(message_body["document"]["filename"], "report.pdf");
        drop(requests);
        server.abort();
    }
}
