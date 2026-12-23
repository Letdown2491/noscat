# Use a small server

For step 4 of the [guide](guide.md#step-4-take-them-with-you), when no computer at home can stay on or your provider blocks it. The server joins your mesh like any other device, and your other devices find each other through it.

You need a mesh, a server you can log in to over SSH, and a few dollars a month.

## What you need

- A server with a public IPv4 address. The smallest you can rent (1 CPU, 1 GB of RAM) is plenty. These commands are for Debian 12 or 13 and Ubuntu 24.04.
- A mesh. If you don't have one yet, [create it on the server](#if-the-server-is-your-first-device) instead of step 2.

Replace `203.0.113.10` in the commands with your server's address.

## Step 1: Open one port and install Noscat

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

## Step 2: Add it to your mesh

Get a pairing code from a device that is already in: **Invite a device** in the apps, or `noscat mesh qr`. Copy the whole line that starts with `noscat:npub1`, and keep the single quotes:

```bash
noscat --reachable 203.0.113.10:41641 service install
noscat mesh join 'noscat:npub1...'
```

The new device and your app both show a short code, such as `QQG6-HG29`. **Approve it only if the two codes are the same**, on the app's **Devices** tab, or with `noscat mesh requests` on a member with the command line.

## Step 3: Check it from outside

Turn off Wi-Fi on your phone and open Noscat. Its ring turns green once it is connected. Then, on the server:

```bash
noscat mesh members
```

**Check:** your devices are **online** and **connected**, and the server is `reachable`, without `(not confirmed yet)`.

## Lock it down

The server is a full member of your mesh, so look after it like your laptop. Log in with SSH keys only (`PasswordAuthentication no` in `/etc/ssh/sshd_config`, once your key works), and let it install security updates by itself (`sudo apt install unattended-upgrades`).

Nobody can open a terminal on it until you allow a device, for example with `noscat allow laptop control`. If it is only there to keep the mesh connected, refuse files, messages and services too:

```bash
noscat deny everyone send
noscat deny everyone services
```

## Update or replace it

**To update,** run the install line from step 1 again, then `noscat --reachable 203.0.113.10:41641 service install`.

**If you lose the server,** set up a new one with the steps above, then remove the old one with `noscat mesh remove <its npub>`. Don't copy the old server's files over: the new one joins as a new device. A device that is far away may have to come back to your home network once to learn the new address.

## If the server is your first device

Create the mesh on it instead of joining one:

```bash
noscat --reachable 203.0.113.10:41641 service install
noscat mesh create Home
noscat mesh qr
```

Then add your other devices as in [the guide](guide.md#step-2-add-your-devices), with the code it prints, and approve each one with `noscat mesh requests`. Any device that is in can approve the next.
