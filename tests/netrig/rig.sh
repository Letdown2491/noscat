#!/bin/sh
# One netrig scenario. Runs as (namespaced) root inside a --privileged
# rootless container; run.sh is the host-side entry point.
#
# Usage: rig.sh <nat_a> <nat_b> <with_c> <expect> [duration_secs] [loss_pct] [quic_mib]
#   nat_a, nat_b: cone | symmetric
#   with_c:       yes | no      (a publicly reachable member C)
#   expect:       connect | never   (A<->B outcome this scenario must show)
#   loss_pct:     random loss on each router's WAN egress (default 0), so
#                 every A<->B direction crosses one lossy hop
#   quic_mib:     if set, A sends this many MiB to B over QUIC once pings
#                 work, and the scenario also requires a verified transfer
#
# env: QUIC_WAIT_DIRECT=yes (hold the transfer until A has a direct link
#      to B), QUIC_FIRST=yes (A and B never probe each other first; needs
#      quic_mib and C. Instead of their pings, the scenario then requires
#      the transfer, with the connection made in under QUIC_FIRST_MS,
#      default 3000), TERM_TEST=yes (A opens a terminal on B, an echo host: 200
#      timed keystrokes, a 4 MiB burst, the exit status; the scenario then
#      requires it, with the 95th percentile echo under TERM_P95_MS,
#      default 1000), RUST_LOG, DUMP=<A|B|C> (print that node's log),
#      A_CLOCK, B_CLOCK (seconds that node's wall clock is off, signed:
#      +1.1 or -1.1; the nodes share one clock otherwise)
#
# The nodes run noscat-core's Dataplane and Streams (node/), so FIPS MTU
# and congestion control are whatever noscat ships (1320, BBR). The relayed
# QUIC scenario is the guard for the MTU: FIPS does not fragment on relayed
# paths, and below MTU 1310 every relayed QUIC connection fails.
#
#   the "internet": two bridges joined by a core router, so a packet
#   from one NAT to the other crosses a hop (as it does on the real
#   internet; FIPS ignores RFC 5737 documentation ranges, so these must
#   be ordinary global ranges)
#   37.120.10.0/24
#     .254 core  router to 37.120.20.0/24
#     .3  stun   coturn, STUN only
#     .10 pub    member C (public: true), when with_c=yes
#     .1  r1 --NAT, 10 ms each way-- 10.1.0.0/24 -- h1 (member A)
#   37.120.20.0/24
#     .254 core
#     .2  r2 --NAT, 10 ms each way-- 10.2.0.0/24 -- h2 (member B)
#
# cone NAT = nft masquerade (port-preserving, punchable)
# symmetric = nft masquerade fully-random (new port per destination)
#
# `ip netns exec` and `ip -n` remount /sys, which rootless podman refuses,
# so everything enters namespaces with nsenter.
set -eu
NAT_A=$1 NAT_B=$2 WITH_C=$3 EXPECT=$4 DUR=${5:-45} LOSS=${6:-0} QUIC_MIB=${7:-}
NODE=${NODE:-/target/release/netrig-node}
ns() { n=$1; shift; nsenter --net=/run/netns/"$n" "$@"; }

ip netns add wan
ns wan ip link add br0 type bridge
ns wan ip link set br0 up
ns wan ip link add br1 type bridge
ns wan ip link set br1 up
ns wan ip link set lo up

