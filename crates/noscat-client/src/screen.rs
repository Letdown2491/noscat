//! Sharing this device's screen with one member at a time, and viewing a
//! member's. The client runs the streams, the rules and the bookkeeping;
//! an app captures, encodes and acts on input through [`ScreenHost`], and
//! decodes and draws what a [`ScreenView`] receives.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use noscat_core::access::Access;
pub use noscat_core::screen::{
    Button, Codec, EndReason, InputEvent, Limits, Picture, ScreenFrame, ScreenOffer,
};
use noscat_core::screen::{
    HELD_KEEPALIVE, HELD_TIMEOUT, Held, IncomingInput, IncomingScreen, Refusal, SessionId,
    ViewerFrame, open_input, open_screen,
};
use nostr::prelude::PublicKey;
use quinn::SendStream;
use tokio::sync::{mpsc, oneshot};

mod plan;
pub use plan::Plan;
use plan::{Planner, Totals};

use crate::{
    ACCESS_ASK_TIMEOUT, AccessGroup, AccessRule, Client, ClientError, Event, Inner, parse_target,
    revoked,
};

/// Pictures wait this long past the round trip before the host is told to
/// skip captures.
const BEHIND: Duration = Duration::from_millis(100);
/// How long the last frame of an ended session may take to leave.
const GOODBYE: Duration = Duration::from_millis(500);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What an app provides to share this device's screen.
pub trait ScreenHost: Send + Sync {
    /// Whether it can act on input.
    fn takes_input(&self) -> bool;

    /// A permitted member wants to see the screen. Runs on a thread of its
    /// own and may block, on the desktop's own prompt for example. Call
    /// [`ScreenRequest::start`] once pictures can be made; dropping the
    /// request tells the member the screen is unavailable, and so does
    /// taking longer than [`ACCESS_ASK_TIMEOUT`].
    fn view(&self, request: ScreenRequest);
}

/// A permitted member waiting for the pictures to start.
pub struct ScreenRequest {
    pub id: u64,
    /// The viewer (npub).
    pub peer: String,
    pub limits: Limits,
    /// The codecs the viewer decodes, best first; never empty.
    pub codecs: Vec<Codec>,
    start: oneshot::Sender<Codec>,
    stream: ScreenStream,
}

impl ScreenRequest {
    /// Start with `codec`, one of [`ScreenRequest::codecs`].
    #[must_use]
    pub fn start(self, codec: Codec) -> ScreenStream {
        let _ = self.start.send(codec);
        self.stream
    }
}

/// What the viewer sends a [`ScreenHost`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScreenHostEvent {
    /// Make the next picture a keyframe.
    KeyframeWanted,
    /// Replaces the request's limits. `max_fps` 0: pause, and make the next
    /// picture after it a keyframe.
    Limits(Limits),
    /// Act on this. Everything held is let go through this event too when
    /// control ends or the viewer goes silent.
    Input(InputEvent),
    /// The session is over.
    Ended,
}

/// Pictures sent and not yet shown by the viewer.
struct Flow {
    conn: quinn::Connection,
    waiting: Mutex<VecDeque<Waiting>>,
    /// Bytes of the pictures shown.
    shown: AtomicU64,
    over: AtomicBool,
}

struct Waiting {
    number: u32,
    since: Instant,
    len: u64,
}

impl Flow {
    fn shown(&self, number: u32) {
        let mut w = lock(&self.waiting);
        while let Some(p) = w.front().filter(|p| p.number <= number) {
            self.shown.fetch_add(p.len, Ordering::Relaxed);
            w.pop_front();
        }
    }
}

/// The host's end of a session: pictures out, the viewer's wishes in.
/// Dropping it ends the session.
pub struct ScreenStream {
    tx: mpsc::UnboundedSender<ScreenFrame>,
    events: Option<std_mpsc::Receiver<ScreenHostEvent>>,
    flow: Arc<Flow>,
    number: u32,
    started: Instant,
    planner: Planner,
    sent: u64,
}

