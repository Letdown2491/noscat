# NIP-draft: Noscat, a private device mesh on Marmot and FIPS

`draft` `optional`

Version: Noscat 0.12.0.

---

## Abstract

Noscat joins a person's devices (or a small trusted group's) into a
private mesh with no coordinator and no root privileges. Membership is a
Marmot group (MLS, RFC 9420) carried by Nostr relays, which since 0.11.0
are the devices themselves. Data travels
device to device over FIPS, an end-to-end encrypted overlay keyed by
Nostr identities, with QUIC streams on top for file transfer, text, TCP
forwarding and terminals.

Relays carry only Marmot traffic: key packages, gift-wrapped Welcomes
and encrypted group messages. A relay outside the mesh never sees who is
in it, device names, addresses or data.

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
| Membership | Marmot group with the Noscat mesh profile | relays (encrypted): the devices' own, reached over FIPS, or outside ones |
| Presence and endpoints | advert, an app message inside the group | relays (encrypted) |
| Transport | FIPS sessions between members | direct UDP, or relayed by a member |
| Streams | QUIC over FIPS service datagrams | inside FIPS |
| Apps | file, text, forward, terminal, screen | QUIC streams |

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
| `0xf3a3` | `noscat.built-in-relays.v1` | empty; present means the mesh's devices are its relays (since Noscat 0.11.0) |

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
replaces it (AppDataUpdate) or removes it. Devices use a new list at
once (before 0.11.0, from their next start). Without the component, and
without built-in relays (see Built-in relays), a shared mesh's devices use public STUN
servers and a private mesh's devices use none: they advertise no NAT
address and connect through the reachable member, so no third party
learns their addresses.

A Noscat device's leaf and key package advertise support for `0x0001`
and `0x8001`, `0x8003`, `0x8004`, `0x8009`, `0x800b`, `0x800c`,
`0xf3a0`, `0xf3a1`, `0xf3a2` and `0xf3a3`. `0x800b` (encrypted media v2) is listed because MDK clients
require it in every new group; Noscat never sends media and leaves the
policy unchanged. Per Marmot, the key package event's `app_components`
tag lists exactly the advertised ids from `0x8000` up.

The leaf's MLS capabilities list extension `0x0006` (AppDataDictionary)
and proposals `0x0008` (AppDataUpdate) and `0x000a` (SelfRemove), and
nothing from the RFC 9420 default ranges.

`noscat.built-in-relays.v1` says that the mesh's devices are its relays (see Built-in relays). An admin adds it once (an AppDataUpdate with empty state); a commit that removes it is invalid. While it is present, members MUST NOT add a key package whose `app_components` tag does not list `0xf3a3`: the device behind it could not follow the mesh.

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

In a mesh with built-in relays the order changes. Each device's relay is always in reach of that device, so every split can commit on both sides, and a removed device could commit alone. Whether the component is present in the state at the fork, which is the same for everyone, decides which rule holds:

- A device keeps every competing commit it can read whose branch leaves its own history within the last 5 commits, with the witnesses of each, its own commits and the branches it left included. A group message opens only with the key of the state it was made on, which says where it belongs. Any two branches are compared from the last commit they share to their tips. So devices that have the same messages pick the same branch, in whatever order the messages came. Before, only the competing branch's first commit counts.
- A branch's depth is the number of its commits made by devices that were members at the fork and that the other branch does not remove. A removal counts for this only when the device that made it was a member at the fork and is not itself removed on the other branch; two devices that remove each other both stop counting. Witnesses count under the same two conditions, and neither tip's committer counts. So a removed device cannot win by adding commits, or by adding devices that commit for it.
- Three branches can beat each other in a circle. So the tips, the device's own included, are taken in the order of their commit digests, and each is compared with the best so far.
- A device whose removal is on a branch of greater depth than its own (the witness boost included) forgets the group.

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
  lost and have to be made again, except removals in a mesh with built-in
  relays (below).

