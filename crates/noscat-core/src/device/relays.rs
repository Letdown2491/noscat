//! Built-in relays across the mesh: who runs one, which devices other
//! networks can reach, switching a mesh to them, and the relays it had
//! before as a last resort.

use super::*;
use crate::embed::Reach;

/// How long no member may answer before the last resort is tried.
const ALONE: Duration = Duration::from_secs(180);
/// How long a member must be back before it is left again.
const BACK: Duration = Duration::from_secs(30);
/// How long relays outside keep a reachable device's advert, and how often
/// it is posted again.
const OUTSIDE_KEEP: Duration = Duration::from_secs(30 * 24 * 3600);
const OUTSIDE_AGAIN: Duration = Duration::from_secs(24 * 3600);
/// And after a relay did not take all of it.
const OUTSIDE_RETRY: Duration = Duration::from_secs(5 * 60);
/// What each outside relay is known to have.
const POSTED_FILE: &str = "posted.json";
/// One device after the other switches the mesh, this far apart.
const SWITCH_STEP: Duration = Duration::from_secs(5);

/// How a mesh's devices find each other.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MeshRelays {
    /// The mesh's devices are its relays. Until then it uses `outside`.
    pub built_in: bool,
    /// Members that have not said they run a relay themselves: they need an
    /// update, or were not online since theirs. Empty once switched.
    pub waiting_for: Vec<PublicKey>,
    /// A reachable member was reached from another network. The mesh does
    /// not switch before that.
    pub reached: bool,
    /// Relays outside the mesh. With built-in ones, the last resort.
    pub outside: Vec<String>,
    /// The last resort is in use now: no member answers.
    pub last_resort: bool,
}

/// Where this device is, for someone about to make it reachable.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OwnAddress {
    /// Its address on the internet, as another device sees it.
    pub public: Option<std::net::IpAddr>,
    /// It holds that address itself: no router to set up.
    pub direct: bool,
    /// Its address on the home network, where a router must forward to.
    pub local: Option<std::net::IpAddr>,
}

impl Device {
    /// Find out where this device is. Asks the mesh's reachable members and
    /// STUN servers, and the public ones only when there is nobody else and
    /// the mesh is not private by choice.
    pub async fn own_address(&self) -> OwnAddress {
        let (mut ask, public) = {
            let g = self.inner.group.lock().await;
            let all = self
                .inner
                .embed
                .addresses
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let me = self.device();
            let reachable = self
                .inner
                .reachable
                .lock()
                .map(|r| r.clone())
                .unwrap_or_default();
            let members = all
                .iter()
                .filter(|(d, _)| **d != me && reachable.contains(*d))
                .filter_map(|(_, a)| a.first().copied());
            let ask: Vec<std::net::SocketAddr> = members
                .chain(g.stun().iter().filter_map(|s| s.parse().ok()))
                .collect();
            (ask, g.built_in() || !g.is_private())
        };
        if ask.is_empty() && public {
            for s in crate::dataplane::PUBLIC_STUN {
                if let Ok(found) = tokio::net::lookup_host(s.trim_start_matches("stun:")).await {
                    ask.extend(found.filter(std::net::SocketAddr::is_ipv4).take(1));
                }
            }
        }
        // One on this network sees a home address, which says nothing.
        let seen =
            futures_util::future::join_all(ask.into_iter().take(6).map(crate::embed::seen_by))
                .await;
        let public = seen
            .into_iter()
            .flatten()
            .find(|a| !crate::embed::at_home(a))
            .map(|a| a.ip());
        let own = tokio::task::spawn_blocking(local_addresses)
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        OwnAddress {
            public,
            direct: public.is_some_and(|p| own.contains(&p)),
            local: crate::embed::home_address(0).map(|a| a.ip()),
        }
    }

    /// How this mesh's devices find each other, and what keeps it from
    /// switching to built-in relays.
    pub async fn relay_status(&self) -> MeshRelays {
        let built_in = self.built_in();
        let members: Vec<PublicKey> = self
            .inner
            .group
            .lock()
            .await
            .members()
            .unwrap_or_default()
            .iter()
            .map(|m| m.device)
            .collect();
        let waiting_for = {
            let s = self.inner.sync.lock().unwrap_or_else(|p| p.into_inner());
            members
                .iter()
                .filter(|d| !built_in && **d != self.device() && !s.hosts.contains(&d.to_hex()))
                .copied()
                .collect()
        };
        MeshRelays {
            built_in,
            waiting_for,
            reached: members.iter().any(|d| self.was_reached(d)),
            outside: self.mesh_relays().await,
            last_resort: self
                .inner
                .last_resort
                .load(std::sync::atomic::Ordering::SeqCst),
        }
    }