impl ScreenStream {
    /// The viewer's events; take them once, for a thread of their own.
    pub fn events(&mut self) -> Option<std_mpsc::Receiver<ScreenHostEvent>> {
        self.events.take()
    }

    /// The size of the pictures from now on. Before the first, and before a
    /// keyframe whenever it changes.
    pub fn format(&self, width: u16, height: u16) {
        let _ = self.tx.send(ScreenFrame::Format { width, height });
    }

    /// Whether to encode another picture now. While the viewer is behind,
    /// skip captures (an encoded picture must be sent, since later ones
    /// build on it).
    #[must_use]
    pub fn ready(&self) -> bool {
        let rtt = self.planner.round_trip(self.flow.conn.rtt());
        let oldest = lock(&self.flow.waiting).front().map(|p| p.since);
        !self.is_over() && oldest.is_none_or(|at| at.elapsed() < rtt + BEHIND)
    }

    /// The size and bitrate to encode with, to suit the link: ask before
    /// each picture, and while one is held back. `width` and `height`: the
    /// largest the pictures may be, both even; `fps`: how many a second at
    /// most. `held`: a picture waits because [`ScreenStream::ready`] says
    /// no. A plan with another size takes [`ScreenStream::format`] and a
    /// keyframe.
    #[must_use]
    pub fn plan(&mut self, held: bool, width: u32, height: u32, fps: u32) -> Plan {
        let totals = Totals {
            pictures: self.number.into(),
            sent: self.sent,
            shown: self.flow.shown.load(Ordering::Relaxed),
        };
        let rtt = self.flow.conn.rtt();
        self.planner
            .plan(Instant::now(), held, rtt, totals, (width, height, fps))
    }

    /// Send one encoded picture, captured at `captured`. `false` once the
    /// session is over.
    pub fn send(&mut self, keyframe: bool, captured: Instant, data: Vec<u8>) -> bool {
        if self.is_over() {
            return false;
        }
        self.number += 1;
        let len = data.len() as u64;
        self.sent += len;
        lock(&self.flow.waiting).push_back(Waiting {
            number: self.number,
            since: Instant::now(),
            len,
        });
        let since = captured.saturating_duration_since(self.started);
        self.tx
            .send(ScreenFrame::Picture(Picture {
                number: self.number,
                keyframe,
                time_us: u64::try_from(since.as_micros()).unwrap_or(u64::MAX),
                data,
            }))
            .is_ok()
    }

    #[must_use]
    pub fn is_over(&self) -> bool {
        self.flow.over.load(Ordering::Relaxed)
    }
}

/// Input on its way to the host, from one input stream at a time, with what
/// it holds down.
struct Gate {
    tx: std_mpsc::Sender<ScreenHostEvent>,
    state: Mutex<(u64, Held)>,
}

impl Gate {
    fn let_go(&self, held: &mut Held) {
        for ev in held.release() {
            let _ = self.tx.send(ScreenHostEvent::Input(ev));
        }
    }

    /// A new input stream takes over (or, at the end, none): what the last
    /// one held is let go, and nothing more of it passes.
    fn take_over(&self) -> u64 {
        let mut s = lock(&self.state);
        self.let_go(&mut s.1);
        s.0 += 1;
        s.0
    }

    /// Let go of what `stream` holds, unless another took over.
    fn release(&self, stream: u64) {
        let mut s = lock(&self.state);
        if s.0 == stream {
            self.let_go(&mut s.1);
        }
    }

    /// Pass an event on. Whether something is held after it.
    fn pass(&self, stream: u64, ev: InputEvent) -> bool {
        let mut s = lock(&self.state);
        if s.0 != stream {
            return false;
        }
        if s.1.note(&ev) && ev != InputEvent::StillHere {
            let _ = self.tx.send(ScreenHostEvent::Input(ev));
        }
        !s.1.is_empty()
    }
}

/// Input a member has open on its session.
struct InputEntry {
    stream: u64,
    by_rule: bool,
    stop: Option<oneshot::Sender<()>>,
}

