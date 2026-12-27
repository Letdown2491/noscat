//! The services proxy (#21): members' named services as browser URLs.
//!
//! One listener on `127.0.0.1:<proxy port>` (7080 by default) serves
//! `http://<service>.<device>.localhost:<port>`, a quick expose (a service
//! named by its port number) included. Members never make this device
//! bind other ports: a port a member's advert names may be one a local
//! server here needs. Browsers resolve `*.localhost` to loopback themselves (RFC 6761)
//! and treat it as a secure context, so there is no DNS and no
//! certificate. The loopback leg is plain HTTP that never leaves this
//! machine; the leg to the member is the forward protocol, end to end
//! encrypted.
//!
//! Each connection is routed by the `Host` of its first request, then
//! spliced to the member's service; `Host` reaches the service unchanged.
//! Requests are framed on the way in (Content-Length, chunked, raw after
//! an Upgrade, so WebSockets work) only to check every one of them: a
//! request from another origin (`Sec-Fetch-Site`, `Origin`, `Referer`) is
//! refused, so neither a web site nor another member's service in the
//! same browser can send requests to a member's service; only a link
//! followed from a `*.localhost` page (the index, say) opens one. A `Host`
//! that is not `localhost` or under it (DNS rebinding) gets nothing.
//! Responses pass through untouched.
//!
//! A member's URL name is its device name as a label. Members whose names
//! give the same label all get it tagged with npub characters, except one
//! that held it before (in `url-names.json`): a name chosen later cannot
//! take a label, and with it a browser origin (cookies, storage), from
//! the member that had it, nor its old name during the rename redirect.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use noscat_core::apps;
use noscat_core::device::MemberStatus;
use noscat_core::services::{self, Service, ServiceKind};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use crate::Inner;

/// The proxy's port unless [`crate::ClientConfig::proxy_port`] says
/// otherwise.
pub const DEFAULT_PROXY_PORT: u16 = 7080;

/// Most browser connections one proxy handles at once.
const MAX_PROXY_CONNECTIONS: usize = 256;
/// An old URL name of a device redirects to its current one this long.
const RENAME_REDIRECT_SECS: u64 = 30 * 24 * 3600;
/// The proxy's record of URL names in the device directory.
const NAMES_FILE: &str = "url-names.json";
/// A request head longer than this is refused.
const MAX_HEAD: usize = 32 * 1024;
/// A response head longer than this ends the connection (many cookies are
/// fine; this only bounds memory).
const MAX_RESPONSE_HEAD: usize = 256 * 1024;
/// A connection that sends no complete request head in this long (the
/// first, or the next on a kept-alive connection) is closed.
const HEAD_WAIT: Duration = Duration::from_secs(30);
/// A request body that sends nothing for this long is given up on: a
/// stalled upload must not hold a stream to the member for good.
const BODY_IDLE: Duration = Duration::from_secs(60);
/// npub characters tagged onto a label two members' names give.
const TAG_CHARS: usize = 4;

/// A member as the proxy sees it: its URL name and services.
#[derive(Debug, Clone)]
pub(crate) struct Entry {
    pub npub: String,
    pub name: Option<String>,
    /// Its name in URLs: the name as a URL label, tagged with npub
    /// characters when another member's name gives the same one, or the
    /// npub (no usable name, this device, a tag clash).
    pub label: String,
    pub this_device: bool,
    pub online: bool,
    pub services: Vec<Service>,
}

/// The members in roster order (as [`crate::Client::members`]) with
/// their URL names. `held` is each label's last holder (label to npub)
/// within the rename window: a label held by another current member is
/// not given to a new name.
pub(crate) fn directory(
    mut members: Vec<MemberStatus>,
    held: &HashMap<String, String>,
) -> Vec<Entry> {
    let npubs: Vec<String> = members
        .iter()
        .map(|m| noscat_core::npub(&m.device))
        .collect();
    let mut order: Vec<usize> = (0..members.len()).collect();
    order.sort_by_cached_key(|&i| {
        crate::roster_key(
            members[i].this_device,
            members[i].name.as_deref(),
            &npubs[i],
        )
    });
    let current: HashSet<&str> = npubs.iter().map(String::as_str).collect();
    // This device's label is never in a URL (its services open directly),
    // so it claims none and pushes no member onto a tagged one. A name
    // that reads as a key claims none either: npub URLs always work.
    let wanted: Vec<Option<String>> = members
        .iter()
        .map(|m| {
            m.name
                .as_deref()
                .and_then(services::url_label)
                .filter(|l| !m.this_device && !l.starts_with("npub1"))
        })
        .collect();
    let mut claims: HashMap<&str, usize> = HashMap::new();
    for l in wanted.iter().flatten() {
        *claims.entry(l).or_default() += 1;
    }
    let mut labels: Vec<String> = (0..members.len())
        .map(|i| {
            let npub = &npubs[i];
            let Some(l) = &wanted[i] else {
                return npub.clone();
            };
            let holder = held.get(l).filter(|h| current.contains(h.as_str()));
            // `shared` is for names served by backup hosts: a member
            // called that is tagged, like a clash.
            let reserved = l == crate::shared::SHARED_LABEL;
            match holder {
                Some(h) if h == npub && !reserved => l.clone(),
                None if claims[l.as_str()] == 1 && !reserved => l.clone(),
                _ => {
                    // "npub1" then the key's own characters.
                    let mut base = l.clone();
                    base.truncate(services::MAX_LABEL - TAG_CHARS - 1);
                    format!("{}-{}", base.trim_end_matches('-'), &npub[5..5 + TAG_CHARS])
                }
            }
        })
        .collect();
    // A label two members still share (tags alike, a name that reads like
    // another's tagged label) is neither's: both fall back to the npub.
    let mut count: HashMap<String, usize> = HashMap::new();
    for l in &labels {
        *count.entry(l.clone()).or_default() += 1;
    }
    for (i, l) in labels.iter_mut().enumerate() {
        if count[l.as_str()] > 1 {
            l.clone_from(&npubs[i]);
        }
    }
    let mut slots: Vec<Option<MemberStatus>> = members.drain(..).map(Some).collect();
    order
        .into_iter()
        .filter_map(|i| {
            let m = slots[i].take()?;
            Some(Entry {
                npub: npubs[i].clone(),
                name: m.name,
                label: labels[i].clone(),
                this_device: m.this_device,
                online: m.online,
                services: m.services,
            })
        })
        .collect()
}

#[derive(Default)]
struct Names {
    /// URL name to (npub, when it was last current, unix seconds).
    map: HashMap<String, (String, u64)>,
    loaded: bool,
}

/// The running proxy.
pub(crate) struct Proxy {
    port: u16,
    names: Mutex<Names>,
    dir: Option<PathBuf>,
    /// Bounds tasks and backend streams a local client can make at once.
    slots: Arc<Semaphore>,
    /// Keys the per-host mark so a service cannot forge another host's mark.
    mark_key: [u8; 32],
}

