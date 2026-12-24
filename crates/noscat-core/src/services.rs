//! Named services (#21): what a device offers its members by name, as
//! announced in its advert, and the names devices go by in `*.localhost`
//! URLs.
//!
//! A service is a TCP port on the device's own loopback, or (0.10.0) one
//! address and port on its LAN that the device reaches for its members.
//! Members open it by name (or, from older devices, a loopback one by port
//! number); the name is also the browser URL's label,
//! `http://<service>.<device>.localhost:7080`. Whether a member may connect
//! is the device's access rules' decision: the services group, then the
//! service's own rule.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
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
    /// The port: on the device's loopback, or on [`Service::host`]. In
    /// another member's LAN service it is 0: its advert names no port,
    /// and it is opened by name only.
    pub port: u16,
    #[serde(default)]
    pub kind: ServiceKind,
    /// A LAN device's address that this device connects to for its
    /// members (0.10.0); `None` for a service on this device. Set only on
    /// this device's own services: the advert never carries it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<IpAddr>,
}

impl Service {
    /// A service on this device's loopback.
    #[must_use]
    pub fn local(name: impl Into<String>, port: u16, kind: ServiceKind) -> Self {
        Self {
            name: name.into(),
            port,
            kind,
            host: None,
        }
    }

    /// A service another member offers from its LAN: no port, opened by
    /// name only.
    #[must_use]
    pub fn on_lan(&self) -> bool {
        self.host.is_some() || self.port == 0
    }

    /// The advert tag: `["service", name, port, kind]`, or for a LAN
    /// service `["lan-service", name, kind]`, without its address or port,
    /// so an older member (which reaches services by port) ignores it
    /// rather than open another service on the same port.
    #[must_use]
    pub fn tag(&self) -> Vec<String> {
        match self.host {
            Some(_) => vec![
                "lan-service".into(),
                self.name.clone(),
                self.kind.as_str().into(),
            ],
            None => vec![
                "service".into(),
                self.name.clone(),
                self.port.to_string(),
                self.kind.as_str().into(),
            ],
        }
    }

    /// A service from an advert tag; `None` for anything malformed. An
    /// unknown kind is taken as TCP, which never gets a browser URL. A
    /// LAN service comes with port 0 and no host.
    #[must_use]
    pub fn from_tag(tag: &[String]) -> Option<Self> {
        let kind_of = |k: Option<&String>| {
            k.map_or(ServiceKind::Web, |k| {
                ServiceKind::parse(k).unwrap_or(ServiceKind::Tcp)
            })
        };
        match tag {
            [t, name, port, rest @ ..] if t == "service" && valid_label(name) => {
                let port: u16 = port.parse().ok().filter(|p| *p != 0)?;
                Some(Self::local(name.clone(), port, kind_of(rest.first())))
            }
            [t, name, rest @ ..] if t == "lan-service" && valid_label(name) => {
                Some(Self::local(name.clone(), 0, kind_of(rest.first())))
            }
            _ => None,
        }
    }
}

/// Why `ip` cannot be a LAN service's address, if it cannot: only a
/// private address on the device's network will do (`10/8`, `172.16/12`,
/// `192.168/16`, `169.254/16`, IPv6 `fc00::/7`), so members cannot use the
/// device to reach the internet, or the device itself, through one. Never
/// the cloud metadata address (`169.254.169.254`, `fd00:ec2::254`), which
/// hands out a server's credentials.
///
/// # Errors
/// A message for people.
pub fn check_lan_host(ip: IpAddr) -> Result<(), String> {
    let ip = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 @ IpAddr::V4(_) => v4,
    };
    if ip.is_loopback() {
        return Err(format!("{ip} is this device: give the port alone"));
    }
    let lan = match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        // Unique local addresses. A link-local IPv6 address needs its
        // interface, which one address cannot say.
        IpAddr::V6(v6) => (v6.segments()[0] & 0xfe00) == 0xfc00,
    };
    let metadata = ip == IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))
        || ip == IpAddr::V6(Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254));
    if metadata {
        return Err(format!(
            "{ip} is the cloud's metadata service, never a LAN service"
        ));
    }
    if !lan || ip == IpAddr::V4(Ipv4Addr::UNSPECIFIED) || ip == IpAddr::V6(Ipv6Addr::UNSPECIFIED) {
        return Err(format!(
            "{ip} is not a private address on this network (10.x, 172.16 to 172.31, 192.168.x, 169.254.x or IPv6 fc00::/7)"
        ));
    }
    Ok(())
}

