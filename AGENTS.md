# AGENTS.md

Guidance for AI agents working in this repo.

## What this project is

noscat: a Nostr-native, userspace device mesh. Membership is a Marmot (MLS)
group carried by Nostr relays, which since 0.11.0 are the devices themselves
(ADR 0011); data goes device to device over FIPS with QUIC
streams on top. Packaged as a Rust CLI (`crates/noscat`) and reusable client
library (`crates/noscat-client`). Version 0.12.0; `docs/releasing.md` is the
release checklist, `docs/plan-0.11.0.md` the plan 0.11 came from, and
`docs/adr/` records why things are the way they are. Build/test in the
podman container only; the host has no toolchain:

```
podman run --rm -v noscat-cargo-home:/usr/local/cargo:z -v "$PWD:/work/noscat:Z" \
  -w /work/noscat \
  localhost/noscat-dev sh -c "cargo test --workspace"
```

CI also checks formatting (`cargo fmt -p noscat -p noscat-core -p noscat-client -p noscat-ffi -- --check`, never `--all`, which would reformat the FIPS copy in `third_party/`) and `cargo clippy --workspace --all-targets -- -D warnings`; run both before committing (`rustup component add rustfmt clippy` in the container first). Lints the code does not follow are allowed in the root `Cargo.toml`, each with its reason.

## Non-negotiable rules

