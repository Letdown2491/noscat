//! noscat-core: a decentralized mesh of devices over Nostr.
//!
//! Layering (ADR 0001 to 0007):
//! - `identity`: one secp256k1 keypair per device: its Nostr identity,
//!   its FIPS node address, and its Marmot account.
//! - `marmot`: the control plane: the mesh is a Marmot group on OpenMLS;
//!   membership, admin policy and endpoint adverts live there.
//! - `dataplane`: the FIPS data plane: encrypted, NAT-traversing links to
//!   member devices, gated to the current roster.
//! - `streams`: QUIC over FIPS: reliable streams between members.
//! - `relay`: relay connections, back-off and presence bookkeeping.
//! - `device`: the runtime: keeps relays, group, data plane and streams
//!   in step for one device.
//! - `apps`: the app protocols over streams: file transfer, chat and
//!   clipboard text, TCP forwarding.
//! - `access`: who may do what to this device (access groups).

pub mod access;
pub mod activity;
pub mod apps;
pub mod dataplane;
pub mod device;
pub mod embed;
pub mod fsutil;
pub mod identity;
pub mod marmot;
pub mod pace;
pub mod relay;
pub mod screen;
pub mod services;
pub mod streams;

pub use identity::Identity;

/// The user's home directory: `USERPROFILE` on Windows (native shells set
/// no `HOME`), then `HOME`; `HOME` elsewhere. Empty values count as unset.
#[must_use]
pub fn home_dir() -> Option<std::path::PathBuf> {
    let get = |v: &str| std::env::var_os(v).filter(|h| !h.is_empty());
    let home = if cfg!(windows) {
        get("USERPROFILE").or_else(|| get("HOME"))
    } else {
        get("HOME")
    };
    home.map(Into::into)
}

/// Seconds since the Unix epoch (0 if the clock is before it).
#[must_use]
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A device name another device chose, made safe to show: no control
/// characters (terminal escapes), no bidirectional overrides (text that
/// reads differently than it is), trimmed, at most 64 characters.
/// `None` when nothing is left.
#[must_use]
pub fn clean_name(name: &str) -> Option<String> {
    let bidi = |c: char| matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    let out: String = name
        .chars()
        .filter(|c| !c.is_control() && !bidi(*c))
        .take(64)
        .collect();
    let out = out.trim();
    (!out.is_empty()).then(|| out.to_string())
}

/// A key's npub (bech32 encoding of a public key cannot fail).
#[must_use]
pub fn npub(pk: &nostr::prelude::PublicKey) -> String {
    use nostr::prelude::ToBech32 as _;
    pk.to_bech32().unwrap_or_else(|_| pk.to_hex())
}

/// Parse a pairing target into the peer's public key. Accepts a bare npub
/// (hex or bech32) or a full pairing URI as shown in QR codes and deep
/// links: `noscat:<npub>` optionally followed by query
/// parameters (`noscat:<npub>?relay=...`). The `noscat:` prefix and any
/// query string are stripped, then the remainder is validated as a key,
/// so callers never hand a whole URI into the dial path and fail there
/// with a confusing error.
pub fn parse_pairing_target(target: &str) -> Result<nostr::prelude::PublicKey, String> {
    let t = target.trim();
    let t = t
        .strip_prefix("noscat:")
        .or_else(|| t.strip_prefix("NOSCAT:"))
        .unwrap_or(t);
    // Cut the query string, if any (?relay=... etc).
    let t = t.split('?').next().unwrap_or(t);
    let t = t.trim_end_matches('/');
    if t.is_empty() {
        return Err("empty pairing target".to_string());
    }
    nostr::prelude::PublicKey::parse(t).map_err(|e| format!("bad pairing target {target:?}: {e}"))
}

/// Relays named in a pairing URI (`noscat:<npub>?relay=<url>&relay=...`,
/// percent-encoded): a private mesh's own relays, which a joining device
/// uses instead of its own. Empty for a bare npub or a URI without them.
pub fn parse_pairing_relays(target: &str) -> Vec<String> {
    let Some((_, query)) = target.trim().split_once('?') else {
        return Vec::new();
    };
    query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .filter(|(k, _)| *k == "relay")
        .filter_map(|(_, v)| percent_decode(v))
        .filter(|r| r.starts_with("wss://") || r.starts_with("ws://"))
        .collect()
}

/// The pairing URI for a device: `noscat:<npub>`, plus `?relay=` hints
/// when its mesh is private (so a joining device knows where to find it).
pub fn pairing_uri(npub: &str, relays: &[String]) -> String {
    let mut uri = format!("noscat:{npub}");
    for (i, r) in relays.iter().enumerate() {
        uri.push(if i == 0 { '?' } else { '&' });
        uri.push_str("relay=");
        for b in r.bytes() {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                uri.push(b as char);
            } else {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                uri.extend([
                    '%',
                    HEX[usize::from(b >> 4)] as char,
                    HEX[usize::from(b & 15)] as char,
                ]);
            }
        }
    }
    uri
}

fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// A sensible default friendly name for this device: the device model on
/// Android (its hostname is "localhost"; the model is what the app shows,
/// e.g. "Pixel 9a"), the hostname on other unix systems. Falls back to
/// "noscat". Apps may still pass a name of their own.
pub fn default_device_name() -> String {
    #[cfg(target_os = "android")]
    {
        let mut buf = [0u8; 92]; // PROP_VALUE_MAX
        let len = unsafe {
            libc::__system_property_get(c"ro.product.model".as_ptr(), buf.as_mut_ptr().cast())
        };
        if len > 0 {
            let end = (len as usize).min(buf.len());
            let m = String::from_utf8_lossy(&buf[..end]).trim().to_string();
            if !m.is_empty() {
                return m;
            }
        }
    }
    #[cfg(all(unix, not(target_os = "android")))]
    {
        // gethostname(3) works on every unix (Linux, macOS, the BSDs);
        // the /proc file this used to read is Linux-only.
        let mut buf = [0u8; 256];
        let len = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
        if len == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            let h = String::from_utf8_lossy(&buf[..end]).trim().to_string();
            if !h.is_empty() && h != "localhost" {
                return h;
            }
        }
    }
    "noscat".to_string()
}

/// The code two screens show while `joiner` joins through the code it
/// scanned on `inviter`: eight characters such as `K7QM-2XPA`. The same code
/// on both means the request comes from the device in your hand.
///
/// It stands for the joiner's key, so someone else's request shows another.
/// Finding a key with a given code takes about 2^40 tries, each slow (scrypt,
/// 64 MB): over a thousand years of one processor core. Takes a moment
/// here too: not for a UI thread.
#[must_use]
pub fn pairing_code(
    joiner: &nostr::prelude::PublicKey,
    inviter: &nostr::prelude::PublicKey,
) -> String {
    // No I, L, O or U: nothing to confuse, and no words.
    const LETTERS: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let keys = [joiner.to_bytes(), inviter.to_bytes()].concat();
    let mut out = [0u8; 10];
    let cost = scrypt::Params::new(16, 8, 1, out.len()).expect("valid scrypt parameters");
    scrypt::scrypt(&keys, b"noscat-pairing-code-v1", &cost, &mut out)
        .expect("a valid output length");
    let bits = out[..5].iter().fold(0u64, |n, b| n << 8 | u64::from(*b));
    let letter = |i: u64| char::from(LETTERS[(bits >> (35 - 5 * i) & 31) as usize]);
    let half = |from: u64| (from..from + 4).map(letter).collect::<String>();
    format!("{}-{}", half(0), half(4))
}

#[cfg(test)]
mod pairing_target_tests {
    use super::*;

    #[test]
    fn a_pairing_code_stands_for_both_keys() {
        let key = |b: u8| {
            nostr::prelude::Keys::new(nostr::prelude::SecretKey::from_slice(&[b; 32]).unwrap())
                .public_key()
        };
        let (a, b, c) = (key(1), key(2), key(3));
        let code = pairing_code(&a, &b);
        // Part of the protocol: both sides may run different versions.
        assert_eq!(code, "J1X6-VBJX");
        assert_ne!(code, pairing_code(&c, &b));
        assert_ne!(code, pairing_code(&a, &c));
        assert_ne!(code, pairing_code(&b, &a));
    }

    fn ok(s: &str) -> String {
        parse_pairing_target(s).unwrap().to_string()
    }

    #[test]
    fn pairing_target_accepts_bare_and_uris() {
        let hex_key = "4f95c6e4a7a6c6d5a2d34a8cb3e5e4e5a1b2c3d4e5f60718293a4b5c6d7e8f90";
        let parsed = parse_pairing_target(hex_key).unwrap().to_string();
        assert_eq!(parsed, parsed.to_lowercase());

        // The QR/deep-link forms all resolve to the same key.
        let base = ok(hex_key);
        assert_eq!(ok(&format!("noscat:{hex_key}")), base);
        assert_eq!(ok(&format!("NOSCAT:{hex_key}")), base);
        assert_eq!(
            ok(&format!("noscat:{hex_key}?relay=wss%3A%2F%2Frelay.example")),
            base
        );
        assert_eq!(ok(&format!("noscat:{hex_key}/")), base);
        assert_eq!(ok(&format!("  {hex_key}  ")), base);

        assert!(parse_pairing_target("noscat:").is_err());
        let relays = vec![
            "wss://relay.example/mesh".to_string(),
            "wss://b.example".to_string(),
        ];
        let uri = pairing_uri(hex_key, &relays);
        assert_eq!(
            uri,
            format!(
                "noscat:{hex_key}?relay=wss%3A%2F%2Frelay.example%2Fmesh&relay=wss%3A%2F%2Fb.example"
            )
        );
        assert_eq!(ok(&uri), base);
        assert_eq!(parse_pairing_relays(&uri), relays);
        assert!(parse_pairing_relays(&format!("noscat:{hex_key}")).is_empty());
        assert!(
            parse_pairing_relays(&format!("noscat:{hex_key}?relay=https%3A%2F%2Fx&relay=%zz"))
                .is_empty()
        );
        assert_eq!(pairing_uri("npub1x", &[]), "noscat:npub1x");
        assert!(parse_pairing_target("not-a-key").is_err());
        assert!(parse_pairing_target("noscat:not-a-key").is_err());
    }
}
