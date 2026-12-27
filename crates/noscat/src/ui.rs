//! Terminal output: event narration (`# ` lines on stderr), the pairing
//! QR, the member table and the chat prompt of `noscat up`.

use noscat_client::{Client, Event, Member, OwnAddress, RelayStatus};

use crate::clipboard;
use crate::control::{Row, RowState};

/// The pairing QR (`noscat:<npub>`, or a full pairing URI as given) for
/// terminals, colors inverted so it scans on the usual dark background.
pub fn render_pairing_qr(target: &str) -> Option<String> {
    let uri = if target.starts_with("noscat:") {
        target.to_string()
    } else {
        format!("noscat:{target}")
    };
    let code = qrcode::QrCode::new(uri).ok()?;
    Some(
        code.render::<qrcode::render::unicode::Dense1x2>()
            .dark_color(qrcode::render::unicode::Dense1x2::Light)
            .light_color(qrcode::render::unicode::Dense1x2::Dark)
            .quiet_zone(true)
            .build(),
    )
}

pub fn short(npub: &str) -> String {
    if npub.len() > 16 {
        format!("{}…", &npub[..16])
    } else {
        npub.to_string()
    }
}

/// A member's display label: its name, else its short npub.
pub fn label(members: &[Member], npub: &str) -> String {
    members
        .iter()
        .find(|m| m.npub == npub)
        .and_then(|m| m.name.clone())
        .unwrap_or_else(|| short(npub))
}

pub fn age(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{} min", s / 60),
        s if s < 86_400 => format!("{} h", s / 3600),
        s => format!("{} d", s / 86_400),
    }
}

/// What `noscat mesh relays` says.
pub fn relay_lines(s: &RelayStatus, private: bool, members: &[Member]) -> Vec<String> {
    let mut out = Vec::new();
    if s.built_in {
        out.push("relays: built in (every device of this mesh is one)".to_string());
        if s.outside.is_empty() {
            return out;
        }
        out.push(if s.last_resort {
            "in use now, because no member answers:".into()
        } else {
            "asked only when no member answers (`noscat mesh relays remove <url>` stops that):"
                .into()
        });
    } else {
        out.push(format!(
            "mesh relays ({}):",
            if private {
                "private: devices use only these relays and log in to them"
            } else {
                "shared: devices also use their own relays"
            }
        ));
    }
    out.extend(s.outside.iter().map(|r| format!("  {r}")));
    if s.built_in {
        return out;
    }
    if !s.waiting_for.is_empty() {
        let name = |npub: &String| {
            members
                .iter()
                .find(|m| m.npub == *npub)
                .and_then(|m| m.name.clone())
                .unwrap_or_else(|| npub.clone())
        };
        let names: Vec<String> = s.waiting_for.iter().map(name).collect();
        out.push(format!("the mesh stops needing these once every device runs Noscat 0.11 or newer; waiting for {}", names.join(", ")));
    } else if !s.reached && members.len() > 1 {
        out.push("the mesh stops needing these once a device that can be reached from the internet is confirmed from another network".into());
    }
    out
}

/// What to do about a mesh with no device, or only one, that the internet
/// reaches. Nothing when there is nothing to do.
pub fn reachable_lines(members: &[Member], here: &OwnAddress) -> Vec<String> {
    let reachable: Vec<&Member> = members.iter().filter(|m| m.reachable).collect();
    if reachable.iter().filter(|m| m.reached).count() > 1 || members.len() < 2 {
        return Vec::new();
    }
    let mut out = vec![match reachable.len() {
        0 => "no device of this mesh can be reached from the internet: devices on different networks may not find each other".to_string(),
        n if n > 1 => return vec!["not every device set up to be reached from the internet is confirmed yet: that takes a device on another network".to_string()],
        _ => "only one device can be reached from the internet: a second one keeps the others connected while it is off".to_string(),
    }];
    if reachable.iter().any(|m| m.this_device) {
        return out;
    }
    out.push(match (here.direct, here.local) {
        (true, _) => "this computer is directly on the internet: start it with `noscat up --reachable`".into(),
        (false, Some(local)) => format!(
            "to make it this computer: forward UDP port {} on your router to {local}, then start it with `noscat up --reachable`",
            noscat_client::DEFAULT_LISTEN_PORT
        ),
        (false, None) => "to make it this computer: start it with `noscat up --reachable`".into(),
    });
    out
}

