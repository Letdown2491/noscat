# noscat 0.9.0 plan: less traffic, more reliable

0.9.0 ships in lockstep in noscat, noscat-desktop and noscat-android.

Re-cut 2026-11-30: two-way pairing and a private mesh without DNS, planned for 0.9.0 until then, moved later so fixes that do not need them ship first. Re-cut again 2026-12-01: services are 0.10.0, the screen 0.11.0, macOS 0.12.0, two-way pairing and a private mesh without DNS 0.13.0 (`docs/plan-0.13.0.md`), Bluetooth 0.14.0 and an internet proxy 0.15.0.

Less traffic when idle (found 2026-11-29, on a phone running 0.8.0; the
first thing to do):

- [x] Find out what sends it. Netrig's new `island idle` scenario reproduces the phone: three idle members each sent and received 9.4 packets and 1.9 KB a second. Nearly all of it was FIPS between members (the relay connection: 45 TCP packets in 5 minutes). By type: link quality reports (MMP) 45% of messages, session reports and path MTU checks 20%, unchanged bloom filters (about 1 KB each) and tree announcements repeated every 5 s 18% of messages and 69% of bytes, QUIC's 10 s keepalive 13%, heartbeats 4%. Each non-report message earns a report pair, so the repeats also drove most of the reports.
- [x] Send less while nothing is happening. Unchanged bloom filters and tree announcements now repeat every 60 s (changes still go at once), and QUIC's keepalive is 25 s with a 75 s idle timeout (FIPS's 10 s heartbeat keeps NAT mappings open). With quieter links, FIPS refreshed an idle link reached by NAT traversal whenever one heartbeat interval passed without traffic, which an on-time heartbeat already allows; `third_party/` now waits for a missed heartbeat on an idle link (two intervals) and still refreshes after one when sent traffic goes unanswered. Result: about 3.9 packets and 0.5 KB a second per device. `island idle` checks it (at most 6 packets and 1000 bytes a second, no refreshes, links kept), and the full netrig suite passes. A member that vanishes now shows as connected for up to 75 s rather than about 30 s.
- [ ] Measure it again on a phone overnight, with wireless debugging off:
      traffic on Wi-Fi and on mobile data, battery use, and how long the
      processor stays awake with the screen off (about 84% of that time
      in the first measurement, with other apps and wireless debugging
      using Wi-Fi too, so Noscat's share is not known). Android estimated
      60 mAh in 11 hours for Noscat, which may leave out part of what the
      wakeups cost.

## Reliability

- [x] Netrig: the cone/cone, 3% loss, QUIC after a direct link scenario
      once in five runs never forms the direct link in 75 s (FIPS NAT
      traversal); reruns pass. Find out whether a punch retry is missing. On 2026-12-02 it passed 20 runs in a row (at one in five, 20 passes would happen about 1% of the time), so no retry is missing now; most likely the punch timing fix in `third_party/` or this release's quieter links ended it. If it comes back, `KEEP_LOGS` keeps the conntrack tables that show why.
- [x] Probes answer current members only, as QUIC connections already do, and traffic is forwarded only between current members. Both were open: a device answered a probe from a non-member relayed through a member that still listed it, and a member relayed for a device it had removed. Probes now check the member list, and the data plane gives FIPS a forwarding policy that admits only traffic between two of this device's members. Tests in `crates/noscat-core/tests/dataplane_streams.rs` (each fails without its fix); the full netrig suite covers the relayed paths that must keep working.
- [x] When an old connection times out after a new one to the same device
      has opened, the log does not say that connecting failed. (The client no longer sends `TunnelClosed` for it; covered by reading the code, as the race is hard to set up offline.)
- [x] `noscat expose --to` goes away, as its notice has said it would in
      0.9.0; `noscat up --to` replaces it. README, the man page and
      `--help` change with it.
- [x] Check whether `noscat up --to <ip:port>` reaches a device on the LAN today (it does: `the_default_service_can_be_another_device_on_the_lan` in `crates/noscat-client/tests/client.rs`, under the services rule; documented in README, the man page and `--help`), as this device's default service. Document it if it does, with the services access rule that applies, or say it does not.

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

## Access fixes

Found 2026-12-01 by reading the code; both confirmed by tests and fixed the same day (`blocking_a_member_ends_what_it_has_open` and `a_removed_member_loses_its_allows_and_keeps_its_blocks` in `crates/noscat-client/tests/client.rs`).

- [x] A rule that stops allowing something ends what is already open under it: blocking a member, changing a default, or resetting a member's rules closes its forwards, terminals and other streams. Today `set_access` saves the rule and refreshes the control offer, and nothing closes what is open (terminals can be ended separately).
- [x] A member removed from the mesh loses its allow rules and keeps its blocks, so a device added back with the same key starts from the defaults. Today its rules stay in `access.json`, so an old "always" for control would let it straight back into a terminal. A rejoin by readmission (ADR 0009) is not a removal, and this must work when this device missed both the removal and the add. As built: a readmission is one commit that never takes the member out of the roster, so it keeps its rules. A device that missed both the removal and the add cannot tell them apart from nothing happening, and keeps the rules; closing that needs the commits to say which leaf is new, and is left for later.

## Reachable setup

Proposed 2026-12-01. Decided 2026-12-02: not in 0.9.0; it gets its own release, since nothing else depends on it. The items stay here until that release has a plan.

- [ ] Use a public IPv6 address where the device has one. Otherwise offer, opt in and with no root, to ask the router to forward the port (UPnP IGD, NAT-PMP or PCP), renewing the mapping; if that fails, show the manual steps or suggest a VPS, and say so when the provider's CGNAT makes it impossible.
- [ ] A reachability check that cannot pass by mistake: a direct connection from an address this device has not contacted recently, never through another member. When that cannot be arranged, it says "Not confirmed".

## Left over from the 0.8.0 review

Moved here so that release was not held up by them. Apart from the cookie
fix, they change no behavior. Leave out cleanups in code that 0.13.0's
pairing work may replace:

- [x] Proxy: drop a `Domain` attribute from a service's `Set-Cookie`
      (today the response is copied raw, keep-alive framing and all;
      stripping needs response parsing). Done: the proxy parses each response head (lengths, chunks, no body after HEAD, 204 or 304, interim 1xx, raw after 101) and response bodies have no idle limit, so long polling still works.
- [x] Tests: `renamed`/`note_names`, `answer_waiting`, a bad token and
      `service_running`, `add_service` refusing a duplicate port and a
      33rd service, `service_argv` with `--reachable=`. Done (the duplicate port already had one).
- [x] Core cleanups: one `log_terminal`, one identity file mode check,
      `ADVERT_KIND` named for what it is (`FIPS_ADVERT_KIND` and `MEMBER_ADVERT_KIND`; the other two already had one copy each).
- [x] Desktop: `handle_event` as a pure function with tests (transfer id
      matching, chat acks, Stopped); a virtualized chat list (bubbles of
      varying height); one card and row helper for Settings, Services and
      Join; one helper for the spawn, generation check and update
      pattern.
- [x] Android: toast and clipboard helpers, one terminal event match,
      one `startIfWanted` call path, roster merge tests. Done in both apps (desktop: `apply_event` returning effects, a GPUI `list` for the conversation, `on_client`, `ui::card` and `ui::row`; Android: `Feedback.kt`, `toTerminal`, `ensureRunning`, `mergeRoster` with `RosterTest`).

## Release

- [x] Docs in all three repos, CI green, the netns suite,
      `tests/mdk-interop`.
- [x] Lockstep 0.9.0 per `docs/releasing.md`. Released 2026-12-02. The overnight phone measurement above is still to do on the released build.
