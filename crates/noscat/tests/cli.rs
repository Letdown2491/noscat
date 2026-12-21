//! The `noscat` binary end to end against an in-process relay: create,
//! join and invite as one-shot commands, then a running `up` that other
//! commands on the same directory go through (members, invite), and
//! chat, send and pipe from the other device.

#[path = "../../noscat-core/tests/common/mod.rs"]
mod common;
use common::mock_relay;

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_noscat");

fn free_udp() -> SocketAddr {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

fn tmp(tag: &str) -> PathBuf {
    // The tests run in parallel threads of one process: a counter keeps
    // their directories apart (the clock alone collided).
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!(
        "noscat-cli-{}-{n}-{}-{tag}",
        std::process::id(),
        rand_u32()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn rand_u32() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos()
}

struct Dev {
    dir: PathBuf,
    listen: SocketAddr,
    npub: String,
}

struct Rig {
    relay: String,
    peers: Vec<String>,
}

impl Rig {
    fn cmd(&self, d: &Dev, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.arg("--dir").arg(&d.dir);
        if !self.relay.is_empty() {
            c.args(["--relay", &self.relay]);
        }
        c.args([
            "--listen",
            &d.listen.to_string(),
            "--no-lan",
            "--stun",
            "stun:127.0.0.1:9",
            "--proxy-port",
            "0",
        ]);
        for p in &self.peers {
            c.args(["--peer", p]);
        }
        // NOSCAT_TEST_LOG sets every device's RUST_LOG (to debug a failure).
        let log = std::env::var("NOSCAT_TEST_LOG").unwrap_or_else(|_| "warn".into());
        c.args(args)
            .env_remove("NOSCAT_IDENTITY")
            .env("RUST_LOG", log);
        c
    }

    fn ok(&self, d: &Dev, args: &[&str]) -> String {
        let out = self.cmd(d, args).output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "noscat {args:?} failed\nstdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        stdout + &String::from_utf8_lossy(&out.stderr)
    }
}

fn id(dir: &Path) -> String {
    let out = Command::new(BIN)
        .arg("--dir")
        .arg(dir)
        .arg("id")
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .last()
        .unwrap()
        .trim()
        .to_string()
}

/// A command whose reader is gone before it writes (as after `| head -1`)
/// drops its output instead of panicking, on stdout and on stderr (where
/// `id` prints its QR code).
#[test]
fn a_closed_pipe_is_no_panic() {
    let dir = tmp("pipe");
    id(&dir);
    let closed = || {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        Stdio::from(writer)
    };
    let cmd = |args: &[&str]| {
        let mut c = Command::new(BIN);
        c.arg("--dir").arg(&dir);
        c.args([
            "--relay",
            "ws://127.0.0.1:9",
            "--listen",
            &free_udp().to_string(),
            "--no-lan",
            "--stun",
            "stun:127.0.0.1:9",
        ]);
        c.args(args).env_remove("NOSCAT_IDENTITY");
        c
    };
    for args in [&["id"][..], &["completions", "bash"], &["mesh", "members"]] {
        let out = cmd(args)
            .stdout(closed())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
            .wait_with_output()
            .unwrap();
        // A panic in a task can leave the exit status at 0.
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success() && !err.contains("panicked"),
            "{args:?}: {}\n{err}",
            out.status
        );
    }
    let out = cmd(&["id"])
        .stdout(Stdio::piped())
        .stderr(closed())
        .spawn()
        .unwrap()
        .wait_with_output()
        .unwrap();
    assert!(out.status.success(), "stderr closed: {}", out.status);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("npub1"),
        "stdout still works"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

fn echo() -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            std::thread::spawn(move || {
                let mut s = s;
                let mut buf = [0u8; 4096];
                while let Ok(n) = s.read(&mut buf) {
                    if n == 0 || s.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            });
        }
    });
    addr
}

