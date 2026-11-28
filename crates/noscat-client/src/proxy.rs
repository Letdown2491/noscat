//! The services proxy (#21): members' named services as browser URLs.
//!
//! One listener on `127.0.0.1:<proxy port>` (7080 by default) serves
//! `http://<service>.<device>.localhost:<port>`; for a quick expose (a
//! service named by its port number) a listener on that port number
//! serves `http://<device>.localhost:<number>` too, when the port is free
//! here. Browsers resolve `*.localhost` to loopback themselves (RFC 6761)
//! and treat it as a secure context, so there is no DNS and no
//! certificate. The loopback leg is plain HTTP that never leaves this
//! machine; the leg to the member is the forward protocol, end to end
//! encrypted.
//!
//! Each connection is routed by the `Host` of its first request, then
//! spliced to the member's service; `Host` reaches the service unchanged.
//! Requests are framed on the way in (Content-Length, chunked, raw after
//! an Upgrade, so WebSockets work) only to check every one of them: a
//! request whose `Origin` or `Referer` is not a `*.localhost` URL is
//! refused, so a web page in the same browser cannot send requests to a
//! member's service. Responses pass through untouched.

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use noscat_core::device::MemberStatus;
use noscat_core::services::{self, Service, ServiceKind};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use crate::{Inner, npub_of};

/// The proxy's port unless [`crate::ClientConfig::proxy_port`] says
/// otherwise.
pub const DEFAULT_PROXY_PORT: u16 = 7080;

/// An old URL name of a device redirects to its current one this long.
const RENAME_REDIRECT_SECS: u64 = 30 * 24 * 3600;
/// The proxy's record of URL names in the device directory.
const NAMES_FILE: &str = "url-names.json";
/// A request head longer than this is refused.
const MAX_HEAD: usize = 32 * 1024;
/// A connection that sends no complete request head in this long is
/// closed.
const HEAD_WAIT: Duration = Duration::from_secs(30);

/// A member as the proxy sees it: its URL name and services.
#[derive(Debug, Clone)]
pub(crate) struct Entry {
    pub npub: String,
    pub name: Option<String>,
    /// Its name in URLs: the name as a URL label, tagged from its key when
    /// a member before it in roster order has the same one, or the npub.
    pub label: String,
    pub this_device: bool,
    pub online: bool,
    pub services: Vec<Service>,
}

/// The members in roster order with their URL names.
pub(crate) fn directory(mut members: Vec<MemberStatus>) -> Vec<Entry> {
    members.sort_by(|a, b| {
        let key = |m: &MemberStatus| {
            let name = m.name.as_deref().map(str::trim).filter(|n| !n.is_empty()).map(str::to_lowercase);
            (!m.this_device, name.is_none(), name, m.device.to_hex())
        };
        key(a).cmp(&key(b))
    });
    let mut taken = HashSet::new();
    members
        .into_iter()
        .map(|m| {
            let npub = npub_of(&m.device);
            let label = match m.name.as_deref().and_then(services::url_label) {
                Some(l) if taken.insert(l.clone()) => l,
                Some(l) => {
                    // "npub1" then the key's own characters.
                    let tag = &npub[5..8];
                    let mut base = l;
                    base.truncate(services::MAX_LABEL - 4);
                    let tagged = format!("{}-{tag}", base.trim_end_matches('-'));
                    if taken.insert(tagged.clone()) { tagged } else { npub.clone() }
                }
                None => npub.clone(),
            };
            Entry { npub, name: m.name, label, this_device: m.this_device, online: m.online, services: m.services }
        })
        .collect()
}

/// A quick expose: a service named by its port number.
pub(crate) fn is_quick(s: &Service) -> bool {
    s.name.bytes().all(|b| b.is_ascii_digit())
}

/// Which listener a connection came in on.
#[derive(Debug, Clone, Copy)]
enum Listen {
    /// The named services' listener.
    Named,
    /// A quick expose's port number.
    Port(u16),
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
    ports: Mutex<HashMap<u16, Arc<tokio::sync::Notify>>>,
    names: Mutex<Names>,
    dir: Option<PathBuf>,
}

