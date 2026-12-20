#!/bin/sh
# ten.sh: ten devices in five homes and no relay but their own. Each is
# added by another one. Then: everyone restarts; nothing happens (the idle
# traffic must stay low); V, the only one the internet reaches, is off; one
# home is cut off while both sides change the mesh; four devices change it
# at the same moment. No name lookup and no TCP may happen at all.
# env: IDLE_MAX_BPS (bytes a second a device may use while idle, on average:
#      one in the middle also carries what others send each other, so a single
#      device may use twice that)
set -eu
HOMES="1 2 3 4 5" PLACES="a:1:2 d:1:3 e:1:4 b:2:2 f:2:3 c:3:2 g:3:3 h:4:2 i:5:2"
. "$(dirname "$0")/homes.sh"
for d in $DEVICES; do up "$d"; done; sleep 4
cli v mesh create home > /dev/null || fail create
add v a; add a b; add b c; add v d; add a e; add b f; add c g; add v h; add h i
# shellcheck disable=SC2086
ok 90 "all ten list all ten" everyone $DEVICES
# shellcheck disable=SC2086
down $DEVICES; sleep 2; for d in $DEVICES; do up "$d"; done
# shellcheck disable=SC2086
ok 180 "restarted, every device linked to the other nine" linked $DEVICES
for p in "a b" "c i" "h d" "g v" "f e" "i a"; do set -- $p; ok 40 "message $1 to $2" chat "$1" "$2"; done

sleep 90
for d in $DEVICES; do eval "j_$d=$(($(bytes "$d" all_in) + $(bytes "$d" all_out)))"; done
sleep 120
for d in $DEVICES; do
  eval "j=\$j_$d"; bps=$((($(bytes "$d" all_in) + $(bytes "$d" all_out) - j) / 120))
  echo "idle $d: $bps bytes a second, $(awk '/VmRSS/{print $2}' "/proc/$(pid_of "$d")/status") kB of memory, $(du -sk "/tmp/dev-$d/relay" | cut -f1) kB of relay"
  [ $bps -le $((2 * ${IDLE_MAX_BPS:-5000})) ] || fail "$d is not idle"
  total=$((${total:-0} + bps))
done
echo "idle, on average: $((total / 10)) bytes a second"
[ $((total / 10)) -le "${IDLE_MAX_BPS:-5000}" ] || fail "the devices are not idle"

down v; sleep 45
for p in "a b" "c i" "h d" "g f" "i a"; do set -- $p; ok 60 "message $1 to $2 with V off" chat "$1" "$2"; done
cli c mesh remove "$(npub i)" > /dev/null 2>&1 || fail "c removes i"
ok 90 "all see i gone, V still off" gone i a b c d e f g h
ok 60 "i knows" eval 'cli i mesh members 2>&1 | grep -q "not in a mesh"'
up v; ok 120 "V, back, sees i gone" gone i v

ns r2 ip link set eth0 down; sleep 40
cli b mesh remove "$(npub h)" > /dev/null 2>&1 || fail "b, cut off, removes h"
ok 60 "f sees h gone" gone h f
n=0; for x in a c g; do n=$((n + 1)); cli $x mesh stun add "192.0.2.$n:3478" > /dev/null 2>&1 || fail "$x changes the mesh"; sleep 2; done
ns r2 ip link set eth0 up; ns r2 ip route replace default via 37.120.2.254
stun() { cli "$1" mesh stun 2>&1 | grep -o '[0-9.]*:3478' | sort | tr '\n' ' '; }
same() { for _o in b c d e f g v; do [ "$(stun a)" = "$(stun $_o)" ] || return 1; done; }
agree() { same && [ "$(stun a | wc -w)" = 3 ] && gone h a b c d e f g v; }
ok 600 "everyone agrees: h out, all three changes kept" agree
n=0; for x in a b c g; do n=$((n + 1)); cli $x mesh stun add "198.51.100.$n:3478" > "/logs/same-$x.log" 2>&1 & done; sleep 8
ok 600 "four changes at one moment, one result" same
for p in "a b" "c d" "e v" "f g"; do set -- $p; ok 60 "message $1 to $2" chat "$1" "$2"; done
for d in $DEVICES; do
  [ "$(packets "$d" n_dns)" = 0 ] && [ "$(packets "$d" n_tcp)" = 0 ] || fail "$d asked a name server or used TCP"
done
echo "ok: no DNS, no TCP"
finish
