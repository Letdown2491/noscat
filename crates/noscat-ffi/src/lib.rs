//! UniFFI bindings over `noscat-client` for mobile apps.
//!
//! The protocol lives in Rust. Kotlin (and later Swift) sees identities,
//! plain commands and an event callback, never MLS, FIPS or Nostr details.
//!
//! A device directory holds one device (`identity.nsec`, mesh state). At
//! most one device runs per directory: the `mesh_*` functions use the
//! app's running [`NoscatClient`] for that directory when there is one,
//! and otherwise run the device just for the call.

// UniFFI hands every argument over by value.
#![allow(clippy::needless_pass_by_value)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

uniffi::setup_scaffolding!();

/// The one FFI error: every fallible call surfaces its message here.
#[derive(Debug, thiserror::Error, uniffi::Error)]
#[uniffi(flat_error)]
pub enum NoscatError {
    #[error("{0}")]
    Failed(String),
}

impl NoscatError {
    fn fail<E: ToString>(e: E) -> Self {
        NoscatError::Failed(e.to_string())
    }
}

/// A noscat identity: the npub is the device's address, the secret hex
/// its credential (keep it in the platform keystore).
#[derive(uniffi::Record)]
pub struct Identity {
    pub npub: String,
    pub secret_hex: String,
}

/// Client configuration.
#[derive(uniffi::Record)]
pub struct ClientConfig {
    /// The identity secret (hex or nsec). None = the device dir's
    /// `identity.nsec` (created if missing, sealed under a storage key), or
    /// an ephemeral one without a device dir.
    pub identity_secret: Option<String>,
    /// Relay URLs; None uses the defaults.
    pub relays: Option<Vec<String>>,
    /// The device directory (mesh state). None = no mesh, state in a
    /// temporary directory.
    pub mesh_dir: Option<String>,
    /// Name other members see. None = the hostname.
    pub device_name: Option<String>,
    /// UDP port of the data plane. None = any free port.
    pub listen_port: Option<u16>,
}

/// A member of the mesh, as the device list shows it.
#[derive(uniffi::Record, Clone)]
pub struct MeshMember {
    /// bech32 npub: the target for sends and forwards.
    pub npub: String,
    /// Name from the member's latest advert; None = show a generic label.
    pub name: Option<String>,
    /// Seconds since its last advert; None = not seen since this device
    /// started.
    pub last_seen_secs: Option<u64>,
    /// Its advert is fresh (seen within 10 minutes).
    pub online: bool,
    /// May add and remove members (every noscat device is an admin).
    pub admin: bool,
    /// This device.
    pub this_device: bool,
    /// Reachable from the internet, per its latest advert. Every mesh
    /// needs one such member for devices on different networks to meet.
    pub reachable: bool,
    /// It is reachable, and a member on another network got through to it.
    /// Until then show a reachable device as not confirmed yet (new in
    /// 0.11.0).
    pub reached: bool,
    /// It offers a terminal: show the Terminal action for it.
    pub control: bool,
    /// Whether it shares its screen, and takes input (new in 0.12.0).
    pub screen: ScreenOffer,
    /// Data can flow to it right now (a direct link or a live, possibly
    /// relayed, connection). `online` only means its advert arrived.
    pub connected: bool,
    /// Whether it has shown up since it was added.
    pub state: MemberState,
    /// The services its latest advert names (this device: its own). URLs
    /// come with `mesh_services` (new in 0.8.0).
    pub services: Vec<Service>,
}

/// What a member offers of its screen (new in 0.12.0).
#[derive(uniffi::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScreenOffer {
    None,
    View,
    /// It takes input too.
    Control,
}

impl From<noscat_client::screen::ScreenOffer> for ScreenOffer {
    fn from(o: noscat_client::screen::ScreenOffer) -> Self {
        match o {
            noscat_client::screen::ScreenOffer::None => Self::None,
            noscat_client::screen::ScreenOffer::View => Self::View,
            noscat_client::screen::ScreenOffer::Control => Self::Control,
        }
    }
}

/// How a service is used (new in 0.8.0).
#[derive(uniffi::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceKind {
    /// HTTP: open it in a browser.
    Web,
    /// Anything else (SSH, a database): forward a local port to it.
    Tcp,
}

/// A member's web service that serves a shared name (new in 0.10.0).
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct SharedHost {
    pub npub: String,
    pub service: String,
}

/// A name served by backup hosts: `http://<name>.shared.localhost:<proxy
/// port>` opens the first of `hosts` that answers (new in 0.10.0).
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct SharedService {
    pub name: String,
    /// In order of preference.
    pub hosts: Vec<SharedHost>,
}

impl From<ServiceKind> for noscat_client::ServiceKind {
    fn from(k: ServiceKind) -> Self {
        match k {
            ServiceKind::Web => Self::Web,
            ServiceKind::Tcp => Self::Tcp,
        }
    }
}

impl From<noscat_client::ServiceKind> for ServiceKind {
    fn from(k: noscat_client::ServiceKind) -> Self {
        match k {
            noscat_client::ServiceKind::Web => Self::Web,
            noscat_client::ServiceKind::Tcp => Self::Tcp,
        }
    }
}

impl From<SharedHost> for noscat_client::SharedHost {
    fn from(h: SharedHost) -> Self {
        Self {
            npub: h.npub,
            service: h.service,
        }
    }
}

impl From<noscat_client::SharedHost> for SharedHost {
    fn from(h: noscat_client::SharedHost) -> Self {
        Self {
            npub: h.npub,
            service: h.service,
        }
    }
}

