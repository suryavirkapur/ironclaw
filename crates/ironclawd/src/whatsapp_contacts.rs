//! Names for the people the linked WhatsApp account knows, so the owner can
//! say "let Priya talk to you" instead of typing a phone number. Kept in a
//! private file beside the WhatsApp session and never sent anywhere by itself.

use crate::private_store::{read_private_json, write_private_json};
use common::config::{same_whatsapp_id, whatsapp_id_key};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

const MATCHES_MAX: usize = 15;

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Contact {
    /// Name saved in the owner's address book.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// Name the person chose for themselves.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub push_name: String,
    /// Digits with country code.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub phone: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub lid: String,
}

impl Contact {
    pub fn display_name(&self) -> &str {
        if self.name.is_empty() {
            &self.push_name
        } else {
            &self.name
        }
    }

    /// How this person is written in the config: `+<phone>`, else the LID.
    pub fn config_id(&self) -> String {
        if self.phone.is_empty() {
            self.lid.clone()
        } else {
            format!("+{}", self.phone)
        }
    }

    fn is(&self, other: &Contact) -> bool {
        same_whatsapp_id(&self.phone, &other.phone) || same_whatsapp_id(&self.lid, &other.lid)
    }
}

#[derive(Default, Deserialize, Serialize)]
struct ContactFile {
    /// The address book was pulled from WhatsApp once.
    #[serde(default)]
    synced: bool,
    #[serde(default)]
    contacts: Vec<Contact>,
}

pub(crate) struct ContactBook {
    path: PathBuf,
    file: Mutex<ContactFile>,
    dirty: AtomicBool,
}

impl ContactBook {
    pub fn open(path: PathBuf) -> Self {
        let file = read_private_json(&path)
            .unwrap_or_else(|err| {
                tracing::warn!("whatsapp contact names unavailable: {err}");
                None
            })
            .unwrap_or_default();
        Self {
            path,
            file: Mutex::new(file),
            dirty: AtomicBool::new(false),
        }
    }

    fn file(&self) -> MutexGuard<'_, ContactFile> {
        self.file.lock().unwrap_or_else(|err| err.into_inner())
    }

    pub fn needs_sync(&self) -> bool {
        !self.file().synced
    }

    pub fn mark_synced(&self) {
        self.file().synced = true;
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Merge what is newly known about a person; empty fields change nothing.
    pub fn learn(&self, mut seen: Contact) {
        seen.phone = whatsapp_id_key(&seen.phone);
        seen.lid = whatsapp_id_key(&seen.lid);
        seen.name = seen.name.trim().to_string();
        seen.push_name = seen.push_name.trim().to_string();
        if seen.display_name().is_empty() || (seen.phone.is_empty() && seen.lid.is_empty()) {
            return;
        }
        let mut file = self.file();
        let known = match file.contacts.iter().position(|known| known.is(&seen)) {
            Some(index) => &mut file.contacts[index],
            None => {
                file.contacts.push(seen);
                self.dirty.store(true, Ordering::Relaxed);
                return;
            }
        };
        let before = known.clone();
        for (field, value) in [
            (&mut known.name, seen.name),
            (&mut known.push_name, seen.push_name),
            (&mut known.phone, seen.phone),
            (&mut known.lid, seen.lid),
        ] {
            if !value.is_empty() {
                *field = value;
            }
        }
        if *known != before {
            self.dirty.store(true, Ordering::Relaxed);
        }
    }

    pub fn save_if_changed(&self) {
        if !self.dirty.swap(false, Ordering::Relaxed) {
            return;
        }
        if let Err(err) = write_private_json(&self.path, &*self.file()) {
            self.dirty.store(true, Ordering::Relaxed);
            tracing::warn!("saving whatsapp contact names failed: {err}");
        }
    }

    /// Contacts whose name contains `query`, or whose number is `query`.
    /// Exact names come first.
    pub fn find(&self, query: &str) -> Vec<Contact> {
        let wanted = query.trim().to_lowercase();
        if wanted.is_empty() {
            return Vec::new();
        }
        let mut found = self
            .file()
            .contacts
            .iter()
            .filter(|contact| {
                contact.name.to_lowercase().contains(&wanted)
                    || contact.push_name.to_lowercase().contains(&wanted)
                    || same_whatsapp_id(&contact.phone, &wanted)
                    || same_whatsapp_id(&contact.lid, &wanted)
            })
            .cloned()
            .collect::<Vec<_>>();
        found.sort_by_key(|contact| {
            (
                contact.display_name().to_lowercase() != wanted,
                contact.name.is_empty(),
                contact.display_name().to_lowercase(),
            )
        });
        found.truncate(MATCHES_MAX);
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contact(name: &str, push_name: &str, phone: &str, lid: &str) -> Contact {
        Contact {
            name: name.to_string(),
            push_name: push_name.to_string(),
            phone: phone.to_string(),
            lid: lid.to_string(),
        }
    }

    #[test]
    fn learned_names_merge_by_either_identity_and_survive_reload() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("contacts.json");
        let book = ContactBook::open(path.clone());
        assert!(book.needs_sync());
        book.learn(contact("", "priya ✨", "", "777@lid"));
        book.learn(contact("Priya Shah", "", "+1 555-000-1111", "777"));
        book.learn(contact("Priyanka", "", "15550002222", ""));
        book.learn(contact("", "", "15550003333", ""));
        book.mark_synced();
        book.save_if_changed();

        let book = ContactBook::open(path);
        assert!(!book.needs_sync());
        let found = book.find("priya");
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].config_id(), "+15550001111");
        assert_eq!(found[0].push_name, "priya ✨");
        assert_eq!(book.find("Priyanka").len(), 1);
        assert_eq!(book.find("+15550001111").len(), 1);
        assert!(book.find(" ").is_empty());
        assert!(book.find("15550003333").is_empty(), "nameless is useless");
    }
}
