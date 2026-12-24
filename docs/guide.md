# Set up your devices

Four steps, from your first computer to a phone that reaches home from anywhere. [The same guide on the website](https://nos.cat/guide.html) has pictures, and shows only the steps for what you use.

- **Desktop** is the [desktop app](https://github.com/Letdown2491/noscat-desktop/releases), for Linux.
- **Android** is the [phone app](https://github.com/Letdown2491/noscat-android/releases).
- **Command line** is [this repository's `noscat`](../INSTALL.md), for Linux, macOS, Windows and FreeBSD.

## Step 1: Create your mesh

A mesh is your own private group of devices. It starts with one computer. There is no account to make and no server to rent.

**Desktop:** install the app and open it. Press **Create a mesh** and give it a name, such as Home.

**Command line:** install Noscat, then start it and name your mesh:

```bash
noscat service install
noscat mesh create Home
```

On Windows and FreeBSD, keep `noscat up` open in a terminal instead of the first line.

**Android:** a phone can't start a mesh yet, so begin on a computer. If you already have a mesh, go straight to step 2.

## Step 2: Add your devices

1. On the computer, press **Invite a device**, or run `noscat mesh qr`. It shows a pairing code.
2. On a phone, install the app, tap **Scan pairing code** and point the camera at it. On another computer, press **Join a mesh** in the app and paste the code, or run `noscat mesh join` with the code in single quotes.
3. Both screens now show a short code, such as `QQG6-HG29`. If it is the same, press **Approve** on the computer, or run `noscat mesh requests` there and answer y.

Do the same for each device. From now on, any of them can add the next. On a phone, tap the logo at the top right, then **Invite a device**.

## Step 3: Use them together

Your devices now talk to each other directly, and everything between them is encrypted. At home there is nothing more to set up.

| | Desktop and Android | Command line |
|---|---|---|
| **Send files** | On **Devices**, press the paperclip next to a device and pick a file. It arrives under **Files** there. | `noscat send ./report.pdf npub1...` |
| **Chat** | Open **Chat** and pick a device. "Delivered" means the other device has it. | `noscat chat npub1... "See you at seven"` |
| **Open services** | Share a web app that runs on a computer with **Services > Add service** there. Your other devices list it under **Services** and open it in their browser. You choose which devices may. A phone shares none. | `noscat expose add jellyfin 8096` |
| **Terminal** | Press the terminal button next to a computer. The first time, that computer asks before it lets a device in. | `noscat shell nas` |
| **Screen** | [Share the screen](#see-and-control-a-screen) of a computer or phone, then press the screen button next to it on another device. | Only in the apps |

`noscat mesh members` lists your devices with their npub addresses. A file whose connection drops halfway picks up where it stopped. A computer without the desktop app has nobody to ask before it opens a terminal, so allow the device there first, for example with `noscat allow laptop control`.

### See and control a screen

You can use a computer from your phone, or a phone from your computer. The device whose screen you want to see has to share it first. That works on Linux with Wayland, and on Android.

**Share a computer's screen:** in the desktop app, turn on **Settings > Share this screen** and choose the screen in the window your desktop opens.

**Share a phone's screen:** in the Android app, turn on **Settings > Share this phone's screen**. To use the phone from the computer too, press **Open** under **Control from your devices** and turn on Noscat in Android's Accessibility settings. If Android calls that setting restricted, open Noscat's **App info**, choose **Allow restricted settings** in its menu, and try again. Typing on the phone needs Android 13 or later.

Then, on the other device:

1. Press the screen button next to the device. The device being seen asks its owner first, unless you chose always to allow it. A phone asks every time.
2. To use it rather than just watch, press **Control** on the phone or **Take control** on the computer. That is asked separately.
3. Press **Just watch** to give control back, or close the window (on a phone, go back) to end the session.

The device being seen always says who is watching, and can stop it at any time. Whoever controls a device can do anything its owner can, so allow only your own devices to do it without asking.

## Step 4: Take them with you

When you leave home, your phone needs a way back in. The computer you leave on gives it one, once your router lets Noscat through.

1. In your router's settings, usually under "port forwarding", send **UDP port 41641** to that computer.
2. On the computer, turn on **Settings > Reachable from the internet** in the app, or run `noscat --reachable service install`. The app and `noscat mesh relays` also show the address the router asks for.
3. Turn off Wi-Fi on your phone and open Noscat. Its ring turns green once it is connected.

The computer only passes your traffic along; it can't read it.

No computer you can leave on, or a provider that blocks this? [Use a small server instead](server.md). It costs a few dollars a month and takes three steps.

## Questions

### It isn't working

| What you see | Likely cause and fix |
|---|---|
| It stays "not confirmed yet" | No device has connected from another network yet: try a phone on mobile data. If that fails, UDP 41641 is blocked, or forwarded to the wrong computer. A forwarding rule for TCP does nothing. |
| The port is forwarded, but nothing gets through | Your provider may put many homes behind one address (CGNAT). Compare the internet address your router shows with the one a "what is my IP" site shows. If they differ, forwarding can't work: ask your provider for a public address, or use [a small server](server.md). |
| A device is "online" but never "connected" | It is on another network and can't get through to your reachable device. Check that device first. |
| A new device waits forever | Nobody has approved it: look at the **Devices** tab in an app, or run `noscat mesh requests`. Or the pairing code was cut short. |
| There is no screen button next to a device | It isn't sharing its screen, runs a Noscat older than 0.12.0, or can't share: only Linux with Wayland and Android can. |
| You can see a screen but not control it | On a phone, turn on Noscat in Android's Accessibility settings. On a computer, its desktop must allow it: niri, Sway, Hyprland and others like them do, GNOME and KDE not yet. |
| The two codes differ | The request comes from another device. Decline it, and try again with a new code. |
| It says to update first | The device or the mesh runs a Noscat older than 0.11.0. Update it and join again. |

On Linux, the logs of the command line version are in `journalctl --user -u noscat -f`.

### What if that computer is off?

At home, nothing changes. Devices on different networks may lose each other until it is back. To avoid that, set up a second one the same way: a computer at home and a [small server](server.md) make a good pair, with nothing to configure between them.

### How much data does a screen use?

It depends on how much moves. A phone's screen that barely changed used about 100 MB an hour in our tests. Text that never stopped scrolling on a computer's screen took 2.7 GB an hour, and a picture that moved everywhere took 4.4 GB. On a slow connection Noscat lowers the quality, and uses less.

When two devices can't connect directly, the picture goes through your reachable device, and the viewer says so: "Through" and its name. That device then receives and sends all of that data, which counts if it is a server with a monthly limit. It can't see the picture.

### What can others still see?

- **Your internet or hosting provider** sees which addresses talk to the reachable device, when, and how much. Not what is said.
- **Someone scanning the internet** can find that something answers on UDP 41641. Only your devices can use it.
- **Someone who takes over any of your devices** can do what a member can: invite or remove devices, see who is in the mesh, and use whatever your other devices allow.
- **A pairing code** holds the addresses of up to four of your devices. It lets nobody in without your approval, but don't post it in public.
