# Releasing

noscat, noscat-desktop and noscat-android release in lockstep (same
version). noscat-relay versions on its own. Everything below that can be
checked before a tag is checked by CI on every push to main; this list is
what happens from the tag on, in order.

## Before tagging

- [ ] CI is green on noscat's `main` (`gh run list --workflow ci.yml`):
      Linux (glibc tests, musl builds for both architectures), macOS (both
      architectures), Windows, FreeBSD, and the crates.io dry run.
- [ ] CI is green on noscat-desktop's `main` (both Linux variants).
- [ ] The workspace version in `Cargo.toml` equals the tag (the publish
      step refuses a mismatch). The desktop's `Cargo.toml` and the Android
      app's `versionName` carry the same version; `versionCode` is bumped.
- [ ] The netns suite passes: `tests/netrig/run.sh`.
- [ ] No "not released yet" notes are left in noscat's docs. The apps' notes about building from noscat's git branch or a
      local checkout go in steps 2 and 3, with the build change.

## 1. noscat

```
git tag v0.7.0 && git push origin v0.7.0
```

The release workflow builds every package, publishes `noscat-core`,
`noscat-client`, `noscat` and `noscat-ffi` to crates.io (in that order),
attaches everything to the GitHub release, and updates the Homebrew tap,
the Scoop bucket and the pacman repository. Wait for it to finish
(`gh run watch`), and check `cargo search noscat-client` shows the version.

Manual, from the release's assets:

- **AUR**: unpack `noscat-aur-v0.7.0.tar.gz`, then push `PKGBUILD` and
  `.SRCINFO` to `ssh://aur@aur.archlinux.org/noscat.git`.
- **winget**: unpack `noscat-winget-v0.7.0.tar.gz` into
  `manifests/l/Letdown2491/noscat/0.7.0/` in a fork of
  `microsoft/winget-pkgs` and open a PR titled
  "Add: Letdown2491.noscat version 0.7.0".

## 2. noscat-desktop

Only once the crates are on crates.io:

1. In `Cargo.toml`'s `[patch.crates-io]`, remove the two noscat lines.
   While noscat carries a patched FIPS (`third_party/` in noscat), point
   `nvpn-fips-core` at the noscat tag instead of the local path, as the
   comment there shows; with no `third_party/` left, remove the whole
   section.
2. `cargo update -p noscat-client -p noscat-core -p nvpn-fips-core` (in
   the dev container), build, and check `Cargo.lock` points the noscat
   crates at crates.io and `nvpn-fips-core` at the noscat tag.
3. Remove the "noscat's main branch" notes from README and AGENTS.
4. Commit, push, wait for CI, then `git tag v0.7.0 && git push origin
   v0.7.0`. The release workflow attaches `noscat-desktop` (Wayland) and
   `noscat-desktop-x11`.

## 3. noscat-android

1. `scripts/build-release.sh 0.7.0`: builds the published `noscat-ffi`
   optimized and a signed `app-release.apk` (needs `keystore.properties`).
   From 0.8.0 the script patches `nvpn-fips-core` to noscat's copy at the
   same tag (`third_party/` in noscat), so the noscat tag must be pushed
   first.
2. Remove the "built from a local noscat checkout" notes from README and
   AGENTS.
3. Commit, push, `git tag v0.7.0 && git push origin v0.7.0`, and attach
   the APK: `gh release create v0.7.0 app/build/outputs/apk/release/app-release.apk --generate-notes`.

## 4. After

- Redeploy any server running noscat from the release binaries.
- Close `docs/plan-<version>.md`: tick its release phase.
