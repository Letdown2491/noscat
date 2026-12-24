//! One process per device: the one running it serves this loopback
//! control channel, and every other `noscat` command on the same state
//! directory runs through it.
//!
//! `<dir>/control.json` (owner-only) holds the port and a random token.
//! A request is one JSON line `{"token", "op"}`; replies are JSON lines
//! ending with `done` or `error`. `pipe` switches the connection to raw
//! bytes after its `done`.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use noscat_client::{Client, Event};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc};

const FILE: &str = "control.json";
const TEXT_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Serialize, Deserialize)]
struct ControlFile {
    port: u16,
    token: String,
    /// Written by the long-running device (`up`, `expose`, `serve`); a
    /// device started for one command leaves it false. Missing in files
    /// from before 0.6: false.
    #[serde(default)]
    service: bool,
}

/// What a command asks the device to do.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    Members,
    Create {
        name: String,
        #[serde(default)]
        on_relays: bool,
    },
    Invite {
        target: String,
    },
    Join {
        inviter: String,
        timeout_secs: u64,
    },
    Remove {
        target: String,
    },
    Leave {
        timeout_secs: u64,
        force: bool,
    },
    Send {
        path: PathBuf,
        target: String,
    },
    Text {
        target: String,
        text: String,
        clipboard: bool,
    },
    Forward {
        target: String,
        local: SocketAddr,
        remote_port: u16,
        #[serde(default)]
        service: Option<String>,
    },
    Pipe {
        target: String,
    },
    /// Open a terminal on a member; the connection then carries terminal
    /// frames (like `Pipe`, after `done`).
    Shell {
        target: String,
        cols: u16,
        rows: u16,
        term: String,
    },
    /// Terminal sessions open here, or end one.
    Sessions {
        end: Option<u64>,
    },
    Rename {
        name: String,
    },
    /// List the mesh's relays, or add and remove some.
    Relays {
        add: Vec<String>,
        remove: Vec<String>,
    },
    /// Access rules and recent requests.
    Access,
    /// Set a member's (or with `everyone`, the default) rule for a group,
    /// or with `once`, answer one request only.
    SetAccess {
        who: String,
        group: String,
        rule: String,
        once: bool,
    },
    /// Drop a member's own access rules.
    ResetAccess {
        who: String,
    },
    /// Block or unblock a member.
    Block {
        who: String,
        blocked: bool,
    },
    /// List the mesh's STUN servers, or add and remove some.
    Stun {
        add: Vec<String>,
        remove: Vec<String>,
    },
    Private {
        private: bool,
    },
    Qr,
    /// Devices that asked to join and are not members yet.
    Requests,
    /// This device's services, then every member's with its URL.
    Services,
    /// Save a name served by backup hosts (`SERVICE@DEVICE`, in order).
    SharedAdd {
        name: String,
        hosts: Vec<String>,
    },
    SharedList,
    SharedRemove {
        name: String,
    },
    /// Services this computer (and with `network`, its network) could
    /// share.
    Suggest {
        all: bool,
        network: bool,
    },
    /// Save a service (a name again replaces it), with who may use it:
    /// `everyone`, `chosen` (the `allow` members) or `nobody`; `None` keeps
    /// a saved service's rule and gives a new one everyone.
    ServiceAdd {
        name: String,
        port: u16,
        /// A LAN device's address; none for this device.
        #[serde(default)]
        host: Option<std::net::IpAddr>,
        tcp: bool,
        rule: Option<RuleKind>,
        allow: Vec<String>,
    },
    ServiceRemove {
        name: String,
    },
    /// Add a member to a service's chosen devices, or take it off.
    ServiceChoose {
        name: String,
        who: String,
        allow: bool,
    },
    /// Set a service's rule (`chosen` keeps the chosen devices).
    ServiceRule {
        name: String,
        rule: RuleKind,
    },
    /// A quick expose of a local port, until the command ends.
    ExposePort {
        port: u16,
    },
}

/// A service's rule as the CLI names it. On the wire it is the same word
/// it always was (`"everyone"`), so a `noscat up` from before reads it.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum RuleKind {
    Everyone,
    Chosen,
    Nobody,
}

#[derive(Serialize, Deserialize)]
struct Request {
    token: String,
    op: Op,
}

/// A join request as `mesh requests` shows it.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct RequestRow {
    pub npub: String,
    pub name: Option<String>,
    #[serde(default)]
    pub code: String,
    pub age_secs: u64,
}

/// A member row as `mesh members` prints it.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Row {
    pub npub: String,
    pub name: Option<String>,
    pub this_device: bool,
    pub online: bool,
    pub last_seen_secs: Option<u64>,
    #[serde(default)]
    pub reachable: bool,
    /// A member on another network got through to it.
    #[serde(default)]
    pub reached: bool,
    /// Data can flow to it right now (see `noscat_client::Member`).
    #[serde(default)]
    pub connected: bool,
    /// Whether it has shown up since it was added.
    #[serde(default)]
    pub state: RowState,
}

/// `noscat_client::MemberState` on the control channel.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RowState {
    #[default]
    Active,
    Pending,
    NeverJoined,
}

impl From<noscat_client::MemberState> for RowState {
    fn from(s: noscat_client::MemberState) -> Self {
        match s {
            noscat_client::MemberState::Active => Self::Active,
            noscat_client::MemberState::Pending => Self::Pending,
            noscat_client::MemberState::NeverJoined => Self::NeverJoined,
        }
    }
}

/// One reply line.
#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Reply {
    Line {
        text: String,
    },
    Members {
        mesh: Option<String>,
        members: Vec<Row>,
    },
    /// This device's pairing URI, to show as a QR.
    Qr {
        uri: String,
    },
    /// Pending join requests, oldest first.
    Requests {
        requests: Vec<RequestRow>,
    },
    Done,
    Error {
        error: String,
    },
}

/// The running device as commands see it.
#[derive(Clone)]
pub struct Ctx {
    pub client: Client,
    pub events: broadcast::Sender<Event>,
    /// When the device started.
    pub since: std::time::Instant,
}

