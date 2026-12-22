//! Competing branches of the mesh's history (ADR 0012).
//!
//! Two members can commit on the same state before they hear of each other.
//! This device keeps every commit it can read near its own history as a
//! tree, each with the state it made, and follows the branch the rule picks
//! from all of them. So devices with the same messages end on the same
//! branch, in whatever order the messages came.
//!
//! A group event is encrypted with the key of the state it was made on, so
//! the key that opens it says where in the tree it belongs.

use super::{
    Applied, B64, Change, Dump, MeshError, MeshGroup, Meta, MlsMessageIn, ProtocolMessage,
    Provider, Removal, RustCrypto, Undone, dump, now_secs, payload_of, restore, sha256, transport,
    xonly,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use base64::Engine as _;
use openmls::prelude::ContentType;
use serde::{Deserialize, Serialize};
use tls_codec::Deserialize as _;

/// Commits kept of other branches.
pub(super) const SIDES_KEEP: usize = 32;
/// App messages kept of each, to deliver should its branch win.
const HEARD_KEEP: usize = 32;

/// What the rule needs to know of the state a commit was made on.
#[derive(Serialize, Deserialize, Clone, Default)]
pub(super) struct Before {
    members: BTreeSet<[u8; 32]>,
    built_in: bool,
}

/// A commit of a branch this device is not on, and the state it made.
#[derive(Serialize, Deserialize, Clone)]
pub(super) struct Side {
    /// Its `snapshot` is left out: the parent has it.
    pub(super) applied: Applied,
    /// The key of the state it was made on, and of the one it made (none
    /// when it removes this device).
    parent: String,
    key: Option<String>,
    after: Dump,
    /// Who sent something from that state.
    words: BTreeSet<String>,
    /// Key packages it used.
    used: Vec<String>,
    #[serde(skip)]
    heard: Vec<transport::AppEvent>,
}

/// One step of a branch, for the rule.
#[derive(Clone, Copy)]
struct Link<'a> {
    commit: &'a Applied,
    words: &'a BTreeSet<String>,
}

impl Side {
    /// Changes whenever what is saved of it does.
    pub(super) fn size(&self) -> usize {
        self.words.len() + self.after.len()
    }
}

enum Choice {
    /// Move to this branch: where it leaves this device's history, and its
    /// commits.
    Take(usize, Vec<usize>),
    /// The winning branch removes this device.
    Out,
}

impl MeshGroup {
    /// What the rule needs of the current state.
    pub(super) fn before(&self) -> Before {
        Before {
            members: self.roster().iter().map(xonly).collect(),
            built_in: self.built_in(),
        }
    }

    /// This device's group in another state, to try a message on.
    fn copy_at(&self, state: &Dump) -> Result<Self, MeshError> {
        let mut copy = Self {
            path: self.path.clone(),
            keys: self.keys.clone(),
            signer: self.signer.clone(),
            provider: Provider {
                crypto: RustCrypto::default(),
                storage: restore(state)?,
            },
            meta: Meta {
                group_id: self.meta.group_id.clone(),
                ..Meta::default()
            },
            group: None,
            pending: None,
            dirty: false,
            missed: false,
            event_time: self.event_time,
            last_advert_at: self.last_advert_at,
            trial: true,
            expire_news: false,
            unsaved: std::cell::Cell::new(false),
            seq: std::cell::Cell::new(0),
            history_mark: std::cell::RefCell::new(None),
            // It must never write the real files: every snapshot of it
            // counts as already written.
            written: std::sync::Arc::new(std::sync::Mutex::new(super::Written {
                state: u64::MAX,
                history: u64::MAX,
            })),
        };
        copy.reload()?;
        Ok(copy)
    }

    /// The key of this device's own state at `epoch`.
    fn key_at(&self, epoch: u64) -> Option<&String> {
        self.meta
            .epoch_keys
            .iter()
            .find(|(e, _)| *e == epoch)
            .map(|(_, k)| k)
    }

    /// Where in this device's history the state with `key` is: before the
    /// commit at that position, or (its length) the current state.
    fn position(&self, key: &str) -> Option<usize> {
        let (epoch, _) = self.meta.epoch_keys.iter().find(|(_, k)| k == key)?;
        if Some(*epoch) == self.epoch() {
            return Some(self.meta.history.len());
        }
        self.meta
            .history
            .iter()
            .position(|a| a.parent_epoch == *epoch)
    }