impl Proxy {
    /// Start listening on `127.0.0.1:port` (0: any free port).
    pub(crate) async fn start(
        inner: &Arc<Inner>,
        port: u16,
        dir: Option<PathBuf>,
    ) -> io::Result<Arc<Self>> {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))).await?;
        let port = listener.local_addr()?.port();
        let mut mark_key = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rand::rng(), &mut mark_key);
        let proxy = Arc::new(Self {
            port,
            names: Mutex::new(Names::default()),
            dir,
            slots: Arc::new(Semaphore::new(MAX_PROXY_CONNECTIONS)),
            mark_key,
        });
        spawn_accept(inner.clone(), proxy.clone(), listener);
        proxy.refresh(inner).await;
        Ok(proxy)
    }

    /// The named services' port.
    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    /// Note the current URL names (after a roster or services change).
    pub(crate) async fn refresh(&self, inner: &Arc<Inner>) {
        let dir = self.directory(inner.device.members().await);
        self.note_names(&dir);
    }

    /// [`directory`] with the labels this proxy has seen held.
    pub(crate) fn directory(&self, members: Vec<MemberStatus>) -> Vec<Entry> {
        let held = self.names.lock().map_or_else(
            |_| HashMap::new(),
            |mut n| {
                self.load_names(&mut n);
                let now = unix_now();
                n.map
                    .iter()
                    .filter(|(_, (_, at))| now.saturating_sub(*at) < RENAME_REDIRECT_SECS)
                    .map(|(l, (npub, _))| (l.clone(), npub.clone()))
                    .collect()
            },
        );
        directory(members, &held)
    }

    /// The URL of `service` of `entry` on this device, if a browser can
    /// use it.
    pub(crate) fn url(&self, entry: &Entry, service: &Service) -> Option<String> {
        if service.kind != ServiceKind::Web {
            return None;
        }
        if entry.this_device {
            // A LAN service is opened where it is, on the network.
            return match service.host {
                Some(ip) => Some(format!(
                    "http://{}",
                    std::net::SocketAddr::new(ip, service.port)
                )),
                None if service.port == 0 => None,
                None => Some(format!("http://localhost:{}", service.port)),
            };
        }
        Some(format!(
            "http://{}.{}.localhost:{}",
            service.name, entry.label, self.port
        ))
    }

    fn names_path(&self) -> Option<PathBuf> {
        self.dir.as_ref().map(|d| d.join(NAMES_FILE))
    }

    fn load_names(&self, n: &mut Names) {
        if n.loaded {
            return;
        }
        n.loaded = true;
        if let Some(bytes) = self
            .names_path()
            .and_then(|p| noscat_core::fsutil::read_secret(&p).ok())
        {
            n.map = serde_json::from_slice(&bytes).unwrap_or_default();
        }
    }

    /// Remember the current URL names, so a renamed device's old one
    /// redirects for [`RENAME_REDIRECT_SECS`].
    fn note_names(&self, dir: &[Entry]) {
        let now = unix_now();
        let Ok(mut n) = self.names.lock() else { return };
        self.load_names(&mut n);
        let mut save = false;
        for e in dir.iter().filter(|e| e.label != e.npub) {
            match n.map.get_mut(&e.label) {
                Some((npub, at)) if *npub == e.npub => {
                    // Saved at most daily: an old name's 30 days count from
                    // when it was last current.
                    if now.saturating_sub(*at) > 24 * 3600 {
                        save = true;
                    }
                    *at = now;
                }
                _ => {
                    n.map.insert(e.label.clone(), (e.npub.clone(), now));
                    save = true;
                }
            }
        }
        let before = n.map.len();
        n.map
            .retain(|_, (_, at)| now.saturating_sub(*at) < RENAME_REDIRECT_SECS);
        save |= n.map.len() != before;
        if save
            && let Some(p) = self.names_path()
            && let Err(e) = noscat_core::fsutil::write_secret(
                &p,
                &serde_json::to_vec(&n.map).unwrap_or_default(),
            )
        {
            tracing::debug!("cannot save URL names: {e}");
        }
    }

    /// The member an old URL name stood for, if it is still a member.
    fn renamed<'a>(&self, label: &str, dir: &'a [Entry]) -> Option<&'a Entry> {
        let mut n = self.names.lock().ok()?;
        self.load_names(&mut n);
        let (npub, at) = n.map.get(label)?;
        if unix_now().saturating_sub(*at) >= RENAME_REDIRECT_SECS {
            return None;
        }
        dir.iter().find(|e| &e.npub == npub && e.label != label)
    }
}

use noscat_core::unix_now;

fn spawn_accept(inner: Arc<Inner>, proxy: Arc<Proxy>, listener: TcpListener) {
    let rt = inner.rt().clone();
    rt.spawn(async move {
        loop {
            match listener.accept().await {
                Ok((tcp, _)) => {
                    let Ok(permit) = proxy.slots.clone().try_acquire_owned() else {
                        tracing::debug!("proxy busy: refusing a connection");
                        continue;
                    };
                    let inner = inner.clone();
                    let proxy = proxy.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        if let Err(e) = handle(&inner, &proxy, tcp).await {
                            tracing::debug!("proxy connection: {e}");
                        }
                    });
                }
                Err(e) => {
                    tracing::warn!("proxy accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    });
}

// ---- HTTP/1.1 request framing ---------------------------------------------

/// What the proxy needs from a request head.
#[derive(Debug, Default, PartialEq, Eq)]
struct Head {
    method: String,
    target: String,
    host: Option<String>,
    origin: Option<String>,
    referer: Option<String>,
    /// `Sec-Fetch-Site`, `Sec-Fetch-Mode` and `Sec-Fetch-Dest`, lowercase.
    fetch_site: Option<String>,
    fetch_mode: Option<String>,
    fetch_dest: Option<String>,
    /// `Service-Worker: script`: the browser fetching a service worker
    /// to register (or update).
    service_worker: bool,
    body: Body,
    upgrade: bool,
}

#[derive(Debug, Default, PartialEq, Eq, Clone, Copy)]
enum Body {
    #[default]
    None,
    Length(u64),
    Chunked,
}

/// Read one message head (through the blank line), at most `max` bytes.
/// `None` on a clean end before any byte.
async fn read_head<R: AsyncBufRead + Unpin>(r: &mut R, max: usize) -> io::Result<Option<Vec<u8>>> {
    let mut head = Vec::new();
    loop {
        let start = head.len();
        let n = (&mut *r)
            .take((max + 1 - head.len().min(max)) as u64)
            .read_until(b'\n', &mut head)
            .await?;
        if n == 0 {
            if head.is_empty() {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection ended inside a message head",
            ));
        }
        if head.len() > max {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "message head too long",
            ));
        }
        let line = &head[start..];
        // Blank lines before a start line are allowed (RFC 9112, 2.2).
        if line == b"\r\n" || line == b"\n" {
            if start == 0 {
                head.clear();
                continue;
            }
            return Ok(Some(head));
        }
    }
}

fn parse_head(raw: &[u8]) -> Result<Head, &'static str> {
    let text = std::str::from_utf8(raw).map_err(|_| "request head is not UTF-8")?;
    let mut lines = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l));
    let request = lines.next().ok_or("empty request")?;
    if request.contains('\r') {
        return Err("bare CR in request line");
    }
    let mut parts = request.split(' ');
    let (method, target, version) = (parts.next(), parts.next(), parts.next());
    let (method, target) = (
        method.ok_or("bad request line")?,
        target.ok_or("bad request line")?,
    );
    if !version.is_some_and(|v| v.starts_with("HTTP/1.")) || parts.next().is_some() {
        return Err("only HTTP/1.x");
    }
    if target.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        return Err("bad request target");
    }
    let mut head = Head {
        method: method.to_string(),
        target: target.to_string(),
        ..Head::default()
    };
    let mut connection_upgrade = false;
    let mut has_upgrade = false;
    let (mut has_length, mut has_chunked) = (false, false);
    for line in lines.filter(|l| !l.is_empty()) {
        if line.contains('\r') {
            return Err("bare CR in header line");
        }
        let (name, value) = line.split_once(':').ok_or("bad header line")?;
        // No whitespace in or after a field name (RFC 9112, 5.1): a server
        // behind the proxy might read such a header differently.
        if name.is_empty()
            || name
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        {
            return Err("bad header line");
        }
        let value = value.trim();
        match name.to_ascii_lowercase().as_str() {
            "host" => {
                if head.host.is_some() {
                    return Err("two Host headers");
                }
                head.host = Some(value.to_ascii_lowercase());
            }
            "origin" => head.origin = Some(value.to_string()),
            "referer" => head.referer = Some(value.to_string()),
            "sec-fetch-site" => head.fetch_site = Some(value.to_ascii_lowercase()),
            "sec-fetch-mode" => head.fetch_mode = Some(value.to_ascii_lowercase()),
            "sec-fetch-dest" => head.fetch_dest = Some(value.to_ascii_lowercase()),
            "service-worker" => head.service_worker = value.eq_ignore_ascii_case("script"),
            "content-length" => {
                if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                    return Err("bad Content-Length");
                }
                let n = value.parse().map_err(|_| "bad Content-Length")?;
                if matches!(head.body, Body::Length(m) if m != n) {
                    return Err("conflicting Content-Length");
                }
                has_length = true;
                head.body = Body::Length(n);
            }
            "transfer-encoding" => {
                if value
                    .to_ascii_lowercase()
                    .split(',')
                    .map(str::trim)
                    .next_back()
                    == Some("chunked")
                {
                    has_chunked = true;
                } else {
                    return Err("unsupported Transfer-Encoding");
                }
            }
            "connection" => {
                connection_upgrade |= value
                    .to_ascii_lowercase()
                    .split(',')
                    .any(|t| t.trim() == "upgrade");
            }
            "upgrade" => has_upgrade = true,
            _ => {}
        }
    }
    // Both framings at once is how requests get smuggled past a proxy.
    if has_length && has_chunked {
        return Err("both Content-Length and Transfer-Encoding");
    }
    if has_chunked {
        head.body = Body::Chunked;
    }
    head.upgrade = connection_upgrade && has_upgrade;
    Ok(head)
}

