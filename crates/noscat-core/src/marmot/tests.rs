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
        self.g
            .members()
            .unwrap()
            .into_iter()
            .map(|m| m.device)
            .collect()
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
    let changes = new
        .g
        .join(&gw, &[a.pk()])
        .unwrap()
        .expect("welcome is for this device");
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
    a.g.create("home", &[RELAY.into()], true).unwrap();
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

    let ev =
        b.g.send_advert(
            Some(r#"{"x":1}"#),
            "laptop",
            true,
            false,
            None,
            &[],
            Vec::new(),
            None,
        )
        .unwrap();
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

    let ev =
        c.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), String::new())
            .unwrap();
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
    let ev =
        b.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "hi".into())
            .unwrap();
    assert_eq!(apps(&a.g.process(&ev).unwrap()).len(), 1);
}

#[test]
fn leave_steps_down_then_self_removes() {
    let (mut a, mut b) = mesh_of_two();
    let out = b.g.step_down().unwrap();
    b.g.confirm().unwrap();
    a.g.process(&out.commit).unwrap();
    assert!(
        !a.g.members()
            .unwrap()
            .iter()
            .find(|m| m.device == b.pk())
            .unwrap()
            .admin
    );

    let req = b.g.leave_request().unwrap();
    let ch = a.g.process(&req).unwrap();
    assert_eq!(ch, [Change::LeaveRequested(b.pk())]);
    let out =
        a.g.commit_pending()
            .unwrap()
            .expect("a SelfRemove to commit");
    a.g.confirm().unwrap();
    assert_eq!(a.roster(), set(&[&a]));
    assert_eq!(b.g.process(&out.commit).unwrap(), [Change::Removed]);
}

#[test]
fn sole_admin_cannot_step_down() {
    let mut a = Dev::new("a");
    a.g.create("solo", &[RELAY.into()], true).unwrap();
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
    let ev =
        a.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), String::new())
            .unwrap();
    assert_eq!(apps(&b.g.process(&ev).unwrap()).len(), 1);
}

#[test]
fn state_survives_restart() {
    let (mut a, mut b) = mesh_of_two();
    a.reopen();
    b.reopen();
    assert_eq!(a.roster(), set(&[&a, &b]));
    let ev =
        a.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "after restart".into())
            .unwrap();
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
    let history = |d: &Dev| {
        d.g.meta
            .history
            .iter()
            .map(|h| (h.parent_epoch, h.digest))
            .collect::<Vec<_>>()
    };
    let before = history(&a);
    assert!(!before.is_empty());
    let state = std::fs::read(a.dir.join(STATE_FILE)).unwrap();
    let state: serde_json::Value = serde_json::from_slice(&state).unwrap();
    assert!(
        state["meta"].get("history").is_none(),
        "history is not in the state file"
    );
    assert!(a.dir.join(HISTORY_FILE).exists());
    a.reopen();
    assert_eq!(history(&a), before);
}

#[test]
fn state_with_history_inside_migrates() {
    let (mut a, _b) = mesh_of_two();
    let before: Vec<_> = a.g.meta.history.iter().map(|h| h.digest).collect();
    // Rewrite the files as 0.7 had them: history inside the state file.
    let mut state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(a.dir.join(STATE_FILE)).unwrap()).unwrap();
    let h: serde_json::Value =
        serde_json::from_slice(&std::fs::read(a.dir.join(HISTORY_FILE)).unwrap()).unwrap();
    state["meta"]["history"] = h["history"].clone();
    std::fs::write(a.dir.join(STATE_FILE), serde_json::to_vec(&state).unwrap()).unwrap();
    std::fs::remove_file(a.dir.join(HISTORY_FILE)).unwrap();
    a.reopen();
    assert_eq!(
        a.g.meta
            .history
            .iter()
            .map(|h| h.digest)
            .collect::<Vec<_>>(),
        before
    );
    assert!(
        a.dir.join(HISTORY_FILE).exists(),
        "migrated to its own file"
    );
}

#[test]
fn an_older_snapshot_never_lands_over_a_newer_one() {
    let (mut a, b) = mesh_of_two();
    let old = a.g.snapshot().unwrap();
    let ev =
        a.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "x".into())
            .unwrap();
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
    a.g.create("home", &[RELAY.into()], true).unwrap();
    let kp = b.g.key_package_event().unwrap();
    let out = a.g.add(&[kp]).unwrap();
    a.g.confirm().unwrap();
    let gw = a.g.wrap_welcome(&out.welcomes[0]).unwrap();
    let stranger = Keys::generate().public_key();
    assert!(matches!(
        b.g.join(&gw, &[stranger]),
        Err(MeshError::Welcome(_))
    ));
    assert!(!b.g.in_mesh());
    // The key package is still usable for the right inviter.
    assert!(b.g.join(&gw, &[a.pk()]).unwrap().is_some());
}

#[test]
fn key_package_from_another_author_is_refused() {
    let mut a = Dev::new("a");
    let mut b = Dev::new("b");
    a.g.create("home", &[RELAY.into()], true).unwrap();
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
    let ev =
        c.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "early".into())
            .unwrap();
    assert!(b.g.process(&ev).unwrap().is_empty());
    let ch = b.g.process(&commit).unwrap();
    assert_eq!(
        apps(&ch).len(),
        1,
        "the deferred message is delivered after the commit: {ch:?}"
    );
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
    let superseded = |ch: &[Change]| {
        ch.iter()
            .any(|c| matches!(c, Change::Superseded { own: true, .. }))
    };
    assert!(superseded(&ca) ^ superseded(&cb), "{ca:?} / {cb:?}");
    assert_eq!(a.roster(), b.roster());
    assert_eq!(a.g.epoch(), b.g.epoch());
    assert_eq!(a.g.current_key().unwrap(), b.g.current_key().unwrap());
    // And they can talk on the converged branch.
    let ev =
        a.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "after race".into())
            .unwrap();
    assert_eq!(apps(&b.g.process(&ev).unwrap()).len(), 1);
}

#[test]
fn group_events_use_fresh_keys_and_one_h_tag() {
    let (mut a, _b) = mesh_of_two();
    let e1 =
        a.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), String::new())
            .unwrap();
    let e2 =
        a.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), String::new())
            .unwrap();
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
    assert!(
        b.created_at > a.created_at,
        "{} !> {}",
        b.created_at,
        a.created_at
    );
    d.reopen();
    let c = d.g.key_package_event().unwrap();
    assert!(
        c.created_at > b.created_at,
        "{} !> {}",
        c.created_at,
        b.created_at
    );
}

