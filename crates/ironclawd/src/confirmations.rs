use crate::private_store::{read_private_json, write_private_json};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const DEFAULT_CONFIRMATION_TTL_MS: u64 = 5 * 60 * 1000;
const CONFIRMATION_FILE_VERSION: u32 = 1;
const CODE_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const CODE_LEN: usize = 6;
const MAX_PENDING_ACTIONS_PER_USER: usize = 16;
const MAX_PENDING_ACTIONS_TOTAL: usize = 128;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct PendingMcpAction {
    pub code: String,
    pub user_id: String,
    pub server: String,
    pub tool: String,
    pub arguments: Value,
    pub summary: String,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // Non-user variants exist to make the negative security case explicit/testable.
pub enum ConfirmationInputSource {
    /// A message received directly from the channel user. This is the only
    /// source allowed to authorize a pending side effect.
    UserIngress,
    ModelOutput,
    ToolOutput,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ConfirmationConsume {
    NoConfirmation,
    UntrustedSource,
    WrongCode,
    Expired,
    Ready(Box<PendingMcpAction>),
}

#[derive(Debug, Deserialize, Serialize)]
struct PendingActionFile {
    #[serde(default = "confirmation_file_version")]
    version: u32,
    #[serde(default)]
    actions: Vec<PendingMcpAction>,
}

fn confirmation_file_version() -> u32 {
    CONFIRMATION_FILE_VERSION
}

struct PendingState {
    actions: Vec<PendingMcpAction>,
}

/// Host-local pending-action store. Persisting it makes restart behavior
/// explicit while mode-0600 storage keeps action arguments away from other
/// host users. Actions are single-use and expire quickly.
pub struct PendingActionStore {
    path: PathBuf,
    ttl_ms: u64,
    state: Mutex<PendingState>,
}

impl PendingActionStore {
    pub fn open(path: &Path, ttl_ms: u64) -> Result<Self, String> {
        let actions = match read_private_json::<PendingActionFile>(path)? {
            Some(file) => {
                if file.version != CONFIRMATION_FILE_VERSION {
                    return Err(format!(
                        "unsupported pending-action store version {}",
                        file.version
                    ));
                }
                file.actions
            }
            None => Vec::new(),
        };
        Ok(Self {
            path: path.to_path_buf(),
            ttl_ms,
            state: Mutex::new(PendingState { actions }),
        })
    }

    pub fn create(
        &self,
        user_id: &str,
        server: &str,
        tool: &str,
        arguments: Value,
        summary: String,
        now_ms: u64,
    ) -> Result<PendingMcpAction, String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "pending-action store lock poisoned".to_string())?;
        purge_expired(&mut state.actions, now_ms);
        let user_pending = state
            .actions
            .iter()
            .filter(|action| action.user_id == user_id)
            .count();
        if user_pending >= MAX_PENDING_ACTIONS_PER_USER {
            return Err(
                "too many unconfirmed MCP actions; confirm or let some expire before preparing more"
                    .to_string(),
            );
        }
        if state.actions.len() >= MAX_PENDING_ACTIONS_TOTAL {
            return Err("too many pending MCP actions on this host".to_string());
        }
        let mut code = None;
        for _ in 0..128 {
            let candidate = random_confirmation_code();
            if !state
                .actions
                .iter()
                .any(|action| action.user_id == user_id && action.code == candidate)
            {
                code = Some(candidate);
                break;
            }
        }
        let code =
            code.ok_or_else(|| "could not allocate a unique confirmation code".to_string())?;
        let action = PendingMcpAction {
            code,
            user_id: user_id.to_string(),
            server: server.to_string(),
            tool: tool.to_string(),
            arguments,
            summary,
            created_at_ms: now_ms,
            expires_at_ms: now_ms.saturating_add(self.ttl_ms),
        };
        let mut actions = state.actions.clone();
        actions.push(action.clone());
        self.write_actions(&actions)?;
        state.actions = actions;
        Ok(action)
    }

    /// Consume a confirmation only when the input came from user ingress.
    /// Model and tool output are explicitly untrusted even if they contain a
    /// perfect `YES <code>` string.
    pub fn consume(
        &self,
        user_id: &str,
        text: &str,
        source: ConfirmationInputSource,
        now_ms: u64,
    ) -> Result<ConfirmationConsume, String> {
        if source != ConfirmationInputSource::UserIngress {
            return Ok(ConfirmationConsume::UntrustedSource);
        }
        let Some(code) = extract_confirmation_code(text) else {
            return Ok(ConfirmationConsume::NoConfirmation);
        };
        let mut state = self
            .state
            .lock()
            .map_err(|_| "pending-action store lock poisoned".to_string())?;
        let mut actions = state.actions.clone();
        purge_expired(&mut actions, now_ms);
        let index = actions
            .iter()
            .position(|action| action.user_id == user_id && action.code == code);
        let Some(index) = index else {
            let had_expired = state.actions.iter().any(|action| {
                action.user_id == user_id && action.code == code && action.expires_at_ms <= now_ms
            });
            if had_expired || actions.len() != state.actions.len() {
                self.write_actions(&actions)?;
                state.actions = actions;
            }
            return Ok(if had_expired {
                ConfirmationConsume::Expired
            } else {
                ConfirmationConsume::WrongCode
            });
        };
        let action = actions.remove(index);
        self.write_actions(&actions)?;
        state.actions = actions;
        Ok(ConfirmationConsume::Ready(Box::new(action)))
    }

    #[cfg(test)]
    pub fn pending_count(&self) -> usize {
        self.state.lock().expect("pending lock").actions.len()
    }

    fn write_actions(&self, actions: &[PendingMcpAction]) -> Result<(), String> {
        write_private_json(
            &self.path,
            &PendingActionFile {
                version: CONFIRMATION_FILE_VERSION,
                actions: actions.to_vec(),
            },
        )
    }
}

