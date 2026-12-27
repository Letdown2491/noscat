//! noscat-client: the UI-facing layer of the noscat stack.
//!
//! A [`Client`] is one running device: it owns an async runtime, the
//! device's identity and state directory, its mesh membership, and an
//! event stream instead of stderr prints. Every method is blocking or
//! fire-and-forget, so UIs call it from a worker thread and pump
//! [`Client::events`] on another.
//!
//! - Mesh: [`Client::create_mesh`], [`Client::invite`], [`Client::join`],
//!   [`Client::remove`], [`Client::leave`], [`Client::members`].
//! - Receiving: [`Client::up`] (files into a directory, other streams to a
//!   local TCP service), [`Client::expose`] (every stream to a TCP service),
//!   [`Client::serve_port`] (members may reach one local port by number).
//! - Services (0.8.0): [`Client::add_service`] and friends (named ports
//!   this device offers), [`Client::mesh_services`] (every member's, with
//!   the `*.localhost` URL the proxy serves them at).
//! - Sending: [`Client::send_file`], [`Client::send_chat`],
//!   [`Client::send_clipboard`], [`Client::forward`], [`Client::connect`],
//!   [`Client::pipe_stdio`].
//!
//! Only members of this device's mesh can reach it or be reached: the
//! roster is the admission list for the data plane (ADR 0005).
//!
//! The CLI (`crates/noscat`) is built on this crate too, which keeps the
//! layer honest.

use std::collections::VecDeque;
use std::collections::{HashMap, HashSet};
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use noscat_core::Identity;
use noscat_core::access::Access;
use noscat_core::apps::{self, Incoming, Received, TextKind};
use noscat_core::dataplane::{DataplaneConfig, Reachability};
use noscat_core::device::{Device, DeviceConfig, DeviceEvent};
use noscat_core::streams::Connection;
use nostr::prelude::PublicKey;
use quinn::{RecvStream, SendStream};
use tokio::io::{AsyncRead, AsyncWrite};

pub use noscat_core::{pairing_uri, parse_pairing_relays, parse_pairing_target};
mod names;
mod proxy;
pub mod screen;
mod shared;
mod suggest;
mod terminal;

pub use noscat_core::services::{Service, ServiceKind};
pub use proxy::DEFAULT_PROXY_PORT;
pub use shared::{SharedHost, SharedService};
pub use suggest::Suggestion;

/// A stream whose header (a text message whole) has not arrived in this
/// long is dropped.
const STREAM_HEADER_WAIT: Duration = Duration::from_secs(20);

pub use noscat_core::access::{Group as AccessGroup, Rule as AccessRule};
pub use noscat_core::apps::TermFrame;
pub use noscat_core::device::Invited;
pub use noscat_core::marmot::MemberState;
pub use noscat_core::relay::{DEFAULT_RELAYS, default_relays};

/// How long a dial waits for a member to become reachable.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How often the prober (`start_probing`) dials online members it has no
/// connection to.
const PROBE_INTERVAL: Duration = Duration::from_secs(30);
/// A member that fresh adverts call online but no probe reaches is probed
/// less and less often, down to this (each probe pings for seconds: a
/// phone's radio and battery pay for it).
const PROBE_BACKOFF_MAX: Duration = Duration::from_secs(600);
/// Default receive cap per file transfer: 4 GiB.
pub const MAX_INCOMING_BYTES: u64 = 4 << 30;
/// Aggregate cap on concurrent incoming file offers, unless one transfer's
/// configured cap is larger.
const MAX_INCOMING_TOTAL_BYTES: u64 = 8 << 30;
/// At most this many incoming file transfers at once.
const MAX_INCOMING_FILES: usize = 8;
/// At most this many inbound QUIC streams handled at once across all members.
const MAX_INCOMING_STREAMS: usize = 512;
/// At most this many unanswered access prompts at once.
const MAX_PENDING_ASKS: usize = 64;
/// At most this many hosted terminal sessions at once, and per member.
const MAX_TERMINAL_SESSIONS: usize = 16;
const MAX_TERMINAL_PER_PEER: usize = 4;
/// Default UDP port for a reachable device.
pub const DEFAULT_LISTEN_PORT: u16 = 41641;
/// How long an asked access request waits for an answer before it counts
/// as denied.
pub const ACCESS_ASK_TIMEOUT: Duration = Duration::from_secs(60);
/// Access requests kept for [`Client::access_requests`].
const ACCESS_RECENT: usize = 50;

/// Where the client's identity comes from.
#[derive(Clone)]
pub enum IdentitySource {
    /// A fresh keypair for this process only.
    Ephemeral,
    /// An existing identity, hex secret or `nsec1...`.
    Secret(String),
    /// A file holding the secret; created owner-only on first use.
    File(PathBuf),
}

impl std::fmt::Debug for IdentitySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // ClientConfig derives Debug and UIs log it; never the secret.
        match self {
            Self::Ephemeral => write!(f, "Ephemeral"),
            Self::Secret(_) => write!(f, "Secret(<redacted>)"),
            Self::File(path) => write!(f, "File({path:?})"),
        }
    }
}

/// Everything a client needs, resolved once at [`Client::start`].
#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub identity: IdentitySource,
    /// Relay URLs for this device's key package, inbox and new meshes.
    /// `None` uses [`DEFAULT_RELAYS`].
    pub relays: Option<Vec<String>>,
    /// The relays a pairing code names ([`parse_pairing_relays`]), when
    /// this client starts in order to join through them: until the join
    /// ends it uses only these, so nothing (not even its key package)
    /// reaches `relays` or the defaults. Ignored once in a mesh.
    pub join_relays: Vec<String>,
    /// UDP bind address of the data plane. `None` picks a free port, or
    /// [`DEFAULT_LISTEN_PORT`] when `reachable` is set.
    pub listen: Option<SocketAddr>,
    /// Device state directory (mesh membership, group keys). `None` keeps
    /// state in a temporary directory for this process only.
    pub mesh_dir: Option<PathBuf>,
    /// Friendly name other members see.
    pub device_name: Option<String>,
    /// This device is directly reachable (port forward, VPS, public IPv6).
    /// `Some(None)` learns the public address by STUN; `Some(Some(addr))`
    /// advertises `addr`. A mesh that spans
    /// networks needs at least one.
    pub reachable: Option<Option<SocketAddr>>,
    /// Find members on the same LAN by mDNS.
    pub lan_discovery: bool,
    /// Receive cap per transfer. `None` uses [`MAX_INCOMING_BYTES`].
    pub max_incoming_bytes: Option<u64>,
    /// Known UDP addresses of devices (npub or hex), tried before discovery.
    pub static_peers: Vec<(String, SocketAddr)>,
    /// STUN servers for learning the public address. `None` uses the
    /// data plane's defaults.
    pub stun_servers: Option<Vec<String>>,
    /// Port of the services proxy on `127.0.0.1` (0.8.0), started by
    /// [`Client::up`] or [`Client::expose`]. `None` uses
    /// [`DEFAULT_PROXY_PORT`]; `Some(0)` any free port.
    pub proxy_port: Option<u16>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            identity: IdentitySource::Ephemeral,
            relays: None,
            join_relays: Vec::new(),
            listen: None,
            mesh_dir: None,
            device_name: None,
            reachable: None,
            lan_discovery: true,
            max_incoming_bytes: None,
            static_peers: Vec::new(),
            stun_servers: None,
            proxy_port: None,
        }
    }
}

/// The code to show while the device `joiner` (an npub) joins with the
/// pairing code `inviter` (what it scanned): the inviting device shows the
/// same one with its request ([`JoinRequest::code`]). Takes a moment: not
/// for a UI thread.
pub fn pairing_code(joiner: &str, inviter: &str) -> Result<String, ClientError> {
    Ok(noscat_core::pairing_code(
        &parse_target(joiner)?,
        &parse_target(inviter)?,
    ))
}

/// A device that asked to join (scanned this device's QR) and is not a
/// member yet. Its name is its own claim: compare the code with the
/// joining device's screen before inviting it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinRequest {
    pub npub: String,
    /// `None` with built-in relays: it cannot say before it is let in.
    pub name: Option<String>,
    /// What the joining device shows ([`pairing_code`]).
    pub code: String,
    /// Seconds since it asked.
    pub age_secs: u64,
}

/// A member of this device's mesh, as UIs show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    /// bech32 npub: the target for every send, forward and connect.
    pub npub: String,
    /// Name from the member's latest advert.
    pub name: Option<String>,
    pub admin: bool,
    pub this_device: bool,
    pub online: bool,
    /// Seconds since its last advert; `None` = never seen.
    pub last_seen_secs: Option<u64>,
    /// Reachable from the internet, per its latest advert (this device:
    /// per its own config). A mesh that spans networks needs one.
    pub reachable: bool,
    /// It is reachable, and a member on another network got through to it.
    /// Until then show a reachable device as not confirmed yet.
    pub reached: bool,
    /// It offers a terminal (per its latest advert; this device: its own
    /// offer). Show the terminal action only for these; the member still
    /// decides per request.
    pub control: bool,
    /// Whether it shares its screen, and takes input (per its latest
    /// advert; this device: its own offer). As with `control`, the member
    /// still decides per request.
    pub screen: screen::ScreenOffer,
    /// Data can flow to it right now: a direct link, or a live connection
    /// (possibly relayed through another member). `online` only says its
    /// advert arrived over the relays; a member can be online and still
    /// unreachable (different network, no reachable member).
    pub connected: bool,
    /// Whether it has shown up since it was added: `Pending` while its
    /// invitation may still be on its way, `NeverJoined` once a week has
    /// passed without a word from it (joining again from that device
    /// readmits it).
    pub state: MemberState,
    /// The services its latest advert names (this device: what it
    /// offers). URLs come with [`Client::mesh_services`].
    pub services: Vec<Service>,
}

/// How a mesh's devices find each other ([`Client::relay_status`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RelayStatus {
    /// The mesh's devices are its relays: nothing to show, unless `outside`
    /// has some left.
    pub built_in: bool,
    /// Members (npubs) that have not said they run a relay themselves: they
    /// need an update, or were not online since theirs. Empty once switched.
    pub waiting_for: Vec<String>,
    /// Some reachable member was reached from another network. A mesh does
    /// not switch before that.
    pub reached: bool,
    /// Relays outside the mesh. With built-in ones, the last resort.
    pub outside: Vec<String>,
    /// The last resort is in use: no member answers.
    pub last_resort: bool,
}

/// Where this device is ([`Client::own_address`]), to help someone make it
/// reachable.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OwnAddress {
    /// Its address on the internet, when anyone could tell.
    pub public: Option<std::net::IpAddr>,
    /// It holds that address itself: making it reachable takes no router
    /// settings (a firewall on it may still need an opening).
    pub direct: bool,
    /// Its address on the home network: what the router's port forward
    /// (UDP, [`DEFAULT_LISTEN_PORT`]) must point to.
    pub local: Option<std::net::IpAddr>,
}

/// One member's service, as this device reaches it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeshService {
    /// The member offering it.
    pub npub: String,
    pub member_name: Option<String>,
    pub this_device: bool,
    /// The member's advert is fresh. An offline member's services stay
    /// listed (show them as offline).
    pub online: bool,
    pub service: Service,
    /// Where a browser on this device opens it: the proxy's
    /// `http://<service>.<device>.localhost:<port>` (a quick expose's
    /// service name is its number), or `http://localhost:<port>` for this
    /// device's own.
    /// `None` for a TCP service (forward a local port to it) and while
    /// the proxy is not running.
    pub url: Option<String>,
}

/// What the client does on its own, surfaced for UIs. Peers are bech32
/// npubs.
#[derive(Debug, Clone)]
pub enum Event {
    /// Receiving is set up ([`Client::up`], [`Client::expose`]).
    Listening {
        npub: String,
        addr: SocketAddr,
    },
    /// A connection with a member is up (dialed or accepted).
    TunnelUp {
        peer: String,
    },
    /// A connection with a member ended; `error` is set when not clean.
    TunnelClosed {
        peer: String,
        error: Option<String>,
    },
    /// A transfer began, in either direction. `id` names it in every later
    /// transfer event. `path` is the source file of a send; `None` on a
    /// receive (the final name is only known at the end).
    TransferStarted {
        id: u64,
        peer: String,
        name: String,
        size: u64,
        incoming: bool,
        path: Option<PathBuf>,
    },
    /// A transfer finished and verified (source path on send, final path
    /// on receive, which may differ from the sent name when it was taken).
    TransferDone {
        id: u64,
        peer: String,
        path: PathBuf,
    },
    /// A receive ended without a whole file; the `.noscat-part` resumes
    /// when the same file is sent again.
    TransferPartial {
        id: u64,
        peer: String,
        path: PathBuf,
    },
    /// Both directions, at most one event per percent. `path` is the source
    /// on a send and the `.noscat-part` file on a receive.
    TransferProgress {
        id: u64,
        peer: String,
        path: PathBuf,
        sent: u64,
        total: u64,
    },
    TransferFailed {
        id: u64,
        peer: String,
        path: Option<PathBuf>,
        error: String,
    },
    /// A send cancelled by this side; the receiver keeps its partial.
    TransferCancelled {
        id: u64,
        peer: String,
        path: PathBuf,
    },
    /// A forward ended (cancelled, or `error` set).
    ForwardStopped {
        id: u64,
        error: Option<String>,
    },
    ChatMessage {
        peer: String,
        text: String,
    },
    /// A member shared its clipboard. Show it to the user; apply it to the
    /// system clipboard only on an explicit user action.
    Clipboard {
        peer: String,
        text: String,
    },
    ChatFailed {
        peer: String,
        error: String,
    },
    /// The member confirmed it has the chat message or clipboard text.
    ChatDelivered {
        peer: String,
    },
    /// A background operation stopped.
    Stopped {
        what: &'static str,
        error: Option<String>,
    },
    /// This device is now in a mesh (created or joined).
    MeshJoined {
        name: String,
    },
    /// The member list changed.
    Roster {
        members: Vec<Member>,
    },
    /// A member's advert arrived (presence and name).
    MemberSeen {
        peer: String,
        name: Option<String>,
    },
    /// Some member's services changed, or its name (and so its services'
    /// URLs), or the roster: read [`Client::mesh_services`] again (new in
    /// 0.8.0).
    ServicesChanged,
    /// One of this device's membership changes lost a race with another
    /// member's and did not happen; it may be retried.
    MeshChangeUndone,
    /// This device is no longer in a mesh.
    MeshLeft,
    /// A device asks to be invited: it scanned this device's QR and is
    /// waiting in [`Client::join`]. Show a prompt with `code`, to compare
    /// with the code on that device's screen; [`Client::invite`] with
    /// `peer` adds it.
    JoinRequest {
        peer: String,
        name: Option<String>,
        code: String,
    },
    /// A member asks for a group set to ask (Control). Show a prompt and
    /// answer with [`Client::answer_access`] within
    /// [`ACCESS_ASK_TIMEOUT`]; raised only after
    /// [`Client::set_access_prompts`]`(true)`.
    AccessRequest {
        id: u64,
        peer: String,
        group: AccessGroup,
    },
    /// An asked request ended (answered, or timed out as denied). Close
    /// its prompt.
    AccessResolved {
        id: u64,
        peer: String,
        group: AccessGroup,
        outcome: AccessOutcome,
    },
    /// The rules refused a member something (new in 0.10.0): `service` is
    /// the saved service it asked for, when a services rule refused it.
    /// Read [`Client::access_refusals`] again for Activity.
    AccessRefused {
        peer: String,
        group: AccessGroup,
        service: Option<String>,
    },
    /// Viewer: [`Client::open_terminal`] waits while the member asks its
    /// user. Show "waiting for <member> to approve".
    TerminalWaiting {
        peer: String,
    },
    /// Host: a member's terminal session started here. Show it (the apps
    /// keep a banner up while any session is open).
    TerminalOpened {
        id: u64,
        peer: String,
    },
    /// Host: a session ended (`error` set when the shell could not run).
    TerminalClosed {
        id: u64,
        peer: String,
        secs: u64,
        error: Option<String>,
    },
    /// Viewer: output of a session opened with [`Client::start_terminal`]
    /// (raw terminal bytes; feed them to the emulator in order).
    TerminalOutput {
        session: u64,
        data: Vec<u8>,
    },
    /// Viewer: the session ended. `code` is the shell's exit status (`-1`:
    /// ended by the host); `None` with `error` when the connection broke.
    /// The last event of a session.
    TerminalExited {
        session: u64,
        code: Option<i32>,
        error: Option<String>,
    },
    /// Viewer: [`Client::open_screen`] waits while the member asks its
    /// user, or with `input` [`screen::ScreenView::open_input`] does.
    ScreenWaiting {
        peer: String,
        input: bool,
    },
    /// Host: a member sees this device's screen from now on. Show it, with
    /// a way to end it ([`Client::end_screen`]), until `ScreenClosed`.
    ScreenOpened {
        id: u64,
        peer: String,
    },
    /// Host: the member viewing the screen took control, or lost it.
    ScreenInput {
        id: u64,
        peer: String,
        on: bool,
    },
    ScreenClosed {
        id: u64,
        peer: String,
        secs: u64,
    },
    /// Viewer: control of the member's screen ended; viewing may go on.
    ScreenInputEnded {
        peer: String,
    },
}