#[test]
fn relays_and_private_mode_reach_members() {
    let (mut a, mut b) = mesh_of_two();
    let own = "wss://relay.mesh.example".to_string();
    let out = a.g.set_relays(std::slice::from_ref(&own)).unwrap();
    a.g.confirm().unwrap();
    b.g.process(&out.commit).unwrap();
    assert_eq!(b.g.relays().unwrap(), std::slice::from_ref(&own));
    assert!(!b.g.is_private());
    // Same routing id: members keep their subscriptions.
    assert_eq!(a.g.routing_ids(), b.g.routing_ids());

    let out = a.g.set_private(true).unwrap();
    a.g.confirm().unwrap();
    b.g.process(&out.commit).unwrap();
    assert!(a.g.is_private() && b.g.is_private());
    assert!(matches!(
        b.g.set_private(true),
        Err(MeshError::NotAllowed(_))
    ));

    // Any admin can make it shared again.
    let out = b.g.set_private(false).unwrap();
    b.g.confirm().unwrap();
    a.g.process(&out.commit).unwrap();
    assert!(!a.g.is_private());
    assert!(matches!(
        a.g.set_relays(&[own]),
        Err(MeshError::NotAllowed(_))
    ));
    assert!(a.g.set_relays(&["https://not-a-relay".into()]).is_err());
}

fn state_of(d: &Dev, who: &Dev) -> MemberState {
    d.g.members()
        .unwrap()
        .into_iter()
        .find(|m| m.device == who.pk())
        .expect("member")
        .state
}

#[test]
fn a_joined_device_keeps_no_key_package() {
    let mut a = Dev::new("a");
    let mut b = Dev::new("b");
    a.g.create("home", &[RELAY.into()], true).unwrap();
    let kp = b.g.key_package_event().unwrap();
    let out = a.g.add(&[kp]).unwrap();
    a.g.confirm().unwrap();
    let gw = a.g.wrap_welcome(&out.welcomes[0]).unwrap();
    let r = b.g.meta.key_packages[0].key_package_ref.clone();
    b.g.join(&gw, &[a.pk()]).unwrap().unwrap();
    assert!(b.g.meta.key_packages.is_empty());
    let stored: Option<KeyPackageBundle> =
        b.g.provider
            .storage
            .key_package(&key_package_ref(&r).unwrap())
            .unwrap();
    assert!(
        stored.is_none(),
        "the private key of the used key package is gone"
    );
    // And it stays gone across a restart.
    b.reopen();
    assert!(b.g.meta.key_packages.is_empty());
    // A second copy of the same Welcome finds nothing to open.
    assert!(matches!(
        b.g.join(&gw, &[a.pk()]),
        Err(MeshError::AlreadyInMesh)
    ));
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
    c.g.join(&gw, &[a.pk()]).unwrap().unwrap();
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
    assert!(matches!(
        a.g.add(std::slice::from_ref(&kp)),
        Err(MeshError::KeyPackage(_))
    ));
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
    let ev =
        c.g.send_advert(None, "phone", false, false, None, &[], Vec::new(), None)
            .unwrap();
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
    a.g.create("home", &[RELAY.into()], true).unwrap();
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
    b.g.join(&gw2, &[a.pk()]).unwrap().unwrap();
    // B speaks: nothing is owed any more.
    let ev =
        b.g.send_advert(None, "laptop", false, false, None, &[], Vec::new(), None)
            .unwrap();
    a.g.process(&ev).unwrap();
    assert!(a.g.due_welcomes().is_empty());
    assert!(a.g.meta.owed_welcomes.is_empty());
}

#[test]
fn an_owed_welcome_ends_at_its_deadline() {
    let mut a = Dev::new("a");
    let mut b = Dev::new("b");
    a.g.create("home", &[RELAY.into()], true).unwrap();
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
    a.g.create("home", &[RELAY.into()], true).unwrap();
    let early = b.g.key_package_event().unwrap();
    let out = a.g.add(std::slice::from_ref(&early)).unwrap();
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
    assert!(
        b.g.join(&gw, &[a.pk()]).unwrap().is_some(),
        "the early Welcome still opens"
    );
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
    let ea =
        a.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "a".into())
            .unwrap();
    let eb =
        b.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "b".into())
            .unwrap();

    a.g.process(&ob.commit).unwrap();
    a.g.process(&eb).unwrap();
    b.g.process(&oa.commit).unwrap();
    b.g.process(&ea).unwrap();

    assert_eq!(a.g.epoch(), b.g.epoch());
    assert_eq!(
        a.g.current_key().unwrap(),
        b.g.current_key().unwrap(),
        "a and b stayed on their own branches"
    );
    let ev =
        a.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "after".into())
            .unwrap();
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
    let ea =
        a.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "a".into())
            .unwrap();
    let eb =
        b.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "b".into())
            .unwrap();

    d.g.process(&oa.commit).unwrap();
    let ed =
        d.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "d".into())
            .unwrap();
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
    let ev =
        b.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "after".into())
            .unwrap();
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
    commit_away(&mut a, &mut [&mut c], MAX_REWIND_EPOCHS + 2);
    let ev =
        a.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), String::new())
            .unwrap();
    assert!(
        b.g.process(&ev).unwrap().is_empty(),
        "b cannot open the current epoch"
    );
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
    assert!(
        matches!(c.g.process(&out.commit).unwrap().as_slice(), [Change::Roster(r)] if r.len() == 3)
    );
    // Another member that sees the request too finds the package used.
    assert!(matches!(c.g.readmit(&kp), Err(MeshError::KeyPackage(_))));
    assert!(matches!(a.g.readmit(&kp), Err(MeshError::KeyPackage(_))));

    let gw = a.g.wrap_welcome(&out.welcomes[0]).unwrap();
    let changes = b.g.accept_readmission(&gw).unwrap().expect("readmitted");
    assert!(matches!(changes.as_slice(), [Change::Roster(r)] if r.len() == 3));
    assert_eq!(b.g.epoch(), a.g.epoch());
    assert_eq!(b.g.branch(), a.g.branch());
    assert!(
        b.g.meta.key_packages.is_empty(),
        "the used package's keys are gone"
    );
    assert!(b.g.meta.undecryptable.is_empty());
    assert!(b.g.members().unwrap().iter().all(|m| m.admin));

    // Everyone talks again, in both directions; and it survives a restart.
    b.reopen();
    let ev =
        b.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "back".into())
            .unwrap();
    assert_eq!(apps(&a.g.process(&ev).unwrap()).len(), 1);
    assert_eq!(apps(&c.g.process(&ev).unwrap()).len(), 1);
    let ev =
        c.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), String::new())
            .unwrap();
    assert_eq!(apps(&b.g.process(&ev).unwrap()).len(), 1);
    assert_eq!(b.roster(), set(&[&a, &b, &c]));
}

