---
status: accepted
date: 2026-12-19
---

# Pairing is one scan and a code compared on both screens

ADR 0010 planned for two scans, because a device the mesh has never heard of cannot reach a relay inside it to ask. It turned out that it can ask without being let in: the handshake the mesh's devices refuse proves the caller's key, and that is all a join request has to say.

So the joining device scans a member's code, which names that member and up to three reachable ones with their addresses, and keeps calling. The member's screen shows that a device wants to join, also when only another member can hear it: a member tells the mesh when it shows its code, and the others pass requests on to it. Any member the code names may then let the device in. Both screens show the same eight characters, made from both devices' keys, and the person who sees them match approves. Only then is the device let in, and for 15 minutes only as far as the members' relays, until a member has added it.

The characters stand for the joining device's key, so the request of a stranger who knows a member's npub shows others. They hold 40 bits, made with scrypt at 64 MB, so finding a key with the same ones takes over a thousand years on one processor core, and the work has to be done anew for every device that is scanned.

## Considered options

- **Two scans (ADR 0010)**: no code to compare, but both devices need a camera or a way to paste, and it is twice the work.
- **The joining device's npub or its last characters**: what 0.10.0 showed. A key that shares the few characters people compare is cheap to find, since each try is fast.
- **A code that changes every time**: resists preparation completely, but needs an exchange of messages with a device nobody has let in yet.
- **One scan and a slow code (chosen)**.

## Consequences

- Two people who show codes at the same time get mixed up: requests go to the last one. The codes on the screens then differ, and showing the code again fixes it.
- A request has no name before it is approved, since the device could not send one. The code is what identifies it.
- Anyone who knows a member's npub and address can make a request appear. It gives them nothing, and shows at most once per 15 minutes per key, for up to 16 keys from one address.
- Two requests with the same code at the same time mean one imitates the other: neither can be added.
- Making the code takes a moment, so apps do it away from the screen's thread.