/// A terminal open on a member, from [`Client::start_terminal`]. Output
/// and the end arrive as [`Event::TerminalOutput`] and
/// [`Event::TerminalExited`] carrying [`TerminalHandle::id`]. Dropping it
/// closes the session.
#[derive(Debug)]
pub struct TerminalHandle {
    id: u64,
    peer: String,
    tx: tokio::sync::mpsc::UnboundedSender<TermFrame>,
}

impl TerminalHandle {
    /// The id its events carry.
    #[must_use]
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The member it runs on (npub).
    #[must_use]
    pub fn peer(&self) -> &str {
        &self.peer
    }

    /// Send keystrokes or a paste (raw bytes, as a terminal would).
    pub fn write(&self, data: &[u8]) {
        for chunk in data.chunks(apps::MAX_FRAME) {
            let _ = self.tx.send(TermFrame::Input(chunk.to_vec()));
        }
    }

    /// The viewer's window changed size.
    pub fn resize(&self, cols: u16, rows: u16) {
        let _ = self.tx.send(TermFrame::Resize { cols, rows });
    }

    /// End the session (the member's shell is closed). Idempotent; drop
    /// does the same.
    pub fn close(&self) {
        // A non-terminal frame type the writer reads as "finish".
        let _ = self.tx.send(TermFrame::Exit(0));
    }
}

/// A terminal session open on this device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalSession {
    pub id: u64,
    pub peer: String,
    pub secs: u64,
}

struct TerminalEntry {
    peer: PublicKey,
    started: Instant,
    end: Option<tokio::sync::oneshot::Sender<()>>,
    /// Let in by an allow rule, not by an answer or a one-time pass.
    by_rule: bool,
}

/// A stream a member has open here (a file arriving, a forward), so a
/// rule that comes to deny it can end it. Terminals have their own
/// [`TerminalEntry`], which ends the shell properly.
struct Admitted {
    peer: PublicKey,
    group: AccessGroup,
    /// The saved service a forward reached, whose own rule applies too.
    service: Option<String>,
    since: Instant,
    by_rule: bool,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
}

/// What a forward reaches on this device.
enum ForwardTarget {
    /// Port 0: the default service (stdio or the bridge).
    Default,
    /// A port on this device's loopback, or on a LAN device's address
    /// (`host`), and the saved service it is.
    Local {
        port: u16,
        host: Option<std::net::IpAddr>,
        service: Option<String>,
    },
    /// Nothing this device serves.
    Missing,
}

/// The rule for `peer` in `group`; for services, with the service's own
/// rule on top when the stream reached a saved service.
fn rule_for(
    a: &noscat_core::access::Access,
    peer: &PublicKey,
    group: AccessGroup,
    service: Option<&str>,
) -> AccessRule {
    if group == AccessGroup::Services {
        a.service_access(peer, service)
    } else {
        a.rule(peer, group)
    }
}

/// Whether a stream let in earlier must end under the rule now in force:
/// a block ends everything, and a rule that no longer allows ends what
/// only the old allow let in. Something allowed once or by an answer
/// stays until a block.
pub(crate) fn revoked(rule: AccessRule, by_rule: bool, before: Option<AccessRule>) -> bool {
    rule == AccessRule::Deny
        || (rule != AccessRule::Allow
            && (by_rule || before.is_some_and(|r| r == AccessRule::Allow)))
}

/// Takes an [`Admitted`] stream off the list when its handling ends.
struct AdmittedGuard {
    inner: Arc<Inner>,
    id: u64,
}

impl Drop for AdmittedGuard {
    fn drop(&mut self) {
        self.inner
            .admitted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.id);
    }
}

/// How an access request ended, or that it still waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessOutcome {
    /// Asked; no answer yet.
    Waiting,
    Allowed,
    Denied,
    /// Asked, and nobody answered in time.
    TimedOut,
    /// The group asks, but no app was there to ask (a headless host).
    NoOneToAsk,
}

/// An incoming request the access rules acted on, for a host's review.
/// Allowed requests by an allow rule are not listed; refused ones and
/// every asked one are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessRequest {
    pub id: u64,
    pub peer: String,
    pub group: AccessGroup,
    pub age_secs: u64,
    pub outcome: AccessOutcome,
}

/// What the rules refused one member, for Activity (new in 0.10.0): one
/// entry per member and group (and service, for a services refusal).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessRefusal {
    pub peer: String,
    pub group: AccessGroup,
    /// The saved service it asked for, when a services rule refused it.
    pub service: Option<String>,
    pub count: u32,
    /// Seconds since the latest refusal.
    pub last_secs_ago: u64,
}

/// Something a member has open on this device (new in 0.10.0): a forward
/// to a service (`Services`) or an incoming file (`Send`). Terminal
/// sessions are listed by [`Client::terminal_sessions`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenStream {
    pub id: u64,
    pub peer: String,
    pub group: AccessGroup,
    /// The saved service a forward reached (`None`: a quick expose or the
    /// default service, and for files).
    pub service: Option<String>,
    pub secs: u64,
}

/// The answer to an asked request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessAnswer {
    /// Allow this request only.
    Once,
    /// Allow it and every later one from this member (saves an allow rule).
    Always,
    /// Refuse this request.
    Deny,
}

/// The rule for each access group, as it applies to one member (or the
/// defaults).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccessRules {
    pub send: AccessRule,
    pub services: AccessRule,
    pub control: AccessRule,
    pub screen: AccessRule,
    pub screen_control: AccessRule,
}

impl AccessRules {
    fn from_fn(f: impl Fn(AccessGroup) -> AccessRule) -> Self {
        Self {
            send: f(AccessGroup::Send),
            services: f(AccessGroup::Services),
            control: f(AccessGroup::Control),
            screen: f(AccessGroup::Screen),
            screen_control: f(AccessGroup::ScreenControl),
        }
    }
}

/// Who may use one saved service, among the members allowed to use
/// services at all (the services group) and not blocked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceAccess {
    /// Every member: how services behaved before they had rules, and a
    /// service's rule until one is set.
    Everyone,
    /// These members (npubs) and no other.
    Chosen(Vec<String>),
    Nobody,
}

impl ServiceAccess {
    fn from_core(r: &noscat_core::access::ServiceRule) -> Self {
        use noscat_core::access::ServiceRule;
        match r {
            ServiceRule::Everyone => Self::Everyone,
            ServiceRule::Chosen { .. } => {
                Self::Chosen(r.devices().iter().map(noscat_core::npub).collect())
            }
            ServiceRule::Nobody => Self::Nobody,
        }
    }

    fn to_core(&self) -> Result<noscat_core::access::ServiceRule, ClientError> {
        use noscat_core::access::ServiceRule;
        Ok(match self {
            Self::Everyone => ServiceRule::Everyone,
            Self::Chosen(devices) => {
                let keys = devices
                    .iter()
                    .map(|d| parse_target(d))
                    .collect::<Result<Vec<_>, _>>()?;
                ServiceRule::chosen(keys.iter())
            }
            Self::Nobody => ServiceRule::Nobody,
        })
    }
}

struct PendingAsk {
    peer: PublicKey,
    group: AccessGroup,
    at: Instant,
    answer: tokio::sync::oneshot::Sender<bool>,
}

struct RecentAsk {
    id: u64,
    peer: PublicKey,
    group: AccessGroup,
    at: Instant,
    outcome: AccessOutcome,
}

/// Access state that lives only while the client runs.
#[derive(Default)]
struct Asks {
    next_id: u64,
    pending: HashMap<u64, PendingAsk>,
    recent: VecDeque<RecentAsk>,
    /// One-time passes (`noscat allow --once` with nothing pending).
    once: HashSet<(PublicKey, AccessGroup)>,
}

impl Asks {
    fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// Log an outcome. A refusal repeating the previous entry within a
    /// minute refreshes it, so a member retrying in a loop takes one line.
    fn record(
        &mut self,
        id: Option<u64>,
        peer: PublicKey,
        group: AccessGroup,
        outcome: AccessOutcome,
    ) -> u64 {
        if id.is_none()
            && let Some(last) = self.recent.back_mut()
            && last.peer == peer
            && last.group == group
            && last.outcome == outcome
            && last.at.elapsed() < Duration::from_secs(60)
        {
            last.at = Instant::now();
            return last.id;
        }
        let id = id.unwrap_or_else(|| self.next_id());
        self.recent.push_back(RecentAsk {
            id,
            peer,
            group,
            at: Instant::now(),
            outcome,
        });
        while self.recent.len() > ACCESS_RECENT {
            self.recent.pop_front();
        }
        id
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("identity: {0}")]
    Identity(String),
    #[error("mesh: {0}")]
    Mesh(String),
    #[error("io: {0}")]
    Io(#[from] io::Error),
    #[error("{0}")]
    Stream(String),
    /// Another process is running a device on this state directory.
    #[error("another noscat client is using {} (in this process or another)", .0.display())]
    Busy(PathBuf),
    /// An argument was refused (a bad service name, a taken port); the
    /// message says why, for people (new in 0.8.0).
    #[error("{0}")]
    Invalid(String),
    /// A wait ran out (a join whose invitation never came); the message
    /// says what was awaited (new in 0.8.0; it was a `Mesh` error).
    #[error("{0}")]
    Timeout(String),
}

impl From<noscat_core::device::DeviceError> for ClientError {
    fn from(e: noscat_core::device::DeviceError) -> Self {
        match e {
            noscat_core::device::DeviceError::Timeout(_) => Self::Timeout(e.to_string()),
            e => Self::Mesh(e.to_string()),
        }
    }
}

impl From<noscat_core::access::AccessError> for ClientError {
    fn from(e: noscat_core::access::AccessError) -> Self {
        Self::Mesh(e.to_string())
    }
}

impl From<apps::AppError> for ClientError {
    fn from(e: apps::AppError) -> Self {
        Self::Stream(e.to_string())
    }
}

/// A forward as the UI's list shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardInfo {
    pub id: u64,
    /// The member it reaches.
    pub target: String,
    /// The local TCP address it listens on.
    pub local: SocketAddr,
    /// Port on the member (0 = its default service, or a service opened
    /// by name).
    pub remote_port: u16,
    /// The member's service it opens by name ([`Client::forward_service`]).
    pub service: Option<String>,
}

struct ForwardEntry {
    info: ForwardInfo,
    cancel: Arc<tokio::sync::Notify>,
}

/// A byte stream to a member ([`Client::connect`]).
pub struct MeshStream {
    send: SendStream,
    recv: RecvStream,
}

impl AsyncRead for MeshStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.recv).poll_read(cx, buf)
    }
}

impl AsyncWrite for MeshStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        AsyncWrite::poll_write(std::pin::Pin::new(&mut self.send), cx, buf)
    }
    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        AsyncWrite::poll_flush(std::pin::Pin::new(&mut self.send), cx)
    }
    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        AsyncWrite::poll_shutdown(std::pin::Pin::new(&mut self.send), cx)
    }
}

/// Where incoming streams go.
#[derive(Default)]
struct Serving {
    /// Receive files here (`up`).
    inbox: Option<PathBuf>,
    /// Port-0 forwards go to this TCP service (`up`'s bridge, `expose`).
    bridge: Option<SocketAddr>,
    /// Local ports members may forward to by number.
    ports: HashSet<u16>,
    /// `serve_stdio` waiting for its first stream.
    stdio: Option<tokio::sync::oneshot::Sender<(String, SendStream, RecvStream)>>,
}

#[derive(Default)]
struct ReceiveBudget {
    active: HashMap<u64, u64>,
    total: u64,
}

struct ReceiveGuard {
    inner: Arc<Inner>,
    id: u64,
}

impl Drop for ReceiveGuard {
    fn drop(&mut self) {
        if let Ok(mut b) = self.inner.receive_budget.lock()
            && let Some(size) = b.active.remove(&self.id)
        {
            b.total = b.total.saturating_sub(size);
        }
    }
}

/// The client's shared state. Background tasks hold it, so it must not own
/// anything whose drop stops the device: that is [`Owner`]'s job.
/// One file being sent: its transfer id and the task sending it.
type SendHandle = (u64, tokio::task::AbortHandle);

struct Inner {
    rt: tokio::runtime::Handle,
    device: Device,
    npub: String,
    events: std_mpsc::Sender<Event>,
    max_incoming: u64,
    max_incoming_total: u64,
    receive_budget: Mutex<ReceiveBudget>,
    stream_slots: Arc<tokio::sync::Semaphore>,
    serving: Mutex<Serving>,
    conns: Mutex<HashMap<PublicKey, Connection>>,
    /// Those a `TunnelUp` was raised for.
    announced: Mutex<HashSet<PublicKey>>,
    /// In-flight sends keyed by (peer, path): abort handles.
    sends: Mutex<HashMap<(String, PathBuf), Vec<SendHandle>>>,
    next_transfer_id: AtomicU64,
    forwards: Mutex<HashMap<u64, ForwardEntry>>,
    next_forward_id: AtomicU64,
    /// The connection prober runs (started by `up`/`expose`).
    probing: std::sync::atomic::AtomicBool,
    /// Members a probe is connecting to right now.
    probes: Mutex<std::collections::HashSet<PublicKey>>,
    /// Members whose last probes failed: (failures in a row, not before).
    probe_backoff: Mutex<HashMap<PublicKey, (u32, Instant)>>,
    /// Who may do what to this device (saved in the state directory).
    access: Mutex<Access>,
    /// What the rules refused, kept for Activity.
    activity: Mutex<noscat_core::activity::Activity>,
    /// When each refusal last raised [`Event::AccessRefused`], and whether
    /// a later one is waiting to: a member retrying in a loop raises one
    /// event a [`REFUSED_EVERY`], not one a try.
    refused_events: Mutex<HashMap<RefusalKey, (std::time::Instant, bool)>>,
    asks: Mutex<Asks>,
    /// An app answers access prompts; without one, asking means denying.
    prompts: AtomicBool,
    /// Terminal sessions members have open here.
    terminals: Mutex<HashMap<u64, TerminalEntry>>,
    next_terminal_id: AtomicU64,
    sharing: screen::Sharing,
    /// Files this device sends slow down for its screen sessions.
    give_way: noscat_core::pace::GiveWay,
    /// Other streams members have open here, by an id of their own.
    admitted: Mutex<HashMap<u64, Admitted>>,
    next_admitted_id: AtomicU64,
    /// The members at the last roster change, to tell who was removed.
    roster: Mutex<Option<std::collections::HashSet<PublicKey>>>,
    /// Ids for terminals this device views ([`Client::start_terminal`]).
    next_viewer_id: AtomicU64,
    /// The state directory (the terminal session log).
    dir: PathBuf,
    /// What each member is to be told of this device's services, and which
    /// names every member still sees ([`names`]).
    names: Mutex<names::Names>,
    /// What each member was told last, on which connection. Held while
    /// telling it, so that a later list never arrives first.
    told: Mutex<HashMap<PublicKey, Arc<tokio::sync::Mutex<Option<Told>>>>>,
    /// One announcement at a time.
    announcing: tokio::sync::Mutex<()>,
    /// Saved services ([`noscat_core::services::FILE`]).
    services: Mutex<Vec<Service>>,
    /// The services proxy, once `up` or `expose` started it.
    proxy: tokio::sync::Mutex<Option<Arc<proxy::Proxy>>>,
    proxy_port: u16,
    /// Names served by backup hosts ([`Client::set_shared_service`]).
    shared: Mutex<shared::Shared>,
}

