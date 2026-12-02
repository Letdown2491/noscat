//! Multi-device scenarios for [`MeshGroup`]: every test drives several
//! devices through the same events a relay would carry, in memory.

use super::*;
use nostr::prelude::{EventBuilder, FinalizeEvent as _, Kind};

const RELAY: &str = "wss://relay.example";

struct Dev {
    id: Identity,
    dir: PathBuf,
    g: MeshGroup,
}

impl Dev {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "noscat-marmot-{}-{}-{tag}",
            std::process::id(),
            rand::random::<u32>()
        ));
        let id = Identity::generate();
        let g = MeshGroup::open(&dir, &id).unwrap();
        Self { id, dir, g }
    }

    fn pk(&self) -> PublicKey {
        self.id.public_key()
    }

    fn roster(&self) -> BTreeSet<PublicKey> {
        self.g.members().unwrap().into_iter().map(|m| m.device).collect()
    }

    fn reopen(&mut self) {
        self.g = MeshGroup::open(&self.dir, &self.id).unwrap();
    }
}

impl Drop for Dev {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn set(devs: &[&Dev]) -> BTreeSet<PublicKey> {
    devs.iter().map(|d| d.pk()).collect()
}

/// Admin `a` adds `new`: publish, confirm, deliver the Welcome.
fn invite(a: &mut Dev, new: &mut Dev) -> Event {
    let kp = new.g.key_package_event().unwrap();
    let out = a.g.add(&[kp]).unwrap();
    a.g.confirm().unwrap();
    assert_eq!(out.welcomes.len(), 1);
    let gw = a.g.wrap_welcome(&out.welcomes[0]).unwrap();
    let changes = new.g.join(&gw, Some(a.pk())).unwrap().expect("welcome is for this device");
    assert!(matches!(changes.as_slice(), [Change::Roster(_)]));
    out.commit
}

fn apps(changes: &[Change]) -> Vec<&AppEvent> {
    changes
        .iter()
        .filter_map(|c| match c {
            Change::App(e) => Some(e),
            _ => None,
        })
        .collect()
}

fn mesh_of_two() -> (Dev, Dev) {
    let mut a = Dev::new("a");
    let mut b = Dev::new("b");
    a.g.create("home", &[RELAY.into()]).unwrap();
    invite(&mut a, &mut b);
    (a, b)
}

#[test]
fn create_invite_and_talk() {
    let (mut a, mut b) = mesh_of_two();
    assert_eq!(a.roster(), set(&[&a, &b]));
    assert_eq!(b.roster(), set(&[&a, &b]));
    assert_eq!(b.g.name().unwrap(), "home");
    assert_eq!(b.g.relays().unwrap(), [RELAY]);
    assert_eq!(a.g.epoch(), b.g.epoch());
    assert_eq!(a.g.routing_ids(), b.g.routing_ids());
    // Every device is an admin.
    assert!(b.g.members().unwrap().iter().all(|m| m.admin));

    let ev = b.g.send_advert(Some(r#"{"x":1}"#), "laptop", true, false, false, &[]).unwrap();
    assert_eq!(ev.kind, Kind::Custom(GROUP_KIND));
    let got = a.g.process(&ev).unwrap();
    let got = apps(&got);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].pubkey, b.pk());
    assert_eq!(got[0].kind, MEMBER_ADVERT_KIND);
    assert_eq!(got[0].tag("name"), Some("laptop"));
    assert_eq!(got[0].tag("reachable"), Some("1"));
    // Duplicates are dropped; our own echo is ignored.
    assert!(a.g.process(&ev).unwrap().is_empty());
    assert!(b.g.process(&ev).unwrap().is_empty());
}

#[test]
fn third_device_and_removal() {
    let (mut a, mut b) = mesh_of_two();
    let mut c = Dev::new("c");
    // B (a joiner) can invite too: every device is an admin.
    let commit = invite(&mut b, &mut c);
    let ch = a.g.process(&commit).unwrap();
    assert!(matches!(ch.as_slice(), [Change::Roster(r)] if r.len() == 3));
    assert_eq!(a.roster(), set(&[&a, &b, &c]));
    assert_eq!(c.roster(), set(&[&a, &b, &c]));

    let ev = c.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), String::new()).unwrap();
    assert_eq!(apps(&a.g.process(&ev).unwrap()).len(), 1);
    assert_eq!(apps(&b.g.process(&ev).unwrap()).len(), 1);

    // A removes C.
    let out = a.g.remove(&[c.pk()]).unwrap();
    a.g.confirm().unwrap();
    b.g.process(&out.commit).unwrap();
    let gone = c.g.process(&out.commit).unwrap();
    assert_eq!(gone, [Change::Removed]);
    assert!(!c.g.in_mesh());
    assert_eq!(a.roster(), set(&[&a, &b]));
    assert_eq!(b.roster(), set(&[&a, &b]));
    assert!(b.g.members().unwrap().iter().all(|m| m.admin));

    // C's later messages no longer reach anyone; B and A still talk.
    let ev = b.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "hi".into()).unwrap();
    assert_eq!(apps(&a.g.process(&ev).unwrap()).len(), 1);
}

