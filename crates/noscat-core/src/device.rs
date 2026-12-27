//! A running device: the mesh group on relays, wired to the data plane.
//!
//! [`Device`] owns one [`MeshGroup`], one relay connection, one
//! [`Dataplane`] and one [`Streams`]. It keeps them in step:
//! - group events (kind 445) and Welcomes (kind 1059) from relays go into
//!   the group; every roster change goes to [`Streams::retain_members`]
//!   then [`Dataplane::set_members`], so only members can reach this
//!   device;
//! - this device's FIPS advert and name go to the group as an app event
//!   on every roster change and every [`ADVERT_INTERVAL`]; members'
//!   adverts go into the data plane and the presence map;
//! - own commits are published before they are applied, and Welcomes are
//!   sent only after their commit is acknowledged (Marmot "publish before
//!   apply").
//!
//! Membership flows: [`Device::create`] starts a mesh, [`Device::invite`]
//! adds a device by its key (it must be running or have published a key
//! package), [`Device::join`] waits for an invitation from a named device,
//! [`Device::remove`] and [`Device::leave`] shrink the mesh.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use futures_util::StreamExt as _;
use nostr::prelude::{Event, Filter, Kind, PublicKey, SingleLetterTag, Timestamp};
use nostr_sdk::prelude::{
    Authenticator, Client, ClientNotification, ErrorKind as SdkErrorKind, EventId, Keys,
    RelayMessage, RelayNotification, RelayStatus, RelayUrl, ReqTarget, SignerAuthenticator,
    SubscriptionId, SyncOptions,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, RwLock, broadcast, mpsc};

use crate::dataplane::{Dataplane, DataplaneConfig, DataplaneError, Member, PeerLink};
use crate::identity::Identity;
use crate::marmot::transport::AppEvent;
use crate::marmot::{
    self, Change, GROUP_KIND, INBOX_RELAYS_KIND, KEY_PACKAGE_KIND, MEMBER_ADVERT_KIND, MemberState,
    MeshError, MeshGroup, Outgoing, RELAY_LIST_KIND,
};
use crate::relay::{self, Presence};
use crate::services::Service;
use crate::streams::{Streams, StreamsError};

mod relays;
pub use relays::MeshRelays;

/// How often a device re-sends its advert to the group. Well inside
/// [`relay::PRESENCE_TTL_SECS`].
pub const ADVERT_INTERVAL: Duration = Duration::from_secs(120);
/// How long a publish waits for relay acknowledgements per attempt.
/// How long a publish waits for the first relay to accept.
const PUBLISH_WAIT: Duration = Duration::from_secs(15);
/// Sends per relay when it is not connected (never when it is slow).
const PUBLISH_ATTEMPTS: u32 = 3;
/// How long relay setup waits for the first relay to connect.
const RELAY_CONNECT_WAIT: Duration = Duration::from_secs(10);
/// Relay lists are republished after this even when unchanged.
const RELAY_LIST_REFRESH_SECS: u64 = 7 * 24 * 3600;
/// Gift wraps carry a `created_at` randomized up to two days into the past.
const GIFT_WRAP_LOOKBACK_SECS: u64 = 3 * 24 * 60 * 60;
/// Overlap when resuming the group subscription after a restart.
/// Join requests older than this are stale (the asker stopped waiting).
const JOIN_REQUEST_TTL_SECS: u64 = 15 * 60;
/// How often a joining device repeats its join request while it waits.
const JOIN_REQUEST_REPEAT: Duration = Duration::from_secs(15);
/// Least time between adverts sent in answer to a returning member.
const ADVERT_REPLY_DEBOUNCE: Duration = Duration::from_secs(10);
const RESUME_OVERLAP_SECS: u64 = 15 * 60;
/// How often owed Welcomes are checked for a resend (each has its own
/// backoff; this is only the check).
const WELCOME_TICK: Duration = Duration::from_secs(15);
/// State that need not reach disk at once (the mesh state after app
/// messages, the relay sync point) is written this often, and on
/// shutdown.
const FLUSH_EVERY: Duration = Duration::from_secs(60);
/// NIP-77 reconciles a gap in windows this long (see
/// [`Device::reconcile_relay`]): 50 members' adverts for six hours are
/// 9000 events, under what relays build a set from.
const NEG_WINDOW_SECS: u64 = 6 * 3600;
/// The smallest window, for a relay that refuses a larger one for having
/// [`TOO_MANY`] events in it (noscat-relay's words).
const NEG_WINDOW_MIN_SECS: u64 = 60;
const TOO_MANY: &str = "too many results";
/// How far back NIP-77 catch-up looks at most (noscat-relay keeps 30 days).
const NEG_HORIZON_SECS: u64 = 35 * 24 * 3600;
/// A reply advert waits this long (plus up to a second) for other members
/// that need one, then goes once for all of them.
const ADVERT_REPLY_GATHER: Duration = Duration::from_secs(1);
/// Join requests from devices outside the mesh remembered (and reported)
/// at once, at most.
const JOIN_REQUESTS_KEEP: usize = 64;
/// New devices that call this one, taken for join requests within
/// [`JOIN_REQUEST_TTL_SECS`]: in all, and from one address.
const STRANGERS_MAX: usize = 64;
const STRANGERS_PER_ADDRESS: usize = 16;
/// How often the member whose code was scanned is told of the same one.
const STRANGER_REPEAT: Duration = Duration::from_secs(60);
/// How long a refused device must keep trying to count as asking to join.
const STRANGER_WAIT: Duration = Duration::from_secs(3);
const SYNC_FILE: &str = "relay-sync.json";
/// Members that take a list of services of their own ([`Device::takes_lists`]).
const LISTS_FILE: &str = "takes-lists.json";
/// A device that has fallen behind asks again for readmission this often
/// while it stays behind (ADR 0009).
/// Live events waiting for the handler at most (see `spawn_loop`).
const EVENT_QUEUE: usize = 8192;
const REJOIN_REPEAT: Duration = Duration::from_secs(10 * 60);
/// A member none of whose adverts has opened for this long has gone
/// quiet (two and a half advert intervals; see [`readmission_wanted`]).
const MEMBER_QUIET_SECS: u64 = 5 * 60;
/// How long each member waits for the ones before it to make an undone
/// removal again.
const REDO_STEP: Duration = Duration::from_secs(3);
/// How long a question about a removal waits for a member that knows.
const REMOVAL_WAIT: Duration = Duration::from_secs(3600);
/// How often members' relays are asked for anything missed, besides when
/// they connect.
const RECHECK_SECS: u64 = 15 * 60;
/// Members answer a rejoin request in turns, this far apart (a rank from
/// the requester's key and theirs), so they rarely commit it twice.
const REJOIN_STEP: Duration = Duration::from_secs(10);
/// A member handles one device's rejoin requests at most this often (a
/// device waiting in `join` repeats its request every 15 seconds).
const REJOIN_ANSWER_GAP: Duration = Duration::from_secs(2 * 60);
/// How long a catch-up waits for members' relays.
const SLOW_MEMBER_WAIT: Duration = Duration::from_secs(5);
const SUB_GROUP: &str = "noscat-group";
const SUB_INBOX: &str = "noscat-inbox";
/// Wait before subscribing again after an own relay refused (see
/// [`Device::on_closed`]).
const CLOSED_RETRY: Duration = Duration::from_secs(15);
/// First wait after an "auth-required" refusal: the subscription went out
/// before the login, which follows within a moment. Doubles on each
/// further refusal, up to [`CLOSED_RETRY`], so a device the relay no
/// longer admits does not hammer it.
const AUTH_RETRY: Duration = Duration::from_secs(1);
/// Other refusals back off from [`CLOSED_RETRY`], doubling up to this: a
/// relay that keeps refusing (a removed device still running, a stale
/// member list) is asked every ten minutes, not every fifteen seconds.
const CLOSED_RETRY_MAX: Duration = Duration::from_secs(600);
/// Events one catch-up query asks a relay for. Relays cap results on their
/// own (often at a few hundred, newest first); catch-up pages backwards
/// until a relay has nothing more, whatever its cap.
const CATCH_UP_PAGE: usize = 500;
/// Most pages per relay in one catch-up: a guard against a relay that
/// keeps answering, not a limit a mesh reaches (that is 100,000 events).
const CATCH_UP_MAX_PAGES: usize = 200;
/// How long a relay may stay silent after NEG-OPEN before catch-up takes
/// it for one without NIP-77 and pages instead.
const NEG_INITIAL_WAIT: Duration = Duration::from_secs(5);
/// A relay that answered without NIP-77 is asked again after this long
/// (it may have been upgraded); until then catch-up pages straight away.
const NEG_RECHECK_SECS: u64 = 24 * 3600;
/// Event ids per fetch once NIP-77 has named the missing ones.
const NEG_FETCH_BATCH: usize = 250;
/// At most this many remembered events; the oldest go first. Past it,
/// NIP-77 names the forgotten ones as missing and they are fetched again
/// (duplicates are dropped), so the bound costs traffic, not events.
const SYNC_ITEMS_MAX: usize = 5000;
/// The live group subscription starts this far before the catch-up did,
/// so nothing published meanwhile falls between the two (duplicates are
/// dropped).
const LIVE_OVERLAP_SECS: u64 = 60;

/// Errors from the device runtime.
#[derive(Debug, thiserror::Error)]
pub enum DeviceError {
    #[error(transparent)]
    Mesh(#[from] MeshError),
    #[error(transparent)]
    Dataplane(#[from] DataplaneError),
    #[error(transparent)]
    Streams(#[from] StreamsError),
    #[error(transparent)]
    Relay(#[from] relay::RelayError),
    #[error("no relay accepted the event: {0}")]
    Publish(String),
    /// None of the mesh's relays is reachable (an island): a commit (a
    /// membership or settings change) needs one, since it happens only
    /// once a relay accepted it.
    /// Holds the relays tried.
    #[error(
        "no relay reachable ({0}): changing the mesh's members or settings needs one of its relays; members this device has a link to stay reachable meanwhile"
    )]
    NoRelay(String),
    #[error("no key package found for {0}; is the device running or prepared to join?")]
    NoKeyPackage(String),
    #[error("timed out waiting for {0}")]
    Timeout(&'static str),
    #[error("{0}")]
    Other(String),
}

/// Device settings.
#[derive(Debug, Clone)]
pub struct DeviceConfig {
    /// State directory (identity lives elsewhere; see the client).
    pub dir: PathBuf,
    /// Friendly name shown to other members.
    pub name: String,
    /// This device's relays: where its key package and inbox live, and the
    /// mesh's relays when it creates one.
    pub relays: Vec<String>,
    /// The relays a pairing code named, when the device starts in order
    /// to join through them (a private mesh's). Until the join ends it
    /// uses only these, from the first moment: its key package and relay
    /// lists never reach `relays`. Ignored once in a mesh.
    pub join_relays: Vec<String>,
    pub dataplane: DataplaneConfig,
    /// Known UDP addresses for some members (a home server with a fixed
    /// address). Tried directly in addition to what adverts say.
    pub peer_addresses: HashMap<PublicKey, Vec<std::net::SocketAddr>>,
}

/// How often a computer looks at its own addresses.
const NETWORK_WATCH: Duration = Duration::from_secs(3);

/// This computer's addresses, without the ones that never carry mesh
/// traffic between machines. `None` when the system cannot say.
fn local_addresses() -> Option<std::collections::BTreeSet<std::net::IpAddr>> {
    let addrs = if_addrs::get_if_addrs().ok()?;
    Some(
        addrs
            .into_iter()
            .map(|i| i.ip())
            .filter(mesh_address)
            .collect(),
    )
}

/// Not loopback, not IPv6 link-local.
fn mesh_address(ip: &std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => !v4.is_loopback(),
        std::net::IpAddr::V6(v6) => !v6.is_loopback() && (v6.segments()[0] & 0xffc0) != 0xfe80,
    }
}

/// What a member looks like from this device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberStatus {
    pub device: PublicKey,
    /// Name from the member's latest advert.
    pub name: Option<String>,
    pub admin: bool,
    pub this_device: bool,
    /// An advert arrived within [`relay::PRESENCE_TTL_SECS`].
    pub online: bool,
    pub last_seen_secs: Option<u64>,
    /// Its latest advert says it is reachable from the internet (run with
    /// `--reachable`); every mesh needs one such member.
    pub reachable: bool,
    /// It is reachable, and a member on another network got through to it.
    pub reached: bool,
    /// Its latest advert offers control (a terminal); whether this device
    /// may use it is the member's decision.
    pub control: bool,
    /// What its latest advert says of its screen; for this device, what it
    /// offers itself.
    pub screen: crate::screen::ScreenOffer,
    /// Its latest advert says it opens services by name (Open, tag 5,
    /// from 0.10.0); older members take a forward by port.
    pub opens: bool,
    /// The services its latest advert names (for this device, what it
    /// offers); whether this device may connect is the member's decision.
    pub services: Vec<Service>,
    /// Whether it has shown up since it was added.
    pub state: MemberState,
}

/// The relay this device runs, and what it needs to reach others'.
struct Embed {
    host: Arc<crate::embed::Host>,
    transport: Arc<crate::embed::MeshTransport>,
    /// Members' last known public addresses.
    addresses: StdMutex<HashMap<PublicKey, Vec<std::net::SocketAddr>>>,
    /// Where members were last linked on a home network.
    nearby: StdMutex<HashMap<PublicKey, Vec<std::net::SocketAddr>>>,
    /// Either of these two changed.
    addresses_unsaved: std::sync::atomic::AtomicBool,
    /// Devices a member is about to add: they may use the relay, no more.
    pending: StdMutex<HashMap<PublicKey, u64>>,
    /// Who announced each of them.
    pending_by: StdMutex<HashMap<PublicKey, PublicKey>>,
    /// While joining: the mesh's devices the pairing code named.
    joining: StdMutex<HashMap<PublicKey, Vec<std::net::SocketAddr>>>,
    /// Where devices asking to join were last heard from.
    asking: StdMutex<HashMap<PublicKey, std::net::SocketAddr>>,
    /// The port this device listens on.
    port: Option<u16>,
}

/// What [`Device::invite`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Invited {
    /// A relay accepted the invitation (the Welcome). `false`: the device
    /// is added but its invitation is not delivered yet; it is resent in
    /// the background until the device shows up or
    /// [`marmot::WELCOME_DEADLINE_SECS`] pass. Either way, the member
    /// list's state says when it has joined.
    pub welcome_accepted: bool,
}

/// Something that happened on the mesh.
#[derive(Debug, Clone)]
pub enum DeviceEvent {
    /// This device joined a mesh (by invitation or by creating one).
    Joined,
    /// The member list changed.
    Roster(Vec<PublicKey>),
    /// A member's advert arrived (presence and name).
    Advert {
        device: PublicKey,
        name: Option<String>,
    },
    /// The services a member's advert names changed, or the name of a
    /// member that has some (its services' URLs change with it). This
    /// device's own list changing ([`Device::set_offered_services`]) too.
    Services { device: PublicKey },
    /// An app event of another kind from a member.
    App(AppEvent),
    /// One of this device's own commits lost a race and was undone; the
    /// add or remove it carried did not happen.
    Superseded,
    /// This device is no longer in a mesh.
    Removed,
    /// A device that is not a member asks to be invited (it scanned this
    /// device's QR and is waiting in [`Device::join`]). Only a prompt:
    /// nothing happens unless someone calls [`Device::invite`].
    /// `code`: see [`crate::pairing_code`].
    JoinRequest {
        device: PublicKey,
        name: Option<String>,
        code: String,
    },
}

/// A device that asked to join and is not a member yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingJoin {
    pub device: PublicKey,
    /// The member whose code it scanned, as far as known.
    pub to: PublicKey,
    /// The name it gave (its own claim).
    pub name: Option<String>,
    /// When it asked (unix seconds).
    pub asked_at: u64,
    /// What the device shows while it joins ([`crate::pairing_code`]).
    pub code: String,
}

#[derive(Serialize, Deserialize, Default, Clone)]
struct SyncState {
    /// Newest group event `created_at` processed.
    since: u64,
    /// Relay lists last published, by kind: the relays and when. They are
    /// republished only when the relays change or the copy gets old, not on
    /// every start (each one-shot CLI command starts the device).
    #[serde(default)]
    relay_lists: HashMap<u16, (Vec<String>, u64)>,
    /// Group events received lately, event id (hex) to `created_at`: what
    /// this device already has, for NIP-77 catch-up.
    #[serde(default)]
    items: HashMap<String, u64>,
    /// Events from before this were forgotten, there being too many: asked
    /// for what is older, relays would send all of it again.
    #[serde(default)]
    forgotten: u64,
    /// Each relay's last NIP-77 answer, by relay key: whether it reconciled,
    /// and when it was asked.
    #[serde(default)]
    nip77: HashMap<String, (bool, u64)>,
    /// When short-lived events in `items` expire: nobody has them then.
    #[serde(default)]
    expire: HashMap<String, u64>,
    /// Members that run a relay themselves (npub, hex).
    #[serde(default)]
    hosts: BTreeSet<String>,
}

impl SyncState {
    fn note(&mut self, id: String, at: u64, expires: Option<u64>) {
        // Members' relays are asked for all they keep, not only what is new:
        // an event can take days to reach one of them.
        let keep_from = now().saturating_sub(NEG_HORIZON_SECS);
        if let Some(t) = expires {
            self.expire.insert(id.clone(), t);
        }
        // Its own time, even from the future: reconciliation compares
        // ranges of the relay's (id, time) pairs with these.
        self.items.insert(id, at);
        let Self { items, expire, .. } = self;
        expire.retain(|id, t| {
            let keep = *t >= now();
            if !keep {
                items.remove(id);
            }
            keep
        });
        items.retain(|_, t| *t >= keep_from);
        if items.len() > SYNC_ITEMS_MAX {
            let mut times: Vec<u64> = items.values().copied().collect();
            times.sort_unstable();
            let cut = times[times.len() - SYNC_ITEMS_MAX];
            items.retain(|_, t| *t >= cut);
            self.forgotten = self.forgotten.max(cut);
        }
        expire.retain(|id, _| items.contains_key(id));
    }
}

struct Inner {
    embed: Embed,
    /// The mesh's devices are its relays ([`MeshGroup::built_in`]).
    built_in: std::sync::atomic::AtomicBool,
    /// No member was reached for a while: the relays the mesh had before
    /// are asked too.
    last_resort: std::sync::atomic::AtomicBool,
    /// Joining a mesh whose code names no relay: this device's are used.
    joining_open: std::sync::atomic::AtomicBool,
    /// Reachable members this device reached from another network.
    reaches: StdMutex<BTreeSet<PublicKey>>,
    /// What each member's latest advert says it reached that way.
    vouches: StdMutex<HashMap<PublicKey, BTreeSet<PublicKey>>>,
    /// Pairing codes worked out ([`crate::pairing_code`]).
    codes: Mutex<HashMap<(PublicKey, PublicKey), String>>,
    /// When each member last showed its pairing code.
    shown: StdMutex<HashMap<PublicKey, u64>>,
    /// Wakes the task that tries reachable members.
    reach_again: tokio::sync::Notify,
    /// Wakes the task that makes undone removals again.
    roster_changed: tokio::sync::Notify,
    /// One roster is applied at a time, so the newest is applied last.
    applying_roster: Mutex<()>,
    changing_relays: Mutex<()>,
    identity: Identity,
    cfg: DeviceConfig,
    group: Mutex<MeshGroup>,
    client: Client,
    dp: Arc<Dataplane>,
    streams: Arc<Streams>,
    events: broadcast::Sender<DeviceEvent>,
    presence: Presence,
    names: StdMutex<HashMap<PublicKey, String>>,
    /// This device's name: the configured one until [`Device::set_name`].
    my_name: StdMutex<String>,
    /// Members whose latest advert says they are reachable.
    reachable: StdMutex<std::collections::HashSet<PublicKey>>,
    /// Members whose latest advert offers control.
    controls: StdMutex<std::collections::HashSet<PublicKey>>,
    /// Members whose latest advert says they open services by name.
    opens: StdMutex<std::collections::HashSet<PublicKey>>,
    /// What members' latest adverts say of their screens (none: absent).
    screens: StdMutex<HashMap<PublicKey, crate::screen::ScreenOffer>>,
    /// What this device offers of its own (set by its client).
    screen_offered: StdMutex<crate::screen::ScreenOffer>,
    /// This device offers control (set by its client).
    control_offered: std::sync::atomic::AtomicBool,
    /// Services named in members' latest adverts.
    services: StdMutex<HashMap<PublicKey, Vec<Service>>>,
    /// The services members told this device alone (Services, tag 9).
    told: StdMutex<HashMap<PublicKey, Vec<Service>>>,
    /// Members whose adverts say they can be told so. Kept across restarts:
    /// until a member is known to, its services stay in the advert.
    lists: StdMutex<BTreeSet<PublicKey>>,
    /// Those of [`Self::offered`] the advert names.
    named: StdMutex<Vec<Service>>,
    /// The services this device offers (set by its client).
    offered: StdMutex<Vec<Service>>,
    /// Accept a Welcome only from this device (set by [`Device::join`]).
    expected_inviters: StdMutex<Vec<PublicKey>>,
    subscribed: StdMutex<Vec<[u8; 32]>>,
    sync: StdMutex<SyncState>,
    /// When this device last answered each returning member with its
    /// advert.
    last_reply: StdMutex<HashMap<PublicKey, std::time::Instant>>,
    /// When each member's latest advert was made, and when it came.
    advert_at: StdMutex<HashMap<PublicKey, (u64, std::time::Instant)>>,
    /// A reply advert is about to go (see [`ADVERT_REPLY_GATHER`]).
    reply_pending: std::sync::atomic::AtomicBool,
    /// An advert of this run has reached a relay: later ones no longer
    /// say `hello`. Every start says it, short ones too (a CLI command
    /// with no `up` running, the FFI's `mesh_*` helpers): the replies are
    /// how a fresh start learns the members' endpoints within a second,
    /// which a one-shot `send`, `forward` or `shell` needs. The cost is one
    /// reply advert per member per start (the 2026-11-28 audit; fine at
    /// today's mesh sizes, see the relay-only idea in the 0.9.0 plan).
    /// Built-in relays open one by one: each gets its own `hello` besides
    /// (see [`Device::spawn_relay_watcher`]).
    greeted: std::sync::atomic::AtomicBool,
    /// When this run began (Unix seconds).
    started: u64,
    /// Newest join request time per device, so relays replaying the inbox
    /// do not repeat a prompt.
    join_requests: StdMutex<HashMap<PublicKey, JoinSeen>>,
    /// Members whose rejoin request this device is answering, and since
    /// when.
    readmitting: StdMutex<HashMap<PublicKey, std::time::Instant>>,
    /// When this device last asked for readmission.
    last_rejoin: StdMutex<Option<std::time::Instant>>,
    /// When a member's relay last made this device publish a fresh key
    /// package (see [`Device::offer_fresh_key_package`]).
    last_fresh_package: StdMutex<Option<std::time::Instant>>,
    /// Digests of readmissions this device committed on its own: one that
    /// loses a race is not the user's change undone.
    auto_commits: StdMutex<std::collections::VecDeque<[u8; 32]>>,
    /// Relays this device may log in to (shared with [`OwnRelayAuth`]).
    login: Arc<StdMutex<BTreeSet<String>>>,
    /// While joining a private mesh: its relays (from the pairing code),
    /// used instead of this device's own.
    join_relays: StdMutex<Vec<String>>,
    /// Relays a resubscription after a refusal is scheduled for.
    retry_pending: StdMutex<BTreeSet<String>>,
    /// Refusals per relay since that relay last sent an event (the
    /// backoff): "auth-required" ones and the others. Another relay's
    /// events say nothing about this one.
    refusals: StdMutex<HashMap<String, Refusals>>,
    /// A catch-up is processing its events: the sync point is saved once
    /// at the end.
    batching: std::sync::atomic::AtomicBool,
    /// The sync point moved since it was last written (see [`FLUSH_EVERY`]).
    sync_unsaved: std::sync::atomic::AtomicBool,
    /// This device is publishing the commit that makes the mesh private:
    /// it logs in to the mesh's relays already, since a members-only relay
    /// takes the commit only from a logged-in member.
    going_private: std::sync::atomic::AtomicBool,
    /// One catch-up at a time.
    catching_up: Mutex<()>,
    /// One key package is signed and published at a time (see
    /// [`Device::publish_key_package`]).
    publishing_key_package: Mutex<()>,
    /// Held for reading by each file write on a blocking thread, which goes
    /// on when the task waiting for it is aborted (see [`Device::write`]).
    writing: Arc<RwLock<()>>,
}