/// What only [`Client`] handles hold: the runtime, the directory lock and
/// shutdown. Background tasks hold [`Inner`] and run on this runtime, so
/// if they owned it the device could never stop. Dropping the last
/// `Client` drops this, which stops the device, ends the tasks and
/// releases the directory.
struct Owner {
    /// Always `Some` until drop.
    rt: Option<tokio::runtime::Runtime>,
    inner: Arc<Inner>,
    dir: PathBuf,
    /// Removed on drop when the state was temporary.
    temp_dir: bool,
    /// Held for the client's life: one process per state directory.
    /// Declared after `rt` so it is released after the device stopped.
    _lock: std::fs::File,
}

impl Drop for Owner {
    fn drop(&mut self) {
        if let Ok(mut a) = self.inner.activity.lock() {
            a.flush();
        }
        let device = self.inner.device.clone();
        let rt = self.rt.take();
        let stop = move || {
            if let Some(rt) = rt {
                rt.block_on(device.shutdown());
            }
        };
        // Blocking on (or dropping) a runtime inside another one panics; a
        // UI or CLI may drop its last clone from async code.
        if tokio::runtime::Handle::try_current().is_ok() {
            let _ = std::thread::spawn(stop).join();
        } else {
            stop();
        }
        if self.temp_dir {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

impl Inner {
    fn rt(&self) -> &tokio::runtime::Handle {
        &self.rt
    }
}

/// Running clients by state directory, so helpers that only know a
/// directory (the FFI's mesh functions) use the running device instead
/// of opening its state a second time.
fn registry() -> &'static Mutex<HashMap<PathBuf, Weak<Owner>>> {
    static R: OnceLock<Mutex<HashMap<PathBuf, Weak<Owner>>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

fn canonical(dir: &Path) -> PathBuf {
    std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())
}

/// Now as `YYYY-MM-DDTHH:MM:SSZ` (for the terminal log).
fn utc_now() -> String {
    let secs = noscat_core::unix_now();
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days.cast_signed() + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

fn load_identity(src: &IdentitySource) -> Result<Identity, ClientError> {
    let id = |e: &dyn std::fmt::Display| ClientError::Identity(e.to_string());
    match src {
        IdentitySource::Ephemeral => Ok(Identity::generate()),
        IdentitySource::Secret(s) => Identity::from_secret(s).map_err(|e| id(&e)),
        IdentitySource::File(path) => {
            if !path.exists() {
                let fresh = Identity::generate();
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir).map_err(|e| {
                        ClientError::Identity(format!("cannot create {}: {e}", dir.display()))
                    })?;
                }
                // A lost create race reads the winner instead of
                // overwriting it.
                let created = noscat_core::fsutil::create_secret_file(path, &fresh.secret_hex())
                    .map_err(|e| {
                        ClientError::Identity(format!("cannot write {}: {e}", path.display()))
                    })?;
                if created {
                    return Ok(fresh);
                }
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = std::fs::metadata(path)
                    .map(|m| m.permissions().mode())
                    .unwrap_or(0o600);
                if mode & 0o077 != 0 {
                    return Err(ClientError::Identity(format!(
                        "{} is readable by other users (mode {:o}); chmod 600 it and retry",
                        path.display(),
                        mode & 0o777
                    )));
                }
            }
            let raw = std::fs::read(path).map_err(|e| {
                ClientError::Identity(format!("cannot read {}: {e}", path.display()))
            })?;
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("identity.nsec");
            let plain = noscat_core::fsutil::unseal(name, &raw)
                .map_err(|e| ClientError::Identity(e.to_string()))?;
            let secret = String::from_utf8(plain)
                .map_err(|_| ClientError::Identity(format!("{} is not text", path.display())))?;
            let identity = Identity::from_secret(secret.trim()).map_err(|e| id(&e))?;
            // A plain file from before the storage key was set: seal it now.
            if !noscat_core::fsutil::is_sealed(&raw)
                && noscat_core::fsutil::has_storage_key()
                && let Err(e) = noscat_core::fsutil::write_secret(path, &raw)
            {
                tracing::warn!("could not seal {}: {e}", path.display());
            }
            Ok(identity)
        }
    }
}

/// Seal the device's secret files (identity, mesh state) at rest with
/// `key` from now on; plain files migrate on their next write. Call once
/// at start, before any client or device-directory helper. The key lives
/// in the platform's keystore; this crate never stores it. `None` writes
/// plain files (the CLI's default).
pub fn set_storage_key(key: Option<[u8; 32]>) {
    noscat_core::fsutil::set_storage_key(key);
}

/// The npub an identity source resolves to, creating the identity file
/// (owner-only) if it does not exist yet. Starts nothing.
pub fn identity_npub(src: &IdentitySource) -> Result<String, ClientError> {
    Ok(load_identity(src)?.npub())
}

/// Lock one of the client's shared states; a poisoned lock (a panic while
/// it was held) is an error to the caller rather than a second panic.
/// A refusal as [`Event::AccessRefused`] names it: the member, the
/// group, and the service when one was refused.
type RefusalKey = (PublicKey, AccessGroup, Option<String>);

/// At most one [`Event::AccessRefused`] this often for the same refusal.
const REFUSED_EVERY: Duration = Duration::from_secs(1);

fn locked<'a, T>(m: &'a Mutex<T>, what: &str) -> Result<std::sync::MutexGuard<'a, T>, ClientError> {
    m.lock()
        .map_err(|_| ClientError::Mesh(format!("{what} unavailable")))
}

/// A connection's id, and the services told on it.
type Told = (usize, Vec<Service>);

/// How long a member gets to take a list of services.
const TELL_WAIT: Duration = Duration::from_secs(10);

fn parse_target(target: &str) -> Result<PublicKey, ClientError> {
    parse_pairing_target(target).map_err(ClientError::Mesh)
}

impl Inner {
    fn emit(&self, ev: Event) {
        let _ = self.events.send(ev);
    }

