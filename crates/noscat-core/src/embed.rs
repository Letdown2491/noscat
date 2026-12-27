//! This device's own relay, and other members' relays reached
//! through the mesh. A member's relay is `ws://<npub>.noscat`: the name is
//! never resolved, [`MeshTransport`] opens a stream to that member instead.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_wsocket::Message;
use futures_util::{Sink, SinkExt as _, StreamExt as _};
use nostr::prelude::*;
use nostr_sdk::prelude::Error;
use nostr_sdk::transport::websocket::{
    DefaultWebsocketTransport, WebSocketSink, WebSocketStream, WebSocketTransport,
};
use quinn::{RecvStream, SendStream};
use tokio_tungstenite::tungstenite::Message as Ws;

use crate::streams::{Connection, Streams};

/// Group event: `content` is an npub a member is about to add.
pub const PENDING_KIND: u16 = 4455;
pub const PENDING_FOR: Duration = Duration::from_secs(15 * 60);
/// Devices being added at once.
pub const PENDING_MAX: usize = 16;
/// Group event about a removal a split may have undone: `content` is the
/// npub, `at` when it was removed, `kept` the answer that it was added again.
pub const REMOVAL_KIND: u16 = 4456;
/// Group event: a member shows its pairing code, so join requests are for it.
pub const SHOWING_KIND: u16 = 4457;
pub const SHOWING_FOR: Duration = Duration::from_secs(24 * 3600);
/// Group event: `content` is the npub of a device that calls a member, `to`
/// the member showing its code.
pub const ASKING_KIND: u16 = 4458;
const CONNECT_WAIT: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(60);

/// How long relays keep a group event of `kind`. Adverts are news: one per
/// device every two minutes for a month would be most of what is stored, and
/// of what a device back from a trip has to read.
#[must_use]
pub fn keep_for(kind: u16) -> Option<Duration> {
    match kind {
        crate::marmot::MEMBER_ADVERT_KIND => Some(Duration::from_secs(3600)),
        PENDING_KIND | ASKING_KIND => Some(PENDING_FOR),
        SHOWING_KIND => Some(SHOWING_FOR),
        _ => None,
    }
}

/// How the relay client connects: [`MeshTransport`] itself waits for the
/// member, and knows when trying is worth it.
#[must_use]
pub fn relay_options() -> nostr_sdk::prelude::RelayOptions {
    nostr_sdk::prelude::RelayOptions::default()
        .connect_timeout(Duration::from_secs(24 * 3600))
        .retry_interval(Duration::from_secs(1))
        .adjust_retry_interval(false)
}

#[must_use]
pub fn url_of(device: &PublicKey) -> String {
    format!("ws://{}.noscat", crate::npub(device))
}

#[must_use]
pub fn device_of(url: &str) -> Option<PublicKey> {
    let host = url
        .strip_prefix("ws://")?
        .split(['/', '#'])
        .next()?
        .strip_suffix(".noscat")?;
    PublicKey::parse(host).ok()
}

/// A pairing code's entry: the relay, and where its device can be reached.
#[must_use]
pub fn split_hint(hint: &str) -> (String, Option<SocketAddr>) {
    match hint.split_once('#') {
        Some((url, addr)) => (url.to_string(), addr.parse().ok()),
        None => (hint.to_string(), None),
    }
}

/// What this relay stores at most, and takes from one member in an hour.
const STORE_BYTES: u64 = 256 << 20;
const MEMBER_KB: u32 = 16 << 10;

/// What a group event was to this device. Its relay passes it on to members
/// that cannot get it elsewhere, up to so many bytes an hour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Worth {
    /// It changed the mesh: always kept.
    Change,
    Message,
    /// This device could not read it. It may be meant for others, or junk.
    Opaque,
}

/// Bytes of messages and of opaque events kept since a time.
struct Kept {
    since: Instant,
    messages: usize,
    opaque: usize,
}

impl Kept {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            messages: 0,
            opaque: 0,
        }
    }

    fn take(&mut self, worth: Worth, size: usize) -> bool {
        if self.since.elapsed() > Duration::from_secs(3600) {
            *self = Self::new();
        }
        let (used, most) = match worth {
            Worth::Change => return true,
            Worth::Message => (&mut self.messages, 16 << 20),
            Worth::Opaque => (&mut self.opaque, 4 << 20),
        };
        *used = used.saturating_add(size);
        *used <= most
    }
}

