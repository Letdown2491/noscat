# NIP-draft: Noscat, a private device mesh on Marmot and FIPS

`draft` `optional`

Version: Noscat 0.10.0.

---

## Abstract

Noscat joins a person's devices (or a small trusted group's) into a
private mesh with no coordinator and no root privileges. Membership is a
Marmot group (MLS, RFC 9420) carried by Nostr relays. Data travels
device to device over FIPS, an end-to-end encrypted overlay keyed by
Nostr identities, with QUIC streams on top for file transfer, text, TCP
forwarding and terminals.

Relays carry only Marmot traffic: key packages, gift-wrapped Welcomes
and encrypted group messages. They never see who is in a mesh, device
names, addresses or data.

## Motivation

Mesh VPNs need an account, a coordination server and usually root. Nostr
already gives every device a keypair and gives everyone relays. Marmot
turns those into an end-to-end encrypted group whose membership every
member can verify; FIPS turns the same keys into direct, encrypted paths
between devices. Noscat is the profile that combines them, so that:

1. the member list is the access list: a device that is not in the group
   cannot reach any member, and removal cuts it off at once;
2. any member can manage the mesh, so losing one device loses nothing;
3. everything runs in userspace on Linux, macOS, Windows, the BSDs and
   Android.

## Conventions

- MUST, SHOULD and MAY are used as in RFC 2119.
- Integers on streams are big-endian.
- "Device" is one Nostr keypair. Every device has its own npub; a person
  with three devices has three npubs.
- "Marmot" is the Marmot protocol as specified in the `marmot` repository
  (`transports/nostr.md`, `app-components/`, `protocol-core/`). Noscat
  implements the subset this document names and stays compatible with
  MDK clients such as White Noise.

## Overview

```
                 relays: Marmot only
         30443 key packages, 1059 (444 Welcome), 445 group
              ┌──────────────────────────────┐
              │                              │
         ┌────▼─────┐                   ┌────▼─────┐
         │ device A │◄─── FIPS (UDP) ──►│ device B │
         └──────────┘   QUIC streams    └──────────┘
```

| Layer | What | Where |
|---|---|---|
| Identity | Nostr keypair per device | local |
| Membership | Marmot group with the Noscat mesh profile | relays (encrypted) |
| Presence and endpoints | advert, an app message inside the group | relays (encrypted) |
| Transport | FIPS sessions between members | direct UDP, or relayed by a member |
| Streams | QUIC over FIPS service datagrams | inside FIPS |
| Apps | file, text, forward, terminal | QUIC streams |

## Meshes

A mesh is a Marmot group. Everything Marmot requires of a group applies;
this section lists what Noscat adds or narrows.

### Components

A Noscat mesh requires (in the `app_components` GroupContext list):

| Id | Component | Noscat use |
|---|---|---|
| `0x8003` | `marmot.group.admin-policy.v1` | every member is listed |
| `0x8004` | `marmot.group.nostr-routing.v1` | relays and `h` routing ids |
| `0x8009` | `marmot.member.account-identity-proof.v2` | binds each leaf to its npub |
| `0x800c` | `marmot.group.lifecycle.v1` | active; Noscat never disbands |

and carries, without requiring it:

| Id | Component | State |
|---|---|---|
| `0xf3a0` | `noscat.mesh.v1` | `opaque name<V>` (UTF-8, at most 64 bytes) |
| `0xf3a1` | `noscat.private.v1` | empty; present means the mesh is private |
| `0xf3a2` | `noscat.stun.v1` | `opaque servers<V>`: a list of `opaque server<V>` |

`noscat.mesh.v1` marks the group as a Noscat mesh and names it. Because
it is not required, non-noscat Marmot clients can join; they simply
ignore it. A group without it is a plain Marmot group: Noscat devices
can join it and exchange messages, and still use the data plane with
its other Noscat members.

