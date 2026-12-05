# noscat 0.11.0 plan: view and control a device

0.11.0 adds a **Screen** action to every member that allows it: click it in the desktop app or the Android app (or run `noscat screen <device>`) to see that device's screen and control it. It ships in lockstep in noscat, noscat-desktop and noscat-android. It builds on 0.6.0 (the terminal) and 0.10.0 (the Access section). It was 0.12.0 until the roadmap was re-cut on 2026-11-30, and 0.10.0 until 2026-12-01, when services moved ahead of it. **0.11.0 covers Linux and Android**, for sharing and viewing, and the browser viewer for the CLI. macOS and Windows are 0.12.0 (`docs/plan-0.12.0.md`).

Decided 2026-11-25:

- **Our own implementation, in Rust**, not voxl. voxl covers X11, macOS
  and Windows hosts but not Wayland or Android, wraps its stream in a
  WebSocket we do not need inside the mesh, and links x264 (GPL-2.0, and
  H.264 is patent-encumbered). voxl is MIT, so we may borrow pieces
  (damage tracking, encoder tuning, touch handling) with attribution.
- **Royalty-free codecs**: the OS hardware encoders first, VP8/VP9
  (libvpx, BSD) as the software fallback. No software H.264 (x264 or
  OpenH264) unless decided otherwise.
- **Nothing hosted anywhere**: the device being viewed captures and
  encodes locally; the video goes over noscat's connection between
  members, end to end encrypted. No video server and no Nostr relay;
  another member may forward it when there is no direct connection.
- **Off by default** on every device: "Allow members to view this
  device", with view only or view and control, and ask each time (the
  default) or unattended. Unattended is chosen for one member at a time,
  with a warning, and a device added to the mesh never gets screen access
  by itself.
- **Permissions of their own** (decided 2026-12-01): viewing a screen and controlling it are each a permission, apart from the terminal and from each other, shown in 0.10.0's Access section. Each is off until turned on, then asked on first use (allow once, always, or deny), so a device can allow some members only. No existing rule grants them: a member always allowed a terminal is not allowed a screen.
- **Control from every client**: built-in viewers in both apps; the CLI
  opens a small viewer noscat serves on localhost.