With built-in relays there are no islands without a relay: a device that reaches no other member commits on its own relay, and the branches meet when the devices do.

An addition that lost leaves its device with a Welcome into a branch nobody follows. The device whose commit it was SHOULD add it again by itself, with the same key package if that was not used yet, otherwise with a fresh one. A member's relay refuses the stranded device's requests for group events, and after the second refusal it publishes a fresh key package (at most every 10 minutes), which the member adding it again takes. It asks nobody: a member that is only behind refuses it too.

A removal MUST NOT be undone by the way two branches meet, so in a mesh with built-in relays a device remembers the last removals it applied: who, by whom, and when. When another branch or a readmission replaces its state and the removed device is a member again, it refuses that device on its data plane at once, and:

- after another branch won, it makes the removal again, unless that branch added the device after the removal. The members that know of it take turns, 3 seconds apart, in the order used for readmission (below).
- after a readmission it cannot tell what happened meanwhile, so it asks the group, repeating every 10 minutes: an app message of kind `4456`, whose content is the removed device's npub, with a tag `["at", "<unix seconds>"]` for when it was removed. A member that applied a later Add of that device answers with the same message and a tag `["kept", "1"]`; one that was there the whole time and saw none answers with `["kept", "0"]`, and the asking device makes the removal again. With no answer for an hour the asking device takes the removal as the truth and makes it again: the device can be added back.

A removal made by a device that is no longer a member is not made again. Messages of this kind from a non-admin, from the device they are about, or from a device held out this way are ignored.

### Built-in relays

Since Noscat 0.11.0 every device runs a Nostr relay of its own, for its mesh only. Its URL is `ws://<npub>.noscat`. The name is never resolved: a client opens a relay stream (tag 6) to that member, and speaks the Nostr relay protocol (NIP-01 in WebSocket framing, with NIP-42 and NIP-77) on it. The relay serves current members, and devices being added (see Joining). It stores the event kinds this document uses, whoever sent them, so any member that was online can bring another one up to date; Noscat also copies group events it gets elsewhere into its own relay.

In a mesh with `noscat.built-in-relays.v1`, devices use the relays of the members they are linked to and their own, and nothing else. They are private in the sense of `noscat.private.v1`, whether that component is present or not. The relays in `0x8004` that are not members' are the last resort.

To keep the devices' stores small, group events carry a NIP-40 `expiration` tag when their content is short-lived: adverts an hour, kinds `4455` and `4458` 15 minutes, kind `4457` a day. Other group events carry none.

**The switch.** A mesh made by an earlier version, or on relays outside it, switches by itself. Until then its devices use their own relays, those of the members whose adverts carry `["relay", "1"]`, and the outside ones, all at once. A member switches the mesh, with one commit that adds the component, when every member's latest advert carries that tag and at least one reachable member is known to be reached (see Adverts). The members take turns, 5 seconds apart. The commit also goes to every outside relay in use, for members that were off at the time. There is no way back.

**The last resort.** A device that has reached no other member's relay for 3 minutes also uses the outside relays in `0x8004`, until 30 seconds after it reaches one again. Reachable devices post there, without staying connected, every group event without an expiration that their own relay has and the outside one did not take yet, and an advert at least daily and whenever their address or the epoch changes; that advert expires after 30 days. So a device that was away while every address it knew changed can find the mesh. An empty list in `0x8004` turns the last resort off.

### Joining

The joining device publishes a key package (kind 30443) and its inbox
relays (kind 10050) and relay list (10002), then waits. An existing
member fetches the key package, commits the Add, publishes the commit
(kind 445) and sends the Welcome (kind 444) in a NIP-59 gift wrap
(kind 1059) to the new device's inbox relays.

A device that joins because its user scanned another device's QR code
MUST accept a Welcome only from that device (the gift wrap's rumor
author), or from another device the code names, and then only into a group
that has the scanned device as a member. The QR is the trust anchor; without it anyone could invite a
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

