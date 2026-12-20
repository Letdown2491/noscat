#!/bin/sh
# soak.sh: five devices in use for SOAK_MIN minutes (default 180): messages,
# mesh changes and a member that restarts. Prints each one's memory and
# files every 5 minutes; after the first 30 memory may grow by a quarter.
set -eu
HOMES="1 2" PLACES="a:1:2 b:1:3 c:2:2 d:2:3"
. "$(dirname "$0")/homes.sh"
MIN=${SOAK_MIN:-180}
for d in $DEVICES; do up "$d"; done; sleep 4
cli v mesh create home > /dev/null || fail create
for d in a b c d; do add v "$d"; done
ok 90 "all linked" linked $DEVICES
rss() { awk '/VmRSS/{print $2}' "/proc/$(pid_of "$1")/status"; }
end=$(($(date +%s) + MIN * 60)); n=0; base=
while [ "$(date +%s)" -lt $end ]; do
  n=$((n + 1))
  for p in "a c" "c a" "b v" "v b"; do set -- $p; cli "$1" chat "$(npub "$2")" "round $n" > /dev/null 2>&1 || echo "a message from $1 to $2 failed $(at)"; done
  [ $((n % 2)) = 0 ] || cli a mesh stun add "192.0.2.$((n % 200 + 1)):3478" > /dev/null 2>&1 || echo "a change failed $(at)"
  [ $((n % 2)) = 1 ] || cli c mesh stun remove "192.0.2.$(((n - 1) % 200 + 1)):3478" > /dev/null 2>&1 || echo "a change back failed $(at)"
  [ $((n % 10)) != 0 ] || { down d; sleep 20; up d; }
  if [ $((n % 5)) = 0 ]; then
    line="$(at)"; now=
    for d in v a b c; do r=$(rss "$d"); now="$now $r"; line="$line $d=${r}kB/$(du -sk "/tmp/dev-$d" | cut -f1)kB"; done
    echo "$line"
    [ $n -lt 30 ] || [ -n "$base" ] || base=$now
  fi
  sleep 50
done
set -- $now
for b in $base; do [ "$1" -le $((b * 5 / 4)) ] || fail "memory grew from $b to $1 kB"; shift; done
ok 120 "all linked at the end" linked $DEVICES
finish