impl Proxy {
    /// Start listening on `127.0.0.1:port` (0: any free port).
    pub(crate) async fn start(inner: &Arc<Inner>, port: u16, dir: Option<PathBuf>) -> io::Result<Arc<Self>> {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))).await?;
        let port = listener.local_addr()?.port();
        let proxy = Arc::new(Self { port, ports: Mutex::new(HashMap::new()), names: Mutex::new(Names::default()), dir });
        spawn_accept(inner.clone(), proxy.clone(), listener, Listen::Named, None);
        proxy.refresh(inner).await;
        Ok(proxy)
    }

    /// The named services' port.
    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    /// Bring the quick exposes' port listeners in line with the members'
    /// services, and note the current URL names.
    pub(crate) async fn refresh(self: &Arc<Self>, inner: &Arc<Inner>) {
        let dir = directory(inner.device.members().await);
        self.note_names(&dir);
        let own: HashSet<u16> = dir.iter().filter(|e| e.this_device).flat_map(|e| e.services.iter().map(|s| s.port)).collect();
        let wanted: HashSet<u16> = dir
            .iter()
            .filter(|e| !e.this_device)
            .flat_map(|e| e.services.iter().filter(|s| is_quick(s) && s.kind == ServiceKind::Web).map(|s| s.port))
            .filter(|p| *p != self.port && !own.contains(p))
            .collect();
        let have: Vec<u16> = self.ports.lock().map(|m| m.keys().copied().collect()).unwrap_or_default();
        for p in &have {
            if !wanted.contains(p) {
                if let Some(stop) = self.ports.lock().ok().and_then(|mut m| m.remove(p)) {
                    stop.notify_one();
                }
            }
        }
        for p in wanted {
            if have.contains(&p) {
                continue;
            }
            match TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], p))).await {
                Ok(l) => {
                    let stop = Arc::new(tokio::sync::Notify::new());
                    if let Ok(mut m) = self.ports.lock() {
                        m.insert(p, stop.clone());
                    }
                    spawn_accept(inner.clone(), self.clone(), l, Listen::Port(p), Some(stop));
                }
                Err(e) => tracing::debug!(port = p, "quick expose port taken here, URLs use the proxy port: {e}"),
            }
        }
    }

    /// The URL of `service` of `entry` on this device, if a browser can
    /// use it.
    pub(crate) fn url(&self, entry: &Entry, service: &Service) -> Option<String> {
        if service.kind != ServiceKind::Web {
            return None;
        }
        if entry.this_device {
            return Some(format!("http://localhost:{}", service.port));
        }
        let by_port = is_quick(service) && self.ports.lock().is_ok_and(|m| m.contains_key(&service.port));
        Some(if by_port {
            format!("http://{}.localhost:{}", entry.label, service.port)
        } else {
            format!("http://{}.{}.localhost:{}", service.name, entry.label, self.port)
        })
    }

    fn names_path(&self) -> Option<PathBuf> {
        self.dir.as_ref().map(|d| d.join(NAMES_FILE))
    }

    fn load_names(&self, n: &mut Names) {
        if n.loaded {
            return;
        }
        n.loaded = true;
        if let Some(bytes) = self.names_path().and_then(|p| noscat_core::fsutil::read_secret(&p).ok()) {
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
        n.map.retain(|_, (_, at)| now.saturating_sub(*at) < RENAME_REDIRECT_SECS);
        save |= n.map.len() != before;
        if save {
            if let Some(p) = self.names_path() {
                if let Err(e) = noscat_core::fsutil::write_secret(&p, &serde_json::to_vec(&n.map).unwrap_or_default()) {
                    tracing::debug!("cannot save URL names: {e}");
                }
            }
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

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn spawn_accept(
    inner: Arc<Inner>,
    proxy: Arc<Proxy>,
    listener: TcpListener,
    listen: Listen,
    stop: Option<Arc<tokio::sync::Notify>>,
) {
    let rt = inner.rt().clone();
    rt.spawn(async move {
        loop {
            let accepted = match &stop {
                Some(stop) => tokio::select! {
                    a = listener.accept() => a,
                    () = stop.notified() => return,
                },
                None => listener.accept().await,
            };
            match accepted {
                Ok((tcp, _)) => {
                    let inner = inner.clone();
                    let proxy = proxy.clone();
                    tokio::spawn(async move {
                        if let Err(e) = handle(&inner, &proxy, tcp, listen).await {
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
    target: String,
    host: Option<String>,
    origin: Option<String>,
    referer: Option<String>,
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

/// Read one request head (through the blank line). `None` on a clean end
/// before any byte.
async fn read_head<R: AsyncBufRead + Unpin>(r: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut head = Vec::new();
    loop {
        let start = head.len();
        let n = (&mut *r).take((MAX_HEAD + 1 - head.len().min(MAX_HEAD)) as u64).read_until(b'\n', &mut head).await?;
        if n == 0 {
            if head.is_empty() {
                return Ok(None);
            }
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "connection ended inside a request head"));
        }
        if head.len() > MAX_HEAD {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "request head too long"));
        }
        let line = &head[start..];
        // Blank lines before a request line are allowed (RFC 9112, 2.2).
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
    let mut lines = text.split('\n').map(|l| l.trim_end_matches('\r'));
    let request = lines.next().ok_or("empty request")?;
    let mut parts = request.split(' ');
    let (_method, target, version) = (parts.next(), parts.next(), parts.next());
    let target = target.ok_or("bad request line")?;
    if !version.is_some_and(|v| v.starts_with("HTTP/1.")) {
        return Err("only HTTP/1.x");
    }
    let mut head = Head { target: target.to_string(), ..Head::default() };
    let mut connection_upgrade = false;
    let mut has_upgrade = false;
    for line in lines.filter(|l| !l.is_empty()) {
        let (name, value) = line.split_once(':').ok_or("bad header line")?;
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "host" => {
                if head.host.is_some() {
                    return Err("two Host headers");
                }
                head.host = Some(value.to_ascii_lowercase());
            }
            "origin" => head.origin = Some(value.to_string()),
            "referer" => head.referer = Some(value.to_string()),
            "content-length" => {
                let n = value.parse().map_err(|_| "bad Content-Length")?;
                if matches!(head.body, Body::Length(m) if m != n) {
                    return Err("conflicting Content-Length");
                }
                if head.body != Body::Chunked {
                    head.body = Body::Length(n);
                }
            }
            "transfer-encoding" => {
                if value.to_ascii_lowercase().split(',').map(str::trim).next_back() == Some("chunked") {
                    head.body = Body::Chunked;
                } else {
                    return Err("unsupported Transfer-Encoding");
                }
            }
            "connection" => connection_upgrade |= value.to_ascii_lowercase().split(',').any(|t| t.trim() == "upgrade"),
            "upgrade" => has_upgrade = true,
            _ => {}
        }
    }
    head.upgrade = connection_upgrade && has_upgrade;
    Ok(head)
}

/// Whether a request may go through: no `Origin`/`Referer`, or both from
/// a `*.localhost` URL (any port, any service of any member).
fn same_site(head: &Head) -> bool {
    let local = |url: &str| {
        let Some(rest) = url.strip_prefix("http://").or_else(|| url.strip_prefix("https://")) else {
            return false;
        };
        let host = rest.split(['/', '?', '#']).next().unwrap_or("");
        let lower = host.to_ascii_lowercase();
        let host = host_only(&lower);
        host == "localhost" || host.ends_with(".localhost")
    };
    // `Origin: null` (a sandboxed frame, a file) is not one of ours.
    head.origin.as_deref().is_none_or(local) && head.referer.as_deref().is_none_or(local)
}

/// A Host value without its port.
fn host_only(host: &str) -> &str {
    match host.rsplit_once(':') {
        Some((h, p)) if p.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => host,
    }
}

/// Copy one request's body.
async fn copy_body<R, W>(r: &mut R, w: &mut W, body: Body) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    match body {
        Body::None => Ok(()),
        Body::Length(n) => {
            let copied = tokio::io::copy(&mut (&mut *r).take(n), w).await?;
            if copied == n { Ok(()) } else { Err(io::Error::new(io::ErrorKind::UnexpectedEof, "request body cut short")) }
        }
        Body::Chunked => loop {
            let mut line = Vec::new();
            (&mut *r).take(1024).read_until(b'\n', &mut line).await?;
            if !line.ends_with(b"\n") {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "bad chunk size line"));
            }
            w.write_all(&line).await?;
            let size = std::str::from_utf8(&line)
                .ok()
                .and_then(|l| u64::from_str_radix(l.trim().split(';').next().unwrap_or("").trim(), 16).ok())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad chunk size"))?;
            if size == 0 {
                // Trailers, through the blank line.
                loop {
                    let mut t = Vec::new();
                    (&mut *r).take(MAX_HEAD as u64).read_until(b'\n', &mut t).await?;
                    if t.is_empty() {
                        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "chunked body cut short"));
                    }
                    w.write_all(&t).await?;
                    if t == b"\r\n" || t == b"\n" {
                        return Ok(());
                    }
                }
            }
            // The chunk and its CRLF.
            let n = size + 2;
            if tokio::io::copy(&mut (&mut *r).take(n), w).await? != n {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "chunk cut short"));
            }
        },
    }
}

/// Requests from the browser to the service, each one checked, until the
/// browser closes (or upgrades the connection, after which bytes pass
/// raw). The first head is already read and checked.
async fn requests<R, W>(r: &mut R, w: &mut W, first: Vec<u8>, head: Head) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let host = head.host.clone();
    let (mut raw, mut head) = (first, head);
    loop {
        w.write_all(&raw).await?;
        copy_body(r, w, head.body).await?;
        if head.upgrade {
            tokio::io::copy(r, w).await?;
            break;
        }
        let Some(next) = read_head(r).await? else { break };
        let parsed = parse_head(&next).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if parsed.host != host || !same_site(&parsed) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "a later request on the connection was refused"));
        }
        (raw, head) = (next, parsed);
    }
    w.shutdown().await
}

