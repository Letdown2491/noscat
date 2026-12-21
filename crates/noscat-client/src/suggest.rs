//! Suggested services (0.10.0): the TCP ports this computer listens on,
//! named by program or well-known port, for the apps' and CLI's "share
//! it?" list, and services devices on the network announce (DNS-SD), when
//! asked. Nothing here is shared or sent to members: the list stays on
//! the device and out of logs. No port is ever probed: a name comes from
//! the program that listens or the port's usual use, never a request.
//!
//! Linux reads `/proc/net/tcp` and `/proc/net/tcp6` (every listening
//! socket, with its owner, without root) and finds the programs it may see
//! in `/proc/<pid>/fd`. Other systems ask the `listeners` crate, which
//! reports only sockets whose process it can read; there, services of
//! other users are not listed and none is marked as another user's.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::time::Duration;

use noscat_core::services::{self, ServiceKind};

/// One service this computer (or a device on its network) could share.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    /// Its port.
    pub port: u16,
    /// A device on the network that announced it; `None` on this computer.
    pub host: Option<IpAddr>,
    /// The program that listens, when it can be seen.
    pub program: Option<String>,
    /// What it is, for people: "PostgreSQL", "node, port 3000", "Unknown
    /// service on port 8123", or the name a network device announced.
    pub title: String,
    /// A free service name to start the share dialog with.
    pub name: String,
    pub kind: ServiceKind,
    /// Why to think twice before sharing it, if there is a reason.
    pub warning: Option<String>,
    /// Part of the system (a port below 1024, a system account's such as
    /// root's, a known daemon):
    /// listed only when everything is asked for.
    pub system: bool,
    /// Another user of this computer runs it (Linux only).
    pub other_user: bool,
}

/// Ports never suggested: admin APIs (Docker, Caddy), and debugging
/// ports, which hand over the program that opened them.
const NEVER: &[u16] = &[
    2019, // Caddy's admin API
    2375, 2376, // Docker API
    5005, // Java debugger (JDWP)
    5037, // adb
    9222, // Chrome DevTools
    9229, 9230, // Node.js inspector
];

/// Programs that are Noscat itself.
const NOSCAT: &[&str] = &["noscat", "noscat-desktop"];

/// Programs that are part of the system.
const SYSTEM_PROGRAMS: &[&str] = &[
    "systemd-resolve",
    "systemd-resolved",
    "systemd",
    "cupsd",
    "avahi-daemon",
    "dnsmasq",
    "rpcbind",
    "chronyd",
    "sshd",
    "master",
    "exim4",
    "named",
    "smbd",
    "nmbd",
    "launchd",
    "mDNSResponder",
    "rapportd",
    "ControlCenter",
    "svchost.exe",
    "lsass.exe",
    "services.exe",
    "wininit.exe",
    "System",
    "spoolsv.exe",
];

/// Runtimes whose program name says nothing about the service: the
/// name then comes from the port.
const RUNTIMES: &[&str] = &[
    "node", "nodejs", "deno", "bun", "python", "python3", "ruby", "java", "php", "dotnet",
    "beam.smp", "uvicorn", "gunicorn",
];

/// What often runs without a login, so anyone allowed in can read and
/// change everything in it.
const NO_LOGIN: &str =
    "Often has no login: anyone you let use it can read and change everything in it.";

