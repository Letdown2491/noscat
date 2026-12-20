# Sourced by ten.sh, home.sh, migrate.sh, scan.sh, mixed.sh and soak.sh: devices in homes behind NAT
# routers (with a firewall that drops what nobody asked for), and V, which
# the internet reaches.
#
# in: HOMES (numbers), PLACES ("<device>:<home>:<host>", each in 10.<home>.0.0/24)
# env: NOSCAT, OLD (the previous release), RELAY (the test relay), RUST_LOG,
#      DUMP (a,b: their logs after a failure), SOFT=1 (go on after a failure)
NOSCAT=${NOSCAT:-/target/release/noscat}
OLD=${OLD:-/old-target/release/noscat}
RELAY=${RELAY:-/target/release/netrig-relay}
OLD_DEVICES=" "   # the devices running OLD now
WITH_RELAY=       # set: every device is started with this relay
T0=$(date +%s)
FAILED=0

ns() { _ns=$1; shift; nsenter --net=/run/netns/"$_ns" "$@"; }
at() { echo "t=$(($(date +%s) - T0))s"; }

# cable <device> <network namespace> <address> <gateway> [interface]
cable() {
  _if=${5:-eth0}
  [ -e "/run/netns/$1" ] || { ip netns add "$1"; ns "$1" ip link set lo up; }
  ip link add "t-$1-$_if" type veth peer name "$_if" netns "$1"
  ip link set "t-$1-$_if" netns "$2"
  ns "$2" ip link set "t-$1-$_if" master br0 up
  ns "$1" ip addr add "$3/24" dev "$_if"
  ns "$1" ip link set "$_if" up
  [ -z "$4" ] || ns "$1" ip route add default via "$4"
}
unplug() { ns "$1" ip link del eth0; }

bridge() { ip netns add "$1"; ns "$1" ip link set lo up; ns "$1" ip link add br0 type bridge; ns "$1" ip link set br0 up; }
bridge wan
ns wan sysctl -qw net.ipv4.ip_forward=1
for q in $HOMES 9; do ns wan ip addr add "37.120.$q.254/24" dev br0; done
cable v wan 37.120.9.10 37.120.9.254
for q in $HOMES; do
  bridge "home$q"
  cable "r$q" wan "37.120.$q.1" "37.120.$q.254"
  cable "r$q" "home$q" "10.$q.0.1" "" lan0
  ns "r$q" sysctl -qw net.ipv4.ip_forward=1
  ns "r$q" nft -f - <<X
table ip nat {
  chain post {
    type nat hook postrouting priority 100
    oifname eth0 masquerade
  }
}
table ip fw {
  chain f {
    type filter hook forward priority 0; policy drop
    ct state established,related accept
    iifname lan0 accept
  }
}
X
  ns "r$q" tc qdisc add dev eth0 root netem delay 10ms
done
DEVICES=v
for p in $PLACES; do
  IFS=: read -r x q l <<X
$p
X
  cable "$x" "home$q" "10.$q.0.$l" "10.$q.0.1"
  DEVICES="$DEVICES $x"
done
for d in $DEVICES; do
  ns "$d" nft -f - <<'X'
table inet count {
  counter n_dns { packets 0 bytes 0 }
  counter n_tcp { packets 0 bytes 0 }
  counter n_lan { packets 0 bytes 0 }
  counter all_in { packets 0 bytes 0 }
  counter all_out { packets 0 bytes 0 }
  chain out {
    type filter hook output priority 0
    oifname eth0 udp dport 53 counter name n_dns
    oifname eth0 meta l4proto tcp counter name n_tcp
    oifname eth0 counter name all_out
  }
  chain in {
    type filter hook input priority 0
    iifname eth0 ip saddr 10.0.0.0/8 udp dport != 5353 counter name n_lan
    iifname eth0 counter name all_in
  }
}
X
done
packets() { ns "$1" nft list counter inet count "$2" | awk '/packets/{print $2}'; }
bytes() { ns "$1" nft list counter inet count "$2" | awk '/packets/{print $4}'; }
# Nothing here may need a name server: this one never answers.
echo 'nameserver 9.9.9.9' > /etc/resolv.conf