A request can be settled before it is answered: the two found the same branch while the member waited for its turn, or the member was off and reads an old request when it starts. Readmitting a device that is not behind throws it out until its Welcome arrives. So a member MUST NOT answer when it has read something the requester sent on its branch after the request was made, nor when it moved to another branch itself while it waited. A device that is still behind asks again.

A device that can read a commit that removes its leaf and adds its own pubkey again in one step was readmitted without being behind. It MUST NOT treat that as its removal: it keeps its group state and its key package until the Welcome arrives.

A device that joined destroys the keys of the key packages it had. If the change that added it then loses to another one, a member can add it again with a package it finds on a relay that has not deleted it yet, and the device cannot open that Welcome while every member lists it. So a device that gets a Welcome for a package it had before it joined, other than the one it joined with, publishes a fresh key package and sends that Welcome's author the plain join request, without branch tags. A request without them went to one member only, which SHOULD answer without waiting for a turn (since Noscat 0.11.0).

A requester that holds group state accepts a Welcome, while in the mesh,
for one of its key packages into the same MLS group, from an admin of the
resulting group, and replaces its group state with the new one. The
Welcome's author MUST also be a member in the group state the requester
still holds: a removed device still knows the group id, and could
otherwise take the requester into a group of its own. Devices before 0.8.0 ignore the branch tags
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

### Joining a mesh with built-in relays

The pairing code names members (see Pairing QR codes). Nobody in the mesh knows the joining device yet, so it cannot send a join request, and it is let in first:

1. The joining device dials the named members over FIPS, and keeps trying. They refuse it. A refused FIPS handshake proves the caller's key, so one that goes on for 3 seconds, from a device that is neither a member nor removed since a code was last shown, takes the place of the join request. The device's name is not known yet.
   The member that hears it may not be the one whose code was scanned, which can be out of the joining device's reach. So a member that shows its code sends the group an empty app message of kind `4457` (again at most every 5 minutes while it shows it), and a request is for the member that showed its code last, within a day. Another member that hears one sends the group an app message of kind `4458`, at most once a minute for each device: the content is the joining device's npub, the tag `["to", "<npub>"]` names the member it is for, and `["at", "<ip>:<port>"]` says where it was heard from. Only that member prompts its user. With no code shown, the member that hears the request does. Members bound the requests they take by address, since keys cost nothing.
2. Both screens show the pairing code check (below), and a member's user approves.
3. That member sends the group an app message of kind `4455`, whose content is the joining device's npub. For 15 minutes each member accepts links from that device, serves it relay streams and answers every other stream with "not permitted". At most 16 devices are let in this way at once, 4 of them named by one member, and no member's carries its traffic to others.
4. The joining device puts its key package on the members' relays as they accept it. The member commits the Add and sends the Welcome as above.

**The check.** Both devices show `scrypt(P = joining device's key || scanned device's key, S = "noscat-pairing-code-v1", N = 2^16, r = 8, p = 1, 10 bytes)`, keys as 32 raw bytes: the first 40 bits, as eight characters of `0123456789ABCDEFGHJKMNPQRSTVWXYZ`, five bits each from the most significant, with a `-` in the middle (`J1X6-VBJX`). The user compares them. It stands for the joining device's key, so a stranger's request shows another code, and finding a key with the same one takes about 2^40 scrypt runs for each scanned device. A member MUST NOT add either of two devices that ask at the same time with the same code.

In a mesh on outside relays the request travels as above, and both devices show the same check.

A device that is in no mesh uses only its own relay, and publishes its key package elsewhere only while it joins, so a member of a mesh on outside relays can add it only then.

## Adverts

Every member sends an advert inside the group when it joins, on every
membership change, and at least every 2 minutes. An advert is a Marmot
application message whose inner event is:

| Field | Value |
|---|---|
| kind | `21195` |
| content | the device's FIPS overlay advert (a signed kind 37195 event, JSON), or empty while it has none |
| tags | `["name", "<device name>"]`, optional; `["reachable", "1"]` when the device is reachable from the internet (a fixed public UDP endpoint), so members can tell whether the mesh has one; `["control", "1"]` when the device offers control protocols (a terminal); it says nothing about who may use them; `["hello", "1", "<seconds>"]` on the first advert a device publishes after it starts, and on the first it gives each member's relay (the seconds since it started, since Noscat 0.11.0: a member closes the connections to it that are older); `["open", "1"]` when the device accepts Open (tag 5), services by name (since Noscat 0.10.0); `["screen", "view"]` when the device shares its screen, or `["screen", "control"]` when it also takes input, which like `control` says nothing about who may (since Noscat 0.12.0); `["relay", "1"]` when the device runs a relay of its own (since Noscat 0.11.0); `["reaches", "<npub>", ...]`, the reachable members this device got through to from another network (at most 16, see below); `["service", "<name>", "<port>", "<kind>"]` for each service it offers (see below); `["lan-service", "<name>", "<kind>"]` for each service it offers from another device on its network (since Noscat 0.10.0) |

Relays can deliver adverts in any order. Each advert's `created_at` SHOULD be later than that of the device's previous one, even within the same second, and members SHOULD NOT let an older advert replace what a newer one said (since Noscat 0.11.0).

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

Members' relays open one after the other, so with built-in relays a device also gives each its `hello` when that relay first opens. The seconds in it say which connections are left from the run before (the receiver adds the advert's age, and a few seconds for the way), without comparing the two devices' clocks.

### Reached members

`reachable` is a device's own claim. To check it, members send a STUN Binding request to the address in the reachable member's FIPS advert, from a fresh UDP socket, so that no router or firewall has seen this device talk to it on that port. An answer proves that strangers get in, if the request did come from another network: the address the answer shows for the asker, and the one asked, must be public, and they must differ (for IPv6, in their first 56 bits). The asker then lists the member in `reaches`. It asks again every hour, or after a minute when there was no answer, and drops the member after two failures in a row. A member is known to be reached when it claims to be reachable and another member lists it.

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

Since Noscat 0.12.0 an advert SHOULD list only the services every member may use, since every member reads it. A device tells each other member that may use more, over its own connection (Services, tag 9). A member that takes such lists says so with `["lists", "1"]` in its adverts, and one whose latest advert lacks it is told nothing. Members before 0.12.0 learn of services from adverts alone, so a service that such a member may use, and others may not, MAY stay in the advert until that member updates. A service nobody may use is announced to no one.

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

STUN: since Noscat 0.11.0 a device answers STUN Binding requests (RFC 8489) on the same UDP port as FIPS while it is set up to be reachable, from anyone, at a limited rate, with no other STUN method and no answer larger than it needs. In a mesh with built-in relays, devices learn their public address from the reachable members, and from the servers in `noscat.stun.v1` if there are any, but from no public server. One exception: a device that claims to be reachable without naming its address, in a mesh where no other member is reachable, MAY ask a public server.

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
| screen | seeing the device's screen (screen, tag 7, from 0.12) |
| screen control | acting on the screen being viewed (screen input, tag 8, from 0.12) |

Relay streams (tag 6) are in no group: membership alone opens them, also for a blocked member, since a mesh with built-in relays cannot work without them. They give access to the relay's events and nothing else.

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

The two screen groups are apart from control and from each other: a member allowed a terminal is not thereby allowed the screen, and no rule from before 0.12.0 grants either. Screen input needs both, since it only works on a session the same member is viewing. A device shares its screen only once its user has turned that on; until then it answers `1` (unavailable) and its adverts do not mention it. Either MAY be allowed to a chosen member without asking, but MUST NOT be allowed to every member at once, so that a device added later never gets the screen by itself. A rule changed to refuse a member, or blocking it, ends what it has open at once.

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
one asking by name. Since Noscat 0.12.0 a member that may use services, but not this one, is answered `1`, as for a service that does not exist, by port and by name (Open): `2` would let it find names by trying them.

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