/// The services in an advert's tags, in order, without repeated names, at
/// most [`MAX_SERVICES`].
#[must_use]
pub fn from_tags<'a>(tags: impl IntoIterator<Item = &'a Vec<String>>) -> Vec<Service> {
    let mut out: Vec<Service> = Vec::new();
    for t in tags {
        if let Some(s) = Service::from_tag(t)
            && out.len() < MAX_SERVICES
            && !out.iter().any(|o| o.name == s.name)
        {
            out.push(s);
        }
    }
    out
}

/// The most bytes a list of services takes ([`encode_list`]).
pub const MAX_LIST: usize = 1 + MAX_SERVICES * (1 + MAX_LABEL + 3);

/// Services told to one member (Services, tag 9): `[u8 count]`, then for
/// each `[u8 name_len][name][u8 kind][u16 port]`, port 0 for a LAN
/// service. At most [`MAX_SERVICES`].
#[must_use]
pub fn encode_list(services: &[Service]) -> Vec<u8> {
    let n = services.len().min(MAX_SERVICES);
    let mut b = vec![u8::try_from(n).unwrap_or(0)];
    for s in &services[..n] {
        b.push(u8::try_from(s.name.len()).unwrap_or(0));
        b.extend_from_slice(s.name.as_bytes());
        b.push(match s.kind {
            ServiceKind::Web => 0,
            ServiceKind::Tcp => 1,
        });
        let port = if s.host.is_some() { 0 } else { s.port };
        b.extend_from_slice(&port.to_be_bytes());
    }
    b
}

/// The services in what [`encode_list`] made, without malformed or repeated
/// names; an unknown kind is TCP. `None` when it is cut short.
#[must_use]
pub fn decode_list(b: &[u8]) -> Option<Vec<Service>> {
    let (count, mut rest) = b.split_first()?;
    let mut out: Vec<Service> = Vec::new();
    for _ in 0..*count {
        let (len, after) = rest.split_first()?;
        let (name, after) = after.split_at_checked(usize::from(*len))?;
        let ([kind, high, low], after) = after.split_first_chunk::<3>()?;
        rest = after;
        let name = std::str::from_utf8(name).unwrap_or_default();
        if valid_label(name) && out.len() < MAX_SERVICES && !out.iter().any(|s| s.name == name) {
            let kind = match kind {
                0 => ServiceKind::Web,
                _ => ServiceKind::Tcp,
            };
            out.push(Service::local(
                name,
                u16::from_be_bytes([*high, *low]),
                kind,
            ));
        }
    }
    Some(out)
}

