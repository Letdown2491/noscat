#!/bin/sh
# Splits and healing with the full device: every member runs `noscat up`
# (relays, the Marmot group, FIPS) in its own namespace on one bridge, and
# nftables cuts an island off, then lets it back. Runs as (namespaced) root
# inside a --privileged rootless container; run.sh is the entry point
# (`run.sh island linear`).
#
# Usage: island.sh linear | fork | services | idle
#   linear: one relay. C and D are cut off from it and from A and B: an
#           island with no relay. It keeps its data plane (C stays
#           connected to D). Meanwhile A adds E and removes D. On heal C
#           must list A, B, C and E, and D must know it is out.
#   fork:   two relays, both the mesh's. A and B reach only R1, C and D only
#           R2, so both islands can commit: A 8 times, C 6. On heal A's
#           deeper branch wins, and C and D would have to roll back 6
#           commits, past the 5 a member can rewind: they must end on A's
#           branch (A's STUN list, all four members) by readmission
#           (ADR 0009). That takes about 6 minutes: they first have to
#           notice they fell behind.
#   idle:   no split. A, B and C idle for IDLE_SECS (180): each must stay
#           under IDLE_MAX_PPS packets (6) and IDLE_MAX_BPS bytes (1000) a
#           second, keep its links, and refresh none of them.
#   services: no split. A offers a named web service and a quick expose;
#           B's browser side (svc.py, through B's proxy on 7080) must get
#           the service by name, the quick expose by its port, an upgraded
#           connection echoing, a 404 page for an unknown name, a 403 for
#           another site's Origin, and after A's rename the new name and a
#           redirect from the old one. Then a LAN service: L, a device on a
#           private network only A reaches, offered by A by its address;
#           B gets it by name once A chooses B, and never reaches L itself.
#           Then O, a device on 0.9.0 (OLD): B opens O's service by name
#           (falling back to its port), O reaches A's service by port under
#           its rule. A rule change ends a connection B holds open. Last,
#           C serves the same site as A: B's shared name opens A's, moves
#           to C when A is cut off, and stays with C once A is back.
#
# The split scenarios keep a mesh on relays outside it, as releases before
# 0.11 made them: D runs the previous release, so the mesh does not switch
# to its devices' own relays (migrate.sh and ten.sh cover those). The idle
# scenario is a mesh on its own relays.
#
# env: DUMP=<a|b|c|d|e> (print that device's log at the end), RUST_LOG
set -eu
MODE=${1:?usage: island.sh linear|fork|services}
NOSCAT=${NOSCAT:-/target/release/noscat}
# Built by run.sh: the previous release (linear, fork), and one that opens
# no services by name yet (services).
OLD=${OLD:-/old-target/release/noscat}
OLDER=${OLDER:-/older-target/release/noscat}
RELAY=${RELAY:-/target/release/netrig-relay}
ns() { n=$1; shift; nsenter --net=/run/netns/"$n" "$@"; }
# Helpers name their variables _x: sh has no locals, and the callers loop
# over $d.
asme() { _n=$1; shift; ns "$_n" setpriv --reuid 65534 --regid 65534 --clear-groups --inh-caps=-all env HOME="/tmp/home-$_n" RUST_LOG="${RUST_LOG:-noscat_core::device=info,warn}" "$@"; }

ip netns add wan
ns wan ip link add br0 type bridge
ns wan ip link set br0 up
link_wan() { # ns ip
  ip netns add "$1"
  ip link add "v-$1" type veth peer name eth0 netns "$1"
  ip link set "v-$1" netns wan
  ns wan ip link set "v-$1" master br0 up
  ns "$1" ip addr add "$2/24" dev eth0
  ns "$1" ip link set eth0 up
  ns "$1" ip link set lo up
}
ip_of() { case $1 in r1) echo 37.120.10.21 ;; r2) echo 37.120.10.22 ;; a) echo 37.120.10.31 ;; b) echo 37.120.10.32 ;;
  c) echo 37.120.10.33 ;; d) echo 37.120.10.34 ;; e) echo 37.120.10.35 ;; o) echo 37.120.10.36 ;; esac; }