/// An old request answered late: the device is not behind, so it can read
/// the commit that swaps its leaf, and must not take it for its removal.
#[test]
fn a_member_that_is_not_behind_survives_its_readmission() {
    let [mut a, mut b, mut c, _d] = mesh_of_four();
    let kp = b.g.key_package_event().unwrap();
    let out = a.g.readmit(&kp).unwrap();
    a.g.confirm().unwrap();
    assert!(!b.g.process(&out.commit).unwrap().contains(&Change::Removed));
    c.g.process(&out.commit).unwrap();
    b.reopen();
    assert!(b.g.in_mesh());
    b.g.accept_readmission(&a.g.wrap_welcome(&out.welcomes[0]).unwrap())
        .unwrap()
        .expect("readmitted");
    assert_eq!(b.g.branch(), a.g.branch());
    let ev =
        b.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), String::new())
            .unwrap();
    assert_eq!(apps(&c.g.process(&ev).unwrap()).len(), 1);
    // A removal is still one.
    assert!(
        b.g.process(&remove(&mut a, b.pk(), &mut []))
            .unwrap()
            .contains(&Change::Removed)
    );
}

#[test]
fn a_settled_request_is_known_by_what_came_after_it() {
    let [mut a, mut b, mut c, _d] = mesh_of_four();
    let asked = now_secs() - 60;
    a.g.meta.heard_at.clear();
    assert!(!a.g.heard_since(&b.pk(), asked));
    let place = a.g.place().unwrap();
    let ev =
        b.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), String::new())
            .unwrap();
    a.g.process(&ev).unwrap();
    assert!(a.g.heard_since(&b.pk(), asked) && !a.g.heard_since(&b.pk(), now_secs() + 1));
    assert!(!a.g.heard_since(&c.pk(), asked));
    a.g.flush().unwrap();
    a.reopen();
    assert!(a.g.heard_since(&b.pk(), asked), "also after a restart");
    // Its own commits lead on from there; another branch does not.
    own_commits(&mut a, 1);
    assert!(a.g.came_from(&place));
    let mine = a.g.place().unwrap();
    for ev in own_commits(&mut c, 3) {
        a.g.process(&ev).unwrap();
    }
    assert_eq!(a.g.branch(), c.g.branch());
    assert!(a.g.came_from(&place) && !a.g.came_from(&mine));
    assert!(
        !a.g.heard_since(&b.pk(), asked),
        "said before the branches parted or on the one left"
    );
}

#[test]
fn a_member_that_lost_its_state_is_readmitted() {
    let (mut a, b) = mesh_of_two();
    // The same device, reinstalled: same key, no group state.
    let mut b2 = Dev {
        id: b.id.clone(),
        dir: std::env::temp_dir().join(format!(
            "noscat-marmot-{}-{}-b2",
            std::process::id(),
            rand::random::<u32>()
        )),
        g: MeshGroup::open(
            &std::env::temp_dir().join(format!(
                "noscat-marmot-{}-{}-b2s",
                std::process::id(),
                rand::random::<u32>()
            )),
            &b.id,
        )
        .unwrap(),
    };
    // A plain add refuses a member; readmission takes it.
    let kp = b2.g.key_package_event().unwrap();
    assert!(matches!(
        a.g.add(std::slice::from_ref(&kp)),
        Err(MeshError::NotAllowed(_))
    ));
    let out = a.g.readmit(&kp).unwrap();
    a.g.confirm().unwrap();
    let gw = a.g.wrap_welcome(&out.welcomes[0]).unwrap();
    b2.g.join(&gw, &[a.pk()]).unwrap().expect("joined");
    assert_eq!(b2.roster(), set(&[&a, &b]));
    let ev =
        b2.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), String::new())
            .unwrap();
    assert_eq!(apps(&a.g.process(&ev).unwrap()).len(), 1);
}

#[test]
fn a_readmission_must_be_into_the_same_mesh() {
    let (_a, mut b) = mesh_of_two();
    let mut x = Dev::new("x");
    x.g.create("elsewhere", &[RELAY.into()], true).unwrap();
    // b is in a mesh: x cannot add it as a member of x's.
    let kp = b.g.key_package_event().unwrap();
    let out = x.g.add(&[kp]).unwrap();
    x.g.confirm().unwrap();
    let gw = x.g.wrap_welcome(&out.welcomes[0]).unwrap();
    let epoch = b.g.epoch();
    assert!(matches!(
        b.g.accept_readmission(&gw),
        Err(MeshError::Welcome(_))
    ));
    assert_eq!(b.g.epoch(), epoch);
    assert_eq!(b.g.name().unwrap(), "home");
}

/// A removed device still knows the group id and holds its old group, so it
/// can answer a member that fell behind. That must not move the member off
/// the mesh, nor use up the key package a real member answers with.
#[test]
fn a_removed_device_cannot_readmit_a_member() {
    let [mut a, mut b, mut c, mut d] = mesh_of_four();
    remove(&mut a, d.pk(), &mut [&mut b, &mut c]);
    commit_away(&mut a, &mut [&mut c], MAX_REWIND_EPOCHS + 2);
    let kp = b.g.key_package_event().unwrap();
    let theirs = d.g.readmit(&kp).unwrap();
    d.g.confirm().unwrap();
    let branch = b.g.branch();
    assert!(matches!(
        b.g.accept_readmission(&d.g.wrap_welcome(&theirs.welcomes[0]).unwrap()),
        Err(MeshError::Welcome(_))
    ));
    assert_eq!(b.g.branch(), branch);
    assert_eq!(b.roster(), set(&[&a, &b, &c]));

    let out = a.g.readmit(&kp).unwrap();
    a.g.confirm().unwrap();
    b.g.accept_readmission(&a.g.wrap_welcome(&out.welcomes[0]).unwrap())
        .unwrap()
        .expect("readmitted");
    assert_eq!(b.g.branch(), a.g.branch());
}

