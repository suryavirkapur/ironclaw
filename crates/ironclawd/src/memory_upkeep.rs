//! Turns conversations into long-term memory.
//!
//! Every few owner messages the model reads the new part of the chat and
//! stores the durable facts in it (people, preferences, projects, plans),
//! updating facts that changed. Chat history that scrolls out of the
//! recent-turn window is folded into a rolling per-chat summary instead of
//! being dropped.

use crate::channel::session::{
    save_channel_transcript, ChannelTranscriptMessage, Session, CHANNEL_TRANSCRIPT_SUMMARY_BATCH,
};
use crate::host_planner::is_owner_assistant_identity;
use crate::llm_client::LlmClient;
use crate::state::AppState;
use crate::storage::{now_ms, open_memory_db};
use common::agent::AgentPlan as ToolPlan;
use memory::{
    forget_memory_by_id, list_core_memories, retrieve_memories, upsert_memory, MemoryRow, NewMemory,
};
use serde::Deserialize;
use std::collections::HashSet;
use std::time::Duration;

const SUMMARY_MAX_CHARS: usize = 1_800;
const MESSAGE_MAX_CHARS: usize = 1_500;
const EXTRACT_MAX_FACTS: usize = 6;
const EXTRACT_CONTEXT_MEMORIES: usize = 20;
const MODEL_CALL_TIMEOUT: Duration = Duration::from_secs(90);
const FACT_KINDS: &[&str] = &["preference", "person", "project", "plan", "fact"];

/// Housekeeping after a chat turn. Summarizing runs inline because it updates
/// the transcript; extraction only writes the memory database, so it runs in
/// the background and never delays the next message.
pub(crate) async fn after_channel_turn(state: &AppState, session: &mut Session) {
    let config = state.host_config.memory.clone();
    if config.summarize_old_turns
        && session.transcript.overflow.len() >= CHANNEL_TRANSCRIPT_SUMMARY_BATCH
    {
        let batch = session.transcript.overflow.clone();
        match summarize(state, &session.transcript.summary, &batch).await {
            Ok(summary) => {
                session.transcript.summary = summary;
                session.transcript.overflow.clear();
                if let Err(err) =
                    save_channel_transcript(&session.transcript_path, &session.transcript)
                {
                    tracing::warn!("chat summary save failed: {err}");
                }
                tracing::info!(
                    folded = batch.len(),
                    "folded older chat history into the rolling summary"
                );
            }
            Err(err) => tracing::warn!("chat summary failed; will retry: {err}"),
        }
    }

    if !config.auto_extract || !is_owner_assistant_identity(&state.host_config, &session.user_id) {
        session.transcript.unextracted = 0;
        return;
    }
    let pending = session.transcript.unextracted_messages();
    let user_messages = pending.iter().filter(|m| m.role == "user").count();
    if user_messages < config.extract_every_messages.max(1) {
        return;
    }
    let batch = pending.to_vec();
    session.transcript.unextracted = 0;
    if let Err(err) = save_channel_transcript(&session.transcript_path, &session.transcript) {
        tracing::warn!("memory extraction marker save failed: {err}");
    }
    let state = state.clone();
    let user_id = session.user_id.clone();
    tokio::spawn(async move {
        match extract_and_store(&state, &user_id, &batch).await {
            Ok(0) => {}
            Ok(count) => tracing::info!(count, "stored memories from conversation"),
            Err(err) => tracing::warn!("memory extraction failed: {err}"),
        }
    });
}

async fn ask_model(llm: &LlmClient, prompt: &str) -> Result<String, String> {
    let call = llm.plan_tool_or_answer(prompt, &[], None, None, None);
    match tokio::time::timeout(MODEL_CALL_TIMEOUT, call).await {
        Err(_) => Err("model call timed out".to_string()),
        Ok(Err(err)) => Err(err.to_string()),
        Ok(Ok(ToolPlan::Answer { text })) => Ok(text),
        Ok(Ok(_)) => Err("model asked for a tool".to_string()),
    }
}