    /// Whether `device` says it is reachable and a member, this one or
    /// another, got through to it from another network.
    pub(super) fn was_reached(&self, device: &PublicKey) -> bool {
        let says = if *device == self.device() {
            self.is_reachable()
        } else {
            self.inner
                .reachable
                .lock()
                .is_ok_and(|r| r.contains(device))
        };
        says && (self.inner.reaches.lock().is_ok_and(|r| r.contains(device))
            || self
                .inner
                .vouches
                .lock()
                .is_ok_and(|v| v.iter().any(|(by, r)| by != device && r.contains(device))))
    }

    /// What a member's advert says about relays and addresses.
    pub(super) async fn on_relay_tags(&self, device: &PublicKey, ev: &AppEvent) {
        let hosts = ev.tag("relay") == Some("1");
        let changed = {
            let mut s = self.inner.sync.lock().unwrap_or_else(|p| p.into_inner());
            if hosts {
                s.hosts.insert(device.to_hex())
            } else {
                s.hosts.remove(&device.to_hex())
            }
        };
        if changed {
            self.inner
                .sync_unsaved
                .store(true, std::sync::atomic::Ordering::SeqCst);
            if !self.built_in() {
                // Not here: this may run inside a catch-up.
                let dev = self.clone();
                self.keep(tokio::spawn(async move { dev.sync_relays(false).await }));
            }
        }
        let reached: BTreeSet<PublicKey> = ev
            .tags
            .iter()
            .filter(|t| t.first().is_some_and(|n| n == "reaches"))
            .flat_map(|t| &t[1..])
            .take(16)
            .filter_map(|d| PublicKey::parse(d).ok())
            .collect();
        self.inner
            .vouches
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(*device, reached);
        let at = crate::embed::advertised(&ev.content, device);
        let moved = {
            let mut all = self
                .inner
                .embed
                .addresses
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let moved = !at.is_empty() && all.get(device) != Some(&at);
            if moved {
                all.insert(*device, at);
            }
            moved
        };
        if moved {
            self.inner
                .embed
                .addresses_unsaved
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.refresh_stun().await;
            self.inner.reach_again.notify_one();
        }
    }

    /// Try to get through to each reachable member now and then, and say so
    /// in the advert: only a device on another network can tell.
    pub(super) fn spawn_reach_checker(&self) {
        struct Tried {
            at: std::net::SocketAddr,
            next: std::time::Instant,
            silent: u32,
        }
        let dev = self.clone();
        let h = tokio::spawn(async move {
            let mut tried: HashMap<PublicKey, Tried> = HashMap::new();
            loop {
                let woken =
                    tokio::time::timeout(Duration::from_secs(60), dev.inner.reach_again.notified())
                        .await
                        .is_ok();
                let says: BTreeSet<PublicKey> = dev
                    .inner
                    .reachable
                    .lock()
                    .map(|r| r.iter().copied().collect())
                    .unwrap_or_default();
                let todo: Vec<(PublicKey, std::net::SocketAddr)> = {
                    let all = dev
                        .inner
                        .embed
                        .addresses
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    says.iter()
                        .filter_map(|d| {
                            Some((
                                *d,
                                *all.get(d)
                                    .or_else(|| dev.inner.cfg.peer_addresses.get(d))?
                                    .first()?,
                            ))
                        })
                        .collect()
                };
                tried.retain(|d, t| todo.iter().any(|(o, at)| o == d && *at == t.at));
                // Linked over this network: no use asking the router for it.
                let near: HashMap<PublicKey, std::net::SocketAddr> = dev
                    .peers()
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|p| p.direct)
                    .filter_map(|p| {
                        Some((
                            p.device,
                            p.remote
                                .as_deref()?
                                .parse()
                                .ok()
                                .filter(crate::embed::at_home)?,
                        ))
                    })
                    .collect();
                {
                    let mut all = dev
                        .inner
                        .embed
                        .nearby
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    for (d, at) in &near {
                        if all.insert(*d, vec![*at]).is_none_or(|was| was != [*at]) {
                            dev.inner
                                .embed
                                .addresses_unsaved
                                .store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                    }
                }
                let before = dev
                    .inner
                    .reaches
                    .lock()
                    .map(|r| r.clone())
                    .unwrap_or_default();
                let mut now_reached: BTreeSet<PublicKey> = before
                    .iter()
                    .filter(|d| says.contains(d))
                    .copied()
                    .collect();
                for (d, at) in todo {
                    let t = tried.entry(d).or_insert(Tried {
                        at,
                        next: std::time::Instant::now(),
                        silent: 0,
                    });
                    if !woken && t.next > std::time::Instant::now() {
                        continue;
                    }
                    let any = crate::embed::ANY_NETWORK.load(std::sync::atomic::Ordering::Relaxed);
                    let found = if near.contains_key(&d) && !any {
                        Reach::Near
                    } else {
                        crate::embed::reach(at).await
                    };
                    let wait = match found {
                        Reach::Proven => {
                            t.silent = 0;
                            now_reached.insert(d);
                            3600
                        }
                        Reach::Near => 600,
                        Reach::Silent => {
                            t.silent += 1;
                            if t.silent > 1 {
                                now_reached.remove(&d);
                            }
                            if t.silent > 2 { 600 } else { 60 }
                        }
                    };
                    t.next = std::time::Instant::now() + Duration::from_secs(wait);
                }
                if now_reached != before {
                    *dev.inner.reaches.lock().unwrap_or_else(|p| p.into_inner()) = now_reached;
                    dev.send_advert().await;
                }
            }
        });
        self.keep(h);
    }