impl From<noscat_client::SharedService> for SharedService {
    fn from(s: noscat_client::SharedService) -> Self {
        Self {
            name: s.name,
            hosts: s.hosts.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<SharedService> for noscat_client::SharedService {
    fn from(s: SharedService) -> Self {
        Self {
            name: s.name,
            hosts: s.hosts.into_iter().map(Into::into).collect(),
        }
    }
}

/// A named service: a port on the member's own loopback (new in 0.8.0),
/// or one address and port on its LAN (new in 0.10.0).
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct Service {
    pub name: String,
    /// Its port; 0 in another member's LAN service, which is opened by
    /// name only (`forward_service`).
    pub port: u16,
    pub kind: ServiceKind,
    /// The LAN device's address ("192.168.1.50") for this device's own
    /// LAN services; None for a service on the device itself, and always
    /// None in other members' services (new in 0.10.0).
    pub host: Option<String>,
}

impl Service {
    fn into_client(self) -> Result<noscat_client::Service, NoscatError> {
        let kind = self.kind.into();
        let host = match self
            .host
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
        {
            Some(h) => Some(
                h.parse()
                    .map_err(|_| NoscatError::fail(format!("{h} is not an IP address")))?,
            ),
            None => None,
        };
        Ok(noscat_client::Service {
            name: self.name,
            port: self.port,
            kind,
            host,
        })
    }
}

/// A member's service as this device reaches it (new in 0.8.0).
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct MeshService {
    pub npub: String,
    pub member_name: Option<String>,
    pub this_device: bool,
    /// Its member's advert is fresh; an offline member's services stay
    /// listed (show them as offline).
    pub online: bool,
    pub service: Service,
    /// Where a browser on this device opens it; None for a TCP service
    /// (use `forward_port`) and while the proxy is not running.
    pub url: Option<String>,
}

fn service(s: noscat_client::Service) -> Service {
    Service {
        name: s.name,
        port: s.port,
        kind: s.kind.into(),
        host: s.host.map(|h| h.to_string()),
    }
}

/// Whether a member has shown up since it was added.
#[derive(uniffi::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberState {
    /// It has sent something, or was a member before this device joined.
    Active,
    /// Added recently and not heard from yet: its invitation may still be
    /// on its way. Show it as "joining".
    Pending,
    /// Not heard from a week after it was added: it most likely never got
    /// its invitation. Offer to join again from that device, which readmits it.
    NeverJoined,
}

impl From<noscat_client::MemberState> for MemberState {
    fn from(s: noscat_client::MemberState) -> Self {
        match s {
            noscat_client::MemberState::Active => Self::Active,
            noscat_client::MemberState::Pending => Self::Pending,
            noscat_client::MemberState::NeverJoined => Self::NeverJoined,
        }
    }
}

/// How a mesh's devices find each other (new in 0.11.0).
#[derive(uniffi::Record, Clone, Debug)]
pub struct RelayStatus {
    /// The mesh's devices are its relays: show "Built in".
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

fn member(m: noscat_client::Member) -> MeshMember {
    MeshMember {
        npub: m.npub,
        name: m.name,
        last_seen_secs: m.last_seen_secs,
        online: m.online,
        admin: m.admin,
        this_device: m.this_device,
        reachable: m.reachable,
        reached: m.reached,
        control: m.control,
        screen: m.screen.into(),
        connected: m.connected,
        state: m.state.into(),
        services: m.services.into_iter().map(service).collect(),
    }
}

/// An access group: what an incoming request asks to do.
#[derive(uniffi::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessGroup {
    /// Files, chat, clipboard.
    Send,
    /// Forwards.
    Services,
    /// Terminal.
    Control,
    /// Seeing the screen (new in 0.12.0).
    Screen,
    /// Acting on the screen it sees (new in 0.12.0).
    ScreenControl,
}

impl From<noscat_client::AccessGroup> for AccessGroup {
    fn from(g: noscat_client::AccessGroup) -> Self {
        match g {
            noscat_client::AccessGroup::Send => Self::Send,
            noscat_client::AccessGroup::Services => Self::Services,
            noscat_client::AccessGroup::Control => Self::Control,
            noscat_client::AccessGroup::Screen => Self::Screen,
            noscat_client::AccessGroup::ScreenControl => Self::ScreenControl,
        }
    }
}

impl From<AccessGroup> for noscat_client::AccessGroup {
    fn from(g: AccessGroup) -> Self {
        match g {
            AccessGroup::Send => Self::Send,
            AccessGroup::Services => Self::Services,
            AccessGroup::Control => Self::Control,
            AccessGroup::Screen => Self::Screen,
            AccessGroup::ScreenControl => Self::ScreenControl,
        }
    }
}

/// What the rules refused one member, counted (new in 0.10.0).
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct AccessRefusal {
    pub peer: String,
    pub group: AccessGroup,
    pub service: Option<String>,
    pub count: u32,
    pub last_secs_ago: u64,
}

/// A forward or incoming file a member has open here (new in 0.10.0).
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct OpenStream {
    pub id: u64,
    pub peer: String,
    pub group: AccessGroup,
    pub service: Option<String>,
    pub secs: u64,
}

/// Who may use one saved service, among the members the services group
/// allows (new in 0.10.0).
#[derive(uniffi::Enum, Clone, Debug, PartialEq, Eq)]
pub enum ServiceAccess {
    /// Every member: a service's rule until one is set.
    Everyone,
    /// These members (npubs) and no other.
    Chosen {
        devices: Vec<String>,
    },
    Nobody,
}

impl From<noscat_client::ServiceAccess> for ServiceAccess {
    fn from(a: noscat_client::ServiceAccess) -> Self {
        match a {
            noscat_client::ServiceAccess::Everyone => Self::Everyone,
            noscat_client::ServiceAccess::Chosen(devices) => Self::Chosen { devices },
            noscat_client::ServiceAccess::Nobody => Self::Nobody,
        }
    }
}

impl From<ServiceAccess> for noscat_client::ServiceAccess {
    fn from(a: ServiceAccess) -> Self {
        match a {
            ServiceAccess::Everyone => Self::Everyone,
            ServiceAccess::Chosen { devices } => Self::Chosen(devices),
            ServiceAccess::Nobody => Self::Nobody,
        }
    }
}

/// A member's rule for one group. `Ask` is not for Send and Services.
#[derive(uniffi::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessRule {
    Allow,
    Deny,
    Ask,
}

impl From<noscat_client::AccessRule> for AccessRule {
    fn from(r: noscat_client::AccessRule) -> Self {
        match r {
            noscat_client::AccessRule::Allow => Self::Allow,
            noscat_client::AccessRule::Deny => Self::Deny,
            noscat_client::AccessRule::Ask => Self::Ask,
        }
    }
}

impl From<AccessRule> for noscat_client::AccessRule {
    fn from(r: AccessRule) -> Self {
        match r {
            AccessRule::Allow => Self::Allow,
            AccessRule::Deny => Self::Deny,
            AccessRule::Ask => Self::Ask,
        }
    }
}

/// The rule per group for one member (or the defaults).
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct AccessRules {
    pub send: AccessRule,
    pub services: AccessRule,
    pub control: AccessRule,
    pub screen: AccessRule,
    pub screen_control: AccessRule,
}

impl From<noscat_client::AccessRules> for AccessRules {
    fn from(r: noscat_client::AccessRules) -> Self {
        Self {
            send: r.send.into(),
            services: r.services.into(),
            control: r.control.into(),
            screen: r.screen.into(),
            screen_control: r.screen_control.into(),
        }
    }
}

/// How an access request ended, or that it waits.
#[derive(uniffi::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessOutcome {
    Waiting,
    Allowed,
    Denied,
    TimedOut,
    NoOneToAsk,
}

impl From<noscat_client::AccessOutcome> for AccessOutcome {
    fn from(o: noscat_client::AccessOutcome) -> Self {
        use noscat_client::AccessOutcome as O;
        match o {
            O::Waiting => Self::Waiting,
            O::Allowed => Self::Allowed,
            O::Denied => Self::Denied,
            O::TimedOut => Self::TimedOut,
            O::NoOneToAsk => Self::NoOneToAsk,
        }
    }
}

/// The answer to an asked request.
#[derive(uniffi::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessAnswer {
    Once,
    Always,
    Deny,
}

/// A refused or asked request, for review.
#[derive(uniffi::Record, Clone, Debug)]
pub struct AccessRequest {
    pub id: u64,
    pub peer: String,
    pub group: AccessGroup,
    pub age_secs: u64,
    pub outcome: AccessOutcome,
}

/// A terminal session a member has open on this device.
#[derive(uniffi::Record, Clone, Debug)]
pub struct TerminalSessionInfo {
    pub id: u64,
    pub peer: String,
    pub secs: u64,
}

