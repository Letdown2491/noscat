#!/bin/sh
# noscat installer: curl -fsSL https://raw.githubusercontent.com/Letdown2491/noscat/main/packaging/install.sh | sh
# Installs the latest release binary into ${NOSCAT_INSTALL_DIR:-$HOME/.local/bin}.
set -eu

REPO="Letdown2491/noscat"
INSTALL_DIR="${NOSCAT_INSTALL_DIR:-$HOME/.local/bin}"

os=$(uname -s)
arch=$(uname -m)
case "$arch" in
    x86_64|amd64) arch="x86_64" ;;
    aarch64|arm64) arch="aarch64" ;;
    *) echo "unsupported architecture: $arch" >&2; exit 1 ;;
esac
# The release tarballs are named by target triple.
case "$os" in
    Linux) target="$arch-unknown-linux-musl" ;;
    Darwin) target="$arch-apple-darwin" ;;
    FreeBSD)
        [ "$arch" = x86_64 ] || { echo "FreeBSD builds are x86_64 only" >&2; exit 1; }
        target="x86_64-unknown-freebsd" ;;
    *) echo "unsupported OS: $os (see https://github.com/$REPO/releases for packages)" >&2; exit 1 ;;
esac

version=$(curl -fsSL "https://api.github.com/repos/$REPO/releases/latest" |
    sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p')
[ -n "$version" ] || { echo "cannot determine the latest release" >&2; exit 1; }

artifact="noscat-$version-$target.tar.gz"
url="https://github.com/$REPO/releases/download/$version/$artifact"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

base="https://github.com/$REPO/releases/download/$version"

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    elif command -v sha256 >/dev/null 2>&1; then
        sha256 -q "$1"
    else
        echo "no SHA-256 tool found" >&2
        return 1
    fi
}

echo "# downloading $url"
curl -fsSL "$url" -o "$tmp/$artifact"
curl -fsSL "$base/SHA256SUMS" -o "$tmp/SHA256SUMS"
want=$(awk -v f="$artifact" '{name=$2; sub(/^\*/, "", name); if (name == f) {print $1; exit}}' "$tmp/SHA256SUMS")
if [ -z "$want" ]; then
    echo "no SHA256SUMS entry for $artifact" >&2
    exit 1
fi
got=$(sha256_file "$tmp/$artifact")
if [ "$got" != "$want" ]; then
    echo "SHA256 mismatch for $artifact (want $want, got $got)" >&2
    exit 1
fi
if command -v cosign >/dev/null 2>&1; then
    curl -fsSL "$base/SHA256SUMS.sig" -o "$tmp/SHA256SUMS.sig"
    curl -fsSL "$base/SHA256SUMS.pem" -o "$tmp/SHA256SUMS.pem"
    cosign verify-blob \
        --certificate "$tmp/SHA256SUMS.pem" \
        --signature "$tmp/SHA256SUMS.sig" \
        --certificate-identity-regexp '^https://github\.com/Letdown2491/noscat/\.github/workflows/release\.yml@refs/tags/v.*$' \
        --certificate-oidc-issuer 'https://token.actions.githubusercontent.com' \
        "$tmp/SHA256SUMS" >/dev/null
elif [ "${NOSCAT_REQUIRE_SIGNATURE:-0}" = "1" ]; then
    echo "cosign is not installed but NOSCAT_REQUIRE_SIGNATURE=1" >&2
    exit 1
else
    echo "# note: cosign not found; verified SHA256SUMS but not its signature" >&2
fi

mkdir -p "$INSTALL_DIR"
tar -xzf "$tmp/$artifact" -C "$tmp"
install -m 755 "$tmp/noscat" "$INSTALL_DIR/noscat"

echo "# installed $version to $INSTALL_DIR/noscat"
case ":$PATH:" in
    *":$INSTALL_DIR:"*) ;;
    *) echo "# note: $INSTALL_DIR is not on your PATH" ;;
esac
