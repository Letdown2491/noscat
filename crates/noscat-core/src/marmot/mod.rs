//! The mesh as a Marmot group (ADR 0004, 0007): the noscat subset of the
//! Marmot protocol on published OpenMLS.
//!
//! [`MeshGroup`] is a state machine with no I/O. Callers hand it Nostr
//! events (kind 445 group events, kind 1059 Welcome gift wraps, kind 30443
//! key packages) and get back events to publish plus [`Change`]s to act on.
//! The relay side lives in `crate::device`.
//!
//! What a noscat mesh is, in Marmot terms:
//! - Every device is its own Marmot account (unique npub) and an admin, so
//!   any device can add or remove members and no single device is a point
//!   of failure.
//! - The group requires admin policy, Nostr routing, identity proofs and
//!   lifecycle; it carries the non-required `noscat.mesh.v1` component
//!   with the mesh name, which other Marmot clients keep as unknown data.
//! - Endpoint adverts and device names travel as app events of kind
//!   [`MEMBER_ADVERT_KIND`], never on public relays (ADR 0006).
//!
//! Convergence (ADR 0007): commits are applied as they arrive, and the last
//! [`MAX_REWIND`] parent states are kept, as are the commits of competing
//! branches (`branches`). The branches are compared with Marmot's branch
//! order (depth with the witness boost, witness score, privileged before
//! ordinary, lower committer, lower digest) and the device moves to the best.
//! The result after input settles matches Marmot's; noscat does not delay
//! linear commits behind a settlement window.

mod branches;
pub mod codec;
pub mod proof;
pub mod transport;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

use ::tls_codec::{Deserialize as _, Serialize as _};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use nostr::prelude::{Event, EventId, Keys, PublicKey, Timestamp};
use openmls::component::ComponentData;
use openmls::prelude::*;
use openmls_basic_credential::SignatureKeyPair;
use openmls_memory_storage::MemoryStorage;
use openmls_rust_crypto::RustCrypto;
use openmls_traits::storage::StorageProvider as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::identity::Identity;
use codec::Routing;
use transport::{AppEvent, KeyPackageTags};

pub use transport::{
    GROUP_KIND, INBOX_RELAYS_KIND, KEY_PACKAGE_KIND, RELAY_LIST_KIND, WELCOME_KIND,
};

/// Removals remembered (see [`Removal`]).
const REMOVALS_KEEP: usize = 256;
/// How far two members' clocks may be apart when their commits are ordered.
const CLOCK_SLACK_SECS: u64 = 600;

/// The one ciphersuite Marmot requires (0x0001).
pub const CIPHERSUITE: Ciphersuite = Ciphersuite::MLS_128_DHKEMX25519_AES128GCM_SHA256_Ed25519;
/// Inner app event kind for a device's advert: content is the FIPS advert
/// JSON (or empty when the device has none yet), a `name` tag carries the
/// device name.
pub const MEMBER_ADVERT_KIND: u16 = 21195;
/// Marmot convergence policy v1: how many commits a branch may rewind.
pub const MAX_REWIND: u64 = 5;
/// [`MAX_REWIND`] as a count, for the MLS group's past epochs.
#[allow(clippy::cast_possible_truncation)] // 5 fits
pub const MAX_REWIND_EPOCHS: usize = MAX_REWIND as usize;
/// Key package lifetime (30 days; OpenMLS adds an hour of skew margin).
const KEY_PACKAGE_LIFETIME_SECS: u64 = 30 * 24 * 60 * 60;
/// A key package is published again (same package, newer event) while it
/// has at least this long to live: the longest a Welcome built on it may
/// keep coming ([`WELCOME_DEADLINE_SECS`]), plus a day.
const KEY_PACKAGE_REUSE_MARGIN_SECS: u64 = WELCOME_DEADLINE_SECS + 24 * 60 * 60;
/// Longest key package lifetime range a receiver accepts (84 days + 1 h).
const MAX_KEY_PACKAGE_RANGE_SECS: u64 = 7_261_200;
/// Exporter label and context for the kind 445 outer key.
const EXPORTER_LABEL: &str = "marmot";
const EXPORTER_CONTEXT: &[u8] = b"group-event";
/// How many message ids to remember for duplicate detection.
const SEEN_KEEP: usize = 4096;
/// How many undecryptable or future-epoch inputs to keep for retry.
const DEFERRED_KEEP: usize = 512;
/// A group payload larger than this is not kept for a later epoch (a
/// commit adding many members is tens of KB).
const DEFERRED_ITEM_MAX: usize = 256 * 1024;
/// Deferred payloads kept, in base64 bytes, at most.
const DEFERRED_BYTES_MAX: usize = 4 * 1024 * 1024;
/// Domain separation for the leaf signing key (same scheme as 0.4).
const MLS_DERIVE_INFO: &[u8] = b"noscat/mls-ed25519-v1";
/// State file inside the device directory.
/// How long an inviter keeps resending a Welcome, unless the key package
/// it answers expires sooner: after about a week the invitee has replaced
/// that package anyway (Marmot `foundation/key-packages.md`; MDK #3708).
/// Members not seen by then show as never joined.
pub const WELCOME_DEADLINE_SECS: u64 = 7 * 24 * 60 * 60;
/// Resend backoff while no relay has accepted a Welcome: from 30 s,
/// doubling to an hour.
const WELCOME_RETRY_MIN_SECS: u64 = 30;
const WELCOME_RETRY_MAX_SECS: u64 = 60 * 60;
/// Once a relay has accepted one, resends only cover a relay that took it
/// and never serves it back: from an hour, doubling to a day.
const WELCOME_RESEND_MIN_SECS: u64 = 60 * 60;
const WELCOME_RESEND_MAX_SECS: u64 = 24 * 60 * 60;
/// Key package refs remembered from applied Adds, so a consumed package
/// found on a relay is never used again.
const USED_KEY_PACKAGES_KEEP: usize = 1024;
/// A device is behind ([`MeshGroup::behind`]) once group events it cannot
/// open, all newer than its current epoch, number at least this many...
const BEHIND_MIN_EVENTS: usize = 3;
/// ...span at least this long (over two advert intervals: a mesh's members
/// speak every 2 minutes)...
const BEHIND_SPAN_SECS: u64 = 5 * 60;
/// ...and the newest is this recent: traffic that stopped is history.
const BEHIND_RECENT_SECS: u64 = 10 * 60;
/// How far back undecryptable events are remembered for the above.
const BEHIND_WINDOW_SECS: u64 = 30 * 60;
const UNDECRYPTABLE_KEEP: usize = 64;
const STATE_FILE: &str = "mesh-state.json";
/// The rollback snapshots ([`Meta::history`]), kept apart: they are most
/// of the state and change only with a commit, while the rest is saved
/// for every few adverts.
const HISTORY_FILE: &str = "mesh-history.json";
const STATE_VERSION: u32 = 1;

/// Errors from the mesh group.
#[derive(Debug, thiserror::Error)]
pub enum MeshError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("state file: {0}")]
    State(String),
    #[error("mls: {0}")]
    Mls(String),
    #[error(transparent)]
    Codec(#[from] codec::CodecError),
    #[error(transparent)]
    Transport(#[from] transport::TransportError),
    #[error(transparent)]
    Proof(#[from] proof::ProofError),
    #[error("this device is not in a mesh")]
    NoMesh,
    #[error("this device is already in a mesh")]
    AlreadyInMesh,
    #[error("a membership change is waiting to be published")]
    Pending,
    #[error("invalid key package: {0}")]
    KeyPackage(String),
    #[error("invalid invitation: {0}")]
    Welcome(String),
    #[error("not allowed: {0}")]
    NotAllowed(String),
}

fn mls<E: std::fmt::Debug>(context: &'static str) -> impl FnOnce(E) -> MeshError {
    move |e| MeshError::Mls(format!("{context}: {e:?}"))
}

/// Something the caller should act on after processing input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// The roster changed. Holds the full member list (devices other than
    /// this one included, this one included too).
    Roster(Vec<PublicKey>),
    /// An app event from a member, already authenticated against the MLS
    /// sender.
    App(AppEvent),
    /// This device was removed from the mesh; its group state is gone.
    Removed,
    /// A commit this device had applied lost a convergence race and was
    /// rolled back (named by its commit digest). `own`: it was ours, and the
    /// change it made did not happen and may be retried. Not for a removal:
    /// that is made again ([`MeshGroup::removals_to_redo`]).
    /// `added`: the devices it had added (readmissions aside).
    Superseded {
        digest: [u8; 32],
        own: bool,
        added: Vec<PublicKey>,
    },
    /// A member asked to leave; committing it is pending (see
    /// [`MeshGroup::commit_pending`]).
    LeaveRequested(PublicKey),
}

/// A commit waiting for its publication to be acknowledged.
#[derive(Debug, Clone)]
pub struct Outgoing {
    /// The kind 445 event to publish to every group relay.
    pub commit: Event,
    /// Welcomes to send once the commit is acknowledged.
    pub welcomes: Vec<PendingWelcome>,
}

/// One Welcome to gift-wrap and deliver after its commit is acknowledged.
#[derive(Debug, Clone)]
pub struct PendingWelcome {
    pub invitee: PublicKey,
    pub key_package_event: EventId,
    pub welcome: Vec<u8>,
    pub relays: Vec<String>,
    /// Unix seconds after which the Welcome is not resent: the earlier of
    /// [`WELCOME_DEADLINE_SECS`] from now and the key package's expiry.
    pub deliver_until: u64,
}

/// Whether a member has shown up since it was added.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MemberState {
    /// It has sent something (an advert, a commit), or it was already a
    /// member when this device joined.
    #[default]
    Active,
    /// Added while this device was in the mesh and not heard from yet: its
    /// invitation may still be on its way.
    Pending,
    /// Not heard from [`WELCOME_DEADLINE_SECS`] after it was added: it most
    /// likely never got its invitation. Joining again from that device readmits it.
    NeverJoined,
}

/// A member as the roster shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberInfo {
    pub device: PublicKey,
    pub admin: bool,
    pub this_device: bool,
    pub state: MemberState,
}

// ---- provider ----------------------------------------------------------

#[derive(Default)]
struct Provider {
    crypto: RustCrypto,
    storage: MemoryStorage,
}

impl OpenMlsProvider for Provider {
    type CryptoProvider = RustCrypto;
    type RandProvider = RustCrypto;
    type StorageProvider = MemoryStorage;
    fn storage(&self) -> &Self::StorageProvider {
        &self.storage
    }
    fn crypto(&self) -> &Self::CryptoProvider {
        &self.crypto
    }
    fn rand(&self) -> &Self::RandProvider {
        &self.crypto
    }
}

type Dump = BTreeMap<String, String>;

fn dump(storage: &MemoryStorage) -> Dump {
    storage
        .values
        .read()
        .expect("storage lock")
        .iter()
        .map(|(k, v)| (B64.encode(k), B64.encode(v)))
        .collect()
}

fn restore(d: &Dump) -> Result<MemoryStorage, MeshError> {
    let s = MemoryStorage::default();
    {
        let mut map = s.values.write().expect("storage lock");
        for (k, v) in d {
            let k = B64
                .decode(k)
                .map_err(|_| MeshError::State("bad storage key".into()))?;
            let v = B64
                .decode(v)
                .map_err(|_| MeshError::State("bad storage value".into()))?;
            map.insert(k, v);
        }
    }
    Ok(s)
}

// ---- persisted state ---------------------------------------------------

/// One applied commit, kept while it is inside the rewind horizon.
#[derive(Serialize, Deserialize, Clone)]
struct Applied {
    /// Epoch the commit was applied on top of.
    parent_epoch: u64,
    /// Full storage before applying it.
    snapshot: Dump,
    /// SHA-256 of the commit's `MLSMessage` bytes.
    digest: [u8; 32],
    committer: [u8; 32],
    privileged: bool,
    own: bool,
    /// The devices it removed, readmissions aside.
    #[serde(default)]
    removed: Vec<[u8; 32]>,
    /// It did nothing else.
    #[serde(default)]
    only_removed: bool,
    /// The devices it added, readmissions aside.
    #[serde(default)]
    added: Vec<[u8; 32]>,
    /// The key packages it used (hex refs).
    #[serde(default)]
    used: Vec<String>,
    /// The commit itself, as [`MeshGroup::timed`].
    #[serde(default)]
    message: String,
    /// The state it was made on (`None`: from before 0.11).
    #[serde(default)]
    before: Option<branches::Before>,
}

/// A device's own published key package.
#[derive(Serialize, Deserialize, Clone)]
struct OwnKeyPackage {
    event_id: String,
    key_package_ref: String,
    /// The package as an `MLSMessage` (base64), to publish it again; empty in
    /// state written before 0.7.0 (such a package is not reused).
    #[serde(default)]
    message: String,
    /// End of its lifetime (Unix seconds); 0 when unknown.
    #[serde(default)]
    not_after: u64,
    /// Earlier events that carried the same package (republished): a
    /// Welcome names the event its inviter fetched.
    #[serde(default)]
    earlier_events: Vec<String>,
}

impl OwnKeyPackage {
    fn has_event(&self, id: &str) -> bool {
        self.event_id == id || self.earlier_events.iter().any(|e| e == id)
    }
}

/// How many earlier event ids of a republished key package are kept.
const EARLIER_KEY_PACKAGE_EVENTS: usize = 64;

/// A Welcome this device owes: it committed the Add, and the new member
/// has not been seen yet.
#[derive(Serialize, Deserialize, Clone)]
struct OwedWelcome {
    invitee: String,
    key_package_event: String,
    /// The Welcome's `MLSMessage` bytes, base64.
    welcome: String,
    relays: Vec<String>,
    deliver_until: u64,
    next_attempt: u64,
    backoff: u64,
    /// A relay accepted it at least once.
    accepted: bool,
}