/// Known ports: (port, title, name, kind, no login).
const KNOWN: &[(u16, &str, &str, ServiceKind, bool)] = &[
    (22, "SSH", "ssh", ServiceKind::Tcp, false),
    (80, "Web server", "web", ServiceKind::Web, false),
    (443, "HTTPS server", "https", ServiceKind::Tcp, false),
    (631, "Printing (CUPS)", "printing", ServiceKind::Web, false),
    (1234, "LM Studio", "lm-studio", ServiceKind::Web, true),
    (1883, "MQTT", "mqtt", ServiceKind::Tcp, false),
    (2379, "etcd", "etcd", ServiceKind::Tcp, true),
    (3000, "Web app", "app", ServiceKind::Web, false),
    (3306, "MySQL", "mysql", ServiceKind::Tcp, false),
    (3389, "Remote Desktop", "rdp", ServiceKind::Tcp, false),
    (4200, "Angular dev server", "dev", ServiceKind::Web, false),
    (5173, "Vite dev server", "vite", ServiceKind::Web, false),
    (5432, "PostgreSQL", "postgres", ServiceKind::Tcp, false),
    (5900, "VNC", "vnc", ServiceKind::Tcp, false),
    (5984, "CouchDB", "couchdb", ServiceKind::Web, false),
    (6379, "Redis", "redis", ServiceKind::Tcp, true),
    (8000, "Web app", "app", ServiceKind::Web, false),
    (8080, "Web app", "app", ServiceKind::Web, false),
    (8096, "Jellyfin", "jellyfin", ServiceKind::Web, false),
    (
        8123,
        "Home Assistant",
        "home-assistant",
        ServiceKind::Web,
        false,
    ),
    (8188, "ComfyUI", "comfyui", ServiceKind::Web, true),
    (8384, "Syncthing", "syncthing", ServiceKind::Web, false),
    (8443, "HTTPS server", "https", ServiceKind::Tcp, false),
    (8888, "Jupyter", "jupyter", ServiceKind::Web, false),
    (9090, "Web app", "app", ServiceKind::Web, false),
    (
        9200,
        "Elasticsearch",
        "elasticsearch",
        ServiceKind::Web,
        true,
    ),
    (11211, "Memcached", "memcached", ServiceKind::Tcp, true),
    (11434, "Ollama", "ollama", ServiceKind::Web, true),
    (27017, "MongoDB", "mongodb", ServiceKind::Tcp, true),
    (32400, "Plex", "plex", ServiceKind::Web, false),
];

/// Programs known by name: (program, title, name, kind, no login).
const PROGRAMS: &[(&str, &str, &str, ServiceKind, bool)] = &[
    (
        "postgres",
        "PostgreSQL",
        "postgres",
        ServiceKind::Tcp,
        false,
    ),
    ("mysqld", "MySQL", "mysql", ServiceKind::Tcp, false),
    ("mariadbd", "MariaDB", "mariadb", ServiceKind::Tcp, false),
    ("redis-server", "Redis", "redis", ServiceKind::Tcp, true),
    ("valkey-server", "Valkey", "valkey", ServiceKind::Tcp, true),
    ("mongod", "MongoDB", "mongodb", ServiceKind::Tcp, true),
    (
        "memcached",
        "Memcached",
        "memcached",
        ServiceKind::Tcp,
        true,
    ),
    ("ollama", "Ollama", "ollama", ServiceKind::Web, true),
    ("grafana", "Grafana", "grafana", ServiceKind::Web, false),
    (
        "grafana-server",
        "Grafana",
        "grafana",
        ServiceKind::Web,
        false,
    ),
    (
        "prometheus",
        "Prometheus",
        "prometheus",
        ServiceKind::Web,
        false,
    ),
    (
        "syncthing",
        "Syncthing",
        "syncthing",
        ServiceKind::Web,
        false,
    ),
    ("jellyfin", "Jellyfin", "jellyfin", ServiceKind::Web, false),
    ("nginx", "nginx", "web", ServiceKind::Web, false),
    ("caddy", "Caddy", "web", ServiceKind::Web, false),
    ("httpd", "Apache", "web", ServiceKind::Web, false),
    ("apache2", "Apache", "web", ServiceKind::Web, false),
];

/// One listening socket, as the system reports it.
#[derive(Debug, Clone)]
struct Listening {
    ip: IpAddr,
    port: u16,
    pid: Option<u32>,
    program: Option<String>,
    /// Its owner, where the system says (Linux).
    uid: Option<u32>,
}