/// Collect a child's stdout and stderr lines into a shared log.
fn capture(child: &mut Child) -> std::sync::Arc<std::sync::Mutex<String>> {
    let log = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    for r in [
        Box::new(child.stdout.take().unwrap()) as Box<dyn std::io::Read + Send>,
        Box::new(child.stderr.take().unwrap()),
    ] {
        let log = log.clone();
        std::thread::spawn(move || {
            for l in BufReader::new(r).lines().map_while(Result::ok) {
                log.lock().unwrap().push_str(&(l + "\n"));
            }
        });
    }
    log
}

/// Prints a running device's log if the test fails while it is held: a
/// failing command shows only its own side.
struct ShowOnFailure(&'static str, std::sync::Arc<std::sync::Mutex<String>>);

impl Drop for ShowOnFailure {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!(
                "--- {}'s log:\n{}",
                self.0,
                self.1.lock().unwrap_or_else(|p| p.into_inner())
            );
        }
    }
}

fn wait_for(log: &std::sync::Mutex<String>, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !log.lock().unwrap().contains(what) {
        assert!(
            Instant::now() < deadline,
            "never saw {what:?} in:\n{}",
            log.lock().unwrap()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn cli_end_to_end() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let relay = rt.block_on(mock_relay());
    let url = rt.block_on(relay.url()).to_string();

    let (da, db) = (tmp("a"), tmp("b"));
    let a = Dev {
        npub: id(&da),
        dir: da,
        listen: free_udp(),
    };
    let b = Dev {
        npub: id(&db),
        dir: db,
        listen: free_udp(),
    };
    let rig = Rig {
        relay: url,
        peers: vec![
            format!("{}@{}", a.npub, a.listen),
            format!("{}@{}", b.npub, b.listen),
        ],
    };

    // One-shot mesh commands, each starting and stopping its device.
    rig.ok(&a, &["mesh", "create", "home", "--on-relays"]);
    let join = rig
        .cmd(&b, &["mesh", "join", &a.npub, "--timeout", "60"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // `mesh requests` (not in a terminal, so it only lists) shows B once
    // B has asked; B published its key package before asking.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let out = rig
            .cmd(&a, &["mesh", "requests"])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "mesh requests failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        if String::from_utf8_lossy(&out.stdout).contains(&b.npub) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "B's join request never showed in `mesh requests`"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    rig.ok(&a, &["mesh", "invite", &b.npub]);
    let joined = join.wait_with_output().unwrap();
    assert!(
        joined.status.success(),
        "join failed: {}",
        String::from_utf8_lossy(&joined.stderr)
    );

    // A runs; commands on A's directory go through it.
    let inbox = tmp("inbox");
    let svc = echo();
    let mut up = rig
        .cmd(
            &a,
            &[
                "up",
                "--out",
                inbox.to_str().unwrap(),
                "--to",
                &svc.to_string(),
            ],
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let log = capture(&mut up);
    let _show = ShowOnFailure("A", log.clone());
    wait_for(&log, "up as");
    let members = rig.ok(&a, &["mesh", "members"]);
    assert!(members.contains("2 member(s)"), "{members}");
    assert!(
        rig.cmd(&a, &["up"]).output().unwrap().status.code() != Some(0),
        "a second up must fail"
    );

    // Named services, through the running `up`.
    let added = rig.ok(&a, &["expose", "add", "site", "18080"]);
    assert!(added.contains("members now see site"), "{added}");
    rig.ok(&a, &["expose", "add", "db", "15432", "--tcp"]);
    assert!(
        !rig.cmd(&a, &["expose", "add", "Bad Name", "1"])
            .output()
            .unwrap()
            .status
            .success(),
        "a bad name is refused"
    );
    let listed = rig.ok(&a, &["expose", "list"]);
    assert!(
        listed.contains("site")
            && listed.contains("18080")
            && listed.contains("db")
            && listed.contains("tcp"),
        "{listed}"
    );
    let removed = rig.ok(&a, &["expose", "remove", "db"]);
    assert!(removed.contains("removed db"), "{removed}");
    assert!(
        !rig.cmd(&a, &["expose", "remove", "db"])
            .output()
            .unwrap()
            .status
            .success(),
        "removing twice fails"
    );

    // Each service has a rule of its own, and a member can be blocked.
    let added = rig.ok(&a, &["expose", "add", "db", "15432", "--tcp", "--nobody"]);
    assert!(added.contains("for nobody"), "{added}");
    let chose = rig.ok(&a, &["expose", "allow", "db", &b.npub]);
    assert!(
        chose.contains("db: for ") && !chose.contains("nobody"),
        "{chose}"
    );
    assert!(
        rig.ok(&a, &["expose", "list"]).contains("for everyone"),
        "site keeps everyone"
    );
    let ruled = rig.ok(&a, &["expose", "rule", "db", "everyone"]);
    assert!(ruled.contains("for everyone"), "{ruled}");
    assert!(
        !rig.cmd(&a, &["expose", "deny", "db", &b.npub])
            .output()
            .unwrap()
            .status
            .success(),
        "everyone has no list to take a device off"
    );
    assert!(
        !rig.cmd(&a, &["expose", "add", "x", "1", "--everyone", "--nobody"])
            .output()
            .unwrap()
            .status
            .success()
    );
    rig.ok(&a, &["access", "block", &b.npub]);
    assert!(
        rig.ok(&a, &["access"]).contains("blocked"),
        "the block is listed"
    );
    rig.ok(&a, &["access", "unblock", &b.npub]);
    assert!(!rig.ok(&a, &["access"]).contains("blocked"));
    rig.ok(&a, &["expose", "remove", "db"]);

    // A device on the network: a private address only, nobody until chosen.
    let lan = rig.ok(&a, &["expose", "add", "printer", "192.168.1.50:80"]);
    assert!(
        lan.contains("192.168.1.50:80 on this device's network") && lan.contains("none yet"),
        "{lan}"
    );
    assert!(
        rig.ok(&a, &["expose", "list"])
            .contains("192.168.1.50:80 on the network")
    );
    for bad in ["8.8.8.8:80", "127.0.0.1:80", "printer.lan:80"] {
        assert!(
            !rig.cmd(&a, &["expose", "add", "out", bad])
                .output()
                .unwrap()
                .status
                .success(),
            "{bad} is refused"
        );
    }
    rig.ok(&a, &["expose", "remove", "printer"]);

    // Suggestions: a port this test listens on is offered, with the
    // command that shares it.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let suggested = rig.ok(&a, &["expose", "suggest"]);
    assert!(
        suggested.contains(&format!(" {port}")) && suggested.contains("noscat expose add"),
        "{suggested}"
    );
    drop(listener);

    // Shared names: saved with their hosts in order, listed, forgotten.
    let host = format!("web@{}", b.npub);
    assert!(
        !rig.cmd(&a, &["shared", "add", "photos", "web"])
            .output()
            .unwrap()
            .status
            .success(),
        "SERVICE@DEVICE"
    );
    let added = rig.ok(&a, &["shared", "add", "photos", &host]);
    assert!(added.contains("photos.shared.localhost"), "{added}");
    let listed = rig.ok(&a, &["shared", "list"]);
    assert!(
        listed.contains("photos: http://photos.shared.localhost:") && listed.contains("1. web on"),
        "{listed}"
    );
    assert!(
        rig.ok(&a, &["shared", "remove", "photos"])
            .contains("forgot photos")
    );
    assert!(rig.ok(&a, &["shared", "list"]).contains("no shared names"));

    // B (not running) sends to A.
    let said = rig.ok(&b, &["chat", &a.npub, "hello", "from", "b"]);
    assert!(said.contains("delivered"), "{said}");
    wait_for(&log, "hello from b");

    let src = tmp("src").join("data.bin");
    let body: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&src, &body).unwrap();
    rig.ok(&b, &["send", src.to_str().unwrap(), &a.npub]);
    assert_eq!(std::fs::read(inbox.join("data.bin")).unwrap(), body);

    // Netcat: B's stdio to A's default service (the echo).
    let mut pipe = rig
        .cmd(&b, &["pipe", &a.npub])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    pipe.stdin
        .take()
        .unwrap()
        .write_all(b"ping over noscat\n")
        .unwrap();
    let out = pipe.wait_with_output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "ping over noscat\n",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let _ = up.kill();
    let _ = up.wait();
    drop(relay);
}

#[test]
fn up_accept_joins() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let relay = rt.block_on(mock_relay());
    let url = rt.block_on(relay.url()).to_string();

    let (da, dc) = (tmp("a"), tmp("c"));
    let a = Dev {
        npub: id(&da),
        dir: da,
        listen: free_udp(),
    };
    let c = Dev {
        npub: id(&dc),
        dir: dc,
        listen: free_udp(),
    };
    let rig = Rig {
        relay: url,
        peers: vec![
            format!("{}@{}", a.npub, a.listen),
            format!("{}@{}", c.npub, c.listen),
        ],
    };

    rig.ok(&a, &["mesh", "create", "home", "--on-relays"]);
    let mut up = rig
        .cmd(
            &a,
            &[
                "up",
                "--accept-joins",
                "--out",
                tmp("inbox").to_str().unwrap(),
            ],
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let log = capture(&mut up);
    wait_for(&log, "accepting joins");

    // C asks; nobody types `invite`.
    let joined = rig.ok(&c, &["mesh", "join", &a.npub, "--timeout", "60"]);
    assert!(joined.contains("home"), "{joined}");
    wait_for(&log, "invited");
    let members = rig.ok(&a, &["mesh", "members"]);
    assert!(members.contains("2 member(s)"), "{members}");

    // The control channel refuses a request without the right token, and
    // stays up for the next one.
    let file: serde_json::Value =
        serde_json::from_slice(&std::fs::read(a.dir.join("control.json")).unwrap()).unwrap();
    let port = u16::try_from(file["port"].as_u64().unwrap()).unwrap();
    let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    c.write_all(b"{\"token\":\"not-it\",\"op\":{\"op\":\"members\"}}\n")
        .unwrap();
    let mut reply = String::new();
    BufReader::new(&c).read_line(&mut reply).unwrap();
    assert!(reply.contains("bad token"), "{reply}");
    assert!(rig.ok(&a, &["mesh", "members"]).contains("2 member(s)"));

    let _ = up.kill();
    let _ = up.wait();
    drop(relay);
}

/// The way the help text tells it, with nothing but the two devices: create,
/// qr, join there, requests, invite.
#[test]
fn a_mesh_without_relays_by_the_book() {
    let (da, db) = (tmp("a"), tmp("b"));
    let a = Dev {
        npub: id(&da),
        dir: da,
        listen: free_udp(),
    };
    let b = Dev {
        npub: id(&db),
        dir: db,
        listen: free_udp(),
    };
    let rig = Rig {
        relay: String::new(),
        peers: vec![
            format!("{}@{}", a.npub, a.listen),
            format!("{}@{}", b.npub, b.listen),
        ],
    };
    rig.ok(&a, &["mesh", "create", "home"]);
    let mut up = rig
        .cmd(&a, &["up", "--out", tmp("inbox").to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let log = capture(&mut up);
    wait_for(&log, "Ctrl-C to quit");
    let qr = rig.ok(&a, &["mesh", "qr"]);
    let code = qr
        .lines()
        .find(|l| l.starts_with("noscat:npub"))
        .expect("a pairing code")
        .to_string();
    assert!(code.contains(".noscat"), "{code}");
    let mut join = rig
        .cmd(&b, &["mesh", "join", &code, "--timeout", "60"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let joining = capture(&mut join);
    wait_for(&log, "asks to join with code");
    let shown = noscat_client::pairing_code(&b.npub, &code).unwrap();
    wait_for(&joining, &shown);
    let asking = rig.ok(&a, &["mesh", "requests"]);
    assert!(
        asking.contains(&b.npub) && asking.contains(&shown),
        "{asking}"
    );
    rig.ok(&a, &["mesh", "invite", &b.npub]);
    assert!(join.wait().unwrap().success());
    assert!(rig.ok(&b, &["mesh", "members"]).contains("2 member(s)"));
    let _ = up.kill();
    let _ = up.wait();
}

/// A device started for one command (here a join nobody answers; at boot,
/// a relay's `MEMBERS_COMMAND`) holds the directory: `up` waits for it
/// instead of exiting, and a second `up` still fails at once.
#[test]
fn up_waits_for_a_command_holding_the_directory() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let relay = rt.block_on(mock_relay());
    let url = rt.block_on(relay.url()).to_string();
    let (da, dx) = (tmp("a"), tmp("x"));
    let a = Dev {
        npub: id(&da),
        dir: da,
        listen: free_udp(),
    };
    let nobody = id(&dx);
    let rig = Rig {
        relay: url,
        peers: vec![],
    };

    let mut join = rig
        .cmd(&a, &["mesh", "join", &nobody, "--timeout", "8"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // The join's device is up once its control channel is.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !a.dir.join("control.json").exists() {
        assert!(Instant::now() < deadline, "the join never started");
        std::thread::sleep(Duration::from_millis(100));
    }

    let started = Instant::now();
    let mut up = rig
        .cmd(&a, &["up", "--out", tmp("inbox").to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let log = capture(&mut up);
    let _show = ShowOnFailure("up", log.clone());
    wait_for(&log, "waiting for another noscat command");
    wait_for(&log, "not in a mesh yet");
    assert!(
        started.elapsed() >= Duration::from_secs(2),
        "up started while the join held the directory"
    );
    let _ = join.wait();
    assert!(up.try_wait().unwrap().is_none(), "up exited");

    // A second long-running device fails at once, not after the wait.
    let t = Instant::now();
    let out = rig.cmd(&a, &["up"]).output().unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("already running"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        t.elapsed() < Duration::from_secs(15),
        "took {:?}",
        t.elapsed()
    );
    // A one-off command goes through the running device.
    let members = rig.ok(&a, &["mesh", "members"]);
    assert!(!members.is_empty());

    let _ = up.kill();
    let _ = up.wait();
    drop(relay);
}

/// A stopped `up` tells the members it is linked to, so they accept its next
/// start at once. Killed without a word, it waits about 15 s.
#[cfg(unix)]
#[test]
fn a_stopped_device_is_back_at_once() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let relay = rt.block_on(mock_relay());
    let url = rt.block_on(relay.url()).to_string();
    let (da, db) = (tmp("a"), tmp("b"));
    let a = Dev {
        npub: id(&da),
        dir: da,
        listen: free_udp(),
    };
    let b = Dev {
        npub: id(&db),
        dir: db,
        listen: free_udp(),
    };
    let rig = Rig {
        relay: url,
        peers: vec![
            format!("{}@{}", a.npub, a.listen),
            format!("{}@{}", b.npub, b.listen),
        ],
    };
    let up = |d: &Dev| {
        let mut c = rig
            .cmd(d, &["up", "--out", tmp("inbox").to_str().unwrap()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let log = capture(&mut c);
        (c, log)
    };
    let (mut ua, la) = up(&a);
    wait_for(&la, "not in a mesh yet");
    rig.ok(&a, &["mesh", "create", "home", "--on-relays"]);
    let (mut ub, lb) = up(&b);
    wait_for(&lb, "not in a mesh yet");
    let mut join = rig
        .cmd(&b, &["mesh", "join", &a.npub, "--timeout", "30"])
        .spawn()
        .unwrap();
    rig.ok(&a, &["mesh", "invite", &b.npub]);
    assert!(join.wait().unwrap().success());
    wait_for(&lb, "connected to");

    assert!(
        Command::new("kill")
            .arg(ub.id().to_string())
            .status()
            .unwrap()
            .success()
    );
    let code = ub.wait().unwrap();
    assert!(code.success(), "stopped with {code}");
    let t = Instant::now();
    let (mut ub, lb) = up(&b);
    wait_for(&lb, "Ctrl-C to quit");
    while !rig.ok(&b, &["mesh", "members"]).contains(", connected") {
        assert!(t.elapsed() < Duration::from_secs(40), "never linked again");
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(
        t.elapsed() < Duration::from_secs(10),
        "back after {:?}",
        t.elapsed()
    );

    for c in [&mut ua, &mut ub] {
        let _ = c.kill();
        let _ = c.wait();
    }
    drop(relay);
}