`noscat.private.v1` makes the mesh private. Its devices then use only
the relays in the routing component (`0x8004`), not their own or public
defaults; they log in to those relays with NIP-42 as their device key;
and they log in nowhere else (a login ties a device to its `#h`
subscriptions, which a third-party relay must not learn). A private mesh
is meant for a members-only relay such as
[noscat-relay](https://github.com/Letdown2491/noscat-relay). Any admin
adds the component (an AppDataUpdate with empty state) or removes it.
Devices that do not know it keep using their own relays too, as in a
shared mesh.

`noscat.stun.v1` lists the STUN servers the mesh's devices use to learn
their public address, typically the mesh's own relay. Each server is an
IP literal and a port in canonical form (`198.51.100.7:3478`,
`[2001:db8::1]:3478`): no hostnames, so a mesh's STUN never needs DNS.
The list holds 1 to 8 servers, sorted by bytes and unique; any admin
replaces it (AppDataUpdate) or removes it. A device uses it from its next
start. Without the component, a shared mesh's devices use public STUN
servers and a private mesh's devices use none: they advertise no NAT
address and connect through the reachable member, so no third party
learns their addresses.

A Noscat device's leaf and key package advertise support for `0x0001`
and `0x8001`, `0x8003`, `0x8004`, `0x8009`, `0x800b`, `0x800c`,
`0xf3a0`, `0xf3a1` and `0xf3a2`. `0x800b` (encrypted media v2) is listed because MDK clients
require it in every new group; Noscat never sends media and leaves the
policy unchanged. Per Marmot, the key package event's `app_components`
tag lists exactly the advertised ids from `0x8000` up.

The leaf's MLS capabilities list extension `0x0006` (AppDataDictionary)
and proposals `0x0008` (AppDataUpdate) and `0x000a` (SelfRemove), and
nothing from the RFC 9420 default ranges.

### Every member is an admin

Each commit that adds a device also adds it to the admin policy; each
removal takes it out. Any member can add or remove members. Leaving is
two steps: a member removes itself from the admin policy (another admin
must remain), then sends a SelfRemove proposal that any other member
commits. The last member of a mesh forgets it locally.

### Convergence

With many admins, two members can commit at the same epoch. Noscat uses
Marmot's branch order (depth with a witness boost, witness score,
privileged before ordinary, lower committer key, lower commit digest).
It applies a commit at once and keeps the parent state of the last 5
commits. When a competing commit for one of those epochs arrives and
wins, the device rolls back and applies it. A device whose own change
lost reports it so the change can be retried. After input settles,
Noscat and MDK agree on the winning branch.

Since 0.7.1 a device reads both sides of a race alike: its own commit is
privileged or ordinary by its proposals, as a received one is (a commit
of only SelfRemove proposals is ordinary), and the two competing
committers do not count as witnesses for their own branches (each has
spoken on its branch before it heard of the other). A commit that lost
is kept, and the order is evaluated again when a group message no
retained key opens arrives: it may be a witness for that branch.
Without these, two admins committing one member's leave at once could
each keep their own branch for good.

### Splits

A membership change happens only once a relay has accepted its commit:
a device publishes the commit first and drops the change if no relay
takes it. A group of members cut off from every relay (an island) keeps
its data plane among themselves, but cannot add or remove anyone (Noscat
fails such a change at once, with an error saying no relay is
reachable). When a route to a relay comes back, its devices catch up on
what they missed, in order. Catching up uses NIP-77 set reconciliation
(negentropy) over the group's `#h` filter with a relay that supports it,
then fetches the missing events by id, so a burst of events in one second
is never skipped; with a relay that does not, or refuses (`NEG-ERR`), it
pages back by time. Relays serving a Noscat mesh SHOULD support NIP-77.
Two consequences:

- A removal made elsewhere during a split takes effect for an island's
  devices only once they catch up. Until then they still treat the
  removed member as a member, and data between them keeps flowing.
- Two islands that each reach a different one of the mesh's relays can
  both commit. When they meet, the branch order above picks one side
  (usually the one that made more commits), and the other rolls its own
  commits back, if it made at most 5 since the split. Past that, the
  losing side's devices cannot rewind: the winning branch's messages stay
  unreadable to them, and they rejoin by readmission (below), which the
  winning branch's members answer. Changes made on the losing side are
  lost and have to be made again.

### Joining

The joining device publishes a key package (kind 30443) and its inbox
relays (kind 10050) and relay list (10002), then waits. An existing
member fetches the key package, commits the Add, publishes the commit
(kind 445) and sends the Welcome (kind 444) in a NIP-59 gift wrap
(kind 1059) to the new device's inbox relays.

A device that joins because its user scanned another device's QR code
MUST accept a Welcome only from that device (the gift wrap's rumor
author). The QR is the trust anchor; without it anyone could invite a
device into their own mesh.

While waiting, the joining device SHOULD send that device a join request
so its user can approve with one action instead of typing an npub: a
NIP-59 gift wrap (kind 1059) to the scanned device's inbox relays, whose
rumor is

