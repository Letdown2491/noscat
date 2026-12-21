//! Backup hosts (0.10.0): a web service name that is not tied to one
//! member, `http://<name>.shared.localhost:<proxy port>`, served by
//! members this device chooses, in order. Kept on this device only
//! (`shared-services.json`, sealed like the rest); members never learn of
//! it, and the same service name on another member never adds it.
//!
//! The proxy stays with one host until it cannot connect: then the next
//! connection goes to the next host that answers, and stays there. A host
//! is left only when opening its service fails, which is before the
//! browser's request is sent, so no request is ever sent twice. Open
//! connections to a host that goes away drop, and the next host may ask
//! for a new sign-in: hosts share no data. Every chosen host can receive
//! the site's login cookies, so choose only hosts trusted with that login.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use noscat_core::services;

/// The label `*.shared.localhost` names live under; no member gets it.
pub const SHARED_LABEL: &str = "shared";

/// At most this many shared names, and this many hosts each.
pub const MAX_SHARED: usize = 32;
pub const MAX_HOSTS: usize = 8;

const FILE: &str = "shared-services.json";

/// How long a host that failed to answer is tried after the others.
const FAILED_FOR: Duration = Duration::from_secs(30);

/// A member's service that serves a shared name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedHost {
    /// The member, as an npub.
    pub npub: String,
    /// The name of its web service.
    pub service: String,
}

/// A name served by the first of its hosts that answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedService {
    /// Its name in `<name>.shared.localhost`.
    pub name: String,
    /// In order of preference.
    pub hosts: Vec<SharedHost>,
}

impl SharedService {
    /// Whether it can be saved: a service name, one to [`MAX_HOSTS`]
    /// hosts, each a member's npub and a service name, none twice.
    ///
    /// # Errors
    /// What is wrong, in words for people.
    pub fn check(&self) -> Result<(), String> {
        services::check_name(&self.name)?;
        if self.hosts.is_empty() {
            return Err("choose at least one device to serve it".into());
        }
        if self.hosts.len() > MAX_HOSTS {
            return Err(format!("at most {MAX_HOSTS} devices may serve one name"));
        }
        for (i, h) in self.hosts.iter().enumerate() {
            if crate::parse_target(&h.npub).is_err() {
                return Err(format!("{} is not a member's key", h.npub));
            }
            if !services::valid_label(&h.service) {
                return Err(format!("{} is not a service name", h.service));
            }
            if self.hosts[..i].contains(h) {
                return Err(format!("{} on that device is chosen twice", h.service));
            }
        }
        Ok(())
    }

    /// Each host's key as an npub, however it was given (hex, a
    /// `noscat:` link): the proxy finds members by their npub.
    fn normalized(mut self) -> Self {
        for h in &mut self.hosts {
            if let Ok(pk) = crate::parse_target(&h.npub) {
                h.npub = noscat_core::npub(&pk);
            }
        }
        self
    }
}

/// The saved names, and which host each is with now.
#[derive(Debug, Default)]
pub(crate) struct Shared {
    path: Option<PathBuf>,
    list: Vec<SharedService>,
    /// Name to the index in its hosts of the one it is with; the first
    /// until one fails. Not saved: a restart starts at the first.
    current: HashMap<String, usize>,
    /// When a host (name, index) last failed to answer: other browser
    /// connections skip it for [`FAILED_FOR`] rather than each waiting
    /// on it in turn.
    failed: HashMap<(String, usize), Instant>,
    /// The file is there but could not be read (no storage key, damaged):
    /// saving would replace every name in it, so nothing is saved.
    unreadable: bool,
}

impl Shared {
    pub(crate) fn load(dir: &Path) -> Self {
        let path = dir.join(FILE);
        let (list, unreadable) = match noscat_core::fsutil::read_json::<Vec<SharedService>>(&path) {
            Ok(list) => (list.unwrap_or_default(), false),
            Err(e) => {
                tracing::warn!(path = %path.display(), "cannot read the shared services, so none are saved until it can be: {e}");
                (Vec::new(), true)
            }
        };
        // An entry that no longer checks out is left out, not fixed.
        let list = list
            .into_iter()
            .map(SharedService::normalized)
            .filter(|s| s.check().is_ok())
            .collect();
        Self {
            path: Some(path),
            list,
            current: HashMap::new(),
            failed: HashMap::new(),
            unreadable,
        }
    }