/// A running device. Cheap to clone; stops when [`Device::shutdown`] is
/// called.
#[derive(Clone)]
pub struct Device {
    inner: Arc<Inner>,
    tasks: Arc<StdMutex<Vec<tokio::task::JoinHandle<()>>>>,
}

impl Device {
    /// Hold a spawned task until shutdown. Finished ones are dropped here:
    /// a `JoinHandle` keeps its task's allocation (sized for the whole
    /// future) alive, and retries add one every few seconds for as long as
    /// a relay refuses.
    fn keep(&self, h: tokio::task::JoinHandle<()>) {
        let mut tasks = self.tasks.lock().unwrap_or_else(|p| p.into_inner());
        tasks.retain(|t| !t.is_finished());
        tasks.push(h);
    }

    /// Write files in the state directory on a blocking thread. Aborting
    /// the task that waits here does not stop the write, so shutdown waits
    /// for it.
    async fn write<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, tokio::task::JoinError> {
        let held = self.inner.writing.clone().read_owned().await;
        tokio::task::spawn_blocking(move || {
            let _held = held;
            f()
        })
        .await
    }
}

impl std::fmt::Debug for Device {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Device")
            .field("device", &self.inner.identity.public_key().to_hex())
            .finish_non_exhaustive()
    }
}

fn now() -> u64 {
    Timestamp::now().as_secs()
}

fn save_sync(dir: &std::path::Path, s: &SyncState) {
    if let Ok(b) = serde_json::to_vec(s) {
        // Owner-only like the device's other files: it names the relays
        // and when this device last heard each event.
        let _ = crate::fsutil::write_private_atomic(&dir.join(SYNC_FILE), &b);
    }
}

/// Whether an advert made at `made` came after one made later, at `last`,
/// which came `ago`. Only for a little longer than a member goes without
/// sending one: a member whose clock was set back is heard again after that.
fn advert_late(made: u64, last: u64, ago: Duration) -> bool {
    made < last && ago < ADVERT_INTERVAL + Duration::from_secs(30)
}

/// Whether a device whose group traffic looks behind ([`MeshGroup::behind`])
/// should ask for readmission, from the age of each other member's newest
/// advert it opened (`None`: none this run). Only when someone has gone
/// quiet: a device truly behind cannot open the adverts of the members
/// that moved on, so at least one of them is always quiet, while garbage
/// posted under the mesh's routing id (anyone reading a public relay can)
/// leaves every member heard. Garbage while a member is offline still
/// asks; members on this device's branch ignore the request.
fn readmission_wanted(member_ages: &[Option<u64>]) -> bool {
    member_ages
        .iter()
        .any(|a| a.is_none_or(|secs| secs > MEMBER_QUIET_SECS))
}

/// A join request this device reported: when it was sent (as claimed,
/// never past arrival) and when it arrived.
/// A relay's refusals of this device's subscriptions (see `on_closed`).
#[derive(Debug, Default, Clone, Copy)]
struct Refusals {
    auth: u32,
    closed: u32,
}

#[derive(Debug, Clone, Copy)]
struct JoinSeen {
    sent: u64,
    received: u64,
    /// The member whose code it scanned.
    to: PublicKey,
}

/// Send `event` to one relay. Re-sends only when the relay was not
/// connected (its connection task is retrying), with a growing pause.
async fn publish_one(client: &Client, event: &Event, relay_url: &str) -> Result<(), String> {
    let mut last = String::new();
    for attempt in 0..PUBLISH_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(2 << attempt)).await;
        }
        let err = match client.send_event(event).to([relay_url]).await {
            Ok(out) if !out.success.is_empty() => {
                relay::note_relay_success(relay_url);
                return Ok(());
            }
            Ok(out) => out.failed.into_values().next().unwrap_or_default(),
            Err(e) => e.to_string(),
        };
        relay::note_relay_failure(relay_url, &err);
        if !unconnected(&err) {
            return Err(err);
        }
        last = err;
    }
    Err(last)
}

/// A publish error that says the relay was not reached (no connection, or
/// no answer), as opposed to a relay that answered and refused.
fn unconnected(err: &str) -> bool {
    let lower = err.to_lowercase();
    [
        "not connected",
        "disconnected",
        "terminated",
        "not ready",
        "connection",
        "closed",
    ]
    .iter()
    .any(|w| lower.contains(w))
}

/// Whether a failed publish reached no relay at all: every relay's error
/// (`<relay>: <error>`, joined by `; `) is a missing connection or a
/// timeout, or none answered in time.
fn reached_no_relay(e: &DeviceError) -> bool {
    let DeviceError::Publish(msg) = e else {
        return false;
    };
    msg == "no relay answered in time"
        || msg == "no relays"
        || msg.split("; ").all(|part| {
            let err = part.rsplit_once(": ").map_or(part, |(_, e)| e);
            unconnected(err)
                || err.to_lowercase().contains("timeout")
                || err.to_lowercase().contains("timed out")
        })
}

/// Most events [`FetchedFirst`] remembers, the newest seen staying.
const FETCHED_FIRST_KEEP: usize = 8192;

/// Which events the live subscriptions still owe this device.
///
/// nostr-sdk announces an event (`ClientNotification::Event`) only the
/// first time any subscription brings it. A fetch's subscription stays
/// open for a moment after its stored events, when the fetch has returned:
/// an event that came in then was announced there, in no fetch's result,
/// and the live subscription's copy was never announced. A commit lost
/// that way left the device on the old epoch. Every copy still comes as a
/// `Message`, so an event first announced on a fetch is taken, once, from
/// the live subscription.
#[derive(Default)]
struct FetchedFirst {
    ids: HashSet<EventId>,
    order: VecDeque<EventId>,
}

impl FetchedFirst {
    fn live(sub: &str) -> bool {
        sub == SUB_GROUP || sub == SUB_INBOX
    }

    /// An event announced for the first time: whether to handle it now.
    fn first(&mut self, sub: &str, event: &Event) -> bool {
        if Self::live(sub) {
            return true;
        }
        let ours = event.kind == Kind::Custom(GROUP_KIND) || event.kind == Kind::GiftWrap;
        if ours && self.ids.insert(event.id) {
            self.order.push_back(event.id);
            while self.order.len() > FETCHED_FIRST_KEEP {
                if let Some(old) = self.order.pop_front() {
                    self.ids.remove(&old);
                }
            }
        }
        false
    }

    /// Any copy of an event (the first one too, after [`Self::first`]):
    /// whether it is the live copy of one first announced on a fetch.
    fn copy(&mut self, sub: &str, id: &EventId) -> bool {
        Self::live(sub) && self.ids.remove(id)
    }
}

/// [`DeviceError::NoRelay`], naming the relays a person can do something
/// about.
fn no_relay(relays: &[String]) -> DeviceError {
    let outside: Vec<&str> = relays
        .iter()
        .filter(|r| ordinary(r))
        .map(String::as_str)
        .collect();
    DeviceError::NoRelay(if outside.is_empty() {
        "no other device of the mesh answers".into()
    } else {
        outside.join(", ")
    })
}

/// Normal form of a relay URL for comparisons (nostr-sdk adds a slash).
fn relay_key(url: &str) -> String {
    url.trim_end_matches('/').to_string()
}

/// NIP-42 login, only to relays this device treats as its mesh's own: a
/// private mesh's relays, or the relays named for joining one. Logging in
/// ties a device to its subscriptions, which public relays must never
/// learn, so every other challenge is refused.
#[derive(Debug)]
struct OwnRelayAuth {
    keys: Keys,
    allowed: Arc<StdMutex<BTreeSet<String>>>,
}

impl Authenticator for OwnRelayAuth {
    fn make_auth_event<'a>(
        &'a self,
        relay_url: &'a RelayUrl,
        challenge: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Event, nostr_sdk::prelude::Error>> + Send + 'a>,
    > {
        Box::pin(async move {
            let own = crate::embed::device_of(relay_url.as_str()).is_some()
                || self
                    .allowed
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .contains(&relay_key(relay_url.as_str()));
            if !own {
                tracing::debug!(relay = %relay_url, "not logging in: not this mesh's relay");
                return Err(nostr_sdk::prelude::Error::other(
                    "noscat logs in only to its mesh's own relays",
                ));
            }
            SignerAuthenticator::new(self.keys.clone())
                .make_auth_event(relay_url, challenge)
                .await
        })
    }
}

/// Group events for these routing ids.
fn group_filter(ids: &[[u8; 32]]) -> Filter {
    Filter::new().kind(Kind::Custom(GROUP_KIND)).custom_tags(
        SingleLetterTag::from_char('h').expect("h is a single-letter tag"),
        ids.iter().map(hex::encode),
    )
}

/// The STUN servers a device uses. An explicit list (`--stun`) always wins.
/// Then, with built-in relays, the mesh's reachable devices, `peers`, which
/// answer on their own port; then the mesh's list (`noscat.stun.v1`). A
/// shared mesh on relays without any falls back to
/// [`crate::dataplane::PUBLIC_STUN`]; so does a reachable device that was not
/// told its address and has nobody else to ask. Otherwise none: the device
/// advertises no NAT address and connects through a reachable member, and so
/// does a device in no mesh (it has nothing to advertise yet).
#[must_use]
pub fn effective_stun(explicit: Option<&[String]>, mesh: Option<&MeshStun<'_>>) -> Vec<String> {
    if let Some(list) = explicit {
        return list.to_vec();
    }
    let Some(m) = mesh else { return Vec::new() };
    let mut own: Vec<String> = Vec::new();
    if m.built_in {
        own.extend(
            m.peers
                .iter()
                .take(marmot::codec::MAX_STUN)
                .map(|a| format!("stun:{a}")),
        );
    }
    own.extend(m.listed.iter().map(|s| format!("stun:{s}")));
    let public = if m.built_in {
        m.needs_address
    } else {
        !m.private
    };
    if own.is_empty() && public {
        return crate::dataplane::PUBLIC_STUN
            .iter()
            .map(|s| (*s).to_string())
            .collect();
    }
    own
}

/// What a mesh has to say about STUN (see [`effective_stun`]).
#[derive(Debug, Default)]
pub struct MeshStun<'a> {
    pub built_in: bool,
    pub private: bool,
    /// The mesh's list.
    pub listed: &'a [String],
    /// Addresses of its reachable devices.
    pub peers: Vec<std::net::SocketAddr>,
    /// This device is reachable and was not told at which address.
    pub needs_address: bool,
}

/// `rank` orders the devices to ask, best first; `None` is not asked.
fn stun_of(
    cfg: &DeviceConfig,
    group: &MeshGroup,
    addresses: &HashMap<PublicKey, Vec<std::net::SocketAddr>>,
    me: &PublicKey,
    rank: impl Fn(&PublicKey) -> Option<u8>,
) -> Vec<String> {
    let listed = group.stun();
    let mesh = group.in_mesh().then(|| MeshStun {
        built_in: group.built_in(),
        private: group.is_private(),
        listed: &listed,
        peers: {
            let of = addresses.iter().filter(|(d, _)| *d != me);
            let mut all: Vec<_> = of
                .filter_map(|(d, a)| Some((rank(d)?, *a.first()?)))
                .collect();
            all.sort_unstable();
            all.into_iter().map(|(_, a)| a).collect()
        },
        needs_address: matches!(
            cfg.dataplane.reachability,
            crate::dataplane::Reachability::Public {
                external_addr: None
            }
        ),
    });
    effective_stun(cfg.dataplane.stun_servers.as_deref(), mesh.as_ref())
}

/// Whether `relay` is a relay outside the mesh's own devices.
#[allow(clippy::ptr_arg)] // `filter(ordinary)` over `String`s
fn ordinary(relay: &String) -> bool {
    crate::embed::device_of(relay).is_none()
}

fn union(a: &[String], b: &[String]) -> Vec<String> {
    let mut v: Vec<String> = a
        .iter()
        .chain(b)
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    v.retain(|r| marmot::codec::valid_relay_url(r));
    v
}

impl Device {
    /// Start the device: open its mesh state, bring up the data plane and
    /// streams, connect to relays and catch up.
    pub async fn start(identity: Identity, cfg: DeviceConfig) -> Result<Self, DeviceError> {
        // Phase timings at debug level, for diagnosing a slow start.
        let t0 = std::time::Instant::now();
        let phase = |what: &str| {
            tracing::debug!(
                ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX),
                "device start: {what}"
            );
        };
        let join_relays = union(&cfg.join_relays, &[]);
        std::fs::create_dir_all(&cfg.dir).map_err(|e| DeviceError::Other(e.to_string()))?;
        crate::fsutil::sweep_temp_files(&cfg.dir);
        let group = MeshGroup::open(&cfg.dir, &identity)?;
        phase("mesh state opened");
        let mut dp_cfg = cfg.dataplane.clone();
        let addresses = crate::embed::load_addresses(&cfg.dir, crate::embed::ADDRESSES);
        let stun = stun_of(&cfg, &group, &addresses, &identity.public_key(), |_| {
            Some(0)
        });
        if matches!(
            cfg.dataplane.reachability,
            crate::dataplane::Reachability::Public {
                external_addr: None
            }
        ) && stun.is_empty()
            && !group.built_in()
        {
            return Err(DeviceError::Other("a reachable device without STUN servers needs its public address (--reachable <ip:port>)".into()));
        }
        dp_cfg.stun_servers = Some(stun);
        let dp = Arc::new(Dataplane::start(&identity, dp_cfg).await?);
        phase("data plane up");
        let streams = Arc::new(Streams::start(dp.clone()).await?);
        phase("streams up");
        let my_name = cfg.name.clone();
        let lists: BTreeSet<PublicKey> =
            crate::fsutil::read_json::<Vec<String>>(&cfg.dir.join(LISTS_FILE))
                .ok()
                .flatten()
                .unwrap_or_default()
                .iter()
                .filter_map(|k| PublicKey::from_hex(k).ok())
                .collect();
        let sync: SyncState = std::fs::read(cfg.dir.join(SYNC_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let (events, _) = broadcast::channel(256);
        let login = Arc::new(StdMutex::new(BTreeSet::new()));
        let me = identity.public_key();
        let host = Arc::new(
            crate::embed::Host::open(&cfg.dir, &me)
                .map_err(|e| DeviceError::Other(format!("{e:#}")))?,
        );
        let embed = Embed {
            transport: Arc::new(crate::embed::MeshTransport::new(
                me,
                host.clone(),
                streams.clone(),
            )),
            host,
            addresses: StdMutex::new(addresses),
            nearby: StdMutex::new(crate::embed::load_addresses(&cfg.dir, crate::embed::NEARBY)),
            addresses_unsaved: std::sync::atomic::AtomicBool::new(false),
            pending: StdMutex::new(HashMap::new()),
            pending_by: StdMutex::new(HashMap::new()),
            joining: StdMutex::new(HashMap::new()),
            asking: StdMutex::new(HashMap::new()),
            port: dp
                .local_addrs()
                .await
                .ok()
                .and_then(|a| Some(a.first()?.port())),
        };
        let built_in = group.built_in();
        let client = Client::builder()
            .websocket_transport(embed.transport.clone())
            .authenticator(OwnRelayAuth {
                keys: identity.keys().clone(),
                allowed: login.clone(),
            })
            .build();
        let inner = Arc::new(Inner {
            identity,
            cfg,
            group: Mutex::new(group),
            client,
            dp,
            streams,
            events,
            presence: Presence::new(),
            names: StdMutex::new(HashMap::new()),
            my_name: StdMutex::new(my_name),
            reachable: StdMutex::new(std::collections::HashSet::new()),
            controls: StdMutex::new(std::collections::HashSet::new()),
            screens: StdMutex::new(HashMap::new()),
            screen_offered: StdMutex::default(),
            opens: StdMutex::new(std::collections::HashSet::new()),
            services: StdMutex::new(HashMap::new()),
            offered: StdMutex::new(Vec::new()),
            told: StdMutex::default(),
            lists: StdMutex::new(lists),
            named: StdMutex::default(),
            control_offered: std::sync::atomic::AtomicBool::new(false),
            expected_inviters: StdMutex::new(Vec::new()),
            subscribed: StdMutex::new(Vec::new()),
            sync: StdMutex::new(sync),
            last_reply: StdMutex::new(HashMap::new()),
            advert_at: StdMutex::new(HashMap::new()),
            reply_pending: std::sync::atomic::AtomicBool::new(false),
            greeted: std::sync::atomic::AtomicBool::new(false),
            started: now(),
            join_requests: StdMutex::new(HashMap::new()),
            readmitting: StdMutex::new(HashMap::new()),
            last_rejoin: StdMutex::new(None),
            last_fresh_package: StdMutex::new(None),
            auto_commits: StdMutex::new(std::collections::VecDeque::new()),
            login,
            join_relays: StdMutex::new(join_relays),
            retry_pending: StdMutex::new(BTreeSet::new()),
            refusals: StdMutex::new(HashMap::new()),
            batching: std::sync::atomic::AtomicBool::new(false),
            sync_unsaved: std::sync::atomic::AtomicBool::new(false),
            going_private: std::sync::atomic::AtomicBool::new(false),
            catching_up: Mutex::new(()),
            publishing_key_package: Mutex::new(()),
            writing: Arc::new(RwLock::new(())),
            embed,
            built_in: std::sync::atomic::AtomicBool::new(built_in),
            last_resort: std::sync::atomic::AtomicBool::new(false),
            joining_open: std::sync::atomic::AtomicBool::new(false),
            reaches: StdMutex::new(BTreeSet::new()),
            vouches: StdMutex::new(HashMap::new()),
            codes: Mutex::new(HashMap::new()),
            shown: StdMutex::new(HashMap::new()),
            reach_again: tokio::sync::Notify::new(),
            roster_changed: tokio::sync::Notify::new(),
            applying_roster: Mutex::new(()),
            changing_relays: Mutex::new(()),
        });
        let dev = Self {
            inner,
            tasks: Arc::new(StdMutex::new(Vec::new())),
        };
        dev.keep(tokio::spawn({
            let relay = dev.inner.embed.host.relay.clone();
            async move {
                if let Err(e) = relay.background().await {
                    tracing::warn!("own relay: {e:#}");
                }
            }
        }));
        // Links to members can be made while the relays are tried.
        dev.apply_roster_at_start().await?;
        dev.spawn_loop();
        dev.sync_relays(true).await;
        phase("relays connected and caught up");
        dev.apply_roster_at_start().await?;
        phase("roster applied");
        // In the background: a slow relay must not hold up the start.
        let d = dev.clone();
        let h = tokio::spawn(async move { d.publish_profile().await });
        dev.tasks.lock().unwrap_or_else(|p| p.into_inner()).push(h);
        dev.watch_network();
        dev.spawn_advert_ticker();
        dev.spawn_relay_watcher();
        dev.spawn_removal_redoer();
        dev.spawn_stranger_watcher();
        dev.spawn_welcome_resender();
        dev.spawn_flusher();
        dev.spawn_reach_checker();
        dev.spawn_switcher();
        dev.spawn_last_resort();
        Ok(dev)
    }

    /// This device's key.
    #[must_use]
    pub fn device(&self) -> PublicKey {
        self.inner.identity.public_key()
    }

    /// The data plane (link state, network changes).
    #[must_use]
    pub fn dataplane(&self) -> &Arc<Dataplane> {
        &self.inner.dp
    }

    /// Watch this computer's addresses: paths made from addresses that are
    /// gone would take a minute or two to time out. Phones are told by
    /// their system instead, which costs no wakeups.
    fn watch_network(&self) {
        if cfg!(any(target_os = "android", target_os = "ios")) {
            return;
        }
        let dev = self.clone();
        self.keep(tokio::spawn(async move {
            let mut last = tokio::task::spawn_blocking(local_addresses)
                .await
                .ok()
                .flatten();
            loop {
                tokio::time::sleep(NETWORK_WATCH).await;
                let Ok(Some(now)) = tokio::task::spawn_blocking(local_addresses).await else {
                    continue;
                };
                if last.as_ref().is_some_and(|l| *l != now) {
                    tracing::info!("this computer's addresses changed");
                    if let Err(e) = dev.network_changed().await {
                        tracing::debug!("network change: {e}");
                    }
                }
                last = Some(now);
            }
        }));
    }

    /// The network changed (Wi-Fi to mobile data, sleep and wake). Computers
    /// notice a change of address themselves.
    pub async fn network_changed(&self) -> Result<(), DeviceError> {
        self.inner.dp.network_changed().await?;
        self.inner.reach_again.notify_one();
        Ok(())
    }

    /// QUIC streams to members.
    #[must_use]
    pub fn streams(&self) -> &Arc<Streams> {
        &self.inner.streams
    }

    /// Mesh events from now on.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<DeviceEvent> {
        self.inner.events.subscribe()
    }

