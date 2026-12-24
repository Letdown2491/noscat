# Noscat

A decentralized, trustless Tailscale built on Nostr: a user's devices form a private mesh and reach each other directly, with no account, no coordinator and no root.

## Language

**Device**:
One running Noscat installation with its own Nostr identity (npub). Every device has a unique npub; identities are never shared between devices.
_Avoid_: node (except when talking about FIPS internals), host, client

**Mesh**:
The set of devices that may reach each other, represented as one Marmot (MLS) group.
_Avoid_: network, tailnet, group (except when talking about MLS itself)

**Member**:
A device currently in the mesh's roster.
_Avoid_: peer (a peer is any FIPS neighbor, member or not)

**Roster**:
The list of members as of the mesh's current MLS epoch. The roster is the authorization: only members are admitted.

**Admin**:
A member allowed to add and remove members. Normally every device in the mesh is an admin.
_Avoid_: owner

**Advert**:
A device's signed statement of where it can currently be reached. Shared only inside the mesh.
_Avoid_: announcement, beacon

**Stream**:
A reliable, ordered byte channel between two members, used by forwards, file transfer, chat and clipboard.
_Avoid_: tunnel

**Key package**:
A device's published, single-use offer to be added to a mesh. With built-in relays a device offers it only to the mesh it asked to join.

**Built-in relay**:
The Nostr relay every device runs inside Noscat since 0.11.0. It serves only the mesh's members, who reach it through the mesh. A mesh "has built-in relays" once its group state says its devices are its relays.
_Avoid_: embedded relay, internal relay (in text users see: "every device is a relay")

**Mesh relays**:
The relays a mesh lists in its group state, outside its own devices. Before the switch every member uses them for the mesh's control traffic; after it they are the last resort.

**Switch**:
The one change that turns a mesh from before 0.11.0 to built-in relays. It happens by itself and cannot be undone.

**Last resort**:
The mesh relays of a mesh with built-in relays: used only by a device that has reached no member for a few minutes. The list may be empty.

**Private mesh**:
A mesh whose devices use no relay but the mesh's own. One with built-in relays always is. Before the switch it is a choice (the opposite is a shared mesh), and devices log in to the mesh relays with their device key.
_Avoid_: closed mesh, locked mesh

**Invitation**:
What a device receives when an admin adds it: the encrypted welcome into the mesh. A device accepts one only from a member its pairing code names, into a mesh the scanned member is in.
_Avoid_: pairing request

**Pairing code**:
What a member shows as a QR or a line starting with `noscat:`: who it is and, with built-in relays, where up to three reachable members are. It lets nobody in by itself.
_Avoid_: invite link

**Short code**:
Eight characters (`QQG6-HG29`) that the joining device and the approving member both show, made from both their keys. The person approving compares them.
_Avoid_: pairing code, PIN

**Join request**:
A joining device asking the member whose pairing code it scanned to be let in. It grants nothing by itself: a member still has to add the device, after comparing short codes. With built-in relays it carries no name.
_Avoid_: key package (that is what makes the invitation possible, not the request)

**Readmission**:
A member that lost its group state, never opened its invitation, or fell behind the mesh for good gets a fresh place in it: another member replaces its old entry with its new key package in one change, with no prompt. It is asked for with a join request from a member.
_Avoid_: re-invite (nobody is removed and invited by hand)

**Leave**:
A member asking the others to remove it. Someone else completes it; the last device of a mesh just forgets the mesh.

**Reachable device**:
A member that the others can reach directly from the internet (a forwarded port, a server, a public IPv6 address). A mesh across networks needs at least one; members behind NAT reach each other through it when they cannot connect directly.
_Avoid_: relay (that is a Nostr relay), server, exit node

**Access group**:
What an incoming stream asks to do to a device, by risk: **send** (files, chat, clipboard), **services** (forwards to its services), **control** (a terminal), **screen** (seeing its screen) and **screen-control** (acting on it). Each device decides, per member, a rule for each group: allow, deny, or ask (not for send and services). The rules stay on that device; no other member learns them.
_Avoid_: permission (too fine-grained), role

**Ask**:
A rule for the control, screen and screen-control groups: the device's app asks its user on each request (allow once, always allow, deny), refusing after a minute. A device with no app to ask refuses; it offers a terminal only once some member is allowed outright.
_Avoid_: prompt rule, confirm

**Terminal**:
A member's login shell, run as that member's user on that member's computer, viewed and typed into from another member. The control group decides who may open one. Phones view terminals but host none.
_Avoid_: SSH, remote shell session

**Screen session**:
One member seeing another's screen as live video, and acting on it if that is allowed too. The device being seen shares its screen first; Linux on Wayland and Android can. A session goes directly between the two, or through a reachable member that cannot read it.
_Avoid_: remote desktop, screen mirroring, casting

**Mesh STUN servers**:
The `ip:port` STUN servers a mesh lists in its group state, from which its devices learn their public address. Its reachable devices answer STUN too, so a mesh with built-in relays rarely lists any.
_Avoid_: STUN relay (STUN never carries traffic)

**Service**:
A local port a member offers the mesh by name (`grafana` on port 3000), announced in its adverts. Web services open in members' browsers at `http://<service>.<device>.localhost:7080`; a TCP service (SSH, a database) is forwarded instead. The services access group decides who may connect.
_Avoid_: share, exposed port

**Quick expose**:
A service offered only while a command runs, named by its port number (a dev server): `http://5173.<device>.localhost:7080`.

**Services proxy**:
The listener on `127.0.0.1:7080` that every running member keeps, which turns `*.localhost` URLs into connections to members' services. It never leaves the machine; the leg to the member is end to end encrypted.
_Avoid_: gateway, reverse proxy (it is not in front of anything public)

**Default service**:
What a member exposes to the rest of the mesh without naming a port, such as a local web server or the far end of a netcat session. Other local ports are reachable only if the member serves them by number.