/// The session a member has on this device's screen.
struct Entry {
    id: u64,
    peer: PublicKey,
    session: SessionId,
    /// `None` while the app gets the capture ready.
    since: Option<Instant>,
    by_rule: bool,
    stop: Option<oneshot::Sender<EndReason>>,
    gate: Arc<Gate>,
    input: Option<InputEntry>,
}

/// This device's side of sharing its screen.
#[derive(Default)]
pub(crate) struct Sharing {
    host: Mutex<Option<Arc<dyn ScreenHost>>>,
    /// One viewer at a time.
    entry: Mutex<Option<Entry>>,
    next_id: AtomicU64,
}

/// A member viewing this device's screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenSession {
    pub id: u64,
    /// The viewer (npub).
    pub peer: String,
    pub secs: u64,
    /// It is acting on the screen too.
    pub input: bool,
}

/// Frees the session's place however its handling ends.
struct Place<'a> {
    inner: &'a Inner,
    id: u64,
    gate: Arc<Gate>,
    flow: Arc<Flow>,
}

/// A screen session's connection as the session began, for the log.
struct SessionLink {
    pk: PublicKey,
    conn: quinn::Connection,
    route: String,
    sent: u64,
    received: u64,
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        self.flow.over.store(true, Ordering::Relaxed);
        self.gate.take_over();
        let _ = self.gate.tx.send(ScreenHostEvent::Ended);
        let mut e = lock(&self.inner.sharing.entry);
        if e.as_ref().is_some_and(|e| e.id == self.id) {
            *e = None;
        }
    }
}

impl Sharing {
    fn host(&self) -> Option<Arc<dyn ScreenHost>> {
        lock(&self.host).clone()
    }

    /// Why a request is turned down before anyone is asked about it.
    pub(crate) fn refusal(&self, codecs: &[Codec]) -> Option<Refusal> {
        if self.host().is_none() {
            Some(Refusal::Unavailable)
        } else if codecs.is_empty() {
            Some(Refusal::NoCodec)
        } else {
            lock(&self.entry).is_some().then_some(Refusal::Busy)
        }
    }

    /// Whether `peer` views the screen in `session` and input works here.
    pub(crate) fn has_input(&self, peer: &PublicKey, session: &SessionId) -> bool {
        self.host().is_some_and(|h| h.takes_input())
            && lock(&self.entry)
                .as_ref()
                .is_some_and(|e| e.peer == *peer && e.session == *session && e.since.is_some())
    }

    /// End what the rules no longer allow; how many streams it ended.
    pub(crate) fn enforce(&self, access: &Access, before: Option<&Access>) -> usize {
        let mut entry = lock(&self.entry);
        let Some(e) = entry.as_mut() else { return 0 };
        let mut ended = 0;
        if revoked(
            access.rule(&e.peer, AccessGroup::Screen),
            e.by_rule,
            before.map(|b| b.rule(&e.peer, AccessGroup::Screen)),
        ) && let Some(stop) = e.stop.take()
        {
            let _ = stop.send(EndReason::NotPermitted);
            ended += 1;
        }
        if let Some(i) = &mut e.input
            && revoked(
                access.rule(&e.peer, AccessGroup::ScreenControl),
                i.by_rule,
                before.map(|b| b.rule(&e.peer, AccessGroup::ScreenControl)),
            )
            && let Some(stop) = i.stop.take()
        {
            let _ = stop.send(());
            ended += 1;
        }
        ended
    }

    /// What to offer in adverts: only what some member could get.
    pub(crate) fn offer(&self, access: &Access, prompts: bool) -> ScreenOffer {
        let opens = |r: AccessRule| r == AccessRule::Allow || (r == AccessRule::Ask && prompts);
        let open = |g| {
            opens(access.default_rule(g))
                || access.devices().iter().any(|d| opens(access.rule(d, g)))
        };
        match self.host() {
            Some(h) if open(AccessGroup::Screen) => {
                if h.takes_input() && open(AccessGroup::ScreenControl) {
                    ScreenOffer::Control
                } else {
                    ScreenOffer::View
                }
            }
            _ => ScreenOffer::None,
        }
    }