fn purge_expired(actions: &mut Vec<PendingMcpAction>, now_ms: u64) {
    actions.retain(|action| action.expires_at_ms > now_ms);
}

fn random_confirmation_code() -> String {
    // Generate six unambiguous characters and guarantee at least one digit.
    // The digit requirement keeps ordinary replies such as "yes please" from
    // being parsed as confirmation attempts while preserving a short code.
    let mut bytes = [0u8; CODE_LEN + 2];
    rand::rng().fill_bytes(&mut bytes);
    let mut code = bytes[..CODE_LEN]
        .iter()
        .map(|byte| CODE_ALPHABET[usize::from(byte & 31)] as char)
        .collect::<Vec<_>>();
    if !code.iter().any(|character| character.is_ascii_digit()) {
        let position = usize::from(bytes[CODE_LEN] % CODE_LEN as u8);
        let digit_index = 24 + usize::from(bytes[CODE_LEN + 1] % 8);
        code[position] = CODE_ALPHABET[digit_index] as char;
    }
    code.into_iter().collect()
}

/// Extract `YES <code>` from free-form text. Tokens are ASCII alphanumeric,
/// case-insensitive, and may be separated by punctuation or whitespace. Codes
/// must use the unambiguous generation alphabet and contain at least one digit.
pub fn extract_confirmation_code(text: &str) -> Option<String> {
    let tokens = text
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(str::to_ascii_uppercase)
        .collect::<Vec<_>>();
    tokens.windows(2).find_map(|window| {
        let code = &window[1];
        (window[0] == "YES"
            && code.len() == CODE_LEN
            && code
                .chars()
                .all(|character| CODE_ALPHABET.contains(&(character as u8)))
            && code.chars().any(|character| character.is_ascii_digit()))
        .then(|| code.clone())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn store() -> (PendingActionStore, tempfile::TempDir) {
        let directory = tempfile::tempdir().expect("tempdir");
        let store = PendingActionStore::open(&directory.path().join("pending.json"), 60_000)
            .expect("open store");
        (store, directory)
    }

    fn create_action(store: &PendingActionStore) -> PendingMcpAction {
        store
            .create(
                "owner",
                "gmail",
                "send_message",
                json!({"to": "a@example.com"}),
                "send gmail message".to_string(),
                1_000,
            )
            .expect("create action")
    }

    #[test]
    fn confirmation_codes_are_short_unambiguous_and_unique_per_user() {
        let (store, _directory) = store();
        let first = create_action(&store);
        let second = create_action(&store);
        assert_eq!(first.code.len(), CODE_LEN);
        assert_ne!(first.code, second.code);
        assert!(first
            .code
            .chars()
            .all(|character| CODE_ALPHABET.contains(&(character as u8))));
        assert!(first
            .code
            .chars()
            .any(|character| character.is_ascii_digit()));
    }

    #[test]
    fn user_confirmation_consumes_action_exactly_once() {
        let (store, _directory) = store();
        let action = create_action(&store);
        let result = store
            .consume(
                "owner",
                &format!("yes, {} please", action.code.to_ascii_lowercase()),
                ConfirmationInputSource::UserIngress,
                2_000,
            )
            .expect("consume");
        assert_eq!(result, ConfirmationConsume::Ready(Box::new(action.clone())));
        assert_eq!(store.pending_count(), 0);
        let replay = store
            .consume(
                "owner",
                &format!("YES {}", action.code),
                ConfirmationInputSource::UserIngress,
                2_100,
            )
            .expect("replay consume");
        assert_eq!(replay, ConfirmationConsume::WrongCode);
    }

    #[test]
    fn model_and_tool_output_cannot_consume_confirmations() {
        let (store, _directory) = store();
        let action = create_action(&store);
        let text = format!("YES {}", action.code);
        for source in [
            ConfirmationInputSource::ModelOutput,
            ConfirmationInputSource::ToolOutput,
        ] {
            let result = store
                .consume("owner", &text, source, 2_000)
                .expect("consume");
            assert_eq!(result, ConfirmationConsume::UntrustedSource);
        }
        assert_eq!(store.pending_count(), 1);
        let user_result = store
            .consume("owner", &text, ConfirmationInputSource::UserIngress, 2_100)
            .expect("user consume");
        assert!(matches!(user_result, ConfirmationConsume::Ready(_)));
    }

    #[test]
    fn wrong_code_is_rejected_without_consuming_the_pending_action() {
        let (store, _directory) = store();
        create_action(&store);
        let result = store
            .consume(
                "owner",
                "YES ZZZZZ2",
                ConfirmationInputSource::UserIngress,
                2_000,
            )
            .expect("consume");
        assert_eq!(result, ConfirmationConsume::WrongCode);
        assert_eq!(store.pending_count(), 1);
    }

    #[test]
    fn expired_code_is_rejected_and_removed() {
        let (store, _directory) = store();
        let action = create_action(&store);
        let result = store
            .consume(
                "owner",
                &format!("YES {}", action.code),
                ConfirmationInputSource::UserIngress,
                61_001,
            )
            .expect("consume");
        assert_eq!(result, ConfirmationConsume::Expired);
        assert_eq!(store.pending_count(), 0);
    }

    #[test]
    fn pending_actions_are_bounded_per_user() {
        let (store, _directory) = store();
        for _ in 0..MAX_PENDING_ACTIONS_PER_USER {
            create_action(&store);
        }
        let error = store
            .create(
                "owner",
                "gmail",
                "send_message",
                json!({"to": "a@example.com"}),
                "send gmail message".to_string(),
                1_000,
            )
            .expect_err("per-user bound must be enforced");
        assert!(error.contains("too many unconfirmed"));
        assert_eq!(store.pending_count(), MAX_PENDING_ACTIONS_PER_USER);
    }

    #[test]
    fn extracts_confirmation_codes_from_punctuation() {
        assert_eq!(
            extract_confirmation_code("yes, ABC2EF!"),
            Some("ABC2EF".to_string())
        );
        assert_eq!(
            extract_confirmation_code("please say yes abc2ef"),
            Some("ABC2EF".to_string())
        );
        assert_eq!(extract_confirmation_code("YES ABC"), None);
        assert_eq!(extract_confirmation_code("yes please"), None);
        assert_eq!(extract_confirmation_code("yes ABCDEF"), None);
        assert_eq!(extract_confirmation_code("yes ABC0EF"), None);
        assert_eq!(extract_confirmation_code("maybe"), None);
    }
}