/// What an invite reports: added, and whether a relay took the invitation.
pub fn invited_line(target: &str, welcome_accepted: bool) -> String {
    if welcome_accepted {
        format!("invited {target}")
    } else {
        format!(
            "added {target}, but its invitation is not delivered yet (no relay accepted it); \
             it is resent while this device runs, and `noscat mesh members` shows it joining until it arrives"
        )
    }
}

pub fn print_members(mesh: Option<&str>, rows: &[Row]) {
    match mesh {
        Some(name) => println!("mesh {name:?}, {} member(s)", rows.len()),
        None => {
            println!(
                "not in a mesh (create one with `noscat mesh create <name>` or join with `noscat mesh join '<code>'`)"
            );
            return;
        }
    }
    for r in rows {
        let presence = if r.this_device {
            "this device".to_string()
        } else if r.state == RowState::Pending {
            "joining (invited, not seen yet)".to_string()
        } else if r.state == RowState::NeverJoined {
            "never joined (join again from that device)".to_string()
        } else {
            match (r.online, r.last_seen_secs) {
                (true, Some(s)) => format!("online, seen {} ago", age(s)),
                (false, Some(s)) => format!("offline, seen {} ago", age(s)),
                (_, None) => "not seen yet".to_string(),
            }
        };
        let reach = match (r.reachable, r.reached) {
            (true, true) => ", reachable",
            (true, false) => ", reachable (not confirmed yet)",
            _ => "",
        };
        // Only a running `up` keeps connections, so only say "connected"
        // when it is; its absence claims nothing.
        let conn = if r.connected { ", connected" } else { "" };
        println!(
            "{}  {:<20} {presence}{conn}{reach}",
            r.npub,
            r.name.as_deref().unwrap_or("-")
        );
    }
    if let Some(note) = no_reachable_note(
        rows.iter()
            .map(|r| (r.reachable, r.this_device || r.last_seen_secs.is_some())),
    ) {
        println!("{note}");
    }
}

/// The warning for a mesh with no member reachable from the internet, once
/// another member has been heard from (before that it is unknown).
/// `members` yields (reachable, heard from) per member, this device
/// included as heard from.
pub fn no_reachable_note(members: impl Iterator<Item = (bool, bool)>) -> Option<&'static str> {
    let (mut any_reachable, mut heard) = (false, 0);
    for (reachable, seen) in members {
        any_reachable |= reachable;
        heard += usize::from(seen);
    }
    (!any_reachable && heard > 1).then_some(
        "note: no member is reachable from the internet, so members on different networks \
         cannot meet. Run one (a home server or VPS) with `noscat up --reachable`.",
    )
}