pub struct Host {
    relay: RwLock<Arc<noscat_relay::Relay>>,
    kept: Mutex<Kept>,
    serve: RwLock<noscat_relay::Embedded>,
    background: Mutex<Option<tokio::task::JoinHandle<()>>>,
    dir: PathBuf,
    me: PublicKey,
}

fn spawn_background(relay: Arc<noscat_relay::Relay>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(e) = relay.background().await {
            tracing::warn!("own relay: {e:#}");
        }
    })
}

impl Host {
    fn open_relay(dir: &Path, me: &PublicKey) -> anyhow::Result<Arc<noscat_relay::Relay>> {
        let get = |k: &str| match k {
            "RELAY_URL" => Some(url_of(me)),
            "WORKING_DIR" => Some(dir.join("relay").display().to_string()),
            _ => None,
        };
        let open = || {
            let mut config = noscat_relay::Config::from_lookup(get)?;
            config.max_store_bytes = STORE_BYTES;
            config.member_kb_per_hour = MEMBER_KB;
            config.any_clock = true;
            noscat_relay::Relay::open_embedded(config)
        };
        open().or_else(|e| {
            // Damaged, or from a newer version. The other members have what
            // was in it.
            let aside = dir.join("relay-unreadable");
            let _ = std::fs::remove_dir_all(&aside);
            std::fs::rename(dir.join("relay"), &aside)?;
            tracing::warn!(to = %aside.display(), "this device's relay starts empty, its old store is set aside: {e:#}");
            open()
        })
    }

    pub fn open(dir: &Path, me: &PublicKey) -> anyhow::Result<Self> {
        let relay = Self::open_relay(dir, me)?;
        relay.set_members([*me].into());
        let background = spawn_background(relay.clone());
        Ok(Self {
            serve: RwLock::new(noscat_relay::Embedded::new(relay.clone())),
            relay: RwLock::new(relay),
            kept: Mutex::new(Kept::new()),
            background: Mutex::new(Some(background)),
            dir: dir.to_path_buf(),
            me: *me,
        })
    }

    /// The current relay handle.
    pub fn relay(&self) -> Arc<noscat_relay::Relay> {
        self.relay.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Forget the relay store when the mesh is left or replaced, so events
    /// from an old mesh do not remain readable to a new one.
    pub async fn reset(&self) -> anyhow::Result<()> {
        if let Some(h) = self
            .background
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            h.abort();
        }
        let old = self.relay();
        old.close().await;
        let _ = std::fs::remove_dir_all(self.dir.join("relay"));
        let _ = std::fs::remove_dir_all(self.dir.join("relay-unreadable"));
        let relay = Self::open_relay(&self.dir, &self.me)?;
        relay.set_members([self.me].into());
        let serve = noscat_relay::Embedded::new(relay.clone());
        let background = spawn_background(relay.clone());
        *self.relay.write().unwrap_or_else(|p| p.into_inner()) = relay;
        *self.serve.write().unwrap_or_else(|p| p.into_inner()) = serve;
        *self.background.lock().unwrap_or_else(|p| p.into_inner()) = Some(background);
        Ok(())
    }

    /// Stop the relay and its background task.
    pub async fn close(&self) {
        if let Some(h) = self
            .background
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            h.abort();
        }
        self.relay().close().await;
    }

    /// Keep a group event for the members that cannot get it elsewhere.
    pub async fn keep(&self, e: &Event, worth: Worth) {
        if e.verify().is_err() {
            tracing::warn!("own relay: refusing an event with an invalid signature");
            return;
        }
        let size = noscat_relay::stored_size(e);
        if !self
            .kept
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take(worth, size)
        {
            return;
        }
        if let Err(err) = self.relay().keep(e).await {
            tracing::warn!("own relay: {err:#}");
        }
    }

    /// A stream a device opened to this relay. Each device gets an address
    /// of its own, so the relay's limits count per device.
    pub async fn serve(&self, from: &PublicKey, s: SendStream, r: RecvStream) {
        let serve = self.serve.read().unwrap_or_else(|p| p.into_inner()).clone();
        serve.serve(tokio::io::join(r, s), address(from)).await;
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if let Some(h) = self
            .background
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            h.abort();
        }
    }
}

fn address(d: &PublicKey) -> SocketAddr {
    let mut ip = [0u8; 16];
    ip.copy_from_slice(&d.to_bytes()[..16]);
    ip[0] = 0xfd;
    (ip, 1).into()
}