// ---- routing and pages ----------------------------------------------------

async fn handle(inner: &Arc<Inner>, proxy: &Arc<Proxy>, tcp: TcpStream, listen: Listen) -> io::Result<()> {
    let (rd, mut wr) = tcp.into_split();
    let mut rd = BufReader::new(rd);
    let Ok(raw) = tokio::time::timeout(HEAD_WAIT, read_head(&mut rd)).await else { return Ok(()) };
    let Some(raw) = raw? else { return Ok(()) };
    let head = match parse_head(&raw) {
        Ok(h) => h,
        Err(e) => return page(&mut wr, 400, "Bad request", &format!("<p>{}</p>", esc(e))).await,
    };
    if !same_site(&head) {
        return page(
            &mut wr,
            403,
            "Refused",
            "<p>Noscat serves members' services only to pages on <code>*.localhost</code> URLs, not to other web sites.</p>",
        )
        .await;
    }
    let dir = directory(inner.device.members().await);
    let host = head.host.clone().unwrap_or_default();
    let host_name = host_only(&host).to_string();
    let Some(sub) = host_name.strip_suffix("localhost").map(|s| s.trim_end_matches('.')) else {
        return index(&mut wr, proxy, &dir, 404, "Not a Noscat address").await;
    };
    let labels: Vec<&str> = if sub.is_empty() { Vec::new() } else { sub.split('.').collect() };
    let (service_name, device_label) = match (listen, labels.as_slice()) {
        (Listen::Named, []) => return index(&mut wr, proxy, &dir, 200, "Services").await,
        (Listen::Named, [d]) => (None, *d),
        (Listen::Named, [s, d]) => (Some(*s), *d),
        (Listen::Port(_), [d]) => (None, *d),
        _ => return index(&mut wr, proxy, &dir, 404, "Unknown address").await,
    };
    let Some(entry) = dir.iter().find(|e| e.label == device_label || e.npub == device_label) else {
        if let Some(now) = proxy.renamed(device_label, &dir) {
            let mut labels = labels.clone();
            if let Some(last) = labels.last_mut() {
                *last = &now.label;
            }
            let port = host.rsplit_once(':').map(|(_, p)| format!(":{p}")).unwrap_or_default();
            let to = format!("http://{}.localhost{port}{}", labels.join("."), head.target);
            return redirect(&mut wr, &to).await;
        }
        return index(&mut wr, proxy, &dir, 404, &format!("No member called {device_label}")).await;
    };
    let service = match (listen, service_name) {
        (Listen::Port(p), _) => entry.services.iter().find(|s| s.port == p && s.kind == ServiceKind::Web),
        (Listen::Named, Some(name)) => entry.services.iter().find(|s| s.name == name),
        (Listen::Named, None) => {
            let one = Entry { services: entry.services.clone(), ..entry.clone() };
            return index(&mut wr, proxy, std::slice::from_ref(&one), 200, &display_name(entry)).await;
        }
    };
    let Some(service) = service.cloned() else {
        let one = entry.clone();
        let what = service_name.unwrap_or("that port");
        return index(&mut wr, proxy, std::slice::from_ref(&one), 404, &format!("{} offers no service {what}", display_name(entry)))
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
        let up = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], service.port))).await?;
        let (mut up_rd, mut up_wr) = up.into_split();
        let to_service = requests(&mut rd, &mut up_wr, raw, head);
        let to_browser = async {
            tokio::io::copy(&mut up_rd, &mut wr).await?;
            wr.shutdown().await
        };
        let (a, b) = tokio::join!(to_service, to_browser);
        return a.and(b);
    }
    let (_, mut send, mut recv) = match inner.open_forward(&entry.npub, service.port).await {
        Ok(s) => s,
        Err(e) => {
            let why = if entry.online { e.to_string() } else { format!("it is offline ({e})") };
            return page(
                &mut wr,
                502,
                "Member unreachable",
                &format!("<p>Cannot reach {} on {}: {}</p>", esc(&service.name), esc(&display_name(entry)), esc(&why)),
            )
            .await;
        }
    };
    let to_service = requests(&mut rd, &mut send, raw, head);
    let to_browser = async {
        tokio::io::copy(&mut recv, &mut wr).await?;
        wr.shutdown().await
    };
    let (a, b) = tokio::join!(to_service, to_browser);
    a.and(b)
}