/// Narrate one event. `members` labels peers by name.
pub fn print_event(ev: &Event, members: &[Member]) {
    match ev {
        Event::Listening { npub, addr } => {
            eprintln!("# 🐈 up as {npub} on udp/{addr} (Ctrl-C to quit)");
        }
        Event::TunnelUp { peer } => eprintln!("# 🔗 connected to {}", label(members, peer)),
        Event::TunnelClosed { peer, error } => match error {
            Some(e) => eprintln!("# ⚠️  connection to {} failed: {e}", label(members, peer)),
            None => eprintln!("# 🔁 connection to {} closed", label(members, peer)),
        },
        Event::TransferDone { peer, path, .. } => {
            eprintln!(
                "# ✅ {} <-> {}",
                label(members, peer),
                printable(&path.display().to_string())
            );
        }
        Event::TransferPartial { path, .. } => eprintln!(
            "# ⚠️  transfer ended incomplete: partial kept at {} (a resend of the same file resumes)",
            printable(&path.display().to_string())
        ),
        Event::TransferFailed { error, .. } => eprintln!("# ⚠️  transfer failed: {error}"),
        Event::TransferCancelled { path, .. } => {
            eprintln!(
                "# ✋ transfer cancelled: {}",
                printable(&path.display().to_string())
            );
        }
        Event::ForwardStopped { id, error: Some(e) } => eprintln!("# ⚠️  forward {id} failed: {e}"),
        Event::ForwardStopped { id, error: None } => eprintln!("# ✋ forward {id} stopped"),
        Event::ChatMessage { peer, text } => {
            let who = label(members, peer);
            println!("# 💬 {who}: {}", printable(text));
        }
        Event::Clipboard { peer, text } => {
            let who = label(members, peer);
            eprintln!(
                "# 📋 clipboard from {who} ({} bytes); type `copy` to put it on your clipboard:",
                text.len()
            );
            println!("{}", printable(text));
        }
        Event::ChatFailed { peer, error } => {
            eprintln!("# ⚠️  message to {} not delivered: {error}", short(peer));
        }
        Event::ChatDelivered { peer } => eprintln!("# ✓ delivered to {}", label(members, peer)),
        Event::Stopped { what, error } => match error {
            Some(e) => eprintln!("# ⚠️  {what} stopped: {e}"),
            None => eprintln!("# {what} stopped"),
        },
        Event::MeshJoined { name } => eprintln!("# ✅ in mesh {name:?}"),
        Event::Roster { members } => eprintln!("# 👥 mesh now has {} member(s)", members.len()),
        Event::MeshChangeUndone => {
            eprintln!(
                "# ⚠️  another member changed the mesh at the same moment and won; retry your change"
            );
        }
        Event::MeshLeft => eprintln!("# 👋 this device is no longer in a mesh"),
        // The CLI answers no prompts (a headless host), so these arrive
        // only from an embedding app; narrate them anyway.
        Event::AccessRequest { peer, group, .. } => {
            eprintln!(
                "# 🔐 {} asks for {}; `noscat allow` or `noscat deny` answers",
                label(members, peer),
                group.name()
            );
        }
        Event::AccessResolved {
            peer,
            group,
            outcome,
            ..
        } => {
            eprintln!(
                "# 🔐 {} {}: {outcome:?}",
                label(members, peer),
                group.name()
            );
        }
        Event::AccessRefused {
            peer,
            group,
            service,
        } => {
            let what = service.as_deref().unwrap_or(group.name());
            eprintln!(
                "# 🔐 refused {} {what} (`noscat access` shows the rules)",
                label(members, peer)
            );
        }
        // Nothing to print: progress shows elsewhere, and viewer output
        // belongs to the app that opened the session.
        Event::TransferStarted { .. }
        | Event::TransferProgress { .. }
        | Event::ServicesChanged
        | Event::MemberSeen { .. }
        | Event::TerminalOutput { .. }
        | Event::TerminalExited { .. }
        // The CLI does not share or show screens yet.
        | Event::ScreenWaiting { .. }
        | Event::ScreenOpened { .. }
        | Event::ScreenInput { .. }
        | Event::ScreenClosed { .. }
        | Event::ScreenInputEnded { .. } => {}
        Event::TerminalWaiting { peer } => {
            eprintln!("# ⏳ waiting for {} to approve", label(members, peer));
        }
        Event::TerminalOpened { id, peer } => {
            eprintln!(
                "# 🖥️  {} opened a terminal here (session {id}; `noscat sessions` lists, `noscat sessions end {id}` ends it)",
                label(members, peer)
            );
        }
        Event::TerminalClosed {
            id,
            peer,
            secs,
            error,
        } => match error {
            Some(e) => eprintln!(
                "# ⚠️  terminal for {} could not start: {e}",
                label(members, peer)
            ),
            None => eprintln!(
                "# 🖥️  {}'s terminal session {id} ended after {secs} s",
                label(members, peer)
            ),
        },
        Event::JoinRequest { peer, name, code } => {
            let who = name.as_deref().unwrap_or("a device");
            eprintln!(
                "# 🙋 {who} ({peer}) asks to join with code {code}; if its screen shows the same code, type `invite {peer}` to add it \
                 (or, from another terminal, `noscat mesh requests`)"
            );
        }
    }
}