/// The key packages a device had when it took the Welcome its group state
/// began with. Their private keys are gone.
#[derive(Serialize, Deserialize, Default)]
struct Spent {
    /// Their events' ids.
    events: Vec<String>,
    /// SHA-256 of that Welcome (hex).
    welcome: String,
    /// Other Welcomes for them (hex SHA-256): how often this device asked to
    /// be readmitted because of each, and when last.
    asked: BTreeMap<String, (u8, u64)>,
}

/// How often one Welcome that cannot be opened makes a device ask.
const SPENT_ASKS: u8 = 5;
/// Least time between two of those: it comes from several relays.
const SPENT_ASK_GAP_SECS: u64 = 20;

#[derive(Serialize, Deserialize, Default)]
struct Meta {
    /// The device's key package publication slot, random, kept for life.
    slot: String,
    /// MLS group id (private, never published).
    group_id: Option<String>,
    /// Published key packages whose private keys are still held.
    key_packages: Vec<OwnKeyPackage>,
    /// Group-event keys by epoch, oldest first (current included).
    epoch_keys: Vec<(u64, String)>,
    /// Routing ids this group has used, newest last.
    routing_ids: Vec<String>,
    /// Commits inside the rewind horizon, oldest first. Saved in
    /// [`HISTORY_FILE`]; read from the state file only to migrate one
    /// written before 0.8.0.
    #[serde(default, skip_serializing)]
    history: Vec<Applied>,
    /// Distinct app-event senders per epoch on the current branch.
    witnesses: BTreeMap<u64, BTreeSet<String>>,
    /// Recently seen MLS message ids.
    seen: VecDeque<String>,
    /// 445 payloads no retained key could open, and MLS messages for a
    /// future epoch: both retried after the epoch changes.
    deferred_payloads: VecDeque<String>,
    deferred_messages: VecDeque<String>,
    /// Commits of other branches near the history, saved with it.
    #[serde(skip)]
    sides: Vec<branches::Side>,
    /// `created_at` of the newest key package event built. The next one is
    /// stamped later even within the same second: relays keep one key
    /// package per slot and reject a replacement that is not newer.
    #[serde(default)]
    last_key_package_at: u64,
    /// Key package refs (hex) consumed by Adds this device applied, oldest
    /// first: a package found on a relay after its Add is refused.
    #[serde(default)]
    used_key_packages: VecDeque<String>,
    /// Members added while this device was in the mesh that have sent
    /// nothing yet, with when this device first had them in its roster.
    /// Members from before this device joined (or before this field
    /// existed) count as seen.
    #[serde(default)]
    unseen: BTreeMap<String, u64>,
    /// When each member (hex) last sent something this device read on the
    /// branch it is on (see [`MeshGroup::heard_since`]).
    #[serde(default)]
    heard_at: BTreeMap<String, u64>,
    /// Welcomes this device committed and keeps resending.
    #[serde(default)]
    owed_welcomes: Vec<OwedWelcome>,
    /// When this device reached its current epoch (Unix seconds; 0 when
    /// unknown, state from before 0.8.0).
    #[serde(default)]
    epoch_since: u64,
    /// `created_at` of recent group events no retained key opened that are
    /// newer than the current epoch, oldest first (see [`MeshGroup::behind`]).
    #[serde(default)]
    undecryptable: VecDeque<u64>,
    /// Removals this device applied, oldest first, until the device removed
    /// is added again (see [`MeshGroup::removals_to_redo`]).
    #[serde(default)]
    removals: VecDeque<Removal>,
    /// When this device applied the latest Add of each member (hex),
    /// readmissions aside.
    #[serde(default)]
    added: BTreeMap<String, u64>,
    /// When this device's current group state began (0: before this field).
    #[serde(default)]
    joined_at: u64,
    /// See [`MeshGroup::added_elsewhere`].
    #[serde(default)]
    spent: Spent,
}

/// A removal this device applied. A split can bring the removed device back:
/// the side that removed it may lose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Removal {
    device: String,
    /// Who made it (hex); the device itself when it left.
    by: String,
    /// When it was applied here.
    at: u64,
    undone: Undone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Undone {
    No,
    /// The branch it was on lost, and this device knows the one that won.
    Yes,
    /// This device's state was replaced by a readmission, and the device is
    /// a member: undone, or added again since. Members who were there know.
    Maybe,
}

#[derive(Serialize, Deserialize)]
struct Persisted {
    version: u32,
    meta: Meta,
    storage: Dump,
}

/// [`Persisted`] as written: borrows the meta instead of copying it.
#[derive(Serialize)]
struct PersistedRef<'a> {
    version: u32,
    meta: &'a Meta,
    storage: Dump,
}

#[derive(Serialize)]
struct HistoryRef<'a> {
    version: u32,
    history: &'a [Applied],
    sides: &'a [branches::Side],
}

#[derive(Deserialize)]
struct HistoryOwned {
    version: u32,
    history: Vec<Applied>,
    #[serde(default)]
    sides: Vec<branches::Side>,
}

/// Which history was last handed to a [`Snapshot`]: the digest of each
/// commit in it, and of other branches with how much was heard there.
type HistoryMark = (Vec<[u8; 32]>, Vec<([u8; 32], usize)>);

/// The highest snapshot sequence written, of the state and of the
/// history, shared by every snapshot of one group so an older one never
/// lands over a newer one.
#[derive(Debug, Default)]
struct Written {
    state: u64,
    history: u64,
}

/// The mesh state serialized for writing ([`MeshGroup::snapshot`]): made
/// under the group's lock, written (sealed, fsynced) by
/// [`Snapshot::write`] wherever the caller likes, such as a blocking
/// thread.
pub struct Snapshot {
    seq: u64,
    state: (PathBuf, Vec<u8>),
    history: Option<(PathBuf, Vec<u8>)>,
    written: std::sync::Arc<std::sync::Mutex<Written>>,
}

impl Snapshot {
    /// Write it, unless a newer snapshot already was: the history first,
    /// so a crash in between never leaves state that names commits the
    /// history lacks (an extra history entry is dropped on open).
    pub fn write(self) -> Result<(), MeshError> {
        let mut w = self
            .written
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((path, bytes)) = &self.history
            && self.seq > w.history
        {
            crate::fsutil::write_secret(path, bytes)?;
            w.history = self.seq;
        }
        if self.seq > w.state {
            crate::fsutil::write_secret(&self.state.0, &self.state.1)?;
            w.state = self.seq;
        }
        Ok(())
    }
}

// ---- the group ---------------------------------------------------------

/// One device's view of its mesh. See the module docs.
pub struct MeshGroup {
    /// When this device's last advert says it was made.
    last_advert_at: u64,
    path: PathBuf,
    keys: Keys,
    signer: SignatureKeyPair,
    provider: Provider,
    meta: Meta,
    group: Option<MlsGroup>,
    /// Snapshot taken before staging an own commit, until it is confirmed.
    pending: Option<(Dump, [u8; 32], String)>,
    /// [`MeshGroup::process`] changed something worth saving. A duplicate
    /// (catching up after a restart replays the last 15 minutes) changes
    /// nothing, and saving the whole state for each one cost a phone
    /// about 175 ms an event.
    dirty: bool,
    /// What [`MeshGroup::process`] handles was not for this device's branch.
    missed: bool,
    /// While an event is processed: when it was made.
    event_time: Option<u64>,
    /// A copy to try a message of another branch on.
    trial: bool,
    /// Every member runs its own relay: news expires (see
    /// [`crate::embed::keep_for`]) though the mesh has not switched yet.
    pub expire_news: bool,
    /// State changed that need not reach disk at once (an app message: an
    /// advert every 120 s from every member), written by
    /// [`MeshGroup::flush`] or the next save. Lost on a crash, it costs a
    /// replayed advert or two: the seen set dedups the rest, and MLS
    /// decrypts later messages from an older ratchet state.
    unsaved: std::cell::Cell<bool>,
    /// Snapshots taken so far (their sequence numbers).
    seq: std::cell::Cell<u64>,
    /// The history the newest snapshot carried (`None`: write it next).
    history_mark: std::cell::RefCell<Option<HistoryMark>>,
    written: std::sync::Arc<std::sync::Mutex<Written>>,
}

impl std::fmt::Debug for MeshGroup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MeshGroup")
            .field("device", &self.keys.public_key().to_hex())
            .field("epoch", &self.epoch())
            .finish_non_exhaustive()
    }
}

fn leaf_signer(identity: &Identity) -> SignatureKeyPair {
    use hkdf::Hkdf;
    let secret = identity.keys().secret_key().secret_bytes();
    let hk = Hkdf::<Sha256>::new(Some(b"noscat"), &secret);
    let mut seed = [0u8; 32];
    hk.expand(MLS_DERIVE_INFO, &mut seed)
        .expect("32 bytes is a valid length");
    let signing = ed25519_dalek::SigningKey::from_bytes(&seed);
    SignatureKeyPair::from_raw(
        SignatureScheme::ED25519,
        signing.to_bytes().to_vec(),
        signing.verifying_key().to_bytes().to_vec(),
    )
}

fn cs_id() -> u16 {
    CIPHERSUITE as u16
}

fn scheme_id() -> u16 {
    CIPHERSUITE.signature_algorithm() as u16
}

fn capabilities() -> Capabilities {
    Capabilities::new(
        None,
        Some(&[CIPHERSUITE]),
        Some(&[ExtensionType::AppDataDictionary]),
        Some(&[ProposalType::AppDataUpdate, ProposalType::SelfRemove]),
        Some(&[CredentialType::Basic]),
    )
}

use crate::unix_now as now_secs;

fn sha256(b: &[u8]) -> [u8; 32] {
    Sha256::digest(b).into()
}

fn xonly(pk: &PublicKey) -> [u8; 32] {
    pk.to_bytes()
}

fn identity_of(credential: &Credential) -> Option<[u8; 32]> {
    let basic = BasicCredential::try_from(credential.clone()).ok()?;
    let id: [u8; 32] = basic.identity().try_into().ok()?;
    PublicKey::from_slice(&id).ok()?;
    Some(id)
}

fn dict_of_leaf(leaf: &LeafNode) -> Option<&AppDataDictionary> {
    leaf.extensions()
        .app_data_dictionary()
        .map(AppDataDictionaryExtension::dictionary)
}

/// Check one member leaf: valid Marmot identity, a valid proof for its
/// signature key, support for every component the group requires.
fn check_leaf(leaf: &LeafNode, required: &BTreeSet<u16>) -> Result<[u8; 32], String> {
    let id = identity_of(leaf.credential()).ok_or("credential is not a 32-byte x-only key")?;
    let dict = dict_of_leaf(leaf).ok_or("leaf has no app_data_dictionary")?;
    let supported = dict
        .get(&codec::APP_COMPONENTS)
        .ok_or("leaf has no app_components list")
        .and_then(|b| codec::decode_components(b).map_err(|_| "bad app_components list"))?;
    if !supported.contains(&codec::IDENTITY_PROOF) {
        return Err("leaf does not advertise 0x8009".into());
    }
    if let Some(missing) = required.iter().find(|c| !supported.contains(c)) {
        return Err(format!(
            "leaf does not support required component {missing:#06x}"
        ));
    }
    let p = dict
        .get(&codec::IDENTITY_PROOF)
        .ok_or("leaf has no identity proof")?;
    proof::verify(
        p,
        &id,
        cs_id(),
        scheme_id(),
        leaf.signature_key().as_slice(),
    )
    .map_err(|e| e.to_string())?;
    Ok(id)
}

/// Group-level state decoded from the `GroupContext`.
struct GroupState {
    required: BTreeSet<u16>,
    admins: BTreeSet<[u8; 32]>,
    routing: Routing,
    name: String,
    private: bool,
    built_in: bool,
    /// `noscat.stun.v1`, empty when absent.
    stun: Vec<String>,
}

fn group_state(group: &MlsGroup) -> Result<GroupState, String> {
    let dict = group
        .extensions()
        .app_data_dictionary()
        .map(AppDataDictionaryExtension::dictionary)
        .ok_or("group has no app_data_dictionary")?;
    let get = |id: u16| dict.get(&id).ok_or(format!("group has no {id:#06x} state"));
    let required =
        codec::decode_components(get(codec::APP_COMPONENTS)?).map_err(|e| e.to_string())?;
    for c in [codec::ADMIN_POLICY, codec::IDENTITY_PROOF] {
        if !required.contains(&c) {
            return Err(format!("group does not require {c:#06x}"));
        }
    }
    let admins = codec::decode_admins(get(codec::ADMIN_POLICY)?).map_err(|e| e.to_string())?;
    let routing = codec::decode_routing(get(codec::NOSTR_ROUTING)?).map_err(|e| e.to_string())?;
    if let Some(l) = dict.get(&codec::LIFECYCLE)
        && !codec::decode_lifecycle(l).map_err(|e| e.to_string())?
    {
        return Err("group is disbanded".into());
    }
    let name = match dict.get(&codec::NOSCAT_MESH) {
        Some(b) => codec::decode_mesh(b).map_err(|e| e.to_string())?,
        None => String::new(),
    };
    Ok(GroupState {
        required,
        admins,
        routing,
        name,
        private: dict.get(&codec::NOSCAT_PRIVATE).is_some(),
        built_in: dict.get(&codec::NOSCAT_BUILT_IN).is_some(),
        stun: match dict.get(&codec::NOSCAT_STUN) {
            Some(b) => codec::decode_stun(b).map_err(|e| e.to_string())?,
            None => Vec::new(),
        },
    })
}

/// Validate a resulting epoch: group state decodes, every leaf is valid,
/// every admin still has a leaf.
fn check_group(group: &MlsGroup) -> Result<GroupState, String> {
    let st = group_state(group)?;
    let mut accounts = BTreeSet::new();
    for m in group.members() {
        let leaf = group
            .public_group()
            .leaf(m.index)
            .ok_or("member without a leaf")?;
        accounts.insert(check_leaf(leaf, &st.required)?);
    }
    if let Some(a) = st.admins.iter().find(|a| !accounts.contains(*a)) {
        return Err(format!("admin {} has no leaf", hex::encode(a)));
    }
    Ok(st)
}

