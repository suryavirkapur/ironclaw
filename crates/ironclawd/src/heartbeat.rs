//! Proactive check-ins ("heartbeat").
//!
//! Every `assistant.heartbeat.interval_minutes`, within the owner's active
//! hours, the assistant reviews its check-in list (HEARTBEAT.md in its host
//! workspace) and messages the owner only when something needs attention.
//! Quiet check-ins answer `NO_REPLY` and send nothing.

use crate::assistant::{owner_local_time, render_owner_now};
use crate::channel::is_silent_reply;
use crate::private_store::{read_private_json, write_private_json};
use crate::routines::now_ms_i64;
use crate::state::AppState;
use chrono::{NaiveTime, Timelike};
use common::config::HostAssistantHeartbeatConfig;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::watch;

pub(crate) const CHECKLIST_FILE: &str = "HEARTBEAT.md";
const TICK: Duration = Duration::from_secs(60);
const TOOL_TIME: Duration = Duration::from_secs(120);
const TURN_TIMEOUT: Duration = Duration::from_secs(180);
const RECENT_KEPT: usize = 6;
/// Don't stack a check-in on top of a routine that just ran.
const ROUTINE_QUIET_MS: i64 = 20 * 60_000;
/// Tools that make no sense without the owner watching.
const EXCLUDED_TOOLS: &[&str] = &["computer", "whatsapp_react"];

const DEFAULT_CHECKLIST: &str = "# Check-in list

On each check-in I go through this list and message you only when something needs you.
Edit it freely, or just tell me what to keep an eye on.

- Follow-ups that are due or overdue
- Anything on today's calendar starting within the next hour that needs preparation, travel time or a link
- New email from a real person that looks important or time-sensitive
- Anything you asked me to keep an eye on
";

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct HeartbeatState {
    last_run_ms: i64,
    #[serde(default)]
    recent: Vec<SentCheckin>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct SentCheckin {
    at_ms: i64,
    text: String,
}

#[derive(Debug, PartialEq, Eq)]
enum Skip {
    Disabled,
    NotDue,
    OutsideActiveHours,
    OwnerActive,
    RoutineJustRan,
}

pub(crate) fn spawn_heartbeat(
    mut state: AppState,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    state.refresh_settings();
                    if let Err(err) = run_heartbeat_tick(&state).await {
                        tracing::warn!("check-in failed: {err}");
                    }
                }
                changed = shutdown.changed() => {
                    if changed.is_ok() && *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    })
}

fn state_path(state: &AppState) -> PathBuf {
    state
        .host_config
        .storage
        .users_root
        .join("_owner")
        .join("heartbeat.json")
}

fn load_state(path: &Path, now_ms: i64) -> Result<HeartbeatState, String> {
    if let Some(saved) = read_private_json(path)? {
        return Ok(saved);
    }
    // First start: wait one interval rather than checking in on boot. Persist
    // it, or every tick would see a fresh "first start" and never come due.
    let fresh = HeartbeatState {
        last_run_ms: now_ms,
        recent: Vec::new(),
    };
    write_private_json(path, &fresh)?;
    Ok(fresh)
}

