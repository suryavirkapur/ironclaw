use crate::llm_client::ConversationMessage;
use crate::state::IronclawError;
use serde::{Deserialize, Serialize};
use std::path::{Path as StdPath, PathBuf};

pub(crate) const CHANNEL_TRANSCRIPT_MAX_TURNS: usize = 50;

pub(crate) struct Session {
    pub conversation_id: String,
    pub user_id: String,
    pub session_id: String,
    /// Key used for VM ownership and the guest workspace. This is usually the
    /// agent id, but channels may isolate concurrent conversations further.
    pub runtime_id: String,
    pub msg_id: u64,
    pub transport: Option<Box<dyn common::transport::Transport>>,
    pub transcript: ChannelTranscript,
    pub transcript_path: PathBuf,
    pub transport_failures: u32,
    pub next_transport_retry_ms: u64,
    pub runtime_banner_sent: bool,
    pub guest_sleeping: bool,
    pub last_user_message_ms: u64,
}

impl Session {
    pub fn load(
        conversation_id: &str,
        user_id: &str,
        session_id: &str,
        runtime_id: &str,
        transcript_path: PathBuf,
    ) -> Result<Self, IronclawError> {
        let transcript = load_channel_transcript(&transcript_path)?;
        Ok(Self {
            conversation_id: conversation_id.to_string(),
            user_id: user_id.to_string(),
            session_id: session_id.to_string(),
            runtime_id: runtime_id.to_string(),
            msg_id: 1,
            transport: None,
            transcript,
            transcript_path,
            transport_failures: 0,
            next_transport_retry_ms: 0,
            runtime_banner_sent: false,
            guest_sleeping: false,
            last_user_message_ms: 0,
        })
    }

    pub fn switch_agent(
        &mut self,
        agent_id: &str,
        session_id: String,
        runtime_id: String,
        transcript_path: PathBuf,
    ) -> Result<(), IronclawError> {
        self.user_id = agent_id.to_string();
        self.session_id = session_id;
        self.runtime_id = runtime_id;
        self.transcript_path = transcript_path;
        self.transcript = load_channel_transcript(&self.transcript_path)?;
        self.transport = None;
        self.transport_failures = 0;
        self.next_transport_retry_ms = 0;
        self.runtime_banner_sent = false;
        self.guest_sleeping = false;
        self.last_user_message_ms = 0;
        Ok(())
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

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct ChannelTranscriptMessage {
    pub role: String,
    pub text: String,
    pub timestamp_ms: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(crate) struct ChannelTranscript {
    pub messages: Vec<ChannelTranscriptMessage>,
}

impl ChannelTranscript {
    pub fn push(&mut self, role: &str, text: &str, timestamp_ms: u64) {
        self.messages.push(ChannelTranscriptMessage {
            role: role.to_string(),
            text: text.to_string(),
            timestamp_ms,
        });
        let max_messages = CHANNEL_TRANSCRIPT_MAX_TURNS.saturating_mul(2);
        if self.messages.len() > max_messages {
            let trim = self.messages.len().saturating_sub(max_messages);
            self.messages.drain(0..trim);
        }
    }

    pub fn prompt_history(&self) -> Vec<ConversationMessage> {
        self.messages
            .iter()
            .map(|message| ConversationMessage {
                role: message.role.clone(),
                text: message.text.clone(),
            })
            .collect()
    }

    pub fn user_messages(&self) -> Vec<String> {
        self.messages
            .iter()
            .filter(|message| message.role == "user")
            .map(|message| message.text.clone())
            .collect()
    }
}

pub(crate) fn load_channel_transcript(path: &StdPath) -> Result<ChannelTranscript, IronclawError> {
    if !path.exists() {
        return Ok(ChannelTranscript::default());
    }
    let raw = std::fs::read_to_string(path)
        .map_err(|err| IronclawError::new(format!("channel transcript read failed: {err}")))?;
    let transcript: ChannelTranscript = serde_json::from_str(&raw)
        .map_err(|err| IronclawError::new(format!("channel transcript decode failed: {err}")))?;
    Ok(transcript)
}

pub(crate) fn save_channel_transcript(
    path: &StdPath,
    transcript: &ChannelTranscript,
) -> Result<(), IronclawError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| IronclawError::new(format!("channel transcript dir failed: {err}")))?;
    }
    let data = serde_json::to_string_pretty(transcript)
        .map_err(|err| IronclawError::new(format!("channel transcript encode failed: {err}")))?;
    std::fs::write(path, format!("{data}\n"))
        .map_err(|err| IronclawError::new(format!("channel transcript write failed: {err}")))
}

pub(crate) fn channel_transcript_path(
    users_root: &StdPath,
    session_id: &str,
    file_name: &str,
) -> PathBuf {
    users_root.join(session_id).join(file_name)
}

/// Split a long message at newline boundaries where possible without breaking UTF-8 characters.
pub(crate) fn split_channel_chunks(text: &str, max_chars: usize) -> Vec<String> {
    if max_chars == 0 {
        return vec![text.to_string()];
    }
    if text.is_empty() {
        return vec![String::new()];
    }
    let mut out = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut index = 0usize;
    while index < chars.len() {
        let hard_end = chars.len().min(index.saturating_add(max_chars));
        let end = if hard_end == chars.len() {
            hard_end
        } else {
            chars[index..hard_end]
                .iter()
                .rposition(|character| *character == '\n')
                .map(|relative| index + relative + 1)
                .filter(|boundary| *boundary > index)
                .unwrap_or(hard_end)
        };
        out.push(chars[index..end].iter().collect::<String>());
        index = end;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_prefer_line_boundaries() {
        let text = format!("{}\n{}", "a".repeat(20), "b".repeat(30));
        let chunks = split_channel_chunks(&text, 35);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0], format!("{}\n", "a".repeat(20)));
        assert_eq!(chunks[1], "b".repeat(30));
    }

    #[test]
    fn transcript_keeps_last_fifty_turns() {
        let mut transcript = ChannelTranscript::default();
        for index in 0..120 {
            transcript.push("user", &format!("message {index}"), index);
        }
        assert_eq!(transcript.messages.len(), 100);
        assert_eq!(transcript.messages[0].text, "message 20");
    }
}

#[cfg(test)]
mod main_tests {
    use super::*;

    #[test]
    fn telegram_chunks_split_large_text() {
        let text = "x".repeat(9000);
        let chunks = split_channel_chunks(&text, 4096);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].chars().count(), 4096);
        assert_eq!(chunks[1].chars().count(), 4096);
        assert_eq!(chunks[2].chars().count(), 808);
    }

    #[test]
    fn telegram_chunks_prefer_line_boundaries() {
        let chunks = split_channel_chunks("first line\nsecond line\nthird", 13);
        assert_eq!(chunks, vec!["first line\n", "second line\n", "third"]);
    }

    #[test]
    fn telegram_transcript_keeps_last_fifty_turns() {
        let mut transcript = ChannelTranscript::default();
        for idx in 0..60u64 {
            transcript.push("user", &format!("u{idx}"), idx);
            transcript.push("assistant", &format!("a{idx}"), idx);
        }
        let max_messages = CHANNEL_TRANSCRIPT_MAX_TURNS * 2;
        assert_eq!(transcript.messages.len(), max_messages);
        assert_eq!(
            transcript.messages.first().map(|m| m.text.clone()),
            Some("u10".to_string())
        );
        assert_eq!(
            transcript.messages.last().map(|m| m.text.clone()),
            Some("a59".to_string())
        );
    }
}