/// Whether a URL is on `localhost` or under it.
fn local_url(url: &str) -> bool {
    url_host(url).is_some_and(|h| {
        let h = host_only(&h).to_string();
        h == "localhost" || h.ends_with(".localhost")
    })
}

/// The host (with port) of an `http(s)://` URL, lowercase.
fn url_host(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    // Userinfo is no part of the origin a browser sends; refuse it.
    (!host.contains('@')).then(|| host.to_ascii_lowercase())
}

/// Whether a request may go through. From its own origin, yes; from no
/// page at all (a typed URL, an app opening it, curl), yes; a link
/// followed from a `*.localhost` page (GET or HEAD, a top-level
/// navigation, its Referer naming that page), yes; never in a frame.
/// Anything else from another origin (another web site, another
/// member's service, this machine's own dev servers), no: such a page
/// could otherwise send requests with the service's cookies.
fn allowed(head: &Head) -> bool {
    let Some(host) = head.host.as_deref() else {
        return false;
    };
    // A top-level navigation: not a frame (clickjacking), and browsers
    // that send Sec-Fetch-Mode send Sec-Fetch-Dest with it.
    let navigation = matches!(head.method.as_str(), "GET" | "HEAD")
        && head.fetch_mode.as_deref() == Some("navigate")
        && head.fetch_dest.as_deref().is_none_or(|d| d == "document");
    let own = |url: &str| url_host(url).as_deref() == Some(host);
    // Browsers since 2023 send Sec-Fetch-Site on every request.
    if matches!(head.fetch_site.as_deref(), Some("cross-site" | "same-site")) {
        // From another site only a link followed from a `*.localhost`
        // page: a navigation whose Referer says so (one sent with no
        // Referer could come from anywhere).
        if !navigation || !head.referer.as_deref().is_some_and(local_url) {
            return false;
        }
    }
    // `Origin: null` (a sandboxed frame, a file) is no origin of ours.
    let origin_ok = head.origin.as_deref().is_none_or(own);
    let referer_ok = head
        .referer
        .as_deref()
        .is_none_or(|r| if navigation { local_url(r) } else { own(r) });
    origin_ok && referer_ok
}

/// A Host value without its port.
fn host_only(host: &str) -> &str {
    match host.rsplit_once(':') {
        Some((h, p)) if p.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => host,
    }
}

/// Copy at most `n` bytes from `r` to `w`, giving up after `idle` without
/// a byte (`None`: never; a response may wait as long as its service
/// likes). Returns how many were copied (fewer at end of input).
async fn copy_idle<R, W>(r: &mut R, w: &mut W, n: u64, idle: Option<Duration>) -> io::Result<u64>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut left = n;
    while left > 0 {
        let buf = match idle {
            Some(idle) => match tokio::time::timeout(idle, r.fill_buf()).await {
                Ok(b) => b?,
                Err(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "request body stalled",
                    ));
                }
            },
            None => r.fill_buf().await?,
        };
        if buf.is_empty() {
            break;
        }
        let take = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        w.write_all(&buf[..take]).await?;
        r.consume(take);
        left -= take as u64;
    }
    Ok(n - left)
}

/// Read a line of at most `max` bytes, giving up after `idle`.
async fn line_idle<R: AsyncBufRead + Unpin>(
    r: &mut R,
    max: u64,
    line: &mut Vec<u8>,
    idle: Option<Duration>,
) -> io::Result<()> {
    let mut limited = (&mut *r).take(max);
    let read = limited.read_until(b'\n', line);
    match idle {
        Some(idle) => match tokio::time::timeout(idle, read).await {
            Ok(n) => n.map(|_| ()),
            Err(_) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "request body stalled",
            )),
        },
        None => read.await.map(|_| ()),
    }
}

/// Copy one message's body (`idle`: see [`copy_idle`]).
async fn copy_body<R, W>(r: &mut R, w: &mut W, body: Body, idle: Option<Duration>) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    match body {
        Body::None => Ok(()),
        Body::Length(n) => {
            let copied = copy_idle(r, w, n, idle).await?;
            if copied == n {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "request body cut short",
                ))
            }
        }
        Body::Chunked => loop {
            let mut line = Vec::new();
            line_idle(r, 1024, &mut line, idle).await?;
            if !line.ends_with(b"\n") {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "bad chunk size line",
                ));
            }
            w.write_all(&line).await?;
            let size = std::str::from_utf8(&line)
                .ok()
                .and_then(|l| {
                    u64::from_str_radix(l.trim().split(';').next().unwrap_or("").trim(), 16).ok()
                })
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad chunk size"))?;
            if size == 0 {
                // Trailers, through the blank line.
                loop {
                    let mut t = Vec::new();
                    line_idle(r, MAX_HEAD as u64, &mut t, idle).await?;
                    if t.is_empty() {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "chunked body cut short",
                        ));
                    }
                    w.write_all(&t).await?;
                    if t == b"\r\n" || t == b"\n" {
                        return Ok(());
                    }
                }
            }
            // The chunk and its CRLF.
            let n = size
                .checked_add(2)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad chunk size"))?;
            if copy_idle(r, w, n, idle).await? != n {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "chunk cut short",
                ));
            }
        },
    }
}

/// The cookie that tells which host of a shared name a browser was last
/// with. The proxy's own: hosts never get it.
const HOST_COOKIE: &str = "noscat-host";