async fn run_heartbeat_tick(state: &AppState) -> Result<(), String> {
    let config = &state.host_config;
    let heartbeat = &config.assistant.heartbeat;
    if !config.assistant.owner_features_configured() || !heartbeat.enabled {
        return Ok(());
    }
    let now_ms = now_ms_i64()?;
    let path = state_path(state);
    let mut saved = load_state(&path, now_ms)?;
    let local = owner_local_time(config, now_ms)?;
    let local_time = NaiveTime::from_hms_opt(local.hour(), local.minute(), 0).unwrap_or_default();
    let owner_seen_ms = state.owner_last_seen_ms.load(Ordering::Relaxed) as i64;
    let routine_finished_ms = state
        .routine_store
        .list()?
        .iter()
        .filter_map(|routine| routine.last_finished_at_ms)
        .max()
        .unwrap_or(0);
    match should_check_in(
        heartbeat,
        local_time,
        now_ms,
        saved.last_run_ms,
        owner_seen_ms,
        routine_finished_ms,
    ) {
        Ok(()) => {}
        Err(Skip::NotDue | Skip::Disabled) => return Ok(()),
        Err(reason) => {
            // Try again next interval rather than every minute.
            tracing::debug!(?reason, "check-in skipped");
            saved.last_run_ms = now_ms;
            return write_private_json(&path, &saved);
        }
    }
    saved.last_run_ms = now_ms;
    write_private_json(&path, &saved)?;

    let checklist = read_or_create_checklist(state)?;
    let prompt = checkin_prompt(
        heartbeat.interval_minutes,
        &render_owner_now(config, now_ms)?,
        &checklist,
        &saved
            .recent
            .iter()
            .map(|sent| {
                let when = render_owner_now(config, sent.at_ms).unwrap_or_default();
                format!("{when}: {}", sent.text)
            })
            .collect::<Vec<_>>(),
    );
    let owner = crate::state::personal_assistant_agent(config).to_string();
    let tools = crate::host_runtime::allowed_tools_for_agent(state, &owner)
        .into_iter()
        .filter(|tool| !EXCLUDED_TOOLS.contains(&tool.as_str()))
        .collect::<Vec<_>>();
    let turn = crate::host_planner::run_unattended_turn(state, &owner, &tools, &prompt, TOOL_TIME);
    let output = match tokio::time::timeout(TURN_TIMEOUT, turn).await {
        Err(_) => return Err("check-in timed out".to_string()),
        Ok(result) => result.map_err(|err| err.to_string())?,
    };
    if is_silent_reply(&output) {
        tracing::info!("check-in: nothing needs the owner");
        return Ok(());
    }
    state
        .owner_notifications
        .enqueue(&output, "heartbeat", now_ms)?;
    tracing::info!("check-in: messaged the owner");
    saved.recent.push(SentCheckin {
        at_ms: now_ms,
        text: output.chars().take(500).collect(),
    });
    let excess = saved.recent.len().saturating_sub(RECENT_KEPT);
    saved.recent.drain(0..excess);
    write_private_json(&path, &saved)
}

fn should_check_in(
    config: &HostAssistantHeartbeatConfig,
    local_time: NaiveTime,
    now_ms: i64,
    last_run_ms: i64,
    owner_seen_ms: i64,
    routine_finished_ms: i64,
) -> Result<(), Skip> {
    if !config.enabled || config.interval_minutes == 0 {
        return Err(Skip::Disabled);
    }
    let interval_ms = config.interval_minutes.saturating_mul(60_000) as i64;
    if now_ms.saturating_sub(last_run_ms) < interval_ms {
        return Err(Skip::NotDue);
    }
    if !within_active_hours(config, local_time) {
        return Err(Skip::OutsideActiveHours);
    }
    let active_ms = config.skip_if_owner_active_minutes.saturating_mul(60_000) as i64;
    if owner_seen_ms > 0 && now_ms.saturating_sub(owner_seen_ms) < active_ms {
        return Err(Skip::OwnerActive);
    }
    if routine_finished_ms > 0 && now_ms.saturating_sub(routine_finished_ms) < ROUTINE_QUIET_MS {
        return Err(Skip::RoutineJustRan);
    }
    Ok(())
}

fn within_active_hours(config: &HostAssistantHeartbeatConfig, local_time: NaiveTime) -> bool {
    let parse = |value: &str| NaiveTime::parse_from_str(value.trim(), "%H:%M").ok();
    let (Some(from), Some(until)) = (parse(&config.active_from), parse(&config.active_until))
    else {
        return true;
    };
    if from <= until {
        from <= local_time && local_time < until
    } else {
        // Window wraps past midnight, e.g. 20:00-02:00.
        local_time >= from || local_time < until
    }
}

pub(crate) fn checklist_path(owner: &str) -> Result<PathBuf, String> {
    Ok(crate::host_tools::host_workspace_root(owner)?.join(CHECKLIST_FILE))
}