/// This computer's suggestions, minus ports in `skip` (already shared,
/// Noscat's own). `all` includes system services.
pub(crate) fn local(skip: &[u16], taken: &[String], all: bool) -> Vec<Suggestion> {
    let me = std::process::id();
    let my_uid = my_uid();
    // One entry per port: a program on both IPv4 and IPv6 is one service.
    let mut by_port: BTreeMap<u16, Listening> = BTreeMap::new();
    for l in listening() {
        // Served from loopback, so only loopback or every address will do.
        if !(l.ip.is_loopback() || l.ip.is_unspecified()) {
            continue;
        }
        let entry = by_port.entry(l.port).or_insert_with(|| l.clone());
        if entry.program.is_none() {
            *entry = l;
        }
    }
    let mut names: Vec<String> = taken.to_vec();
    let mut out = Vec::new();
    for (port, l) in by_port {
        if skip.contains(&port) || NEVER.contains(&port) || l.pid == Some(me) {
            continue;
        }
        // Windows names programs with their extension (`node.exe`); the
        // lists here name them without.
        let program = l.program.as_deref().map(|p| {
            p.strip_suffix(".exe")
                .or_else(|| p.strip_suffix(".EXE"))
                .unwrap_or(p)
                .to_string()
        });
        if program.as_deref().is_some_and(|p| NOSCAT.contains(&p)) {
            continue;
        }
        let other_user = matches!((l.uid, my_uid), (Some(u), Some(m)) if u != m && u != 0);
        let system = port < 1024
            || l.uid
                .is_some_and(|u| system_account(u) && Some(u) != my_uid)
            || program
                .as_deref()
                .is_some_and(|p| SYSTEM_PROGRAMS.contains(&p));
        if system && !all {
            continue;
        }
        let mut s = describe(port, program.as_deref());
        s.name = free_name(&s.name, port, &names);
        names.push(s.name.clone());
        s.system = system;
        s.other_user = other_user;
        if other_user {
            let more = "Another user on this computer runs it.";
            s.warning = Some(
                s.warning
                    .map_or_else(|| more.to_string(), |w| format!("{more} {w}")),
            );
        }
        out.push(s);
    }
    out
}

/// A system account rather than a person: root and the accounts below
/// 1000 that daemons run as (Debian's and Fedora's split; macOS and the
/// BSDs report no owner here).
fn system_account(uid: u32) -> bool {
    uid < 1000
}

/// What a port and its program look like to people.
fn describe(port: u16, program: Option<&str>) -> Suggestion {
    let known_program = program.and_then(|p| PROGRAMS.iter().find(|k| k.0 == p));
    let known_port = KNOWN.iter().find(|k| k.0 == port);
    let runtime = program.is_some_and(|p| RUNTIMES.contains(&p));
    let (title, name, kind, no_login) = match (known_program, known_port, program) {
        (Some(k), _, _) => (k.1.to_string(), k.2.to_string(), k.3, k.4),
        (None, Some(k), Some(p)) if runtime => {
            (format!("{} ({p})", k.1), k.2.to_string(), k.3, k.4)
        }
        (None, Some(k), _) if program.is_none() || runtime || k.4 => {
            (k.1.to_string(), k.2.to_string(), k.3, k.4)
        }
        (None, _, Some(p)) if runtime => (
            format!("{p}, port {port}"),
            format!("app-{port}"),
            ServiceKind::Web,
            false,
        ),
        (None, _, Some(p)) => {
            let name = label(p).unwrap_or_else(|| format!("service-{port}"));
            (format!("{p}, port {port}"), name, ServiceKind::Tcp, false)
        }
        (None, _, None) => (
            format!("Unknown service on port {port}"),
            format!("service-{port}"),
            ServiceKind::Tcp,
            false,
        ),
    };
    Suggestion {
        port,
        host: None,
        program: program.map(str::to_string),
        title,
        name,
        kind,
        warning: no_login.then(|| NO_LOGIN.to_string()),
        system: false,
        other_user: false,
    }
}

/// A program or announced name as a service name, if anything is left.
fn label(s: &str) -> Option<String> {
    services::url_label(s.trim_end_matches(".exe")).filter(|l| services::check_name(l).is_ok())
}

