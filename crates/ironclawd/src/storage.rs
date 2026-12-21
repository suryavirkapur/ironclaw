use common::proto::ironclaw::{message_envelope, MessageEnvelope, UploadedFile};
use memory::{
    build_memory_block, forget_memories_by_query, forget_memory_by_id, initialize_schema,
    list_core_memories, list_pinned_memories, redact_secrets, retrieve_memories, upsert_memory,
    NewMemory,
};
use prost::Message as ProstMessage;
use rusqlite::Connection;
use std::path::{Path as StdPath, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::host_planner::MEMORY_RETRIEVAL_LIMIT;
use crate::state::{AppState, IronclawError};

pub(crate) const MAX_INBOUND_FILE_BYTES: usize = 8 * 1024 * 1024;

pub(crate) fn guest_config_path() -> PathBuf {
    std::env::var("IROWCLAW_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/mnt/brain/config/irowclaw.toml"))
}

pub(crate) fn brave_api_key_for_guest() -> String {
    std::env::var("BRAVE_API_KEY")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_default()
}

pub(crate) fn brain_ext4_path(root: &StdPath, user_id: &str) -> Result<PathBuf, IronclawError> {
    if user_id.is_empty()
        || !user_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(IronclawError::new(
            "user id may contain only ASCII letters, digits, '-' and '_'",
        ));
    }
    let user_dir = root.join(user_id);
    std::fs::create_dir_all(&user_dir)
        .map_err(|err| IronclawError::new(format!("create user dir failed: {err}")))?;
    Ok(user_dir.join("brain.ext4"))
}

pub(crate) fn brain_db_path(root: &StdPath, user_id: &str) -> Result<PathBuf, IronclawError> {
    let db_dir = root.join(user_id).join("guest").join("db");
    std::fs::create_dir_all(&db_dir)
        .map_err(|err| IronclawError::new(format!("create memory db dir failed: {err}")))?;
    Ok(db_dir.join("ironclaw.db"))
}

pub(crate) fn security_db_path(root: &StdPath) -> PathBuf {
    root.join("security.db")
}

pub(crate) fn open_memory_db(state: &AppState, user_id: &str) -> Result<Connection, IronclawError> {
    let db_path = brain_db_path(&state.host_config.storage.users_root, user_id)?;
    let conn = Connection::open(db_path)
        .map_err(|err| IronclawError::new(format!("memory db open failed: {err}")))?;
    initialize_schema(&conn)
        .map_err(|err| IronclawError::new(format!("memory db schema failed: {err}")))?;
    Ok(conn)
}

pub(crate) fn open_security_db(state: &AppState) -> Result<Connection, IronclawError> {
    open_security_db_path(&state.security_db_path)
}

pub(crate) fn open_security_db_path(path: &StdPath) -> Result<Connection, IronclawError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| IronclawError::new(format!("create security db dir failed: {err}")))?;
    }
    let conn = Connection::open(path)
        .map_err(|err| IronclawError::new(format!("security db open failed: {err}")))?;
    security::initialize_schema(&conn).map_err(IronclawError::new)?;
    Ok(conn)
}

pub(crate) fn load_memory_block(
    state: &AppState,
    user_id: &str,
    query: &str,
    budget_chars: usize,
) -> Result<String, IronclawError> {
    let conn = open_memory_db(state, user_id)?;
    let now = now_ms().unwrap_or(0);
    let matches = retrieve_memories(&conn, user_id, query, MEMORY_RETRIEVAL_LIMIT, now)
        .map_err(|err| IronclawError::new(format!("memory retrieve failed: {err}")))?;
    let core = list_core_memories(
        &conn,
        user_id,
        CORE_MEMORY_MIN_IMPORTANCE,
        CORE_MEMORY_LIMIT,
    )
    .map_err(|err| IronclawError::new(format!("core memory load failed: {err}")))?;
    Ok(build_memory_block(
        &merge_core_and_matches(core, matches),
        budget_chars,
    ))
}

/// Facts at least this important are always in context, whatever the message.
const CORE_MEMORY_MIN_IMPORTANCE: i64 = 75;
const CORE_MEMORY_LIMIT: usize = 12;

