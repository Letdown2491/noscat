//! Every device runs the mesh's relay itself: no relay is started here.

#[path = "../../noscat-core/tests/common/mod.rs"]
mod common;
use common::mock_relay;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use noscat_client::{Client, ClientConfig, Event, IdentitySource, Service, ServiceKind};
use noscat_core::Identity;
use noscat_core::apps::{self, AppError, TextKind};
use noscat_core::dataplane::{Dataplane, DataplaneConfig, Member, Reachability};
use noscat_core::streams::Streams;

const T: Duration = Duration::from_secs(30);

struct Dev {
    id: Identity,
    addr: SocketAddr,
    dir: PathBuf,
}

/// With `NOSCAT_TEST_LOG` set (a `RUST_LOG` filter), devices log into the
/// test's captured output, which the harness prints when the test fails.
fn logs() {
    if let Ok(filter) = std::env::var("NOSCAT_TEST_LOG") {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
            .with_test_writer()
            .try_init();
    }
}

/// A port no other program is given while a device that uses it is off: from
/// below the ones systems hand out by themselves.
fn free_port() -> SocketAddr {
    loop {
        let port = 10_000 + rand::random::<u16>() % 20_000;
        if let Ok(s) = std::net::UdpSocket::bind(("127.0.0.1", port)) {
            return s.local_addr().unwrap();
        }
    }
}