    /// Switch the mesh to built-in relays once every member runs one and a
    /// reachable member is known to be reached. The members take turns, and
    /// one commit does it for all.
    pub(super) fn spawn_switcher(&self) {
        let dev = self.clone();
        let h = tokio::spawn(async move {
            let mut turn: Option<std::time::Instant> = None;
            loop {
                // After the switch there is nothing to do until this device
                // is in another mesh.
                tokio::time::sleep(Duration::from_secs(if dev.built_in() { 60 } else { 2 })).await;
                if !dev.ready_to_switch().await {
                    turn = None;
                    continue;
                }
                let due = match turn {
                    Some(t) => t,
                    None => {
                        // Any key all members agree on.
                        let first = dev
                            .inner
                            .group
                            .lock()
                            .await
                            .members()
                            .unwrap_or_default()
                            .iter()
                            .map(|m| m.device)
                            .min();
                        let t = std::time::Instant::now()
                            + SWITCH_STEP * (1 + dev.rank(&first.unwrap_or(dev.device())).await);
                        *turn.insert(t)
                    }
                };
                if due > std::time::Instant::now() {
                    continue;
                }
                turn = Some(std::time::Instant::now() + Duration::from_secs(60));
                if let Err(e) = dev.switch().await {
                    tracing::warn!("switching to built-in relays: {e}");
                }
            }
        });
        self.keep(h);
    }

    async fn ready_to_switch(&self) -> bool {
        if self.built_in() {
            return false;
        }
        let members: Vec<PublicKey> = {
            let g = self.inner.group.lock().await;
            if !g.is_admin() || !g.held_out().is_empty() {
                return false;
            }
            g.members()
                .unwrap_or_default()
                .iter()
                .map(|m| m.device)
                .collect()
        };
        members.len() > 1 && self.all_hosts().await && members.iter().any(|d| self.was_reached(d))
    }

    async fn switch(&self) -> Result<(), DeviceError> {
        let outside = self.all_relays().await;
        let out = {
            let mut g = self.inner.group.lock().await;
            let out = g.set_built_in()?;
            if let Some(d) = g.pending_digest() {
                self.note_auto(d);
            }
            out
        };
        let commit = out.commit.clone();
        self.commit(out).await?;
        // A member that was off finds it where it looks first: on every
        // relay used until now, not only the one that answered first.
        self.post(commit, outside.into_iter().filter(ordinary).collect());
        Ok(())
    }

    /// Send `event` once to relays this device does not stay connected to.
    fn post(&self, event: Event, relays: Vec<String>) {
        let dev = self.clone();
        tokio::spawn(async move {
            for r in &relays {
                dev.post_to(r, std::slice::from_ref(&event)).await;
            }
        });
    }

    /// Send `events` to a relay this device does not stay connected to, in
    /// order. How many it took before the first it did not.
    async fn post_to(&self, relay: &str, events: &[Event]) -> usize {
        let private = self.inner.group.lock().await.is_private();
        let allowed: BTreeSet<String> = private.then(|| relay_key(relay)).into_iter().collect();
        let client = Client::builder()
            .authenticator(OwnRelayAuth {
                keys: self.inner.identity.keys().clone(),
                allowed: Arc::new(StdMutex::new(allowed)),
            })
            .build();
        let mut sent = 0;
        let all = async {
            client.add_relay(relay).await.ok()?;
            client.connect_relay(relay).await.ok()?;
            for e in events {
                publish_one(&client, e, relay).await.ok()?;
                sent += 1;
            }
            Some(())
        };
        if !matches!(
            tokio::time::timeout(Duration::from_secs(60), all).await,
            Ok(Some(()))
        ) {
            tracing::debug!(
                relay,
                sent,
                of = events.len(),
                "last resort: not everything posted"
            );
        }
        client.shutdown().await;
        sent
    }

