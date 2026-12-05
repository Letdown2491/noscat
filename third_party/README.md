# third_party

Copies of dependencies with fixes their upstream has not released yet.
The workspace's `[patch.crates-io]` (root `Cargo.toml`) points at them, so
every build from this repository uses them: local builds, CI, the
release binaries, and the apps' release builds, which patch to the same
copy at the noscat tag. Crates published to crates.io still name the
upstream version, so `cargo install noscat` gets the unpatched crate
until upstream releases the fix.

## nvpn-fips-core 0.4.124

The published crate (MIT licensed, by the FIPS authors:
<https://git.iris.to/#/npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm/fips>)
with four patches:

| Patch | Files | Why |
|---|---|---|
| The NAT traversal initiator punches at the start time in the responder's answer, corrected for the difference between their clocks | Under `src/discovery/nostr/`: `failure_state.rs`, `runtime.rs`, `runtime/traversal.rs`, `signal.rs`, `tests.rs`, `tests/freshness.rs` | Two devices behind Linux NATs (most home routers) mostly failed to punch a direct link when signaling went through a distant member (`PUB_DELAY_MS=40` in `tests/netrig` shows it; add `B_CLOCK=+1.1` for clocks that differ) |
| An underlay fallback for the other unixes | `src/transport/udp/mod.rs`, `src/transport/udp/underlay.rs` | FreeBSD does not build without it (changes nothing on Linux, macOS, Android, iOS or Windows) |
| BlueZ BLE and the nftables gateway are features (`bluez-ble`, `linux-gateway`), on by default as before; noscat turns default features off (root `Cargo.toml`) | `Cargo.toml`, `build.rs`, `src/lib.rs` | On glibc Linux the crate always pulled in `bluer` (libdbus) and `rustables` (GPL-3.0, with bindgen and libclang), which noscat never uses: our binaries then carried GPL code and needed libdbus. Patch 0003 in `docs/upstream/patches/` is the same change for the upstream repository |
| An idle link reached by NAT traversal is refreshed after one missed heartbeat (two intervals of quiet, 20 s by default), not after one interval; a link whose sent traffic goes unanswered still refreshes after one | `src/node/handlers/mmp.rs`, `src/node/handlers/mod.rs`, `src/node/tests/unit/liveness_window.rs` | A heartbeat that arrives on time already leaves one interval of quiet, so idle links were refreshed in the background every few minutes for nothing. 0.9.0 repeats routing announcements less often to save idle traffic, which made links quiet enough to show it (`tests/netrig/run.sh island idle`) |

The clock difference is measured when the whole offer and answer exchange
takes under 1 s (before FIPS resends an offer), and remembered per peer
for an hour. A slower exchange uses the remembered difference if the
exchange's timestamps allow it; with none, it keeps FIPS's own timing
(2 s after the answer arrives), so a first attempt with a slow exchange
can still miss.

Everything else is the published 0.4.124 as is (`.cargo-ok`,
`.cargo_vcs_info.json` and `Cargo.toml.orig` left out). To check:
download `https://static.crates.io/crates/nvpn-fips-core/nvpn-fips-core-0.4.124.crate`,
unpack it and `diff -r` it against this directory.

**When it goes:** once a FIPS release carries these fixes, delete this
directory and the `[patch.crates-io]` entries (root `Cargo.toml`,
`tests/netrig/node`, `tests/mdk-interop`, and the apps' release
builds), and bump `nvpn-fips-core`. When bumping FIPS before then, redo
the copy from the new version and reapply the patches that are still
needed.