mkdir -p /logs && rm -f /logs/*
RELAYS="r1"
[ "$MODE" = fork ] && RELAYS="r1 r2"
RELAY_ARGS=
for r in $RELAYS; do
  link_wan "$r" "$(ip_of "$r")"
  ns "$r" setpriv --reuid 65534 --regid 65534 --clear-groups --inh-caps=-all \
    env RELAY_ADDR="$(ip_of "$r"):7777" "$RELAY" > "/logs/$r.log" 2>&1 &
  RELAY_ARGS="$RELAY_ARGS --relay ws://$(ip_of "$r"):7777"
done
DEVICES="a b c d"
[ "$MODE" = linear ] && DEVICES="a b c d e"
[ "$MODE" = services ] && DEVICES="a b c o"
[ "$MODE" = idle ] && DEVICES="a b c"

cli() { _c=$1; shift; _bin=$NOSCAT; [ "$_c" = o ] && _bin=$OLDER; [ "$_c$MODE" = dlinear ] || [ "$_c$MODE" = dfork ] && _bin=$OLD; asme "$_c" "$_bin" --dir "/tmp/dev-$_c" $RELAY_ARGS "$@"; }
npub() { cat "/tmp/npub-$1"; }
for d in $DEVICES; do
  link_wan "$d" "$(ip_of "$d")"
  mkdir -p "/tmp/dev-$d" "/tmp/home-$d"
  chown 65534:65534 "/tmp/dev-$d" "/tmp/home-$d"
  cli "$d" id 2>/dev/null | tail -1 > "/tmp/npub-$d"
  cli "$d" --name "$d" --listen 0.0.0.0:41641 --reachable "$(ip_of "$d"):41641" --no-lan up > "/logs/$d.log" 2>&1 &
done

T0=$(date +%s)
dump() {
  for _l in ${DUMP:-}; do echo "--- $_l log"; grep -v "^[█▀ ]*$" "/logs/$_l.log" | cut -c1-240 | tail -80; done
}
fail() { echo "FAIL: $*"; dump; [ -d /keep ] && cp /logs/* /keep/ 2>/dev/null; exit 1; }
# until_ok <secs> <what> <command...>: retry every 2 s.
until_ok() {
  _t=$1; _what=$2; shift 2
  _end=$(($(date +%s) + _t))
  while ! "$@" > /dev/null 2>&1; do
    [ "$(date +%s)" -ge "$_end" ] && fail "$_what (after ${_t}s)"
    sleep 2
  done
  echo "ok: $_what (t=$(($(date +%s) - T0))s)"
}
# members_are <device> <member...>: exactly these members.
members_are() {
  _who=$1; shift
  _out=$(cli "$_who" mesh members 2>&1) || return 1
  echo "$_out" | grep -q "$# member(s)" || return 1
  for _m; do echo "$_out" | grep -q "$(npub "$_m")" || return 1; done
}
out_of_mesh() { cli "$1" mesh members 2>&1 | grep -q "not in a mesh"; }
connected_to() { cli "$1" mesh members 2>&1 | grep "$(npub "$2")" | grep -q connected; }
stun_of() { cli "$1" mesh stun 2>&1 | grep -o "[0-9.]*:3478" | sort; }
same_stun() { [ "$(stun_of "$1")" = "$(stun_of "$2")" ]; }

# isolate <device> <unreachable ip...>: the device drops all
# traffic with those addresses (a reset for TCP, so relay connections fail
# at once rather than hang).
isolate() {
  _i=$1; shift
  _set=$(echo "$*" | tr ' ' ',')
  ns "$_i" nft add table inet split
  ns "$_i" nft add chain inet split out '{ type filter hook output priority 0 ; }'
  ns "$_i" nft add chain inet split in '{ type filter hook input priority 0 ; }'
  ns "$_i" nft add rule inet split out ip daddr "{ $_set }" meta l4proto tcp reject with tcp reset
  ns "$_i" nft add rule inet split out ip daddr "{ $_set }" drop
  ns "$_i" nft add rule inet split in ip saddr "{ $_set }" drop
}
heal() { for _h in $DEVICES; do ns "$_h" nft delete table inet split 2> /dev/null || true; done; }

# join_via <device> <inviter>: a device accepts only the invitation of
# the member it waits for in `mesh join`, so that comes first.
join_via() { cli "$1" mesh join "$(cli "$2" mesh qr 2>/dev/null | grep -o 'noscat:npub[^ ]*' | tail -1)" --timeout 120 > "/logs/$1-join.log" 2>&1 & }
sleep 3
# shellcheck disable=SC2046
cli a mesh create home $([ "$MODE" = idle ] || echo --on-relays) > /dev/null
JOINERS=$(echo "$DEVICES" | sed 's/^a //; s/ e$//')
for d in $JOINERS; do join_via "$d" a; done
sleep 3
for d in $JOINERS; do cli a mesh invite "$(npub "$d")" > /dev/null || fail "invite $d"; done
if [ "$MODE" = services ]; then
  for d in a b c o; do until_ok 90 "$d lists four members" members_are "$d" a b c o; done
elif [ "$MODE" = idle ]; then
  for d in a b c; do until_ok 90 "$d lists three members" members_are "$d" a b c; done
else
  for d in a b c d; do until_ok 90 "$d lists four members" members_are "$d" a b c d; done
fi

case $MODE in
idle)
  # What each device sends and receives while nothing happens, against
  # limits: 0.8.0 measured 9.4 packets and 1.9 KB a second per device here
  # (and the same on a phone), 0.9.0 about 3.9 packets and 0.5 KB.
  until_ok 120 "a reaches b" connected_to a b
  until_ok 120 "a reaches c" connected_to a c
  until_ok 120 "b reaches c" connected_to b c
  secs=${IDLE_SECS:-180}
  sleep "${IDLE_WARMUP:-30}"
  for d in $DEVICES; do
    ns "$d" nft add table inet idle
    ns "$d" nft add chain inet idle out '{ type filter hook output priority 0 ; }'
    ns "$d" nft add chain inet idle in '{ type filter hook input priority 0 ; }'
    for dir in out in; do ns "$d" nft add rule inet idle "$dir" counter; done
    grep -c "traversal upgrade failed" "/logs/$d.log" > "/tmp/idle-upgrades-$d" || true
  done
  echo "=== idle for $secs s"
  sleep "$secs"
  for d in $DEVICES; do
    set -- $(ns "$d" nft list table inet idle | grep -o "packets [0-9]* bytes [0-9]*" | awk '{p+=$2; b+=$4} END {print p, b}')
    pps=$(($1 / secs)); bps=$(($2 / secs))
    echo "$d: $pps packets and $bps bytes a second, both ways"
    [ "$pps" -le "${IDLE_MAX_PPS:-6}" ] || fail "$d sends and receives $pps packets a second while idle"
    [ "$bps" -le "${IDLE_MAX_BPS:-1000}" ] || fail "$d sends and receives $bps bytes a second while idle"
    # FIPS refreshes a quiet link reached by NAT traversal in the
    # background; on an idle link that only means a heartbeat was missed.
    before=$(cat "/tmp/idle-upgrades-$d")
    after=$(grep -c "traversal upgrade failed" "/logs/$d.log" || true)
    [ "$after" = "$before" ] || fail "$d refreshed an idle link $((after - before)) time(s)"
  done
  connected_to a b && connected_to a c && connected_to b c || fail "a link dropped while idle"
  echo "ok: idle traffic within limits, links kept"
  ;;
services)
  echo "=== services: A offers site (named) and 8001 (quick); B opens them through its proxy"
  svc() { _s=$1; shift; asme "$_s" python3 /rig/svc.py "$@"; }
  svc a serve 8000 site > /logs/svc-site.log 2>&1 &
  svc a serve 8001 dev > /logs/svc-dev.log 2>&1 &
  sleep 1
  cli a expose add site 8000 > /dev/null || fail "expose add"
  cli a expose 8001 > /logs/a-expose.log 2>&1 &
  # svc_says <device> <expect prefix> <svc.py args...>
  svc_says() { _d=$1; _want=$2; shift 2; svc "$_d" "$@" 2>&1 | grep -q "^$_want"; }
  until_ok 60 "b opens site by name" svc_says b "200 site /x host=site.a.localhost:7080" get 7080 site.a.localhost:7080
  until_ok 60 "b opens the quick expose by its number" svc_says b "200 dev /x host=8001.a.localhost:7080" get 7080 8001.a.localhost:7080
  until_ok 30 "an upgraded connection echoes" svc_says b "ws ok" ws 7080 site.a.localhost:7080
  svc_says b "404" get 7080 nope.a.localhost:7080 || fail "an unknown name is not a 404 page"
  svc_says b "403" get 7080 site.a.localhost:7080 https://evil.example || fail "another site's request was not refused"
  svc_says b "403" get 7080 site.a.localhost:7080 http://other.a.localhost:7080 || fail "another service's request was not refused"
  svc_says b "200 site" get 7080 site.a.localhost:7080 http://site.a.localhost:7080 || fail "the service's own Origin was refused"
  svc_says b "421" get 7080 evil.example:7080 || fail "a rebound name got an answer"
  cli a name "Alpha Two" > /dev/null
  until_ok 60 "b opens site by a's new name" svc_says b "200 site" get 7080 site.alpha-two.localhost:7080
  svc_says b "308 location=http://site.alpha-two.localhost:7080/x" get 7080 site.a.localhost:7080 || fail "the old name does not redirect"
  cli b expose list 2>&1 | grep -q "http://site.alpha-two.localhost:7080" || fail "b's expose list lacks a's URL"
  echo "ok: expose list on b shows a's URL"

  echo "=== a LAN service: A offers L's page (192.168.50.10:8080) on a network only A reaches"
  ip netns add l
  ip link add v-l type veth peer name eth1 netns a
  ip link set v-l netns l
  ns a ip addr add 192.168.50.1/24 dev eth1
  ns a ip link set eth1 up
  ns l ip addr add 192.168.50.10/24 dev v-l
  ns l ip link set v-l up
  ns l ip link set lo up
  svc l serve 8080 printer 0.0.0.0 > /logs/svc-printer.log 2>&1 &
  sleep 1
  cli a expose add printer 192.168.50.10:8080 > /logs/a-lan.log 2>&1 || fail "expose add printer: $(cat /logs/a-lan.log)"
  grep -q "none yet" /logs/a-lan.log || fail "a new LAN service is not for nobody: $(cat /logs/a-lan.log)"
  lan_listed() { cli b expose list 2>&1 | grep -q "printer (on its network)"; }
  sleep 5
  for d in b c o; do cli $d expose list 2>&1 | grep -q printer && fail "$d sees the LAN service before it was chosen"; done
  svc_says b "404" get 7080 printer.alpha-two.localhost:7080 || fail "b opened the LAN service before it was chosen"
  echo "ok: nobody sees it until chosen"
  cli a expose allow printer "$(npub b)" > /dev/null || fail "expose allow printer"
  until_ok 60 "b sees the LAN service" lan_listed
  cli b expose list 2>&1 | grep -q "192.168.50" && fail "b's list shows the LAN address"
  for d in c o; do cli $d expose list 2>&1 | grep -q printer && fail "$d sees a service that is only for b"; done
  echo "ok: without its address, and only b does"
  until_ok 30 "b opens the LAN service by name" svc_says b "200 printer /x" get 7080 printer.alpha-two.localhost:7080
  ns b timeout 5 python3 -c "import socket; socket.create_connection(('192.168.50.10', 8080), 3)" 2> /dev/null && fail "b reaches L directly"
  echo "ok: b never reaches L itself"

  echo "=== a device on 0.9.0: O offers legacy on 8002 and forwards to A's site by port"
  "$OLDER" --version | grep -q " 0\.9\." || fail "O is not on 0.9: $("$OLDER" --version)"
  svc o serve 8002 legacy > /logs/svc-legacy.log 2>&1 &
  sleep 1
  cli o expose add legacy 8002 > /dev/null || fail "expose add on O"
  until_ok 60 "b opens O's service by name (by its port underneath)" svc_says b "200 legacy /x" get 7080 legacy.o.localhost:7080
  cli o forward "$(npub a)" --port 9100 --remote-port 8000 > /logs/o-forward.log 2>&1 &
  until_ok 30 "o reaches a's site by port" svc_says o "200 site /x" get 9100 site.alpha-two.localhost:7080
  cli a expose rule site chosen > /dev/null || fail "expose rule chosen"
  cli a expose allow site "$(npub b)" > /dev/null || fail "expose allow site"
  sleep 2
  svc_says o "200" get 9100 x && fail "o got past site's rule by port"
  svc_says b "200 site" get 7080 site.alpha-two.localhost:7080 || fail "b lost site when it was chosen"
  echo "ok: by port, an old device gets the same rule"
  cli a expose rule site everyone > /dev/null || fail "expose rule everyone"

  echo "=== a rule change ends a connection B holds open"
  svc b hold 7080 site.alpha-two.localhost:7080 > /logs/hold.log 2>&1 &
  until_ok 30 "b holds a connection to site" grep -q "^open" /logs/hold.log
  cli a expose rule site nobody > /dev/null || fail "expose rule nobody"
  until_ok 30 "the held connection ends" grep -q "^closed" /logs/hold.log
  cli a expose rule site everyone > /dev/null

  echo "=== backup hosts: B's shared name opens A's site, then C's when A is cut off"
  svc c serve 8000 backup > /logs/svc-backup.log 2>&1 &
  sleep 1
  cli c expose add site 8000 > /dev/null || fail "expose add on C"
  cli b shared add photos "site@$(npub a)" "site@$(npub c)" > /logs/b-shared.log 2>&1 || fail "shared add: $(cat /logs/b-shared.log)"
  until_ok 60 "b's shared name opens a's site" svc_says b "200 site /x host=photos.shared.localhost:7080" get 7080 photos.shared.localhost:7080
  # A is cut off from every member: cut off from B alone, it still answers
  # through C or O, and a name rightly stays with a host that answers.
  isolate a "$(ip_of b)" "$(ip_of c)" "$(ip_of o)"
  until_ok 90 "b's shared name moves to c" svc_says b "200 backup /x" get 7080 photos.shared.localhost:7080
  cli b shared list 2>&1 | grep -q "2. site on c (serving)" || fail "shared list does not show c serving: $(cli b shared list 2>&1)"
  heal
  until_ok 120 "b reaches a again" connected_to b a
  svc_says b "200 backup /x" get 7080 photos.shared.localhost:7080 || fail "the shared name left c once a was back"
  echo "ok: it stays with c"
  ;;
linear)
  echo "=== island with no relay: C, D cut off; A adds E and removes D; heal"
  for d in c d; do isolate "$d" "$(ip_of r1)" "$(ip_of a)" "$(ip_of b)" "$(ip_of e)"; done
  for d in a b e; do isolate "$d" "$(ip_of c)" "$(ip_of d)"; done
  sleep 5
  join_via e a
  sleep 3
  cli a mesh invite "$(npub e)" > /dev/null || fail "invite e during the split"
  cli a mesh remove "$(npub d)" > /dev/null || fail "remove d during the split"
  until_ok 60 "a lists a, b, c, e" members_are a a b c e
  until_ok 60 "e lists a, b, c, e" members_are e a b c e
  # The island: no membership change gets through, the data plane does.
  members_are c a b c d || fail "c's roster changed during the split"
  why=$(cli c mesh remove "$(npub b)" 2>&1) && fail "c removed b from an island"
  echo "$why" | grep -q "no relay reachable" || fail "c's removal failed without saying why: $why"
  echo "ok: c cannot change membership on the island"
  until_ok 60 "c still reaches d on the island" connected_to c d
  heal
  until_ok 180 "c converges on a, b, c, e" members_are c a b c e
  until_ok 180 "d learns it was removed" out_of_mesh d
  until_ok 120 "a reaches c again" connected_to a c
  ;;
fork)
  echo "=== two islands, each with a relay: A commits 8 times, C 6 times; heal"
  for d in a b; do isolate "$d" "$(ip_of r2)" "$(ip_of c)" "$(ip_of d)"; done
  for d in c d; do isolate "$d" "$(ip_of r1)" "$(ip_of a)" "$(ip_of b)"; done
  sleep 5
  for i in 1 2 3 4 5 6 7 8; do cli a mesh stun add "192.0.2.$i:3478" > /dev/null 2>&1 || fail "commit $i on A's island"; done
  for i in 1 2 3 4 5 6; do cli c mesh stun add "198.51.100.$i:3478" > /dev/null 2>&1 || fail "commit $i on C's island"; done
  until_ok 60 "b follows a's branch" same_stun a b
  until_ok 60 "d follows c's branch" same_stun c d
  same_stun a c && fail "the islands did not diverge"
  heal
  until_ok 1200 "c ends on a's branch" same_stun a c
  until_ok 300 "d ends on a's branch" same_stun a d
  for d in a b c d; do until_ok 120 "$d lists four members" members_are "$d" a b c d; done
  for d in c d; do
    grep -q "readmitted to the mesh" "/logs/$d.log" || fail "$d ended on a's branch without a readmission"
  done
  echo "ok: c and d were readmitted"
  ;;
*) fail "unknown mode $MODE" ;;
esac
[ -d /keep ] && cp /logs/* /keep/ 2>/dev/null
dump
echo PASS