    async fn members(&self) -> Vec<Member> {
        let direct: std::collections::HashSet<PublicKey> = self
            .device
            .peers()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|p| p.direct)
            .map(|p| p.device)
            .collect();
        let live: std::collections::HashSet<PublicKey> = self
            .conns
            .lock()
            .map(|m| {
                m.iter()
                    .filter(|(_, c)| c.inner.close_reason().is_none())
                    .map(|(k, _)| *k)
                    .collect()
            })
            .unwrap_or_default();
        let mut members: Vec<Member> = self
            .device
            .members()
            .await
            .into_iter()
            .map(|m| Member {
                npub: noscat_core::npub(&m.device),
                name: m.name,
                admin: m.admin,
                this_device: m.this_device,
                online: m.online,
                last_seen_secs: m.last_seen_secs,
                reachable: m.reachable,
                reached: m.reached,
                control: m.control,
                screen: m.screen,
                connected: !m.this_device
                    && (direct.contains(&m.device) || live.contains(&m.device)),
                state: m.state,
                services: m.services,
            })
            .collect();
        sort_members(&mut members);
        members
    }

    /// While serving, keep a connection to every member whose advert is
    /// fresh, so `connected` tells "reachable now" from "seen on the
    /// relays". Each round dials the online members without a live
    /// connection; keep-alives hold the rest open and their close shows.
    fn start_probing(self: &Arc<Self>) {
        if self.probing.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = self.clone();
        self.rt().spawn(async move {
            loop {
                me.tell_services();
                let members = me.device.members().await;
                {
                    let mut b = me.probe_backoff.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    b.retain(|pk, _| members.iter().any(|m| m.device == *pk && m.online));
                }
                for m in members {
                    if m.this_device || !m.online {
                        continue;
                    }
                    if me.probe_backoff.lock().is_ok_and(|b| b.get(&m.device).is_some_and(|(_, next)| Instant::now() < *next)) {
                        continue;
                    }
                    let open = me
                        .conns
                        .lock()
                        .is_ok_and(|c| c.get(&m.device).is_some_and(|c| c.inner.close_reason().is_none()));
                    // Skip members with a live connection or a probe already
                    // under way.
                    if open || !me.probes.lock().is_ok_and(|mut p| p.insert(m.device)) {
                        continue;
                    }
                    let me2 = me.clone();
                    tokio::spawn(async move {
                        let ok = me2.conn(m.device).await.is_ok();
                        {
                            let mut p = me2.probes.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                            p.remove(&m.device);
                        }
                        {
                            let mut b = me2.probe_backoff.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                            if ok {
                                b.remove(&m.device);
                            } else {
                                let fails = b.get(&m.device).map_or(0, |(n, _)| *n).saturating_add(1);
                                let wait = (PROBE_INTERVAL * 2u32.saturating_pow(fails.min(5))).min(PROBE_BACKOFF_MAX);
                                b.insert(m.device, (fails, Instant::now() + wait));
                                tracing::debug!(peer = %noscat_core::npub(&m.device), ?wait, "probe: no connection");
                            }
                        }
                    });
                }
                tokio::time::sleep(PROBE_INTERVAL).await;
            }
        });
    }

    /// A live connection to `peer`, reusing one if it is open.
    async fn conn(self: &Arc<Self>, peer: PublicKey) -> Result<Connection, ClientError> {
        if let Some(c) = self.conns.lock().ok().and_then(|m| m.get(&peer).cloned())
            && c.inner.close_reason().is_none()
        {
            return Ok(c);
        }
        let c = self
            .device
            .streams()
            .connect(peer, CONNECT_TIMEOUT)
            .await
            .map_err(|e| ClientError::Stream(e.to_string()))?;
        self.adopt(c.clone());
        Ok(c)
    }

    /// Track a connection: events on open and close, and serve the
    /// streams the member opens on it.
    fn adopt(self: &Arc<Self>, c: Connection) {
        {
            let mut m = self
                .conns
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            m.insert(c.peer, c.clone());
        }
        self.device.note_connection(&c);
        let peer = noscat_core::npub(&c.peer);
        // A device being added, or added to, is no member to show yet:
        // `announce_tunnels` does it when it is.
        if !self.device.is_outsider(&c.peer) {
            self.announced
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(c.peer);
            self.emit(Event::TunnelUp { peer: peer.clone() });
        }
        let me = self.clone();
        self.rt().spawn(async move {
            // `connected` changed: refresh the roster for UIs.
            let members = me.members().await;
            me.emit(Event::Roster { members });
            {
                let (me, c) = (me.clone(), c.clone());
                tokio::spawn(async move { me.tell_member(c.peer, &c, true).await });
            }
            // Each stream's header is read in its own task, in bounded
            // time: one stalled stream must not hold up the member's others.
            while let Some(stream) = apps::accept_stream(&c).await {
                let Ok(permit) = me.stream_slots.clone().try_acquire_owned() else {
                    tracing::debug!(%peer, "incoming stream cap reached; dropping stream");
                    continue;
                };
                let me = me.clone();
                let peer = peer.clone();
                let (pk, conn) = (c.peer, c.inner.clone());
                tokio::spawn(async move {
                    let _permit = permit;
                    match tokio::time::timeout(STREAM_HEADER_WAIT, stream.header()).await {
                        Ok(Ok(incoming)) => me.handle(pk, peer, incoming, conn).await,
                        Ok(Err(e)) => tracing::debug!(%peer, "bad stream: {e}"),
                        Err(_) => tracing::debug!(%peer, "stream header timed out"),
                    }
                });
            }
            let reason = c.inner.close_reason();
            let superseded = {
                let mut m = me
                    .conns
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match m.get(&c.peer) {
                    Some(x) if x.inner.stable_id() == c.inner.stable_id() => {
                        m.remove(&c.peer);
                        false
                    }
                    Some(_) => true,
                    None => false,
                }
            };
            // An older connection ending (often by timing out) after a newer
            // one to the same member opened: the member is still connected,
            // so nothing failed and nothing closed.
            if superseded {
                tracing::debug!(%peer, ?reason, "an older connection ended; a newer one is open");
                return;
            }
            let error = match reason {
                Some(
                    quinn::ConnectionError::LocallyClosed
                    | quinn::ConnectionError::ApplicationClosed(_),
                )
                | None => None,
                Some(e) => Some(e.to_string()),
            };
            if me
                .announced
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&c.peer)
            {
                me.emit(Event::TunnelClosed { peer, error });
            }
            let members = me.members().await;
            me.emit(Event::Roster { members });
        });
    }

    /// Raise `TunnelUp` for devices that were linked before they were members.
    fn announce_tunnels(&self) {
        let linked: Vec<PublicKey> = self
            .conns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .copied()
            .collect();
        for d in linked.into_iter().filter(|d| !self.device.is_outsider(d)) {
            if self
                .announced
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(d)
            {
                self.emit(Event::TunnelUp {
                    peer: noscat_core::npub(&d),
                });
            }
        }
    }

    async fn handle(
        self: Arc<Self>,
        pk: PublicKey,
        peer: String,
        incoming: Incoming,
        conn: quinn::Connection,
    ) {
        // The opener is the QUIC peer, authenticated by the handshake: it
        // cannot claim to be another member. The own relay is served before
        // membership: a device joining the mesh fetches its key package from
        // it (and has no shared membership yet).
        let mut incoming = match incoming {
            Incoming::Relay(r) => return self.device.serve_relay(pk, r).await,
            other => other,
        };
        if self.device.is_outsider(&pk) {
            incoming.not_permitted().await;
            return;
        }
        if let Incoming::Terminal(_) = incoming
            && !terminal::SUPPORTED
        {
            if let Incoming::Terminal(t) = incoming {
                t.refuse().await;
            }
            return;
        }
        // What cannot work is turned down before the user is asked about it.
        incoming = match incoming {
            Incoming::Terminal(t) if !self.terminal_slots_available(&pk) => {
                return t.refuse().await;
            }
            Incoming::Screen(s) => match self.sharing.refusal(&s.codecs) {
                Some(why) => return s.refuse(why).await,
                None => Incoming::Screen(s),
            },
            Incoming::ScreenInput(i) if !self.sharing.has_input(&pk, &i.session) => {
                return i.refuse().await;
            }
            other => other,
        };

        let group = incoming.group();
        // A forward is matched to its service first: a saved service's own
        // rule applies on top of the services group.
        let target = match &incoming {
            Incoming::Forward(fw) => self.forward_target(fw.port, fw.name.as_deref()),
            _ => ForwardTarget::Missing,
        };
        let service = match &target {
            ForwardTarget::Local { service, .. } => service.clone(),
            _ => None,
        };
        let allowed = match &mut incoming {
            Incoming::Terminal(t) => self.authorize(pk, group, None, t.waiting()).await,
            Incoming::Screen(t) => self.authorize(pk, group, None, t.waiting()).await,
            Incoming::ScreenInput(t) => self.authorize(pk, group, None, t.waiting()).await,
            _ => {
                self.authorize(pk, group, service.as_deref(), std::future::ready(()))
                    .await
            }
        };
        if !allowed {
            let one_service = self
                .access
                .lock()
                .is_ok_and(|a| a.rule(&pk, group) == AccessRule::Allow);
            match incoming {
                // As for a name that does not exist: no looking for names.
                Incoming::Forward(f) if one_service => f.refuse().await,
                other => other.not_permitted().await,
            }
            return;
        }
        let by_rule = self
            .access
            .lock()
            .is_ok_and(|a| rule_for(&a, &pk, group, service.as_deref()) == AccessRule::Allow);
        // A rule that comes to deny this member ends what it has open
        // ([`Inner::enforce_access`]): files and forwards through this
        // list, terminals through their own entry.
        let (stop_tx, mut stop) = tokio::sync::oneshot::channel::<()>();
        let _admitted = matches!(incoming, Incoming::File(_) | Incoming::Forward(_)).then(|| {
            let id = self.next_admitted_id.fetch_add(1, Ordering::Relaxed);
            let entry = Admitted {
                peer: pk,
                group,
                service: service.clone(),
                since: Instant::now(),
                by_rule,
                stop: Some(stop_tx),
            };
            self.admitted
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(id, entry);
            AdmittedGuard {
                inner: self.clone(),
                id,
            }
        });
        match incoming {
            // Taken care of above.
            Incoming::Relay(_) => {}
            Incoming::Services(mut s) => {
                self.device
                    .told_services(pk, std::mem::take(&mut s.services));
                s.ack().await;
            }
            Incoming::Text(t) => match t.ack().await {
                (TextKind::Chat, text) => self.emit(Event::ChatMessage { peer, text }),
                (TextKind::Clipboard, text) => self.emit(Event::Clipboard { peer, text }),
            },
            Incoming::File(f) => {
                let inbox = self.serving.lock().ok().and_then(|s| s.inbox.clone());
                let Some(dir) = inbox else {
                    f.refuse().await;
                    return;
                };
                let id = self.next_transfer_id.fetch_add(1, Ordering::Relaxed);
                self.emit(Event::TransferStarted {
                    id,
                    peer: peer.clone(),
                    name: f.name.clone(),
                    size: f.size,
                    incoming: true,
                    path: None,
                });
                if f.size > self.max_incoming {
                    self.emit(Event::TransferFailed {
                        id,
                        peer,
                        path: None,
                        error: format!("{} is larger than the receive limit", f.name),
                    });
                    f.refuse().await;
                    return;
                }
                let Some(_receive) = self.reserve_receive(id, f.size) else {
                    self.emit(Event::TransferFailed {
                        id,
                        peer,
                        path: None,
                        error: "concurrent receive limit reached".to_string(),
                    });
                    f.refuse().await;
                    return;
                };
                let part = f.partial_path(&dir).unwrap_or_else(|| dir.clone());
                let mut last_pct = u64::MAX;
                let progress = |got: u64, total: u64| {
                    let pct = (got * 100).checked_div(total).unwrap_or(100);
                    if pct != last_pct {
                        last_pct = pct;
                        self.emit(Event::TransferProgress {
                            id,
                            peer: peer.clone(),
                            path: part.clone(),
                            sent: got,
                            total,
                        });
                    }
                };
                let received = tokio::select! {
                    r = f.receive(&dir, progress) => r,
                    Ok(()) = &mut stop => {
                        let error = "stopped: this device no longer accepts files from it".to_string();
                        self.emit(Event::TransferFailed { id, peer: peer.clone(), path: None, error });
                        return;
                    }
                };
                match received {
                    Ok(Received::Done(path)) => self.emit(Event::TransferDone { id, peer, path }),
                    Ok(Received::Partial(path)) => {
                        self.emit(Event::TransferPartial { id, peer, path });
                    }
                    Err(e) => self.emit(Event::TransferFailed {
                        id,
                        peer,
                        path: None,
                        error: e.to_string(),
                    }),
                }
            }
            Incoming::Terminal(t) => self.host_terminal(pk, peer, t, by_rule).await,
            Incoming::Screen(t) => self.host_screen(pk, peer, t, by_rule, conn).await,
            Incoming::ScreenInput(t) => self.host_input(pk, peer, t, by_rule).await,
            Incoming::Forward(fw) => {
                let (stdio, to, local) = match target {
                    ForwardTarget::Default => {
                        let Ok(mut s) = self.serving.lock() else {
                            return;
                        };
                        match s.stdio.take() {
                            Some(tx) => (Some(tx), None, None),
                            None => (None, s.bridge, None),
                        }
                    }
                    // A LAN service is bridged to its address like the
                    // bridge target is.
                    ForwardTarget::Local {
                        port,
                        host: Some(ip),
                        ..
                    } => (None, Some(SocketAddr::new(ip, port)), None),
                    ForwardTarget::Local {
                        port, host: None, ..
                    } => (None, None, Some(port)),
                    ForwardTarget::Missing => (None, None, None),
                };
                if let Some(tx) = stdio {
                    if let Ok((s, r)) = fw.accept_raw().await {
                        let _ = tx.send((peer, s, r));
                    }
                } else if let Some(to) = to {
                    tokio::select! {
                        r = fw.accept(to) => if let Err(e) = r {
                            tracing::debug!(%peer, "forward to {to} ended: {e}");
                        },
                        Ok(()) = &mut stop => tracing::debug!(%peer, "forward to {to} ended: no longer allowed"),
                    }
                } else if let Some(port) = local {
                    tokio::select! {
                        r = fw.accept_loopback(port) => if let Err(e) = r {
                            tracing::debug!(%peer, "forward to local port {port} ended: {e}");
                        },
                        Ok(()) = &mut stop => tracing::debug!(%peer, "forward to local port {port} ended: no longer allowed"),
                    }
                } else {
                    fw.refuse().await;
                }
            }
        }
    }

    /// What a forward asks for: the default service (port 0), a port this
    /// device serves (a saved service, or a quick expose without a rule of
    /// its own), or a service by name. A port that is both a saved service
    /// and a quick expose takes the saved service's rule.
    fn forward_target(&self, port: u16, name: Option<&str>) -> ForwardTarget {
        let saved = self.services.lock().map(|v| v.clone()).unwrap_or_default();
        let quick = self
            .serving
            .lock()
            .map(|s| s.ports.clone())
            .unwrap_or_default();
        // A port names a service on this device only: a LAN service is
        // opened by name, never by a port an older member asks for.
        let on_port = |p: u16| saved.iter().find(|s| s.port == p && s.host.is_none());
        match name {
            Some(name) => {
                if let Some(s) = saved.iter().find(|s| s.name == name) {
                    return ForwardTarget::Local {
                        port: s.port,
                        host: s.host,
                        service: Some(s.name.clone()),
                    };
                }
                // A quick expose goes by its port number.
                match name.parse::<u16>() {
                    Ok(p) if p != 0 && quick.contains(&p) => ForwardTarget::Local {
                        port: p,
                        host: None,
                        service: on_port(p).map(|s| s.name.clone()),
                    },
                    _ => ForwardTarget::Missing,
                }
            }
            None if port == 0 => ForwardTarget::Default,
            None => match on_port(port) {
                Some(s) => ForwardTarget::Local {
                    port,
                    host: None,
                    service: Some(s.name.clone()),
                },
                None if quick.contains(&port) => ForwardTarget::Local {
                    port,
                    host: None,
                    service: None,
                },
                None => ForwardTarget::Missing,
            },
        }
    }

    async fn host_terminal(
        self: &Arc<Self>,
        pk: PublicKey,
        peer: String,
        t: apps::IncomingTerminal,
        by_rule: bool,
    ) {
        if !self.terminal_slots_available(&pk) {
            t.refuse().await;
            return;
        }
        let id = self.next_terminal_id.fetch_add(1, Ordering::Relaxed);
        let (end_tx, end_rx) = tokio::sync::oneshot::channel();
        let inserted = {
            let mut m = self
                .terminals
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if m.len() >= MAX_TERMINAL_SESSIONS
                || m.values().filter(|e| e.peer == pk).count() >= MAX_TERMINAL_PER_PEER
            {
                false
            } else {
                m.insert(
                    id,
                    TerminalEntry {
                        peer: pk,
                        started: Instant::now(),
                        end: Some(end_tx),
                        by_rule,
                    },
                );
                true
            }
        };
        if !inserted {
            t.refuse().await;
            return;
        }
        self.log_session("terminal.log", &format!("{peer} opened session {id}"));
        self.emit(Event::TerminalOpened {
            id,
            peer: peer.clone(),
        });
        let res = terminal::host(t, end_rx).await;
        let secs = self
            .terminals
            .lock()
            .ok()
            .and_then(|mut m| m.remove(&id))
            .map_or(0, |e| e.started.elapsed().as_secs());
        match &res {
            Ok(code) => self.log_session(
                "terminal.log",
                &format!("{peer} session {id} ended after {secs} s, exit {code}"),
            ),
            Err(e) => self.log_session("terminal.log", &format!("{peer} session {id} failed: {e}")),
        }
        self.emit(Event::TerminalClosed {
            id,
            peer,
            secs,
            error: res.err(),
        });
    }

    /// Append to a log in the state directory: who opened a session, when,
    /// and for how long.
    fn log_session(&self, file: &str, what: &str) {
        use std::io::Write as _;
        tracing::debug!("{file}: {what}");
        let line = format!("{} {what}\n", utc_now());
        let path = self.dir.join(file);
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        if let Ok(mut f) = opts.open(path) {
            let _ = f.write_all(line.as_bytes());
        }
    }

    /// End what members have open here that the rules no longer allow
    /// (after a rule, a default or a member's reset changed, or a member
    /// was removed). Returns how many streams it ended.
    fn enforce_access(&self, before: Option<&Access>) -> usize {
        let Ok(access) = self.access.lock() else {
            return 0;
        };
        let mut ended = self.sharing.enforce(&access, before);
        {
            let mut m = self
                .terminals
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (id, e) in m.iter_mut() {
                let before_rule = before.map(|b| b.rule(&e.peer, AccessGroup::Control));
                if revoked(
                    access.rule(&e.peer, AccessGroup::Control),
                    e.by_rule,
                    before_rule,
                ) && let Some(tx) = e.end.take()
                {
                    tracing::debug!(peer = %noscat_core::npub(&e.peer), "terminal session {id} ended: no longer allowed");
                    let _ = tx.send(());
                    ended += 1;
                }
            }
        }
        let mut m = self
            .admitted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for a in m.values_mut() {
            let before_rule = before.map(|b| rule_for(b, &a.peer, a.group, a.service.as_deref()));
            if revoked(
                rule_for(&access, &a.peer, a.group, a.service.as_deref()),
                a.by_rule,
                before_rule,
            ) && let Some(tx) = a.stop.take()
            {
                let _ = tx.send(());
                ended += 1;
            }
        }
        ended
    }

    fn terminal_slots_available(&self, pk: &PublicKey) -> bool {
        let Ok(m) = self.terminals.lock() else {
            return false;
        };
        m.len() < MAX_TERMINAL_SESSIONS
            && m.values().filter(|e| e.peer == *pk).count() < MAX_TERMINAL_PER_PEER
    }

    fn reserve_receive(self: &Arc<Self>, id: u64, size: u64) -> Option<ReceiveGuard> {
        let mut b = self.receive_budget.lock().ok()?;
        if b.active.len() >= MAX_INCOMING_FILES
            || b.total.saturating_add(size) > self.max_incoming_total
        {
            return None;
        }
        b.active.insert(id, size);
        b.total = b.total.saturating_add(size);
        Some(ReceiveGuard {
            inner: self.clone(),
            id,
        })
    }

    /// End every connection held open on the saved service `name` (it was
    /// removed, or now leads somewhere else).
    fn end_service(&self, name: &str) -> usize {
        let mut ended = 0;
        let mut m = self
            .admitted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for a in m
            .values_mut()
            .filter(|a| a.service.as_deref() == Some(name))
        {
            if let Some(tx) = a.stop.take() {
                let _ = tx.send(());
                ended += 1;
            }
        }
        ended
    }

    /// After a roster change: members that are gone lose their allow rules
    /// (they keep their blocks), and what they still have open ends. A
    /// readmitted member never leaves the roster (one commit removes its
    /// old leaf and adds the new), so it keeps its rules.
    async fn roster_changed(self: &Arc<Self>, now: &[PublicKey]) {
        let now: std::collections::HashSet<PublicKey> = now.iter().copied().collect();
        let gone: Vec<PublicKey> = {
            let mut last = self
                .roster
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let gone = last
                .as_ref()
                .map(|l| l.difference(&now).copied().collect())
                .unwrap_or_default();
            *last = Some(now);
            gone
        };
        if gone.is_empty() {
            return;
        }
        let (dropped, before) = match self.access.lock() {
            Ok(mut a) => {
                let before = a.clone();
                (a.forget_allows(&gone), before)
            }
            Err(_) => return,
        };
        match dropped {
            Ok(d) if !d.is_empty() => {
                for pk in &d {
                    tracing::debug!(peer = %noscat_core::npub(pk), "removed from the mesh: its allow rules are dropped");
                }
                self.enforce_access(Some(&before));
                self.refresh_offers().await;
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("dropping a removed member's rules: {e}"),
        }
    }

    /// Offer control and the screen in adverts when some member could get in: a member or
    /// the default allows it, or asks and an app is here to answer.
    async fn refresh_offers(self: &Arc<Self>) {
        let prompts = self.prompts.load(Ordering::Relaxed);
        let opens = |r: AccessRule| r == AccessRule::Allow || (r == AccessRule::Ask && prompts);
        let offered = terminal::SUPPORTED
            && self.access.lock().is_ok_and(|a| {
                opens(a.default_rule(AccessGroup::Control))
                    || a.devices()
                        .iter()
                        .any(|d| a.own_rule(d, AccessGroup::Control).is_some_and(opens))
            });
        let screen = self.access.lock().map_or(screen::ScreenOffer::None, |a| {
            self.sharing.offer(&a, prompts)
        });
        self.device.set_control_offered(offered).await;
        self.device.set_screen_offered(screen).await;
        self.announce_services().await;
    }

    /// What this device offers, saved services first, then the quick
    /// exposes (named by their port number).
    fn offered_services(&self) -> Vec<Service> {
        let mut out = self.services.lock().map(|s| s.clone()).unwrap_or_default();
        let mut quick: Vec<u16> = self
            .serving
            .lock()
            .map(|s| s.ports.iter().copied().collect())
            .unwrap_or_default();
        quick.sort_unstable();
        for port in quick {
            if !out.iter().any(|s| s.port == port) {
                out.push(Service::local(port.to_string(), port, ServiceKind::Web));
            }
        }
        out
    }

    /// Announce what this device offers: in its advert (sent now when that
    /// changed) what every member may use, and the rest to each member that
    /// may use it.
    async fn announce_services(self: &Arc<Self>) {
        let _one = self.announcing.lock().await;
        let members: Vec<PublicKey> = self
            .device
            .members()
            .await
            .into_iter()
            .filter(|m| !m.this_device)
            .map(|m| m.device)
            .collect();
        let offered = self.offered_services();
        let sorted = match self.access.lock() {
            Ok(a) => names::sort(&offered, &a, &members, |m| self.device.takes_lists(m)),
            Err(_) => return,
        };
        let advert = sorted.advert.clone();
        *self
            .names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = sorted;
        self.tell_services();
        self.device.set_offered_services(offered, advert).await;
    }

    /// [`Inner::announce_services`] without waiting for a relay to take the
    /// advert.
    fn announce_later(self: &Arc<Self>) {
        let me = self.clone();
        self.rt().spawn(async move { me.announce_services().await });
    }

    /// Tell every connected member what it has not been told yet, in the
    /// background. What fails is tried again with the next probe.
    fn tell_services(self: &Arc<Self>) {
        let to: Vec<PublicKey> = self
            .names
            .lock()
            .map(|n| n.told.keys().copied().collect())
            .unwrap_or_default();
        let conns = self.conns.lock().map(|c| c.clone()).unwrap_or_default();
        for pk in to {
            if let Some(c) = conns.get(&pk).filter(|c| c.inner.close_reason().is_none()) {
                let (me, c) = (self.clone(), c.clone());
                self.rt()
                    .spawn(async move { me.tell_member(pk, &c, false).await });
            }
        }
    }

    /// `fresh`: `c` is new. A connection's id may be one that an earlier
    /// connection had.
    async fn tell_member(&self, pk: PublicKey, c: &Connection, fresh: bool) {
        let slot = self
            .told
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(pk)
            .or_default()
            .clone();
        let mut last = slot.lock().await;
        if fresh {
            *last = None;
        }
        // As it is now, not when this was started.
        let Some(list) = self
            .names
            .lock()
            .ok()
            .and_then(|n| n.told.get(&pk).cloned())
        else {
            return;
        };
        let now = (c.inner.stable_id(), list);
        if last.as_ref() == Some(&now) {
            return;
        }
        *last = match tokio::time::timeout(TELL_WAIT, apps::tell_services(c, &now.1)).await {
            Ok(Ok(())) => Some(now),
            other => {
                tracing::debug!(peer = %noscat_core::npub(&pk), "services not told: {other:?}");
                None
            }
        };
    }

    /// Start the services proxy unless it runs. A port in use is logged
    /// and reported as an event; the client runs on without it.
    async fn ensure_proxy(self: &Arc<Self>) {
        let mut p = self.proxy.lock().await;
        if p.is_some() {
            return;
        }
        match proxy::Proxy::start(self, self.proxy_port, Some(self.dir.clone())).await {
            Ok(started) => *p = Some(started),
            Err(e) => {
                tracing::warn!(port = self.proxy_port, "services proxy not started: {e}");
                self.emit(Event::Stopped {
                    what: "services proxy",
                    error: Some(format!("127.0.0.1:{}: {e}", self.proxy_port)),
                });
            }
        }
    }

    async fn refresh_proxy(self: &Arc<Self>) {
        let p = self.proxy.lock().await.clone();
        if let Some(p) = p {
            p.refresh(self).await;
        }
    }

    async fn mesh_services(&self) -> Vec<MeshService> {
        let p = self.proxy.lock().await.clone();
        let members = self.device.members().await;
        p.as_ref()
            .map_or_else(
                || proxy::directory(members.clone(), &HashMap::new()),
                |p| p.directory(members.clone()),
            )
            .into_iter()
            .flat_map(|e| {
                let p = p.clone();
                e.services
                    .clone()
                    .into_iter()
                    .map(move |service| MeshService {
                        npub: e.npub.clone(),
                        member_name: e.name.clone(),
                        this_device: e.this_device,
                        online: e.online,
                        url: p.as_ref().and_then(|p| p.url(&e, &service)),
                        service,
                    })
            })
            .collect()
    }

    /// Raise [`Event::AccessRefused`] for a refusal: at once if this one
    /// has not raised it for [`REFUSED_EVERY`], otherwise once when that
    /// time is up (so the last count is always announced).
    fn refused_event(self: &Arc<Self>, key: RefusalKey) {
        let now = std::time::Instant::now();
        let wait = {
            let mut m = self
                .refused_events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            m.retain(|_, (at, pending)| *pending || now.duration_since(*at) < REFUSED_EVERY);
            match m.get_mut(&key) {
                None => {
                    m.insert(key.clone(), (now, false));
                    None
                }
                Some((_, true)) => return,
                Some((at, pending)) => {
                    *pending = true;
                    Some(REFUSED_EVERY.saturating_sub(now.duration_since(*at)))
                }
            }
        };
        let event = |key: &RefusalKey| Event::AccessRefused {
            peer: noscat_core::npub(&key.0),
            group: key.1,
            service: key.2.clone(),
        };
        match wait {
            None => self.emit(event(&key)),
            Some(wait) => {
                let inner = self.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(wait).await;
                    if let Ok(mut m) = inner.refused_events.lock() {
                        m.insert(key.clone(), (std::time::Instant::now(), false));
                    }
                    inner.emit(event(&key));
                });
            }
        }
    }

    /// Whether `peer` may do what `group` covers. Allow and deny rules
    /// answer at once; ask raises [`Event::AccessRequest`], awaits
    /// `waiting` (the protocol tells the opener it waits), and holds the
    /// request until an answer or [`ACCESS_ASK_TIMEOUT`].
    async fn authorize(
        self: &Arc<Self>,
        peer: PublicKey,
        group: AccessGroup,
        service: Option<&str>,
        waiting: impl std::future::Future<Output = ()>,
    ) -> bool {
        // A poisoned lock refuses: never allow what the rules might deny.
        let rule = self
            .access
            .lock()
            .map_or(AccessRule::Deny, |a| rule_for(&a, &peer, group, service));
        let record = |outcome| {
            let mut a = self
                .asks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            a.record(None, peer, group, outcome);
        };
        let refused = || {
            let saving = self
                .activity
                .lock()
                .ok()
                .and_then(|mut a| a.refused(&peer, group, service));
            if let Some(saving) = saving {
                tokio::task::spawn_blocking(move || saving.write());
            }
            self.refused_event((peer, group, service.map(str::to_string)));
        };
        match rule {
            AccessRule::Allow => true,
            AccessRule::Deny => {
                record(AccessOutcome::Denied);
                refused();
                false
            }
            AccessRule::Ask => {
                if self
                    .asks
                    .lock()
                    .is_ok_and(|mut a| a.once.remove(&(peer, group)))
                {
                    record(AccessOutcome::Allowed);
                    return true;
                }
                if !self.prompts.load(Ordering::Relaxed) {
                    record(AccessOutcome::NoOneToAsk);
                    refused();
                    return false;
                }
                let (tx, rx) = tokio::sync::oneshot::channel();
                let id = {
                    let Ok(mut a) = self.asks.lock() else {
                        return false;
                    };
                    if a.pending.len() >= MAX_PENDING_ASKS {
                        drop(a);
                        tracing::warn!("access prompt queue full; refusing {group:?}");
                        record(AccessOutcome::NoOneToAsk);
                        refused();
                        return false;
                    }
                    let id = a.next_id();
                    a.pending.insert(
                        id,
                        PendingAsk {
                            peer,
                            group,
                            at: Instant::now(),
                            answer: tx,
                        },
                    );
                    id
                };
                self.emit(Event::AccessRequest {
                    id,
                    peer: noscat_core::npub(&peer),
                    group,
                });
                waiting.await;
                let outcome = match tokio::time::timeout(ACCESS_ASK_TIMEOUT, rx).await {
                    Ok(Ok(true)) => AccessOutcome::Allowed,
                    Ok(Ok(false)) => AccessOutcome::Denied,
                    Ok(Err(_)) | Err(_) => AccessOutcome::TimedOut,
                };
                {
                    let mut a = self
                        .asks
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    a.pending.remove(&id);
                    a.record(Some(id), peer, group, outcome);
                }
                self.emit(Event::AccessResolved {
                    id,
                    peer: noscat_core::npub(&peer),
                    group,
                    outcome,
                });
                if outcome != AccessOutcome::Allowed {
                    refused();
                }
                outcome == AccessOutcome::Allowed
            }
        }
    }

    async fn send_text(self: Arc<Self>, target: String, kind: TextKind, text: String) {
        let res = async {
            let pk = parse_target(&target)?;
            let c = self.conn(pk).await?;
            match apps::send_text(&c, kind, &text).await {
                Ok(()) => {}
                // The member answered: retrying cannot change its mind.
                Err(e @ (apps::AppError::NotPermitted | apps::AppError::Refused)) => return Err(e.into()),
                Err(first) => {
                // The connection may be stale (the network changed under
                // it): drop it and try once more on a fresh one.
                tracing::debug!(peer = %noscat_core::npub(&pk), "text send failed, retrying on a new connection: {first}");
                c.inner.close(0u32.into(), b"retry");
                {
                    let mut m = self.conns.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    m.remove(&pk);
                }
                let c = self.conn(pk).await?;
                apps::send_text(&c, kind, &text).await?;
                }
            }
            Ok::<_, ClientError>(noscat_core::npub(&pk))
        }
        .await;
        match res {
            Ok(peer) => self.emit(Event::ChatDelivered { peer }),
            Err(e) => self.emit(Event::ChatFailed {
                peer: target,
                error: e.to_string(),
            }),
        }
    }

    /// Open the member's service: by name where it understands that, so
    /// its rule for that service applies; by port to older members.
    async fn open_service(
        self: &Arc<Self>,
        target: &str,
        service: &Service,
    ) -> Result<(String, SendStream, RecvStream), ClientError> {
        let pk = parse_target(target)?;
        if !self.device.opens_by_name(&pk) {
            // Port 0 would be its default service, not this one.
            if service.port == 0 {
                return Err(ClientError::Invalid(format!(
                    "this member's Noscat is too old to open {}",
                    service.name
                )));
            }
            return self.open_forward(target, service.port).await;
        }
        let c = self.conn(pk).await?;
        let (s, r) = apps::open_service(&c, &service.name).await?;
        Ok((noscat_core::npub(&pk), s, r))
    }

    async fn open_forward(
        self: &Arc<Self>,
        target: &str,
        port: u16,
    ) -> Result<(String, SendStream, RecvStream), ClientError> {
        let pk = parse_target(target)?;
        let c = self.conn(pk).await?;
        let (s, r) = apps::open_forward(&c, port).await?;
        Ok((noscat_core::npub(&pk), s, r))
    }

    fn pump(self: &Arc<Self>) {
        let me = self.clone();
        let mut rx = self.device.subscribe();
        self.rt().spawn(async move {
            {
                let members = me.device.members().await;
                if !members.is_empty() {
                    let set = members.into_iter().map(|m| m.device).collect();
                    *me.roster
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(set);
                }
            }
            loop {
                let ev = match rx.recv().await {
                    Ok(ev) => ev,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        // A missed removal must not leave its rules behind.
                        let now: Vec<PublicKey> = me
                            .device
                            .members()
                            .await
                            .into_iter()
                            .map(|m| m.device)
                            .collect();
                        if now.is_empty() {
                            continue;
                        }
                        DeviceEvent::Roster(now)
                    }
                    Err(_) => return,
                };
                match ev {
                    DeviceEvent::Joined => {
                        // A new mesh: its roster is the start, nobody left.
                        *me.roster
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                        let name = me.device.mesh_name().await.unwrap_or_default();
                        me.emit(Event::MeshJoined { name });
                    }
                    DeviceEvent::Roster(r) => {
                        me.roster_changed(&r).await;
                        me.announce_later();
                        let members = me.members().await;
                        me.emit(Event::Roster { members });
                        me.refresh_proxy().await;
                        me.emit(Event::ServicesChanged);
                        me.announce_tunnels();
                    }
                    DeviceEvent::Services { .. } => {
                        me.refresh_proxy().await;
                        me.emit(Event::ServicesChanged);
                    }
                    DeviceEvent::Advert { device, name } => {
                        // It may say for the first time that it can be told.
                        me.announce_later();
                        me.emit(Event::MemberSeen {
                            peer: noscat_core::npub(&device),
                            name,
                        });
                    }
                    DeviceEvent::Superseded => me.emit(Event::MeshChangeUndone),
                    DeviceEvent::Removed => {
                        // This device left: the others were not removed.
                        *me.roster
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                        me.emit(Event::MeshLeft);
                    }
                    DeviceEvent::JoinRequest { device, name, code } => {
                        me.emit(Event::JoinRequest {
                            peer: noscat_core::npub(&device),
                            name,
                            code,
                        });
                    }
                    DeviceEvent::App(_) => {}
                }
            }
        });
        if let Some(mut dialed) = self.device.relay_connections() {
            let me = self.clone();
            self.rt().spawn(async move {
                while let Some(c) = dialed.recv().await {
                    me.adopt(c);
                }
            });
        }
        let me = self.clone();
        self.rt().spawn(async move {
            while let Some(c) = me.device.streams().accept().await {
                me.adopt(c);
            }
        });
    }
}