    /// A commit on an earlier state of this device's own history.
    pub(super) fn fork(&mut self, mls: &[u8], epoch: u64) -> Result<(), MeshError> {
        let (Some(key), Some(at)) = (
            self.key_at(epoch).cloned(),
            self.meta.history.iter().find(|a| a.parent_epoch == epoch),
        ) else {
            return Ok(()); // out of reach
        };
        let state = at.snapshot.clone();
        if let Some(new) = self.try_on(&key, &state, mls)? {
            self.feed(new)?;
        }
        Ok(())
    }

    /// A payload this device's own states cannot open: it may be from
    /// another branch. Whether it was.
    pub(super) fn take_aside(&mut self, payload: &[u8]) -> Result<bool, MeshError> {
        let of = self
            .meta
            .sides
            .iter()
            .filter_map(|s| Some((s.key.clone()?, &s.after)));
        let Some((key, state, mls)) = of
            .into_iter()
            .find_map(|(k, a)| Some((open(&k, payload)?, k, a.clone())))
            .map(|(m, k, a)| (k, a, m))
        else {
            return Ok(false);
        };
        if self.mark_seen(&sha256(&mls)) {
            self.dirty = true;
            self.missed = true;
            if let Some(new) = self.try_on(&key, &state, &mls)? {
                self.feed(new)?;
            }
        }
        Ok(true)
    }

    /// A new state has the key `key`: what waited for it.
    fn feed(&mut self, key: String) -> Result<(), MeshError> {
        let now = self.event_time;
        let mut keys = vec![key];
        while let Some(key) = keys.pop() {
            let mut fit = Vec::new();
            self.meta.deferred_payloads.retain(|p| {
                let mls = B64.decode(payload_of(p)).ok().and_then(|b| open(&key, &b));
                let keep = mls.is_none();
                fit.extend(mls.map(|m| (p.clone(), m)));
                keep
            });
            // A commit can need a proposal sent before it.
            fit.sort_by_key(|(_, m)| {
                parse(m).is_some_and(|p| p.content_type() == ContentType::Commit)
            });
            for (p, mls) in fit {
                self.untimed(&p);
                // Its state may be gone already: there were too many.
                let state = self
                    .meta
                    .sides
                    .iter()
                    .find(|s| s.key.as_ref() == Some(&key))
                    .map(|s| s.after.clone());
                if let Some(state) = state
                    && self.mark_seen(&sha256(&mls))
                {
                    keys.extend(self.try_on(&key, &state, &mls)?);
                }
            }
        }
        self.event_time = now;
        Ok(())
    }

    /// Process `mls` on the state with `key`. A commit makes a new state,
    /// whose key this returns.
    fn try_on(&mut self, key: &str, state: &Dump, mls: &[u8]) -> Result<Option<String>, MeshError> {
        let digest = sha256(mls);
        let Some(proto) = parse(mls) else {
            return Ok(None);
        };
        let mut copy = self.copy_at(state)?;
        let changes = match copy.apply(proto, digest, mls) {
            Ok(c) => c,
            Err(e) => {
                tracing::debug!("a message of another branch: {e}");
                return Ok(None);
            }
        };
        self.dirty = true;
        if let Some(mut applied) = copy.meta.history.pop() {
            applied.snapshot = Dump::new();
            let new = copy
                .group
                .as_ref()
                .and_then(|_| copy.meta.epoch_keys.last())
                .map(|(_, k)| k.clone());
            self.meta.sides.push(Side {
                applied,
                parent: key.to_string(),
                after: if new.is_some() {
                    dump(&copy.provider.storage)
                } else {
                    Dump::new()
                },
                key: new.clone(),
                words: BTreeSet::new(),
                used: copy.meta.used_key_packages.into_iter().collect(),
                heard: Vec::new(),
            });
            self.bound_sides();
            return Ok(new);
        }
        let epoch = copy.epoch();
        let Some(side) = self
            .meta
            .sides
            .iter_mut()
            .find(|s| s.key.as_deref() == Some(key))
        else {
            return Ok(None);
        };
        for c in changes {
            match c {
                // Only what was sent from this very state speaks for it.
                Change::App(ev) if epoch.is_some_and(|e| copy.meta.witnesses.contains_key(&e)) => {
                    side.words.insert(hex::encode(xonly(&ev.pubkey)));
                    if side.heard.len() < HEARD_KEEP {
                        side.heard.push(ev);
                    }
                }
                Change::LeaveRequested(_) => side.after = dump(&copy.provider.storage),
                _ => {}
            }
        }
        Ok(None)
    }