/// How long a device that joins may take to be heard: it calls every few
/// seconds, and again less often.
const HEAR_REQUESTS: Duration = Duration::from_secs(15);

impl Ctx {
    /// Wrap a started client: its events go to a broadcast every waiter
    /// and printer subscribes to.
    pub fn new(mut client: Client) -> Self {
        let (events, _) = broadcast::channel(1024);
        if let Some(rx) = client.events() {
            let tx = events.clone();
            std::thread::spawn(move || {
                for ev in rx {
                    let _ = tx.send(ev);
                }
            });
        }
        Self {
            client,
            events,
            since: std::time::Instant::now(),
        }
    }

    /// Run a blocking client call off the async threads (the client owns
    /// its own runtime and blocks on it).
    async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Client) -> Result<T, noscat_client::ClientError> + Send + 'static,
    ) -> Result<T, String> {
        let c = self.client.clone();
        tokio::task::spawn_blocking(move || f(&c))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())
    }
}

fn npub_of(target: &str) -> Result<String, String> {
    let pk = noscat_client::parse_pairing_target(target)?;
    Ok(noscat_core::npub(&pk))
}

fn line(out: &mpsc::UnboundedSender<Reply>, text: impl Into<String>) {
    let _ = out.send(Reply::Line { text: text.into() });
}