/// Validate one `AppDataUpdate` against the parent state: the bytes of every
/// component noscat understands must decode, and required components can
/// not be removed. Unknown components are opaque data.
fn check_app_data_update(
    update: &AppDataUpdateProposal,
    required: &BTreeSet<u16>,
) -> Result<(), String> {
    let id = update.component_id();
    let data = match update.operation() {
        AppDataUpdateOperation::Update(b) => b.as_slice(),
        AppDataUpdateOperation::Remove => {
            if required.contains(&id)
                || [
                    codec::ADMIN_POLICY,
                    codec::LIFECYCLE,
                    codec::APP_COMPONENTS,
                    codec::NOSCAT_BUILT_IN,
                ]
                .contains(&id)
            {
                return Err(format!("cannot remove {id:#06x}"));
            }
            return Ok(());
        }
    };
    let r = match id {
        codec::APP_COMPONENTS => codec::decode_components(data)
            .map(|ids| {
                if ids.contains(&codec::ADMIN_POLICY) && ids.contains(&codec::IDENTITY_PROOF) {
                    Ok(())
                } else {
                    Err(codec::CodecError("mandatory components dropped".into()))
                }
            })
            .and_then(|r| r),
        codec::ADMIN_POLICY => codec::decode_admins(data).map(|_| ()),
        codec::NOSTR_ROUTING => codec::decode_routing(data).map(|_| ()),
        codec::LIFECYCLE => match codec::decode_lifecycle(data) {
            Ok(true) => Ok(()),
            Ok(false) => Err(codec::CodecError(
                "noscat does not support disbanding".into(),
            )),
            Err(e) => Err(e),
        },
        codec::NOSCAT_MESH => codec::decode_mesh(data).map(|_| ()),
        codec::NOSCAT_PRIVATE => codec::validate_private(data),
        codec::NOSCAT_BUILT_IN => codec::validate_built_in(data),
        codec::NOSCAT_STUN => codec::decode_stun(data).map(|_| ()),
        codec::GROUP_PROFILE => codec::validate_group_profile(data),
        codec::IDENTITY_PROOF | codec::SAFE_AAD => {
            Err(codec::CodecError("not a GroupContext component".into()))
        }
        _ => Ok(()),
    };
    r.map_err(|e| e.to_string())
}

/// The key packages a commit adds: (ref, Marmot identity) for each.
fn added_by(staged: &StagedCommit, crypto: &RustCrypto) -> Vec<([u8; 32], Option<[u8; 32]>)> {
    staged
        .add_proposals()
        .filter_map(|q| {
            let kp = q.add_proposal().key_package();
            let r: [u8; 32] = kp.hash_ref(crypto).ok()?.as_slice().try_into().ok()?;
            Some((r, identity_of(kp.leaf_node().credential())))
        })
        .collect()
}

/// What a commit does to the membership.
#[derive(Default)]
struct Moves {
    /// Removed, or let leave, readmissions aside.
    removed: Vec<[u8; 32]>,
    only_removed: bool,
    /// Added, readmissions aside.
    added: Vec<[u8; 32]>,
}

impl Moves {
    fn of(g: &MlsGroup, staged: &StagedCommit, adds: &[([u8; 32], Option<[u8; 32]>)]) -> Self {
        let mut out = Self {
            only_removed: true,
            ..Self::default()
        };
        for q in staged.queued_proposals() {
            let leaf = match (q.proposal(), q.sender()) {
                (Proposal::Remove(r), _) => r.removed(),
                (Proposal::SelfRemove, Sender::Member(leaf)) => *leaf,
                _ => {
                    out.only_removed = false;
                    continue;
                }
            };
            let Some(id) = g.member_at(leaf).and_then(|m| identity_of(&m.credential)) else {
                continue;
            };
            if !adds.iter().any(|(_, a)| *a == Some(id)) {
                out.removed.push(id);
            }
        }
        let members: Vec<_> = g
            .members()
            .filter_map(|m| identity_of(&m.credential))
            .collect();
        out.added = adds
            .iter()
            .filter_map(|(_, id)| *id)
            .filter(|id| !members.contains(id))
            .collect();
        out
    }
}

/// Classify a commit: ordinary (`false`: a pure self-update, or only
/// `SelfRemove` proposals) or privileged (`true`: needs an admin). Own and
/// received commits are classified alike, or a branch race reads the
/// same commit differently on each side.
fn is_privileged(staged: &StagedCommit) -> bool {
    staged
        .queued_proposals()
        .any(|p| !matches!(p.proposal(), Proposal::SelfRemove))
}