    /// Whoever made the most of too many commits loses its oldest: one
    /// member cannot push out another's.
    fn bound_sides(&mut self) {
        let sides = &mut self.meta.sides;
        while sides.len() > SIDES_KEEP {
            let mut made: BTreeMap<[u8; 32], usize> = BTreeMap::new();
            for s in sides.iter() {
                *made.entry(s.applied.committer).or_default() += 1;
            }
            let last = |s: &Side| {
                s.key
                    .as_ref()
                    .is_none_or(|k| sides.iter().all(|o| o.parent != *k))
            };
            let i = (0..sides.len())
                .filter(|i| last(&sides[*i]))
                .max_by_key(|i| (made[&sides[*i].applied.committer], std::cmp::Reverse(*i)));
            sides.remove(i.unwrap_or(0));
        }
    }

    /// Drop commits that no longer lead back to this device's history.
    fn prune_sides(&mut self) {
        loop {
            let keys: BTreeSet<&String> = self
                .meta
                .sides
                .iter()
                .filter_map(|s| s.key.as_ref())
                .collect();
            let keep: Vec<bool> = self
                .meta
                .sides
                .iter()
                .map(|s| keys.contains(&s.parent) || self.position(&s.parent).is_some())
                .collect();
            if keep.iter().all(|k| *k) {
                return;
            }
            let mut keep = keep.into_iter();
            self.meta.sides.retain(|_| keep.next().unwrap_or(true));
            self.dirty = true;
        }
    }

    /// Follow the branch the rule picks, when it is another than this
    /// device's. Not under a commit being published: `confirm` and
    /// `abandon` do it then.
    pub(super) fn settle(&mut self) -> Result<Vec<Change>, MeshError> {
        let mut out = Vec::new();
        // Before built-in relays it can take several steps.
        for _ in 0..=SIDES_KEEP {
            if self.meta.sides.is_empty() || self.pending.is_some() || self.group.is_none() {
                break;
            }
            self.prune_sides();
            // Entries from before 0.11 do not have it.
            for i in 0..self.meta.history.len() {
                if self.meta.history[i].before.is_none() {
                    let before = self.copy_at(&self.meta.history[i].snapshot)?.before();
                    self.meta.history[i].before = Some(before);
                }
            }
            match self.choose() {
                None => break,
                Some(Choice::Out) => {
                    out.extend(self.forget_group());
                    break;
                }
                Some(Choice::Take(at, path)) => out.extend(self.take(at, &path)?),
            }
            self.dirty = true;
        }
        Ok(out)
    }

    /// The commits from this device's history to the side commit `i`, and
    /// where they leave it.
    fn path_to(&self, i: usize) -> Option<(usize, Vec<usize>)> {
        let sides = &self.meta.sides;
        let mut path = vec![i];
        loop {
            let parent = &sides[*path.last()?].parent;
            if let Some(at) = self.position(parent) {
                path.reverse();
                return Some((at, path));
            }
            path.push(
                sides
                    .iter()
                    .position(|s| s.key.as_ref() == Some(parent))
                    .filter(|p| !path.contains(p))?,
            );
        }
    }