    fn end(&self, id: Option<u64>) -> bool {
        lock(&self.entry)
            .as_mut()
            .filter(|e| id.is_none_or(|id| id == e.id))
            .and_then(|e| e.stop.take())
            .is_some_and(|stop| stop.send(EndReason::Stopped).is_ok())
    }
}

/// Send the host's frames until it drops its end or `stop` says why the
/// session is over; the last frame tells the viewer.
async fn write_frames(
    mut s: SendStream,
    mut frames: mpsc::UnboundedReceiver<ScreenFrame>,
    mut stop: oneshot::Receiver<EndReason>,
) {
    let why = loop {
        let frame = tokio::select! {
            biased;
            why = &mut stop => match why {
                Ok(why) => break why,
                // The session's task is gone: the viewer hung up.
                Err(_) => return,
            },
            f = frames.recv() => f,
        };
        let Some(frame) = frame else {
            break EndReason::CaptureEnded;
        };
        if s.write_all(&frame.encode()).await.is_err() {
            return;
        }
    };
    let _ = s.write_all(&ScreenFrame::End(why).encode()).await;
    let _ = s.finish();
}

impl Inner {
    /// Serve a permitted Screen request until either side ends it.
    pub(crate) async fn host_screen(
        self: &Arc<Self>,
        pk: PublicKey,
        peer: String,
        mut req: IncomingScreen,
        by_rule: bool,
        conn: quinn::Connection,
    ) {
        let Some(host) = self.sharing.host() else {
            return req.refuse(Refusal::Unavailable).await;
        };
        let id = self.sharing.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let session: SessionId = rand::random();
        let (stop_tx, mut stop) = oneshot::channel();
        let (events_tx, events) = std_mpsc::channel();
        let gate = Arc::new(Gate {
            tx: events_tx,
            state: Mutex::default(),
        });
        let _files_wait = self.give_way.session(conn.clone());
        let flow = Arc::new(Flow {
            conn,
            waiting: Mutex::default(),
            shown: AtomicU64::new(0),
            over: AtomicBool::new(false),
        });
        let taken = {
            // Another request may have been let in while this one was asked
            // about.
            let mut e = lock(&self.sharing.entry);
            let taken = e.is_some();
            if !taken {
                *e = Some(Entry {
                    id,
                    peer: pk,
                    session,
                    since: None,
                    by_rule,
                    stop: Some(stop_tx),
                    gate: gate.clone(),
                    input: None,
                });
            }
            taken
        };
        if taken {
            return req.refuse(Refusal::Busy).await;
        }
        let place = Place {
            inner: self,
            id,
            gate,
            flow: flow.clone(),
        };
        // The rules may have changed between the check and taking the place.
        if let Ok(a) = self.access.lock() {
            self.sharing.enforce(&a, None);
        }

        let (start, started) = oneshot::channel();
        let (tx, frames) = mpsc::unbounded_channel();
        let request = ScreenRequest {
            id,
            peer: peer.clone(),
            limits: req.limits,
            codecs: req.codecs.clone(),
            start,
            stream: ScreenStream {
                tx,
                events: Some(events),
                flow: flow.clone(),
                number: 0,
                started: Instant::now(),
                planner: Planner::new(Instant::now()),
                sent: 0,
            },
        };
        req.waiting().await;
        tokio::task::spawn_blocking(move || host.view(request));
        let codec = tokio::select! {
            biased;
            _ = &mut stop => None,
            c = tokio::time::timeout(ACCESS_ASK_TIMEOUT, started) => c.ok().and_then(Result::ok),
        };
        let Some(codec) = codec else {
            drop(place);
            return req.refuse(Refusal::Unavailable).await;
        };
        let Ok((send, mut recv)) = req.accept(session, codec).await else {
            return;
        };
        let began = Instant::now();
        let link = self.session_link(pk, flow.conn.clone()).await;
        if let Some(e) = lock(&self.sharing.entry).as_mut() {
            e.since = Some(began);
        }
        self.log_session(
            "screen.log",
            &format!("{peer} started viewing, session {id}"),
        );
        self.emit(Event::ScreenOpened {
            id,
            peer: peer.clone(),
        });

        let (end_tx, end_rx) = oneshot::channel();
        let mut writer = tokio::spawn(write_frames(send, frames, end_rx));
        let viewer = async {
            while let Ok(Some(f)) = ViewerFrame::read(&mut recv).await {
                let _ = match f {
                    ViewerFrame::Shown(n) => {
                        flow.shown(n);
                        continue;
                    }
                    ViewerFrame::KeyframeWanted => {
                        place.gate.tx.send(ScreenHostEvent::KeyframeWanted)
                    }
                    ViewerFrame::Limits(l) => place.gate.tx.send(ScreenHostEvent::Limits(l)),
                };
            }
        };
        let why = tokio::select! {
            () = viewer => None,
            _ = &mut writer => None,
            why = &mut stop => why.ok(),
        };
        // Input stops before the goodbye, which may take a moment.
        drop(place);
        let link = self.link_words(&link).await;
        if let Some(why) = why {
            let _ = end_tx.send(why);
            let _ = tokio::time::timeout(GOODBYE, &mut writer).await;
        }
        writer.abort();
        let secs = began.elapsed().as_secs();
        self.log_session(
            "screen.log",
            &format!("{peer} session {id} ended after {secs} s: {link}"),
        );
        self.emit(Event::ScreenClosed { id, peer, secs });
    }