/// What the client does on its own, delivered to the listener.
#[derive(uniffi::Enum)]
pub enum Event {
    /// Receiving is set up: npub and the data plane's UDP port.
    Listening {
        npub: String,
        port: u16,
    },
    /// A connection with a member is up.
    TunnelUp {
        peer: String,
    },
    /// It ended; `error` is set when not clean.
    TunnelClosed {
        peer: String,
        error: Option<String>,
    },
    /// A transfer began, either direction. `id` names it in every later
    /// transfer event; `path` is the source of a send, None on a receive.
    TransferStarted {
        id: u64,
        peer: String,
        name: String,
        size: u64,
        incoming: bool,
        path: Option<String>,
    },
    /// A transfer finished: on receive the final verified path (it may
    /// differ from the sent name), on send the source.
    TransferDone {
        id: u64,
        peer: String,
        path: String,
    },
    /// A receive ended without a whole file; the `.noscat-part` resumes
    /// when the same file is sent again.
    TransferPartial {
        id: u64,
        peer: String,
        path: String,
    },
    /// Both directions, at most one event per percent.
    TransferProgress {
        id: u64,
        peer: String,
        path: String,
        sent: u64,
        total: u64,
    },
    TransferFailed {
        id: u64,
        peer: String,
        error: String,
    },
    /// A send cancelled by this side; the receiver keeps its partial.
    TransferCancelled {
        id: u64,
        peer: String,
        path: String,
    },
    /// A forward ended (cancelled: error None).
    ForwardStopped {
        id: u64,
        error: Option<String>,
    },
    ChatMessage {
        peer: String,
        text: String,
    },
    /// A member shared its clipboard. Show it to the user and apply it to
    /// the system clipboard only on an explicit user action.
    Clipboard {
        peer: String,
        text: String,
    },
    /// The member acknowledged the chat message or clipboard text.
    ChatDelivered {
        peer: String,
    },
    ChatFailed {
        peer: String,
        error: String,
    },
    /// A background operation stopped.
    Stopped {
        what: String,
        error: Option<String>,
    },
    /// This device is in a mesh now (created or joined).
    MeshJoined {
        name: String,
    },
    /// The member list changed.
    Roster {
        members: Vec<MeshMember>,
    },
    /// A member's advert arrived (presence, name).
    MemberSeen {
        peer: String,
        name: Option<String>,
    },
    /// Some member's services, or the names in their URLs, changed: read
    /// `mesh_services` again (new in 0.8.0).
    ServicesChanged,
    /// A membership change of ours lost a race with another member's and
    /// did not happen; it may be retried.
    MeshChangeUndone,
    /// This device is no longer in a mesh.
    MeshLeft,
    /// A device that scanned this device's QR asks to be invited. Show
    /// `code`, to compare with that device's screen; `invite(peer)` adds
    /// it. With built-in relays it has no name before that.
    JoinRequest {
        peer: String,
        name: Option<String>,
        code: String,
    },
    /// A member asks for a group set to ask; answer with
    /// `answerAccess(id, ..)` within 60 s. Only after
    /// `setAccessPrompts(true)`.
    AccessRequest {
        id: u64,
        peer: String,
        group: AccessGroup,
    },
    /// An asked request ended: close its prompt.
    AccessResolved {
        id: u64,
        peer: String,
        group: AccessGroup,
        outcome: AccessOutcome,
    },
    /// The rules refused a member something; `service` names the saved
    /// service when a services rule did (new in 0.10.0). Read
    /// `accessRefusals()` again.
    AccessRefused {
        peer: String,
        group: AccessGroup,
        service: Option<String>,
    },
    /// `openTerminal` waits while the member asks its user.
    TerminalWaiting {
        peer: String,
    },
    /// Host: a member's terminal session started here.
    TerminalOpened {
        id: u64,
        peer: String,
    },
    /// Host: a session ended.
    TerminalClosed {
        id: u64,
        peer: String,
        secs: u64,
        error: Option<String>,
    },
    /// Viewer: output of a terminal this device opened (raw bytes).
    TerminalOutput {
        session: u64,
        data: Vec<u8>,
    },
    /// Viewer: that terminal ended; the last event of the session.
    TerminalExited {
        session: u64,
        code: Option<i32>,
        error: Option<String>,
    },
    /// Viewer: the member asks its user whether this device may see its
    /// screen, or with `input` act on it (new in 0.12.0, as those below).
    ScreenWaiting {
        peer: String,
        input: bool,
    },
    /// Host: a member sees this device's screen from now on.
    ScreenOpened {
        id: u64,
        peer: String,
    },
    /// Host: it took control, or lost it.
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
    /// Viewer: control of the member's screen ended.
    ScreenInputEnded {
        peer: String,
    },
}

/// The FFI form of a client event; `None` for events the apps do not
/// take yet.
fn event(ev: noscat_client::Event) -> Event {
    use noscat_client::Event as E;
    match ev {
        E::Listening { npub, addr } => Event::Listening {
            npub,
            port: addr.port(),
        },
        E::TunnelUp { peer } => Event::TunnelUp { peer },
        E::TunnelClosed { peer, error } => Event::TunnelClosed { peer, error },
        E::TransferStarted {
            id,
            peer,
            name,
            size,
            incoming,
            path,
        } => Event::TransferStarted {
            id,
            peer,
            name,
            size,
            incoming,
            path: path.map(|p| p.display().to_string()),
        },
        E::TransferDone { id, peer, path } => Event::TransferDone {
            id,
            peer,
            path: path.display().to_string(),
        },
        E::TransferPartial { id, peer, path } => Event::TransferPartial {
            id,
            peer,
            path: path.display().to_string(),
        },
        E::TransferProgress {
            id,
            peer,
            path,
            sent,
            total,
        } => Event::TransferProgress {
            id,
            peer,
            path: path.display().to_string(),
            sent,
            total,
        },
        E::TransferFailed {
            id, peer, error, ..
        } => Event::TransferFailed { id, peer, error },
        E::TransferCancelled { id, peer, path } => Event::TransferCancelled {
            id,
            peer,
            path: path.display().to_string(),
        },
        E::ForwardStopped { id, error } => Event::ForwardStopped { id, error },
        E::ChatMessage { peer, text } => Event::ChatMessage { peer, text },
        E::Clipboard { peer, text } => Event::Clipboard { peer, text },
        E::ChatDelivered { peer } => Event::ChatDelivered { peer },
        E::ChatFailed { peer, error } => Event::ChatFailed { peer, error },
        E::Stopped { what, error } => Event::Stopped {
            what: what.to_string(),
            error,
        },
        E::MeshJoined { name } => Event::MeshJoined { name },
        E::Roster { members } => Event::Roster {
            members: members.into_iter().map(member).collect(),
        },
        E::MemberSeen { peer, name } => Event::MemberSeen { peer, name },
        E::ServicesChanged => Event::ServicesChanged,
        E::MeshChangeUndone => Event::MeshChangeUndone,
        E::MeshLeft => Event::MeshLeft,
        E::JoinRequest { peer, name, code } => Event::JoinRequest { peer, name, code },
        E::AccessRequest { id, peer, group } => Event::AccessRequest {
            id,
            peer,
            group: group.into(),
        },
        E::AccessResolved {
            id,
            peer,
            group,
            outcome,
        } => Event::AccessResolved {
            id,
            peer,
            group: group.into(),
            outcome: outcome.into(),
        },
        E::AccessRefused {
            peer,
            group,
            service,
        } => Event::AccessRefused {
            peer,
            group: group.into(),
            service,
        },
        E::TerminalWaiting { peer } => Event::TerminalWaiting { peer },
        E::ScreenWaiting { peer, input } => Event::ScreenWaiting { peer, input },
        E::ScreenOpened { id, peer } => Event::ScreenOpened { id, peer },
        E::ScreenInput { id, peer, on } => Event::ScreenInput { id, peer, on },
        E::ScreenClosed { id, peer, secs } => Event::ScreenClosed { id, peer, secs },
        E::ScreenInputEnded { peer } => Event::ScreenInputEnded { peer },
        E::TerminalOpened { id, peer } => Event::TerminalOpened { id, peer },
        E::TerminalClosed {
            id,
            peer,
            secs,
            error,
        } => Event::TerminalClosed {
            id,
            peer,
            secs,
            error,
        },
        E::TerminalOutput { session, data } => Event::TerminalOutput { session, data },
        E::TerminalExited {
            session,
            code,
            error,
        } => Event::TerminalExited {
            session,
            code,
            error,
        },
    }
}

/// The event sink the app registers; called from a background thread.
#[uniffi::export(callback_interface)]
pub trait EventListener: Send + Sync {
    fn on_event(&self, event: Event);
}

/// What an app provides to share this device's screen (new in 0.12.0).
#[uniffi::export(callback_interface)]
pub trait ScreenHost: Send + Sync {
    /// Whether it can act on input now. After a change, call `share_screen`
    /// again.
    fn takes_input(&self) -> bool;

    /// A permitted member wants to see the screen. Called on a thread of
    /// its own, and may return before the pictures can start: keep
    /// `request`, and start or refuse it within a minute.
    fn view(&self, request: Arc<ScreenRequest>);
}

/// Generate a fresh identity.
#[uniffi::export]
pub fn generate_identity() -> Identity {
    let id = noscat_core::Identity::generate();
    Identity {
        npub: id.npub(),
        secret_hex: id.secret_hex(),
    }
}

/// Restore an identity from its secret (hex or nsec).
#[uniffi::export]
pub fn identity_from_secret(secret: String) -> Result<Identity, NoscatError> {
    let id = noscat_core::Identity::from_secret(&secret).map_err(NoscatError::fail)?;
    Ok(Identity {
        npub: id.npub(),
        secret_hex: id.secret_hex(),
    })
}

/// A running forward.
#[derive(uniffi::Record)]
pub struct ForwardInfo {
    /// The id from `forward()`; the key for `cancelForward`.
    pub id: u64,
    /// The member every connection goes to.
    pub target: String,
    /// The local TCP listen address (e.g. "127.0.0.1:8080").
    pub local: String,
    /// The member's service it opens by name (`forward_service`; new in
    /// 0.10.0).
    pub service: Option<String>,
}

// ---- device directory functions ---------------------------------------------