    fn choose(&self) -> Option<Choice> {
        static NOBODY: BTreeSet<String> = BTreeSet::new();
        let sides = &self.meta.sides;
        let words = |epoch: u64| self.meta.witnesses.get(&epoch).unwrap_or(&NOBODY);
        let own: Vec<Link> = self
            .meta
            .history
            .iter()
            .map(|a| Link {
                commit: a,
                words: words(a.parent_epoch + 1),
            })
            .collect();
        let link = |i: &usize| Link {
            commit: &sides[*i].applied,
            words: &sides[*i].words,
        };
        let new_rule = |i: usize| sides[i].applied.before.as_ref().is_some_and(|b| b.built_in);

        // Devices older than built-in relays compare branches by another
        // rule, and all must agree: the state at the fork, the same for
        // every device, says which rule holds. Theirs looks at one commit
        // at a time.
        let mut old: Option<(usize, usize)> = None;
        for (i, s) in sides.iter().enumerate() {
            let Some(at) = self.position(&s.parent).filter(|_| !new_rule(i)) else {
                continue;
            };
            let theirs = [link(&i)];
            let wins = own[at..].is_empty() || wins_by_the_old_rule(&theirs, &own[at..]);
            if wins && old.is_none_or(|(o, _)| wins_by_the_old_rule(&theirs, &[link(&o)])) {
                old = Some((i, at));
            }
        }
        if let Some((i, at)) = old {
            return Some(if sides[i].key.is_some() {
                Choice::Take(at, vec![i])
            } else {
                Choice::Out
            });
        }

        let chain = |at: usize, path: &[usize]| -> Vec<Link> {
            own[..at]
                .iter()
                .copied()
                .chain(path.iter().map(link))
                .collect()
        };
        let reach = |i: usize| self.path_to(i).filter(|(_, p)| new_rule(p[0]));
        let mut all: Vec<(Vec<Link>, Option<Choice>)> = vec![(own.clone(), None)];
        let mut gone = Vec::new();
        for (i, s) in sides.iter().enumerate() {
            let Some((at, path)) = reach(i) else { continue };
            match &s.key {
                None => gone.push(chain(at, &path)),
                // Only the end of a branch stands for it.
                Some(k) if sides.iter().any(|o| o.parent == *k && o.key.is_some()) => {}
                Some(_) => all.push((chain(at, &path), Some(Choice::Take(at, path)))),
            }
        }
        // Three branches can beat each other in a circle: everyone goes
        // through them in the same order.
        all.sort_by_key(|(c, _)| c.last().map(|l| l.commit.digest));
        let best = all.into_iter().reduce(|best, next| {
            if compare(&next.0, &best.0).0 {
                next
            } else {
                best
            }
        })?;
        if best.1.is_some() {
            return best.1;
        }
        // Forgetting the mesh cannot be taken back: only for a branch that
        // is clearly the longer.
        gone.iter()
            .any(|c| compare(c, &own).1)
            .then_some(Choice::Out)
    }

    /// Move to the branch `path`, which leaves this device's history at
    /// position `at`.
    fn take(&mut self, at: usize, path: &[usize]) -> Result<Vec<Change>, MeshError> {
        let new_rule = self.meta.sides[path[0]]
            .applied
            .before
            .as_ref()
            .is_some_and(|b| b.built_in);
        let taken: Vec<Side> = path.iter().map(|i| self.meta.sides[*i].clone()).collect();
        if !new_rule {
            // As older devices do: what they leave is gone for good.
            let mut on: BTreeSet<String> = taken.iter().filter_map(|s| s.key.clone()).collect();
            for _ in 0..SIDES_KEEP {
                on.extend(
                    self.meta
                        .sides
                        .iter()
                        .filter(|s| on.contains(&s.parent))
                        .filter_map(|s| s.key.clone())
                        .collect::<Vec<_>>(),
                );
            }
            self.meta.sides.retain(|s| on.contains(&s.parent));
        }
        self.meta
            .sides
            .retain(|s| taken.iter().all(|t| t.applied.digest != s.applied.digest));

        let mut lost = self.meta.history.split_off(at);
        // Packages only they used are fresh again.
        self.meta
            .used_key_packages
            .retain(|u| !lost.iter().any(|a| a.used.contains(u)));
        let fork = taken[0].applied.parent_epoch;
        let here = dump(&self.provider.storage);
        let mut state = lost
            .first()
            .map_or_else(|| here.clone(), |a| a.snapshot.clone());
        if new_rule {
            // The branch left here, with who spoke on it: it may win again.
            for i in 0..lost.len() {
                let epoch = lost[i].parent_epoch;
                let (Some(parent), Some(key)) =
                    (self.key_at(epoch).cloned(), self.key_at(epoch + 1).cloned())
                else {
                    break;
                };
                let after = lost
                    .get(i + 1)
                    .map_or_else(|| here.clone(), |next| next.snapshot.clone());
                let applied = Applied {
                    snapshot: Dump::new(),
                    ..without_snapshot(&mut lost[i])
                };
                let words = self.meta.witnesses.remove(&(epoch + 1)).unwrap_or_default();
                let used = applied.used.clone();
                self.meta.sides.push(Side {
                    applied,
                    parent,
                    key: Some(key),
                    after,
                    words,
                    used,
                    heard: Vec::new(),
                });
            }
            self.bound_sides();
        }

        self.meta.witnesses.retain(|e, _| *e <= fork);
        // It may have been said on the branch left.
        self.meta.heard_at.clear();
        self.meta.epoch_keys.retain(|(e, _)| *e <= fork);
        let (mut removals, mut added) = (VecDeque::new(), BTreeMap::new());
        let mut heard = Vec::new();
        let count = taken.len();
        for (i, s) in taken.into_iter().enumerate() {
            let mut a = s.applied;
            record_moves(&a, self.meta.history.last(), &mut removals, &mut added);
            let epoch = a.parent_epoch + 1;
            a.snapshot = std::mem::replace(&mut state, s.after);
            self.meta.history.push(a);
            self.meta.witnesses.insert(epoch, s.words);
            // `note_epoch` adds the last.
            if i + 1 < count {
                self.meta.epoch_keys.extend(s.key.map(|k| (epoch, k)));
            }
            for u in s.used {
                if !self.meta.used_key_packages.contains(&u) {
                    self.meta.used_key_packages.push_back(u);
                }
            }
            heard.extend(s.heard);
        }
        self.provider.storage = restore(&state)?;
        self.reload()?;

        let known: BTreeSet<String> = removals
            .iter()
            .map(|r: &Removal| r.device.clone())
            .collect();
        self.meta.removals.retain(|r| {
            !known.contains(&r.device) && added.get(&r.device).is_none_or(|t| *t <= r.at)
        });
        self.meta.removals.extend(removals);
        self.meta.added.extend(added);
        self.check_removals(Undone::Yes);
        self.note_epoch()?;
        let held: BTreeSet<[u8; 32]> = self.held_out().iter().map(xonly).collect();
        let mut changes: Vec<Change> = lost
            .iter()
            .map(|a| {
                let again = a.only_removed
                    && !a.removed.is_empty()
                    && a.removed.iter().all(|d| held.contains(d));
                let added = a
                    .added
                    .iter()
                    .filter_map(|d| nostr::key::PublicKey::from_slice(d).ok())
                    .collect();
                Change::Superseded {
                    digest: a.digest,
                    own: a.own && !again,
                    added,
                }
            })
            .collect();
        changes.push(Change::Roster(self.roster()));
        changes.extend(heard.into_iter().map(Change::App));
        changes.extend(self.retry_deferred()?);
        Ok(changes)
    }
}

