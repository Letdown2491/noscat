# Releasing

noscat, noscat-desktop and noscat-android release in lockstep (same
version). noscat-relay versions on its own. Everything below that can be
checked before a tag is checked by CI on every push to main; this list is
what happens from the tag on, in order.

## Before tagging

- [ ] CI is green on noscat's `main` (`gh run list --workflow ci.yml`):
      Linux (glibc tests, musl builds for both architectures), macOS (both
      architectures), Windows, FreeBSD, and the crates.io dry run. When GitHub has no Apple silicon runner, `retry-macos-arm.yml` runs that job again by itself, up to five times.
- [ ] No locked package was withdrawn (yanked) from crates.io. That is only
      a warning, so a green CI does not show it. In the dev container,
      `cargo package --workspace --no-verify --locked --allow-dirty` must
      not print "yanked"; neither must the log of CI's crates.io dry run
      on the commit to tag. Update a withdrawn package in every lock file
      (`tests/mdk-interop`, `tests/netrig/node` and noscat-desktop have
      their own), and raise its minimum in `Cargo.toml` when a fix
      matters: the published crates should not allow the old version.
      noscat-desktop needs its own check, again on its final `Cargo.lock`
      (step 2): its CI only runs `cargo build`, which says nothing about
      withdrawn packages already in the lock file. Look up every
      crates.io package in it in the crates.io index
      (`https://index.crates.io/`, the `yanked` field), and check that
      the lookup reports a version known to be withdrawn (nostr 0.45.7).
- [ ] noscat-desktop builds here (both Linux variants) against this
      noscat checkout. Do not push it yet: until step 2 it builds from
      `../noscat`, which its CI does not have.
- [ ] The workspace version in `Cargo.toml` equals the tag (the publish
      step refuses a mismatch). The desktop's `Cargo.toml` and the Android
      app's `versionName` carry the same version; `versionCode` is bumped.
- [ ] The development patches to the noscat-relay checkout are gone once noscat-relay is published: `[patch.crates-io]` in the root `Cargo.toml`, `tests/netrig/node` and `tests/mdk-interop`, the mounts in both `run.sh` and in noscat-android's `scripts/build-native.sh`, and the steps marked DEVELOPMENT in `.github/workflows/ci.yml` here and in noscat-desktop, which clone the checkouts beside. Update the lock files after it.
- [ ] The netns suite passes: `tests/netrig/run.sh`; so does
      `tests/mdk-interop/run.sh`.
- [ ] Builds of the commit run on our own devices (a server, the desktop
      app, a phone) and are checked there before anything is pushed. The
      apps' final builds, from the published crates, are checked the same
      way before the apps are pushed.
- [ ] All four repos' docs are checked against the code and describe the
      release (versions, features, commands, options, API), with no "not
      released yet" notes, before any of them is pushed. The apps' docs
      describe the published build; the apps are pushed only after steps
      2 and 3 make that true. Only the notes in the desktop's `Cargo.toml`
      change with the build.

## noscat-relay, when it changed

Before noscat, so the relay features a release uses are out first. The
repository has no CI:

1. In the `noscat-dev` container: `cargo test --release`, `cargo clippy --all-targets -- -D warnings` and `cargo audit`. Build the exporter for the Go versions' database for each architecture in the `golang:1.26` container, in `migrate/` (`CGO_ENABLED=0 GOOS=linux GOARCH=<arch> go build -trimpath -buildvcs=false -ldflags="-s -w"`). Then build both binaries in the `messense/cargo-zigbuild` container (`rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl`, then `NOSCAT_RELAY_EXPORT=<the exporter for this architecture> cargo zigbuild --release --locked --target <target>` for each): the exporter goes inside, and without it a relay updated from 0.4 does not start. Name them `noscat-relay-linux-amd64` and `noscat-relay-linux-arm64`, which the private mesh guide downloads, and write `SHA256SUMS`. Check the move from 0.4 with the ignored test in `tests/upgrade.rs`.
2. Check the date of the version's section in `CHANGELOG.md`.
3. Push `main`, tag, push the tag, and create the GitHub release with the
   binaries, `SHA256SUMS` and that section as its notes. Put changes that need the
   operator to act first.