/// Four devices, all in step: a, b, c and d.
fn mesh_of_four() -> [Dev; 4] {
    let (mut a, mut b) = mesh_of_two();
    let (mut c, mut d) = (Dev::new("c"), Dev::new("d"));
    let commit = invite(&mut a, &mut c);
    b.g.process(&commit).unwrap();
    let commit = invite(&mut a, &mut d);
    b.g.process(&commit).unwrap();
    c.g.process(&commit).unwrap();
    [a, b, c, d]
}

/// `by` removes `who`, and `others` apply it.
fn remove(by: &mut Dev, who: PublicKey, others: &mut [&mut Dev]) -> Event {
    let out = by.g.remove(&[who]).unwrap();
    by.g.confirm().unwrap();
    for o in others {
        o.g.process(&out.commit).unwrap();
    }
    out.commit
}

/// `by` changes the mesh `n` times on its own.
fn commits(by: &mut Dev, n: usize) -> Vec<Event> {
    (0..n)
        .map(|i| {
            let out =
                by.g.set_stun(&[format!("198.51.100.{}:3478", i + 1)])
                    .unwrap();
            by.g.confirm().unwrap();
            out.commit
        })
        .collect()
}

#[test]
fn a_removal_undone_by_a_split_is_made_again_by_either_device_that_knew() {
    for remover_redoes in [true, false] {
        let [mut a, mut b, mut c, d] = mesh_of_four();
        // b removes d while cut off with c; a's side gets further.
        remove(&mut b, d.pk(), &mut [&mut c]);
        let theirs = commits(&mut a, 3);
        for x in [&mut b, &mut c] {
            assert!(x.g.held_out().is_empty());
            for ev in &theirs {
                x.g.process(ev).unwrap();
            }
            assert_eq!(x.g.branch(), a.g.branch(), "a's side won");
            assert!(x.roster().contains(&d.pk()), "the removal was undone");
            assert_eq!(x.g.held_out(), [d.pk()], "and d is kept out");
            x.reopen();
            assert_eq!(x.g.removals_to_redo(), [d.pk()], "after a restart too");
        }
        assert!(a.g.held_out().is_empty());
        let (x, y) = if remover_redoes {
            (&mut b, &mut c)
        } else {
            (&mut c, &mut b)
        };
        remove(x, d.pk(), &mut [&mut a, y]);
        for x in [&a, &b, &c] {
            assert_eq!(x.roster(), set(&[&a, &b, &c]));
            assert!(x.g.held_out().is_empty());
        }
    }
}

#[test]
fn a_device_added_again_after_its_removal_stays() {
    let [mut a, mut b, mut c, mut d] = mesh_of_four();
    remove(&mut b, d.pk(), &mut [&mut a, &mut c]);
    d.g.forget().unwrap();
    let back = invite(&mut b, &mut d);
    a.g.process(&back).unwrap();
    c.g.process(&back).unwrap();
    // A split after all that: c's side loses, and d stays.
    commits(&mut c, 1);
    for ev in commits(&mut a, 3) {
        c.g.process(&ev).unwrap();
    }
    assert_eq!(c.g.branch(), a.g.branch());
    assert!(c.roster().contains(&d.pk()));
    assert!(c.g.held_out().is_empty());
}

#[test]
fn a_removed_devices_own_removals_are_not_made_again() {
    let [mut a, mut b, mut c, mut d] = mesh_of_four();
    // b, stolen, removes a where only c hears it; a removes b, and d goes
    // on with a. (With nobody else on either side it would be a tie.)
    remove(&mut b, a.pk(), &mut [&mut c]);
    let mut theirs = vec![remove(&mut a, b.pk(), &mut [&mut d])];
    theirs.extend(commits(&mut d, 1));
    for ev in &theirs {
        c.g.process(ev).unwrap();
    }
    assert_eq!(c.roster(), set(&[&a, &c, &d]));
    assert!(c.g.held_out().is_empty(), "a is not removed for b's sake");
}

#[test]
fn after_a_readmission_the_others_judge_a_removal() {
    for added_again in [false, true] {
        let [mut a, mut b, mut c, mut d] = mesh_of_four();
        if added_again {
            // Everyone saw d removed; c then missed that it came back.
            remove(&mut b, d.pk(), &mut [&mut a, &mut c]);
            c.g.meta.removals[0].at -= 10;
            d.g.forget().unwrap();
            let back = invite(&mut b, &mut d);
            a.g.process(&back).unwrap();
        } else {
            // c removed d alone, on a side that lost for good.
            remove(&mut c, d.pk(), &mut []);
        }
        commit_away(&mut a, &mut [&mut b], MAX_REWIND_EPOCHS + 2);
        let kp = c.g.key_package_event().unwrap();
        let out = a.g.readmit(&kp).unwrap();
        a.g.confirm().unwrap();
        b.g.process(&out.commit).unwrap();
        c.g.accept_readmission(&a.g.wrap_welcome(&out.welcomes[0]).unwrap())
            .unwrap()
            .unwrap();

        assert_eq!(c.g.held_out(), [d.pk()], "kept out until it is known");
        assert!(c.g.removals_to_redo().is_empty());
        let (who, at) = c.g.removals_to_ask()[0];
        for x in [&mut a, &mut b] {
            x.g.meta.joined_at = at.min(x.g.meta.joined_at);
            assert_eq!(x.g.judge_removal(&who, at, &c.pk()), Some(added_again));
            assert!(
                x.g.removals_to_redo().is_empty() && x.g.held_out().is_empty(),
                "only the one that asked acts on it"
            );
        }
        // One that joined since knows only what it saw.
        a.g.meta.joined_at = at + 1;
        assert_eq!(
            a.g.judge_removal(&who, at, &c.pk()),
            added_again.then_some(true)
        );
        if added_again {
            c.g.keep_member(&who).unwrap();
            assert!(c.g.held_out().is_empty());
        } else {
            c.g.settle_removal(&who).unwrap();
            assert_eq!(c.g.removals_to_redo(), [d.pk()]);
            // Not readmitted meanwhile.
            let kp = d.g.key_package_event().unwrap();
            assert!(matches!(c.g.readmit(&kp), Err(MeshError::NotAllowed(_))));
            remove(&mut c, d.pk(), &mut [&mut a, &mut b]);
            assert_eq!(b.roster(), set(&[&a, &b, &c]));
        }
    }
}