#[test]
fn leave_steps_down_then_self_removes() {
    let (mut a, mut b) = mesh_of_two();
    let out = b.g.step_down().unwrap();
    b.g.confirm().unwrap();
    a.g.process(&out.commit).unwrap();
    assert!(!a.g.members().unwrap().iter().find(|m| m.device == b.pk()).unwrap().admin);

    let req = b.g.leave_request().unwrap();
    let ch = a.g.process(&req).unwrap();
    assert_eq!(ch, [Change::LeaveRequested(b.pk())]);
    let out = a.g.commit_pending().unwrap().expect("a SelfRemove to commit");
    a.g.confirm().unwrap();
    assert_eq!(a.roster(), set(&[&a]));
    assert_eq!(b.g.process(&out.commit).unwrap(), [Change::Removed]);
}

#[test]
fn sole_admin_cannot_step_down() {
    let mut a = Dev::new("a");
    a.g.create("solo", &[RELAY.into()]).unwrap();
    assert!(matches!(a.g.step_down(), Err(MeshError::NotAllowed(_))));
}

#[test]
fn abandoned_commit_changes_nothing() {
    let (mut a, mut b) = mesh_of_two();
    let mut c = Dev::new("c");
    let kp = c.g.key_package_event().unwrap();
    let epoch = a.g.epoch();
    a.g.add(&[kp]).unwrap();
    assert!(matches!(a.g.remove(&[b.pk()]), Err(MeshError::Pending)));
    a.g.abandon().unwrap();
    assert_eq!(a.g.epoch(), epoch);
    assert_eq!(a.roster(), set(&[&a, &b]));
    // The mesh still works.
    let ev = a.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), String::new()).unwrap();
    assert_eq!(apps(&b.g.process(&ev).unwrap()).len(), 1);
}

#[test]
fn state_survives_restart() {
    let (mut a, mut b) = mesh_of_two();
    a.reopen();
    b.reopen();
    assert_eq!(a.roster(), set(&[&a, &b]));
    let ev = a.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "after restart".into()).unwrap();
    let got = b.g.process(&ev).unwrap();
    assert_eq!(apps(&got)[0].content, "after restart");
    // And a membership change after restart.
    let mut c = Dev::new("c");
    let commit = invite(&mut a, &mut c);
    b.g.process(&commit).unwrap();
    assert_eq!(b.roster(), set(&[&a, &b, &c]));
}

#[test]
fn history_lives_in_its_own_file_and_survives_restart() {
    let (mut a, _b) = mesh_of_two();
    let mut c = Dev::new("c");
    invite(&mut a, &mut c);
    let history = |d: &Dev| d.g.meta.history.iter().map(|h| (h.parent_epoch, h.digest)).collect::<Vec<_>>();
    let before = history(&a);
    assert!(!before.is_empty());
    let state = std::fs::read(a.dir.join(STATE_FILE)).unwrap();
    let state: serde_json::Value = serde_json::from_slice(&state).unwrap();
    assert!(state["meta"].get("history").is_none(), "history is not in the state file");
    assert!(a.dir.join(HISTORY_FILE).exists());
    a.reopen();
    assert_eq!(history(&a), before);
}

