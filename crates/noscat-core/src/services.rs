//! Named services (#21): what a device offers its members by name, as
//! announced in its advert, and the names devices go by in `*.localhost`
//! URLs.
//!
//! A service is a TCP port on the device's own loopback. Members reach it
//! through the forward protocol by port number; the name is for people
//! (and for browser URLs, `http://<service>.<device>.localhost:7080`).
//! Whether a member may connect is still the services access group's
//! decision on the device.

use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// At most this many services in an advert; more are not announced.
pub const MAX_SERVICES: usize = 32;

/// The saved services' file in the device directory.
pub const FILE: &str = "services.json";

/// The longest DNS label, so the longest service name or URL label.
pub const MAX_LABEL: usize = 63;

/// How a service is used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ServiceKind {
    /// HTTP: members get a browser URL for it.
    #[default]
    Web,
    /// Anything else a browser cannot use (SSH, a database): members
    /// forward a local port to it.
    Tcp,
}

impl ServiceKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Web => "web",
            Self::Tcp => "tcp",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "web" => Some(Self::Web),
            "tcp" => Some(Self::Tcp),
            _ => None,
        }
    }
}

impl fmt::Display for ServiceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One service a device offers.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Service {
    /// A DNS label: lowercase letters, digits and `-`, at most 63, no `-`
    /// at either end. A quick expose is named by its port number.
    pub name: String,
    /// The port on the device's loopback.
    pub port: u16,
    #[serde(default)]
    pub kind: ServiceKind,
}

impl Service {
    /// The advert tag: `["service", name, port, kind]`.
    #[must_use]
    pub fn tag(&self) -> Vec<String> {
        vec!["service".into(), self.name.clone(), self.port.to_string(), self.kind.as_str().into()]
    }

    /// A service from an advert tag; `None` for anything malformed. An
    /// unknown kind is taken as TCP, which never gets a browser URL.
    #[must_use]
    pub fn from_tag(tag: &[String]) -> Option<Self> {
        let [t, name, port, rest @ ..] = tag else { return None };
        if t != "service" || !valid_label(name) {
            return None;
        }
        let port: u16 = port.parse().ok().filter(|p| *p != 0)?;
        let kind = rest.first().map_or(ServiceKind::Web, |k| ServiceKind::parse(k).unwrap_or(ServiceKind::Tcp));
        Some(Self { name: name.clone(), port, kind })
    }
}

/// The services in an advert's tags, in order, without repeated names, at
/// most [`MAX_SERVICES`].
#[must_use]
pub fn from_tags<'a>(tags: impl IntoIterator<Item = &'a Vec<String>>) -> Vec<Service> {
    let mut out: Vec<Service> = Vec::new();
    for t in tags {
        if let Some(s) = Service::from_tag(t) {
            if out.len() < MAX_SERVICES && !out.iter().any(|o| o.name == s.name) {
                out.push(s);
            }
        }
    }
    out
}

/// A DNS label as noscat uses one: 1 to 63 of `a-z`, `0-9` and `-`, no `-`
/// first or last.
#[must_use]
pub fn valid_label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_LABEL
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !s.starts_with('-')
        && !s.ends_with('-')
}

/// Why a saved service's name is refused, if it is.
///
/// # Errors
/// A message for people when `name` cannot name a saved service: not a
/// DNS label, or all digits (those name quick exposes, by port).
pub fn check_name(name: &str) -> Result<(), String> {
    if !valid_label(name) {
        return Err(format!(
            "bad service name {name:?}: use lowercase letters, digits and '-' (at most {MAX_LABEL}, not starting or ending with '-')"
        ));
    }
    if name.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("bad service name {name:?}: needs a letter (a number names a quick expose of that port)"));
    }
    Ok(())
}

/// A device name as a URL label: lowercased, every run of anything but an
/// ASCII letter or digit turned into one `-`, trimmed of `-`, at most 63
/// characters ("Pixel 9a" is `pixel-9a`). `None` when nothing is left
/// (a name of only symbols or non-Latin letters): such a device goes by
/// its npub.
#[must_use]
pub fn url_label(name: &str) -> Option<String> {
    let mut out = String::new();
    let mut dash = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            if dash && !out.is_empty() {
                out.push('-');
            }
            dash = false;
            out.push(c.to_ascii_lowercase());
        } else {
            dash = true;
        }
    }
    if out.len() > MAX_LABEL {
        out.truncate(MAX_LABEL);
        while out.ends_with('-') {
            out.pop();
        }
    }
    (!out.is_empty()).then_some(out)
}

