//! The data plane: one FIPS endpoint per device (ADR 0002).
//!
//! This is the only module that touches the `fips_core` crate. Everything
//! above it speaks in devices (`nostr::PublicKey`), adverts (signed event
//! JSON) and service datagrams.
//!
//! Membership is admission (ADR 0005): FIPS runs with `configured_only`, and
//! [`Dataplane::set_members`] replaces the configured peer list, so a device
//! that is not a member cannot form a link or a session, and removing a
//! member cuts it off before the call returns.
//!
//! Adverts never touch public relays (ADR 0006): FIPS runs with External
//! peerfinding, the caller carries [`Dataplane::local_advert`] to the other
//! members (inside the Marmot group) and feeds theirs to
//! [`Dataplane::ingest_advert`].

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};

use fips_core::config::{NostrPeerfindingSource, PeerAddress, PeerConfig, TransportInstances};
use fips_core::{
    Config, FipsEndpoint, FipsEndpointServiceDatagram, FipsEndpointServiceReceiver, PeerIdentity,
    UdpConfig,
};
use futures_util::FutureExt;
use nostr::nips::nip19::ToBech32;
use nostr::prelude::PublicKey;

use crate::identity::Identity;

/// FIPS UDP link MTU. A relayed (transit) path carries service datagrams of
/// at most this minus 110 bytes, and QUIC needs 1200, so FIPS's own default
/// (1280, relayed limit 1170) would break every relayed stream. 1320 leaves
/// 1210 and keeps outer packets at 1348 (IPv4) / 1368 (IPv6) bytes, which
/// fits behind `PPPoE` and most tunnels. Measured in `tests/netrig`; ADR 0003.
pub const FIPS_UDP_MTU: u16 = 1320;

/// UDP socket buffer size: FIPS's defaults (16 MiB receive, 8 MiB send)
/// everywhere except the BSDs, which refuse a buffer above
/// `kern.ipc.maxsockbuf` (2 MiB by default, about 1.8 MiB usable) instead
/// of clamping it as Linux does, so the UDP transport would not start.
#[cfg(any(
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
const UDP_SOCKET_BUFFER: Option<usize> = Some(1 << 20);
#[cfg(not(any(
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
)))]
const UDP_SOCKET_BUFFER: Option<usize> = None;

/// Largest service datagram every path (direct or relayed) delivers.
pub const MAX_DATAGRAM: usize = FIPS_UDP_MTU as usize - 110;

/// Nostr kind of a FIPS overlay advert.
pub const FIPS_ADVERT_KIND: u16 = 37195;

/// Errors from the data plane.
#[derive(Debug, thiserror::Error)]
pub enum DataplaneError {
    #[error("fips: {0}")]
    Fips(String),
    #[error("advert: {0}")]
    Advert(String),
    #[error("config: {0}")]
    Config(String),
}

fn fips_err(e: impl std::fmt::Display) -> DataplaneError {
    DataplaneError::Fips(e.to_string())
}

/// How other devices can reach this one.
#[derive(Debug, Clone, Default)]
pub enum Reachability {
    /// Behind NAT (the usual case for phones and laptops). The advert says
    /// "nat" and FIPS punches holes or relays through a reachable member.
    #[default]
    BehindNat,
    /// Directly reachable (a home server with a port forward, a VPS, public
    /// IPv6). With no `external_addr`, FIPS learns the public IP by STUN and
    /// advertises it with the bound port.
    Public { external_addr: Option<SocketAddr> },
}

/// Public STUN servers: a shared mesh's fallback when it lists none of its
/// own. A private mesh never uses them.
pub const PUBLIC_STUN: [&str; 2] = [
    "stun:stun.l.google.com:19302",
    "stun:stun.cloudflare.com:3478",
];