fn dev(tag: &str) -> Dev {
    logs();
    let dir = std::env::temp_dir().join(format!(
        "noscat-embedded-{}-{}-{tag}",
        std::process::id(),
        rand::random::<u32>()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    Dev {
        id: Identity::generate(),
        addr: free_port(),
        dir,
    }
}

fn start(d: &Dev, all: &[&Dev]) -> (Client, Receiver<Event>) {
    start_on(d, all, Vec::new(), None)
}

fn start_on(
    d: &Dev,
    all: &[&Dev],
    relays: Vec<String>,
    reachable: Option<SocketAddr>,
) -> (Client, Receiver<Event>) {
    let mut c = Client::start(ClientConfig {
        identity: IdentitySource::Secret(d.id.secret_hex()),
        relays: Some(relays),
        reachable: reachable.map(Some),
        listen: Some(d.addr),
        mesh_dir: Some(d.dir.clone()),
        lan_discovery: false,
        static_peers: all.iter().map(|o| (o.id.npub(), o.addr)).collect(),
        stun_servers: Some(vec!["stun:127.0.0.1:9".into()]),
        proxy_port: Some(0),
        ..ClientConfig::default()
    })
    .unwrap();
    let events = c.events().unwrap();
    (c, events)
}

fn until(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + T;
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn join(a: &Client, b: &Client) {
    std::thread::scope(|s| {
        let joining = s.spawn(|| b.join(&a.pairing_uri(), T));
        a.invite(b.npub()).unwrap();
        joining.join().unwrap().unwrap();
    });
}

fn chat(from: &Client, to: &Client, got: &Receiver<Event>, text: &str) {
    until(text, || {
        from.send_chat(to.npub(), text);
        let end = Instant::now() + Duration::from_secs(2);
        while let Ok(e) = got.recv_timeout(end.saturating_duration_since(Instant::now())) {
            if matches!(&e, Event::ChatMessage { text: t, .. } if t == text) {
                return true;
            }
        }
        false
    });
}

#[allow(clippy::verbose_bit_mask)] // reads as the file mode it checks
fn private(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(p).unwrap().permissions().mode() & 0o077 == 0
    }
    #[cfg(not(unix))]
    p.exists()
}

#[test]
fn a_mesh_needs_no_relay_of_its_own() {
    let (da, db, dc) = (dev("a"), dev("b"), dev("c"));
    let all = [&da, &db, &dc];
    let (a, ea) = start(&da, &all);
    let (b, eb) = start(&db, &all);
    a.create_mesh("home").unwrap();
    join(&a, &b);
    chat(&a, &b, &eb, "hi b");
    chat(&b, &a, &ea, "hi a");
    assert!(
        std::fs::read_dir(db.dir.join("relay"))
            .unwrap()
            .all(|f| private(&f.unwrap().path())),
        "others on this computer can read the relay"
    );

    // b misses that c joined, and learns it from a once it is back. Its
    // folder is free again at once.
    drop((b, eb));
    let (c, ec) = start(&dc, &all);
    join(&a, &c);
    let (b, eb) = start(&db, &all);
    until("b to learn of c", || b.members().len() == 3);
    chat(&c, &b, &eb, "hi from c");

    // c joined through a, and b, not a, removes it.
    b.remove(c.npub()).unwrap();
    until("a to drop c", || a.members().len() == 2);
    until("c to learn it is out", || !c.in_mesh());
    drop(ec);
}

#[test]
fn a_device_being_added_gets_the_relay_and_nothing_else() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (da, dx) = (dev("a"), dev("x"));
    let (a, _ea) = start(&da, &[&dx]);
    let web = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    a.create_mesh("home").unwrap();
    a.add_service(Service::local(
        "web",
        web.local_addr().unwrap().port(),
        ServiceKind::Web,
    ))
    .unwrap();

    let (dp, streams) = rt.block_on(async {
        let cfg = DataplaneConfig {
            bind: dx.addr,
            reachability: Reachability::BehindNat,
            stun_servers: Some(vec!["stun:127.0.0.1:9".into()]),
            lan_discovery: false,
        };
        let dp = Arc::new(Dataplane::start(&dx.id, cfg).await.unwrap());
        dp.set_members(&[Member {
            device: da.id.public_key(),
            addresses: vec![da.addr],
            pending: false,
        }])
        .await
        .unwrap();
        let streams = Arc::new(Streams::start(dp.clone()).await.unwrap());
        (dp, streams)
    });
    let a_key = da.id.public_key();
    assert!(
        rt.block_on(streams.connect(a_key, Duration::from_secs(3)))
            .is_err(),
        "a stranger got in"
    );

    std::thread::scope(|s| {
        // Waits a minute for a key package that never comes.
        s.spawn(|| a.invite(&dx.id.npub()));
        rt.block_on(async {
            let c = loop {
                if let Ok(c) = streams.connect(a_key, T).await {
                    break c;
                }
            };
            apps::open_relay(&c).await.expect("the relay");
            assert!(
                matches!(
                    apps::send_text(&c, TextKind::Chat, "hi").await,
                    Err(AppError::NotPermitted)
                ),
                "chat"
            );
            assert!(apps::open_service(&c, "web").await.is_err(), "a service");
            assert!(
                apps::open_forward(&c, web.local_addr().unwrap().port())
                    .await
                    .is_err(),
                "a port"
            );
            assert!(
                apps::open_terminal(&c, 80, 24, "xterm", || {})
                    .await
                    .is_err(),
                "a terminal"
            );
        });
    });
    drop(dp);
}

/// A mesh from before built-in relays moves to them by itself, also a
/// device that was off then, and needs its old relay no more.
#[test]
fn a_mesh_on_relays_switches_once_every_device_can() {
    noscat_core::embed::ANY_NETWORK.store(true, std::sync::atomic::Ordering::SeqCst);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let relay = rt.block_on(mock_relay());
    let on = vec![rt.block_on(relay.url()).to_string()];
    let (da, db, dc) = (dev("a"), dev("b"), dev("c"));
    let all = [&da, &db, &dc];
    let (a, ea) = start_on(&da, &all, on.clone(), None);
    let (b, eb) = start_on(&db, &all, on.clone(), None);
    let (c, ec) = start_on(&dc, &all, on.clone(), None);
    a.create_mesh_on_relays("home").unwrap();
    join(&a, &b);
    join(&a, &c);
    until("everyone to say they run a relay", || {
        a.relay_status().waiting_for.is_empty()
    });
    let s = a.relay_status();
    assert!(!s.built_in && !s.reached, "no device is reachable: {s:?}");
    std::thread::sleep(Duration::from_secs(8));
    assert!(
        !a.relay_status().built_in,
        "switched without a reachable device"
    );
    chat(&b, &c, &ec, "still on the relay");

    // c is off while a becomes reachable and the mesh switches.
    drop((c, ec));
    drop((a, ea));
    let (a, ea) = start_on(&da, &all, on.clone(), Some(da.addr));
    until("the switch", || {
        a.relay_status().built_in && b.relay_status().built_in
    });
    assert!(
        a.members()
            .iter()
            .any(|m| m.this_device && m.reachable && m.reached)
    );
    assert_eq!(a.relay_status().outside, on, "kept as the last resort");
    let (c, ec) = start_on(&dc, &all, on, None);
    until("c to learn of the switch", || c.relay_status().built_in);

    relay.shutdown();
    chat(&a, &c, &ec, "no relay now");
    chat(&c, &b, &eb, "nor here");
    b.remove(c.npub()).unwrap();
    until("a to see the removal", || a.members().len() == 2);
    // Turned off, the last resort is gone for everyone.
    a.set_mesh_relays(&[]).unwrap();
    until("b to forget the old relay", || {
        b.relay_status().outside.is_empty()
    });
    drop(ea);
}

/// Scanning a code is enough: the member sees who asks, without letting it in.
#[test]
fn a_scan_shows_up_as_a_join_request() {
    let (da, db, dc) = (dev("a"), dev("b"), dev("c"));
    let all = [&da, &db, &dc];
    let (a, _ea) = start(&da, &all);
    let (b, _eb) = start(&db, &all);
    a.create_mesh("home").unwrap();
    std::thread::scope(|s| {
        let joining = s.spawn(|| b.join(&a.pairing_uri(), T));
        until("b's request", || {
            a.join_requests().iter().any(|r| r.npub == b.npub())
        });
        assert_eq!(a.members().len(), 1, "asking let it in");
        let request = a.join_requests().remove(0);
        assert_eq!(
            request.code,
            noscat_client::pairing_code(b.npub(), &a.pairing_uri()).unwrap()
        );
        let t = Instant::now();
        a.invite(b.npub()).unwrap();
        joining.join().unwrap().unwrap();
        println!("approved in {:?}", t.elapsed());
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "approval took {:?}",
            t.elapsed()
        );
    });
    assert!(a.join_requests().is_empty(), "a member still asks");

    // A new member b has not heard of yet is no stranger for long.
    let (c, _ec) = start(&dc, &all);
    join(&a, &c);
    until("b to learn of c", || b.members().len() == 3);
    // Removed, it is refused without a prompt.
    a.remove(c.npub()).unwrap();
    std::thread::sleep(Duration::from_secs(8));
    assert!(a.join_requests().is_empty() && b.join_requests().is_empty());
}

