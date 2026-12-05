# Noscat

*Like netcat, but over your own device mesh: end-to-end encrypted, no root, no accounts.*

Noscat joins your devices (a laptop, a server, a Raspberry Pi, a phone)
into one private mesh, wherever they are. Then you can:

- **send files** that resume if interrupted and are checked on arrival,
- **open a member's web services in your browser**, at addresses like
  `http://grafana.home-server.localhost:7080`, with no DNS or certificates,
- **forward ports** (SSH, a database) and pipe data, netcat style,
- **open a shell** on a member that allows it,
- **chat and share your clipboard** between devices.

[Website](https://nos.cat) ·
[Install](#install) ·
[Quick start](#quick-start) ·
[Apps](#apps) ·
[Private mesh guide](https://nos.cat/private-mesh.html) ·
[Using the CLI](#using-the-cli) ·
[Protocol](docs/nip-noscat.md)

## How it works

Each device makes its own Nostr keypair, and its npub is its address: no
email, phone number or account. Two separate layers do the rest:

- **Membership** is a [Marmot](https://github.com/marmot-protocol) group
  (MLS, the IETF group-encryption standard) carried by Nostr relays.
  Every member can check who is in the mesh, and any member can manage it.
- **Data** goes device to device over
  [FIPS](https://github.com/jmcorgan/fips), an end-to-end encrypted
  overlay keyed by the same identities, with QUIC streams on top. When two
  devices cannot connect directly, a reachable member passes their traffic
  on without being able to read it.

Relays never see who is in a mesh, device names, addresses or data. They
do see the traffic itself: which keys publish key packages and receive
invitations, and when. Your own [members-only relay](#relays) keeps that
off other people's servers.

Think Tailscale, but:

- no company runs the control plane: it is Marmot over any Nostr relays,
  and you can host every piece yourself (a White Noise account can even be
  invited into a mesh),
- there is no coordinator and no single owner: lose any device and the
  mesh carries on, as long as one that others can reach remains,
- everything runs in userspace on Linux, macOS, Windows, FreeBSD and
  Android: no root, no kernel module,
- it is written in Rust.

## Install

On Linux, macOS and FreeBSD (x86_64), into `~/.local/bin`:

```
curl -fsSL https://raw.githubusercontent.com/Letdown2491/noscat/main/packaging/install.sh | sh
```

With Homebrew, on macOS and Linux:

```
brew install Letdown2491/tap/noscat
```

On Windows, with Scoop:

```
scoop bucket add letdown2491 https://github.com/Letdown2491/scoop-bucket
scoop install noscat
```

**[`INSTALL.md`](INSTALL.md) has every option**: deb, rpm and apk packages,
the pacman repository, Nix, cargo, and building on FreeBSD. The Linux
packages are static, with no dependencies, for x86_64 and aarch64.

Every package ships shell completions (`noscat completions <bash|zsh|fish|powershell|elvish>`)
and a man page.

## Quick start

This uses public relays. For a mesh on your own server, follow the
[private mesh guide](https://nos.cat/private-mesh.html) instead.

1. On a device others can reach from the internet (a server, or one with
   UDP 41641 forwarded to it), create the mesh and leave it running:

   ```
   noscat mesh create home
   noscat up --reachable
   ```

2. `up` prints a pairing code. On another device:

   ```
   noscat mesh join <pairing code>
   ```

3. The first device prints an `invite npub1...` line. Check that the npub
   matches the one on the new device, then type that line. The new device
   is in.

4. Run `noscat up` on the new device too, then try it from there:

   ```
   noscat mesh members
   noscat send ./report.pdf <npub>
   ```

`noscat service install` keeps a device running
[in the background](#running-in-the-background).

## Apps

- **[Noscat for Android](https://github.com/Letdown2491/noscat-android)**:
  join by scanning a code, then chat, send files, open members' services,
  forward ports, share the clipboard and open terminals.
- **[Noscat for desktop](https://github.com/Letdown2491/noscat-desktop)**
  (Linux): all of that (joining by pasting the code), plus offering this
  computer's services and hosting terminals for other members.

Neither app can create a mesh yet: a device running the CLI does that.
Once in, the apps approve join requests like any member.

To keep a mesh off public relays, run
**[noscat-relay](https://github.com/Letdown2491/noscat-relay)**, a
members-only relay for one mesh.

## Using the CLI

### The device

Each machine is one device. Its state (identity and mesh) lives in the
platform data directory (`~/.local/share/noscat` on Linux,
`~/Library/Application Support/noscat` on macOS, `%APPDATA%\noscat` on
Windows); `--dir` or `NOSCAT_DIR` picks another. `NOSCAT_IDENTITY` (hex
or nsec) supplies the identity instead of the stored file. `noscat keygen`
prints a throwaway npub (`--show-secret` adds its secret key); devices
create their own identity, so it is rarely needed.

```
noscat id      # this device's npub and its QR (in a mesh, `noscat mesh qr`)
noscat up      # run it: receive files, chat, serve members (Ctrl-C to stop)
```

Only one process runs a device. While `noscat up` runs, every other
`noscat` command on the same directory goes through it; when nothing
runs, a command starts the device just for itself. If `noscat up` starts
while such a command still holds the device, it waits for it (up to 30 s)
instead of failing; a second `noscat up` fails at once.

`--verbose` prints more logs (`RUST_LOG` overrides it). `man noscat` and
`noscat <command> --help` describe every command and option.

### Running in the background

`noscat service install` keeps `noscat up` running at login, and at boot
on Linux, with whatever options you give it, global ones included:

```
noscat --reachable service install --to 127.0.0.1:22
noscat service status      # running? (on Linux, latest log lines too)
noscat service uninstall
```

On Linux it writes a systemd user unit (`~/.config/systemd/user/noscat.service`),
starts it, and enables lingering so it also runs at boot and after logout;
logs are in `journalctl --user -u noscat`. On macOS it is a launchd agent
logging to `~/Library/Logs/noscat.log`. Installing again replaces it.
While the service runs, every other `noscat` command goes through it.

Distribution packages also ship a plain user unit:
`systemctl --user enable --now noscat`, with options for `up` in
`~/.config/noscat/service.env` (`NOSCAT_UP_ARGS=--reachable`).
Homebrew's `brew services start noscat` runs a plain `noscat up`.

### A mesh

For a mesh that touches no third-party server at all (your own relay and
STUN on a small server), follow the step-by-step guide:
**[`docs/private-mesh.md`](docs/private-mesh.md)**. The quick version, on
public relays:

On the first device:

```
noscat mesh create home
noscat up --reachable          # this one has UDP 41641 forwarded, or a public address
```

On each new device:

```
noscat mesh join <pairing code or npub of a device in the mesh>
```

The pairing code is what `noscat mesh qr` (or `up`) prints on a member:
`noscat:<npub>`, plus the mesh's relays in a private mesh. `mesh join` prints the new
device's npub and QR, sends the device it names a join request and waits. On that device, `up` prints

```
# 🙋 laptop (npub1...) asks to join; type `invite npub1...` to add it
```

Check that npub against the one on the new device, then type the
`invite` line, and the new device is in. `noscat mesh invite <npub>` on any
member adds it too. `mesh join` waits 10 minutes (`--timeout <secs>`
changes it). On a phone you scan the QR instead
of typing the npub. In the apps a request shows on the Devices tab with
Approve and Decline.

When `up` runs as a service there is no terminal to type into. Run
`noscat mesh requests` instead: it lists the devices that asked in the
last 15 minutes and asks y/n for each (a name is the device's own claim,
so check the npub on its screen). Not in a terminal, it only lists them.

To skip approving while you set up devices, run `noscat up --accept-joins`:
every device that asks is invited. A join request only needs this
device's npub, which is not secret (its key packages on relays carry it),
so leave the flag off once your devices are in.

Every member can invite and remove:

```
noscat mesh members            # who is in, names, presence, who is still joining
noscat mesh remove <npub>
noscat mesh leave              # this device leaves (waits up to 2 minutes; --timeout changes it)
```

Changing the mesh (its members, relays, STUN servers, or whether it is
private) needs one of its relays. With none reachable, the change fails
with "no relay reachable" and nothing changes; connections between
members go on.

A device that fell behind the mesh for good (offline past what the
relays keep, or on the losing side of a split) is readmitted on its own:
it asks, and a member gives it a fresh place, with no prompt. One that
never opened its invitation (`mesh members` shows it as never joined)
gets the same by running `mesh join` again.

### A shell on another device

`noscat shell laptop` opens laptop's login
shell (cmd on Windows) in your terminal, as laptop's user. Laptop asks first (in its app)
unless it already allows you; a server with no app refuses until you run
`noscat allow <you> control` on it. On the host, `noscat sessions` lists
open sessions and `noscat sessions end <id>` ends one; each is logged in
`terminal.log` in the state directory.

### Who may do what

Each device decides what every member may do to it,
in three groups: `send` (files, chat, clipboard), `services` (forwards)
and `control` (the terminal). Send and services are
allowed by default; control asks on first use, and a device with no app
to answer (a server running `noscat up`) refuses it unless you allow it
ahead of time. The rules stay on the device; other members never see
them.

A change applies at once to what is already open: denying a member ends its open forwards, incoming files or shell sessions in that group. A member removed from the mesh loses what you allowed it and keeps what you denied, so if it is added back it starts from the defaults.

```
noscat access                      # the rules, and recent refused or asked requests
noscat allow laptop control        # a member by name or npub
noscat allow laptop control --once # just its next request (or the waiting one)
noscat deny everyone send          # the default for every member
noscat ask laptop control          # ask on first use again (control only)
noscat access reset laptop         # the defaults apply to it again
noscat access block laptop         # nothing at all, rules kept; `unblock` lifts it
```

Blocking a member refuses it everything, whatever its rules, and ends what it has open, without removing it from the mesh.

### Reachability

Every mesh needs at least one member the others can
reach from the internet: a home server with a forwarded UDP port, a VPS,
anything with a public IPv6 address. Start it with `--reachable` (learn
the address by STUN) or `--reachable <ip:port>` (required in a private
mesh without STUN servers of its own); it listens on UDP 41641
unless `--listen` says otherwise. Members behind NAT reach
each other directly where they can and through that member otherwise.
Members on the same LAN find each other by mDNS (`--no-lan` turns that
off), and `--peer <npub>@<ip:port>` (repeatable) gives a device's known
address.

### Sending things

Targets are npubs (or `noscat:` URIs from a QR). Only members can be
reached, and only members can reach you.

```
noscat send ./report.pdf <npub>        # resumes if interrupted; verified by sha256
noscat chat <npub> lunch at noon?
noscat clip <npub>                     # your clipboard becomes theirs
```

Received files go to `~/Downloads` (`up --out <dir>` changes it).

### Ports

A member's *default service* is whatever it exposes:

```
noscat up --to 127.0.0.1:22
noscat forward <npub> --port 2222          # on another member; then: ssh -p 2222 localhost
```

A forward listens on 127.0.0.1. `--bind <ip>` picks another address;
anyone who can reach it can use the forward.

The default service can also be another device on this member's LAN, such as `noscat up --to 192.168.1.50:80` for a printer's page. Members who may use services (the `services` group) reach it, and the LAN device sees this member's address, not theirs, so Noscat's rules are the only check on who uses it. Reserve the device's address on the router, or it may later belong to another device.

### Services

A member offers local ports by name; members' browsers open web services
at `*.localhost` URLs while their `noscat up` runs (no DNS, no
certificate: browsers send `*.localhost` to their own machine, and the
proxy there carries it to the member, end to end encrypted):

```
noscat expose add grafana 3000             # on "Home Server"; saved
noscat expose add db 5432 --tcp            # not for browsers
noscat expose 5173                         # a quick expose, until Ctrl-C (a dev server)
noscat expose list                         # this device's with who may use each, then every member's with its URL
noscat expose remove db
```

Removing a service, or saving it again with a new port or address, ends what members have open on it.

Each saved service also has a rule of its own: everyone, chosen devices or nobody. A member needs both that and the `services` group (`noscat access`). Without a flag a service is for everyone, as before 0.10.0:

```
noscat expose add grafana 3000 --allow laptop --allow phone   # only these two
noscat expose add db 5432 --tcp --nobody   # nobody yet
noscat expose allow db laptop              # add a device (the rule becomes chosen devices)
noscat expose deny grafana phone           # take one off
noscat expose rule grafana everyone        # everyone, chosen or nobody
```

A rule that stops allowing a member ends what it has open on that service. Removing a service drops its rule, so a new service by the same name starts without it.

Each is a port on that device's loopback: `127.0.0.1`, or `::1` when
nothing answers there (Vite's default on many systems).

A device can also offer a service on another device on its network, such as a printer or a NAS, by its address and port:

```
noscat expose add printer 192.168.1.50:80 --allow laptop   # a web page on the network
noscat expose add nas 192.168.1.20:22 --tcp                  # nobody may use it yet
```

To see what this computer could share, ask for suggestions. Each comes with the command that shares it, and nothing is shared until you run one:

```
noscat expose suggest                      # programs listening here, named by program or port
noscat expose suggest --all                # system services too
noscat expose suggest --network            # also what devices on the network announce (printers, NAS)
```

Suggestions read the system's own list of listening ports and never contact a port. Noscat's own ports, admin APIs (Docker, Caddy) and debugging ports are never suggested, and services that often have no login (Redis, MongoDB, Ollama and similar) carry a warning.

The address must be a private IP address on this network (`10.x`, `172.16` to `172.31`, `192.168.x`, `169.254.x`, or IPv6 `fc00::/7`), never a hostname, so a change in DNS cannot send members somewhere else, and never the cloud metadata address `169.254.169.254`. Without a flag nobody may use it until you choose devices, and the same goes for a service on this device you turn into one on the network. Reserve the device's address on your router, or it may later belong to another device. The LAN device sees this device's address, not the member's, so Noscat's rules are the only check on who uses it. Members see such a service without its address, and open it by name; members on Noscat before 0.10.0 do not see it.

On another member running `noscat up`, open
`http://grafana.home-server.localhost:7080` (`http://localhost:7080` lists
them all; `--proxy-port` moves it); a quick expose at
`http://5173.home-server.localhost:7080`. A service gets requests only
from its own pages, a typed URL or an app, and links from `*.localhost`
pages; other web sites and other members' services are refused. A TCP
service is forwarded instead:

```
noscat forward <npub> --port 15432 --service db
```

`--remote-port 5432` reaches the same service by its port, but only a service on the member itself; a service on its network is reached by name.

Safari has not been tested with `*.localhost` URLs. Where a browser does
not open one, forward the service the same way (`--port 13000
--service grafana` for grafana above) and open `http://localhost:13000`.
A site that depends on its address may behave differently there.

When several members run the same web app, such as a copy of a photo library on two servers, one name can stand for all of them. It opens the first that answers, and stays with it until it cannot connect; then it moves to the next and stays there:

```
noscat shared add photos immich@"Home Server" immich@nas   # http://photos.shared.localhost:7080
noscat shared list                                          # each name, its hosts, and which serves it now
noscat shared remove photos
```

The name is kept on this device only. The hosts share no data, so moving to another may need a new sign-in, and what was open on the first drops. Every host you choose can receive the site's login cookies, so choose only hosts you trust with that login. No host may install a service worker there, since it would keep answering after the name moved on, so a web app that needs one to work offline does not get it through a shared name.

Who may connect is the member's services access group (`noscat access`) and the service's own rule (`noscat expose list`).
The proxy refuses requests from other web sites; other users of the same
machine can reach it, as they can a forward.

### Netcat mode

```
noscat serve                       # on A: bridges the first member stream to stdio
echo hello | noscat pipe <A's npub>
```

### Chat

`noscat up` includes a terminal chat: incoming messages print as
`# 💬 <name>: <text>`, and you reply by picking a member and typing:

```
to                       # list members
to laptop                # pick one by name or npub prefix
hello from the server    # every following line goes to them
clip                     # share your clipboard
invite <npub>            # add a device that asked to join
```

### Names and presence

Each device has a name (`noscat name <new name>` saves one, `--name`
overrides it for a run, default the hostname; the desktop app uses the
hostname and the Android app the phone model, both changeable in
Settings) and sends it with its advert, inside the group, every two
minutes. A rename goes out at once, so members see it within seconds,
with no restart. A member is online while its latest advert is under ten minutes
old, and connected while data can reach it (a direct link or a live
connection; `noscat up` keeps one to every online member). Online but not
connected means it is on another network and no member is reachable from
the internet.

### Relays

**Run your own:** [noscat-relay](https://github.com/Letdown2491/noscat-relay)
is a members-only relay for one mesh. It carries only Noscat's events and
serves only your devices, so who is in the mesh, who gets invited and when
each device is online stay off third-party relays. Put it on the server that
runs your reachable member, then make the mesh private (below); the guide in
[`docs/private-mesh.md`](docs/private-mesh.md) walks through all of it.
Without one, Noscat uses public relays.

Relays carry only the mesh's encrypted control traffic (membership changes,
invitations, key packages, relay lists and presence adverts); data goes
device to device. By default Noscat uses three relays from different
operators: `wss://relay.snort.social`, `wss://relay.ditto.pub` and
`wss://nostr.mom`, chosen because each accepts every event kind Noscat uses
from a brand-new key, completes a join on its own, and is reachable from
mobile networks. A mesh also remembers the relays it was created with, and
members use both sets.

`--relay <url>` (repeatable) replaces the defaults, for example with your own
relay. Each relay connects in the background and is retried for as long as
the device runs, so one being down at start, or dropping later, costs
nothing: a publish goes to all of them and succeeds on the first that
accepts. A device coming back after a while catches up with each relay by
NIP-77 set reconciliation where the relay supports it (noscat-relay
does), so nothing is missed however many events arrived at once; with
other relays it pages back through history. Noscat sends each event once
per relay (again only if that relay was not connected), and republishes the device's relay lists only when they
change or once a week.

### A mesh's own relays, and private meshes

Any member can change the
relays a mesh lists, and make it private:

```
noscat mesh relays                         # the mesh's relays, and whether it is private
noscat mesh relays add wss://relay.example
noscat mesh relays remove wss://nostr.mom
noscat mesh stun add 198.51.100.7:3478     # STUN from the mesh's own relay
noscat mesh private                        # devices use only the mesh's relays
noscat mesh shared                         # devices use their own relays too
```

In a private mesh every device uses only the mesh's relays, logs in to
them with its device key (NIP-42), and drops its own and the public ones.
That is meant for a members-only relay you run yourself, such as
noscat-relay. Noscat never logs in to any other relay. Add the relay
first and check members reach it, then go private. A private mesh's QR
(`noscat mesh qr`, or the one `up` prints) names its relays
(`noscat:<npub>?relay=wss%3A%2F%2F...`), so a new device that scans it
joins through them alone: from its first moment it uses only those relays,
so not even its key package reaches the public ones. (A `noscat up`
already running when `mesh join` is called has used its relays since it
started.)

STUN (how a device behind NAT learns its public address) comes from the
mesh too. noscat-relay answers it when started with `STUN_ADDR=":3478"`;
add it with `noscat mesh stun add <its ip>:3478`. A private mesh without
STUN servers of its own uses none, so no third party learns its devices'
addresses: they connect through the reachable member instead. A shared
mesh without any uses public STUN servers. Each device takes a new list
at its next start; `--stun` overrides it.

## Development

This is version 0.10.0. The protocol is specified in
[`docs/nip-noscat.md`](docs/nip-noscat.md), the API the apps build on in
[`API.md`](API.md), and the design decisions in [`docs/adr/`](docs/adr/).

- `crates/noscat-core`: the library: `dataplane` (FIPS), `streams` (QUIC
  over FIPS), `marmot` (the mesh group), `device` (the runtime tying them
  to relays), `apps` (file transfer, text, TCP forwarding, terminal),
  `access` (who may do what to this device), `services` (the local ports
  it offers by name).
- `crates/noscat-client`: the UI-facing layer: one `Client` per device
  with an event stream. Graphical clients embed it.
- `crates/noscat-ffi`: UniFFI bindings over `noscat-client` for mobile
  apps (Kotlin today, Swift later).
- `crates/noscat`: the CLI: a terminal skin over `noscat-client`.

The apps contain no protocol code: it all lives here.

Builds run in a container, so the host needs no Rust toolchain:

```
# Build the dev image (once, and whenever containers/ changes):
podman build -t localhost/noscat-dev -f containers/noscat-dev.containerfile containers/

# Build / test (use :z, not :Z, on shared volumes on SELinux hosts):
podman run --rm -v noscat-cargo-home:/usr/local/cargo:z -v "$PWD:/work:Z" \
  -w /work localhost/noscat-dev sh -c "cargo test --workspace"

# A release binary at target/release/noscat (static builds come from CI):
podman run --rm -v noscat-cargo-home:/usr/local/cargo:z -v "$PWD:/work:Z" \
  -w /work localhost/noscat-dev cargo build --release -p noscat
```

Without a container, building on glibc Linux needs the libdbus and libclang
development packages (`libdbus-1-dev libclang-dev` on Debian and Ubuntu,
`dbus-devel clang-devel` on Fedora): the FIPS data plane links them for
its Bluetooth transport. macOS, Windows and musl builds need nothing extra.

Beyond `cargo test`, two harnesses check what unit tests cannot:
`tests/netrig/run.sh` (NAT and packet loss in network namespaces) and
`tests/mdk-interop/run.sh` (interop with White Noise's MDK).

## License

MIT