    /// With built-in relays, devices that other networks reach keep what one
    /// that lost everyone needs on the last resort: every commit, and where
    /// they are now. What this device's relay has and an outside one was
    /// not seen to take goes there. Whether nothing is left.
    async fn post_outside(&self, relays: &[String], advert: Option<&Event>) -> bool {
        let file = self.inner.cfg.dir.join(POSTED_FILE);
        let mut posted: HashMap<String, BTreeSet<String>> = crate::fsutil::read_json(&file)
            .ok()
            .flatten()
            .unwrap_or_default();
        let ids = self.inner.group.lock().await.routing_ids();
        let own = crate::embed::url_of(&self.device());
        let filter = group_filter(&ids).since(Timestamp::from_secs(
            now().saturating_sub(OUTSIDE_KEEP.as_secs()),
        ));
        let Ok(kept) = self
            .inner
            .client
            .fetch_events(ReqTarget::single(own.as_str(), [filter]))
            .timeout(Duration::from_secs(10))
            .await
        else {
            return false;
        };
        // News expires, and is old by the time anyone looks there.
        let mut kept: Vec<Event> = kept
            .into_iter()
            .filter(|e| e.tags.expiration().is_none())
            .collect();
        kept.sort_by_key(|e| e.created_at);
        kept.extend(advert.cloned());
        let mut done = true;
        posted.retain(|r, _| relays.contains(r));
        for r in relays {
            let have = posted.entry(r.clone()).or_default();
            have.retain(|id| kept.iter().any(|e| e.id.to_hex() == *id));
            let missing: Vec<Event> = kept
                .iter()
                .filter(|e| !have.contains(&e.id.to_hex()))
                .cloned()
                .collect();
            if missing.is_empty() {
                continue;
            }
            let sent = self.post_to(r, &missing).await;
            have.extend(missing[..sent].iter().map(|e| e.id.to_hex()));
            done &= sent == missing.len();
        }
        if let Ok(b) = serde_json::to_vec(&posted) {
            let _ = self
                .write(move || crate::fsutil::write_secret(&file, &b))
                .await;
        }
        done
    }

    /// Ask the relays the mesh had before while no member answers, and leave
    /// them when one does. A reachable device also posts its address there.
    pub(super) fn spawn_last_resort(&self) {
        /// The addresses and the version of what was posted.
        type Posted = (Vec<std::net::SocketAddr>, Option<u64>);
        let dev = self.clone();
        let h = tokio::spawn(async move {
            let mut since = std::time::Instant::now();
            let mut was_alone = true;
            // What was posted last, whether all of it was taken, and when.
            let mut posted: Option<(Posted, bool, std::time::Instant)> = None;
            loop {
                tokio::time::sleep(Duration::from_secs(15)).await;
                let relays = dev.mesh_relays().await;
                if !dev.built_in() || relays.is_empty() {
                    since = std::time::Instant::now();
                    if dev
                        .inner
                        .last_resort
                        .swap(false, std::sync::atomic::Ordering::SeqCst)
                    {
                        dev.sync_relays(false).await;
                    }
                    continue;
                }
                let own = crate::embed::url_of(&dev.device());
                let others = dev
                    .inner
                    .group
                    .lock()
                    .await
                    .members()
                    .unwrap_or_default()
                    .len()
                    > 1;
                let alone = others
                    && !dev
                        .connected()
                        .await
                        .iter()
                        .any(|r| *r != own && !ordinary(r));
                if alone != was_alone {
                    (since, was_alone) = (std::time::Instant::now(), alone);
                }
                let on = dev
                    .inner
                    .last_resort
                    .load(std::sync::atomic::Ordering::SeqCst);
                if on != alone && since.elapsed() > if alone { ALONE } else { BACK } {
                    tracing::info!(on = alone, "asking the relays this mesh had before");
                    dev.inner
                        .last_resort
                        .store(alone, std::sync::atomic::Ordering::SeqCst);
                    dev.sync_relays(false).await;
                }
                if !dev.is_reachable() {
                    continue;
                }
                let epoch = dev.inner.group.lock().await.epoch();
                let at = dev
                    .inner
                    .dp
                    .local_advert()
                    .await
                    .ok()
                    .flatten()
                    .map(|a| crate::embed::advertised(&a, &dev.device()))
                    .unwrap_or_default();
                let what = (at, epoch);
                let fresh = posted.as_ref().is_some_and(|(w, all, t)| {
                    *w == what && t.elapsed() < if *all { OUTSIDE_AGAIN } else { OUTSIDE_RETRY }
                });
                if !fresh {
                    let advert = if what.0.is_empty() {
                        None
                    } else {
                        dev.advert(false, Some(OUTSIDE_KEEP)).await
                    };
                    let all = dev.post_outside(&relays, advert.as_ref()).await;
                    posted = Some((what, all, std::time::Instant::now()));
                }
            }
        });
        self.keep(h);
    }
}
