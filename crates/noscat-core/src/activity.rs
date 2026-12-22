//! What the access rules refused, for the Access section's Activity: one
//! entry per member and what it asked for (a group, or one service), with
//! how many times and when last. Kept on the device only (`activity.json`,
//! sealed like `access.json`), for [`KEEP_SECS`] or [`MAX_ENTRIES`]
//! entries, whichever is reached first, and never logged elsewhere.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use nostr::prelude::PublicKey;
use serde::{Deserialize, Serialize};

use crate::access::Group;

const FILE: &str = "activity.json";

/// Refusals older than this (7 days) are dropped.
pub const KEEP_SECS: u64 = 7 * 24 * 60 * 60;

/// At most this many entries; the oldest go first.
pub const MAX_ENTRIES: usize = 200;

/// A repeat within this many seconds of the last save is saved later, so a
/// member retrying in a loop does not write the file every time.
const SAVE_EVERY_SECS: u64 = 30;

/// Refusals of one member for one thing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    /// The member, hex.
    pub peer: String,
    pub group: Group,
    /// The saved service it asked for, when the services rules refused it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    pub count: u32,
    /// Unix seconds of the first and the latest refusal.
    pub first: u64,
    pub last: u64,
}

impl Refusal {
    /// The member as a key, if its hex parses.
    #[must_use]
    pub fn peer_key(&self) -> Option<PublicKey> {
        PublicKey::from_hex(&self.peer).ok()
    }
}

/// The refusal log, loaded from and saved to a state directory.
#[derive(Debug)]
pub struct Activity {
    path: Option<PathBuf>,
    /// Oldest first.
    entries: Vec<Refusal>,
    saved_at: u64,
    dirty: bool,
    /// Each snapshot's number, and the newest one written: a write that
    /// finishes late never replaces a newer one.
    generation: u64,
    written: Arc<Mutex<u64>>,
}

/// A snapshot of the log to write, away from the lock and off async
/// workers ([`Saving::write`] blocks on the disk).
#[derive(Debug)]
#[must_use = "the log is only saved when this is written"]
pub struct Saving {
    path: PathBuf,
    json: Vec<u8>,
    generation: u64,
    written: Arc<Mutex<u64>>,
}

impl Saving {
    /// Write the snapshot, unless a newer one was written already.
    pub fn write(self) {
        let mut written = self
            .written
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.generation <= *written {
            return;
        }
        match crate::fsutil::write_secret(&self.path, &self.json) {
            Ok(()) => *written = self.generation,
            Err(e) => {
                tracing::warn!(path = %self.path.display(), "cannot save the activity log: {e}");
            }
        }
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Activity {
    /// Load `dir/activity.json`. A missing or unreadable file is an empty
    /// log: unlike the rules, losing it opens nothing.
    #[must_use]
    pub fn load(dir: &Path) -> Self {
        let path = dir.join(FILE);
        let entries = crate::fsutil::read_json(&path).unwrap_or_else(|e| {
            tracing::warn!(path = %path.display(), "ignoring unreadable activity file: {e}");
            None
        });
        let entries = entries.unwrap_or_default();
        let mut a = Self {
            path: Some(path),
            entries,
            saved_at: 0,
            dirty: false,
            generation: 0,
            written: Arc::default(),
        };
        a.prune(now());
        a
    }

    /// A log kept in memory only (tests, a client without a directory).
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            path: None,
            entries: Vec::new(),
            saved_at: 0,
            dirty: false,
            generation: 0,
            written: Arc::default(),
        }
    }

    /// Record a refusal now. When it is time to save, the snapshot comes
    /// back: write it after letting go of the log's lock.
    pub fn refused(
        &mut self,
        peer: &PublicKey,
        group: Group,
        service: Option<&str>,
    ) -> Option<Saving> {
        self.refused_at(peer, group, service, now())
    }

    fn refused_at(
        &mut self,
        peer: &PublicKey,
        group: Group,
        service: Option<&str>,
        at: u64,
    ) -> Option<Saving> {
        let hex = peer.to_hex();
        let same =
            |r: &Refusal| r.peer == hex && r.group == group && r.service.as_deref() == service;
        let new = match self.entries.iter().position(same) {
            Some(i) => {
                let mut r = self.entries.remove(i);
                r.count = r.count.saturating_add(1);
                r.last = at;
                self.entries.push(r);
                false
            }
            None => {
                let service = service.map(str::to_string);
                self.entries.push(Refusal {
                    peer: hex,
                    group,
                    service,
                    count: 1,
                    first: at,
                    last: at,
                });
                true
            }
        };
        self.prune(at);
        self.dirty = true;
        if new || at.saturating_sub(self.saved_at) >= SAVE_EVERY_SECS {
            return self.saving(at);
        }
        None
    }

