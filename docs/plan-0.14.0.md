# noscat 0.14.0 plan: an internet proxy through a member

0.14.0 lets a device send its web traffic through a member it chooses, such as a home server, so sites see that member's address. It ships in lockstep in noscat, noscat-desktop and noscat-android. Planned 2026-12-01 as a release of its own, because it carries the biggest risks of the features planned that day. The design is reviewed before work starts.

Renumbered on 2026-12-19, when a relay in every device became 0.11.0 (`docs/plan-0.11.0.md`): this was 0.15.0. Kept for now, and may be dropped.

It is not a VPN: only apps set to use the proxy go through it, and browser features such as WebRTC can bypass it. It needs no root (ADR 0001). Android's `VpnService` stays shelved unless asked for.

## Proxy

- [ ] A SOCKS5 and HTTP proxy on loopback, with a password so other programs on the computer cannot use it. Browser support for SOCKS passwords varies, so the HTTP proxy may be the one to recommend there.
- [ ] Traffic leaves through the chosen member, which also looks up names when the app lets the proxy do it. TCP only at first.
- [ ] A permission of its own in the Access section (0.10.0), denied by default and never part of services.

## Protecting the exit's network

- [ ] By default the exit refuses itself, its LAN, its router's public address, cloud metadata addresses and other special addresses, for IPv4, IPv6 and IPv4 written as IPv6.
- [ ] It checks the address after the DNS lookup and connects to exactly that address, so the name cannot point somewhere else in between.

## Release

- [ ] Docs: sites see the exit's address; the exit sees which sites a device visits but not what it sends over HTTPS; a member that relays the traffic carries it too.
- [ ] Netrig: each refused address, a name that changes between lookups, a wrong password and a member without the permission.
- [ ] Docs in all three repos, CI green, the netns suite, and the lockstep 0.14.0 per `docs/releasing.md`.