link_wan() { # ns ip [bridge]
  br=${3:-br0}
  ip netns add "$1"
  ip link add "v-$1" type veth peer name eth0 netns "$1"
  ip link set "v-$1" netns wan
  ns wan ip link set "v-$1" master "$br" up
  ns "$1" ip addr add "$2/24" dev eth0
  ns "$1" ip link set eth0 up
  ns "$1" ip link set lo up
  gw=37.120.10.254; [ "$br" = br1 ] && gw=37.120.20.254
  ns "$1" ip route add default via "$gw"
}
link_lan() { # router host subnet-prefix
  ip link add lan0 netns "$1" type veth peer name eth0 netns "$2"
  ns "$1" ip addr add "$3.1/24" dev lan0
  ns "$1" ip link set lan0 up
  ns "$2" ip addr add "$3.2/24" dev eth0
  ns "$2" ip link set eth0 up
  ns "$2" ip link set lo up
  ns "$2" ip route add default via "$3.1"
  ns "$1" sysctl -qw net.ipv4.ip_forward=1
}
nat() { # router mode
  flags=""
  [ "$2" = symmetric ] && flags="fully-random"
  ns "$1" nft add table ip nat
  ns "$1" nft add chain ip nat post '{ type nat hook postrouting priority 100 ; }'
  ns "$1" nft add rule ip nat post oifname eth0 masquerade $flags
  ns "$1" tc qdisc add dev eth0 root netem delay 10ms loss "$LOSS%"
}

ip netns add core
ip link add v-core0 type veth peer name eth0 netns core
ip link add v-core1 type veth peer name eth1 netns core
ip link set v-core0 netns wan
ip link set v-core1 netns wan
ns wan ip link set v-core0 master br0 up
ns wan ip link set v-core1 master br1 up
ns core ip addr add 37.120.10.254/24 dev eth0
ns core ip addr add 37.120.20.254/24 dev eth1
ns core ip link set eth0 up
ns core ip link set eth1 up
ns core ip link set lo up
ns core sysctl -qw net.ipv4.ip_forward=1
link_wan stun 37.120.10.3
link_wan pub 37.120.10.10
# PUB_DELAY_MS: extra delay on the reachable member's link, so signaling
# relayed through it is slower than the direct path (as through a distant
# VPS); a hole punch whose two sides start apart fails there.
[ -n "${PUB_DELAY_MS:-}" ] && ns pub tc qdisc add dev eth0 root netem delay "${PUB_DELAY_MS}ms"
link_wan r1 37.120.10.1
# FLAT=yes: both NATs on one bridge, no hop between them (the rig before
# the core router; NAT hole punching races harder there).
if [ "${FLAT:-}" = yes ]; then link_wan r2 37.120.10.2; else link_wan r2 37.120.20.2 br1; fi
ip netns add h1
ip netns add h2
link_lan r1 h1 10.1.0
link_lan r2 h2 10.2.0
nat r1 "$NAT_A"
nat r2 "$NAT_B"