#[test]
fn a_leave_undone_by_a_split_is_made_again() {
    let [mut a, mut b, mut c, mut d] = mesh_of_four();
    let down = d.g.step_down().unwrap();
    d.g.confirm().unwrap();
    for x in [&mut a, &mut b, &mut c] {
        x.g.process(&down.commit).unwrap();
    }
    let leave = d.g.leave_request().unwrap();
    b.g.process(&leave).unwrap();
    b.g.commit_pending().unwrap().unwrap();
    b.g.confirm().unwrap();
    assert!(!b.roster().contains(&d.pk()));
    for ev in commits(&mut a, 3) {
        b.g.process(&ev).unwrap();
    }
    assert_eq!(b.g.removals_to_redo(), [d.pk()]);
}

#[test]
fn a_removed_device_cannot_win_with_a_longer_branch_of_its_own() {
    for helper in [false, true] {
        let [mut a, mut b, mut c, d] = mesh_of_four();
        remove(&mut a, b.pk(), &mut [&mut c]);
        // b, stolen, answers in private with a longer branch that removes
        // a, and adds a device of its own to speak for it.
        let a_key = a.pk();
        let mut theirs = vec![remove(&mut b, a_key, &mut [])];
        if helper {
            let mut h = Dev::new("h");
            theirs.push(invite(&mut b, &mut h));
            theirs.extend(commits(&mut h, 2));
        }
        theirs.extend(commits(&mut b, 2));
        // Once someone else spoke on a's branch, nothing b does counts.
        let word =
            c.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "c".into())
                .unwrap();
        a.g.process(&word).unwrap();
        for ev in &commits(&mut c, 1) {
            drop(a.g.process(ev).unwrap());
        }
        for x in [&mut a, &mut c] {
            for ev in theirs.iter().rev().chain(&theirs) {
                x.g.process(ev).unwrap();
            }
            assert!(
                !x.roster().contains(&b.pk()),
                "b is back (helper: {helper})"
            );
            assert!(x.roster().is_superset(&[a_key, d.pk()].into()));
        }
        assert_eq!(a.g.branch(), c.g.branch());
    }
}

#[test]
fn a_branch_left_is_taken_again_when_it_grows() {
    let [mut a, mut b, mut c, mut d] = mesh_of_four();
    // a and c go on together, b on its own; d sees a's first two changes.
    let ours = commit_list(&mut a, &mut c, 2);
    for ev in &ours {
        d.g.process(ev).unwrap();
    }
    let theirs = commits(&mut b, 3);
    for ev in &theirs {
        d.g.process(ev).unwrap();
    }
    assert_eq!(d.g.branch(), b.g.branch(), "b's three beat a's two");
    let more = commit_list(&mut a, &mut c, 2);
    for x in [&mut d, &mut b] {
        for ev in ours.iter().chain(&more) {
            x.g.process(ev).unwrap();
        }
        assert_eq!(x.g.branch(), a.g.branch(), "a's four beat b's three");
    }
}

/// `by` changes the mesh `n` times and `with` follows.
fn commit_list(by: &mut Dev, with: &mut Dev, n: usize) -> Vec<Event> {
    let out = commits(by, n);
    for ev in &out {
        with.g.process(ev).unwrap();
    }
    out
}

#[test]
fn a_device_added_again_on_the_winning_branch_stays() {
    let [mut a, mut b, mut c, mut d] = mesh_of_four();
    remove(&mut b, d.pk(), &mut []);
    b.g.meta.removals[0].at -= 10;
    // a's side removed it too, and added it back since.
    let mut theirs = vec![remove(&mut a, d.pk(), &mut [&mut c])];
    d.g.forget().unwrap();
    theirs.push(invite(&mut a, &mut d));
    theirs.extend(commits(&mut a, 1));
    for ev in &theirs {
        b.g.process(ev).unwrap();
    }
    assert_eq!(b.g.branch(), a.g.branch());
    assert!(b.g.held_out().is_empty(), "d was added back on purpose");
}

#[test]
fn a_readmission_is_not_taken_for_adding_again() {
    let [mut a, mut b, mut c, mut d] = mesh_of_four();
    let at = a.g.meta.joined_at;
    for x in [&mut a, &mut b] {
        x.g.meta.added.clear();
    }
    let kp = d.g.key_package_event().unwrap();
    let out = a.g.readmit(&kp).unwrap();
    a.g.confirm().unwrap();
    b.g.process(&out.commit).unwrap();
    c.g.process(&out.commit).unwrap();
    b.g.meta.joined_at = at;
    assert_eq!(b.g.judge_removal(&d.pk(), at, &c.pk()), Some(false));
    // A device has no say in its own removal, and no time is ahead of now.
    assert_eq!(b.g.judge_removal(&d.pk(), at, &d.pk()), None);
    assert_eq!(b.g.judge_removal(&c.pk(), now_secs() + 60, &a.pk()), None);
}

#[test]
fn a_device_removed_far_along_the_winning_branch_learns_it() {
    let [mut a, mut b, mut c, mut d] = mesh_of_four();
    commits(&mut d, 1);
    let mut theirs = commit_list(&mut a, &mut b, 2);
    theirs.push(remove(&mut b, d.pk(), &mut [&mut a]));
    for ev in &theirs {
        c.g.process(ev).unwrap();
    }
    let mut out = false;
    for ev in &theirs {
        out |= d.g.process(ev).unwrap().contains(&Change::Removed);
    }
    assert!(out && d.g.group.is_none(), "d still thinks it is a member");
}

#[test]
fn a_branch_cannot_win_under_a_change_being_published() {
    let [mut a, mut b, mut c, d] = mesh_of_four();
    commits(&mut b, 1);
    let theirs = commit_list(&mut a, &mut c, 3);
    let out = b.g.remove(&[d.pk()]).unwrap();
    for ev in &theirs {
        b.g.process(ev).unwrap();
    }
    b.g.confirm().unwrap();
    // It was made on the branch that lost, so it is to be made again.
    assert_eq!(b.g.branch(), a.g.branch());
    assert_eq!(b.g.removals_to_redo(), [d.pk()]);
    drop(out);
}