mkdir -p /logs
bin_of() { case "$OLD_DEVICES" in *" $1 "*) echo "$OLD" ;; *) echo "$NOSCAT" ;; esac; }
cli() {
  _c=$1; shift; _b=$(bin_of "$_c")
  # shellcheck disable=SC2086
  ns "$_c" setpriv --reuid 65534 --regid 65534 --clear-groups --inh-caps=-all \
    env HOME="/tmp/home-$_c" RUST_LOG="${RUST_LOG:-noscat_core::device=debug,noscat_relay=info,warn}" \
    "$_b" --dir "/tmp/dev-$_c" ${WITH_RELAY:+--relay "$WITH_RELAY"} "$@"
}
up() {
  _x=; [ "$1" = v ] && _x="--listen 0.0.0.0:41641 --reachable 37.120.9.10:41641"
  # shellcheck disable=SC2086
  cli "$1" --name "$1" $_x up >> "/logs/$1.log" 2>&1 &
}
pid_of() {
  for _q in $(pgrep -x noscat); do
    tr '\0' ' ' < "/proc/$_q/cmdline" 2>/dev/null | grep -q -- "--dir /tmp/dev-$1 .*up " && echo "$_q"
  done
  true
}
down() { for _d; do _q=$(pid_of "$_d"); kill "$_q"; while kill -0 "$_q" 2>/dev/null; do sleep 0.2; done; done; }
npub() { cat "/tmp/npub-$1"; }
fail() {
  echo "FAIL $(at): $*"; FAILED=1
  for _d in $(echo "${DUMP:-}" | tr , " "); do echo "--- $_d"; cli "$_d" mesh members 2>&1 | tail -12 | cut -c1-200; grep -v '[█▀▄]' "/logs/$_d.log" | tail -80 | cut -c1-260; done
  [ -n "${SOFT:-}" ] || finish
}
finish() {
  [ -d /keep ] && cp /logs/*.log /keep/
  [ $FAILED = 0 ] && echo "PASS $(at)"
  exit $FAILED
}
# ok <secs> <what> <command...>: retry every second.
ok() {
  _t=$1 _w=$2; shift 2; _s=$(date +%s)
  while ! "$@" > /dev/null 2>&1; do
    [ $(($(date +%s) - _s)) -lt "$_t" ] || { fail "$_w (after ${_t}s)"; return 0; }
    sleep 1
  done
  echo "ok: $_w ($(($(date +%s) - _s))s)"
}
members() { _o=$(cli "$1" mesh members 2>&1) || return 1; shift; echo "$_o" | grep -q "$# member(s)" || return 1; for _m; do echo "$_o" | grep -q "$(npub "$_m")" || return 1; done; }
everyone() { for _a; do members "$_a" "$@" || return 1; done; }
# shellcheck disable=SC2046
linked() { for _a; do [ "$(cli "$_a" mesh members 2>&1 | grep -c connected)" = $(($# - 1)) ] || return 1; done; }
gone() { _g=$1; shift; for _a; do ! cli "$_a" mesh members 2>&1 | grep -q "$(npub "$_g")" || return 1; done; }
chat() { _k="m$(date +%N)"; cli "$1" chat "$(npub "$2")" "$_k" > /dev/null 2>&1 && sleep 1 && grep -q "$_k" "/logs/$2.log"; }
# built_in <device...>: each says its mesh's devices are its relays.
built_in() { for _a; do cli "$_a" mesh relays 2>&1 | grep -q "built in" || return 1; done; }
# add <inviter> <joiner>: by pairing code, as from a screen.
add() {
  _c=$(cli "$1" mesh qr 2>/dev/null | grep -o 'noscat:npub[^ ]*' | tail -1)
  cli "$2" mesh join "$_c" --timeout 120 > "/logs/$2-join.log" 2>&1 & _j=$!
  sleep 1
  cli "$1" mesh invite "$(npub "$2")" > "/logs/$1-invite.log" 2>&1 || { tail -2 "/logs/$1-invite.log"; fail "$1 invites $2"; }
  wait $_j || { tail -5 "/logs/$2-join.log"; fail "$2 joins"; }
  echo "ok: $1 added $2 $(at)"
}
for d in $DEVICES; do
  mkdir -p "/tmp/dev-$d" "/tmp/home-$d"; chown 65534:65534 "/tmp/dev-$d" "/tmp/home-$d"
  cli "$d" id 2>/dev/null | tail -1 > "/tmp/npub-$d"
done