#[test]
fn state_with_history_inside_migrates() {
    let (mut a, _b) = mesh_of_two();
    let before: Vec<_> = a.g.meta.history.iter().map(|h| h.digest).collect();
    // Rewrite the files as 0.7 had them: history inside the state file.
    let mut state: serde_json::Value = serde_json::from_slice(&std::fs::read(a.dir.join(STATE_FILE)).unwrap()).unwrap();
    let h: serde_json::Value = serde_json::from_slice(&std::fs::read(a.dir.join(HISTORY_FILE)).unwrap()).unwrap();
    state["meta"]["history"] = h["history"].clone();
    std::fs::write(a.dir.join(STATE_FILE), serde_json::to_vec(&state).unwrap()).unwrap();
    std::fs::remove_file(a.dir.join(HISTORY_FILE)).unwrap();
    a.reopen();
    assert_eq!(a.g.meta.history.iter().map(|h| h.digest).collect::<Vec<_>>(), before);
    assert!(a.dir.join(HISTORY_FILE).exists(), "migrated to its own file");
}

#[test]
fn an_older_snapshot_never_lands_over_a_newer_one() {
    let (mut a, b) = mesh_of_two();
    let old = a.g.snapshot().unwrap();
    let ev = a.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "x".into()).unwrap();
    drop(ev);
    let new = a.g.snapshot().unwrap();
    let new_bytes = new.state.1.clone();
    new.write().unwrap();
    old.write().unwrap();
    assert_eq!(std::fs::read(a.dir.join(STATE_FILE)).unwrap(), new_bytes);
    drop(b);
}

#[test]
fn welcome_from_unexpected_inviter_is_refused() {
    let mut a = Dev::new("a");
    let mut b = Dev::new("b");
    a.g.create("home", &[RELAY.into()]).unwrap();
    let kp = b.g.key_package_event().unwrap();
    let out = a.g.add(&[kp]).unwrap();
    a.g.confirm().unwrap();
    let gw = a.g.wrap_welcome(&out.welcomes[0]).unwrap();
    let stranger = Keys::generate().public_key();
    assert!(matches!(b.g.join(&gw, Some(stranger)), Err(MeshError::Welcome(_))));
    assert!(!b.g.in_mesh());
    // The key package is still usable for the right inviter.
    assert!(b.g.join(&gw, Some(a.pk())).unwrap().is_some());
}

#[test]
fn key_package_from_another_author_is_refused() {
    let mut a = Dev::new("a");
    let mut b = Dev::new("b");
    a.g.create("home", &[RELAY.into()]).unwrap();
    let kp = b.g.key_package_event().unwrap();
    // Re-sign B's package content under a different author.
    let forged = EventBuilder::new(kp.kind, kp.content.clone())
        .tags(kp.tags.iter().cloned())
        .finalize(&Keys::generate())
        .unwrap();
    assert!(matches!(a.g.add(&[forged]), Err(MeshError::KeyPackage(_))));
}

#[test]
fn messages_from_a_future_epoch_wait_for_the_commit() {
    let (mut a, mut b) = mesh_of_two();
    let mut c = Dev::new("c");
    let commit = invite(&mut a, &mut c);
    // C speaks at the new epoch before B has seen the commit.
    let ev = c.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "early".into()).unwrap();
    assert!(b.g.process(&ev).unwrap().is_empty());
    let ch = b.g.process(&commit).unwrap();
    assert_eq!(apps(&ch).len(), 1, "the deferred message is delivered after the commit: {ch:?}");
}

#[test]
fn concurrent_commits_converge() {
    let (mut a, mut b) = mesh_of_two();
    let mut c = Dev::new("c");
    let mut d = Dev::new("d");
    // A and B each add someone at the same epoch.
    let kc = c.g.key_package_event().unwrap();
    let kd = d.g.key_package_event().unwrap();
    let oa = a.g.add(&[kc]).unwrap();
    let ob = b.g.add(&[kd]).unwrap();
    a.g.confirm().unwrap();
    b.g.confirm().unwrap();
    assert_eq!(a.g.epoch(), b.g.epoch());
    // Each now sees the other's competing commit.
    let ca = a.g.process(&ob.commit).unwrap();
    let cb = b.g.process(&oa.commit).unwrap();
    // Exactly one side switched branches, and both agree now.
    let superseded = |ch: &[Change]| ch.iter().any(|c| matches!(c, Change::Superseded { own: true, .. }));
    assert!(superseded(&ca) ^ superseded(&cb), "{ca:?} / {cb:?}");
    assert_eq!(a.roster(), b.roster());
    assert_eq!(a.g.epoch(), b.g.epoch());
    assert_eq!(a.g.current_key().unwrap(), b.g.current_key().unwrap());
    // And they can talk on the converged branch.
    let ev = a.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "after race".into()).unwrap();
    assert_eq!(apps(&b.g.process(&ev).unwrap()).len(), 1);
}

