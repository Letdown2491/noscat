# noscat 0.13.0 plan: Bluetooth

0.13.0 lets a device with no working network (no Wi-Fi, no mobile data)
stay in the mesh through a nearby member over Bluetooth LE. It ships in
lockstep in noscat, noscat-desktop and noscat-android, on Linux and
Android; macOS follows in 0.15.0. Windows is out: it has no Bluetooth LE L2CAP channels for apps, and the
alternative needs upstream FIPS work we are not taking on.

Decided 2026-11-25 (moved from 0.6.0 the same day, when 0.6.0 became
access and privacy: `docs/plan-0.6.0.md`; moved from 0.8.0 to 0.10.0
on 2026-11-27, after two-way pairing and a private mesh without DNS in
0.9.0, which phase 4 builds on; on 2026-11-30 those moved to 0.12.0,
and this moved to 0.13.0 and gained macOS; on 2026-12-01, when services
moved ahead, they became 0.13.0 and this 0.14.0):

- **Opt-in**, per device: a toggle in Settings (desktop and Android) and
  a saved CLI setting (`--bluetooth`). A device with it on advertises,
  accepts and relays for members nearby.
- **Every Linux build has it**, glibc and musl alike: one static binary,
  no new package dependencies. See [ADR 0008](adr/0008-bluetooth-through-the-host-bridge.md).
- **Relays through the mesh in the same release**: without it, a
  Bluetooth-only device would miss membership changes, invites and names
  until it was back online.
- STUN for private meshes, once planned here, ships earlier in 0.6.0; the
  BSD binaries in 0.7.0; services, rejoin and NIP-77 in 0.8.0; two-way
  pairing and a private mesh without DNS in 0.13.0 (0.11.0 since then, differently).

Renumbered on 2026-12-19, when a relay in every device became 0.11.0 (`docs/plan-0.11.0.md`): this was 0.14.0.

## How it fits

FIPS already routes through members: a device whose only link is
Bluetooth to a laptop reaches every other member through that laptop,
end to end encrypted (the laptop forwards what it cannot read). FIPS's
Bluetooth transport uses LE L2CAP connection-oriented channels and a
small advertised record naming the channel. Its host bridge
(`host-ble-transport`) hands the platform calls to the application as
commands (listen, advertise, scan, connect) and events (stream data,
discoveries); noscat answers them per platform.

```
  noscat-core dataplane ── FIPS node ── UDP transport (as today)
                               └─────── BLE transport (host bridge)
                                            │ commands / events
            ┌───────────────────────────────┼──────────────────────┐
     Linux: zbus (BlueZ D-Bus)       Android: Kotlin via      macOS:
     + kernel L2CAP sockets          noscat-ffi               CoreBluetooth
     (CLI and desktop app)                                    (CLI and app)
```

Admission is unchanged: links of any kind are members only (ADR 0005).

## Phase 1: spike (Linux)

- [ ] Linux bridge: BlueZ over zbus (advertising via LEAdvertisingManager1,
      the bootstrap record via GattManager1, scanning via Adapter1 and
      ObjectManager signals) plus kernel L2CAP sockets (AF_BLUETOOTH,
      SOCK_SEQPACKET) through libc. Builds static on musl.
- [ ] Two Linux machines, one with networking off: chat and a file
      reach a third member through the other, over Bluetooth.
- [ ] Measure throughput and latency over one Bluetooth hop; check what
      a user needs to advertise without root (group or polkit) on Fedora,
      Debian, Arch and Alpine.
- [ ] Check whether dropping FIPS's own glibc Bluetooth code (`bluer`)
      also drops the libdbus build dependency.

## Phase 2: Linux CLI and desktop app

- [ ] `Dataplane` config gains Bluetooth (off by default); the client
      exposes it (`ClientConfig.bluetooth`, `set_bluetooth`).
- [ ] CLI: `--bluetooth`, saved like the device name; `noscat status`
      shows Bluetooth state (off, on, unavailable: no BlueZ, no adapter,
      not permitted) and Bluetooth links.
- [ ] Desktop: a Settings toggle with the same states and a hint when
      advertising is not permitted.
- [ ] Member list shows which links run over Bluetooth (CLI, desktop).

## Phase 3: Android

- [ ] noscat-ffi exposes the bridge (commands out, events in).
- [ ] Kotlin side: L2CAP channels (Android 10+), advertising and
      scanning, Bluetooth permissions, runs in the existing foreground
      service.
- [ ] Settings toggle; the member list marks Bluetooth links.
- [ ] Target SDK 37 (moved here from 0.12.0 on 2026-12-24). From it, Android 17 blocks an app from the local network until the user grants `ACCESS_LOCAL_NETWORK`, and without that the phone cannot connect directly to devices on its own Wi-Fi. The permission is in the same group (Nearby devices) as the Bluetooth ones, so one prompt should cover both. Ask when the app is opened after the update, say in Noscat what stops working without it, and show it when it is refused or taken back later. Check chat, files, screens and pairing on one Wi-Fi network with it granted and refused, and read the rest of Android 17's behavior changes for apps that target it.
- [ ] Test on the Pixel against a Linux desktop: phone in airplane mode
      with Bluetooth on stays in the mesh through the desktop.

## Phase 4: relays through the mesh

Most of it is done by 0.11.0, where members already reach each other's relays through the mesh. Review what is left before work starts.

- [ ] A device with no route to its mesh relays reaches them through a
      member that has one: the member proxies the relay connection over
      a stream (members only, the relays the mesh lists only).
- [ ] Private meshes: login (NIP-42) still uses the device's own key,
      end to end through the proxy.
- [ ] Relays through the mesh work in either direction: whichever member
      regains a relay route serves the others (splits and
      healing, 0.8.0).
- [ ] Invites, removals, names and presence arrive on a Bluetooth-only
      device; it catches up when its relay route comes back.
- [ ] A private mesh's relay is already reached over FIPS (0.11.0), and
      FIPS routes that through any member, Bluetooth included, which
      forwards what it cannot read. The proxy is for relays outside the
      mesh (public relays of a shared mesh): it carries the connection's
      raw bytes (TCP, with TLS end to end), not WebSocket frames, so the
      member that forwards sees neither queries nor events. (Marmot's
      accumulation relay idea, marmot#431, lets its buffer see the
      queries it serves; we have no need to.)

## Phase 5: macOS (with 0.15.0)

Moved from 0.11.0 on 2026-11-30:

- [ ] Bluetooth on macOS through CoreBluetooth in noscat-core (shared by
      the CLI and the app). The app asks for Bluetooth permission once.
      The CLI gets it when run from a terminal that has the permission;
      a background service (`brew services`) cannot ask, so the docs
      point background use with Bluetooth at the desktop app.

## Phase 6: release

- [ ] Docs in all three repos (README, API, man page, nip-noscat for any
      wire addition, CONTEXT terms), CI green, netns suite, a two-machine
      Bluetooth test written down as a manual check.
- [ ] Lockstep 0.13.0 per `docs/releasing.md`.