/// Pick a member by name or npub prefix.
pub fn resolve(members: &[Member], q: &str) -> Result<String, String> {
    let q = q.trim();
    if let Ok(pk) = noscat_client::parse_pairing_target(q) {
        return Ok(noscat_core::npub(&pk));
    }
    let hits: Vec<&Member> = members
        .iter()
        .filter(|m| !m.this_device)
        .filter(|m| {
            m.npub.starts_with(q) || m.name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(q))
        })
        .collect();
    match hits.as_slice() {
        [one] => Ok(one.npub.clone()),
        [] => Err(format!("no member matches {q:?}")),
        _ => Err(format!(
            "{q:?} matches {} members; be more specific",
            hits.len()
        )),
    }
}

fn list(members: &[Member]) {
    for m in members.iter().filter(|m| !m.this_device) {
        let state = if m.online { "online" } else { "offline" };
        eprintln!(
            "#    {} {} ({state})",
            m.name.as_deref().unwrap_or("-"),
            short(&m.npub)
        );
    }
}

/// The last clipboard text a member shared, and who sent it.
pub type LastClipboard = std::sync::Arc<std::sync::Mutex<Option<(String, String)>>>;

/// Chat from the `up` terminal: `to` lists members, `to <name|prefix>`
/// picks one, other lines go to them; `clip` shares the clipboard;
/// `copy` puts the last received clipboard text on the system clipboard;
/// `name <new name>` renames this device and saves it to `name_file`,
/// like `noscat name`.
pub fn spawn_chat_repl(client: Client, name_file: std::path::PathBuf, last_clip: LastClipboard) {
    std::thread::spawn(move || {
        let mut target: Option<String> = None;
        eprintln!(
            "# 💬 chat: 'to' lists members, 'to <name>' picks one, then type; 'clip' shares your clipboard; 'copy' copies the last text a member shared; 'invite <npub>' adds a device; 'name <new>' renames this device"
        );
        for line in std::io::stdin().lines().map_while(Result::ok) {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let members = client.members();
            if line == "to" {
                list(&members);
                continue;
            }
            if let Some(name) = line.strip_prefix("name ") {
                let name = name.trim();
                if let Err(e) = noscat_core::fsutil::write_private_atomic(
                    &name_file,
                    format!("{name}\n").as_bytes(),
                ) {
                    eprintln!("# ⚠️  could not save the name ({e}); it lasts for this run");
                }
                client.set_device_name(name);
                eprintln!("# ✅ members now see this device as {name:?}");
                continue;
            }
            if let Some(who) = line.strip_prefix("invite ") {
                match client.invite(who.trim()) {
                    Ok(i) if i.welcome_accepted => eprintln!("# ✅ invited {}", who.trim()),
                    Ok(_) => eprintln!("# ⚠️  {}", invited_line(who.trim(), false)),
                    Err(e) => eprintln!("# ⚠️  invite failed: {e}"),
                }
                continue;
            }
            if let Some(q) = line.strip_prefix("to ") {
                match resolve(&members, q) {
                    Ok(npub) => {
                        eprintln!("# 💬 talking to {}", label(&members, &npub));
                        target = Some(npub);
                    }
                    Err(e) => {
                        eprintln!("# ⚠️  {e}");
                        list(&members);
                    }
                }
                continue;
            }
            if line == "copy" {
                let Some((who, text)) = last_clip.lock().ok().and_then(|last| last.clone()) else {
                    eprintln!("# 📋 no clipboard text has been received yet");
                    continue;
                };
                match clipboard::set_system_clipboard(&text) {
                    Ok(()) => {
                        eprintln!("# 📋 copied {who}'s {} bytes to your clipboard", text.len());
                    }
                    Err(e) => eprintln!("# ⚠️  could not set the clipboard ({e})"),
                }
                continue;
            }
            let Some(npub) = &target else {
                eprintln!("# 💬 pick someone first: 'to' lists members");
                continue;
            };
            if line == "clip" {
                match clipboard::get_system_clipboard() {
                    Ok(text) if !text.is_empty() => client.send_clipboard(npub, &text),
                    Ok(_) => eprintln!("# 📋 the clipboard is empty"),
                    Err(e) => eprintln!("# ⚠️  could not read the clipboard ({e})"),
                }
            } else {
                client.send_chat(npub, line);
            }
        }
    });
}