### Services (tag 9)

```
opener:   [9][u8 count] then count times [u8 name_len][name][u8 kind][u16 port], and finishes
accepter: [0] taken
```

Since Noscat 0.12.0. The opener tells the accepter which of its services the accepter may use besides those its adverts name. Each list replaces the one before it, and an empty one clears it. `kind` is 0 for `web` and 1 for `tcp`; any other is taken as `tcp`. `port` is 0 for a service on the opener's network, which is opened by name only. At most 32 services; receivers drop malformed and repeated names. Openers send it only to members whose adverts carry `["lists", "1"]`: on each new connection, and when the member's list changes, one at a time so that an older list never replaces a newer one. A receiver forgets a member's list when an advert of that member lacks the tag.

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

### Relay (tag 6)

```
opener:   [6]
accepter: [0] accepted, anything else refused
then a WebSocket handshake by the opener (RFC 6455, path "/"), and the Nostr relay protocol
```

Since Noscat 0.11.0 (see Built-in relays). Devices open it only to members whose adverts carry `["relay", "1"]`, to any member once the mesh has built-in relays, and to the devices a pairing code names.

### Screen (tag 7)

Since Noscat 0.12.0. The opener (the viewer) sees the accepter's screen. Viewers send it only to members whose adverts carry `screen`.

```
opener:   [7][u16 len][header]
            header: [u16 max_width][u16 max_height][u8 max_fps][u8 n][n codec bytes]
accepter: [3]* then [u8 status]   3 = waiting for approval, 0 = started, 1 = unavailable,
                                  2 = not permitted, 4 = busy, 5 = no codec in common
after 0:  [16-byte session][u8 codec]
then frames both ways: [u8 type][u32 len][payload]
  accepter: 0 = format (u16 width, u16 height)
            1 = video (u32 number, u8 flags, u64 time, then one encoded picture)
            2 = end (u8 reason), last
  opener:   0 = shown (u32 number)
            1 = keyframe wanted (empty)
            2 = limits (u16 max_width, u16 max_height, u8 max_fps)
```

- **Header.** Readers ignore bytes after the fields they know, so later versions can add some. Codecs are in the viewer's order of preference, and the accepter picks one it can encode. Codec `1` is VP8 (RFC 6386), which every viewer and every device that shares its screen MUST support. A maximum of `0` for the width or height means no limit.
- **Session.** 16 random bytes, new for each session. They tie other streams (Screen input, and sound later) to this one. They are not a permission: the accepter also checks that such a stream comes from the same member.
- **Format** comes before the first picture and whenever the size changes; the next picture is then a keyframe. It is the size of the encoded pictures, which can be smaller than the screen.
- **Video.** Pictures come in order, numbered from 1, one for each frame. Flag bit 0 marks a keyframe; the other bits are 0 and ignored. `time` is when the picture was captured, in microseconds since the session started. The first picture is a keyframe. A picture may depend on any before it back to the last keyframe, so the accepter never leaves out one it has encoded: it falls behind by encoding fewer. While nothing on the screen changes it sends nothing.
- **Shown** names the newest picture the viewer has decoded, and covers all before it. The accepter SHOULD skip captures while the oldest picture not yet shown is older than the round trip plus 100 ms, and lower its bitrate when that keeps happening.
- **Keyframe wanted** is for a viewer whose decoder lost its state. The accepter SHOULD send at most one keyframe a second for it.
- **Limits** replace those in the header. `max_fps` 0 pauses the video, for a viewer in the background; the picture after a pause is a keyframe.
- **End** reasons: `0` = stopped on the device, `1` = the screen can no longer be captured, `2` = no longer permitted. The accepter then finishes the stream. The viewer finishing its side ends the session.