    /// The entries, newest first.
    #[must_use]
    pub fn refusals(&self) -> Vec<Refusal> {
        self.entries.iter().rev().cloned().collect()
    }

    /// Forget every entry.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.dirty = true;
        self.save(now());
    }

    /// Write what is not saved yet (on shutdown).
    pub fn flush(&mut self) {
        if self.dirty {
            self.save(now());
        }
    }

    fn prune(&mut self, at: u64) {
        let before = self.entries.len();
        self.entries
            .retain(|r| at.saturating_sub(r.last) <= KEEP_SECS);
        let over = self.entries.len().saturating_sub(MAX_ENTRIES);
        self.entries.drain(..over);
        if self.entries.len() != before {
            self.dirty = true;
        }
    }

    fn save(&mut self, at: u64) {
        if let Some(s) = self.saving(at) {
            s.write();
        }
    }

    fn saving(&mut self, at: u64) -> Option<Saving> {
        self.saved_at = at;
        self.dirty = false;
        let path = self.path.clone()?;
        let json = serde_json::to_vec(&self.entries).ok()?;
        self.generation += 1;
        Some(Saving {
            path,
            json,
            generation: self.generation,
            written: self.written.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pk() -> PublicKey {
        crate::Identity::generate().public_key()
    }

    #[test]
    fn repeats_are_one_entry_counted_and_moved_to_the_top() {
        let mut a = Activity::in_memory();
        let (x, y) = (pk(), pk());
        a.refused_at(&x, Group::Control, None, 100);
        a.refused_at(&y, Group::Services, Some("db"), 200);
        a.refused_at(&x, Group::Control, None, 300);
        a.refused_at(&x, Group::Services, Some("grafana"), 400);
        a.refused_at(&x, Group::Services, Some("db"), 500);
        let r = a.refusals();
        assert_eq!(r.len(), 4, "member and what it asked for make an entry");
        assert_eq!((r[0].service.as_deref(), r[0].count), (Some("db"), 1));
        let control = r.iter().find(|e| e.group == Group::Control).unwrap();
        assert_eq!((control.count, control.first, control.last), (2, 100, 300));
    }

    #[test]
    fn old_entries_go_after_seven_days_and_at_most_two_hundred_stay() {
        let mut a = Activity::in_memory();
        let old = pk();
        a.refused_at(&old, Group::Send, None, 0);
        for i in 0..MAX_ENTRIES as u64 {
            a.refused_at(&pk(), Group::Send, None, 10 + i);
        }
        assert_eq!(a.refusals().len(), MAX_ENTRIES);
        assert!(
            !a.refusals().iter().any(|r| r.peer == old.to_hex()),
            "the oldest goes first"
        );
        a.refused_at(&old, Group::Send, None, KEEP_SECS + 300);
        assert_eq!(
            a.refusals().len(),
            1,
            "a week later only the new one is left"
        );
    }

    #[test]
    fn a_late_write_never_replaces_a_newer_one() {
        let dir = std::env::temp_dir().join(format!("noscat-activity-{}", rand::random::<u32>()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut a = Activity::load(&dir);
        let older = a.refused(&pk(), Group::Send, None).unwrap();
        let newer = a.refused(&pk(), Group::Send, None).unwrap();
        newer.write();
        older.write();
        assert_eq!(Activity::load(&dir).refusals().len(), 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_log_survives_a_restart_and_can_be_cleared() {
        let dir = std::env::temp_dir().join(format!("noscat-activity-{}", rand::random::<u32>()));
        std::fs::create_dir_all(&dir).unwrap();
        let x = pk();
        let mut a = Activity::load(&dir);
        a.refused(&x, Group::Control, None)
            .expect("a new entry is saved at once")
            .write();
        assert!(
            a.refused(&x, Group::Control, None).is_none(),
            "a quick repeat waits to be saved"
        );
        assert_eq!(Activity::load(&dir).refusals()[0].count, 1);
        a.flush();
        assert_eq!(Activity::load(&dir).refusals()[0].count, 2);
        a.clear();
        assert!(Activity::load(&dir).refusals().is_empty());
        std::fs::write(dir.join(FILE), b"{not json").unwrap();
        assert!(
            Activity::load(&dir).refusals().is_empty(),
            "a bad file is an empty log"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
