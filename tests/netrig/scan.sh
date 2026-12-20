#!/bin/sh
# scan.sh: B scans the code on A's screen from another network. Only V, not
# A, is within B's reach; the request must still come up at A, and only there.
set -eu
HOMES="1 2" PLACES="a:1:2 b:2:2"
. "$(dirname "$0")/homes.sh"
up v; up a; sleep 4
cli v mesh create home > /dev/null || fail create
add v a
ok 60 "v and a linked" linked v a
code=$(cli a mesh qr 2>/dev/null | grep -o 'noscat:npub[^ ]*' | tail -1)
cli b mesh join "$code" --timeout 180 > /logs/b-join.log 2>&1 &
asked() { grep -q "$(npub b).* asks to join" "/logs/$1.log"; }
ok 60 "the request comes up at a" asked a
shown=$(sed -n 's/.*shows this code: //p' /logs/b-join.log)
cli a mesh requests < /dev/null 2>&1 | grep -q "$(npub b).*$shown" || fail "a shows another code than b ($shown)"
! asked v || fail "v asks its user too"
cli a mesh invite "$(npub b)" > /dev/null 2>&1 || fail "a lets b in"
ok 60 "b is in" everyone v a b
finish