/// What [`HOST_COOKIE`] says for a host. Keyed per proxy run: a host's
/// service only sees its own request headers, never this cookie, so it
/// cannot compute another host's mark and forge it.
fn host_mark(h: &crate::SharedHost, key: &[u8; 32]) -> String {
    use sha2::Digest as _;
    let mut digest = sha2::Sha256::new();
    digest.update(key);
    digest.update([0]);
    digest.update(h.npub.as_bytes());
    digest.update([0]);
    digest.update(h.service.as_bytes());
    let hash = digest.finalize();
    hash[..8].iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// A request to a shared name as its host gets it, without
/// [`HOST_COOKIE`], and the headers to add to the answer.
///
/// Hosts share the name's origin, so a browser would show the next one
/// what the last one left: cached pages and stored data. The first page a
/// browser loads after the name moved has it forget those, and asks for
/// the page whole, since the last host's version says nothing about this
/// one's. Cookies stay: Chromium forgets those of every shared name at
/// once. Only a page load does this, not what an open page fetches, or the
/// new page would lose what it has just stored.
fn for_host(raw: &[u8], head: &Head, mark: &str) -> (Vec<u8>, String) {
    let text = String::from_utf8_lossy(raw);
    let mut seen = None;
    let mut lines: Vec<String> = Vec::new();
    for line in text.split_inclusive('\n') {
        let cookies = line
            .split_once(':')
            .filter(|(n, v)| n.eq_ignore_ascii_case("cookie") && v.contains(HOST_COOKIE));
        let Some((name, value)) = cookies else {
            lines.push(line.to_string());
            continue;
        };
        let kept: Vec<&str> = value
            .trim()
            .split(';')
            .map(str::trim)
            .filter(|c| match c.split_once('=') {
                Some((HOST_COOKIE, v)) => {
                    seen = Some(v.to_string());
                    false
                }
                _ => true,
            })
            .collect();
        if !kept.is_empty() {
            lines.push(format!("{name}: {}\r\n", kept.join("; ")));
        }
    }
    let loads = head.fetch_mode.as_deref() == Some("navigate")
        && head.fetch_dest.as_deref() == Some("document");
    let mut add = String::new();
    if loads && seen.as_deref() != Some(mark) {
        if seen.is_some() {
            lines.retain(|l| {
                !l.split_once(':').is_some_and(|(n, _)| {
                    n.eq_ignore_ascii_case("if-none-match")
                        || n.eq_ignore_ascii_case("if-modified-since")
                })
            });
            add.push_str("Clear-Site-Data: \"cache\", \"storage\"\r\n");
        }
        // Browsers keep a cookie 400 days at most.
        let _ = write!(
            add,
            "Set-Cookie: {HOST_COOKIE}={mark}; Path=/; Max-Age=34560000; HttpOnly; SameSite=Lax\r\n"
        );
    }
    (lines.concat().into_bytes(), add)
}

/// What the response side needs to know of a request.
#[derive(Debug, Default)]
struct Asked {
    /// A reply to HEAD has no body, whatever its headers say.
    method: String,
    /// Header lines to add to the answer.
    add: String,
}

/// Requests from the browser to the service, each one checked, until the
/// browser closes (or upgrades the connection, after which bytes pass
/// raw). The first head is already read and checked. `shared`: a shared
/// name's host ([`host_mark`]).
async fn requests<R, W>(
    r: &mut R,
    w: &mut W,
    first: Vec<u8>,
    head: Head,
    asked: tokio::sync::mpsc::UnboundedSender<Asked>,
    shared: Option<&str>,
) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let host = head.host.clone();
    let (mut raw, mut head) = (first, head);
    loop {
        let mut add = String::new();
        if let Some(mark) = shared {
            (raw, add) = for_host(&raw, &head, mark);
        }
        let _ = asked.send(Asked {
            method: head.method.clone(),
            add,
        });
        w.write_all(&raw).await?;
        copy_body(r, w, head.body, Some(BODY_IDLE)).await?;
        if head.upgrade {
            tokio::io::copy(r, w).await?;
            break;
        }
        // An idle kept-alive connection holds a stream to the member.
        let Ok(next) = tokio::time::timeout(HEAD_WAIT, read_head(r, MAX_HEAD)).await else {
            break;
        };
        let Some(next) = next? else { break };
        let parsed =
            parse_head(&next).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if parsed.host != host || !allowed(&parsed) || (shared.is_some() && parsed.service_worker) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "a later request on the connection was refused",
            ));
        }
        (raw, head) = (next, parsed);
    }
    w.shutdown().await
}

/// A response head, as the proxy passes it on.
#[derive(Debug, PartialEq, Eq)]
struct ResponseHead {
    /// The head to send: as received, except that a service's cookies lose
    /// their `Domain` attribute.
    raw: Vec<u8>,
    status: u16,
    /// `None` here means no framing header: the body runs to the close.
    body: Option<Body>,
}

/// Parse a response head and drop `Domain` from its `Set-Cookie` headers.
/// A cookie with a domain would go to every `*.localhost` site the domain
/// covers, other services and other members' included; without one it
/// stays with the service that set it.
fn response_head(raw: &[u8]) -> Result<ResponseHead, &'static str> {
    let text = std::str::from_utf8(raw).map_err(|_| "response head is not UTF-8")?;
    let mut lines = text.split_inclusive('\n');
    let status_line = lines.next().ok_or("empty response")?;
    let status_body = status_line
        .strip_suffix("\r\n")
        .or_else(|| status_line.strip_suffix('\n'))
        .unwrap_or(status_line);
    if status_body.contains('\r') {
        return Err("bare CR in status line");
    }
    let status = status_body
        .strip_prefix("HTTP/1.")
        .and_then(|r| r.get(2..5))
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or("bad status line")?;
    let mut out = String::with_capacity(text.len());
    out.push_str(status_line);
    let (mut length, mut chunked) = (None, false);
    for line in lines {
        let body = line
            .strip_suffix("\r\n")
            .or_else(|| line.strip_suffix('\n'))
            .unwrap_or(line);
        if body.starts_with([' ', '\t']) {
            return Err("obsolete folded response header");
        }
        if body.contains('\r') {
            return Err("bare CR in response header");
        }
        if body.is_empty() {
            out.push_str(line);
            continue;
        }
        let Some((name, value)) = body.split_once(':') else {
            out.push_str(line);
            continue;
        };
        match name.trim().to_ascii_lowercase().as_str() {
            "set-cookie" => {
                let cookie_name = value
                    .split(';')
                    .next()
                    .and_then(|c| c.split_once('='))
                    .map_or("", |(n, _)| n.trim());
                if cookie_name.eq_ignore_ascii_case(HOST_COOKIE) {
                    // The proxy owns this cookie; a service must not set it.
                    continue;
                }
                let kept: Vec<&str> = value
                    .split(';')
                    .filter(|part| {
                        !part
                            .split('=')
                            .next()
                            .unwrap_or("")
                            .trim()
                            .eq_ignore_ascii_case("domain")
                    })
                    .collect();
                out.push_str(name);
                out.push(':');
                out.push_str(&kept.join(";"));
                out.push_str("\r\n");
                continue;
            }
            "transfer-encoding" => {
                chunked = value
                    .to_ascii_lowercase()
                    .split(',')
                    .next_back()
                    .is_some_and(|e| e.trim() == "chunked");
            }
            "content-length" => {
                length = Some(
                    value
                        .trim()
                        .parse::<u64>()
                        .map_err(|_| "bad Content-Length")?,
                );
            }
            _ => {}
        }
        out.push_str(line);
    }
    let body = if chunked {
        Some(Body::Chunked)
    } else {
        length.map(Body::Length)
    };
    Ok(ResponseHead {
        raw: out.into_bytes(),
        status,
        body,
    })
}

/// Responses from the service to the browser, head by head, until the
/// service closes (or switches protocols, after which bytes pass raw).
/// `asked` tells of each request in order.
async fn responses<R, W>(
    r: &mut R,
    w: &mut W,
    mut asked: tokio::sync::mpsc::UnboundedReceiver<Asked>,
) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    loop {
        let Some(raw) = read_head(r, MAX_RESPONSE_HEAD).await? else {
            return Ok(());
        };
        let head =
            response_head(&raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if (100..200).contains(&head.status) {
            w.write_all(&head.raw).await?;
            if head.status == 101 {
                tokio::io::copy(r, w).await?;
                return Ok(());
            }
            continue; // an interim response; the final one follows
        }
        let to = asked.recv().await.unwrap_or_default();
        let (status_line, rest) = head.raw.split_at(
            head.raw
                .iter()
                .position(|b| *b == b'\n')
                .map_or(0, |i| i + 1),
        );
        w.write_all(&[status_line, to.add.as_bytes(), rest].concat())
            .await?;
        let body = if to.method == "HEAD" || head.status == 204 || head.status == 304 {
            Body::None
        } else if let Some(body) = head.body {
            body
        } else {
            tokio::io::copy(r, w).await?;
            return Ok(());
        };
        copy_body(r, w, body, None).await?;
    }
}

// ---- routing and pages ----------------------------------------------------

