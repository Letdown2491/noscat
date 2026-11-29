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
with two patches:

| Patch | Files | Why |
|---|---|---|
| The NAT traversal initiator punches at the start time in the responder's answer | `src/discovery/nostr/runtime/traversal.rs` | Two devices behind Linux NATs (most home routers) mostly failed to punch a direct link when signaling went through a distant member (`PUB_DELAY_MS=40` in `tests/netrig` shows it) |
| An underlay fallback for the other unixes | `src/transport/udp/mod.rs`, `src/transport/udp/underlay.rs` | FreeBSD does not build without it (changes nothing on Linux, macOS, Android, iOS or Windows) |

Everything else is the published 0.4.124 as is (`.cargo-ok`,
`.cargo_vcs_info.json` and `Cargo.toml.orig` left out). To check:
download `https://static.crates.io/crates/nvpn-fips-core/nvpn-fips-core-0.4.124.crate`,
unpack it and `diff -r` it against this directory.

**When it goes:** once a FIPS release carries both fixes, delete this
directory and the `[patch.crates-io]` entries (root `Cargo.toml`,
`tests/netrig/node`, `tests/mdk-interop`, and the apps' release
builds), and bump `nvpn-fips-core`. When bumping FIPS before then, redo
the copy from the new version and reapply the patches that are still
needed.
