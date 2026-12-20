use crate::private_store::{read_private_json, write_private_json};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct OwnerNotification {
    pub id: String,
    pub text: String,
    pub source: String,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct OwnerNotificationFile {
    #[serde(default)]
    notifications: Vec<OwnerNotification>,
}

/// Durable host-only outbox for proactive owner messages. Channel loops own
/// actual sending; this store only makes pending output survive restarts.
pub(crate) struct OwnerNotificationStore {
    path: PathBuf,
    file_lock: Mutex<()>,
    delivery_lock: tokio::sync::Mutex<()>,
}

impl OwnerNotificationStore {
    pub(crate) fn open(path: &Path) -> Result<Self, String> {
        let store = Self {
            path: path.to_path_buf(),
            file_lock: Mutex::new(()),
            delivery_lock: tokio::sync::Mutex::new(()),
        };
        let _ = store.read_file()?;
        Ok(store)
    }

    pub(crate) fn enqueue(
        &self,
        text: &str,
        source: &str,
        created_at_ms: i64,
    ) -> Result<OwnerNotification, String> {
        if text.trim().is_empty() {
            return Err("owner notification text must be non-empty".to_string());
        }
        let _guard = self
            .file_lock
            .lock()
            .map_err(|_| "owner notification store lock poisoned")?;
        let mut file = self.read_file()?;
        let notification = OwnerNotification {
            id: format!("notification-{created_at_ms}-{:08x}", rand::random::<u32>()),
            text: text.to_string(),
            source: source.to_string(),
            created_at_ms,
        };
        file.notifications.push(notification.clone());
        self.write_file(&file)?;
        Ok(notification)
    }

    pub(crate) fn pending(&self) -> Result<Vec<OwnerNotification>, String> {
        let _guard = self
            .file_lock
            .lock()
            .map_err(|_| "owner notification store lock poisoned")?;
        Ok(self.read_file()?.notifications)
    }

    pub(crate) fn acknowledge(&self, id: &str) -> Result<(), String> {
        let _guard = self
            .file_lock
            .lock()
            .map_err(|_| "owner notification store lock poisoned")?;
        let mut file = self.read_file()?;
        let before = file.notifications.len();
        file.notifications.retain(|item| item.id != id);
        if file.notifications.len() != before {
            self.write_file(&file)?;
        }
        Ok(())
    }

    /// Serialize draining across channels. The guard may be held while the
    /// channel performs network I/O; file operations use the separate short
    /// mutex above and never wait for network I/O.
    pub(crate) async fn delivery_permit(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.delivery_lock.lock().await
    }

    fn read_file(&self) -> Result<OwnerNotificationFile, String> {
        Ok(read_private_json(&self.path)?.unwrap_or_default())
    }

    fn write_file(&self, file: &OwnerNotificationFile) -> Result<(), String> {
        write_private_json(&self.path, file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notifications_survive_reopen_until_acknowledged() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("owner-notifications.json");
        let store = OwnerNotificationStore::open(&path).expect("open");
        let first = store
            .enqueue("Morning brief", "routine", 1)
            .expect("enqueue");
        let second = store.enqueue("Reminder", "routine", 2).expect("enqueue");
        assert_eq!(store.pending().expect("pending").len(), 2);

        drop(store);
        let reopened = OwnerNotificationStore::open(&path).expect("reopen");
        assert_eq!(
            reopened.pending().expect("pending")[0].text,
            "Morning brief"
        );
        reopened.acknowledge(&first.id).expect("ack first");
        assert_eq!(reopened.pending().expect("pending").len(), 1);
        assert_eq!(reopened.pending().expect("pending")[0].id, second.id);
        reopened.acknowledge(&second.id).expect("ack second");
        assert!(reopened.pending().expect("pending").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn notification_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("owner-notifications.json");
        let store = OwnerNotificationStore::open(&path).expect("open");
        store.enqueue("hello", "test", 1).expect("enqueue");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