async fn handle(inner: &Arc<Inner>, proxy: &Arc<Proxy>, tcp: TcpStream) -> io::Result<()> {
    let (rd, mut wr) = tcp.into_split();
    let mut rd = BufReader::new(rd);
    let Ok(raw) = tokio::time::timeout(HEAD_WAIT, read_head(&mut rd, MAX_HEAD)).await else {
        return Ok(());
    };
    let Some(raw) = raw? else { return Ok(()) };
    let head = match parse_head(&raw) {
        Ok(h) => h,
        Err(e) => return page(&mut wr, 400, "Bad request", &format!("<p>{}</p>", esc(e))).await,
    };
    let host = head.host.clone().unwrap_or_default();
    let host_name = host_only(&host).to_string();
    // A name that is not ours resolving to loopback is DNS rebinding: a
    // web site's page reading answers as its own origin. It gets nothing,
    // not even the directory.
    let Some(sub) = host_name
        .strip_suffix("localhost")
        .filter(|s| s.is_empty() || s.ends_with('.'))
    else {
        return page(
            &mut wr,
            421,
            "Not a Noscat address",
            "<p>Open members' services at their <code>*.localhost</code> URLs.</p>",
        )
        .await;
    };
    let sub = sub.trim_end_matches('.');
    if !allowed(&head) {
        return page(
            &mut wr,
            403,
            "Refused",
            "<p>Noscat serves a member's service only to its own pages, not to other web sites or services.</p>",
        )
        .await;
    }
    if !head.target.starts_with('/') {
        return page(
            &mut wr,
            400,
            "Bad request",
            "<p>Only origin-form request targets.</p>",
        )
        .await;
    }
    let dir = proxy.directory(inner.device.members().await);
    let labels: Vec<&str> = if sub.is_empty() {
        Vec::new()
    } else {
        sub.split('.').collect()
    };
    let (service_name, device_label) = match labels.as_slice() {
        [] => return index(&mut wr, proxy, &dir, 200, "Services").await,
        [d] => (None, *d),
        [s, d] => (Some(*s), *d),
        _ => return index(&mut wr, proxy, &dir, 404, "Unknown address").await,
    };
    if device_label == crate::shared::SHARED_LABEL {
        return match service_name {
            Some(name) => shared(inner, proxy, &dir, name, SharedConn { rd, wr, raw, head }).await,
            None => {
                index(
                    &mut wr,
                    proxy,
                    &dir,
                    404,
                    "Name a shared service: <name>.shared.localhost",
                )
                .await
            }
        };
    }
    // The npub first: a member's name can never stand for another's key.
    let found = dir
        .iter()
        .find(|e| e.npub == device_label)
        .or_else(|| dir.iter().find(|e| e.label == device_label));
    let Some(entry) = found else {
        if let Some(now) = proxy.renamed(device_label, &dir) {
            let mut labels = labels.clone();
            if let Some(last) = labels.last_mut() {
                *last = &now.label;
            }
            let port = host
                .rsplit_once(':')
                .map(|(_, p)| format!(":{p}"))
                .unwrap_or_default();
            let to = format!("http://{}.localhost{port}{}", labels.join("."), head.target);
            return redirect(&mut wr, &to).await;
        }
        return index(
            &mut wr,
            proxy,
            &dir,
            404,
            &format!("No member called {device_label}"),
        )
        .await;
    };
    let service = match service_name {
        Some(name) => entry.services.iter().find(|s| s.name == name),
        None => {
            let one = Entry {
                services: entry.services.clone(),
                ..entry.clone()
            };
            return index(
                &mut wr,
                proxy,
                std::slice::from_ref(&one),
                200,
                &display_name(entry),
            )
            .await;
        }
    };
    let Some(service) = service.cloned() else {
        let one = entry.clone();
        let what = service_name.unwrap_or_default();
        return index(
            &mut wr,
            proxy,
            std::slice::from_ref(&one),
            404,
            &format!("{} offers no service {what}", display_name(entry)),
        )
        .await;
    };
    if service.kind != ServiceKind::Web {
        return page(
            &mut wr,
            400,
            "Not a web service",
            &format!(
                "<p>{} on {} is a TCP service: forward a local port to it instead (<code>noscat forward</code>, or Forward in the app).</p>",
                esc(&service.name),
                esc(&display_name(entry))
            ),
        )
        .await;
    }
    if entry.this_device {
        // A LAN service is opened at its address on the network, the
        // rest on this device.
        let up = match service.host {
            Some(ip) => apps::connect_to(std::net::SocketAddr::new(ip, service.port)).await?,
            None => apps::connect_loopback(service.port).await?,
        };
        let (up_rd, mut up_wr) = up.into_split();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let to_service = requests(&mut rd, &mut up_wr, raw, head, tx, None);
        let to_browser = async {
            responses(&mut BufReader::new(up_rd), &mut wr, rx).await?;
            wr.shutdown().await
        };
        let (a, b) = tokio::join!(to_service, to_browser);
        return a.and(b);
    }
    let (_, mut send, mut recv) = match inner.open_service(&entry.npub, &service).await {
        Ok(s) => s,
        Err(e) => {
            let why = if entry.online {
                e.to_string()
            } else {
                format!("it is offline ({e})")
            };
            return page(
                &mut wr,
                502,
                "Member unreachable",
                &format!(
                    "<p>Cannot reach {} on {}: {}</p>",
                    esc(&service.name),
                    esc(&display_name(entry)),
                    esc(&why)
                ),
            )
            .await;
        }
    };
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let to_service = requests(&mut rd, &mut send, raw, head, tx, None);
    let to_browser = async {
        responses(&mut BufReader::new(&mut recv), &mut wr, rx).await?;
        wr.shutdown().await
    };
    let (a, b) = tokio::join!(to_service, to_browser);
    a.and(b)
}

/// How long a host is given to answer when another is left to try.
const SHARED_TRY: Duration = Duration::from_secs(10);

/// How long the last host to try is given (it may ask its owner first).
const SHARED_LAST_TRY: Duration = Duration::from_secs(30);

/// A name served by backup hosts: the host it is with, or the next that
/// answers. Opening a host's service fails before any request is sent,
/// so passing to the next never sends a request twice.
struct SharedConn {
    rd: BufReader<tokio::net::tcp::OwnedReadHalf>,
    wr: tokio::net::tcp::OwnedWriteHalf,
    raw: Vec<u8>,
    head: Head,
}

async fn shared(
    inner: &Arc<Inner>,
    proxy: &Proxy,
    dir: &[Entry],
    name: &str,
    conn: SharedConn,
) -> io::Result<()> {
    let SharedConn {
        mut rd,
        mut wr,
        raw,
        head,
    } = conn;
    let (order, hosts) = {
        let s = inner
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let online = |h: &crate::SharedHost| dir.iter().any(|e| e.npub == h.npub && e.online);
        (
            s.order(name, online),
            s.get(name).map_or_else(Vec::new, |s| s.hosts.clone()),
        )
    };
    // Hosts share the name's origin, so a service worker one of them
    // registered would keep answering for it after the name moved on
    // (or the host was taken off the list). None are allowed here.
    if head.service_worker {
        return page(
            &mut wr,
            403,
            "No service workers here",
            &format!("<p>{} is served by several devices in turn, so it cannot register a service worker.</p>", esc(name)),
        )
        .await;
    }
    if order.is_empty() {
        return page(
            &mut wr,
            404,
            "Unknown shared name",
            &format!(
                "<p>This device has no shared service called {}.</p>",
                esc(name)
            ),
        )
        .await;
    }
    let mut why = Vec::new();
    let last = order.len() - 1;
    let mut opened = None;
    for (n, &i) in order.iter().enumerate() {
        let h = &hosts[i];
        let Some(entry) = dir.iter().find(|e| e.npub == h.npub && !e.this_device) else {
            why.push(format!("{}: not a member", esc(&h.service)));
            continue;
        };
        let Some(service) = entry
            .services
            .iter()
            .find(|s| s.name == h.service && s.kind == ServiceKind::Web)
        else {
            why.push(format!(
                "{} offers no web service {}",
                esc(&display_name(entry)),
                esc(&h.service)
            ));
            continue;
        };
        let wait = if n == last {
            SHARED_LAST_TRY
        } else {
            SHARED_TRY
        };
        let res = tokio::time::timeout(wait, inner.open_service(&entry.npub, service))
            .await
            .unwrap_or_else(|_| Err(crate::ClientError::Timeout("no answer".into())));
        if res.is_err() {
            inner
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .failed(name, i);
        }
        match res {
            Ok((_, send, recv)) => {
                inner
                    .shared
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .served_by(name, i);
                opened = Some((host_mark(h, &proxy.mark_key), send, recv));
                break;
            }
            Err(e) => why.push(format!(
                "{}: {}",
                esc(&display_name(entry)),
                esc(&e.to_string())
            )),
        }
    }
    let Some((mark, mut send, mut recv)) = opened else {
        return page(
            &mut wr,
            502,
            "No host answered",
            &format!(
                "<p>None of the devices that serve {} answered.</p><ul><li>{}</li></ul>",
                esc(name),
                why.join("</li><li>")
            ),
        )
        .await;
    };
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let to_service = requests(&mut rd, &mut send, raw, head, tx, Some(&mark));
    let to_browser = async {
        responses(&mut BufReader::new(&mut recv), &mut wr, rx).await?;
        wr.shutdown().await
    };
    let (a, b) = tokio::join!(to_service, to_browser);
    a.and(b)
}

