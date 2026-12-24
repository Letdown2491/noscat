#!/bin/sh
# names.sh: who learns the names of services (0.12.0). A offers one to a new
# device, one to an old one (0.11.0, which learns of services from adverts
# alone, so every member sees it) and one to nobody. Restarts on either side
# change nothing, and once the old device updates only it sees its name.
set -eu
HOMES="1 2 3" PLACES="a:1:2 b:2:2 c:3:2"
. "$(dirname "$0")/homes.sh"
OLD=${OLD11:-/old11-target/release/noscat}
OLD_DEVICES=" b "
for d in v a b c; do up "$d"; done; sleep 4
cli v mesh create home > /dev/null || fail create
for d in a b c; do add v "$d"; done
ok 60 "four devices" everyone v a b c
ok 120 "all linked" linked v a b c

listed() { cli "$1" expose list > "/tmp/list-$1" 2>&1; }
names() { listed "$1" && sed -n '/in the mesh/,$p' "/tmp/list-$1" | grep -q ": $2 "; }
nameless() { for _a in $2; do listed "$_a" && ! grep -q ": $1 " "/tmp/list-$_a" || return 1; done; }
waits() { listed a && grep "^#  *$1 " /tmp/list-a | grep -q "until these update"; }
right() { names c for-new && names b for-old && nameless for-new "v b" && nameless for-none "v b c"; }

cli a expose add for-new 8101 --allow "$(npub c)" > /dev/null || fail "expose for-new"
cli a expose add for-old 8102 --allow "$(npub b)" > /dev/null || fail "expose for-old"
cli a expose add for-none 8103 --nobody > /dev/null || fail "expose for-none"
ok 60 "each sees its own" right
ok 60 "the old one's is for all to see" names v for-old
waits for-old || fail "a does not say who it waits for"
! waits for-new || fail "a waits for a new device"
# Long enough for whatever would leak to arrive.
sleep 5; right || fail "a name got out"

down c; up c
ok 90 "c restarted: the same" right
down a; up a
ok 90 "a restarted: the same" right
sleep 5; right || fail "a name got out after a restart"

cli a expose rule for-new nobody > /dev/null || fail rule
ok 30 "taken back while connected" nameless for-new "v b c"
cli a expose allow for-new "$(npub c)" > /dev/null || fail allow
ok 30 "given again" names c for-new

down b; OLD_DEVICES=" "; up b
ok 120 "b updated: only b sees its name" nameless for-old "v c"
ok 60 "and it does" names b for-old
! waits for-old || fail "a still waits"
finish
