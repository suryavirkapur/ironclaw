use crate::assistant::{owner_timezone, parse_owner_iso_time, render_owner_now};
use crate::private_store::{read_private_json, write_private_json};
use crate::state::AppState;
use chrono::{offset::LocalResult, DateTime, Datelike, Duration, Offset, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use common::config::HostConfig;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tokio::sync::watch;

pub(crate) const MORNING_BRIEF_ROUTINE_ID: &str = "assistant-preset-morning-brief";
pub(crate) const EVENING_WRAP_ROUTINE_ID: &str = "assistant-preset-evening-wrap";
pub(crate) const PRESET_ROUTINE_PREFIX: &str = "assistant-preset-";
const LATE_DELIVERY_GRACE_MS: i64 = 60_000;
/// While the model cannot be reached, try a missed run this often, this long.
const RETRY_INTERVAL_MS: i64 = 5 * 60_000;
const RETRY_WINDOW_MS: i64 = 12 * 60 * 60_000;
const CRON_LOOKAHEAD_YEARS: i64 = 5;
/// A brief looks things up for this long, then has the rest to be written.
const ROUTINE_TOOL_TIME: std::time::Duration = std::time::Duration::from_secs(240);
const ROUTINE_TURN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(360);

pub(crate) const MORNING_BRIEF_PROMPT: &str = "Prepare my morning brief for today. Use the available calendar tools to list today's events, detect conflicts, tight transitions, and meetings needing preparation; use the available mail tools to identify important unread email that needs a reply, prioritizing VIPs; use followup_list to include overdue and today-due open loops. Then produce a concise mobile-first brief with: (1) today's calendar and prep needed, (2) important mail needing me, (3) follow-ups due, and (4) a suggested Top 3 for today. Give times in my timezone with weekdays. If mail or calendar is unavailable, say so plainly and do not invent contents.";

pub(crate) const EVENING_WRAP_PROMPT: &str = "Prepare my evening wrap. Review today's calendar outcomes and important mail activity where tools are available, and use followup_list for open loops. For what got done and what is waiting on me, also look at today's work on my other connected servers: if a coding or project server such as T3 Code is connected, get its list of recently active threads across all projects in one or two calls, without opening each one. Produce a concise mobile-first wrap with: what got done, what is still open, commitments or follow-ups that must carry forward, tomorrow's first meeting and any preparation needed, and the single best first move tomorrow morning. Add a follow-up with followup_add only when a commitment is clear and not already tracked. Give times in my timezone with weekdays. If information is unavailable, say so and do not invent it.";

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum RoutineSchedule {
    Cron { expression: String },
    At { at_ms: i64, input: String },
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Routine {
    pub id: String,
    pub description: String,
    pub prompt: String,
    pub schedule: RoutineSchedule,
    /// `user` for model-created routines, or the preset name for config-owned routines.
    pub origin: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    #[serde(default)]
    pub next_run_at_ms: Option<i64>,
    #[serde(default)]
    pub last_scheduled_at_ms: Option<i64>,
    #[serde(default)]
    pub last_started_at_ms: Option<i64>,
    #[serde(default)]
    pub last_finished_at_ms: Option<i64>,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub last_error: Option<String>,
    /// When a run that is being retried was originally due.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retrying_since_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaimedRoutine {
    pub routine: Routine,
    pub scheduled_at_ms: i64,
    pub late: bool,
}

impl ClaimedRoutine {
    fn too_old_to_retry(&self, retry_ms: i64) -> bool {
        retry_ms - self.scheduled_at_ms > RETRY_WINDOW_MS
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct RoutineFile {
    #[serde(default)]
    routines: Vec<Routine>,
}

pub(crate) struct RoutineStore {
    path: PathBuf,
    lock: Mutex<()>,
}

impl RoutineStore {
    pub(crate) fn open(path: &Path) -> Result<Self, String> {
        let store = Self {
            path: path.to_path_buf(),
            lock: Mutex::new(()),
        };
        let _ = store.read_file()?;
        Ok(store)
    }

    pub(crate) fn create_user_routine(
        &self,
        config: &HostConfig,
        id: &str,
        schedule_input: &str,
        prompt: &str,
        description: &str,
        now_ms: i64,
    ) -> Result<Routine, String> {
        let id = validate_routine_id(id)?;
        if id.starts_with(PRESET_ROUTINE_PREFIX) {
            return Err(format!(
                "routine id {id} is reserved for assistant configuration presets"
            ));
        }
        let prompt = required(prompt, "prompt")?;
        let description = required(description, "description")?;
        let schedule = parse_schedule_input(config, schedule_input, now_ms)?;
        let next_run_at_ms = initial_next_run(&schedule, config, now_ms)?;
        let routine = Routine {
            id,
            description,
            prompt,
            schedule,
            origin: "user".to_string(),
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            next_run_at_ms: Some(next_run_at_ms),
            last_scheduled_at_ms: None,
            last_started_at_ms: None,
            last_finished_at_ms: None,
            status: "active".to_string(),
            last_error: None,
            retrying_since_ms: None,
        };
        self.upsert_replacing(routine)
    }

    pub(crate) fn list(&self) -> Result<Vec<Routine>, String> {
        let _guard = self
            .lock
            .lock()
            .map_err(|_| "routine store lock poisoned")?;
        let mut routines = self.read_file()?.routines;
        routines.sort_by_key(|routine| {
            (
                routine.next_run_at_ms.unwrap_or(i64::MAX),
                routine.id.clone(),
            )
        });
        Ok(routines)
    }

    pub(crate) fn delete(&self, id: &str) -> Result<bool, String> {
        let id = required(id, "id")?;
        let _guard = self
            .lock
            .lock()
            .map_err(|_| "routine store lock poisoned")?;
        let mut file = self.read_file()?;
        let before = file.routines.len();
        file.routines.retain(|routine| routine.id != id);
        let removed = file.routines.len() != before;
        if removed {
            self.write_file(&file)?;
        }
        Ok(removed)
    }

    /// Claim due routines exactly once by advancing persisted state before any
    /// model work begins. A cron backlog collapses to the oldest pending due
    /// occurrence: after a restart we fire that one occurrence once and then
    /// schedule from the current time, rather than replaying every missed run.
    pub(crate) fn claim_due(
        &self,
        config: &HostConfig,
        now_ms: i64,
    ) -> Result<Vec<ClaimedRoutine>, String> {
        let timezone = owner_timezone(config)?;
        let _guard = self
            .lock
            .lock()
            .map_err(|_| "routine store lock poisoned")?;
        let mut file = self.read_file()?;
        let mut claimed = Vec::new();
        let mut changed = false;
        for routine in &mut file.routines {
            if matches!(routine.status.as_str(), "completed" | "running") {
                continue;
            }
            let Some(next_ms) = routine.next_run_at_ms else {
                continue;
            };
            if next_ms > now_ms {
                continue;
            }
            let due_ms = routine.retrying_since_ms.take().unwrap_or(next_ms);
            match &routine.schedule {
                RoutineSchedule::At { .. } => {
                    routine.next_run_at_ms = None;
                }
                RoutineSchedule::Cron { expression } => {
                    let cron = CronSchedule::parse(expression)?;
                    // Scheduling from `now` intentionally skips older backlog after
                    // this single catch-up run. This is what prevents a restart
                    // from producing one copy of every missed brief.
                    routine.next_run_at_ms = Some(cron.next_occurrence_ms(now_ms, &timezone)?);
                }
            }
            routine.last_scheduled_at_ms = Some(due_ms);
            routine.last_started_at_ms = Some(now_ms);
            routine.status = "running".to_string();
            routine.updated_at_ms = now_ms;
            changed = true;
            claimed.push(ClaimedRoutine {
                late: now_ms.saturating_sub(due_ms) > LATE_DELIVERY_GRACE_MS,
                routine: routine.clone(),
                scheduled_at_ms: due_ms,
            });
        }
        if changed {
            self.write_file(&file)?;
        }
        Ok(claimed)
    }

    pub(crate) fn record_result(
        &self,
        id: &str,
        ok: bool,
        error: Option<&str>,
        finished_at_ms: i64,
    ) -> Result<(), String> {
        let _guard = self
            .lock
            .lock()
            .map_err(|_| "routine store lock poisoned")?;
        let mut file = self.read_file()?;
        let Some(routine) = file.routines.iter_mut().find(|routine| routine.id == id) else {
            return Ok(());
        };
        routine.last_finished_at_ms = Some(finished_at_ms);
        routine.updated_at_ms = finished_at_ms;
        routine.last_error = error.map(str::to_string);
        if matches!(routine.schedule, RoutineSchedule::At { .. }) {
            routine.status = if ok { "completed" } else { "failed" }.to_string();
            routine.next_run_at_ms = None;
        } else {
            routine.status = if ok { "active" } else { "failed" }.to_string();
        }
        self.write_file(&file)
    }

    /// Run a claimed occurrence again soon, because the model could not be
    /// reached. Returns whether it will be; not if the next regular run is
    /// about to happen anyway or it has been failing for too long.
    fn retry_later(
        &self,
        claim: &ClaimedRoutine,
        error: &str,
        now_ms: i64,
    ) -> Result<bool, String> {
        let retry_ms = now_ms + RETRY_INTERVAL_MS;
        if claim.too_old_to_retry(retry_ms) {
            return Ok(false);
        }
        let _guard = self
            .lock
            .lock()
            .map_err(|_| "routine store lock poisoned")?;
        let mut file = self.read_file()?;
        let Some(routine) = file
            .routines
            .iter_mut()
            .find(|routine| routine.id == claim.routine.id)
        else {
            return Ok(false);
        };
        if routine.next_run_at_ms.is_some_and(|next| next <= retry_ms) {
            return Ok(false);
        }
        routine.next_run_at_ms = Some(retry_ms);
        routine.retrying_since_ms = Some(claim.scheduled_at_ms);
        routine.status = "active".to_string();
        routine.last_error = Some(error.to_string());
        routine.last_finished_at_ms = Some(now_ms);
        routine.updated_at_ms = now_ms;
        self.write_file(&file)?;
        Ok(true)
    }

    /// Reset occurrences whose claim was persisted but whose execution did not
    /// finish before a daemon stop or crash. The original scheduled instant is
    /// restored, so the normal claim path marks the retry late when appropriate.
    /// Delivery remains at-least-once: a crash after enqueueing output but before
    /// recording completion can retry the model turn, but no reminder is lost
    /// merely because the daemon stopped mid-execution.
    pub(crate) fn recover_interrupted(&self, now_ms: i64) -> Result<usize, String> {
        let _guard = self
            .lock
            .lock()
            .map_err(|_| "routine store lock poisoned")?;
        let mut file = self.read_file()?;
        let mut recovered = 0usize;
        for routine in &mut file.routines {
            if routine.status != "running" {
                continue;
            }
            let Some(scheduled_at_ms) = routine.last_scheduled_at_ms else {
                continue;
            };
            routine.next_run_at_ms = Some(scheduled_at_ms);
            routine.status = "active".to_string();
            routine.updated_at_ms = now_ms;
            recovered = recovered.saturating_add(1);
        }
        if recovered > 0 {
            self.write_file(&file)?;
        }
        Ok(recovered)
    }

    fn upsert_replacing(&self, routine: Routine) -> Result<Routine, String> {
        let _guard = self
            .lock
            .lock()
            .map_err(|_| "routine store lock poisoned")?;
        let mut file = self.read_file()?;
        if let Some(existing) = file
            .routines
            .iter_mut()
            .find(|existing| existing.id == routine.id)
        {
            *existing = routine.clone();
        } else {
            file.routines.push(routine.clone());
        }
        self.write_file(&file)?;
        Ok(routine)
    }

    fn upsert_preserving_runtime_state(&self, mut desired: Routine) -> Result<(), String> {
        let _guard = self
            .lock
            .lock()
            .map_err(|_| "routine store lock poisoned")?;
        let mut file = self.read_file()?;
        if let Some(existing) = file
            .routines
            .iter_mut()
            .find(|existing| existing.id == desired.id)
        {
            if existing.schedule == desired.schedule {
                desired.next_run_at_ms = existing.next_run_at_ms;
                desired.last_scheduled_at_ms = existing.last_scheduled_at_ms;
                desired.last_started_at_ms = existing.last_started_at_ms;
                desired.last_finished_at_ms = existing.last_finished_at_ms;
                desired.status = existing.status.clone();
                desired.last_error = existing.last_error.clone();
                desired.retrying_since_ms = existing.retrying_since_ms;
                desired.created_at_ms = existing.created_at_ms;
            }
            *existing = desired;
        } else {
            file.routines.push(desired);
        }
        self.write_file(&file)
    }

    fn read_file(&self) -> Result<RoutineFile, String> {
        Ok(read_private_json(&self.path)?.unwrap_or_default())
    }

    fn write_file(&self, file: &RoutineFile) -> Result<(), String> {
        write_private_json(&self.path, file)
    }
}

struct PresetSpec<'a> {
    id: &'a str,
    origin: &'a str,
    description: &'a str,
    config: &'a common::config::HostAssistantRoutinePresetConfig,
    default_prompt: &'a str,
}

pub(crate) fn sync_config_presets(
    store: &RoutineStore,
    config: &HostConfig,
    now_ms: i64,
) -> Result<(), String> {
    sync_one_preset(
        store,
        config,
        now_ms,
        PresetSpec {
            id: MORNING_BRIEF_ROUTINE_ID,
            origin: "morning_brief",
            description: "Morning brief",
            config: &config.assistant.routines.morning_brief,
            default_prompt: MORNING_BRIEF_PROMPT,
        },
    )?;
    sync_one_preset(
        store,
        config,
        now_ms,
        PresetSpec {
            id: EVENING_WRAP_ROUTINE_ID,
            origin: "evening_wrap",
            description: "Evening wrap",
            config: &config.assistant.routines.evening_wrap,
            default_prompt: EVENING_WRAP_PROMPT,
        },
    )
}

fn sync_one_preset(
    store: &RoutineStore,
    config: &HostConfig,
    now_ms: i64,
    spec: PresetSpec<'_>,
) -> Result<(), String> {
    let PresetSpec {
        id,
        origin,
        description,
        config: preset,
        default_prompt,
    } = spec;
    if !preset.enabled {
        store.delete(id)?;
        return Ok(());
    }
    let (hour, minute) = parse_hhmm(&preset.time)
        .ok_or_else(|| format!("assistant routine {origin} time must be HH:MM"))?;
    let expression = format!("{minute} {hour} * * *");
    let schedule = RoutineSchedule::Cron {
        expression: expression.clone(),
    };
    let next_run_at_ms = initial_next_run(&schedule, config, now_ms)?;
    let prompt = preset
        .prompt
        .as_deref()
        .map(str::trim)
        .filter(|prompt| !prompt.is_empty())
        .unwrap_or(default_prompt)
        .to_string();
    store.upsert_preserving_runtime_state(Routine {
        id: id.to_string(),
        description: description.to_string(),
        prompt,
        schedule,
        origin: origin.to_string(),
        created_at_ms: now_ms,
        updated_at_ms: now_ms,
        next_run_at_ms: Some(next_run_at_ms),
        last_scheduled_at_ms: None,
        last_started_at_ms: None,
        last_finished_at_ms: None,
        status: "active".to_string(),
        last_error: None,
        retrying_since_ms: None,
    })
}

fn parse_hhmm(value: &str) -> Option<(u32, u32)> {
    let (hour, minute) = value.split_once(':')?;
    let hour = hour.parse::<u32>().ok()?;
    let minute = minute.parse::<u32>().ok()?;
    (hour < 24 && minute < 60).then_some((hour, minute))
}

fn initial_next_run(
    schedule: &RoutineSchedule,
    config: &HostConfig,
    now_ms: i64,
) -> Result<i64, String> {
    match schedule {
        RoutineSchedule::At { at_ms, .. } => Ok(*at_ms),
        RoutineSchedule::Cron { expression } => {
            let timezone = owner_timezone(config)?;
            CronSchedule::parse(expression)?.next_occurrence_ms(now_ms, &timezone)
        }
    }
}

fn parse_schedule_input(
    config: &HostConfig,
    input: &str,
    now_ms: i64,
) -> Result<RoutineSchedule, String> {
    let trimmed = required(input, "schedule")?;
    let one_shot = trimmed
        .strip_prefix("at ")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(trimmed.as_str());
    // ISO datetimes are a single token containing `T`; cron expressions are
    // five whitespace-separated fields. Checking only for `T` would misread
    // uppercase weekday names such as TUE/THU/SAT as one-shot times.
    let looks_like_iso = !one_shot.chars().any(char::is_whitespace) && one_shot.contains('T');
    if looks_like_iso {
        let at_ms = parse_owner_iso_time(config, one_shot)?;
        return Ok(RoutineSchedule::At {
            at_ms,
            input: one_shot.to_string(),
        });
    }
    let cron = CronSchedule::parse(&trimmed)?;
    // Validate that a real future occurrence exists at creation time instead of
    // persisting a routine that can never fire (for example February 31).
    let timezone = owner_timezone(config)?;
    cron.next_occurrence_ms(now_ms, &timezone)?;
    Ok(RoutineSchedule::Cron {
        expression: trimmed,
    })
}

fn validate_routine_id(id: &str) -> Result<String, String> {
    let id = required(id, "id")?;
    if id.len() > 80
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err("routine id must be 1-80 ASCII letters, digits, '-' or '_'".to_string());
    }
    Ok(id)
}

fn required(value: &str, field: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        Err(format!("routine {field} must be non-empty"))
    } else {
        Ok(trimmed.to_string())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CronSchedule {
    minute: CronField,
    hour: CronField,
    day_of_month: CronField,
    month: CronField,
    day_of_week: CronField,
}

impl CronSchedule {
    pub(crate) fn parse(expression: &str) -> Result<Self, String> {
        let normalized = normalize_cron_names(expression);
        let fields = normalized.split_whitespace().collect::<Vec<_>>();
        if fields.len() != 5 {
            return Err("invalid cron schedule: expected 5 fields".to_string());
        }
        Ok(Self {
            minute: CronField::parse(fields[0], 0, 59, false)?,
            hour: CronField::parse(fields[1], 0, 23, false)?,
            day_of_month: CronField::parse(fields[2], 1, 31, false)?,
            month: CronField::parse(fields[3], 1, 12, false)?,
            day_of_week: CronField::parse(fields[4], 0, 7, true)?,
        })
    }

    fn matches(&self, time: &DateTime<Tz>) -> bool {
        let minute = self.minute.matches(time.minute());
        let hour = self.hour.matches(time.hour());
        let month = self.month.matches(time.month());
        let dom = self.day_of_month.matches(time.day());
        let dow = self
            .day_of_week
            .matches(time.weekday().num_days_from_sunday());
        let day = if self.day_of_month.any || self.day_of_week.any {
            dom && dow
        } else {
            // POSIX cron behavior: restricted day-of-month and day-of-week
            // fields are ORed, not ANDed.
            dom || dow
        };
        minute && hour && month && day
    }

    /// Find the next UTC instant whose owner-local wall time matches. Times
    /// that do not exist during a spring-forward transition are skipped. During
    /// fall-back, an ambiguous wall clock time fires only at its first instant;
    /// the repeated hour does not produce a duplicate run.
    pub(crate) fn next_occurrence_ms(&self, after_ms: i64, timezone: &Tz) -> Result<i64, String> {
        let after = ms_to_datetime(after_ms)?;
        let minute_start = after
            .with_second(0)
            .and_then(|time| time.with_nanosecond(0))
            .ok_or_else(|| "invalid datetime normalization".to_string())?;
        let mut cursor = minute_start + Duration::minutes(1);
        let max_iterations = 60 * 24 * 366 * CRON_LOOKAHEAD_YEARS;
        let mut seen_wall_times = HashSet::new();
        for _ in 0..max_iterations {
            let local = cursor.with_timezone(timezone);
            if self.matches(&local) {
                if let LocalResult::Ambiguous(_, latest) =
                    timezone.offset_from_local_datetime(&local.naive_local())
                {
                    // A repeated fall-back wall minute maps to two instants. Always
                    // keep the earliest and suppress the later repetition, even when
                    // `after` is already inside/past the first occurrence.
                    if local.offset().fix() == latest.fix() {
                        cursor += Duration::minutes(1);
                        continue;
                    }
                }
                let wall_key = (local.year(), local.ordinal(), local.hour(), local.minute());
                if seen_wall_times.insert(wall_key) {
                    return Ok(cursor.timestamp_millis());
                }
            }
            cursor += Duration::minutes(1);
        }
        Err("cron schedule has no occurrence within five years".to_string())
    }
}

fn normalize_cron_names(expression: &str) -> String {
    const MONTHS: [(&str, &str); 12] = [
        ("JAN", "1"),
        ("FEB", "2"),
        ("MAR", "3"),
        ("APR", "4"),
        ("MAY", "5"),
        ("JUN", "6"),
        ("JUL", "7"),
        ("AUG", "8"),
        ("SEP", "9"),
        ("OCT", "10"),
        ("NOV", "11"),
        ("DEC", "12"),
    ];
    const DAYS: [(&str, &str); 7] = [
        ("SUN", "0"),
        ("MON", "1"),
        ("TUE", "2"),
        ("WED", "3"),
        ("THU", "4"),
        ("FRI", "5"),
        ("SAT", "6"),
    ];
    let fields = expression.split_whitespace().collect::<Vec<_>>();
    if fields.len() != 5 {
        return expression.to_string();
    }
    let mut normalized = fields
        .iter()
        .map(|field| (*field).to_string())
        .collect::<Vec<_>>();
    normalized[3] = normalize_cron_name_field(fields[3], &MONTHS);
    normalized[4] = normalize_cron_name_field(fields[4], &DAYS);
    normalized.join(" ")
}

fn normalize_cron_name_field(field: &str, names: &[(&str, &str)]) -> String {
    field
        .split(',')
        .map(|term| {
            let (base, step) = term
                .split_once('/')
                .map_or((term, None), |(base, step)| (base, Some(step)));
            let base = if let Some((start, end)) = base.split_once('-') {
                format!(
                    "{}-{}",
                    normalize_cron_name_atom(start, names),
                    normalize_cron_name_atom(end, names)
                )
            } else {
                normalize_cron_name_atom(base, names)
            };
            match step {
                Some(step) => format!("{base}/{step}"),
                None => base,
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn normalize_cron_name_atom(atom: &str, names: &[(&str, &str)]) -> String {
    let upper = atom.to_ascii_uppercase();
    names
        .iter()
        .find_map(|(name, value)| (*name == upper).then_some((*value).to_string()))
        .unwrap_or_else(|| atom.to_string())
}

#[derive(Clone, Debug)]
struct CronField {
    any: bool,
    allowed: Vec<bool>,
    min: u32,
}

impl CronField {
    fn parse(field: &str, min: u32, max: u32, seven_means_zero: bool) -> Result<Self, String> {
        if field.trim().is_empty() {
            return Err("empty cron field".to_string());
        }
        // Sunday accepts both 0 and 7, but those are two spellings of one
        // logical value. Size the bitmap for seven weekdays rather than eight
        // input numbers; otherwise even `*` leaves the duplicate-7 slot false
        // and a wildcard day-of-week is misclassified as restricted.
        let logical_max = if seven_means_zero { 6 } else { max };
        let width = logical_max.saturating_sub(min).saturating_add(1) as usize;
        let mut allowed = vec![false; width];
        for term in field.split(',') {
            let term = term.trim();
            if term.is_empty() {
                return Err(format!("invalid empty cron list entry in {field}"));
            }
            let (base, step) = match term.split_once('/') {
                Some((base, step)) => {
                    let step = step
                        .parse::<u32>()
                        .map_err(|err| format!("invalid cron step {step}: {err}"))?;
                    if step == 0 || step as usize > width {
                        return Err(format!("cron step {step} outside 1-{width}"));
                    }
                    (base, step)
                }
                None => (term, 1),
            };
            let (start, end) = if base == "*" {
                (min, max)
            } else if let Some((start, end)) = base.split_once('-') {
                let start = parse_cron_value(start, min, max)?;
                let end = parse_cron_value(end, min, max)?;
                if start > end {
                    return Err(format!("cron range {base} is descending"));
                }
                (start, end)
            } else {
                let value = parse_cron_value(base, min, max)?;
                (value, value)
            };
            let mut value = start;
            while value <= end {
                let stored_value = if seven_means_zero && value == 7 {
                    0
                } else {
                    value
                };
                allowed[(stored_value - min) as usize] = true;
                value = value.saturating_add(step);
                if step == 0 {
                    break;
                }
            }
        }
        let any = allowed.iter().all(|allowed| *allowed);
        Ok(Self { any, allowed, min })
    }

    fn matches(&self, value: u32) -> bool {
        value >= self.min
            && self
                .allowed
                .get((value - self.min) as usize)
                .copied()
                .unwrap_or(false)
    }
}

fn parse_cron_value(value: &str, min: u32, max: u32) -> Result<u32, String> {
    let parsed = value
        .parse::<u32>()
        .map_err(|err| format!("invalid cron value {value}: {err}"))?;
    if parsed < min || parsed > max {
        return Err(format!("cron value {parsed} outside {min}-{max}"));
    }
    Ok(parsed)
}

fn ms_to_datetime(ms: i64) -> Result<DateTime<Utc>, String> {
    Utc.timestamp_millis_opt(ms)
        .single()
        .ok_or_else(|| "invalid timestamp".to_string())
}

pub(crate) fn now_ms_i64() -> Result<i64, String> {
    let duration = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|err| format!("time error: {err}"))?;
    i64::try_from(duration.as_millis()).map_err(|_| "time overflow".to_string())
}

pub(crate) fn routine_public_json(config: &HostConfig, routine: &Routine) -> serde_json::Value {
    let next_run_local = routine
        .next_run_at_ms
        .and_then(|ms| render_owner_now(config, ms).ok());
    serde_json::json!({
        "id": routine.id,
        "description": routine.description,
        "prompt": routine.prompt,
        "schedule": match &routine.schedule {
            RoutineSchedule::Cron { expression } => serde_json::json!({
                "kind": "cron",
                "expression": expression,
                "timezone": config.assistant.timezone,
            }),
            RoutineSchedule::At { at_ms, input } => serde_json::json!({
                "kind": "at",
                "input": input,
                "at_ms": at_ms,
            }),
        },
        "origin": routine.origin,
        "status": routine.status,
        "next_run_at_ms": routine.next_run_at_ms,
        "next_run_local": next_run_local,
        "last_scheduled_at_ms": routine.last_scheduled_at_ms,
        "last_finished_at_ms": routine.last_finished_at_ms,
        "last_error": routine.last_error,
    })
}

pub(crate) fn spawn_routine_scheduler(
    mut state: AppState,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    state.refresh_settings();
                    match run_routine_tick(&state).await {
                        Ok(0) => {}
                        Ok(count) => tracing::info!(count, "assistant routines completed"),
                        Err(err) => tracing::warn!("assistant routine tick failed: {err}"),
                    }
                }
                changed = shutdown.changed() => {
                    if changed.is_ok() && *shutdown.borrow() {
                        tracing::info!("assistant routine scheduler shutdown");
                        break;
                    }
                }
            }
        }
    })
}

pub(crate) async fn run_routine_tick(state: &AppState) -> Result<usize, String> {
    if !state.host_config.assistant.owner_features_configured() {
        return Ok(0);
    }
    let now_ms = now_ms_i64()?;
    let claimed = state.routine_store.claim_due(&state.host_config, now_ms)?;
    let mut errors = Vec::new();
    for claim in &claimed {
        if let Err(err) = execute_claimed_routine(state, claim).await {
            errors.push(format!("{}: {err}", claim.routine.id));
        }
    }
    if errors.is_empty() {
        Ok(claimed.len())
    } else {
        Err(errors.join("; "))
    }
}

async fn execute_claimed_routine(state: &AppState, claim: &ClaimedRoutine) -> Result<(), String> {
    let owner = crate::state::personal_assistant_agent(&state.host_config).to_string();
    let allowed_tools = crate::host_runtime::allowed_tools_for_agent(state, &owner);
    let scheduled_local = render_owner_now(&state.host_config, claim.scheduled_at_ms)
        .unwrap_or_else(|_| "unknown local time".to_string());
    let late_guidance = if claim.late {
        "\n\nThis is a late catch-up. Make the output useful at the current owner-local time; do not reconstruct a stale briefing merely because the original slot was missed."
    } else {
        ""
    };
    let routine_prompt = format!(
        "You are running a scheduled owner routine autonomously. Produce the exact concise proactive message that should be delivered to the owner now; do not ask whether to send it and do not describe this scheduling machinery.\n\nRoutine: {}\nScheduled for: {}{}\n\nIf a side-effecting action is needed, use the normal confirmation flow and end with the exact YES <code> request; routine output itself is not approval.\n\nTask:\n{}",
        claim.routine.description, scheduled_local, late_guidance, claim.routine.prompt
    );
    let result = match tokio::time::timeout(
        ROUTINE_TURN_TIMEOUT,
        crate::host_planner::run_unattended_turn(
            state,
            &owner,
            &allowed_tools,
            &routine_prompt,
            ROUTINE_TOOL_TIME,
        ),
    )
    .await
    {
        Ok(result) => result.map_err(|err| (err.to_string(), err.is_model_unreachable())),
        Err(_) => Err((
            format!(
                "routine turn timed out after {} seconds",
                ROUTINE_TURN_TIMEOUT.as_secs()
            ),
            false,
        )),
    };
    let finished_at_ms = now_ms_i64()?;

    match result {
        Ok(output) => {
            let output = if output.trim().is_empty() {
                format!(
                    "Scheduled routine `{}` completed without output.",
                    claim.routine.id
                )
            } else {
                output
            };
            let delivery = if claim.late {
                format!(
                    "Late scheduled update — this was due {}.\n\n{}",
                    scheduled_local, output
                )
            } else {
                output
            };
            let enqueue = state.owner_notifications.enqueue(
                &delivery,
                &format!("routine:{}", claim.routine.id),
                finished_at_ms,
            );
            match enqueue {
                Ok(_) => {
                    state.routine_store.record_result(
                        &claim.routine.id,
                        true,
                        None,
                        finished_at_ms,
                    )?;
                    Ok(())
                }
                Err(err) => {
                    let _ = state.routine_store.record_result(
                        &claim.routine.id,
                        false,
                        Some(&err),
                        finished_at_ms,
                    );
                    Err(format!("routine output enqueue failed: {err}"))
                }
            }
        }
        Err((err, model_unreachable)) => {
            let concise = err.chars().take(500).collect::<String>();
            let retrying = model_unreachable
                && state
                    .routine_store
                    .retry_later(claim, &concise, finished_at_ms)?;
            // One message per outage, not one per attempt.
            let already_told = model_unreachable
                && claim.routine.last_error.is_some()
                && !claim.too_old_to_retry(finished_at_ms + RETRY_INTERVAL_MS);
            let told = if retrying {
                format!(
                    "I can't reach my AI model right now, so `{}` is late. I'll keep trying and send it when I can.",
                    claim.routine.description
                )
            } else {
                format!(
                    "Scheduled routine `{}` failed: {}",
                    claim.routine.description, concise
                )
            };
            if !already_told {
                let _ = state.owner_notifications.enqueue(
                    &told,
                    &format!("routine:{}", claim.routine.id),
                    finished_at_ms,
                );
            }
            if retrying {
                return Err(err);
            }
            state.routine_store.record_result(
                &claim.routine.id,
                false,
                Some(&concise),
                finished_at_ms,
            )?;
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(timezone: &str) -> HostConfig {
        let mut config = HostConfig::default_for_local(PathBuf::from("users"));
        config.assistant.agent = Some("owner".to_string());
        config.assistant.timezone = timezone.to_string();
        config
    }

    fn fixed_utc(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> i64 {
        Utc.with_ymd_and_hms(year, month, day, hour, minute, 0)
            .single()
            .expect("valid fixed UTC time")
            .timestamp_millis()
    }

    #[test]
    fn cron_uses_owner_timezone_and_supports_weekday_ranges() {
        let timezone: Tz = "Asia/Kolkata".parse().expect("timezone");
        let cron = CronSchedule::parse("0 8 * * MON-FRI").expect("cron");
        // Monday 2026-12-21 08:00 IST is 02:30 UTC.
        assert_eq!(
            cron.next_occurrence_ms(fixed_utc(2026, 12, 20, 18, 29), &timezone)
                .expect("next"),
            fixed_utc(2026, 12, 21, 2, 30)
        );
        // After Friday's run, the next weekday run is Monday, not Saturday.
        assert_eq!(
            cron.next_occurrence_ms(fixed_utc(2026, 12, 25, 2, 30), &timezone)
                .expect("next"),
            fixed_utc(2026, 12, 28, 2, 30)
        );
    }

    #[test]
    fn cron_skips_nonexistent_spring_forward_time() {
        let timezone: Tz = "America/New_York".parse().expect("timezone");
        let cron = CronSchedule::parse("30 2 * * *").expect("cron");
        // 2026-03-08 02:30 does not exist in New York, so the next run is Monday.
        assert_eq!(
            cron.next_occurrence_ms(fixed_utc(2026, 3, 8, 0, 0), &timezone)
                .expect("next"),
            fixed_utc(2026, 3, 9, 6, 30)
        );
    }

    #[test]
    fn cron_fires_ambiguous_fall_back_time_only_at_first_instant() {
        let timezone: Tz = "America/New_York".parse().expect("timezone");
        let cron = CronSchedule::parse("30 1 * * *").expect("cron");
        // 2026-11-01 01:30 occurs at 05:30 UTC (EDT) and again at 06:30 UTC (EST).
        let first = fixed_utc(2026, 11, 1, 5, 30);
        assert_eq!(
            cron.next_occurrence_ms(fixed_utc(2026, 11, 1, 0, 0), &timezone)
                .expect("first"),
            first
        );
        assert_eq!(
            cron.next_occurrence_ms(first, &timezone).expect("next"),
            fixed_utc(2026, 11, 2, 6, 30)
        );
    }

    #[test]
    fn one_shot_iso_time_is_interpreted_in_owner_timezone() {
        let config = config("Asia/Kolkata");
        let schedule =
            parse_schedule_input(&config, "at 2026-12-21T17:00:00", 0).expect("schedule");
        let RoutineSchedule::At { at_ms, .. } = schedule else {
            panic!("expected one-shot schedule");
        };
        assert_eq!(at_ms, fixed_utc(2026, 12, 21, 11, 30));
    }

    #[test]
    fn one_shot_restart_catchup_is_late_and_not_repeated() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("routines.json");
        let config = config("Asia/Kolkata");
        let create_at = fixed_utc(2026, 12, 21, 10, 0);
        let store = RoutineStore::open(&path).expect("open");
        store
            .create_user_routine(
                &config,
                "call-mom",
                "at 2026-12-21T17:00:00",
                "Remind me to call mom",
                "Call mom",
                create_at,
            )
            .expect("create");
        drop(store);

        // Restart hours after the one-shot was due. The persisted next-run
        // instant is still present, so exactly one late catch-up is claimed.
        let restarted_at = fixed_utc(2026, 12, 21, 14, 0);
        let reopened = RoutineStore::open(&path).expect("reopen");
        let claimed = reopened.claim_due(&config, restarted_at).expect("claim");
        assert_eq!(claimed.len(), 1);
        assert!(claimed[0].late);
        assert_eq!(claimed[0].scheduled_at_ms, fixed_utc(2026, 12, 21, 11, 30));
        assert!(reopened
            .claim_due(&config, restarted_at + 60_000)
            .expect("second claim")
            .is_empty());
    }

    #[test]
    fn running_cron_is_not_claimed_concurrently() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("routines.json");
        let config = config("UTC");
        let created_at = fixed_utc(2026, 12, 21, 12, 0);
        let store = RoutineStore::open(&path).expect("open");
        store
            .create_user_routine(
                &config,
                "minutely",
                "* * * * *",
                "tick",
                "Minutely",
                created_at,
            )
            .expect("create");

        let first_due = fixed_utc(2026, 12, 21, 12, 1);
        assert_eq!(store.claim_due(&config, first_due).expect("claim").len(), 1);
        // Even after the next minute has become due, the still-running claim
        // must not start a second overlapping turn for the same routine.
        assert!(store
            .claim_due(&config, fixed_utc(2026, 12, 21, 12, 3))
            .expect("second claim")
            .is_empty());
        store
            .record_result("minutely", true, None, fixed_utc(2026, 12, 21, 12, 3))
            .expect("finish");
        assert_eq!(
            store
                .claim_due(&config, fixed_utc(2026, 12, 21, 12, 3))
                .expect("post-finish claim")
                .len(),
            1
        );
    }

    #[test]
    fn cron_restart_catchup_collapses_backlog_and_never_replays_it() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("routines.json");
        let config = config("Asia/Kolkata");
        // Created just before Monday 08:00 IST (02:30 UTC).
        let create_at = fixed_utc(2026, 12, 21, 2, 29);
        let store = RoutineStore::open(&path).expect("open");
        store
            .create_user_routine(
                &config,
                "morning",
                "0 8 * * 1-5",
                "brief",
                "Morning brief",
                create_at,
            )
            .expect("create");
        drop(store);

        // The daemon returns on Wednesday, after three weekday occurrences.
        // It receives only one catch-up claim and advances beyond the backlog.
        let restarted_at = fixed_utc(2026, 12, 23, 10, 0);
        let reopened = RoutineStore::open(&path).expect("reopen");
        let claimed = reopened.claim_due(&config, restarted_at).expect("claim");
        assert_eq!(claimed.len(), 1);
        assert!(claimed[0].late);
        assert_eq!(claimed[0].scheduled_at_ms, fixed_utc(2026, 12, 21, 2, 30));
        let stored = reopened.list().expect("list");
        assert_eq!(
            stored[0].next_run_at_ms,
            Some(fixed_utc(2026, 12, 24, 2, 30))
        );
        assert!(reopened
            .claim_due(&config, restarted_at + 60_000)
            .expect("second claim")
            .is_empty());
    }

    #[test]
    fn config_presets_sync_and_disable_cleanly() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("routines.json");
        let mut config = config("Asia/Kolkata");
        config.assistant.routines.morning_brief.enabled = true;
        config.assistant.routines.morning_brief.time = "07:45".to_string();
        config.assistant.routines.evening_wrap.enabled = true;
        let store = RoutineStore::open(&path).expect("open");
        sync_config_presets(&store, &config, fixed_utc(2026, 12, 20, 0, 0)).expect("sync");
        let routines = store.list().expect("list");
        assert_eq!(routines.len(), 2);
        let morning = routines
            .iter()
            .find(|routine| routine.id == MORNING_BRIEF_ROUTINE_ID)
            .expect("morning");
        assert_eq!(morning.prompt, MORNING_BRIEF_PROMPT);
        assert!(matches!(
            &morning.schedule,
            RoutineSchedule::Cron { expression } if expression == "45 7 * * *"
        ));

        config.assistant.routines.morning_brief.enabled = false;
        config.assistant.routines.evening_wrap.enabled = false;
        sync_config_presets(&store, &config, fixed_utc(2026, 12, 20, 0, 1)).expect("disable");
        assert!(store.list().expect("list").is_empty());
    }

    #[test]
    fn uppercase_tuesday_cron_name_is_not_mistaken_for_an_iso_time() {
        let directory = tempfile::tempdir().expect("tempdir");
        let mut config = common::config::HostConfig::default_for_local(directory.path().join("u"));
        config.assistant.timezone = "UTC".to_string();
        let parsed = parse_schedule_input(&config, "0 8 * * TUE", 0).expect("weekday cron");
        assert!(matches!(parsed, RoutineSchedule::Cron { .. }));
    }

    #[test]
    fn cron_wildcard_day_of_week_does_not_make_monthly_schedule_daily() {
        let schedule = CronSchedule::parse("0 9 15 * *").expect("monthly cron");
        let timezone: Tz = "UTC".parse().expect("timezone");
        let after = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .expect("after")
            .timestamp_millis();
        let next = schedule
            .next_occurrence_ms(after, &timezone)
            .expect("next occurrence");
        let expected = chrono::DateTime::parse_from_rfc3339("2026-01-15T09:00:00Z")
            .expect("expected")
            .timestamp_millis();
        assert_eq!(next, expected);
    }

    #[test]
    fn cron_ors_restricted_day_of_month_and_day_of_week() {
        let schedule = CronSchedule::parse("0 9 15 * 1").expect("cron");
        let timezone: Tz = "UTC".parse().expect("timezone");
        let after = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .expect("after")
            .timestamp_millis();
        let next = schedule
            .next_occurrence_ms(after, &timezone)
            .expect("next occurrence");
        // January 1 2026 is a Thursday. POSIX cron ORs restricted day fields,
        // so Monday January 5 comes before the 15th.
        let expected = chrono::DateTime::parse_from_rfc3339("2026-01-05T09:00:00Z")
            .expect("expected")
            .timestamp_millis();
        assert_eq!(next, expected);
    }

    #[test]
    fn cron_accepts_zero_or_seven_for_sunday() {
        let timezone: Tz = "Asia/Kolkata".parse().expect("timezone");
        for expression in ["0 8 * * 0", "0 8 * * 7", "0 8 * dec SUN"] {
            let cron = CronSchedule::parse(expression).expect("cron");
            // Sunday 2026-12-20 08:00 IST is 02:30 UTC.
            assert_eq!(
                cron.next_occurrence_ms(fixed_utc(2026, 12, 19, 0, 0), &timezone)
                    .expect("next"),
                fixed_utc(2026, 12, 20, 2, 30),
                "expression {expression}"
            );
        }
    }

    #[test]
    fn interrupted_one_shot_claim_is_recovered_after_restart() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("routines.json");
        let config = config("Asia/Kolkata");
        let create_at = fixed_utc(2026, 12, 21, 10, 0);
        let store = RoutineStore::open(&path).expect("open");
        store
            .create_user_routine(
                &config,
                "call-mom",
                "at 2026-12-21T17:00:00",
                "Remind me to call mom",
                "Call mom",
                create_at,
            )
            .expect("create");
        let first_claim_at = fixed_utc(2026, 12, 21, 11, 30);
        assert_eq!(
            store
                .claim_due(&config, first_claim_at)
                .expect("claim")
                .len(),
            1
        );
        drop(store);

        // No result was recorded before the simulated crash. Startup recovery
        // restores the original occurrence so it can execute once after restart.
        let restarted_at = fixed_utc(2026, 12, 21, 12, 0);
        let reopened = RoutineStore::open(&path).expect("reopen");
        assert_eq!(
            reopened.recover_interrupted(restarted_at).expect("recover"),
            1
        );
        let claimed = reopened.claim_due(&config, restarted_at).expect("reclaim");
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].scheduled_at_ms, first_claim_at);
        assert!(claimed[0].late);
    }

    #[cfg(unix)]
    #[test]
    fn routine_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("routines.json");
        let store = RoutineStore::open(&path).expect("open");
        store
            .create_user_routine(
                &config("Asia/Kolkata"),
                "test",
                "0 8 * * *",
                "prompt",
                "description",
                fixed_utc(2026, 12, 20, 0, 0),
            )
            .expect("create");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[cfg(test)]