pub struct MeshTransport {
    me: PublicKey,
    host: Arc<Host>,
    streams: Arc<Streams>,
    conns: Mutex<HashMap<PublicKey, Vec<(Connection, Instant)>>>,
    /// How often each device's relay was opened.
    pub opened: tokio::sync::watch::Sender<HashMap<PublicKey, u64>>,
    /// Bumped when a member connects.
    arrived: tokio::sync::watch::Sender<u64>,
    /// Connections made here, for the client to serve the member's streams on.
    /// Queued from the start: the first are made before the client is ready.
    dialed: tokio::sync::mpsc::UnboundedSender<Connection>,
    pub to_serve: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<Connection>>>,
}

impl std::fmt::Debug for MeshTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MeshTransport")
    }
}

impl MeshTransport {
    pub fn new(me: PublicKey, host: Arc<Host>, streams: Arc<Streams>) -> Self {
        let (dialed, rx) = tokio::sync::mpsc::unbounded_channel();
        Self {
            me,
            host,
            streams,
            conns: Mutex::default(),
            opened: tokio::sync::watch::Sender::default(),
            arrived: tokio::sync::watch::channel(0).0,
            dialed,
            to_serve: Mutex::new(Some(rx)),
        }
    }

    /// Use this connection for its member's relay from now on.
    pub fn note(&self, c: Connection) {
        {
            let mut all = self.conns.lock().unwrap_or_else(|p| p.into_inner());
            let of = all.entry(c.peer).or_default();
            of.retain(|(o, _)| {
                o.inner.close_reason().is_none() && o.inner.stable_id() != c.inner.stable_id()
            });
            of.push((c, Instant::now()));
        }
        self.arrived.send_modify(|n| *n += 1);
    }

    fn live(&self, to: &PublicKey) -> Option<Connection> {
        let all = self.conns.lock().unwrap_or_else(|p| p.into_inner());
        all.get(to)?
            .iter()
            .rev()
            .find(|(c, _)| c.inner.close_reason().is_none())
            .map(|(c, _)| c.clone())
    }

    /// Forget connections of devices no longer linked.
    pub fn retain(&self, linked: &[PublicKey]) {
        self.conns
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|d, _| linked.contains(d));
        self.opened.send_if_modified(|m| {
            m.retain(|d, _| *d == self.me || linked.contains(d));
            false
        });
    }

    /// The member started anew: connections from before are dead, and would
    /// take over a minute to notice.
    pub fn restarted(&self, who: &PublicKey, ago: Duration) {
        let all = self.conns.lock().unwrap_or_else(|p| p.into_inner());
        for (c, at) in all.get(who).into_iter().flatten() {
            if at.elapsed() > ago {
                c.inner.close(0u32.into(), b"restarted");
            }
        }
    }

    /// A connection to the member, however long it takes: try now and then,
    /// and take the one it makes itself.
    async fn conn(&self, to: PublicKey) -> Connection {
        let mut arrived = self.arrived.subscribe();
        let mut wait = Duration::from_secs(2);
        loop {
            arrived.mark_unchanged();
            if let Some(c) = self.live(&to) {
                return c;
            }
            tokio::select! {
                made = self.streams.connect(to, CONNECT_WAIT) => if let Ok(c) = made {
                    self.note(c.clone());
                    let _ = self.dialed.send(c.clone());
                    return c;
                },
                // Another's, most of the time: go on with this one.
                () = async { while self.live(&to).is_none() { let _ = arrived.changed().await; } } => continue,
            }
            let _ = tokio::time::timeout(wait, arrived.changed()).await;
            wait = (wait * 2).min(RETRY_MAX);
        }
    }

    async fn open(&self, url: &Url) -> Result<(WebSocketSink, WebSocketStream), Error> {
        let to = device_of(url.as_str().trim_end_matches('/'))
            .ok_or_else(|| Error::other("only this mesh's own relays are used"))?;
        if to == self.me {
            let (near, far) = tokio::io::duplex(256 << 10);
            let serve = self
                .host
                .serve
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let me = self.me;
            tokio::spawn(async move { serve.serve(far, address(&me)).await });
            let ws = websocket(near).await?;
            self.opened.send_modify(|m| *m.entry(to).or_default() += 1);
            return Ok(ws);
        }
        let c = self.conn(to).await;
        let (s, r) = crate::apps::open_relay(&c)
            .await
            .map_err(Error::transport)?;
        let ws = websocket(tokio::io::join(r, s)).await?;
        self.opened.send_modify(|m| *m.entry(to).or_default() += 1);
        Ok(ws)
    }
}