/// The saved services in `dir` (none when the file is missing or bad; a
/// bad file is logged, not fatal). Sealed like the device's other state
/// when a storage key is set.
#[must_use]
pub fn load(dir: &Path) -> Vec<Service> {
    let path = dir.join(FILE);
    let bytes = match crate::fsutil::read_secret(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            tracing::warn!(path = %path.display(), "ignoring unreadable services file: {e}");
            return Vec::new();
        }
    };
    match serde_json::from_slice::<Vec<Service>>(&bytes) {
        Ok(v) => v.into_iter().filter(|s| check_name(&s.name).is_ok() && s.port != 0).collect(),
        Err(e) => {
            tracing::warn!(path = %path.display(), "ignoring unreadable services file: {e}");
            Vec::new()
        }
    }
}

/// Save `services` in `dir`.
///
/// # Errors
/// When the file cannot be written.
pub fn save(dir: &Path, services: &[Service]) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(services).map_err(std::io::Error::other)?;
    crate::fsutil::write_secret(&dir.join(FILE), &json)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(name: &str, port: u16, kind: ServiceKind) -> Service {
        Service { name: name.into(), port, kind }
    }

    #[test]
    fn tags_round_trip_and_bad_ones_are_dropped() {
        let a = s("grafana", 3000, ServiceKind::Web);
        let b = s("ssh", 22, ServiceKind::Tcp);
        let tags = vec![
            a.tag(),
            b.tag(),
            vec!["service".into(), "grafana".into(), "1".into()],
            vec!["service".into(), "Bad Name".into(), "80".into()],
            vec!["service".into(), "zero".into(), "0".into()],
            vec!["service".into(), "later".into(), "81".into(), "quic".into()],
            vec!["name".into(), "x".into()],
        ];
        assert_eq!(from_tags(&tags), vec![a, b, s("later", 81, ServiceKind::Tcp)]);
    }

    #[test]
    fn names_and_labels() {
        assert!(check_name("grafana").is_ok());
        assert!(check_name("my-app2").is_ok());
        assert!(check_name("3000").is_err());
        assert!(check_name("-x").is_err());
        assert!(check_name("Upper").is_err());
        assert!(check_name(&"a".repeat(64)).is_err());
        assert_eq!(url_label("Pixel 9a").as_deref(), Some("pixel-9a"));
        assert_eq!(url_label("Noscat VPS").as_deref(), Some("noscat-vps"));
        assert_eq!(url_label("  Martin's   Laptop!! ").as_deref(), Some("martin-s-laptop"));
        assert_eq!(url_label("ラップトップ"), None);
        assert_eq!(url_label(&format!("{}-x", "a".repeat(62))).as_deref(), Some("a".repeat(62).as_str()));
    }

    #[test]
    fn saved_services_survive_a_reload() {
        let dir = std::env::temp_dir().join(format!("noscat-services-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let v = vec![s("grafana", 3000, ServiceKind::Web), s("db", 5432, ServiceKind::Tcp)];
        save(&dir, &v).unwrap();
        assert_eq!(load(&dir), v);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bad_file_loads_as_nothing_and_bad_entries_are_dropped() {
        let dir = std::env::temp_dir().join(format!("noscat-services-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(load(&dir).is_empty(), "a missing file is no services");
        std::fs::write(dir.join(FILE), b"not json").unwrap();
        assert!(load(&dir).is_empty(), "a bad file is no services");
        std::fs::write(
            dir.join(FILE),
            br#"[{"name":"ok","port":80,"kind":"web"},{"name":"Bad Name","port":81,"kind":"web"},{"name":"zero","port":0,"kind":"tcp"}]"#,
        )
        .unwrap();
        assert_eq!(load(&dir), vec![s("ok", 80, ServiceKind::Web)]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