    /// What [`Self::link_words`] needs to know from a session's start.
    async fn session_link(&self, pk: PublicKey, conn: quinn::Connection) -> SessionLink {
        let stats = conn.stats();
        SessionLink {
            route: self.route(&pk).await,
            sent: stats.udp_tx.bytes,
            received: stats.udp_rx.bytes,
            pk,
            conn,
        }
    }

    /// How a session's data went, for the log: the route, the round trip
    /// and all that its connection carried since it began.
    async fn link_words(&self, l: &SessionLink) -> String {
        let (now, stats) = (self.route(&l.pk).await, l.conn.stats());
        let first = if now == l.route {
            String::new()
        } else {
            format!("{} at first, then ", l.route)
        };
        format!(
            "{first}{now}, round trip {} ms, {} kB sent, {} kB received",
            l.conn.rtt().as_millis(),
            stats.udp_tx.bytes.saturating_sub(l.sent) / 1000,
            stats.udp_rx.bytes.saturating_sub(l.received) / 1000
        )
    }

    async fn route(&self, pk: &PublicKey) -> String {
        match self.device.next_hop(pk).await {
            Ok(Some(next)) if next == *pk => "direct".into(),
            Ok(Some(next)) => format!("through {}", noscat_core::npub(&next)),
            _ => "route unknown".into(),
        }
    }

