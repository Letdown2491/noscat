//! Answering STUN binding requests on the transport's own port.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

/// Answers in one second, to one address and in all: enough for any mesh,
/// and little to gain by forging requests. One address cannot use up what
/// the others need.
const MAX_PER_ADDRESS: u32 = 20;
const MAX_PER_SECOND: u32 = 1000;

pub(super) struct StunAnswers {
    on: bool,
    since: Instant,
    sent: u32,
    /// At most [`MAX_PER_SECOND`] of them, for a second.
    by_address: HashMap<IpAddr, u32>,
}

impl StunAnswers {
    pub(super) fn new(on: bool) -> Self {
        Self { on, since: Instant::now(), sent: 0, by_address: HashMap::new() }
    }

    /// The answer to `packet` when it is a binding request without
    /// attributes. No FIPS frame looks like one: a frame that starts with
    /// these bytes is longer than 20.
    pub(super) fn reply(&mut self, packet: &[u8], from: SocketAddr) -> Option<Vec<u8>> {
        const REQUEST: [u8; 8] = [0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42];
        if !self.on || packet.len() != 20 || packet[..8] != REQUEST {
            return None;
        }
        if self.since.elapsed() >= Duration::from_secs(1) {
            (self.since, self.sent) = (Instant::now(), 0);
            self.by_address.clear();
        }
        if self.sent >= MAX_PER_SECOND {
            return None;
        }
        let n = self.by_address.entry(from.ip()).or_default();
        if *n >= MAX_PER_ADDRESS {
            return None;
        }
        *n += 1;
        self.sent += 1;
        // XOR-MAPPED-ADDRESS: the cookie, then the transaction id, are the mask.
        let mask = &packet[4..20];
        let (family, ip) = match from.ip().to_canonical() {
            std::net::IpAddr::V4(ip) => (1u8, ip.octets().to_vec()),
            std::net::IpAddr::V6(ip) => (2u8, ip.octets().to_vec()),
        };
        let value = 4 + ip.len() as u8;
        let mut out = vec![0x01, 0x01, 0x00, 4 + value];
        out.extend_from_slice(mask);
        out.extend_from_slice(&[0x00, 0x20, 0x00, value, 0x00, family]);
        let port = from.port().to_be_bytes();
        out.extend_from_slice(&[port[0] ^ mask[0], port[1] ^ mask[1]]);
        out.extend(ip.iter().zip(mask).map(|(a, m)| a ^ m));
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_address_cannot_use_up_the_answers() {
        let mut ask = [7u8; 20];
        ask[..8].copy_from_slice(&[0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42]);
        let mut s = StunAnswers::new(true);
        let from = |ip: u32, port| SocketAddr::new(IpAddr::V4(ip.into()), port);
        let flood = (0..500).filter(|p| s.reply(&ask, from(1, 1000 + p)).is_some()).count();
        assert_eq!(flood, MAX_PER_ADDRESS as usize);
        assert!(s.reply(&ask, from(2, 1000)).is_some());
        let all = (10..5000).filter(|ip| s.reply(&ask, from(*ip, 1000)).is_some()).count();
        assert_eq!(all, (MAX_PER_SECOND - MAX_PER_ADDRESS - 1) as usize);
    }
}
