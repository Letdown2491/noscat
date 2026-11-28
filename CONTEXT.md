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
A device's published, single-use offer to be added to a mesh. A device not in a mesh keeps one on its relays.

**Mesh relays**:
The Nostr relays a mesh lists in its group state, which every member uses for its control traffic. A device may use its own relays too, unless the mesh is private.

**Private mesh**:
A mesh whose devices use only the mesh relays, log in to them with their device key, and use no other relay. Meant for a members-only relay the user runs. The opposite is a shared mesh.
_Avoid_: closed mesh, locked mesh

**Invitation**:
What a device receives when an admin adds it: the encrypted welcome into the mesh. A device accepts an invitation only from the device it was told to expect.
_Avoid_: pairing request

**Join request**:
A joining device's message to the member whose QR it scanned, asking to be invited. It grants nothing by itself: a member still has to invite the device.
_Avoid_: key package (that is what makes the invitation possible, not the request)

**Readmission**:
A member that lost its group state, never opened its invitation, or fell behind the mesh for good gets a fresh place in it: another member replaces its old entry with its new key package in one change, with no prompt. It is asked for with a join request from a member.
_Avoid_: re-invite (nobody is removed and invited by hand)

**Leave**:
A member asking the others to remove it. Someone else completes it; the last device of a mesh just forgets the mesh.

**Reachable device**:
A member that the others can reach directly from the internet (a forwarded port, a server, a public IPv6 address). Every mesh needs at least one; members behind NAT reach each other through it when they cannot connect directly.
_Avoid_: relay (that is a Nostr relay), server, exit node

**Access group**:
What an incoming stream asks to do to a device, by risk: **send** (files, chat, clipboard), **services** (forwards to its services) and **control** (a terminal, later its screen). Each device decides, per member, a rule for each group: allow, deny, or ask (control only). The rules stay on that device; no other member learns them.
_Avoid_: permission (too fine-grained), role

**Ask**:
A control rule: the device's app asks its user on each request (allow once, always allow, deny), refusing after a minute. A device with no app to ask refuses; it offers a terminal only once some member is allowed outright.
_Avoid_: prompt rule, confirm

**Terminal**:
A member's login shell, run as that member's user on that member's computer, viewed and typed into from another member. The control group decides who may open one. Phones view terminals but host none.
_Avoid_: SSH, remote shell session

**Mesh STUN servers**:
The `ip:port` STUN servers a mesh lists in its group state, from which its devices learn their public address. A private mesh without any uses none.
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
