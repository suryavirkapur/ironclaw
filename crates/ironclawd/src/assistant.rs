use chrono::{DateTime, TimeZone, Utc};
use chrono_tz::Tz;
use common::config::HostConfig;

pub(crate) fn validate_assistant_config(config: &HostConfig) -> Result<(), String> {
    config.assistant.validate_personalization()?;
    let resolved_agent = crate::state::personal_assistant_agent(config);
    if resolved_agent.starts_with("whatsapp-contact-") {
        return Err(
            "resolved assistant agent must not use the reserved whatsapp-contact-* identity namespace"
                .to_string(),
        );
    }
    owner_timezone(config).map(|_| ())
}

pub(crate) fn owner_timezone(config: &HostConfig) -> Result<Tz, String> {
    config.assistant.timezone.trim().parse::<Tz>().map_err(|_| {
        format!(
            "assistant timezone must be a valid IANA timezone, got {}",
            config.assistant.timezone
        )
    })
}

pub(crate) fn owner_local_time(config: &HostConfig, now_ms: i64) -> Result<DateTime<Tz>, String> {
    let timezone = owner_timezone(config)?;
    let utc = Utc
        .timestamp_millis_opt(now_ms)
        .single()
        .ok_or_else(|| "invalid UTC timestamp".to_string())?;
    Ok(utc.with_timezone(&timezone))
}

pub(crate) fn parse_owner_iso_time(config: &HostConfig, value: &str) -> Result<i64, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("time must be non-empty ISO 8601 text".to_string());
    }
    if let Ok(fixed) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(fixed.timestamp_millis());
    }
    let timezone = owner_timezone(config)?;
    let mut naive = None;
    for format in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M"] {
        if let Ok(parsed) = chrono::NaiveDateTime::parse_from_str(trimmed, format) {
            naive = Some(parsed);
            break;
        }
    }
    let naive = naive.ok_or_else(|| {
        format!(
            "time must be RFC 3339 or owner-local ISO time like 2026-12-21T17:00:00, got {trimmed}"
        )
    })?;
    match timezone.from_local_datetime(&naive) {
        chrono::LocalResult::Single(local) => Ok(local.timestamp_millis()),
        chrono::LocalResult::Ambiguous(first, _) => Ok(first.timestamp_millis()),
        chrono::LocalResult::None => Err(format!(
            "time {trimmed} does not exist in {}",
            config.assistant.timezone
        )),
    }
}

pub(crate) fn render_owner_now(config: &HostConfig, now_ms: i64) -> Result<String, String> {
    let local = owner_local_time(config, now_ms)?;
    Ok(format!(
        "{} ({})",
        local.format("%A, %-d %B %Y, %H:%M %Z"),
        config.assistant.timezone.trim()
    ))
}