/// Write noscat's logs at `filter` (a `RUST_LOG` filter, e.g.
/// `noscat_core=debug`) to the file at `path`, appending, for diagnosing a
/// start or a connection; phones have no stderr. The first call wins; the
/// later ones do nothing. Call before the client starts to see its start.
#[uniffi::export]
pub fn start_debug_log(path: String, filter: String) -> Result<(), NoscatError> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    // Owner-only where modes exist (it logs relays and members); other
    // platforms keep their per-user defaults.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let file = opts
        .open(&path)
        .map_err(|e| NoscatError::Failed(format!("{path}: {e}")))?;
    // A log from an older version may have been made with the umask's mode.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
        .with_ansi(false)
        .with_writer(std::sync::Mutex::new(file))
        .try_init();
    Ok(())
}

/// Seal this device's secret files (identity, mesh state) with a 32-byte
/// key from now on; existing plain files migrate on their next write. Call
/// once at app start, before anything else. Keep the key in the Android
/// Keystore (wrapped); losing it makes the device unreadable, and only
/// Forget mesh recovers. None: plain files.
#[uniffi::export]
pub fn set_storage_key(key: Option<Vec<u8>>) -> Result<(), NoscatError> {
    let key = match key {
        None => None,
        Some(k) => Some(<[u8; 32]>::try_from(k.as_slice()).map_err(|_| {
            NoscatError::Failed(format!("storage key must be 32 bytes, got {}", k.len()))
        })?),
    };
    noscat_client::set_storage_key(key);
    Ok(())
}

fn identity_file(dir: &Path) -> PathBuf {
    dir.join("identity.nsec")
}

/// Run `f` on the device of `dir`: the running client, or one started for
/// this call (identity `<dir>/identity.nsec`, created if missing).
fn with_device<T>(
    dir: &str,
    relays: Option<Vec<String>>,
    f: impl FnOnce(&noscat_client::Client) -> Result<T, NoscatError>,
) -> Result<T, NoscatError> {
    with_device_joining(dir, relays, Vec::new(), f)
}

/// As [`with_device`], a device started here using only `join_relays`
/// (a pairing code's) until its join ends.
fn with_device_joining<T>(
    dir: &str,
    relays: Option<Vec<String>>,
    join_relays: Vec<String>,
    f: impl FnOnce(&noscat_client::Client) -> Result<T, NoscatError>,
) -> Result<T, NoscatError> {
    let dir = PathBuf::from(dir);
    if let Some(c) = noscat_client::Client::running(&dir) {
        return f(&c);
    }
    let c = noscat_client::Client::start(noscat_client::ClientConfig {
        identity: noscat_client::IdentitySource::File(identity_file(&dir)),
        relays,
        join_relays,
        mesh_dir: Some(dir),
        ..noscat_client::ClientConfig::default()
    })
    .map_err(NoscatError::fail)?;
    f(&c)
}

fn members_of(c: &noscat_client::Client) -> Vec<MeshMember> {
    c.members().into_iter().map(member).collect()
}

/// The members of the device directory's mesh, with names and presence.
/// Presence is only known while the app's client runs for `dir`.
#[uniffi::export]
pub fn mesh_members(
    dir: String,
    relays: Option<Vec<String>>,
) -> Result<Vec<MeshMember>, NoscatError> {
    with_device(&dir, relays, |c| Ok(members_of(c)))
}

/// This device directory's npub (creating its identity if needed): the
/// address the inviting device adds. `owner_npub` is unused and kept for
/// call compatibility; `mesh_join` names the inviter.
#[uniffi::export]
pub fn mesh_prepare(
    dir: String,
    owner_npub: Option<String>,
    relays: Option<Vec<String>>,
) -> Result<String, NoscatError> {
    let _ = (owner_npub, relays);
    std::fs::create_dir_all(&dir).map_err(NoscatError::fail)?;
    if let Some(c) = noscat_client::Client::running(Path::new(&dir)) {
        return Ok(c.npub().to_string());
    }
    noscat_client::identity_npub(&noscat_client::IdentitySource::File(identity_file(
        Path::new(&dir),
    )))
    .map_err(NoscatError::fail)
}

/// The code to show while this device (`joiner`, its npub) joins with what
/// it scanned (`inviter`): the other device shows the same one with the
/// request. Takes a moment: call it off the main thread (new in 0.11.0).
#[uniffi::export]
pub fn pairing_code(joiner: String, inviter: String) -> Result<String, NoscatError> {
    noscat_client::pairing_code(&joiner, &inviter).map_err(NoscatError::fail)
}

/// Wait up to `timeout_secs` for an invitation from `owner_npub` (a bare
/// npub or the `noscat:` URI a QR scan gives) and join. The inviting
/// device is asked to invite this one (`JoinRequest` there). Invitations
/// from anyone else are ignored. Returns the members.
#[uniffi::export]
pub fn mesh_join(
    dir: String,
    timeout_secs: u64,
    owner_npub: String,
    relays: Option<Vec<String>>,
) -> Result<Vec<MeshMember>, NoscatError> {
    // A code naming a private mesh's relays: the device started for the
    // join uses only those, so its key package never reaches the public
    // relays.
    let join_relays = noscat_client::parse_pairing_relays(&owner_npub);
    with_device_joining(&dir, relays, join_relays, |c| {
        c.join(&owner_npub, Duration::from_secs(timeout_secs))
            .map_err(|e| match e {
                noscat_client::ClientError::Timeout(_) => {
                    NoscatError::Failed("no invitation arrived in time".into())
                }
                e => NoscatError::fail(e),
            })?;
        Ok(members_of(c))
    })
}

/// The members after catching up. A running client is always caught up;
/// otherwise the device runs for `wait_secs` first.
#[uniffi::export]
pub fn mesh_sync(
    dir: String,
    wait_secs: u64,
    relays: Option<Vec<String>>,
) -> Result<Vec<MeshMember>, NoscatError> {
    if let Some(c) = noscat_client::Client::running(Path::new(&dir)) {
        return Ok(members_of(&c));
    }
    with_device(&dir, relays, |c| {
        std::thread::sleep(Duration::from_secs(wait_secs));
        Ok(members_of(c))
    })
}

/// Start a new mesh with this device as its only member.
#[uniffi::export]
pub fn mesh_create(
    dir: String,
    name: String,
    relays: Option<Vec<String>>,
) -> Result<(), NoscatError> {
    with_device(&dir, relays, |c| {
        c.create_mesh(&name).map_err(NoscatError::fail)
    })
}

/// Add a device (npub or `noscat:` URI) that is waiting in `mesh_join`.
/// Returns whether a relay accepted its invitation: `false` means it is
/// added but the invitation is not delivered yet (it is resent while a
/// device for this directory runs; the member shows as pending meanwhile).
#[uniffi::export]
pub fn mesh_invite(
    dir: String,
    npub: String,
    relays: Option<Vec<String>>,
) -> Result<bool, NoscatError> {
    with_device(&dir, relays, |c| {
        c.invite(&npub)
            .map(|i| i.welcome_accepted)
            .map_err(NoscatError::fail)
    })
}

/// Remove a member.
#[uniffi::export]
pub fn mesh_remove(
    dir: String,
    npub: String,
    relays: Option<Vec<String>>,
) -> Result<(), NoscatError> {
    with_device(&dir, relays, |c| c.remove(&npub).map_err(NoscatError::fail))
}

/// Leave the mesh, waiting up to `timeout_secs` for a member to complete it.
#[uniffi::export]
pub fn mesh_leave(
    dir: String,
    timeout_secs: u64,
    relays: Option<Vec<String>>,
) -> Result<(), NoscatError> {
    with_device(&dir, relays, |c| {
        c.leave(Duration::from_secs(timeout_secs))
            .map_err(NoscatError::fail)
    })
}

// ---- the running client -------------------------------------------------------

/// A running device. Dropping the last reference stops it.
#[derive(uniffi::Object)]
pub struct NoscatClient {
    client: noscat_client::Client,
}

