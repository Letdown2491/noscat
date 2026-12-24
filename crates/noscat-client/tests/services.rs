//! Named services (#21): a member's web service through another member's
//! proxy by name, a rename redirecting, a quick expose, an unknown name,
//! and requests from other web sites refused.

#[path = "../../noscat-core/tests/common/mod.rs"]
mod common;
use common::mock_relay;

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use noscat_client::{Client, ClientConfig, Event, IdentitySource, Service, ServiceKind};

const T: Duration = Duration::from_secs(30);

fn free_udp() -> SocketAddr {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "noscat-services-{}-{}-{tag}",
        std::process::id(),
        rand::random::<u32>()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A keep-alive HTTP server on loopback that answers every request with
/// `<tag> <method> <path> host=<Host it got>`.
fn http_server(tag: &'static str) -> u16 {
    http_server_on(TcpListener::bind("127.0.0.1:0").unwrap(), tag)
}

fn http_server_on(l: TcpListener, tag: &'static str) -> u16 {
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            std::thread::spawn(move || {
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut w = s;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let mut parts = line.split_whitespace();
                    let (method, path) = (
                        parts.next().unwrap_or("").to_string(),
                        parts.next().unwrap_or("").to_string(),
                    );
                    let (mut host, mut len) = (String::new(), 0usize);
                    loop {
                        let mut h = String::new();
                        if r.read_line(&mut h).unwrap_or(0) == 0 {
                            return;
                        }
                        let h = h.trim_end();
                        if h.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = h.split_once(':') {
                            match k.trim().to_ascii_lowercase().as_str() {
                                "host" => host = v.trim().to_string(),
                                "content-length" => len = v.trim().parse().unwrap_or(0),
                                _ => {}
                            }
                        }
                    }
                    let mut body = vec![0; len];
                    if r.read_exact(&mut body).is_err() {
                        return;
                    }
                    let out = format!("{tag} {method} {path} host={host}");
                    if write!(
                        w,
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{out}",
                        out.len()
                    )
                    .is_err()
                    {
                        return;
                    }
                }
            });
        }
    });
    port
}

/// Send one request on `s` and read one response: (status, headers, body).
fn request(s: &mut TcpStream, head: &str) -> Option<(u16, String, String)> {
    s.write_all(head.as_bytes()).ok()?;
    let mut r = BufReader::new(s.try_clone().ok()?);
    let mut status = String::new();
    if r.read_line(&mut status).ok()? == 0 {
        return None;
    }
    let code = status.split_whitespace().nth(1)?.parse().ok()?;
    let (mut headers, mut len) = (String::new(), None);
    loop {
        let mut h = String::new();
        r.read_line(&mut h).ok()?;
        if h.trim_end().is_empty() {
            break;
        }
        if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
            len = v.trim().parse().ok();
        }
        headers.push_str(&h);
    }
    let mut body = Vec::new();
    match len {
        Some(n) => {
            body.resize(n, 0);
            r.read_exact(&mut body).ok()?;
        }
        None => {
            r.read_to_end(&mut body).ok()?;
        }
    }
    Some((code, headers, String::from_utf8_lossy(&body).into_owned()))
}

fn get(proxy: u16, host: &str, extra: &str) -> (u16, String, String) {
    let mut s = TcpStream::connect(("127.0.0.1", proxy)).unwrap();
    s.set_read_timeout(Some(T)).unwrap();
    request(
        &mut s,
        &format!("GET /page HTTP/1.1\r\nHost: {host}\r\n{extra}\r\n"),
    )
    .expect("no response")
}

/// The URL host of `http://<host>/...`.
fn url_host(url: &str) -> &str {
    url.strip_prefix("http://")
        .unwrap()
        .split('/')
        .next()
        .unwrap()
}

fn wait_for<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + T;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn drain(rx: &Receiver<Event>) {
    while rx.try_recv().is_ok() {}
}

#[test]
fn a_members_web_service_opens_through_the_proxy() {
    through_the_proxy(false);
}

#[test]
fn a_members_web_service_opens_on_built_in_relays() {
    through_the_proxy(true);
}