/// A DNS label as noscat uses one: 1 to 63 of `a-z`, `0-9` and `-`, no `-`
/// first or last.
#[must_use]
pub fn valid_label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_LABEL
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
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
        return Err(format!(
            "bad service name {name:?}: needs a letter (a number names a quick expose of that port)"
        ));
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
    match crate::fsutil::read_json::<Vec<Service>>(&path) {
        Ok(None) => Vec::new(),
        Ok(Some(v)) => v
            .into_iter()
            .filter(|s: &Service| {
                check_name(&s.name).is_ok()
                    && s.port != 0
                    && s.host.is_none_or(|h| check_lan_host(h).is_ok())
            })
            .collect(),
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
        Service::local(name, port, kind)
    }

    #[test]
    fn a_list_for_one_member_round_trips() {
        let lan = Service {
            host: Some("192.168.1.9".parse().unwrap()),
            ..s("printer", 631, ServiceKind::Tcp)
        };
        let b = encode_list(&[s("wiki", 8080, ServiceKind::Web), lan]);
        assert_eq!(
            decode_list(&b).unwrap(),
            [
                s("wiki", 8080, ServiceKind::Web),
                s("printer", 0, ServiceKind::Tcp)
            ],
            "a LAN service's address and port stay here"
        );
        assert_eq!(decode_list(&encode_list(&[])).unwrap(), []);
        for cut in 0..b.len() {
            assert!(decode_list(&b[..cut]).is_none(), "cut at {cut}");
        }
        // A bad name and a repeated one are left out; a new kind is TCP.
        let odd = [
            &[3u8, 2][..],
            b"A!",
            &[0, 0, 1, 1],
            b"a",
            &[7, 0, 2, 1],
            b"a",
            &[0, 0, 3],
        ]
        .concat();
        assert_eq!(decode_list(&odd).unwrap(), [s("a", 2, ServiceKind::Tcp)]);
        let many: Vec<Service> = (0..40)
            .map(|i| s(&format!("{i}{}", "x".repeat(61)), 1, ServiceKind::Web))
            .collect();
        let b = encode_list(&many);
        assert!(b.len() <= MAX_LIST);
        assert_eq!(decode_list(&b).unwrap().len(), MAX_SERVICES);
    }

    #[test]
    fn a_lan_service_is_advertised_without_its_address_or_port() {
        let printer = Service {
            host: Some("192.168.1.50".parse().unwrap()),
            ..s("printer", 80, ServiceKind::Web)
        };
        assert_eq!(printer.tag(), vec!["lan-service", "printer", "web"]);
        let seen = from_tags(&[
            printer.tag(),
            vec!["lan-service".into(), "nas".into(), "tcp".into()],
        ]);
        assert_eq!(
            seen,
            vec![
                s("printer", 0, ServiceKind::Web),
                s("nas", 0, ServiceKind::Tcp)
            ]
        );
        assert!(seen.iter().all(Service::on_lan));
        assert!(!s("grafana", 3000, ServiceKind::Web).on_lan());
    }

    #[test]
    fn only_private_addresses_can_be_lan_services() {
        for ok in [
            "192.168.1.50",
            "10.0.0.2",
            "172.16.4.4",
            "172.31.255.1",
            "169.254.1.1",
            "fd12:3456::1",
            "::ffff:192.168.0.9",
        ] {
            assert!(check_lan_host(ok.parse().unwrap()).is_ok(), "{ok}");
        }
        for bad in [
            "127.0.0.1",
            "::1",
            "8.8.8.8",
            "172.32.0.1",
            "0.0.0.0",
            "::",
            "2001:db8::1",
            "fe80::1",
            "100.64.0.1",
            "::ffff:8.8.8.8",
            "169.254.169.254",
            "::ffff:169.254.169.254",
            "fd00:ec2::254",
        ] {
            assert!(check_lan_host(bad.parse().unwrap()).is_err(), "{bad}");
        }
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
        assert_eq!(
            from_tags(&tags),
            vec![a, b, s("later", 81, ServiceKind::Tcp)]
        );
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
        assert_eq!(
            url_label("  Martin's   Laptop!! ").as_deref(),
            Some("martin-s-laptop")
        );
        assert_eq!(url_label("ラップトップ"), None);
        assert_eq!(
            url_label(&format!("{}-x", "a".repeat(62))).as_deref(),
            Some("a".repeat(62).as_str())
        );
    }

    #[test]
    fn saved_services_survive_a_reload() {
        let dir = std::env::temp_dir().join(format!("noscat-services-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let v = vec![
            s("grafana", 3000, ServiceKind::Web),
            s("db", 5432, ServiceKind::Tcp),
        ];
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
            br#"[{"name":"ok","port":80,"kind":"web"},{"name":"Bad Name","port":81,"kind":"web"},{"name":"zero","port":0,"kind":"tcp"},
                 {"name":"lan","port":80,"kind":"web","host":"192.168.1.5"},{"name":"out","port":80,"kind":"web","host":"8.8.8.8"}]"#,
        )
        .unwrap();
        let lan = Service {
            host: Some("192.168.1.5".parse().unwrap()),
            ..s("lan", 80, ServiceKind::Web)
        };
        assert_eq!(load(&dir), vec![s("ok", 80, ServiceKind::Web), lan]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