#[uniffi::export]
impl NoscatClient {
    /// Start the device. Blocks for a few seconds (relays); never call it
    /// on the main thread. `listener` gets every event from a background
    /// thread.
    #[uniffi::constructor]
    pub fn new(
        config: ClientConfig,
        listener: Box<dyn EventListener>,
    ) -> Result<Self, NoscatError> {
        let mut client = noscat_client::Client::start(noscat_client::ClientConfig {
            // No secret with a device dir: the dir's own identity.nsec
            // (sealed when a storage key is set), never read by the app.
            identity: match (&config.identity_secret, &config.mesh_dir) {
                (Some(s), _) => noscat_client::IdentitySource::Secret(s.trim().to_string()),
                (None, Some(dir)) => {
                    noscat_client::IdentitySource::File(identity_file(Path::new(dir)))
                }
                (None, None) => noscat_client::IdentitySource::Ephemeral,
            },
            relays: config.relays.clone(),
            listen: config
                .listen_port
                .map(|p| std::net::SocketAddr::from(([0, 0, 0, 0], p))),
            mesh_dir: config.mesh_dir.as_ref().map(PathBuf::from),
            device_name: config.device_name,
            ..noscat_client::ClientConfig::default()
        })
        .map_err(NoscatError::fail)?;
        let rx = client
            .events()
            .ok_or_else(|| NoscatError::Failed("event receiver already taken".into()))?;
        std::thread::spawn(move || {
            for ev in rx {
                let ev = event(ev);
                // A throwing callback must not end event delivery.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    listener.on_event(ev);
                }));
            }
        });
        Ok(Self { client })
    }

    /// This device's npub.
    pub fn npub(&self) -> String {
        self.client.npub().to_string()
    }

    /// The mesh name, if in a mesh.
    pub fn mesh_name(&self) -> Option<String> {
        self.client.mesh_name()
    }

    /// What this device's pairing QR shows: `noscat:<npub>`, plus
    /// `?relay=` for each of a private mesh's relays, so a device that
    /// scans it joins through them. Blocking (reads the mesh state): call
    /// it off the main thread and cache it.
    pub fn pairing_uri(&self) -> String {
        self.client.pairing_uri()
    }

    /// `pairing_uri`, for showing it: requests of devices that scan it are
    /// then raised here. Again every few seconds while it stays on screen.
    /// Blocking.
    pub fn open_pairing(&self) -> String {
        self.client.open_pairing()
    }

    /// Whether the mesh's devices are its relays, and, if not yet, which
    /// members it is waiting for. Blocking (new in 0.11.0).
    pub fn relay_status(&self) -> RelayStatus {
        let s = self.client.relay_status();
        RelayStatus {
            built_in: s.built_in,
            waiting_for: s.waiting_for,
            reached: s.reached,
            outside: s.outside,
            last_resort: s.last_resort,
        }
    }

    /// This device's name, as members see it.
    pub fn device_name(&self) -> String {
        self.client.device_name()
    }

    /// Rename this device; members see it within seconds. Blocking (it
    /// publishes an advert). Persist the name yourself and pass it as the
    /// config's name on the next start.
    pub fn set_device_name(&self, name: String) {
        self.client.set_device_name(&name);
    }

    /// The members with names and presence.
    pub fn members(&self) -> Vec<MeshMember> {
        members_of(&self.client)
    }

    /// Add a device (npub or `noscat:` URI), e.g. after a `JoinRequest`.
    /// Returns whether a relay accepted its invitation: `false` means it is
    /// added but the invitation is not delivered yet; it is resent in the
    /// background, and the member shows as pending meanwhile.
    pub fn invite(&self, npub: String) -> Result<bool, NoscatError> {
        self.client
            .invite(&npub)
            .map(|i| i.welcome_accepted)
            .map_err(NoscatError::fail)
    }

    /// Remove a member.
    pub fn remove(&self, npub: String) -> Result<(), NoscatError> {
        self.client.remove(&npub).map_err(NoscatError::fail)
    }

    /// Re-check network paths after a network change (Wi-Fi to mobile).
    pub fn network_changed(&self) {
        self.client.network_changed();
    }

    /// Listen on `127.0.0.1:local_port`; each connection goes to the
    /// member's default service. Returns the forward id.
    pub fn forward(&self, target_npub: String, local_port: u16) -> Result<u64, NoscatError> {
        Ok(self.client.forward(
            &target_npub,
            std::net::SocketAddr::from(([127, 0, 0, 1], local_port)),
        ))
    }

    /// The running forwards.
    pub fn list_forwards(&self) -> Vec<ForwardInfo> {
        self.client
            .list_forwards()
            .into_iter()
            .map(|f| ForwardInfo {
                id: f.id,
                target: f.target,
                local: f.local.to_string(),
                service: f.service,
            })
            .collect()
    }

    /// Stop a forward and the connections running through it;
    /// `ForwardStopped` confirms it. False if no such forward.
    pub fn cancel_forward(&self, id: u64) -> bool {
        self.client.cancel_forward(id)
    }

    /// Make the TCP service host:port this device's default service for
    /// members. Returns the data plane's UDP port.
    pub fn expose(&self, to_host: String, to_port: u16) -> Result<u16, NoscatError> {
        let to: std::net::SocketAddr = format!("{to_host}:{to_port}")
            .parse()
            .map_err(NoscatError::fail)?;
        self.client
            .expose(to)
            .map(|a| a.port())
            .map_err(NoscatError::fail)
    }

    /// A quick expose: let members reach 127.0.0.1:port here by number
    /// while the client runs, announced as a web service named by the
    /// number (since 0.8.0). Not saved: see `add_service`.
    pub fn serve_port(&self, port: u16, enabled: bool) {
        self.client.serve_port(port, enabled);
    }

    /// Listen on `127.0.0.1:local_port`; each connection goes to port
    /// `remote_port` on the member (one of its services). Returns the
    /// forward id (new in 0.8.0).
    pub fn forward_port(&self, target_npub: String, local_port: u16, remote_port: u16) -> u64 {
        self.client.forward_port(
            &target_npub,
            std::net::SocketAddr::from(([127, 0, 0, 1], local_port)),
            remote_port,
        )
    }

    /// Listen on `127.0.0.1:local_port`; each connection opens the
    /// member's service by name (one from `mesh_services`), so its LAN
    /// services work too; by port with a member too old to open by name.
    /// Returns the forward id (new in 0.10.0).
    ///
    /// # Errors
    /// A service whose `host` is not an IP address.
    pub fn forward_service(
        &self,
        target_npub: String,
        local_port: u16,
        service: Service,
    ) -> Result<u64, NoscatError> {
        let service = service.into_client()?;
        Ok(self.client.forward_service(
            &target_npub,
            std::net::SocketAddr::from(([127, 0, 0, 1], local_port)),
            &service,
        ))
    }

    /// This device's saved services (new in 0.8.0).
    pub fn services(&self) -> Vec<Service> {
        self.client.services().into_iter().map(service).collect()
    }

    /// Save a service and announce it; a name again replaces it. Refused
    /// for a bad name, port 0 or a port another service has (new in
    /// 0.8.0). Blocking (it publishes an advert).
    pub fn add_service(&self, service: Service) -> Result<(), NoscatError> {
        self.client
            .add_service(service.into_client()?)
            .map_err(NoscatError::fail)
    }

    /// [`NoscatClient::add_service`] with who may use it; `None` keeps a
    /// saved service's rule and gives a new one everyone, or nobody for a
    /// LAN service until devices are chosen (new in 0.10.0). Blocking.
    pub fn add_service_with(
        &self,
        service: Service,
        access: Option<ServiceAccess>,
    ) -> Result<(), NoscatError> {
        let access = access.map(noscat_client::ServiceAccess::from);
        self.client
            .add_service_with(service.into_client()?, access.as_ref())
            .map_err(NoscatError::fail)
    }

    /// Who may use the saved service `name` (new in 0.10.0).
    pub fn service_access(&self, name: String) -> Result<ServiceAccess, NoscatError> {
        self.client
            .service_access(&name)
            .map(Into::into)
            .map_err(NoscatError::fail)
    }

    /// Set who may use the saved service `name`; ends what a member it no
    /// longer lets in has open on it (new in 0.10.0).
    pub fn set_service_access(
        &self,
        name: String,
        access: ServiceAccess,
    ) -> Result<(), NoscatError> {
        self.client
            .set_service_access(&name, &access.into())
            .map_err(NoscatError::fail)
    }

    /// Remove a saved service; false when there was none by that name
    /// (new in 0.8.0). Blocking.
    pub fn remove_service(&self, name: String) -> Result<bool, NoscatError> {
        self.client.remove_service(&name).map_err(NoscatError::fail)
    }

    /// Names served by backup hosts, kept on this device (new in 0.10.0).
    pub fn shared_services(&self) -> Vec<SharedService> {
        self.client
            .shared_services()
            .into_iter()
            .map(Into::into)
            .collect()
    }

    /// Save a shared name, replacing one by that name; refused for a bad
    /// name, no host or more than 8, a host twice (new in 0.10.0).
    pub fn set_shared_service(&self, service: SharedService) -> Result<(), NoscatError> {
        self.client
            .set_shared_service(service.into())
            .map_err(NoscatError::fail)
    }

    /// Forget a shared name; false when there was none (new in 0.10.0).
    pub fn remove_shared_service(&self, name: String) -> Result<bool, NoscatError> {
        self.client
            .remove_shared_service(&name)
            .map_err(NoscatError::fail)
    }

    /// A shared name's URL while the proxy runs (new in 0.10.0).
    pub fn shared_url(&self, name: String) -> Option<String> {
        self.client.shared_url(&name)
    }

    /// The host a shared name is with now, once one answered (new in
    /// 0.10.0).
    pub fn shared_host(&self, name: String) -> Option<SharedHost> {
        self.client.shared_host(&name).map(Into::into)
    }

    /// Every member's services with the URL that works on this device
    /// (new in 0.8.0). `ServicesChanged` says when to read it again.
    pub fn mesh_services(&self) -> Vec<MeshService> {
        self.client
            .mesh_services()
            .into_iter()
            .map(|m| MeshService {
                npub: m.npub,
                member_name: m.member_name,
                this_device: m.this_device,
                online: m.online,
                service: service(m.service),
                url: m.url,
            })
            .collect()
    }

    /// The services proxy's port once `up` or `expose` started it (new in
    /// 0.8.0).
    pub fn proxy_port(&self) -> Option<u16> {
        self.client.proxy_port()
    }

    /// Send a file; the outcome arrives as events. Resumes a partial the
    /// member kept.
    /// Send a file; returns the transfer id the events carry.
    pub fn send_file(&self, path: String, target_npub: String) -> u64 {
        self.client.send_file(PathBuf::from(path), &target_npub)
    }

    /// Cancel a send (same path and member it started with).
    pub fn cancel_transfer(&self, path: String, target_npub: String) -> bool {
        self.client.cancel_transfer(&target_npub, Path::new(&path))
    }

    /// Accept files from members into `out_dir`.
    pub fn receive_file(&self, out_dir: String) {
        self.client.receive_file(PathBuf::from(out_dir));
    }

    /// Send a chat message; delivery arrives as `ChatDelivered` or `ChatFailed`.
    pub fn send_chat(&self, target_npub: String, text: String) {
        self.client.send_chat(&target_npub, &text);
    }

    /// Share text for the member's clipboard; same delivery events as chat.
    pub fn send_clipboard(&self, target_npub: String, text: String) {
        self.client.send_clipboard(&target_npub, &text);
    }

    /// Replace the mesh's relays outside its own devices. With built-in
    /// relays the list may be empty: there is no last resort then.
    /// Blocking (new in 0.11.0).
    pub fn set_mesh_relays(&self, relays: Vec<String>) -> Result<(), NoscatError> {
        self.client
            .set_mesh_relays(&relays)
            .map_err(NoscatError::fail)
    }

    /// The mesh's STUN servers (`ip:port`); empty when it lists none.
    /// Blocking.
    pub fn mesh_stun(&self) -> Vec<String> {
        self.client.mesh_stun()
    }

    /// Replace the mesh's STUN servers (`ip:port`, no hostnames, at most
    /// 8; empty removes them). Members use the new list at once. Blocking.
    pub fn set_mesh_stun(&self, servers: Vec<String>) -> Result<(), NoscatError> {
        self.client
            .set_mesh_stun(&servers)
            .map_err(NoscatError::fail)
    }

    /// The rules for members without their own.
    pub fn access_defaults(&self) -> AccessRules {
        self.client.access_defaults().into()
    }

    /// The rules that apply to a member.
    pub fn access_of(&self, npub: String) -> Result<AccessRules, NoscatError> {
        self.client
            .access_of(&npub)
            .map(Into::into)
            .map_err(NoscatError::fail)
    }

    /// Members with rules of their own (npubs).
    pub fn access_custom(&self) -> Vec<String> {
        self.client
            .access_devices()
            .into_iter()
            .map(|(n, _)| n)
            .collect()
    }

    /// Set a member's rule (None npub: the default; None rule: back to the
    /// default). Saved at once.
    pub fn set_access(
        &self,
        npub: Option<String>,
        group: AccessGroup,
        rule: Option<AccessRule>,
    ) -> Result<(), NoscatError> {
        self.client
            .set_access(npub.as_deref(), group.into(), rule.map(Into::into))
            .map_err(NoscatError::fail)
    }

    /// What the rules refused, newest first, one entry per member and what
    /// it asked for; kept 7 days or 200 entries (new in 0.10.0).
    pub fn access_refusals(&self) -> Vec<AccessRefusal> {
        self.client
            .access_refusals()
            .into_iter()
            .map(|r| AccessRefusal {
                peer: r.peer,
                group: r.group.into(),
                service: r.service,
                count: r.count,
                last_secs_ago: r.last_secs_ago,
            })
            .collect()
    }

    /// Forget the refusals (new in 0.10.0).
    pub fn clear_access_refusals(&self) {
        self.client.clear_access_refusals();
    }

    /// Forwards and incoming files members have open here, oldest first
    /// (new in 0.10.0). Terminal sessions are `terminalSessions()`.
    pub fn open_streams(&self) -> Vec<OpenStream> {
        self.client
            .open_streams()
            .into_iter()
            .map(|o| OpenStream {
                id: o.id,
                peer: o.peer,
                group: o.group.into(),
                service: o.service,
                secs: o.secs,
            })
            .collect()
    }

    /// End one of `openStreams()`; false when it is no longer open (new in
    /// 0.10.0).
    pub fn disconnect(&self, id: u64) -> bool {
        self.client.disconnect(id)
    }

    /// Whether a member is blocked (new in 0.10.0).
    pub fn is_blocked(&self, npub: String) -> Result<bool, NoscatError> {
        self.client.is_blocked(&npub).map_err(NoscatError::fail)
    }

    /// The blocked members' npubs (new in 0.10.0).
    pub fn blocked(&self) -> Vec<String> {
        self.client.blocked()
    }

    /// Block a member (it gets nothing, whatever its rules, and what it has
    /// open ends) or unblock it; its rules are kept (new in 0.10.0).
    /// Blocking.
    pub fn set_blocked(&self, npub: String, blocked: bool) -> Result<(), NoscatError> {
        self.client
            .set_blocked(&npub, blocked)
            .map_err(NoscatError::fail)
    }

    /// Drop a member's own rules.
    pub fn reset_access(&self, npub: String) -> Result<(), NoscatError> {
        self.client.reset_access(&npub).map_err(NoscatError::fail)
    }

    /// An app is here to answer access prompts.
    pub fn set_access_prompts(&self, on: bool) {
        self.client.set_access_prompts(on);
    }

    /// Answer an `AccessRequest` event.
    pub fn answer_access(&self, id: u64, answer: AccessAnswer) -> Result<(), NoscatError> {
        let answer = match answer {
            AccessAnswer::Once => noscat_client::AccessAnswer::Once,
            AccessAnswer::Always => noscat_client::AccessAnswer::Always,
            AccessAnswer::Deny => noscat_client::AccessAnswer::Deny,
        };
        self.client
            .answer_access(id, answer)
            .map_err(NoscatError::fail)
    }

    /// Waiting, then recent refused or asked requests, newest first.
    pub fn access_requests(&self) -> Vec<AccessRequest> {
        self.client
            .access_requests()
            .into_iter()
            .map(|r| AccessRequest {
                id: r.id,
                peer: r.peer,
                group: r.group.into(),
                age_secs: r.age_secs,
                outcome: r.outcome.into(),
            })
            .collect()
    }

    /// Terminal sessions members have open on this device.
    pub fn terminal_sessions(&self) -> Vec<TerminalSessionInfo> {
        self.client
            .terminal_sessions()
            .into_iter()
            .map(|t| TerminalSessionInfo {
                id: t.id,
                peer: t.peer,
                secs: t.secs,
            })
            .collect()
    }

    /// End a session open on this device.
    pub fn end_terminal(&self, id: u64) -> bool {
        self.client.end_terminal(id)
    }

    /// Open a terminal on a member. Blocks until its shell started (a
    /// `TerminalWaiting` event fires while the member asks its user; up to a
    /// minute); never on the main thread. Output and the end arrive as
    /// `TerminalOutput` and `TerminalExited` events with the handle's id.
    pub fn open_terminal(
        &self,
        target_npub: String,
        cols: u16,
        rows: u16,
    ) -> Result<Arc<Terminal>, NoscatError> {
        let h = self
            .client
            .start_terminal(&target_npub, cols, rows, "xterm-256color")
            .map_err(NoscatError::fail)?;
        Ok(Arc::new(Terminal { handle: h }))
    }

    /// See a member's screen (one whose `screen` offers it; new in 0.12.0).
    /// Blocks until it starts (a `ScreenWaiting` event fires while the
    /// member asks its user; up to a minute); never on the main thread.
    pub fn open_screen(
        &self,
        target_npub: String,
        limits: ScreenLimits,
    ) -> Result<Arc<ScreenView>, NoscatError> {
        let view = self
            .client
            .open_screen(&target_npub, limits.into())
            .map_err(NoscatError::fail)?;
        Ok(Arc::new(ScreenView { view }))
    }

    /// Share this device's screen through `host`, or stop (null), which
    /// ends the session (new in 0.12.0, as those below). Off until called,
    /// for each client: the app keeps the user's choice.
    pub fn share_screen(&self, host: Option<Box<dyn ScreenHost>>) {
        self.client.share_screen(
            host.map(|h| Arc::new(HostBridge(h)) as Arc<dyn noscat_client::screen::ScreenHost>),
        );
    }

    /// End the session of a `ScreenOpened` event. Whether it was open.
    pub fn end_screen(&self, id: u64) -> bool {
        self.client.end_screen(id)
    }

    /// Take control back in that session; viewing goes on. Whether the
    /// member had control.
    pub fn end_screen_input(&self, id: u64) -> bool {
        self.client.end_screen_input(id)
    }

    /// Receive files into `out_dir` and bridge members' default-service
    /// streams to `127.0.0.1:bridge_port` when given. Returns the data
    /// plane's UDP port.
    pub fn up(&self, out_dir: String, bridge_port: Option<u16>) -> Result<u16, NoscatError> {
        let bridge_to = bridge_port.map(|p| std::net::SocketAddr::from(([127, 0, 0, 1], p)));
        self.client
            .up(PathBuf::from(out_dir), bridge_to)
            .map(|a| a.port())
            .map_err(NoscatError::fail)
    }
}

