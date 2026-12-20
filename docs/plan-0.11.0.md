# noscat 0.11.0 plan: a relay in every device

Planned on 2026-12-19. It replaces two-way pairing and the private mesh without DNS (the old 0.13.0), and the screens plan moved to 0.12.0.

Every Noscat device runs its own relay. A mesh no longer needs a separate relay, a domain name or a certificate, and nobody pairs again. A mesh that spans more than one network still needs one device that can be reached from the internet, as it does today.

0.11.0 ships in lockstep in noscat, noscat-desktop and noscat-android, together with noscat-relay 0.5.0 for meshes that have not switched yet.

## Decided

- The mesh stays a Marmot group. Identities and membership carry over.
- Every device can still add and remove devices.
- A new device scans one code, and the member approves it by comparing a short code. This replaces two-way pairing (ADR 0010).
- Existing meshes switch by themselves, without a message, and keep their old relays as a last resort. A setting turns that off.
- The app checks whether a computer can be reached and explains what to change. Opening router ports automatically comes later.
- Phones are never reachable devices.

## Phase 1: the relay inside the device

- [ ] Publish the noscat-relay library and `noscat-fips-core`, our copy of the FIPS crate, so noscat can depend on them (`deps.yml`). The crates.io token must allow both names.
- [x] Bring over the prototype: the in-process relay, relay streams between members, adding a device, and the limits on what a relay keeps.
- [x] Removals undone by a split are made again, unless a member added the device back on purpose.
- [x] The new rule for choosing between branches starts only at the switch, so old and new versions never disagree.
- [x] STUN answered by reachable devices. Try sharing Noscat's own port, or learning the address over an existing link, so there is no second port to open.
- [x] Spec: event kinds 4455 and 4456, stream type 6, the branch rule and the built-in relay tag. ADRs for built-in relays, the branch rule and pairing.

## Phase 2: fixes that are already in the prototype

- [x] Update `serde_json` (RUSTSEC-2026-0649, 0650 and 0659) here and in both apps.
- [x] `noscat up` says goodbye when it is stopped, so a restart reconnects at once.
- [x] A network change keeps the UDP port, so the direct link on Wi-Fi comes back.
- [x] Networks that hand out 100.64.x.x addresses count as local.

## Phase 3: the switch for existing meshes

- [x] An updated device uses its own relay and the old ones, and tells members it has a built-in relay.
- [x] The mesh switches when every member has said so and a reachable device is confirmed. The switch is recorded in the group and also published to the old relays, for devices that were off.
- [x] The switch moves STUN from public servers to the mesh's reachable devices.
- [x] A mesh with no reachable device stays on its relays.
- [x] After the switch, an old version cannot be added: the app says to update it first.
- [x] The last resort: a device that reaches no member for a few minutes asks the old relays, until it finds one.
- [x] The apps show which devices the mesh is waiting for before the switch, and after it only old relays that are left (changed 2026-12-20: no "Built in" row, since there is nothing to do about it).

## Phase 4: reachable devices

- [x] The setting for making a computer reachable says whether it has a public address of its own, or which port to forward where.
- [x] Reachable means tested: a member on another network connects from outside. Until then the app says "not confirmed yet". A device that fails later stops saying it is reachable.
- [x] A home computer that is the only reachable device learns its public address from the user, or from a public STUN server as a last choice. The router is not asked: few routers answer, and the other two cover it.
- [x] A changed address reaches the members that are online at once, and the others through a second reachable device or the last resort.
- [x] The apps suggest a second reachable device.

## Phase 5: pairing

- [x] Scanning a member's code shows a join request there. The device gets nothing before it is approved.
- [x] Both screens show the same short code. Design it so that nobody can make a key that matches another device's code.
- [x] ~~The member sees the new device's name as well as the code.~~ It cannot: the device has sent nothing but a refused handshake. The code identifies it (ADR 0013).
- [x] Approval takes a few seconds, not the 17 measured on the phone.

## Phase 6: less traffic and battery

- [x] Idle data on larger meshes. Ten devices used 4 to 8 KB a second each. Measure 0.10.0 at ten devices, set a target, and consider fewer links for phones. Done by slowing failed direct attempts: about 3 KB a second each.
- [x] Retries for a direct link slow down when they keep failing.
- [x] After a network change, try the local network at once. The direct link took two minutes to return.
- [ ] Measure the phone's battery and memory over a day.

## Phase 7: tests

- [x] Simulated: 0.10.0 and 0.11.0 mixed, updated in different orders, with one device left behind, one off during the switch, and one whose address changes.
- [x] Simulated: old and new devices changing the mesh at the same moment. A split heals in about six minutes, as between 0.10.0 devices; once all are updated they agree within a second.
- [x] Simulated: ten devices, splits, removals, strict routers, and no DNS.
- [ ] The ten point audit, with security and correctness reviews, and every finding fixed.
- [ ] Builds and tests on Linux, macOS, Windows, FreeBSD and Android.
- [ ] The test mesh on real devices, then our own mesh as the last migration test.

## Phase 8: release

- [x] Docs, API.md, the man page and the site in all repos, with the private mesh guide rewritten.
- [ ] Release notes that start with what to do: update every device, and do not turn off noscat-relay until the apps list it as no longer needed, or `noscat mesh relays` says `built in`.
- [ ] Lockstep 0.11.0 per `docs/releasing.md`, with noscat-relay 0.5.0.

## Known limit

If a stolen device and its owner's device remove each other at the same moment, and no third device has been heard from, the stolen one can win. Limiting who manages the mesh would close this. It was considered and left out of 0.11.0.

## Roadmap after this

| Version | What |
|---|---|
| 0.12.0 | Screens on Linux and Android (was 0.11.0), and on Windows if it fits |
| 0.13.0 | Bluetooth on Linux and Android (was 0.14.0). Most of its "relays through the mesh" phase is done by 0.11.0 |
| 0.14.0 | Internet proxy (was 0.15.0). Kept for now, may be dropped |
| 0.15.0 | macOS: the app, screens and Bluetooth (was 0.12.0). Last, so every feature is settled first |

The old 0.13.0 plan (two-way pairing, a private mesh without DNS) goes away: 0.11.0 covers it. Support for old relays is removed much later, perhaps at 1.0.

Carried over from the 0.10.0 audit: the Android toolchain update goes into 0.11.0, early. The private service names and shared name items stay with the screens plan in 0.12.0.