#[test]
fn group_events_use_fresh_keys_and_one_h_tag() {
    let (mut a, _b) = mesh_of_two();
    let e1 = a.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), String::new()).unwrap();
    let e2 = a.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), String::new()).unwrap();
    assert_ne!(e1.pubkey, e2.pubkey);
    assert_ne!(e1.pubkey, a.pk());
    assert_eq!(e1.tags.iter().filter(|t| t.as_slice()[0] == "h").count(), 1);
}

/// Key packages are addressable (kind 30443, one slot per device): a relay
/// keeps only the newest and rejects a replacement that is not newer. A
/// device publishes one at start and `join` publishes another at once, so
/// two in the same second must still be strictly ordered, and the order
/// must survive a reopen (the next process).
#[test]
fn key_packages_get_strictly_increasing_timestamps() {
    let mut d = Dev::new("kp-ts");
    let a = d.g.key_package_event().unwrap();
    let b = d.g.key_package_event().unwrap();
    assert!(b.created_at > a.created_at, "{} !> {}", b.created_at, a.created_at);
    d.reopen();
    let c = d.g.key_package_event().unwrap();
    assert!(c.created_at > b.created_at, "{} !> {}", c.created_at, b.created_at);
}

#[test]
fn relays_and_private_mode_reach_members() {
    let (mut a, mut b) = mesh_of_two();
    let own = "wss://relay.mesh.example".to_string();
    let out = a.g.set_relays(&[own.clone()]).unwrap();
    a.g.confirm().unwrap();
    b.g.process(&out.commit).unwrap();
    assert_eq!(b.g.relays().unwrap(), [own.clone()]);
    assert!(!b.g.is_private());
    // Same routing id: members keep their subscriptions.
    assert_eq!(a.g.routing_ids(), b.g.routing_ids());

    let out = a.g.set_private(true).unwrap();
    a.g.confirm().unwrap();
    b.g.process(&out.commit).unwrap();
    assert!(a.g.is_private() && b.g.is_private());
    assert!(matches!(b.g.set_private(true), Err(MeshError::NotAllowed(_))));

    // Any admin can make it shared again.
    let out = b.g.set_private(false).unwrap();
    b.g.confirm().unwrap();
    a.g.process(&out.commit).unwrap();
    assert!(!a.g.is_private());
    assert!(matches!(a.g.set_relays(&[own]), Err(MeshError::NotAllowed(_))));
    assert!(a.g.set_relays(&["https://not-a-relay".into()]).is_err());
}

fn state_of(d: &Dev, who: &Dev) -> MemberState {
    d.g.members().unwrap().into_iter().find(|m| m.device == who.pk()).expect("member").state
}

#[test]
fn a_joined_device_keeps_no_key_package() {
    let mut a = Dev::new("a");
    let mut b = Dev::new("b");
    a.g.create("home", &[RELAY.into()]).unwrap();
    let kp = b.g.key_package_event().unwrap();
    let out = a.g.add(&[kp]).unwrap();
    a.g.confirm().unwrap();
    let gw = a.g.wrap_welcome(&out.welcomes[0]).unwrap();
    let r = b.g.meta.key_packages[0].key_package_ref.clone();
    b.g.join(&gw, Some(a.pk())).unwrap().unwrap();
    assert!(b.g.meta.key_packages.is_empty());
    let stored: Option<KeyPackageBundle> = b.g.provider.storage.key_package(&key_package_ref(&r).unwrap()).unwrap();
    assert!(stored.is_none(), "the private key of the used key package is gone");
    // And it stays gone across a restart.
    b.reopen();
    assert!(b.g.meta.key_packages.is_empty());
    // A second copy of the same Welcome finds nothing to open.
    assert!(matches!(b.g.join(&gw, Some(a.pk())), Err(MeshError::AlreadyInMesh)));
}

