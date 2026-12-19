# Set up a private mesh

This guide takes you from nothing to a Noscat mesh that runs entirely on
infrastructure you control: your own relay, your own STUN server, and your
devices. No company, no account, and no third-party server ever learns
which devices are in your mesh or where they are.

It comes in two parts:

- **[Simple setup](#simple-setup)**: seven steps of commands to copy, with
  a check after each. About 30 to 45 minutes, no programming needed. Start
  here.
- **[Advanced](#advanced)**: what each setting does, and other ways to run
  it: an ARM server, building from source, Docker, nginx, a second server,
  moving an existing mesh, locking the server down, and what this setup
  does not hide.

## What you end up with

```
                 your server (a small VPS)
        ┌──────────────────────────────────────────┐
        │  Caddy          HTTPS for the relay       │
        │  noscat-relay   members-only relay, STUN  │
        │  Noscat         a mesh member everyone    │
        │                 can reach                 │
        └──────────────────────────────────────────┘
             ▲                ▲                ▲
             │   end-to-end encrypted, device to device
             │                │                │
        your laptop      your desktop      your phone
```

- **The relay** (noscat-relay) passes the mesh's control messages between
  devices: who is a member, invitations, "I'm online here" notes. Every one
  is encrypted, and it serves only your mesh's devices.
- **The server's Noscat device** is a member like any other, with one
  extra job: everyone can reach it from the internet, so devices behind
  home routers and mobile networks connect through it when they cannot
  connect directly.
- **STUN** (built into the relay) tells your devices their public address,
  so they can connect directly where possible, without asking Google or
  anyone else.

### What "private, decentralized, trustless" means here

- **Private.** Membership, invitations and presence go only through your
  relay. Files, chat, forwards and terminals go device to device,
  end-to-end encrypted. Your devices never contact public Nostr relays or
  public STUN servers.
- **Decentralized.** There is no coordinator and no owner. Every member
  can invite and remove devices, and every member checks the group's
  state for itself (it is an MLS group, the IETF standard for group
  encryption). The server is just one member.
- **Trustless.** Each device makes its own key; there is no account to
  take over and no password to leak. The relay stores only encrypted
  messages it cannot read. When the server passes traffic between two of
  your devices, it cannot read that either: the encryption is between the
  two devices.

Some things it cannot hide (your hosting provider sees the server's
traffic, for one); they are listed under
[What this does not hide](#what-this-does-not-hide).

# Simple setup

## What you need

- **A server** with a public IPv4 address: any small VPS (1 CPU, 1 GB of
  RAM is plenty) running Debian 12 or 13, or Ubuntu 24.04. You need SSH
  access and `sudo`.
- **A domain name** (or a subdomain of one you own) that you can point at
  the server, for example `relay.example.com`.
- **Your devices**: Linux, macOS or Windows computers, and Android phones.

Throughout this guide, replace:

| Placeholder | With |
|---|---|
| `relay.example.com` | your relay's domain name |
| `203.0.113.10` | your server's public IPv4 address |

Every command in steps 1 to 5 runs **on the server**, over SSH, as your
normal user (not root). `sudo` is used only where needed.

## Step 1: Point your domain at the server, and open its ports

At your domain registrar or DNS provider, add an **A record** from
`relay.example.com` to `203.0.113.10`. Then open the server's ports, with
`ufw` (on Debian, `sudo apt install ufw` first):

```bash
sudo ufw allow OpenSSH
sudo ufw allow 80,443/tcp      # HTTPS for the relay
sudo ufw allow 41641/udp       # Noscat: devices connect to the server here
sudo ufw allow 3478/udp        # STUN: devices learn their public address here
sudo ufw enable
```

If your provider has a firewall in its web dashboard, open the same ports
there too.

**Check:** `ping -c 1 relay.example.com` from any computer shows
`203.0.113.10`. A new record can take a few minutes to apply.

## Step 2: Install Noscat on the server

```bash
curl -fsSL https://raw.githubusercontent.com/Letdown2491/noscat/main/packaging/install.sh | sh
noscat name server      # optional: the name your devices show (the hostname otherwise)
```

**Check:** `noscat --version` prints a version. If `noscat` is not found,
log out and back in.

## Step 3: Install the relay

On x86_64 servers (on ARM, see [An ARM server](#an-arm-server)):

```bash
mkdir -p ~/noscat-relay && cd ~/noscat-relay
curl -fsSL -o noscat-relay https://github.com/Letdown2491/noscat-relay/releases/latest/download/noscat-relay-linux-amd64
chmod +x noscat-relay
curl -fsSLO https://raw.githubusercontent.com/Letdown2491/noscat-relay/main/noscat-relay.service
curl -fsSL -o .env https://raw.githubusercontent.com/Letdown2491/noscat-relay/main/.env.example
```

Open `.env` (`nano .env`) and set these three lines; leave the rest as it
is. Save with Ctrl+O, Enter, Ctrl+X.

```bash
RELAY_URL="wss://relay.example.com"
MEMBERS_COMMAND="$HOME/.local/bin/noscat mesh members"
STUN_ADDR=":3478"
```

`RELAY_URL` must be exactly your domain with `wss://` in front (what each
line does: [The settings, explained](#the-settings-explained)). Then start
the relay as a service that runs at boot:

```bash
mkdir -p ~/.config/systemd/user
cp noscat-relay.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now noscat-relay
sudo loginctl enable-linger "$USER"     # keep your services running when you log out
```

**Check:** `journalctl --user -u noscat-relay -n 20` shows
`listening on 127.0.0.1:3340 for wss://relay.example.com` and
`STUN on udp [::]:3478`. `members: the source listed nobody` is expected:
there is no mesh yet.

## Step 4: Put HTTPS in front of the relay

Caddy gets a free certificate for your domain and renews it by itself:

```bash
sudo apt install caddy
```

Replace the contents of `/etc/caddy/Caddyfile` with these three lines
(`sudo nano /etc/caddy/Caddyfile`), then reload Caddy:

```caddyfile
relay.example.com {
    reverse_proxy localhost:3340
}
```

```bash
sudo systemctl reload caddy
```

**Check:** this prints a short description of the relay, with the name
"noscat relay". If it fails, wait a minute while the certificate is
issued.

```bash
curl -s -H 'Accept: application/nostr+json' https://relay.example.com
```

## Step 5: Create the mesh on the server

Start the server's Noscat device as a service, using only your relay and
telling the mesh it is reachable at its public address. Then create the
mesh (call it whatever you like; `home` here), make it private, and give
it your STUN server:

```bash
noscat --relay wss://relay.example.com --reachable 203.0.113.10:41641 service install
noscat mesh create home
noscat mesh private
noscat mesh stun add 203.0.113.10:3478
```

**Check:** `noscat mesh relays` says the mesh is **private** and lists
only `wss://relay.example.com`. Within a minute the relay's log shows
`members: 1 (was 0)`: the server is in.

## Step 6: Join your devices

Every new device joins the same way: it reads the server's **pairing
code**, asks to join, and you approve it on the server. Show the code:

```bash
noscat mesh qr
```

It prints a QR code and a line like
`noscat:npub1...?relay=wss%3A%2F%2Frelay.example.com`. Always use the whole
line: the `?relay=` part keeps the new device off public relays from its
very first message.

- **Android phone**: install the APK from the
  [Android releases](https://github.com/Letdown2491/noscat-android/releases),
  open it, tap **Scan pairing code** and scan the QR in your SSH terminal
  (make the window big enough to show it whole), or paste the line.
- **Desktop app**: install it from the
  [desktop releases](https://github.com/Letdown2491/noscat-desktop/releases),
  open it, paste the whole line into the join screen and press
  **Request to join**.
- **Command line** (any computer or Raspberry Pi): install Noscat
  ([`INSTALL.md`](../INSTALL.md) has every platform), then join, keeping
  the single quotes. After it is approved, `noscat service install` keeps
  it running in the background (no `--relay` needed: a device in a private
  mesh uses the mesh's relays by itself).

  ```bash
  noscat mesh join 'noscat:npub1...?relay=wss%3A%2F%2Frelay.example.com'
  ```

**Approve each device** on the server while it waits:

```bash
noscat mesh requests
```

It lists the devices that asked to join and asks `y/n` for each. **Check
the npub** against the one the new device shows on its screen before
answering `y`: the name is the device's own claim, the npub is its
identity. Once one app device is in, you can approve the rest from its
**Devices** tab instead (any member can approve, and any member's pairing
code works).

## Step 7: Check it works

```bash
noscat mesh members
```

Every device should be listed as **online** and **connected**; in the
apps, the ring around the Noscat logo turns green. Try it: send a chat
message or a file from your phone to your laptop. It goes device to device
(or through your server, encrypted, when the two cannot reach each other
directly).

## Day to day

- **Adding a device**: step 6 again, with any member's pairing code (in
  the apps: **Invite a device**).
- **Removing a lost or sold device**: on the server (or any member with
  the command line), `noscat mesh remove <its npub>`; `noscat mesh
  members` lists the npubs. Its key no longer opens anything in the mesh,
  and the relay refuses it within a minute. (The apps cannot remove other devices
  yet; a phone or computer leaving on its own uses **Forget mesh** in its
  Settings.)
- **Terminals and access**: each device decides what the others may do
  to it (send files and messages, use its forwarded services, open a
  terminal). The server has no app to ask you, so it refuses terminals
  until you allow a device: `noscat allow laptop control`. See the
  README's "Who may do what".
- **Updating**: on the server, run the install line from step 2 again
  and `noscat service install` with the same options as in step 5. For
  the relay, read its
  [changelog](https://github.com/Letdown2491/noscat-relay/blob/main/CHANGELOG.md),
  then run the lines below (a running program cannot be downloaded over,
  so the new one replaces it). The two can restart in either order. The
  apps update like any app.

  ```bash
  cd ~/noscat-relay
  curl -fsSL -o noscat-relay.new https://github.com/Letdown2491/noscat-relay/releases/latest/download/noscat-relay-linux-amd64
  chmod +x noscat-relay.new && mv noscat-relay.new noscat-relay
  systemctl --user restart noscat-relay
  ```

## If something is not working

| What you see | Likely cause and fix |
|---|---|
| A device stays "online" but never "connected" | UDP 41641 is blocked on the server (step 1, including the provider's firewall), or the address in `--reachable` is wrong. |
| Nothing ever connects (the apps stay amber), though `curl` works | `RELAY_URL` in `.env` does not match the domain exactly (`wss://`, no trailing slash), so every login is refused. Fix it and `systemctl --user restart noscat-relay`. |
| `curl https://relay.example.com` fails | The A record is not there yet, or TCP 80/443 is closed (Caddy needs both to get a certificate). `sudo journalctl -u caddy -n 50` says which. |
| A joining device waits forever | The request went to a member nobody is approving: run `noscat mesh requests` on the device whose code you used. Or the code was cut short: use the whole `noscat:` line. |
| Devices take a long time to connect directly | UDP 3478 is closed, so STUN does not answer: devices still connect, through the server. Open the port and restart the apps. |

Logs:

```bash
journalctl --user -u noscat -f           # the server's Noscat device
journalctl --user -u noscat-relay -f     # the relay
```

# Advanced

Nothing here is needed for the simple setup. Each section stands on its
own.

## The settings, explained

- **`RELAY_URL`** is the address devices use, and it must match exactly
  (`wss://`, your domain, no trailing slash): devices log in to the relay
  with their device key, and each login names the relay it is for, so a
  login for any other address is refused.
- **`MEMBERS_COMMAND`** is how the relay learns who may use it. It runs
  the command every minute (`MEMBERS_REFRESH_SECONDS`) and takes the first
  word of each line as a member's key, which is the npub in
  `noscat mesh members` output. A failed or empty answer keeps the
  previous list, and the last list is saved (`members.cache`), so the
  relay and the server's Noscat can restart in either order.
- **`STUN_ADDR`** turns on the relay's STUN server. Caddy proxies TCP
  only, so the UDP port is opened on the server itself.
- **`--reachable 203.0.113.10:41641`** tells the mesh where to find the
  server. Every mesh needs at least one member the others can reach; it
  carries traffic between two devices that cannot connect directly,
  without being able to read it.
- **`mesh private`** makes every device use only the mesh's relays, log
  in to them, and stop using public ones. It is stored in the mesh itself,
  so devices that join later follow it too.
- **The `?relay=` part of a pairing code** names the mesh's relays, so a
  new device's join request goes there and nowhere else.

The relay's other settings (retention, rate limits, message sizes) are in
its `.env` with their defaults, and in the relay's README.

## An ARM server

In step 3, and when updating, download `noscat-relay-linux-arm64` instead of
`noscat-relay-linux-amd64`. Everything else is the same: the install line
in step 2 picks the right Noscat by itself.

## Building from source

Every release ships prebuilt binaries with `SHA256SUMS`, but you can
build both yourself:

- **Noscat**, with a Rust toolchain: `cargo install --locked noscat`
  (other ways in [`INSTALL.md`](../INSTALL.md)). It installs to
  `~/.cargo/bin`, so use that path in `MEMBERS_COMMAND`.
- **The relay**, with Rust 1.89 or later and a C compiler:

  ```bash
  git clone https://github.com/Letdown2491/noscat-relay ~/noscat-relay
  cd ~/noscat-relay
  cargo build --release --locked && cp target/release/noscat-relay .
  cp .env.example .env
  ```

  Then carry on from "Open `.env`" in step 3.

## The relay in Docker

The relay's repository has a `Dockerfile` and a `docker-compose.yml`. Two
things differ from the simple setup:

- **The member list comes from a file.** A container cannot run the
  host's `noscat`, so the host writes the list and the container reads
  it. Put the file in its own folder and mount the folder, not the file:
  the list is replaced by renaming a new file over it, and a mount of the
  single file would keep showing the old one.

  ```bash
  mkdir -p ~/noscat-relay/members
  crontab -e      # add the line below
  ```

  ```
  * * * * * $HOME/.local/bin/noscat mesh members > $HOME/noscat-relay/members/new && mv $HOME/noscat-relay/members/new $HOME/noscat-relay/members/members.txt
  ```

  In `docker-compose.yml`, add `- ./members:/app/members:ro` under
  `volumes`, and in `.env` set `MEMBERS_FILE="/app/members/members.txt"`
  in place of `MEMBERS_COMMAND`.
- **STUN needs its port published.** Set `STUN_ADDR=":3478"` in `.env`
  and uncomment the `3478:3478/udp` line in `docker-compose.yml`.

Then `docker compose up -d`. Caddy on the host stays as in step 4. The
compose file publishes the relay on `127.0.0.1` only and trusts the
private address ranges as proxies (`TRUSTED_PROXIES`), which is safe only
while that port stays on loopback.

## nginx instead of Caddy

Any reverse proxy that passes WebSockets works. With nginx and a
certificate from certbot (`sudo apt install nginx certbot
python3-certbot-nginx`, then `sudo certbot --nginx -d relay.example.com`),
the relay's `location`, in the `server` block for your domain, is:

```nginx
location / {
    proxy_pass http://127.0.0.1:3340;
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_read_timeout 1h;
}
```

The relay takes the last `X-Forwarded-For` entry from a proxy on the same
machine, which is the address nginx adds. A proxy on another machine is
believed only when its address is in the relay's `TRUSTED_PROXIES`;
without that, every device would share the proxy's address and its rate
limits.

## A second server

One server is one place that can go down. A second, ideally with another
provider, gives the mesh a second relay and a second reachable member:

1. Set it up with steps 1 to 4, with its own domain
   (`relay2.example.com`) and address.
2. Join it to the mesh as a command-line device, with a pairing code from
   any member, and approve it:

   ```bash
   noscat mesh join 'noscat:npub1...?relay=wss%3A%2F%2Frelay.example.com'
   noscat --reachable 198.51.100.20:41641 service install
   ```

3. Add its relay and STUN server to the mesh, on either server:

   ```bash
   noscat mesh relays add wss://relay2.example.com
   noscat mesh stun add 198.51.100.20:3478
   ```

Every member moves to the new relay list by itself; each device uses a
new STUN list from its next start. Each relay reads the members from its
own server's Noscat, so both admit the same devices.

## Moving an existing mesh

A mesh that already runs on public relays can move onto your relay
without anyone rejoining. Set up the server with steps 1 to 4, join it to
the mesh as in [A second server](#a-second-server), step 2, and then, on
any member:

```bash
noscat mesh relays add wss://relay.example.com
noscat mesh private
noscat mesh relays remove wss://relay.snort.social   # and each other public one
noscat mesh relays                                # check
noscat mesh stun add 203.0.113.10:3478
```

`mesh private` is announced on the relays in use until then, so devices
that are offline pick it up when they come back. More detail is in the
relay's README, "Moving a mesh onto it".

## Locking the server down

The server is a full member of your mesh, so it deserves the same care
as your laptop:

- **SSH keys only**: set `PasswordAuthentication no` in
  `/etc/ssh/sshd_config` once your key works, then
  `sudo systemctl reload ssh`.
- **Security updates by themselves**: `sudo apt install
  unattended-upgrades`.
- **Decide what the server accepts.** Members may send it files and use
  its services by default, and terminals are refused until you allow a
  device. If the server is only there to keep the mesh running, refuse
  the rest too:

  ```bash
  noscat deny everyone send
  noscat deny everyone services
  ```

  `noscat allow <member> <group>` makes exceptions; the rules stay on the
  server, and no other member learns them.

## What this does not hide

- **Your hosting provider** sees the server's traffic: which IP addresses
  talk to it, when, and how much. Not what is said.
- **Your relay's domain name is public**: anyone can see it exists (HTTPS
  certificates are published in public logs), and anyone can look it up.
  Only your devices can use it.
- **The server is a full member.** Anyone who takes it over can do what
  any member can: invite a device, see who is in the mesh, use whatever
  your other devices allow it. See
  [Locking the server down](#locking-the-server-down).
- **The domain** brings in a registrar, a DNS provider and a certificate
  authority. None of them can read or forge your mesh's messages, but
  whoever controls the domain could redirect it and see which devices log
  in, and when. Why it is needed for now, and when that ends, is under
  [Without a domain](#without-a-domain).
- **Installing** downloads from GitHub once (Noscat, the relay and the
  apps). After that, running the mesh needs no outside site at all.

## Replacing a lost server

The server's identity and mesh state are in `~/.local/share/noscat`. Do
not copy them to a new machine: a new server joins as a new device. Set
it up with steps 1 to 4, join it to the mesh from any of your other
devices (as in [A second server](#a-second-server), step 2), add its relay
and STUN server, and remove the old server's npub
(`noscat mesh remove <npub>`) and its relay
(`noscat mesh relays remove <url>`). Your other devices keep their keys
and their place in the mesh. With [a second server](#a-second-server)
already in place, the mesh keeps running while you do this.

## Without a domain

The domain is there so the relay can have an HTTPS certificate, and for
now this guide needs it. A plain `ws://` relay on the server's IP address
works, but we no longer suggest it: the connection to the relay is not
encrypted. Messages stay end-to-end encrypted and signed, so nobody on the
way can read or forge them, but anyone between your devices and the
server (a café's Wi-Fi, an ISP) can see which device keys log in, when,
and how much they send, which is the metadata this setup is meant to
hide. Someone who can also change that traffic can reuse a device's login
to the relay: they still cannot read or forge anything, but they can see
the mesh's traffic pass and post junk that slows it down.

A later release is planned to remove the need for the domain: devices
would reach the relay through the mesh itself, encrypted end to end and
checked against the server's npub, with no domain, DNS or certificate,
and the relay would no longer face the internet. This guide will switch
to that once it is released.

## How it works

The README's Relays section, and the protocol in
[`nip-noscat.md`](nip-noscat.md).