/// One running device. Cloning shares it; dropping the last clone stops
/// it.
pub struct Client {
    inner: Arc<Inner>,
    owner: Arc<Owner>,
    /// Behind a mutex so `Client` is `Sync` (`Receiver` is not).
    events_rx: Mutex<Option<std_mpsc::Receiver<Event>>>,
}

impl Clone for Client {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            owner: self.owner.clone(),
            events_rx: Mutex::new(None),
        }
    }
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("npub", &self.inner.npub)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// Start the device: identity, state, relays and data plane. Blocks
    /// for a few seconds (relay connections); call from a worker thread.
    /// Must not be called from inside an async runtime.
    #[allow(clippy::needless_pass_by_value)] // part of the API: it takes the config
    pub fn start(config: ClientConfig) -> Result<Client, ClientError> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        let identity = load_identity(&config.identity)?;
        let (dir, temp_dir) = match &config.mesh_dir {
            Some(d) => (d.clone(), false),
            None => (
                std::env::temp_dir().join(format!(
                    "noscat-{}-{}",
                    std::process::id(),
                    rand::random::<u32>()
                )),
                true,
            ),
        };
        std::fs::create_dir_all(&dir)?;
        let key = canonical(&dir);
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("lock"))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(ClientError::Busy(dir)),
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        if registry()
            .lock()
            .ok()
            .and_then(|r| r.get(&key).and_then(Weak::upgrade))
            .is_some()
        {
            return Err(ClientError::Mesh(format!(
                "a client is already running for {}",
                dir.display()
            )));
        }
        let bind = config.listen.unwrap_or_else(|| {
            let port = if config.reachable.is_some() {
                DEFAULT_LISTEN_PORT
            } else {
                0
            };
            SocketAddr::from(([0, 0, 0, 0], port))
        });
        let mut dataplane = DataplaneConfig {
            bind,
            lan_discovery: config.lan_discovery,
            ..DataplaneConfig::default()
        };
        dataplane.stun_servers.clone_from(&config.stun_servers);
        let mut peer_addresses: HashMap<PublicKey, Vec<SocketAddr>> = HashMap::new();
        for (who, addr) in &config.static_peers {
            peer_addresses
                .entry(parse_target(who)?)
                .or_default()
                .push(*addr);
        }
        if let Some(external_addr) = config.reachable {
            dataplane.reachability = Reachability::Public { external_addr };
        }
        let cfg = DeviceConfig {
            dir: dir.clone(),
            name: config
                .device_name
                .clone()
                .unwrap_or_else(noscat_core::default_device_name),
            relays: config.relays.clone().unwrap_or_else(default_relays),
            join_relays: config.join_relays.clone(),
            dataplane,
            peer_addresses,
        };
        let access = Access::load(&dir)?;
        let npub = identity.npub();
        let device = rt.block_on(Device::start(identity, cfg))?;
        let (tx, rx) = std_mpsc::channel();
        let inner = Arc::new(Inner {
            rt: rt.handle().clone(),
            device,
            npub,
            events: tx,
            max_incoming: config.max_incoming_bytes.unwrap_or(MAX_INCOMING_BYTES),
            max_incoming_total: config
                .max_incoming_bytes
                .unwrap_or(MAX_INCOMING_BYTES)
                .max(MAX_INCOMING_TOTAL_BYTES),
            receive_budget: Mutex::new(ReceiveBudget::default()),
            stream_slots: Arc::new(tokio::sync::Semaphore::new(MAX_INCOMING_STREAMS)),
            serving: Mutex::new(Serving::default()),
            conns: Mutex::new(HashMap::new()),
            announced: Mutex::new(HashSet::new()),
            sends: Mutex::new(HashMap::new()),
            next_transfer_id: AtomicU64::new(1),
            forwards: Mutex::new(HashMap::new()),
            next_forward_id: AtomicU64::new(1),
            probing: std::sync::atomic::AtomicBool::new(false),
            probes: Mutex::new(std::collections::HashSet::new()),
            probe_backoff: Mutex::new(HashMap::new()),
            access: Mutex::new(access),
            activity: Mutex::new(noscat_core::activity::Activity::load(&dir)),
            refused_events: Mutex::new(HashMap::new()),
            asks: Mutex::new(Asks::default()),
            prompts: AtomicBool::new(false),
            terminals: Mutex::new(HashMap::new()),
            next_terminal_id: AtomicU64::new(1),
            sharing: screen::Sharing::default(),
            give_way: noscat_core::pace::GiveWay::default(),
            admitted: Mutex::new(HashMap::new()),
            next_admitted_id: AtomicU64::new(1),
            roster: Mutex::new(None),
            next_viewer_id: AtomicU64::new(1),
            dir: dir.clone(),
            names: Mutex::default(),
            told: Mutex::default(),
            announcing: tokio::sync::Mutex::default(),
            services: Mutex::new(noscat_core::services::load(&dir)),
            proxy: tokio::sync::Mutex::new(None),
            proxy_port: config.proxy_port.unwrap_or(DEFAULT_PROXY_PORT),
            shared: Mutex::new(shared::Shared::load(&dir)),
        });
        inner.rt().block_on(inner.refresh_offers());
        inner.rt().block_on(inner.announce_services());
        inner.pump();
        let owner = Arc::new(Owner {
            rt: Some(rt),
            inner: inner.clone(),
            dir,
            temp_dir,
            _lock: lock,
        });
        {
            let mut r = registry()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            r.retain(|_, w| w.strong_count() > 0);
            r.insert(key, Arc::downgrade(&owner));
        }
        Ok(Client {
            inner,
            owner,
            events_rx: Mutex::new(Some(rx)),
        })
    }

    /// The running client for a state directory, if any in this process.
    #[must_use]
    pub fn running(dir: &Path) -> Option<Client> {
        let owner = registry().lock().ok()?.get(&canonical(dir))?.upgrade()?;
        Some(Client {
            inner: owner.inner.clone(),
            owner,
            events_rx: Mutex::new(None),
        })
    }

    /// This device's npub (bech32).
    #[must_use]
    pub fn npub(&self) -> &str {
        &self.inner.npub
    }

    /// The state directory (identity, mesh, access rules, terminal log).
    #[must_use]
    pub fn state_dir(&self) -> &Path {
        &self.inner.dir
    }

    /// Take the event stream (once per client). Events arrive on a
    /// client-owned thread; drain it continuously.
    pub fn events(&mut self) -> Option<std_mpsc::Receiver<Event>> {
        self.events_rx.get_mut().ok()?.take()
    }

    // ---- mesh ------------------------------------------------------------

    /// Whether this device is in a mesh.
    #[must_use]
    pub fn in_mesh(&self) -> bool {
        self.inner.rt().block_on(self.inner.device.in_mesh())
    }

    /// The mesh name, if in a mesh.
    #[must_use]
    pub fn mesh_name(&self) -> Option<String> {
        self.inner.rt().block_on(self.inner.device.mesh_name())
    }

    /// This device's name, as members see it.
    #[must_use]
    pub fn device_name(&self) -> String {
        self.inner.device.name()
    }

    /// Rename this device. Members see the new name within seconds: an
    /// advert goes out now, and this returns once it is published (or
    /// failed). Blocking. The caller persists the name for the next start.
    pub fn set_device_name(&self, name: &str) {
        self.inner.rt().block_on(self.inner.device.set_name(name));
    }

    /// Start a new mesh with this device as its only member. The mesh's
    /// devices are its relays.
    pub fn create_mesh(&self, name: &str) -> Result<(), ClientError> {
        self.inner.rt().block_on(self.inner.device.create(name))?;
        Ok(())
    }

    /// Start a new mesh on this device's relays, as before 0.11.0, so
    /// devices with an older version can be added. Like every such mesh it
    /// switches to built-in relays by itself ([`Client::relay_status`]).
    /// For tests and tools; apps use [`Client::create_mesh`].
    pub fn create_mesh_on_relays(&self, name: &str) -> Result<(), ClientError> {
        self.inner
            .rt()
            .block_on(self.inner.device.create_on_relays(name))?;
        Ok(())
    }

    /// Whether the mesh's devices are its relays, and, if not yet, which
    /// members it is waiting for.
    #[must_use]
    pub fn relay_status(&self) -> RelayStatus {
        let r = self.inner.rt().block_on(self.inner.device.relay_status());
        RelayStatus {
            built_in: r.built_in,
            waiting_for: r.waiting_for.iter().map(noscat_core::npub).collect(),
            reached: r.reached,
            outside: r.outside,
            last_resort: r.last_resort,
        }
    }

    /// Find this device's addresses, for guidance on making it reachable.
    /// Asks the mesh's reachable members and STUN servers; public STUN
    /// servers only when it has neither and is not private by choice. Call
    /// it when someone looks at that setting, not in the background. Blocks
    /// for up to a few seconds.
    #[must_use]
    pub fn own_address(&self) -> OwnAddress {
        let a = self.inner.rt().block_on(self.inner.device.own_address());
        OwnAddress {
            public: a.public,
            direct: a.direct,
            local: a.local,
        }
    }

    /// Add a device (npub or `noscat:` URI) to the mesh. It must be waiting
    /// in [`Client::join`]: that is when it offers its key package, for which
    /// this waits up to a minute (10 s on a mesh on ordinary relays). Once the commit is
    /// published the device is a member; [`Invited::welcome_accepted`]
    /// says whether a relay also took its invitation. Unaccepted (and
    /// unanswered) invitations are resent in the background until the
    /// device shows up; [`Member::state`] follows it.
    pub fn invite(&self, target: &str) -> Result<Invited, ClientError> {
        let pk = parse_target(target)?;
        Ok(self.inner.rt().block_on(self.inner.device.invite(pk))?)
    }

    /// Devices that asked to join in the last 15 minutes and are not
    /// members yet, oldest first. Read from the relays, so a process
    /// started after the request (a CLI next to a service) sees it too.
    /// Invite one with [`Client::invite`].
    pub fn join_requests(&self) -> Vec<JoinRequest> {
        let now = noscat_core::unix_now();
        self.inner
            .rt()
            .block_on(self.inner.device.pending_joins())
            .into_iter()
            .map(|p| JoinRequest {
                npub: noscat_core::npub(&p.device),
                name: p.name,
                code: p.code,
                age_secs: now.saturating_sub(p.asked_at),
            })
            .collect()
    }

    /// Wait up to `timeout` for an invitation from `inviter` (npub or
    /// `noscat:` URI; the scanned QR is the trust anchor) and join. A URI
    /// that names relays (a private mesh's) joins through those alone.
    pub fn join(&self, inviter: &str, timeout: Duration) -> Result<(), ClientError> {
        let pk = parse_target(inviter)?;
        let relays = parse_pairing_relays(inviter);
        self.inner
            .rt()
            .block_on(self.inner.device.join(pk, &relays, timeout))?;
        Ok(())
    }

    /// The mesh's relays outside its own devices (empty outside a mesh).
    /// With built-in relays these are the last resort, and may be none.
    #[must_use]
    pub fn mesh_relays(&self) -> Vec<String> {
        self.inner.rt().block_on(self.inner.device.mesh_relays())
    }

    /// Whether the mesh is private: its devices use only its relays, log
    /// in to them (NIP-42) and stay off the public ones.
    #[must_use]
    pub fn is_private(&self) -> bool {
        self.inner.rt().block_on(self.inner.device.is_private())
    }

    /// Replace the mesh's relays (1 to 16 `wss://` URLs). With built-in
    /// relays the list may be empty: there is no last resort then.
    pub fn set_mesh_relays(&self, relays: &[String]) -> Result<(), ClientError> {
        self.inner
            .rt()
            .block_on(self.inner.device.set_mesh_relays(relays))?;
        Ok(())
    }

    /// The mesh's STUN servers (`ip:port`); empty when it lists none.
    #[must_use]
    pub fn mesh_stun(&self) -> Vec<String> {
        self.inner.rt().block_on(self.inner.device.mesh_stun())
    }

    /// Replace the mesh's STUN servers (`ip:port`, no hostnames, at most
    /// 8; empty removes them). Members use the new list at once.
    pub fn set_mesh_stun(&self, servers: &[String]) -> Result<(), ClientError> {
        self.inner
            .rt()
            .block_on(self.inner.device.set_mesh_stun(servers))?;
        Ok(())
    }

    /// Make the mesh private, or shared again.
    pub fn set_private(&self, private: bool) -> Result<(), ClientError> {
        self.inner
            .rt()
            .block_on(self.inner.device.set_private(private))?;
        Ok(())
    }

    /// Stop the device now, telling the members it is linked to, though
    /// other handles remain: for a program about to exit. Dropping the last
    /// handle does the same. Blocks for up to a few seconds; nothing else
    /// works on this client afterwards. Not from async code.
    pub fn stop(&self) {
        if let Ok(mut a) = self.inner.activity.lock() {
            a.flush();
        }
        self.inner.rt().block_on(self.inner.device.shutdown());
    }

    /// This device's pairing URI for QR codes: `noscat:<npub>`, with the
    /// mesh's relays when it is private.
    ///
    /// To put it on a screen use [`Self::open_pairing`].
    #[must_use]
    pub fn pairing_uri(&self) -> String {
        if let Some(hints) = self.inner.device.pairing_hints() {
            return pairing_uri(self.npub(), &hints);
        }
        let relays = if self.is_private() {
            self.mesh_relays()
        } else {
            Vec::new()
        };
        pairing_uri(self.npub(), &relays)
    }

    /// [`Self::pairing_uri`], for showing it: the requests of devices that
    /// scan it are then raised here ([`Event::JoinRequest`]), also when only
    /// another member can hear them. Call it when the code appears, and again
    /// every few seconds while it stays: its addresses follow the network.
    #[must_use]
    pub fn open_pairing(&self) -> String {
        self.inner.rt().block_on(self.inner.device.show_pairing());
        self.pairing_uri()
    }

    /// Remove a member from the mesh.
    pub fn remove(&self, target: &str) -> Result<(), ClientError> {
        let pk = parse_target(target)?;
        self.inner.rt().block_on(self.inner.device.remove(&[pk]))?;
        Ok(())
    }

    /// Leave the mesh, waiting up to `timeout` for a member to confirm.
    pub fn leave(&self, timeout: Duration) -> Result<(), ClientError> {
        self.inner.rt().block_on(self.inner.device.leave(timeout))?;
        Ok(())
    }

    /// Forget the mesh without telling the others, who list this device
    /// until one of them removes it. For when [`Self::leave`] fails because
    /// none can be reached, and none will be.
    pub fn forget_mesh(&self) -> Result<(), ClientError> {
        self.inner.rt().block_on(self.inner.device.forget())?;
        Ok(())
    }

    /// The members with names and presence.
    #[must_use]
    pub fn members(&self) -> Vec<Member> {
        self.inner.rt().block_on(self.inner.members())
    }

    /// Seconds since a member's last advert (npub or hex); `None` = never
    /// seen.
    #[must_use]
    pub fn member_age_secs(&self, npub: &str) -> Option<u64> {
        let pk = parse_target(npub).ok()?;
        self.members()
            .into_iter()
            .find(|m| m.npub == noscat_core::npub(&pk))
            .and_then(|m| m.last_seen_secs)
    }

    /// Whether a member's advert is fresh.
    #[must_use]
    pub fn member_online(&self, npub: &str) -> bool {
        let Ok(pk) = parse_target(npub) else {
            return false;
        };
        self.members()
            .into_iter()
            .any(|m| m.npub == noscat_core::npub(&pk) && m.online)
    }

    /// Re-check network paths after a network change (Wi-Fi to mobile).
    pub fn network_changed(&self) {
        let dev = self.inner.device.clone();
        self.inner.rt().spawn(async move {
            let _ = dev.network_changed().await;
        });
    }

    // ---- access ----------------------------------------------------------

    /// The rules for members without rules of their own.
    #[must_use]
    pub fn access_defaults(&self) -> AccessRules {
        let a = self.inner.access.lock();
        AccessRules::from_fn(|g| a.as_ref().map_or(g.default_rule(), |a| a.default_rule(g)))
    }

    /// The rules that apply to `device` (its own, else the defaults).
    pub fn access_of(&self, device: &str) -> Result<AccessRules, ClientError> {
        let pk = parse_target(device)?;
        let a = locked(&self.inner.access, "access settings")?;
        Ok(AccessRules::from_fn(|g| a.rule(&pk, g)))
    }

    /// Members with rules of their own, and those rules.
    #[must_use]
    pub fn access_devices(&self) -> Vec<(String, Vec<(AccessGroup, AccessRule)>)> {
        let Ok(a) = self.inner.access.lock() else {
            return Vec::new();
        };
        a.devices()
            .into_iter()
            .map(|pk| {
                let own = AccessGroup::ALL
                    .into_iter()
                    .filter_map(|g| a.own_rule(&pk, g).map(|r| (g, r)))
                    .collect();
                (noscat_core::npub(&pk), own)
            })
            .collect()
    }

    /// Set `device`'s rule for `group` (`None` device: the default for
    /// every member; `None` rule: back to the default). `Ask` is not for
    /// send and services. Saved at once.
    pub fn set_access(
        &self,
        device: Option<&str>,
        group: AccessGroup,
        rule: Option<AccessRule>,
    ) -> Result<(), ClientError> {
        let pk = device.map(parse_target).transpose()?;
        let before = locked(&self.inner.access, "access settings")?.clone();
        locked(&self.inner.access, "access settings")?.set(pk.as_ref(), group, rule)?;
        self.inner.enforce_access(Some(&before));
        self.inner.rt().block_on(self.inner.refresh_offers());
        Ok(())
    }

    /// Drop all of `device`'s own rules: the defaults apply to it again.
    pub fn reset_access(&self, device: &str) -> Result<(), ClientError> {
        let pk = parse_target(device)?;
        let before = locked(&self.inner.access, "access settings")?.clone();
        locked(&self.inner.access, "access settings")?.reset(&pk)?;
        self.inner.enforce_access(Some(&before));
        self.inner.rt().block_on(self.inner.refresh_offers());
        Ok(())
    }

    /// What the rules refused, newest first: one entry per member and what
    /// it asked for, counted, kept on this device for 7 days or 200
    /// entries (new in 0.10.0). [`Event::AccessRefused`] says when it
    /// grows.
    #[must_use]
    pub fn access_refusals(&self) -> Vec<AccessRefusal> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let Ok(a) = self.inner.activity.lock() else {
            return Vec::new();
        };
        a.refusals()
            .into_iter()
            .filter_map(|r| {
                Some(AccessRefusal {
                    peer: noscat_core::npub(&r.peer_key()?),
                    group: r.group,
                    service: r.service,
                    count: r.count,
                    last_secs_ago: now.saturating_sub(r.last),
                })
            })
            .collect()
    }

    /// Forget the refusals.
    pub fn clear_access_refusals(&self) {
        if let Ok(mut a) = self.inner.activity.lock() {
            a.clear();
        }
    }

    /// Forwards and incoming files members have open here, oldest first
    /// (new in 0.10.0).
    #[must_use]
    pub fn open_streams(&self) -> Vec<OpenStream> {
        let Ok(m) = self.inner.admitted.lock() else {
            return Vec::new();
        };
        let mut out: Vec<OpenStream> = m
            .iter()
            .filter(|(_, a)| a.stop.is_some())
            .map(|(id, a)| OpenStream {
                id: *id,
                peer: noscat_core::npub(&a.peer),
                group: a.group,
                service: a.service.clone(),
                secs: a.since.elapsed().as_secs(),
            })
            .collect();
        out.sort_by_key(|o| std::cmp::Reverse(o.secs));
        out
    }

    /// End one of [`Client::open_streams`]; `false` when it is no longer
    /// open. The member may open it again if its rules allow (block it to
    /// keep it out).
    pub fn disconnect(&self, id: u64) -> bool {
        let Ok(mut m) = self.inner.admitted.lock() else {
            return false;
        };
        match m.get_mut(&id).and_then(|a| a.stop.take()) {
            Some(tx) => tx.send(()).is_ok(),
            None => false,
        }
    }

    /// Whether `device` is blocked: it gets nothing from this device,
    /// whatever its rules say ([`Client::access_of`] then reads deny for
    /// every group), and its rules are kept for when it is unblocked.
    pub fn is_blocked(&self, device: &str) -> Result<bool, ClientError> {
        let pk = parse_target(device)?;
        let a = locked(&self.inner.access, "access settings")?;
        Ok(a.is_blocked(&pk))
    }

    /// The blocked members (npubs).
    #[must_use]
    pub fn blocked(&self) -> Vec<String> {
        self.inner
            .access
            .lock()
            .map(|a| a.blocked().iter().map(noscat_core::npub).collect())
            .unwrap_or_default()
    }

    /// Block or unblock `device`. Blocking ends what it has open here.
    /// Saved at once.
    pub fn set_blocked(&self, device: &str, blocked: bool) -> Result<(), ClientError> {
        let pk = parse_target(device)?;
        let before = locked(&self.inner.access, "access settings")?.clone();
        locked(&self.inner.access, "access settings")?.set_blocked(&pk, blocked)?;
        self.inner.enforce_access(Some(&before));
        self.inner.rt().block_on(self.inner.refresh_offers());
        Ok(())
    }

    /// Who may use the saved service `name` (everyone until a rule is set).
    pub fn service_access(&self, name: &str) -> Result<ServiceAccess, ClientError> {
        self.saved_service(name)?;
        let a = locked(&self.inner.access, "access settings")?;
        Ok(ServiceAccess::from_core(&a.service_rule(name)))
    }

    /// Set who may use the saved service `name`. A rule that no longer
    /// lets a member in ends what it has open on that service. Saved at
    /// once.
    pub fn set_service_access(
        &self,
        name: &str,
        access: &ServiceAccess,
    ) -> Result<(), ClientError> {
        self.saved_service(name)?;
        let rule = access.to_core()?;
        let before = locked(&self.inner.access, "access settings")?.clone();
        locked(&self.inner.access, "access settings")?.set_service_rule(name, rule)?;
        self.inner.enforce_access(Some(&before));
        self.inner.rt().block_on(self.inner.announce_services());
        Ok(())
    }

    /// The devices (npubs) that keep the name of the saved service `name`
    /// visible to every member (new in 0.12.0): they may use it and run a
    /// version before 0.12.0, which learns of services only from what every
    /// member reads. Empty when only the devices that may use it see it, or
    /// all may.
    pub fn service_name_waits(&self, name: &str) -> Result<Vec<String>, ClientError> {
        self.saved_service(name)?;
        let n = locked(&self.inner.names, "services")?;
        Ok(n.waits
            .get(name)
            .map(|w| w.iter().map(noscat_core::npub).collect())
            .unwrap_or_default())
    }

    /// Add `device` to the chosen devices of the saved service `name`
    /// (`allow`), or take it off; returns the rule now. A service for
    /// nobody becomes one for that device alone; taking a device off one
    /// for nobody changes nothing. Taking one off ends what it has open
    /// there.
    ///
    /// # Errors
    /// No such service, a device that is not a key, or a service for
    /// everyone (set it to chosen devices first: then nobody is chosen).
    pub fn choose_service_device(
        &self,
        name: &str,
        device: &str,
        allow: bool,
    ) -> Result<ServiceAccess, ClientError> {
        let npub = noscat_core::npub(&parse_target(device)?);
        let next = match (self.service_access(name)?, allow) {
            (ServiceAccess::Everyone, _) => {
                return Err(ClientError::Invalid(format!(
                    "{name} is for everyone: limit it to chosen devices first"
                )));
            }
            (ServiceAccess::Nobody, false) => return Ok(ServiceAccess::Nobody),
            (ServiceAccess::Nobody, true) => ServiceAccess::Chosen(vec![npub]),
            (ServiceAccess::Chosen(mut v), true) => {
                if !v.contains(&npub) {
                    v.push(npub);
                }
                ServiceAccess::Chosen(v)
            }
            (ServiceAccess::Chosen(mut v), false) => {
                v.retain(|d| *d != npub);
                ServiceAccess::Chosen(v)
            }
        };
        self.set_service_access(name, &next)?;
        Ok(next)
    }

    fn saved_service(&self, name: &str) -> Result<Service, ClientError> {
        self.services()
            .into_iter()
            .find(|s| s.name == name)
            .ok_or_else(|| ClientError::Invalid(format!("no service called {name}")))
    }

    /// Whether an app is here to answer [`Event::AccessRequest`]. Off (the
    /// default, a headless host), a group set to ask refuses at once.
    pub fn set_access_prompts(&self, on: bool) {
        self.inner.prompts.store(on, Ordering::Relaxed);
        self.inner.rt().block_on(self.inner.refresh_offers());
    }

    /// Answer an asked request. Errors if it is no longer waiting.
    pub fn answer_access(&self, id: u64, answer: AccessAnswer) -> Result<(), ClientError> {
        let pending = self
            .inner
            .asks
            .lock()
            .ok()
            .and_then(|mut a| a.pending.remove(&id))
            .ok_or_else(|| ClientError::Mesh("that request is no longer waiting".into()))?;
        if answer == AccessAnswer::Always {
            self.inner
                .access
                .lock()
                .map_err(|_| ClientError::Mesh("access settings unavailable".into()))?
                .set(Some(&pending.peer), pending.group, Some(AccessRule::Allow))?;
        }
        let _ = pending.answer.send(answer != AccessAnswer::Deny);
        Ok(())
    }

    /// Answer `device`'s waiting `group` requests, if any. Returns whether
    /// one was waiting.
    pub fn answer_waiting(
        &self,
        device: &str,
        group: AccessGroup,
        allow: bool,
    ) -> Result<bool, ClientError> {
        let pk = parse_target(device)?;
        let mut a = locked(&self.inner.asks, "access state")?;
        let waiting: Vec<u64> = a
            .pending
            .iter()
            .filter(|(_, p)| p.peer == pk && p.group == group)
            .map(|(id, _)| *id)
            .collect();
        for id in &waiting {
            if let Some(p) = a.pending.remove(id) {
                let _ = p.answer.send(allow);
            }
        }
        if !allow {
            a.once.remove(&(pk, group));
        }
        Ok(!waiting.is_empty())
    }

    /// Allow `device` one `group` request: the waiting one if there is
    /// one, else its next (until this client stops). For hosts without an
    /// app, e.g. `noscat allow <device> control --once`.
    pub fn allow_once(&self, device: &str, group: AccessGroup) -> Result<(), ClientError> {
        if !self.answer_waiting(device, group, true)? {
            let pk = parse_target(device)?;
            {
                let mut a = self
                    .inner
                    .asks
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                a.once.insert((pk, group));
            }
        }
        Ok(())
    }

    /// Waiting requests, then recent refusals and asked requests, newest
    /// first.
    #[must_use]
    pub fn access_requests(&self) -> Vec<AccessRequest> {
        let Ok(a) = self.inner.asks.lock() else {
            return Vec::new();
        };
        let mut out: Vec<AccessRequest> = a
            .pending
            .iter()
            .map(|(id, p)| AccessRequest {
                id: *id,
                peer: noscat_core::npub(&p.peer),
                group: p.group,
                age_secs: p.at.elapsed().as_secs(),
                outcome: AccessOutcome::Waiting,
            })
            .collect();
        out.sort_by_key(|r| r.age_secs);
        out.extend(a.recent.iter().rev().map(|r| AccessRequest {
            id: r.id,
            peer: noscat_core::npub(&r.peer),
            group: r.group,
            age_secs: r.at.elapsed().as_secs(),
            outcome: r.outcome,
        }));
        out
    }

    // ---- terminal --------------------------------------------------------

    /// Open a terminal on a member (`cols` x `rows`, the viewer's `TERM`).
    /// Blocks until its shell started; while the member asks its user,
    /// [`Event::TerminalWaiting`] fires and this keeps waiting (up to
    /// [`ACCESS_ASK_TIMEOUT`] on the member's side). The stream then
    /// carries [`TermFrame`]s: write `Input` and `Resize`, read `Output`
    /// until `Exit`. Refusals are `ClientError::Stream` ("not permitted",
    /// or "does not offer this").
    pub fn open_terminal(
        &self,
        target: &str,
        cols: u16,
        rows: u16,
        term: &str,
    ) -> Result<MeshStream, ClientError> {
        let pk = parse_target(target)?;
        let inner = self.inner.clone();
        let term = term.to_string();
        self.inner.rt().block_on(async move {
            let c = inner.conn(pk).await?;
            let peer = noscat_core::npub(&pk);
            let (send, recv) = apps::open_terminal(&c, cols, rows, &term, || {
                inner.emit(Event::TerminalWaiting { peer: peer.clone() });
            })
            .await?;
            Ok(MeshStream { send, recv })
        })
    }

    /// Open a terminal on a member for an app: like
    /// [`Client::open_terminal`] (blocks until started, with
    /// [`Event::TerminalWaiting`] while asked), but the client runs the
    /// stream: write through the handle, read the events.
    pub fn start_terminal(
        &self,
        target: &str,
        cols: u16,
        rows: u16,
        term: &str,
    ) -> Result<TerminalHandle, ClientError> {
        let stream = self.open_terminal(target, cols, rows, term)?;
        let pk = parse_target(target)?;
        let id = self.inner.next_viewer_id.fetch_add(1, Ordering::Relaxed);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<TermFrame>();
        let inner = self.inner.clone();
        self.inner.rt().spawn(async move {
            let MeshStream { mut send, mut recv } = stream;
            let writer = async move {
                while let Some(f) = rx.recv().await {
                    if matches!(f, TermFrame::Exit(_)) || send.write_all(&f.encode()).await.is_err()
                    {
                        break;
                    }
                }
                // Closed or dropped: finishing our side ends the session.
                let _ = send.finish();
                std::future::pending::<()>().await;
            };
            let reader = async {
                loop {
                    match TermFrame::read(&mut recv).await {
                        Ok(Some(TermFrame::Output(data))) => {
                            inner.emit(Event::TerminalOutput { session: id, data });
                        }
                        Ok(Some(TermFrame::Exit(code))) => return (Some(code), None),
                        Ok(Some(_)) => {}
                        Ok(None) => {
                            return (
                                None,
                                Some("the session ended without an exit status".to_string()),
                            );
                        }
                        Err(e) => return (None, Some(e.to_string())),
                    }
                }
            };
            let (code, error) = tokio::select! {
                end = reader => end,
                () = writer => unreachable!(),
            };
            inner.emit(Event::TerminalExited {
                session: id,
                code,
                error,
            });
        });
        Ok(TerminalHandle {
            id,
            peer: noscat_core::npub(&pk),
            tx,
        })
    }

    /// Terminal sessions members have open on this device.
    #[must_use]
    pub fn terminal_sessions(&self) -> Vec<TerminalSession> {
        let Ok(m) = self.inner.terminals.lock() else {
            return Vec::new();
        };
        let mut v: Vec<TerminalSession> = m
            .iter()
            .map(|(id, e)| TerminalSession {
                id: *id,
                peer: noscat_core::npub(&e.peer),
                secs: e.started.elapsed().as_secs(),
            })
            .collect();
        v.sort_by_key(|t| t.id);
        v
    }

    /// End a session open on this device (its shell is killed). Whether it
    /// was open.
    pub fn end_terminal(&self, id: u64) -> bool {
        self.inner
            .terminals
            .lock()
            .ok()
            .and_then(|mut m| m.get_mut(&id).and_then(|e| e.end.take()))
            .is_some_and(|tx| tx.send(()).is_ok())
    }

    // ---- receiving -------------------------------------------------------

    fn local_addr(&self) -> SocketAddr {
        self.inner
            .rt()
            .block_on(self.inner.device.dataplane().local_addrs())
            .ok()
            .and_then(|a| a.first().copied())
            .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 0)))
    }

    /// Receive files into `out_dir`, and bridge members' other streams to
    /// `bridge_to` when set. Returns the data plane's UDP address.
    pub fn up(
        &self,
        out_dir: PathBuf,
        bridge_to: Option<SocketAddr>,
    ) -> Result<SocketAddr, ClientError> {
        std::fs::create_dir_all(&out_dir)?;
        {
            let mut s = self
                .inner
                .serving
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            s.inbox = Some(out_dir);
            s.bridge = bridge_to;
        }
        self.inner.start_probing();
        self.inner.rt().block_on(self.inner.ensure_proxy());
        let addr = self.local_addr();
        self.inner.emit(Event::Listening {
            npub: self.inner.npub.clone(),
            addr,
        });
        Ok(addr)
    }

    /// Accept files into `out_dir` (without changing the bridge).
    pub fn receive_file(&self, out_dir: PathBuf) {
        let mut s = self
            .inner
            .serving
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        s.inbox = Some(out_dir);
    }

    /// Bridge every member stream to the TCP service at `to`.
    pub fn expose(&self, to: SocketAddr) -> Result<SocketAddr, ClientError> {
        {
            let mut s = self
                .inner
                .serving
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            s.bridge = Some(to);
        }
        self.inner.start_probing();
        self.inner.rt().block_on(self.inner.ensure_proxy());
        let addr = self.local_addr();
        self.inner.emit(Event::Listening {
            npub: self.inner.npub.clone(),
            addr,
        });
        Ok(addr)
    }

    /// A quick expose: let members reach `127.0.0.1:port` on this device
    /// by number ([`Client::forward_port`]) while this client runs; `false`
    /// withdraws it. Since 0.8.0 it is announced as a web service named by
    /// the number (members' browsers open it at
    /// `http://<port>.<device>.localhost:7080`). Not saved: see
    /// [`Client::add_service`].
    pub fn serve_port(&self, port: u16, enabled: bool) {
        {
            let mut s = self
                .inner
                .serving
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if enabled {
                s.ports.insert(port);
            } else {
                s.ports.remove(&port);
            }
        }
        self.inner.rt().block_on(self.inner.announce_services());
    }

    /// The quick exposes running ([`Client::serve_port`]), by port.
    #[must_use]
    pub fn served_ports(&self) -> Vec<u16> {
        let mut v: Vec<u16> = self
            .inner
            .serving
            .lock()
            .map(|s| s.ports.iter().copied().collect())
            .unwrap_or_default();
        v.sort_unstable();
        v
    }

    /// Services this computer could share (0.10.0): the TCP ports it
    /// listens on, on loopback or every address, named by program or
    /// well-known port, without those already shared, Noscat's own, the
    /// Docker and Caddy admin APIs and debugging ports. `all` adds system
    /// services (ports below 1024, system accounts' such as root's, known
    /// daemons). Nothing is sent anywhere and no port is probed; keep the
    /// list out of logs. Blocking (it reads the system's socket tables);
    /// empty on a phone.
    #[must_use]
    pub fn suggest_services(&self, all: bool) -> Vec<Suggestion> {
        let saved = self.services();
        let mut skip: Vec<u16> = saved
            .iter()
            .filter(|s| s.host.is_none())
            .map(|s| s.port)
            .collect();
        skip.extend(self.served_ports());
        skip.extend(self.proxy_port());
        let taken: Vec<String> = saved.into_iter().map(|s| s.name).collect();
        suggest::local(&skip, &taken, all)
    }

    /// Services devices on this computer's network announce (DNS-SD:
    /// web pages, printers, SSH, file shares, screens), gathered for
    /// `wait`, each at a private address, without those already shared,
    /// ready to offer as LAN services (0.10.0). Only when the user asks:
    /// it sends mDNS queries. Blocking for `wait`; empty on a phone.
    #[must_use]
    pub fn suggest_network_services(&self, wait: Duration) -> Vec<Suggestion> {
        let saved = self.services();
        let skip: Vec<(std::net::IpAddr, u16)> = saved
            .iter()
            .filter_map(|s| s.host.map(|h| (h, s.port)))
            .collect();
        let taken: Vec<String> = saved.into_iter().map(|s| s.name).collect();
        suggest::network(wait, &skip, &taken)
    }

    /// This device's saved services, in the order added.
    #[must_use]
    pub fn services(&self) -> Vec<Service> {
        self.inner
            .services
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    /// Save a service and announce it: members may then connect to
    /// `127.0.0.1:<port>` here, as the services access group allows, and
    /// see it by name. Adding a name again replaces it.
    ///
    /// # Errors
    /// A bad name ([`noscat_core::services::check_name`]), port 0, another
    /// service already on that port, more than
    /// [`noscat_core::services::MAX_SERVICES`], or the file not written.
    pub fn add_service(&self, service: Service) -> Result<(), ClientError> {
        self.add_service_with(service, None)
    }

    /// [`Client::add_service`], with who may use it. `None` keeps a saved
    /// service's rule, and gives a new one none (everyone). The rule is
    /// in place before the service is announced, so it is never open
    /// wider than asked.
    ///
    /// # Errors
    /// As [`Client::add_service`], or a bad device in the rule.
    pub fn add_service_with(
        &self,
        service: Service,
        access: Option<&ServiceAccess>,
    ) -> Result<(), ClientError> {
        noscat_core::services::check_name(&service.name).map_err(ClientError::Invalid)?;
        let rule = access.map(ServiceAccess::to_core).transpose()?;
        let old = self.services().into_iter().find(|s| s.name == service.name);
        let existed = old.is_some();
        // A service that now leads somewhere else ends what was open on
        // the old target.
        let moved = old
            .as_ref()
            .is_some_and(|o| o.port != service.port || o.host != service.host);
        let was_lan = old.as_ref().is_some_and(|o| o.host.is_some());
        let name = service.name.clone();
        if service.port == 0 {
            return Err(ClientError::Invalid("port 0 cannot be a service".into()));
        }
        if let Some(ip) = service.host {
            noscat_core::services::check_lan_host(ip).map_err(ClientError::Invalid)?;
        }
        let lan = service.host.is_some();
        let before = locked(&self.inner.access, "access settings")?.clone();
        {
            let mut v = locked(&self.inner.services, "services")?;
            if let Some(other) = v.iter().find(|s| {
                s.port == service.port && s.host == service.host && s.name != service.name
            }) {
                let what = match service.host {
                    Some(ip) => format!("{}", SocketAddr::new(ip, service.port)),
                    None => format!("port {}", service.port),
                };
                return Err(ClientError::Invalid(format!(
                    "{what} is already the service {}",
                    other.name
                )));
            }
            let mut next = v.clone();
            match next.iter_mut().find(|s| s.name == service.name) {
                Some(s) => *s = service,
                None => next.push(service),
            }
            if next.len() > noscat_core::services::MAX_SERVICES {
                return Err(ClientError::Invalid(format!(
                    "at most {} services",
                    noscat_core::services::MAX_SERVICES
                )));
            }
            {
                let mut a = locked(&self.inner.access, "access settings")?;
                match &rule {
                    Some(r) => a.set_service_rule(&name, r.clone())?,
                    // A LAN service is for nobody until devices are
                    // chosen: it reaches past this device. That holds for
                    // a service on this device turned into one too, which
                    // must not keep a rule meant for a local port.
                    None if lan && !was_lan => {
                        a.set_service_rule(
                            &name,
                            noscat_core::access::ServiceRule::Chosen {
                                devices: std::collections::BTreeSet::default(),
                            },
                        )?;
                    }
                    // A new service never inherits a rule left by an old one.
                    None if !existed => a.forget_service(&name)?,
                    None => {}
                }
            }
            noscat_core::services::save(&self.inner.dir, &next)?;
            *v = next;
        }
        if moved {
            self.inner.end_service(&name);
        }
        self.inner.enforce_access(Some(&before));
        self.inner.rt().block_on(self.inner.announce_services());
        Ok(())
    }

    /// Remove a saved service; `false` when there was none by that name.
    ///
    /// # Errors
    /// When the file cannot be written.
    pub fn remove_service(&self, name: &str) -> Result<bool, ClientError> {
        let removed = {
            let mut v = locked(&self.inner.services, "services")?;
            let mut next = v.clone();
            next.retain(|s| s.name != name);
            if next.len() == v.len() {
                false
            } else {
                noscat_core::services::save(&self.inner.dir, &next)?;
                *v = next;
                // A later service by this name starts without its rule.
                if let Ok(mut a) = self.inner.access.lock()
                    && let Err(e) = a.forget_service(name)
                {
                    tracing::warn!("dropping the rule of removed service {name}: {e}");
                }
                true
            }
        };
        if removed {
            // Its rule is gone, so it would read as everyone: end what
            // members hold open on it by name instead.
            self.inner.end_service(name);
            self.inner.rt().block_on(self.inner.announce_services());
        }
        Ok(removed)
    }

    /// Every member's services (this device's included), members in roster
    /// order, with the URL that works on this device.
    /// [`Event::ServicesChanged`] says when to ask again.
    #[must_use]
    pub fn mesh_services(&self) -> Vec<MeshService> {
        self.inner.rt().block_on(self.inner.mesh_services())
    }

    /// Names served by backup hosts (0.10.0), in the order saved: each
    /// `<name>.shared.localhost` on the proxy, served by the first of its
    /// members' web services that answers. Kept on this device only.
    #[must_use]
    pub fn shared_services(&self) -> Vec<SharedService> {
        self.inner
            .shared
            .lock()
            .map(|s| s.list())
            .unwrap_or_default()
    }

    /// Save a shared name, replacing one by that name (0.10.0). Its hosts
    /// are tried in order from the next connection on. `Invalid` with a
    /// message for people: a name that is not a service name, no host,
    /// more than 8 hosts, a key that is not a member's, a host twice, or
    /// more than 32 names. Whether each host offers that service is seen
    /// when it is used: one that does not is passed over.
    pub fn set_shared_service(&self, service: SharedService) -> Result<(), ClientError> {
        let mut s = locked(&self.inner.shared, "shared services")?;
        s.set(service).map_err(ClientError::Invalid)
    }

    /// Forget a shared name; `false` when there was none.
    pub fn remove_shared_service(&self, name: &str) -> Result<bool, ClientError> {
        let mut s = locked(&self.inner.shared, "shared services")?;
        s.remove(name).map_err(ClientError::Invalid)
    }

    /// A shared name's URL, `http://<name>.shared.localhost:<proxy port>`,
    /// while the proxy runs and the name is saved.
    #[must_use]
    pub fn shared_url(&self, name: &str) -> Option<String> {
        let saved = self
            .inner
            .shared
            .lock()
            .is_ok_and(|s| s.get(name).is_some());
        let port = self.proxy_port()?;
        saved.then(|| format!("http://{name}.{}.localhost:{port}", shared::SHARED_LABEL))
    }

    /// The host a shared name is with now: the one that answered last,
    /// `None` until one has since it was saved or the client started.
    #[must_use]
    pub fn shared_host(&self, name: &str) -> Option<SharedHost> {
        self.inner.shared.lock().ok()?.current(name)
    }

    /// The services proxy's port, once [`Client::up`] or
    /// [`Client::expose`] started it.
    #[must_use]
    pub fn proxy_port(&self) -> Option<u16> {
        self.inner
            .rt()
            .block_on(async { self.inner.proxy.lock().await.as_ref().map(|p| p.port()) })
    }

    // ---- sending ---------------------------------------------------------

    /// A byte stream to the member's default service.
    pub fn connect(&self, target: &str) -> Result<MeshStream, ClientError> {
        let (_, send, recv) = self
            .inner
            .rt()
            .block_on(self.inner.open_forward(target, 0))?;
        Ok(MeshStream { send, recv })
    }

    /// Netcat mode, dial side: bridge this process's stdio to the member.
    /// Blocks until the stream closes.
    pub fn pipe_stdio(&self, target: &str) -> Result<(), ClientError> {
        let inner = self.inner.clone();
        inner.rt().block_on(async {
            let (peer, s, r) = inner.open_forward(target, 0).await?;
            let res = bridge_stdio(s, r).await;
            if let Err(e) = &res {
                inner.emit(Event::Stopped {
                    what: "stdio",
                    error: Some(format!("{peer}: {e}")),
                });
            }
            res
        })?;
        Ok(())
    }

    /// Netcat mode, serve side: bridge the first member stream (default
    /// service) to stdio. Blocks until it closes.
    pub fn serve_stdio(&self) -> Result<(), ClientError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        {
            let mut s = self
                .inner
                .serving
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            s.stdio = Some(tx);
        }
        self.inner.emit(Event::Listening {
            npub: self.inner.npub.clone(),
            addr: self.local_addr(),
        });
        self.inner.rt().block_on(async {
            let (_peer, s, r) = rx
                .await
                .map_err(|_| ClientError::Stream("stopped".into()))?;
            bridge_stdio(s, r).await
        })?;
        Ok(())
    }

    /// Send a chat message; delivery arrives as `ChatDelivered` or
    /// `ChatFailed`.
    pub fn send_chat(&self, target: &str, text: &str) {
        let inner = self.inner.clone();
        self.inner.rt().spawn(inner.send_text(
            target.to_string(),
            TextKind::Chat,
            text.to_string(),
        ));
    }

    /// Share text for the member's clipboard; same delivery events as chat.
    pub fn send_clipboard(&self, target: &str, text: &str) {
        let inner = self.inner.clone();
        self.inner.rt().spawn(inner.send_text(
            target.to_string(),
            TextKind::Clipboard,
            text.to_string(),
        ));
    }

    /// Send a file. Returns the transfer id; `TransferStarted`, progress
    /// and the outcome arrive as events carrying it.
    pub fn send_file(&self, path: PathBuf, target: &str) -> u64 {
        let inner = self.inner.clone();
        let target = target.to_string();
        let key = (target.clone(), path.clone());
        let id = self.inner.next_transfer_id.fetch_add(1, Ordering::Relaxed);
        // Held across the spawn: the task's own cleanup (it may fail at
        // once) waits for its entry to exist, so none is left behind.
        let mut sends = self
            .inner
            .sends
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let task = self.inner.rt().spawn({
            let inner = inner.clone();
            let key = key.clone();
            async move {
                let res = async {
                    let pk = parse_target(&target)?;
                    let peer = noscat_core::npub(&pk);
                    let size = tokio::fs::metadata(&path).await?.len();
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    inner.emit(Event::TransferStarted {
                        id,
                        peer: peer.clone(),
                        name,
                        size,
                        incoming: false,
                        path: Some(path.clone()),
                    });
                    let c = inner.conn(pk).await?;
                    let mut last_pct = u64::MAX;
                    apps::send_file(&c, &path, &inner.give_way, |sent, total| {
                        let pct = (sent * 100).checked_div(total).unwrap_or(100);
                        if pct != last_pct {
                            last_pct = pct;
                            inner.emit(Event::TransferProgress {
                                id,
                                peer: peer.clone(),
                                path: path.clone(),
                                sent,
                                total,
                            });
                        }
                    })
                    .await?;
                    Ok::<_, ClientError>(peer)
                }
                .await;
                match res {
                    Ok(peer) => inner.emit(Event::TransferDone {
                        id,
                        peer,
                        path: path.clone(),
                    }),
                    Err(e) => inner.emit(Event::TransferFailed {
                        id,
                        peer: target.clone(),
                        path: Some(path.clone()),
                        error: e.to_string(),
                    }),
                }
                // Only this send's entry: others of the same path to the
                // same member may still run.
                {
                    let mut m = inner
                        .sends
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(v) = m.get_mut(&key) {
                        v.retain(|(i, _)| *i != id);
                        if v.is_empty() {
                            m.remove(&key);
                        }
                    }
                }
            }
        });
        sends
            .entry(key)
            .or_default()
            .push((id, task.abort_handle()));
        id
    }

    /// Cancel sends of `path` to `target`; the receiver keeps its partial
    /// for a later resume. Returns whether any send was running.
    pub fn cancel_transfer(&self, target: &str, path: &Path) -> bool {
        let handles = self
            .inner
            .sends
            .lock()
            .ok()
            .and_then(|mut m| m.remove(&(target.to_string(), path.to_path_buf())))
            .unwrap_or_default();
        let any = !handles.is_empty();
        for (id, h) in handles {
            h.abort();
            self.inner.emit(Event::TransferCancelled {
                id,
                peer: target.to_string(),
                path: path.to_path_buf(),
            });
        }
        any
    }

    /// Listen on `local` and carry each TCP connection to the member's
    /// default service. Returns the forward id.
    pub fn forward(&self, target: &str, local: SocketAddr) -> u64 {
        self.forward_port(target, local, 0)
    }

    /// Like [`Client::forward`], to a port the member serves
    /// ([`Client::serve_port`]).
    pub fn forward_port(&self, target: &str, local: SocketAddr, remote_port: u16) -> u64 {
        self.forward_to(target, local, remote_port, None)
    }

    /// Like [`Client::forward`], to one of the member's services
    /// ([`Client::mesh_services`]): opened by name, so its LAN services
    /// work too, and by port with a member too old to open by name.
    pub fn forward_service(&self, target: &str, local: SocketAddr, service: &Service) -> u64 {
        self.forward_to(target, local, service.port, Some(service.clone()))
    }

    fn forward_to(
        &self,
        target: &str,
        local: SocketAddr,
        remote_port: u16,
        service: Option<Service>,
    ) -> u64 {
        let id = self.inner.next_forward_id.fetch_add(1, Ordering::Relaxed);
        let cancel = Arc::new(tokio::sync::Notify::new());
        {
            let mut m = self
                .inner
                .forwards
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            m.insert(
                id,
                ForwardEntry {
                    info: ForwardInfo {
                        id,
                        target: target.to_string(),
                        local,
                        remote_port,
                        service: service.as_ref().map(|s| s.name.clone()),
                    },
                    cancel: cancel.clone(),
                },
            );
        }
        let inner = self.inner.clone();
        let target = target.to_string();
        self.inner.rt().spawn(async move {
            let error = async {
                let listener = tokio::net::TcpListener::bind(local).await?;
                // The bridged connections end with the forward: dropping
                // the set (cancel, a listener error) aborts them.
                let mut conns = tokio::task::JoinSet::new();
                loop {
                    let (tcp, _) = tokio::select! {
                        a = listener.accept() => a?,
                        () = cancel.notified() => return Ok::<(), io::Error>(()),
                        Some(_) = conns.join_next(), if !conns.is_empty() => continue,
                    };
                    let inner = inner.clone();
                    let target = target.clone();
                    let service = service.clone();
                    conns.spawn(async move {
                        let opened = match &service {
                            Some(svc) => inner.open_service(&target, svc).await,
                            None => inner.open_forward(&target, remote_port).await,
                        };
                        match opened {
                            Ok((_, s, r)) => {
                                let _ = apps::bridge(tcp, s, r).await;
                            }
                            Err(e) => tracing::debug!(%target, "forward connection failed: {e}"),
                        }
                    });
                }
            }
            .await
            .err()
            .map(|e| e.to_string());
            {
                let mut m = inner
                    .forwards
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                m.remove(&id);
            }
            inner.emit(Event::ForwardStopped { id, error });
        });
        id
    }

    /// Running forwards.
    #[must_use]
    pub fn list_forwards(&self) -> Vec<ForwardInfo> {
        let mut v: Vec<ForwardInfo> = self
            .inner
            .forwards
            .lock()
            .map(|m| m.values().map(|e| e.info.clone()).collect())
            .unwrap_or_default();
        v.sort_by_key(|f| f.id);
        v
    }

    /// Stop a forward and the connections running through it;
    /// `ForwardStopped` confirms it.
    pub fn cancel_forward(&self, id: u64) -> bool {
        let entry = self
            .inner
            .forwards
            .lock()
            .ok()
            .and_then(|m| m.get(&id).map(|e| e.cancel.clone()));
        match entry {
            Some(c) => {
                c.notify_one();
                true
            }
            None => false,
        }
    }
}