mod main_tests {
    use super::{now_ms_i64, run_routine_tick, RETRY_INTERVAL_MS, RETRY_WINDOW_MS};
    use crate::state::AppState;

    #[tokio::test]
    async fn routines_pause_when_owner_assistant_configuration_is_removed() {
        std::env::set_var("OPENAI_API_KEY", "test-only-api-key");
        let directory = tempfile::tempdir().expect("tempdir");
        let mut config =
            common::config::HostConfig::default_for_local(directory.path().join("users"));
        config.execution_mode = common::config::HostExecutionMode::HostOnly;
        config.credentials.store = directory.path().join("credentials").join("oauth.json");
        config.assistant.agent = Some("owner".to_string());
        config.assistant.timezone = "UTC".to_string();
        let state = AppState::new(config.clone()).expect("assistant app state");
        let now = crate::routines::now_ms_i64().expect("now");
        let due = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(now - 120_000)
            .expect("due timestamp")
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string();
        state
            .routine_store
            .create_user_routine(
                &config,
                "paused-routine",
                &format!("at {due}"),
                "Do not run",
                "Paused routine",
                now,
            )
            .expect("create routine");

        config.assistant.agent = None;
        assert!(!config.assistant.owner_features_configured());
        let paused_state = AppState::new(config).expect("unconfigured app state");
        // AppState opens the same durable routine file. With owner features no
        // longer configured, the scheduler leaves the due routine unclaimed.
        assert_eq!(
            crate::routines::run_routine_tick(&paused_state)
                .await
                .expect("paused tick"),
            0
        );
        let routine = paused_state
            .routine_store
            .list()
            .expect("routine list")
            .into_iter()
            .find(|routine| routine.id == "paused-routine")
            .expect("routine");
        assert_eq!(routine.status, "active");
        assert!(routine.next_run_at_ms.is_some());
        assert!(paused_state
            .owner_notifications
            .pending()
            .expect("pending")
            .is_empty());
    }