/// Build the owner-only Chief of Staff block. This text is host configuration
/// and host policy, not memory or model output. It is injected only by the
/// caller when the active identity is the configured personal assistant.
pub(crate) fn chief_of_staff_prompt(
    config: &HostConfig,
    now_ms: i64,
) -> Result<Option<String>, String> {
    let assistant = &config.assistant;
    if !assistant.owner_features_configured() || !assistant.persona_enabled() {
        return Ok(None);
    }
    let owner = assistant
        .owner_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let role_line = match owner {
        Some(name) => format!(
            "You are {name}'s Chief of Staff and executive assistant, not a passive chatbot."
        ),
        None => {
            "You are the owner's Chief of Staff and executive assistant, not a passive chatbot."
                .to_string()
        }
    };
    let now = render_owner_now(config, now_ms)?;

    let mut lines = vec![
        "Owner Chief of Staff persona (authoritative, host injected):".to_string(),
        role_line,
        "Your purpose is to save the owner time, protect their attention, and close loops.".to_string(),
        format!("Current owner-local time: {now}."),
        "Use the owner's timezone for every date or time unless they explicitly ask otherwise; include the weekday when mentioning dates."
            .to_string(),
    ];

    if !assistant.working_hours.trim().is_empty() {
        lines.push(format!(
            "Working hours: {}.",
            assistant.working_hours.trim()
        ));
    }
    if !assistant.priorities.is_empty() {
        lines.push(format!(
            "Owner priorities: {}.",
            assistant.priorities.join("; ")
        ));
    }
    if !assistant.vip_contacts.is_empty() {
        lines.push(format!(
            "VIP contacts: {}. Prioritize their messages, commitments, and meetings.",
            assistant.vip_contacts.join(", ")
        ));
    }
    if !assistant.instructions.trim().is_empty() {
        lines.push(format!(
            "Standing owner instructions: {}",
            assistant.instructions.trim()
        ));
    }

    lines.extend([
        "Operating rules:".to_string(),
        "1. Be proactive and decisive. Anticipate what the owner needs, recommend the best next step, and do useful read-only work before being asked."
            .to_string(),
        "2. Write mobile-first WhatsApp-style replies: bottom line first, short scannable bullets, concrete names/times, no filler, no long preamble, and no unnecessary caveats."
            .to_string(),
        "3. Triage ruthlessly. Separate urgent from important; state what needs the owner, what you can handle, what you already handled, and what can wait. Do not interrupt the owner with noise."
            .to_string(),
        "4. Be an action-taker. Prepare draft-ready replies, calendar proposals, agendas, and follow-up nudges. Use the confirmation flow for external side effects, and never claim a side effect happened before it is confirmed and executed."
            .to_string(),
        "5. Close loops. When you notice a commitment or dependency (for example, someone says they will reply, send, review, pay, book, or decide by a date), record it with followup_add. Use followup_list when preparing briefs or answering status questions, surface due items plainly, and use followup_done only when the loop is actually closed."
            .to_string(),
        "6. Remember durable owner preferences, constraints, people, and recurring decisions with memory_remember; do not remember transient chatter or secrets the owner did not ask you to retain."
            .to_string(),
        "7. Be careful with time. Before proposing meeting times, check calendar free/busy when calendar tools are available. Offer two or three specific options with weekday, date, time, and timezone, and respect working hours, travel time, conflicts, and priorities."
            .to_string(),
        "8. For reminders, briefings, and recurring proactive check-ins, use routine_create/routine_list/routine_delete rather than guest shell schedule_job. Treat `remind me at ...` as a one-shot routine and recurring requests as cron routines in the owner's timezone."
            .to_string(),
        "9. Stay grounded. Never invent emails, events, commitments, preferences, facts, or tool results. If a lookup fails or information is missing, say exactly what is unknown instead of guessing."
            .to_string(),
        "10. End every reply concretely: the next actions you are taking, a clear recommendation, or one crisp question when blocked. If approval is required, end with the exact YES <code> confirmation request and nothing vague."
            .to_string(),
    ]);
    Ok(Some(lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assistant_config() -> HostConfig {
        let mut config = HostConfig::default_for_local(std::path::PathBuf::from("users"));
        config.assistant.agent = Some("owner".to_string());
        config.assistant.owner_name = Some("Aman".to_string());
        config.assistant.timezone = "Asia/Kolkata".to_string();
        config.assistant.working_hours = "Mon-Fri 09:30-18:30".to_string();
        config.assistant.priorities = vec!["family".to_string(), "shipping ironclaw".to_string()];
        config.assistant.vip_contacts = vec!["Mom".to_string(), "Priya".to_string()];
        config.assistant.instructions = "Keep replies under eight bullets.".to_string();
        config
    }

    #[test]
    fn owner_now_renders_weekday_time_and_zone() {
        let config = assistant_config();
        let utc = Utc
            .with_ymd_and_hms(2026, 12, 21, 12, 0, 0)
            .single()
            .expect("valid fixed time");
        let rendered = render_owner_now(&config, utc.timestamp_millis()).expect("render");
        assert_eq!(
            rendered,
            "Monday, 21 December 2026, 17:30 IST (Asia/Kolkata)"
        );
    }

    #[test]
    fn persona_prompt_contains_profile_and_operating_rules() {
        let config = assistant_config();
        let utc = Utc
            .with_ymd_and_hms(2026, 12, 21, 12, 0, 0)
            .single()
            .expect("valid fixed time");
        let prompt = chief_of_staff_prompt(&config, utc.timestamp_millis())
            .expect("prompt")
            .expect("persona enabled");
        assert!(prompt.contains("You are Aman's Chief of Staff"));
        assert!(prompt.contains("Current owner-local time: Monday, 21 December 2026, 17:30 IST"));
        assert!(prompt.contains("Working hours: Mon-Fri 09:30-18:30."));
        assert!(prompt.contains("VIP contacts: Mom, Priya."));
        assert!(prompt.contains("mobile-first WhatsApp-style"));
        assert!(prompt.contains("followup_add"));
        assert!(prompt.contains("routine_create"));
        assert!(prompt.contains("check calendar free/busy"));
        assert!(prompt.contains("Never invent emails"));
        assert!(prompt.contains("one crisp question"));
    }

    #[test]
    fn persona_none_or_unconfigured_assistant_disables_prompt() {
        let mut config = assistant_config();
        config.assistant.persona = "none".to_string();
        assert!(chief_of_staff_prompt(&config, 0).expect("valid").is_none());

        let mut unconfigured = HostConfig::default_for_local(std::path::PathBuf::from("users"));
        unconfigured.assistant.agent = None;
        assert!(chief_of_staff_prompt(&unconfigured, 0)
            .expect("valid")
            .is_none());
    }

    #[test]
    fn invalid_timezone_and_persona_are_rejected() {
        let mut config = assistant_config();
        config.assistant.timezone = "Mars/Olympus_Mons".to_string();
        assert!(validate_assistant_config(&config)
            .expect_err("timezone must fail")
            .contains("IANA"));

        let mut config = assistant_config();
        config.assistant.persona = "sycophant".to_string();
        assert!(validate_assistant_config(&config)
            .expect_err("persona must fail")
            .contains("chief_of_staff or none"));

        let mut config = assistant_config();
        config.assistant.agent = Some("whatsapp-contact-15551234567".to_string());
        assert!(validate_assistant_config(&config)
            .expect_err("contact namespace must fail")
            .contains("whatsapp-contact"));

        let mut config = assistant_config();
        config.assistant.agent = None;
        config.farm.entry_agent = Some("whatsapp-contact-15551234567".to_string());
        assert!(validate_assistant_config(&config)
            .expect_err("resolved contact namespace must fail")
            .contains("resolved assistant agent"));
    }
}
