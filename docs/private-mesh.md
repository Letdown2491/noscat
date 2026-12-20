# Set up a private mesh

Every Noscat mesh is private: its devices are its own relays, and no company, account or other server is involved. This guide adds the one thing that makes a mesh work everywhere, all the time: a small server of yours that the other devices can always reach.

It comes in two parts:

- **[Simple setup](#simple-setup)**: four steps of commands to copy, with a check after each. No domain name and no programming needed. Start here.
- **[Advanced](#advanced)**: a computer at home instead of a server, a second server, updating a mesh from before 0.11.0, locking the server down, and what this setup does not hide.

## What you end up with

```
                 your server (a small VPS)
        ┌──────────────────────────────────────────┐
        │  Noscat         a mesh member everyone    │
        │                 can reach, on UDP 41641   │
        └──────────────────────────────────────────┘
             ▲                ▲                ▲
             │   end-to-end encrypted, device to device
             │                │                │
        your laptop      your desktop      your phone
```

The server runs the same Noscat as your laptop and is a member like any other. Because the internet can reach it, it does three things for the rest:

- **It connects devices that cannot connect directly**, such as a phone on mobile data and a computer behind a home router. It passes their traffic on without being able to read it.
- **It tells devices their public address** (STUN), so they can connect directly where possible, without asking Google or anyone else.
- **It is always on**, so a device that was away hears from it what changed in the mesh. Every device keeps and passes on those messages; the server is just the one that is never asleep.

### What "private, decentralized, trustless" means here

- **Private.** Membership, invitations and presence go only between your devices. So do files, chat, forwards and terminals, all end-to-end encrypted. Your devices contact no public Nostr relays and no public STUN servers.
- **Decentralized.** There is no coordinator and no owner. Every member can invite and remove devices, and every member checks the group's state for itself (it is an MLS group, the IETF standard for group encryption). The server is just one member.
- **Trustless.** Each device makes its own key; there is no account to take over and no password to leak. When the server passes traffic between two of your devices, it cannot read it: the encryption is between the two devices.

Some things it cannot hide (your hosting provider sees the server's traffic, for one); they are listed under [What this does not hide](#what-this-does-not-hide).

# Simple setup

## What you need

- **A server** with a public IPv4 address: any small VPS (1 CPU, 1 GB of RAM is plenty) running Debian 12 or 13, or Ubuntu 24.04, on x86_64 or ARM. You need SSH access and `sudo`.
- **Your devices**: Linux, macOS or Windows computers, Raspberry Pis, and Android phones, all on Noscat 0.11.0 or newer.

Throughout this guide, replace `203.0.113.10` with your server's public IPv4 address. Steps 1 and 2 run **on the server**, over SSH, as your normal user (not root). `sudo` is used only where needed.

## Step 1: Open the port and install Noscat on the server

Open one port, with `ufw` (on Debian, `sudo apt install ufw` first):

```bash
sudo ufw allow OpenSSH
sudo ufw allow 41641/udp       # Noscat: devices connect to the server here
sudo ufw enable
```

If your provider has a firewall in its web dashboard, open the same port there too. Then install Noscat:

```bash
curl -fsSL https://raw.githubusercontent.com/Letdown2491/noscat/main/packaging/install.sh | sh
noscat name server      # optional: the name your devices show (the hostname otherwise)
```

**Check:** `noscat --version` prints 0.11.0 or newer. If `noscat` is not found, log out and back in.

## Step 2: Create the mesh

Start Noscat as a service, telling it the address it is reachable at, and create the mesh (call it whatever you like; `home` here):

```bash
noscat --reachable 203.0.113.10:41641 service install
noscat mesh create home
```

**Check:** `noscat mesh relays` says `relays: built in`.

## Step 3: Join your devices

Every new device joins the same way: it reads the server's **pairing code**, asks to join, and you approve it on the server. Show the code:

```bash
noscat mesh qr
```

It prints a QR code and a line that starts with `noscat:npub1`. Always use the whole line: it says where the mesh is.

- **Android phone**: install the APK from the [Android releases](https://github.com/Letdown2491/noscat-android/releases), open it, tap **Scan pairing code** and scan the QR in your SSH terminal (make the window big enough to show it whole), or paste the line.
- **Desktop app**: install it from the [desktop releases](https://github.com/Letdown2491/noscat-desktop/releases), open it, paste the whole line into the join screen and press **Request to join**.
- **Command line** (any computer or Raspberry Pi): install Noscat ([`INSTALL.md`](../INSTALL.md) has every platform), then join, keeping the single quotes. After it is approved, `noscat service install` keeps it running in the background.

  ```bash
  noscat mesh join 'noscat:npub1...'
  ```

**Approve each device** on the server while it waits:

```bash
noscat mesh requests
```

It lists the devices that asked to join, each with a short code such as `QQG6-HG29`, and asks `y/n` for each. The new device shows a code too. **Answer `y` only if the two codes are the same**: that proves the request comes from the device in front of you. Once one app device is in, you can approve the rest from its **Devices** tab instead (any member can approve, and any member's pairing code works).

## Step 4: Check it works

```bash
noscat mesh members
```

Every device should be listed as **online** and **connected**; in the apps, the ring around the Noscat logo turns green. Try it: send a chat message or a file from your phone to your laptop. It goes device to device (or through your server, encrypted, when the two cannot reach each other directly).

## Day to day

- **Adding a device**: step 3 again, with any member's pairing code (in the apps: **Invite a device**).
- **Removing a lost or sold device**: on the server (or any member with the command line), `noscat mesh remove <its npub>`; `noscat mesh members` lists the npubs. Its key no longer opens anything in the mesh, and every member refuses it as soon as it hears of the removal. (The apps cannot remove other devices yet; a phone or computer leaving on its own uses **Forget mesh** in its Settings.)
- **Terminals and access**: each device decides what the others may do to it (send files and messages, use its forwarded services, open a terminal). The server has no app to ask you, so it refuses terminals until you allow a device: `noscat allow laptop control`. See the README's "Who may do what".
- **Updating**: on the server, run the install line from step 1 again and `noscat service install` with the same options as in step 2. The apps update like any app.

## If something is not working

| What you see | Likely cause and fix |
|---|---|
| A device never gets past joining, or stays "online" but never "connected" | UDP 41641 is blocked on the server (step 1, including the provider's firewall), or the address in `--reachable` is wrong. |
| A joining device waits forever | Nobody is approving it: run `noscat mesh requests` on the device whose code you used. Or the code was cut short: use the whole `noscat:` line, in single quotes. |
| The two codes differ | The request is from another device. Answer `n`, show the pairing code again and scan it once more. |
| The app says to update first | The device or the mesh runs a Noscat older than 0.11.0. Update it, then join again. |

Logs:

```bash
journalctl --user -u noscat -f
```

# Advanced

Nothing here is needed for the simple setup. Each section stands on its own.

## A computer at home instead of a server

Any computer that stays on will do. On your router, forward UDP port 41641 to it, then run steps 1 and 2 there. If your home's public address changes now and then, leave the address out, and Noscat finds it by itself:

```bash
noscat --reachable service install
```

If it is the mesh's only reachable device, it has no other device to ask, so it asks a public STUN server for its address. That server learns your home's address and nothing about the mesh. Devices that were away while the address changed may not find the mesh until they are back on its network, so a second reachable device helps here most.

Some providers put many homes behind one address (CGNAT), and then forwarding a port does nothing. `noscat mesh members` says whether a device on another network has confirmed that yours can be reached.

## A second server

One server is one place that can go down. A second one, ideally with another provider, keeps devices connected while the first is off. Set it up with step 1, with its own address, join it with a pairing code from any member, and approve it:

```bash
noscat --reachable 198.51.100.20:41641 service install
noscat mesh join 'noscat:npub1...'
```

That is all: both are relays, both answer STUN, and pairing codes name both.

## A mesh from before 0.11.0

Nobody joins again. Update every device, in any order, and the mesh switches to its own devices as relays by itself once the last one is updated and a reachable device is confirmed from another network.

- **Keep your noscat-relay running until then.** Before the switch, `noscat mesh relays` and the apps' Settings > Network say which devices the mesh is waiting for. After it, `noscat mesh relays` says `built in`, and the apps show your relay as a fallback relay.
- **After the switch** the old relays are only a last resort, for a device that has reached no member for a few minutes. Keep your noscat-relay for that if you like, but it helps only if it runs on another machine than your reachable device: when that server is down, so is the relay. To do without it, run `noscat mesh relays remove wss://relay.example.com` and stop it. With it go its domain name, certificate and web server, unless you use them for something else.
- **A device that stays on an older version** keeps the whole mesh on the old relays. Update it, or remove it with `noscat mesh remove <its npub>`.

Guides for setting up noscat-relay itself are in [its README](https://github.com/Letdown2491/noscat-relay).

## Locking the server down

The server is a full member of your mesh, so it deserves the same care as your laptop:

- **SSH keys only**: set `PasswordAuthentication no` in `/etc/ssh/sshd_config` once your key works, then `sudo systemctl reload ssh`.
- **Security updates by themselves**: `sudo apt install unattended-upgrades`.
- **Decide what the server accepts.** Members may send it files and use its services by default, and terminals are refused until you allow a device. If the server is only there to keep the mesh running, refuse the rest too:

  ```bash
  noscat deny everyone send
  noscat deny everyone services
  ```

  `noscat allow <member> <group>` makes exceptions; the rules stay on the server, and no other member learns them.

## What this does not hide

- **Your hosting provider** sees the server's traffic: which IP addresses talk to it, when, and how much. Not what is said.
- **Anyone who scans your server** can find that something answers on UDP 41641. Only your devices can use it.
- **The server is a full member.** Anyone who takes it over can do what any member can: invite a device, remove others, see who is in the mesh, use whatever your other devices allow it. See [Locking the server down](#locking-the-server-down).
- **Pairing codes** hold the addresses of the device that shows them and up to three reachable ones. They let nobody in by themselves, but don't post them in public.
- **Installing** downloads from GitHub once. After that, running the mesh needs no outside site at all.

## Replacing a lost server

The server's identity and mesh state are in `~/.local/share/noscat`. Do not copy them to a new machine: a new server joins as a new device. Set it up with step 1, then join it with a pairing code from any of your other devices as in [A second server](#a-second-server), and remove the old server's npub (`noscat mesh remove <npub>`). Your other devices keep their keys and their place in the mesh.

While no server is there, devices on the same network still find each other; those elsewhere connect again once they learn the new server's address. A device that is far away may have to come home for that once, which is the best reason to have [a second server](#a-second-server).

## Building from source

Every release ships prebuilt binaries. To build Noscat yourself, with a Rust toolchain: `cargo install --locked noscat` (other ways in [`INSTALL.md`](../INSTALL.md)). It installs to `~/.cargo/bin`.

## How it works

The README's Relays section, and the protocol in [`nip-noscat.md`](nip-noscat.md).