    pub(crate) fn list(&self) -> Vec<SharedService> {
        self.list.clone()
    }

    pub(crate) fn get(&self, name: &str) -> Option<&SharedService> {
        self.list.iter().find(|s| s.name == name)
    }

    /// Save one, replacing one by its name. Its hosts start over at the
    /// first.
    pub(crate) fn set(&mut self, s: SharedService) -> Result<(), String> {
        let s = s.normalized();
        s.check()?;
        self.current.remove(&s.name);
        self.failed.retain(|(n, _), _| *n != s.name);
        match self.list.iter().position(|x| x.name == s.name) {
            Some(i) => self.list[i] = s,
            None if self.list.len() >= MAX_SHARED => {
                return Err(format!("at most {MAX_SHARED} shared names"));
            }
            None => self.list.push(s),
        }
        self.save()
    }

    pub(crate) fn remove(&mut self, name: &str) -> Result<bool, String> {
        let before = self.list.len();
        self.list.retain(|s| s.name != name);
        self.current.remove(name);
        self.failed.retain(|(n, _), _| n != name);
        if self.list.len() == before {
            return Ok(false);
        }
        self.save().map(|()| true)
    }

    /// The host a name is with now, if any was tried.
    pub(crate) fn current(&self, name: &str) -> Option<SharedHost> {
        let i = *self.current.get(name)?;
        self.get(name)?.hosts.get(i).cloned()
    }

    /// The hosts to try, by index: the one it is with first, whether or
    /// not it looks online (presence comes from relays, which can hold
    /// back a host's adverts; only failing to answer moves a name), then
    /// the others in order, those known to be online first. A host that
    /// just failed goes last.
    pub(crate) fn order(&self, name: &str, online: impl Fn(&SharedHost) -> bool) -> Vec<usize> {
        let Some(s) = self.get(name) else {
            return Vec::new();
        };
        let cur = self
            .current
            .get(name)
            .copied()
            .filter(|&i| i < s.hosts.len())
            .unwrap_or(0);
        let mut rest: Vec<usize> = (0..s.hosts.len()).filter(|&i| i != cur).collect();
        rest.sort_by_key(|&i| !online(&s.hosts[i]));
        let mut v: Vec<usize> = std::iter::once(cur).chain(rest).collect();
        let failed = |i: usize| {
            self.failed
                .get(&(name.to_string(), i))
                .is_some_and(|t| t.elapsed() < FAILED_FOR)
        };
        v.sort_by_key(|&i| failed(i));
        v
    }

    /// The host at `i` answered: the name stays with it.
    pub(crate) fn served_by(&mut self, name: &str, i: usize) {
        self.current.insert(name.to_string(), i);
        self.failed.remove(&(name.to_string(), i));
    }

    /// The host at `i` did not answer.
    pub(crate) fn failed(&mut self, name: &str, i: usize) {
        self.failed.retain(|_, t| t.elapsed() < FAILED_FOR);
        self.failed.insert((name.to_string(), i), Instant::now());
    }