#[test]
fn a_used_key_package_is_refused() {
    let (mut a, mut b) = mesh_of_two();
    let mut c = Dev::new("c");
    let kp = c.g.key_package_event().unwrap();
    let out = a.g.add(std::slice::from_ref(&kp)).unwrap();
    a.g.confirm().unwrap();
    b.g.process(&out.commit).unwrap();
    let gw = a.g.wrap_welcome(&out.welcomes[0]).unwrap();
    c.g.join(&gw, Some(a.pk())).unwrap().unwrap();
    // C is removed (while offline, say), and its used key package is still
    // on a relay. Neither the member that added it nor one that only saw
    // the Add may use it again: C could never open that Welcome.
    let out = b.g.remove(&[c.pk()]).unwrap();
    b.g.confirm().unwrap();
    a.g.process(&out.commit).unwrap();
    for d in [&mut a, &mut b] {
        match d.g.add(std::slice::from_ref(&kp)) {
            Err(MeshError::KeyPackage(e)) => assert!(e.contains("already used"), "{e}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }
    // The used refs survive a restart.
    a.reopen();
    assert!(matches!(a.g.add(std::slice::from_ref(&kp)), Err(MeshError::KeyPackage(_))));
    // A fresh key package works.
    c.g.forget().unwrap();
    let fresh = c.g.key_package_event().unwrap();
    a.g.add(&[fresh]).unwrap();
    a.g.confirm().unwrap();
}

#[test]
fn a_new_member_is_pending_until_it_speaks() {
    let (mut a, mut b) = mesh_of_two();
    // Members from before a device joined count as seen.
    assert_eq!(state_of(&b, &a), MemberState::Active);
    assert_eq!(state_of(&a, &a), MemberState::Active);
    // Pending on the member that added it.
    assert_eq!(state_of(&a, &b), MemberState::Pending);
    let mut c = Dev::new("c");
    let commit = invite(&mut a, &mut c);
    b.g.process(&commit).unwrap();
    // And on a member that only saw the Add.
    assert_eq!(state_of(&b, &c), MemberState::Pending);
    // Its first message makes it active.
    let ev = c.g.send_advert(None, "phone", false, false, false, &[]).unwrap();
    a.g.process(&ev).unwrap();
    b.g.process(&ev).unwrap();
    assert_eq!(state_of(&a, &c), MemberState::Active);
    assert_eq!(state_of(&b, &c), MemberState::Active);
    // B never spoke; once the deadline has passed it shows as never joined.
    *a.g.meta.unseen.get_mut(&b.pk().to_hex()).unwrap() -= WELCOME_DEADLINE_SECS + 1;
    assert_eq!(state_of(&a, &b), MemberState::NeverJoined);
    // A member that leaves drops out of the bookkeeping.
    a.g.remove(&[b.pk()]).unwrap();
    a.g.confirm().unwrap();
    assert!(!a.g.meta.unseen.contains_key(&b.pk().to_hex()));
}

#[test]
fn owed_welcomes_back_off_and_end_when_the_member_shows_up() {
    let mut a = Dev::new("a");
    let mut b = Dev::new("b");
    a.g.create("home", &[RELAY.into()]).unwrap();
    let kp = b.g.key_package_event().unwrap();
    let out = a.g.add(&[kp]).unwrap();
    a.g.confirm().unwrap();
    let w = &out.welcomes[0];
    assert!(w.deliver_until > now_secs() && w.deliver_until <= now_secs() + WELCOME_DEADLINE_SECS);
    a.g.owe_welcomes(&out.welcomes).unwrap();
    // Due at once.
    let due = a.g.due_welcomes();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].invitee, b.pk());
    // No relay took it: retried after 30 s, not now.
    a.g.welcome_attempted(&b.pk(), false).unwrap();
    assert!(a.g.due_welcomes().is_empty());
    let o = &a.g.meta.owed_welcomes[0];
    assert_eq!(o.backoff, WELCOME_RETRY_MIN_SECS);
    // Accepted: the slower schedule.
    a.g.welcome_attempted(&b.pk(), true).unwrap();
    assert_eq!(a.g.meta.owed_welcomes[0].backoff, WELCOME_RESEND_MIN_SECS);
    // The member asks to join again: due now.
    assert!(a.g.welcome_wanted(&b.pk()));
    assert!(!a.g.welcome_wanted(&a.pk()));
    // Kept across a restart.
    a.reopen();
    let due = a.g.due_welcomes();
    assert_eq!(due.len(), 1);
    // Each resend is a fresh wrap that B can open.
    let gw1 = a.g.wrap_welcome(&due[0]).unwrap();
    let gw2 = a.g.wrap_welcome(&due[0]).unwrap();
    assert_ne!(gw1.id, gw2.id);
    b.g.join(&gw2, Some(a.pk())).unwrap().unwrap();
    // B speaks: nothing is owed any more.
    let ev = b.g.send_advert(None, "laptop", false, false, false, &[]).unwrap();
    a.g.process(&ev).unwrap();
    assert!(a.g.due_welcomes().is_empty());
    assert!(a.g.meta.owed_welcomes.is_empty());
}

#[test]
fn an_owed_welcome_ends_at_its_deadline() {
    let mut a = Dev::new("a");
    let mut b = Dev::new("b");
    a.g.create("home", &[RELAY.into()]).unwrap();
    let kp = b.g.key_package_event().unwrap();
    let out = a.g.add(&[kp]).unwrap();
    a.g.confirm().unwrap();
    a.g.owe_welcomes(&out.welcomes).unwrap();
    a.g.meta.owed_welcomes[0].deliver_until = now_secs() - 1;
    assert!(a.g.due_welcomes().is_empty());
    assert!(a.g.meta.owed_welcomes.is_empty());
}

/// A device publishes a key package at every start and again in `join`.
/// An inviter that used an early one (the device was stopped) keeps
/// resending that Welcome, so later publishes must carry the same package
/// (in newer events) instead of minting new ones that push it out.
#[test]
fn later_publishes_keep_an_earlier_key_package_usable() {
    let mut a = Dev::new("reuse-a");
    let mut b = Dev::new("reuse-b");
    a.g.create("home", &[RELAY.into()]).unwrap();
    let early = b.g.key_package_event().unwrap();
    let out = a.g.add(&[early.clone()]).unwrap();
    a.g.confirm().unwrap();
    let gw = a.g.wrap_welcome(&out.welcomes[0]).unwrap();
    // Restarted twice, joining each time: four more publishes.
    for _ in 0..2 {
        b.reopen();
        let start = b.g.key_package_event().unwrap();
        let join = b.g.key_package_event().unwrap();
        assert!(join.created_at > start.created_at && start.created_at > early.created_at);
        assert_eq!(join.content, early.content, "the same package, republished");
    }
    assert!(b.g.join(&gw, Some(a.pk())).unwrap().is_some(), "the early Welcome still opens");
}

#[test]
fn admins_committing_one_leave_converge_after_each_spoke() {
    // Two admins both commit a third member's leave, and each sends an
    // advert on its own branch before it sees the other's commit (the
    // order a real mesh gives). They must still end on one branch.
    let (mut a, mut b) = mesh_of_two();
    let mut c = Dev::new("c");
    let commit = invite(&mut a, &mut c);
    b.g.process(&commit).unwrap();
    let down = c.g.step_down().unwrap();
    c.g.confirm().unwrap();
    a.g.process(&down.commit).unwrap();
    b.g.process(&down.commit).unwrap();

    let req = c.g.leave_request().unwrap();
    a.g.process(&req).unwrap();
    b.g.process(&req).unwrap();
    let oa = a.g.commit_pending().unwrap().expect("a commits the leave");
    let ob = b.g.commit_pending().unwrap().expect("b commits the leave");
    a.g.confirm().unwrap();
    b.g.confirm().unwrap();
    let ea = a.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "a".into()).unwrap();
    let eb = b.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "b".into()).unwrap();

    a.g.process(&ob.commit).unwrap();
    a.g.process(&eb).unwrap();
    b.g.process(&oa.commit).unwrap();
    b.g.process(&ea).unwrap();

    assert_eq!(a.g.epoch(), b.g.epoch());
    assert_eq!(a.g.current_key().unwrap(), b.g.current_key().unwrap(), "a and b stayed on their own branches");
    let ev = a.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "after".into()).unwrap();
    assert_eq!(apps(&b.g.process(&ev).unwrap()).len(), 1);
}