| Field | Value |
|---|---|
| kind | `21196` |
| content | the joining device's name (UTF-8, at most 64 characters), or empty |
| tags | none |

A member that receives one from a non-member, with a rumor no older than
15 minutes, MAY show it to its user. A join request grants nothing: the
device is added only if a member then commits an Add for its key
package. Receivers MUST NOT prompt for requests from current members and
SHOULD show at most one prompt per device per 15 minutes, until they
answer it. A request from a current member that has not been heard from
since its Add means its Welcome went missing: the member that committed
the Add SHOULD resend the Welcome at once (below).

A joining device SHOULD repeat its request while it waits (Noscat every
15 seconds): a single gift wrap can be lost while relay connections come
up.

### Readmission

A member can be in the roster without usable group state: it lost its
state (reinstalled with the same key), never opened its Welcome, or fell
behind for good (it missed commits no relay keeps any more, or its branch
lost a race by more than the 5 commits a member can rewind). Such a member
asks for readmission with a join request. A member that still holds
group state adds two tags naming its branch:

| Tag | Value |
|---|---|
| `["epoch", "<n>"]` | its current MLS epoch, decimal |
| `["branch", "<32 hex>"]` | the first 16 bytes of SHA-256(`"noscat/branch"` \|\| its epoch authenticator) |

It sends the request to every member it knows, after publishing a fresh
key package. Noscat asks on its own once group events it cannot open keep
arriving (at least 3 newer than its current epoch, spanning at least 5
minutes, the newest under 10 minutes old) while at least one member it
knows has gone quiet (no advert from it opened in 5 minutes, or none
since the device started), and again every 10 minutes while that lasts.
The second condition tells a device that is behind (it cannot open the
adverts of the members that moved on) from garbage posted under the
routing id, which anyone reading a public relay can do, while every
member is still heard. A member without group state sends the plain request of
a joining device, to the device it scanned.

A member that receives a join request from a current member answers only
if it is ahead of the requester: the request has no branch tags, or the
receiver's epoch is higher, or the epochs are equal and the receiver's
branch fingerprint is higher (compared as bytes). So members on the
requester's branch ignore a device that is not behind, and past the
rewind horizon the longer branch readmits the devices of the shorter one,
never the other way round. A member that answers fetches the requester's
newest key package:

- If an Add this member applied already consumed it, the requester is
  waiting for a Welcome made for it: the member resends it if it owes it
  (see above), and does nothing else.
- Otherwise it commits a readmission: one commit with a Remove of the
  requester's leaf and an Add of the fresh package, then sends the
  Welcome as for any Add. The requester stays an admin.

Members answer in turns to avoid racing commits: each orders the other
members by SHA-256(member pubkey \|\| requester pubkey) and waits 10
seconds per place before it starts (Noscat adds up to 2 seconds of
jitter); by then the readmission of a member before it has consumed the
package. Two readmissions that do race converge like any two commits.

A requester that holds group state accepts a Welcome, while in the mesh,
for one of its key packages into the same MLS group (the group id is known
only to members), from an admin of the resulting group, and replaces its
group state with the new one. Devices before 0.8.0 ignore the branch tags
and answer a member's request only by resending a Welcome they owe.

A device keeps at most its two newest key packages. While it is in no
mesh it SHOULD publish the same package again (in a newer event) rather
than a new one, until fewer than 8 days of its lifetime remain: an
inviter may have used it while the device was stopped and keep resending
that Welcome for up to 7 days, and a device that minted a package at
every start would soon push that one out. After a successful
join it MUST delete the private keys of its key packages (it accepts no
further Welcome while in a mesh), and SHOULD ask its relays to delete
the published package: a NIP-09 kind 5 event, signed by the device, with
an `a` tag `30443:<pubkey hex>:<slot>` and a `k` tag `30443`.

A member MUST NOT add a key package that an Add it has applied already
consumed (compare the KeyPackageRef): the device behind it, removed
since or not, can no longer open a Welcome built on it.

The member that commits an Add keeps resending the Welcome until the new
member has sent anything in the group (an advert, a commit) or the
deadline passes: 7 days after the commit, or the key package's
`not_after` if sooner. A relay accepting the gift wrap is not proof of
delivery (some relays accept gift wraps they never serve back), so
Noscat resends after 30 seconds, doubling to an hour, while no relay has
accepted it, and after an hour, doubling to a day, once one has. Each
resend is a fresh gift wrap: NIP-59 backdates a wrap's `created_at` by
up to two days, and joiners look back three, so an old wrap would fall
out of view.