fn without_snapshot(a: &mut Applied) -> Applied {
    let snapshot = std::mem::take(&mut a.snapshot);
    let out = a.clone();
    a.snapshot = snapshot;
    out
}

/// `payload` opened with a state's key.
fn open(key: &str, payload: &[u8]) -> Option<Vec<u8>> {
    let mut k = [0u8; 32];
    hex::decode_to_slice(key, &mut k).ok()?;
    transport::decrypt_group_payload(&k, payload)
}

fn parse(mls: &[u8]) -> Option<ProtocolMessage> {
    ProtocolMessage::try_from(MlsMessageIn::tls_deserialize_exact(mls).ok()?).ok()
}

/// Add whom `a`, which follows `previous`, removed and added.
pub(super) fn record_moves(
    a: &Applied,
    previous: Option<&Applied>,
    removals: &mut VecDeque<Removal>,
    added: &mut BTreeMap<String, u64>,
) {
    // An event's time is not signed by the committer: anyone in the mesh can
    // wrap a commit again with another. It follows the one before it in the
    // history, give or take two clocks.
    let made = |a: &Applied| a.message.split_once(':')?.0.parse::<u64>().ok();
    let floor = previous
        .and_then(made)
        .unwrap_or(0)
        .saturating_sub(super::CLOCK_SLACK_SECS);
    let at = made(a).unwrap_or_else(now_secs).max(floor).min(now_secs());
    for id in a.added.iter().map(hex::encode) {
        removals.retain(|r| r.device != id);
        added.insert(id, at);
    }
    for id in a.removed.iter().map(hex::encode) {
        removals.retain(|r| r.device != id);
        added.remove(&id);
        removals.push_back(Removal {
            device: id,
            by: hex::encode(a.committer),
            at,
            undone: Undone::No,
        });
    }
    while removals.len() > super::REMOVALS_KEEP {
        removals.pop_front();
    }
}