fn merge_core_and_matches(
    core: Vec<memory::MemoryRow>,
    matches: Vec<memory::RetrievedMemory>,
) -> Vec<memory::RetrievedMemory> {
    let mut seen = std::collections::HashSet::new();
    let mut merged = Vec::with_capacity(core.len() + matches.len());
    for row in core {
        if seen.insert(row.id) {
            merged.push(memory::RetrievedMemory {
                memory: row,
                score: 1.0,
            });
        }
    }
    for item in matches {
        if seen.insert(item.memory.id) {
            merged.push(item);
        }
    }
    merged
}

pub(crate) enum MemoryCommand {
    Remember(String),
    Pins,
    Forget(String),
}

pub(crate) fn parse_memory_command(input: &str) -> Option<MemoryCommand> {
    let trimmed = input.trim();
    if let Some(rest) = trimmed.strip_prefix("remember ") {
        if !rest.trim().is_empty() {
            return Some(MemoryCommand::Remember(rest.trim().to_string()));
        }
    }
    if trimmed == "pins" {
        return Some(MemoryCommand::Pins);
    }
    if let Some(rest) = trimmed.strip_prefix("forget ") {
        if !rest.trim().is_empty() {
            return Some(MemoryCommand::Forget(rest.trim().to_string()));
        }
    }
    None
}

pub(crate) fn execute_memory_command(
    state: &AppState,
    user_id: &str,
    session_id: &str,
    command: MemoryCommand,
) -> Result<String, IronclawError> {
    let conn = open_memory_db(state, user_id)?;
    match command {
        MemoryCommand::Remember(text) => {
            let memory_id = upsert_memory(
                &conn,
                now_ms().unwrap_or(0),
                &NewMemory {
                    user_id: user_id.to_string(),
                    importance: 90,
                    pinned: true,
                    kind: "manual".to_string(),
                    text: redact_secrets(&text),
                    tags_json: "[\"manual\",\"pinned\"]".to_string(),
                    source_json: serde_json::json!({
                        "source": "telegram_command",
                        "session_id": session_id,
                    })
                    .to_string(),
                },
            )
            .map_err(|err| IronclawError::new(format!("remember failed: {err}")))?;
            Ok(format!("remembered pinned memory id={memory_id}"))
        }
        MemoryCommand::Pins => {
            let items = list_pinned_memories(&conn, user_id, 25)
                .map_err(|err| IronclawError::new(format!("pins failed: {err}")))?;
            if items.is_empty() {
                return Ok("no pinned memories".to_string());
            }
            let mut lines = Vec::new();
            for item in items {
                lines.push(format!("{}: {}", item.id, item.text));
            }
            Ok(lines.join("\n"))
        }
        MemoryCommand::Forget(target) => {
            if let Ok(id) = target.parse::<i64>() {
                let removed = forget_memory_by_id(&conn, user_id, id)
                    .map_err(|err| IronclawError::new(format!("forget failed: {err}")))?;
                if removed {
                    Ok(format!("forgot memory id={id}"))
                } else {
                    Ok(format!("no memory matched id={id}"))
                }
            } else {
                let removed = forget_memories_by_query(&conn, user_id, &target, 10)
                    .map_err(|err| IronclawError::new(format!("forget failed: {err}")))?;
                Ok(format!("forgot {removed} memories"))
            }
        }
    }
}

pub(crate) fn now_ms() -> Result<u64, IronclawError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|err| IronclawError::new(format!("time error: {err}")))
        .map(|duration| duration.as_millis() as u64)
}

pub(crate) fn now_epoch_seconds() -> Result<i64, IronclawError> {
    now_ms().map(|value| (value / 1000) as i64)
}

pub(crate) fn decode_websocket_upload(data: &[u8]) -> Result<UploadedFile, IronclawError> {
    let envelope = MessageEnvelope::decode(data)
        .map_err(|err| IronclawError::new(format!("invalid file upload envelope: {err}")))?;
    let Some(message_envelope::Payload::UploadedFile(mut upload)) = envelope.payload else {
        return Err(IronclawError::new(
            "binary WebSocket messages must contain an uploaded file",
        ));
    };
    validate_inbound_upload(&upload)?;
    if upload.mime_type.trim().is_empty() {
        upload.mime_type = "application/octet-stream".to_string();
    }
    Ok(upload)
}