/// Devices older than built-in relays judge a split by its first commit
/// only. Until the mesh switches everyone must, or they would disagree.
#[test]
fn before_the_switch_a_split_is_judged_as_older_versions_do() {
    let longer_wins = |built_in: bool| {
        let [mut a, mut b] = ["a", "b"].map(Dev::new);
        a.g.create("home", &[RELAY.into()], built_in).unwrap();
        invite(&mut a, &mut b);
        // b is ahead by one, then hears a longer branch, all of it at once.
        commits(&mut b, 1);
        let mut theirs = commits(&mut a, 2);
        theirs.reverse();
        let before = b.g.branch();
        for ev in &theirs {
            b.g.process(ev).unwrap();
        }
        let first = a.g.meta.history[a.g.meta.history.len() - 2].digest
            < b.g.meta.history.last().unwrap().digest;
        (b.g.branch() == a.g.branch(), b.g.branch() == before, first)
    };
    for _ in 0..4 {
        assert!(longer_wins(true).0, "the longer branch wins");
    }
    // By the old rule both first commits weigh the same: a tie, which goes
    // either way by their digests, so over a few tries b stays at least once.
    assert!(
        (0..16).any(|_| longer_wins(false).1),
        "judged by the new rule"
    );
}

#[test]
fn a_switch_is_for_good_and_refuses_older_versions() {
    let mut a = Dev::new("a");
    let mut b = Dev::new("b");
    a.g.create("home", &[RELAY.into()], false).unwrap();
    invite(&mut a, &mut b);
    assert!(!a.g.built_in());
    let out = a.g.set_built_in().unwrap();
    a.g.confirm().unwrap();
    b.g.process(&out.commit).unwrap();
    assert!(a.g.built_in() && b.g.built_in());
    assert!(a.g.set_built_in().is_err(), "twice");
    let off = AppDataUpdateProposal::remove(codec::NOSCAT_BUILT_IN);
    assert!(
        check_app_data_update(&off, &BTreeSet::new()).is_err(),
        "it cannot be undone"
    );

    let c = Dev::new("c");
    let mut c = c;
    let kp = c.g.key_package_event().unwrap();
    let old = EventBuilder::new(kp.kind, kp.content.clone())
        .tags(kp.tags.iter().map(|t| {
            let v: Vec<String> = t
                .as_slice()
                .iter()
                .filter(|v| *v != "0xf3a3")
                .cloned()
                .collect();
            nostr::prelude::Tag::parse(v).unwrap()
        }))
        .finalize(c.id.keys())
        .unwrap();
    let e =
        a.g.add(&[old])
            .expect_err("an older version was added")
            .to_string();
    assert!(e.contains("update it first"), "{e}");
    a.g.add(&[kp]).unwrap();
}

/// A removed, stolen device gets two that were off to go on with it, speak,
/// and then removes everyone who knows.
#[test]
fn a_removed_device_cannot_silence_those_that_know() {
    let [mut a, mut b, mut c, mut d] = mesh_of_four();
    let mut s = Dev::new("s");
    let ev = invite(&mut a, &mut s);
    for x in [&mut b, &mut c, &mut d] {
        x.g.process(&ev).unwrap();
    }
    let mut ours = vec![remove(&mut a, s.pk(), &mut [&mut d])];
    ours.extend(commit_list(&mut d, &mut a, 2));
    let mut theirs = commits(&mut s, 1);
    for x in [&mut b, &mut c] {
        x.g.process(&theirs[0]).unwrap();
        theirs.push(
            x.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "x".into())
                .unwrap(),
        );
    }
    theirs.push(s.g.remove(&[a.pk(), d.pk()]).unwrap().commit);
    s.g.confirm().unwrap();
    for x in [&mut a, &mut d] {
        for ev in theirs.iter().chain(&theirs) {
            x.g.process(ev).unwrap();
        }
        assert!(x.g.in_mesh());
    }
    for x in [&mut b, &mut c] {
        for ev in theirs.iter().chain(&ours) {
            x.g.process(ev).unwrap();
        }
        assert_eq!(x.g.branch(), a.g.branch());
        assert!(!x.roster().contains(&s.pk()));
    }
}

/// A stolen device's friend from after the fork removes for it.
#[test]
fn a_device_added_by_a_removed_one_silences_nobody() {
    let [mut a, _b, mut c, mut d] = mesh_of_four();
    remove(&mut a, d.pk(), &mut [&mut c]);
    commit_list(&mut c, &mut a, 1);
    let mut h = Dev::new("h");
    let mut theirs = vec![invite(&mut d, &mut h)];
    theirs.push(remove(&mut h, a.pk(), &mut [&mut d]));
    theirs.push(remove(&mut h, c.pk(), &mut [&mut d]));
    theirs.extend(commits(&mut d, 3));
    for x in [&mut a, &mut c] {
        for ev in theirs.iter().rev().chain(&theirs) {
            x.g.process(ev).unwrap();
        }
        assert!(x.g.in_mesh() && !x.roster().contains(&d.pk()));
    }
}

/// One member's many branches push out neither the history nor another's.
#[test]
fn a_flood_of_branches_is_bounded() {
    let [mut a, mut b, _c, mut d] = mesh_of_four();
    let other = own_commits(&mut b, 1).remove(0);
    own_commits(&mut a, 2);
    let on = a.g.branch();
    a.g.process(&other).unwrap();
    for i in 0..branches::SIDES_KEEP + 10 {
        let ev =
            d.g.set_stun(&[format!("198.51.100.{}:3478", i + 1)])
                .unwrap()
                .commit;
        d.g.abandon().unwrap();
        a.g.process(&ev).unwrap();
    }
    assert_eq!(a.g.branch(), on);
    assert_eq!(a.g.meta.sides.len(), branches::SIDES_KEEP);
    assert!(
        a.g.meta
            .sides
            .iter()
            .any(|s| s.applied.committer == xonly(&b.pk())),
        "b's branch was pushed out"
    );
    a.g.flush().unwrap();
    a.reopen();
    assert_eq!(
        a.g.meta.sides.len(),
        branches::SIDES_KEEP,
        "lost in a restart"
    );
}

/// The time of a commit's event can be changed by anyone in the mesh.
#[test]
fn a_backdated_commit_is_recorded_after_the_one_before_it() {
    let [mut a, mut b, _c, d] = mesh_of_four();
    let last = commits(&mut a, 1);
    b.g.process(&last[0]).unwrap();
    let mut removal = b.g.meta.history.last().unwrap().clone();
    (removal.removed, removal.added, removal.message) =
        (vec![xonly(&d.pk())], Vec::new(), "1000:".into());
    b.g.push_history(removal);
    assert!(b.g.removed_at(&d.pk()).unwrap() + CLOCK_SLACK_SECS + 5 >= now_secs());
}