#[test]
fn a_witness_arriving_after_the_race_moves_the_loser() {
    // As above with a third member D that takes A's commit first and
    // speaks on A's branch. B decides its race before D's message reaches
    // it; once it does, B moves to A's branch.
    let (mut a, mut b) = mesh_of_two();
    let mut c = Dev::new("c");
    let mut d = Dev::new("d");
    let commit = invite(&mut a, &mut c);
    b.g.process(&commit).unwrap();
    let commit = invite(&mut a, &mut d);
    b.g.process(&commit).unwrap();
    c.g.process(&commit).unwrap();
    let down = c.g.step_down().unwrap();
    c.g.confirm().unwrap();
    for x in [&mut a, &mut b, &mut d] {
        x.g.process(&down.commit).unwrap();
    }
    let req = c.g.leave_request().unwrap();
    for x in [&mut a, &mut b, &mut d] {
        x.g.process(&req).unwrap();
    }
    let oa = a.g.commit_pending().unwrap().expect("a commits the leave");
    let ob = b.g.commit_pending().unwrap().expect("b commits the leave");
    a.g.confirm().unwrap();
    b.g.confirm().unwrap();
    let ea = a.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "a".into()).unwrap();
    let eb = b.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "b".into()).unwrap();

    d.g.process(&oa.commit).unwrap();
    let ed = d.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "d".into()).unwrap();
    for ev in [&ed, &ob.commit, &eb] {
        a.g.process(ev).unwrap();
    }
    for ev in [&oa.commit, &ea, &ed] {
        b.g.process(ev).unwrap();
    }
    for ev in [&ob.commit, &eb, &ea] {
        d.g.process(ev).unwrap();
    }

    let key = a.g.current_key().unwrap();
    assert_eq!(b.g.current_key().unwrap(), key, "b is not on a's branch");
    assert_eq!(d.g.current_key().unwrap(), key, "d is not on a's branch");
    let ev = b.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "after".into()).unwrap();
    assert_eq!(apps(&a.g.process(&ev).unwrap()).len(), 1);
    assert_eq!(apps(&d.g.process(&ev).unwrap()).len(), 1);
}