    pub async fn in_mesh(&self) -> bool {
        self.inner.group.lock().await.in_mesh()
    }

    /// The mesh name, if in a mesh.
    pub async fn mesh_name(&self) -> Option<String> {
        self.inner.group.lock().await.name().ok()
    }

    /// Whether `device`'s latest advert says it opens services by name.
    #[must_use]
    pub fn opens_by_name(&self, device: &PublicKey) -> bool {
        self.inner.opens.lock().is_ok_and(|r| r.contains(device))
    }

    /// Whether `device` can be told services on its own connection
    /// (Services, tag 9), by its latest advert.
    #[must_use]
    pub fn takes_lists(&self, device: &PublicKey) -> bool {
        self.inner.lists.lock().is_ok_and(|l| l.contains(device))
    }

    /// `device` told this one which services it may use besides those its
    /// advert names.
    pub fn told_services(&self, device: PublicKey, services: Vec<Service>) {
        let changed = {
            let mut t = self
                .inner
                .told
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let changed = t.get(&device).map_or(&[][..], Vec::as_slice) != services.as_slice();
            if services.is_empty() {
                t.remove(&device);
            } else {
                t.insert(device, services);
            }
            changed
        };
        if changed {
            let _ = self.inner.events.send(DeviceEvent::Services { device });
        }
    }

    fn note_takes_lists(&self, device: PublicKey, takes: bool) {
        let all: Vec<String> = {
            let mut l = self
                .inner
                .lists
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let changed = if takes {
                l.insert(device)
            } else {
                l.remove(&device)
            };
            if !changed {
                return;
            }
            l.iter().map(PublicKey::to_hex).collect()
        };
        if let Ok(b) = serde_json::to_vec(&all)
            && let Err(e) =
                crate::fsutil::write_private_atomic(&self.inner.cfg.dir.join(LISTS_FILE), &b)
        {
            tracing::warn!("cannot save who takes lists of services: {e}");
        }
    }

    /// The members with presence.
    pub async fn members(&self) -> Vec<MemberStatus> {
        let infos = self.inner.group.lock().await.members().unwrap_or_default();
        // Before the names: see `on_advert`.
        let mut services = self
            .inner
            .services
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        for (device, told) in self
            .inner
            .told
            .lock()
            .map(|t| t.clone())
            .unwrap_or_default()
        {
            let all = services.entry(device).or_default();
            for s in told {
                if !all.iter().any(|a| a.name == s.name) {
                    all.push(s);
                }
            }
        }
        let names = self
            .inner
            .names
            .lock()
            .map(|n| n.clone())
            .unwrap_or_default();
        let reachable = self
            .inner
            .reachable
            .lock()
            .map(|r| r.clone())
            .unwrap_or_default();
        let screens = self
            .inner
            .screens
            .lock()
            .map(|r| r.clone())
            .unwrap_or_default();
        let controls = self
            .inner
            .controls
            .lock()
            .map(|r| r.clone())
            .unwrap_or_default();
        let opens = self
            .inner
            .opens
            .lock()
            .map(|r| r.clone())
            .unwrap_or_default();
        let offered = self.offered_services();
        infos
            .into_iter()
            .map(|m| {
                let hex = m.device.to_hex();
                let name = if m.this_device {
                    Some(self.name())
                } else {
                    names.get(&m.device).cloned()
                };
                MemberStatus {
                    device: m.device,
                    name,
                    admin: m.admin,
                    this_device: m.this_device,
                    online: m.this_device || self.inner.presence.is_online(&hex),
                    last_seen_secs: if m.this_device {
                        Some(0)
                    } else {
                        self.inner.presence.age_secs(&hex)
                    },
                    reachable: if m.this_device {
                        self.is_reachable()
                    } else {
                        reachable.contains(&m.device)
                    },
                    reached: self.was_reached(&m.device),
                    screen: if m.this_device {
                        self.screen_offered()
                    } else {
                        screens.get(&m.device).copied().unwrap_or_default()
                    },
                    control: if m.this_device {
                        self.control_offered()
                    } else {
                        controls.contains(&m.device)
                    },
                    opens: m.this_device || opens.contains(&m.device),
                    services: if m.this_device {
                        offered.clone()
                    } else {
                        services.get(&m.device).cloned().unwrap_or_default()
                    },
                    state: m.state,
                }
            })
            .collect()
    }

    /// Link state for members.
    pub async fn peers(&self) -> Result<Vec<PeerLink>, DeviceError> {
        Ok(self.inner.dp.peers().await?)
    }

    /// The member that data to `device` goes to next: itself, or the one
    /// that relays it. `None` while there is no route.
    pub async fn next_hop(&self, device: &PublicKey) -> Result<Option<PublicKey>, DeviceError> {
        Ok(self.inner.dp.next_hop(device).await?)
    }

    // ---- relays --------------------------------------------------------

