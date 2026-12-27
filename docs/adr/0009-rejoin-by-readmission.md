---
status: accepted
date: 2026-11-27
---

# A member that fell behind rejoins by re-admission, committed automatically

A device can end up in the roster without a usable group state: it missed commits that no relay keeps any more (noscat-relay prunes group messages after 30 days), an island it was on lost by more than the 5 commits a member can rewind (ADR 0007), or it never opened its Welcome. Its group's events keep arriving (the routing id does not change with the epoch) but none decrypt, its FIPS roster goes stale (ADR 0005), and to everyone else it just looks offline. MLS has no way back for it within its old leaf.

Such a device notices it is behind (undecryptable events for its routing id that persist past catch-up while its epoch stays put), publishes a fresh key package, and sends a rejoin request: a gift-wrapped request to the members, signed by its own key (join requests themselves go in 0.9.0, ADR 0010; a rejoin request comes only from a device already in the roster). Any member that receives one from an npub in the current roster commits a re-admission: one commit that removes the device's old leaf and adds its fresh key package, with no prompt. The device accepts the Welcome for the mesh it is already in (from a member of that mesh) and replaces its state. A member that never opened its Welcome is answered the same way once its Welcome deadline has passed.

## Considered options

- **Members republish the commits they applied**: keeps the old leaf, but every member would have to store commit events for as long as a device might be away, which contradicts the decision to keep no event store on devices (`docs/plan-0.8.0.md`), and it cannot help past the rewind limit.
- **Ask a person, like a join request**: the device that is stuck cannot reach anyone through the mesh (it reads nothing), and the person who would approve it sees only an offline member. Most stuck devices would stay stuck.
- **Remove and invite by hand**: works today, but the user has to notice first, and the device has to be in `noscat join` at the right moment.
- **Automatic re-admission (chosen)**: heals on its own whenever the device and any member are online.

## Consequences

- The rejoin request is a wire addition (`docs/nip-noscat.md`), and `join` gains a path that replaces an existing group state.
- Only npubs in the current roster are re-admitted. A removed device is not in the roster, so a rejoin request gives it nothing. A compromised member could already add and remove devices (ADR 0007), so this grants it nothing new.
- A re-admitted device starts at the current epoch with fresh secrets; noscat keeps no group history, so nothing is lost.
- Two members answering the same request race like any two commits and converge by ADR 0007; the loser's commit is superseded, not retried, if the device is already re-admitted.

## As built (0.8.0)

- The rejoin request is the join request (kind 21196) sent by a current member, with `epoch` and `branch` tags when it still holds group state. Devices before 0.8.0 read it as a join request from a member and only resend a Welcome they owe.
- A member answers only if it is ahead of the requester (no branch tags, a higher epoch, or the same epoch with a higher branch fingerprint). Without this, after a split past the rewind horizon each side would see the other's traffic as undecryptable, ask, and readmit the other side's devices onto its own branch. With it, the longer branch wins and members on the requester's branch ignore a request from a device that is not behind.
- A member that never opened its Welcome is readmitted as soon as its key package is fresh, not after the Welcome deadline: if an Add already consumed the package it fetched, the member resends that Welcome (the device still holds the package); otherwise the device made a new one (reinstalled, or the old one expired) and could never open the old Welcome.
- Members answer in turns (10 seconds per place in an order derived from both keys), so two members rarely commit the same readmission. An automatic readmission that loses a race is not reported as the user's change undone.
- A device notices it is behind from at least 3 undecryptable group events newer than its current epoch, spanning at least 5 minutes, the newest under 10 minutes old, while at least one member it knows has gone quiet (no advert from it opened in 5 minutes, or none since the device started). The quiet member tells being behind from garbage posted under the routing id.

## Since 0.11.0

A request can be settled by the time a member answers it: the branches met while the member waited for its turn, or the member had just started and read a request from minutes ago. The readmission then hit a healthy device, which read the commit, took it for its removal and deleted the key package its Welcome was for, so it was out of the mesh for good. Updating devices one after the other made this likely. Now a member does not answer when it has heard the requester on its branch since the request, or when it changed branches itself while waiting. And a device that reads a commit removing it and adding it back keeps its state until the Welcome comes, which also protects it from members that still run an older version.

## Whose readmission a device takes (issue #25)

Up to 0.12.0 a device took a Welcome into its mesh from any admin of the group the Welcome describes. The group id does not prove membership: a removed device still knows it, so it could answer a member that fell behind with a group of its own. Now the author must be in the roster the device still holds. A rejoin request goes to exactly the devices in that roster, so every member that answers one passes the check.

This cannot help a device that also missed the removal: the removed device is still in its roster, and nothing it holds says otherwise.