impl WebSocketTransport for MeshTransport {
    fn support_ping(&self) -> bool {
        true
    }

    fn connect<'a>(
        &'a self,
        url: &'a Url,
        proxy: Option<SocketAddr>,
    ) -> Pin<Box<dyn Future<Output = Result<(WebSocketSink, WebSocketStream), Error>> + Send + 'a>>
    {
        if device_of(url.as_str().trim_end_matches('/')).is_none() {
            return DefaultWebsocketTransport.connect(url, proxy);
        }
        Box::pin(self.open(url))
    }
}

async fn websocket<S>(io: S) -> Result<(WebSocketSink, WebSocketStream), Error>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (ws, _) = tokio_tungstenite::client_async("ws://relay.noscat/", io)
        .await
        .map_err(Error::transport)?;
    let (tx, rx) = ws.split();
    let rx = rx.filter_map(|m| async move {
        Some(match m {
            Ok(Ws::Text(t)) => Ok(Message::Text(t.to_string())),
            Ok(Ws::Binary(b)) => Ok(Message::Binary(b.to_vec())),
            Ok(Ws::Ping(b)) => Ok(Message::Ping(b.to_vec())),
            Ok(Ws::Pong(b)) => Ok(Message::Pong(b.to_vec())),
            Ok(Ws::Close(_)) => Ok(Message::Close(None)),
            Ok(Ws::Frame(_)) => return None,
            Err(e) => Err(Error::transport(e)),
        })
    });
    Ok((
        Box::pin(Out {
            to: Box::pin(tx.sink_map_err(Error::transport)),
            broken: false,
            closing: None,
        }),
        Box::pin(rx),
    ))
}

/// How long closing waits for a connection that may be dead.
const CLOSE_WAIT: Duration = Duration::from_secs(2);

/// Converts messages on the way out, and closes in bounded time: nostr-sdk
/// reconnects only once the close is done, and one on a dead link never was.
struct Out {
    to: Pin<Box<dyn Sink<Ws, Error = Error> + Send>>,
    broken: bool,
    closing: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl Out {
    fn note(&mut self, p: Poll<Result<(), Error>>) -> Poll<Result<(), Error>> {
        self.broken |= matches!(p, Poll::Ready(Err(_)));
        p
    }
}

impl Sink<Message> for Out {
    type Error = Error;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        let p = self.to.as_mut().poll_ready(cx);
        self.note(p)
    }

    fn start_send(mut self: Pin<&mut Self>, m: Message) -> Result<(), Error> {
        let m = match m {
            Message::Text(t) => Ws::Text(t.into()),
            Message::Binary(b) => Ws::Binary(b.into()),
            Message::Ping(b) => Ws::Ping(b.into()),
            Message::Pong(b) => Ws::Pong(b.into()),
            Message::Close(_) => Ws::Close(None),
        };
        let r = self.to.as_mut().start_send(m);
        self.broken |= r.is_err();
        r
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        let p = self.to.as_mut().poll_flush(cx);
        self.note(p)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        if self.broken {
            return Poll::Ready(Ok(()));
        }
        if let Poll::Ready(r) = self.to.as_mut().poll_close(cx) {
            return Poll::Ready(r);
        }
        let wait = self
            .closing
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(CLOSE_WAIT)));
        wait.as_mut().poll(cx).map(Ok)
    }
}

/// Where members were last known to be reachable, kept across restarts:
/// with no relay outside the mesh, nobody else can tell this device.
pub const ADDRESSES: &str = "addresses.json";
/// Where members were last linked on a home network. They look for each
/// other there only once a minute, too long after every start.
pub const NEARBY: &str = "nearby.json";

pub fn load_addresses(dir: &Path, file: &str) -> HashMap<PublicKey, Vec<SocketAddr>> {
    crate::fsutil::read_json(&dir.join(file))
        .ok()
        .flatten()
        .unwrap_or_default()
}

pub fn save_addresses<S: std::hash::BuildHasher>(
    dir: &Path,
    file: &str,
    a: &HashMap<PublicKey, Vec<SocketAddr>, S>,
) {
    if let Ok(b) = serde_json::to_vec(a) {
        let _ = crate::fsutil::write_secret(&dir.join(file), &b);
    }
}