- **Sound later** (decided 2026-12-02): the device's audio alongside its screen is wanted, but not in 0.11.0. Keep room for it in the protocol (another stream beside video and input) so it can come in a later release without a new session format.
- **remote-phone as a reference** (decided 2026-12-02): [remote-phone](https://github.com/dpk404/remote-phone) (MIT) shares an Android screen without ADB using the same pieces as our Android column, and its browser viewer decodes with WebCodecs. It is not a basis for the feature (Android only, Python viewer, LAN-only WebSocket), but phase 3 and the CLI's browser viewer borrow from it where it helps, with attribution.

## Components

```
  viewer (app or browser)                 device being viewed
  ───────────────────────                 ──────────────────────────
  decode + draw  <── video ── noscat (QUIC) ── encode <── capture
  input events   ── input ──> noscat stream ──> inject
```

| Piece | Linux X11 / headless | Linux Wayland | macOS | Windows (CLI) | Android |
|---|---|---|---|---|---|
| Capture | XShm + XDamage | portal ScreenCast + PipeWire | ScreenCaptureKit | DXGI duplication | MediaProjection |
| Encode | VA-API, else libvpx | VA-API, else libvpx | VideoToolbox | Media Foundation, else libvpx | MediaCodec |
| Input | XTest | portal RemoteDesktop (libei) | CGEvent | SendInput | accessibility service |
| Unattended | yes | when the portal restores the grant (GNOME, KDE), else a prompt | after granting permissions once | yes | **no**: Android 14+ needs a tap per session |

The macOS and Windows columns are 0.12.0.

Packaging: the CLI stays one static binary, so headless and CLI-only
machines (a VPS serving a virtual desktop) install a small
`noscat-screen` companion package. The desktop app links the screen code
directly; the Android app has its own. Viewers need nothing extra.

## Open questions

Phase 1 answers these before the protocol is final:

- **Which codec a session uses.** "Hardware first" does not settle it:
  graphics hardware often encodes H.264 but not VP8 or VP9, and the
  viewer must be able to decode what it gets. Proposed: the viewer lists
  what it can decode, and the device being viewed picks a codec it can
  encode from that list. If the spike shows it works, VP8 becomes the
  required fallback for both sides, so there is always a match.
- **Whether hardware H.264 is allowed.** It needs no x264 or OpenH264,
  but using hardware does not by itself settle the patent question, and
  the viewer needs an H.264 decoder too. Until this is decided, test
  only with royalty-free codecs.
- **How video is sent.** On one reliable stream, a lost packet holds up
  every newer frame. The spike compares one long stream, a stream per
  frame (so old frames can be cancelled) and QUIC datagrams. Skipping a
  frame can break the ones that depend on it, so the last two also need
  a way to recover, such as asking for a new keyframe. Noscat does not
  use datagrams yet; each one must fit the fixed QUIC packet size, so a
  frame would be split across several.
- **How to keep input quick.** Clicks and key presses stay reliable and
  in order, on their own stream. They travel the opposite way to video,
  so giving them priority over video would not help. Other data from the
  viewer, such as a file transfer, or a busy link can still delay them.
  The spike measures this and checks whether stream priority helps; it
  only works between streams on the same QUIC connection.

## Phase 1: core and spike (Linux)

The spike comes first and decides how big the rest is: the desktop viewer
at 60 fps, a first try at Wayland capture and input, the open questions
above, and the measurements below. The spike's code is throwaway; the
protocol and host below are built after it.

- [ ] Spike, codecs: list what VA-API can encode on our test machines
      and what each viewer (GPUI, browser, Android) can decode. Check
      that VP8 in software is fast enough as the fallback, and how much
      processor time it takes. Then decide on hardware H.264.
- [ ] Spike, sending video: compare one stream, a stream per frame and
      datagrams, with and without packet loss and during a large file
      transfer in each direction. Measure video delay, input delay and
      recovery after loss, then choose one.
- [ ] Protocol (`docs/nip-noscat.md`), after the spike: a screen service:
      session setup (codec negotiation, size, view only or control),
      video frames sent the way the spike chose, input events on their
      own stream, clipboard later. Advertised in the member's advert so
      apps know who offers a screen.
- [ ] Host: X11 capture with damage tracking, encode (VA-API or libvpx),
      XTest input. Works on Xvfb, so a VPS can serve a virtual desktop.
- [ ] Viewer spike in the desktop app: decode in Rust and draw frames in
      GPUI at 60 fps on Linux. If GPUI cannot keep up, fall back to a
      native child window for the video.
- [ ] Browser viewer for the CLI (WebCodecs), served on localhost.
- [ ] Measure latency and bandwidth over a direct link and through the
      reachable member, and how much of that member's data an hour of
      use takes. Decide whether a relayed session needs a limit or a
      warning.

## Phase 2: Linux Wayland

- [ ] Capture through the ScreenCast portal and PipeWire; input through
      the RemoteDesktop portal; keep the restore token so unattended
      access survives restarts where the desktop allows it.

## Phase 3: Android

- [ ] Host: MediaProjection capture, MediaCodec encode, input through an
      accessibility service (the user enables it once); a notification
      to approve each session.
- [ ] Before starting, read remote-phone's Android code and `PROTOCOL.md`: tap and gesture injection, keyboard input on Android 13+ and the input method fallback on 12 and older, secure screens, and which MediaCodec settings it uses (we want VP8 or VP9, not its H.264).
- [ ] Viewer: native MediaCodec decode on a surface; tap and drag as
      mouse, long press as right click, pinch to zoom, on-screen keyboard
      with a key bar (Esc, Ctrl, Alt).

## Carried over from the 0.10.0 audit

Found in the audit before 0.10.0 and left for this release (the notes are in the maintainer's audit file). Each is small; do them alongside phase 1.

- [ ] Privacy: stop advertising services set to nobody, and advertise a chosen-devices service only to the devices chosen (today every member sees its name).
- [ ] Privacy: move the info logs that carry npubs and LAN addresses to debug.
- [ ] Performance: take the Activity and service saves (sealed writes with fsync) off the async workers and out from under their locks; coalesce `AccessRefused` events from one member in a burst; let the `opens` set forget departed members.
- [ ] Licence: apply `docs/upstream/patches/0003` to `third_party/nvpn-fips-core`, so glibc Linux builds no longer pull in GPL `rustables` through the FIPS gateway (list it in `third_party/README.md`).
- [ ] Shared names: consider `Clear-Site-Data` when a name moves to another host (service workers are already refused).
- [ ] Tests: `open_service` fallbacks, a quick expose and a saved service on one port.
- [ ] CI: pin the GitHub Actions in all repos by commit SHA.
- [ ] Android toolchain: AGP, Kotlin and the target SDK are behind; bump them in noscat-android.
- [ ] Relay: bump the indirect Go modules (pion/dtls among them) in noscat-relay.
- [ ] Website: `site/index.html` still lags the 0.10.0 features (service rules, LAN services, suggestions, shared names).
- [ ] Upstream-blocked, watch only: the unsound heapless and lru under nostr and FIPS, the unmaintained crates under nostr-sdk 0.44, openmls and GPUI.

## Phase 4: release

- [ ] Settings in both apps' Access section and the CLI (off, view only, view and
      control; ask each time or unattended); a visible indicator on a
      device while someone is viewing it, and a way to end the session.
- [ ] A "send key" menu for shortcuts the viewer's own desktop takes
      (Super, Alt+Tab).
- [ ] Docs in all three repos, `noscat-screen` packaging, CI, and the
      lockstep release per `docs/releasing.md`.