/// Data plane settings. `Default` suits a device behind NAT.
#[derive(Debug, Clone)]
pub struct DataplaneConfig {
    /// UDP bind address. Port 0 picks one; a reachable member should use a
    /// fixed, forwarded port.
    pub bind: SocketAddr,
    pub reachability: Reachability,
    /// STUN servers (`stun:host:port`) for learning the public address.
    /// `None`: a device takes them from its mesh (see
    /// [`crate::device::effective_stun`]); a bare data plane uses
    /// [`PUBLIC_STUN`]. `Some`: exactly these, whatever the mesh says.
    pub stun_servers: Option<Vec<String>>,
    /// Find members on the same LAN by mDNS. FIPS ignores private and
    /// loopback addresses in adverts, so without this two devices on one
    /// home network only meet through NAT traversal.
    pub lan_discovery: bool,
}

impl Default for DataplaneConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([0, 0, 0, 0], 0)),
            reachability: Reachability::BehindNat,
            stun_servers: None,
            lan_discovery: true,
        }
    }
}

/// A mesh member as the data plane sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub device: PublicKey,
    /// Known UDP addresses to try directly (a home server's static address,
    /// or loopback in tests). Usually empty: addresses come from adverts.
    pub addresses: Vec<SocketAddr>,
    /// About to be added: may link, but this device relays nothing for it.
    pub pending: bool,
}

impl Member {
    #[must_use]
    pub fn new(device: PublicKey) -> Self {
        Self {
            device,
            addresses: Vec::new(),
            pending: false,
        }
    }
}

/// Link state for one member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerLink {
    pub device: PublicKey,
    /// A direct FIPS link exists. Traffic may still flow without one, relayed
    /// through another member.
    pub direct: bool,
    /// Remote transport address of the direct link.
    pub remote: Option<String>,
    pub rtt_ms: Option<u64>,
}

/// A datagram received on a service port.
#[derive(Debug)]
pub(crate) struct Datagram {
    pub from: PublicKey,
    pub data: Vec<u8>,
}

/// Receiver for one service port.
pub(crate) struct PortReceiver {
    inner: FipsEndpointServiceReceiver,
    batch: Vec<FipsEndpointServiceDatagram>,
}

impl PortReceiver {
    /// Wait for at least one datagram and append up to `max` to `out`.
    /// `None` when the data plane has shut down.
    pub(crate) async fn recv_batch(&mut self, out: &mut Vec<Datagram>, max: usize) -> Option<()> {
        self.batch.clear();
        self.inner.recv_batch_into(&mut self.batch, max).await?;
        for d in self.batch.drain(..) {
            if let Some(from) = to_device(&d.source_peer) {
                out.push(Datagram {
                    from,
                    data: d.data.as_slice().to_vec(),
                });
            }
        }
        Some(())
    }
}

/// A device that tried to link and was refused, and from where.
pub type Stranger = (PublicKey, Option<SocketAddr>);

/// One device's FIPS endpoint.
pub struct Dataplane {
    ep: Arc<FipsEndpoint>,
    device: PublicKey,
    members: RwLock<HashSet<PublicKey>>,
    /// Relays only between members (kept in step with `members`).
    relay_policy: Arc<MembersOnly>,
    live_stun: fips_core::config::LiveStunServers,
    strangers: std::sync::Mutex<Option<tokio::sync::mpsc::Receiver<Stranger>>>,
    /// What each member's last advert said.
    advertised: std::sync::Mutex<std::collections::HashMap<PublicKey, Advertised>>,
}

impl std::fmt::Debug for Dataplane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dataplane")
            .field("device", &self.device)
            .finish_non_exhaustive()
    }
}

fn to_device(p: &PeerIdentity) -> Option<PublicKey> {
    PublicKey::from_slice(&p.pubkey().serialize()).ok()
}

/// What this device relays for others: only traffic between two of its
/// members. FIPS already links only members (`configured_only`), but a
/// member that still lists a device this one removed could otherwise send
/// that device's sessions through here. The source address is the sender's
/// claim, not proven to a relay; the destination still checks who it talks
/// to ([`crate::streams`]).
#[derive(Debug)]
struct MembersOnly {
    addrs: RwLock<HashSet<fips_core::NodeAddr>>,
    /// Devices whose handshake was refused.
    refused: tokio::sync::mpsc::Sender<Stranger>,
}