    /// Pass a permitted viewer's input to the host until either side ends
    /// it, letting go of what it holds.
    pub(crate) async fn host_input(
        self: &Arc<Self>,
        pk: PublicKey,
        peer: String,
        req: IncomingInput,
        by_rule: bool,
    ) {
        let (stop_tx, mut stop) = oneshot::channel();
        let taken = {
            let mut entry = lock(&self.sharing.entry);
            entry
                .as_mut()
                .filter(|e| e.peer == pk && e.session == req.session)
                .map(|e| {
                    let stream = e.gate.take_over();
                    // Dropping the last one's `stop` ends it.
                    e.input = Some(InputEntry {
                        stream,
                        by_rule,
                        stop: Some(stop_tx),
                    });
                    (e.id, stream, e.gate.clone())
                })
        };
        // The session may have ended while its user was asked.
        let Some((id, stream, gate)) = taken else {
            return req.refuse().await;
        };
        if let Ok(a) = self.access.lock() {
            self.sharing.enforce(&a, None);
        }
        let accepted = tokio::select! {
            biased;
            _ = &mut stop => None,
            r = req.accept() => Some(r),
        };
        let pair = match accepted {
            Some(Ok(pair)) => Some(pair),
            _ => None,
        };
        let Some((mut send, mut recv)) = pair else {
            // The request failed, or the session ended while it waited.
            // Do not leave a stale InputEntry owning the gate.
            gate.release(stream);
            let mut entry = lock(&self.sharing.entry);
            if let Some(e) = entry.as_mut().filter(|e| e.id == id)
                && e.input.as_ref().is_some_and(|i| i.stream == stream)
            {
                e.input = None;
            }
            return;
        };
        self.log_session("screen.log", &format!("{peer} took control, session {id}"));
        self.emit(Event::ScreenInput {
            id,
            peer: peer.clone(),
            on: true,
        });
        // Read apart from the timeout: a read cut short loses its place.
        let (tx, rx) = mpsc::channel(256);
        let reader = async move {
            while let Ok(Some(ev)) = InputEvent::read(&mut recv).await {
                if tx.send(ev).await.is_err() {
                    break;
                }
            }
        };
        tokio::select! {
            _ = &mut stop => {}
            _ = async { tokio::join!(reader, act(&gate, stream, rx)) } => {}
        }
        let _ = send.finish();
        gate.release(stream);
        // Another stream that took over has said so itself.
        let replaced = {
            let mut entry = lock(&self.sharing.entry);
            let e = entry.as_mut().filter(|e| e.id == id);
            e.is_some_and(|e| match &e.input {
                Some(i) if i.stream != stream => true,
                _ => {
                    e.input = None;
                    false
                }
            })
        };
        if !replaced {
            self.emit(Event::ScreenInput {
                id,
                peer,
                on: false,
            });
        }
    }
}

/// Pass on what one input stream brings, until it ends. What is held is let
/// go when the viewer goes silent: its connection may take over a minute to
/// time out.
async fn act(gate: &Gate, stream: u64, mut rx: mpsc::Receiver<InputEvent>) {
    let mut held = false;
    loop {
        let ev = if held {
            match tokio::time::timeout(HELD_TIMEOUT, rx.recv()).await {
                Ok(ev) => ev,
                Err(_) => {
                    gate.release(stream);
                    held = false;
                    continue;
                }
            }
        } else {
            rx.recv().await
        };
        let Some(ev) = ev else { break };
        held = gate.pass(stream, ev);
    }
}

/// A member's screen, from [`Client::open_screen`]. Its methods can be
/// called from different threads; none from async code. Dropping it, or
/// [`ScreenView::close`], ends the session.
pub struct ScreenView {
    /// Not the client itself: a view left open must not keep a stopped
    /// device running.
    inner: Weak<Inner>,
    pk: PublicKey,
    session: SessionId,
    codec: Codec,
    tx: Mutex<Option<mpsc::UnboundedSender<ViewerFrame>>>,
    rx: Mutex<mpsc::Receiver<ScreenFrame>>,
}

impl ScreenView {
    #[must_use]
    pub fn codec(&self) -> Codec {
        self.codec
    }

    /// The next frame, waiting for it. `None` once there are no more:
    /// after [`ScreenFrame::End`], or without one when the connection
    /// broke. Decode every picture, in order.
    #[must_use]
    pub fn next(&self) -> Option<ScreenFrame> {
        lock(&self.rx).blocking_recv()
    }

    fn tell(&self, f: ViewerFrame) {
        if let Some(tx) = lock(&self.tx).as_ref() {
            let _ = tx.send(f);
        }
    }

    /// Picture `number` is decoded, and so are those before it. Say so for
    /// every one, or at least the newest: the member sends no more while it
    /// thinks this device is behind.
    pub fn shown(&self, number: u32) {
        self.tell(ViewerFrame::Shown(number));
    }

    /// The decoder lost its state.
    pub fn want_keyframe(&self) {
        self.tell(ViewerFrame::KeyframeWanted);
    }

    /// Other limits from now on; `max_fps` 0 pauses.
    pub fn set_limits(&self, limits: Limits) {
        self.tell(ViewerFrame::Limits(limits));
    }