/// Whether the branch `a` wins over `b`, and whether it is the longer. Both
/// begin with the same commits.
fn compare(a: &[Link], b: &[Link]) -> (bool, bool) {
    let same = a
        .iter()
        .zip(b)
        .take_while(|(x, y)| x.commit.digest == y.commit.digest)
        .count();
    let (a, b) = (&a[same..], &b[same..]);
    let (Some(end_a), Some(end_b)) = (a.last(), b.last()) else {
        return (b.is_empty() && !a.is_empty(), b.is_empty() && !a.is_empty());
    };
    let nobody = BTreeSet::new();
    let at_fork = a[0].commit.before.as_ref().map_or(&nobody, |f| &f.members);
    // A device the other branch removes cannot make its own branch longer,
    // nor can devices it added there: a stolen one could undo its removal
    // that way, in private and whenever it liked.
    let (gone_by_a, gone_by_b) = (silenced(a, b, at_fork), silenced(b, a, at_fork));
    // The two last committers do not count as witnesses: each has spoken on
    // its own branch before it heard of the other, so counting them would
    // make both devices keep their own branch for good.
    let committers = [end_a.commit.committer, end_b.commit.committer];
    let branch = |of: &[Link], gone: &BTreeSet<[u8; 32]>, end: &Applied| {
        let counts = |w: &String| {
            let mut id = [0u8; 32];
            hex::decode_to_slice(w, &mut id).is_ok()
                && at_fork.contains(&id)
                && !gone.contains(&id)
                && !committers.contains(&id)
        };
        Branch {
            depth: of
                .iter()
                .filter(|l| {
                    at_fork.contains(&l.commit.committer) && !gone.contains(&l.commit.committer)
                })
                .count() as u64,
            witnesses: of
                .iter()
                .map(|l| l.words.iter().filter(|w| counts(w)).count())
                .collect(),
            tip: (!end.privileged, end.committer, end.digest),
        }
    };
    let (a, b) = (
        branch(a, &gone_by_b, end_a.commit),
        branch(b, &gone_by_a, end_b.commit),
    );
    tracing::debug!(
        a = a.effective_depth(),
        b = b.effective_depth(),
        "comparing branches"
    );
    (a.beats(&b), a.effective_depth() > b.effective_depth())
}

/// The rule of Noscat 0.10: only the first commit of the other branch
/// counts, and every witness.
fn wins_by_the_old_rule(theirs: &[Link; 1], ours: &[Link]) -> bool {
    let Some(end) = ours.last() else { return true };
    let committers = [
        hex::encode(end.commit.committer),
        hex::encode(theirs[0].commit.committer),
    ];
    let branch = |of: &[Link], end: &Applied| Branch {
        depth: of.len() as u64,
        witnesses: of
            .iter()
            .map(|l| l.words.iter().filter(|w| !committers.contains(w)).count())
            .collect(),
        tip: (!end.privileged, end.committer, end.digest),
    };
    branch(theirs, theirs[0].commit).beats(&branch(ours, end.commit))
}

/// The devices whose word does not count on `other`, because `branch` removes
/// them. Who removes must have been a member at the fork and not be removed on
/// `other` itself: else a stolen device, once removed, could silence every
/// device that knows by removing them all. Two that remove each other are both
/// silenced: nothing tells which of them is the stolen one.
fn silenced(branch: &[Link], other: &[Link], at_fork: &BTreeSet<[u8; 32]>) -> BTreeSet<[u8; 32]> {
    let pairs = |b: &[Link]| -> BTreeSet<([u8; 32], [u8; 32])> {
        let counted = b
            .iter()
            .map(|l| l.commit)
            .filter(|a| at_fork.contains(&a.committer));
        counted
            .flat_map(|a| a.removed.iter().map(|d| (a.committer, *d)))
            .collect()
    };
    let against = pairs(other);
    let heard = |by: &[u8; 32], d: &[u8; 32]| {
        against.contains(&(*d, *by)) || !against.iter().any(|(_, gone)| gone == by)
    };
    pairs(branch)
        .into_iter()
        .filter(|(by, d)| heard(by, d))
        .map(|(_, d)| d)
        .collect()
}

/// A branch from a fork shared with another, for Marmot's branch order.
struct Branch {
    depth: u64,
    /// Distinct app senders at each epoch.
    witnesses: Vec<usize>,
    /// Its last commit: privileged before ordinary, then the lower
    /// committer, then the lower digest.
    tip: (bool, [u8; 32], [u8; 32]),
}

impl Branch {
    fn quorum(&self) -> bool {
        self.witnesses.iter().any(|n| *n >= 2)
    }
    fn effective_depth(&self) -> u64 {
        self.depth + u64::from(self.quorum())
    }
    fn score(&self) -> usize {
        self.witnesses.iter().map(|n| (*n).min(2)).sum()
    }
    /// Whether `self` wins over `other` (convergence.md, "Branch selection").
    fn beats(&self, other: &Self) -> bool {
        let key = |b: &Self| {
            (
                b.effective_depth(),
                b.quorum(),
                b.score(),
                std::cmp::Reverse(b.tip),
            )
        };
        key(self) > key(other)
    }
}
