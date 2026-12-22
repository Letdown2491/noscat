# third_party

Copies of dependencies with fixes their upstream has not released yet.

## nvpn-fips-core 0.4.124

Published to crates.io as `noscat-fips-core` since 0.11.0, so `cargo install noscat` and the apps get the fixes too. Its version is its own: raise it with every change here, along with the `=` version in the root `Cargo.toml`, and publish it before noscat (`docs/releasing.md`).

The published crate (MIT licensed, by the FIPS authors:
<https://git.iris.to/#/npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm/fips>)
with twelve patches:

| Patch | Files | Why |
|---|---|---|
| The NAT traversal initiator punches at the start time in the responder's answer, corrected for the difference between their clocks | Under `src/discovery/nostr/`: `failure_state.rs`, `runtime.rs`, `runtime/traversal.rs`, `signal.rs`, `tests.rs`, `tests/freshness.rs` | Two devices behind Linux NATs (most home routers) mostly failed to punch a direct link when signaling went through a distant member (`PUB_DELAY_MS=40` in `tests/netrig` shows it; add `B_CLOCK=+1.1` for clocks that differ) |
| An underlay fallback for the other unixes | `src/transport/udp/mod.rs`, `src/transport/udp/underlay.rs` | FreeBSD does not build without it (changes nothing on Linux, macOS, Android, iOS or Windows) |
| BlueZ BLE and the nftables gateway are features (`bluez-ble`, `linux-gateway`), on by default as before; noscat turns default features off (root `Cargo.toml`) | `Cargo.toml`, `build.rs`, `src/lib.rs` | On glibc Linux the crate always pulled in `bluer` (libdbus) and `rustables` (GPL-3.0, with bindgen and libclang), which noscat never uses: our binaries then carried GPL code and needed libdbus. Patch 0003 in `docs/upstream/patches/` is the same change for the upstream repository |
| An idle link reached by NAT traversal is refreshed after one missed heartbeat (two intervals of quiet, 20 s by default), not after one interval; a link whose sent traffic goes unanswered still refreshes after one | `src/node/handlers/mmp.rs`, `src/node/handlers/mod.rs`, `src/node/tests/unit/liveness_window.rs` | A heartbeat that arrives on time already leaves one interval of quiet, so idle links were refreshed in the background every few minutes for nothing. 0.9.0 repeats routing announcements less often to save idle traffic, which made links quiet enough to show it (`tests/netrig/run.sh island idle`) |
| The forwarding policy hears of inbound handshakes that admission refused | `src/node/acl.rs`, `src/node/forwarding_policy.rs` | With built-in relays, a device that scanned a pairing code has no way to ask to join before it is admitted: its refused handshake is the request |
| A UDP socket rebuilt after a network change keeps the port the system picked | `src/transport/udp/mod.rs`, `src/transport/udp/tests.rs` | mDNS went on announcing the old port, so a phone back on Wi-Fi got no direct link on its LAN until the app restarted |
| The STUN servers can be changed while running | Under `src/config/`: `mod.rs`, `node.rs`, `node/discovery.rs`; under `src/discovery/nostr/runtime/`: `advert.rs`, `traversal.rs` | With built-in relays the servers are the mesh's reachable devices, which come, go and move |
| The UDP transport can answer STUN Binding requests | `src/config/transport.rs`; under `src/transport/udp/`: `stun_answer.rs` (new), `mod.rs`, `transport_impl.rs`, `tests.rs` | Reachable devices tell the others their public address, with no second port to open in a router. At most 20 answers a second to one address and 1,000 in all |
| Attempts at a direct path back off from 1 to 2 s to 60 s while they fail | `src/node/`: `retry.rs`, `retry_jitter.rs`, `retry_tests.rs`, `core_impl.rs`, `mod.rs`, `tests/unit/retry_basics.rs` | A pair that can only talk through a third device tried every second or two for good: for some of ten idle devices, over half of their traffic |
| With UDP GRO on, a UDP transport receives into 16 slots instead of 128 (`UDP_GRO_RECV_SLOTS`) | `src/transport/udp/mod.rs`, `src/transport/udp/transport_impl.rs` | Each GRO slot is 64 KB, so every transport took 8 MB, including each socket a NAT traversal adopts. Repeated traversals allocated and freed those 8 MB again and again, and a device's memory grew from 53 to 118 MB in the three-hour soak (`tests/netrig/run.sh soak`). A GRO slot holds many datagrams, so 16 receive as much |
| After a network change, peers are dialed at once at the last address they had on a local network | `src/node/lifecycle/lan_discovery.rs`, `src/node/lifecycle/network.rs` | Devices listen for each other on the LAN in a window a minute apart, so one that came home could take a minute to be linked directly |
| NAT traversal punches to one peer go at once three times, then wait 5 s, doubling to 2 minutes; ten minutes without one, or a network change, starts over. Redials to known addresses are not paced | `src/node/`: `punch_pace.rs` (new), `mod.rs`, `core_impl.rs`, `lifecycle/nostr.rs`, `retry.rs` | Two devices in different homes whose punched path FIPS keeps judging degraded punched a new socket every second or two for as long as it lasted (about 1,150 in 17 minutes in `tests/netrig`). A punch that succeeds clears the traversal failure streak, so nothing paced it. An earlier try paced every direct refresh instead, which kept devices on one network relayed for up to a minute after a hiccup |

The clock difference is measured when the whole offer and answer exchange
takes under 1 s (before FIPS resends an offer), and remembered per peer
for an hour. A slower exchange uses the remembered difference if the
exchange's timestamps allow it; with none, it keeps FIPS's own timing
(2 s after the answer arrives), so a first attempt with a slow exchange
can still miss.

Everything else is the published 0.4.124 as is, apart from the name, version, description and repository in `Cargo.toml`, `README.md` and the added `LICENSE` (`.cargo-ok`,
`.cargo_vcs_info.json` and `Cargo.toml.orig` left out). To check:
download `https://static.crates.io/crates/nvpn-fips-core/nvpn-fips-core-0.4.124.crate`,
unpack it and `diff -r` it against this directory.

**When it goes:** once a FIPS release carries these fixes, delete this
directory and depend on that `nvpn-fips-core` instead. When bumping FIPS before then, redo
the copy from the new version and reapply the patches that are still
needed.