// ---- competing branches: the same messages, the same branch ----

fn word(d: &mut Dev) -> Event {
    d.g.send_app(MEMBER_ADVERT_KIND, Vec::new(), "w".into())
        .unwrap()
}

/// Commits nobody else made.
fn own_commits(by: &mut Dev, n: usize) -> Vec<Event> {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
    let one = |_| {
        let k = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let out =
            by.g.set_stun(&[format!("198.51.{}.{}:3478", k / 250, k % 250 + 1)])
                .unwrap();
        by.g.confirm().unwrap();
        out.commit
    };
    (0..n).map(one).collect()
}

/// In whatever order they hear of each other, six devices that commit and
/// speak at the same time agree once all have everything.
#[test]
fn devices_with_the_same_messages_agree() {
    // NOSCAT_TEST_ROUNDS: more, after a change to the rule.
    let rounds = std::env::var("NOSCAT_TEST_ROUNDS")
        .ok()
        .and_then(|r| r.parse().ok())
        .unwrap_or(10);
    for round in 0..rounds {
        let mut a = Dev::new("a");
        a.g.create("home", &[RELAY.into()], true).unwrap();
        let mut all = vec![a];
        for name in ["b", "c", "d", "e", "f"] {
            let mut new = Dev::new(name);
            let ev = invite(&mut all[0], &mut new);
            for m in &mut all[1..] {
                m.g.process(&ev).unwrap();
            }
            all.push(new);
        }
        let n = all.len();
        let mut events: Vec<Event> = Vec::new();
        let mut waiting: Vec<(usize, usize)> = Vec::new();
        for _ in 0..40 {
            let who = rand::random_range(0..n);
            let new = match rand::random_range(0..10) {
                0 | 1 if events.len() < 12 => own_commits(&mut all[who], 1).remove(0),
                2 => word(&mut all[who]),
                _ => {
                    if !waiting.is_empty() {
                        let (to, e) = waiting.swap_remove(rand::random_range(0..waiting.len()));
                        all[to].g.process(&events[e]).unwrap();
                    }
                    continue;
                }
            };
            waiting.extend((0..n).filter(|d| *d != who).map(|d| (d, events.len())));
            events.push(new);
        }
        while !waiting.is_empty() {
            let (to, e) = waiting.swap_remove(rand::random_range(0..waiting.len()));
            all[to].g.process(&events[e]).unwrap();
        }
        let ends: Vec<_> = all.iter().map(|d| d.g.branch().unwrap()).collect();
        assert!(
            ends.iter().all(|e| *e == ends[0]),
            "round {round}: {ends:?}"
        );
    }
}

#[test]
fn a_branch_with_its_own_commit_is_taken_again() {
    for removal in [false, true] {
        let [mut a, mut b, mut c, d] = mesh_of_four();
        let mut x = if removal {
            vec![remove(&mut a, d.pk(), &mut [])]
        } else {
            own_commits(&mut a, 1)
        };
        c.g.process(&x[0]).unwrap();
        let y = own_commits(&mut b, 2);
        for ev in &y {
            a.g.process(ev).unwrap();
        }
        assert_eq!(a.g.branch(), b.g.branch(), "a moved to y");
        x.extend(own_commits(&mut c, 2));
        for ev in x.iter().chain(&y) {
            for m in [&mut a, &mut b, &mut c] {
                m.g.process(ev).unwrap();
            }
        }
        assert!(b.g.branch() == c.g.branch() && a.g.branch() == c.g.branch());
        // And it still works there.
        let ev = own_commits(&mut a, 1).remove(0);
        for m in [&mut b, &mut c] {
            m.g.process(&ev).unwrap();
            assert_eq!(m.g.branch(), a.g.branch());
        }
    }
}

/// State from 0.10 does not say since when a device is in the mesh, but the
/// Add it applied is proof enough.
#[test]
fn an_updated_member_can_say_a_device_was_added_again() {
    let [mut a, mut b, mut c, mut d] = mesh_of_four();
    for m in [&mut a, &mut b] {
        m.g.meta.joined_at = 0;
        m.g.save().unwrap();
        m.reopen();
    }
    remove(&mut b, d.pk(), &mut [&mut a, &mut c]);
    let at = now_secs() - 10;
    d.g.forget().unwrap();
    let back = invite(&mut b, &mut d);
    a.g.process(&back).unwrap();
    assert_eq!(a.g.judge_removal(&d.pk(), at, &c.pk()), Some(true));
    assert_eq!(b.g.judge_removal(&d.pk(), at, &c.pk()), Some(true));
    assert_eq!(
        b.g.judge_removal(&a.pk(), at, &c.pk()),
        None,
        "it cannot know"
    );
}