    /// Assistant whose model answers "Routine briefing output", or fails while
    /// `down` is set. Returns the requests the model saw.
    async fn state_with_model(
        down: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> (
        tempfile::TempDir,
        AppState,
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    ) {
        use axum::{http::StatusCode, routing::post, Json, Router};

        std::env::set_var("OPENAI_API_KEY", "test-only-api-key");
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = requests.clone();
        let answer = move |Json(payload): Json<serde_json::Value>| async move {
            if down.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            seen.lock().unwrap().push(payload);
            Ok(Json(serde_json::json!({
                "id": "chatcmpl-test",
                "object": "chat.completion",
                "created": 1,
                "model": "test-model",
                "system_fingerprint": null,
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "Routine briefing output"},
                    "logprobs": null,
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 1, "total_tokens": 2}
            })))
        };
        let router = Router::new().route("/v1/chat/completions", post(answer));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock llm");
        let address = listener.local_addr().expect("mock llm address");
        tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("mock llm server");
        });

        let directory = tempfile::tempdir().expect("tempdir");
        let mut config =
            common::config::HostConfig::default_for_local(directory.path().join("users"));
        config.execution_mode = common::config::HostExecutionMode::HostOnly;
        config.credentials.store = directory.path().join("credentials").join("oauth.json");
        config.llm.model = "test-model".to_string();
        config.llm.base_url = format!("http://{address}/v1");
        config.llm.api = common::config::HostLlmApi::ChatCompletions;
        config.assistant.agent = Some("owner".to_string());
        config.assistant.timezone = "UTC".to_string();
        let state = AppState::new(config).expect("assistant app state");
        (directory, state, requests)
    }

    #[tokio::test]
    async fn a_brief_missed_in_an_outage_is_sent_afterwards_with_one_warning() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let down = std::sync::Arc::new(AtomicBool::new(true));
        let (_directory, state, _) = state_with_model(down.clone()).await;
        let store = &state.routine_store;
        let now = now_ms_i64().expect("now");
        store
            .create_user_routine(&state.host_config, "daily", "0 0 1 1 *", "p", "Brief", now)
            .expect("create");
        let regular = store.list().expect("list")[0].next_run_at_ms.expect("next");
        let make_due = |at_ms: i64| {
            let mut file = store.read_file().expect("read");
            file.routines[0].next_run_at_ms = Some(at_ms);
            store.write_file(&file).expect("write");
        };
        let due = now - 1_000;
        make_due(due);
        for _ in 0..3 {
            run_routine_tick(&state).await.expect_err("model is down");
            let routine = store.list().expect("list").remove(0);
            assert_eq!(routine.retrying_since_ms, Some(due));
            let next = routine.next_run_at_ms.expect("next");
            assert!(next >= now + RETRY_INTERVAL_MS && next < regular);
            assert_eq!(run_routine_tick(&state).await, Ok(0), "waits in between");
            make_due(now);
        }
        let told = state.owner_notifications.pending().expect("pending");
        assert_eq!(told.len(), 1);
        assert!(told[0].text.contains("I'll keep trying"));

        down.store(false, Ordering::SeqCst);
        assert_eq!(run_routine_tick(&state).await, Ok(1));
        let told = state.owner_notifications.pending().expect("pending");
        assert_eq!(told.len(), 2);
        assert!(told[1].text.contains("Routine briefing output"));
        let routine = store.list().expect("list").remove(0);
        assert_eq!(routine.next_run_at_ms, Some(regular));
        assert_eq!(routine.retrying_since_ms, None);
        assert_eq!(routine.last_error, None);

        // After half a day it gives up, and says so.
        down.store(true, Ordering::SeqCst);
        make_due(now - RETRY_WINDOW_MS);
        run_routine_tick(&state).await.expect_err("model is down");
        let routine = store.list().expect("list").remove(0);
        assert_eq!(routine.next_run_at_ms, Some(regular));
        let told = state.owner_notifications.pending().expect("pending");
        assert!(told[2].text.contains("failed"));
    }

    #[tokio::test]
    async fn scheduled_routine_executes_owner_turn_and_queues_proactive_output() {
        let (_directory, state, requests) = state_with_model(Default::default()).await;
        let config = state.host_config.clone();

        let now = crate::routines::now_ms_i64().expect("now");
        let due = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(now - 120_000)
            .expect("due timestamp")
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string();
        state
            .routine_store
            .create_user_routine(
                &config,
                "test-brief",
                &format!("at {due}"),
                "Produce a short test briefing.",
                "Test brief",
                now,
            )
            .expect("create routine");

        let completed = crate::routines::run_routine_tick(&state)
            .await
            .expect("routine tick");
        assert_eq!(completed, 1);

        let pending = state.owner_notifications.pending().expect("notifications");
        assert_eq!(pending.len(), 1);
        assert!(pending[0].text.contains("Routine briefing output"));
        assert_eq!(pending[0].source, "routine:test-brief");
        let routine = state
            .routine_store
            .list()
            .expect("routine list")
            .into_iter()
            .find(|routine| routine.id == "test-brief")
            .expect("test routine");
        assert_eq!(routine.status, "completed");
        assert_eq!(routine.next_run_at_ms, None);

        let captured = requests.lock().unwrap();
        assert_eq!(captured.len(), 1, "expected exactly one planning request");
        let body = captured[0].to_string();
        assert!(
            body.contains("Owner Chief of Staff persona"),
            "routine request did not carry owner persona: {body}"
        );
        assert!(
            body.contains("scheduled owner routine autonomously"),
            "routine request did not carry autonomous routine instructions: {body}"
        );
        assert!(
            body.contains("late catch-up"),
            "late routine request did not carry catch-up guidance: {body}"
        );
    }

    /// Assistant whose model keeps asking for `command` for as long as it is
    /// offered tools. Returns how often it asked and the last request it saw.
    async fn state_with_busy_model(
        command: &'static str,
        max_steps: usize,
    ) -> (
        tempfile::TempDir,
        AppState,
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    ) {
        use axum::{routing::post, Json, Router};

        std::env::set_var("OPENAI_API_KEY", "test-only-api-key");
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = requests.clone();
        let answer = move |Json(payload): Json<serde_json::Value>| async move {
            let message = if payload["tools"].as_array().is_some_and(|t| !t.is_empty()) {
                serde_json::json!({"role": "assistant", "content": null, "tool_calls": [{
                    "id": "call-1", "type": "function",
                    "function": {
                        "name": "bash",
                        "arguments": serde_json::json!({"command": command}).to_string(),
                    },
                }]})
            } else {
                serde_json::json!({"role": "assistant", "content": "What I have so far"})
            };
            seen.lock().unwrap().push(payload);
            Json(serde_json::json!({
                "id": "chatcmpl-test", "object": "chat.completion", "created": 1,
                "model": "test-model", "system_fingerprint": null,
                "choices": [{
                    "index": 0, "message": message, "logprobs": null, "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 1, "total_tokens": 2}
            }))
        };
        let router = Router::new().route("/v1/chat/completions", post(answer));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (directory, state, _) = state_with_model(Default::default()).await;
        let mut config = (*state.host_config).clone();
        config.llm.base_url = format!("http://{address}/v1");
        config.computer.max_turn_steps = max_steps;
        let state = AppState::new(config).unwrap();
        (directory, state, requests)
    }

    fn assert_asked_to_finish(requests: &[serde_json::Value]) {
        let last = requests.last().unwrap()["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap();
        assert_eq!(last["role"], "user");
        assert!(last.to_string().contains("Give the final answer now"));
    }

    #[tokio::test]
    async fn a_brief_that_runs_out_of_time_sends_what_it_has() {
        let (_directory, state, requests) = state_with_busy_model("sleep 30", 80).await;
        let tools = crate::host_runtime::allowed_tools_for_agent(&state, "owner");
        assert!(tools.iter().any(|tool| tool == "bash"));
        let started = std::time::Instant::now();
        let output = crate::host_planner::run_unattended_turn(
            &state,
            "owner",
            &tools,
            "Evening wrap",
            std::time::Duration::from_secs(2),
        )
        .await
        .unwrap();
        assert_eq!(output, "What I have so far");
        assert!(started.elapsed() < std::time::Duration::from_secs(15));
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "the hung command is not retried");
        assert!(requests[1]
            .to_string()
            .contains("stopped before it finished"));
        assert_asked_to_finish(&requests);
    }

    #[tokio::test]
    async fn a_turn_that_runs_out_of_steps_still_answers() {
        let (_directory, state, requests) = state_with_busy_model("true", 3).await;
        let tools = crate::host_runtime::allowed_tools_for_agent(&state, "owner");
        let output =
            crate::host_planner::run_host_turn(&state, "owner", &tools, "New APK", None, None)
                .await
                .unwrap();
        assert_eq!(output, "What I have so far");
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert_asked_to_finish(&requests);
    }
}