Payloads are at most 8 MiB from the accepter and 1024 bytes from the opener; a longer one ends the session. Receivers skip frame types they do not know.

The device being viewed MUST show its user that its screen is being viewed, and by whom, for as long as it is, with a way to stop it. It MAY serve one viewer at a time and answer `4` to others.

### Screen input (tag 8)

Since Noscat 0.12.0. Lets the viewer of a running Screen session act on it, on a stream of its own so that video never holds it up.

```
opener:   [8][16-byte session]
accepter: [3]* then [u8 status]   3 = waiting for approval, 0 = accepted,
                                  1 = no such session or no input here, 2 = not permitted
then events from the opener: [u8 type][u8 len][payload]
  0 = move to (u16 x, u16 y)
  1 = move by (i16 dx, i16 dy)
  2 = button (u8 button, u8 down)
  3 = scroll (i16 dx, i16 dy)
  4 = key (u16 usage, u8 down)
  5 = text (UTF-8)
  6 = still here (empty)
```

- **Positions** in `move to` run from 0 to 65535 across the picture, left to right and top to bottom, whatever its size. `move by` is in pixels of the screen being viewed.
- **Buttons:** 0 = left, 1 = right, 2 = middle, 3 = back, 4 = forward. `down` is 1 when pressed and 0 when released. Scrolling is in 1/120 of a wheel step, positive to the right and down.
- **Keys** are physical keys, as USB HID usages of the keyboard page (`0x04` is the A key of a US layout). The layout of the device being viewed decides what they type. `text` is for on-screen keyboards, and is typed as it is whatever the layout, together with the modifier keys held at the time: Ctrl held and then the text `c` is Ctrl+C. An accepter ignores the characters it cannot type.
- **Held keys.** The accepter MUST release every key and button the viewer holds when either stream ends. While it holds any, the viewer sends an event at least every second (`still here` when it has no other), and the accepter releases them after 3 seconds without one. A connection that goes silent takes over a minute to time out, far too long for a key to stay down.
- Receivers skip event types they do not know. A session has at most one input stream; a new one replaces the last. Either side finishing it ends control, and viewing goes on.

### Transfers during a Screen session

A file sent at full speed fills the link and delays the video by a second or more. While a Screen session runs between two devices, each SHOULD slow the files it sends the other when the round trip on the session's connection rises above the lowest seen. Files to other members share the same link, so they SHOULD slow down too.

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
- In a mesh with built-in relays, `relay` names members instead: `ws://<npub>.noscat#<ip>:<port>` (percent-encoded), first the scanned device and then up to 3 members with a public address. The fragment is where that member can be reached, and is left out when nobody knows. The scanned device gives its address on the home network when it has no public one. A version before 0.11.0 finds no relay it can use in such a code, so it cannot join.
- The payload is public. Scanning it lets the scanner invite the device
  or name it as the only device whose invitation to accept.

## Interoperability

- A Noscat mesh on outside relays can invite a White Noise (or any MDK)
  account; one with built-in relays cannot, since such an account has no
  way to its relays. It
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
- Endpoints (IP addresses) are visible to other members, and since 0.11.0 to
  whoever sees a pairing code: it names up to 4 devices with an address.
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
- Seeing a screen shows whatever is on it, notifications and passwords being typed included, and screen control can do anything the device's user can, as a terminal can. On some Wayland compositors nothing but these rules guards input: the compositor asks the user nothing. Both are therefore off until turned on, asked about by default, and shown on the device while in use.
- File receivers bound what they accept (size limit, name rules) and
  never write outside their receive directory.

## Reference implementation

<https://github.com/Letdown2491/noscat> (Rust): `noscat-core` (data
plane, streams, Marmot group, device runtime, app protocols),
`noscat-client` (the UI layer) and the `noscat` CLI.