#[test]
fn a_lost_race_does_not_answer_for_the_others() {
    let [mut a, mut b, mut c, mut d] = mesh_of_four();
    remove(&mut b, d.pk(), &mut [&mut a, &mut c]);
    d.g.forget().unwrap();
    let back = invite(&mut b, &mut d);
    a.g.process(&back).unwrap();
    commit_away(&mut a, &mut [&mut b], MAX_REWIND_EPOCHS + 2);
    let kp = c.g.key_package_event().unwrap();
    let out = a.g.readmit(&kp).unwrap();
    a.g.confirm().unwrap();
    c.g.accept_readmission(&a.g.wrap_welcome(&out.welcomes[0]).unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(c.g.removals_to_ask().len(), 1);
    own_commits(&mut c, 1);
    for ev in own_commits(&mut a, 3) {
        c.g.process(&ev).unwrap();
    }
    assert_eq!(c.g.branch(), a.g.branch());
    assert!(c.g.removals_to_redo().is_empty() && c.g.removals_to_ask().len() == 1);
}

/// 0.10 follows the commits one by one and leaves; so must this version in
/// a mesh that has not switched, in whatever order they come.
#[test]
fn before_the_switch_a_removal_further_along_is_heard() {
    let [mut a, mut b, mut d] = loop {
        let m = ["a", "b", "d"].map(Dev::new);
        if m[0].pk().to_bytes() < m[2].pk().to_bytes() {
            break m;
        }
    };
    a.g.create("home", &[RELAY.into()], false).unwrap();
    invite(&mut a, &mut b);
    let ev = invite(&mut a, &mut d);
    b.g.process(&ev).unwrap();
    own_commits(&mut d, 1);
    let mut t = own_commits(&mut a, 2);
    t.push(remove(&mut a, d.pk(), &mut []));
    let told = t
        .iter()
        .rev()
        .any(|ev| d.g.process(ev).unwrap().contains(&Change::Removed));
    assert!(told && !d.g.in_mesh());
}

#[test]
fn removed_while_publishing_a_change() {
    for give_up in [false, true] {
        let [mut a, mut b, _c, mut d] = mesh_of_four();
        d.g.set_stun(&["192.0.2.1:3478".into()]).unwrap();
        let gone = remove(&mut a, d.pk(), &mut []);
        let other = own_commits(&mut b, 1).remove(0);
        d.g.process(&gone).unwrap();
        d.g.process(&other).unwrap();
        let told = if give_up {
            d.g.abandon()
        } else {
            d.g.confirm()
        }
        .unwrap();
        d.reopen();
        assert_eq!(told.contains(&Change::Removed), !d.g.in_mesh(), "{told:?}");
        assert!(!give_up || !d.g.in_mesh());
    }
}

#[test]
fn readmission_refuses_an_older_version() {
    let (mut a, mut b) = mesh_of_two();
    let kp = b.g.key_package_event().unwrap();
    let id = format!("{:#06x}", codec::NOSCAT_BUILT_IN);
    let tags = kp.tags.iter().map(|t| {
        nostr::prelude::Tag::parse(
            t.as_slice()
                .iter()
                .filter(|v| **v != id)
                .cloned()
                .collect::<Vec<_>>(),
        )
        .unwrap()
    });
    let old = EventBuilder::new(kp.kind, kp.content.clone())
        .tags(tags)
        .finalize(b.id.keys())
        .unwrap();
    assert!(a.g.readmit(&old).is_err() && a.g.readmit(&kp).is_ok());
}

/// The change that added a device lost to another one: whoever made it is
/// told which device, and the key package is good for adding it again.
#[test]
fn an_addition_that_lost_can_be_made_again() {
    let (mut a, mut b) = mesh_of_two();
    let mut d = Dev::new("d");
    let kp = d.g.key_package_event().unwrap();
    let out = a.g.add(std::slice::from_ref(&kp)).unwrap();
    a.g.confirm().unwrap();
    let theirs = own_commits(&mut b, 4);
    let mut changes = Vec::new();
    for ev in &theirs {
        changes.extend(a.g.process(ev).unwrap());
    }
    assert_eq!(a.g.branch(), b.g.branch());
    let told =
        |c: &Change| matches!(c, Change::Superseded { own: true, added, .. } if *added == [d.pk()]);
    assert!(changes.iter().any(told), "{changes:?}");
    let again = a.g.add(std::slice::from_ref(&kp)).unwrap();
    a.g.confirm().unwrap();
    b.g.process(&again.commit).unwrap();
    // Hearing of the lost one once more changes nothing.
    b.g.process(&out.commit).unwrap();
    assert!(a.g.add(std::slice::from_ref(&kp)).is_err(), "used now");
    assert_eq!(a.roster(), b.roster());
    assert_eq!(a.roster().len(), 3);
}

/// A readmitted device still brings in the one it had added on a branch
/// that is gone.
#[test]
fn a_readmitted_device_remembers_whom_it_added() {
    let (mut a, mut b) = mesh_of_two();
    let mut d = Dev::new("d");
    let out = a.g.add(&[d.g.key_package_event().unwrap()]).unwrap();
    a.g.confirm().unwrap();
    a.g.owe_welcomes(&out.welcomes).unwrap();
    own_commits(&mut b, MAX_REWIND_EPOCHS + 2);
    let back = b.g.readmit(&a.g.key_package_event().unwrap()).unwrap();
    b.g.confirm().unwrap();
    let got =
        a.g.accept_readmission(&b.g.wrap_welcome(&back.welcomes[0]).unwrap())
            .unwrap()
            .unwrap();
    assert!(
        got.iter().any(
            |c| matches!(c, Change::Superseded { own: true, added, .. } if *added == [d.pk()])
        ),
        "{got:?}"
    );
}

/// Adverts sent in the same second still say which came later.
#[test]
fn a_devices_adverts_are_in_order() {
    let (mut a, mut b) = mesh_of_two();
    let mut last = 0;
    for _ in 0..5 {
        let ev =
            a.g.send_advert(None, "a", false, false, None, &[], Vec::new(), None)
                .unwrap();
        let got = b.g.process(&ev).unwrap();
        let at = apps(&got)[0].created_at;
        assert!(at > last);
        last = at;
    }
}

/// The change that added a device loses, and it is added again with the key
/// package it already used, still on a relay: it cannot open that Welcome,
/// but knows whom to ask, once it is not the one it joined with.
#[test]
fn a_device_added_again_with_a_used_package_asks_back() {
    let (mut a, mut b) = mesh_of_two();
    let mut d = Dev::new("d");
    let kp = d.g.key_package_event().unwrap();
    let first = a.g.add(std::slice::from_ref(&kp)).unwrap();
    a.g.confirm().unwrap();
    let wrap = |by: &Dev, out: &Outgoing| by.g.wrap_welcome(&out.welcomes[0]).unwrap();
    d.g.join(&wrap(&a, &first), &[a.pk()]).unwrap().unwrap();
    for ev in own_commits(&mut b, 3) {
        a.g.process(&ev).unwrap();
    }
    assert!(!a.roster().contains(&d.pk()), "its branch lost");

    let again = a.g.add(&[kp]).unwrap();
    a.g.confirm().unwrap();
    let dead = wrap(&a, &again);
    assert!(d.g.accept_readmission(&dead).unwrap().is_none());
    assert_eq!(d.g.added_elsewhere(&wrap(&a, &first)), None, "a resend");
    assert_eq!(d.g.added_elsewhere(&dead), Some(a.pk()));
    assert_eq!(
        d.g.added_elsewhere(&dead),
        None,
        "again, from another relay"
    );

    let back = a.g.readmit(&d.g.key_package_event().unwrap()).unwrap();
    a.g.confirm().unwrap();
    d.g.accept_readmission(&wrap(&a, &back)).unwrap().unwrap();
    assert_eq!(d.g.epoch(), a.g.epoch());
    assert_eq!(d.g.added_elsewhere(&dead), None, "settled");
}