    fn save(&self) -> Result<(), String> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if self.unreadable {
            return Err(
                "the saved shared names could not be read, so they are not replaced".into(),
            );
        }
        let json = serde_json::to_vec(&self.list).map_err(|e| e.to_string())?;
        noscat_core::fsutil::write_secret(path, &json)
            .map_err(|e| format!("cannot save shared services: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn npub() -> String {
        noscat_core::Identity::generate().npub()
    }

    fn host(npub: &str, service: &str) -> SharedHost {
        SharedHost {
            npub: npub.into(),
            service: service.into(),
        }
    }

    #[test]
    fn names_and_hosts_are_checked() {
        let a = npub();
        let ok = SharedService {
            name: "photos".into(),
            hosts: vec![host(&a, "immich")],
        };
        assert!(ok.check().is_ok());
        let mut bad = ok.clone();
        bad.name = "Photos!".into();
        assert!(bad.check().is_err());
        bad = ok.clone();
        bad.hosts.clear();
        assert!(bad.check().is_err(), "at least one host");
        bad = ok.clone();
        bad.hosts.push(host(&a, "immich"));
        assert!(bad.check().is_err(), "no host twice");
        bad = ok.clone();
        bad.hosts[0].npub = "nobody".into();
        assert!(bad.check().is_err());
    }

    #[test]
    fn hosts_are_kept_by_npub_and_an_unreadable_file_is_never_replaced() {
        let dir = std::env::temp_dir().join(format!("noscat-shared-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let id = noscat_core::Identity::generate();
        let hex = id.public_key().to_hex();
        let mut s = Shared::load(&dir);
        s.set(SharedService {
            name: "photos".into(),
            hosts: vec![
                host(&hex, "immich"),
                host(&format!("noscat:{}", id.npub()), "other"),
            ],
        })
        .unwrap();
        let saved = Shared::load(&dir).list();
        assert!(
            saved[0].hosts.iter().all(|h| h.npub == id.npub()),
            "{saved:?}"
        );
        // Hex and npub for one host and service are the same host.
        let twice = SharedService {
            name: "x".into(),
            hosts: vec![host(&hex, "a"), host(&id.npub(), "a")],
        };
        assert!(s.set(twice).is_err());

        std::fs::write(dir.join(FILE), b"not sealed json").unwrap();
        let mut broken = Shared::load(&dir);
        assert!(broken.list().is_empty());
        assert!(
            broken
                .set(SharedService {
                    name: "new".into(),
                    hosts: vec![host(&id.npub(), "a")]
                })
                .is_err()
        );
        assert_eq!(
            std::fs::read(dir.join(FILE)).unwrap(),
            b"not sealed json",
            "left as it was"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_name_stays_with_its_host_until_it_fails() {
        let (a, b, c) = (npub(), npub(), npub());
        let mut s = Shared::default();
        s.set(SharedService {
            name: "photos".into(),
            hosts: vec![host(&a, "p"), host(&b, "p"), host(&c, "p")],
        })
        .unwrap();
        let all = |_: &SharedHost| true;
        assert_eq!(
            s.order("photos", all),
            vec![0, 1, 2],
            "the first host first"
        );
        s.served_by("photos", 1);
        assert_eq!(
            s.order("photos", all),
            vec![1, 0, 2],
            "then the one that answered, even once the first is back"
        );
        assert_eq!(s.current("photos"), Some(host(&b, "p")));
        let b_off = |h: &SharedHost| h.npub != b;
        assert_eq!(
            s.order("photos", b_off),
            vec![1, 0, 2],
            "the host it is with first, though it looks offline"
        );
        let a_off = |h: &SharedHost| h.npub != a;
        assert_eq!(
            s.order("photos", a_off),
            vec![1, 2, 0],
            "among the rest, an offline host last"
        );
        s.failed("photos", 1);
        assert_eq!(
            s.order("photos", all),
            vec![0, 2, 1],
            "a host that just failed goes last"
        );
        s.served_by("photos", 1);
        assert_eq!(s.order("photos", all), vec![1, 0, 2]);
        // Changing the hosts starts over.
        s.set(SharedService {
            name: "photos".into(),
            hosts: vec![host(&c, "p"), host(&a, "p")],
        })
        .unwrap();
        assert_eq!(s.current("photos"), None);
        assert_eq!(s.order("photos", all), vec![0, 1]);
        assert!(s.order("nothing", all).is_empty());
    }

    #[test]
    fn shared_names_survive_a_restart() {
        let dir = std::env::temp_dir().join(format!("noscat-shared-{}", rand::random::<u32>()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = npub();
        let mut s = Shared::load(&dir);
        s.set(SharedService {
            name: "photos".into(),
            hosts: vec![host(&a, "immich")],
        })
        .unwrap();
        s.served_by("photos", 0);
        let again = Shared::load(&dir);
        assert_eq!(again.list().len(), 1);
        assert_eq!(
            again.current("photos"),
            None,
            "which host it was with is not kept"
        );
        let mut again = again;
        assert_eq!(again.remove("photos"), Ok(true));
        assert_eq!(again.remove("photos"), Ok(false));
        assert!(Shared::load(&dir).list().is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }
}