## noscat-fips-core and noscat-relay on crates.io

noscat's CI builds against the published ones, so this comes before its push is green:

1. When `third_party/nvpn-fips-core` changed, its version is raised, in its `Cargo.toml` and in the root one.
2. Push noscat's `main`, then `gh workflow run deps.yml -f relay_tag=v0.5.0` (without the tag when noscat-relay did not change). It skips what is already there. The crates.io token must allow both names.
3. Until then CI clones the noscat-relay checkout beside noscat (the steps marked DEVELOPMENT in `ci.yml`), and its crates.io dry run reports itself as not run. Now remove the development patches, mounts and those steps (see Before tagging), update the lock files, commit and push: this push's CI must be green, the dry run included.

## 1. noscat

```
git tag v0.7.0 && git push origin v0.7.0
```

The release workflow builds every package, publishes `noscat-core`,
`noscat-client`, `noscat` and `noscat-ffi` to crates.io (in that order),
attaches everything to the GitHub release, and updates the Homebrew tap,
the Scoop bucket and the pacman repository. Wait for it to finish
(`gh run watch`), and check `cargo search noscat-client` shows the version.

The workflow's release has only the generated "Full Changelog" link: write its notes (`gh release edit v0.7.0 --notes-file notes.md`). A one-line summary, then the changes in plain words as bullets with a bold label (what users must do first), then that link. v0.8.1's notes in all three repos show the shape.

Manual, from the release's assets:

- **AUR**: unpack `noscat-aur-v0.7.0.tar.gz`, then push `PKGBUILD` and
  `.SRCINFO` to `ssh://aur@aur.archlinux.org/noscat.git`.
- **winget**: unpack `noscat-winget-v0.7.0.tar.gz` into
  `manifests/l/Letdown2491/noscat/0.7.0/` in a fork of
  `microsoft/winget-pkgs` and open a PR titled
  "Add: Letdown2491.noscat version 0.7.0".

## 2. noscat-desktop

Only once the crates are on crates.io:

1. In `Cargo.toml`'s `[patch.crates-io]`, remove the whole section (it is only there during development).
2. `cargo fetch` (in the dev container; it updates `Cargo.lock` for the
   new sources). Build with `--locked`, and check `Cargo.lock` points every
   noscat crate at crates.io. Check the final lock
   file for withdrawn packages too (see Before tagging).
3. Check README and AGENTS still match the build.
4. Commit, push, wait for CI, then `git tag v0.7.0 && git push origin
   v0.7.0`. The release workflow attaches `noscat-desktop` (Wayland) and
   `noscat-desktop-x11`; then write the release's notes as for noscat
   (the summary line says "Runs Noscat 0.7.0").

## 3. noscat-android

1. `scripts/build-release.sh 0.7.0`: builds the published `noscat-ffi`
   optimized and a signed `app-release.apk` (needs `keystore.properties`).
2. Check README and AGENTS still match the build.
3. Commit, push, `git tag v0.7.0 && git push origin v0.7.0`, and attach
   the APK with its notes, written as for noscat: `gh release create v0.7.0 app/build/outputs/apk/release/app-release.apk --notes-file notes.md`.
4. Publish to Zapstore: `zsp publish` in the repo root takes that release's APK (`zapstore.yaml`, signed with `SIGN_WITH` from the gitignored `.env`). `zsp check` first shows what Zapstore will see without publishing anything.

## 4. After

- Redeploy any server running noscat from the release binaries.
- Close `docs/plan-<version>.md`: tick its release phase.
- Check the size of the build folders (`du -sh target` in noscat and
  noscat-desktop, `app/build` in noscat-android) and of the podman volumes
  (`podman system df -v`). Once the release's files are checked and no
  build is running, the build folders can be deleted: they are rebuilt
  when needed (noscat's `target` had reached 104 GB by 0.8.1, mostly debug
  builds). Delete leftover test volumes by name, after checking that
  nothing uses them. Never run `podman system prune --volumes`: it can
  delete other projects' data.
