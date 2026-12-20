# noscat 0.15.0 plan: macOS

0.15.0 brings the desktop app to macOS, and screen view and control (0.12.0, `docs/plan-0.12.0.md`) to macOS and Windows. Moved here from 0.8.0 on 2026-11-25, when the roadmap was re-cut; it was 0.9.0 until the re-cut of 2026-11-27, and 0.11.0 until 2026-12-01. Bluetooth on macOS moved to Bluetooth's own release on 2026-11-30, and back here on 2026-12-19.

Renumbered on 2026-12-19, when a relay in every device became 0.11.0 (`docs/plan-0.11.0.md`): this was 0.12.0. macOS comes last, so that every feature is settled first; Bluetooth on macOS (phase 5 of `docs/plan-0.13.0.md`) is part of it.

- [ ] noscat-desktop on macOS: tray, Keychain for the storage key, an
      app bundle, signing and notarization (needs an Apple developer
      account).
- [ ] Safari with members' services (moved from 0.8.0, where it is
      documented as untested): a saved service and a quick expose at
      their `*.localhost:7080` URLs, a WebSocket, and Vite's live reload.
      If Safari does not resolve `*.localhost`, choose what the app does
      instead. Then update the notes in the README and man page.
- [ ] The desktop app's suggested services (0.10.0) on macOS: the ports this Mac listens on, through the system's own interfaces and without root.

## Screens on macOS and Windows

Moved from the screen's own release on 2026-11-30, with the access rules
of 0.12.0:

- [ ] macOS: ScreenCaptureKit, VideoToolbox, CGEvent, in the desktop app
      and `noscat-screen`; the viewer in the desktop app.
- [ ] Windows: DXGI, Media Foundation (libvpx fallback), SendInput, in
      `noscat-screen` (there is no Windows app).

## Release

- [ ] Docs in all three repos, CI green, and the lockstep 0.15.0 per
      `docs/releasing.md`.
