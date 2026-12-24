#!/bin/sh
# Host-side entry point for the netrig network test rig. Builds the rig
# image and the experiment node, then runs every scenario (or the one given)
# and exits non-zero if any scenario misses its expected outcome.
#
#   tests/netrig/run.sh                         # all scenarios
#   tests/netrig/run.sh cone symmetric yes connect
#   DUMP=A RUST_LOG=info tests/netrig/run.sh cone cone yes connect
#   QUIC_WAIT_DIRECT=yes tests/netrig/run.sh cone cone yes connect 60 3 16
#   QUIC_FIRST=yes tests/netrig/run.sh symmetric symmetric yes connect 75 0 1
#   TERM_TEST=yes tests/netrig/run.sh symmetric symmetric yes connect 60 3
#   tests/netrig/run.sh island linear        # or: island fork, services, idle
#   tests/netrig/run.sh ten                  # or: home, scan, migrate, mixed, names, soak (three hours)
#   KEEP_LOGS=/some/dir tests/netrig/run.sh ...  # copy every node's full log there
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../.." && pwd)

podman build -q -t localhost/noscat-netrig -f "$HERE/Containerfile" "$HERE" > /dev/null 2>&1 || { echo "netrig: image build failed"; exit 1; }
podman run --rm -v noscat-cargo-home:/usr/local/cargo:z \
  -v noscat-netrig-target:/target:Z -e CARGO_TARGET_DIR=/target \
  -v "$ROOT:/work:Z" -w /work/tests/netrig/node localhost/noscat-netrig \
  cargo build -q --release
# The island scenarios run the real CLI.
podman run --rm -v noscat-cargo-home:/usr/local/cargo:z \
  -v noscat-netrig-target:/target:Z -e CARGO_TARGET_DIR=/target \
  -v "$ROOT:/work:Z" -w /work localhost/noscat-netrig \
  cargo build -q --release -p noscat

# Some devices run the previous release (migrate, the splits), one a release
# that opens no services by name yet (services).
old() { # version volume
  OLD_SRC=$(mktemp -d)
  git -C "$ROOT" archive "$1" | tar -x -C "$OLD_SRC"
  podman run --rm -v noscat-cargo-home:/usr/local/cargo:z \
    -v "$2:/target:Z" -e CARGO_TARGET_DIR=/target \
    -v "$OLD_SRC:/work:Z" -w /work localhost/noscat-netrig \
    cargo build -q --release -p noscat || { rm -rf "$OLD_SRC"; echo "netrig: building $1 failed"; exit 1; }
  rm -rf "$OLD_SRC"
}
old v0.10.0 noscat-netrig-0.10
old v0.9.0 noscat-netrig-old
# One that is told no services on its own connection yet (names).
old v0.11.0 noscat-netrig-0.11

scenario() {
  keep=""
  [ -n "${KEEP_LOGS:-}" ] && { mkdir -p "$KEEP_LOGS"; keep="-v $KEEP_LOGS:/keep:Z"; }
  # shellcheck disable=SC2086
  podman run --rm --privileged $keep \
    -e DUMP="${DUMP:-}" -e RUST_LOG="${RUST_LOG:-}" -e QUIC_WAIT_DIRECT="${QUIC_WAIT_DIRECT:-}" -e QUIC_FIRST="${QUIC_FIRST:-}" -e QUIC_FIRST_MS="${QUIC_FIRST_MS:-}" -e FLAT="${FLAT:-}" -e PUB_DELAY_MS="${PUB_DELAY_MS:-}" \
    -e A_CLOCK="${A_CLOCK:-}" -e B_CLOCK="${B_CLOCK:-}" \
    -e TERM_TEST="${TERM_TEST:-}" -e TERM_P95_MS="${TERM_P95_MS:-}" \
    -e IDLE_SECS="${IDLE_SECS:-}" -e IDLE_WARMUP="${IDLE_WARMUP:-}" -e IDLE_MAX_PPS="${IDLE_MAX_PPS:-}" -e IDLE_MAX_BPS="${IDLE_MAX_BPS:-}" -e SOAK_MIN="${SOAK_MIN:-}" -e SOFT="${SOFT:-}" \
    -v noscat-netrig-target:/target:ro -v noscat-netrig-0.10:/old-target:ro -v noscat-netrig-old:/older-target:ro -v noscat-netrig-0.11:/old11-target:ro \
    -v "$HERE:/rig:ro,Z" localhost/noscat-netrig sh -c 'case $1 in island) shift; exec sh /rig/island.sh "$@" ;; ten|home|migrate|mixed|names|scan|soak) exec sh "/rig/$1.sh" ;; esac; exec sh /rig/rig.sh "$@"' rig "$@"
}

if [ $# -gt 0 ]; then
  scenario "$@"
  exit
fi

failed=0
scenario cone cone no never || failed=1
scenario cone cone yes connect || failed=1
scenario cone symmetric yes connect || failed=1
scenario symmetric symmetric yes connect || failed=1
# QUIC streams under loss (16 MiB, BBR, sha256 checked), relayed and punched
scenario symmetric symmetric yes connect 45 3 16 || failed=1
QUIC_WAIT_DIRECT=yes scenario cone cone yes connect 75 3 16 || failed=1
# A relayed QUIC connection between devices that have not talked yet: their
# first full-size packets must fit too. Before 0.8.1 it took 8 to 24 s or
# failed, and the scenarios above missed it because pings came first.
QUIC_FIRST=yes scenario symmetric symmetric yes connect 75 0 1 || failed=1
# A terminal relayed through the reachable member at 3% loss: keystroke
# echoes stay quick, a 4 MiB burst arrives intact, the exit status comes back
TERM_TEST=yes scenario symmetric symmetric yes connect 60 3 || failed=1
# Splits and healing: the full device (relays, Marmot group) in islands
scenario island linear || failed=1
scenario island fork || failed=1
# Services by name through the proxy, across namespaces
scenario island services || failed=1
# Idle traffic: three members doing nothing stay under a packet and byte
# budget (0.8.0 sent 9.4 packets and 1.9 KB a second each)
scenario island idle || failed=1
# Relays inside the devices: ten of them, coming home, and updating a mesh
# of the previous release
scenario ten || failed=1
scenario home || failed=1
scenario scan || failed=1
scenario migrate || failed=1
scenario mixed || failed=1
# Names of services, with a device of 0.11
scenario names || failed=1
[ "$failed" = 0 ] && echo "netrig: all scenarios passed" || echo "netrig: FAILURES"
exit "$failed"
