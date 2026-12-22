//! noscat: pacing of NAT traversal punches, per peer.
//!
//! A punch opens a new UDP socket. When the path it makes keeps being
//! judged dead or degraded, the quick re-probe punches again at once, so a
//! pair that can only hold a path through a third node punched a socket
//! every second or two for as long as it went on. A punch that succeeds
//! clears the traversal failure streak, so that streak never paced it.
//!
//! This counts the punches that actually started. The first few go at
//! once; after that each waits longer than the one before, up to two
//! minutes. Ten minutes without a punch, or a new network, starts over.
//! Redials to addresses already known are not punches and are not paced,
//! so devices on one network still come straight back after a hiccup.

use crate::identity::NodeAddr;
use std::collections::HashMap;

/// Punches that go at once before the pacing starts.
const FREE_PUNCHES: u32 = 3;
/// The first wait after those, doubling with each punch.
const FIRST_WAIT_MS: u64 = 5_000;
const MAX_WAIT_MS: u64 = 120_000;
/// A peer with no punch for this long starts over.
const RESET_AFTER_MS: u64 = 600_000;

#[derive(Debug, Default)]
pub(super) struct PunchPace {
    /// Per peer: punches since the count last started over, and when the
    /// last one started.
    peers: HashMap<NodeAddr, (u32, u64)>,
}

impl PunchPace {
    /// When the next punch to this peer may start, if not now.
    pub(super) fn wait_until(&self, peer: &NodeAddr, now_ms: u64) -> Option<u64> {
        let &(count, last_ms) = self.peers.get(peer)?;
        if now_ms.saturating_sub(last_ms) >= RESET_AFTER_MS || count < FREE_PUNCHES {
            return None;
        }
        let doublings = (count - FREE_PUNCHES).min(16);
        let wait = FIRST_WAIT_MS.saturating_mul(1 << doublings).min(MAX_WAIT_MS);
        let at = last_ms.saturating_add(wait);
        (at > now_ms).then_some(at)
    }

    /// A punch to this peer started.
    pub(super) fn started(&mut self, peer: NodeAddr, now_ms: u64) {
        self.peers
            .retain(|_, (_, last)| now_ms.saturating_sub(*last) < RESET_AFTER_MS);
        let entry = self.peers.entry(peer).or_insert((0, now_ms));
        *entry = (entry.0.saturating_add(1), now_ms);
    }

    /// The network changed: punch to this peer at once again.
    pub(super) fn forget(&mut self, peer: &NodeAddr) {
        self.peers.remove(peer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(b: u8) -> NodeAddr {
        NodeAddr::from_bytes([b; 16])
    }

    #[test]
    fn the_first_punches_go_at_once_then_each_waits_longer() {
        let mut p = PunchPace::default();
        let a = addr(1);
        let mut now = 1_000_000;
        for _ in 0..FREE_PUNCHES {
            assert_eq!(p.wait_until(&a, now), None);
            p.started(a, now);
            now += 1_000;
        }
        // 1 s after the third: the fourth waits 5 s from it.
        assert_eq!(p.wait_until(&a, now), Some(now - 1_000 + 5_000));
        now += 4_000;
        p.started(a, now);
        assert_eq!(p.wait_until(&a, now + 9_999), Some(now + 10_000));
        assert_eq!(p.wait_until(&a, now + 10_000), None);
        // Never more than two minutes.
        for _ in 0..20 {
            p.started(a, now);
        }
        assert_eq!(p.wait_until(&a, now), Some(now + MAX_WAIT_MS));
        // Other peers are not slowed.
        assert_eq!(p.wait_until(&addr(2), now), None);
    }

    #[test]
    fn quiet_time_or_a_new_network_starts_over() {
        let mut p = PunchPace::default();
        let a = addr(1);
        for i in 0..10 {
            p.started(a, 1_000 + i);
        }
        assert!(p.wait_until(&a, 2_000).is_some());
        assert_eq!(p.wait_until(&a, 1_009 + RESET_AFTER_MS), None);
        p.forget(&a);
        assert_eq!(p.wait_until(&a, 2_000), None);
        // A punch after the quiet time counts from one again.
        for i in 0..10 {
            p.started(a, 1_000 + i);
        }
        p.started(a, 1_009 + RESET_AFTER_MS);
        assert_eq!(p.wait_until(&a, 1_010 + RESET_AFTER_MS), None);
    }
}