impl MembersOnly {
    fn set(&self, members: &HashSet<PublicKey>) {
        let addrs = members
            .iter()
            .filter_map(to_peer)
            .map(|p| *p.node_addr())
            .collect();
        if let Ok(mut a) = self.addrs.write() {
            *a = addrs;
        }
    }
}

impl MembersOnly {
    fn has(&self, device: &PublicKey) -> bool {
        to_peer(device).is_some_and(|p| self.addrs.read().is_ok_and(|a| a.contains(p.node_addr())))
    }
}

impl fips_core::node::ForwardingPolicy for MembersOnly {
    fn admit(&self, r: &fips_core::node::ForwardingRequest<'_>) -> Option<u64> {
        let a = self.addrs.read().ok()?;
        (a.contains(&r.source) && a.contains(&r.destination)).then_some(0)
    }

    fn complete(&self, _token: u64, _outcome: fips_core::node::ForwardingOutcome) {}

    fn refused(&self, identity: &PeerIdentity, from: Option<SocketAddr>) {
        // Full means many are asking: they ask again.
        let _ = to_device(identity).map(|d| self.refused.try_send((d, from)));
    }
}

fn to_peer(device: &PublicKey) -> Option<PeerIdentity> {
    let x = secp256k1::XOnlyPublicKey::from_slice(&device.to_bytes()).ok()?;
    Some(PeerIdentity::from_pubkey(x))
}

/// The parts of an advert's content that decide whether to dial its author.
#[derive(Clone, Default, PartialEq, Eq, serde::Deserialize)]
struct Advertised {
    #[serde(default)]
    endpoints: serde_json::Value,
    #[serde(default, rename = "stunServers")]
    stun: serde_json::Value,
}

impl Advertised {
    /// Whether to dial the author now, `before` being its last advert. New
    /// endpoints always say so. New STUN servers do only while there is no
    /// direct link (they may be what was missing): they belong to the whole
    /// mesh, so every member's advert changes with them, and dialing members
    /// already linked would disturb every link in the mesh at once.
    fn dial(&self, before: Option<&Self>, linked: bool) -> bool {
        before.is_none_or(|b| b.endpoints != self.endpoints || (b.stun != self.stun && !linked))
    }
}

fn npub(device: &PublicKey) -> String {
    // ToBech32 for PublicKey is infallible.
    device.to_bech32().unwrap_or_default()
}

/// How often FIPS repeats an unchanged bloom filter or tree announcement.
const IDLE_REFRESH_SECS: u64 = 60;

