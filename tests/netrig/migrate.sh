#!/bin/sh
# migrate.sh: a mesh of the previous release on a relay, updated one device
# at a time. While one is old, everything goes on over the relay. Once all
# are new the mesh switches by itself, also for a device that was off then,
# and the relay is no longer needed. An old device cannot be added after.
set -eu
HOMES="1 2 3" PLACES="a:1:2 d:1:3 b:2:2 c:3:2"
. "$(dirname "$0")/homes.sh"
OLD_DEVICES=" $DEVICES "
WITH_RELAY=ws://37.120.9.20:7777
cable relay wan 37.120.9.20 37.120.9.254
ns relay env RELAY_ADDR=37.120.9.20:7777 "$RELAY" > /logs/relay.log 2>&1 & RELAY_PID=$!
sleep 1
for d in v a b c; do up "$d"; done; sleep 5
cli v mesh create home > /dev/null || fail create
add v a; add v b; add a c
ok 60 "four old devices list each other" everyone v a b c
update() { [ "$1" = off ] || down "$2"; OLD_DEVICES=$(echo "$OLD_DEVICES" | sed "s/ $2 / /"); up "$2"; }
for x in a v b; do
  update on $x
  ok 120 "$x updated, linked to the others" linked v a b c
done
for p in "a c" "c a" "v c" "b a"; do set -- $p; ok 60 "message $1 to $2, versions mixed" chat "$1" "$2"; done
cli a mesh stun add 192.0.2.1:3478 > /dev/null || fail "a new device changes the mesh"
ok 60 "the old device sees it" eval 'cli c mesh stun 2>&1 | grep -q 192.0.2.1'
cli c mesh stun add 192.0.2.2:3478 > /dev/null || fail "the old device changes the mesh"
ok 60 "the new ones see it" eval 'cli a mesh stun 2>&1 | grep -q 192.0.2.2 && cli b mesh stun 2>&1 | grep -q 192.0.2.2'
sleep 30; built_in a && fail "switched while c is old"
echo "ok: still on the relay while one device is old"
# The last one updates, says so, and b is off when the mesh switches.
down b
update on c
ok 240 "switched by itself" built_in v a c
kill $RELAY_PID
up b
ok 120 "b, off at the time, follows without the relay" built_in b
ok 120 "everyone linked" linked v a b c
for p in "a b" "b c" "c v" "v a"; do set -- $p; ok 60 "message $1 to $2 without the relay" chat "$1" "$2"; done
up d; sleep 3
_c=$(cli a mesh qr 2>/dev/null | grep -o 'noscat:npub[^ ]*' | tail -1)
cli d mesh join "$_c" --timeout 30 > /logs/d-join.log 2>&1 && fail "an old device joined"
echo "ok: an old device does not get in"
down d; update off d; sleep 3
add a d
ok 60 "updated, it does" everyone v a b c d
finish