fn display_name(e: &Entry) -> String {
    e.name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map_or_else(|| e.label.clone(), str::to_string)
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// A page listing `dir`'s services.
async fn index<W: AsyncWrite + Unpin>(
    w: &mut W,
    proxy: &Proxy,
    dir: &[Entry],
    status: u16,
    title: &str,
) -> io::Result<()> {
    let mut body = String::new();
    let mut any = false;
    for e in dir.iter().filter(|e| !e.services.is_empty()) {
        any = true;
        let state = if e.this_device {
            " (this device)"
        } else if e.online {
            ""
        } else {
            " (offline)"
        };
        let _ = write!(body, "<h2>{}{state}</h2><ul>", esc(&display_name(e)));
        for s in &e.services {
            match proxy.url(e, s) {
                Some(url) => {
                    let _ = write!(
                        body,
                        "<li><a href=\"{0}\">{1}</a> <small>{0}</small></li>",
                        esc(&url),
                        esc(&s.name)
                    );
                }
                None => {
                    let _ = write!(
                        body,
                        "<li>{} <small>TCP, port {}: forward a local port to it</small></li>",
                        esc(&s.name),
                        s.port
                    );
                }
            }
        }
        body.push_str("</ul>");
    }
    if !any {
        body.push_str("<p>No member offers a service yet (<code>noscat expose add &lt;name&gt; &lt;port&gt;</code>).</p>");
    }
    page(w, status, title, &body).await
}

async fn page<W: AsyncWrite + Unpin>(
    w: &mut W,
    status: u16,
    title: &str,
    body: &str,
) -> io::Result<()> {
    let html = format!(
        "<!doctype html><meta charset=utf-8><meta name=viewport content=\"width=device-width\"><title>{t}</title>\
         <style>body{{font:16px system-ui,sans-serif;max-width:40em;margin:2em auto;padding:0 1em}}small{{color:#777}}</style>\
         <h1>{t}</h1>{body}<p><small>Noscat services proxy</small></p>",
        t = esc(title)
    );
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        421 => "Misdirected Request",
        _ => "Bad Gateway",
    };
    let msg = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\ncache-control: no-store\r\nconnection: close\r\n\r\n{html}",
        html.len()
    );
    w.write_all(msg.as_bytes()).await?;
    w.shutdown().await
}

