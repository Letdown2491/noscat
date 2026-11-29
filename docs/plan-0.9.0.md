# noscat 0.9.0 plan: two-way pairing, and a private mesh without DNS

0.9.0 ships in lockstep in noscat, noscat-desktop, noscat-android and
noscat-relay. It was phase 0 of 0.8.0 until the roadmap was re-cut on
2026-11-27 (`docs/plan-0.8.0.md` says why); Bluetooth follows in 0.10.0
(`docs/plan-0.10.0.md`).

Decided 2026-11-26. Joining becomes a two-way exchange of pairing codes,
on every mesh, and a private mesh needs no DNS, no certificate and no
plain socket: phases 2 to 4 of `docs/plan-no-dns.md`, in place of the
certificate pins once planned for 0.7.0. See
[ADR 0010](adr/0010-two-way-pairing.md). The relay over FIPS is also what
Bluetooth's relays through the mesh build on (0.10.0, phase 4), so this
comes first.

Pairing (every mesh, private or on public relays):

- [ ] The joiner scans or pastes any member's pairing code; that member's
      npub is the joiner's trust anchor. A member scans or pastes the
      joiner's code (its npub and name), and that act is the approval.
      Any member may approve, not only the one whose code was scanned
      (every device is an admin, ADR 0007).
- [ ] A pasted code (remote, or a headless machine over SSH) shows a short
      check code derived from the joiner's npub on both screens, to
      compare before approving; a scanned code skips it.
- [ ] The approving member records the approval in the group (the joiner's
      npub, an expiry of 15 minutes, single use). Any online member then
      commits the Add once the joiner's key package is in hand, so a phone
      that goes to sleep does not stall the join.
- [ ] `join` accepts a Welcome for a mesh in which the scanned member is a
      member (checked after staging), not only a Welcome from that exact
      device.
- [ ] Members see who added whom (an event in the client, a line in the
      CLI, a notice in both apps).
- [ ] Join requests go: no gift-wrapped request, no prompt anyone who
      knows your npub can trigger, no `mesh requests`. The CLI's
      `noscat join` prints this device's pairing code (and a terminal QR)
      and waits; `noscat mesh add <code>` approves.
- [ ] On a mesh on public relays, the approving member fetches the
      joiner's key package from the relays as `invite` does today.

A private mesh without DNS:

- [ ] Pairing codes carry the meeting point (`<host npub>@<ip:port>`)
      instead of a relay URL, and the group state keeps it current
      (no-dns phase 2).
- [ ] Members reach the mesh relay over FIPS at its host's npub, through a
      loopback forward; no hostname, no certificate (no-dns phase 3).
      noscat-relay listens on loopback only: nothing of it faces the
      internet.
- [ ] An approval tells the relay host to admit the joiner's npub in FIPS
      as a pending joiner: confined to the relay's service port (no
      streams, no access rules, no other service), dropped after one join
      or 15 minutes, a few at a time at most. Today FIPS admission means
      membership (`dataplane.rs`, `streams.rs`, ADR 0005); the pending
      joiner is the one exception and must stay that narrow. The joiner
      publishes its key package and gets its Welcome over that session.
- [ ] Netrig: a private mesh joined and used with DNS blocked and no relay
      port reachable from outside.

Not taken (ADR 0010): plain `ws://` for the join, a one-time guest key in
the QR, a key the inviter makes for the joiner, pinned certificates.

A relay in Rust (decided 2026-11-28; in 0.9.0 or 0.10.0, whichever the
relay over FIPS lands in):