    /// Whether the mesh's devices are its relays. Until then both those and
    /// the relays it had before are used.
    #[must_use]
    pub fn built_in(&self) -> bool {
        self.inner
            .built_in
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The relays this device uses. With built-in relays: its own and the
    /// other members', and the relays the mesh had before while no member
    /// can be reached. On a mesh that has not switched: a private mesh's
    /// own only, otherwise this device's plus the mesh's, and the members'
    /// that run one. While joining: those the pairing code named, or, when
    /// it named none, this device's. Otherwise just its own.
    async fn all_relays(&self) -> Vec<String> {
        let own = vec![crate::embed::url_of(&self.device())];
        let (members, group, private, built_in) = {
            let g = self.inner.group.lock().await;
            if !g.in_mesh() {
                drop(g);
                let joining = self
                    .inner
                    .join_relays
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                if !joining.is_empty() {
                    return if joining.iter().any(ordinary) {
                        union(&joining, &[])
                    } else {
                        union(&own, &joining)
                    };
                }
                return if self
                    .inner
                    .joining_open
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    union(&self.inner.cfg.relays, &[])
                } else {
                    own
                };
            }
            let held = g.held_out();
            let members: Vec<PublicKey> = g
                .members()
                .unwrap_or_default()
                .iter()
                .map(|m| m.device)
                .filter(|d| !held.contains(d))
                .collect();
            // The group's own word, not `self.built_in()`: that one follows a
            // moment after a mesh is created or joined, and the public relays
            // would be added in between.
            (
                members,
                g.relays().unwrap_or_default(),
                g.is_private(),
                g.built_in(),
            )
        };
        let hosts: Vec<String> = {
            let s = self.inner.sync.lock().unwrap_or_else(|p| p.into_inner());
            members
                .iter()
                .filter(|d| built_in || s.hosts.contains(&d.to_hex()))
                .map(crate::embed::url_of)
                .collect()
        };
        let mut all = union(&own, &hosts);
        if !built_in {
            all = union(&all, &group);
            if !private {
                all = union(&all, &self.inner.cfg.relays);
            }
        } else if self
            .inner
            .last_resort
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            all = union(&all, &group);
        }
        all
    }

    /// Relays outside the mesh this device logs in to (NIP-42): a private
    /// mesh's, or the ones it is joining a private mesh through. None
    /// otherwise. It always logs in to members' own.
    async fn login_relays(&self) -> Vec<String> {
        let (group, private) = {
            let g = self.inner.group.lock().await;
            (g.relays().unwrap_or_default(), g.is_private())
        };
        if private
            || self
                .inner
                .going_private
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            return group;
        }
        if group.is_empty() {
            return self
                .inner
                .join_relays
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
        }
        Vec::new()
    }

    /// [`Self::apply_roster`], tried again when the data plane is too busy
    /// to answer in time (a slow or overloaded machine): that must not stop
    /// the device from starting.
    async fn apply_roster_at_start(&self) -> Result<(), DeviceError> {
        let mut tries = 0;
        loop {
            match self.apply_roster().await {
                Err(e) if tries < 3 && e.to_string().contains("timed out") => {
                    tries += 1;
                    tracing::warn!("applying the roster: {e}; trying again");
                }
                r => return r,
            }
        }
    }

    /// Whether every other member runs a relay itself.
    async fn all_hosts(&self) -> bool {
        let me = self.device();
        let members = self.inner.group.lock().await.members().unwrap_or_default();
        let s = self.inner.sync.lock().unwrap_or_else(|p| p.into_inner());
        members
            .iter()
            .all(|m| m.device == me || s.hosts.contains(&m.device.to_hex()))
    }

    /// Whether `relay` having an event means the mesh can have it. On a mesh
    /// that has not switched, this device's own relay proves nothing, and a
    /// member's only once no member depends on the relays outside.
    fn counts(&self, relay: &str, outside: bool, all_hosts: bool) -> bool {
        self.built_in()
            || !outside
            || crate::embed::device_of(relay).is_none()
            || all_hosts && !self.is_own(relay)
    }

    /// Where this device's key package and relay lists go: its own relays,
    /// or only the private mesh's (or the one being joined).
    async fn profile_relays(&self) -> Vec<String> {
        let all = self.all_relays().await;
        if !all.iter().any(ordinary) {
            return all;
        }
        let mine = if !self.built_in() && self.login_relays().await.is_empty() {
            self.inner.cfg.relays.clone()
        } else {
            all
        };
        mine.into_iter().filter(ordinary).collect()
    }

    /// Bring the relay pool in line with [`Self::all_relays`]: add the
    /// missing relays, drop the others (a private mesh must not keep its
    /// subscriptions on public relays), and reconnect relays whose login
    /// permission changed, so they challenge again. Subscriptions are
    /// (re)sent when anything changed or `force` is set: new relays do not
    /// inherit them.
    async fn sync_relays(&self, force: bool) {
        // Two at a time could undo each other's: the later list holds.
        let turn = self.inner.changing_relays.lock().await;
        let want = self.all_relays().await;
        let login: BTreeSet<String> = self
            .login_relays()
            .await
            .iter()
            .map(|r| relay_key(r))
            .collect();
        let flipped: BTreeSet<String> = {
            let mut cur = self.inner.login.lock().unwrap_or_else(|p| p.into_inner());
            let flipped = cur.symmetric_difference(&login).cloned().collect();
            *cur = login;
            flipped
        };
        let wanted: BTreeSet<String> = want.iter().map(|r| relay_key(r)).collect();
        let mut changed = force;
        let have: Vec<String> = self
            .inner
            .client
            .relays()
            .await
            .keys()
            .map(|u| relay_key(u.as_str()))
            .collect();
        for r in &have {
            if !wanted.contains(r) || flipped.contains(r) {
                if let Err(e) = self.inner.client.remove_relay(r.as_str()).force().await {
                    tracing::warn!(relay = %r, "cannot drop relay: {e}");
                }
                changed = true;
            }
        }
        changed |= wanted.iter().any(|r| !have.contains(r));
        self.add_relays(&want).await;
        drop(turn);
        self.ensure_relays(&want).await;
        if changed {
            self.subscribe_inbox().await;
            self.resubscribe_group(true).await;
        }
    }

    /// Add the relays this device does not have yet and wait (up to
    /// [`RELAY_CONNECT_WAIT`]) until one of `relays` is connected. Each relay
    /// gets nostr-sdk's connection task, which keeps retrying for the life of
    /// the device (10 seconds, backing off to a minute), so a relay that is
    /// down at start joins later and a dropped one comes back.
    async fn ensure_relays(&self, relays: &[String]) {
        self.add_relays(relays).await;
        self.wait_for_relay(relays).await;
    }

    async fn add_relays(&self, relays: &[String]) {
        let have: BTreeSet<String> = self
            .inner
            .client
            .relays()
            .await
            .keys()
            .map(|u| u.as_str().trim_end_matches('/').to_string())
            .collect();
        for r in relays {
            if have.contains(r.trim_end_matches('/')) {
                continue;
            }
            let mut add = self.inner.client.add_relay(r.as_str());
            if !ordinary(r) {
                add = add.opts(crate::embed::relay_options());
            }
            if let Err(e) = add.await {
                tracing::warn!(relay = %r, "cannot add relay: {e}");
                continue;
            }
            if let Err(e) = self.inner.client.connect_relay(r.as_str()).await {
                tracing::warn!(relay = %r, "relay connect failed: {e}");
            }
        }
    }

    async fn wait_for_relay(&self, relays: &[String]) {
        // This device's own is always up, and says nothing about the others.
        let outside = relays.iter().any(ordinary);
        let wanted: BTreeSet<&str> = relays
            .iter()
            .filter(|r| self.built_in() || !outside || ordinary(r))
            .map(|r| r.trim_end_matches('/'))
            .collect();
        let deadline = tokio::time::Instant::now() + RELAY_CONNECT_WAIT;
        loop {
            let up = self.inner.client.relays().await.iter().any(|(u, r)| {
                wanted.contains(u.as_str().trim_end_matches('/'))
                    && r.status() == RelayStatus::Connected
            });
            if up || tokio::time::Instant::now() >= deadline {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Fail at once, with [`DeviceError::NoRelay`], when none of this
    /// device's relays is connected (after waiting up to
    /// [`RELAY_CONNECT_WAIT`] for one): on an island a membership change
    /// cannot happen, and publishing would only wait out [`PUBLISH_WAIT`]
    /// for an error that names no cause.
    async fn require_relay(&self) -> Result<(), DeviceError> {
        let relays = self.all_relays().await;
        self.ensure_relays(&relays).await;
        let (outside, hosts) = (relays.iter().any(ordinary), self.all_hosts().await);
        let wanted: BTreeSet<String> = relays
            .iter()
            .filter(|r| self.counts(r, outside, hosts))
            .map(|r| relay_key(r))
            .collect();
        let up = self.inner.client.relays().await.iter().any(|(u, r)| {
            r.status() == RelayStatus::Connected && wanted.contains(&relay_key(u.as_str()))
        });
        if up { Ok(()) } else { Err(no_relay(&relays)) }
    }

    /// Publish to `relays`; succeeds on the first relay that accepts it and
    /// [`Self::counts`].
    /// Each relay is sent to on its own task: the call returns as soon as one
    /// accepts (or every relay has answered, or [`PUBLISH_WAIT`] passes),
    /// and slower relays finish in the background. A relay is sent the event
    /// again only when it was not connected; one that is merely slow to
    /// answer is never re-sent to, and a rejection is final.
    async fn publish(&self, event: &Event, relays: &[String]) -> Result<(), DeviceError> {
        let (outside, members): (Vec<String>, Vec<String>) =
            union(relays, &[]).into_iter().partition(ordinary);
        let mut relays = if outside.is_empty() {
            outside
        } else {
            relay::healthy_relays(&outside)
        };
        // A member whose relay is away asks the others when it is back.
        let up = self.connected().await;
        relays.extend(
            members
                .into_iter()
                .filter(|r| up.contains(&relay_key(r)) || self.is_own(r)),
        );
        let has_outside = relays.iter().any(ordinary);
        let hosts = self.all_hosts().await;
        if relays.is_empty() {
            return Err(DeviceError::Publish("no relays".into()));
        }
        self.ensure_relays(&relays).await;
        let (tx, mut rx) = tokio::sync::mpsc::channel(relays.len());
        for r in relays {
            let client = self.inner.client.clone();
            let event = event.clone();
            let tx = tx.clone();
            tokio::spawn(async move {
                let res = publish_one(&client, &event, &r).await;
                let _ = tx.send((r, res)).await;
            });
        }
        drop(tx);
        let first = async {
            let mut errors = Vec::new();
            while let Some((r, res)) = rx.recv().await {
                match res {
                    Ok(()) if self.counts(&r, has_outside, hosts) => return Ok(()),
                    Ok(()) => {}
                    Err(e) => errors.push(format!("{r}: {e}")),
                }
            }
            Err(errors.join("; "))
        };
        match tokio::time::timeout(PUBLISH_WAIT, first).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(DeviceError::Publish(e)),
            Err(_) => Err(DeviceError::Publish("no relay answered in time".into())),
        }
    }

    /// The relays connected now, by key.
    async fn connected(&self) -> BTreeSet<String> {
        let all = self.inner.client.relays().await;
        all.iter()
            .filter(|(_, r)| r.status() == RelayStatus::Connected)
            .map(|(u, _)| relay_key(u.as_str()))
            .collect()
    }

    fn is_own(&self, relay: &str) -> bool {
        relay_key(relay) == crate::embed::url_of(&self.device())
    }

    async fn fetch(&self, filter: Filter, relays: &[String]) -> Vec<Event> {
        let relays = union(relays, &[]);
        self.ensure_relays(&relays).await;
        let up = self.connected().await;
        let each = up.iter().map(|r| {
            let wait = if ordinary(r) {
                relay::FETCH_WAIT
            } else {
                Duration::from_secs(5)
            };
            self.inner
                .client
                .fetch_events(ReqTarget::single(r.as_str(), [filter.clone()]))
                .timeout(wait)
        });
        let found =
            futures_util::future::join_all(each.map(std::future::IntoFuture::into_future)).await;
        let mut all: HashMap<EventId, Event> = HashMap::new();
        for f in found {
            match f {
                Ok(evs) => all.extend(evs.into_iter().map(|e| (e.id, e))),
                Err(e) => tracing::debug!("fetch: {e}"),
            }
        }
        all.into_values().collect()
    }

    /// Relay lists (when they changed or got old) and, outside a mesh, a
    /// key package, so others can invite this device.
    async fn publish_profile(&self) {
        self.publish_relay_lists().await;
        if !self.in_mesh().await
            && let Err(e) = self.publish_key_package().await
        {
            tracing::warn!("key package not published: {e}");
        }
    }

    /// Say where this device takes invitations.
    async fn publish_relay_lists(&self) {
        let keys = self.inner.identity.keys();
        let relays = self.profile_relays().await;
        // Members' own relays need no list: they are where the members are.
        let lists: &[u16] = if relays.iter().any(ordinary) {
            &[INBOX_RELAYS_KIND, RELAY_LIST_KIND]
        } else {
            &[]
        };
        let mut sorted = relays.clone();
        sorted.sort();
        for &kind in lists {
            let fresh = {
                let s = self.inner.sync.lock().unwrap_or_else(|p| p.into_inner());
                s.relay_lists.get(&kind).is_some_and(|(r, at)| {
                    *r == sorted && now().saturating_sub(*at) < RELAY_LIST_REFRESH_SECS
                })
            };
            if fresh {
                continue;
            }
            match marmot::transport::relay_list_event(keys, kind, &relays) {
                Ok(ev) => match self.publish(&ev, &relays).await {
                    Ok(()) => {
                        let mut s = self.inner.sync.lock().unwrap_or_else(|p| p.into_inner());
                        s.relay_lists.insert(kind, (sorted.clone(), now()));
                        self.inner
                            .sync_unsaved
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    Err(e) => tracing::warn!(kind, "relay list not published: {e}"),
                },
                Err(e) => tracing::warn!("relay list: {e}"),
            }
        }
    }

    /// Ask the relays to drop this device's published key package (NIP-09,
    /// by its slot): after a join it is used up, and a copy left on a relay
    /// would let a member re-invite this device with a package it can no
    /// longer open. Best effort; members refuse a used package anyway.
    async fn delete_key_package(&self) {
        let slot = self.inner.group.lock().await.key_package_slot().to_string();
        let ev = match marmot::transport::key_package_deletion(self.inner.identity.keys(), &slot) {
            Ok(ev) => ev,
            Err(e) => {
                tracing::warn!("key package deletion: {e}");
                return;
            }
        };
        let relays = union(&self.profile_relays().await, &self.all_relays().await);
        if let Err(e) = self.publish(&ev, &relays).await {
            tracing::info!("used key package not deleted from the relays: {e}");
        }
    }

    /// Publish a fresh key package (done automatically while not in a
    /// mesh; exposed so a joiner can refresh it). One at a time, from
    /// signing to the relays' answer: each replaces the one before, and a
    /// relay refuses one older than the one it has. The start's and
    /// `join`'s could overtake each other, and `join` then failed.
    pub async fn publish_key_package(&self) -> Result<(), DeviceError> {
        let _one = self.inner.publishing_key_package.lock().await;
        let ev = self.inner.group.lock().await.key_package_event()?;
        let relays = self.profile_relays().await;
        self.publish(&ev, &relays).await
    }

    // ---- subscriptions -------------------------------------------------

    async fn subscribe_inbox(&self) {
        let filter = Filter::new()
            .kind(Kind::GiftWrap)
            .pubkey(self.device())
            .since(Timestamp::from_secs(
                now().saturating_sub(GIFT_WRAP_LOOKBACK_SECS),
            ));
        if let Err(e) = self
            .inner
            .client
            .subscribe(filter)
            .with_id(SubscriptionId::new(SUB_INBOX))
            .await
        {
            tracing::warn!("inbox subscription failed: {e}");
        }
    }

    /// (Re)subscribe to group events when the routing ids change.
    async fn resubscribe_group(&self, force: bool) {
        let ids = self.inner.group.lock().await.routing_ids();
        {
            let mut cur = self
                .inner
                .subscribed
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if !force && *cur == ids {
                return;
            }
            cur.clone_from(&ids);
        }
        let id = SubscriptionId::new(SUB_GROUP);
        if ids.is_empty() {
            let _ = self.inner.client.unsubscribe(&id).await;
            return;
        }
        let relays = self.all_relays().await;
        self.ensure_relays(&relays).await;
        let since = {
            let s = self.inner.sync.lock().unwrap_or_else(|p| p.into_inner());
            if s.since == 0 {
                now().saturating_sub(RESUME_OVERLAP_SECS)
            } else {
                s.since.saturating_sub(RESUME_OVERLAP_SECS)
            }
        };
        // Catch up first, completely, then follow live from (about) when
        // the catch-up began. A single subscription from `since` would get
        // only the newest events a relay is willing to return, and the
        // sync point would then move past the ones it left out.
        let started = now();
        let live_since = if self.catch_up(&ids, since, &relays).await {
            started.saturating_sub(LIVE_OVERLAP_SECS).max(since)
        } else {
            since
        };
        let filter = group_filter(&ids);
        let each: Vec<(String, Vec<Filter>)> = relays
            .iter()
            .map(|r| {
                let f = filter.clone();
                let f = if ordinary(r) {
                    f.since(Timestamp::from_secs(live_since))
                } else if live_since > since || since == 0 {
                    // A member's relay passes on what it learns late, however
                    // old; what it holds already, the relay watcher asks for.
                    f.limit(0)
                } else {
                    f
                };
                (r.clone(), vec![f])
            })
            .collect();
        if let Err(e) = self
            .inner
            .client
            .subscribe(ReqTarget::from(each))
            .with_id(id)
            .await
        {
            tracing::warn!("group subscription failed: {e}");
        }
    }

    /// Fetch every group event since `since` from each relay, paging
    /// backwards, and process them oldest first. Returns false, doing
    /// nothing, when a catch-up is already running: processing its events
    /// can resubscribe (new relays, new routing ids), and waiting for it
    /// there would deadlock. That subscription then starts from `since`.
    async fn catch_up(&self, ids: &[[u8; 32]], since: u64, relays: &[String]) -> bool {
        let Ok(_one) = self.inner.catching_up.try_lock() else {
            return false;
        };
        // Only relays that are up: a dead one would hold the catch-up (and
        // the subscription after it) for the whole fetch timeout. One that
        // comes up later gets the live subscription.
        let up: BTreeSet<String> = self
            .inner
            .client
            .relays()
            .await
            .iter()
            .filter(|(_, r)| r.status() == RelayStatus::Connected)
            .map(|(u, _)| relay_key(u.as_str()))
            .collect();
        let up: Vec<&String> = relays
            .iter()
            .filter(|r| up.contains(&relay_key(r)))
            .collect();
        // The relay watcher asks each member's relay too: one that is slow
        // to answer does not hold up the rest for long.
        let mut needed = up.iter().filter(|r| ordinary(r)).count();
        let mut pages: futures_util::stream::FuturesUnordered<_> = up
            .into_iter()
            .map(|r| async move { (ordinary(r), self.fetch_relay(r, ids, since).await.0) })
            .collect();
        let mut events: HashMap<EventId, Event> = HashMap::new();
        let late = tokio::time::sleep(SLOW_MEMBER_WAIT);
        tokio::pin!(late);
        loop {
            tokio::select! {
                page = pages.next() => {
                    let Some((outside, evs)) = page else { break };
                    needed -= usize::from(outside);
                    events.extend(evs.into_iter().map(|e| (e.id, e)));
                }
                () = &mut late, if needed == 0 => break,
            }
        }
        drop(pages);
        let mut events: Vec<Event> = events.into_values().collect();
        events.sort_by_key(|e| (e.created_at, e.id));
        if !events.is_empty() {
            tracing::debug!(count = events.len(), "catching up on group events");
        }
        self.inner
            .batching
            .store(true, std::sync::atomic::Ordering::SeqCst);
        for ev in events {
            if let Err(e) = self.on_event(&ev).await {
                tracing::debug!("catch-up event: {e}");
            }
        }
        self.inner
            .batching
            .store(false, std::sync::atomic::Ordering::SeqCst);
        // The mesh state these events changed first, then the sync point
        // past them (off the async threads): a crash between the two must
        // never leave the sync point ahead of what was saved.
        self.inner
            .sync_unsaved
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.flush().await;
        true
    }

    /// Every group event one relay has since `since`: by NIP-77 where the
    /// relay speaks it (only what this device lacks travels, and bursts of
    /// events within one second are no problem), otherwise by paging.
    /// Also whether that is all of them.
    async fn fetch_relay(&self, relay: &str, ids: &[[u8; 32]], since: u64) -> (Vec<Event>, bool) {
        if self.nip77_worth_trying(relay) {
            match self.reconcile_relay(relay, ids, since).await {
                Ok(events) => return (events, true),
                Err(e) => tracing::debug!(relay, "NIP-77 catch-up failed, paging instead: {e}"),
            }
        }
        self.page_relay(relay, ids, since).await
    }

    fn logs_in_to(&self, relay: &str) -> bool {
        crate::embed::device_of(relay).is_some()
            || self
                .inner
                .login
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains(&relay_key(relay))
    }

    fn nip77_worth_trying(&self, relay: &str) -> bool {
        // Every member's relay speaks it: a failure there is a bad moment.
        if crate::embed::device_of(relay).is_some() {
            return true;
        }
        let s = self.inner.sync.lock().unwrap_or_else(|p| p.into_inner());
        match s.nip77.get(&relay_key(relay)) {
            Some((false, asked)) => now() >= asked.saturating_add(NEG_RECHECK_SECS),
            _ => true,
        }
    }

    /// Remember a relay's NIP-77 answer. Silence (`works` false after a
    /// timeout, `silent`) does not overturn a relay known to reconcile: it
    /// may have been a refusal nostr-sdk could not read (see
    /// [`Self::reconcile_relay`]) or a slow moment.
    fn note_nip77(&self, relay: &str, works: bool, silent: bool) {
        if crate::embed::device_of(relay).is_some() {
            return;
        }
        let mut s = self.inner.sync.lock().unwrap_or_else(|p| p.into_inner());
        let key = relay_key(relay);
        if silent && matches!(s.nip77.get(&key), Some((true, _))) {
            return;
        }
        s.nip77.insert(key, (works, now()));
    }

    /// NIP-77 catch-up on one relay: reconcile the group events since
    /// `since` against the ones this device remembers (a dry run: it only
    /// learns which ids it lacks), then fetch those in batches with the
    /// group filter, so the relay's member and `#h` checks apply as to any
    /// query. An error means the caller pages instead: the relay refused
    /// NIP-77 (NEG-ERR, a NOTICE), stayed silent past [`NEG_INITIAL_WAIT`],
    /// or held back events it named. A refusal for want of login is tried
    /// once more after the login and is not remembered as "no NIP-77". So
    /// is silence from a relay this device logs in to: khatru relays (go-nostr
    /// v0.52.3, noscat-relay up to 0.4 among them) label their refusals `NEG-ERROR`
    /// instead of NIP-77's `NEG-ERR`, which nostr-sdk cannot read, so there a
    /// refusal before the login looks like silence. To not wait that out on
    /// every start (the first NEG-OPEN often goes out before the login),
    /// a login that completes while the relay has not answered means it
    /// refused: ask again at once.
    async fn reconcile_relay(
        &self,
        relay: &str,
        ids: &[[u8; 32]],
        since: u64,
    ) -> Result<Vec<Event>, String> {
        // In windows: a relay builds its side of the set from at most so
        // many events (khatru: its query limit, newest first), so one
        // NEG-OPEN over days offline would silently leave out the oldest,
        // and the sync point would then move past them.
        // Past a month away the relays have pruned what it missed (and the
        // device asks for readmission): no window for every six hours
        // since.
        let mut out = Vec::new();
        let mut from = since.max(now().saturating_sub(NEG_HORIZON_SECS));
        // Members' relays answer for a month at once, unless that is too
        // many events for them.
        let mut window = if crate::embed::device_of(relay).is_some() {
            NEG_HORIZON_SECS
        } else {
            NEG_WINDOW_SECS
        };
        loop {
            let until = from.saturating_add(window);
            let last = until >= now();
            match self
                .reconcile_window(relay, ids, from, (!last).then_some(until))
                .await
            {
                Ok(events) => out.extend(events),
                Err(e) if e.contains(TOO_MANY) && window > NEG_WINDOW_MIN_SECS => {
                    window = (window.min(now().saturating_sub(from)) / 4).max(NEG_WINDOW_MIN_SECS);
                    continue;
                }
                Err(e) => return Err(e),
            }
            if last {
                return Ok(out);
            }
            from = until + 1;
        }
    }

    async fn reconcile_window(
        &self,
        relay: &str,
        ids: &[[u8; 32]],
        since: u64,
        until: Option<u64>,
    ) -> Result<Vec<Event>, String> {
        let mut filter = group_filter(ids).since(Timestamp::from_secs(since));
        if let Some(u) = until {
            filter = filter.until(Timestamp::from_secs(u));
        }
        let have: Vec<(EventId, Timestamp)> = {
            let s = self.inner.sync.lock().unwrap_or_else(|p| p.into_inner());
            s.items
                .iter()
                .filter(|(_, at)| **at >= since && until.is_none_or(|u| **at <= u))
                .filter_map(|(id, at)| {
                    EventId::from_hex(id)
                        .ok()
                        .map(|id| (id, Timestamp::from_secs(*at)))
                })
                .collect()
        };
        let r = self
            .inner
            .client
            .relay(relay)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "relay not connected".to_string())?;
        let opts = SyncOptions::new()
            .initial_timeout(NEG_INITIAL_WAIT)
            .idle_timeout(relay::FETCH_WAIT)
            .dry_run();
        let logs_in = self.logs_in_to(relay);
        let mut retried = false;
        let mut relogins = 0;
        let summary = loop {
            let mut notes = r.notifications();
            let logged_in = async move {
                while let Some(n) = notes.next().await {
                    if n == RelayNotification::Authenticated {
                        return;
                    }
                }
                std::future::pending::<()>().await;
            };
            let sync = std::future::IntoFuture::into_future(
                r.sync(filter.clone())
                    .items(have.clone())
                    .opts(opts.clone()),
            );
            let answer = tokio::select! {
                a = sync => Some(a),
                () = logged_in, if logs_in && relogins < 2 => None,
            };
            let Some(answer) = answer else {
                relogins += 1;
                continue;
            };
            match answer {
                Ok(s) => break s,
                Err(e) => {
                    let silent = e.kind() == SdkErrorKind::Timeout;
                    let msg = e.to_string();
                    let auth = msg.contains("auth-required");
                    if (auth || (silent && logs_in)) && !retried {
                        retried = true;
                        tokio::time::sleep(AUTH_RETRY * 2).await;
                        continue;
                    }
                    if !auth && !msg.contains(TOO_MANY) {
                        self.note_nip77(relay, false, silent);
                    }
                    return Err(msg);
                }
            }
        };
        self.note_nip77(relay, true, false);
        let mut missing: std::collections::HashSet<EventId> = summary.remote;
        let mut out = Vec::with_capacity(missing.len());
        while !missing.is_empty() {
            let batch: Vec<EventId> = missing.iter().take(NEG_FETCH_BATCH).copied().collect();
            let n = batch.len();
            let f = group_filter(ids).ids(batch).limit(n);
            let events = self
                .inner
                .client
                .fetch_events(ReqTarget::single(relay, [f]))
                .timeout(relay::FETCH_WAIT)
                .await
                .map_err(|e| format!("fetching missing events: {e}"))?;
            let before = missing.len();
            for e in events {
                if missing.remove(&e.id) {
                    out.push(e);
                }
            }
            // A relay may cap a result below the batch; ask again for the
            // rest. One that returns none of what it named would leave a
            // gap the sync point then moves past: page instead.
            if missing.len() == before {
                return Err(format!(
                    "the relay named {} events it does not return",
                    missing.len()
                ));
            }
        }
        Ok(out)
    }

    /// Remember a group event as received, for NIP-77 catch-up (saved with
    /// the sync point).
    fn note_item(&self, event: &Event) {
        let mut s = self.inner.sync.lock().unwrap_or_else(|p| p.into_inner());
        s.note(
            event.id.to_hex(),
            event.created_at.as_secs(),
            event.tags.expiration().map(|t| t.as_secs()),
        );
    }

    /// Every group event one relay has since `since`. Each page asks for
    /// events up to the oldest one seen so far (inclusive, so events that
    /// share that second are not skipped; known ones are dropped) and the
    /// walk ends when a page brings nothing new or reaches `since`. This
    /// works whatever cap the relay puts on a result, unless one second
    /// holds more events than the cap.
    async fn page_relay(&self, relay: &str, ids: &[[u8; 32]], since: u64) -> (Vec<Event>, bool) {
        let mut whole = false;
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        let mut until: Option<Timestamp> = None;
        for _ in 0..CATCH_UP_MAX_PAGES {
            let mut f = group_filter(ids)
                .since(Timestamp::from_secs(since))
                .limit(CATCH_UP_PAGE);
            if let Some(u) = until {
                f = f.until(u);
            }
            let page = match self
                .inner
                .client
                .fetch_events(ReqTarget::single(relay, [f]))
                .timeout(relay::FETCH_WAIT)
                .await
            {
                Ok(evs) => evs,
                Err(e) => {
                    tracing::debug!(relay, "catch-up fetch failed: {e}");
                    break;
                }
            };
            let mut oldest: Option<Timestamp> = None;
            let mut fresh = 0;
            for e in page {
                oldest = Some(oldest.map_or(e.created_at, |o| o.min(e.created_at)));
                if seen.insert(e.id) {
                    fresh += 1;
                    out.push(e);
                }
            }
            match oldest {
                Some(o) if o.as_secs() <= since => {
                    whole = true;
                    break;
                }
                Some(o) if fresh > 0 => until = Some(o),
                // Nothing new, and the page reached back only to the second
                // it started from: usually that second is done (the walk
                // reached the oldest event), rarely it holds more events
                // than the relay returns at once (Nostr pages by whole
                // seconds, so some of those would be missed). Either way,
                // step past it; that costs one more query.
                Some(o) if until == Some(o) => {
                    until = Some(Timestamp::from_secs(o.as_secs().saturating_sub(1)));
                }
                _ => {
                    whole = true;
                    break;
                }
            }
        }
        (out, whole)
    }

    fn note_synced(&self, created_at: u64) {
        let mut s = self.inner.sync.lock().unwrap_or_else(|p| p.into_inner());
        let capped = created_at.min(now());
        s.since = s.since.max(capped);
        // Written by the flusher (the event joined the remembered ones even
        // when the sync point stays); a catch-up saves once at its end. Lost
        // on a crash, it costs a longer catch-up, nothing more.
        if !self
            .inner
            .batching
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            self.inner
                .sync_unsaved
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Write what waits for it now: the mesh state after app messages,
    /// the sync point (otherwise written every minute and on shutdown).
    pub async fn flush(&self) {
        // Taken before the mesh state: named here, an event is not asked for
        // again, so the state must have it.
        let sync = self
            .inner
            .sync_unsaved
            .swap(false, std::sync::atomic::Ordering::SeqCst)
            .then(|| {
                self.inner
                    .sync
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone()
            });
        // Serialized under the group's lock, written (sealed, fsynced) on
        // a blocking thread with the lock released: events keep flowing
        // meanwhile, and a newer save is never overwritten by this one.
        let snapshot = {
            let g = self.inner.group.lock().await;
            if g.has_unsaved() {
                Some(g.snapshot())
            } else {
                None
            }
        };
        let mut saved = true;
        match snapshot {
            None => {}
            Some(Err(e)) => {
                tracing::warn!("saving the mesh state: {e}");
                saved = false;
            }
            Some(Ok(snap)) => {
                let written = self.write(move || snap.write()).await;
                if !matches!(written, Ok(Ok(()))) {
                    tracing::warn!("saving the mesh state failed; trying again at the next flush");
                    self.inner.group.lock().await.mark_unsaved();
                    saved = false;
                }
            }
        }
        let e = &self.inner.embed;
        if e.addresses_unsaved
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            self.save_addresses().await;
        }
        if sync.is_some() && !saved {
            self.inner
                .sync_unsaved
                .store(true, std::sync::atomic::Ordering::SeqCst);
        } else if let Some(s) = sync {
            let dir = self.inner.cfg.dir.clone();
            let _ = self.write(move || save_sync(&dir, &s)).await;
        }
    }

    async fn save_addresses(&self) {
        let (e, dir) = (&self.inner.embed, self.inner.cfg.dir.clone());
        let public = e
            .addresses
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let nearby = e.nearby.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let write = move || {
            crate::embed::save_addresses(&dir, crate::embed::ADDRESSES, &public);
            crate::embed::save_addresses(&dir, crate::embed::NEARBY, &nearby);
        };
        let _ = self.write(write).await;
    }

    fn spawn_flusher(&self) {
        let dev = self.clone();
        let h = tokio::spawn(async move {
            let mut tick = tokio::time::interval(FLUSH_EVERY);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            tick.tick().await;
            loop {
                tick.tick().await;
                dev.flush().await;
            }
        });
        self.keep(h);
    }

    fn spawn_loop(&self) {
        let dev = self.clone();
        let mut notes = self.inner.client.notifications();
        // Handling an event can take long (a roster change syncs relays and
        // catches up), and nostr-sdk drops notifications a slow reader lets
        // pile up past its buffer: the reader only queues, in order, and
        // one task handles the queue.
        let (tx, mut rx) = mpsc::channel::<Box<Event>>(EVENT_QUEUE);
        let handler = self.clone();
        let h = tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                if let Err(e) = handler.on_event(&event).await {
                    tracing::warn!("event handling: {e}");
                }
            }
        });
        self.keep(h);
        let h = tokio::spawn(async move {
            let mut fetched = FetchedFirst::default();
            while let Some(n) = notes.next().await {
                match n {
                    // Live events only: a fetch's results (catch-up pages,
                    // NIP-77's missing events) come here too, and catch_up
                    // already processes them, in order.
                    ClientNotification::Event {
                        relay_url,
                        subscription_id,
                        event,
                    } if fetched.first(subscription_id.as_str(), &event) => {
                        // This relay's subscriptions work: a later refusal
                        // from it starts its backoff over.
                        dev.inner
                            .refusals
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .remove(&relay_key(relay_url.as_str()));
                        // Full only after a flood: what is dropped comes
                        // back with the next catch-up.
                        if tx.try_send(event).is_err() {
                            tracing::debug!("event queue full, one event left to catch-up");
                        }
                    }
                    ClientNotification::Message { relay_url, message } => match *message {
                        RelayMessage::Closed {
                            subscription_id,
                            message,
                        } => {
                            dev.on_closed(relay_url.as_str(), subscription_id.as_str(), &message);
                        }
                        RelayMessage::Event {
                            subscription_id,
                            event,
                        } if fetched.copy(subscription_id.as_str(), &event.id)
                            && !dev.caught_up_past(&event) =>
                        {
                            if tx.try_send(Box::new(event.into_owned())).is_err() {
                                tracing::debug!("event queue full, one event left to catch-up");
                            }
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
        });
        self.keep(h);
    }

    /// Whether this device is done with a group event: it handled it, or
    /// it is so far behind the sync point that a catch-up did. A relay
    /// that reconnects replays its live subscription from where it began,
    /// and an event from an epoch whose key is gone would count as one
    /// this device cannot open (see [`MeshGroup::behind`]).
    fn caught_up_past(&self, event: &Event) -> bool {
        if event.kind != Kind::Custom(GROUP_KIND) {
            return false;
        }
        let s = self.inner.sync.lock().unwrap_or_else(|p| p.into_inner());
        s.items.contains_key(&event.id.to_hex())
    }

    /// A relay this device logs in to closed one of its subscriptions.
    /// A members-only relay refuses a device that joined moments ago until
    /// it reloads its member list, and nostr-sdk drops a refused
    /// subscription for good: subscribe again a little later. Public
    /// relays are left alone.
    fn on_closed(&self, relay: &str, sub: &str, reason: &str) {
        if sub != SUB_GROUP && sub != SUB_INBOX {
            return;
        }
        if !self.logs_in_to(relay) {
            return;
        }
        let key = relay_key(relay);
        if !self
            .inner
            .retry_pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key.clone())
        {
            return;
        }
        // Once may be a member that has not heard of this device yet.
        let mut stranded = false;
        let wait = {
            let mut all = self
                .inner
                .refusals
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let n = all.entry(relay_key(relay)).or_default();
            if reason.starts_with("auth-required") {
                let k = n.auth.min(4);
                n.auth = n.auth.saturating_add(1);
                (AUTH_RETRY * 2u32.pow(k)).min(CLOSED_RETRY)
            } else {
                let k = n.closed.min(6);
                stranded = k > 0
                    && sub == SUB_GROUP
                    && reason.contains(noscat_relay::NOT_A_MEMBER)
                    && crate::embed::device_of(relay).is_some();
                n.closed = n.closed.saturating_add(1);
                (CLOSED_RETRY * 2u32.pow(k)).min(CLOSED_RETRY_MAX)
            }
        };
        tracing::debug!(
            relay,
            sub,
            reason,
            ?wait,
            "subscription refused; trying again"
        );
        let dev = self.clone();
        let h = tokio::spawn(async move {
            if stranded {
                dev.offer_fresh_key_package().await;
            }
            tokio::time::sleep(wait).await;
            dev.inner
                .retry_pending
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&key);
            dev.subscribe_inbox().await;
            dev.resubscribe_group(true).await;
        });
        self.keep(h);
    }

    /// Each member's relay comes and goes on its own: whenever one is opened,
    /// and now and then besides, ask it for what this device does not have.
    /// Its own too: members also leave events there.
    fn spawn_relay_watcher(&self) {
        let transport = self.inner.embed.transport.clone();
        let dev = self.clone();
        let h = tokio::spawn(async move {
            let mut opened = transport.opened.subscribe();
            let mut done: HashMap<PublicKey, (u64, Vec<[u8; 32]>)> = HashMap::new();
            let mut greeted: BTreeSet<PublicKey> = BTreeSet::new();
            let mut last = now();
            let mut next = tokio::time::Instant::now() + Duration::from_secs(1);
            // Each on its own: one that is slow to answer holds up no other.
            // Tasks, not futures polled here: one of those waiting for the
            // group's lock while this loop waits for it too would never be
            // polled again, and nobody would get the lock.
            let (asked, mut answers) = mpsc::unbounded_channel();
            let mut busy: BTreeSet<PublicKey> = BTreeSet::new();
            loop {
                tokio::select! {
                    Some((d, n, ids, whole)) = answers.recv() => {
                        busy.remove(&d);
                        if whole {
                            done.insert(d, (n, ids));
                        } else {
                            next = next.min(tokio::time::Instant::now() + Duration::from_secs(5));
                        }
                        continue;
                    }
                    // Its login finishes just after it connects.
                    Ok(()) = opened.changed() => tokio::time::sleep(Duration::from_secs(1)).await,
                    () = tokio::time::sleep_until(next) => {}
                }
                next = tokio::time::Instant::now() + Duration::from_secs(30);
                if now().abs_diff(last) > RECHECK_SECS {
                    last = now();
                    done.clear();
                }
                let opened: Vec<(PublicKey, u64)> = opened
                    .borrow_and_update()
                    .iter()
                    .map(|(d, n)| (*d, *n))
                    .collect();
                let ids = dev.inner.group.lock().await.routing_ids();
                let up = dev.connected().await;
                done.retain(|d, _| opened.iter().any(|(o, _)| o == d));
                let new = opened.iter().map(|(d, _)| *d).filter(|d| {
                    *d != dev.device()
                        && !greeted.contains(d)
                        && up.contains(&crate::embed::url_of(d))
                });
                greeted.extend(dev.greet(new.collect()).await);
                for (d, n) in opened {
                    if ids.is_empty()
                        || busy.contains(&d)
                        || done.get(&d).is_some_and(|x| *x == (n, ids.clone()))
                    {
                        continue;
                    }
                    let relay = crate::embed::url_of(&d);
                    if !up.contains(&relay) {
                        next = next.min(tokio::time::Instant::now() + Duration::from_secs(5));
                        continue;
                    }
                    busy.insert(d);
                    let (dev2, ids, asked) = (dev.clone(), ids.clone(), asked.clone());
                    dev.keep(tokio::spawn(async move {
                        let whole = dev2.catch_up_late(&relay).await;
                        let _ = asked.send((d, n, ids, whole));
                    }));
                }
                // A device that was not added in time is let go.
                let over = dev
                    .inner
                    .embed
                    .pending
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .values()
                    .any(|until| *until <= now());
                if over {
                    let _ = dev.apply_roster().await;
                }
            }
        });
        self.keep(h);
    }

    /// Process what `relay` has and this device has not. Whether that was
    /// all of it.
    async fn catch_up_late(&self, relay: &str) -> bool {
        let (ids, joined) = {
            let g = self.inner.group.lock().await;
            (g.routing_ids(), g.joined_at())
        };
        let since = self
            .inner
            .sync
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .forgotten;
        let (mut events, whole) = self.fetch_relay(relay, &ids, since).await;
        let _one = self.inner.catching_up.lock().await;
        events.sort_by_key(|e| (e.created_at, e.id));
        if !events.is_empty() {
            tracing::debug!(relay, missed = events.len(), "relay back");
        }
        for ev in events {
            if self.has_item(&ev) {
                continue;
            }
            // From before this device joined: nothing it could read.
            if ev.created_at.as_secs().saturating_add(RESUME_OVERLAP_SECS) < joined {
                self.note_item(&ev);
                continue;
            }
            if let Err(e) = self.on_event(&ev).await {
                tracing::debug!("late event: {e}");
            }
        }
        whole
    }

    /// Whether this device handled a group event.
    fn has_item(&self, event: &Event) -> bool {
        self.inner
            .sync
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .items
            .contains_key(&event.id.to_hex())
    }

    /// With built-in relays, a device that scanned this one's code cannot
    /// deliver its join request: no link before it is let in. Its refused
    /// handshakes are the request. They prove its key and give it nothing.
    fn spawn_stranger_watcher(&self) {
        let Some(mut strangers) = self.inner.dp.take_strangers() else {
            return;
        };
        let dev = self.clone();
        let h = tokio::spawn(async move {
            // When each was first and last heard.
            let mut heard: HashMap<PublicKey, (std::time::Instant, std::time::Instant)> =
                HashMap::new();
            // New ones taken for a request, and from where. Keys cost
            // nothing, so it is addresses that are limited.
            let mut taken: VecDeque<(std::time::Instant, Option<std::net::IpAddr>, PublicKey)> =
                VecDeque::new();
            let mut passed_on: HashMap<PublicKey, std::time::Instant> = HashMap::new();
            while let Some((d, from)) = strangers.recv().await {
                if !dev.built_in() {
                    continue;
                }
                heard.retain(|_, (_, last)| last.elapsed() < Duration::from_secs(60));
                if heard.len() >= JOIN_REQUESTS_KEEP
                    && !heard.contains_key(&d)
                    && let Some(quiet) = heard
                        .iter()
                        .min_by_key(|(_, (_, last))| *last)
                        .map(|(d, _)| *d)
                {
                    heard.remove(&quiet);
                }
                let at = std::time::Instant::now();
                let e = heard.entry(d).or_insert((at, at));
                e.1 = at;
                let first = e.0;
                {
                    let mut at = dev
                        .inner
                        .embed
                        .asking
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    if at.len() >= 2 * JOIN_REQUESTS_KEEP {
                        at.retain(|d, _| heard.contains_key(d));
                    }
                    if let Some(from) = from {
                        at.insert(d, from);
                    }
                }
                // A member this device has not heard of yet is refused too,
                // for as long as the news takes.
                if first.elapsed() < STRANGER_WAIT {
                    continue;
                }
                {
                    let g = dev.inner.group.lock().await;
                    // A removed device that has not learned it keeps calling.
                    // That is a request only if a code was shown since.
                    let since = dev.shown_last().map_or(0, |(_, at)| at);
                    if !g.in_mesh()
                        || g.removed_at(&d).is_some_and(|at| at >= since)
                        || g.members()
                            .unwrap_or_default()
                            .iter()
                            .any(|m| m.device == d)
                    {
                        continue;
                    }
                }
                let ttl = Duration::from_secs(JOIN_REQUEST_TTL_SECS);
                taken.retain(|(t, _, _)| t.elapsed() < ttl);
                if !taken.iter().any(|(_, _, k)| *k == d) {
                    let ip = from.map(|a| a.ip().to_canonical());
                    if taken.len() >= STRANGERS_MAX
                        || taken.iter().filter(|(_, i, _)| *i == ip).count()
                            >= STRANGERS_PER_ADDRESS
                    {
                        continue;
                    }
                    taken.push_back((at, ip, d));
                }
                // This device hears it, but another one shows the code.
                let to = dev.shown_last().map_or(dev.device(), |(d, _)| d);
                dev.note_join_request(d, to, None, now());
                passed_on.retain(|_, t| t.elapsed() < STRANGER_REPEAT);
                if to != dev.device() && !passed_on.contains_key(&d) {
                    passed_on.insert(d, at);
                    let mut tags = vec![vec!["to".to_string(), crate::npub(&to)]];
                    tags.extend(from.map(|a| vec!["at".to_string(), a.to_string()]));
                    if let Err(e) = dev
                        .send_app(crate::embed::ASKING_KIND, tags, crate::npub(&d))
                        .await
                    {
                        tracing::debug!("passing on a join request: {e}");
                    }
                }
            }
        });
        self.keep(h);
    }

    /// The member that last showed its pairing code, and when: a device that
    /// asks to join most likely scanned that one.
    fn shown_last(&self) -> Option<(PublicKey, u64)> {
        let oldest = now().saturating_sub(crate::embed::SHOWING_FOR.as_secs());
        let s = self.inner.shown.lock().unwrap_or_else(|p| p.into_inner());
        s.iter()
            .filter(|(_, at)| **at >= oldest)
            .map(|(d, at)| (*d, *at))
            .max_by_key(|(d, at)| (*at, *d))
    }

    /// This device shows its pairing code: requests of devices that scan it
    /// come here, also those only another member hears.
    pub async fn show_pairing(&self) {
        let (me, at) = (self.device(), now());
        // Called again and again while the code is on a screen.
        let fresh = self
            .shown_last()
            .is_some_and(|(d, t)| d == me && at.saturating_sub(t) < 300);
        if fresh || !self.built_in() {
            return;
        }
        self.inner
            .shown
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(me, at);
        if let Err(e) = self
            .send_app(crate::embed::SHOWING_KIND, Vec::new(), String::new())
            .await
        {
            tracing::debug!("telling members about the pairing code: {e}");
        }
    }

    /// Whether `device` may speak for the mesh about who joins and who goes:
    /// an earlier member's messages can still arrive after its removal.
    async fn has_a_say(&self, device: &PublicKey) -> bool {
        let g = self.inner.group.lock().await;
        g.members()
            .unwrap_or_default()
            .iter()
            .any(|m| m.device == *device && m.admin)
            && !g.held_out().contains(device)
    }

    /// What a member says about devices that want to join.
    async fn on_joining_news(&self, ev: &AppEvent) {
        if ev.pubkey == self.device() || !self.has_a_say(&ev.pubkey).await {
            return;
        }
        let at = ev.created_at.min(now());
        if ev.kind == crate::embed::SHOWING_KIND {
            let mut s = self.inner.shown.lock().unwrap_or_else(|p| p.into_inner());
            let last = s.entry(ev.pubkey).or_default();
            *last = at.max(*last);
            return;
        }
        let Ok(device) = PublicKey::parse(&ev.content) else {
            return;
        };
        {
            let g = self.inner.group.lock().await;
            if g.members()
                .unwrap_or_default()
                .iter()
                .any(|m| m.device == device)
                || g.removed_at(&device).is_some_and(|t| t >= at)
            {
                return;
            }
        }
        if ev.kind == crate::embed::PENDING_KIND {
            self.expect(device, ev.created_at, ev.pubkey).await;
            return;
        }
        let Some(to) = ev.tag("to").and_then(|t| PublicKey::parse(t).ok()) else {
            return;
        };
        if now().saturating_sub(at) <= JOIN_REQUEST_TTL_SECS {
            if let Some(from) = ev.tag("at").and_then(|a| a.parse().ok()) {
                let mut asking = self
                    .inner
                    .embed
                    .asking
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if asking.len() >= 2 * JOIN_REQUESTS_KEEP {
                    asking.clear();
                }
                asking.entry(device).or_insert(from);
            }
            self.note_join_request(device, to, None, at);
        }
    }

    /// Make removals a split undid again, the members that know of one
    /// taking turns, and ask about those this device cannot judge.
    fn spawn_removal_redoer(&self) {
        let dev = self.clone();
        let h = tokio::spawn(async move {
            let mut turns: HashMap<PublicKey, std::time::Instant> = HashMap::new();
            // Since when, and when last.
            let mut asked: HashMap<PublicKey, (std::time::Instant, std::time::Instant)> =
                HashMap::new();
            loop {
                let wait = Duration::from_secs(if turns.is_empty() { 60 } else { 1 });
                let _ = tokio::time::timeout(wait, dev.inner.roster_changed.notified()).await;
                let (redo, ask) = {
                    let g = dev.inner.group.lock().await;
                    if g.is_admin() {
                        (g.removals_to_redo(), g.removals_to_ask())
                    } else {
                        (Vec::new(), Vec::new())
                    }
                };
                turns.retain(|d, _| redo.contains(d));
                asked.retain(|d, _| ask.iter().any(|(a, _)| a == d));
                for device in redo {
                    let turn = match turns.get(&device) {
                        Some(t) => *t,
                        None => {
                            let t = std::time::Instant::now() + REDO_STEP * dev.rank(&device).await;
                            turns.insert(device, t);
                            t
                        }
                    };
                    if turn <= std::time::Instant::now() {
                        turns.insert(device, std::time::Instant::now() + REJOIN_STEP);
                        dev.remove_again(device).await;
                    }
                }
                for (device, at) in ask {
                    let t = std::time::Instant::now();
                    let first = asked.get(&device).map_or(t, |(first, _)| *first);
                    if first.elapsed() > REMOVAL_WAIT {
                        // Everyone who could know is gone or away. Removed
                        // is the safe side: it can be added again.
                        let _ = dev.inner.group.lock().await.settle_removal(&device);
                        dev.inner.roster_changed.notify_one();
                        continue;
                    }
                    if asked
                        .get(&device)
                        .is_some_and(|(_, last)| last.elapsed() < REJOIN_REPEAT)
                    {
                        continue;
                    }
                    asked.insert(device, (first, t));
                    let tags = vec![vec!["at".to_string(), at.to_string()]];
                    if let Err(e) = dev
                        .send_app(crate::embed::REMOVAL_KIND, tags, crate::npub(&device))
                        .await
                    {
                        tracing::warn!("asking about a removal: {e}");
                    }
                }
            }
        });
        self.keep(h);
    }

    /// This device's place among the members, in an order that depends on
    /// `about`, so it is not always the same one that goes first.
    async fn rank(&self, about: &PublicKey) -> u32 {
        let order = |m: &PublicKey| -> [u8; 32] {
            use sha2::Digest as _;
            let mut h = sha2::Sha256::new();
            h.update(m.to_bytes());
            h.update(about.to_bytes());
            h.finalize().into()
        };
        let members = self.inner.group.lock().await.members().unwrap_or_default();
        let mine = order(&self.device());
        let before = members
            .iter()
            .filter(|m| m.device != *about && order(&m.device) < mine)
            .count();
        u32::try_from(before).unwrap_or(u32::MAX)
    }

    async fn remove_again(&self, device: PublicKey) {
        let out = {
            let mut g = self.inner.group.lock().await;
            let out = g.remove(&[device]);
            if let (Ok(_), Some(d)) = (&out, g.pending_digest()) {
                self.note_auto(d);
            }
            out
        };
        let done = match out {
            Ok(out) => self.commit(out).await.map(|_| ()),
            Err(e) => Err(e.into()),
        };
        match done {
            Ok(()) => {
                tracing::info!(device = %device.to_hex(), "removed again: a split had undone its removal");
            }
            Err(e) => tracing::warn!(device = %device.to_hex(), "removing again: {e}"),
        }
    }

    fn note_auto(&self, digest: [u8; 32]) {
        let mut auto = self
            .inner
            .auto_commits
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        auto.push_back(digest);
        while auto.len() > 16 {
            auto.pop_front();
        }
    }

    async fn on_removal_question(&self, ev: &AppEvent) {
        let (Ok(device), Some(at)) = (
            PublicKey::parse(&ev.content),
            ev.tag("at").and_then(|t| t.parse().ok()),
        ) else {
            return;
        };
        if ev.pubkey == self.device() {
            return;
        }
        let mut g = self.inner.group.lock().await;
        // Nor does one have a say in its own removal.
        if device == ev.pubkey || g.held_out().contains(&ev.pubkey) {
            return;
        }
        // Only a device that may remove members may have one removed.
        if !g.is_admin()
            || !g
                .members()
                .unwrap_or_default()
                .iter()
                .any(|m| m.device == ev.pubkey && m.admin)
        {
            return;
        }
        if let Some(kept) = ev.tag("kept") {
            if g.removals_to_ask().contains(&(device, at)) {
                let _ = if kept == "1" {
                    g.keep_member(&device)
                } else {
                    g.settle_removal(&device)
                };
                drop(g);
                let _ = self.apply_roster().await;
                self.inner.roster_changed.notify_one();
            }
            return;
        }
        let verdict = g.judge_removal(&device, at, &ev.pubkey);
        drop(g);
        if let Some(kept) = verdict {
            let kept = if kept { "1" } else { "0" };
            let tags = vec![
                vec!["at".to_string(), at.to_string()],
                vec!["kept".to_string(), kept.to_string()],
            ];
            let _ = self
                .send_app(crate::embed::REMOVAL_KIND, tags, ev.content.clone())
                .await;
        }
    }

    fn spawn_welcome_resender(&self) {
        let dev = self.clone();
        let h = tokio::spawn(async move {
            let mut tick = tokio::time::interval(WELCOME_TICK);
            loop {
                tick.tick().await;
                dev.resend_welcomes().await;
                dev.check_behind().await;
            }
        });
        self.keep(h);
    }

    /// Send every owed Welcome that is due (see [`MeshGroup::due_welcomes`]).
    async fn resend_welcomes(&self) {
        let due = self.inner.group.lock().await.due_welcomes();
        for w in due {
            let accepted = self.deliver_welcome(&w).await;
            if let Err(e) = self
                .inner
                .group
                .lock()
                .await
                .welcome_attempted(&w.invitee, accepted)
            {
                tracing::warn!("recording an invitation attempt: {e}");
            }
        }
    }

    /// Wrap one Welcome afresh and publish it to the invitee's inbox
    /// relays; `true` when a relay accepted it.
    async fn deliver_welcome(&self, w: &marmot::PendingWelcome) -> bool {
        let inbox = self.inbox_relays(&w.invitee).await;
        let gw = match self.inner.group.lock().await.wrap_welcome(w) {
            Ok(gw) => gw,
            Err(e) => {
                tracing::warn!("invitation: {e}");
                return false;
            }
        };
        match self.publish(&gw, &inbox).await {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(device = %w.invitee.to_hex(), "invitation not delivered yet: {e}");
                false
            }
        }
    }

    fn spawn_advert_ticker(&self) {
        let dev = self.clone();
        let h = tokio::spawn(async move {
            // The first tick fires at once: members learn a restarted
            // device's endpoints now, not one interval later.
            let mut tick = tokio::time::interval(ADVERT_INTERVAL);
            loop {
                tick.tick().await;
                dev.send_advert().await;
            }
        });
        self.keep(h);
    }

    async fn on_event(&self, event: &Event) -> Result<(), DeviceError> {
        if event.kind == Kind::Custom(GROUP_KIND) {
            // Received, whether or not it decrypts: NIP-77 must not name
            // it as missing again.
            self.note_item(event);
            let changes = self.inner.group.lock().await.process(event);
            let changes = match changes {
                Ok(c) => c,
                Err(e) => {
                    // Not done with it: the next catch-up brings it again.
                    self.inner
                        .sync
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .items
                        .remove(&event.id.to_hex());
                    return Err(e.into());
                }
            };
            let worth = match changes.as_slice() {
                [] => Some(crate::embed::Worth::Opaque),
                // News, old by the time it is passed on.
                [Change::App(a)] if crate::embed::keep_for(a.kind).is_some() => None,
                c if c.iter().all(|c| matches!(c, Change::App(_))) => {
                    Some(crate::embed::Worth::Message)
                }
                _ => Some(crate::embed::Worth::Change),
            };
            if let Some(worth) = worth
                && self.inner.group.lock().await.is_ours(event)
            {
                self.inner.embed.host.keep(event, worth).await;
            }
            self.note_synced(event.created_at.as_secs());
            self.handle(changes).await;
        } else if event.kind == Kind::GiftWrap {
            let expected = self
                .inner
                .expected_inviters
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            if expected.is_empty() {
                if !self.try_readmission(event).await {
                    self.on_join_request(event).await;
                }
                return Ok(());
            }
            let joined = {
                let mut g = self.inner.group.lock().await;
                if g.in_mesh() {
                    return Ok(());
                }
                match g.join(event, &expected) {
                    Ok(c) => c,
                    Err(e) => {
                        tracing::info!("invitation ignored: {e}");
                        None
                    }
                }
            };
            if let Some(changes) = joined {
                self.inner
                    .expected_inviters
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clear();
                self.note_synced(now().saturating_sub(RESUME_OVERLAP_SECS));
                let _ = self.inner.events.send(DeviceEvent::Joined);
                let dev = self.clone();
                self.keep(tokio::spawn(async move { dev.delete_key_package().await }));
                self.handle(changes).await;
            }
        }
        Ok(())
    }

    async fn on_join_request(&self, event: &Event) {
        if !self.in_mesh().await {
            return;
        }
        let req = match marmot::transport::unwrap_join_request(self.inner.identity.keys(), event) {
            // Its clock may run ahead.
            Ok(Some(r)) => marmot::transport::JoinRequest {
                created_at: r.created_at.min(now()),
                ..r
            },
            Ok(None) => return,
            Err(e) => {
                tracing::debug!("gift wrap ignored: {e}");
                return;
            }
        };
        if now().saturating_sub(req.created_at) > JOIN_REQUEST_TTL_SECS {
            return;
        }
        let member = self
            .inner
            .group
            .lock()
            .await
            .members()
            .unwrap_or_default()
            .iter()
            .any(|m| m.device == req.sender);
        if member {
            self.on_rejoin_request(req).await;
            return;
        }
        self.note_join_request(req.sender, self.device(), req.name, req.created_at);
    }

    /// A device asks to join through `to`, at `sent` as it says. Reported when
    /// that is this device.
    fn note_join_request(&self, device: PublicKey, to: PublicKey, name: Option<String>, sent: u64) {
        // Its user said yes already: this is the device using what it got.
        let approved = self
            .inner
            .embed
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(&device);
        {
            let mut seen = self
                .inner
                .join_requests
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let now = now();
            // The sender picks created_at: never trust it past now (a
            // request dated in the future would otherwise never expire).
            let sent = sent.min(now);
            // A joiner repeats its request while it waits: report a device
            // once per request lifetime, not on every repeat.
            if let Some(j) = seen.get_mut(&device)
                && j.to == to
                && sent < j.sent.saturating_add(JOIN_REQUEST_TTL_SECS)
            {
                j.received = now;
                return;
            }
            // Anyone may send one (a fresh key each time): keep what
            // arrived within the TTL, and at most JOIN_REQUESTS_KEEP of
            // those, the oldest going first, so a flood cannot shut out the
            // device the user is setting up.
            seen.retain(|_, j| now.saturating_sub(j.received) <= JOIN_REQUEST_TTL_SECS);
            while seen.len() >= JOIN_REQUESTS_KEEP {
                let Some(oldest) = seen.iter().min_by_key(|(_, j)| j.received).map(|(k, _)| *k)
                else {
                    break;
                };
                seen.remove(&oldest);
            }
            seen.insert(
                device,
                JoinSeen {
                    sent,
                    received: now,
                    to,
                },
            );
        }
        if approved || to != self.device() {
            return;
        }
        let dev = self.clone();
        self.keep(tokio::spawn(async move {
            let Some(code) = dev.code_of(device, to).await else {
                return;
            };
            let _ = dev
                .inner
                .events
                .send(DeviceEvent::JoinRequest { device, name, code });
        }));
    }

    /// The code `device` shows while it joins through `to`. `None` when
    /// its request was pushed out by others meanwhile. Slow on purpose, so
    /// one at a time, and once per device.
    async fn code_of(&self, device: PublicKey, to: PublicKey) -> Option<String> {
        let mut codes = self.inner.codes.lock().await;
        if let Some(c) = codes.get(&(device, to)) {
            return Some(c.clone());
        }
        {
            let seen = self
                .inner
                .join_requests
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if seen.len() >= JOIN_REQUESTS_KEEP && !seen.contains_key(&device) {
                return None;
            }
        }
        let code = tokio::task::spawn_blocking(move || crate::pairing_code(&device, &to))
            .await
            .ok()?;
        if codes.len() > 2 * JOIN_REQUESTS_KEEP {
            codes.clear();
        }
        codes.insert((device, to), code.clone());
        Some(code)
    }

    // ---- readmission (ADR 0009) ------------------------------------------

    /// A gift wrap that may be this device's readmission: a Welcome into
    /// the mesh it is already in. Returns whether it was one, taken.
    async fn try_readmission(&self, event: &Event) -> bool {
        let changes = {
            let mut g = self.inner.group.lock().await;
            if !g.in_mesh() {
                return false;
            }
            match g.accept_readmission(event) {
                Ok(Some(c)) => c,
                Ok(None) => {
                    let Some(by) = g.added_elsewhere(event) else {
                        return false;
                    };
                    let dev = self.clone();
                    self.keep(tokio::spawn(async move { dev.ask_back(&by).await }));
                    return true;
                }
                Err(e) => {
                    tracing::info!("readmission ignored: {e}");
                    return false;
                }
            }
        };
        tracing::info!("readmitted to the mesh");
        let dev = self.clone();
        self.keep(tokio::spawn(async move { dev.delete_key_package().await }));
        self.handle(changes).await;
        true
    }

    /// Ask `by`, which added this device again with a used up key package, to
    /// readmit it with a fresh one.
    async fn ask_back(&self, by: &PublicKey) {
        tracing::info!(
            by = %by.to_hex(),
            "added again with a used key package; asking for readmission with a fresh one"
        );
        if let Err(e) = self.publish_key_package().await {
            tracing::warn!("fresh key package: {e}");
            return;
        }
        self.ask_to_join(by).await;
    }

    /// A member asks to join: it lost its group state, never opened its
    /// Welcome, or (with a branch) fell behind. A device ahead of it
    /// readmits it, in turn with the other members (see [`REJOIN_STEP`]).
    async fn on_rejoin_request(&self, req: marmot::transport::JoinRequest) {
        let device = req.sender;
        let place = {
            let g = self.inner.group.lock().await;
            if device == self.device()
                || !g.is_admin()
                || !g.answers_rejoin(req.branch)
                || g.heard_since(&device, req.created_at)
            {
                return;
            }
            g.place()
        };
        let Some(place) = place else { return };
        // Without a branch it went to this device alone: no turns to take.
        let rank = match req.branch {
            Some(_) => self.rank(&device).await,
            None => 0,
        };
        {
            let mut busy = self
                .inner
                .readmitting
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if busy
                .get(&device)
                .is_some_and(|t| t.elapsed() < REJOIN_ANSWER_GAP)
            {
                return;
            }
            busy.insert(device, std::time::Instant::now());
        }
        let wait = REJOIN_STEP * rank.min(30) + Duration::from_millis(rand::random::<u64>() % 2000);
        tracing::debug!(device = %device.to_hex(), ?wait, "member asks for readmission");
        let dev = self.clone();
        let h = tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            // Both may have found the same branch meanwhile, and a request
            // from before this device started may be long settled. One that
            // is still behind asks again.
            let settled = {
                let g = dev.inner.group.lock().await;
                g.heard_since(&device, req.created_at) || !g.came_from(&place)
            };
            if settled {
                tracing::debug!(device = %device.to_hex(), "no readmission: the request is settled");
                dev.inner
                    .readmitting
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&device);
                return;
            }
            if !dev.readmit(device).await {
                // Nothing came of it: its next request, perhaps with a fresh
                // key package, need not wait.
                dev.inner
                    .readmitting
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&device);
            }
        });
        self.keep(h);
    }

    /// Readmit `device` with its newest key package, unless that package is
    /// used up: then another member readmitted it meanwhile, or it waits
    /// for a Welcome already made for it (resent now if this device owes
    /// it). Whether it committed.
    async fn readmit(&self, device: PublicKey) -> bool {
        if !self
            .inner
            .group
            .lock()
            .await
            .members()
            .unwrap_or_default()
            .iter()
            .any(|m| m.device == device)
        {
            return false;
        }
        // The newest packages only (an older one may be one it lost the
        // keys for with its state). Several from the newest second are
        // all tried: a fresh package made in the same second as the one
        // its first join used sorts either way.
        let kps = self.fetch_key_packages(&device).await;
        let newest = kps.first().map(|e| e.created_at);
        for kp in kps.into_iter().take_while(|e| Some(e.created_at) == newest) {
            let staged = {
                let mut g = self.inner.group.lock().await;
                let out = g.readmit(&kp);
                if out.is_ok()
                    && let Some(d) = g.pending_digest()
                {
                    self.note_auto(d);
                }
                out
            };
            match staged {
                Ok(out) => {
                    return match self.commit(out).await {
                        Ok(_) => {
                            tracing::debug!(device = %device.to_hex(), "readmitted a member");
                            true
                        }
                        Err(e) => {
                            tracing::warn!(device = %device.to_hex(), "readmission not published: {e}");
                            false
                        }
                    };
                }
                Err(MeshError::KeyPackage(e)) => {
                    tracing::debug!(device = %device.to_hex(), "no readmission with {}: {e}", kp.id);
                }
                Err(e) => {
                    tracing::warn!(device = %device.to_hex(), "readmission: {e}");
                    return false;
                }
            }
        }
        if self.inner.group.lock().await.welcome_wanted(&device) {
            self.resend_welcomes().await;
        }
        false
    }

    /// Ask again for readmission while this device stays behind (checked
    /// with the Welcome resends).
    async fn check_behind(&self) {
        let others: Vec<PublicKey> = {
            let g = self.inner.group.lock().await;
            if !g.behind() {
                return;
            }
            let me = self.device();
            g.members()
                .map(|ms| {
                    ms.into_iter()
                        .map(|m| m.device)
                        .filter(|d| *d != me)
                        .collect()
                })
                .unwrap_or_default()
        };
        let ages: Vec<Option<u64>> = others
            .iter()
            .map(|d| self.inner.presence.age_secs(&d.to_hex()))
            .collect();
        if !readmission_wanted(&ages) {
            tracing::debug!(
                "group events this device cannot open, but every member is heard: not behind"
            );
            return;
        }
        {
            let mut last = self
                .inner
                .last_rejoin
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if last.is_some_and(|t| t.elapsed() < REJOIN_REPEAT) {
                return;
            }
            *last = Some(std::time::Instant::now());
        }
        tracing::info!("this device seems to have fallen behind its mesh; asking for readmission");
        if let Err(e) = self.request_readmission().await {
            tracing::warn!("readmission request: {e}");
        }
    }

    /// A member links with this device and yet takes it for no member: the
    /// change that added it may have lost to another one, and the member
    /// that made it, adding it again, waits for a fresh key package. Or that
    /// member is only behind: then the package costs nothing. Nobody is
    /// asked, so no screen shows a request.
    async fn offer_fresh_key_package(&self) {
        {
            let mut last = self
                .inner
                .last_fresh_package
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if last.is_some_and(|t| t.elapsed() < REJOIN_REPEAT) {
                return;
            }
            *last = Some(std::time::Instant::now());
        }
        tracing::debug!(
            "a member's relay takes this device for no member: offering a fresh key package"
        );
        if let Err(e) = self.publish_key_package().await {
            tracing::debug!("fresh key package: {e}");
        }
    }

    /// Ask the members to readmit this device (ADR 0009): publish a fresh
    /// key package and send each member a rejoin request naming this
    /// device's branch. Members ahead of it answer; ones on its branch
    /// ignore it, so asking when not behind costs nothing. Done on its own
    /// when the device notices it fell behind ([`MeshGroup::behind`]).
    pub async fn request_readmission(&self) -> Result<(), DeviceError> {
        let (branch, members) = {
            let g = self.inner.group.lock().await;
            let branch = g.branch().ok_or(MeshError::NoMesh)?;
            let me = self.device();
            let members: Vec<PublicKey> = g
                .members()?
                .into_iter()
                .map(|m| m.device)
                .filter(|d| *d != me)
                .collect();
            (branch, members)
        };
        self.publish_key_package().await?;
        let name = self.name();
        for m in members {
            match marmot::transport::wrap_rejoin_request(
                self.inner.identity.keys(),
                &m,
                &name,
                Some(branch),
            ) {
                Ok(wrap) => {
                    let relays = self.inbox_relays(&m).await;
                    if let Err(e) = self.publish(&wrap, &relays).await {
                        tracing::debug!(device = %m.to_hex(), "rejoin request not delivered: {e}");
                    }
                }
                Err(e) => tracing::warn!("rejoin request: {e}"),
            }
        }
        Ok(())
    }

    /// A device's key packages, newest first, from this device's relays and
    /// the ones it lists.
    async fn fetch_key_packages(&self, device: &PublicKey) -> Vec<Event> {
        let mine = self.all_relays().await;
        let mut relays = mine.clone();
        let lists = self
            .fetch(
                Filter::new()
                    .kind(Kind::Custom(RELAY_LIST_KIND))
                    .author(*device)
                    .limit(1),
                &mine,
            )
            .await;
        // A mesh whose devices are its relays uses no others.
        if let Some(l) = lists
            .iter()
            .max_by_key(|e| e.created_at)
            .filter(|_| !self.built_in())
        {
            let theirs: Vec<String> = l
                .tags
                .iter()
                .filter_map(|t| match t.as_slice() {
                    [n, v] if n == "r" => Some(v.clone()),
                    [n, v, m] if n == "r" && m == "write" => Some(v.clone()),
                    _ => None,
                })
                .collect();
            relays = union(&relays, &theirs);
        }
        let mut kps = self
            .fetch(
                Filter::new()
                    .kind(Kind::Custom(KEY_PACKAGE_KIND))
                    .author(*device)
                    .limit(10),
                &relays,
            )
            .await;
        kps.sort_by_key(|e| std::cmp::Reverse(e.created_at));
        kps
    }

    /// Act on group changes. Boxed: committing a leave from here re-enters
    /// it through [`Self::commit`].
    fn handle(
        &self,
        changes: Vec<Change>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(self.handle_inner(changes))
    }

    async fn handle_inner(&self, changes: Vec<Change>) {
        let mut roster = false;
        // Before anyone is told: they look at it next.
        if changes
            .iter()
            .any(|c| matches!(c, Change::Roster(_) | Change::Removed))
        {
            self.note_mode().await;
        }
        for c in changes {
            match c {
                Change::Roster(r) => {
                    roster = true;
                    let _ = self.inner.events.send(DeviceEvent::Roster(r));
                }
                Change::App(ev) if ev.kind == MEMBER_ADVERT_KIND => self.on_advert(ev).await,
                Change::App(ev)
                    if [
                        crate::embed::PENDING_KIND,
                        crate::embed::SHOWING_KIND,
                        crate::embed::ASKING_KIND,
                    ]
                    .contains(&ev.kind)
                        && self.built_in() =>
                {
                    self.on_joining_news(&ev).await;
                }
                Change::App(ev) if ev.kind == crate::embed::REMOVAL_KIND && self.built_in() => {
                    self.on_removal_question(&ev).await;
                }
                Change::App(ev) => {
                    let _ = self.inner.events.send(DeviceEvent::App(ev));
                }
                Change::Removed => {
                    roster = true;
                    let _ = self.inner.events.send(DeviceEvent::Removed);
                }
                Change::Superseded {
                    own: true,
                    digest: _,
                    added,
                } if !added.is_empty() => self.add_again(added),
                Change::Superseded { own, digest, .. } => {
                    let auto = self
                        .inner
                        .auto_commits
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .contains(&digest);
                    if own && !auto {
                        let _ = self.inner.events.send(DeviceEvent::Superseded);
                    }
                }
                Change::LeaveRequested(who) => {
                    tracing::debug!(device = %who.to_hex(), "member asked to leave");
                    let dev = self.clone();
                    self.keep(tokio::spawn(async move {
                        // Spread out so members rarely commit it at once.
                        let jitter = rand::random::<u64>() % 3000;
                        tokio::time::sleep(Duration::from_millis(jitter)).await;
                        if let Err(e) = dev.commit_pending().await {
                            tracing::warn!("committing a leave: {e}");
                        }
                    }));
                }
            }
        }
        if roster {
            if let Err(e) = self.apply_roster().await {
                tracing::warn!("applying roster: {e}");
            }
            // The commit may have changed the relays or made the mesh
            // private.
            self.sync_relays(false).await;
            self.resubscribe_group(false).await;
            if self.in_mesh().await {
                self.send_advert().await;
            } else {
                self.publish_profile().await;
            }
        }
    }

    /// What a member's advert says about it. Returns whether it became
    /// reachable or stopped being so.
    fn take_advert(&self, ev: &AppEvent, name: Option<&String>) -> bool {
        let device = ev.pubkey;
        let now_says = {
            let mut r = self
                .inner
                .reachable
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let on = ev.tag("reachable") == Some("1");
            let changed = if on {
                r.insert(device)
            } else {
                r.remove(&device)
            };
            if on && changed {
                self.inner.reach_again.notify_one();
            }
            changed
        };
        {
            let mut r = self
                .inner
                .screens
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match crate::screen::ScreenOffer::from_tag(ev.tag("screen")) {
                crate::screen::ScreenOffer::None => r.remove(&device),
                offer => r.insert(device, offer),
            };
        }
        {
            let mut r = self
                .inner
                .controls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if ev.tag("control") == Some("1") {
                r.insert(device);
            } else {
                r.remove(&device);
            }
        }
        {
            let mut r = self
                .inner
                .opens
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if ev.tag("open") == Some("1") {
                r.insert(device);
            } else {
                r.remove(&device);
            }
        }
        let takes = ev.tag("lists") == Some("1");
        self.note_takes_lists(device, takes);
        if !takes {
            // It went back to an earlier version, which tells nobody.
            self.told_services(device, Vec::new());
        }
        // The name before the services, which [`Self::members`] reads the other
        // way around: whoever sees the services sees the name in their URLs.
        let renamed = name.is_some_and(|n| {
            let mut names = self
                .inner
                .names
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            names.insert(device, n.clone()).as_ref() != Some(n)
        });
        let offered = crate::services::from_tags(ev.tags.iter());
        let services_changed = {
            let mut s = self
                .inner
                .services
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let changed = s.get(&device).map_or(&[][..], Vec::as_slice) != offered.as_slice();
            if offered.is_empty() {
                s.remove(&device);
            } else {
                s.insert(device, offered.clone());
            }
            changed || (renamed && !offered.is_empty())
        };
        if services_changed {
            let _ = self.inner.events.send(DeviceEvent::Services { device });
        }
        now_says
    }

    async fn on_advert(&self, ev: AppEvent) {
        let device = ev.pubkey;
        // Shown in terminals and apps: no escapes, no overrides.
        let name = ev.tag("name").and_then(crate::clean_name);
        // Relays bring adverts in any order: an older one changes nothing.
        let late = {
            let mut all = self
                .inner
                .advert_at
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let late = all
                .get(&device)
                .is_some_and(|(at, came)| advert_late(ev.created_at, *at, came.elapsed()));
            if !late {
                all.insert(device, (ev.created_at, std::time::Instant::now()));
            }
            late
        };
        let now_says = !late && self.take_advert(&ev, name.as_ref());
        // A member that just started (its first advert says `hello`), or
        // that we have not heard from lately (back from offline), needs our
        // endpoints too: answer with our advert instead of making it wait
        // for our next tick. A restarted member knows nobody's endpoints:
        // the adverts it saw before are already marked seen, so catching
        // up does not bring them back, and the age alone misses a quick
        // restart.
        // A `hello` is always answered (replies never carry it, so it
        // cannot echo); the age-based case is debounced.
        let hello = ev.tag("hello") == Some("1");
        if late && !hello {
            return;
        }
        let ago = now().saturating_sub(ev.created_at);
        if hello {
            // Connections from before it started are dead. Counted by how
            // long it runs, not by its clock.
            let runs = ev
                .tags
                .iter()
                .find(|t| t.first().is_some_and(|n| n == "hello"))
                .and_then(|t| t.get(2)?.parse::<u64>().ok());
            self.inner.embed.transport.restarted(
                &device,
                Duration::from_secs(runs.unwrap_or(0).saturating_add(ago).saturating_add(5)),
            );
        }
        let stale = hello
            || self
                .inner
                .presence
                .age_secs(&device.to_hex())
                .is_none_or(|age| age > ADVERT_INTERVAL.as_secs() + 30);
        self.inner.presence.note(&device.to_hex());
        if stale && device != self.device() {
            let due = {
                let mut last = self
                    .inner
                    .last_reply
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                let due = hello
                    || last
                        .get(&device)
                        .is_none_or(|t| t.elapsed() > ADVERT_REPLY_DEBOUNCE);
                if due {
                    last.insert(device, std::time::Instant::now());
                }
                due
            };
            // One reply answers every member that needs it (an advert goes
            // to the whole mesh): a device back from offline sees each
            // member stale at once, and one reply per member made N
            // adverts that every member decrypted and saved.
            if due
                && !self
                    .inner
                    .reply_pending
                    .swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                let dev = self.clone();
                self.keep(tokio::spawn(async move {
                    tokio::time::sleep(
                        ADVERT_REPLY_GATHER + Duration::from_millis(rand::random::<u64>() % 1000),
                    )
                    .await;
                    dev.inner
                        .reply_pending
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                    dev.send_advert().await;
                }));
            }
        }
        if late {
            return;
        }
        if device != self.device() {
            self.on_relay_tags(&device, &ev).await;
            if now_says && self.built_in() {
                self.refresh_stun().await;
            }
        }
        if !ev.content.is_empty()
            && let Err(e) = self.inner.dp.ingest_advert(&ev.content).await
        {
            tracing::debug!("advert not used: {e}");
        }
        let _ = self.inner.events.send(DeviceEvent::Advert { device, name });
    }

    /// Admit exactly the current members to streams and the data plane.
    async fn apply_roster(&self) -> Result<(), DeviceError> {
        let _one = self.inner.applying_roster.lock().await;
        self.inner.roster_changed.notify_one();
        let me = self.device();
        let held = self.inner.group.lock().await.held_out();
        let others: Vec<PublicKey> = self
            .inner
            .group
            .lock()
            .await
            .members()
            .unwrap_or_default()
            .into_iter()
            .map(|m| m.device)
            .filter(|d| *d != me && !held.contains(d))
            .collect();
        let mut extra: HashMap<PublicKey, Vec<std::net::SocketAddr>> = HashMap::new();
        let mut known = HashMap::new();
        {
            let e = &self.inner.embed;
            e.host
                .relay
                .set_members(others.iter().copied().chain([me]).collect());
            {
                let mut all = e.addresses.lock().unwrap_or_else(|p| p.into_inner());
                let mut near = e.nearby.lock().unwrap_or_else(|p| p.into_inner());
                let before = all.len() + near.len();
                if !others.is_empty()
                    || e.joining
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .is_empty()
                {
                    all.retain(|d, _| others.contains(d));
                    near.retain(|d, _| others.contains(d));
                }
                if all.len() + near.len() != before {
                    e.addresses_unsaved
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }
                known.clone_from(&*near);
                for (d, at) in all.iter() {
                    known.entry(*d).or_default().extend(at);
                }
            }
            if others.is_empty() {
                extra.clone_from(&e.joining.lock().unwrap_or_else(|p| p.into_inner()));
            }
            let mut p = e.pending.lock().unwrap_or_else(|p| p.into_inner());
            p.retain(|d, until| *until > now() && !others.contains(d) && !held.contains(d));
            let at = e.asking.lock().unwrap_or_else(|p| p.into_inner());
            extra.extend(
                p.keys()
                    .map(|d| (*d, at.get(d).copied().into_iter().collect())),
            );
        }
        let linked: Vec<PublicKey> = others
            .iter()
            .copied()
            .chain(extra.keys().copied())
            .collect();
        self.inner.embed.transport.retain(&linked);
        {
            let mut v = self.inner.vouches.lock().unwrap_or_else(|p| p.into_inner());
            v.retain(|d, _| others.contains(d));
            self.inner
                .shown
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .retain(|d, _| *d == me || others.contains(d));
            self.inner
                .reaches
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .retain(|d| others.contains(d));
            let mut s = self.inner.sync.lock().unwrap_or_else(|p| p.into_inner());
            let before = s.hosts.len();
            s.hosts.retain(|h| others.iter().any(|d| d.to_hex() == *h));
            if s.hosts.len() != before {
                self.inner
                    .sync_unsaved
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        self.inner.streams.retain_members(&linked).await;
        // What departed members' adverts said goes with them; a member
        // added back sends a new advert.
        for set in [
            &self.inner.reachable,
            &self.inner.controls,
            &self.inner.opens,
        ] {
            set.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|d| others.contains(d));
        }
        self.inner
            .screens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|d, _| others.contains(d));
        self.inner
            .advert_at
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|d, _| *d == me || others.contains(d));
        let members: Vec<Member> = others
            .into_iter()
            .map(|device| Member {
                device,
                addresses: {
                    let mut a = self
                        .inner
                        .cfg
                        .peer_addresses
                        .get(&device)
                        .cloned()
                        .unwrap_or_default();
                    a.extend(known.get(&device).into_iter().flatten());
                    a
                },
                pending: false,
            })
            .chain(extra.into_iter().map(|(device, mut addresses)| {
                addresses.extend(
                    self.inner
                        .cfg
                        .peer_addresses
                        .get(&device)
                        .into_iter()
                        .flatten(),
                );
                Member {
                    device,
                    addresses,
                    pending: true,
                }
            }))
            .collect();
        self.inner
            .join_requests
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|d, _| !members.iter().any(|m| !m.pending && m.device == *d));
        self.inner.dp.set_members(&members).await?;
        self.refresh_stun().await;
        Ok(())
    }

    /// Ask the STUN servers that hold now ([`effective_stun`]) from now on.
    async fn refresh_stun(&self) {
        let g = self.inner.group.lock().await;
        let all = self
            .inner
            .embed
            .addresses
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.inner
            .dp
            .set_stun_servers(stun_of(&self.inner.cfg, &g, &all, &self.device(), |d| {
                self.reach_rank(d)
            }));
    }

    /// Which members to count on for being reached: those proven to be, then
    /// those that say so or have not been heard from yet, and no others.
    fn reach_rank(&self, device: &PublicKey) -> Option<u8> {
        if self.was_reached(device) {
            return Some(0);
        }
        let says = self
            .inner
            .reachable
            .lock()
            .is_ok_and(|r| r.contains(device));
        (says || self.inner.presence.age_secs(&device.to_hex()).is_none()).then_some(1)
    }

    /// Let `device` link and use this device's relay, and nothing else,
    /// while it is being added.
    async fn expect(&self, device: PublicKey, since: u64, by: PublicKey) {
        let e = &self.inner.embed;
        let for_ = crate::embed::PENDING_FOR.as_secs();
        let until = since.min(now()) + for_;
        // An old notice, read while catching up, opens nothing.
        // Nor does one about a device that is being removed, or is here.
        if until <= now()
            || self
                .inner
                .group
                .lock()
                .await
                .members()
                .unwrap_or_default()
                .iter()
                .any(|m| m.device == device)
        {
            return;
        }
        {
            let mut p = e.pending.lock().unwrap_or_else(|p| p.into_inner());
            if p.len() >= crate::embed::PENDING_MAX && !p.contains_key(&device) {
                tracing::warn!("too many devices being added at once");
                return;
            }
            // One member cannot keep the others from adding a device.
            let mut from = e.pending_by.lock().unwrap_or_else(|p| p.into_inner());
            from.retain(|d, _| p.contains_key(d));
            if by != self.device()
                && !p.contains_key(&device)
                && from.values().filter(|b| **b == by).count() >= crate::embed::PENDING_MAX / 4
            {
                return;
            }
            from.insert(device, by);
            p.insert(device, until);
        }
        if let Err(e) = self.apply_roster().await {
            tracing::warn!("admitting a device being added: {e}");
        }
        // It was refused until now and tries again in its own time.
        self.inner.dp.redial(&[device]).await;
    }

    /// Whether `device` is linked without being a member (being added, or
    /// this device is joining its mesh).
    #[must_use]
    pub fn is_outsider(&self, device: &PublicKey) -> bool {
        !self.inner.dp.is_full_member(device)
    }

    /// Serve this device's relay on a stream.
    pub async fn serve_relay(&self, from: PublicKey, r: crate::apps::IncomingRelay) {
        if let Ok((s, r)) = r.accept().await {
            self.inner.embed.host.serve(&from, s, r).await;
        }
    }

    /// Connections the relay transport makes, for the client to serve.
    #[must_use]
    pub fn relay_connections(&self) -> Option<mpsc::UnboundedReceiver<crate::streams::Connection>> {
        self.inner
            .embed
            .transport
            .to_serve
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    pub fn note_connection(&self, c: &crate::streams::Connection) {
        self.inner.embed.transport.note(c.clone());
    }

    /// What a pairing code names with built-in relays: this device, and the
    /// members with a public address, each with it. `None` on a mesh that
    /// has not switched.
    #[must_use]
    pub fn pairing_hints(&self) -> Option<Vec<String>> {
        if !self.built_in() {
            return None;
        }
        let e = &self.inner.embed;
        let mine = match self.inner.cfg.dataplane.reachability {
            crate::dataplane::Reachability::Public { external_addr } => external_addr,
            crate::dataplane::Reachability::BehindNat => None,
        };
        let with = |d: &PublicKey, a: Option<&std::net::SocketAddr>| {
            crate::embed::url_of(d) + &a.map(|a| format!("#{a}")).unwrap_or_default()
        };
        let mine = mine.or_else(|| crate::embed::home_address(e.port?));
        let mut out = vec![with(&self.device(), mine.as_ref())];
        let known = e.addresses.lock().unwrap_or_else(|p| p.into_inner());
        // A few will do, and a QR code holds only so much.
        let of = known
            .iter()
            .filter(|(d, _)| self.inner.dp.is_full_member(d));
        let mut best: Vec<_> = of
            .filter_map(|(d, a)| Some((self.reach_rank(d)?, *d, a.first())))
            .collect();
        best.sort_unstable();
        out.extend(best.into_iter().take(3).map(|(_, d, a)| with(&d, a)));
        Some(out)
    }

    /// Whether this device offers control (a terminal).
    #[must_use]
    pub fn control_offered(&self) -> bool {
        self.inner
            .control_offered
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Offer control or stop: members learn it from the next advert, sent
    /// now when it changed.
    pub async fn set_control_offered(&self, on: bool) {
        if self
            .inner
            .control_offered
            .swap(on, std::sync::atomic::Ordering::Relaxed)
            != on
        {
            self.send_advert().await;
        }
    }

    /// What this device offers of its screen.
    #[must_use]
    pub fn screen_offered(&self) -> crate::screen::ScreenOffer {
        self.inner
            .screen_offered
            .lock()
            .map_or_else(|_| crate::screen::ScreenOffer::default(), |o| *o)
    }

    /// Offer the screen or stop: members learn it from the next advert, sent
    /// now when it changed.
    pub async fn set_screen_offered(&self, offer: crate::screen::ScreenOffer) {
        let old = self
            .inner
            .screen_offered
            .lock()
            .map_or(offer, |mut o| std::mem::replace(&mut *o, offer));
        if old != offer {
            self.send_advert().await;
        }
    }

    /// The services this device offers.
    #[must_use]
    pub fn offered_services(&self) -> Vec<Service> {
        self.inner
            .offered
            .lock()
            .map(|o| o.clone())
            .unwrap_or_default()
    }

    /// Offer these services, of which the advert names `named` (at most
    /// [`crate::services::MAX_SERVICES`]): the next one, sent now when that
    /// changed. Serving them, and telling members the others, is the
    /// client's job.
    pub async fn set_offered_services(&self, services: Vec<Service>, named: Vec<Service>) {
        let set = |list: &StdMutex<Vec<Service>>, new: Vec<Service>| match list.lock() {
            Ok(mut o) if *o != new => {
                *o = new;
                true
            }
            _ => false,
        };
        let readvertise = set(&self.inner.named, named);
        if set(&self.inner.offered, services) {
            let _ = self.inner.events.send(DeviceEvent::Services {
                device: self.inner.identity.public_key(),
            });
        }
        if readvertise {
            self.send_advert().await;
        }
    }

    /// Whether this device runs reachable from the internet.
    fn is_reachable(&self) -> bool {
        matches!(
            self.inner.cfg.dataplane.reachability,
            crate::dataplane::Reachability::Public { .. }
        )
    }

    /// This device's name, as members see it.
    pub fn name(&self) -> String {
        self.inner
            .my_name
            .lock()
            .map(|n| n.clone())
            .unwrap_or_else(|_| self.inner.cfg.name.clone())
    }

    /// Rename this device and tell the members now (an advert carries the
    /// name), instead of on the next advert tick or restart. Blank names
    /// are ignored.
    pub async fn set_name(&self, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        {
            let mut n = self
                .inner
                .my_name
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *n == name {
                return;
            }
            *n = name.to_string();
        }
        self.send_advert().await;
    }

    /// Send this device's advert to the group now.
    pub async fn send_advert(&self) {
        let hello = !self
            .inner
            .greeted
            .load(std::sync::atomic::Ordering::Relaxed);
        let Some(ev) = self.advert(hello, None).await else {
            return;
        };
        let all = self.all_relays().await;
        // Members follow each other's relays: this device's own is enough,
        // except to be heard where it was not yet.
        let relays = if hello {
            all
        } else if self.built_in() {
            all.into_iter()
                .filter(|r| ordinary(r) || self.is_own(r))
                .collect()
        } else if self.all_hosts().await {
            all
        } else {
            all.into_iter().filter(ordinary).collect()
        };
        match self.publish(&ev, &relays).await {
            Ok(()) => self
                .inner
                .greeted
                .store(true, std::sync::atomic::Ordering::Relaxed),
            Err(e) => tracing::warn!("advert not published: {e}"),
        }
    }

    /// Tell members whose relays just opened that this device started: they
    /// may hold connections from its last run. Returns who has it.
    async fn greet(&self, who: Vec<PublicKey>) -> Vec<PublicKey> {
        if who.is_empty() || !self.built_in() {
            return Vec::new();
        }
        let Some(ev) = self.advert(true, None).await else {
            return Vec::new();
        };
        let sent = who.into_iter().map(|d| {
            let ev = &ev;
            async move {
                let relay = crate::embed::url_of(&d);
                let sent = publish_one(&self.inner.client, ev, &relay);
                matches!(
                    tokio::time::timeout(Duration::from_secs(5), sent).await,
                    Ok(Ok(()))
                )
                .then_some(d)
            }
        });
        futures_util::future::join_all(sent)
            .await
            .into_iter()
            .flatten()
            .collect()
    }

    /// This device's advert. `keep`: how long relays keep it, when not as
    /// usual.
    async fn advert(&self, hello: bool, keep: Option<Duration>) -> Option<Event> {
        let advert = match self.inner.dp.local_advert().await {
            Ok(a) => a,
            Err(e) => {
                tracing::debug!("no local advert: {e}");
                None
            }
        };
        let mut more = vec![
            vec!["relay".to_string(), "1".to_string()],
            vec!["lists".to_string(), "1".to_string()],
        ];
        let named = self
            .inner
            .named
            .lock()
            .map(|n| n.clone())
            .unwrap_or_default();
        let reached: Vec<String> = self
            .inner
            .reaches
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .take(16)
            .map(crate::npub)
            .collect();
        if !reached.is_empty() {
            more.push(["reaches".to_string()].into_iter().chain(reached).collect());
        }
        if let Some(offer) = self.screen_offered().tag() {
            more.push(vec!["screen".to_string(), offer.to_string()]);
        }
        let all_hosts = self.all_hosts().await;
        let mut g = self.inner.group.lock().await;
        if !g.in_mesh() {
            return None;
        }
        g.expire_news = all_hosts;
        let ev = g.send_advert(
            advert.as_deref(),
            &self.name(),
            self.is_reachable(),
            self.control_offered(),
            hello.then(|| now().saturating_sub(self.inner.started)),
            &named,
            more,
            keep,
        );
        match ev {
            Ok(ev) => Some(ev),
            Err(e) => {
                tracing::warn!("advert: {e}");
                None
            }
        }
    }

    /// Send an app event of `kind` to every member.
    pub async fn send_app(
        &self,
        kind: u16,
        tags: Vec<Vec<String>>,
        content: String,
    ) -> Result<(), DeviceError> {
        let ev = self
            .inner
            .group
            .lock()
            .await
            .send_app(kind, tags, content)?;
        let relays = self.all_relays().await;
        self.publish(&ev, &relays).await
    }

    // ---- membership ----------------------------------------------------

    /// Publish a staged commit, then apply it (or drop it on failure), then
    /// deliver its Welcomes. Returns whether a relay accepted every
    /// Welcome; the ones not accepted (and the others, until their device
    /// shows up) are resent in the background.
    async fn commit(&self, out: Outgoing) -> Result<bool, DeviceError> {
        if let Err(e) = self.require_relay().await {
            let undone = self.inner.group.lock().await.abandon()?;
            Box::pin(self.handle(undone)).await;
            return Err(e);
        }
        let relays = self.all_relays().await;
        if let Err(e) = self.publish(&out.commit, &relays).await {
            let undone = self.inner.group.lock().await.abandon()?;
            Box::pin(self.handle(undone)).await;
            // A relay that still looked connected (nothing sent on it since
            // the network went away) times out instead of failing at once:
            // the same island, found out later.
            if reached_no_relay(&e) {
                return Err(no_relay(&relays));
            }
            return Err(e);
        }
        let changes = self.inner.group.lock().await.confirm()?;
        self.inner.group.lock().await.owe_welcomes(&out.welcomes)?;
        self.handle(changes).await;
        let mut all = true;
        for w in &out.welcomes {
            let accepted = self.deliver_welcome(w).await;
            self.inner
                .group
                .lock()
                .await
                .welcome_attempted(&w.invitee, accepted)?;
            all &= accepted;
        }
        Ok(all)
    }

    async fn commit_pending(&self) -> Result<(), DeviceError> {
        let out = {
            let mut g = self.inner.group.lock().await;
            let out = g.commit_pending()?;
            if let Some(d) = g.pending_digest() {
                self.note_auto(d);
            }
            out
        };
        if let Some(out) = out {
            self.commit(out).await?;
        }
        Ok(())
    }

    /// A device's inbox relays (kind 10050), or ours when it has none.
    async fn inbox_relays(&self, device: &PublicKey) -> Vec<String> {
        let mine = self.all_relays().await;
        if self.built_in() || !mine.iter().any(ordinary) {
            return mine;
        }
        let lists = self
            .fetch(
                Filter::new()
                    .kind(Kind::Custom(INBOX_RELAYS_KIND))
                    .author(*device)
                    .limit(1),
                &mine,
            )
            .await;
        let theirs: Vec<String> = lists
            .iter()
            .max_by_key(|e| e.created_at)
            .map(|e| {
                e.tags
                    .iter()
                    .filter_map(|t| match t.as_slice() {
                        [n, v, ..] if n == "relay" => Some(v.clone()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        if theirs.is_empty() {
            mine
        } else {
            union(&theirs, &[])
        }
    }

    /// Create a mesh named `name`. Its devices are its relays.
    pub async fn create(&self, name: &str) -> Result<(), DeviceError> {
        self.create_mesh(name, &[crate::embed::url_of(&self.device())], true)
            .await
    }

    /// Create a mesh that uses this device's relays, as before built-in
    /// relays, so devices with an older version can be added. It switches
    /// like any other such mesh (see [`Self::relay_status`]).
    pub async fn create_on_relays(&self, name: &str) -> Result<(), DeviceError> {
        self.create_mesh(name, &self.inner.cfg.relays, false).await
    }

    async fn create_mesh(
        &self,
        name: &str,
        relays: &[String],
        built_in: bool,
    ) -> Result<(), DeviceError> {
        self.inner
            .group
            .lock()
            .await
            .create(name, relays, built_in)?;
        self.note_mode().await;
        let _ = self.inner.events.send(DeviceEvent::Joined);
        self.sync_relays(true).await;
        self.apply_roster().await?;
        self.send_advert().await;
        Ok(())
    }

    /// Follow the mesh's relay setting after its state changed.
    async fn note_mode(&self) {
        let on = self.inner.group.lock().await.built_in();
        if self
            .inner
            .built_in
            .swap(on, std::sync::atomic::Ordering::SeqCst)
            != on
        {
            self.inner
                .last_resort
                .store(false, std::sync::atomic::Ordering::SeqCst);
            if on {
                tracing::info!("the mesh's devices are its relays now");
            }
        }
    }

    /// Devices that asked to join (scanned this device's QR) in the last
    /// 15 minutes and are not members yet, oldest first, one per device.
    /// Fetched from the relays, so it works in a process started after
    /// the request arrived (`noscat mesh requests` next to a service).
    pub async fn pending_joins(&self) -> Vec<PendingJoin> {
        if !self.in_mesh().await {
            return Vec::new();
        }
        let relays = self.all_relays().await;
        // Gift wraps carry a randomized past time: look back as the inbox
        // does, then judge age by the request inside.
        let events = self
            .fetch(
                Filter::new()
                    .kind(Kind::GiftWrap)
                    .pubkey(self.device())
                    .since(Timestamp::from_secs(
                        now().saturating_sub(GIFT_WRAP_LOOKBACK_SECS),
                    )),
                &relays,
            )
            .await;
        let members: BTreeSet<PublicKey> = self
            .inner
            .group
            .lock()
            .await
            .members()
            .unwrap_or_default()
            .iter()
            .map(|m| m.device)
            .collect();
        let mut latest: BTreeMap<PublicKey, PendingJoin> = BTreeMap::new();
        for ev in &events {
            let Ok(Some(req)) =
                marmot::transport::unwrap_join_request(self.inner.identity.keys(), ev)
            else {
                continue;
            };
            if now().saturating_sub(req.created_at) > JOIN_REQUEST_TTL_SECS
                || members.contains(&req.sender)
            {
                continue;
            }
            if latest
                .get(&req.sender)
                .is_some_and(|p| p.asked_at >= req.created_at)
            {
                continue;
            }
            latest.insert(
                req.sender,
                PendingJoin {
                    device: req.sender,
                    to: self.device(),
                    name: req.name,
                    asked_at: req.created_at,
                    code: String::new(),
                },
            );
        }
        if self.built_in() {
            let seen = self
                .inner
                .join_requests
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            for (d, j) in seen.iter().filter(|(d, j)| {
                now().saturating_sub(j.received) <= JOIN_REQUEST_TTL_SECS && !members.contains(d)
            }) {
                let p = latest.entry(*d).or_insert(PendingJoin {
                    device: *d,
                    to: j.to,
                    name: None,
                    asked_at: j.received,
                    code: String::new(),
                });
                p.to = j.to;
            }
        }
        {
            // One answered before its device was removed again is over.
            let g = self.inner.group.lock().await;
            latest.retain(|d, p| g.removed_at(d).is_none_or(|at| p.asked_at > at));
        }
        let mut out: Vec<PendingJoin> = latest.into_values().collect();
        out.sort_by_key(|p| p.asked_at);
        for p in &mut out {
            p.code = self.code_of(p.device, p.to).await.unwrap_or_default();
        }
        // Pushed out by newer ones meanwhile. Nothing to compare: not shown.
        out.retain(|p| !p.code.is_empty());
        out
    }

    /// Add a device to the mesh by its key. Its newest key package is
    /// fetched from this device's relays and the ones it lists.
    pub async fn invite(&self, device: PublicKey) -> Result<Invited, DeviceError> {
        // Nothing but a forgery makes two keys with one code.
        let asking: Vec<(PublicKey, PublicKey)> = self
            .inner
            .join_requests
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(d, j)| (*d, j.to))
            .collect();
        if let Some((_, to)) = asking.iter().find(|(d, _)| *d == device)
            && let Some(code) = self.code_of(device, *to).await
        {
            for (d, to) in asking.iter().filter(|(d, _)| *d != device) {
                if self.code_of(*d, *to).await.as_ref() == Some(&code) {
                    return Err(DeviceError::Other("two devices ask with the same code: one imitates the other, so neither is added".into()));
                }
            }
        }
        let r = self.invite_inner(device).await;
        // Answered, and not before: the device asks on until it is in. A
        // later request (after a removal, say) is reported again.
        self.inner
            .join_requests
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&device);
        r
    }

    /// This device added these, and another change made at the same moment
    /// won. They may think they are in, and nobody else knows them.
    fn add_again(&self, devices: Vec<PublicKey>) {
        // It may ask right away (see `ask_back`): that is a new matter.
        self.inner
            .readmitting
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|d, _| !devices.contains(d));
        let dev = self.clone();
        let h = tokio::spawn(async move {
            for d in devices {
                let wanted = {
                    let g = dev.inner.group.lock().await;
                    g.in_mesh()
                        && g.removed_at(&d).is_none()
                        && !g
                            .members()
                            .unwrap_or_default()
                            .iter()
                            .any(|m| m.device == d)
                };
                if !wanted {
                    continue;
                }
                tracing::info!(device = %d.to_hex(), "adding a device again: another change was made at the same moment");
                if let Err(e) = dev.invite_inner(d).await {
                    tracing::warn!(device = %d.to_hex(), "adding a device again: {e}");
                    let _ = dev.inner.events.send(DeviceEvent::Superseded);
                }
            }
        });
        self.keep(h);
    }

    async fn invite_inner(&self, device: PublicKey) -> Result<Invited, DeviceError> {
        // On an island the key package fetch would find nothing and blame
        // the device.
        self.require_relay().await?;
        // It brings its key package once it joins: with built-in relays when
        // the members let it in, otherwise to the relays.
        let wait = if self.built_in() {
            self.expect(device, now(), self.device()).await;
            self.send_app(crate::embed::PENDING_KIND, Vec::new(), crate::npub(&device))
                .await?;
            Duration::from_secs(60)
        } else {
            Duration::from_secs(10)
        };
        let end = std::time::Instant::now() + wait;
        let mut last = None;
        loop {
            for kp in self.fetch_key_packages(&device).await {
                let staged = self.inner.group.lock().await.add(std::slice::from_ref(&kp));
                match staged {
                    Ok(out) => {
                        let welcome_accepted = self.commit(out).await?;
                        return Ok(Invited { welcome_accepted });
                    }
                    // A relay may still have one from before: the device
                    // brings a fresh one.
                    Err(MeshError::KeyPackage(e)) => last = Some(e),
                    Err(e) => return Err(e.into()),
                }
            }
            if std::time::Instant::now() >= end {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Err(DeviceError::NoKeyPackage(match last {
            Some(e) => format!("{} ({e})", device.to_hex()),
            None => device.to_hex(),
        }))
    }

    /// The mesh's relays outside its devices (empty outside a mesh). With
    /// built-in relays these are the last resort, and there may be none.
    pub async fn mesh_relays(&self) -> Vec<String> {
        self.inner
            .group
            .lock()
            .await
            .relays()
            .unwrap_or_default()
            .into_iter()
            .filter(ordinary)
            .collect()
    }

    /// Whether the mesh is private: its devices use only its relays and
    /// log in to them. A mesh with built-in relays is.
    pub async fn is_private(&self) -> bool {
        self.built_in() || self.inner.group.lock().await.is_private()
    }

    /// Replace the mesh's relays (admins). The commit goes out on the
    /// relays in use now, where every member listens; each member then
    /// moves to the new list. With built-in relays the list is the last
    /// resort, and may be empty: none is ever asked then.
    pub async fn set_mesh_relays(&self, relays: &[String]) -> Result<(), DeviceError> {
        let none = [crate::embed::url_of(&self.device())];
        let relays = if relays.is_empty() && self.built_in() {
            &none
        } else {
            relays
        };
        let out = self.inner.group.lock().await.set_relays(relays)?;
        self.commit(out).await.map(|_| ())
    }

    /// The mesh's STUN servers (`ip:port`); empty when it lists none.
    pub async fn mesh_stun(&self) -> Vec<String> {
        self.inner.group.lock().await.stun()
    }

    /// Replace the mesh's STUN servers (admins; empty removes them). Every
    /// member uses the new list at once.
    pub async fn set_mesh_stun(&self, servers: &[String]) -> Result<(), DeviceError> {
        let out = self.inner.group.lock().await.set_stun(servers)?;
        self.commit(out).await.map(|_| ())
    }

    /// Make the mesh private (its devices use only its relays, log in to
    /// them, and leave the public ones) or shared again (admins).
    pub async fn set_private(&self, private: bool) -> Result<(), DeviceError> {
        if self.built_in() {
            return Err(MeshError::NotAllowed(
                "a mesh whose devices are its relays is always private".into(),
            )
            .into());
        }
        if !private {
            let out = self.inner.group.lock().await.set_private(false)?;
            return self.commit(out).await.map(|_| ());
        }
        self.inner
            .going_private
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.sync_relays(false).await;
        let r = async {
            let out = self.inner.group.lock().await.set_private(true)?;
            self.commit(out).await.map(|_| ())
        }
        .await;
        self.inner
            .going_private
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.sync_relays(false).await;
        r
    }

    /// Remove devices from the mesh.
    pub async fn remove(&self, devices: &[PublicKey]) -> Result<(), DeviceError> {
        let out = self.inner.group.lock().await.remove(devices)?;
        self.commit(out).await.map(|_| ())
    }

    /// Wait for an invitation from `inviter` and join its mesh. The key
    /// package is (re)published first so the inviter can find it.
    /// `relays`, when not empty, are a private mesh's relays (from its
    /// pairing code): the join then goes through them alone, logged in.
    pub async fn join(
        &self,
        inviter: PublicKey,
        relays: &[String],
        timeout: Duration,
    ) -> Result<(), DeviceError> {
        if self.in_mesh().await {
            return Err(MeshError::AlreadyInMesh.into());
        }
        let e = &self.inner.embed;
        let built_in = relays.iter().any(|r| crate::embed::device_of(r).is_some());
        let mut named: HashMap<PublicKey, Vec<std::net::SocketAddr>> = HashMap::new();
        let mut plain = Vec::new();
        if built_in {
            for (url, at) in relays.iter().map(|r| crate::embed::split_hint(r)) {
                if let Some(d) = crate::embed::device_of(&url) {
                    named.entry(d).or_default().extend(at);
                    plain.push(url);
                }
            }
            *e.joining.lock().unwrap_or_else(|p| p.into_inner()) = named;
            self.apply_roster().await?;
        } else if relays.is_empty()
            && self
                .inner
                .join_relays
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty()
        {
            self.inner
                .joining_open
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.sync_relays(false).await;
        }
        let r = self
            .join_inner(inviter, if built_in { &plain } else { relays }, timeout)
            .await;
        let named = std::mem::take(&mut *e.joining.lock().unwrap_or_else(|p| p.into_inner()));
        if r.is_err() {
            self.inner
                .expected_inviters
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear();
            // The devices the code named are let go.
            let _ = self.apply_roster().await;
        } else {
            // Now, not at the next flush: the apps start anew after a join.
            for (d, at) in named.into_iter().filter(|(_, at)| !at.is_empty()) {
                let of = if at.iter().any(crate::embed::at_home) {
                    &e.nearby
                } else {
                    &e.addresses
                };
                of.lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .entry(d)
                    .or_insert(at);
            }
            self.save_addresses().await;
        }
        let open = self
            .inner
            .joining_open
            .swap(false, std::sync::atomic::Ordering::SeqCst);
        let hinted = !std::mem::take(
            &mut *self
                .inner
                .join_relays
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        )
        .is_empty();
        // After a join the mesh's relays rule (the roster change already
        // synced them); after a failure, go back to this device's own.
        if (hinted || open) && r.is_err() {
            self.sync_relays(false).await;
        }
        r
    }

    /// Send `inviter` a join request (best effort).
    async fn ask_to_join(&self, inviter: &PublicKey) {
        match marmot::transport::wrap_join_request(
            self.inner.identity.keys(),
            inviter,
            &self.name(),
        ) {
            Ok(wrap) => {
                let relays = self.inbox_relays(inviter).await;
                if let Err(e) = self.publish(&wrap, &relays).await {
                    tracing::warn!("join request not delivered: {e}");
                }
            }
            Err(e) => tracing::warn!("join request: {e}"),
        }
    }

    async fn offer_key_package(&self, inviter: &PublicKey, offered: &mut BTreeSet<String>) {
        let own = crate::embed::url_of(&self.device());
        let up: Vec<String> = self
            .inner
            .client
            .relays()
            .await
            .iter()
            .filter(|(_, r)| r.status() == RelayStatus::Connected)
            .map(|(u, _)| relay_key(u.as_str()))
            .filter(|u| *u != own && !offered.contains(u))
            .collect();
        if up.is_empty() {
            if !offered.is_empty() {
                return;
            }
            let named: Vec<PublicKey> = self
                .inner
                .embed
                .joining
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .keys()
                .copied()
                .collect();
            self.inner.dp.redial(&named).await;
            return;
        }
        let mine = Filter::new()
            .kind(Kind::Custom(KEY_PACKAGE_KIND))
            .author(self.device())
            .limit(1);
        let kept = self
            .inner
            .client
            .fetch_events(ReqTarget::single(own.as_str(), [mine]))
            .timeout(Duration::from_secs(3))
            .await;
        let Some(kp) = kept.ok().and_then(|e| e.into_iter().next()) else {
            return;
        };
        for r in up {
            if publish_one(&self.inner.client, &kp, &r).await.is_ok() {
                offered.insert(r);
            }
        }
        // Often that was all it took.
        if !self.in_mesh().await {
            self.ask_to_join(inviter).await;
        }
    }

    async fn join_inner(
        &self,
        inviter: PublicKey,
        relays: &[String],
        timeout: Duration,
    ) -> Result<(), DeviceError> {
        let hints = union(relays, &[]);
        if !relays.is_empty() && hints.is_empty() {
            return Err(DeviceError::Other(
                "no valid relay url (wss://host) to join through".into(),
            ));
        }
        if !hints.is_empty() {
            *self
                .inner
                .join_relays
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = hints;
            self.sync_relays(false).await;
        }
        let mut rx = self.subscribe();
        // Any member the code named may let this device in: the one scanned
        // may only be within reach of the others.
        let mut inviters = vec![inviter];
        inviters.extend(
            self.inner
                .embed
                .joining
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .keys()
                .filter(|d| **d != inviter),
        );
        *self
            .inner
            .expected_inviters
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = inviters;
        // First the lists: an inviter that finds the key package looks there
        // for where to send the invitation, and White Noise insists on them.
        self.publish_relay_lists().await;
        self.publish_key_package().await?;
        // Ask the inviter's device to prompt its user. Best effort: an
        // invite by npub works without it.
        self.ask_to_join(&inviter).await;
        // An invitation that arrived before now is still on the relays.
        let relays = self.all_relays().await;
        let stored = self
            .fetch(
                Filter::new()
                    .kind(Kind::GiftWrap)
                    .pubkey(self.device())
                    .since(Timestamp::from_secs(
                        now().saturating_sub(GIFT_WRAP_LOOKBACK_SECS),
                    )),
                &relays,
            )
            .await;
        for ev in stored {
            self.on_event(&ev).await?;
            if self.in_mesh().await {
                return Ok(());
            }
        }
        let wait = async {
            // Ask again now and then: one request can be lost (a relay
            // connection still coming up, the inviter not yet listening).
            // The inviter reports the device once either way.
            let mut again = tokio::time::interval_at(
                tokio::time::Instant::now() + JOIN_REQUEST_REPEAT,
                JOIN_REQUEST_REPEAT,
            );
            // The mesh's devices let this one in only once a member adds it,
            // so their relays come up at different times: each gets the key
            // package and the request when it does.
            let mut offer = tokio::time::interval(Duration::from_secs(1));
            let mut offered: BTreeSet<String> = BTreeSet::new();
            loop {
                tokio::select! {
                    ev = rx.recv() => match ev {
                        Ok(DeviceEvent::Joined) => return Ok(()),
                        Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => {
                            return Err(DeviceError::Other("device stopped".into()));
                        }
                    },
                    _ = again.tick() => self.ask_to_join(&inviter).await,
                    _ = offer.tick(), if !self.inner.embed.joining.lock().unwrap_or_else(|p| p.into_inner()).is_empty() => self.offer_key_package(&inviter, &mut offered).await,
                }
            }
        };
        let r = tokio::time::timeout(timeout, wait).await;
        if !matches!(r, Ok(Ok(()))) {
            self.inner
                .expected_inviters
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear();
        }
        r.map_err(|_| DeviceError::Timeout("an invitation"))?
    }

    /// Leave the mesh: step down as admin, ask the others to remove this
    /// device, and wait up to `timeout` for it. The last device of a mesh
    /// (or one no member answers) forgets the mesh locally.
    pub async fn leave(&self, timeout: Duration) -> Result<(), DeviceError> {
        let (alone, admin) = {
            let g = self.inner.group.lock().await;
            if !g.in_mesh() {
                return Err(MeshError::NoMesh.into());
            }
            (g.members()?.len() <= 1, g.is_admin())
        };
        if alone {
            self.forget().await?;
            return Ok(());
        }
        // This device's own relay tells nobody.
        let own = crate::embed::url_of(&self.device());
        // A device that just started links within seconds.
        let end = tokio::time::Instant::now() + timeout.min(Duration::from_secs(15));
        while self.built_in() && !self.connected().await.iter().any(|r| *r != own) {
            if tokio::time::Instant::now() >= end {
                return Err(DeviceError::Other("no other device of the mesh can be reached to tell it: try again when one is online".into()));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        if admin {
            let out = self.inner.group.lock().await.step_down()?;
            self.commit(out).await?;
        }
        let mut rx = self.subscribe();
        let req = self.inner.group.lock().await.leave_request()?;
        let mut relays = self.all_relays().await;
        if self.built_in() {
            relays.retain(|r| !self.is_own(r));
        }
        self.publish(&req, &relays).await?;
        let wait = async {
            loop {
                match rx.recv().await {
                    Ok(DeviceEvent::Removed) | Err(broadcast::error::RecvError::Closed) => return,
                    _ => {}
                }
            }
        };
        if tokio::time::timeout(timeout, wait).await.is_err() {
            tracing::warn!("no member committed the leave in time; forgetting the mesh locally");
            self.forget().await?;
        }
        Ok(())
    }

    /// Forget the mesh without telling anyone: the others list this device
    /// until one of them removes it. For when none will be reached again.
    pub async fn forget(&self) -> Result<(), DeviceError> {
        self.inner.group.lock().await.forget()?;
        self.note_mode().await;
        self.sync_relays(false).await;
        let _ = self.inner.events.send(DeviceEvent::Removed);
        self.handle(Vec::new()).await;
        self.apply_roster().await?;
        self.resubscribe_group(false).await;
        self.publish_profile().await;
        Ok(())
    }

    /// Stop everything.
    pub async fn shutdown(&self) {
        let tasks: Vec<_> = self
            .tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain(..)
            .collect();
        for h in &tasks {
            h.abort();
        }
        // Abort takes effect at a task's next await: one in the middle of
        // saving the mesh state keeps writing until it is done. Wait for
        // them, so a device started next on this directory never races a
        // write of this one (seen on Windows).
        for h in tasks {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), h).await;
        }
        self.flush().await;
        // Told, the members need not find out that it is gone.
        self.inner.streams.close().await;
        let _ = self.inner.dp.shutdown().await;
        self.inner.client.shutdown().await;
        // Its database closes now, not when the last task serving it ends:
        // until then Windows would not let the state folder be deleted.
        self.inner.embed.host.relay.close().await;
        // Writes whose task was aborted above.
        drop(self.inner.writing.write().await);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_older_advert_changes_nothing_until_the_member_goes_quiet() {
        use super::{Duration, advert_late};
        let soon = Duration::from_secs(5);
        assert!(advert_late(99, 100, soon));
        assert!(!advert_late(100, 100, soon), "older versions: same second");
        assert!(!advert_late(101, 100, soon));
        assert!(
            !advert_late(99, 100, Duration::from_secs(151)),
            "a clock set back"
        );
    }

    /// A write goes on when the task that started it is aborted: shutdown
    /// returns only once it is done, so that a device started next on the
    /// folder, or its deletion, never meets it.
    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_waits_for_a_write_under_way() {
        use super::{DataplaneConfig, Device, DeviceConfig, Duration};
        let dir = std::env::temp_dir().join(format!("noscat-writing-{}", rand::random::<u64>()));
        let cfg = DeviceConfig {
            dir: dir.clone(),
            name: "alpha".into(),
            relays: Vec::new(),
            join_relays: Vec::new(),
            dataplane: DataplaneConfig {
                bind: "127.0.0.1:0".parse().unwrap(),
                reachability: crate::dataplane::Reachability::BehindNat,
                stun_servers: Some(vec!["stun:127.0.0.1:9".into()]),
                lan_discovery: false,
            },
            peer_addresses: std::collections::HashMap::new(),
        };
        let d = Device::start(crate::Identity::generate(), cfg)
            .await
            .unwrap();
        let (started, on) = tokio::sync::oneshot::channel();
        let (finish, wait) = std::sync::mpsc::channel::<()>();
        let (dev, file) = (d.clone(), dir.join("late"));
        d.keep(tokio::spawn(async move {
            let _ = dev
                .write(move || {
                    let _ = started.send(());
                    let _ = wait.recv();
                    std::fs::write(file, b"x").unwrap();
                })
                .await;
        }));
        on.await.unwrap();

        let dev = d.clone();
        let mut stopping = tokio::spawn(async move { dev.shutdown().await });
        let early = tokio::time::timeout(Duration::from_secs(5), &mut stopping).await;
        assert!(early.is_err(), "it did not wait for the write");
        finish.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(30), stopping)
            .await
            .expect("it waits for nothing else")
            .unwrap();
        assert!(dir.join("late").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Too many events to remember: the oldest are not asked for again.
    #[test]
    fn what_was_forgotten_is_not_fetched_again() {
        let (mut s, t) = (super::SyncState::default(), super::now() - 100_000);
        for i in 0..super::SYNC_ITEMS_MAX as u64 {
            s.note(format!("a{i}"), t + i, None);
        }
        assert_eq!(s.forgotten, 0);
        for i in 0..10 {
            s.note(format!("b{i}"), t + 50_000 + i, (i == 0).then_some(1));
        }
        assert_eq!((s.items.len(), s.forgotten), (super::SYNC_ITEMS_MAX, t + 9));
        assert!(s.items.values().all(|at| *at >= s.forgotten) && s.expire.is_empty());
    }

    /// nostr-sdk announces an event once, on whichever subscription brings
    /// it first. One a fetch brought first must still be handled when the
    /// live subscription brings it, and only once.
    #[tokio::test]
    async fn an_event_first_seen_on_a_fetch_is_taken_from_the_live_subscription() {
        use super::*;
        use futures_util::FutureExt as _;
        use nostr::prelude::{EventBuilder, FinalizeEvent as _, Keys};
        use nostr_relay_builder::prelude::{LocalRelay, RelayBuilder};

        let relay = LocalRelay::new(RelayBuilder::default());
        relay.run().await.unwrap();
        let url = relay.url().await.to_string();
        let connect = || async {
            let c = Client::default();
            c.add_relay(url.as_str()).await.unwrap();
            c.connect().await;
            c
        };
        let (sender, client) = (connect().await, connect().await);
        let event = EventBuilder::new(Kind::Custom(GROUP_KIND), "commit")
            .finalize(&Keys::generate())
            .unwrap();
        let mut sent = false;
        for _ in 0..50 {
            if sender
                .send_event(&event)
                .await
                .is_ok_and(|o| !o.success.is_empty())
            {
                sent = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(sent, "the relay did not take the event");

        let mut notes = client.notifications();
        let filter = Filter::new().kind(Kind::Custom(GROUP_KIND));
        let mut got = 0;
        for _ in 0..50 {
            got = client
                .fetch_events(filter.clone())
                .timeout(Duration::from_secs(5))
                .await
                .map_or(0, |e| e.len());
            if got == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(got, 1, "the fetch did not bring the event");
        // Twice: as after a reconnect, which sends the subscription again
        // (nostr-sdk refuses an id in use, so it is closed in between).
        let id = SubscriptionId::new(SUB_GROUP);
        for _ in 0..2 {
            let _ = client.unsubscribe(&id).await;
            let out = client
                .subscribe(filter.clone())
                .with_id(id.clone())
                .await
                .unwrap();
            assert!(out.failed.is_empty(), "{:?}", out.failed);
            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        let mut fetched = FetchedFirst::default();
        let (mut live_announced, mut live_copies, mut taken) = (0, 0, 0);
        while let Some(Some(n)) = notes.next().now_or_never() {
            match n {
                ClientNotification::Event {
                    subscription_id,
                    event,
                    ..
                } => {
                    live_announced += usize::from(FetchedFirst::live(subscription_id.as_str()));
                    taken += usize::from(fetched.first(subscription_id.as_str(), &event));
                }
                ClientNotification::Message { message, .. } => {
                    if let RelayMessage::Event {
                        subscription_id,
                        event,
                    } = *message
                    {
                        live_copies += usize::from(FetchedFirst::live(subscription_id.as_str()));
                        taken += usize::from(fetched.copy(subscription_id.as_str(), &event.id));
                    }
                }
                ClientNotification::Shutdown => {}
            }
        }
        assert_eq!(
            live_announced, 0,
            "nostr-sdk now announces live copies: FetchedFirst may be needless"
        );
        assert_eq!(live_copies, 2);
        assert_eq!(taken, 1);
    }

    #[test]
    fn only_addresses_between_machines_count() {
        let a = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
        assert!(super::mesh_address(&a("192.168.1.5")));
        assert!(super::mesh_address(&a("2001:db8::1")));
        assert!(!super::mesh_address(&a("127.0.0.1")));
        assert!(!super::mesh_address(&a("::1")));
        assert!(!super::mesh_address(&a("fe80::1")));
    }

    #[test]
    fn readmission_waits_for_a_quiet_member() {
        use super::{MEMBER_QUIET_SECS, readmission_wanted};
        // Everyone heard within the quiet window: garbage, not behind.
        assert!(!readmission_wanted(&[Some(10), Some(MEMBER_QUIET_SECS)]));
        // One member silent past it, or not heard this run: ask.
        assert!(readmission_wanted(&[Some(10), Some(MEMBER_QUIET_SECS + 1)]));
        assert!(readmission_wanted(&[Some(10), None]));
        // A device alone in its mesh has nobody to ask.
        assert!(!readmission_wanted(&[]));
    }

    use super::{DeviceError, MeshStun, effective_stun, reached_no_relay};

    #[test]
    fn a_publish_that_reached_no_relay_is_told_from_a_refusal() {
        let p = |m: &str| DeviceError::Publish(m.into());
        assert!(reached_no_relay(&p("ws://r1:7777: timeout")));
        assert!(reached_no_relay(&p(
            "ws://r1:7777: relay not connected; wss://r2.example: timed out"
        )));
        assert!(reached_no_relay(&p("no relay answered in time")));
        assert!(!reached_no_relay(&p(
            "ws://r1:7777: timeout; wss://r2.example: blocked: not a member"
        )));
        assert!(!reached_no_relay(&p(
            "wss://r2.example: auth-required: log in first"
        )));
        assert!(!reached_no_relay(&DeviceError::Timeout("x")));
    }

    #[test]
    fn stun_comes_from_the_flag_then_the_mesh_and_never_public_for_a_private_mesh() {
        let own = vec!["203.0.113.60:3478".to_string()];
        let flag = vec!["stun:192.0.2.9:3478".to_string()];
        let on = |private, listed| MeshStun {
            private,
            listed,
            ..MeshStun::default()
        };
        assert_eq!(
            effective_stun(Some(&flag), Some(&on(true, &own))),
            flag,
            "the flag wins"
        );
        assert_eq!(
            effective_stun(None, Some(&on(true, &own))),
            ["stun:203.0.113.60:3478"]
        );
        assert_eq!(
            effective_stun(None, Some(&on(false, &own))),
            ["stun:203.0.113.60:3478"]
        );
        assert!(
            effective_stun(None, Some(&on(true, &[]))).is_empty(),
            "private: no third party"
        );
        assert_eq!(
            effective_stun(None, Some(&on(false, &[]))).len(),
            crate::dataplane::PUBLIC_STUN.len()
        );
        assert!(
            effective_stun(None, None).is_empty(),
            "no mesh, nothing to advertise"
        );

        // Built-in relays: the mesh's own reachable devices.
        let peers = vec!["198.51.100.7:41641".parse().unwrap()];
        let built = |peers, needs_address| MeshStun {
            built_in: true,
            peers,
            needs_address,
            ..MeshStun::default()
        };
        assert_eq!(
            effective_stun(None, Some(&built(peers.clone(), true))),
            ["stun:198.51.100.7:41641"]
        );
        assert!(
            effective_stun(None, Some(&built(Vec::new(), false))).is_empty(),
            "never a third party for the others"
        );
        assert_eq!(
            effective_stun(None, Some(&built(Vec::new(), true))).len(),
            2,
            "the only reachable device has nobody else to ask"
        );
    }
}