async fn redirect<W: AsyncWrite + Unpin>(w: &mut W, to: &str) -> io::Result<()> {
    let msg = format!(
        "HTTP/1.1 308 Permanent Redirect\r\nlocation: {to}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
    );
    w.write_all(msg.as_bytes()).await?;
    w.shutdown().await
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn body(raw: &[u8], body: Body) -> io::Result<Vec<u8>> {
        let mut r = tokio::io::BufReader::new(raw);
        let mut out = Vec::new();
        copy_body(&mut r, &mut out, body, Some(BODY_IDLE))
            .await
            .map(|()| out)
    }

    #[tokio::test]
    async fn bodies_are_copied_exactly() {
        assert_eq!(
            body(b"hello, and more", Body::Length(5)).await.unwrap(),
            b"hello"
        );
        assert!(body(b"hel", Body::Length(5)).await.is_err(), "a short body");
        assert_eq!(body(b"anything", Body::None).await.unwrap(), b"");
        let chunked = b"5\r\nhello\r\n6;ext=1\r\n world\r\n0\r\nX-T: 1\r\n\r\nnext request";
        let n = chunked.len() - b"next request".len();
        assert_eq!(body(chunked, Body::Chunked).await.unwrap(), &chunked[..n]);
        assert!(
            body(b"zz\r\nhello\r\n", Body::Chunked).await.is_err(),
            "a bad size"
        );
        assert!(
            body(b"5\r\nhel", Body::Chunked).await.is_err(),
            "a chunk cut short"
        );
        assert!(
            body(b"0\r\n", Body::Chunked).await.is_err(),
            "no end to the trailers"
        );
        assert!(
            body(b"ffffffffffffffff\r\n", Body::Chunked).await.is_err(),
            "a size that overflows"
        );
    }

    fn head(raw: &str) -> Head {
        parse_head(raw.as_bytes()).unwrap()
    }

    #[test]
    fn heads_are_parsed_for_what_matters() {
        let h = head(
            "POST /x HTTP/1.1\r\nHost: Grafana.Pi.localhost:7080\r\nContent-Length: 5\r\nOrigin: http://grafana.pi.localhost:7080\r\n\r\n",
        );
        assert_eq!(h.host.as_deref(), Some("grafana.pi.localhost:7080"));
        assert_eq!(h.body, Body::Length(5));
        assert!(allowed(&h));
        let h = head(
            "GET /ws HTTP/1.1\r\nHost: a.localhost\r\nConnection: keep-alive, Upgrade\r\nUpgrade: websocket\r\n\r\n",
        );
        assert!(h.upgrade);
        assert!(!h.service_worker);
        assert!(
            head("GET /sw.js HTTP/1.1\r\nHost: a.localhost\r\nService-Worker: script\r\n\r\n")
                .service_worker
        );
        let h = head(
            "POST / HTTP/1.1\r\nHost: a.localhost\r\nTransfer-Encoding: gzip, chunked\r\n\r\n",
        );
        assert_eq!(h.body, Body::Chunked);
        assert!(parse_head(b"GET / HTTP/1.1\r\nHost: a\r\nHost: b\r\n\r\n").is_err());
        assert!(
            parse_head(b"GET / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n")
                .is_err()
        );
        assert!(parse_head(b"PRI * HTTP/2.0\r\n\r\n").is_err());
        // Framings a server behind the proxy might read differently.
        assert!(
            parse_head(
                b"POST / HTTP/1.1\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\n\r\n"
            )
            .is_err()
        );
        assert!(parse_head(b"POST / HTTP/1.1\r\nContent-Length : 3\r\n\r\n").is_err());
        assert!(parse_head(b"POST / HTTP/1.1\r\nContent-Length: +3\r\n\r\n").is_err());
    }

    #[tokio::test]
    async fn heads_stop_at_32_kib() {
        // Blank lines before the request line are skipped.
        let mut r = BufReader::new(&b"\r\n\r\nGET / HTTP/1.1\r\nHost: a.localhost\r\n\r\n"[..]);
        assert_eq!(
            read_head(&mut r, MAX_HEAD).await.unwrap().unwrap(),
            b"GET / HTTP/1.1\r\nHost: a.localhost\r\n\r\n"
        );
        let mut big = b"GET / HTTP/1.1\r\n".to_vec();
        while big.len() <= MAX_HEAD {
            big.extend_from_slice(b"X-Pad: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\r\n");
        }
        big.extend_from_slice(b"\r\n");
        assert_eq!(
            read_head(&mut BufReader::new(&big[..]), MAX_HEAD)
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        // One line with no end, longer than the limit.
        let line = vec![b'a'; MAX_HEAD + 10];
        assert!(
            read_head(&mut BufReader::new(&line[..]), MAX_HEAD)
                .await
                .is_err()
        );
        // A clean end before any byte, and one inside a head.
        assert!(
            read_head(&mut BufReader::new(&b""[..]), MAX_HEAD)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            read_head(&mut BufReader::new(&b"GET / HTTP/1.1\r\n"[..]), MAX_HEAD)
                .await
                .is_err()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_body_is_given_up() {
        let (mut browser, proxy_side) = tokio::io::duplex(64);
        browser.write_all(b"abc").await.unwrap();
        let mut r = BufReader::new(proxy_side);
        let mut out = Vec::new();
        // Content-Length 10, three bytes sent, then nothing.
        let err = copy_body(&mut r, &mut out, Body::Length(10), Some(BODY_IDLE))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(out, b"abc");
        drop(browser);
    }

    #[tokio::test]
    async fn a_huge_chunk_size_is_refused() {
        let mut r = BufReader::new(&b"ffffffffffffffff\r\nx"[..]);
        let mut out = Vec::new();
        assert!(
            copy_body(&mut r, &mut out, Body::Chunked, Some(BODY_IDLE))
                .await
                .is_err()
        );
    }

    #[test]
    fn other_origins_are_refused() {
        let with = |extra: &str| {
            allowed(&head(&format!(
                "GET / HTTP/1.1\r\nHost: a.pi.localhost:7080\r\n{extra}\r\n"
            )))
        };
        let post = |extra: &str| {
            allowed(&head(&format!(
                "POST / HTTP/1.1\r\nHost: a.pi.localhost:7080\r\n{extra}\r\n"
            )))
        };
        // No page at all (typed, an app, curl), or the service's own.
        assert!(with(""));
        assert!(with("Sec-Fetch-Site: none\r\nSec-Fetch-Mode: navigate\r\n"));
        assert!(post(
            "Origin: http://a.pi.localhost:7080\r\nSec-Fetch-Site: same-origin\r\n"
        ));
        assert!(with("Referer: http://a.pi.localhost:7080/page?q=1\r\n"));
        // A link followed from the index or another member's page.
        assert!(with(
            "Referer: http://localhost:7080/\r\nSec-Fetch-Site: same-site\r\nSec-Fetch-Mode: navigate\r\n"
        ));
        // Requests from another origin: a web site, another member's
        // service, a dev server here, a sandboxed frame.
        assert!(!post("Origin: https://example.com\r\n"));
        assert!(!post("Origin: http://x.mal.localhost:7080\r\n"));
        assert!(!post("Origin: http://localhost:3000\r\n"));
        assert!(!post("Origin: null\r\n"));
        assert!(!with("Referer: https://evil.example/localhost\r\n"));
        assert!(!with(
            "Referer: http://a.pi.localhost:7080@evil.example/\r\n"
        ));
        // No headers to judge by but Sec-Fetch-Site (a no-referrer image).
        assert!(!with(
            "Sec-Fetch-Site: cross-site\r\nSec-Fetch-Mode: no-cors\r\n"
        ));
        assert!(!with(
            "Sec-Fetch-Site: same-site\r\nSec-Fetch-Mode: cors\r\n"
        ));
        // A link from a web site, or a form posted from anywhere else.
        assert!(!with(
            "Referer: https://evil.example/\r\nSec-Fetch-Site: cross-site\r\nSec-Fetch-Mode: navigate\r\n"
        ));
        assert!(!post(
            "Sec-Fetch-Site: cross-site\r\nSec-Fetch-Mode: navigate\r\n"
        ));
        // A link with its Referer withheld (referrerpolicy=no-referrer)
        // could come from any site.
        assert!(!with(
            "Sec-Fetch-Site: cross-site\r\nSec-Fetch-Mode: navigate\r\nSec-Fetch-Dest: document\r\n"
        ));
        // A frame on another page, even one on `*.localhost`: clickjacking.
        assert!(!with(
            "Referer: http://localhost:7080/\r\nSec-Fetch-Site: same-site\r\nSec-Fetch-Mode: navigate\r\nSec-Fetch-Dest: iframe\r\n"
        ));
        assert!(with(
            "Referer: http://localhost:7080/\r\nSec-Fetch-Site: same-site\r\nSec-Fetch-Mode: navigate\r\nSec-Fetch-Dest: document\r\n"
        ));
        // No Host, no service.
        assert!(!allowed(&head("GET / HTTP/1.1\r\n\r\n")));
    }

    fn member(byte: u8, name: Option<&str>, this_device: bool) -> MemberStatus {
        let keys = nostr::prelude::Keys::parse(&format!("{byte:064x}")).unwrap();
        MemberStatus {
            device: keys.public_key(),
            name: name.map(str::to_string),
            admin: true,
            this_device,
            online: true,
            last_seen_secs: None,
            reachable: false,
            reached: false,
            screen: noscat_core::screen::ScreenOffer::None,
            control: false,
            opens: true,
            services: Vec::new(),
            state: noscat_core::marmot::MemberState::default(),
        }
    }

    fn labels(dir: &[Entry]) -> Vec<(Option<&str>, &str)> {
        dir.iter()
            .map(|e| (e.name.as_deref(), e.label.as_str()))
            .collect()
    }

    #[test]
    fn a_label_two_names_give_is_tagged_for_both() {
        let ms = vec![
            member(1, Some("me"), true),
            member(2, Some("pi"), false),
            member(3, Some("!PI"), false),
            member(4, Some("Laptop"), false),
        ];
        let npub2 = noscat_core::npub(&ms[1].device);
        let npub3 = noscat_core::npub(&ms[2].device);
        let dir = directory(ms.clone(), &HashMap::new());
        let get = |name: &str| {
            dir.iter()
                .find(|e| e.name.as_deref() == Some(name))
                .unwrap()
                .label
                .clone()
        };
        assert_eq!(get("pi"), format!("pi-{}", &npub2[5..9]));
        assert_eq!(get("!PI"), format!("pi-{}", &npub3[5..9]));
        assert_eq!(get("Laptop"), "laptop");
        // This device claims no label.
        assert_eq!(get("me"), noscat_core::npub(&ms[0].device));
        // Roster order, as members() sorts.
        assert_eq!(labels(&dir)[0].0, Some("me"));

        // Whoever held "pi" keeps it; the newcomer, whatever its name or
        // key, is tagged.
        let held = HashMap::from([("pi".to_string(), npub2.clone())]);
        let dir = directory(ms.clone(), &held);
        let get = |name: &str| {
            dir.iter()
                .find(|e| e.name.as_deref() == Some(name))
                .unwrap()
                .label
                .clone()
        };
        assert_eq!(get("pi"), "pi");
        assert_eq!(get("!PI"), format!("pi-{}", &npub3[5..9]));

        // Held by a member that renamed itself: still reserved for its
        // redirect, so a new "pi" is tagged.
        let ms2 = vec![member(2, Some("pie"), false), member(3, Some("pi"), false)];
        let dir = directory(ms2.clone(), &held);
        assert_eq!(
            dir.iter()
                .find(|e| e.name.as_deref() == Some("pi"))
                .unwrap()
                .label,
            format!("pi-{}", &npub3[5..9])
        );
        // Held by someone no longer a member: free again.
        let dir = directory(vec![member(3, Some("pi"), false)], &held);
        assert_eq!(dir[0].label, "pi");
    }

    #[test]
    fn no_member_is_called_shared() {
        let ms = vec![member(2, Some("Shared"), false)];
        let npub = noscat_core::npub(&ms[0].device);
        let held = HashMap::from([("shared".to_string(), npub.clone())]);
        for held in [HashMap::new(), held] {
            assert_eq!(
                directory(ms.clone(), &held)[0].label,
                format!("shared-{}", &npub[5..9]),
                "even one that held it"
            );
        }
    }

    /// A renamed member's old URL name points at it for 30 days, across
    /// restarts, and never at anyone else.
    #[test]
    fn an_old_url_name_finds_the_renamed_member() {
        let dir = std::env::temp_dir().join(format!(
            "noscat-names-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let proxy = |dir: &PathBuf| Proxy {
            port: 1,
            names: Mutex::new(Names::default()),
            dir: Some(dir.clone()),
            slots: Arc::new(Semaphore::new(MAX_PROXY_CONNECTIONS)),
            mark_key: [0; 32],
        };
        let p = proxy(&dir);
        let before = directory(
            vec![
                member(2, Some("pi"), false),
                member(3, Some("laptop"), false),
            ],
            &HashMap::new(),
        );
        p.note_names(&before);
        let after = directory(
            vec![
                member(2, Some("pie"), false),
                member(3, Some("laptop"), false),
            ],
            &HashMap::new(),
        );
        p.note_names(&after);
        assert_eq!(
            p.renamed("pi", &after).map(|e| e.label.as_str()),
            Some("pie")
        );
        assert!(
            p.renamed("laptop", &after).is_none(),
            "a current name is no redirect"
        );
        assert!(p.renamed("nobody", &after).is_none());

        // Remembered across a restart.
        let p = proxy(&dir);
        assert_eq!(
            p.renamed("pi", &after).map(|e| e.label.as_str()),
            Some("pie")
        );
        // Not once the member is gone.
        let gone = directory(vec![member(3, Some("laptop"), false)], &HashMap::new());
        assert!(p.renamed("pi", &gone).is_none());

        // Forgotten after 30 days.
        let npub = noscat_core::npub(&member(2, None, false).device);
        let old = unix_now() - RENAME_REDIRECT_SECS - 1;
        let map = HashMap::from([("pi".to_string(), (npub, old))]);
        noscat_core::fsutil::write_secret(
            &dir.join(NAMES_FILE),
            &serde_json::to_vec(&map).unwrap(),
        )
        .unwrap();
        let p = proxy(&dir);
        assert!(p.renamed("pi", &after).is_none());
        // And a note drops it from the file.
        p.note_names(&after);
        let saved: HashMap<String, (String, u64)> = serde_json::from_slice(
            &noscat_core::fsutil::read_secret(&dir.join(NAMES_FILE)).unwrap(),
        )
        .unwrap();
        assert!(
            !saved.contains_key("pi") && saved.contains_key("pie"),
            "{saved:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_name_cannot_pose_as_a_key() {
        let victim = member(2, None, false);
        let npub = noscat_core::npub(&victim.device);
        let dir = directory(vec![victim, member(3, Some(&npub), false)], &HashMap::new());
        let poser = dir.iter().find(|e| e.name.is_some()).unwrap();
        assert_ne!(poser.label, npub);
        assert_eq!(
            poser.label,
            noscat_core::npub(&member(3, None, false).device),
            "a key-like name gets the member's own npub"
        );
    }

    #[tokio::test]
    async fn every_request_on_a_connection_is_checked() {
        let first =
            "POST /a HTTP/1.1\r\nHost: s.pi.localhost:7080\r\nTransfer-Encoding: chunked\r\n\r\n";
        let rest = "3\r\nabc\r\n0\r\n\r\nGET /b HTTP/1.1\r\nHost: s.pi.localhost:7080\r\nContent-Length: 2\r\n\r\nhi";
        let mut r = BufReader::new(rest.as_bytes());
        let mut out = Vec::new();
        requests(
            &mut r,
            &mut out,
            first.as_bytes().to_vec(),
            head(first),
            tokio::sync::mpsc::unbounded_channel().0,
            None,
        )
        .await
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), format!("{first}{rest}"));

        let evil =
            "GET /c HTTP/1.1\r\nHost: s.pi.localhost:7080\r\nOrigin: https://evil.example\r\n\r\n";
        let mut r = BufReader::new(evil.as_bytes());
        let mut out = Vec::new();
        let err = requests(
            &mut r,
            &mut out,
            first
                .replace("Transfer-Encoding: chunked\r\n", "")
                .into_bytes(),
            head("GET / HTTP/1.1\r\nHost: s.pi.localhost:7080\r\n\r\n"),
            tokio::sync::mpsc::unbounded_channel().0,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(!String::from_utf8(out).unwrap().contains("evil"));
    }

    #[test]
    fn a_browser_forgets_the_last_host_once() {
        let ask = |fetch: &str, cookie: &str| {
            let raw = format!(
                "GET / HTTP/1.1\r\nHost: p.shared.localhost\r\n{fetch}{cookie}If-None-Match: \"1\"\r\n\r\n"
            );
            let (raw, add) = for_host(raw.as_bytes(), &head(&raw), "new");
            (String::from_utf8(raw).unwrap(), add)
        };
        let load = "Sec-Fetch-Mode: navigate\r\nSec-Fetch-Dest: document\r\n";
        // The first visit: only remembered.
        let (raw, add) = ask(load, "Cookie: sid=1\r\n");
        assert!(raw.contains("Cookie: sid=1\r\n") && raw.contains("If-None-Match"));
        assert!(add.starts_with("Set-Cookie: noscat-host=new; ") && add.ends_with("\r\n"));
        // It was with another host: forget, once, and ask for it whole.
        let (raw, add) = ask(load, "Cookie: sid=1; noscat-host=old; b=2\r\n");
        assert!(raw.contains("Cookie: sid=1; b=2\r\n"), "{raw}");
        assert!(!raw.contains("If-None-Match") && raw.ends_with("\r\n\r\n"));
        assert!(add.starts_with("Clear-Site-Data: \"cache\", \"storage\"\r\nSet-Cookie: "));
        // The same host, or no page load: nothing, and the host never sees
        // the mark.
        for (fetch, mark) in [
            (load, "new"),
            ("Sec-Fetch-Mode: cors\r\nSec-Fetch-Dest: empty\r\n", "old"),
            ("", "old"),
        ] {
            let (raw, add) = ask(fetch, &format!("cookie: noscat-host={mark}\r\n"));
            assert_eq!(add, "");
            assert!(!raw.to_lowercase().contains("cookie") && raw.contains("If-None-Match"));
        }
    }

    #[test]
    fn a_response_keeps_everything_but_cookie_domains() {
        let h = response_head(
            b"HTTP/1.1 200 OK\r\nSet-Cookie: sid=1; Domain=localhost; Path=/; HttpOnly\r\nset-cookie: b=2;domain=.a.localhost\r\nX-Domain: kept\r\nContent-Length: 5\r\n\r\n",
        )
        .unwrap();
        assert_eq!(h.status, 200);
        assert_eq!(h.body, Some(Body::Length(5)));
        assert_eq!(
            String::from_utf8(h.raw).unwrap(),
            "HTTP/1.1 200 OK\r\nSet-Cookie: sid=1; Path=/; HttpOnly\r\nset-cookie: b=2\r\nX-Domain: kept\r\nContent-Length: 5\r\n\r\n"
        );
        let h =
            response_head(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n").unwrap();
        assert_eq!(h.body, Some(Body::Chunked));
        assert_eq!(
            response_head(b"HTTP/1.0 200 OK\r\n\r\n").unwrap().body,
            None
        );
        assert!(response_head(b"SSH-2.0-x\r\n\r\n").is_err());
        assert!(response_head(b"HTTP/1.1 200 OK\r\nContent-Length: x\r\n\r\n").is_err());
    }

    /// Several responses on one connection: framing by length and chunks,
    /// no body after HEAD or 304, an interim 100, then an upgrade.
    #[tokio::test]
    async fn responses_are_framed_and_rewritten_one_by_one() {
        let from_service: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nSet-Cookie: a=1; Domain=x.localhost\r\n\r\nabc\
HTTP/1.1 200 OK\r\nContent-Length: 99\r\n\r\n\
HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\n\r\n\
HTTP/1.1 304 Not Modified\r\n\r\n\
HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\nraw bytes";
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        for m in ["GET", "HEAD", "POST", "GET", "GET"] {
            tx.send(Asked {
                method: m.to_string(),
                add: String::new(),
            })
            .unwrap();
        }
        let mut out = Vec::new();
        responses(&mut BufReader::new(from_service), &mut out, rx)
            .await
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(
            out,
            String::from_utf8(from_service.to_vec())
                .unwrap()
                .replace("; Domain=x.localhost", "")
        );
    }
}
