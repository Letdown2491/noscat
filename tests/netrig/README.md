# netrig

A fake internet in network namespaces, for testing how Noscat devices find
and reach each other through NATs. Rootless: everything runs inside a
`--privileged` rootless podman container, whose privileges stay inside its
own user namespace.

```
tests/netrig/run.sh          # every scenario, non-zero exit on any miss
tests/netrig/run.sh cone symmetric yes connect
DUMP=A RUST_LOG=info tests/netrig/run.sh cone cone yes connect
QUIC_WAIT_DIRECT=yes tests/netrig/run.sh cone cone yes connect 75 3 16
QUIC_FIRST=yes tests/netrig/run.sh symmetric symmetric yes connect 75 0 1
TERM_TEST=yes tests/netrig/run.sh symmetric symmetric yes connect 60 3
KEEP_LOGS=/some/dir tests/netrig/run.sh cone cone yes connect   # every log, whole
FLAT=yes tests/netrig/run.sh cone cone yes connect              # no hop between the NATs
PUB_DELAY_MS=40 tests/netrig/run.sh cone cone yes connect       # slow relayed signaling
PUB_DELAY_MS=300 B_CLOCK=+1.1 tests/netrig/run.sh cone cone yes connect  # and B's clock 1.1 s ahead
```

`KEEP_LOGS` copies each node's full log, the STUN server's and both
routers' UDP conntrack tables (`r1.conntrack`, `r2.conntrack`) to a host
directory: what to read when a hole punch fails.

Topology, NAT modes and the scenario arguments are documented at the top of
`rig.sh`. The two NATs sit on different bridges joined by a core router,
so a packet from one NAT to the other crosses a hop, as on the internet;
`FLAT=yes` puts them on one bridge instead. `PUB_DELAY_MS` delays the
reachable member's link, so signaling relayed through it is slower than
the direct path, as through a distant VPS. The nodes share the host's
clock; `A_CLOCK` and `B_CLOCK` (signed seconds, such as `+1.1`) shift one
node's wall clock through libfaketime and leave its timers alone, since
real devices' clocks differ and hole punches are timed by them. A shifted
node's log timestamps are shifted too. Each device runs `node/` as `nobody` with every capability
dropped: a thin driver around noscat-core's `Dataplane` and `Streams`, so
the rig tests the code that ships (it is a standalone crate, not part of
the published workspace). Devices swap signed adverts through a shared
directory, standing in for delivery inside the Marmot group (ADR 0006), and
probe each other with `Streams::probe`. A can also send a QUIC stream to B
and the scenario then requires a sha256-verified transfer.

Current scenarios and what they must show (results recorded in
`docs/plan-0.5.0.md`, Phase 1):

| A | B | reachable member | A<->B |
|---|---|---|---|
| cone | cone | no | never connects |
| cone | cone | yes | connects (punched direct) |
| cone | symmetric | yes | connects (relayed via member) |
| symmetric | symmetric | yes | connects (relayed via member) |
| symmetric | symmetric | yes, 3% loss | 16 MiB over QUIC, relayed |
| cone | cone | yes, 3% loss | 16 MiB over QUIC, after the punch |
| symmetric | symmetric | yes, no pings between A and B first | 1 MiB over QUIC, relayed, connected in under 3 s |
| symmetric | symmetric | yes, 3% loss | a terminal, relayed: 200 keystroke echoes (95th percentile under 1 s), a 4 MiB burst intact, exit status 0 |

The terminal scenario's B is an echo host speaking Noscat's terminal
protocol (`TERM_HOST`), since rig devices run as `nobody` with no shell;
the real PTY host, and who may open one, are tested in noscat-client.

The client and CLI now run on these same modules; the rig still drives
`node/` for the NAT scenarios, which gives it direct control over adverts
and probes.

## Islands (splits and healing)

`run.sh island linear|fork|services|idle` (`island.sh`) run the real
`noscat up` in each namespace, with in-memory relays (`node`'s
`netrig-relay` binary) on the same bridge, and split the mesh with
nftables (TCP to a cut-off address gets a reset, everything else is
dropped):

| scenario | split | must show |
|---|---|---|
| linear | C and D cut off from the only relay and from A, B | C cannot remove anyone ("no relay reachable"), C still reaches D, A adds E and removes D; on heal C lists A, B, C, E and D knows it is out |
| fork | A, B reach only relay 1; C, D only relay 2 | A commits 8 times, C 6 times; on heal A's deeper branch wins, and C and D, which would have to roll back 6 commits (one past the 5 a member can rewind), end on it with all four members by readmission (ADR 0009) |
| services | none (A, B, C and O on one bridge; L on a private network only A reaches) | B gets A's named web service through its proxy (`site.a.localhost:7080`), A's quick expose by its port number (`8001.a.localhost:7080`), an upgraded connection echoing, a 404 page for an unknown name, a 403 for another site's Origin; after A's rename the new name works and the old one redirects. A offers L's page by its address: B sees it only once chosen (the others never do), without the address, and never reaches L itself. O runs the previous release (run.sh builds tag v0.9.0): B opens O's service by name (by its port underneath), and O reaches A's service by port under the same rule as everyone. A rule change ends a connection B holds open. B's shared name opens A's site, moves to C's when A is cut off, and stays with C once A is back |
| idle | none (A, B and C on one bridge) | for 180 s of nothing happening, each device sends and receives at most 6 packets and 1000 bytes a second (`IDLE_MAX_PPS`, `IDLE_MAX_BPS`), keeps its links, and refreshes none of them in the background. 0.8.0 measured 9.4 packets and 1.9 KB a second here, as on a phone; 0.9.0 about 3.9 and 0.5 KB |

(`svc.py` is the services scenario's HTTP server and client.)

## Names of services

`run.sh names` (`names.sh`) puts devices behind home routers, one of them running 0.11.0 (run.sh builds the tag), and offers one service to a new device, one to the old one and one to nobody. Each device must see only the names it may, except that the old device's service stays visible to all until that device updates. Restarting either side, taking a service back and giving it again must not change that.

The fork scenario takes about 8 minutes: C and D first have to notice
they fell behind (group events they cannot open, spanning 5 minutes).

Gotchas already paid for:
- FIPS ignores RFC 5737 documentation addresses, so the fake internet uses
  an ordinary global range.
- Use coturn for STUN; a hand-rolled responder that satisfied a Python
  client still timed out against FIPS.
- `ip netns exec` / `ip -n` remount `/sys`, which rootless podman refuses;
  use `nsenter --net=/run/netns/<name>`.
- nftables spells the symmetric-NAT flag `fully-random`.
- Linux masquerade (the rig's cone NAT, and most home routers) gives a
  host's outgoing packet a different port when a packet from that peer
  arrived first and was recorded as a new inbound flow. A hole punch only
  works if both sides send before either side's packets arrive; the
  conntrack dumps under `KEEP_LOGS` show the stale `[UNREPLIED]` entries
  and the shifted ports when it does not.
- FIPS fragments service datagrams only on a direct link. Through a relay
  the limit is the FIPS UDP MTU minus 110 bytes, so FIPS's default 1280
  (limit 1170) silently drops every 1200-byte QUIC packet. noscat-core
  runs FIPS at 1320; the relayed QUIC scenario guards it. The routing
  coordinates FIPS adds by default to some packets on relayed paths count
  too, so noscat-core turns them off (`coords_warmup_packets`). Pings
  before QUIC can hide that, so `QUIC_FIRST` has none between A and B.
- Loopback hides this, and loopback's 64 KB MTU also makes kernel TCP
  baselines meaningless. Measure in the rig, not on `lo`.