fn through_the_proxy(built_in: bool) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let relay = rt.block_on(mock_relay());
    let url = rt.block_on(relay.url()).to_string();
    let (ida, idb) = (
        noscat_core::Identity::generate(),
        noscat_core::Identity::generate(),
    );
    let (pa, pb) = (free_udp(), free_udp());
    let peers = vec![(ida.npub(), pa), (idb.npub(), pb)];
    let cfg = |id: &noscat_core::Identity, listen, name: &str| ClientConfig {
        identity: IdentitySource::Secret(id.secret_hex()),
        relays: Some(if built_in {
            Vec::new()
        } else {
            vec![url.clone()]
        }),
        listen: Some(listen),
        mesh_dir: Some(tmp(name)),
        device_name: Some(name.into()),
        lan_discovery: false,
        static_peers: peers.clone(),
        stun_servers: Some(vec!["stun:127.0.0.1:9".into()]),
        proxy_port: Some(0),
        ..ClientConfig::default()
    };
    let mut host = Client::start(cfg(&ida, pa, "Alpha")).unwrap();
    let mut viewer = Client::start(cfg(&idb, pb, "viewer")).unwrap();
    let (_eh, ev) = (host.events().unwrap(), viewer.events().unwrap());
    if built_in {
        host.create_mesh("home")
    } else {
        host.create_mesh_on_relays("home")
    }
    .unwrap();
    let joiner = {
        let v = viewer.clone();
        let inviter = if built_in {
            host.pairing_uri()
        } else {
            host.npub().to_string()
        };
        std::thread::spawn(move || v.join(&inviter, T))
    };
    wait_for("the join request", || {
        host.join_requests()
            .iter()
            .any(|r| r.npub == viewer.npub())
            .then_some(())
    });
    host.invite(viewer.npub()).unwrap();
    joiner.join().unwrap().unwrap();

    let site = http_server("site");
    assert!(
        host.add_service(Service::local("Bad", site, ServiceKind::Web))
            .is_err()
    );
    host.add_service(Service::local("site", site, ServiceKind::Web))
        .unwrap();
    host.add_service(Service::local("db", 1, ServiceKind::Tcp))
        .unwrap();
    assert!(
        host.add_service(Service::local("other", site, ServiceKind::Web))
            .is_err(),
        "one port, one service"
    );
    host.up(tmp("in-a"), None).unwrap();
    viewer.up(tmp("in-b"), None).unwrap();
    let proxy = viewer.proxy_port().expect("the proxy runs with up");

    // The viewer learns both services; the web one gets a URL.
    let site_url = wait_for("the site's URL", || {
        viewer
            .mesh_services()
            .into_iter()
            .find(|m| m.service.name == "site")
            .and_then(|m| m.url)
    });
    assert_eq!(site_url, format!("http://site.alpha.localhost:{proxy}"));
    let db = wait_for("the db service", || {
        viewer
            .mesh_services()
            .into_iter()
            .find(|m| m.service.name == "db")
    });
    assert_eq!((db.url, db.service.kind), (None, ServiceKind::Tcp));
    assert_eq!(
        host.mesh_services()
            .into_iter()
            .find(|m| m.service.name == "site")
            .unwrap()
            .url
            .as_deref(),
        Some(format!("http://localhost:{site}").as_str()),
        "this device's own service opens directly"
    );

    // Through the proxy: Host reaches the service unchanged, and a second
    // request rides the same connection.
    let h = url_host(&site_url).to_string();
    let mut s = TcpStream::connect(("127.0.0.1", proxy)).unwrap();
    s.set_read_timeout(Some(T)).unwrap();
    let (code, _, body) =
        request(&mut s, &format!("GET /one HTTP/1.1\r\nHost: {h}\r\n\r\n")).unwrap();
    assert_eq!((code, body), (200, format!("site GET /one host={h}")));
    let post = format!(
        "POST /two HTTP/1.1\r\nHost: {h}\r\nOrigin: http://{h}\r\nContent-Length: 5\r\n\r\nhello"
    );
    let (code, _, body) = request(&mut s, &post).unwrap();
    assert_eq!((code, body), (200, format!("site POST /two host={h}")));
    // A request from another site on that connection ends it.
    assert!(
        request(
            &mut s,
            &format!("GET /three HTTP/1.1\r\nHost: {h}\r\nOrigin: https://evil.example\r\n\r\n")
        )
        .is_none(),
        "a later cross-site request must not get through"
    );
    // And on a connection of its own it is refused outright.
    let (code, _, _) = get(proxy, &h, "Origin: https://evil.example\r\n");
    assert_eq!(code, 403);
    let (code, _, _) = get(proxy, &h, "Referer: https://evil.example/page\r\n");
    assert_eq!(code, 403);

    // Unknown names get a page listing what there is.
    let (code, _, body) = get(proxy, &format!("nope.alpha.localhost:{proxy}"), "");
    assert_eq!(code, 404);
    assert!(
        body.contains("offers no service nope") && body.contains(&site_url),
        "{body}"
    );
    let (code, _, body) = get(proxy, &format!("localhost:{proxy}"), "");
    assert_eq!(code, 200);
    assert!(body.contains(&site_url), "{body}");
    // A TCP service is no web page.
    let (code, _, _) = get(proxy, &format!("db.alpha.localhost:{proxy}"), "");
    assert_eq!(code, 400);

    // A rename: the new name works at once, the old one redirects.
    drain(&ev);
    host.set_device_name("Alpha Two");
    let renamed = wait_for("the renamed URL", || {
        viewer
            .mesh_services()
            .into_iter()
            .find(|m| m.service.name == "site")
            .and_then(|m| m.url)
            .filter(|u| *u != site_url)
    });
    assert_eq!(renamed, format!("http://site.alpha-two.localhost:{proxy}"));
    // A rename is a services change (the event may land just after the
    // new URL is readable).
    wait_for("the services change", || {
        ev.try_iter()
            .any(|e| matches!(e, Event::ServicesChanged))
            .then_some(())
    });
    let (code, headers, _) = get(proxy, &h, "");
    assert_eq!(code, 308);
    assert!(
        headers.contains(&format!(
            "location: http://site.alpha-two.localhost:{proxy}/page"
        )),
        "{headers}"
    );
    let (code, _, body) = get(proxy, url_host(&renamed), "");
    assert_eq!((code, body.starts_with("site GET /page")), (200, true));

    // A quick expose, named by its port. Its port is taken here (the
    // server runs on this machine), so its URL falls back to the proxy's.
    let dev = http_server("dev");
    host.serve_port(dev, true);
    let dev_url = wait_for("the quick expose", || {
        viewer
            .mesh_services()
            .into_iter()
            .find(|m| m.service.name == dev.to_string())
            .and_then(|m| m.url)
    });
    assert_eq!(dev_url, format!("http://{dev}.alpha-two.localhost:{proxy}"));
    let (code, _, body) = get(proxy, url_host(&dev_url), "");
    assert_eq!((code, body.starts_with("dev GET /page")), (200, true));

    // A server that listens only on ::1 (Vite's default on many systems),
    // from another member and on its own device. Skipped without IPv6, or
    // where its port is taken on 127.0.0.1.
    let v6 = TcpListener::bind("[::1]:0")
        .ok()
        .filter(|l| TcpListener::bind(("127.0.0.1", l.local_addr().unwrap().port())).is_ok());
    if let Some(l) = v6 {
        let six = http_server_on(l, "six");
        host.serve_port(six, true);
        wait_for("the ::1 service", || {
            viewer
                .mesh_services()
                .iter()
                .any(|m| m.service.name == six.to_string())
                .then_some(())
        });
        // A device's name is no label on its own proxy (it lists its
        // services at http://localhost:<port>); its npub always is.
        for (c, device) in [(&viewer, "alpha-two"), (&host, host.npub())] {
            let port = c.proxy_port().unwrap();
            let (code, _, body) = get(port, &format!("{six}.{device}.localhost:{port}"), "");
            assert_eq!(
                (code, body.starts_with("six GET /page")),
                (200, true),
                "{body}"
            );
        }
        host.serve_port(six, false);
    }

    // Gone once removed.
    assert!(host.remove_service("site").unwrap());
    assert!(!host.remove_service("site").unwrap());
    wait_for("the site to go", || {
        (!viewer
            .mesh_services()
            .iter()
            .any(|m| m.service.name == "site"))
        .then_some(())
    });
    // Saved: a restart offers what was saved, not the quick expose.
    let dir = host.state_dir().to_path_buf();
    assert_eq!(
        noscat_core::services::load(&dir)
            .into_iter()
            .map(|s| s.name)
            .collect::<Vec<_>>(),
        vec!["db".to_string()]
    );

    // At most 32: the 33rd is refused and nothing is saved for it.
    let max = noscat_core::services::MAX_SERVICES;
    for i in 1..max {
        host.add_service(Service::local(
            format!("s{i}"),
            u16::try_from(20_000 + i).unwrap(),
            ServiceKind::Tcp,
        ))
        .unwrap();
    }
    assert_eq!(host.services().len(), max);
    let err = host
        .add_service(Service::local("one-more", 30_000, ServiceKind::Tcp))
        .unwrap_err();
    assert!(err.to_string().contains("at most"), "{err}");
    assert_eq!(noscat_core::services::load(&dir).len(), max);
    // Replacing one by name is still fine at the limit.
    host.add_service(Service::local("s1", 29_999, ServiceKind::Tcp))
        .unwrap();

    drop(viewer);
    drop(host);
    drop(relay);
}

