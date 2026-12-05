# noscat 0.10.0 plan: services

0.10.0 makes members' services easier to share and safer to offer: each service is opened by name and has its own access rule, the apps get an Access section of their own, a device can offer services on other devices on its LAN, the desktop app suggests services already running, and a service can have backup hosts. It ships in lockstep in noscat, noscat-desktop and noscat-android. Planned 2026-12-01, ahead of the screen (now 0.11.0), which uses the Access section built here. Nothing in it depends on two-way pairing (0.13.0).

Decided 2026-12-01:

- **Each device decides** who may do what to it, as since 0.6.0. There are no rules for the whole mesh, and no member can change another device's rules.
- **Services are opened by name**, not only by port, and each has its own rule: everyone, chosen devices or nobody. An older device that asks by port gets the same rule; when its port cannot say which service it means, it is refused.
- **Updating never gives anyone more access.** Saved services keep today's services rule, blocks included, until it is changed, and each new permission has its own default.
- **Suggestions, never automatic sharing.** The list of running services stays on the device that found it; members see a service only once it is shared.

## Phase 1: services by name, with a rule each

- [x] Wire (`docs/nip-noscat.md`): open a service by name, a new stream tag 5 (`[5][u8 len][name]`, answered with Forward's status byte), used only with devices whose adverts carry `["open", "1"]`, since an older device ends a stream with an unknown tag rather than refusing it; others get Forward by port as today. Services on other LAN devices are advertised as `["lan-service", "<name>", "<kind>"]`, with no port, so older devices ignore them and never open a different service on the same port. (Decided 2026-12-04.) Open and `["open", "1"]` are in the spec; the `lan-service` tag goes in with phase 3.
- [x] A rule per service in `access.json`, checked on every new connection. A blocked device gets nothing; then the device's "use services" permission (today's services rule, allow or block); then the service's own rule (every service has one, see phase 2's decisions). A rule that stops allowing something ends what is open under it (0.9.0).
- [x] A rule stays with the service it was set on: a service that is deleted and its name reused starts with no rule of its own.
- [x] CLI (decided 2026-12-04): `noscat expose add <name> <port> [--allow <device>]... [--everyone | --nobody]`, then `noscat expose allow|deny <name> <device>` and `noscat expose rule <name> everyone|nobody|chosen`; `noscat access block|unblock <device>`. With no flag a service is for everyone behind the "use services" permission, which is today's behaviour, so existing scripts keep working; quick exposes and the default service too. The apps' share dialog starts at chosen devices. README, man page and `--help` together.
- [x] `noscat-client`, `noscat-ffi` and API.md.

## Phase 2: the Access section in the apps

The Access card becomes a section of its own, in four parts. Each app shows only what applies to it (on Android, sending).

Decided 2026-12-03:

- **Where it lives:** on the desktop, a sidebar page between Services and Settings, with a badge counting waiting requests (Ctrl+1..6). On Android, no new tab: a page opened from a row in Settings, and from a device's row menu straight to that device. Revisit the tab in 0.11.0 if screen requests make it a place people visit often.
- **Devices:** a list with a one-line summary per device ("Sends, terminal: ask", "Blocked"); choosing one opens its permissions, grouped by kind, each Allow, Ask or Block. No grid of devices against permissions: it outgrows the window by 0.15.0 and does not fit a phone.
- **Block:** at the top of a device's permissions; while it is on, the rest are greyed but keep their values, so unblocking restores them. Also in the device's More menu on the Devices page, with a confirmation.
- **Activity:** waiting requests (Allow, Deny), then open connections (Disconnect), then recent refusals grouped by device and permission ("Laptop, terminal, refused 4 times, last 10 min ago"). Kept 7 days or 200 entries, whichever is reached first, on the device only and out of logs and bug reports.
- **Defaults:** a change that affects anyone confirms first, naming the devices it changes; devices with their own rules are unchanged. Loosening to Allow uses the warning wording; tightening only confirms.
- **Services:** each of this device's services with its rule (everyone, chosen devices, nobody). The Services page's share dialog uses the same control.
- **Terminal warning:** shown once, when Allow is chosen for the terminal, not on every visit.
- **The old Settings card:** on the desktop, one summary line ("3 devices with their own rules, 1 waiting request") and Open Access. On Android the Settings row stays, as the way in, with the same summary under it.
- **A device's services are read from the service's rule:** on a device's page, a service set to chosen devices has a checkbox; one set to everyone or nobody is shown greyed with its rule and a link to Services. A device's page never changes a service's rule.
- **Every service has its own rule, behind a "use services" permission per device** (revised 2026-12-04). The permission is today's services rule, allow or block, kept as it is; a device it blocks uses no service, whatever the service's rule. Updating gives every saved service "everyone", so each device keeps exactly the access it had, and devices that join later are treated as today. A new service gets its rule in the share dialog. A device's page shows "Use services" above its list of services; Defaults has a "Use services" row for devices without rules of their own, beside sending and the terminal (later the screen and the proxy).
- **Tabs inside Access:** Devices, Services, Activity and Defaults are tabs in the page header, Activity with the waiting count. Android has Devices and Defaults in 0.10.0 and gains Activity in 0.11.0, when the phone has screen requests to answer.