## Adverts

Every member sends an advert inside the group when it joins, on every
membership change, and at least every 2 minutes. An advert is a Marmot
application message whose inner event is:

| Field | Value |
|---|---|
| kind | `21195` |
| content | the device's FIPS overlay advert (a signed kind 37195 event, JSON), or empty while it has none |
| tags | `["name", "<device name>"]`, optional; `["reachable", "1"]` when the device is reachable from the internet (a fixed public UDP endpoint), so members can tell whether the mesh has one; `["control", "1"]` when the device offers control protocols (a terminal); it says nothing about who may use them; `["hello", "1"]` on the first advert a device publishes after it starts; `["open", "1"]` when the device accepts Open (tag 5), services by name (since Noscat 0.10.0); `["service", "<name>", "<port>", "<kind>"]` for each service it offers (see below); `["lan-service", "<name>", "<kind>"]` for each service it offers from another device on its network (since Noscat 0.10.0) |

A member is online while its latest advert is under 10 minutes old.
Members feed the FIPS advert to their data plane; it is how they learn
each other's endpoints. Adverts never go to public relays.

A device that starts knows no member's endpoints: the adverts it
processed before are already marked seen, so catching up on the relays
does not bring them back. On an advert with `hello`, or from a member not
heard from for over 2.5 minutes, a member SHOULD answer with its own
advert at once instead of at its next tick: always for `hello` (answers
never carry it, so it cannot echo), and for the second case at most once
per 10 seconds per member. Devices that predate `hello` ignore it, and only answer the
second case.

### Services

A device may offer services: TCP ports on its own loopback that members
reach through the forward protocol by port number (see Forward), each with
a name. Its adverts list them, one tag each, at most 32:

| Element | Value |
|---|---|
| name | a DNS label: 1 to 63 of `a-z`, `0-9` and `-`, not starting or ending with `-`; unique in the advert. A name of only digits is a quick expose of the port with that number |
| port | the port, decimal, 1 to 65535 |
| kind | `web` (HTTP: members may open it in a browser) or `tcp` (anything else: members forward a local port to it). An unknown kind is taken as `tcp` |

Receivers drop malformed tags and later tags repeating a name. The list
is a description, not a permission: the offering device still decides
per stream who may connect (in Noscat, its services access group, then
the service's own rule).
Devices before 0.8.0 ignore the tag.

A member that advertises `["open", "1"]` is opened by service name
(Open, tag 5), so it applies the rule of the service asked for; to a
member without it, openers use Forward by the service's port.

Since Noscat 0.10.0 a device may also offer a service on another device
on its network: one private IP address and port it connects to for its
members (in Noscat, `10/8`, `172.16/12`, `192.168/16`, `169.254/16` or
IPv6 `fc00::/7`; never a hostname, a subnet, loopback or a public
address). Its advert tag names no address and no port:

```
["lan-service", "<name>", "<kind>"]
```

with name and kind as above, and the same limit of 32 and unique names
across both tags. It is opened by name only (Open, tag 5): a Forward by
port never reaches it, so a device that predates the tag, which ignores
it, cannot open a different service on the same port by mistake. The
device bridges each stream to the address as it bridges a loopback
port; the LAN device sees the offering device's address, not the
member's.

Noscat gives members' web services browser URLs on each device: a proxy on
`127.0.0.1:7080` routes `http://<service>.<device>.localhost:7080` by the
request's `Host` (browsers resolve `*.localhost` to loopback themselves,
RFC 6761), a quick expose included (`http://5173.<device>.localhost:7080`).
`<device>` is the member's name made a DNS label (lowercase letters and
digits, every other run of characters one `-`, at most 63). When two
members' names give the same label, each gets it with a dash and four
characters of its npub after it, except a member that held the label
before (a later name cannot take a member's URL, and with it its browser
origin); the npub itself always works. These URLs are local to each
device and not part of the protocol.

## Data plane

Each device runs one FIPS endpoint keyed by its Nostr identity, with
link MTU 1320 so a path relayed by another member still carries 1210-byte
service datagrams. FIPS's `coords_warmup_packets` MUST be 0 (since Noscat
0.8.1): the routing coordinates it adds by default to some packets on a
relayed path take QUIC's 1200-byte packets over that limit, and FIPS drops
them.