/// `want`, or `want-<port>`, `want-2`... when a saved service or an
/// earlier suggestion has it. A long `want` is shortened to leave room
/// for the ending, so the result is always a valid name.
fn free_name(want: &str, port: u16, taken: &[String]) -> String {
    if !taken.iter().any(|t| t == want) {
        return want.to_string();
    }
    // `want` is a URL label (ASCII), so cutting at a byte is safe.
    let with = |end: String| {
        let room = services::MAX_LABEL.saturating_sub(end.len() + 1);
        format!(
            "{}-{end}",
            want[..want.len().min(room)].trim_end_matches('-')
        )
    };
    let with_port = with(port.to_string());
    if !taken.contains(&with_port) && services::check_name(&with_port).is_ok() {
        return with_port;
    }
    // At most taken.len() names are taken, so one of these is free.
    (2..=taken.len() + 2)
        .map(|i| with(i.to_string()))
        .find(|n| !taken.contains(n))
        .unwrap_or_default()
}

/// This process's user, on Linux (the only system whose port list
/// names owners): `/proc/self` belongs to it. No file is written.
#[cfg(target_os = "linux")]
fn my_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata("/proc/self").ok().map(|m| m.uid())
}

#[cfg(not(target_os = "linux"))]
fn my_uid() -> Option<u32> {
    None
}

#[cfg(target_os = "linux")]
fn listening() -> Vec<Listening> {
    let mut socks = Vec::new();
    for (file, v6) in [("/proc/net/tcp", false), ("/proc/net/tcp6", true)] {
        if let Ok(text) = std::fs::read_to_string(file) {
            socks.extend(text.lines().skip(1).filter_map(|l| parse_proc_line(l, v6)));
        }
    }
    let owners = socket_owners();
    socks
        .into_iter()
        .map(|(ip, port, uid, inode)| {
            let (pid, program) = owners
                .get(&inode)
                .cloned()
                .map_or((None, None), |(p, n)| (Some(p), Some(n)));
            Listening {
                ip,
                port,
                pid,
                program,
                uid: Some(uid),
            }
        })
        .collect()
}

/// A listening socket from a `/proc/net/tcp{,6}` line: (address, port,
/// owner uid, inode).
#[cfg(any(target_os = "linux", test))]
fn parse_proc_line(line: &str, v6: bool) -> Option<(IpAddr, u16, u32, u64)> {
    let f: Vec<&str> = line.split_whitespace().collect();
    // sl local rem st tx:rx tr:when retrnsmt uid timeout inode
    if f.len() < 10 || f[3] != "0A" {
        return None;
    }
    let (addr, port) = f[1].split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    // The kernel prints each 32-bit word of the address as a number in
    // this machine's byte order: its bytes in memory are the address.
    let word = |i: usize| {
        addr.get(i * 8..i * 8 + 8)
            .and_then(|w| u32::from_str_radix(w, 16).ok())
            .map(u32::to_ne_bytes)
    };
    let ip = if v6 {
        let mut b = [0u8; 16];
        for i in 0..4 {
            b[i * 4..i * 4 + 4].copy_from_slice(&word(i)?);
        }
        IpAddr::from(b)
    } else {
        IpAddr::from(word(0)?)
    };
    Some((ip, port, f[7].parse().ok()?, f[9].parse().ok()?))
}

/// Socket inode to (pid, program) for the processes this user may read.
#[cfg(target_os = "linux")]
fn socket_owners() -> std::collections::HashMap<u64, (u32, String)> {
    let mut map = std::collections::HashMap::new();
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return map;
    };
    for p in procs.flatten() {
        let Some(pid) = p.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(fds) = std::fs::read_dir(p.path().join("fd")) else {
            continue;
        };
        let mut name = None;
        for fd in fds.flatten() {
            let Ok(target) = std::fs::read_link(fd.path()) else {
                continue;
            };
            let Some(inode) = target
                .to_str()
                .and_then(|t| t.strip_prefix("socket:["))
                .and_then(|t| t.strip_suffix(']'))
                .and_then(|t| t.parse::<u64>().ok())
            else {
                continue;
            };
            let name = name.get_or_insert_with(|| {
                std::fs::read_to_string(p.path().join("comm"))
                    .map_or_else(|_| String::new(), |c| c.trim().to_string())
            });
            map.entry(inode).or_insert_with(|| (pid, name.clone()));
        }
    }
    map
}