/// The public addresses in `device`'s advert (event JSON), which it signed.
pub fn advertised(json: &str, device: &PublicKey) -> Vec<SocketAddr> {
    let signed = Event::from_json(json)
        .ok()
        .filter(|e| e.pubkey == *device && e.verify().is_ok());
    let content = signed.and_then(|e| serde_json::from_str::<serde_json::Value>(&e.content).ok());
    let ends = content
        .as_ref()
        .and_then(|c| c["endpoints"].as_array())
        .into_iter()
        .flatten();
    ends.filter(|e| e["transport"] == "udp")
        .filter_map(|e| e["addr"].as_str()?.parse().ok())
        .take(4)
        .collect()
}

/// An address on a home network, which means nothing elsewhere.
#[must_use]
pub fn at_home(a: &SocketAddr) -> bool {
    match a.ip().to_canonical() {
        // 100.64.0.0/10 is for providers, but some Wi-Fi networks hand it out.
        IpAddr::V4(v) => {
            v.is_private()
                || v.is_link_local()
                || v.is_loopback()
                || (v.octets()[0] == 100 && v.octets()[1] & 0xc0 == 64)
        }
        IpAddr::V6(v) => v.is_loopback() || v.is_unique_local() || v.is_unicast_link_local(),
    }
}

/// Tests run on one computer, where nothing is on another network.
#[doc(hidden)]
pub static ANY_NETWORK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether an answer from the device at `to`, which saw this device at
/// `seen`, proves that other networks reach it.
fn proves(to: &SocketAddr, seen: &SocketAddr) -> bool {
    if ANY_NETWORK.load(std::sync::atomic::Ordering::Relaxed) {
        return true;
    }
    let same = match (to.ip().to_canonical(), seen.ip().to_canonical()) {
        (IpAddr::V4(a), IpAddr::V4(b)) => a == b,
        // Homes get a /56 or smaller, and every device its own address.
        (IpAddr::V6(a), IpAddr::V6(b)) => a.octets()[..7] == b.octets()[..7],
        _ => false,
    };
    !same && !at_home(to) && !at_home(seen)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// It answered, and this device is on another network.
    Proven,
    /// It answered someone who may be on its own network.
    Near,
    Silent,
}

/// Whether a stranger gets through to the device at `to`.
pub async fn reach(to: SocketAddr) -> Reach {
    match seen_by(to).await {
        Some(seen) if proves(&to, &seen) => Reach::Proven,
        Some(_) => Reach::Near,
        None => Reach::Silent,
    }
}

/// Ask `to` for this device's address ([STUN](https://www.rfc-editor.org/rfc/rfc8489)),
/// from a port nothing was sent to before: an answer means strangers get in.
pub async fn seen_by(to: SocketAddr) -> Option<SocketAddr> {
    let any: SocketAddr = if to.is_ipv4() {
        (std::net::Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let socket = tokio::net::UdpSocket::bind(any).await.ok()?;
    socket.connect(to).await.ok()?;
    let mut ask = [0u8; 20];
    ask[..8].copy_from_slice(&[0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42]);
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut ask[8..]);
    let mut buf = [0u8; 548];
    for _ in 0..3 {
        socket.send(&ask).await.ok()?;
        if let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(1), socket.recv(&mut buf)).await
            && let Some(seen) = seen_at(&buf[..n], &ask)
        {
            return Some(seen);
        }
    }
    None
}

/// The address in an answer to `ask` (its XOR-MAPPED-ADDRESS).
fn seen_at(answer: &[u8], ask: &[u8; 20]) -> Option<SocketAddr> {
    if answer.len() < 20 || answer[..2] != [1, 1] || answer[4..20] != ask[4..] {
        return None;
    }
    let mut rest = &answer[20..];
    loop {
        let (head, body) = rest.split_at_checked(4)?;
        let len = usize::from(u16::from_be_bytes([head[2], head[3]]));
        let value = body.get(..len)?;
        if head[..2] != [0, 0x20] {
            // Values are padded to four bytes.
            rest = body.get(len.next_multiple_of(4)..)?;
            continue;
        }
        let mask = &ask[4..20];
        let (kind, x) = value.split_at_checked(4)?;
        let port = u16::from_be_bytes([kind[2] ^ mask[0], kind[3] ^ mask[1]]);
        let ip: Vec<u8> = x.iter().zip(mask).map(|(a, m)| a ^ m).collect();
        let ip: IpAddr = match (kind[1], ip.len()) {
            (1, 4) => <[u8; 4]>::try_from(ip).ok()?.into(),
            (2, 16) => <[u8; 16]>::try_from(ip).ok()?.into(),
            _ => return None,
        };
        return Some((ip, port).into());
    }
}