Admission: the endpoint only accepts peers that are current members.
On every roster change the device replaces its peer list; a removed
device loses its links and sessions before the change returns.
A device relays traffic only between two of its current members, and answers probes (service port 4434) only from them (since Noscat 0.9.0). A member that has not yet applied a removal still links the removed device, and without these rules other members would carry its traffic and answer it.

Reachability: every mesh needs at least one member reachable from the
others (a forwarded port, a server, a public IPv6 address). Members
behind NAT reach each other directly where hole punching works and
through a reachable member otherwise. Devices on one LAN MAY find each
other by mDNS.

## Streams

QUIC (RFC 9000) runs over FIPS service datagrams on service port `4433`,
with 1200-byte packets. ALPN is `noscat`. The server certificate names
the device: its 64-character hex key split into two 32-character DNS
labels (`<hex[0..32]>.<hex[32..64]>`), and the dialer checks it. This
guards against misrouting only; authentication is FIPS's, since a
datagram's source is the member whose FIPS session carried it.

Before dialing, a device MAY ping service port `4434` until the member
answers, which waits out FIPS session setup.

## App protocols

Each app exchange is one bidirectional QUIC stream. The opener writes a
one-byte service tag and a header; the accepter answers with a status.

### Access

Membership lets a device open streams; it does not oblige the accepter to
serve them. Each accepter decides per member and per access group, and
answers "not permitted" when its rules say no:

| Group | Protocols |
|---|---|
| send | file (tag 1), text (tag 2) |
| services | forward (tag 3), open (tag 5) |
| control | protocols that act on the device as its user (terminal, from 0.6) |

The accepter takes the opener's identity from the stream's connection,
which the QUIC handshake authenticates; the header carries no claim of
it. The rules are local to the accepter: they are never put in the group
state or in adverts. The reference implementation allows send and
services and asks its user on first use for control; a protocol that
asks tells the opener it waits, and treats no answer within 60 seconds
as not permitted. Older openers read "not permitted" as a refusal.

An accepter MAY also block a member, refusing it everything whatever its
group rules, and MAY give each service a rule of its own (in Noscat,
everyone, chosen members or nobody, from 0.10.0). A stream to a service
is permitted only when the group and the service's rule both allow it,
whether it names the service (Open) or its port (Forward). A service
without a rule of its own follows the group alone.

### File (tag 1)

```
opener:   [1][u16 name_len][name][u64 size][32-byte sha256]
accepter: [u64 offset]          u64::MAX = refused, 0xFFFFFFFFFFFFFFFE = not permitted
opener:   bytes offset..size, then finishes the stream
accepter: [u8 result]           0 = verified, 1 = sha256 mismatch
```

- `name` is UTF-8, at most 255 bytes, a base name only. Receivers MUST
  strip any path components (`/` and `\`) and leading dots, and refuse
  what is then empty or contains NUL. They MUST also make the name safe
  on every platform they run on: Noscat turns `:`, `<>"|?*` and control
  characters into `_`, drops trailing dots and spaces, and puts `_` before
  a Windows device name (`CON`, `NUL.txt`, `COM1`).
- The receiver writes to a partial file (Noscat:
  `<name>.<first 6 bytes of the sha256, hex>.noscat-part`) with a sidecar
  recording the expected sha256. If both exist and the sidecar matches, it
  answers with the partial's length and the sender resumes there.
  Noscat deletes partials untouched for 7 days.
- On a verified whole file it renames the partial into place (choosing a
  free name if one exists). On mismatch it deletes the partial.

### Text (tag 2)

```
opener:   [2][u8 kind][u32 len][utf8 text]    kind 0 = chat, 1 = clipboard
accepter: [0] once it has the text, [2] not permitted
```

Text is at most 65536 bytes. A receiver that gets clipboard text MAY put
it on the system clipboard; it SHOULD tell the user.

### Forward (tag 3)

```
opener:   [3][u16 port]
accepter: [u8 status]    0 = bridged, 1 = refused, 2 = not permitted
then raw bytes both ways until either side finishes
```

Port `0` is the member's default service, whatever it chose to expose.
Any other port is that port on the member's loopback (`127.0.0.1`, or
`::1` when nothing answers there) and is refused unless the member serves
that port (one of its services, see Services).
Receivers MUST NOT bridge to ports they did not explicitly serve.
When the port is one of the accepter's named services, that service's
rule applies (see Access), so a member asking by port gets no more than
one asking by name.

### Open (tag 5)