/// Do `op` on the device, narrating to `out`. `stop` ends long-running
/// ops (a forward) when the asker goes away. Not for `Pipe`.
pub async fn exec(
    ctx: &Ctx,
    op: Op,
    out: &mpsc::UnboundedSender<Reply>,
    stop: impl std::future::Future<Output = ()>,
) -> Result<(), String> {
    match op {
        Op::Members => {
            let (mesh, members) = ctx.blocking(|c| Ok((c.mesh_name(), c.members()))).await?;
            let members = members
                .into_iter()
                .map(|m| Row {
                    npub: m.npub,
                    name: m.name,
                    this_device: m.this_device,
                    online: m.online,
                    last_seen_secs: m.last_seen_secs,
                    reachable: m.reachable,
                    reached: m.reached,
                    connected: m.connected,
                    state: m.state.into(),
                })
                .collect();
            let _ = out.send(Reply::Members { mesh, members });
        }
        Op::Create { name, on_relays } => {
            let n = name.clone();
            ctx.blocking(move |c| {
                if on_relays {
                    c.create_mesh_on_relays(&n)
                } else {
                    c.create_mesh(&n)
                }
            })
            .await?;
            line(out, format!("mesh {name:?} created"));
            if !on_relays {
                let code = ctx.blocking(|c| Ok(c.open_pairing())).await?;
                line(
                    out,
                    format!(
                        "add a device: scan `noscat mesh qr` on it, or run there: noscat mesh join '{code}'"
                    ),
                );
            }
        }
        Op::Invite { target } => {
            let t = target.clone();
            let invited = ctx.blocking(move |c| c.invite(&t)).await?;
            line(
                out,
                crate::ui::invited_line(&target, invited.welcome_accepted),
            );
        }
        Op::Join {
            inviter,
            timeout_secs,
        } => {
            line(out, format!("waiting up to {timeout_secs}s to be let in"));
            let i = inviter.clone();
            ctx.blocking(move |c| c.join(&i, Duration::from_secs(timeout_secs)))
                .await?;
            let name = ctx
                .blocking(|c| Ok(c.mesh_name()))
                .await?
                .unwrap_or_default();
            line(out, format!("joined mesh {name:?}"));
        }
        Op::Remove { target } => {
            let t = target.clone();
            ctx.blocking(move |c| c.remove(&t)).await?;
            line(out, format!("removed {target}"));
        }
        Op::Relays { add, remove } => {
            let (member, status) = ctx
                .blocking(|c| Ok((c.in_mesh(), c.relay_status())))
                .await?;
            if !member {
                return Err("not in a mesh".into());
            }
            if !add.is_empty() || !remove.is_empty() {
                let norm = |r: &String| r.trim().trim_end_matches('/').to_string();
                let gone: Vec<String> = remove.iter().map(norm).collect();
                let mut next: Vec<String> = status
                    .outside
                    .iter()
                    .map(norm)
                    .filter(|r| !gone.contains(r))
                    .collect();
                next.extend(add.iter().map(norm));
                if next.is_empty() && !status.built_in {
                    return Err(
                        "a mesh needs at least one relay until its devices are its relays".into(),
                    );
                }
                ctx.blocking(move |c| c.set_mesh_relays(&next)).await?;
            }
            let (status, private, members) = ctx
                .blocking(|c| Ok((c.relay_status(), c.is_private(), c.members())))
                .await?;
            for l in crate::ui::relay_lines(&status, private, &members) {
                line(out, l);
            }
            // Looking costs seconds: only when there is something to say.
            if members.iter().filter(|m| m.reached).count() < 2 && members.len() > 1 {
                let here = ctx.blocking(|c| Ok(c.own_address())).await?;
                for l in crate::ui::reachable_lines(&members, &here) {
                    line(out, l);
                }
            }
        }
        Op::Access => {
            let (defaults, devices, requests, members, blocked) = ctx
                .blocking(|c| {
                    Ok((
                        c.access_defaults(),
                        c.access_devices(),
                        c.access_requests(),
                        c.members(),
                        c.blocked(),
                    ))
                })
                .await?;
            let rules = |r: noscat_client::AccessRules| {
                format!(
                    "send {}, services {}, control {}, screen {}, screen-control {}",
                    r.send.name(),
                    r.services.name(),
                    r.control.name(),
                    r.screen.name(),
                    r.screen_control.name()
                )
            };
            line(out, format!("everyone: {}", rules(defaults)));
            for (npub, own) in devices {
                let own: Vec<String> = own
                    .iter()
                    .map(|(g, r)| format!("{} {}", g.name(), r.name()))
                    .collect();
                line(
                    out,
                    format!("{}: {}", crate::ui::label(&members, &npub), own.join(", ")),
                );
            }
            for npub in &blocked {
                line(
                    out,
                    format!(
                        "{}: blocked (`noscat access unblock` lifts it)",
                        crate::ui::label(&members, npub)
                    ),
                );
            }
            if !requests.is_empty() {
                line(out, "recent requests:");
            }
            for r in requests {
                use noscat_client::AccessOutcome as O;
                let what = match r.outcome {
                    O::Waiting => "waiting: `noscat allow` or `noscat deny` answers",
                    O::Allowed => "allowed",
                    O::Denied => "refused",
                    O::TimedOut => "not answered in time, refused",
                    O::NoOneToAsk => "refused: no app here to ask; allow it ahead of time",
                };
                let when = if r.age_secs < 5 {
                    "now".to_string()
                } else {
                    format!("{} ago", crate::ui::age(r.age_secs))
                };
                line(
                    out,
                    format!(
                        "  {when}  {}  {}: {what}",
                        crate::ui::label(&members, &r.peer),
                        r.group.name()
                    ),
                );
            }
        }
        Op::SetAccess {
            who,
            group,
            rule,
            once,
        } => {
            use noscat_client::{AccessGroup, AccessRule};
            let g = AccessGroup::parse(&group)
                .ok_or_else(|| format!("unknown access group {group:?}"))?;
            let r = match rule.as_str() {
                "allow" => AccessRule::Allow,
                "deny" => AccessRule::Deny,
                "ask" => AccessRule::Ask,
                _ => return Err(format!("unknown rule {rule:?}")),
            };
            if r == AccessRule::Ask && !g.can_ask() {
                return Err("send and services cannot ask; allow or deny them".into());
            }
            if who.trim().eq_ignore_ascii_case("everyone") {
                if once {
                    return Err("--once needs a member, not everyone".into());
                }
                ctx.blocking(move |c| c.set_access(None, g, Some(r)))
                    .await?;
                line(out, format!("everyone: {} {}", g.name(), r.name()));
                return Ok(());
            }
            let members = ctx.blocking(|c| Ok(c.members())).await?;
            let npub = crate::ui::resolve(&members, &who)?;
            let name = crate::ui::label(&members, &npub);
            if once {
                let n = npub.clone();
                match r {
                    AccessRule::Allow => {
                        ctx.blocking(move |c| c.allow_once(&n, g)).await?;
                        line(
                            out,
                            format!(
                                "allowed {name} one {} request (the waiting one, or its next)",
                                g.name()
                            ),
                        );
                    }
                    AccessRule::Deny => {
                        let was = ctx
                            .blocking(move |c| c.answer_waiting(&n, g, false))
                            .await?;
                        line(
                            out,
                            if was {
                                format!("refused {name}'s waiting {} request", g.name())
                            } else {
                                format!("nothing from {name} was waiting")
                            },
                        );
                    }
                    AccessRule::Ask => return Err("--once is for allow and deny".into()),
                }
                return Ok(());
            }
            let n = npub.clone();
            ctx.blocking(move |c| {
                c.set_access(Some(&n), g, Some(r))?;
                // The new rule also answers a request waiting right now.
                if r != AccessRule::Ask {
                    c.answer_waiting(&n, g, r == AccessRule::Allow)?;
                }
                Ok(())
            })
            .await?;
            line(out, format!("{name}: {} {}", g.name(), r.name()));
        }
        Op::ResetAccess { who } => {
            let members = ctx.blocking(|c| Ok(c.members())).await?;
            let npub = crate::ui::resolve(&members, &who)?;
            let n = npub.clone();
            ctx.blocking(move |c| c.reset_access(&n)).await?;
            line(
                out,
                format!(
                    "{}: the defaults apply again",
                    crate::ui::label(&members, &npub)
                ),
            );
        }
        Op::Block { who, blocked } => {
            let members = ctx.blocking(|c| Ok(c.members())).await?;
            let npub = crate::ui::resolve(&members, &who)?;
            let n = npub.clone();
            ctx.blocking(move |c| c.set_blocked(&n, blocked)).await?;
            let name = crate::ui::label(&members, &npub);
            line(
                out,
                if blocked {
                    format!("{name}: blocked, it gets nothing from this device")
                } else {
                    format!("{name}: unblocked, its rules apply again")
                },
            );
        }
        Op::Stun { add, remove } => {
            let in_mesh = ctx.blocking(|c| Ok(c.in_mesh())).await?;
            if !in_mesh {
                return Err("not in a mesh".into());
            }
            if !add.is_empty() || !remove.is_empty() {
                let canon = |s: &String| {
                    noscat_core::marmot::codec::canonical_stun(s)
                        .ok_or_else(|| format!("not an ip:port (no hostnames): {}", s.trim()))
                };
                let gone = remove.iter().map(canon).collect::<Result<Vec<_>, _>>()?;
                let mut next: Vec<String> = ctx.blocking(|c| Ok(c.mesh_stun())).await?;
                next.retain(|s| !gone.contains(s));
                next.extend(add.iter().map(canon).collect::<Result<Vec<_>, _>>()?);
                ctx.blocking(move |c| c.set_mesh_stun(&next)).await?;
            }
            let (stun, private, built_in) = ctx
                .blocking(|c| Ok((c.mesh_stun(), c.is_private(), c.relay_status().built_in)))
                .await?;
            if stun.is_empty() {
                line(
                    out,
                    if built_in {
                        "no mesh STUN servers: devices ask the mesh's reachable devices"
                    } else if private {
                        "no mesh STUN servers: devices of this private mesh use none and connect through the reachable member"
                    } else {
                        "no mesh STUN servers: devices use public STUN servers"
                    },
                );
            } else {
                line(out, "mesh STUN servers:");
                for s in stun {
                    line(out, format!("  {s}"));
                }
            }
        }
        Op::Private { private } => {
            ctx.blocking(move |c| c.set_private(private)).await?;
            if private {
                let relays = ctx.blocking(|c| Ok(c.mesh_relays())).await?;
                line(
                    out,
                    format!(
                        "the mesh is private: its devices now use only {}",
                        relays.join(", ")
                    ),
                );
                line(
                    out,
                    "new devices join by scanning a member's QR (it now names these relays)",
                );
            } else {
                line(
                    out,
                    "the mesh is shared: its devices use their own relays too",
                );
            }
        }
        Op::Requests => {
            let (in_mesh, mut list) = ctx
                .blocking(|c| Ok((c.in_mesh(), c.join_requests())))
                .await?;
            if !in_mesh {
                return Err("not in a mesh".into());
            }
            // A device that just started has not heard who is asking yet.
            while list.is_empty() && ctx.since.elapsed() < HEAR_REQUESTS {
                tokio::time::sleep(Duration::from_millis(500)).await;
                list = ctx.blocking(|c| Ok(c.join_requests())).await?;
            }
            let requests = list
                .into_iter()
                .map(|r| RequestRow {
                    npub: r.npub,
                    name: r.name,
                    code: r.code,
                    age_secs: r.age_secs,
                })
                .collect();
            let _ = out.send(Reply::Requests { requests });
        }
        Op::Qr => {
            let uri = ctx.blocking(|c| Ok(c.open_pairing())).await?;
            let _ = out.send(Reply::Qr { uri });
        }
        Op::Leave { force: true, .. } => {
            ctx.blocking(|c| c.forget_mesh()).await?;
            line(
                out,
                "forgot the mesh; its other devices list this one until you remove it on one of them",
            );
        }
        Op::Leave { timeout_secs, .. } => {
            ctx.blocking(move |c| c.leave(Duration::from_secs(timeout_secs))).await.map_err(|e| {
                if e.contains("can be reached to tell it") { format!("{e}, or forget the mesh without telling anyone (`noscat mesh leave --force`)") } else { e }
            })?;
            line(out, "left the mesh");
        }
        Op::Send { path, target } => {
            let mut rx = ctx.events.subscribe();
            let id = ctx.client.send_file(path.clone(), &target);
            let mut last_tenth = None;
            loop {
                match rx.recv().await {
                    Ok(Event::TransferProgress {
                        id: i, sent, total, ..
                    }) if i == id => {
                        let tenth = (sent * 10).checked_div(total).unwrap_or(10);
                        if last_tenth != Some(tenth) {
                            last_tenth = Some(tenth);
                            line(out, format!("{}% of {}", tenth * 10, path.display()));
                        }
                    }
                    Ok(Event::TransferDone { id: i, peer, .. }) if i == id => {
                        line(out, format!("sent {} to {peer}", path.display()));
                        break;
                    }
                    Ok(Event::TransferFailed { id: i, error, .. }) if i == id => return Err(error),
                    Ok(Event::TransferCancelled { id: i, .. }) if i == id => {
                        return Err("cancelled".into());
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(e) => return Err(e.to_string()),
                }
            }
        }
        Op::Text {
            target,
            text,
            clipboard,
        } => {
            let npub = npub_of(&target)?;
            let mut rx = ctx.events.subscribe();
            if clipboard {
                ctx.client.send_clipboard(&target, &text);
            } else {
                ctx.client.send_chat(&target, &text);
            }
            let wait = async {
                loop {
                    match rx.recv().await {
                        Ok(Event::ChatDelivered { peer }) if peer == npub => return Ok(()),
                        Ok(Event::ChatFailed { peer, error }) if peer == target || peer == npub => {
                            return Err(error);
                        }
                        Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(e) => return Err(e.to_string()),
                    }
                }
            };
            tokio::time::timeout(TEXT_TIMEOUT, wait)
                .await
                .map_err(|_| "no answer from the member".to_string())??;
            line(out, format!("delivered to {npub}"));
        }
        Op::Forward {
            target,
            local,
            remote_port,
            service,
        } => {
            let mut rx = ctx.events.subscribe();
            let (id, to) = if let Some(name) = service {
                let (all, members) = ctx
                    .blocking(|c| Ok((c.mesh_services(), c.members())))
                    .await?;
                let npub = crate::ui::resolve(&members, &target)?;
                let Some(m) = all
                    .into_iter()
                    .find(|m| m.npub == npub && m.service.name == name)
                else {
                    return Err(format!(
                        "{} offers no service named {name} (`noscat expose list`)",
                        crate::ui::label(&members, &npub)
                    ));
                };
                (ctx.client.forward_service(&npub, local, &m.service), name)
            } else {
                let to = if remote_port == 0 {
                    "its default service".to_string()
                } else {
                    format!("port {remote_port}")
                };
                (ctx.client.forward_port(&target, local, remote_port), to)
            };
            line(
                out,
                format!("forwarding tcp/{local} to {target} ({to}); Ctrl-C stops"),
            );
            let stopped = async {
                loop {
                    match rx.recv().await {
                        Ok(Event::ForwardStopped { id: i, error }) if i == id => return error,
                        Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(e) => return Some(e.to_string()),
                    }
                }
            };
            tokio::select! {
                err = stopped => if let Some(e) = err { return Err(e) },
                () = stop => { ctx.client.cancel_forward(id); }
            }
        }
        Op::SharedAdd { name, hosts } => {
            let members = ctx.blocking(|c| Ok(c.members())).await?;
            let mut chosen = Vec::new();
            for h in &hosts {
                let Some((service, device)) = h.split_once('@') else {
                    return Err(format!(
                        "{h}: name a host as SERVICE@DEVICE, like photos@pi"
                    ));
                };
                let npub = crate::ui::resolve(&members, device)?;
                chosen.push(noscat_client::SharedHost {
                    npub,
                    service: service.trim().to_string(),
                });
            }
            let s = noscat_client::SharedService {
                name: name.clone(),
                hosts: chosen,
            };
            let n = name.clone();
            let url = ctx
                .blocking(move |c| {
                    c.set_shared_service(s)?;
                    Ok(c.shared_url(&n))
                })
                .await?;
            match url {
                Some(u) => line(out, format!("{name} opens at {u}")),
                None => line(
                    out,
                    format!(
                        "{name} saved; it opens at {name}.shared.localhost, on the services proxy's port, while `noscat up` runs"
                    ),
                ),
            }
            line(
                out,
                "every host it uses can receive the site's login cookies",
            );
        }
        Op::SharedList => {
            let members = ctx.blocking(|c| Ok(c.members())).await?;
            let list = ctx
                .blocking(|c| {
                    Ok(c.shared_services()
                        .into_iter()
                        .map(|s| {
                            let (url, now) = (c.shared_url(&s.name), c.shared_host(&s.name));
                            (s, url, now)
                        })
                        .collect::<Vec<_>>())
                })
                .await?;
            if list.is_empty() {
                line(
                    out,
                    "no shared names (`noscat shared add NAME SERVICE@DEVICE...`)",
                );
            }
            for (s, url, now) in list {
                line(
                    out,
                    format!(
                        "{}: {}",
                        s.name,
                        url.unwrap_or_else(|| "opens while `noscat up` runs".into())
                    ),
                );
                for (i, h) in s.hosts.iter().enumerate() {
                    let serving = if now.as_ref() == Some(h) {
                        " (serving)"
                    } else {
                        ""
                    };
                    line(
                        out,
                        format!(
                            "  {}. {} on {}{serving}",
                            i + 1,
                            h.service,
                            crate::ui::label(&members, &h.npub)
                        ),
                    );
                }
            }
        }
        Op::SharedRemove { name } => {
            let n = name.clone();
            if ctx.blocking(move |c| c.remove_shared_service(&n)).await? {
                line(out, format!("forgot {name}"));
            } else {
                return Err(format!("no shared name {name}"));
            }
        }
        Op::Suggest { all, network } => {
            let (here, there) = ctx
                .blocking(move |c| {
                    let there = if network {
                        c.suggest_network_services(std::time::Duration::from_secs(4))
                    } else {
                        Vec::new()
                    };
                    Ok((c.suggest_services(all), there))
                })
                .await?;
            let show = |out: &mpsc::UnboundedSender<Reply>, s: &noscat_client::Suggestion| {
                let at = s.host.map_or_else(
                    || s.port.to_string(),
                    |ip| SocketAddr::new(ip, s.port).to_string(),
                );
                let tcp = if s.kind == noscat_client::ServiceKind::Tcp {
                    " --tcp"
                } else {
                    ""
                };
                line(
                    out,
                    format!("  {}: noscat expose add {} {at}{tcp}", s.title, s.name),
                );
                if let Some(w) = &s.warning {
                    line(out, format!("    {w}"));
                }
            };
            if here.is_empty() {
                line(
                    out,
                    if all {
                        "nothing on this computer to suggest"
                    } else {
                        "nothing on this computer to suggest (`--all` adds system services)"
                    },
                );
            } else {
                line(out, "on this computer:");
                for s in &here {
                    show(out, s);
                }
            }
            if network {
                if there.is_empty() {
                    line(out, "no device on the network announced a service");
                } else {
                    line(
                        out,
                        "on the network (nobody may use one until you choose devices):",
                    );
                    for s in &there {
                        show(out, s);
                    }
                }
            }
        }
        Op::Services => {
            let (saved, quick, all, proxy) = ctx
                .blocking(|c| {
                    Ok((
                        c.services(),
                        c.served_ports(),
                        c.mesh_services(),
                        c.proxy_port(),
                    ))
                })
                .await?;
            if saved.is_empty() && quick.is_empty() {
                line(
                    out,
                    "this device offers no services (`noscat expose add <name> <port>`)",
                );
            } else {
                line(out, "on this device:");
                let names = saved.iter().map(|s| s.name.clone()).collect::<Vec<_>>();
                let (rules, members) = ctx
                    .blocking(move |c| {
                        Ok((
                            names
                                .iter()
                                .map(|n| {
                                    let waits = c.service_name_waits(n).unwrap_or_default();
                                    c.service_access(n).ok().map(|r| (r, waits))
                                })
                                .collect::<Vec<_>>(),
                            c.members(),
                        ))
                    })
                    .await?;
                for (s, rule) in saved.iter().zip(rules) {
                    let who = rule.map_or_else(String::new, |(r, waits)| {
                        let mut t = format!(", {}", service_rule_text(&r, &members));
                        if !waits.is_empty() {
                            t.push_str("; every member sees its name until these update Noscat: ");
                            t.push_str(&labels(&members, &waits));
                        }
                        t
                    });
                    match s.host {
                        Some(ip) => line(
                            out,
                            format!(
                                "  {:<20} {} on the network, {}{who}",
                                s.name,
                                SocketAddr::new(ip, s.port),
                                s.kind
                            ),
                        ),
                        None => line(
                            out,
                            format!("  {:<20} port {:<5} {}{who}", s.name, s.port, s.kind),
                        ),
                    }
                }
                for p in &quick {
                    line(
                        out,
                        format!("  {p:<20} port {p:<5} quick expose, while its command runs"),
                    );
                }
            }
            let others: Vec<_> = all.iter().filter(|m| !m.this_device).collect();
            if !others.is_empty() {
                line(out, "in the mesh:");
                for m in others {
                    let who = m.member_name.clone().unwrap_or_else(|| m.npub.clone());
                    let off = if m.online { "" } else { " (offline)" };
                    let how = match (&m.url, m.service.kind) {
                        (Some(url), _) => url.clone(),
                        (None, noscat_client::ServiceKind::Tcp) => {
                            format!(
                                "tcp: noscat forward {} --service {} --port <local port>",
                                m.npub, m.service.name
                            )
                        }
                        (None, _) => "web: run `noscat up` for its browser URL".to_string(),
                    };
                    let at = if m.service.on_lan() {
                        "on its network".to_string()
                    } else {
                        format!("port {}", m.service.port)
                    };
                    line(
                        out,
                        format!("  {who}{off}: {} ({at}) {how}", m.service.name),
                    );
                }
            }
            if proxy.is_none()
                && all
                    .iter()
                    .any(|m| !m.this_device && m.service.kind == noscat_client::ServiceKind::Web)
            {
                line(
                    out,
                    "browser URLs work while `noscat up` runs (it serves them on 127.0.0.1:7080)",
                );
            }
        }
        Op::ServiceAdd {
            name,
            port,
            host,
            tcp,
            rule,
            allow,
        } => {
            use noscat_client::ServiceAccess;
            let kind = if tcp {
                noscat_client::ServiceKind::Tcp
            } else {
                noscat_client::ServiceKind::Web
            };
            let members = ctx.blocking(|c| Ok(c.members())).await?;
            let access = match rule {
                None => None,
                Some(RuleKind::Everyone) => Some(ServiceAccess::Everyone),
                Some(RuleKind::Nobody) => Some(ServiceAccess::Nobody),
                Some(RuleKind::Chosen) => Some(ServiceAccess::Chosen(
                    allow
                        .iter()
                        .map(|w| crate::ui::resolve(&members, w))
                        .collect::<Result<_, _>>()?,
                )),
            };
            let n = name.clone();
            let rule = ctx
                .blocking(move |c| {
                    c.add_service_with(
                        noscat_client::Service {
                            name: n.clone(),
                            port,
                            kind,
                            host,
                        },
                        access.as_ref(),
                    )?;
                    c.service_access(&n)
                })
                .await?;
            let at = match host {
                Some(ip) => format!("{} on this device's network", SocketAddr::new(ip, port)),
                None => format!("local port {port}"),
            };
            line(
                out,
                format!(
                    "members now see {name} ({at}, {kind}); {}",
                    service_rule_text(&rule, &members)
                ),
            );
        }
        Op::ServiceChoose { name, who, allow } => {
            use noscat_client::ServiceAccess;
            let members = ctx.blocking(|c| Ok(c.members())).await?;
            let npub = crate::ui::resolve(&members, &who)?;
            let label = crate::ui::label(&members, &npub);
            let n = name.clone();
            // For everyone, the client refuses: say what to do instead.
            if ctx.blocking(move |c| c.service_access(&n)).await? == ServiceAccess::Everyone {
                if allow {
                    line(
                        out,
                        format!(
                            "{name} is already for everyone (`noscat expose rule {name} chosen` limits it to chosen devices)"
                        ),
                    );
                    return Ok(());
                }
                return Err(format!(
                    "{name} is for everyone: `noscat expose rule {name} chosen` limits it, or `noscat deny {who} services` keeps {label} out of every service"
                ));
            }
            let n = name.clone();
            let next = ctx
                .blocking(move |c| c.choose_service_device(&n, &npub, allow))
                .await?;
            line(
                out,
                format!("{name}: {}", service_rule_text(&next, &members)),
            );
        }
        Op::ServiceRule { name, rule } => {
            use noscat_client::ServiceAccess;
            let members = ctx.blocking(|c| Ok(c.members())).await?;
            let n = name.clone();
            let now = ctx.blocking(move |c| c.service_access(&n)).await?;
            let next = match rule {
                RuleKind::Everyone => ServiceAccess::Everyone,
                RuleKind::Nobody => ServiceAccess::Nobody,
                RuleKind::Chosen => match now {
                    ServiceAccess::Chosen(v) => ServiceAccess::Chosen(v),
                    _ => ServiceAccess::Chosen(Vec::new()),
                },
            };
            let n = name.clone();
            let shown = service_rule_text(&next, &members);
            ctx.blocking(move |c| c.set_service_access(&n, &next))
                .await?;
            line(out, format!("{name}: {shown}"));
        }
        Op::ServiceRemove { name } => {
            let n = name.clone();
            if ctx.blocking(move |c| c.remove_service(&n)).await? {
                line(out, format!("removed {name}"));
            } else {
                return Err(format!("no service called {name}"));
            }
        }
        Op::ExposePort { port } => {
            ctx.blocking(move |c| {
                c.serve_port(port, true);
                Ok::<_, noscat_client::ClientError>(())
            })
            .await?;
            line(
                out,
                format!(
                    "exposing local port {port} to members until Ctrl-C (members open http://{port}.<this device>.localhost:7080)"
                ),
            );
            stop.await;
            ctx.blocking(move |c| {
                c.serve_port(port, false);
                Ok::<_, noscat_client::ClientError>(())
            })
            .await?;
        }
        Op::Rename { name } => {
            let n = name.clone();
            ctx.blocking(move |c| {
                c.set_device_name(&n);
                Ok::<_, noscat_client::ClientError>(())
            })
            .await?;
            line(out, format!("this device is now {name:?}"));
        }
        Op::Pipe { .. } | Op::Shell { .. } => return Err("pipe and shell are not exec ops".into()),
        Op::Sessions { end } => {
            let (sessions, members) = ctx
                .blocking(|c| Ok((c.terminal_sessions(), c.members())))
                .await?;
            if let Some(id) = end {
                if !ctx.blocking(move |c| Ok(c.end_terminal(id))).await? {
                    return Err(format!("no session {id} is open"));
                }
                line(out, format!("ended session {id}"));
                return Ok(());
            }
            if sessions.is_empty() {
                line(out, "no terminal sessions are open here");
            }
            for s in sessions {
                line(
                    out,
                    format!(
                        "  {}  {}  open {}",
                        s.id,
                        crate::ui::label(&members, &s.peer),
                        crate::ui::age(s.secs)
                    ),
                );
            }
        }
    }
    Ok(())
}

// ---- server ---------------------------------------------------------------

/// Serve the control channel for `ctx` until the process exits. Writes
/// `<dir>/control.json`; [`remove`] deletes it on the way out.
pub async fn serve(ctx: Ctx, dir: &Path, service: bool) -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let token = hex::encode(rand::random::<[u8; 32]>());
    let file = serde_json::to_vec(&ControlFile {
        port,
        token: token.clone(),
        service,
    })?;
    noscat_core::fsutil::write_private_atomic(&dir.join(FILE), &file)
        .with_context(|| format!("writing {}", dir.join(FILE).display()))?;
    tokio::spawn(async move {
        while let Ok((conn, _)) = listener.accept().await {
            let ctx = ctx.clone();
            let token = token.clone();
            tokio::spawn(async move {
                if let Err(e) = handle(ctx, conn, &token).await {
                    tracing::debug!("control: {e}");
                }
            });
        }
    });
    Ok(())
}