/// A terminal this device opened on a member.
#[derive(uniffi::Object)]
pub struct Terminal {
    handle: noscat_client::TerminalHandle,
}

#[uniffi::export]
impl Terminal {
    /// The id its events carry.
    pub fn id(&self) -> u64 {
        self.handle.id()
    }

    /// Keystrokes or a paste, as raw terminal bytes.
    pub fn write(&self, data: Vec<u8>) {
        self.handle.write(&data);
    }

    /// The view changed size.
    pub fn resize(&self, cols: u16, rows: u16) {
        self.handle.resize(cols, rows);
    }

    /// End the session. (Not `close`: that releases the Kotlin object,
    /// which ends the session too.)
    pub fn end(&self) {
        self.handle.close();
    }
}

/// What a viewer wants of the pictures (new in 0.12.0). Sides of 0: any
/// size; `max_fps` 0: pause.
#[derive(Debug, uniffi::Record, Clone, Copy)]
pub struct ScreenLimits {
    pub max_width: u16,
    pub max_height: u16,
    pub max_fps: u8,
}

impl From<ScreenLimits> for noscat_client::screen::Limits {
    fn from(l: ScreenLimits) -> Self {
        Self {
            max_width: l.max_width,
            max_height: l.max_height,
            max_fps: l.max_fps,
        }
    }
}