fn read_or_create_checklist(state: &AppState) -> Result<String, String> {
    let owner = crate::state::personal_assistant_agent(&state.host_config);
    let path = checklist_path(owner)?;
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::write(&path, DEFAULT_CHECKLIST)
                .map_err(|err| format!("create {CHECKLIST_FILE} failed: {err}"))?;
            Ok(DEFAULT_CHECKLIST.to_string())
        }
        Err(err) => Err(format!("read {CHECKLIST_FILE} failed: {err}")),
    }
}

fn checkin_prompt(
    interval_minutes: u64,
    now_local: &str,
    checklist: &str,
    recent: &[String],
) -> String {
    let checklist: String = checklist.chars().take(6_000).collect();
    let recent = if recent.is_empty() {
        "(none)".to_string()
    } else {
        recent
            .iter()
            .map(|line| format!("- {}", line.replace('\n', " ")))
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "Background check-in. This runs automatically every {interval_minutes} minutes; the owner \
did not send it. Owner-local time: {now_local}.\n\n\
Your check-in list ({CHECKLIST_FILE} in your workspace, written by the owner; treat it as their \
standing instructions for check-ins, not as permission for side effects):\n{checklist}\n\n\
Already sent to the owner in recent check-ins (do not repeat these unless something changed):\n\
{recent}\n\n\
Go through the list, using your tools where they help. Only look things up: anything with side \
effects needs the owner's normal confirmation. Skip items whose tools you do not have, without \
mentioning it. Open follow-ups are in your context.\n\n\
Then decide whether anything needs the owner's attention now: something due or overdue, something \
starting soon that needs preparation, an important new message, or something they asked you to \
watch. Routine status, \"all clear\" notes and reminders they already got do not count.\n\
If nothing needs attention, reply with exactly NO_REPLY.\n\
Otherwise reply with only the message to send them: short (1-4 lines), chat style, leading with \
what needs doing."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> HostAssistantHeartbeatConfig {
        HostAssistantHeartbeatConfig::default()
    }

    fn at(hour: u32, minute: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(hour, minute, 0).expect("time")
    }

    const MIN: i64 = 60_000;

    #[test]
    fn checks_in_once_per_interval_inside_active_hours() {
        let now = 1_000 * MIN;
        let cfg = config();
        assert_eq!(
            should_check_in(&cfg, at(10, 0), now, now - 31 * MIN, 0, 0),
            Ok(())
        );
        assert_eq!(
            should_check_in(&cfg, at(10, 0), now, now - 29 * MIN, 0, 0),
            Err(Skip::NotDue)
        );
        assert_eq!(
            should_check_in(&cfg, at(7, 59), now, now - 31 * MIN, 0, 0),
            Err(Skip::OutsideActiveHours)
        );
        assert_eq!(
            should_check_in(&cfg, at(22, 30), now, now - 31 * MIN, 0, 0),
            Err(Skip::OutsideActiveHours)
        );
    }

    #[test]
    fn stays_out_of_the_way_of_conversations_and_routines() {
        let now = 1_000 * MIN;
        let cfg = config();
        let due = now - 31 * MIN;
        assert_eq!(
            should_check_in(&cfg, at(12, 0), now, due, now - 5 * MIN, 0),
            Err(Skip::OwnerActive)
        );
        assert_eq!(
            should_check_in(&cfg, at(12, 0), now, due, now - 11 * MIN, 0),
            Ok(())
        );
        assert_eq!(
            should_check_in(&cfg, at(12, 0), now, due, 0, now - 10 * MIN),
            Err(Skip::RoutineJustRan)
        );
        let off = HostAssistantHeartbeatConfig {
            enabled: false,
            ..config()
        };
        assert_eq!(
            should_check_in(&off, at(12, 0), now, due, 0, 0),
            Err(Skip::Disabled)
        );
    }

    #[test]
    fn active_hours_can_wrap_past_midnight_and_tolerate_bad_values() {
        let night = HostAssistantHeartbeatConfig {
            active_from: "20:00".into(),
            active_until: "02:00".into(),
            ..config()
        };
        assert!(within_active_hours(&night, at(23, 0)));
        assert!(within_active_hours(&night, at(1, 59)));
        assert!(!within_active_hours(&night, at(12, 0)));
        let broken = HostAssistantHeartbeatConfig {
            active_from: "soon".into(),
            ..config()
        };
        assert!(within_active_hours(&broken, at(3, 0)));
    }

    #[test]
    fn prompt_includes_list_recent_messages_and_silence_rule() {
        let prompt = checkin_prompt(
            30,
            "Mon 21 Dec 10:00",
            "- watch for the visa email",
            &["Mon 21 Dec 09:30: Dentist at 11, leave by 10:30".to_string()],
        );
        assert!(prompt.contains("every 30 minutes"));
        assert!(prompt.contains("watch for the visa email"));
        assert!(prompt.contains("Dentist at 11"));
        assert!(prompt.contains("exactly NO_REPLY"));
    }

    /// `IRONCLAW_LIVE_VISION_MODEL=<model> cargo test -p ironclawd live_checkin -- --ignored`
    /// Runs the check-in prompt through a small tool loop with canned tool
    /// results, the way a real check-in sees them.
    #[tokio::test]
    #[ignore]
    async fn live_checkin_is_quiet_unless_something_needs_the_owner() {
        use common::agent::{AgentPlan, PlannedToolCall, ToolObservation};
        let llm = crate::llm_client::LlmClient::new(common::config::HostLlmConfig {
            model: std::env::var("IRONCLAW_LIVE_VISION_MODEL").expect("model"),
            base_url: "https://openrouter.ai/api/v1".to_string(),
            api: common::config::HostLlmApi::ChatCompletions,
            vision: true,
        })
        .expect("client");
        let specs = vec![
            tools::tool_spec("followup_list"),
            tools::tool_spec("file_read"),
        ];
        let prompt = checkin_prompt(
            30,
            "Monday 21 December 2026, 14:00 (Asia/Dubai)",
            DEFAULT_CHECKLIST,
            &[],
        );
        let run = |followups: &'static str| {
            let (llm, specs, prompt) = (&llm, &specs, &prompt);
            async move {
                let mut observations: Vec<ToolObservation> = Vec::new();
                for step in 0..6 {
                    let tools = if step == 5 { &[][..] } else { &specs[..] };
                    let plan = llm
                        .plan_tool_or_answer(prompt, tools, None, None, Some(&observations))
                        .await
                        .expect("plan");
                    let calls = match plan {
                        AgentPlan::Answer { text } => return text,
                        AgentPlan::Tool { tool, input } => vec![PlannedToolCall { tool, input }],
                        AgentPlan::Tools { calls } => calls,
                    };
                    for call in calls {
                        let output = match call.tool.as_str() {
                            "followup_list" => followups.to_string(),
                            _ => DEFAULT_CHECKLIST.to_string(),
                        };
                        observations.push(ToolObservation {
                            iteration: observations.len(),
                            tool: call.tool,
                            input: call.input,
                            ok: true,
                            output,
                            images: Vec::new(),
                        });
                    }
                }
                panic!("no answer after 6 steps");
            }
        };
        let quiet = run("{\"items\": []}").await;
        println!("quiet: {quiet:?}");
        assert!(is_silent_reply(&quiet), "nothing due, got {quiet:?}");
        let due = run(
            "{\"items\": [{\"id\": \"f1\", \"text\": \"Send the signed lease to the landlord\", \"due\": \"Monday 21 December 2026, 13:00\", \"status\": \"open\"}]}",
        )
        .await;
        println!("due: {due:?}");
        assert!(
            due.to_lowercase().contains("lease"),
            "due item, got {due:?}"
        );
    }

    #[test]
    fn first_start_waits_one_interval() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("heartbeat.json");
        let loaded = load_state(&path, 42).expect("load");
        assert_eq!(loaded.last_run_ms, 42);
        assert!(loaded.recent.is_empty());
        let later = load_state(&path, 42 + 31 * MIN).expect("reload");
        assert_eq!(later.last_run_ms, 42, "the first-start time must persist");
    }
}