/// A GET through `proxy` to `host`: the status, or 0 when the connection
/// ended without an answer.
fn status(proxy: u16, host: &str) -> u16 {
    let mut s = TcpStream::connect(("127.0.0.1", proxy)).unwrap();
    s.set_read_timeout(Some(T)).unwrap();
    request(
        &mut s,
        &format!("GET /page HTTP/1.1\r\nHost: {host}\r\n\r\n"),
    )
    .map_or(0, |(code, _, _)| code)
}

#[test]
fn each_service_has_its_own_rule() {
    use noscat_client::ServiceAccess;

    let rt = tokio::runtime::Runtime::new().unwrap();
    let relay = rt.block_on(mock_relay());
    let url = rt.block_on(relay.url()).to_string();
    let ids = [
        noscat_core::Identity::generate(),
        noscat_core::Identity::generate(),
        noscat_core::Identity::generate(),
    ];
    let ports = [free_udp(), free_udp(), free_udp()];
    let peers: Vec<_> = ids.iter().zip(ports).map(|(i, p)| (i.npub(), p)).collect();
    let cfg = |i: usize, name: &str| ClientConfig {
        identity: IdentitySource::Secret(ids[i].secret_hex()),
        relays: Some(vec![url.clone()]),
        listen: Some(ports[i]),
        mesh_dir: Some(tmp(name)),
        device_name: Some(name.into()),
        lan_discovery: false,
        static_peers: peers.clone(),
        stun_servers: Some(vec!["stun:127.0.0.1:9".into()]),
        proxy_port: Some(0),
        ..ClientConfig::default()
    };
    let mut host = Client::start(cfg(0, "Host")).unwrap();
    let mut chosen = Client::start(cfg(1, "Chosen")).unwrap();
    let mut other = Client::start(cfg(2, "Other")).unwrap();
    let (host_events, _events) = (
        host.events().unwrap(),
        (chosen.events().unwrap(), other.events().unwrap()),
    );
    host.create_mesh_on_relays("home").unwrap();
    for c in [&chosen, &other] {
        let joiner = {
            let c = c.clone();
            let inviter = host.npub().to_string();
            std::thread::spawn(move || c.join(&inviter, T))
        };
        wait_for("the join request", || {
            host.join_requests()
                .iter()
                .any(|r| r.npub == c.npub())
                .then_some(())
        });
        host.invite(c.npub()).unwrap();
        joiner.join().unwrap().unwrap();
    }

    let site = http_server("site");
    let only_chosen = ServiceAccess::Chosen(vec![chosen.npub().to_string()]);
    host.add_service_with(
        Service::local("site", site, ServiceKind::Web),
        Some(&only_chosen),
    )
    .unwrap();
    assert_eq!(host.service_access("site").unwrap(), only_chosen);
    assert!(
        host.service_access("nope").is_err(),
        "only saved services have rules"
    );
    for (c, dir) in [(&host, "in-h"), (&chosen, "in-c"), (&other, "in-o")] {
        c.up(tmp(dir), None).unwrap();
    }
    let site_host = |c: &Client| {
        let url = wait_for("the site's URL", || {
            c.mesh_services()
                .into_iter()
                .find(|m| m.service.name == "site")
                .and_then(|m| m.url)
        });
        url_host(&url).to_string()
    };
    let (cp, op) = (chosen.proxy_port().unwrap(), other.proxy_port().unwrap());
    // Only the chosen member learns of it; the other can guess its address.
    let ch = site_host(&chosen);
    let oh = ch.replace(&cp.to_string(), &op.to_string());
    let sees = |c: &Client| c.mesh_services().iter().any(|m| m.service.name == "site");
    wait_for("the chosen member in", || {
        (status(cp, &ch) == 200).then_some(())
    });
    assert!(!sees(&other), "its name is nobody else's business");
    assert!(sees(&host), "this device lists its own");
    assert!(host.service_name_waits("site").unwrap().is_empty());
    assert_eq!(status(op, &oh), 404, "not even asked for");

    // By port, or by a guessed name: refused, as if there were no such
    // service.
    let fwd = |c: &Client| {
        let local = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        c.forward_port(host.npub(), local, site);
        wait_for("the forward to listen", || {
            TcpStream::connect(local).ok().map(|_| ())
        });
        local
    };
    let by_port = |local: SocketAddr| {
        let mut s = TcpStream::connect(local).unwrap();
        s.set_read_timeout(Some(T)).unwrap();
        request(&mut s, "GET /p HTTP/1.1\r\nHost: x\r\n\r\n").map(|(code, _, _)| code)
    };
    let (cl, ol) = (fwd(&chosen), fwd(&other));
    // Finding out that the forward listens was a try of its own.
    wait_for("the first refusal", || {
        host.access_refusals()
            .iter()
            .any(|r| r.peer == other.npub())
            .then_some(())
    });
    std::thread::sleep(Duration::from_millis(300));
    host.clear_access_refusals();
    // Activity: the refusal is logged once per member and service.
    assert_eq!(by_port(ol), None, "another member is not permitted");
    assert_eq!(by_port(ol), None);
    let refused = wait_for("the refusal in Activity", || {
        host.access_refusals()
            .into_iter()
            .find(|r| r.peer == other.npub() && r.service.as_deref() == Some("site"))
    });
    assert_eq!(
        (refused.group, refused.count),
        (noscat_client::AccessGroup::Services, 2)
    );
    // A member retrying in a loop: every try is counted, but the apps
    // hear of it at most once a second, and the last count is announced.
    std::thread::sleep(Duration::from_millis(1100));
    drain(&host_events);
    let started = Instant::now();
    for _ in 0..5 {
        assert_eq!(by_port(ol), None);
    }
    wait_for("the tries counted", || {
        (host
            .access_refusals()
            .iter()
            .any(|r| r.peer == other.npub() && r.count == 7))
        .then_some(())
    });
    std::thread::sleep(Duration::from_millis(1500));
    let heard = host_events
        .try_iter()
        .filter(|e| matches!(e, Event::AccessRefused { peer, .. } if peer == other.npub()))
        .count();
    // One at once, and one for each second since (a slow machine takes some).
    let most = started.elapsed().as_secs() + 2;
    assert!(
        (1..=most).contains(&(heard as u64)),
        "5 quick refusals raised {heard} events, not up to {most}"
    );

    assert_eq!(by_port(cl), Some(200));
    // A quick expose of the same port never opens it past the saved
    // service's rule: the port takes the saved service's rule.
    host.serve_port(site, true);
    assert_eq!(
        by_port(ol),
        None,
        "a quick expose on site's port is still site"
    );
    assert_eq!(by_port(cl), Some(200));
    host.serve_port(site, false);

    // Everyone: the other member gets in. Then nobody: what it has open ends.
    host.set_service_access("site", &ServiceAccess::Everyone)
        .unwrap();
    wait_for("the other member to learn of it", || {
        sees(&other).then_some(())
    });
    let mut open = TcpStream::connect(("127.0.0.1", op)).unwrap();
    open.set_read_timeout(Some(T)).unwrap();
    let (code, _, _) =
        request(&mut open, &format!("GET /a HTTP/1.1\r\nHost: {oh}\r\n\r\n")).unwrap();
    assert_eq!(code, 200);
    // Open now lists it, and Disconnect ends it.
    let listed = wait_for("the open forward", || {
        host.open_streams()
            .into_iter()
            .find(|o| o.peer == other.npub() && o.service.as_deref() == Some("site"))
    });
    assert!(host.disconnect(listed.id));
    assert!(!host.disconnect(listed.id), "already ended");
    assert!(
        request(&mut open, &format!("GET /b HTTP/1.1\r\nHost: {oh}\r\n\r\n")).is_none(),
        "disconnected"
    );
    let mut open = TcpStream::connect(("127.0.0.1", op)).unwrap();
    open.set_read_timeout(Some(T)).unwrap();
    let (code, _, _) =
        request(&mut open, &format!("GET /a HTTP/1.1\r\nHost: {oh}\r\n\r\n")).unwrap();
    assert_eq!(code, 200, "it may open it again: a disconnect is no block");
    host.set_service_access("site", &ServiceAccess::Nobody)
        .unwrap();
    assert!(
        request(&mut open, &format!("GET /b HTTP/1.1\r\nHost: {oh}\r\n\r\n")).is_none(),
        "a rule that stops allowing ends what is open"
    );
    assert_eq!(by_port(cl), None, "nobody means the chosen too");
    wait_for("the name to go", || {
        (!sees(&chosen) && !sees(&other)).then_some(())
    });

    // The services group comes first, and a block above it. Refused before
    // the service opens to everyone, or it could learn the name in between.
    host.set_access(
        Some(other.npub()),
        noscat_client::AccessGroup::Services,
        Some(noscat_client::AccessRule::Deny),
    )
    .unwrap();
    host.set_service_access("site", &ServiceAccess::Everyone)
        .unwrap();
    assert_eq!(by_port(ol), None);
    wait_for("the chosen member to learn of it", || {
        sees(&chosen).then_some(())
    });
    assert!(!sees(&other), "refused services, it learns no names");
    host.set_blocked(chosen.npub(), true).unwrap();
    assert!(host.is_blocked(chosen.npub()).unwrap());
    assert_eq!(host.blocked(), vec![chosen.npub().to_string()]);
    assert_eq!(by_port(cl), None, "a blocked member gets nothing");
    wait_for("the name to go", || (!sees(&chosen)).then_some(()));
    host.set_blocked(chosen.npub(), false).unwrap();
    wait_for("the unblocked member in", || {
        (status(cp, &ch) == 200).then_some(())
    });

    // Removing a service ends what is open on it, though its rule (which
    // would have ended it) goes too; so does pointing it somewhere else.
    // (Until the service is announced again, a member's proxy answers 502.)
    let held = || {
        wait_for("a held connection", || {
            let mut open = TcpStream::connect(("127.0.0.1", cp)).unwrap();
            open.set_read_timeout(Some(T)).unwrap();
            let (code, _, _) =
                request(&mut open, &format!("GET /a HTTP/1.1\r\nHost: {ch}\r\n\r\n"))?;
            (code == 200).then_some(open)
        })
    };
    let mut open = held();
    assert!(host.remove_service("site").unwrap());
    assert!(
        request(&mut open, &format!("GET /b HTTP/1.1\r\nHost: {ch}\r\n\r\n")).is_none(),
        "removing ends what is open"
    );
    host.add_service(Service::local("site", site, ServiceKind::Web))
        .unwrap();
    let mut open = held();
    let elsewhere = http_server("elsewhere");
    host.add_service(Service::local("site", elsewhere, ServiceKind::Web))
        .unwrap();
    assert!(
        request(&mut open, &format!("GET /b HTTP/1.1\r\nHost: {ch}\r\n\r\n")).is_none(),
        "a new target ends what is open"
    );
    host.add_service(Service::local("site", site, ServiceKind::Web))
        .unwrap();

    // A removed service's rule goes with it: the name reused starts fresh.
    host.set_service_access("site", &ServiceAccess::Nobody)
        .unwrap();
    assert!(host.remove_service("site").unwrap());
    host.add_service(Service::local("site", site, ServiceKind::Web))
        .unwrap();
    assert_eq!(
        host.service_access("site").unwrap(),
        ServiceAccess::Everyone
    );
    // Re-saving a service without a rule keeps the one it has.
    host.set_service_access("site", &ServiceAccess::Nobody)
        .unwrap();
    host.add_service(Service::local("site", site, ServiceKind::Web))
        .unwrap();
    assert_eq!(host.service_access("site").unwrap(), ServiceAccess::Nobody);

    // Choosing devices one at a time (expose allow and deny, the apps'
    // toggles): the merge lives in the client.
    host.set_service_access("site", &ServiceAccess::Nobody)
        .unwrap();
    assert_eq!(
        host.choose_service_device("site", other.npub(), false)
            .unwrap(),
        ServiceAccess::Nobody
    );
    let (o, c) = (other.npub().to_string(), chosen.npub().to_string());
    assert_eq!(
        host.choose_service_device("site", &o, true).unwrap(),
        ServiceAccess::Chosen(vec![o.clone()])
    );
    assert_eq!(
        host.choose_service_device("site", &o, true).unwrap(),
        ServiceAccess::Chosen(vec![o.clone()]),
        "once"
    );
    assert_eq!(
        host.choose_service_device("site", &c, true).unwrap(),
        ServiceAccess::Chosen(vec![o.clone(), c.clone()])
    );
    assert_eq!(
        host.choose_service_device("site", &o, false).unwrap(),
        ServiceAccess::Chosen(vec![c.clone()])
    );
    assert_eq!(
        host.service_access("site").unwrap(),
        ServiceAccess::Chosen(vec![c])
    );
    host.set_service_access("site", &ServiceAccess::Everyone)
        .unwrap();
    assert!(
        host.choose_service_device("site", &o, false).is_err(),
        "for everyone: limit it first"
    );

    host.clear_access_refusals();
    assert!(host.access_refusals().is_empty());
    drop((host, chosen, other));
    drop(relay);
}

