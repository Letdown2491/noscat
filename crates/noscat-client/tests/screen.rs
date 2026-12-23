//! Sharing a screen between two clients in one process, with a host that
//! sends made-up pictures: sessions, permissions and input. No capture and
//! no codec.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use noscat_client::screen::{
    Button, Codec, EndReason, InputEvent, Limits, ScreenFrame, ScreenHost, ScreenHostEvent,
    ScreenOffer, ScreenRequest, ScreenStream, ScreenView,
};
use noscat_client::{
    AccessAnswer, AccessGroup, AccessRule, Client, ClientConfig, Event, IdentitySource,
};

#[path = "../../noscat-core/tests/common/mod.rs"]
mod common;

const T: Duration = Duration::from_secs(60);

fn watchdog(name: &'static str) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(240));
        eprintln!("\n{name} still running after 240 s: giving up");
        std::process::exit(101);
    });
}

fn wait<R>(rx: &Receiver<Event>, what: &str, mut f: impl FnMut(&Event) -> Option<R>) -> R {
    let end = Instant::now() + T;
    loop {
        let ev = rx
            .recv_timeout(end.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
        if let Some(r) = f(&ev) {
            return r;
        }
    }
}

fn ask(rx: &Receiver<Event>, group: AccessGroup) -> u64 {
    wait(rx, "access request", |e| match e {
        Event::AccessRequest { id, group: g, .. } if *g == group => Some(*id),
        _ => None,
    })
}

/// Hands the test each request.
struct Host(Mutex<Sender<ScreenRequest>>);

impl ScreenHost for Host {
    fn takes_input(&self) -> bool {
        true
    }
    fn view(&self, request: ScreenRequest) {
        let _ = self.0.lock().unwrap().send(request);
    }
}

struct Pair {
    viewer: Client,
    host: Client,
    viewer_events: Receiver<Event>,
    host_events: Receiver<Event>,
    requests: Receiver<ScreenRequest>,
    dirs: [PathBuf; 2],
    _relay: (tokio::runtime::Runtime, nostr_relay_builder::MockRelay),
}

impl Drop for Pair {
    fn drop(&mut self) {
        self.viewer.stop();
        self.host.stop();
        for d in &self.dirs {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

fn pair() -> Pair {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let relay = rt.block_on(common::mock_relay());
    let url = rt.block_on(relay.url()).to_string();
    let ids = [(); 2].map(|()| noscat_core::Identity::generate());
    let ports: [SocketAddr; 2] = [(); 2].map(|()| {
        let s = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        s.local_addr().unwrap()
    });
    let dirs = ["viewer", "host"]
        .map(|n| std::env::temp_dir().join(format!("noscat-screen-{n}-{}", &ids[0].npub()[5..20])));
    let start = |i: usize| {
        Client::start(ClientConfig {
            identity: IdentitySource::Secret(ids[i].secret_hex()),
            relays: Some(vec![url.clone()]),
            listen: Some(ports[i]),
            mesh_dir: Some(dirs[i].clone()),
            lan_discovery: false,
            static_peers: vec![(ids[0].npub(), ports[0]), (ids[1].npub(), ports[1])],
            stun_servers: Some(vec!["stun:127.0.0.1:9".into()]),
            proxy_port: Some(0),
            ..ClientConfig::default()
        })
        .unwrap()
    };
    let (mut viewer, mut host) = (start(0), start(1));
    let (viewer_events, host_events) = (viewer.events().unwrap(), host.events().unwrap());
    viewer.create_mesh_on_relays("home").unwrap();
    let joiner = {
        let (host, inviter) = (host.clone(), viewer.npub().to_string());
        std::thread::spawn(move || host.join(&inviter, T))
    };
    let end = Instant::now() + T;
    while !viewer.join_requests().iter().any(|r| r.npub == host.npub()) {
        assert!(Instant::now() < end, "no join request");
        std::thread::sleep(Duration::from_millis(100));
    }
    viewer.invite(host.npub()).unwrap();
    joiner.join().unwrap().unwrap();
    let (tx, requests) = channel();
    host.share_screen(Some(Arc::new(Host(Mutex::new(tx)))));
    Pair {
        viewer,
        host,
        viewer_events,
        host_events,
        requests,
        dirs,
        _relay: (rt, relay),
    }
}

impl Pair {
    fn open(&self) -> std::thread::JoinHandle<Result<ScreenView, String>> {
        let (viewer, host) = (self.viewer.clone(), self.host.npub().to_string());
        std::thread::spawn(move || {
            viewer
                .open_screen(&host, Limits::default())
                .map_err(|e| e.to_string())
        })
    }

    fn refused(&self) -> String {
        self.open().join().unwrap().err().expect("it opened")
    }

    fn rule(&self, group: AccessGroup, rule: AccessRule) {
        self.host
            .set_access(Some(self.viewer.npub()), group, Some(rule))
            .unwrap();
    }

    fn started(&self) -> (ScreenView, ScreenStream) {
        let opener = self.open();
        let request = self.requests.recv_timeout(T).expect("a request");
        assert_eq!(request.peer, self.viewer.npub());
        assert_eq!(request.codecs, [Codec::Vp8]);
        let stream = request.start(Codec::Vp8);
        (opener.join().unwrap().unwrap(), stream)
    }

    fn offered(&self) -> ScreenOffer {
        let members = self.host.members();
        members.iter().find(|m| m.this_device).unwrap().screen
    }
}

fn next_event(rx: &Receiver<ScreenHostEvent>) -> ScreenHostEvent {
    rx.recv_timeout(T).expect("an event for the host")
}

#[test]
fn a_screen_is_asked_about_seen_and_controlled() {
    watchdog("a_screen_is_asked_about_seen_and_controlled");
    let p = pair();

    // Being allowed a terminal opens no screen. With nobody to ask there is
    // nothing to offer, and it is refused.
    p.rule(AccessGroup::Control, AccessRule::Allow);
    assert_eq!(p.offered(), ScreenOffer::None);
    let err = p.refused();
    assert!(err.contains("not permitted"), "{err}");

    p.host.set_access_prompts(true);
    assert_eq!(p.offered(), ScreenOffer::Control);
    let host = p.host.npub().to_string();
    wait(&p.viewer_events, "the offer in the advert", |e| match e {
        Event::Roster { members } => members
            .iter()
            .any(|m| m.npub == host && m.screen == ScreenOffer::Control)
            .then_some(()),
        _ => {
            let m = p.viewer.members();
            m.iter()
                .any(|m| m.npub == host && m.screen == ScreenOffer::Control)
                .then_some(())
        }
    });

    let opener = p.open();
    let id = ask(&p.host_events, AccessGroup::Screen);
    wait(&p.viewer_events, "waiting", |e| {
        matches!(e, Event::ScreenWaiting { input: false, .. }).then_some(())
    });
    assert_eq!(p.host.screen_session(), None, "nobody sees it yet");
    p.host.answer_access(id, AccessAnswer::Once).unwrap();
    let mut stream = p.requests.recv_timeout(T).unwrap().start(Codec::Vp8);
    let view = opener.join().unwrap().unwrap();
    let events = stream.events().unwrap();
    let session = wait(&p.host_events, "opened", |e| match e {
        Event::ScreenOpened { id, .. } => Some(*id),
        _ => None,
    });
    let s = p.host.screen_session().unwrap();
    assert_eq!(
        (s.id, s.peer.as_str(), s.input),
        (session, p.viewer.npub(), false)
    );

    // One viewer at a time, and nobody is asked about the second.
    let err = p.refused();
    assert!(err.contains("another device"), "{err}");

    // Pictures arrive whole and in order. The host is told to hold back
    // while the viewer says nothing, and to go on once it does.
    stream.format(1920, 1200);
    let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    assert!(stream.ready());
    assert!(stream.send(true, Instant::now(), big.clone()));
    assert!(stream.send(false, Instant::now(), vec![7; 10]));
    assert_eq!(
        view.next(),
        Some(ScreenFrame::Format {
            width: 1920,
            height: 1200
        })
    );
    for (number, data) in [(1, big), (2, vec![7; 10])] {
        let Some(ScreenFrame::Picture(got)) = view.next() else {
            panic!("no picture {number}");
        };
        assert_eq!((got.number, got.keyframe), (number, number == 1));
        assert!(got.data == data, "picture {number} arrived whole");
    }
    let end = Instant::now() + T;
    while stream.ready() {
        assert!(Instant::now() < end, "never held back");
        std::thread::sleep(Duration::from_millis(20));
    }
    view.shown(2);
    while !stream.ready() {
        assert!(Instant::now() < end, "never went on");
        std::thread::sleep(Duration::from_millis(5));
    }
    view.want_keyframe();
    assert_eq!(next_event(&events), ScreenHostEvent::KeyframeWanted);
    let paused = Limits {
        max_fps: 0,
        ..Limits::default()
    };
    view.set_limits(paused);
    assert_eq!(next_event(&events), ScreenHostEvent::Limits(paused));

    // Control is asked about apart from viewing. A no leaves the view.
    let view = Arc::new(view);
    let control = |answer| {
        let view = view.clone();
        let opener = std::thread::spawn(move || view.open_input().map_err(|e| e.to_string()));
        let id = ask(&p.host_events, AccessGroup::ScreenControl);
        p.host.answer_access(id, answer).unwrap();
        opener.join().unwrap()
    };
    let err = control(AccessAnswer::Deny)
        .err()
        .expect("control was let in");
    assert!(err.contains("not permitted"), "{err}");
    assert!(p.host.screen_session().is_some_and(|s| !s.input));

    // What control holds is let go when it ends.
    let input = control(AccessAnswer::Once).unwrap();
    let sent = [
        InputEvent::MoveTo { x: 100, y: 65535 },
        InputEvent::Text("hé".into()),
        InputEvent::Key {
            usage: 0xe1,
            down: true,
        },
        InputEvent::Button {
            button: Button::Left,
            down: true,
        },
    ];
    for ev in sent {
        assert!(input.send(ev.clone()));
        assert_eq!(next_event(&events), ScreenHostEvent::Input(ev));
    }
    assert!(p.host.screen_session().unwrap().input);
    assert!(p.host.end_screen_input(session));
    for ev in [
        InputEvent::Button {
            button: Button::Left,
            down: false,
        },
        InputEvent::Key {
            usage: 0xe1,
            down: false,
        },
    ] {
        assert_eq!(next_event(&events), ScreenHostEvent::Input(ev));
    }
    wait(&p.viewer_events, "control ended", |e| {
        matches!(e, Event::ScreenInputEnded { .. }).then_some(())
    });
    assert!(p.host.screen_session().is_some_and(|s| !s.input));

    // The host stops it; the viewer hears why.
    assert!(p.host.end_screen(session));
    assert_eq!(next_event(&events), ScreenHostEvent::Ended);
    assert_eq!(view.next(), Some(ScreenFrame::End(EndReason::Stopped)));
    assert_eq!(view.next(), None);
    assert!(!stream.send(false, Instant::now(), vec![1]));
    wait(&p.host_events, "closed", |e| {
        matches!(e, Event::ScreenClosed { id, .. } if *id == session).then_some(())
    });
    assert_eq!(p.host.screen_session(), None);
}

#[test]
fn rules_and_hanging_up_end_a_screen_session() {
    watchdog("rules_and_hanging_up_end_a_screen_session");
    let p = pair();
    p.rule(AccessGroup::Screen, AccessRule::Allow);
    assert_eq!(p.offered(), ScreenOffer::View, "nobody could get control");
    p.rule(AccessGroup::ScreenControl, AccessRule::Allow);
    assert_eq!(p.offered(), ScreenOffer::Control);

    // The viewer hangs up while holding a key.
    let (view, mut stream) = p.started();
    let events = stream.events().unwrap();
    let key = |down| InputEvent::Key { usage: 4, down };
    let input = view.open_input().unwrap();
    assert!(input.send(key(true)));
    assert_eq!(next_event(&events), ScreenHostEvent::Input(key(true)));
    drop(view);
    assert_eq!(next_event(&events), ScreenHostEvent::Input(key(false)));
    assert_eq!(next_event(&events), ScreenHostEvent::Ended);
    let end = Instant::now() + T;
    while p.host.screen_session().is_some() {
        assert!(Instant::now() < end, "the place was not freed");
        std::thread::sleep(Duration::from_millis(20));
    }

    // Losing control by a rule keeps the view; losing the view ends it.
    let (view, stream) = p.started();
    let input = view.open_input().unwrap();
    p.rule(AccessGroup::ScreenControl, AccessRule::Deny);
    while input.send(InputEvent::StillHere) {
        assert!(Instant::now() < end, "control went on");
        std::thread::sleep(Duration::from_millis(20));
    }
    let err = view.open_input().err().expect("control was let in");
    assert!(err.to_string().contains("not permitted"), "{err}");
    assert!(!stream.is_over());
    p.host.set_blocked(p.viewer.npub(), true).unwrap();
    assert_eq!(view.next(), Some(ScreenFrame::End(EndReason::NotPermitted)));
    assert!(p.refused().contains("not permitted"));
    p.host.set_blocked(p.viewer.npub(), false).unwrap();
    drop(stream);

    // A capture that fails, before it starts and after.
    while p.host.screen_session().is_some() {
        std::thread::sleep(Duration::from_millis(20));
    }
    let opener = p.open();
    drop(p.requests.recv_timeout(T).unwrap());
    let err = opener.join().unwrap().err().expect("it opened");
    assert!(err.contains("does not offer"), "{err}");
    let (view, stream) = p.started();
    drop(stream);
    assert_eq!(view.next(), Some(ScreenFrame::End(EndReason::CaptureEnded)));

    // Sharing turned off ends it, and is not offered any more.
    while p.host.screen_session().is_some() {
        std::thread::sleep(Duration::from_millis(20));
    }
    let (view, _stream) = p.started();
    p.host.share_screen(None);
    assert_eq!(view.next(), Some(ScreenFrame::End(EndReason::Stopped)));
    assert_eq!(p.offered(), ScreenOffer::None);
    assert!(p.refused().contains("does not offer"));
}

#[test]
fn files_give_way_to_a_screen_session() {
    watchdog("files_give_way_to_a_screen_session");
    let p = pair();
    p.rule(AccessGroup::Screen, AccessRule::Allow);
    for (c, d) in [&p.viewer, &p.host].into_iter().zip(&p.dirs) {
        c.up(d.join("inbox"), None).unwrap();
    }
    let sent = std::cell::Cell::new(0u8);
    let send = |from: &Client, events: &Receiver<Event>, to: &Client| {
        sent.set(sent.get() + 1);
        let path = p.dirs[0].join(format!("file-{}", sent.get()));
        std::fs::write(&path, vec![sent.get(); 1_000_000]).unwrap();
        let began = Instant::now();
        let id = from.send_file(path, to.npub());
        wait(events, "the file", |e| match e {
            Event::TransferDone { id: i, .. } if *i == id => Some(()),
            Event::TransferFailed { id: i, error, .. } if *i == id => panic!("{error}"),
            _ => None,
        });
        began.elapsed()
    };

    // Whoever sends: it starts at 4 Mbit/s and gains 8 each second.
    let (view, stream) = p.started();
    let paced = [
        send(&p.viewer, &p.viewer_events, &p.host),
        send(&p.host, &p.host_events, &p.viewer),
    ];
    for t in paced {
        assert!(t > Duration::from_millis(500), "it took only {t:?}");
    }
    drop((view, stream));
    let end = Instant::now() + T;
    while p.host.screen_session().is_some() {
        assert!(Instant::now() < end, "the session went on");
        std::thread::sleep(Duration::from_millis(20));
    }
    let free = send(&p.host, &p.host_events, &p.viewer);
    assert!(free < paced[1], "{free:?} after the session");
}