- [x] **Devices:** everything one device may do, with a Block switch above the rest that overrides it without removing the device from the mesh.
- [x] **Services:** who may use each service, also reachable from the Services page; both edit the same rules.
- [x] **Activity:** waiting requests, recent refusals and open connections, each with a button to disconnect it. Kept on the device and limited in size.
- [x] **Defaults:** what devices without rules of their own may do, saying which existing devices a change affects. A change to everyone warns who it lets in.
- [x] Before allowing a terminal, say that a member with one can do what this user can, including change these rules.

Phase 2 is built in both apps (desktop `97e20a6`, Android `530fb03`); it is checked on the devices with the rest of the release.

## Phase 3: services on other LAN devices

Decided 2026-12-04:

- **The command** is the plan's example: `noscat expose add printer 192.168.1.50:80` (IPv6 as `[fd00::5]:80`), the address a literal IP. `Service` gains `host`, set only on the offering device.
- **Only private addresses:** `10/8`, `172.16/12`, `192.168/16`, `169.254/16` and IPv6 `fc00::/7`. Loopback is refused with "give the port alone", and public addresses are refused so a member cannot use a device to reach the internet (that is 0.15.0's proxy, with its own rules). IPv6 link-local is refused: one address cannot say its interface.
- **Openers forward by name:** `forward_service` (client, FFI, `noscat forward --service`), by port only with a member too old to open by name. A LAN service is advertised without its address or port, so it is opened by name only, and a port never reaches it.
- **This device's own link** to a LAN web service is the device's address (`http://192.168.1.50:80`), not a `localhost` URL.

- [x] Offer one IP address and port on the LAN, fixed by this device. No hostnames at first, so a DNS change cannot redirect it, and never a whole subnet. Nobody may use it until chosen. Wire: the `lan-service` tag in `docs/nip-noscat.md`.
- [x] HTTP and TCP first. HTTPS later: save the device's certificate and check it, never ignore certificate errors.
- [x] Docs: reserve the device's address on the router, or it may later belong to another device. The LAN device sees this device's address, not the member's, so Noscat's rules are the only check on who uses it.
- [x] The apps: the desktop's share dialog offers a device on the network, and both apps forward with `forward_service` and show a member's LAN services as on its network.

## Phase 4: suggested services

- [x] Desktop app and CLI (`noscat expose suggest [--all] [--network]`): list the ports this computer listens on, on Linux, Windows, macOS (desktop app in 0.12.0) and FreeBSD, without root. Name each by its program or a well-known port, otherwise "Unknown service on port N". **Share** opens the share dialog with its access choice, set to chosen devices; nothing is shared until then. **Not now** and **Don't ask again** stay on the device.
- [x] While the desktop app is open, offer a dev server when its port opens (the "later" of #21).
- [x] Never suggest Noscat's own ports, the Docker API or debugging ports. Warn about services that often have no login (databases, Redis, some AI model servers) and about services another user runs. Hide system services unless asked to show everything.
- [x] No Docker socket. No requests to an unknown port, except when the user asks to check one, on this computer, one port at a time.
- [x] The list stays out of logs and bug reports.
- [x] With phase 3: services other LAN devices announce (DNS-SD), as suggestions under the same rules.

Decisions: Linux reads `/proc/net/tcp` and `/proc/net/tcp6` itself, which lists every listening socket with its owner without root, and finds programs in `/proc/<pid>/fd`; the other systems use the `listeners` crate, which sees only sockets whose process this user may read, so "another user runs it" is Linux only. Suggestions name the program first and the port second, except for runtimes such as `node` and `python`, where the port says more (5173 is Vite). Checking an unknown port on request is left out: nothing in phase 4 contacts a port. Network suggestions use the mDNS crate FIPS already uses, offer the first private IPv4 address (an IPv6 link-local address needs its interface, which a saved address cannot keep), and run only when asked, since they send queries. Android has no suggestions: a phone offers no services yet. The desktop keeps Don't ask again in `settings.json` (`never_suggest`), and Not now until it restarts.

## Phase 5: backup hosts

- [x] A service name not tied to one device (for example `<service>.shared.localhost:7080`; reserve the label, and handle a device already using it), served by members this device chooses, in order. The same name on another member never adds it.
- [x] Stay with one host until it cannot connect; then open connections drop and a new sign-in may be needed. Never resend a request the first host may have received. No data sync between hosts.
- [x] Docs: every chosen host can receive that site's login cookies, so choose only hosts trusted with that login.
- [x] The apps: a shared name made from a service several members offer, with its hosts in order (the Services page on the desktop, the Services tab on Android).

Decisions (2026-12-04): the name is `<name>.shared.localhost`, kept on the opening device only (`shared-services.json`) and never announced; `noscat shared add NAME SERVICE@DEVICE...`, `list` and `remove`. Hosts are web services only: a TCP forward with backup hosts can come later. The proxy tries the host it is with first, then the others in order, online ones before offline ones, and stays with whichever answers, even once an earlier one is back; each host but the last gets 10 seconds. A failure is anything that stops the service opening (unreachable, refused by its rules, not offered), all before the browser's request is sent. Which host serves a name is not saved: a restart starts at the first. A member whose name gives the label `shared` is tagged, like a clash, even one that held it before.

## Release

- [ ] Netrig: a service by name, by port from an older device, a rule change that closes an open forward, a LAN target, and failover between backup hosts.
- [ ] Docs in all three repos, CI green, the netns suite, `tests/mdk-interop`, and the lockstep 0.10.0 per `docs/releasing.md`.