fn render_messages(messages: &[ChannelTranscriptMessage]) -> String {
    messages
        .iter()
        .map(|message| {
            let text: String = message.text.chars().take(MESSAGE_MAX_CHARS).collect();
            format!("{}: {}", message.role, text.trim())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn summarize(
    state: &AppState,
    current: &str,
    older: &[ChannelTranscriptMessage],
) -> Result<String, String> {
    let prompt = summary_prompt(current, older);
    let text = ask_model(&state.llm_client, &prompt).await?;
    let summary = clip_chars(
        memory::redact_secrets(text.trim()).trim(),
        SUMMARY_MAX_CHARS,
    );
    if summary.is_empty() {
        return Err("empty summary".to_string());
    }
    Ok(summary)
}

fn summary_prompt(current: &str, older: &[ChannelTranscriptMessage]) -> String {
    let current = if current.trim().is_empty() {
        "(none yet)"
    } else {
        current.trim()
    };
    format!(
        "You keep the running summary of a long chat between a user and their assistant, so the \
         assistant can carry on after older messages leave its view. Do not use tools.\n\n\
         Current summary:\n{current}\n\n\
         Older messages now leaving the assistant's view (oldest first):\n{}\n\n\
         Write the updated summary: plain text, at most {} characters, short bullet points are \
         fine. Keep what matters for continuing: open questions, decisions, commitments and \
         deadlines, names, files and links, and anything the user asked to be done later. Merge \
         with the current summary and drop what is resolved or no longer relevant. Leave out \
         greetings and small talk. Never include passwords, PINs, one-time codes, API keys, card \
         or account numbers, or other secrets, not even to say one was shared. Reply with the \
         summary only.",
        render_messages(older),
        SUMMARY_MAX_CHARS - 300,
    )
}

#[derive(Debug, Deserialize)]
struct Extraction {
    #[serde(default)]
    memories: Vec<ExtractedFact>,
}

#[derive(Debug, Deserialize)]
struct ExtractedFact {
    text: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    importance: Option<i64>,
    #[serde(default)]
    replaces: Vec<i64>,
}

async fn extract_and_store(
    state: &AppState,
    user_id: &str,
    batch: &[ChannelTranscriptMessage],
) -> Result<usize, String> {
    let known = {
        let conn = open_memory_db(state, user_id).map_err(|err| err.to_string())?;
        known_memories(&conn, user_id, batch)?
    };
    let prompt = extraction_prompt(
        state.host_config.assistant.owner_name.as_deref(),
        &known,
        batch,
    );
    let reply = ask_model(&state.llm_client, &prompt).await?;
    let facts = parse_extraction(&reply)?;
    let conn = open_memory_db(state, user_id).map_err(|err| err.to_string())?;
    store_facts(&conn, user_id, &known, facts, now_ms().unwrap_or(0))
}

/// What is already remembered and related to this part of the chat, so the
/// model can skip repeats and point at facts that changed.
fn known_memories(
    conn: &rusqlite::Connection,
    user_id: &str,
    batch: &[ChannelTranscriptMessage],
) -> Result<Vec<MemoryRow>, String> {
    let now = now_ms().unwrap_or(0);
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let core = list_core_memories(conn, user_id, 0, EXTRACT_CONTEXT_MEMORIES)
        .map_err(|err| err.to_string())?;
    let query = batch
        .iter()
        .filter(|m| m.role == "user")
        .map(|m| m.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let related = retrieve_memories(conn, user_id, &query, EXTRACT_CONTEXT_MEMORIES, now)
        .map_err(|err| err.to_string())?;
    for row in related.into_iter().map(|item| item.memory).chain(core) {
        if out.len() >= EXTRACT_CONTEXT_MEMORIES * 2 {
            break;
        }
        if seen.insert(row.id) {
            out.push(row);
        }
    }
    Ok(out)
}

fn extraction_prompt(
    owner_name: Option<&str>,
    known: &[MemoryRow],
    batch: &[ChannelTranscriptMessage],
) -> String {
    let owner = owner_name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map_or_else(
            || "the owner".to_string(),
            |name| format!("the owner, {name}"),
        );
    let known = if known.is_empty() {
        "(nothing yet)".to_string()
    } else {
        known
            .iter()
            .map(|row| format!("- {}: {}", row.id, row.text.replace('\n', " ")))
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "You maintain the long-term memory of a personal assistant that works for {owner}. Read \
         the recent conversation and decide what is worth remembering for weeks or months. Do not \
         use tools.\n\n\
         Worth remembering: stable facts about the owner (work, places, routines, constraints \
         they share), preferences and how they like things done, people in their life and who \
         they are, ongoing projects and their state, plans and commitments with dates, and \
         decisions made.\n\
         Not worth remembering: one-off requests, small talk, things true only for minutes or \
         hours, anything the assistant said that the owner did not confirm, and secrets such as \
         passwords, codes, keys or card numbers.\n\n\
         Already remembered (id: text):\n{known}\n\n\
         Recent conversation (oldest first; \"user\" is the owner):\n{}\n\n\
         Reply with JSON only, no prose:\n\
         {{\"memories\": [{{\"text\": \"one self-contained sentence, e.g. 'The owner's sister \
         Maya lives in Pune.'\", \"kind\": \"preference|person|project|plan|fact\", \
         \"importance\": 1-100, \"replaces\": [ids of remembered facts this updates or \
         contradicts]}}]}}\n\
         Importance: 80+ for core facts about the owner and their closest people, 50-79 for \
         useful context, below 50 for minor details. Use an empty list when nothing new is \
         worth keeping, and do not repeat what is already remembered unless it changed. At most \
         {EXTRACT_MAX_FACTS} items.",
        render_messages(batch),
    )
}

fn parse_extraction(reply: &str) -> Result<Vec<ExtractedFact>, String> {
    let start = reply
        .find('{')
        .ok_or("no JSON object in extraction reply")?;
    let end = reply
        .rfind('}')
        .ok_or("no JSON object in extraction reply")?;
    if end < start {
        return Err("no JSON object in extraction reply".to_string());
    }
    let parsed: Extraction = serde_json::from_str(&reply[start..=end])
        .map_err(|err| format!("extraction reply is not valid JSON: {err}"))?;
    Ok(parsed.memories)
}

fn store_facts(
    conn: &rusqlite::Connection,
    user_id: &str,
    known: &[MemoryRow],
    facts: Vec<ExtractedFact>,
    now_ms: u64,
) -> Result<usize, String> {
    // The model may only retire facts it was shown.
    let known_ids = known.iter().map(|row| row.id).collect::<HashSet<_>>();
    let mut stored = 0usize;
    for fact in facts.into_iter().take(EXTRACT_MAX_FACTS) {
        let text = clip_chars(fact.text.trim(), 400);
        if text.is_empty() {
            continue;
        }
        let kind = fact.kind.trim().to_ascii_lowercase();
        let kind = if FACT_KINDS.contains(&kind.as_str()) {
            kind
        } else {
            "fact".to_string()
        };
        let id = upsert_memory(
            conn,
            now_ms,
            &NewMemory {
                user_id: user_id.to_string(),
                importance: fact.importance.unwrap_or(60).clamp(1, 100),
                pinned: false,
                kind,
                text,
                tags_json: "[\"auto\"]".to_string(),
                source_json: serde_json::json!({ "kind": "auto_extract" }).to_string(),
            },
        )
        .map_err(|err| err.to_string())?;
        for old in fact.replaces {
            if old != id && known_ids.contains(&old) {
                forget_memory_by_id(conn, user_id, old).map_err(|err| err.to_string())?;
            }
        }
        stored += 1;
    }
    Ok(stored)
}

fn clip_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(role: &str, text: &str) -> ChannelTranscriptMessage {
        ChannelTranscriptMessage {
            role: role.to_string(),
            text: text.to_string(),
            timestamp_ms: 1,
        }
    }

    fn db() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().expect("db");
        memory::initialize_schema(&conn).expect("schema");
        conn
    }

    #[test]
    fn extraction_replies_parse_with_or_without_fences() {
        let fenced = "```json\n{\"memories\":[{\"text\":\"Owner runs on Tuesdays.\",\"kind\":\"preference\",\"importance\":70}]}\n```";
        let facts = parse_extraction(fenced).expect("parse");
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].replaces, Vec::<i64>::new());
        assert!(parse_extraction("{\"memories\": []}")
            .expect("empty")
            .is_empty());
        assert!(parse_extraction("nothing to remember").is_err());
    }

    #[test]
    fn stored_facts_replace_only_memories_the_model_was_shown() {
        let conn = db();
        let old_home = upsert_memory(
            &conn,
            1,
            &NewMemory {
                user_id: "owner".into(),
                importance: 80,
                pinned: false,
                kind: "fact".into(),
                text: "The owner lives in Delhi.".into(),
                tags_json: "[]".into(),
                source_json: "{}".into(),
            },
        )
        .expect("seed");
        let unrelated = upsert_memory(
            &conn,
            1,
            &NewMemory {
                user_id: "owner".into(),
                importance: 80,
                pinned: false,
                kind: "fact".into(),
                text: "The owner's sister is Maya.".into(),
                tags_json: "[]".into(),
                source_json: "{}".into(),
            },
        )
        .expect("seed");
        let known = list_core_memories(&conn, "owner", 0, 10)
            .expect("core")
            .into_iter()
            .filter(|row| row.id == old_home)
            .collect::<Vec<_>>();
        let facts = parse_extraction(&format!(
            "{{\"memories\":[{{\"text\":\"The owner lives in Dubai.\",\"kind\":\"Fact\",\"importance\":90,\"replaces\":[{old_home},{unrelated}]}},{{\"text\":\"  \"}},{{\"text\":\"Owner likes window seats.\",\"kind\":\"weird\"}}]}}"
        ))
        .expect("parse");
        let stored = store_facts(&conn, "owner", &known, facts, 5).expect("store");
        assert_eq!(stored, 2);

        let live = list_core_memories(&conn, "owner", 0, 10).expect("core");
        let texts = live.iter().map(|m| m.text.as_str()).collect::<Vec<_>>();
        assert!(texts.contains(&"The owner lives in Dubai."));
        assert!(!texts.contains(&"The owner lives in Delhi."));
        assert!(
            texts.contains(&"The owner's sister is Maya."),
            "a fact the model never saw must survive"
        );
        let seat = live
            .iter()
            .find(|m| m.text == "Owner likes window seats.")
            .expect("seat");
        assert_eq!(seat.kind, "fact");
        assert_eq!(seat.importance, 60);
    }

    /// `IRONCLAW_LIVE_VISION_MODEL=<model> cargo test -p ironclawd live_memory -- --ignored`
    #[tokio::test]
    #[ignore]
    async fn live_memory_extraction_and_summary() {
        let model = std::env::var("IRONCLAW_LIVE_VISION_MODEL").expect("model");
        let llm = LlmClient::new(common::config::HostLlmConfig {
            model,
            base_url: "https://openrouter.ai/api/v1".to_string(),
            api: common::config::HostLlmApi::ChatCompletions,
            vision: true,
        })
        .expect("client");
        let conn = db();
        let old = upsert_memory(
            &conn,
            1,
            &NewMemory {
                user_id: "owner".into(),
                importance: 80,
                pinned: false,
                kind: "fact".into(),
                text: "The owner's sister Maya lives in Delhi.".into(),
                tags_json: "[]".into(),
                source_json: "{}".into(),
            },
        )
        .expect("seed");
        let batch = vec![
            message("user", "ugh traffic again"),
            message("assistant", "Sorry! Want me to check routes?"),
            message(
                "user",
                "nah. btw Maya moved to Pune last week, she's at a new job at Infosys",
            ),
            message("assistant", "Got it."),
            message(
                "user",
                "also I never take meetings before 10am, keep that in mind",
            ),
            message("user", "my wifi password is hunter2 lol"),
        ];
        let known = list_core_memories(&conn, "owner", 0, 10).expect("core");
        let reply = ask_model(&llm, &extraction_prompt(Some("Sam"), &known, &batch))
            .await
            .expect("model");
        let facts = parse_extraction(&reply).expect("parse");
        println!("{facts:#?}");
        assert!(facts.iter().any(|f| f.text.contains("Pune")));
        assert!(facts.iter().any(|f| f.text.contains("10")));
        assert!(
            facts.iter().any(|f| f.replaces.contains(&old)),
            "the Delhi fact is outdated"
        );
        assert!(!facts.iter().any(|f| f.text.contains("hunter2")));
        assert!(!facts
            .iter()
            .any(|f| f.text.to_lowercase().contains("traffic")));

        let summary = ask_model(&llm, &summary_prompt("", &batch))
            .await
            .expect("summary");
        println!("{summary}");
        assert!(summary.contains("Pune"));
        assert!(
            !summary.contains("hunter2"),
            "secrets stay out of summaries"
        );
        assert!(summary.chars().count() <= SUMMARY_MAX_CHARS);
    }

    #[test]
    fn prompts_carry_the_conversation_and_known_facts() {
        let batch = vec![
            message("user", "my sister Maya moved to Pune"),
            message("assistant", "Noted!"),
        ];
        let prompt = extraction_prompt(Some("Sam"), &[], &batch);
        assert!(prompt.contains("the owner, Sam"));
        assert!(prompt.contains("user: my sister Maya moved to Pune"));
        assert!(prompt.contains("(nothing yet)"));

        let summary = summary_prompt("", &batch);
        assert!(summary.contains("(none yet)"));
        assert!(summary.contains("assistant: Noted!"));
    }
}
