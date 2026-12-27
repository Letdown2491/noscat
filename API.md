# API.md: the app-facing API contract

The public surface the client apps consume: `noscat-client` (Rust, embedded
directly by noscat-desktop) and `noscat-ffi` (UniFFI, consumed by
noscat-android and later mobile platforms).

> **Current as of 0.12.0.** If your `Cargo.lock` pins a newer version than
> this stamp, distrust this file and read the crate source; if you change
> the public surface, update this file in the same commit.

Rules that keep this file true:

- Any change to a `pub` item of `noscat-client` or `noscat-ffi` updates
  this file in the same commit. Semantic changes (defaults, threading,
  timeouts) count even when signatures do not.
- Bump the stamp on every release.
- The wire protocol is NOT this document: see `docs/nip-noscat.md`.
- The desktop app embeds `noscat-client` directly and must not reach into
  `noscat-core` beyond the items listed here.

## Crate map

| Crate | Consumers | Contents |
|---|---|---|
| `noscat-client` | noscat-desktop (direct dep), the CLI | `Client`, `Event`, `Member`, config, identity sources |
| `noscat-ffi` | noscat-android (UniFFI bridge) | `NoscatClient`, `Event`, mesh functions, identity helpers |
| `noscat-core` | private (client + ffi + cli) | FIPS data plane, QUIC streams, Marmot mesh group, device runtime, app protocols |

---

## noscat-client (Rust)

A `Client` is one running device: identity, state directory, mesh
membership, data plane and an event stream.

### Identity and config

```rust
pub enum IdentitySource {
    Ephemeral,       // fresh keypair per process
    Secret(String),  // hex secret or nsec1...
    File(PathBuf),   // created 0600 on first use; refused if group/world readable
}

pub struct ClientConfig {
    pub identity: IdentitySource,              // default: Ephemeral
    pub relays: Option<Vec<String>>,           // None = DEFAULT_RELAYS
    pub join_relays: Vec<String>,              // a pairing code's relays, when started to join through them
    pub listen: Option<SocketAddr>,            // FIPS UDP bind; None = any port (41641 when reachable)
    pub mesh_dir: Option<PathBuf>,             // device state dir; None = temp dir, gone on drop
    pub device_name: Option<String>,           // shown to members (advert); None = the device model on Android, the hostname elsewhere, else "noscat"
    pub reachable: Option<Option<SocketAddr>>, // Some(None) = STUN, Some(Some(a)) = advertise a
    pub lan_discovery: bool,                   // default: true (mDNS)
    pub max_incoming_bytes: Option<u64>,       // None = MAX_INCOMING_BYTES (4 GiB); concurrent receives are also capped (8 GiB / 8 transfers by default)
    pub static_peers: Vec<(String, SocketAddr)>, // known addresses (npub or hex)
    pub stun_servers: Option<Vec<String>>,     // None = data plane defaults
    pub proxy_port: Option<u16>,               // services proxy on 127.0.0.1; None = DEFAULT_PROXY_PORT (7080), Some(0) = any free port (new in 0.8.0)
}
```

A mesh that spans networks needs at least one reachable member (a port forward, a VPS, a
public IPv6 address); members behind NAT reach each other through it.

