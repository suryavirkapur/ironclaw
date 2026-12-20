use crate::assistant::parse_owner_iso_time;
use crate::private_store::{read_private_json, write_private_json};
use common::config::HostConfig;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Followup {
    pub id: String,
    pub what: String,
    pub who: String,
    /// Owner-local or offset-bearing ISO time supplied by the agent. Keeping
    /// the original text makes tool output understandable even after a config
    /// timezone change; `due_ms` is the normalized ordering/due instant.
    pub due: String,
    #[serde(default)]
    pub due_ms: Option<i64>,
    pub created_at_ms: i64,
    #[serde(default)]
    pub done_at_ms: Option<i64>,
}

impl Followup {
    pub(crate) fn open(&self) -> bool {
        self.done_at_ms.is_none()
    }

    pub(crate) fn due_by(&self, now_ms: i64) -> bool {
        self.open() && self.due_ms.is_some_and(|due| due <= now_ms)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct FollowupFile {
    #[serde(default)]
    followups: Vec<Followup>,
}

pub(crate) struct FollowupStore {
    path: PathBuf,
    lock: Mutex<()>,
}

impl FollowupStore {
    pub(crate) fn open(path: &Path) -> Result<Self, String> {
        let store = Self {
            path: path.to_path_buf(),
            lock: Mutex::new(()),
        };
        // Validate permissions and syntax during startup rather than discovering
        // a corrupt owner-only store when the first brief needs it.
        let _ = store.read_file()?;
        Ok(store)
    }

    pub(crate) fn add(
        &self,
        config: &HostConfig,
        what: &str,
        who: &str,
        due: &str,
        now_ms: i64,
    ) -> Result<Followup, String> {
        let what = required(what, "what")?;
        let who = required(who, "who")?;
        let due = required(due, "due")?;
        let due_ms = Some(parse_owner_iso_time(config, &due)?);
        let _guard = self
            .lock
            .lock()
            .map_err(|_| "follow-up store lock poisoned")?;
        let mut file = self.read_file()?;
        let id = loop {
            let candidate = format!("followup-{now_ms}-{:08x}", rand::random::<u32>());
            if !file.followups.iter().any(|item| item.id == candidate) {
                break candidate;
            }
        };
        let item = Followup {
            id,
            what,
            who,
            due,
            due_ms,
            created_at_ms: now_ms,
            done_at_ms: None,
        };
        file.followups.push(item.clone());
        self.write_file(&file)?;
        Ok(item)
    }

    pub(crate) fn list(&self, include_done: bool) -> Result<Vec<Followup>, String> {
        let _guard = self
            .lock
            .lock()
            .map_err(|_| "follow-up store lock poisoned")?;
        let mut items = self
            .read_file()?
            .followups
            .into_iter()
            .filter(|item| include_done || item.open())
            .collect::<Vec<_>>();
        items.sort_by_key(|item| {
            (
                item.due_ms.unwrap_or(i64::MAX),
                item.created_at_ms,
                item.id.clone(),
            )
        });
        Ok(items)
    }

    pub(crate) fn mark_done(&self, id: &str, now_ms: i64) -> Result<Option<Followup>, String> {
        let id = required(id, "id")?;
        let _guard = self
            .lock
            .lock()
            .map_err(|_| "follow-up store lock poisoned")?;
        let mut file = self.read_file()?;
        let Some(item) = file.followups.iter_mut().find(|item| item.id == id) else {
            return Ok(None);
        };
        if item.done_at_ms.is_none() {
            item.done_at_ms = Some(now_ms);
        }
        let item = item.clone();
        self.write_file(&file)?;
        Ok(Some(item))
    }

    pub(crate) fn open_items(&self) -> Result<Vec<Followup>, String> {
        self.list(false)
    }

    fn read_file(&self) -> Result<FollowupFile, String> {
        Ok(read_private_json(&self.path)?.unwrap_or_default())
    }

    fn write_file(&self, file: &FollowupFile) -> Result<(), String> {
        write_private_json(&self.path, file)
    }
}

fn required(value: &str, field: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        Err(format!("follow-up {field} must be non-empty"))
    } else {
        Ok(trimmed.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> HostConfig {
        let mut config = HostConfig::default_for_local(PathBuf::from("users"));
        config.assistant.timezone = "Asia/Kolkata".to_string();
        config
    }

    #[test]
    fn followup_crud_persists_across_reopen() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("followups.json");
        let store = FollowupStore::open(&path).expect("open");
        let item = store
            .add(
                &config(),
                "Send Priya the revised proposal",
                "owner",
                "2026-12-22T09:00:00",
                1_000,
            )
            .expect("add");
        assert_eq!(item.what, "Send Priya the revised proposal");
        assert_eq!(
            item.due_ms,
            Some(
                chrono::DateTime::parse_from_rfc3339("2026-12-22T09:00:00+05:30")
                    .expect("due")
                    .timestamp_millis()
            )
        );
        assert_eq!(store.list(false).expect("list").len(), 1);

        drop(store);
        let reopened = FollowupStore::open(&path).expect("reopen");
        assert_eq!(reopened.list(false).expect("list").len(), 1);
        let done = reopened
            .mark_done(&item.id, 2_000)
            .expect("mark done")
            .expect("item exists");
        assert_eq!(done.done_at_ms, Some(2_000));
        assert!(reopened.list(false).expect("open list").is_empty());
        assert_eq!(reopened.list(true).expect("all list").len(), 1);
        assert!(reopened
            .mark_done("missing", 3_000)
            .expect("missing lookup")
            .is_none());
    }

    #[test]
    fn empty_fields_and_bad_due_are_rejected() {
        let directory = tempfile::tempdir().expect("tempdir");
        let store = FollowupStore::open(&directory.path().join("followups.json")).expect("open");
        assert!(store
            .add(&config(), " ", "owner", "2026-12-22T09:00:00", 1)
            .expect_err("empty what")
            .contains("what"));
        assert!(store
            .add(&config(), "Call mom", "owner", "next Friday", 1)
            .expect_err("bad due")
            .contains("ISO"));
    }

    #[cfg(unix)]
    #[test]
    fn followup_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("followups.json");
        let store = FollowupStore::open(&path).expect("open");
        store
            .add(
                &config(),
                "Check visa status",
                "owner",
                "2026-12-22T09:00:00",
                1,
            )
            .expect("add");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