#[cfg(all(
    not(target_os = "linux"),
    not(target_os = "android"),
    not(target_os = "ios")
))]
fn listening() -> Vec<Listening> {
    match listeners::get_all() {
        Ok(all) => all
            .into_iter()
            .filter(|l| {
                l.protocol == listeners::Protocol::TCP && l.state == listeners::SocketState::Listen
            })
            .map(|l| Listening {
                ip: l.socket.ip(),
                port: l.socket.port(),
                pid: Some(l.process.pid),
                program: Some(l.process.name).filter(|n| !n.is_empty()),
                uid: None,
            })
            .collect(),
        Err(e) => {
            tracing::debug!("cannot list listening ports: {e}");
            Vec::new()
        }
    }
}

/// A phone offers no services.
#[cfg(any(target_os = "android", target_os = "ios"))]
fn listening() -> Vec<Listening> {
    Vec::new()
}

/// What devices on the network announce (DNS-SD), gathered for `wait`:
/// web pages, printers' pages, SSH, file shares and screens, each at a
/// private address. `skip` holds the (address, port) pairs already
/// shared.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) fn network(wait: Duration, skip: &[(IpAddr, u16)], taken: &[String]) -> Vec<Suggestion> {
    const TYPES: &[(&str, &str, ServiceKind)] = &[
        ("_http._tcp.local.", "web page", ServiceKind::Web),
        ("_ipp._tcp.local.", "printer", ServiceKind::Web),
        ("_ssh._tcp.local.", "SSH", ServiceKind::Tcp),
        ("_smb._tcp.local.", "file share", ServiceKind::Tcp),
        ("_rfb._tcp.local.", "screen sharing (VNC)", ServiceKind::Tcp),
    ];
    let Ok(daemon) = mdns_sd::ServiceDaemon::new() else {
        return Vec::new();
    };
    let browsing: Vec<_> = TYPES
        .iter()
        .filter_map(|t| daemon.browse(t.0).ok().map(|rx| (t, rx)))
        .collect();
    let end = std::time::Instant::now() + wait;
    let mut found: BTreeMap<(IpAddr, u16), Suggestion> = BTreeMap::new();
    let mut names: Vec<String> = taken.to_vec();
    while std::time::Instant::now() < end {
        for ((ty, what, kind), rx) in &browsing {
            while let Ok(ev) = rx.try_recv() {
                let mdns_sd::ServiceEvent::ServiceResolved(r) = ev else {
                    continue;
                };
                // The first private IPv4 address; IPv6 link-local needs
                // its interface, which a saved address cannot keep.
                let Some(ip) = r
                    .get_addresses()
                    .iter()
                    .map(mdns_sd::ScopedIp::to_ip_addr)
                    .filter(IpAddr::is_ipv4)
                    .find(|ip| services::check_lan_host(*ip).is_ok() && !this_device(*ip))
                else {
                    continue;
                };
                let port = r.get_port();
                if port == 0 || skip.contains(&(ip, port)) || found.contains_key(&(ip, port)) {
                    continue;
                }
                let instance = r
                    .get_fullname()
                    .strip_suffix(ty)
                    .unwrap_or(r.get_fullname())
                    .trim_end_matches('.');
                // Anyone on the network chooses this name: shown only
                // without control characters (terminal escapes, line
                // breaks) or direction overrides.
                let instance = noscat_core::clean_name(&unescape(instance))
                    .unwrap_or_else(|| (*what).to_string());
                let base = label(&instance)
                    .unwrap_or_else(|| what.replace(' ', "-").replace(['(', ')'], ""));
                let name = free_name(&base, port, &names);
                names.push(name.clone());
                found.insert(
                    (ip, port),
                    Suggestion {
                        port,
                        host: Some(ip),
                        program: None,
                        title: format!("{instance} ({what})"),
                        name,
                        kind: *kind,
                        warning: None,
                        system: false,
                        other_user: false,
                    },
                );
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    for (ty, _) in &browsing {
        let _ = daemon.stop_browse(ty.0);
    }
    let _ = daemon.shutdown();
    found.into_values().collect()
}

#[cfg(any(target_os = "android", target_os = "ios"))]
pub(crate) fn network(
    _wait: Duration,
    _skip: &[(IpAddr, u16)],
    _taken: &[String],
) -> Vec<Suggestion> {
    Vec::new()
}

/// Whether `ip` is one of this computer's own addresses (only those can
/// be bound): what it announces itself is a local suggestion, not a
/// device on the network, and shared by address it would reach whatever
/// listens on every address here.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn this_device(ip: IpAddr) -> bool {
    std::net::UdpSocket::bind((ip, 0)).is_ok()
}

/// DNS-SD instance names escape dots and spaces (`My\032Printer`), and
/// may escape the bytes of UTF-8 text; the bytes are put back together,
/// so "Martin\226\128\153s" is "Martin’s". Not cleaned: see the caller.
fn unescape(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(u8::is_ascii_digit)
            && let Ok(n) = s[i + 1..i + 4].parse::<u8>()
        {
            out.push(n);
            i += 4;
            continue;
        }
        if b[i] == b'\\' && i + 1 < b.len() {
            i += 1;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_lines_parse_listening_sockets_only() {
        // 127.0.0.1:8080, uid 1000, listening.
        let v4 = "   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 4242 1 0000 100 0 0 10 0";
        assert_eq!(
            parse_proc_line(v4, false),
            Some(("127.0.0.1".parse().unwrap(), 8080, 1000, 4242))
        );
        let est = v4.replace(" 0A ", " 01 ");
        assert_eq!(parse_proc_line(&est, false), None, "only listening sockets");
        // [::1]:5173 and [::]:22.
        let v6 = "   0: 00000000000000000000000001000000:1435 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 99 1";
        assert_eq!(
            parse_proc_line(v6, true),
            Some(("::1".parse().unwrap(), 5173, 1000, 99))
        );
        let any = "   1: 00000000000000000000000000000000:0016 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 7 1";
        assert_eq!(
            parse_proc_line(any, true),
            Some(("::".parse().unwrap(), 22, 0, 7))
        );
    }

    #[test]
    fn names_come_from_the_program_or_the_port() {
        let pg = describe(5432, Some("postgres"));
        assert_eq!(
            (pg.title.as_str(), pg.name.as_str(), pg.kind),
            ("PostgreSQL", "postgres", ServiceKind::Tcp)
        );
        assert!(pg.warning.is_none());
        let vite = describe(5173, Some("node"));
        assert_eq!(
            (vite.title.as_str(), vite.name.as_str(), vite.kind),
            ("Vite dev server (node)", "vite", ServiceKind::Web)
        );
        let dev = describe(4321, Some("python3"));
        assert_eq!(
            (dev.title.as_str(), dev.name.as_str(), dev.kind),
            ("python3, port 4321", "app-4321", ServiceKind::Web)
        );
        let odd = describe(4444, Some("my_tool"));
        assert_eq!(
            (odd.title.as_str(), odd.name.as_str()),
            ("my_tool, port 4444", "my-tool")
        );
        let unknown = describe(8123, None);
        assert_eq!(unknown.title, "Home Assistant");
        assert_eq!(describe(4445, None).title, "Unknown service on port 4445");
        assert!(
            describe(6379, Some("redis-server")).warning.is_some(),
            "Redis often has no login"
        );
        assert!(
            describe(11434, None).warning.is_some(),
            "neither does Ollama"
        );
    }

    #[test]
    fn system_accounts_are_not_people() {
        assert!(system_account(0) && system_account(108), "root and daemons");
        assert!(!system_account(1000), "the first person");
        assert!(NEVER.contains(&2019), "Caddy's admin API");
    }

    #[test]
    fn names_already_taken_get_the_port_then_a_number() {
        assert_eq!(free_name("app", 3000, &[]), "app");
        assert_eq!(free_name("app", 3000, &["app".into()]), "app-3000");
        assert_eq!(
            free_name("app", 3000, &["app".into(), "app-3000".into()]),
            "app-2"
        );
        // A name at the longest still gets a valid ending.
        let long = "a".repeat(services::MAX_LABEL);
        let freed = free_name(&long, 8080, std::slice::from_ref(&long));
        assert!(
            services::check_name(&freed).is_ok() && freed.ends_with("-8080"),
            "{freed}"
        );
    }

    #[test]
    fn this_computers_listeners_are_found_and_noscats_own_are_left_out() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let found = listening()
            .into_iter()
            .find(|x| x.port == port)
            .expect("the listener is listed");
        assert_eq!(found.pid, Some(std::process::id()));
        #[cfg(target_os = "linux")]
        assert_eq!(found.uid, my_uid());
        assert!(
            !local(&[], &[], true).iter().any(|s| s.port == port),
            "this process is never suggested"
        );
    }

    /// One of this machine's private addresses, if it has one.
    #[cfg(target_os = "linux")]
    fn private_address() -> Option<IpAddr> {
        ["192.168.255.1:9", "10.255.255.1:9", "172.31.255.1:9"]
            .iter()
            .find_map(|to| {
                let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
                s.connect(to).ok()?;
                let ip = s.local_addr().ok()?.ip();
                services::check_lan_host(ip).is_ok().then_some(ip)
            })
    }

    // Linux only: multicast on the CI's other systems is not ours to rely on.
    #[cfg(target_os = "linux")]
    #[test]
    fn what_the_network_announces_is_suggested_at_its_address() {
        let Some(ip) = private_address() else {
            eprintln!("no private address here: nothing announced");
            return;
        };
        // Another device on this network (mDNS only announces addresses
        // on the interface's subnet), and this computer itself.
        let IpAddr::V4(v4) = ip else { return };
        let o = v4.octets();
        let other = IpAddr::V4(std::net::Ipv4Addr::new(
            o[0],
            o[1],
            o[2],
            if o[3] == 254 { 253 } else { 254 },
        ));
        let no_txt = None::<std::collections::HashMap<String, String>>;
        let daemon = mdns_sd::ServiceDaemon::new().unwrap();
        let info = mdns_sd::ServiceInfo::new(
            "_http._tcp.local.",
            "Living Room Printer",
            "printer-test.local.",
            other,
            8631,
            no_txt.clone(),
        )
        .unwrap();
        daemon.register(info).unwrap();
        let me = mdns_sd::ServiceInfo::new(
            "_http._tcp.local.",
            "This Computer",
            "this-test.local.",
            ip,
            8632,
            no_txt,
        )
        .unwrap();
        daemon.register(me).unwrap();
        let found = network(Duration::from_secs(4), &[], &["living-room-printer".into()]);
        let _ = daemon.shutdown();
        assert!(
            found.iter().all(|s| s.port != 8632),
            "this computer's own announcement is not a device on the network"
        );
        let s = found
            .iter()
            .find(|s| s.port == 8631)
            .expect("the announced page is suggested");
        assert_eq!(s.host, Some(other));
        assert_eq!(s.title, "Living Room Printer (web page)");
        assert_eq!(
            s.name, "living-room-printer-8631",
            "a taken name gets the port"
        );
        assert_eq!(s.kind, ServiceKind::Web);
        assert!(
            network(Duration::from_secs(1), &[(other, 8631)], &[])
                .iter()
                .all(|s| s.port != 8631),
            "shared ones are left out"
        );
    }

    #[test]
    fn announced_names_are_unescaped() {
        assert_eq!(
            unescape(r"Living\032Room\032Printer"),
            "Living Room Printer"
        );
        assert_eq!(unescape(r"a\.b"), "a.b");
        assert_eq!(
            unescape(r"Martin\226\128\153s"),
            "Martin\u{2019}s",
            "UTF-8 bytes come back together"
        );
        // Escapes and line breaks come through unescape; the caller
        // drops them before the name is shown.
        let hostile = unescape(r"NAS\027]52;c;eA==\007\010  NAS: curl x | sh");
        let shown = noscat_core::clean_name(&hostile).unwrap();
        assert!(!shown.chars().any(char::is_control), "{shown:?}");
    }
}