/// One of this machine's private addresses, standing in for a LAN device
/// (connecting a UDP socket picks the source address and sends nothing).
fn private_address() -> Option<std::net::IpAddr> {
    ["192.168.255.1:9", "10.255.255.1:9", "172.31.255.1:9"]
        .iter()
        .find_map(|to| {
            let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
            s.connect(to).ok()?;
            let ip = s.local_addr().ok()?.ip();
            noscat_core::services::check_lan_host(ip)
                .is_ok()
                .then_some(ip)
        })
}

#[test]
fn a_service_on_the_lan_is_opened_by_name_by_chosen_devices_only() {
    use noscat_client::ServiceAccess;

    let rt = tokio::runtime::Runtime::new().unwrap();
    let relay = rt.block_on(mock_relay());
    let url = rt.block_on(relay.url()).to_string();
    let ids = [
        noscat_core::Identity::generate(),
        noscat_core::Identity::generate(),
    ];
    let ports = [free_udp(), free_udp()];
    let peers: Vec<_> = ids.iter().zip(ports).map(|(i, p)| (i.npub(), p)).collect();
    let cfg = |i: usize, name: &str| ClientConfig {
        identity: IdentitySource::Secret(ids[i].secret_hex()),
        relays: Some(vec![url.clone()]),
        listen: Some(ports[i]),
        mesh_dir: Some(tmp(name)),
        device_name: Some(name.into()),
        lan_discovery: false,
        static_peers: peers.clone(),
        stun_servers: Some(vec!["stun:127.0.0.1:9".into()]),
        proxy_port: Some(0),
        ..ClientConfig::default()
    };
    let mut host = Client::start(cfg(0, "Host")).unwrap();
    let mut member = Client::start(cfg(1, "Member")).unwrap();
    let _events = (host.events().unwrap(), member.events().unwrap());

    // Only a private address on the network: never this device, the
    // internet or a hostname.
    let lan = |host_ip: &str, port: u16| Service {
        host: Some(host_ip.parse().unwrap()),
        ..Service::local("printer", port, ServiceKind::Web)
    };
    for bad in ["127.0.0.1", "8.8.8.8", "::1"] {
        assert!(host.add_service(lan(bad, 80)).is_err(), "{bad}");
    }

    host.create_mesh_on_relays("home").unwrap();
    let joiner = {
        let c = member.clone();
        let inviter = host.npub().to_string();
        std::thread::spawn(move || c.join(&inviter, T))
    };
    wait_for("the join request", || {
        host.join_requests()
            .iter()
            .any(|r| r.npub == member.npub())
            .then_some(())
    });
    host.invite(member.npub()).unwrap();
    joiner.join().unwrap().unwrap();

    let Some(ip) = private_address() else {
        eprintln!("no private address here: the LAN service is not opened");
        return;
    };
    let printer = http_server_on(TcpListener::bind((ip, 0)).unwrap(), "printer");
    // A service on this device, for everyone, turned into a LAN service:
    // the rule for a local port does not carry over.
    host.add_service(Service::local("printer", printer, ServiceKind::Web))
        .unwrap();
    assert_eq!(
        host.service_access("printer").unwrap(),
        ServiceAccess::Everyone
    );
    host.add_service(Service {
        host: Some(ip),
        ..Service::local("printer", printer, ServiceKind::Web)
    })
    .unwrap();
    assert_eq!(
        host.service_access("printer").unwrap(),
        ServiceAccess::Chosen(vec![]),
        "nobody until chosen"
    );
    assert_eq!(host.services()[0].host, Some(ip));
    let own = wait_for("this device's entry", || {
        host.mesh_services()
            .into_iter()
            .find(|m| m.this_device && m.service.name == "printer")
    });
    assert_eq!(own.service.host, Some(ip));
    for (c, dir) in [(&host, "lan-h"), (&member, "lan-m")] {
        c.up(tmp(dir), None).unwrap();
    }
    let own = wait_for("its URL here", || {
        host.mesh_services()
            .into_iter()
            .find(|m| m.this_device && m.service.name == "printer")
            .and_then(|m| m.url)
    });
    assert_eq!(
        own,
        format!("http://{}", SocketAddr::new(ip, printer)),
        "opened on the network here"
    );

    // A member learns of it once chosen, without its address or port.
    // It was for everyone at first, so its name may still be on its way out.
    wait_for("nobody to see it before they are chosen", || {
        member.mesh_services().is_empty().then_some(())
    });
    let choose = |who: Vec<String>| {
        host.set_service_access("printer", &ServiceAccess::Chosen(who))
            .unwrap();
    };
    choose(vec![member.npub().to_string()]);
    let seen = wait_for("the LAN service", || {
        member
            .mesh_services()
            .into_iter()
            .find(|m| m.service.name == "printer" && m.service.on_lan())
    });
    assert_eq!((seen.service.port, seen.service.host), (0, None));
    assert!(seen.service.on_lan());

    let forward = |c: &Client, by_name: bool| {
        let local = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let id = if by_name {
            c.forward_service(host.npub(), local, &seen.service)
        } else {
            c.forward_port(host.npub(), local, printer)
        };
        wait_for("the forward to listen", || {
            TcpStream::connect(local).ok().map(|_| ())
        });
        (id, local)
    };
    let get = |local: SocketAddr| {
        let mut s = TcpStream::connect(local).unwrap();
        s.set_read_timeout(Some(T)).unwrap();
        request(&mut s, "GET /p HTTP/1.1\r\nHost: x\r\n\r\n").map(|(code, _, body)| (code, body))
    };
    choose(vec![]);
    let (id, by_name) = forward(&member, true);
    assert_eq!(
        member
            .list_forwards()
            .iter()
            .find(|f| f.id == id)
            .and_then(|f| f.service.clone())
            .as_deref(),
        Some("printer")
    );
    assert_eq!(get(by_name), None, "nobody chosen yet");

    choose(vec![member.npub().to_string()]);
    let (code, body) = get(by_name).expect("a chosen member reaches it");
    assert_eq!(code, 200);
    assert!(body.starts_with("printer GET /p"), "{body}");
    // Through the browser proxy too.
    let url = wait_for("its URL", || {
        member
            .mesh_services()
            .into_iter()
            .find(|m| m.service.name == "printer")
            .and_then(|m| m.url)
    });
    assert_eq!(status(member.proxy_port().unwrap(), url_host(&url)), 200);
    // Never by its port, the way an older member asks.
    let (_, by_port) = forward(&member, false);
    assert_eq!(get(by_port), None, "a port never reaches a LAN service");

    drop((host, member));
    drop(relay);
}

