# Installing Noscat

All channels are driven by a single tag push: binaries, packages, the Homebrew
tap, the pacman repository, the Scoop bucket, and crates.io are all updated
automatically per release. Latest release page:
<https://github.com/Letdown2491/noscat/releases>.

> The from-git methods (`cargo install --git`, `nix run`) build `main`,
> which may be ahead of the latest release.

## Quick install (Linux, macOS and FreeBSD)

Shell installer, into `~/.local/bin`:

```
curl -fsSL https://raw.githubusercontent.com/Letdown2491/noscat/main/packaging/install.sh | sh
```

The installer downloads the release's `SHA256SUMS` and verifies the tarball
against it. If `cosign` is installed it also verifies the keyless signature
over `SHA256SUMS` (`SHA256SUMS.sig` + `SHA256SUMS.pem`); set
`NOSCAT_REQUIRE_SIGNATURE=1` to fail when `cosign` is missing.

## Homebrew (macOS and Linux)

```
brew install Letdown2491/tap/noscat
```

Works on Linux without a C toolchain: Linux users get a prebuilt bottle
(static musl binary), macOS users a plain tarball.

## Linux packages

`.deb`, `.rpm`, and `.apk` attach to every release, built from static musl
binaries with no dependencies. Grab them from the release page.

## Arch Linux

A pacman repository is published per release. When the release has a signing
key (`noscat-pacman.asc` on the repository), import and trust it:

```
curl -fsSL https://nos.cat/noscat-pacman.asc | sudo pacman-key --add -
sudo pacman-key --lsign-key <key-id>
```

Add to `/etc/pacman.conf`:

```ini
[noscat]
SigLevel = Required DatabaseOptional
Server = https://nos.cat/x86_64
# Server = https://nos.cat/aarch64
```

For an unsigned repository use `SigLevel = Never`. Then `pacman -Sy noscat`;
normal `pacman -Syu` upgrades pick up new releases.

An AUR source package is prepared in [`packaging/PKGBUILD`](packaging/PKGBUILD)
for when AUR account registration reopens: each release attaches it,
filled in, as `noscat-aur-<tag>.tar.gz`. Until then, use the pacman
repository above.

## Windows

Scoop (bucket updates automatically per release):

```
scoop bucket add letdown2491 https://github.com/Letdown2491/scoop-bucket
scoop install noscat
```

Or grab the zip from the release page. winget manifests are pending merge in
the community repo ([#486661](https://github.com/microsoft/winget-pkgs/pull/486661)
for the package, [#490013](https://github.com/microsoft/winget-pkgs/pull/490013)
for 0.6.0);
after it merges, `winget install Letdown2491.noscat` works and stays updated
through winget upgrade.

## Nix

```
nix run github:Letdown2491/noscat
```

A flake is at the repo root; `nix profile install github:Letdown2491/noscat`
adds it to a profile. Linux and macOS, x86_64 and aarch64. It builds the
`main` branch; add `?ref=v0.12.0` for the release.

## cargo (any platform with a Rust toolchain)

The latest release from crates.io:

```
cargo install --locked noscat
```

Or `main` straight from git:

```
cargo install --locked --git https://github.com/Letdown2491/noscat
```

A Rust toolchain and a C compiler are enough on every platform.

## BSDs (FreeBSD, OpenBSD, NetBSD)

From 0.7.0, every release attaches a FreeBSD binary
(`noscat-<tag>-x86_64-unknown-freebsd.tar.gz`, built on FreeBSD 14), and
the shell installer above picks it on FreeBSD.

`cargo install noscat` still fails on the BSDs: `nvpn-mdns-sd`, which FIPS uses, needs a small fix that is waiting upstream (`docs/upstream/01-freebsd-build.md`). In a checkout, the script below patches it as the release does:

```
cargo build --release -p noscat $(packaging/bsd/patch-crates.sh)
```

The script fetches the crate, checks its sha256 against `Cargo.lock`, applies
`packaging/bsd/patches/` and prints the cargo options that use the patched copy
(it needs `patch`, which FreeBSD's base system has). OpenBSD and NetBSD do not build yet,
even patched: the socket library behind LAN discovery does not support
them (`docs/plan-0.7.0.md`). A FreeBSD port (and then pkgsrc-wip) is on the table if there is
demand.

## Every package ships

- a man page (`noscat(1)`),
- shell completions: `noscat completions <bash|zsh|fish|powershell|elvish>`.