```
opener:   [5][u8 name_len][name]
accepter: [u8 status]    0 = bridged, 1 = refused, 2 = not permitted
then raw bytes both ways until either side finishes
```

Since Noscat 0.10.0. A forward to the accepter's service called `name`
(a DNS label as in Services; a name of only digits is the quick expose
of that port), bridged as Forward bridges a port, or to the address of
a LAN service; `1` when it offers no such service. Openers send it only to members whose adverts carry
`["open", "1"]`: a member that predates it ends a stream with a tag it
does not know instead of answering. A malformed name ends the stream.

### Terminal (tag 4)

```
opener:   [4][u16 cols][u16 rows][u8 term_len][term]
accepter: [3]* then [u8 status]   3 = waiting for approval, 0 = started,
                                  1 = unavailable, 2 = not permitted
then frames both ways: [u8 type][u32 len][payload]
  opener:   0 = input (raw bytes), 1 = resize (u16 cols, u16 rows)
  accepter: 2 = output (raw bytes), 3 = exit (i32 status), last
```

A control protocol: the accepter runs the user's login shell in a PTY of
the given size, with `TERM` set from `term` (printable ASCII, at most 64
bytes; anything else becomes `xterm-256color`), as the user running the
accepter and never elevated. It MAY send `3` any number of times while it
asks its user. Frame payloads are at most 65536 bytes; receivers skip
frame types they do not know. When the shell exits the accepter sends
the exit status (`-1` when unknown, e.g. the session was ended) and
finishes the stream. The opener finishing its side ends the session.
Devices that cannot host a terminal (phones) answer `1`, and do not set
`["control", "1"]` in their adverts.

## Pairing QR codes

A QR code (or text) carries one device's address:

```
noscat:<npub>
noscat:<npub>?relay=<url>&relay=<url>
```

- The npub is NIP-19 bech32. Producers emit the lowercase `noscat:`
  prefix. Parsers MUST also accept a bare npub or hex key, and MUST
  ignore query parameters they do not know.
- `relay` (percent-encoded, repeatable) names a private mesh's relays. A
  device in a private mesh puts them in its QR; a device joining with
  such a code publishes its key package and join request there, logs in
  there (NIP-42) and waits for its invitation there, using no other
  relay.
- The payload is public. Scanning it lets the scanner invite the device
  or name it as the only device whose invitation to accept.

## Interoperability

- A Noscat mesh can invite a White Noise (or any MDK) account. It
  becomes a full member (admin included) and sees the mesh's messages;
  it does not use the data plane.
- A Noscat device can be invited into a White Noise group and exchange
  messages there.
- `tests/mdk-interop` in the reference implementation checks both
  directions against MDK's `wn` CLI.

## Security considerations

- Membership is authorization. A compromised member can add devices or
  remove the others; a mesh is for devices that trust each other.
- Removal is immediate on the data plane of every member that has
  processed the commit. A member that is offline keeps its old view until
  it catches up, but the removed device's MLS keys no longer decrypt
  anything new. The same holds for an island cut off from the relays
  (see Splits): a device removed while it shares an island with members
  can keep reaching them until they get back to a relay. Access rules
  are local and need no relay: a member on that island can deny the
  device its access groups meanwhile.
- Relays learn that a device publishes key packages and receives gift
  wraps, and which `h` routing ids it follows. They do not learn group
  membership, names or endpoints.
- Endpoints (IP addresses) are visible to other members only.
- Noscat's services proxy listens on loopback, so other users of the same
  machine can reach members' web services through it, as they can a
  forward. Web pages cannot use it to reach another origin's service: it
  refuses requests from another origin (by `Sec-Fetch-Site`, `Origin` and
  `Referer`), another member's service included, except a link followed
  from a `*.localhost` page (never in a frame), checking each request on
  a connection, not only the first.
  It also drops the `Domain` attribute from a service's `Set-Cookie`
  (since 0.9.0), so a cookie stays with the service that set it rather
  than reaching every `*.localhost` site its domain would cover.
- Each device keeps its group state in one file written atomically with
  owner-only permissions. Anyone who reads it can act as that device.
- A member can do to a device only what that device's access rules
  allow it (see Access). Control is never on by default.
- File receivers bound what they accept (size limit, name rules) and
  never write outside their receive directory.

## Reference implementation

<https://github.com/Letdown2491/noscat> (Rust): `noscat-core` (data
plane, streams, Marmot group, device runtime, app protocols),
`noscat-client` (the UI layer) and the `noscat` CLI.