impl MeshGroup {
    /// Open (or create) the mesh state for `identity` in `dir`.
    pub fn open(dir: &Path, identity: &Identity) -> Result<Self, MeshError> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join(STATE_FILE);
        let (meta, storage) = if path.exists() {
            let p: Persisted = serde_json::from_slice(&crate::fsutil::read_secret(&path)?)
                .map_err(|e| MeshError::State(e.to_string()))?;
            if p.version != STATE_VERSION {
                return Err(MeshError::State(format!(
                    "unsupported state version {}",
                    p.version
                )));
            }
            let mut meta = p.meta;
            // The history file, or (state from before 0.8.0) the history
            // inside the state file, written to its own file next save.
            let history_path = dir.join(HISTORY_FILE);
            if history_path.exists() {
                let h: HistoryOwned =
                    serde_json::from_slice(&crate::fsutil::read_secret(&history_path)?)
                        .map_err(|e| MeshError::State(e.to_string()))?;
                if h.version != STATE_VERSION {
                    return Err(MeshError::State(format!(
                        "unsupported history version {}",
                        h.version
                    )));
                }
                meta.history = h.history;
                meta.sides = h.sides;
            }
            (meta, restore(&p.storage)?)
        } else {
            let mut slot = [0u8; 32];
            rand::RngCore::fill_bytes(&mut rand::rng(), &mut slot);
            (
                Meta {
                    slot: hex::encode(slot),
                    ..Meta::default()
                },
                MemoryStorage::default(),
            )
        };
        let provider = Provider {
            crypto: RustCrypto::default(),
            storage,
        };
        let group = match &meta.group_id {
            Some(gid) => MlsGroup::load(
                provider.storage(),
                &GroupId::from_slice(
                    &hex::decode(gid).map_err(|_| MeshError::State("bad group id".into()))?,
                ),
            )
            .map_err(mls("load group"))?,
            None => None,
        };
        let me = Self {
            path,
            keys: identity.keys().clone(),
            signer: leaf_signer(identity),
            provider,
            meta,
            group,
            pending: None,
            dirty: false,
            missed: false,
            event_time: None,
            last_advert_at: 0,
            trial: false,
            expire_news: false,
            unsaved: std::cell::Cell::new(false),
            seq: std::cell::Cell::new(0),
            history_mark: std::cell::RefCell::new(None),
            written: std::sync::Arc::default(),
        };
        let mut me = me;
        // A crash between writing the history and the state can leave a
        // history entry for a commit the state never reached.
        if let Some(epoch) = me.epoch() {
            me.meta.history.retain(|a| a.parent_epoch < epoch);
            // Not known from before 0.11. It was in by now.
            if me.meta.joined_at == 0 {
                me.meta.joined_at = now_secs();
            }
        }
        me.save()?;
        Ok(me)
    }

    fn save(&self) -> Result<(), MeshError> {
        self.snapshot()?.write()
    }

    /// Serialize the state for [`Snapshot::write`] (and the history, when
    /// it changed since the last snapshot). Clears the unsaved mark: on a
    /// failed write, call [`Self::mark_unsaved`].
    pub fn snapshot(&self) -> Result<Snapshot, MeshError> {
        let state = serde_json::to_vec(&PersistedRef {
            version: STATE_VERSION,
            meta: &self.meta,
            storage: dump(&self.provider.storage),
        })
        .map_err(|e| MeshError::State(e.to_string()))?;
        let mark: HistoryMark = (
            self.meta.history.iter().map(|a| a.digest).collect(),
            self.meta
                .sides
                .iter()
                .map(|s| (s.applied.digest, s.size()))
                .collect(),
        );
        let history = if self.history_mark.borrow().as_ref() == Some(&mark) {
            None
        } else {
            let bytes = serde_json::to_vec(&HistoryRef {
                version: STATE_VERSION,
                history: &self.meta.history,
                sides: &self.meta.sides,
            })
            .map_err(|e| MeshError::State(e.to_string()))?;
            *self.history_mark.borrow_mut() = Some(mark);
            Some((self.path.with_file_name(HISTORY_FILE), bytes))
        };
        let seq = self.seq.get() + 1;
        self.seq.set(seq);
        self.unsaved.set(false);
        Ok(Snapshot {
            seq,
            state: (self.path.clone(), state),
            history,
            written: self.written.clone(),
        })
    }

    /// A snapshot did not reach disk: the next [`Self::flush`] writes
    /// everything again.
    pub fn mark_unsaved(&self) {
        self.unsaved.set(true);
        *self.history_mark.borrow_mut() = None;
    }

    /// Whether state is waiting for [`Self::flush`].
    #[must_use]
    pub fn has_unsaved(&self) -> bool {
        self.unsaved.get()
    }

    /// Write state that [`MeshGroup::process`] left unsaved (call it now
    /// and then, and before shutting down).
    pub fn flush(&self) -> Result<(), MeshError> {
        if self.unsaved.get() {
            self.save()
        } else {
            Ok(())
        }
    }

    /// This device.
    #[must_use]
    pub fn device(&self) -> PublicKey {
        self.keys.public_key()
    }

    /// Whether this device is in a mesh.
    #[must_use]
    pub fn in_mesh(&self) -> bool {
        self.group.is_some()
    }

    /// Current epoch, if in a mesh.
    #[must_use]
    pub fn epoch(&self) -> Option<u64> {
        self.group.as_ref().map(|g| g.epoch().as_u64())
    }

    fn group(&self) -> Result<&MlsGroup, MeshError> {
        self.group.as_ref().ok_or(MeshError::NoMesh)
    }

    /// The mesh name ("" when unnamed).
    pub fn name(&self) -> Result<String, MeshError> {
        group_state(self.group()?)
            .map(|s| s.name)
            .map_err(MeshError::Mls)
    }

    /// Relays the group publishes to.
    pub fn relays(&self) -> Result<Vec<String>, MeshError> {
        group_state(self.group()?)
            .map(|s| s.routing.relays)
            .map_err(MeshError::Mls)
    }

    /// Whether the mesh is private (`noscat.private.v1`). False outside a
    /// mesh.
    #[must_use]
    pub fn is_private(&self) -> bool {
        self.group()
            .ok()
            .and_then(|g| group_state(g).ok())
            .is_some_and(|s| s.private)
    }

    /// The mesh's STUN servers (`noscat.stun.v1`); empty when it lists none
    /// or outside a mesh.
    #[must_use]
    pub fn stun(&self) -> Vec<String> {
        self.group()
            .ok()
            .and_then(|g| group_state(g).ok())
            .map(|s| s.stun)
            .unwrap_or_default()
    }

    /// Replace the mesh's STUN servers (admins only): `ip:port` entries, no
    /// hostnames, at most 8. An empty list removes them (shared meshes then
    /// use public STUN servers, private meshes none).
    pub fn set_stun(&mut self, servers: &[String]) -> Result<Outgoing, MeshError> {
        let st = self.require_admin()?;
        let servers = codec::stun_list(servers)?;
        if servers == st.stun {
            return Err(MeshError::NotAllowed(
                "the mesh already uses exactly these STUN servers".into(),
            ));
        }
        let update = if servers.is_empty() {
            AppDataUpdateProposal::remove(codec::NOSCAT_STUN)
        } else {
            AppDataUpdateProposal::update(codec::NOSCAT_STUN, codec::encode_stun(&servers))
        };
        let (commit, _) = self.stage_own(
            Vec::new(),
            Vec::new(),
            vec![Proposal::AppDataUpdate(Box::new(update))],
        )?;
        Ok(Outgoing {
            commit,
            welcomes: Vec::new(),
        })
    }

    /// Replace the mesh's relays (admins only). The routing id stays, so
    /// members keep their subscriptions; they pick up the new relays when
    /// they apply the commit. Publish the commit to the old and new relays
    /// both, then [`Self::confirm`].
    pub fn set_relays(&mut self, relays: &[String]) -> Result<Outgoing, MeshError> {
        let st = self.require_admin()?;
        let routing = Routing::new(st.routing.nostr_group_id, relays)?;
        if routing.relays == st.routing.relays {
            return Err(MeshError::NotAllowed(
                "the mesh already uses exactly these relays".into(),
            ));
        }
        let updates = vec![Proposal::AppDataUpdate(Box::new(
            AppDataUpdateProposal::update(codec::NOSTR_ROUTING, codec::encode_routing(&routing)),
        ))];
        let (commit, _) = self.stage_own(Vec::new(), Vec::new(), updates)?;
        Ok(Outgoing {
            commit,
            welcomes: Vec::new(),
        })
    }

    /// Whether the mesh's devices are its relays
    /// (`noscat.built-in-relays.v1`). False outside a mesh.
    #[must_use]
    pub fn built_in(&self) -> bool {
        self.group()
            .ok()
            .and_then(|g| group_state(g).ok())
            .is_some_and(|s| s.built_in)
    }

    /// Switch to built-in relays, for good (admins only).
    pub fn set_built_in(&mut self) -> Result<Outgoing, MeshError> {
        let st = self.require_admin()?;
        if st.built_in {
            return Err(MeshError::NotAllowed(
                "the mesh already uses its devices as relays".into(),
            ));
        }
        let update = AppDataUpdateProposal::update(codec::NOSCAT_BUILT_IN, Vec::new());
        let (commit, _) = self.stage_own(
            Vec::new(),
            Vec::new(),
            vec![Proposal::AppDataUpdate(Box::new(update))],
        )?;
        Ok(Outgoing {
            commit,
            welcomes: Vec::new(),
        })
    }

    /// Make the mesh private or shared (admins only).
    pub fn set_private(&mut self, private: bool) -> Result<Outgoing, MeshError> {
        let st = self.require_admin()?;
        if st.private == private {
            return Err(MeshError::NotAllowed(
                if private {
                    "the mesh is already private"
                } else {
                    "the mesh is already shared"
                }
                .into(),
            ));
        }
        let update = if private {
            AppDataUpdateProposal::update(codec::NOSCAT_PRIVATE, Vec::new())
        } else {
            AppDataUpdateProposal::remove(codec::NOSCAT_PRIVATE)
        };
        let (commit, _) = self.stage_own(
            Vec::new(),
            Vec::new(),
            vec![Proposal::AppDataUpdate(Box::new(update))],
        )?;
        Ok(Outgoing {
            commit,
            welcomes: Vec::new(),
        })
    }

    /// Routing ids to subscribe to (`#h`), newest last. Older ones stay
    /// while their epochs may still produce traffic.
    #[must_use]
    pub fn routing_ids(&self) -> Vec<[u8; 32]> {
        self.meta
            .routing_ids
            .iter()
            .filter_map(|h| hex::decode(h).ok()?.try_into().ok())
            .collect()
    }

    /// The roster: every member device, with admin flags.
    pub fn members(&self) -> Result<Vec<MemberInfo>, MeshError> {
        let g = self.group()?;
        let st = group_state(g).map_err(MeshError::Mls)?;
        let me = xonly(&self.device());
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for m in g.members() {
            let Some(id) = identity_of(&m.credential) else {
                continue;
            };
            if !seen.insert(id) {
                continue;
            }
            let Ok(device) = PublicKey::from_slice(&id) else {
                continue;
            };
            out.push(MemberInfo {
                device,
                admin: st.admins.contains(&id),
                this_device: id == me,
                state: self.member_state(&id),
            });
        }
        Ok(out)
    }

    fn member_state(&self, id: &[u8; 32]) -> MemberState {
        match self.meta.unseen.get(&hex::encode(id)) {
            None => MemberState::Active,
            Some(at) if now_secs() > at.saturating_add(WELCOME_DEADLINE_SECS) => {
                MemberState::NeverJoined
            }
            Some(_) => MemberState::Pending,
        }
    }

    fn roster(&self) -> Vec<PublicKey> {
        self.members()
            .map(|m| m.into_iter().map(|m| m.device).collect())
            .unwrap_or_default()
    }

    fn leaf_extensions(&self) -> Result<Extensions<LeafNode>, MeshError> {
        let mut dict = AppDataDictionary::new();
        dict.insert(
            codec::APP_COMPONENTS,
            codec::encode_components(&codec::SUPPORTED_COMPONENTS.into_iter().collect()),
        );
        dict.insert(codec::SAFE_AAD, codec::encode_components(&BTreeSet::new()));
        let p = proof::sign(
            &self.keys,
            now_secs(),
            cs_id(),
            scheme_id(),
            self.signer.public(),
        );
        dict.insert(codec::IDENTITY_PROOF, p.to_vec());
        Extensions::from_vec(vec![Extension::AppDataDictionary(
            AppDataDictionaryExtension::new(dict),
        )])
        .map_err(mls("leaf extensions"))
    }

    fn credential(&self) -> CredentialWithKey {
        CredentialWithKey {
            credential: BasicCredential::new(xonly(&self.device()).to_vec()).into(),
            signature_key: self.signer.public().into(),
        }
    }

    fn group_event_key(group: &MlsGroup, crypto: &RustCrypto) -> Result<[u8; 32], MeshError> {
        let s = group
            .export_secret(crypto, EXPORTER_LABEL, EXPORTER_CONTEXT, 32)
            .map_err(mls("exporter"))?;
        s.as_slice()
            .try_into()
            .map_err(|_| MeshError::Mls("exporter length".into()))
    }

    /// Record the current epoch's key and routing id after any epoch change.
    fn note_epoch(&mut self) -> Result<(), MeshError> {
        let g = self.group()?;
        let epoch = g.epoch().as_u64();
        let key = Self::group_event_key(g, &self.provider.crypto)?;
        let routing = group_state(g).map_err(MeshError::Mls)?.routing;
        if self.meta.epoch_keys.last().map(|(e, _)| *e) != Some(epoch) {
            self.meta.epoch_since = now_secs();
            self.meta.undecryptable.clear();
        }
        self.meta
            .epoch_keys
            .retain(|(e, _)| *e < epoch && epoch - *e <= MAX_REWIND);
        self.meta.epoch_keys.push((epoch, hex::encode(key)));
        let h = hex::encode(routing.nostr_group_id);
        if self.meta.routing_ids.last() != Some(&h) {
            self.meta.routing_ids.retain(|x| *x != h);
            self.meta.routing_ids.push(h);
            let keep = self.meta.routing_ids.len().saturating_sub(4);
            self.meta.routing_ids.drain(..keep);
        }
        let roster: BTreeSet<String> = self.roster().iter().map(|d| d.to_hex()).collect();
        self.meta.unseen.retain(|d, _| roster.contains(d));
        self.meta.heard_at.retain(|d, _| roster.contains(d));
        let unseen = &self.meta.unseen;
        self.meta
            .owed_welcomes
            .retain(|w| unseen.contains_key(&w.invitee));
        if self.trial {
            return Ok(());
        }
        let floor = epoch.saturating_sub(MAX_REWIND);
        self.meta.witnesses.retain(|e, _| *e >= floor);
        self.meta
            .history
            .retain(|a| a.parent_epoch + MAX_REWIND >= epoch);
        Ok(())
    }

    fn current_key(&self) -> Result<[u8; 32], MeshError> {
        let (_, k) = self.meta.epoch_keys.last().ok_or(MeshError::NoMesh)?;
        let mut out = [0u8; 32];
        hex::decode_to_slice(k, &mut out).map_err(|_| MeshError::State("bad epoch key".into()))?;
        Ok(out)
    }

    fn current_routing_id(&self) -> Result<[u8; 32], MeshError> {
        Ok(group_state(self.group()?)
            .map_err(MeshError::Mls)?
            .routing
            .nostr_group_id)
    }

    // ---- creating and joining ------------------------------------------

    /// Create a one-device mesh named `name`, routed over `relays`.
    /// `built_in`: its devices are its relays from the start.
    pub fn create(
        &mut self,
        name: &str,
        relays: &[String],
        built_in: bool,
    ) -> Result<(), MeshError> {
        if self.group.is_some() {
            return Err(MeshError::AlreadyInMesh);
        }
        let mut rid = [0u8; 32];
        let mut gid = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rand::rng(), &mut rid);
        rand::RngCore::fill_bytes(&mut rand::rng(), &mut gid);
        let routing = Routing::new(rid, relays)?;
        let mut dict = AppDataDictionary::new();
        dict.insert(
            codec::APP_COMPONENTS,
            codec::encode_components(&codec::REQUIRED_COMPONENTS.into_iter().collect()),
        );
        dict.insert(
            codec::ADMIN_POLICY,
            codec::encode_admins(&[xonly(&self.device())].into()),
        );
        dict.insert(codec::NOSTR_ROUTING, codec::encode_routing(&routing));
        dict.insert(codec::LIFECYCLE, codec::LIFECYCLE_ACTIVE.to_vec());
        dict.insert(codec::NOSCAT_MESH, codec::encode_mesh(name)?);
        if built_in {
            dict.insert(codec::NOSCAT_BUILT_IN, Vec::new());
        }
        let ctx = Extensions::from_vec(vec![
            Extension::RequiredCapabilities(RequiredCapabilitiesExtension::new(
                &[ExtensionType::AppDataDictionary],
                &[ProposalType::AppDataUpdate],
                &[],
            )),
            Extension::AppDataDictionary(AppDataDictionaryExtension::new(dict)),
        ])
        .map_err(mls("group extensions"))?;
        let config = MlsGroupCreateConfig::builder()
            .ciphersuite(CIPHERSUITE)
            .capabilities(capabilities())
            .with_leaf_node_extensions(self.leaf_extensions()?)
            .map_err(mls("leaf extensions"))?
            .with_group_context_extensions(ctx)
            .wire_format_policy(PURE_PLAINTEXT_WIRE_FORMAT_POLICY)
            .use_ratchet_tree_extension(true)
            .max_past_epochs(MAX_REWIND_EPOCHS)
            .build();
        let group = MlsGroup::new_with_group_id(
            &self.provider,
            &self.signer,
            &config,
            GroupId::from_slice(&gid),
            self.credential(),
        )
        .map_err(mls("create group"))?;
        check_group(&group).map_err(MeshError::Mls)?;
        self.meta.group_id = Some(hex::encode(gid));
        self.group = Some(group);
        self.meta.joined_at = now_secs();
        self.note_epoch()?;
        self.save()
    }

    /// A signed kind 30443 key package event for this device's slot, newer
    /// than the last one. It carries the current package again while that
    /// has [`KEY_PACKAGE_REUSE_MARGIN_SECS`] to live, else a fresh one. A
    /// device publishes at every start and again in `join`; minting each
    /// time would push out (with only two kept) the very package an inviter
    /// used while it was stopped, whose Welcome is still being resent. The
    /// private key stays in local state until this device joins a mesh or
    /// the package is replaced.
    pub fn key_package_event(&mut self) -> Result<Event, MeshError> {
        let reuse = self
            .meta
            .key_packages
            .last()
            .filter(|k| {
                !k.message.is_empty()
                    && k.not_after > now_secs().saturating_add(KEY_PACKAGE_REUSE_MARGIN_SECS)
            })
            .and_then(|k| {
                Some((
                    B64.decode(&k.message).ok()?,
                    hex::decode(&k.key_package_ref).ok()?,
                ))
            });
        let (bytes, kp_ref, fresh) = match reuse {
            Some((bytes, r)) => (bytes, r, None),
            None => {
                let bundle = KeyPackage::builder()
                    .key_package_lifetime(Lifetime::new(KEY_PACKAGE_LIFETIME_SECS))
                    .leaf_node_capabilities(capabilities())
                    .leaf_node_extensions(self.leaf_extensions()?)
                    .mark_as_last_resort()
                    .build(CIPHERSUITE, &self.provider, &self.signer, self.credential())
                    .map_err(mls("key package"))?;
                let kp = bundle.key_package().clone();
                let not_after = kp.life_time().not_after();
                let kp_ref = kp
                    .hash_ref(&self.provider.crypto)
                    .map_err(mls("key package ref"))?;
                let msg: MlsMessageOut = kp.into();
                let bytes = msg
                    .tls_serialize_detached()
                    .map_err(mls("serialize key package"))?;
                (bytes, kp_ref.as_slice().to_vec(), Some(not_after))
            }
        };
        let mut slot = [0u8; 32];
        hex::decode_to_slice(&self.meta.slot, &mut slot)
            .map_err(|_| MeshError::State("bad slot".into()))?;
        let mut components: Vec<u16> = codec::SUPPORTED_COMPONENTS
            .into_iter()
            .filter(|c| *c >= codec::FIRST_APP_COMPONENT)
            .collect();
        components.sort_unstable();
        let at = Timestamp::now()
            .as_secs()
            .max(self.meta.last_key_package_at + 1);
        self.meta.last_key_package_at = at;
        let ev = transport::key_package_event(
            &self.keys,
            &bytes,
            &KeyPackageTags {
                slot: &slot,
                key_package_ref: &kp_ref,
                ciphersuite: cs_id(),
                extensions: &[u16::from(ExtensionType::AppDataDictionary)],
                proposals: &[
                    u16::from(ProposalType::AppDataUpdate),
                    u16::from(ProposalType::SelfRemove),
                ],
                components: &components,
            },
            Timestamp::from_secs(at),
        )?;
        let Some(not_after) = fresh else {
            if let Some(k) = self.meta.key_packages.last_mut() {
                let old = std::mem::replace(&mut k.event_id, ev.id.to_hex());
                k.earlier_events.push(old);
                if k.earlier_events.len() > EARLIER_KEY_PACKAGE_EVENTS {
                    k.earlier_events.remove(0);
                }
            }
            self.save()?;
            return Ok(ev);
        };
        // Keep the newest two: an inviter may still hold the previous one.
        self.meta.key_packages.push(OwnKeyPackage {
            event_id: ev.id.to_hex(),
            key_package_ref: hex::encode(&kp_ref),
            message: B64.encode(&bytes),
            not_after,
            earlier_events: Vec::new(),
        });
        while self.meta.key_packages.len() > 2 {
            let old = self.meta.key_packages.remove(0);
            if let Some(r) = key_package_ref(&old.key_package_ref) {
                let _ = self.provider.storage.delete_key_package(&r);
            }
        }
        self.save()?;
        Ok(ev)
    }

    /// Validate a member-to-be's key package event; returns the device and
    /// the decoded package.
    fn validate_key_package(&self, event: &Event) -> Result<(PublicKey, KeyPackage), MeshError> {
        let env = transport::open_key_package_event(event)?;
        let msg = MlsMessageIn::tls_deserialize_exact(&env.mls_bytes)
            .map_err(|_| MeshError::KeyPackage("content is not an MLSMessage".into()))?;
        let MlsMessageBodyIn::KeyPackage(kp_in) = msg.extract() else {
            return Err(MeshError::KeyPackage("not a key package message".into()));
        };
        let kp = kp_in
            .validate(&self.provider.crypto, ProtocolVersion::Mls10)
            .map_err(|e| MeshError::KeyPackage(format!("{e:?}")))?;
        if kp.ciphersuite() != CIPHERSUITE {
            return Err(MeshError::KeyPackage("unsupported ciphersuite".into()));
        }
        let r = kp
            .hash_ref(&self.provider.crypto)
            .map_err(mls("key package ref"))?;
        if r.as_slice() != env.key_package_ref.as_slice() {
            return Err(MeshError::KeyPackage(
                "i tag does not match the package".into(),
            ));
        }
        let lt = kp.life_time();
        if lt.not_after().saturating_sub(lt.not_before()) > MAX_KEY_PACKAGE_RANGE_SECS {
            return Err(MeshError::KeyPackage("lifetime range too long".into()));
        }
        let required = match &self.group {
            Some(g) => group_state(g).map_err(MeshError::Mls)?.required,
            None => codec::REQUIRED_COMPONENTS.into_iter().collect(),
        };
        let id = check_leaf(kp.leaf_node(), &required).map_err(MeshError::KeyPackage)?;
        if id != xonly(&event.pubkey) {
            return Err(MeshError::KeyPackage(
                "author is not the credential identity".into(),
            ));
        }
        Ok((event.pubkey, kp))
    }

    // ---- membership changes (admin) ------------------------------------

    fn require_admin(&self) -> Result<GroupState, MeshError> {
        let st = group_state(self.group()?).map_err(MeshError::Mls)?;
        if !st.admins.contains(&xonly(&self.device())) {
            return Err(MeshError::NotAllowed(
                "this device is not an admin of the mesh".into(),
            ));
        }
        if self.pending.is_some() {
            return Err(MeshError::Pending);
        }
        Ok(st)
    }

    /// Add devices from their key package events. Every added device
    /// becomes an admin. Publish `commit`, then call [`Self::confirm`].
    pub fn add(&mut self, key_packages: &[Event]) -> Result<Outgoing, MeshError> {
        let st = self.require_admin()?;
        let mut kps = Vec::new();
        let mut added = Vec::new();
        let mut admins = st.admins.clone();
        for ev in key_packages {
            let (device, kp) = self.validate_key_package(ev)?;
            if self.roster().contains(&device) {
                return Err(MeshError::NotAllowed(format!(
                    "{} is already a member",
                    device.to_hex()
                )));
            }
            if st.built_in && !names_built_in(ev) {
                return Err(MeshError::NotAllowed("that device has an older Noscat, which needs relays this mesh no longer uses: update it first".into()));
            }
            let r = kp
                .hash_ref(&self.provider.crypto)
                .map_err(mls("key package ref"))?;
            if self
                .meta
                .used_key_packages
                .contains(&hex::encode(r.as_slice()))
            {
                return Err(MeshError::KeyPackage(
                    "already used to join this mesh; the device must publish a fresh one (noscat join)".into(),
                ));
            }
            let until = now_secs()
                .saturating_add(WELCOME_DEADLINE_SECS)
                .min(kp.life_time().not_after());
            admins.insert(xonly(&device));
            added.push((device, ev.id, until));
            kps.push(kp);
        }
        if kps.is_empty() {
            return Err(MeshError::NotAllowed("nothing to add".into()));
        }
        let updates = vec![Proposal::AppDataUpdate(Box::new(
            AppDataUpdateProposal::update(codec::ADMIN_POLICY, codec::encode_admins(&admins)),
        ))];
        let (commit, welcome) = self.stage_own(kps, Vec::new(), updates)?;
        let welcome = welcome.ok_or_else(|| MeshError::Mls("add produced no Welcome".into()))?;
        let wbytes = welcome
            .tls_serialize_detached()
            .map_err(mls("serialize welcome"))?;
        Ok(Outgoing {
            commit,
            welcomes: added
                .into_iter()
                .map(|(invitee, kp_event, deliver_until)| PendingWelcome {
                    invitee,
                    key_package_event: kp_event,
                    welcome: wbytes.clone(),
                    relays: st.routing.relays.clone(),
                    deliver_until,
                })
                .collect(),
        })
    }

    /// Remove devices (and their admin entries).
    pub fn remove(&mut self, devices: &[PublicKey]) -> Result<Outgoing, MeshError> {
        let st = self.require_admin()?;
        let g = self.group()?;
        let gone: BTreeSet<[u8; 32]> = devices.iter().map(xonly).collect();
        if gone.contains(&xonly(&self.device())) {
            return Err(MeshError::NotAllowed(
                "use leave to remove this device".into(),
            ));
        }
        let leaves: Vec<LeafNodeIndex> = g
            .members()
            .filter(|m| identity_of(&m.credential).is_some_and(|id| gone.contains(&id)))
            .map(|m| m.index)
            .collect();
        if leaves.is_empty() {
            return Err(MeshError::NotAllowed("not a member".into()));
        }
        let admins: BTreeSet<[u8; 32]> = st.admins.difference(&gone).copied().collect();
        let updates = if admins == st.admins {
            Vec::new()
        } else {
            vec![Proposal::AppDataUpdate(Box::new(
                AppDataUpdateProposal::update(codec::ADMIN_POLICY, codec::encode_admins(&admins)),
            ))]
        };
        let (commit, _) = self.stage_own(Vec::new(), leaves, updates)?;
        Ok(Outgoing {
            commit,
            welcomes: Vec::new(),
        })
    }

    /// First step of leaving: drop this device from the admin list (valid
    /// only while another admin remains). Publish and [`Self::confirm`],
    /// then call [`Self::leave_request`].
    pub fn step_down(&mut self) -> Result<Outgoing, MeshError> {
        let st = self.require_admin()?;
        let mut admins = st.admins.clone();
        admins.remove(&xonly(&self.device()));
        if admins.is_empty() {
            return Err(MeshError::NotAllowed(
                "this is the only admin; remove the other devices or keep the mesh".into(),
            ));
        }
        let updates = vec![Proposal::AppDataUpdate(Box::new(
            AppDataUpdateProposal::update(codec::ADMIN_POLICY, codec::encode_admins(&admins)),
        ))];
        let (commit, _) = self.stage_own(Vec::new(), Vec::new(), updates)?;
        Ok(Outgoing {
            commit,
            welcomes: Vec::new(),
        })
    }

    /// Second step of leaving: a `SelfRemove` proposal for another member to
    /// commit. Returns the kind 445 event to publish.
    pub fn leave_request(&mut self) -> Result<Event, MeshError> {
        let st = group_state(self.group()?).map_err(MeshError::Mls)?;
        if st.admins.contains(&xonly(&self.device())) {
            return Err(MeshError::NotAllowed("step down as admin first".into()));
        }
        let key = self.current_key()?;
        let rid = self.current_routing_id()?;
        let g = self.group.as_mut().ok_or(MeshError::NoMesh)?;
        let msg = g
            .leave_group_via_self_remove(&self.provider, &self.signer)
            .map_err(mls("self remove"))?;
        let bytes = msg.tls_serialize_detached().map_err(mls("serialize"))?;
        self.save()?;
        Ok(transport::seal_group_event(&key, &rid, &bytes, None)?)
    }

    /// Commit pending `SelfRemove` proposals from members who asked to leave.
    /// Returns `None` when there is nothing to commit.
    pub fn commit_pending(&mut self) -> Result<Option<Outgoing>, MeshError> {
        let g = self.group()?;
        if self.pending.is_some() || g.pending_proposals().next().is_none() {
            return Ok(None);
        }
        let (commit, _) = self.stage_own(Vec::new(), Vec::new(), Vec::new())?;
        Ok(Some(Outgoing {
            commit,
            welcomes: Vec::new(),
        }))
    }

    /// Build and stage an own commit; the group stays at its epoch until
    /// [`Self::confirm`].
    fn stage_own(
        &mut self,
        adds: Vec<KeyPackage>,
        removals: Vec<LeafNodeIndex>,
        proposals: Vec<Proposal>,
    ) -> Result<(Event, Option<MlsMessageOut>), MeshError> {
        let key = self.current_key()?;
        let rid = self.current_routing_id()?;
        let required = group_state(self.group()?).map_err(MeshError::Mls)?.required;
        let snapshot = dump(&self.provider.storage);
        let g = self.group.as_mut().ok_or(MeshError::NoMesh)?;
        for p in &proposals {
            if let Proposal::AppDataUpdate(u) = p {
                check_app_data_update(u, &required).map_err(MeshError::NotAllowed)?;
            }
        }
        let mut builder = g
            .commit_builder()
            .consume_proposal_store(true)
            .propose_adds(adds)
            .propose_removals(removals)
            .add_proposals(proposals)
            .load_psks(self.provider.storage())
            .map_err(mls("load psks"))?;
        let updates: Vec<AppDataUpdateProposal> =
            builder.app_data_update_proposals().cloned().collect();
        let mut updater = builder.app_data_dictionary_updater();
        for u in &updates {
            match u.operation() {
                AppDataUpdateOperation::Update(d) => {
                    updater.set(ComponentData::from_parts(u.component_id(), d.clone()));
                }
                AppDataUpdateOperation::Remove => updater.remove(&u.component_id()),
            }
        }
        let changes = updater.changes();
        builder.with_app_data_dictionary_updates(changes);
        let bundle = builder
            .build(
                self.provider.rand(),
                self.provider.crypto(),
                &self.signer,
                |_| true,
            )
            .map_err(mls("build commit"))?
            .stage_commit(&self.provider)
            .map_err(mls("stage commit"))?;
        let (commit, welcome, _) = bundle.into_messages();
        let bytes = commit
            .tls_serialize_detached()
            .map_err(mls("serialize commit"))?;
        self.pending = Some((
            snapshot,
            sha256(&bytes),
            format!("{}:{}", now_secs(), B64.encode(&bytes)),
        ));
        let ev = transport::seal_group_event(&key, &rid, &bytes, None)?;
        Ok((ev, welcome))
    }

    /// The digest of the staged own commit (its `MLSMessage` bytes), until it
    /// is confirmed or abandoned: what [`Change::Superseded`] names.
    #[must_use]
    pub fn pending_digest(&self) -> Option<[u8; 32]> {
        self.pending.as_ref().map(|(_, d, _)| *d)
    }

    /// The staged commit was acknowledged by a relay: apply it.
    pub fn confirm(&mut self) -> Result<Vec<Change>, MeshError> {
        let Some((snapshot, digest, message)) = self.pending.take() else {
            return Ok(Vec::new());
        };
        self.event_time = None;
        let parent_epoch = self.epoch().ok_or(MeshError::NoMesh)?;
        let g = self.group.as_mut().ok_or(MeshError::NoMesh)?;
        let adds = g
            .pending_commit()
            .map(|c| added_by(c, &self.provider.crypto))
            .unwrap_or_default();
        let Some(moves) = g.pending_commit().map(|c| Moves::of(g, c, &adds)) else {
            // Its group was replaced meanwhile: it did not happen.
            return Ok(vec![Change::Superseded {
                digest,
                own: true,
                added: Vec::new(),
            }]);
        };
        let privileged = g.pending_commit().is_some_and(is_privileged);
        let before = Some(self.before());
        let g = self.group.as_mut().ok_or(MeshError::NoMesh)?;
        g.merge_pending_commit(&self.provider)
            .map_err(mls("merge own commit"))?;
        self.note_adds(&adds);
        self.push_history(Applied {
            parent_epoch,
            snapshot,
            digest,
            committer: xonly(&self.device()),
            privileged,
            own: true,
            removed: moves.removed,
            only_removed: moves.only_removed,
            added: moves.added,
            used: adds.iter().map(|(r, _)| hex::encode(r)).collect(),
            message,
            before,
        });
        self.note_epoch()?;
        let mut changes = vec![Change::Roster(self.roster())];
        changes.extend(self.retry_deferred()?);
        changes.extend(self.settle()?);
        self.save()?;
        Ok(changes)
    }

    /// Publication failed for good: drop the staged commit.
    pub fn abandon(&mut self) -> Result<Vec<Change>, MeshError> {
        let mut changes = Vec::new();
        if self.pending.take().is_some() {
            if let Some(g) = self.group.as_mut() {
                g.clear_pending_commit(self.provider.storage())
                    .map_err(mls("clear pending"))?;
            }
            // What came in meanwhile waited.
            changes = self.retry_deferred()?;
            changes.extend(self.settle()?);
            self.save()?;
        }
        Ok(changes)
    }

    /// Gift-wrap one Welcome for delivery to the invitee's inbox relays.
    /// Each call makes a fresh wrap: NIP-59 backdates a wrap by up to two
    /// days, so resending the first one would soon fall out of the time
    /// window a joiner looks back over.
    pub fn wrap_welcome(&self, w: &PendingWelcome) -> Result<Event, MeshError> {
        Ok(transport::wrap_welcome(
            &self.keys,
            &w.invitee,
            &w.welcome,
            &w.key_package_event,
            &w.relays,
        )?)
    }

    /// Record an applied commit's Adds: their key packages are used up, and
    /// the new members are unseen until they send something.
    fn note_adds(&mut self, adds: &[([u8; 32], Option<[u8; 32]>)]) {
        let me = xonly(&self.device());
        let now = now_secs();
        for (r, id) in adds {
            let h = hex::encode(r);
            if !self.meta.used_key_packages.contains(&h) {
                self.meta.used_key_packages.push_back(h);
            }
            if let Some(id) = id.filter(|id| *id != me) {
                self.meta.unseen.entry(hex::encode(id)).or_insert(now);
            }
        }
        while self.meta.used_key_packages.len() > USED_KEY_PACKAGES_KEEP {
            self.meta.used_key_packages.pop_front();
        }
    }

    /// When the commit being applied was made, as far as its event says: it
    /// may have been caught up on much later.
    fn made_at(&self) -> u64 {
        self.event_time.unwrap_or_else(now_secs).min(now_secs())
    }

    fn push_history(&mut self, a: Applied) {
        if !self.trial {
            branches::record_moves(
                &a,
                self.meta.history.last(),
                &mut self.meta.removals,
                &mut self.meta.added,
            );
        }
        self.meta.history.push(a);
    }

    /// Another branch, or a readmission, replaced this device's state: find
    /// the removals that did not survive. One made by a device that is no
    /// longer a member is not made again: a stolen device cut off from the
    /// others could otherwise remove them all, even after losing.
    fn check_removals(&mut self, as_: Undone) {
        let roster: BTreeSet<String> = self.roster().iter().map(PublicKey::to_hex).collect();
        self.meta
            .removals
            .retain(|r| !roster.contains(&r.device) || r.by == r.device || roster.contains(&r.by));
        for r in &mut self.meta.removals {
            r.undone = match r.undone {
                _ if !roster.contains(&r.device) => Undone::No,
                // Still for the others to say.
                Undone::Maybe => Undone::Maybe,
                _ => as_,
            };
        }
    }

    /// Members whose removal was undone by a split: this device keeps them
    /// out while the removal is made again.
    #[must_use]
    pub fn held_out(&self) -> Vec<PublicKey> {
        self.undone(|u| u != Undone::No)
            .into_iter()
            .map(|(d, _)| d)
            .collect()
    }

    /// When a member removed `device`, if one did (leaving does not count).
    #[must_use]
    pub fn removed_at(&self, device: &PublicKey) -> Option<u64> {
        let device = device.to_hex();
        self.meta
            .removals
            .iter()
            .find(|r| r.device == device && r.by != device)
            .map(|r| r.at)
    }

    /// Removals to make again now.
    #[must_use]
    pub fn removals_to_redo(&self) -> Vec<PublicKey> {
        self.undone(|u| u == Undone::Yes)
            .into_iter()
            .map(|(d, _)| d)
            .collect()
    }

    /// Removals only the other members can judge, with when they were made.
    #[must_use]
    pub fn removals_to_ask(&self) -> Vec<(PublicKey, u64)> {
        self.undone(|u| u == Undone::Maybe)
    }

    fn undone(&self, which: impl Fn(Undone) -> bool) -> Vec<(PublicKey, u64)> {
        if !self.built_in() {
            return Vec::new();
        }
        let roster = self.roster();
        let it = self.meta.removals.iter().filter(|r| which(r.undone));
        it.filter_map(|r| Some((PublicKey::from_hex(&r.device).ok()?, r.at)))
            .filter(|(d, _)| roster.contains(d))
            .collect()
    }

    /// A member asks whether `device`, which it saw removed at `at`, was
    /// added again since. `None`: this device was not there. The one that
    /// asks makes the removal again itself: made by this device, it would
    /// carry this device's word for what only the other claims.
    #[must_use]
    pub fn judge_removal(&self, device: &PublicKey, at: u64, asked_by: &PublicKey) -> Option<bool> {
        if at > now_secs() || *asked_by == *device || self.held_out().contains(asked_by) {
            return None;
        }
        if !self.roster().contains(device) || *device == self.device() {
            return None;
        }
        let back = self
            .meta
            .added
            .get(&device.to_hex())
            .is_some_and(|t| *t > at);
        (back || self.meta.joined_at <= at).then_some(back)
    }

    /// When this device's current group state began.
    #[must_use]
    pub fn joined_at(&self) -> u64 {
        self.meta.joined_at
    }

    /// `device` was not added again, or nobody could say: the removal holds.
    pub fn settle_removal(&mut self, device: &PublicKey) -> Result<(), MeshError> {
        let id = device.to_hex();
        for r in self
            .meta
            .removals
            .iter_mut()
            .filter(|r| r.device == id && r.undone == Undone::Maybe)
        {
            r.undone = Undone::Yes;
        }
        self.save()
    }

    /// `device` stays: it was added again after the removal.
    pub fn keep_member(&mut self, device: &PublicKey) -> Result<(), MeshError> {
        let id = device.to_hex();
        self.meta.removals.retain(|r| r.device != id);
        self.save()
    }

    /// Keep resending these Welcomes (their commit is applied) until each
    /// new member is seen or its deadline passes. The first attempt is due
    /// at once.
    pub fn owe_welcomes(&mut self, welcomes: &[PendingWelcome]) -> Result<(), MeshError> {
        for w in welcomes {
            let invitee = w.invitee.to_hex();
            if !self.meta.unseen.contains_key(&invitee) {
                continue;
            }
            self.meta.owed_welcomes.retain(|o| o.invitee != invitee);
            self.meta.owed_welcomes.push(OwedWelcome {
                invitee,
                key_package_event: w.key_package_event.to_hex(),
                welcome: B64.encode(&w.welcome),
                relays: w.relays.clone(),
                deliver_until: w.deliver_until,
                next_attempt: 0,
                backoff: 0,
                accepted: false,
            });
        }
        self.save()
    }

    /// Owed Welcomes due for an attempt now. Ones past their deadline, or
    /// whose member has shown up or left, are dropped.
    pub fn due_welcomes(&mut self) -> Vec<PendingWelcome> {
        let now = now_secs();
        let before = self.meta.owed_welcomes.len();
        let unseen = &self.meta.unseen;
        self.meta
            .owed_welcomes
            .retain(|w| now <= w.deliver_until && unseen.contains_key(&w.invitee));
        if self.meta.owed_welcomes.len() != before {
            let _ = self.save();
        }
        self.meta
            .owed_welcomes
            .iter()
            .filter(|w| w.next_attempt <= now)
            .filter_map(|w| {
                Some(PendingWelcome {
                    invitee: PublicKey::from_hex(&w.invitee).ok()?,
                    key_package_event: EventId::from_hex(&w.key_package_event).ok()?,
                    welcome: B64.decode(&w.welcome).ok()?,
                    relays: w.relays.clone(),
                    deliver_until: w.deliver_until,
                })
            })
            .collect()
    }

    /// One delivery attempt finished; `accepted` when a relay took it.
    /// Schedules the next one.
    pub fn welcome_attempted(
        &mut self,
        invitee: &PublicKey,
        accepted: bool,
    ) -> Result<(), MeshError> {
        let h = invitee.to_hex();
        let Some(w) = self.meta.owed_welcomes.iter_mut().find(|w| w.invitee == h) else {
            return Ok(());
        };
        w.accepted |= accepted;
        let (min, max) = if w.accepted {
            (WELCOME_RESEND_MIN_SECS, WELCOME_RESEND_MAX_SECS)
        } else {
            (WELCOME_RETRY_MIN_SECS, WELCOME_RETRY_MAX_SECS)
        };
        w.backoff = w.backoff.saturating_mul(2).clamp(min, max);
        w.next_attempt = now_secs().saturating_add(w.backoff);
        self.save()
    }

    /// The member asks to join although it is in the roster: its Welcome
    /// went missing. Makes an owed Welcome due now; `false` when this
    /// device owes it none.
    pub fn welcome_wanted(&mut self, invitee: &PublicKey) -> bool {
        let h = invitee.to_hex();
        let Some(w) = self.meta.owed_welcomes.iter_mut().find(|w| w.invitee == h) else {
            return false;
        };
        w.next_attempt = 0;
        if let Err(e) = self.save() {
            tracing::warn!("saving an owed invitation: {e}");
        }
        true
    }

    /// This device's key package slot (the `d` tag of its kind 30443
    /// events), for deleting the published package after a join.
    #[must_use]
    pub fn key_package_slot(&self) -> &str {
        &self.meta.slot
    }

    /// Join a mesh from a Welcome gift wrap. Only an invitation from one of
    /// `inviters` is accepted, into a mesh with the first of them: the
    /// device whose code was scanned, the trust anchor, then the others its
    /// code named. Returns `Ok(None)` for gift wraps that are not for this
    /// device's key packages; they may be another device's.
    pub fn join(
        &mut self,
        gift_wrap: &Event,
        inviters: &[PublicKey],
    ) -> Result<Option<Vec<Change>>, MeshError> {
        if self.group.is_some() {
            return Err(MeshError::AlreadyInMesh);
        }
        let Some((trial, group, welcome, _author)) =
            self.open_welcome(gift_wrap, inviters, None)?
        else {
            return Ok(None);
        };
        let scanned = inviters.first().map(xonly);
        if scanned.is_some_and(|s| {
            !group
                .members()
                .any(|m| identity_of(&m.credential) == Some(s))
        }) {
            return Err(MeshError::Welcome(
                "the device whose code was scanned is not in that mesh".into(),
            ));
        }
        self.adopt(trial, group, welcome)?;
        Ok(Some(vec![Change::Roster(self.roster())]))
    }

    /// Open a Welcome gift wrap for one of this device's key packages and
    /// build the group it invites to, on a copy of the storage (a rejected
    /// Welcome leaves the key package as it was). With `inviters`, only one
    /// of their Welcomes; with `group_id`, only a Welcome into that group
    /// (this device's state for it is dropped from the copy first).
    fn open_welcome(
        &self,
        gift_wrap: &Event,
        inviters: &[PublicKey],
        group_id: Option<&str>,
    ) -> Result<Option<(Provider, MlsGroup, String, PublicKey)>, MeshError> {
        let Some(env) = transport::unwrap_welcome(&self.keys, gift_wrap)? else {
            return Ok(None);
        };
        if !self
            .meta
            .key_packages
            .iter()
            .any(|k| k.has_event(&env.key_package_event_id.to_hex()))
        {
            return Ok(None);
        }
        if !inviters.is_empty() && !inviters.contains(&env.sender) {
            return Err(MeshError::Welcome(
                "the invitation is not from the expected device".into(),
            ));
        }
        let digest = hex::encode(sha256(&env.mls_bytes));
        let msg = MlsMessageIn::tls_deserialize_exact(&env.mls_bytes)
            .map_err(|_| MeshError::Welcome("not an MLSMessage".into()))?;
        let MlsMessageBodyIn::Welcome(welcome) = msg.extract() else {
            return Err(MeshError::Welcome("not a Welcome".into()));
        };
        let trial = Provider {
            crypto: RustCrypto::default(),
            storage: restore(&dump(&self.provider.storage))?,
        };
        if let Some(gid) = group_id {
            let gid = GroupId::from_slice(
                &hex::decode(gid).map_err(|_| MeshError::State("bad group id".into()))?,
            );
            if let Some(mut old) =
                MlsGroup::load(trial.storage(), &gid).map_err(mls("load group"))?
            {
                old.delete(trial.storage())
                    .map_err(mls("drop old group state"))?;
            }
        }
        let config = MlsGroupJoinConfig::builder()
            .wire_format_policy(PURE_PLAINTEXT_WIRE_FORMAT_POLICY)
            .use_ratchet_tree_extension(true)
            .max_past_epochs(MAX_REWIND_EPOCHS)
            .build();
        let staged = StagedWelcome::new_from_welcome(&trial, &config, welcome, None)
            .map_err(|e| MeshError::Welcome(format!("{e:?}")))?;
        let sender = staged.welcome_sender().map_err(mls("welcome sender"))?;
        let author = identity_of(sender.credential())
            .ok_or_else(|| MeshError::Welcome("author has no Marmot identity".into()))?;
        if author != xonly(&env.sender) {
            return Err(MeshError::Welcome(
                "gift wrap sender is not the Welcome author".into(),
            ));
        }
        if let Some(gid) = group_id
            && hex::encode(staged.group_context().group_id().as_slice()) != gid
        {
            return Err(MeshError::Welcome("a Welcome into another mesh".into()));
        }
        let group = staged
            .into_group(&trial)
            .map_err(|e| MeshError::Welcome(format!("{e:?}")))?;
        let st = check_group(&group).map_err(MeshError::Welcome)?;
        if !st.admins.contains(&author) {
            return Err(MeshError::Welcome(
                "the inviter is not an admin of the mesh".into(),
            ));
        }
        Ok(Some((trial, group, digest, env.sender)))
    }

    /// Make a group opened by [`Self::open_welcome`] this device's mesh.
    fn adopt(
        &mut self,
        trial: Provider,
        group: MlsGroup,
        welcome: String,
    ) -> Result<(), MeshError> {
        self.provider = trial;
        self.meta.spent = Spent {
            events: self
                .meta
                .key_packages
                .iter()
                .flat_map(|k| k.earlier_events.iter().chain([&k.event_id]).cloned())
                .collect(),
            welcome,
            asked: BTreeMap::new(),
        };
        // In a mesh this device takes no Welcome, so its key packages have
        // no use left: drop their private keys now (Marmot requires it
        // within a day of a replacement), so a later copy of this state
        // cannot open the Welcome still sitting on the relays. The caller
        // deletes the published event ([`Self::key_package_slot`]).
        for k in std::mem::take(&mut self.meta.key_packages) {
            if let Some(r) = key_package_ref(&k.key_package_ref) {
                let _ = self.provider.storage.delete_key_package(&r);
            }
        }
        self.meta.group_id = Some(hex::encode(group.group_id().as_slice()));
        self.group = Some(group);
        self.meta.joined_at = now_secs();
        self.note_epoch()?;
        self.save()
    }

    // ---- falling behind and readmission (ADR 0009) ----------------------

    /// A group event no retained key opened: count it toward
    /// [`Self::behind`] if it is newer than the current epoch (older ones
    /// were sent before this device got here: a joiner's catch-up brings
    /// them).
    fn note_undecryptable(&mut self, created_at: u64) {
        if created_at < self.meta.epoch_since {
            return;
        }
        let q = &mut self.meta.undecryptable;
        let at = q.partition_point(|t| *t <= created_at);
        q.insert(at, created_at);
        while q.len() > UNDECRYPTABLE_KEEP {
            q.pop_front();
        }
        self.dirty = true;
    }

    /// Whether this device seems to have fallen behind its mesh for good:
    /// group events keep arriving that it cannot open, and its epoch has
    /// not moved since they started. It missed commits that no relay keeps
    /// any more, or its branch lost by more than [`MAX_REWIND`] commits.
    /// A device that is not behind and asks anyway is ignored by members on
    /// its branch (see [`Self::branch`]).
    #[must_use]
    pub fn behind(&self) -> bool {
        self.behind_at(now_secs())
    }

    fn behind_at(&self, now: u64) -> bool {
        if self.group.is_none() {
            return false;
        }
        let from = now.saturating_sub(BEHIND_WINDOW_SECS);
        let recent: Vec<u64> = self
            .meta
            .undecryptable
            .iter()
            .copied()
            .filter(|t| *t >= from)
            .collect();
        match (recent.first(), recent.last()) {
            (Some(first), Some(last)) => {
                recent.len() >= BEHIND_MIN_EVENTS
                    && last.saturating_sub(*first) >= BEHIND_SPAN_SECS
                    && now.saturating_sub(*last) <= BEHIND_RECENT_SECS
            }
            _ => false,
        }
    }

    /// This device's branch: its epoch and a fingerprint of that epoch
    /// (derived from MLS's epoch authenticator, so two devices on the same
    /// branch agree and nobody outside the group can compute it). A rejoin
    /// request carries both, so members answer only a device that is truly
    /// behind them (see [`Self::answers_rejoin`]).
    #[must_use]
    pub fn branch(&self) -> Option<(u64, [u8; 16])> {
        let g = self.group.as_ref()?;
        let mut h = Sha256::new();
        h.update(b"noscat/branch");
        h.update(g.epoch_authenticator().as_slice());
        let d: [u8; 32] = h.finalize().into();
        let mut fp = [0u8; 16];
        fp.copy_from_slice(&d[..16]);
        Some((g.epoch().as_u64(), fp))
    }

    /// Whether this device should readmit a member whose rejoin request
    /// named `theirs` (`None`: it has no group state, or predates 0.8.0).
    /// Only a device ahead of the requester answers: a later epoch, or the
    /// same epoch on another branch with the higher fingerprint. Past the
    /// rewind horizon the longer branch wins, and two branches never
    /// readmit each other's devices back and forth.
    #[must_use]
    pub fn answers_rejoin(&self, theirs: Option<(u64, [u8; 16])>) -> bool {
        let Some((mine_epoch, mine_fp)) = self.branch() else {
            return false;
        };
        match theirs {
            None => true,
            Some((e, fp)) => mine_epoch > e || (mine_epoch == e && mine_fp > fp),
        }
    }

    fn note_heard(&mut self, member: &[u8; 32]) {
        let (id, at) = (hex::encode(member), self.made_at().min(now_secs()));
        self.meta.unseen.remove(&id);
        let last = self.meta.heard_at.entry(id).or_default();
        *last = at.max(*last);
    }

    /// Whether `device` sent something after `at` (Unix seconds) that this
    /// device read on its branch: a rejoin request from then is settled, and
    /// readmitting the device would only throw it out for a moment.
    #[must_use]
    pub fn heard_since(&self, device: &PublicKey, at: u64) -> bool {
        self.meta
            .heard_at
            .get(&device.to_hex())
            .is_some_and(|t| *t > at)
    }

    /// This device's place in the mesh's history, for [`Self::came_from`].
    #[must_use]
    pub fn place(&self) -> Option<(u64, String)> {
        self.meta.epoch_keys.last().cloned()
    }

    /// Whether this device got where it is from `place`, and did not move
    /// to another branch that left the history before it.
    #[must_use]
    pub fn came_from(&self, (epoch, key): &(u64, String)) -> bool {
        self.epoch().is_some_and(|e| e >= *epoch)
            && self
                .meta
                .epoch_keys
                .iter()
                .all(|(e, k)| e != epoch || k == key)
    }

    /// Readmit a member that lost its group state, never opened its
    /// Welcome, or fell behind: one commit removes its old leaf and adds
    /// its fresh key package. It stays an admin. Fails with
    /// [`MeshError::KeyPackage`] when the package is not fresh (an Add
    /// already consumed it: the member is waiting for that Welcome, or
    /// another member readmitted it meanwhile). Publish `commit`, then call
    /// [`Self::confirm`].
    pub fn readmit(&mut self, key_package: &Event) -> Result<Outgoing, MeshError> {
        let st = self.require_admin()?;
        let (device, kp) = self.validate_key_package(key_package)?;
        if device == self.device() {
            return Err(MeshError::NotAllowed(
                "a device cannot readmit itself".into(),
            ));
        }
        if self.held_out().contains(&device) {
            return Err(MeshError::NotAllowed(format!(
                "{} is being removed",
                device.to_hex()
            )));
        }
        if st.built_in && !names_built_in(key_package) {
            return Err(MeshError::NotAllowed(format!(
                "{} has an older Noscat",
                device.to_hex()
            )));
        }
        let r = kp
            .hash_ref(&self.provider.crypto)
            .map_err(mls("key package ref"))?;
        if self
            .meta
            .used_key_packages
            .contains(&hex::encode(r.as_slice()))
        {
            return Err(MeshError::KeyPackage(
                "already used to join this mesh".into(),
            ));
        }
        let id = xonly(&device);
        let leaves: Vec<LeafNodeIndex> = self
            .group()?
            .members()
            .filter(|m| identity_of(&m.credential) == Some(id))
            .map(|m| m.index)
            .collect();
        if leaves.is_empty() {
            return Err(MeshError::NotAllowed(format!(
                "{} is not a member",
                device.to_hex()
            )));
        }
        let until = now_secs()
            .saturating_add(WELCOME_DEADLINE_SECS)
            .min(kp.life_time().not_after());
        let (commit, welcome) = self.stage_own(vec![kp], leaves, Vec::new())?;
        let welcome =
            welcome.ok_or_else(|| MeshError::Mls("readmission produced no Welcome".into()))?;
        let wbytes = welcome
            .tls_serialize_detached()
            .map_err(mls("serialize welcome"))?;
        Ok(Outgoing {
            commit,
            welcomes: vec![PendingWelcome {
                invitee: device,
                key_package_event: key_package.id,
                welcome: wbytes,
                relays: st.routing.relays.clone(),
                deliver_until: until,
            }],
        })
    }

    /// Take a readmission into the mesh this device is in: a Welcome for
    /// one of its key packages into the same MLS group (its id is private
    /// to the members). The device's group state is replaced; it starts at
    /// the current epoch. `Ok(None)` for a gift wrap that is not such a
    /// Welcome.
    pub fn accept_readmission(
        &mut self,
        gift_wrap: &Event,
    ) -> Result<Option<Vec<Change>>, MeshError> {
        let Some(gid) = self.meta.group_id.clone() else {
            return Err(MeshError::NoMesh);
        };
        if self.meta.key_packages.is_empty() {
            return Ok(None);
        }
        let current_epoch = self.epoch().ok_or(MeshError::NoMesh)?;
        let roster: BTreeSet<PublicKey> = self.roster().into_iter().collect();
        let Some((trial, group, welcome, author)) =
            self.open_welcome(gift_wrap, &[], Some(&gid))?
        else {
            return Ok(None);
        };
        if !roster.contains(&author) {
            return Err(MeshError::Welcome(
                "the readmitting device is not in the current mesh".into(),
            ));
        }
        if group.epoch().as_u64() <= current_epoch {
            return Err(MeshError::Welcome(
                "the readmission is not newer than this device's mesh state".into(),
            ));
        }
        let owed = std::mem::take(&mut self.meta.owed_welcomes);
        let mut unseen = std::mem::take(&mut self.meta.unseen);
        let keep = Meta {
            slot: std::mem::take(&mut self.meta.slot),
            key_packages: std::mem::take(&mut self.meta.key_packages),
            last_key_package_at: self.meta.last_key_package_at,
            used_key_packages: std::mem::take(&mut self.meta.used_key_packages),
            removals: std::mem::take(&mut self.meta.removals),
            ..Meta::default()
        };
        self.meta = keep;
        self.pending = None;
        self.adopt(trial, group, welcome)?;
        self.check_removals(Undone::Maybe);
        // Devices this one added and still owes their invitation: some are
        // in the mesh it came back to, the others were added on a branch
        // that is gone.
        let roster: BTreeSet<String> = self.roster().iter().map(PublicKey::to_hex).collect();
        let (here, gone): (Vec<_>, Vec<_>) =
            owed.into_iter().partition(|o| roster.contains(&o.invitee));
        for o in &here {
            if let Some(since) = unseen.remove(&o.invitee) {
                self.meta.unseen.insert(o.invitee.clone(), since);
            }
        }
        self.meta.owed_welcomes = here;
        self.save()?;
        let mut changes = vec![Change::Roster(self.roster())];
        let added: Vec<PublicKey> = gone
            .iter()
            .filter_map(|o| PublicKey::from_hex(&o.invitee).ok())
            .collect();
        if !added.is_empty() {
            changes.push(Change::Superseded {
                digest: [0; 32],
                own: true,
                added,
            });
        }
        Ok(Some(changes))
    }

    /// The member that added this device again with a key package it has used
    /// up, if `gift_wrap` is the Welcome of that: the change that added it
    /// first lost to another, and the package was still on a relay. It cannot
    /// open that Welcome, and the members take it for one of them, so it has
    /// to ask that member for readmission. Counted: each Welcome says so a
    /// few times at most, since relays bring old ones again.
    pub fn added_elsewhere(&mut self, gift_wrap: &Event) -> Option<PublicKey> {
        self.group.as_ref()?;
        let env = transport::unwrap_welcome(&self.keys, gift_wrap).ok()??;
        let msg = MlsMessageIn::tls_deserialize_exact(&env.mls_bytes).ok()?;
        if !matches!(msg.extract(), MlsMessageBodyIn::Welcome(_)) {
            return None;
        }
        let welcome = hex::encode(sha256(&env.mls_bytes));
        let event = env.key_package_event_id.to_hex();
        if self.meta.spent.welcome == welcome
            || !self.meta.spent.events.contains(&event)
            || env.sender == self.device()
            || !self.roster().contains(&env.sender)
        {
            return None;
        }
        // Budget by the spent key package, not by the Welcome bytes: a member
        // can vary an invalid or duplicate Welcome forever, but one used key
        // package may only provoke a few readmission requests.
        let (asked, last) = self.meta.spent.asked.entry(event).or_default();
        if *asked >= SPENT_ASKS || now_secs().abs_diff(*last) < SPENT_ASK_GAP_SECS {
            return None;
        }
        (*asked, *last) = (*asked + 1, now_secs());
        self.unsaved.set(true);
        Some(env.sender)
    }

    // ---- inbound group traffic -----------------------------------------

    /// Process one kind 445 event. Malformed or foreign events are dropped
    /// without error; an `Err` means local state could not be written.
    pub fn process(&mut self, event: &Event) -> Result<Vec<Change>, MeshError> {
        if self.group.is_none() {
            return Ok(Vec::new());
        }
        let Ok((h, payload)) = transport::open_group_envelope(event) else {
            return Ok(Vec::new());
        };
        if !self.routing_ids().contains(&h) {
            return Ok(Vec::new());
        }
        self.dirty = false;
        self.event_time = Some(event.created_at.as_secs());
        let epoch = self.epoch();
        self.missed = false;
        let mut changes = self.process_payload(&payload)?;
        if self.missed {
            self.note_undecryptable(event.created_at.as_secs());
        }
        changes.extend(self.settle()?);
        self.event_time = None;
        if self.dirty {
            // An app message, or a payload this device cannot open yet
            // (anyone may publish those under the mesh's routing id), waits
            // for flush; a new epoch, a proposal or a roster change is
            // written now.
            let lazy = self.epoch() == epoch && changes.iter().all(|c| matches!(c, Change::App(_)));
            if lazy {
                self.unsaved.set(true);
            } else {
                self.save()?;
            }
        }
        Ok(changes)
    }

    /// Whether `event` is a well-formed group event of this mesh.
    #[must_use]
    pub fn is_ours(&self, event: &Event) -> bool {
        transport::open_group_envelope(event).is_ok_and(|(h, _)| self.routing_ids().contains(&h))
    }

    fn keys_newest_first(&self) -> Vec<(u64, [u8; 32])> {
        self.meta
            .epoch_keys
            .iter()
            .rev()
            .filter_map(|(e, k)| {
                let mut out = [0u8; 32];
                hex::decode_to_slice(k, &mut out).ok()?;
                Some((*e, out))
            })
            .collect()
    }

    fn process_payload(&mut self, payload: &[u8]) -> Result<Vec<Change>, MeshError> {
        let opened = self
            .keys_newest_first()
            .into_iter()
            .find_map(|(_, k)| transport::decrypt_group_payload(&k, payload));
        let Some(mls_bytes) = opened else {
            // Anyone who sees the routing id may publish under it: what is
            // kept for later is bounded in bytes, not just count.
            if self.take_aside(payload)? || payload.len() > DEFERRED_ITEM_MAX {
                return Ok(Vec::new());
            }
            let p = self.timed(payload);
            if !self
                .meta
                .deferred_payloads
                .iter()
                .any(|x| payload_of(x) == payload_of(&p))
            {
                self.dirty = true;
                self.missed = true;
                push_bounded(&mut self.meta.deferred_payloads, p);
            }
            let mut total: usize = self.meta.deferred_payloads.iter().map(String::len).sum();
            while total > DEFERRED_BYTES_MAX {
                let Some(old) = self.meta.deferred_payloads.pop_front() else {
                    break;
                };
                total -= old.len();
            }
            return Ok(Vec::new());
        };
        self.process_mls(&mls_bytes)
    }

    fn mark_seen(&mut self, id: &[u8; 32]) -> bool {
        let h = hex::encode(id);
        if self.meta.seen.contains(&h) {
            return false;
        }
        self.meta.seen.push_back(h);
        while self.meta.seen.len() > SEEN_KEEP {
            self.meta.seen.pop_front();
        }
        true
    }

    fn process_mls(&mut self, mls_bytes: &[u8]) -> Result<Vec<Change>, MeshError> {
        let digest = sha256(mls_bytes);
        if self.meta.seen.contains(&hex::encode(digest)) {
            return Ok(Vec::new());
        }
        // Everything past here marks the message seen, defers it or
        // applies it: state to save.
        self.dirty = true;
        let Ok(msg) = MlsMessageIn::tls_deserialize_exact(mls_bytes) else {
            self.mark_seen(&digest);
            return Ok(Vec::new());
        };
        let Ok(proto) = ProtocolMessage::try_from(msg) else {
            self.mark_seen(&digest);
            return Ok(Vec::new());
        };
        let current = self.epoch().ok_or(MeshError::NoMesh)?;
        let epoch = proto.epoch().as_u64();
        let is_commit = proto.content_type() == ContentType::Commit;
        if epoch > current || (self.pending.is_some() && is_commit) {
            let m = self.timed(mls_bytes);
            push_bounded(&mut self.meta.deferred_messages, m);
            return Ok(Vec::new());
        }
        if is_commit && epoch < current {
            self.mark_seen(&digest);
            self.fork(mls_bytes, epoch)?;
            return Ok(Vec::new());
        }
        self.mark_seen(&digest);
        self.apply(proto, digest, mls_bytes)
    }

    /// Process a message at the current epoch (or an app message from a
    /// retained past epoch).
    fn apply(
        &mut self,
        proto: ProtocolMessage,
        digest: [u8; 32],
        raw: &[u8],
    ) -> Result<Vec<Change>, MeshError> {
        let parent_epoch = self.epoch().ok_or(MeshError::NoMesh)?;
        let parent_state = group_state(self.group()?).map_err(MeshError::Mls)?;
        // Only a commit can be rolled back or kept in history; dumping the
        // whole storage for every advert was most of what one cost.
        let is_commit = proto.content_type() == ContentType::Commit;
        let snapshot = if is_commit {
            dump(&self.provider.storage)
        } else {
            Dump::new()
        };
        let before = is_commit.then(|| self.before());
        let g = self.group.as_mut().ok_or(MeshError::NoMesh)?;
        let Ok(processed) = g.process_message(&self.provider, proto) else {
            return Ok(Vec::new());
        };
        let sender_id = identity_of(processed.credential());
        let msg_epoch = processed.epoch().as_u64();
        let processed = match processed.content() {
            ProcessedMessageContent::UnresolvedAppDataCommit(u) => {
                let updates: Vec<AppDataUpdateProposal> =
                    u.app_data_update_proposals().cloned().collect();
                if updates
                    .iter()
                    .any(|u| check_app_data_update(u, &parent_state.required).is_err())
                    || !sender_id.is_some_and(|s| parent_state.admins.contains(&s))
                {
                    self.rollback(&snapshot)?;
                    return Ok(Vec::new());
                }
                let mut updater = g.app_data_dictionary_updater();
                for u in &updates {
                    match u.operation() {
                        AppDataUpdateOperation::Update(d) => {
                            updater.set(ComponentData::from_parts(u.component_id(), d.clone()));
                        }
                        AppDataUpdateOperation::Remove => updater.remove(&u.component_id()),
                    }
                }
                let changes = updater.changes();
                match g.resolve_app_data_commit(&self.provider, processed, changes) {
                    Ok(p) => p,
                    Err(_) => {
                        self.rollback(&snapshot)?;
                        return Ok(Vec::new());
                    }
                }
            }
            _ => processed,
        };
        match processed.into_content() {
            ProcessedMessageContent::ApplicationMessage(m) => {
                let Some(sender) = sender_id else {
                    return Ok(Vec::new());
                };
                let Ok(ev) = AppEvent::from_json(&m.into_bytes()) else {
                    return Ok(Vec::new());
                };
                if xonly(&ev.pubkey) != sender {
                    return Ok(Vec::new());
                }
                self.meta
                    .witnesses
                    .entry(msg_epoch)
                    .or_default()
                    .insert(hex::encode(sender));
                self.note_heard(&sender);
                Ok(vec![Change::App(ev)])
            }
            ProcessedMessageContent::ProposalMessage(qp) => {
                // Only SelfRemove from a non-admin is accepted standalone.
                let ok = matches!(qp.proposal(), Proposal::SelfRemove)
                    && sender_id.is_some_and(|s| !parent_state.admins.contains(&s));
                if !ok {
                    return Ok(Vec::new());
                }
                let who = sender_id.and_then(|s| PublicKey::from_slice(&s).ok());
                g.store_pending_proposal(self.provider.storage(), *qp)
                    .map_err(mls("store proposal"))?;
                Ok(who.map(Change::LeaveRequested).into_iter().collect())
            }
            ProcessedMessageContent::StagedCommitMessage(staged) => {
                let privileged = is_privileged(&staged);
                let Some(committer) = sender_id else {
                    self.rollback(&snapshot)?;
                    return Ok(Vec::new());
                };
                if privileged && !parent_state.admins.contains(&committer) {
                    self.rollback(&snapshot)?;
                    return Ok(Vec::new());
                }
                let removed_me = staged.self_removed();
                let adds = added_by(&staged, &self.provider.crypto);
                let me = xonly(&self.keys.public_key());
                if removed_me && adds.iter().any(|(_, id)| *id == Some(me)) {
                    // A readmission of this very device, which was not
                    // behind after all: its Welcome is on the way. The state
                    // and the key package stay until it comes.
                    self.rollback(&snapshot)?;
                    return Ok(Vec::new());
                }
                let moves = Moves::of(g, &staged, &adds);
                if g.merge_staged_commit(&self.provider, *staged).is_err() {
                    self.rollback(&snapshot)?;
                    return Ok(Vec::new());
                }
                if removed_me && !self.trial {
                    return Ok(self.forget_group());
                }
                if !removed_me && check_group(self.group()?).is_err() {
                    self.rollback(&snapshot)?;
                    return Ok(Vec::new());
                }
                let message = self.timed(raw);
                self.push_history(Applied {
                    parent_epoch,
                    snapshot,
                    digest,
                    committer,
                    privileged,
                    own: false,
                    removed: moves.removed,
                    only_removed: moves.only_removed,
                    added: moves.added,
                    used: adds.iter().map(|(r, _)| hex::encode(r)).collect(),
                    message,
                    before,
                });
                if removed_me {
                    self.group = None;
                    return Ok(vec![Change::Removed]);
                }
                self.note_adds(&adds);
                self.note_heard(&committer);
                self.note_epoch()?;
                let mut changes = vec![Change::Roster(self.roster())];
                changes.extend(self.retry_deferred()?);
                Ok(changes)
            }
            _ => Ok(Vec::new()),
        }
    }

    fn rollback(&mut self, snapshot: &Dump) -> Result<(), MeshError> {
        self.provider.storage = restore(snapshot)?;
        self.reload()
    }

    fn reload(&mut self) -> Result<(), MeshError> {
        let gid = self.meta.group_id.as_ref().ok_or(MeshError::NoMesh)?;
        let gid = GroupId::from_slice(
            &hex::decode(gid).map_err(|_| MeshError::State("bad group id".into()))?,
        );
        self.group = MlsGroup::load(self.provider.storage(), &gid).map_err(mls("load group"))?;
        Ok(())
    }

    /// Drop this device's mesh state without telling anyone: for the last
    /// device of a mesh, or after a leave that no member committed. The
    /// key package slot is kept.
    pub fn forget(&mut self) -> Result<(), MeshError> {
        self.pending = None;
        self.forget_group();
        self.save()
    }

    /// Whether this device is an admin of its mesh.
    #[must_use]
    pub fn is_admin(&self) -> bool {
        self.group
            .as_ref()
            .and_then(|g| group_state(g).ok())
            .is_some_and(|st| st.admins.contains(&xonly(&self.device())))
    }

    fn forget_group(&mut self) -> Vec<Change> {
        if let Some(g) = self.group.as_mut() {
            let _ = g.delete(self.provider.storage());
        }
        self.group = None;
        let slot = std::mem::take(&mut self.meta.slot);
        self.meta = Meta {
            slot,
            ..Meta::default()
        };
        self.provider.storage = MemoryStorage::default();
        vec![Change::Removed]
    }

    /// Bytes to look at again later, with when their event was made.
    fn timed(&self, b: &[u8]) -> String {
        format!("{}:{}", self.made_at(), B64.encode(b))
    }

    /// Those bytes, which are being processed from here on.
    fn untimed(&mut self, s: &str) -> Option<Vec<u8>> {
        // State from before 0.11 has no time.
        self.event_time = s.split_once(':').and_then(|(t, _)| t.parse().ok());
        B64.decode(payload_of(s)).ok()
    }

    /// After an epoch change, retry inputs that could not be used before.
    fn retry_deferred(&mut self) -> Result<Vec<Change>, MeshError> {
        let mut out = Vec::new();
        let now = self.event_time;
        for _ in 0..4 {
            // One of them may have removed this device.
            if self.group.is_none() {
                break;
            }
            let before = self.epoch();
            let messages: Vec<String> = self.meta.deferred_messages.drain(..).collect();
            for m in messages {
                if self.group.is_some()
                    && let Some(b) = self.untimed(&m)
                {
                    out.extend(self.process_mls(&b)?);
                }
            }
            let payloads: Vec<String> = self.meta.deferred_payloads.drain(..).collect();
            for p in payloads {
                if self.group.is_some()
                    && let Some(b) = self.untimed(&p)
                {
                    out.extend(self.process_payload(&b)?);
                }
            }
            if self.epoch() == before {
                break;
            }
        }
        self.event_time = now;
        Ok(out)
    }

    // ---- app events ----------------------------------------------------

    /// Encrypt an app event of `kind` into a kind 445 event.
    pub fn send_app(
        &mut self,
        kind: u16,
        tags: Vec<Vec<String>>,
        content: String,
    ) -> Result<Event, MeshError> {
        self.send_app_for(kind, tags, content, None)
    }

    /// [`Self::send_app`], kept by relays for `keep` instead of what is
    /// usual for the kind.
    pub fn send_app_for(
        &mut self,
        kind: u16,
        tags: Vec<Vec<String>>,
        content: String,
        keep: Option<std::time::Duration>,
    ) -> Result<Event, MeshError> {
        let key = self.current_key()?;
        let rid = self.current_routing_id()?;
        let mut at = now_secs();
        if kind == MEMBER_ADVERT_KIND {
            // Two in the same second could not be put in order.
            if (at..at + 60).contains(&self.last_advert_at) {
                at = self.last_advert_at + 1;
            }
            self.last_advert_at = at;
        }
        let ev = AppEvent::at(at, self.device(), kind, tags, content)?;
        let g = self.group.as_mut().ok_or(MeshError::NoMesh)?;
        let msg = g
            .create_message(&self.provider, &self.signer, &ev.to_json())
            .map_err(mls("create message"))?;
        let bytes = msg.tls_serialize_detached().map_err(mls("serialize"))?;
        let epoch = g.epoch().as_u64();
        self.mark_seen(&sha256(&bytes));
        let me = hex::encode(xonly(&self.device()));
        self.meta.witnesses.entry(epoch).or_default().insert(me);
        self.save()?;
        let mut until = None;
        if self.expire_news || self.built_in() {
            until = crate::embed::keep_for(kind).map(|d| now_secs() + d.as_secs());
        }
        if let Some(d) = keep {
            until = Some(now_secs() + d.as_secs());
        }
        Ok(transport::seal_group_event(&key, &rid, &bytes, until)?)
    }

    /// This device's advert as an app event (see [`MEMBER_ADVERT_KIND`]).
    #[allow(clippy::too_many_arguments)] // each is one field of the advert
    pub fn send_advert(
        &mut self,
        fips_advert_json: Option<&str>,
        name: &str,
        reachable: bool,
        control: bool,
        hello: Option<u64>,
        services: &[crate::services::Service],
        more: Vec<Vec<String>>,
        keep: Option<std::time::Duration>,
    ) -> Result<Event, MeshError> {
        let mut tags = more;
        if let Some(runs) = hello {
            // This device started so many seconds ago: members answer with
            // their adverts.
            tags.push(vec!["hello".to_string(), "1".to_string(), runs.to_string()]);
        }
        if !name.is_empty() {
            tags.push(vec!["name".to_string(), name.to_string()]);
        }
        if reachable {
            tags.push(vec!["reachable".to_string(), "1".to_string()]);
        }
        if control {
            tags.push(vec!["control".to_string(), "1".to_string()]);
        }
        // This device opens services by name (Open, tag 5).
        tags.push(vec!["open".to_string(), "1".to_string()]);
        tags.extend(
            services
                .iter()
                .take(crate::services::MAX_SERVICES)
                .map(crate::services::Service::tag),
        );
        self.send_app_for(
            MEMBER_ADVERT_KIND,
            tags,
            fips_advert_json.unwrap_or_default().to_string(),
            keep,
        )
    }
}

/// A stored hex key package ref back as an OpenMLS `KeyPackageRef`.
fn key_package_ref(hex_ref: &str) -> Option<KeyPackageRef> {
    let raw = hex::decode(hex_ref).ok()?;
    let encoded = ::tls_codec::VLBytes::new(raw)
        .tls_serialize_detached()
        .ok()?;
    KeyPackageRef::tls_deserialize_exact(&encoded).ok()
}

/// What [`MeshGroup::timed`] wrapped, still encoded.
fn payload_of(s: &str) -> &str {
    s.split_once(':').map_or(s, |(_, p)| p)
}

fn push_bounded(q: &mut VecDeque<String>, v: String) {
    if q.contains(&v) {
        return;
    }
    q.push_back(v);
    while q.len() > DEFERRED_KEEP {
        q.pop_front();
    }
}

/// Whether a key package says its device knows built-in relays.
fn names_built_in(ev: &Event) -> bool {
    let id = format!("{:#06x}", codec::NOSCAT_BUILT_IN);
    ev.tags.iter().any(|t| matches!(t.as_slice(), [name, ids @ ..] if name == "app_components" && ids.contains(&id)))
}