impl Dataplane {
    /// Start the endpoint. No member can connect until [`Self::set_members`].
    pub async fn start(identity: &Identity, cfg: DataplaneConfig) -> Result<Self, DataplaneError> {
        if matches!(cfg.reachability, Reachability::Public { .. }) && cfg.bind.port() == 0 {
            // FIPS advertises the bound port; with port 0 it silently
            // advertises nothing.
            return Err(DataplaneError::Config(
                "a reachable device needs a fixed UDP port (bind port is 0)".into(),
            ));
        }
        // ToBech32 for SecretKey is infallible.
        let Ok(nsec) = identity.keys().secret_key().to_bech32();
        let mut config = Config::new();
        config.node.identity.nsec = Some(nsec);
        config.node.control.enabled = false;
        // By default FIPS adds routing coordinates (68 bytes in netrig) to a
        // session's first 5 packets on a relayed path, and to 5 more after
        // a lost route. That takes QUIC's full-size packets over
        // `FIPS_UDP_MTU`, and FIPS drops them: a new relayed connection then
        // took 8 to 24 s or failed. Without them, a relaying device that
        // needs coordinates asks, and gets them in a packet of their own.
        config.node.session.coords_warmup_packets = 0;
        // Idle traffic (netrig `island idle`, 0.9.0): FIPS repeats unchanged
        // bloom filters (about 1 KB each) and tree announcements to every
        // peer every 5 s, to repair a lost one. That was most of an idle
        // phone's bytes. Changes are still sent at once; only the repeat
        // of an unchanged one waits a minute.
        config.node.bloom.announce_refresh_interval_secs = IDLE_REFRESH_SECS;
        config.node.tree.announce_refresh_interval_secs = IDLE_REFRESH_SECS;
        config.node.peer_admission.configured_only = true;
        config.node.discovery.lan.enabled = cfg.lan_discovery;
        config.node.discovery.local.enabled = false;
        let nd = &mut config.node.discovery.nostr;
        nd.enabled = true;
        nd.advertise = true;
        nd.peerfinding_source = NostrPeerfindingSource::External;
        nd.advert_relays = Vec::new();
        nd.stun_servers = cfg
            .stun_servers
            .clone()
            .unwrap_or_else(|| PUBLIC_STUN.iter().map(|s| (*s).to_string()).collect());
        let live_stun = nd.live_stun_servers.clone();
        live_stun.set(nd.stun_servers.clone());
        let (public, external_addr) = match cfg.reachability {
            Reachability::BehindNat => (false, None),
            Reachability::Public { external_addr } => (true, external_addr.map(|a| a.to_string())),
        };
        // Behind NAT the advertised address comes from STUN. While there are
        // no servers (a private mesh without its own, or no mesh yet) the
        // device advertises no UDP address: it still dials the reachable
        // member, which carries its traffic, and members on its LAN still
        // find it by mDNS.
        config.transports.udp = TransportInstances::Single(UdpConfig {
            bind_addr: Some(cfg.bind.to_string()),
            mtu: Some(FIPS_UDP_MTU),
            advertise_on_nostr: Some(true),
            public: Some(public),
            answer_stun: Some(public),
            external_addr,
            recv_buf_size: UDP_SOCKET_BUFFER,
            send_buf_size: UDP_SOCKET_BUFFER,
            ..UdpConfig::default()
        });
        let (refused, strangers) = tokio::sync::mpsc::channel(16);
        let relay_policy = Arc::new(MembersOnly {
            addrs: RwLock::default(),
            refused,
        });
        // The bind future is large (about 32 KB); box it off the caller's stack.
        let ep = Box::pin(
            FipsEndpoint::builder()
                .config(config)
                .without_system_tun()
                .forwarding_policy(relay_policy.clone())
                .bind(),
        )
        .await
        .map_err(fips_err)?;
        Ok(Self {
            ep: Arc::new(ep),
            device: identity.public_key(),
            members: RwLock::new(HashSet::new()),
            relay_policy,
            live_stun,
            strangers: std::sync::Mutex::new(Some(strangers)),
            advertised: std::sync::Mutex::new(std::collections::HashMap::new()),
        })
    }

    /// This device.
    pub fn device(&self) -> PublicKey {
        self.device
    }

    /// Bound UDP addresses (useful when binding port 0).
    pub async fn local_addrs(&self) -> Result<Vec<SocketAddr>, DataplaneError> {
        self.ep.bound_udp_listen_addrs().await.map_err(fips_err)
    }

    /// Replace the member set. Devices not in it (and this device, if
    /// listed) are dropped and can no longer connect; links to removed
    /// members are torn down before this returns.
    pub async fn set_members(&self, members: &[Member]) -> Result<(), DataplaneError> {
        let mut configs = Vec::new();
        let mut set = HashSet::new();
        for m in members.iter().filter(|m| m.device != self.device) {
            if !set.insert(m.device) {
                continue;
            }
            let mut c = PeerConfig::new(npub(&m.device), "udp", "0.0.0.0:1");
            c.addresses.clear(); // the constructor requires one; we may have none
            for a in &m.addresses {
                c = c.with_address(PeerAddress::new("udp", a.to_string()));
            }
            configs.push(c);
        }
        let full: HashSet<PublicKey> = members
            .iter()
            .filter(|m| !m.pending)
            .map(|m| m.device)
            .collect();
        // Shrink the set first so adverts from removed members are refused
        // while FIPS applies the change.
        {
            let mut m = self
                .members
                .write()
                .map_err(|_| DataplaneError::Fips("member lock poisoned".into()))?;
            m.retain(|d| set.contains(d));
            self.relay_policy
                .set(&m.intersection(&full).copied().collect());
        }
        {
            let mut seen = self
                .advertised
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            seen.retain(|d, _| set.contains(d));
        }
        self.ep.update_peers(configs).await.map_err(fips_err)?;
        self.relay_policy.set(&full);
        *self
            .members
            .write()
            .map_err(|_| DataplaneError::Fips("member lock poisoned".into()))? = set;
        Ok(())
    }