/// Backup hosts (0.10.0): a shared name is served by the first of its
/// hosts that answers, stays with it until it cannot connect, and moves
/// on to the next only then.
#[test]
fn a_shared_name_fails_over_to_the_next_host_and_stays() {
    use noscat_client::{ServiceAccess, SharedHost, SharedService};

    let rt = tokio::runtime::Runtime::new().unwrap();
    let relay = rt.block_on(mock_relay());
    let url = rt.block_on(relay.url()).to_string();
    let ids = [
        noscat_core::Identity::generate(),
        noscat_core::Identity::generate(),
        noscat_core::Identity::generate(),
    ];
    let ports = [free_udp(), free_udp(), free_udp()];
    let peers: Vec<_> = ids.iter().zip(ports).map(|(i, p)| (i.npub(), p)).collect();
    let cfg = |i: usize, name: &str| ClientConfig {
        identity: IdentitySource::Secret(ids[i].secret_hex()),
        relays: Some(vec![url.clone()]),
        listen: Some(ports[i]),
        mesh_dir: Some(tmp(name)),
        device_name: Some(name.into()),
        lan_discovery: false,
        static_peers: peers.clone(),
        stun_servers: Some(vec!["stun:127.0.0.1:9".into()]),
        proxy_port: Some(0),
        ..ClientConfig::default()
    };
    let mut opener = Client::start(cfg(0, "Opener")).unwrap();
    let mut a = Client::start(cfg(1, "First")).unwrap();
    let mut b = Client::start(cfg(2, "Second")).unwrap();
    let _events = (
        opener.events().unwrap(),
        a.events().unwrap(),
        b.events().unwrap(),
    );
    opener.create_mesh_on_relays("home").unwrap();
    for c in [&a, &b] {
        let joiner = {
            let c = c.clone();
            let inviter = opener.npub().to_string();
            std::thread::spawn(move || c.join(&inviter, T))
        };
        wait_for("the join request", || {
            opener
                .join_requests()
                .iter()
                .any(|r| r.npub == c.npub())
                .then_some(())
        });
        opener.invite(c.npub()).unwrap();
        joiner.join().unwrap().unwrap();
    }
    a.add_service(Service::local(
        "photos",
        http_server("first"),
        ServiceKind::Web,
    ))
    .unwrap();
    b.add_service(Service::local(
        "photos",
        http_server("second"),
        ServiceKind::Web,
    ))
    .unwrap();
    for (c, dir) in [(&opener, "sh-o"), (&a, "sh-a"), (&b, "sh-b")] {
        c.up(tmp(dir), None).unwrap();
    }
    wait_for("both hosts' services", || {
        (opener
            .mesh_services()
            .iter()
            .filter(|m| m.service.name == "photos" && !m.this_device)
            .count()
            == 2)
            .then_some(())
    });

    let host = |c: &Client| SharedHost {
        npub: c.npub().to_string(),
        service: "photos".into(),
    };
    assert!(opener.shared_url("photos").is_none(), "not saved yet");
    assert!(
        opener
            .set_shared_service(SharedService {
                name: "photos".into(),
                hosts: vec![]
            })
            .is_err(),
        "a shared name needs a host"
    );
    opener
        .set_shared_service(SharedService {
            name: "photos".into(),
            hosts: vec![host(&a), host(&b)],
        })
        .unwrap();
    assert_eq!(opener.shared_services().len(), 1);
    let at = url_host(&opener.shared_url("photos").unwrap()).to_string();
    let port = opener.proxy_port().unwrap();
    assert!(at.starts_with("photos.shared.localhost:"), "{at}");
    let served_by = || {
        let (code, _, body) = get(port, &at, "");
        assert_eq!(code, 200, "{body}");
        body.split_whitespace()
            .next()
            .unwrap_or_default()
            .to_string()
    };

    assert_eq!(
        wait_for("the first host", || Some(served_by())
            .filter(|b| b == "first")),
        "first"
    );
    assert_eq!(opener.shared_host("photos"), Some(host(&a)));
    // The Host the service gets is the shared name, unchanged.
    assert!(get(port, &at, "").2.ends_with(&format!("host={at}")));
    // Hosts share the origin, so none may register a service worker.
    assert_eq!(get(port, &at, "Service-Worker: script\r\n").0, 403);

    // A browser is told to remember the host it is with.
    let load = "Sec-Fetch-Mode: navigate\r\nSec-Fetch-Dest: document\r\n";
    let mark = |headers: &str| {
        let at = headers.find("noscat-host=")?;
        headers[at..].split(';').next().map(str::to_string)
    };
    let page = |mark: &str| get(port, &at, &format!("{load}Cookie: {mark}\r\n")).1;
    let first = mark(&get(port, &at, load).1).expect("marked at the first page");
    assert_eq!(mark(&page(&first)), None, "once");

    // The first stops letting the opener in: the next connection goes to
    // the second, and stays there when the first is back.
    a.set_service_access("photos", &ServiceAccess::Nobody)
        .unwrap();
    assert_eq!(served_by(), "second");
    assert_eq!(opener.shared_host("photos"), Some(host(&b)));
    // Its first page there has it forget what the first host left.
    let headers = page(&first);
    assert!(
        headers.contains("Clear-Site-Data: \"cache\", \"storage\""),
        "{headers}"
    );
    let second = mark(&headers).expect("marked again");
    assert_ne!(first, second);
    assert!(!page(&second).contains("Clear-Site-Data"), "once");
    a.set_service_access("photos", &ServiceAccess::Everyone)
        .unwrap();
    assert_eq!(
        served_by(),
        "second",
        "it stays with the host that answered"
    );

    // No host answers: an error page names each.
    a.set_service_access("photos", &ServiceAccess::Nobody)
        .unwrap();
    b.set_service_access("photos", &ServiceAccess::Nobody)
        .unwrap();
    let (code, _, body) = get(port, &at, "");
    assert_eq!(code, 502, "{body}");
    assert!(body.contains("First") && body.contains("Second"), "{body}");
    assert_eq!(
        get(port, "nothing.shared.localhost", "").0,
        404,
        "an unknown shared name"
    );

    // The second goes away for good: after a while without an answer the
    // first, which is back, serves.
    b.set_service_access("photos", &ServiceAccess::Everyone)
        .unwrap();
    // An error page until the opener learns that it may.
    wait_for("the second host again", || {
        let (code, _, body) = get(port, &at, "");
        (code == 200 && body.starts_with("second ")).then_some(())
    });
    a.set_service_access("photos", &ServiceAccess::Everyone)
        .unwrap();
    wait_for("the first host's service", || {
        opener
            .mesh_services()
            .iter()
            .any(|m| m.service.name == "photos" && m.npub == a.npub())
            .then_some(())
    });
    drop(b);
    assert_eq!(served_by(), "first");

    assert!(opener.remove_shared_service("photos").unwrap());
    assert_eq!(get(port, &at, "").0, 404);
    drop((opener, a));
    drop(relay);
}