/// The address this device has on its network (nothing is sent).
pub fn home_address(port: u16) -> Option<SocketAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("9.9.9.9:9").ok()?;
    Some(SocketAddr::new(s.local_addr().ok()?.ip(), port)).filter(at_home)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_address_is_found_among_other_attributes() {
        let mut ask = [7u8; 20];
        ask[..8].copy_from_slice(&[0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42]);
        let mut a = vec![1, 1, 0, 0];
        a.extend(&ask[4..]);
        assert_eq!(seen_at(&a, &ask), None, "no attributes");
        a.extend([0x80, 0x22, 0, 5, b'h', b'e', b'l', b'l', b'o', 0, 0, 0]);
        a.extend([
            0,
            0x20,
            0,
            8,
            0,
            1,
            0x13 ^ 0x21,
            0x88 ^ 0x12,
            0xcb ^ 0x21,
            0x12,
            0x71 ^ 0xa4,
            0x09 ^ 0x42,
        ]);
        assert_eq!(seen_at(&a, &ask), Some("203.0.113.9:5000".parse().unwrap()));
        assert_eq!(seen_at(&a[..a.len() - 1], &ask), None, "cut short");
        assert_eq!(seen_at(&a, &[8u8; 20]), None, "someone else's answer");
        *a.last_mut().unwrap() = 0;
        let n = a.len();
        a[n - 9] = 0xff;
        assert_eq!(seen_at(&a, &ask), None, "a length past the end");
    }

    /// A member's flood of events cannot fill this relay, nor keep out a
    /// change of the mesh.
    #[test]
    fn the_relay_takes_only_so_much_in_an_hour() {
        let mut k = Kept::new();
        assert!((0..4).all(|_| k.take(Worth::Opaque, 1 << 20)) && !k.take(Worth::Opaque, 1));
        assert!((0..16).all(|_| k.take(Worth::Message, 1 << 20)) && !k.take(Worth::Message, 1));
        assert!(k.take(Worth::Change, 64 << 20));
    }

    /// The store is a copy of what the other members have.
    #[tokio::test]
    async fn a_damaged_store_does_not_stop_the_device() {
        let d = std::env::temp_dir().join(format!(
            "noscat-store-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        let me = nostr::prelude::Keys::generate().public_key();
        drop(Host::open(&d, &me).unwrap());
        let files: Vec<_> = std::fs::read_dir(d.join("relay"))
            .unwrap()
            .map(|f| f.unwrap().path())
            .collect();
        assert!(!files.is_empty());
        for f in files {
            std::fs::write(f, vec![7u8; 8192]).unwrap();
        }
        Host::open(&d, &me).unwrap();
        assert!(d.join("relay-unreadable").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn only_another_network_proves_a_device_reachable() {
        let a = |s: &str| s.parse::<SocketAddr>().unwrap();
        let server = a("203.0.113.60:41641");
        assert!(proves(&server, &a("84.1.2.3:5000")));
        assert!(
            !proves(&server, &a("203.0.113.60:5000")),
            "through its own router"
        );
        assert!(!proves(&server, &a("10.0.0.4:5000")) && !proves(&server, &a("100.80.0.4:5000")));
        assert!(!proves(&a("192.168.1.4:41641"), &a("84.1.2.3:5000")));
        let six = a("[2001:db8:1:2::1]:41641");
        assert!(proves(&six, &a("[2001:db8:9:2::7]:5000")));
        assert!(!proves(&six, &a("[2001:db8:1:2::7]:5000")), "the same home");
    }

    #[tokio::test]
    async fn closing_a_dead_connection_ends() {
        // The other end answers the handshake, then nothing.
        let (near, far) = tokio::io::duplex(1 << 10);
        let server =
            tokio::spawn(async move { tokio_tungstenite::accept_async(far).await.unwrap() });
        let (mut tx, _rx) = websocket(near).await.unwrap();
        let _silent = server.await.unwrap();
        let full = async { while tx.send(Message::Text("x".repeat(4096))).await.is_ok() {} };
        assert!(
            tokio::time::timeout(Duration::from_secs(1), full)
                .await
                .is_err(),
            "the link took it all"
        );
        tokio::time::timeout(CLOSE_WAIT * 2, tx.close())
            .await
            .expect("closing hangs")
            .unwrap();
    }
}