/// Remove `control.json` (best effort; a stale file is detected anyway).
pub fn remove(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(FILE));
}

async fn send(w: &mut (impl tokio::io::AsyncWrite + Unpin), r: &Reply) -> std::io::Result<()> {
    let mut b = serde_json::to_vec(r).map_err(std::io::Error::other)?;
    b.push(b'\n');
    w.write_all(&b).await
}

/// A control request line longer than this is refused.
const MAX_REQUEST: u64 = 1024 * 1024;

/// Whether two secrets are equal, in time that depends on their lengths
/// only.
fn same_secret(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

async fn handle(ctx: Ctx, conn: TcpStream, token: &str) -> Result<()> {
    let (r, mut w) = conn.into_split();
    let mut r = BufReader::new(r);
    // Anyone on this machine can connect: the line is bounded, and the
    // token compared in constant time.
    let mut first = String::new();
    (&mut r).take(MAX_REQUEST).read_line(&mut first).await?;
    let req: Request = serde_json::from_str(&first)?;
    if !same_secret(req.token.as_bytes(), token.as_bytes()) {
        send(
            &mut w,
            &Reply::Error {
                error: "bad token".into(),
            },
        )
        .await?;
        return Ok(());
    }
    if let Op::Shell {
        target,
        cols,
        rows,
        term,
    } = req.op
    {
        let (lines_tx, mut lines_rx) = mpsc::unbounded_channel();
        let opening = open_shell(&ctx, target, cols, rows, term, move |r| {
            let _ = lines_tx.send(r);
        });
        tokio::pin!(opening);
        let res = loop {
            tokio::select! {
                res = &mut opening => break res,
                Some(r) = lines_rx.recv() => { send(&mut w, &r).await?; }
            }
        };
        while let Ok(r) = lines_rx.try_recv() {
            send(&mut w, &r).await?;
        }
        match res {
            Ok(mut stream) => {
                send(&mut w, &Reply::Done).await?;
                let mut conn = r.into_inner().reunite(w)?;
                let _ = tokio::io::copy_bidirectional(&mut conn, &mut stream).await;
            }
            Err(error) => send(&mut w, &Reply::Error { error }).await?,
        }
        return Ok(());
    }
    if let Op::Pipe { target } = req.op {
        let c = ctx.client.clone();
        let stream = tokio::task::spawn_blocking(move || c.connect(&target)).await?;
        match stream {
            Ok(mut stream) => {
                send(&mut w, &Reply::Done).await?;
                let mut conn = r.into_inner().reunite(w)?;
                let _ = tokio::io::copy_bidirectional(&mut conn, &mut stream).await;
            }
            Err(e) => {
                send(
                    &mut w,
                    &Reply::Error {
                        error: e.to_string(),
                    },
                )
                .await?;
            }
        }
        return Ok(());
    }
    let (tx, mut rx) = mpsc::unbounded_channel();
    // The asker hanging up (Ctrl-C) stops a long-running op.
    let gone = async move {
        let mut sink = Vec::new();
        let _ = tokio::io::AsyncReadExt::read_to_end(&mut r, &mut sink).await;
    };
    let work = async {
        let res = exec(&ctx, req.op, &tx, gone).await;
        let _ = tx.send(match res {
            Ok(()) => Reply::Done,
            Err(error) => Reply::Error { error },
        });
        drop(tx);
    };
    let pump = async {
        while let Some(reply) = rx.recv().await {
            if send(&mut w, &reply).await.is_err() {
                break;
            }
        }
    };
    tokio::join!(work, pump);
    Ok(())
}

/// Open a terminal on `target` (a member's name or npub), narrating the
/// wait for its approval through `show`.
pub async fn open_shell(
    ctx: &Ctx,
    target: String,
    cols: u16,
    rows: u16,
    term: String,
    mut show: impl FnMut(Reply) + Send,
) -> Result<noscat_client::MeshStream, String> {
    let members = ctx.blocking(|c| Ok(c.members())).await?;
    let npub = crate::ui::resolve(&members, &target)?;
    let name = crate::ui::label(&members, &npub);
    if !members.iter().any(|m| m.npub == npub && m.control) {
        show(Reply::Line {
            text: format!("{name} does not say it offers a terminal; trying anyway"),
        });
    }
    let mut events = ctx.events.subscribe();
    let n = npub.clone();
    let opening = ctx.blocking(move |c| c.open_terminal(&n, cols, rows, &term));
    tokio::pin!(opening);
    loop {
        tokio::select! {
            res = &mut opening => return res,
            ev = events.recv() => {
                if let Ok(Event::TerminalWaiting { peer }) = ev
                    && peer == npub {
                        show(Reply::Line { text: format!("waiting for {name} to approve (up to a minute)") });
                    }
            }
        }
    }
}

// ---- asking side ------------------------------------------------------------

/// A connection to the running device for `dir`, if one answers.
pub async fn connect(dir: &Path) -> Option<(TcpStream, String)> {
    let file: ControlFile = serde_json::from_slice(&std::fs::read(dir.join(FILE)).ok()?).ok()?;
    let conn = tokio::time::timeout(
        Duration::from_secs(2),
        TcpStream::connect(("127.0.0.1", file.port)),
    )
    .await
    .ok()?
    .ok()?;
    Some((conn, file.token))
}

/// Whether the long-running device (not a device started for one command)
/// runs on `dir` and answers. A stale control file, or one whose port now
/// belongs to something else, does not count: it must answer a request.
pub async fn service_running(dir: &Path) -> bool {
    let Some(file) = std::fs::read(dir.join(FILE))
        .ok()
        .and_then(|b| serde_json::from_slice::<ControlFile>(&b).ok())
    else {
        return false;
    };
    if !file.service {
        return false;
    }
    let Some((conn, token)) = connect(dir).await else {
        return false;
    };
    matches!(
        tokio::time::timeout(
            Duration::from_secs(3),
            ask(conn, token, Op::Members, |_| {})
        )
        .await,
        Ok(Ok(()))
    )
}

/// Run `op` on the device behind `conn`, printing its narration through
/// `show`. Returns the members for a `Members` op.
pub async fn ask(
    conn: TcpStream,
    token: String,
    op: Op,
    mut show: impl FnMut(Reply),
) -> Result<()> {
    let pipe = matches!(op, Op::Pipe { .. });
    let shell = matches!(op, Op::Shell { .. });
    let (r, mut w) = conn.into_split();
    let mut req = serde_json::to_vec(&Request { token, op })?;
    req.push(b'\n');
    w.write_all(&req).await?;
    let mut r = BufReader::new(r);
    let mut buf = String::new();
    loop {
        buf.clear();
        if r.read_line(&mut buf).await? == 0 {
            bail!("the running noscat closed the connection");
        }
        match serde_json::from_str::<Reply>(&buf)? {
            Reply::Done => break,
            Reply::Error { error } => bail!("{error}"),
            other => show(other),
        }
    }
    if shell {
        // The connection now carries the session's terminal frames.
        let conn = r.into_inner().reunite(w)?;
        let code = crate::shell::run(conn).await?;
        std::process::exit(code);
    }
    if pipe {
        // The connection is now the byte stream to the member.
        let mut conn = r.into_inner().reunite(w)?;
        let mut stdio = tokio::io::join(tokio::io::stdin(), tokio::io::stdout());
        tokio::io::copy_bidirectional(&mut conn, &mut stdio).await?;
    }
    Ok(())
}

/// Who may use a service, for people: "for everyone", "for nobody",
/// "for Laptop, Phone", or "for chosen devices, none yet".
fn service_rule_text(
    rule: &noscat_client::ServiceAccess,
    members: &[noscat_client::Member],
) -> String {
    use noscat_client::ServiceAccess;
    match rule {
        ServiceAccess::Everyone => "for everyone the services rules allow".into(),
        ServiceAccess::Nobody => "for nobody".into(),
        ServiceAccess::Chosen(v) if v.is_empty() => {
            "for chosen devices, none yet (`noscat expose allow`)".into()
        }
        ServiceAccess::Chosen(v) => format!("for {}", labels(members, v)),
    }
}

fn labels(members: &[noscat_client::Member], npubs: &[String]) -> String {
    let all: Vec<_> = npubs.iter().map(|d| crate::ui::label(members, d)).collect();
    all.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_compare_whole() {
        assert!(same_secret(b"abc", b"abc"));
        assert!(!same_secret(b"abc", b"abd"));
        assert!(!same_secret(b"abc", b"ab"));
        assert!(!same_secret(b"", b"a"));
    }

    // The wire between a command and the device: an older CLI talking to a
    // newer device (or the reverse) must keep working, so the shape is
    // pinned.
    #[test]
    fn requests_and_replies_keep_their_shape() {
        let req: Request =
            serde_json::from_str(r#"{"token":"t","op":{"op":"invite","target":"npub1x"}}"#)
                .unwrap();
        assert_eq!(req.token, "t");
        assert!(matches!(req.op, Op::Invite { target } if target == "npub1x"));
        let op = serde_json::to_value(Op::Join {
            inviter: "i".into(),
            timeout_secs: 5,
        })
        .unwrap();
        assert_eq!(
            op,
            serde_json::json!({"op": "join", "inviter": "i", "timeout_secs": 5})
        );
        assert!(
            serde_json::from_str::<Request>(r#"{"token":"t","op":{"op":"no_such_op"}}"#).is_err()
        );
        assert_eq!(
            serde_json::to_string(&Reply::Done).unwrap(),
            r#"{"t":"done"}"#
        );
    }

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "noscat-control-{}-{tag}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A fake device on a port: answers one request with `reply` lines.
    async fn answering(reply: &'static str) -> u16 {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((c, _)) = l.accept().await {
                let (r, mut w) = c.into_split();
                let mut line = String::new();
                let _ = BufReader::new(r).read_line(&mut line).await;
                let _ = w.write_all(reply.as_bytes()).await;
            }
        });
        port
    }

    fn write_file(dir: &Path, port: u16, service: bool) {
        std::fs::write(
            dir.join(FILE),
            serde_json::to_vec(&ControlFile {
                port,
                token: "t".into(),
                service,
            })
            .unwrap(),
        )
        .unwrap();
    }

    /// Only a long-running device that answers counts: no file, a file
    /// from a device run for one command, a stale port and an error reply
    /// do not.
    #[tokio::test]
    async fn service_running_needs_an_answer() {
        let dir = scratch("running");
        assert!(!service_running(&dir).await, "no control file");
        let ok = answering("{\"t\":\"done\"}\n").await;
        write_file(&dir, ok, false);
        assert!(!service_running(&dir).await, "a device run for one command");
        write_file(&dir, ok, true);
        assert!(service_running(&dir).await);
        let free = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        write_file(&dir, free, true);
        assert!(!service_running(&dir).await, "nothing on the port");
        write_file(
            &dir,
            answering("{\"t\":\"error\",\"error\":\"bad token\"}\n").await,
            true,
        );
        assert!(!service_running(&dir).await, "an error reply");
        write_file(
            &dir,
            answering("HTTP/1.1 400 Bad Request\r\n\r\n").await,
            true,
        );
        assert!(!service_running(&dir).await, "something else on the port");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A control file from before 0.6 has no `service` flag.
    #[test]
    fn old_control_files_read() {
        let f: ControlFile = serde_json::from_str(r#"{"port":1234,"token":"t"}"#).unwrap();
        assert_eq!(f.port, 1234);
        assert!(!f.service);
    }
}