/// The apps start their device anew right after a join. The code was the
/// only thing that said where the other device is on this network.
#[test]
fn a_restart_after_joining_finds_the_others_at_once() {
    let (da, db) = (dev("a"), dev("b"));
    let (a, _ea) = start(&da, &[]);
    a.create_mesh("home").unwrap();
    let hint = format!("ws://{}.noscat#{}", a.npub(), da.addr);
    let code = noscat_client::pairing_uri(a.npub(), &[hint]);
    let (b, eb) = start(&db, &[]);
    std::thread::scope(|s| {
        let joining = s.spawn(|| b.join(&code, T));
        a.invite(b.npub()).unwrap();
        joining.join().unwrap().unwrap();
    });
    drop((b, eb));
    let t = Instant::now();
    let (b, _eb) = start(&db, &[]);
    until("b to find a again", || {
        b.members()
            .iter()
            .any(|m| m.npub == a.npub() && m.connected)
    });
    assert!(
        t.elapsed() < Duration::from_secs(15),
        "found after {:?}",
        t.elapsed()
    );
}

/// c scans a's code but only b is within its reach: a, whose user looks at
/// the screen, gets the request, and c is let in.
#[test]
fn the_device_whose_code_was_scanned_gets_the_request() {
    let (da, db, dc) = (dev("a"), dev("b"), dev("c"));
    let (a, ea) = start(&da, &[&db]);
    let (b, eb) = start(&db, &[&da]);
    a.create_mesh("home").unwrap();
    join(&a, &b);
    chat(&a, &b, &eb, "hi b");
    let _ = a.open_pairing();
    let code = noscat_client::pairing_uri(
        a.npub(),
        &[
            format!("ws://{}.noscat", a.npub()),
            format!("ws://{}.noscat#{}", b.npub(), db.addr),
        ],
    );
    let (c, _ec) = start(&dc, &[]);
    std::thread::scope(|s| {
        let joining = s.spawn(|| c.join(&code, 2 * T));
        until("c's request at a", || {
            a.join_requests().iter().any(|r| r.npub == c.npub())
        });
        let expected = noscat_client::pairing_code(c.npub(), &code).unwrap();
        assert_eq!(a.join_requests().remove(0).code, expected);
        assert_eq!(
            b.join_requests().first().map(|r| r.code.clone()),
            Some(expected),
            "b compares with the same code"
        );
        a.invite(c.npub()).unwrap();
        joining.join().unwrap().unwrap();
    });
    let asked = |e: &Receiver<Event>| {
        e.try_iter()
            .filter(|e| matches!(e, Event::JoinRequest { .. }))
            .count()
    };
    assert_eq!((asked(&ea), asked(&eb)), (1, 0), "prompts at a and at b");
}

