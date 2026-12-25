# noscat 0.12.0 plan: view and control a device

0.12.0 adds a **Screen** action to every member that allows it: click it in the desktop app or the Android app (or run `noscat screen <device>`) to see that device's screen and control it. It ships in lockstep in noscat, noscat-desktop and noscat-android. It builds on 0.6.0 (the terminal) and 0.10.0 (the Access section). Its number changed each time the roadmap was re-cut. **0.12.0 covers Linux on Wayland and Android**, for sharing and viewing; the browser viewer for the CLI comes later. macOS is 0.15.0 (`docs/plan-0.15.0.md`); Windows comes with it, or here if it fits.

Renumbered on 2026-12-19, when a relay in every device became 0.11.0 (`docs/plan-0.11.0.md`): this was 0.11.0.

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
- **Sound later** (decided 2026-12-02): the device's audio alongside its screen is wanted, but not in 0.12.0. Keep room for it in the protocol (another stream beside video and input) so it can come in a later release without a new session format.
- **remote-phone as a reference** (decided 2026-12-02): [remote-phone](https://github.com/dpk404/remote-phone) (MIT) shares an Android screen without ADB using the same pieces as our Android column, and its browser viewer decodes with WebCodecs. It is not a basis for the feature (Android only, Python viewer, LAN-only WebSocket), but phase 3 and the CLI's browser viewer borrow from it where it helps, with attribution.
- **Order** (decided 2026-12-23): sharing a Linux Wayland desktop and viewing it on Android comes first, as the most useful pair. Then sharing Android and the desktop viewer, then X11, headless and the browser viewer. Later the same day X11, headless and the browser viewer moved out of 0.12.0 (see the end).
- **VP8 first** (decided 2026-12-23): the first version encodes VP8 in software with libvpx, and Android decodes it with MediaCodec. Hardware H.264 stays undecided and is not needed to start.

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
| Input | XTest | portal RemoteDesktop (libei), else the virtual pointer and keyboard protocols (niri, wlroots) | CGEvent | SendInput | accessibility service |
| Unattended | yes | when the portal restores the grant (GNOME, KDE), else a prompt | after granting permissions once | yes | **no**: Android 14+ needs a tap per session |

The macOS column is 0.15.0, and Windows comes with this release if it fits, otherwise then too.

Packaging: the CLI stays one static binary, so headless and CLI-only
machines (a VPS serving a virtual desktop) install a small
`noscat-screen` companion package. The desktop app links the screen code
directly; the Android app has its own. Viewers need nothing extra.

## Open questions

The codec questions wait, since the first version uses VP8 only:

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
- **How video is sent** (decided 2026-12-23): one reliable stream, with file transfers that yield to it. See the spike's results in phase 1. Datagrams with error correction stay possible later, since the session negotiates how video is sent.
- **How to keep input quick** (measured 2026-12-23): input on its own stream arrives in one trip across the link, unless a file is sent from the viewer at full speed. The same yielding fixes that.

## Phase 1: spike (Wayland to Android)

The spike decides how big the rest is. Its code is throwaway; the protocol and host are built after it.

- [x] VP8 in software is fast enough. Measured 2026-12-23 on a Ryzen 5 7535HS at 1920x1200, with scrolling text and a moving test pattern, libvpx in realtime mode at `cpu-used` 12: about 7 ms a frame with four threads and 13 ms with one, which is 75 to 95% of one core at 60 fps. Text stays readable while scrolling at 12 to 14 Mbit/s, with some blocking. A keyframe took about 16 to 20 ms and 130 to 170 KB. This leaves out capture and colour conversion.
- [x] Capture through the ScreenCast portal and PipeWire on niri. Measured 2026-12-23 on the same laptop (integrated Radeon, 1920x1200). niri offers frames only as GPU buffers (dmabuf), never plain memory, and accepts a linear one that can be mapped. An ordinary copy out of it takes 53 ms a frame, far too slow; a copy with streaming loads (SSE4.1 `movntdqa`) takes about 3 ms. Conversion to I420 takes about 1 ms and encoding 8 ms with the whole screen moving, so about 12 ms a frame in all, against 16.7 ms at 60 fps.
- [ ] Still to measure for capture: a sustained rate with only the fast copy (the test alternated both, which held it to 26 fps), a truly still screen (something on screen kept changing during the idle part, 12 frames a second), and a computer with a separate graphics card. Compare with converting on the GPU and reading back the smaller I420 frame, which would also cover ARM and cards without linear buffers.
- [x] Input on niri: its portal offers no input devices (`AvailableDeviceTypes` is 0), but `zwlr_virtual_pointer_manager_v1` and `zwp_virtual_keyboard_manager_v1` work from an ordinary program. Absolute and relative motion, both buttons, scrolling and typing all arrived in a test window, motion in under 0.2 ms. Nothing asks the user, so Noscat's own control permission is the only gate there.
- [x] Android: decode VP8 at desktop size with MediaCodec. Measured 2026-12-23 on a Pixel 9a (Android 17) with 6 s clips at 1920x1200, scrolling text beside a moving pattern. Its hardware decoder keeps 30 and 60 fps with every frame decoded, about 10 ms a frame (p95 13 ms, worst 31 ms), and reaches 199 fps flat out. Android's software decoder is the fallback on phones without one: 30 fps works (26 ms, p95 44 ms), 60 fps does not keep up live. The phone also has hardware VP8 and VP9 encoders that take this size, for phase 3. Time from decoding to light on the screen was not measured.
- [x] Sending video: measured 2026-12-23 with noscat's own data plane and streams between network namespaces, with simulated 30 fps video at 10 Mbit/s whose frames depend on the one before, one run of 12 to 18 s for each case. Delay is from capture to a frame that can be decoded.

  | Link | One stream | A stream per frame | Datagrams | Datagrams, 20% error correction |
  |---|---|---|---|---|
  | 20 ms each way, 30 Mbit/s, no loss (p95) | 37 ms | 37 ms | 37 ms | 37 ms |
  | The same, 1% loss (p95) | 74 ms | 75 ms | unusable (4 fps) | 42 ms |
  | The same, 3% loss (p95) | 100 ms | 105 ms | no video | 44 ms |
  | Wi-Fi with bursts of loss (p95) | 14 ms | 13 ms | 17 fps | 9 ms |
  | File sent by the device being viewed | 4 to 10 fps, 0.3 to 1 s behind | unusable | no video | no video |
  | The same, file transfer yields (p95) | 76 to 83 ms | not run | not run | 50 ms |

  A stream per frame gains nothing, since a late frame holds up the ones that depend on it anyway. Error correction halves the delay under loss, for about 20% more data and much more code.
- [x] File transfers during a session: at full speed they fill the link and ruin the video, whichever way it is sent, and stream priority does not help. Sending a file from the viewer delays input to 0.2 to 0.5 s (p95). A transfer that paces itself and slows when the screen connection's round trip rises 15 ms above its lowest keeps 30 fps and input under 50 ms (p95), and still gets 16 Mbit/s beside the video or 22 to 24 Mbit/s the other way, on a 30 Mbit/s link.
- [x] Links slower than the video, measured 2026-12-23 with two clients, the desktop's encoder and a full screen 1920x1200 video, 20 ms each way. The first version lowered the bitrate only while the viewer was behind and raised it again blindly; `plan.rs` now follows what the viewer receives, remembers it, and shrinks the pictures where the encoder cannot make them small enough. It is in the client, so both apps have it. Second half of each run, delay as median and p95:

  | Link | Before | After |
  |---|---|---|
  | 5 Mbit/s | 29 fps, 71 and 209 ms, a stall about every 8 s | 30 fps, 64 and 98 ms |
  | 2 Mbit/s | 13 fps, 617 and 790 ms | 30 fps, 64 and 67 ms, at half the size |

  A link that drops from 20 to 3 Mbit/s runs 0.6 to 0.9 s behind for about 2 s. A switch to a route with a 300 ms round trip keeps 30 fps, at less quality than it could have for about half a minute. The phone's own encoder has not been measured on a slow link. Viewing and controlling the computer from the phone on mobile data worked well on 2026-12-24: 22 MB in at most 2 minutes.
- [x] A session relayed through a member, and a real phone on mobile data.

  Relayed, simulated 2026-12-24 with three real clients, 20 ms each way on every link and the two ends unable to reach each other; 1920x1200 at 30 fps, one run of 20 s each. Delay is median/95th percentile in the second half.

  | Link | Picture | Frames | Delay | Through the member, each way |
  |---|---|---|---|---|
  | 20 Mbit/s, direct | everything moving | 30 fps | 50/53 ms | nothing |
  | 20 Mbit/s, relayed | everything moving | 30 fps | 72/76 ms | 24.5 MB, 4.4 GB an hour |
  | 20 Mbit/s, relayed | text scrolling | 30 fps | 57/69 ms | 14.9 MB, 2.7 GB an hour |
  | 5 Mbit/s, relayed | everything moving | 30 fps | 82/85 ms | 9.7 MB, 1.8 GB an hour |

  These pictures never stop moving; ordinary use takes far less.

  A Pixel 9a's screen on the computer over mobile data, 2026-12-24: direct, 56 ms round trip, 926 kB in 34 s.

## Phase 2: share a Wayland desktop, view it on Android

- [x] Protocol (`docs/nip-noscat.md`), after the spike: a screen service: session setup (codec negotiation, size, view only or control), video frames sent the way the spike chose, input events on their own stream, clipboard later. Advertised in the member's advert so apps know who offers a screen.
- [x] File transfers yield to a screen session, in both directions: every file a device sends while it is in one, to whichever member (`pace.rs`). Measured 2026-12-23 with the real `send_file` on a 30 Mbit/s link with 20 ms each way: video keeps 30 fps with 44 ms (p95) beside a file that gets 14 Mbit/s, and input 37 ms (p95) beside one that gets 21. At 15 Mbit/s the video keeps 30 fps at 87 ms and the file gets 3. A file already going at full speed when the session starts costs one stall of about 0.3 s. What a third device sends to either end does not yield.
- [x] The sender skips frames when the viewer falls behind, and lowers the bitrate, then the picture size, on slow links (`ScreenStream::plan`).
- [x] Permissions: viewing and controlling, each its own rule in the Access section, with the ask on first use.
- [ ] Host in the desktop app: portal capture (done), libvpx (done), input through the RemoteDesktop portal where it offers devices (GNOME, KDE; not done, so they are view only) and the virtual pointer and keyboard protocols elsewhere (done; checked in headless Sway). Keep the portal's restore token so unattended access survives restarts where the desktop allows it.
- [x] Android viewer, view only first: MediaCodec decode on a surface, pinch to zoom. Watched a niri desktop from a Pixel 9a on 2026-12-23.
- [x] Android viewer, control: tap and drag as mouse, two fingers to scroll, long press as right click, on-screen keyboard with a key bar (Esc, Ctrl, Alt, Super). niri ignores its own shortcuts from a virtual keyboard, so the host sends special keys through `/dev/uinput` where it may.
- [x] Latency and bandwidth over a direct link and through the reachable member, and how much of that member's data an hour takes: see phase 1. A relayed session has no limit and no warning; the viewers say "Through <device>" while it is relayed.

## Phase 3: share Android, view on the desktop

- [x] Viewer spike in the desktop app: decode in Rust and draw frames in GPUI at 60 fps on Linux. GPUI's video surfaces are macOS only, so each frame is uploaded as an image. If that cannot keep up, fall back to a native child window for the video. This viewer also gives desktop to desktop.
- [x] Before starting the Android host, read remote-phone's Android code and `PROTOCOL.md`: tap and gesture injection, keyboard input on Android 13+ and the input method fallback on 12 and older, secure screens, and which MediaCodec settings it uses (we want VP8 or VP9, not its H.264).
- [x] Host: MediaProjection capture, MediaCodec encode (VP8, on the phone's encoder), input through an accessibility service (the user enables it once); a notification to approve each session. Written 2026-12-23 (`Share.kt`, `Hands.kt`) and tried the same day on a Pixel 9a from a niri desktop. Typing needs Android 13; before it, control has no keyboard (remote-phone brings an input method for that; left out).
- [x] Desktop viewer window (Linux; `views/screen.rs`, `screen/decode.rs`): mouse and keyboard to the member, the same asks and limits as on Android. Checked 2026-12-23 in headless Sway against a made-up member that sent a test video at 30 fps: clicks, drags, scrolling, typing, shortcuts, giving control back, closing. Used with a Pixel 9a the same day; It serves desktop to desktop too: tried 2026-12-24 between two headless Sway desktops in containers, sharing, asking, watching, clicking, typing, giving control back and stopping. That turned up two faults, both fixed: a tiled window drew past its edges until it was focused again, and screens whose rows are padded (most widths other than 1920 and 2560) had a green line at the bottom. Two real computers have not been tried. Drawing checked 2026-12-23 on a Radeon 660M in headless Sway: GPUI takes a new 1920x1200 picture 60 times a second as a `RenderImage` (about 2 ms of painting each, 42% of one core with the test's own picture making), as long as the old picture is dropped each time and the window sets `inactive_frame_interval: None` (30 a second without focus otherwise).

## Carried over from the 0.10.0 audit

Left from the audit before 0.10.0 (the rest of its later items shipped in 0.10.0: quieter logs, coalesced refusal events, Activity saves off the async workers, no GPL code or libdbus, pinned Actions, the website). Do them alongside phase 1.

- [x] Privacy: members see only the names of services they may use. The advert names those every member may use; each other member is told the rest on its own connection (Services, tag 9). A chosen device on 0.11 or earlier reads only adverts, so its services stay in the advert until it updates, and Access and `noscat expose list` say so. A service a member may not use answers like one that does not exist.
- [x] Shared names: when a name has moved to another host, the first page a browser loads there carries `Clear-Site-Data: "cache", "storage"`. The proxy knows by a cookie of its own (`noscat-host`), which the hosts never get, so it works once for each browser and across restarts. Checked 2026-12-24 in Chromium 156 and Firefox 153: both clear exactly that name. Cookies stay, because in Chromium `"cookies"` signs out of every shared name.
- [x] Android toolchain: AGP, Gradle, Kotlin and the libraries were brought up to date with 0.11.0, and checked again on 2026-12-24. The app builds against Android 17 and still targets 36; target SDK 37 moved to 0.13.0 (`docs/plan-0.13.0.md`). The APK's native libraries are now laid out for phones with 16 KB memory pages too.
- [ ] Upstream-blocked, watch only: the unsound heapless and lru under nostr and FIPS, the unmaintained crates under nostr-sdk 0.44, openmls and GPUI.

## Phase 4: release

- [x] Settings in the desktop app's Access section and the CLI, a visible indicator while someone is viewing or controlling, and a way to end either.
- [x] Docs in all three repos, packaging and CI. The Linux packages were installed and tried on Ubuntu, Debian, Fedora and Alpine, and every CI job passed on 2026-12-24.
- [x] The lockstep release per `docs/releasing.md`: noscat, the desktop app and the Android app, all on 2026-12-24.

## Moved out of 0.12.0

Decided 2026-12-23: 0.12.0 is screens between a Linux Wayland desktop and Android, both ways (phone to desktop was moved out and put back the same day). What follows comes in a later version, not chosen yet, and so does control on GNOME and KDE, which needs the RemoteDesktop portal and a computer to test on.

### X11, headless and the browser viewer

- [ ] Host: X11 capture with damage tracking, libvpx, XTest input. Works on Xvfb, so a VPS can serve a virtual desktop.
- [ ] Browser viewer for the CLI (WebCodecs), served on localhost.
- [ ] Hardware encoding (VA-API): list what the test machines can encode, then decide on hardware H.264.