    /// The member (npub) that relays the session now; `None` while the two
    /// devices reach each other directly, or no route is known. The route
    /// can change during a session: ask again every few seconds.
    #[must_use]
    pub fn through(&self) -> Option<String> {
        let inner = self.inner.upgrade()?;
        let rt = inner.rt().clone();
        let next = rt.block_on(inner.device.next_hop(&self.pk)).ok()??;
        (next != self.pk).then(|| noscat_core::npub(&next))
    }

    pub fn close(&self) {
        lock(&self.tx).take();
    }

    /// Ask to act on the screen. Blocks until the member answers, with
    /// [`Event::ScreenWaiting`] while it asks its user. Viewing goes on
    /// either way.
    pub fn open_input(&self) -> Result<ScreenInput, ClientError> {
        let gone = || ClientError::Stream("this device was stopped".into());
        let inner = self.inner.upgrade().ok_or_else(gone)?;
        let (pk, session) = (self.pk, self.session);
        let rt = inner.rt().clone();
        rt.block_on(async move {
            let c = inner.conn(pk).await?;
            let peer = noscat_core::npub(&pk);
            let (mut send, mut recv) = open_input(&c, session, || {
                inner.emit(Event::ScreenWaiting {
                    peer: peer.clone(),
                    input: true,
                });
            })
            .await?;
            let (tx, mut rx) = mpsc::unbounded_channel::<InputEvent>();
            let rt = inner.rt().clone();
            rt.spawn(async move {
                let writer = async {
                    let mut held = Held::default();
                    loop {
                        let ev = if held.is_empty() {
                            rx.recv().await
                        } else {
                            tokio::time::timeout(HELD_KEEPALIVE, rx.recv())
                                .await
                                .unwrap_or(Some(InputEvent::StillHere))
                        };
                        let Some(ev) = ev else { break };
                        if held.note(&ev) && send.write_all(&ev.encode()).await.is_err() {
                            break;
                        }
                    }
                };
                // The member sends nothing: its side ending is the end.
                let mut b = [0u8; 1];
                tokio::select! {
                    () = writer => {}
                    _ = recv.read(&mut b) => {}
                }
                let _ = send.finish();
                inner.emit(Event::ScreenInputEnded { peer });
            });
            Ok(ScreenInput { tx })
        })
    }
}

/// Control of the screen a [`ScreenView`] shows. Dropping it ends control.
pub struct ScreenInput {
    tx: mpsc::UnboundedSender<InputEvent>,
}

impl ScreenInput {
    /// `false` once control has ended.
    pub fn send(&self, ev: InputEvent) -> bool {
        self.tx.send(ev).is_ok()
    }
}

impl Client {
    // ---- screen ----------------------------------------------------------

    /// Share this device's screen through `host`, or stop (`None`), which
    /// ends the session. Off until called, each time the client starts:
    /// the app keeps the user's choice. The rules decide who gets in
    /// ([`AccessGroup::Screen`], [`AccessGroup::ScreenControl`]).
    pub fn share_screen(&self, host: Option<Arc<dyn ScreenHost>>) {
        let stop = host.is_none();
        *lock(&self.inner.sharing.host) = host;
        if stop {
            self.inner.sharing.end(None);
        }
        self.inner.rt().block_on(self.inner.refresh_offers());
    }

    /// The member viewing this device's screen, if one is. Show it for as
    /// long as it lasts.
    #[must_use]
    pub fn screen_session(&self) -> Option<ScreenSession> {
        lock(&self.inner.sharing.entry).as_ref().and_then(|e| {
            Some(ScreenSession {
                id: e.id,
                peer: noscat_core::npub(&e.peer),
                secs: e.since?.elapsed().as_secs(),
                input: e.input.is_some(),
            })
        })
    }

    /// End the session. Whether it was open.
    pub fn end_screen(&self, id: u64) -> bool {
        self.inner.sharing.end(Some(id))
    }