impl From<noscat_client::screen::Limits> for ScreenLimits {
    fn from(l: noscat_client::screen::Limits) -> Self {
        Self {
            max_width: l.max_width,
            max_height: l.max_height,
            max_fps: l.max_fps,
        }
    }
}

struct HostBridge(Box<dyn ScreenHost>);

impl noscat_client::screen::ScreenHost for HostBridge {
    fn takes_input(&self) -> bool {
        self.0.takes_input()
    }

    fn view(&self, request: noscat_client::screen::ScreenRequest) {
        self.0.view(Arc::new(ScreenRequest {
            peer: request.peer.clone(),
            limits: request.limits,
            request: Mutex::new(Some(request)),
        }));
    }
}

/// A permitted member waiting to see this device's screen (new in 0.12.0).
#[derive(uniffi::Object)]
pub struct ScreenRequest {
    peer: String,
    limits: noscat_client::screen::Limits,
    request: Mutex<Option<noscat_client::screen::ScreenRequest>>,
}

#[uniffi::export]
impl ScreenRequest {
    /// The viewer (npub).
    pub fn peer(&self) -> String {
        self.peer.clone()
    }

    /// What it wants of the pictures; `ScreenHostEvent::Limits` replaces it.
    pub fn limits(&self) -> ScreenLimits {
        self.limits.into()
    }

    /// Pictures can be made: start with VP8. Null when it was started or
    /// refused before.
    pub fn start(&self) -> Option<Arc<ScreenStream>> {
        let mut stream = self
            .request
            .lock()
            .ok()?
            .take()?
            .start(noscat_client::screen::Codec::Vp8);
        Some(Arc::new(ScreenStream {
            events: Mutex::new(stream.events()),
            stream: Mutex::new(Some(stream)),
        }))
    }

    /// Tell the member that the screen is not available.
    pub fn refuse(&self) {
        if let Ok(mut r) = self.request.lock() {
            r.take();
        }
    }
}

/// What a viewer sends the device it sees (new in 0.12.0).
#[derive(Debug, Clone, uniffi::Enum)]
pub enum ScreenHostEvent {
    /// Make the next picture a keyframe.
    KeyframeWanted,
    /// `max_fps` 0: pause, and make the next picture after it a keyframe.
    Limits {
        limits: ScreenLimits,
    },
    /// The rest: act on it. What is held is let go through these events too
    /// when control ends. To a place, 0 to 65535 across and down.
    MoveTo {
        x: u16,
        y: u16,
    },
    /// By this many pixels of the screen.
    MoveBy {
        dx: i16,
        dy: i16,
    },
    Button {
        button: ScreenButton,
        down: bool,
    },
    /// In 1/120 of a wheel step, positive to the right and down.
    Scroll {
        dx: i16,
        dy: i16,
    },
    /// A physical key: a USB HID usage of the keyboard page. Held down, it
    /// repeats here, not at the viewer.
    Key {
        usage: u16,
        down: bool,
    },
    /// Text to type, with the modifier keys that are down.
    Text {
        text: String,
    },
}

/// How to encode pictures from now on (new in 0.12.0).
#[derive(uniffi::Record, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenPlan {
    pub width: u32,
    pub height: u32,
    /// Kilobits a second.
    pub kbps: u32,
}

/// This device's end of a session: pictures out, the viewer's wishes in
/// (new in 0.12.0). Its methods may be called from different threads.
#[derive(uniffi::Object)]
pub struct ScreenStream {
    stream: Mutex<Option<noscat_client::screen::ScreenStream>>,
    events: Mutex<Option<std::sync::mpsc::Receiver<noscat_client::screen::ScreenHostEvent>>>,
}

impl ScreenStream {
    fn with<R>(&self, f: impl FnOnce(&mut noscat_client::screen::ScreenStream) -> R) -> Option<R> {
        self.stream.lock().ok()?.as_mut().map(f)
    }
}