/// Two parts of a mesh change it apart, and the part that added a device
/// loses: the device ends up in the mesh all the same.
#[test]
fn a_device_whose_addition_lost_gets_in() {
    let (da, db, dc, dd) = (dev("a"), dev("b"), dev("c"), dev("d"));
    let all = [&da, &db, &dc, &dd];
    let (a, ea) = start(&da, &all);
    let (b, eb) = start(&db, &all);
    let (c, ec) = start(&dc, &all);
    a.create_mesh("home").unwrap();
    join(&a, &b);
    join(&a, &c);
    until("c in every list", || b.members().len() == 3);
    chat(&b, &c, &ec, "hi c");
    drop((a, ea));
    for i in 1..=6 {
        b.set_mesh_stun(&[format!("203.0.113.1:{i}")]).unwrap();
        std::thread::sleep(Duration::from_millis(600));
    }
    chat(&c, &b, &eb, "hi b");
    drop((b, eb, c, ec));

    let (a, _ea) = start(&da, &all);
    let (d, ed) = start(&dd, &all);
    join(&a, &d);
    let (b, _eb) = start(&db, &all);
    let (c, _ec) = start(&dc, &all);
    until("all to follow b", || {
        [&a, &b, &c, &d]
            .iter()
            .all(|x| x.mesh_stun() == ["203.0.113.1:6"])
    });
    until("all to list four", || {
        [&a, &b, &c, &d].iter().all(|x| x.members().len() == 4)
    });
    chat(&b, &d, &ed, "hi d");
}

/// A device that just started links first.
#[test]
fn leaving_right_after_a_start_and_without_the_others() {
    let (da, db) = (dev("a"), dev("b"));
    let all = [&da, &db];
    let (a, ea) = start(&da, &all);
    let (b, eb) = start(&db, &all);
    a.create_mesh("home").unwrap();
    join(&a, &b);
    drop((b, eb));
    let (b, eb) = start(&db, &all);
    b.leave(T).unwrap();
    until("a to be alone", || a.members().len() == 1);

    join(&a, &b);
    drop((a, ea));
    assert!(
        b.leave(Duration::from_secs(1)).is_err(),
        "nobody heard of it"
    );
    assert!(b.in_mesh());
    b.forget_mesh().unwrap();
    assert!(!b.in_mesh());
    drop(eb);
}