    /// Take control back and let the member go on viewing. Whether it had
    /// control.
    pub fn end_screen_input(&self, id: u64) -> bool {
        lock(&self.inner.sharing.entry)
            .as_mut()
            .filter(|e| e.id == id)
            .and_then(|e| e.input.as_mut())
            .and_then(|i| i.stop.take())
            .is_some_and(|stop| stop.send(()).is_ok())
    }

    /// See a member's screen (one whose [`crate::Member::screen`] offers
    /// it). Blocks until it starts, with [`Event::ScreenWaiting`] while the
    /// member asks its user. Refusals are `ClientError::Stream`.
    pub fn open_screen(&self, target: &str, limits: Limits) -> Result<ScreenView, ClientError> {
        let pk = parse_target(target)?;
        let inner = self.inner.clone();
        self.inner.rt().block_on(async move {
            let c = inner.conn(pk).await?;
            let peer = noscat_core::npub(&pk);
            let (session, codec, mut send, mut recv) =
                open_screen(&c, limits, &[Codec::Vp8], || {
                    inner.emit(Event::ScreenWaiting {
                        peer: peer.clone(),
                        input: false,
                    });
                })
                .await?;
            let (tx, mut out) = mpsc::unbounded_channel::<ViewerFrame>();
            // Few: a slow decoder holds up the stream, not this device's
            // memory.
            let (frames, rx) = mpsc::channel(4);
            let files_wait = inner.give_way.session(c.inner.clone());
            let began = Instant::now();
            let link = inner.session_link(pk, c.inner.clone()).await;
            // Not the client itself, as in [`ScreenView`].
            let log = Arc::downgrade(&inner);
            inner.rt().spawn(async move {
                let writer = async {
                    while let Some(f) = out.recv().await {
                        if send.write_all(&f.encode()).await.is_err() {
                            break;
                        }
                    }
                };
                let reader = async {
                    while let Ok(Some(f)) = ScreenFrame::read(&mut recv).await {
                        let last = matches!(f, ScreenFrame::End(_));
                        if frames.send(f).await.is_err() || last {
                            break;
                        }
                    }
                };
                tokio::select! {
                    () = writer => {}
                    () = reader => {}
                }
                let _ = send.finish();
                drop(files_wait);
                if let Some(me) = log.upgrade() {
                    let link = me.link_words(&link).await;
                    let secs = began.elapsed().as_secs();
                    me.log_session("screen.log", &format!("viewed {peer} for {secs} s: {link}"));
                }
            });
            Ok(ScreenView {
                inner: Arc::downgrade(&inner),
                pk,
                session,
                codec,
                tx: Mutex::new(Some(tx)),
                rx: Mutex::new(rx),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(usage: u16, down: bool) -> InputEvent {
        InputEvent::Key { usage, down }
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_viewer_lets_go_of_its_keys() {
        let (events, got) = std_mpsc::channel();
        let gate = Arc::new(Gate {
            tx: events,
            state: Mutex::default(),
        });
        let stream = gate.take_over();
        let (tx, rx) = mpsc::channel(8);
        let g = gate.clone();
        let task = tokio::spawn(async move { act(&g, stream, rx).await });
        let next = || match got.try_recv() {
            Ok(ScreenHostEvent::Input(ev)) => Some(ev),
            _ => None,
        };

        tx.send(key(4, true)).await.unwrap();
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            tx.send(InputEvent::StillHere).await.unwrap();
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(next(), Some(key(4, true)));
        assert_eq!(next(), None, "still here keeps it held");

        tokio::time::sleep(HELD_TIMEOUT).await;
        assert_eq!(next(), Some(key(4, false)), "silence lets it go");

        // Another stream takes over: the first holds nothing and passes
        // nothing from then on.
        tx.send(key(5, true)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(1)).await;
        gate.take_over();
        tx.send(key(6, true)).await.unwrap();
        drop(tx);
        task.await.unwrap();
        assert_eq!(next(), Some(key(5, true)));
        assert_eq!(next(), Some(key(5, false)));
        assert_eq!(next(), None);
    }
}
