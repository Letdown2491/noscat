#!/bin/sh
# mixed.sh: a mesh where the previous release and this one live side by side
# on a relay, and both change it at the same moment, over and over. Everyone
# must end up with the same members and the same STUN list each time, the
# mesh must stay on its relay, and when the last old device updates after
# all that, it switches. ROUNDS (12).
set -eu
HOMES="1 2 3" PLACES="a:1:2 b:2:2 c:3:2 d:1:3"
. "$(dirname "$0")/homes.sh"
OLD_DEVICES=" b c "
WITH_RELAY=ws://37.120.9.20:7777
cable relay wan 37.120.9.20 37.120.9.254
ns relay env RELAY_ADDR=37.120.9.20:7777 "$RELAY" > /logs/relay.log 2>&1 &
sleep 1
for d in v a b c; do up "$d"; done; sleep 5
# An old device made the mesh: that is who has one today.
cli "${MAKER:-b}" mesh create home > /dev/null || fail create
if [ "${MAKER:-b}" = b ]; then add b v; add b a; else add v b; add v a; fi
add v c
ok 60 "two old and two new devices list each other" everyone v a b c
ok 120 "all linked" linked v a b c

stun() { cli "$1" mesh stun 2>&1 | grep -o '192\.0\.2\.[0-9]*:[0-9]*' | sort -u; }
same() { _f=$(stun "$1"); for _a; do [ "$(stun "$_a")" = "$_f" ] || return 1; done; }

n=0 had=0
while [ $n -lt "${ROUNDS:-12}" ]; do
  n=$((n + 1))
  # Two, three or four of them at once, old and new in turn.
  case $((n % 4)) in 0) w="a b" ;; 1) w="v c" ;; 2) w="a b c" ;; 3) w="v a b c" ;; esac
  js=; i=0
  for x in $w; do
    i=$((i + 1))
    cli "$x" mesh stun add "192.0.2.$((n * 4 + i)):3478" > "/logs/$x-change.log" 2>&1 & js="$js $!"
  done
  # A change that lost may say so; what counts is that all agree.
  for j in $js; do wait "$j" || true; done
  ok "${WAIT:-900}" "round $n ($w at once): all agree" same v a b c
  [ "$(stun v | wc -l)" -gt "$had" ] || fail "round $n: no change got in"
  # The list holds 8.
  [ "$(stun v | wc -l)" -lt 5 ] || { cli a mesh stun remove $(stun a) > /dev/null 2>&1; ok 60 "emptied" same v a b c; }
  had=$(stun v | wc -l)
  everyone v a b c || fail "round $n: a member is missing"
done
built_in a && fail "switched while two devices are old"
for p in "a b" "b a" "v c" "c v"; do set -- $p; ok 60 "message $1 to $2" chat "$1" "$2"; done

# Adding and removing at the same moment, by an old and a new device.
up d; sleep 3
add a d
ok 60 "five devices" everyone v a b c d
cli b mesh remove "$(npub d)" > /dev/null 2>&1 & j=$!
cli a mesh stun add 192.0.2.250:3478 > /dev/null 2>&1 || true
wait $j || true
# A removal that lost is made again by hand, as its device says.
sleep 5; gone d b || { echo "the removal lost; again"; cli b mesh remove "$(npub d)" > /dev/null 2>&1; }
ok "${WAIT:-900}" "d is gone for all" gone d v a b c
ok "${WAIT:-900}" "and all agree" same v a b c
everyone v a b c || fail "someone else went with it"
add a d
ok 90 "d is back" everyone v a b c d

for x in b c; do down $x; OLD_DEVICES=$(echo "$OLD_DEVICES" | sed "s/ $x / /"); up $x; done
ok 300 "all new: switched by itself" built_in v a b c d
ok 60 "still the same members" everyone v a b c d
ok 60 "still the same list" same v a b c d
finish
