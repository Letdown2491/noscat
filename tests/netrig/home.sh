#!/bin/sh
# home.sh: A leaves home (where D is) for another network and comes back,
# twice. Away, it still reaches D; home again, the two use the home network
# within seconds (shared mDNS windows are a minute apart).
set -eu
HOMES="1 2" PLACES="a:1:2 d:1:3 b:2:2"
. "$(dirname "$0")/homes.sh"
for d in $DEVICES; do up "$d"; done; sleep 4
cli v mesh create home > /dev/null || fail create
add v a; add v d; add v b
local_() { _b=$(packets d n_lan); sleep 5; [ $(($(packets d n_lan) - _b)) -ge 4 ]; }
ok 90 "a and d use their home network" local_
for n in 1 2; do
  unplug a; sleep 1; cable a home2 10.2.0.9 10.2.0.1
  ok 60 "message a to d from away" chat a d; sleep 25
  unplug a; cable a home1 10.1.0.2 10.1.0.1
  ok 25 "home again, on the home network" local_
  ok 20 "message a to d at home" chat a d
done
finish