`join_relays`: a client started in order to join with a code that names
relays (`parse_pairing_relays(code)`, a private mesh's) passes them here.
Until the join ends it uses only those, from its first moment, so nothing
of it (key package, relay lists, inbox subscription) reaches `relays` or
the defaults. A join that fails goes back to `relays`. Ignored once in a
mesh. `join()` alone switches to the code's relays only when it is called,
after the device has already published at start.

`set_storage_key(Option<[u8; 32]>)` seals the device's secret files
(`identity.nsec`, `mesh-state.json`, `mesh-history.json`, `access.json`,
`services.json`, `url-names.json`) at rest with XChaCha20-Poly1305 from
then on; plain files migrate on their next write. It is process-wide:
call it once at start, before any client or device-directory helper. The
apps keep the key in the platform keystore (Android Keystore, the desktop
keyring); the CLI writes plain files. A sealed file opened without the
right key is an error ("... is encrypted ..."), never treated as missing,
so no fresh identity replaces it; losing the key loses the device, and
only deleting its directory (Forget mesh) recovers.

A plain file is still read while a key is set, on purpose: that is how
files from before the key migrate. So the key keeps the files from being
read off the disk, not from being replaced by someone who can already
write the directory (on a computer that user can change the shell's
startup files too; on Android the directory is the app's own). Every
file in the device directory is written owner-only (0600) where the
platform has modes.

### Client

`identity_npub(&IdentitySource)` resolves an identity (creating the file)
without starting anything.

Also exported: `parse_pairing_target(&str)` (a QR's `noscat:` URI, a bare
npub or hex key to a public key; what the join screens use to validate
input), `pairing_code(joiner, inviter)` (new in 0.11.0: eight characters such as `K7QM-2XPA` that both screens show while a device joins; `inviter` is the scanned code as it is; takes a moment and 64 MB, so not on a UI thread), `parse_pairing_relays(&str)` and `pairing_uri(npub, relays)` (a
private mesh's relay hints in a pairing URI), `DEFAULT_RELAYS` / `default_relays()`, `MAX_INCOMING_BYTES`
(4 GiB; concurrent incoming file transfers are capped at 8 files and 8 GiB unless a larger per-file cap is configured) and `DEFAULT_LISTEN_PORT` (41641, used when reachable). New in
0.8.0: `Service { name, port, kind }`, `ServiceKind { Web, Tcp }` and
`DEFAULT_PROXY_PORT` (7080). From 0.10.0 `Service` also has `host: Option<IpAddr>` (a LAN service, see `add_service`), so a struct literal needs it: `Service::local(name, port, kind)` builds a service on the device itself, and `on_lan()` says a member's service is opened by name only.

`Client::start(config) -> Result<Client, ClientError>` starts the device
right away (relay connections, key package, data plane). It blocks for a
few seconds; call it from a worker thread, never from inside an async
runtime. Cloning shares the device; dropping the last clone stops it and
releases the directory, so a new `Client` can start on it right away (the
apps join with one client, drop it, then start their long-running one).
Only one `Client` may run per state directory, across processes too:
`start` locks `<dir>/lock` and fails with `ClientError::Busy` while another
client holds it, in this process or another. `Client::running(dir)`
returns the one running in this process. `Client` is `Send + Sync`;
dropping it from async code is safe.

Mesh:

| Method | Returns | Contract |
|---|---|---|
| `npub()` | `&str` | This device's address. Cheap. |
| `in_mesh()` / `mesh_name()` | `bool` / `Option<String>` | |
| `device_name()` | `String` | This device's name, as members see it. |
| `set_device_name(name)` | `()` | Rename; blocks until the advert carrying it is published, so members see it within seconds. Blank is ignored. The caller saves the name for the next start (config `device_name`). |
| `create_mesh(name)` | `()` | New mesh with this device as the only member. Since 0.11.0 its devices are its relays. |
| `create_mesh_on_relays(name)` | `()` | New in 0.11.0, for tests and tools. A mesh on this device's relays, as before 0.11.0, so devices with an older version can be added. It switches to built-in relays by itself like any such mesh. |
| `invite(target)` | `Invited` | Add a device (npub or `noscat:` URI). The device must be waiting in `join`: that is when it offers its key package. Without one this fails after 60 seconds with built-in relays, 10 on other relays (it may have to wait: not for a UI thread). Once this returns the device is a member. `Invited { welcome_accepted }`: whether a relay also took its invitation (the Welcome). When `false`, say "added, invitation not delivered yet": the Welcome is resent in the background (wrapped afresh each time) while a client runs for this directory, until the device shows up or a week passes, and `Member::state` is `Pending` meanwhile. A relay accepting it is not proof of delivery either, so it is resent (more slowly) until the device is seen. A used key package (one an earlier Add consumed) is refused; with nothing else to use, the error says the device must publish a fresh one (`noscat mesh join '<code>'` there). (New in 0.7.0; was `()`.) With none of the mesh's relays reachable it fails with an error starting "no relay reachable" (new in 0.8.0): within about 10 seconds, or after the 15 second publish wait when a relay still looked connected (nothing had been sent on it since the network went away): show it as is, the device is cut off from the relays, not the invitee at fault. |
| `join(inviter, timeout)` | `()` | Wait for the inviter's invitation and join. The scanned QR is the trust anchor: only an invitation from that device is accepted or, with built-in relays, from another member its code names, into a mesh the scanned device is in. Pass the scanned code whole: when it names relays (`?relay=`, a private mesh's), the join goes through them alone, logged in (NIP-42). A device the mesh still lists (reinstalled with the same identity, or it never got its invitation) joins the same way: the inviter readmits it (new in 0.8.0; before, nothing happened and invite refused it as already a member). |
| `mesh_relays()` / `is_private()` | `Vec<String>` / `bool` | The mesh's relays outside its own devices; with built-in relays these are the last resort and may be none. Whether the mesh is private (one with built-in relays always is). |
| `relay_status()` | `RelayStatus` | New in 0.11.0. `{ built_in, waiting_for, reached, outside, last_resort }`. `built_in`: the mesh's devices are its relays, and there is nothing to show unless `outside` has some left. Until then, `waiting_for` lists the members (npubs) that have not said they run a relay themselves (they need an update, or were not online since theirs), and `reached` says whether some reachable member was reached from another network: a mesh switches by itself once the first is empty and the second true. `outside`: the relays outside the mesh. `last_resort`: those are in use, since no member answers. `Event::Roster` follows a switch: read it again then. |
| `own_address()` | `OwnAddress` | New in 0.11.0. `{ public, direct, local }` (each address optional), to explain how to make this computer reachable. `direct`: it holds the public address itself, so there is no router to set up. `local`: where a router's port forward (UDP, `DEFAULT_LISTEN_PORT`) must point. Asks the mesh's reachable members and STUN servers, and public STUN servers only when it has neither and is not private by choice: call it when someone looks at that setting, not in the background. Blocks for up to a few seconds. |
| `set_mesh_relays(relays)` | `()` | Replace the mesh's relays (1 to 16 `wss://` URLs). Every member moves to the new list. With built-in relays it may be empty (new in 0.11.0): there is no last resort then. |
| `mesh_stun()` / `set_mesh_stun(servers)` | `Vec<String>` / `()` | The mesh's STUN servers (`ip:port`, no hostnames, at most 8; empty removes them). Members use a new list at once (from their next start before 0.11.0); config `stun_servers` overrides them. Without any, a shared mesh uses public STUN servers and a private mesh none; with built-in relays the mesh's reachable devices answer instead. The FFI has `meshStun()` and `setMeshStun(servers)` (both blocking). |
| `set_private(bool)` | `()` | Make the mesh private (every device uses only the mesh's relays, logs in to them with NIP-42, leaves its own and the public ones) or shared again. Noscat logs in to no other relay. Fails in a mesh with built-in relays, which is always private. |
| `stop()` | | New in 0.11.0. Stop the device now, telling linked members, though other handles remain (for a program about to exit). Dropping the last handle does the same. Blocks; not from async code. |
| `pairing_uri()` | `String` | What the pairing QR shows: `noscat:<npub>`, plus `?relay=` for each of a private mesh's relays, or with built-in relays for this device and up to 3 reachable members, with their addresses. To put it on a screen use `open_pairing()`. |
| `open_pairing()` | `String` | New in 0.11.0. `pairing_uri()`, for showing it. Also tells the mesh that this device shows its code: requests of devices that scan it then come here (`JoinRequest`), even when only another member can hear them. Call it when the code appears and every 15 seconds or so while it stays, since its addresses change. Blocks for a moment. |
| `remove(target)` | `()` | Remove a member. Every member is an admin and may do this. Fails with "no relay reachable ..." when none of the mesh's relays is (see `invite`); so do `leave`, `set_mesh_relays`, `set_private` and `set_mesh_stun`, which commit too (new in 0.8.0). |
| `leave(timeout)` | `()` | Leave; waits for another member to commit it. With none in time it forgets the mesh locally anyway: the request stays on the relays and the next member to come online completes it. With built-in relays and no other member connected within 15 seconds it fails (new in 0.11.0): nobody would hear of it. The last member just forgets the mesh. When there is nothing to leave, the error message contains "this device is not in a mesh". |
| `forget_mesh()` | `()` | Forget the mesh without telling the others, who list this device until one of them removes it. For when `leave` fails because no member can be reached, and none will be (new in 0.11.0). Over FFI, stop the client and delete its directory instead. |
| `members()` | `Vec<Member>` | `npub, name, admin, this_device, online, last_seen_secs, reachable, control, screen, connected, state, services`. `screen` (`screen::ScreenOffer`, new in 0.12.0): `None`, `View` or `Control` (see Screen). `services` (new in 0.8.0): what its latest advert names and, from 0.12.0, what it told this device alone, so only services this device may use, except from members before 0.12.0 (this device: what it offers); URLs come with `mesh_services()`. `reached` (new in 0.11.0): it is reachable and a member on another network got through to it; until then show a reachable device as not confirmed yet. `state` (`MemberState`, new in 0.7.0; `Default` is `Active`): `Active` once it has sent anything (or it was a member before this device joined), `Pending` while a member added since this device joined has not been heard from (show it as joining), `NeverJoined` once a week has passed without a word from it (it most likely never got its invitation: a join request from that device readmits it, so offer to join again from there). Persistent: unlike presence, it survives restarts. `control`: it offers a terminal (see Terminal). `online`: its advert arrived over the relays recently, which says nothing about whether data can reach it. `connected`: data can flow to it now (a direct link or a live connection, possibly relayed). While `up` or `expose` runs, the client keeps a connection to every online member (dialing every 30 s; a member it cannot reach is dialed less and less often, down to every 10 minutes, until a dial succeeds or it goes offline), so online but not connected means seen but unreachable. `reachable`: its latest advert says it is reachable from the internet. A `Roster` event follows every connection change. Sorted for display: this device first, then by name (case-insensitive), then unnamed devices, ties by npub; presence never reorders it, and `Roster` events carry the same order. |
| `member_age_secs(npub)` / `member_online(npub)` | `Option<u64>` / `bool` | Presence from adverts (sent every 2 minutes, fresh for 10). |
| `join_requests()` | `Vec<JoinRequest>` | `npub, name, age_secs, code` (`code` new in 0.11.0, see `pairing_code`; `name` is always `None` with built-in relays): devices that asked to join in the last 15 minutes and are not members yet, oldest first. On other relays they are read from those, so a process started after the request (a CLI next to a service) sees them too. With built-in relays a device knows only what it heard, or was told, since it started: a joining device calls every few seconds. These include requests for another member's code, which raise no event here. The `JoinRequest` event is the live signal. Invite one with `invite(npub)`. Not in the FFI (the apps use the event). |
| `network_changed()` | `()` | Re-check paths after a network switch. Apps call it when the platform reports a new default network (Wi-Fi to cellular and back): without it, paths through the old address take minutes to time out. |
| `events()` | `Option<Receiver<Event>>` | Take the receiver once; pump it forever. |

Access (who may do what to this device; new in 0.6):

Incoming streams fall in five groups: `AccessGroup::Send` (files, chat,
clipboard), `Services` (forwards), `Control` (terminal, from 0.6), and from 0.12.0 `Screen` (seeing the screen) and `ScreenControl` (acting on it, which needs `Screen` too). Each
member gets an `AccessRule` per group: `Allow`, `Deny` or `Ask` (not for send and services: `AccessGroup::can_ask()`). Defaults: send and services allow, the others ask. No rule for one group grants another. Going back to a version before 0.12.0 keeps the older groups' rules and may drop the screen's. Rules are saved in
the state directory (`access.json`, sealed under a storage key) and never
leave the device. A refused opener gets `ClientError::Stream` with "not
permitted" (chat: `ChatFailed`, files: `TransferFailed`).

From 0.9, rules apply to what is already open too. A change that blocks a member (its own rule, a default, or a reset to a blocking default) ends its open forwards, incoming files and terminal sessions in that group at once; a change from allow to ask ends what the allow let in, while a session allowed once or by an answer stays until a block. The member sees its stream end; the host gets `TerminalClosed` for a session and `TransferFailed` for a file. A member removed from the mesh loses its allow rules and keeps its blocks and asks, so a device added back with the same key starts from the defaults. A member readmitted after falling behind (ADR 0009) is never removed, so it keeps its rules. A device that was itself behind while a member was removed and added back cannot tell, and keeps that member's rules.

| Method | Returns | Contract |
|---|---|---|
| `access_defaults()` | `AccessRules` | `send, services, control, screen, screen_control` (the last two new in 0.12.0): the rules for members without their own. |
| `access_of(device)` | `AccessRules` | The rules that apply to `device` (its own, else the defaults; deny for every group while it is blocked). |
| `access_devices()` | `Vec<(String, Vec<(AccessGroup, AccessRule)>)>` | Members with rules of their own (npub) and those rules. |
| `set_access(device?, group, rule?)` | `()` | Set a member's rule (`None` device: the default; `None` rule: back to the default). `Ask` for send or services is an error, and so is `Allow` for the screen groups without a device: a device added later must not see the screen by itself (new in 0.12.0). Saved at once, and ends open streams it no longer allows (above). |
| `reset_access(device)` | `()` | Drop a member's own rules. Like `set_access`, ends what the defaults no longer allow. A block is not a rule and stays. |
| `is_blocked(device)` | `bool` | Whether the member is blocked (new in 0.10.0). |
| `blocked()` | `Vec<String>` | The blocked members' npubs (new in 0.10.0). |
| `access_refusals()` | `Vec<AccessRefusal>` | Activity's refusals, newest first (new in 0.10.0): `peer, group, service?, count, last_secs_ago`, one entry per member and what it asked for (`service` when a service's rule refused it), counted. Kept on the device (`activity.json`, sealed) for 7 days or 200 entries, whichever is reached first, across restarts; never logged. `Event::AccessRefused` says when to read it again. |
| `clear_access_refusals()` | `()` | Forget them (new in 0.10.0). |
| `open_streams()` | `Vec<OpenStream>` | Activity's open connections (new in 0.10.0): `id, peer, group, service?, secs`, the forwards (`Services`) and incoming files (`Send`) members have open here, oldest first. Terminal sessions are `terminal_sessions()`. |
| `disconnect(id)` | `bool` | End an open stream; `false` when it is no longer open. The member may open it again if its rules allow: block it to keep it out. |
| `set_blocked(device, blocked)` | `()` | Block a member: it gets nothing, whatever its rules, and what it has open ends at once; it stays in the mesh and keeps its rules, which apply again once unblocked (new in 0.10.0). Saved at once. |
| `set_access_prompts(on)` | `()` | An app is here to answer prompts. Off (the default: a headless host), a group set to ask refuses at once and logs `NoOneToAsk`. |
| `answer_access(id, answer)` | `()` | Answer an `AccessRequest`: `AccessAnswer::Once`, `Always` (also saves an allow rule) or `Deny`. Errors once it no longer waits. |
| `answer_waiting(device, group, allow)` | `bool` | Answer a member's waiting request without its id (the CLI's `allow`/`deny`); whether one waited. |
| `allow_once(device, group)` | `()` | Allow the waiting request, or else the member's next one (until the client stops). |
| `access_requests()` | `Vec<AccessRequest>` | `id, peer, group, age_secs, outcome`: waiting requests, then the last 50 refused or asked ones, newest first. `AccessOutcome`: `Waiting, Allowed, Denied, TimedOut, NoOneToAsk`. A refusal repeating within a minute is one entry. |

In the FFI as `accessDefaults()`, `accessOf(npub)`, `accessCustom()` (npubs only), `setAccess`, `resetAccess`, `setAccessPrompts`, `answerAccess`, `accessRequests()`, and from 0.10.0 `isBlocked(npub)`, `blocked()`, `setBlocked(npub, blocked)`, `accessRefusals()`, `clearAccessRefusals()`, `openStreams()`, `disconnect(id)`.

Activity in the apps is built from three calls: waiting requests are `access_requests()` with outcome `Waiting`, open connections are `open_streams()` plus `terminal_sessions()`, and recent refusals are `access_refusals()`.

From 0.10.0 each saved service also has a rule of its own, `ServiceAccess`: `Everyone`, `Chosen(npubs)` or `Nobody` (services methods below). A forward to a saved service needs both the services group (`Allow`) and the service's rule; a quick expose and the default service have no rule of its own. A service without a rule is for everyone, which is how services behaved before 0.10.0, so updating changes no one's access. The rule applies however a member asks: by name (Open, from 0.10.0 members) or by port (older members). A member removed from the mesh is taken off every service's chosen devices, like its other allows.

From 0.12.0 members learn only the names of services they may use. The advert names those every member may use; the others are told to each allowed member over its own connection, so they appear once it is connected (`ServicesChanged` fires either way). A forward to a service the member may not use fails with the same error as one to a service that does not exist: "no such service, or this device is not allowed to use it". A member that may use no services at all is still told "not permitted".

Terminal (new in 0.6; hosting on computers only, viewing everywhere):

| Method | Returns | Contract |
|---|---|---|
| `open_terminal(target, cols, rows, term)` | `MeshStream` | Blocks until the member's shell started; `TerminalWaiting` fires while it asks its user (it gives up after 60 s). The stream carries `TermFrame`s (`encode()`, `TermFrame::read(&mut stream)`): write `Input(bytes)` and `Resize { cols, rows }`, read `Output(bytes)` until `Exit(status)`. Dropping it ends the session. Refused: `ClientError::Stream` with "not permitted" or "does not offer this". |
| `terminal_sessions()` | `Vec<TerminalSession>` | `id, peer, secs`: sessions members have open here. |
| `end_terminal(id)` | `bool` | Kill a session's shell; the viewer gets `Exit(-1)`. Whether it was open. |
| `start_terminal(target, cols, rows, term)` | `TerminalHandle` | For apps: `open_terminal` with the stream run by the client. `id()`, `peer()`, `write(bytes)`, `resize(cols, rows)`, `close()` (also on drop). Output arrives as `TerminalOutput { session, data }`, the end as `TerminalExited { session, code, error }` (the last event of the session). |
| `state_dir()` | `&Path` | The state directory. Hosted sessions are logged in its `terminal.log` (who, when, how long, exit status). |

A device offers a terminal (`Member::control`, the advert's `control`
tag) when it can host one and some member could get in: an allow rule,
or ask with an app attached (`set_access_prompts(true)`). Show the
terminal action only for members with `control`.

Screen (new in 0.12.0; types in `noscat_client::screen`). One member at a time sees this device's screen. The client runs the streams, rules and events; the app captures, encodes and acts on input.

| Method | Returns | Contract |
|---|---|---|
| `share_screen(host?)` | `()` | Share through an `Arc<dyn ScreenHost>`, or stop (`None`), which ends the session. Not saved: call it at each start when the user has it on. |
| `screen_session()` | `Option<ScreenSession>` | `id, peer, secs, input`: who sees the screen now. Show it for as long as it lasts, with a way to stop. |
| `end_screen(id)` / `end_screen_input(id)` | `bool` | End the session, or only the member's control. Whether there was one. |
| `open_screen(target, limits)` | `ScreenView` | View a member's screen. Blocks until it starts; `ScreenWaiting` fires while the member asks its user. `Limits { max_width, max_height, max_fps }`, 0 for any size. Refused: `ClientError::Stream` with "not permitted", "does not offer this", "another device is viewing this screen" or "no video format in common". |

- `ScreenHost` (the app implements it): `takes_input()`, and `view(request)`, called on a thread of its own for each permitted viewer; it may block. `ScreenRequest`: `id, peer, limits, codecs`; `start(codec)` gives the `ScreenStream`. Dropping the request, or taking over 60 s, tells the viewer the screen is unavailable.
- `ScreenStream`: `format(width, height)` before the first picture and before a keyframe of another size; `ready()` before each capture (skip it when `false`: the viewer is behind); `plan(held, width, height, fps)` before each picture and while one is held back, for the size and bitrate (`Plan { width, height, kbps }`) that suit the link: it follows what the viewer receives, and asks for smaller pictures where a lower bitrate is not enough; `send(keyframe, captured, data)`, `false` once the session is over (`is_over()` tells without sending). Send every picture that was encoded: later ones build on it. `events()` once gives the receiver of `ScreenHostEvent`s: `KeyframeWanted`, `Limits`, `Input(InputEvent)`, `Ended`. Dropping the stream ends the session. The client lets go of held keys and buttons itself (as `Input` events with `down: false`) when control ends or the viewer is silent for 3 s.
- `ScreenView`: `codec()`; `next()` blocks for the next `ScreenFrame` (`Format`, `Picture`, `End`; `None` when there are no more), `shown(number)` for each picture decoded, without which the member stops sending; `want_keyframe()`, `set_limits(limits)` (`max_fps` 0 pauses), `through()`, the npub of the member that relays the session now (`None` when direct or not known; ask every few seconds and show the name, since the session uses that member's data), `close()` (also on drop); `open_input()` asks for control and gives a `ScreenInput`, whose `send(event)` returns `false` once control ended (dropping it ends control). `InputEvent`: `MoveTo` (0 to 65535 across the picture), `MoveBy` (pixels of the member's screen), `Button`, `Scroll` (1/120 of a wheel step), `Key` (USB HID usage), `Text` (typed whatever the layout, with the modifier keys that are down). Methods may be called from different threads.
- A device offers its screen (`Member::screen`, the advert's `screen` tag) while it shares and some member could get in, by an allow rule or by asking with an app attached. Sessions are logged in `screen.log` in the state directory, on both devices: how long each lasted, whether its data went directly or through another member, and which, the round trip and the data its connection carried.
- In the FFI: `MeshMember.screen`, the two access groups, the events, and `openScreen(target, ScreenLimits)` returning a `ScreenView` object: `next()` (blocks; `ScreenFrame.Format`, `Picture` or `End`, `null` once it is over), `shown(number)`, `wantKeyframe()`, `setLimits(limits)`, `through()`, `end()` and `openInput()` (blocks until the member answers). That returns a `ScreenInput` object: `moveTo(x, y)`, `button(ScreenButton, down)`, `scroll(dx, dy)`, `key(usage, down)`, `text(text)`, each `false` once control has ended, and `end()`, which gives control back. They do not wait for the network.
- Hosting in the FFI: `shareScreen(host)` (null stops) with a `ScreenHost` callback: `takesInput()` (call `shareScreen` again when it changes) and `view(request)`, which may return at once. Keep the `ScreenRequest` (`peer()`, `limits()`) and `start()` or `refuse()` it within a minute; `start()` gives a `ScreenStream`: `nextEvent()` blocks for the next `ScreenHostEvent` (`KeyframeWanted`, `Limits`, and the input: `MoveTo`, `MoveBy`, `Button`, `Scroll`, `Key`, `Text`; null once the session is over), `format(width, height)`, `ready()`, `plan(held, width, height, fps)`, `send(keyframe, data)` and `end()`, as on `ScreenStream` above. A key held down repeats on the host, not at the viewer. `endScreen(id)` and `endScreenInput(id)` end a session or its control. The app answers `AccessRequest` events for the two groups after `setAccessPrompts(true)`.

Receiving:

| Method | Returns | Contract |
|---|---|---|
| `up(out_dir, bridge_to)` | `SocketAddr` | Accept files into `out_dir`; bridge default-service streams to `bridge_to` when set. Emits `Listening`. |
| `receive_file(out_dir)` | `()` | Accept files into `out_dir` without touching the bridge. |
| `expose(to)` | `SocketAddr` | Bridge default-service streams to the TCP service `to`. Emits `Listening`. |
| `serve_port(port, enabled)` | `()` | A quick expose: members may forward to `port` on this device's loopback (`127.0.0.1`, else `::1`; only `127.0.0.1` before 0.8.0) by number while this client runs. Since 0.8.0 it is announced as a web service named by the number (`http://<port>.<device>.localhost:7080`). Not saved. |
| `served_ports()` | `Vec<u16>` | The quick exposes running (new in 0.8.0). |
| `serve_stdio()` | `()` | Netcat mode: bridge the first default-service stream to stdio. Blocks. |

Sending:

| Method | Returns | Contract |
|---|---|---|
| `connect(target)` | `MeshStream` | `AsyncRead + AsyncWrite` to the member's default service. |
| `pipe_stdio(target)` | `()` | Netcat mode, dial side. Blocks. |
| `send_file(path, target)` | `u64` | Async; returns the transfer id that its `Transfer*` events carry. Resumes a partial the receiver kept. While this device sees a member's screen or shows its own, files it sends (to anyone) slow down to leave room for the video (new in 0.12.0). |
| `cancel_transfer(target, path)` | `bool` | The receiver keeps its partial for a resume. |
| `send_chat(target, text)` / `send_clipboard(target, text)` | `()` | Delivery is `ChatDelivered` or `ChatFailed`. Text up to 64 KiB. A send that fails on an existing connection is tried once more on a fresh one. Never resent automatically after `ChatFailed` (the member may have it already); apps offer a manual retry. |
| `forward(target, local)` | `u64` | Listen on `local`; each TCP connection goes to the member's default service. |
| `forward_port(target, local, remote_port)` | `u64` | Same, to a port the member serves (one of its services, or a quick expose). |
| `forward_service(target, local, &service)` | `u64` | Same, to one of the member's services from `mesh_services()`, opened by name (new in 0.10.0); by its port with a member too old to open by name. How the apps reach a member's TCP service: the only way to reach a LAN service, which has no port. |
| `list_forwards()` / `cancel_forward(id)` | `Vec<ForwardInfo>` / `bool` | `ForwardInfo { id, target, local, remote_port, service }` (`remote_port` 0 = default service, or a service by name; `service`, new in 0.10.0, the name `forward_service` opens). `cancel_forward` is confirmed by `ForwardStopped`; since 0.8.0 it also closes the connections running through the forward (before, they ran on until either end closed). |

Services (new in 0.8.0, #21). A service is a port on this device's
loopback with a name; members see it in this device's adverts and reach
it by port number, as the services access group allows. The proxy, which
`up()` and `expose()` start (not `serve_port()`, so not the CLI's
`noscat expose <port>` on its own), serves members' web
services to this machine's browsers at `*.localhost` URLs.

| Method | Returns | Contract |
|---|---|---|
| `services()` | `Vec<Service>` | This device's saved services (`services.json` in the state directory, sealed like the rest), in the order added. |
| `add_service(service)` | `()` | Save and announce (the advert goes out now). The same name again replaces it. `ClientError::Invalid` with a message for people: a name that is not a DNS label (lowercase letters, digits, `-`, at most 63) or is only digits (those name quick exposes), port 0, a port (or, for a LAN service, an address and port) another saved service has, more than 32. From 0.10.0, `host: Some(ip)` offers a device on this device's network instead (a printer at `192.168.1.50:80`): a private address only (`10/8`, `172.16/12`, `192.168/16`, `169.254/16`, IPv6 `fc00::/7`; never loopback, a public address or a hostname), refused with a message otherwise, and never the cloud metadata address (`169.254.169.254`, `fd00:ec2::254`). Members see it without its address or port (`port` 0) and open it by name only; this device bridges each connection to the address, and the LAN device sees this device's address, not the member's, so the rules here are its only check. |
| `add_service_with(service, access?)` | `()` | `add_service` with who may use it (new in 0.10.0). `None` keeps a saved service's rule and gives a new one none (everyone), except a new LAN service, or a service on this device turned into one, which starts at `Chosen` with nobody chosen. Saving a service with a new port or address ends what members hold open on the old one. The rule is saved before the service is announced, so it is never open wider than asked. The apps' share dialog passes `Chosen`. |
| `suggest_services(all)` | `Vec<Suggestion>` | Services this computer could share (new in 0.10.0): the TCP ports it listens on, on loopback or every address, one per port, without the ports its services and quick exposes use, the proxy's, this process's and `noscat`'s, admin APIs (Caddy 2019, Docker 2375 and 2376) and debugging ports (5005, 5037, 9222, 9229, 9230). `Suggestion { port, host, program, title, name, kind, warning, system, other_user }`: `title` for people ("PostgreSQL", "Vite dev server (node)", "Unknown service on port N"), `name` a free service name to start the share dialog with, `warning` a sentence when it often has no login or another user runs it, `system` for ports below 1024, those of system accounts (root and uids below 1000, Linux only) and known daemons, listed only with `all`. Linux reads `/proc/net/tcp{,6}` (every listening socket with its owner; `other_user` only there); other systems see only sockets whose process this user may read. Never contacts a port. Blocking; empty on Android and iOS. Keep the list out of logs. |
| `suggest_network_services(wait)` | `Vec<Suggestion>` | What devices on this network announce over DNS-SD (`_http`, `_ipp`, `_ssh`, `_smb`, `_rfb`), gathered for `wait` (new in 0.10.0), each with `host` its first private IPv4 address, without the address and port pairs already saved. Sends mDNS queries, so only when the user asks. Announced names are shown without control characters or direction overrides (anyone on the network chooses them), and this computer's own announcements are left out. Share one as a LAN service with `add_service_with(.., Some(Chosen))`. Blocking for `wait`; empty on Android and iOS. |
| `remove_service(name)` | `bool` | `false` when there was none by that name. What members hold open on it ends. Its rule goes with it, so a later service by that name starts without one. |
| `shared_services()` | `Vec<SharedService>` | Names served by backup hosts (new in 0.10.0), kept on this device only (`shared-services.json`, sealed) and never sent to members: `SharedService { name, hosts: Vec<SharedHost { npub, service }> }`, hosts in order of preference. `http://<name>.shared.localhost:<proxy port>` opens the first host's web service that answers, and stays with it until opening it fails; only then does a new connection go to the next host that answers (an online one before an offline one; a host that failed in the last 30 seconds after both), and it stays there, even once an earlier host is back. The host it is with is always tried first, online or not: presence comes from relays, and only failing to answer moves a name. Opening fails before the browser's request is sent, so a request is never sent twice; connections open to a host that goes away drop, and the next host may need a new sign-in, since hosts share no data. Each host but the last gets 10 seconds to answer, the last 30. A shared name never lets a host register a service worker (`Service-Worker: script` gets a 403): one would keep answering for the name after it moved to another host. No member's URL label is `shared`: a member whose name gives it is tagged like a clash. Tell users that every chosen host can receive the site's login cookies. |
| `set_shared_service(service)` / `remove_shared_service(name)` | `()` / `bool` | Save one, replacing one by that name, and start it over at its first host; `ClientError::Invalid` for a name that is not a service name, no host or more than 8, a key that does not parse, the same host twice, or more than 32 names. Hosts are kept by npub however their keys were given (hex, a `noscat:` link). If the saved file cannot be read (no storage key, damaged), saving is refused rather than replacing it. `SharedService::check()` gives the same reasons without saving. A host that is not a member, or offers no web service by that name, is passed over when the name is used, with the reason on the error page if none answers. |
| `shared_url(name)` / `shared_host(name)` | `Option<String>` / `Option<SharedHost>` | Its URL while the proxy runs; the host it is with now, `None` until one answered since it was saved or the client started. |
| `service_access(name)` | `ServiceAccess` | Who may use a saved service (new in 0.10.0); `ClientError::Invalid` for a name that is not one. |
| `set_service_access(name, access)` | `()` | Set it (new in 0.10.0). Saved at once; what a member it no longer lets in has open on the service ends, as with `set_access`. |
| `service_name_waits(name)` | `Vec<String>` | The devices (npubs) that keep a saved service's name visible to every member (new in 0.12.0): they may use it and run a version before 0.12.0, so its name has to stay in the advert until they update. Empty otherwise. Read it again when showing it. Client only; the phone offers no services. |
| `choose_service_device(name, device, allow)` | `ServiceAccess` | Add a device (npub, hex or `noscat:` link) to the service's chosen devices, or take it off, and return the rule now (new in 0.10.0; the CLI's `expose allow` and `deny`, the desktop's toggles). For nobody, adding makes it for that device alone and taking off changes nothing. `ClientError::Invalid` for a service for everyone: set `Chosen` first. Client only; the phone offers no services. |
| `mesh_services()` | `Vec<MeshService>` | Every member's services, this device's included, members in roster order: `npub, member_name, this_device, online, service, url`. `url`: `http://<service>.<device>.localhost:<proxy port>` (a quick expose's name is its number); for this device's own `http://localhost:<port>`, or `http://<address>:<port>` for its LAN services; `None` for a TCP service (use `forward_service`) and while the proxy is not running. `<device>` is the member's name made a URL label (`Pixel 9a` is `pixel-9a`). When two members' names give the same label, each gets a dash and four npub characters after it, except a member that held the label before (so a later name never takes a member's URL and its browser origin); the npub always works too. The proxy passes a request from the service's own origin, from no page (an app's HTTP client sends no `Origin`), or a link followed from a `*.localhost` page, and refuses other origins and any `Host` not under `localhost`. Read it again on `ServicesChanged`. An offline member's services stay listed: show them as offline. |
| `proxy_port()` | `Option<u16>` | The proxy's port once running. A port in use leaves it off, with a `Stopped { what: "services proxy" }` event; the client runs on. |

The proxy routes each connection by the `Host` of its first request and
passes `Host` on unchanged. It refuses any request (every one on a
connection, not only the first) from another origin (by `Sec-Fetch-Site`,
`Origin` and `Referer`), other `*.localhost` origins included, except a
link followed from a `*.localhost` page (never in a frame). So neither web
sites nor other members' services can send requests to a service; other
users of the machine can, as with a forward. An unknown name gets a page
listing the services; a device's old URL name redirects to its new one
for 30 days after a rename.

Scope: only members of this device's mesh can reach it or be reached.
Streams from anyone else never get past the data plane. A device that is
in no mesh can do nothing but create, join and be invited.

### Event (exhaustive; UIs must match every variant)

Peers are bech32 npubs.

| Variant | Fields | Meaning |
|---|---|---|
| `Listening` | `npub, addr` | Receiving is set up; the pairing QR banner belongs here. |
| `TunnelUp` | `peer` | A connection with a member is up (dialed or accepted). A device linked while it was being added gets it once it is a member. |
| `TunnelClosed` | `peer, error` | It ended; `error` set when not a clean close. From 0.9, not sent when a newer connection to the same member had already opened (the older one ending, often by timing out, closes nothing the app sees). |
| `TransferStarted` | `id, peer, name, size, incoming, path` | A transfer began, either direction; `id` names it in every later transfer event. `path` is the source of a send, `None` on a receive. |
| `TransferDone` | `id, peer, path` | Whole file verified (sha256) and in place. On send, `path` is the source; on receive, the final file, whose name may differ from the sent one when it was taken. |
| `TransferPartial` | `id, peer, path` | Receive ended without a whole file; the `.noscat-part` resumes on resend. |
| `TransferProgress` | `id, peer, path, sent, total` | Both directions, at most one event per percent. `path` is the source on a send, the partial on a receive (`<name>.<32 hex>.noscat-part` since 0.8.0: keyed by the first 16 bytes of the content sha256, so two senders of different files with one name never share it; partials untouched for 7 days are deleted). |
| `TransferFailed` | `id, peer, path, error` | `path` is `None` on a receive. |
| `TransferCancelled` | `id, peer, path` | A send cancelled by this side. |
| `ForwardStopped` | `id, error` | Drop it from the UI list. |
| `ChatMessage` | `peer, text` | |
| `ChatDelivered` | `peer` | The member acknowledged the text. |
| `ChatFailed` | `peer, error` | Keep the optimistic copy, mark undelivered, and offer a manual retry (Noscat already tried a fresh connection once). |
| `Clipboard` | `peer, text` | A member shared clipboard `text`. Show it to the user and only write the system clipboard on an explicit action (`noscat up` uses the `copy` command). |
| `Stopped` | `what, error` | A background operation stopped. |
| `MeshJoined` | `name` | This device is in a mesh now (created or joined). |
| `Roster` | `members` | The member list changed; `members` is in `members()` order. |
| `MemberSeen` | `peer, name` | A member's advert arrived. |
| `ServicesChanged` | | A member's services changed, or the name of one that has some (so its URLs), or the roster: read `mesh_services()` again. New in 0.8.0. |
| `MeshChangeUndone` | | A membership change of ours lost a race with another member's; retry it. |
| `MeshLeft` | | Removed, or left. |
| `JoinRequest` | `peer, name, code` | A device that scanned this device's QR (or otherwise knows its npub) asks to be invited: show a prompt with `code`, which the person compares with the code on that device's screen, then `invite(peer)`. Drop the prompt when `peer` is in the roster, or after 15 minutes (another member may have added it). With built-in relays the device has no name before it is added. Only while in a mesh; at most once per request. |
| `AccessRequest` | `id, peer, group` | A member asks for a group set to ask: prompt (allow once, always allow, deny), then `answer_access(id, ..)` within `ACCESS_ASK_TIMEOUT` (60 s). Only after `set_access_prompts(true)`. |
| `AccessResolved` | `id, peer, group, outcome` | An asked request ended (answered here, by the CLI, or timed out): close its prompt. |
| `AccessRefused` | `peer, group, service?` | The rules refused a member something (new in 0.10.0; `service` when a service's rule did): refresh Activity. A member retrying the same thing raises it at most once a second, and once more when that second is up, so the last count is always announced. A new variant, so exhaustive matches need it. |
| `TerminalWaiting` | `peer` | Viewer: `open_terminal` waits while `peer` asks its user. |
| `TerminalOpened` | `id, peer` | Host: a member's session started here. Keep a banner up while any is open, with a way to end it. |
| `TerminalClosed` | `id, peer, secs, error` | Host: a session ended (`error`: the shell could not start). |
| `TerminalOutput` | `session, data` | Viewer: bytes from a `start_terminal` session, in order. |
| `ScreenWaiting` | `peer, input` | Viewer (new in 0.12.0, as the rows below): the member asks its user about viewing, or with `input` about control. |
| `ScreenOpened` / `ScreenClosed` | `id, peer` / `id, peer, secs` | Host: a member sees this screen, until closed. |
| `ScreenInput` | `id, peer, on` | Host: the viewer took control, or lost it. |
| `ScreenInputEnded` | `peer` | Viewer: control ended; viewing may go on. |
| `TerminalExited` | `session, code, error` | Viewer: the session ended: `code` the exit status (`-1` ended by the host), or `None` with `error` when the connection broke. |

Inbound streams are always handled by the client, after its access check.

Delivery contracts:

- Events arrive on a client-owned thread. UIs hop to their main thread
  before touching UI state.
- The channel is unbounded; drain it continuously anyway. `Event` is
  `Clone`, so a UI can fan it out.
- Nothing in the client prints; logging goes through `tracing`.

### Errors

`ClientError`: `Identity(String) | Mesh(String) | Io(io::Error) | Stream(String) | Busy(PathBuf) | Invalid(String) | Timeout(String)`.
`Invalid` (new in 0.8.0): an argument was refused (a bad service name, a
taken port); its message says why, for people. `Timeout` (new in 0.8.0):
a wait ran out, today only `join` whose invitation never came (it was
`Mesh` with "timed out" in the message, which it still says).
Match on the variant, show the display string. `Busy` means another
client holds the state directory.

---

## noscat-ffi (Kotlin via UniFFI, Swift later)

A device directory holds one device (`identity.nsec`, mesh state) and at
most one device runs per directory. The `mesh_*` functions use the app's
running `NoscatClient` for that directory when there is one (pass the
same `mesh_dir`), and otherwise run the device just for the call.

### Functions

| Function | Contract |
|---|---|
| `set_storage_key(key?)` | Seal secret files with this 32-byte key (see `set_storage_key` above). Call first. Throws for a key of the wrong length. |
| `start_debug_log(path, filter)` | Append noscat's logs at `filter` (a RUST_LOG filter, such as `noscat_core=debug`) to the file at `path`, for diagnosing; phones have no stderr. The first call wins. The file is owner-only (0600) where modes exist. Call before the client starts to log its start. |
| `generate_identity()` | New `Identity { npub, secret_hex }`. |
| `identity_from_secret(secret)` | Restore from hex or nsec. |
| `mesh_prepare(dir, owner?, relays?)` | This directory's npub, creating `identity.nsec` if missing. `owner` is unused (kept for call compatibility). |
| `mesh_join(dir, timeout_secs, owner_npub, relays?)` | Wait for an invitation from `owner_npub` (bare npub or `noscat:` URI) and join; the inviter is sent a join request. A URI naming relays starts the device with them as `join_relays`, so nothing reaches public relays. Returns the members. A timeout is the error "no invitation arrived in time". The join request carries the default device name (on Android the device model, since 0.7.1; it was "noscat"). |
| `mesh_members(dir, relays?)` | The members. Presence (`online`, `last_seen_secs`) is only known while a client runs for `dir`. |
| `mesh_sync(dir, wait_secs, relays?)` | The members after catching up: immediate when a client runs for `dir`, else after running the device for `wait_secs`. |
| `mesh_create(dir, name, relays?)` | New mesh with this device as the only member. |
| `mesh_invite(dir, npub, relays?)` | Add a device; it must be in `mesh_join`. Returns `Boolean` (new in 0.7.0): whether a relay accepted its invitation; `false` = added, invitation not delivered yet (see `invite` above; resent while a client runs for `dir`). |
| `mesh_remove(dir, npub, relays?)` | Remove a member. |
| `mesh_leave(dir, timeout_secs, relays?)` | Leave; waits for another member to complete it (see `leave` above for the timeout case). Deleting `dir` afterwards, once no client runs on it, makes the next join a new device. |

### Records

- `ClientConfig { identity_secret?, relays?, mesh_dir?, device_name?, listen_port? }`. With `mesh_dir` and no `identity_secret`, the client uses the
  dir's `identity.nsec`; apps should do that rather than read the file,
  which is sealed under a storage key.
  `listen_port` None = any free port.
- `MeshMember { npub, name?, last_seen_secs?, online, admin, this_device, reachable, connected, control, state, services }` (see `members()`).
  Every device is an admin. `state` is the UniFFI enum `MemberState`
  (`Active`, `Pending`, `NeverJoined`), new in 0.7.0.
- `ForwardInfo { id, target, local, service? }` (`local` as a string, e.g.
  `"127.0.0.1:8080"`; `service` new in 0.10.0).
- `Identity { npub, secret_hex }`.

### Errors

`NoscatError` is the one error every fallible function and method
throws: `Failed(String)`, flat (Kotlin `NoscatException.Failed`, with the
message for people). There are no codes to match; the few cases an app
tells apart are named in the rows above by their message.

### NoscatClient

`NoscatClient(config, listener)`, a mirror of the Rust `Client`. The
`listener` implements the `EventListener` callback interface
(`onEvent(event)`). Releasing the last reference stops the device and
frees its directory, like dropping a Rust `Client`. In Kotlin that means
`close()` (the class is `AutoCloseable`): an object merely dropped keeps
the device running until the garbage collector frees it, and a new client
on the same directory fails with `Busy` until then.

`npub()`, `meshName()`, `pairingUri()` (blocking: what the QR shows, with a private mesh's relays), `deviceName()`, `setDeviceName(name)` (blocking), `members()`, `invite(npub)`, `remove(npub)`,
`networkChanged()`, `forward(target, localPort)`, `listForwards()`,
`cancelForward(id)`, `expose(toHost, toPort)`, `servePort(port, enabled)`,
`sendFile(path, target)` (returns the transfer id), `cancelTransfer(path, target)`,
`receiveFile(outDir)`, `sendChat(target, text)`,
`sendClipboard(target, text)`, `up(outDir, bridgePort?)`.

New in 0.6: `meshStun()` and `setMeshStun(servers)` (blocking), the access calls above (`accessDefaults()`, `accessOf(npub)`, `accessCustom()` (the npubs with rules of their own, where Rust's `access_devices()` also returns the rules), `setAccess(npub?, group, rule?)`, `resetAccess(npub)`, `setAccessPrompts(on)`, `answerAccess(id, answer)`, `accessRequests()`),
`terminalSessions()`, `endTerminal(id)`, and `openTerminal(target, cols,
rows)` (blocking until the member's shell started; `TerminalWaiting`
fires while it asks) returning a `Terminal` object: `id()`,
`write(ByteArray)`, `resize(cols, rows)`, `end()` (`close()` releases the object, which ends it too). `MeshMember` gains
`control` (it offers a terminal), and the access types are UniFFI enums
and records: `AccessGroup`, `AccessRule`, `AccessRules`, `AccessAnswer`,
`AccessOutcome`, `AccessRequest`, `TerminalSessionInfo`.

New in 0.7.0: `invite(npub)` returns `Boolean` (a relay accepted the
invitation; `false` = added, invitation not delivered yet, resent in the
background), and `MeshMember` gains `state: MemberState`.

New in 0.8.0 (services): `MeshMember` gains `services: List<Service>`;
records `Service { name, port, kind }` and `MeshService { npub,
memberName?, thisDevice, online, service, url? }`, enum `ServiceKind {
Web, Tcp }`; `services()`, `addService(service)` and `removeService(name)`
(both blocking: they publish an advert), `meshServices()`, `proxyPort()`,
and `forwardPort(target, localPort, remotePort)` (a member's TCP
service). The proxy runs on 7080 once `up` is called; the FFI config has
no port setting yet.

New in 0.10.0 (access): `isBlocked(npub)`, `blocked()`, `setBlocked(npub,
blocked)` (blocking); `accessRefusals()`, `clearAccessRefusals()`,
`openStreams()` and `disconnect(id)`, with records `AccessRefusal { peer,
group, service?, count, lastSecsAgo }` and `OpenStream { id, peer, group,
service?, secs }`; the event `AccessRefused { peer, group, service? }`; the enum `ServiceAccess { Everyone, Chosen { devices
}, Nobody }`; `addServiceWith(service, access?)`, `serviceAccess(name)` and
`setServiceAccess(name, access)`. A phone offers no services, so the
Android app needs only the block calls for now.

New in 0.10.0 (LAN services): `Service` gains `host?` (a string, "192.168.1.50"; set only on this device's own LAN services, and parsed when adding one), and a member's LAN service arrives with `port` 0; `forwardService(target, localPort, service)` (throws for a `host` that is not an IP address) opens a member's service by name, LAN ones included, and `ForwardInfo` gains `service?`. Apps should forward with `forwardService` rather than `forwardPort`.

New in 0.10.0 (backup hosts): records `SharedService { name, hosts }` and `SharedHost { npub, service }`; `sharedServices()`, `setSharedService(service)`, `removeSharedService(name)`, `sharedUrl(name)` and `sharedHost(name)`, as in the client.

New in 0.11.0: `openPairing()`, `MeshMember.reached`, `JoinRequest.code`, the record `RelayStatus { builtIn, waitingFor, reached, outside, lastResort }` with `relayStatus()`, `setMeshRelays(relays)` (an empty list turns the last resort off in a mesh with built-in relays), and the function `pairingCode(joiner, inviter)`, all as in the client and all blocking. There is no `ownAddress`: a phone is never the reachable device.

Threading contract (the Android app's rules 5 and 6, restated because they
are the ones apps keep violating):

- `EventListener.on_event` fires on a background thread: hop to main
  before touching UI.
- Never call any `NoscatClient` method or `mesh_*` function on the main
  thread: even cheap getters can block behind relay work and ANR.

### Event (UniFFI enum, exhaustive when-match required)

The Rust `Event` set with `path: String` instead of `PathBuf`,
`Listening { npub, port }` instead of a SocketAddr, `TransferFailed`
without `path`, and `Roster { members: List<MeshMember> }`. New in 0.5:
`TransferStarted` (with `path: String?`) and an `id` on every transfer
event, `MeshJoined`, `Roster`, `MemberSeen`, `MeshChangeUndone`, `MeshLeft`,
`JoinRequest { peer, name?, code }` (a device that scanned this one's QR asks
to be invited: show a prompt with `code`, then `invite(peer)`; `code` is new in 0.11.0). New in 0.6: `AccessRequest { id, peer, group }`,
`AccessResolved { id, peer, group, outcome }`, `AccessRefused { peer, group, service? }` (new in 0.10.0), `TerminalWaiting { peer }`,
`TerminalOpened { id, peer }`, `TerminalClosed { id, peer, secs, error? }`,
`TerminalOutput { session, data: ByteArray }` and
`TerminalExited { session, code?, error? }`, as in Rust. New in 0.8.0:
`ServicesChanged`.

---

## Mesh behavior contracts (both surfaces)

- One device per state directory: `mesh-state.json` (group keys and
  membership, written 0600 and atomically), `mesh-history.json` (the
  rollback snapshots of recent commits, written with each commit; state
  from 0.7 moves its history there on first open) and `relay-sync.json`
  (where the relay subscription resumes). Since 0.11.0 also `relay/` (the
  events this device keeps for its mesh), `addresses.json` (where members were
  last reachable), `nearby.json` (where they were last on this network) and
  `posted.json` (what the last resort has). A `relay/` that cannot be read is
  moved to `relay-unreadable/` and starts empty: the others have what was in it. The identity lives wherever
  `IdentitySource` says; the CLI and apps keep `identity.nsec` next to
  the state.
- A mesh is a Marmot group (MLS). Noscat meshes interoperate with
  White Noise and other MDK clients: a White Noise account can be invited
  into a mesh on outside relays (not one with built-in relays, which it
  cannot reach) and a Noscat device into a White Noise group. Only Noscat
  devices use the data plane.
- Every member is an admin. Two members changing membership within
  seconds of each other converge on one result; the loser sees
  `MeshChangeUndone` (ADR 0007).
- `join` accepts only an invitation from the named inviter, or another member its code names.
- After joining, a device drops its key package's private keys and asks
  the relays to delete the published package (NIP-09); members refuse a
  key package an earlier Add consumed. Invitations are resent until the
  new member is seen (see `invite`).
- Adverts (name, presence) travel inside the group, so relays see neither.

## Versioning

- Crates ship in lockstep; the workspace version is the release version.
- Breaking changes to any `pub` item listed here are allowed between
  releases but MUST land in the same commit as this file's update, and
  the app repos get an adoption note on their tracking issue.
- `cargo semver-checks` runs in the release workflow as a mechanical
  backstop for signature changes.