async fn bridge_stdio(mut s: SendStream, mut r: RecvStream) -> Result<(), ClientError> {
    let up = async {
        let mut stdin = tokio::io::stdin();
        let res = tokio::io::copy(&mut stdin, &mut s).await;
        let _ = s.finish();
        res
    };
    let down = async {
        let mut stdout = tokio::io::stdout();
        let res = tokio::io::copy(&mut r, &mut stdout).await;
        let _ = tokio::io::AsyncWriteExt::flush(&mut stdout).await;
        res
    };
    let (a, b) = tokio::join!(up, down);
    b?;
    a?;
    Ok(())
}

/// The order every UI shows members in: this device first, then by name
/// (case-insensitive), then devices with no name yet, each group by npub
/// for a stable order. Presence never reorders the list.
/// Roster order: this device, then named members by name, then the
/// unnamed; ties by npub. [`Client::members`] and the proxy's directory
/// (so `mesh_services`) both sort by it.
pub(crate) fn roster_key(
    this_device: bool,
    name: Option<&str>,
    npub: &str,
) -> (bool, bool, Option<String>, String) {
    let name = name
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_lowercase);
    (!this_device, name.is_none(), name, npub.to_string())
}

fn sort_members(members: &mut [Member]) {
    members.sort_by_cached_key(|m| roster_key(m.this_device, m.name.as_deref(), &m.npub));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(npub: &str, name: Option<&str>, this_device: bool, online: bool) -> Member {
        Member {
            npub: npub.into(),
            name: name.map(str::to_string),
            admin: true,
            this_device,
            online,
            last_seen_secs: None,
            reachable: false,
            reached: false,
            control: false,
            screen: screen::ScreenOffer::None,
            connected: online,
            state: MemberState::Active,
            services: Vec::new(),
        }
    }

    #[test]
    fn utc_now_is_a_plausible_timestamp() {
        let t = super::utc_now();
        assert_eq!(t.len(), 20, "{t}");
        assert!(
            t.starts_with("20") && t.ends_with('Z') && &t[10..11] == "T",
            "{t}"
        );
    }

    #[test]
    fn members_sort_self_first_then_names_then_unnamed() {
        let mut v = vec![
            m("npub1d", None, false, true),
            m("npub1c", Some("vps"), false, false),
            m("npub1b", Some("Motherbox"), false, true),
            m("npub1a", None, false, false),
            m("npub1z", Some("zed"), true, true),
            m("npub1e", Some("alpha"), false, false),
        ];
        sort_members(&mut v);
        let order: Vec<&str> = v.iter().map(|m| m.npub.as_str()).collect();
        assert_eq!(
            order,
            ["npub1z", "npub1e", "npub1b", "npub1c", "npub1a", "npub1d"]
        );
    }
}