    /// Devices that tried to link and were refused, each having proved its
    /// key (once, perhaps long ago: a handshake can be replayed). Taken once.
    pub fn take_strangers(&self) -> Option<tokio::sync::mpsc::Receiver<Stranger>> {
        self.strangers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// Whether `device` is a member proper, not one being added.
    pub fn is_full_member(&self, device: &PublicKey) -> bool {
        self.relay_policy.has(device)
    }

    /// Try these devices' known addresses now.
    pub async fn redial(&self, devices: &[PublicKey]) {
        let peers: Vec<PeerIdentity> = devices.iter().filter_map(to_peer).collect();
        if let Err(e) = self.ep.refresh_peer_paths(peers).await {
            tracing::debug!("redial: {e}");
        }
    }

    /// Use these STUN servers (`stun:host:port`) from now on; none: learn
    /// and advertise no public address.
    pub fn set_stun_servers(&self, servers: Vec<String>) {
        self.live_stun.set(servers);
    }

    /// Whether `device` is in the member set ([`Self::set_members`]).
    pub fn is_member(&self, device: &PublicKey) -> bool {
        self.members.read().is_ok_and(|m| m.contains(device))
    }

    /// This device's current signed advert (kind 37195) as event JSON, for
    /// delivery to the other members. `None` until FIPS has something to
    /// advertise (for a public device, until STUN has answered).
    pub async fn local_advert(&self) -> Result<Option<String>, DataplaneError> {
        use fips_nostr::JsonUtil;
        Ok(self
            .ep
            .local_nostr_discovery_advert_event()
            .await
            .map_err(fips_err)?
            .map(|e| e.as_json()))
    }

    /// Feed a member's advert (event JSON). Refuses anything that is not a
    /// kind 37195 event signed by a current member. Returns whether FIPS
    /// accepted it (an older or duplicate advert is not an error). A
    /// member's first advert, or one with changed endpoints, also triggers
    /// an immediate dial to it.
    pub async fn ingest_advert(&self, json: &str) -> Result<bool, DataplaneError> {
        use fips_nostr::JsonUtil;
        let event = fips_nostr::Event::from_json(json)
            .map_err(|e| DataplaneError::Advert(e.to_string()))?;
        if event.kind.as_u16() != FIPS_ADVERT_KIND {
            return Err(DataplaneError::Advert(format!(
                "kind {} is not an advert",
                event.kind.as_u16()
            )));
        }
        event
            .verify()
            .map_err(|e| DataplaneError::Advert(e.to_string()))?;
        let author = PublicKey::from_slice(&event.pubkey.to_bytes())
            .map_err(|e| DataplaneError::Advert(e.to_string()))?;
        if !self.is_member(&author) {
            return Err(DataplaneError::Advert("author is not a member".into()));
        }
        let said: Advertised = serde_json::from_str(&event.content).unwrap_or_default();
        let accepted = self.ep.ingest_nostr_event(event).await.map_err(fips_err)?;
        if !accepted {
            return Ok(false);
        }
        let linked = self
            .peers()
            .await?
            .iter()
            .any(|p| p.device == author && p.direct);
        // Members are usually configured before their first advert arrives,
        // so FIPS's first dial found no address and waits on its retry timer
        // (about 10 s). Dial now when a member's advertised endpoints are new
        // or changed. Not on every accepted advert: adverts are re-signed on
        // each export, and a path refresh restarts handshakes and rekeys
        // live sessions, which stalls traffic if done every few seconds.
        let dial = self.advertised.lock().is_ok_and(|mut seen| {
            let dial = said.dial(seen.get(&author), linked);
            seen.insert(author, said);
            dial
        });
        if dial && let Some(peer) = to_peer(&author) {
            self.ep
                .refresh_peer_paths(vec![peer])
                .await
                .map_err(fips_err)?;
        }
        Ok(true)
    }

    /// Direct-link state for every member FIPS knows about.
    pub async fn peers(&self) -> Result<Vec<PeerLink>, DataplaneError> {
        let peers = self.ep.peers().await.map_err(fips_err)?;
        Ok(peers
            .into_iter()
            .filter_map(|p| {
                let device = PublicKey::parse(&p.npub).ok()?;
                Some(PeerLink {
                    device,
                    direct: p.connected,
                    remote: p.transport_addr,
                    rtt_ms: p.srtt_ms,
                })
            })
            .collect())
    }

    /// Who gets what is sent to `device` next, by the route used now:
    /// `device` itself on a direct link, else the member that relays it.
    /// `None` while there is no route.
    pub async fn next_hop(&self, device: &PublicKey) -> Result<Option<PublicKey>, DataplaneError> {
        let Some(peer) = to_peer(device) else {
            return Ok(None);
        };
        let next = self
            .ep
            .resolve_next_hop(peer, None)
            .await
            .map_err(fips_err)?;
        Ok(next.and_then(|p| PublicKey::parse(&p.npub()).ok()))
    }

    /// Tell FIPS the network changed (Wi-Fi to cellular, sleep and wake):
    /// rebind sockets and re-probe paths to every member.
    pub async fn network_changed(&self) -> Result<(), DataplaneError> {
        self.ep
            .rebind_network_transports(None)
            .await
            .map_err(fips_err)?;
        let peers: Vec<PeerIdentity> = self
            .members
            .read()
            .map_err(|_| DataplaneError::Fips("member lock poisoned".into()))?
            .iter()
            .filter_map(to_peer)
            .collect();
        self.ep.refresh_peer_paths(peers).await.map_err(fips_err)?;
        Ok(())
    }

    /// Stop the endpoint.
    pub async fn shutdown(&self) -> Result<(), DataplaneError> {
        self.ep.shutdown().await.map_err(fips_err)
    }

    /// Register a service port.
    pub(crate) async fn bind_port(&self, port: u16) -> Result<PortReceiver, DataplaneError> {
        Ok(PortReceiver {
            inner: self
                .ep
                .register_service_receiver(port)
                .await
                .map_err(fips_err)?,
            batch: Vec::new(),
        })
    }

    /// Send one datagram without waiting. `false` if it could not be queued
    /// (no session yet, too large, shut down): callers treat that as loss.
    pub(crate) fn send_now(&self, to: &PublicKey, port: u16, data: Vec<u8>) -> bool {
        let Some(peer) = to_peer(to) else {
            return false;
        };
        // send_datagram has no await points inside, so it completes on the
        // first poll.
        matches!(
            self.ep.send_datagram(peer, port, port, data).now_or_never(),
            Some(Ok(()))
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(endpoint: &str, stun: &str) -> Advertised {
        serde_json::from_str(&format!(
            r#"{{"identifier":"x","version":1,"endpoints":[{{"transport":"udp","addr":"{endpoint}"}}],"stunServers":["{stun}"]}}"#
        ))
        .unwrap()
    }

    #[test]
    fn a_linked_member_is_dialed_again_only_for_new_endpoints() {
        let old = said("nat", "stun:192.0.2.1:3478");
        assert!(old.dial(None, true), "its first advert");
        assert!(
            !old.dial(Some(&old), false),
            "the same advert, signed again"
        );
        let stun = said("nat", "stun:192.0.2.2:3478");
        assert!(!stun.dial(Some(&old), true), "other STUN servers, linked");
        assert!(stun.dial(Some(&old), false), "other STUN servers, no link");
        let moved = said("192.0.2.7:41641", "stun:192.0.2.1:3478");
        assert!(moved.dial(Some(&old), true), "another address");
    }
}