/// `c` commits `n` times (STUN changes) and `others` follow; anyone left
/// out falls behind.
fn commit_away(c: &mut Dev, others: &mut [&mut Dev], n: usize) {
    for i in 0..n {
        let out = c.g.set_stun(&[format!("192.0.2.{}:3478", i + 1)]).unwrap();
        c.g.confirm().unwrap();
        for o in others.iter_mut() {
            o.g.process(&out.commit).unwrap();
        }
    }
}

#[test]
fn falling_behind_needs_lasting_traffic_newer_than_the_epoch() {
    let (_a, mut b) = mesh_of_two();
    let since = b.g.meta.epoch_since;
    assert!(since > 0);
    assert!(!b.g.behind());
    // Older than the epoch: a joiner's catch-up brings those.
    for t in [since - 600, since - 300, since - 60] {
        b.g.note_undecryptable(t);
    }
    assert!(!b.g.behind_at(since + 60));
    // Three over five minutes, the newest recent: behind.
    b.g.note_undecryptable(since + 10);
    b.g.note_undecryptable(since + 120);
    assert!(!b.g.behind_at(since + 130), "two are not enough");
    b.g.note_undecryptable(since + 320);
    assert!(b.g.behind_at(since + 330));
    // Traffic that stopped long ago is history.
    assert!(!b.g.behind_at(since + 320 + BEHIND_RECENT_SECS + 1));
    // An epoch change starts over.
    let (mut a2, mut b2) = mesh_of_two();
    for t in [10, 130, 330] {
        b2.g.note_undecryptable(b2.g.meta.epoch_since + t);
    }
    commit_away(&mut a2, &mut [&mut b2], 1);
    assert!(b2.g.meta.undecryptable.is_empty());
}