mkdir -p /shared /logs && chmod 777 /shared /logs && rm -f /shared/* /logs/*
ns stun turnserver --stun-only -L 37.120.10.3 -p 3478 --no-cli -n \
  --log-file=stdout > /logs/stun.txt 2>&1 &
# The STUN server takes a moment to start; give it up to 10 tries (each
# probe waits 2 s for an answer) before calling the rig broken.
stun_ok=
for _ in 1 2 3 4 5 6 7 8 9 10; do
  if ns h1 python3 /rig/stunc.py > /dev/null 2>&1; then stun_ok=1; break; fi
  sleep 0.5
done
[ -n "$stun_ok" ] || { echo "FAIL rig: STUN unreachable from behind NAT"; exit 1; }

# A shifted wall clock through libfaketime; timers (the monotonic clock)
# stay real.
FAKETIME_LIB=$(find /usr/lib64 /usr/lib -name libfaketime.so.1 2>/dev/null | head -1)
[ -z "${A_CLOCK:-}${B_CLOCK:-}" ] || [ -n "$FAKETIME_LIB" ] || { echo "FAIL rig: libfaketime missing"; exit 1; }

run() { # ns name peers [public] [quic_to] [term_to] [term_host]
  clock=
  case "$2" in A) clock=${A_CLOCK:-} ;; B) clock=${B_CLOCK:-} ;; esac
  # shellcheck disable=SC2086
  ns "$1" setpriv --reuid 65534 --regid 65534 --clear-groups --inh-caps=-all \
    env QUIC_FIRST="${QUIC_FIRST:-no}" QUIC_WAIT_DIRECT="${QUIC_WAIT_DIRECT:-no}" PUBLIC="${4:-no}" QUIC_TO="${5:-}" QUIC_MIB="${QUIC_MIB:-16}" NAME="$2" PEERS="$3" SHARED=/shared \
        TERM_TO="${6:-}" TERM_HOST="${7:-no}" \
        STUN=stun:37.120.10.3:3478 DURATION_SECS="$DUR" HOME=/tmp \
        RUST_LOG="${RUST_LOG:-warn}" \
        ${clock:+LD_PRELOAD=$FAKETIME_LIB FAKETIME=$clock FAKETIME_DONT_FAKE_MONOTONIC=1 DONT_FAKE_MONOTONIC=1} \
        "$NODE" > "/logs/$2.log" 2>&1 &
}
TT=; TH=no
[ "${TERM_TEST:-}" = yes ] && { TT=B; TH=yes; }
if [ "$WITH_C" = yes ]; then
  run h1 A B,C no "${QUIC_MIB:+B}" "$TT"; run h2 B A,C no "" "" "$TH"; run pub C A,B yes
else
  run h1 A B no "${QUIC_MIB:+B}" "$TT"; run h2 B A no "" "" "$TH"
fi
sleep $((DUR + 8))

echo "=== A behind $NAT_A NAT, B behind $NAT_B NAT, reachable member: $WITH_C, loss ${LOSS}%${QUIC_MIB:+, QUIC $QUIC_MIB MiB${QUIC_WAIT_DIRECT:+, after direct link}}${TERM_TEST:+, terminal} (expect A<->B: $EXPECT)"
grep -h RESULT /logs/*.log | sort
for f in /logs/A.log /logs/B.log; do
  grep -h '^t=' "$f" | awk '{k=$3; last[k]=$0} END {for (k in last) print "LAST " last[k]}'
done | sort -k3
[ -n "${DUMP:-}" ] && { echo "--- $DUMP log"; grep -v '^t=' "/logs/$DUMP.log" | cut -c1-220 | head -60; }
# KEEP_LOGS on the host: every log, whole.
[ -d /keep ] && { cp /logs/* /keep/ 2>/dev/null; for r in r1 r2; do ns $r conntrack -L -p udp > /keep/$r.conntrack 2>&1; done; }

if [ -n "$QUIC_MIB" ] && ! grep -q "RESULT quic A->B .* ok " /logs/A.log; then
  echo "FAIL ($(grep -h 'RESULT quic' /logs/A.log || echo 'no QUIC result'))"
  exit 1
fi
if [ "${TERM_TEST:-}" = yes ]; then
  line=$(grep -h 'RESULT term A->B' /logs/A.log || echo 'no terminal result')
  p95=$(echo "$line" | sed -n 's/.* p95_ms=\([0-9]*\).*/\1/p')
  if ! echo "$line" | grep -q ' ok ' || [ -z "$p95" ] || [ "$p95" -ge "${TERM_P95_MS:-1000}" ]; then
    echo "FAIL ($line)"
    exit 1
  fi
fi
if [ "${QUIC_FIRST:-}" = yes ]; then
  ms=$(sed -n 's/^RESULT quic A->B .* ok .*handshake_ms=\([0-9]*\).*/\1/p' /logs/A.log)
  if [ -z "$ms" ] || [ "$ms" -ge "${QUIC_FIRST_MS:-3000}" ]; then
    echo "FAIL (first QUIC connection took ${ms:-unknown} ms)"
    exit 1
  fi
  echo "PASS"
  exit 0
fi
ab=$(grep -h 'RESULT A->B' /logs/A.log | sed 's/.*=//')
ba=$(grep -h 'RESULT B->A' /logs/B.log | sed 's/.*=//')
if [ "$EXPECT" = never ]; then
  [ "$ab" = never ] && [ "$ba" = never ] && { echo "PASS"; exit 0; }
else
  [ "$ab" != never ] && [ "$ba" != never ] && { echo "PASS"; exit 0; }
fi
echo "FAIL (A->B $ab, B->A $ba)"
exit 1