fn display_name(e: &Entry) -> String {
    e.name.as_deref().map(str::trim).filter(|n| !n.is_empty()).map_or_else(|| e.label.clone(), str::to_string)
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

/// A page listing `dir`'s services.
async fn index<W: AsyncWrite + Unpin>(w: &mut W, proxy: &Proxy, dir: &[Entry], status: u16, title: &str) -> io::Result<()> {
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
        body.push_str(&format!("<h2>{}{state}</h2><ul>", esc(&display_name(e))));
        for s in &e.services {
            match proxy.url(e, s) {
                Some(url) => body.push_str(&format!("<li><a href=\"{0}\">{1}</a> <small>{0}</small></li>", esc(&url), esc(&s.name))),
                None => body.push_str(&format!("<li>{} <small>TCP, port {}: forward a local port to it</small></li>", esc(&s.name), s.port)),
            }
        }
        body.push_str("</ul>");
    }
    if !any {
        body.push_str("<p>No member offers a service yet (<code>noscat expose add &lt;name&gt; &lt;port&gt;</code>).</p>");
    }
    page(w, status, title, &body).await
}

async fn page<W: AsyncWrite + Unpin>(w: &mut W, status: u16, title: &str, body: &str) -> io::Result<()> {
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
    let msg = format!("HTTP/1.1 308 Permanent Redirect\r\nlocation: {to}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
    w.write_all(msg.as_bytes()).await?;
    w.shutdown().await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(raw: &str) -> Head {
        parse_head(raw.as_bytes()).unwrap()
    }

    #[test]
    fn heads_are_parsed_for_what_matters() {
        let h = head("POST /x HTTP/1.1\r\nHost: Grafana.Pi.localhost:7080\r\nContent-Length: 5\r\nOrigin: http://grafana.pi.localhost:7080\r\n\r\n");
        assert_eq!(h.host.as_deref(), Some("grafana.pi.localhost:7080"));
        assert_eq!(h.body, Body::Length(5));
        assert!(same_site(&h));
        let h = head("GET /ws HTTP/1.1\r\nHost: a.localhost\r\nConnection: keep-alive, Upgrade\r\nUpgrade: websocket\r\n\r\n");
        assert!(h.upgrade);
        let h = head("POST / HTTP/1.1\r\nHost: a.localhost\r\nTransfer-Encoding: gzip, chunked\r\n\r\n");
        assert_eq!(h.body, Body::Chunked);
        assert!(parse_head(b"GET / HTTP/1.1\r\nHost: a\r\nHost: b\r\n\r\n").is_err());
        assert!(parse_head(b"GET / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n").is_err());
        assert!(parse_head(b"PRI * HTTP/2.0\r\n\r\n").is_err());
    }

    #[test]
    fn other_sites_are_refused() {
        let with = |extra: &str| same_site(&head(&format!("GET / HTTP/1.1\r\nHost: a.localhost\r\n{extra}\r\n")));
        assert!(with(""));
        assert!(with("Origin: http://localhost:3000\r\n"));
        assert!(with("Referer: http://other.pi.localhost:7080/page?q=1\r\n"));
        assert!(!with("Origin: https://example.com\r\n"));
        assert!(!with("Origin: null\r\n"));
        assert!(!with("Referer: https://evil.example/localhost\r\n"));
        assert!(!with("Origin: http://localhost.example.com\r\n"));
    }

    #[tokio::test]
    async fn every_request_on_a_connection_is_checked() {
        let first = "POST /a HTTP/1.1\r\nHost: s.pi.localhost:7080\r\nTransfer-Encoding: chunked\r\n\r\n";
        let rest = "3\r\nabc\r\n0\r\n\r\nGET /b HTTP/1.1\r\nHost: s.pi.localhost:7080\r\nContent-Length: 2\r\n\r\nhi";
        let mut r = BufReader::new(rest.as_bytes());
        let mut out = Vec::new();
        requests(&mut r, &mut out, first.as_bytes().to_vec(), head(first)).await.unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), format!("{first}{rest}"));

        let evil = "GET /c HTTP/1.1\r\nHost: s.pi.localhost:7080\r\nOrigin: https://evil.example\r\n\r\n";
        let mut r = BufReader::new(evil.as_bytes());
        let mut out = Vec::new();
        let err = requests(&mut r, &mut out, first.replace("Transfer-Encoding: chunked\r\n", "").into_bytes(), head("GET / HTTP/1.1\r\nHost: s.pi.localhost:7080\r\n\r\n"))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(!String::from_utf8(out).unwrap().contains("evil"));
    }
}