pub(crate) fn validate_inbound_upload(upload: &UploadedFile) -> Result<(), IronclawError> {
    validate_inbound_upload_within(upload, MAX_INBOUND_FILE_BYTES as u64)
}

pub(crate) fn validate_inbound_upload_within(
    upload: &UploadedFile,
    max_bytes: u64,
) -> Result<(), IronclawError> {
    if upload.data.len() as u64 > max_bytes {
        return Err(IronclawError::new(format!(
            "file exceeds {} byte upload limit",
            max_bytes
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

pub(crate) fn ws_text_to_guest_payload(
    text: &str,
    next_msg_id: u64,
) -> (message_envelope::Payload, u64) {
    if let Some(rest) = text.strip_prefix("!toolcall ") {
        let mut parts = rest.splitn(2, '\n');
        let tool = parts.next().unwrap_or("").trim().to_string();
        let input = parts.next().unwrap_or("").to_string();
        if !tool.is_empty() {
            return (
                message_envelope::Payload::ToolCallRequest(
                    common::proto::ironclaw::ToolCallRequest {
                        call_id: next_msg_id,
                        tool,
                        input,
                    },
                ),
                next_msg_id.saturating_add(1),
            );
        }
    }

    (
        message_envelope::Payload::UserMessage(common::proto::ironclaw::UserMessage {
            text: text.to_string(),
        }),
        next_msg_id.saturating_add(1),
    )
}

#[cfg(test)]
mod main_tests {
    use super::*;
    use prost::Message;

    #[test]
    fn websocket_binary_upload_decodes_protobuf_envelope() {
        let envelope = MessageEnvelope {
            user_id: "cli".to_string(),
            session_id: "test".to_string(),
            msg_id: 9,
            timestamp_ms: 0,
            cap_token: "cap".to_string(),
            payload: Some(message_envelope::Payload::UploadedFile(UploadedFile {
                filename: "draft.pdf".to_string(),
                mime_type: "application/pdf".to_string(),
                data: b"%PDF".to_vec(),
                prompt: "Summarize".to_string(),
            })),
        };
        let encoded = envelope.encode_to_vec();
        let upload = decode_websocket_upload(&encoded).expect("decode upload");
        assert_eq!(upload.filename, "draft.pdf");
        assert_eq!(upload.data, b"%PDF");
        assert_eq!(upload.prompt, "Summarize");
    }

    #[test]
    fn inbound_upload_rejects_files_over_eight_megabytes() {
        let upload = UploadedFile {
            filename: "too-large.bin".to_string(),
            mime_type: "application/octet-stream".to_string(),
            data: vec![0; MAX_INBOUND_FILE_BYTES + 1],
            prompt: String::new(),
        };
        let error = validate_inbound_upload(&upload).expect_err("must reject oversized upload");
        assert!(error.to_string().contains("upload limit"));
    }

    #[test]
    fn websocket_toolcall_messages_route_as_tool_calls() {
        let (payload, next_msg_id) =
            ws_text_to_guest_payload("!toolcall file_read\nnotes/a.txt", 9);
        assert_eq!(next_msg_id, 10);
        match payload {
            message_envelope::Payload::ToolCallRequest(request) => {
                assert_eq!(request.call_id, 9);
                assert_eq!(request.tool, "file_read");
                assert_eq!(request.input, "notes/a.txt");
            }
            _ => panic!("expected tool call request"),
        }
    }

    #[test]
    fn websocket_plain_text_routes_as_user_message() {
        let (payload, next_msg_id) = ws_text_to_guest_payload("hello guest", 41);
        assert_eq!(next_msg_id, 42);
        match payload {
            message_envelope::Payload::UserMessage(message) => {
                assert_eq!(message.text, "hello guest");
            }
            _ => panic!("expected user message payload"),
        }
    }

    #[test]
    fn per_user_storage_rejects_path_traversal_ids() {
        let root = std::env::temp_dir().join("ironclaw-user-id-validation");
        assert!(brain_ext4_path(&root, "../other-user").is_err());
        assert!(brain_ext4_path(&root, "owner/session").is_err());
        assert!(brain_ext4_path(&root, "owner_123").is_ok());
        let _ = std::fs::remove_dir_all(root);
    }
}