#[uniffi::export]
impl ScreenStream {
    /// The viewer's next wish. Blocks until there is one; null once the
    /// session is over. For a thread of its own.
    pub fn next_event(&self) -> Option<ScreenHostEvent> {
        use noscat_client::screen::{Button, InputEvent as I, ScreenHostEvent as H};
        let events = self.events.lock().ok()?;
        loop {
            return Some(match events.as_ref()?.recv().ok()? {
                H::Ended => return None,
                H::KeyframeWanted => ScreenHostEvent::KeyframeWanted,
                H::Limits(l) => ScreenHostEvent::Limits { limits: l.into() },
                H::Input(I::MoveTo { x, y }) => ScreenHostEvent::MoveTo { x, y },
                H::Input(I::MoveBy { dx, dy }) => ScreenHostEvent::MoveBy { dx, dy },
                H::Input(I::Button { button, down }) => ScreenHostEvent::Button {
                    button: match button {
                        Button::Left => ScreenButton::Left,
                        Button::Right => ScreenButton::Right,
                        Button::Middle => ScreenButton::Middle,
                        Button::Back => ScreenButton::Back,
                        Button::Forward => ScreenButton::Forward,
                    },
                    down,
                },
                H::Input(I::Scroll { dx, dy }) => ScreenHostEvent::Scroll { dx, dy },
                H::Input(I::Key { usage, down }) => ScreenHostEvent::Key { usage, down },
                H::Input(I::Text(text)) => ScreenHostEvent::Text { text },
                H::Input(I::StillHere) => continue,
            });
        }
    }

    /// The size of the pictures from now on: before the first, and before a
    /// keyframe whenever it changes.
    pub fn format(&self, width: u16, height: u16) {
        self.with(|s| s.format(width, height));
    }

    /// Whether to capture another picture now; `false` while the viewer is
    /// behind. What is encoded must be sent, since later pictures build on
    /// it.
    pub fn ready(&self) -> bool {
        self.with(|s| s.ready()).unwrap_or(false)
    }

    /// The size and bitrate to encode with, to suit the link: ask before
    /// each picture, and while the viewer is behind (`held`). `width` and
    /// `height`: the largest the pictures may be, both even. Another size
    /// takes `format` and a keyframe. Null once the session is over.
    pub fn plan(&self, held: bool, width: u32, height: u32, fps: u32) -> Option<ScreenPlan> {
        let p = self.with(|s| s.plan(held, width, height, fps))?;
        Some(ScreenPlan {
            width: p.width,
            height: p.height,
            kbps: p.kbps,
        })
    }

    /// Send one encoded picture, just captured. `false` once the session is
    /// over.
    pub fn send(&self, keyframe: bool, data: Vec<u8>) -> bool {
        self.with(|s| s.send(keyframe, std::time::Instant::now(), data))
            .unwrap_or(false)
    }

    /// The screen can no longer be captured: end the session.
    pub fn end(&self) {
        if let Ok(mut s) = self.stream.lock() {
            s.take();
        }
    }
}

/// Why a screen session ended (new in 0.12.0).
#[derive(uniffi::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScreenEnd {
    /// The member stopped it.
    Stopped,
    /// Its capture ended.
    CaptureEnded,
    /// Its rules no longer allow it.
    NotPermitted,
}

/// What arrives from the member's screen, in order (new in 0.12.0).
#[derive(uniffi::Enum)]
pub enum ScreenFrame {
    /// The size of the pictures from now on; a keyframe follows.
    Format { width: u16, height: u16 },
    /// One VP8 frame. Decode every one, in order.
    Picture {
        number: u32,
        keyframe: bool,
        /// When it was captured, from the start of the session.
        time_us: u64,
        data: Vec<u8>,
    },
    /// The last one.
    End { reason: ScreenEnd },
}

/// A member's screen (new in 0.12.0). Its methods may be called from
/// different threads.
#[derive(uniffi::Object)]
pub struct ScreenView {
    view: noscat_client::screen::ScreenView,
}

#[uniffi::export]
impl ScreenView {
    /// The next frame. Blocks until there is one, on a still screen for as
    /// long as it stays still; `None` once the session is over (also after
    /// `end`).
    pub fn next(&self) -> Option<ScreenFrame> {
        use noscat_client::screen::{EndReason, ScreenFrame as F};
        Some(match self.view.next()? {
            F::Format { width, height } => ScreenFrame::Format { width, height },
            F::Picture(p) => ScreenFrame::Picture {
                number: p.number,
                keyframe: p.keyframe,
                time_us: p.time_us,
                data: p.data,
            },
            F::End(reason) => ScreenFrame::End {
                reason: match reason {
                    EndReason::Stopped => ScreenEnd::Stopped,
                    EndReason::CaptureEnded => ScreenEnd::CaptureEnded,
                    EndReason::NotPermitted => ScreenEnd::NotPermitted,
                },
            },
        })
    }

    /// Picture `number` is decoded, and so are those before it. The member
    /// holds back while it hears nothing.
    pub fn shown(&self, number: u32) {
        self.view.shown(number);
    }

    /// The decoder lost its state.
    pub fn want_keyframe(&self) {
        self.view.want_keyframe();
    }

    /// Other limits from now on.
    pub fn set_limits(&self, limits: ScreenLimits) {
        self.view.set_limits(limits.into());
    }

    /// The member (npub) that relays the session now; `None` while it is
    /// direct or no route is known. Blocks briefly; ask every few seconds.
    pub fn through(&self) -> Option<String> {
        self.view.through()
    }

    /// End the session. (Not `close`: that releases the Kotlin object.)
    pub fn end(&self) {
        self.view.close();
    }

    /// Ask to act on the screen. Blocks until the member answers (a
    /// `ScreenWaiting` event with `input` fires while it asks its user);
    /// viewing goes on meanwhile, and after a refusal.
    pub fn open_input(&self) -> Result<Arc<ScreenInput>, NoscatError> {
        let input = self.view.open_input().map_err(NoscatError::fail)?;
        Ok(Arc::new(ScreenInput {
            input: Mutex::new(Some(input)),
        }))
    }
}

/// A mouse button (new in 0.12.0).
#[derive(Debug, Clone, Copy, uniffi::Enum)]
pub enum ScreenButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// Control of the screen a `ScreenView` shows (new in 0.12.0). Its methods
/// do not wait for the network; `false` once control has ended.
#[derive(uniffi::Object)]
pub struct ScreenInput {
    input: Mutex<Option<noscat_client::screen::ScreenInput>>,
}

impl ScreenInput {
    fn send(&self, ev: noscat_client::screen::InputEvent) -> bool {
        self.input
            .lock()
            .is_ok_and(|i| i.as_ref().is_some_and(|i| i.send(ev)))
    }
}

#[uniffi::export]
impl ScreenInput {
    /// To a place on the picture: 0 to 65535 across and down.
    pub fn move_to(&self, x: u16, y: u16) -> bool {
        self.send(noscat_client::screen::InputEvent::MoveTo { x, y })
    }

    pub fn button(&self, button: ScreenButton, down: bool) -> bool {
        use noscat_client::screen::Button;
        let button = match button {
            ScreenButton::Left => Button::Left,
            ScreenButton::Right => Button::Right,
            ScreenButton::Middle => Button::Middle,
            ScreenButton::Back => Button::Back,
            ScreenButton::Forward => Button::Forward,
        };
        self.send(noscat_client::screen::InputEvent::Button { button, down })
    }

    /// In 1/120 of a wheel step, positive to the right and down.
    pub fn scroll(&self, dx: i16, dy: i16) -> bool {
        self.send(noscat_client::screen::InputEvent::Scroll { dx, dy })
    }

    /// A physical key: a USB HID usage of the keyboard page.
    pub fn key(&self, usage: u16, down: bool) -> bool {
        self.send(noscat_client::screen::InputEvent::Key { usage, down })
    }

    /// Text to type, with the modifier keys that are down.
    pub fn text(&self, text: String) -> bool {
        self.send(noscat_client::screen::InputEvent::Text(text))
    }

    /// Give control back; viewing goes on.
    pub fn end(&self) {
        if let Ok(mut i) = self.input.lock() {
            i.take();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_round_trip() {
        let fresh = generate_identity();
        let restored = identity_from_secret(fresh.secret_hex.clone()).unwrap();
        assert_eq!(fresh.npub, restored.npub);
        assert!(restored.npub.starts_with("npub1"));
    }

    #[test]
    fn bad_secret_is_an_error() {
        assert!(identity_from_secret("not-a-key".into()).is_err());
    }

    #[test]
    fn prepare_creates_a_stable_identity() {
        let dir = std::env::temp_dir().join(format!("noscat-ffi-{}", std::process::id()));
        let a = mesh_prepare(dir.display().to_string(), None, None).unwrap();
        let b = mesh_prepare(dir.display().to_string(), None, None).unwrap();
        assert_eq!(a, b);
        assert!(a.starts_with("npub1"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