- [ ] Replace noscat-relay (Go, khatru) with a relay in Rust, built on
      nostr-relay-builder, that any member can run: the relay over FIPS
      above and Bluetooth's relays through the mesh (0.10.0) both want
      it inside noscat. It carries over everything noscat-relay does
      today: members only (read from the mesh's members), NIP-42 login,
      only the kinds noscat uses, a joiner's narrow window, key package
      deletion by its author, rate limits keyed by /64, pruning of
      strangers' events, NIP-77, STUN. Why: noscat-relay now carries a
      vendored khatru (a data race fixed in `third_party/khatru`) and
      go-nostr's `NEG-ERROR` label (the spec says `NEG-ERR`), and both
      are left as they are until this replaces them.

Less traffic when idle (found 2026-11-29, on a phone running 0.8.0; look
at it early in 0.9.0):

- [ ] Find out what sends it. With the screen off, on Wi-Fi and with two
      other members connected, the Android app sent and received about 10
      packets and 2 KB a second: 175 to 190 MB a day, at about the same
      rate since 2026-11-27, so 0.8.0's final build did not start it.
      Count packets by type. To check first, from reading the settings
      only: FIPS link reports (every 1 to 5 s), its 5 s refresh and 10 s
      heartbeat timers, and QUIC's 10 s keepalive.
- [ ] Send less while nothing is happening, without dropping connections
      (NAT mappings have to stay open) or making reconnecting slower.
      Netrig covers both. A change inside FIPS goes in `third_party/` and
      its README's list.
- [ ] Measure it again on a phone overnight, with wireless debugging off:
      traffic on Wi-Fi and on mobile data, battery use, and how long the
      processor stays awake with the screen off (about 84% of that time
      in the first measurement, with other apps and wireless debugging
      using Wi-Fi too, so Noscat's share is not known). Android estimated
      60 mAh in 11 hours for Noscat, which may leave out part of what the
      wakeups cost.

Ideas, not decided:

- [ ] Starts that only talk to the relay (`mesh members`, `requests`,
      `invite`, and the FFI's `mesh_*` helpers when no client runs) could
      skip `hello`: today every start makes each member send a reply
      advert that every member decrypts, so the cost grows with the
      square of the mesh. Fine at a handful of devices; worth a start
      option in `ClientConfig` if meshes grow to dozens (raised in the
      2026-11-28 audit).

- [ ] A clipboard access rule, apart from send: today the send group
      covers files, chat and clipboard text alike, and the apps put
      shared text on the clipboard only after the user taps it (raised
      in the 2026-11-28 audit; kept as is for now). A fourth group, or a
      sub-rule of send, would let a device take files from a member but
      never clipboard text, or put a trusted member's text on the
      clipboard at once. Needs a rule in `access.json`, the access UI in
      both apps, and an answer for the wire (the clipboard stream would
      be authorized against the new group).

## Left over from the 0.8.0 review

Refactors and tests the review asked for that change no behavior, moved
here so the release is not held up by them:

- [ ] Proxy: drop a `Domain` attribute from a service's `Set-Cookie`
      (today the response is copied raw, keep-alive framing and all;
      stripping needs response parsing).
- [ ] Tests: `renamed`/`note_names`, `answer_waiting`, a bad token and
      `service_running`, `add_service` refusing a duplicate port and a
      33rd service, `service_argv` with `--reachable=`.
- [ ] Core cleanups: one `log_terminal`, one identity file mode check,
      `ADVERT_KIND` named for what it is.
- [ ] Desktop: `handle_event` as a pure function with tests (transfer id
      matching, chat acks, Stopped); a virtualized chat list (bubbles of
      varying height); one card and row helper for Settings, Services and
      Join; one helper for the spawn, generation check and update
      pattern.
- [ ] Android: toast and clipboard helpers, one terminal event match,
      one `startIfWanted` call path, roster merge tests.
- [ ] Netrig: the cone/cone, 3% loss, QUIC after a direct link scenario
      once in five runs never forms the direct link in 75 s (FIPS NAT
      traversal); reruns pass. Find out whether a punch retry is missing.

## Release

- [ ] Docs in all three repos (README, API, man page for `join` and
      `mesh add`, nip-noscat for pairing codes, approvals and the pending
      joiner, CONTEXT terms), CI green, netns suite, `tests/mdk-interop`.
- [ ] `docs/private-mesh.md` and `site/private-mesh.html` switch to the
      setup without a domain.
- [ ] noscat-relay listening on loopback only, in the same lockstep.
- [ ] Lockstep 0.9.0 per `docs/releasing.md`.