1. **Cross-platform, always.** The CLI ships for Linux (glibc and musl), macOS
   (x86_64 and aarch64), Windows, FreeBSD (a release binary built with
   our FIPS patches, `packaging/bsd/`, until upstream fixes issue #19) and
   the other BSDs (not building yet; keep cfg hygiene anyway). Every change
   must compile and behave correctly on all of them:
   - No platform-specific code outside `#[cfg(...)]` branches with a fallback for
     the other platforms (see `IdentitySource::File` in `crates/noscat-client` for
     the pattern: unix 0600 file mode, plain write elsewhere).
   - Paths: never assume `/`-prefixed homes or `$HOME` alone; Windows-native
     environments set `USERPROFILE` and `APPDATA`, not `HOME` (see `default_dir`
     in `crates/noscat/src/main.rs`).
   - Unix-only APIs (file modes, symlinks, signals, fork) need a documented
     Windows/BSD fallback or a graceful degradation.
   - FreeBSD builds and tests in a CI VM with the FIPS crates patched
     (`packaging/bsd/patch-crates.sh`, plus `third_party/`); OpenBSD and NetBSD do not build
     yet (`socket-pktinfo`, under FIPS's mDNS).
     Keep dependencies portable and avoid Linux-only crates (io_uring,
     procfs) unless gated.
   - CI (.github/workflows/ci.yml) is the compile gate for the release
     targets: it builds and tests Linux, macOS, Windows and FreeBSD on
     every push to main (a push touching only `site/` skips it). Check it after pushing (`gh run list --workflow ci.yml`); the
     local container has the Linux target only, so lean on cfg hygiene and
     CI for the rest.
2. **No em or en dashes anywhere in the repo, and no hyphen standing in for
   one** (" - " between words): use a colon, semicolon, comma or parentheses.
   Code comments, UI text, docs and commit messages alike. The one
   exception is the man page's NAME line (`noscat \- ...`), which man
   page tools require.
3. **GitHub pushes go over SSH**: `git push git@github.com:Letdown2491/noscat.git main`.
   The stored HTTPS credential lacks the `workflow` scope.
4. **Versioning for releases**: bump the workspace version in Cargo.toml before
   tagging; the crates.io publish step refuses a tag/workspace mismatch and is
   idempotent on reruns. The crates.io token allowlists `noscat`, `noscat-core`,
   `noscat-client`, `noscat-ffi`, `noscat-fips-core`, `noscat-relay`; a new crate name needs a dashboard update
   before its first publish.
5. **Tests are offline.** They run against an in-process relay
   (`nostr-relay-builder` `MockRelay`) and loopback FIPS. `tests/mdk-interop`
   (MDK's `wn` CLI against noscat) and `tests/netrig` (network namespaces) are
   separate harnesses with their own `run.sh`; run them after touching the
   Marmot group or the data plane.

## Naming

- The product's name is **Noscat**: in UI text, launcher entries,
  notifications and prose in docs. `noscat` stays lowercase where it is an
  identifier: the command (`noscat up`), crates, packages, app ids, data
  folders, the `noscat:` pairing scheme, and code formatting in docs.

## Layout

- `API.md`: the app-facing API contract (`noscat-client` + `noscat-ffi`
  surfaces, event semantics, threading contracts). ANY change to a pub item
  of those two crates updates API.md in the same commit, even when only the
  semantics changed. The app-repo agents rely on it being current.

- `crates/noscat-core`: `dataplane` (FIPS), `streams` (QUIC over FIPS),
  `pace` (files give way to a screen session), `screen` (what a screen session sends: video and input),
  `services` (services offered by name, and the names of `*.localhost` URLs),
  `marmot` (the mesh group: `MeshGroup`, Marmot codecs, Nostr transport;
  `marmot/branches.rs`: agreeing again when two parts of a mesh changed it),
  `device` (the runtime tying them to relays, adverts, the mesh's STUN
  servers; `device/relays.rs`: the switch to built-in relays, the reach
  check and the last resort), `embed` (this device's own relay, the
  `noscat-relay` library, and members' relays reached through the mesh), `apps` (file, text, forward, terminal: the stream protocols),
  `access` (who may do what to this device: the send, services, control,
  screen and screen-control groups, rules in the device's sealed `access.json`).
- `crates/noscat-client`: the reusable client: one `Client` per device,
  identity sources, mesh operations, an event stream, and the app operations
  (`up`/`expose`/`forward`/`send_file`/`send_chat`/stdio), access (rules,
  asks answered by an app, `authorize` on every incoming stream) and
  terminals (`terminal.rs` hosts the PTY; `start_terminal` runs a viewer's
  stream for apps), `proxy.rs` (members' web services at `*.localhost`),
  `suggest.rs` (services this computer could share) and `shared.rs`
  (names served by backup hosts), `names.rs` (which members learn a
  service's name, and how), `screen.rs` (screen sessions, shared and
  viewed; the apps capture, encode and draw) with `screen/plan.rs`
  (picture size and bitrate for the link).
- `crates/noscat-ffi`: UniFFI bridge for mobile apps (Kotlin now, Swift later):
  `NoscatClient`, `Event` callback, identity and `mesh_*` functions (which use
  the app's running client for a directory, or run the device for the call).
  The Android app (`~/Documents/noscat-android`) builds it from this
  checkout (`scripts/build-native.sh local`) or a published version.
- `crates/noscat`: the CLI: a thin skin over the client. One process runs a
  device (`Client::start` locks the state directory); `control.rs` is the
  loopback channel every other command on that directory goes through
  (unrelated to the control access group); `shell.rs` is `noscat shell`,
  the raw-mode terminal on a member; `output.rs` replaces `println!` and
  `eprintln!` so a closed pipe is ignored (use those, not `std`'s).
  `tests/cli.rs` drives the real binary. The man page
  (`packaging/noscat.1`) is written by hand: a change to commands, flags or
  defaults updates it, README's CLI section and the `--help` text together.
- `docs/nip-noscat.md`: the wire protocol spec (the interop contract).
- `packaging/`: man page, nfpm, the AUR package and winget manifests
  (templates the release workflow fills and attaches to each release),
  bottle script, `bsd/` (patches for the FIPS crates and the script that
  applies them, until upstream builds on the BSDs); `flake.nix` at the root;
  `.github/workflows/ci.yml`: build and test on every release platform
  for each push to main, plus a crates.io dry run;
  `.github/workflows/retry-macos-arm.yml`: runs CI's Apple silicon tests again when GitHub had no runner for them (it finds the job by its name in `ci.yml`);
  `.github/workflows/release.yml`: the whole release pipeline on a tag
  (builds, crates.io, tap, scoop, pacman, AUR and winget files).
- `site/`: the website (nos.cat), plain HTML, CSS and JS with no build
  step; `.github/workflows/site.yml` copies it to the root of the
  `gh-pages` branch, beside the pacman repository's `x86_64/` and
  `aarch64/`, and fills `{{version}}` from the newest tag. Fonts are
  self-hosted (no Google Fonts: the site loads nothing from third
  parties). `site/guide.html` and `site/server.html` are the web copies of
  `docs/guide.md` and `docs/server.md` (`site/stay-connected.html` and `site/private-mesh.html`, the old addresses, forward to them; the desktop pictures in `site/shots/` show a made-up mesh, never real device names): a change to one updates the other in the same
  commit. A change to commands, install methods or the apps' features
  checks `site/index.html` too.
- `third_party/`: dependencies carrying fixes upstream has not released
  (now `nvpn-fips-core`, published as `noscat-fips-core`: the hole punch fix and the BSD build fix). Its README lists each patch and when the copy
  goes; never edit a copy without adding the change to that list.
- `containers/noscat-dev.containerfile`: the dev image (Rust plus the
  libdbus and libclang the original FIPS crate needs on glibc; ours
  needs neither).
- `docs/plan-0.6.0.md`: shipped: access and privacy: access
  groups (three trust groups, control asked on first use), a terminal
  into members that allow it, pairing codes and
  STUN for private meshes.
- `docs/plan-0.7.0.md`: shipped: BSD binaries (#19), invitations
  retried until they arrive.
- `docs/plan-0.8.0.md`: shipped: services by name at `*.localhost` URLs (#21),
  rejoin by readmission with splits and healing, NIP-77 catch-up.
- `docs/plan-0.9.0.md`: shipped: less idle traffic, access rules that apply to what is open, members-only relaying, cleanup.
- `docs/plan-0.10.0.md`: shipped: services opened by name with a rule each, the Access section in the apps, services on other local devices, suggested services, backup hosts.
- `docs/plan-0.11.0.md`: a relay in every device: meshes without outside relays, DNS or certificates, existing meshes that switch by themselves, pairing by one scan and a code.
- `docs/plan-0.12.0.md`: shipped: seeing and controlling screens between a Linux Wayland desktop and Android, both ways (our own Rust implementation, royalty-free codecs); other pairs moved to a later version.
- `docs/plan-0.13.0.md`: Bluetooth on Linux and Android.
- `docs/plan-0.14.0.md`: an internet proxy through a member you choose.
- `docs/plan-0.15.0.md`: macOS (desktop app), with the screen and Bluetooth there.
- `docs/plan-no-dns.md`: the earlier plan for private meshes with no DNS, which 0.11.0 replaced.
- `docs/releasing.md`: the release checklist across the repos, from the
  tag on (crates.io first, then the desktop drops its local patches, then the
  Android release APK).
- `docs/upstream/`: drafts of issues and patches for FIPS. Never post them
  without the user's approval.

## Related projects

Three repos build on this one. The two app repos, each with its own
AGENTS.md, carry no protocol code; protocol changes belong here, and API.md
is their contract:

- `~/Documents/noscat-android`: native Kotlin over `noscat-ffi`.
- `~/Documents/noscat-desktop`: GPUI in Rust, embedding `noscat-client`
  directly (from crates.io; during a release's development, from a local
  checkout through `[patch.crates-io]`, removed at release).

- `~/Documents/noscat-relay`: a members-only relay (Rust since 0.5.0) for one
  mesh, and the library every device's own relay is made of (`noscat-core`
  depends on it, so a change there is a change here). It reads its member list from `noscat mesh members` output (the
  first word of each line, an npub or hex key), so keep each member's
  npub first on its line; it serves only the
  event kinds noscat uses (445, 1059, 30443, 10050, 10002, and 5 for
  deleting a used key package), so a new kind needs a relay change too.

All four repos work on their default branch (`main`; `master` for
noscat-android) and release in lockstep.
