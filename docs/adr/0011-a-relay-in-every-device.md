---
status: accepted
date: 2026-12-19
---

# Every device is a relay for its mesh

Until 0.11.0 a mesh needed relays outside it: public ones, which see every device's key and traffic pattern and may drop events or go away, or a noscat-relay someone had to run, with a domain name and a certificate. Either way one machine that is not part of the mesh decided whether membership could change and whether devices could find each other.

From 0.11.0 every device runs the relay noscat-relay is made of inside its own process, reached by members over the mesh itself (`ws://<npub>.noscat`, a stream over FIPS). Every device keeps what the mesh sent, and passes it on when devices meet. A group component, `noscat.built-in-relays.v1`, records that a mesh works this way. Existing meshes switch by themselves once every member runs 0.11.0 and a reachable member is proven to be one; their old relays stay as a last resort, used only while no member answers, and can be turned off.

## Considered options

- **Move to another group protocol** (Cordn, with one coordinator per group): simpler ordering of changes, but a coordinator is again one machine everything depends on, and every mesh would have to be paired again.
- **Elect one device as the relay**: less stored and sent, but it moves the single point of failure instead of removing it, and phones cannot hold the job.
- **Ask the user when to switch, or switch in a later release**: a version check inside the group answers the question better than a person can, and a message nobody has to act on is noise.
- **Drop the old relays at the switch**: a device that was off while every address it knew changed could then never come back by itself.
- **A relay in every device (chosen)**.

## Consequences

- No domain, certificate, public relay or public STUN server is needed. A mesh that spans networks still needs one device the internet can reach, and that device now answers STUN on Noscat's own port.
- Two parts of a mesh that cannot reach each other can both change it, which used to take two relays. ADR 0012 covers how they meet again.
- The removed device problem moves: no relay turns a removed device away for everyone, so each member does, and removals undone by a split are made again.
- A device in no mesh publishes nothing to public relays until it joins. A member of a mesh on outside relays that invites by npub first finds no key package.
- Devices older than 0.11.0 cannot be added after the switch, and the switch cannot be undone.
- Each device uses more memory (about 63 MB against 41 MB on a Linux computer with ten members) and a few megabytes of disk.
- noscat-relay stays for meshes that have not switched, and as a last resort.
