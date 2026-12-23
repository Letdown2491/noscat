# Stay connected away from home

At home, your devices find each other by themselves. To reach them when you're out, leave one device on that can always be reached over the internet. Pick one:

| | [A computer at home](#a-computer-at-home) | [A small server](#a-small-server) |
|---|---|---|
| Cost | Free, if you have one you can leave on | Usually a few dollars a month |
| Setup | One setting on your router, one in Noscat | A few commands to paste into a terminal |
| Catch | Some internet providers make it impossible | One more machine to look after |

## A computer at home

Three steps. It can be any computer in your mesh that stays on, such as a desktop or a Raspberry Pi. A phone cannot do this.

### Step 1: Forward one port on your router

In your router's settings, usually under "port forwarding", send **UDP port 41641** to that computer. It is the only port Noscat needs.

- Not sure of the computer's address on your network? The desktop app shows it when you open the setup steps under **Settings > Reachable from the internet**, and so does `noscat mesh relays`.
- Have the router always give the computer the same address, often called a "DHCP reservation", so the rule keeps working.
- If the computer has a firewall of its own, allow UDP 41641 there too.

### Step 2: Tell Noscat

**In the desktop app:** turn on **Settings > Reachable from the internet**.

**With the command line**, which then also starts Noscat with the computer:

```bash
noscat --reachable service install
```

You don't have to enter your home's address. Noscat finds it, and tells your other devices when it changes.

### Step 3: Check it from outside

Turn off Wi-Fi on your phone, so that it uses mobile data, and open Noscat. Its ring turns green once it is connected.

**Check:** the desktop app says **Confirmed** under the switch. On the command line, `noscat mesh members` lists the computer as `reachable`, without `(not confirmed yet)`.

If it stays unconfirmed, open [It isn't working](#it-isnt-working).

### Good to know

- When two devices can't connect directly, their traffic passes through this computer and uses your home's upload. It can't read what it passes on.
- While the computer is off or asleep, devices on different networks may lose each other. [A second reachable device](#can-i-have-more-than-one) covers for it.
- If it is your only reachable device, it asks a public STUN server for its address. That server sees your home's address and nothing about your mesh.

## A small server

Three steps, over SSH on the server, as your normal user (not root). The server joins the mesh you already have, like any other device.

### What you need

- A server with a public IPv4 address. The smallest you can rent (1 CPU, 1 GB of RAM) is plenty. These commands are for Debian 12 or 13 and Ubuntu 24.04.
- A mesh. If you don't have one yet, [create it on the server](#i-have-no-mesh-yet) instead of step 2.

Replace `203.0.113.10` in the commands with your server's address.

### Step 1: Open one port and install Noscat

With `ufw` (on Debian, `sudo apt install ufw` first):

```bash
sudo ufw allow OpenSSH
sudo ufw allow 41641/udp
sudo ufw enable
```

If your provider has a firewall in its web dashboard, open UDP 41641 there too. Then install Noscat:

```bash
curl -fsSL https://raw.githubusercontent.com/Letdown2491/noscat/main/packaging/install.sh | sh
noscat name server      # optional: the name your devices show
```

**Check:** `noscat --version` prints 0.11.0 or newer. If `noscat` is not found, log out and back in.

### Step 2: Add it to your mesh

Get a pairing code from a device that is already in: **Invite a device** in the apps, or `noscat mesh qr`. Copy the whole line that starts with `noscat:npub1`, and keep the single quotes:

```bash
noscat --reachable 203.0.113.10:41641 service install
noscat mesh join 'noscat:npub1...'
```

The new device and your app both show a short code, such as `QQG6-HG29`. **Approve it only if the two codes are the same**, on the app's **Devices** tab, or with `noscat mesh requests` on a member with the command line.

### Step 3: Check it from outside

Turn off Wi-Fi on your phone and open Noscat. Its ring turns green once it is connected. Then, on the server:

```bash
noscat mesh members
```

**Check:** your devices are **online** and **connected**, and the server is `reachable`, without `(not confirmed yet)`.

### Lock it down

The server is a full member of your mesh, so look after it like your laptop. Log in with SSH keys only (`PasswordAuthentication no` in `/etc/ssh/sshd_config`, once your key works), and let it install security updates by itself (`sudo apt install unattended-upgrades`).

Nobody can open a terminal on it until you allow a device, for example with `noscat allow laptop control`. If it is only there to keep the mesh connected, refuse files, messages and services too:

```bash
noscat deny everyone send
noscat deny everyone services
```

### Update or replace it

**To update,** run the install line from step 1 again, then `noscat --reachable 203.0.113.10:41641 service install`.

**If you lose the server,** set up a new one with the steps above, then remove the old one with `noscat mesh remove <its npub>`. Don't copy the old server's files over: the new one joins as a new device. A device that is far away may have to come back to your home network once to learn the new address.

## Questions

### It isn't working

| What you see | Likely cause and fix |
|---|---|
| It stays "not confirmed yet" | No device has connected from another network yet: try a phone on mobile data. If that fails, UDP 41641 is blocked, or forwarded to the wrong computer. A forwarding rule for TCP does nothing. |
| The port is forwarded, but nothing gets through | Your provider may put many homes behind one address (CGNAT). Compare the internet address your router shows with the one a "what is my IP" site shows. If they differ, forwarding can't work: ask your provider for a public address, or use [a small server](#a-small-server). |
| A device is "online" but never "connected" | It is on another network and can't get through to your reachable device. Check that device first. |
| A new device waits forever | Nobody has approved it: look at the **Devices** tab in an app, or run `noscat mesh requests`. Or the pairing code was cut short. |
| The two codes differ | The request comes from another device. Decline it, and try again with a new code. |
| It says to update first | The device or the mesh runs a Noscat older than 0.11.0. Update it and join again. |

On Linux, the logs of the command line version are in `journalctl --user -u noscat -f`.

### What does that device do for the others?

It tells them where the others are, so that they can connect to each other directly. Where a network blocks that, as mobile data often does, it passes their traffic along. That traffic is encrypted between the two devices, so it can't read any of it.

Otherwise it is an ordinary member of your mesh. It isn't in charge of the others, and your mesh is just as private with it.

### Can I have more than one?

With one reachable device, your mesh depends on it being on. With two, it stays connected while either is off. Set up the second the same way; a computer at home and a small server make a good pair. There is nothing to configure between them.

### I have no mesh yet

The apps can't create a mesh yet, so the first device needs the command line. On a server:

```bash
noscat --reachable 203.0.113.10:41641 service install
noscat mesh create home
noscat mesh qr
```

At home, use `noscat --reachable service install` for the first line. Then scan the code with your phone, or paste the line it prints into the desktop app or after `noscat mesh join`, and approve each device on the first one with `noscat mesh requests`. Any member can approve the next.

### My mesh is from before 0.11.0

Update every device, in any order. Nobody pairs again. The mesh switches to its own devices as relays once all of them are updated and one is confirmed reachable from another network.

- **Keep your noscat-relay running until then.** `noscat mesh relays` and the apps' Settings say what the mesh is waiting for.
- **After that it is only a fallback.** To do without it, remove it in an app's Settings or with `noscat mesh relays remove wss://relay.example.com`, then stop it.
- **A device you can't update** keeps the whole mesh on the old relays. Remove it with `noscat mesh remove <its npub>`.

### What can others still see?

- **Your internet or hosting provider** sees which addresses talk to the reachable device, when, and how much. Not what is said.
- **Someone scanning the internet** can find that something answers on UDP 41641. Only your devices can use it.
- **Someone who takes over any of your devices** can do what a member can: invite or remove devices, see who is in the mesh, and use whatever your other devices allow.
- **A pairing code** holds the addresses of up to four of your devices. It lets nobody in without your approval, but don't post it in public.

### How does it work underneath?

The README's [Reachability](../README.md#reachability) and [Relays](../README.md#relays) sections, and the protocol in [`nip-noscat.md`](nip-noscat.md).