/// Text a member sent, safe to print: control characters (terminal
/// escapes that could set the clipboard, the title, or fake a status
/// line) shown as `\u{..}`; newlines and tabs kept.
fn printable(text: &str) -> String {
    // Bidi overrides would reorder what follows them on the line.
    let bidi = |c: char| matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    text.chars()
        .flat_map(|c| {
            if (c.is_control() && c != '\n' && c != '\t') || bidi(c) {
                c.escape_unicode().collect::<Vec<_>>()
            } else if c == '\n' {
                // A member's text never starts a line of its own: an
                // indented line cannot pass for one of our `# ` lines.
                vec!['\n', ' ', ' ']
            } else {
                vec![c]
            }
        })
        .collect()
}

#[cfg(test)]
mod printable_tests {
    #[test]
    fn escapes_cannot_reach_the_terminal() {
        assert_eq!(super::printable("hi\n\tthere"), "hi\n  \tthere");
        // A faked status line stays inside the message.
        assert_eq!(
            super::printable("ok\n# ✅ laptop <-> /etc/x"),
            "ok\n  # ✅ laptop <-> /etc/x"
        );
        assert_eq!(super::printable("a\u{202e}b"), "a\\u{202e}b");
        assert_eq!(
            super::printable("a\u{1b}]52;c;Zm9v\u{7}b"),
            "a\\u{1b}]52;c;Zm9v\\u{7}b"
        );
    }
}

#[cfg(test)]
mod relay_tests {
    use noscat_client::{Member, MemberState, OwnAddress, RelayStatus};

    fn member(name: &str, this_device: bool, reachable: bool, reached: bool) -> Member {
        Member {
            npub: format!("npub1{name}"),
            name: Some(name.into()),
            admin: true,
            this_device,
            online: true,
            last_seen_secs: Some(1),
            reachable,
            reached,
            control: false,
            screen: noscat_client::screen::ScreenOffer::None,
            connected: true,
            state: MemberState::Active,
            services: Vec::new(),
        }
    }

    #[test]
    fn advice_on_reachable_devices() {
        let home = OwnAddress {
            public: None,
            direct: false,
            local: Some("192.168.1.5".parse().unwrap()),
        };
        let says = |m: &[Member]| super::reachable_lines(m, &home);
        let (me, phone) = (
            member("me", true, false, false),
            member("phone", false, false, false),
        );
        let server = |name: &str, reached| member(name, false, true, reached);
        assert!(says(std::slice::from_ref(&me)).is_empty(), "nobody to find");

        let none = says(&[me.clone(), phone]);
        assert!(none[0].starts_with("no device"), "{none:?}");
        assert!(
            none[1].contains("41641 on your router to 192.168.1.5"),
            "{none:?}"
        );
        assert!(says(&[me.clone(), server("a", true)])[0].starts_with("only one"));
        assert_eq!(
            says(&[member("me", true, true, true), server("a", false)]).len(),
            1
        );
        let unsure = says(&[me.clone(), server("a", false), server("b", false)]);
        assert!(
            unsure.len() == 1 && unsure[0].contains("confirmed yet"),
            "{unsure:?}"
        );
        assert!(says(&[me, server("a", true), server("b", true)]).is_empty());
    }

    #[test]
    fn what_the_relays_command_says() {
        let members = [
            member("me", true, false, false),
            member("old", false, false, false),
        ];
        let mut s = RelayStatus {
            outside: vec!["wss://r".into()],
            waiting_for: vec!["npub1old".into()],
            ..Default::default()
        };
        assert!(
            super::relay_lines(&s, true, &members)
                .last()
                .unwrap()
                .ends_with("waiting for old")
        );
        s.waiting_for.clear();
        assert!(
            super::relay_lines(&s, true, &members)
                .last()
                .unwrap()
                .contains("confirmed from another network")
        );
        s.built_in = true;
        assert_eq!(
            super::relay_lines(&s, true, &members).len(),
            3,
            "the last resort is listed"
        );
        s.outside.clear();
        assert_eq!(
            super::relay_lines(&s, true, &members),
            ["relays: built in (every device of this mesh is one)"]
        );
    }
}