#[test]
fn a_device_that_fell_behind_is_readmitted() {
    let (mut a, mut b) = mesh_of_two();
    let mut c = Dev::new("c");
    let commit = invite(&mut a, &mut c);
    b.g.process(&commit).unwrap();
    // b misses more commits than it could ever rewind.
    commit_away(&mut a, &mut [&mut c], MAX_REWIND as usize + 2);
    let ev = a.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), String::new()).unwrap();
    assert!(b.g.process(&ev).unwrap().is_empty(), "b cannot open the current epoch");
    assert_eq!(b.g.meta.undecryptable.len(), 1);

    // Only devices ahead of b answer its request; b answers nobody's.
    let theirs = b.g.branch();
    assert!(a.g.answers_rejoin(theirs) && c.g.answers_rejoin(theirs));
    assert!(!b.g.answers_rejoin(a.g.branch()));
    assert!(!c.g.answers_rejoin(a.g.branch()), "same branch: not behind");
    assert!(a.g.answers_rejoin(None), "no state: always answered");

    let kp = b.g.key_package_event().unwrap();
    let out = a.g.readmit(&kp).unwrap();
    a.g.confirm().unwrap();
    assert!(matches!(c.g.process(&out.commit).unwrap().as_slice(), [Change::Roster(r)] if r.len() == 3));
    // Another member that sees the request too finds the package used.
    assert!(matches!(c.g.readmit(&kp), Err(MeshError::KeyPackage(_))));
    assert!(matches!(a.g.readmit(&kp), Err(MeshError::KeyPackage(_))));

    let gw = a.g.wrap_welcome(&out.welcomes[0]).unwrap();
    let changes = b.g.accept_readmission(&gw).unwrap().expect("readmitted");
    assert!(matches!(changes.as_slice(), [Change::Roster(r)] if r.len() == 3));
    assert_eq!(b.g.epoch(), a.g.epoch());
    assert_eq!(b.g.branch(), a.g.branch());
    assert!(b.g.meta.key_packages.is_empty(), "the used package's keys are gone");
    assert!(b.g.meta.undecryptable.is_empty());
    assert!(b.g.members().unwrap().iter().all(|m| m.admin));

    // Everyone talks again, in both directions; and it survives a restart.
    b.reopen();
    let ev = b.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "back".into()).unwrap();
    assert_eq!(apps(&a.g.process(&ev).unwrap()).len(), 1);
    assert_eq!(apps(&c.g.process(&ev).unwrap()).len(), 1);
    let ev = c.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), String::new()).unwrap();
    assert_eq!(apps(&b.g.process(&ev).unwrap()).len(), 1);
    assert_eq!(b.roster(), set(&[&a, &b, &c]));
}

#[test]
fn a_member_that_lost_its_state_is_readmitted() {
    let (mut a, b) = mesh_of_two();
    // The same device, reinstalled: same key, no group state.
    let mut b2 = Dev {
        id: b.id.clone(),
        dir: std::env::temp_dir().join(format!("noscat-marmot-{}-{}-b2", std::process::id(), rand::random::<u32>())),
        g: MeshGroup::open(
            &std::env::temp_dir().join(format!("noscat-marmot-{}-{}-b2s", std::process::id(), rand::random::<u32>())),
            &b.id,
        )
        .unwrap(),
    };
    // A plain add refuses a member; readmission takes it.
    let kp = b2.g.key_package_event().unwrap();
    assert!(matches!(a.g.add(std::slice::from_ref(&kp)), Err(MeshError::NotAllowed(_))));
    let out = a.g.readmit(&kp).unwrap();
    a.g.confirm().unwrap();
    let gw = a.g.wrap_welcome(&out.welcomes[0]).unwrap();
    b2.g.join(&gw, Some(a.pk())).unwrap().expect("joined");
    assert_eq!(b2.roster(), set(&[&a, &b]));
    let ev = b2.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), String::new()).unwrap();
    assert_eq!(apps(&a.g.process(&ev).unwrap()).len(), 1);
}

#[test]
fn a_readmission_must_be_into_the_same_mesh() {
    let (_a, mut b) = mesh_of_two();
    let mut x = Dev::new("x");
    x.g.create("elsewhere", &[RELAY.into()]).unwrap();
    // b is in a mesh: x cannot add it as a member of x's.
    let kp = b.g.key_package_event().unwrap();
    let out = x.g.add(&[kp]).unwrap();
    x.g.confirm().unwrap();
    let gw = x.g.wrap_welcome(&out.welcomes[0]).unwrap();
    let epoch = b.g.epoch();
    assert!(matches!(b.g.accept_readmission(&gw), Err(MeshError::Welcome(_))));
    assert_eq!(b.g.epoch(), epoch);
    assert_eq!(b.g.name().unwrap(), "home");
}
