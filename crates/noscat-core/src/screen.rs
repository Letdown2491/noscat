//! Screen (tag 7) and Screen input (tag 8): a member sees this device's
//! screen, and with a permission of its own acts on it. This module is the
//! wire format (`docs/nip-noscat.md`); sessions, permissions and the
//! capture itself are the client's and the apps'.

use std::collections::BTreeSet;
use std::time::Duration;

use quinn::{RecvStream, SendStream};
use tokio::io::{AsyncRead, AsyncReadExt as _};

use crate::apps::{
    AppError, FAIL, NOT_PERMITTED, OK, WAITING, read_u8, read_u16, stream_err, write,
};
use crate::streams::Connection;

pub(crate) const TAG_SCREEN: u8 = 7;
pub(crate) const TAG_SCREEN_INPUT: u8 = 8;
const BUSY: u8 = 4;
const NO_CODEC: u8 = 5;

/// Largest payload from the device being viewed (one encoded picture).
pub const MAX_PICTURE: usize = 8 << 20;
/// Largest payload from the viewer, and largest request header.
const MAX_VIEWER_FRAME: usize = 1024;
/// While the viewer holds a key or button it sends an event this often.
pub const HELD_KEEPALIVE: Duration = Duration::from_secs(1);
/// Held keys and buttons are released after this long without an event.
pub const HELD_TIMEOUT: Duration = Duration::from_secs(3);

/// How the pictures are encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Codec {
    Vp8,
}

impl Codec {
    fn byte(self) -> u8 {
        match self {
            Codec::Vp8 => 1,
        }
    }

    fn from_byte(b: u8) -> Option<Self> {
        (b == 1).then_some(Codec::Vp8)
    }
}

/// The largest pictures and the highest rate the viewer wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// 0: any.
    pub max_width: u16,
    /// 0: any.
    pub max_height: u16,
    /// 0 pauses the video.
    pub max_fps: u8,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_width: 0,
            max_height: 0,
            max_fps: 30,
        }
    }
}

impl Limits {
    fn encode(self) -> [u8; 5] {
        let (w, h) = (self.max_width.to_be_bytes(), self.max_height.to_be_bytes());
        [w[0], w[1], h[0], h[1], self.max_fps]
    }

    fn decode(b: &[u8]) -> Self {
        Self {
            max_width: u16::from_be_bytes([b[0], b[1]]),
            max_height: u16::from_be_bytes([b[2], b[3]]),
            max_fps: b[4],
        }
    }
}

/// What a device says of its screen in its adverts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ScreenOffer {
    /// It does not share its screen (or predates it).
    #[default]
    None,
    View,
    /// It takes input too.
    Control,
}

impl ScreenOffer {
    /// The value of the advert's `screen` tag.
    #[must_use]
    pub fn tag(self) -> Option<&'static str> {
        match self {
            ScreenOffer::None => None,
            ScreenOffer::View => Some("view"),
            ScreenOffer::Control => Some("control"),
        }
    }

    /// The inverse of [`ScreenOffer::tag`]. A value this version does not
    /// know still means the screen can be viewed.
    #[must_use]
    pub fn from_tag(tag: Option<&str>) -> Self {
        match tag {
            None => ScreenOffer::None,
            Some("control") => ScreenOffer::Control,
            Some(_) => ScreenOffer::View,
        }
    }
}

/// Why a session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// Stopped on the device being viewed.
    Stopped,
    /// Its screen can no longer be captured.
    CaptureEnded,
    /// Its rules no longer allow this viewer.
    NotPermitted,
}

impl EndReason {
    fn byte(self) -> u8 {
        match self {
            EndReason::Stopped => 0,
            EndReason::CaptureEnded => 1,
            EndReason::NotPermitted => 2,
        }
    }
}

/// One encoded picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picture {
    /// From 1, one more for each.
    pub number: u32,
    pub keyframe: bool,
    /// When it was captured, in microseconds since the session started.
    pub time_us: u64,
    pub data: Vec<u8>,
}

/// From the device being viewed to the viewer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScreenFrame {
    /// The size of the pictures that follow; the next is a keyframe.
    Format {
        width: u16,
        height: u16,
    },
    Picture(Picture),
    /// The last frame.
    End(EndReason),
}

/// From the viewer to the device being viewed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewerFrame {
    /// The newest picture decoded.
    Shown(u32),
    KeyframeWanted,
    Limits(Limits),
}

fn frame(ty: u8, parts: &[&[u8]]) -> Vec<u8> {
    let len = parts.iter().map(|p| p.len()).sum::<usize>();
    let mut out = Vec::with_capacity(5 + len);
    out.push(ty);
    out.extend_from_slice(&u32::try_from(len).unwrap_or(u32::MAX).to_be_bytes());
    for p in parts {
        out.extend_from_slice(p);
    }
    out
}

/// One `[u8 type][u32 len][payload]`; `None` at a clean end between frames.
async fn read_frame<R: AsyncRead + Unpin>(
    r: &mut R,
    max: usize,
) -> Result<Option<(u8, Vec<u8>)>, AppError> {
    let Some(ty) = first_byte(r).await? else {
        return Ok(None);
    };
    let len = r.read_u32().await? as usize;
    if len > max {
        return Err(AppError::Protocol("screen frame too long"));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await?;
    Ok(Some((ty, body)))
}

async fn first_byte<R: AsyncRead + Unpin>(r: &mut R) -> Result<Option<u8>, AppError> {
    match r.read_u8().await {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(None),
        Err(e) => Err(e.into()),
    }
}

impl ScreenFrame {
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        match self {
            ScreenFrame::Format { width, height } => {
                frame(0, &[&width.to_be_bytes(), &height.to_be_bytes()])
            }
            ScreenFrame::Picture(p) => frame(
                1,
                &[
                    &p.number.to_be_bytes(),
                    &[u8::from(p.keyframe)],
                    &p.time_us.to_be_bytes(),
                    &p.data,
                ],
            ),
            ScreenFrame::End(why) => frame(2, &[&[why.byte()]]),
        }
    }

    /// Read one frame; `Ok(None)` at a clean end between frames. Unknown
    /// types are skipped.
    pub async fn read<R: AsyncRead + Unpin>(r: &mut R) -> Result<Option<Self>, AppError> {
        loop {
            let Some((ty, mut b)) = read_frame(r, MAX_PICTURE).await? else {
                return Ok(None);
            };
            return Ok(Some(match (ty, b.len()) {
                (0, 4..) => ScreenFrame::Format {
                    width: u16::from_be_bytes([b[0], b[1]]),
                    height: u16::from_be_bytes([b[2], b[3]]),
                },
                (1, 13..) => {
                    let data = b.split_off(13);
                    ScreenFrame::Picture(Picture {
                        number: u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
                        keyframe: b[4] & 1 != 0,
                        time_us: u64::from_be_bytes([
                            b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12],
                        ]),
                        data,
                    })
                }
                (2, 1..) => ScreenFrame::End(match b[0] {
                    1 => EndReason::CaptureEnded,
                    2 => EndReason::NotPermitted,
                    _ => EndReason::Stopped,
                }),
                (0..=2, _) => return Err(AppError::Protocol("screen frame length")),
                _ => continue,
            }));
        }
    }
}

impl ViewerFrame {
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        match self {
            ViewerFrame::Shown(n) => frame(0, &[&n.to_be_bytes()]),
            ViewerFrame::KeyframeWanted => frame(1, &[]),
            ViewerFrame::Limits(l) => frame(2, &[&l.encode()]),
        }
    }

    /// As [`ScreenFrame::read`].
    pub async fn read<R: AsyncRead + Unpin>(r: &mut R) -> Result<Option<Self>, AppError> {
        loop {
            let Some((ty, b)) = read_frame(r, MAX_VIEWER_FRAME).await? else {
                return Ok(None);
            };
            return Ok(Some(match (ty, b.len()) {
                (0, 4..) => ViewerFrame::Shown(u32::from_be_bytes([b[0], b[1], b[2], b[3]])),
                (1, _) => ViewerFrame::KeyframeWanted,
                (2, 5..) => ViewerFrame::Limits(Limits::decode(&b)),
                (0..=2, _) => return Err(AppError::Protocol("viewer frame length")),
                _ => continue,
            }));
        }
    }
}

/// A mouse button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Button {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

impl Button {
    const ALL: [Button; 5] = [
        Button::Left,
        Button::Right,
        Button::Middle,
        Button::Back,
        Button::Forward,
    ];
}

/// Something the viewer does on the screen it sees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputEvent {
    /// To a place on the picture: 0 to 65535 across and down.
    MoveTo {
        x: u16,
        y: u16,
    },
    /// By this many pixels of the screen being viewed.
    MoveBy {
        dx: i16,
        dy: i16,
    },
    Button {
        button: Button,
        down: bool,
    },
    /// In 1/120 of a wheel step, positive to the right and down.
    Scroll {
        dx: i16,
        dy: i16,
    },
    /// A physical key: a USB HID usage of the keyboard page.
    Key {
        usage: u16,
        down: bool,
    },
    /// Text to type as it is.
    Text(String),
    /// Nothing new: what is held is still held.
    StillHere,
}

impl InputEvent {
    /// The event on the wire. Text longer than one event takes becomes
    /// several.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let ev = |ty: u8, body: &[u8]| {
            let mut out = vec![ty, u8::try_from(body.len()).unwrap_or(u8::MAX)];
            out.extend_from_slice(body);
            out
        };
        let pair = |a: [u8; 2], b: [u8; 2]| [a[0], a[1], b[0], b[1]];
        match self {
            InputEvent::MoveTo { x, y } => ev(0, &pair(x.to_be_bytes(), y.to_be_bytes())),
            InputEvent::MoveBy { dx, dy } => ev(1, &pair(dx.to_be_bytes(), dy.to_be_bytes())),
            InputEvent::Button { button, down } => ev(2, &[*button as u8, u8::from(*down)]),
            InputEvent::Scroll { dx, dy } => ev(3, &pair(dx.to_be_bytes(), dy.to_be_bytes())),
            InputEvent::Key { usage, down } => {
                let u = usage.to_be_bytes();
                ev(4, &[u[0], u[1], u8::from(*down)])
            }
            InputEvent::Text(t) => {
                let mut out = Vec::new();
                let mut rest = t.as_str();
                while !rest.is_empty() {
                    let mut n = rest.len().min(usize::from(u8::MAX));
                    while !rest.is_char_boundary(n) {
                        n -= 1;
                    }
                    let (now, later) = rest.split_at(n);
                    out.extend(ev(5, now.as_bytes()));
                    rest = later;
                }
                out
            }
            InputEvent::StillHere => ev(6, &[]),
        }
    }

    /// Read one event; `Ok(None)` at a clean end. Types, buttons and text
    /// this version cannot read are skipped.
    pub async fn read<R: AsyncRead + Unpin>(r: &mut R) -> Result<Option<Self>, AppError> {
        loop {
            let Some(ty) = first_byte(r).await? else {
                return Ok(None);
            };
            let mut b = vec![0u8; usize::from(r.read_u8().await?)];
            r.read_exact(&mut b).await?;
            let i = |at: usize| i16::from_be_bytes([b[at], b[at + 1]]);
            let u = |at: usize| u16::from_be_bytes([b[at], b[at + 1]]);
            return Ok(Some(match (ty, b.len()) {
                (0, 4..) => InputEvent::MoveTo { x: u(0), y: u(2) },
                (1, 4..) => InputEvent::MoveBy { dx: i(0), dy: i(2) },
                (2, 2..) => match Button::ALL.get(usize::from(b[0])) {
                    Some(button) => InputEvent::Button {
                        button: *button,
                        down: b[1] != 0,
                    },
                    None => continue,
                },
                (3, 4..) => InputEvent::Scroll { dx: i(0), dy: i(2) },
                (4, 3..) => InputEvent::Key {
                    usage: u(0),
                    down: b[2] != 0,
                },
                (5, _) => match String::from_utf8(b) {
                    Ok(t) => InputEvent::Text(t),
                    Err(_) => continue,
                },
                (6, _) => InputEvent::StillHere,
                (0..=4, _) => return Err(AppError::Protocol("input event length")),
                _ => continue,
            }));
        }
    }
}

/// The keys and buttons held down, so that they can be let go when their
/// viewer is gone.
#[derive(Debug, Default)]
pub struct Held {
    keys: BTreeSet<u16>,
    buttons: BTreeSet<Button>,
}

/// More keys than this at once are not a person typing: later ones are
/// refused rather than tracked.
const MAX_HELD: usize = 32;

impl Held {
    /// Follow `ev`. `false` when it must not be passed on: a press past the
    /// most tracked, which could not be let go again.
    pub fn note(&mut self, ev: &InputEvent) -> bool {
        match ev {
            InputEvent::Key { usage, down: true } => {
                if self.keys.len() >= MAX_HELD && !self.keys.contains(usage) {
                    return false;
                }
                self.keys.insert(*usage);
            }
            InputEvent::Key { usage, down: false } => {
                self.keys.remove(usage);
            }
            InputEvent::Button { button, down: true } => {
                self.buttons.insert(*button);
            }
            InputEvent::Button {
                button,
                down: false,
            } => {
                self.buttons.remove(button);
            }
            _ => {}
        }
        true
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty()
    }

    /// The events that let go of everything held; nothing is held after.
    pub fn release(&mut self) -> Vec<InputEvent> {
        let buttons =
            std::mem::take(&mut self.buttons)
                .into_iter()
                .map(|button| InputEvent::Button {
                    button,
                    down: false,
                });
        let keys = std::mem::take(&mut self.keys)
            .into_iter()
            .map(|usage| InputEvent::Key { usage, down: false });
        buttons.chain(keys).collect()
    }
}

/// Ties a session's other streams to it.
pub type SessionId = [u8; 16];

/// Ask to see a member's screen. `waiting` runs each time the member says
/// it is asking its user. Then [`ScreenFrame`]s arrive and
/// [`ViewerFrame`]s go back.
pub async fn open_screen(
    conn: &Connection,
    limits: Limits,
    codecs: &[Codec],
    mut waiting: impl FnMut() + Send,
) -> Result<(SessionId, Codec, SendStream, RecvStream), AppError> {
    let (mut s, mut r) = conn.inner.open_bi().await.map_err(stream_err)?;
    let mut head = limits.encode().to_vec();
    let codecs = &codecs[..codecs.len().min(16)];
    head.push(u8::try_from(codecs.len()).unwrap_or(0));
    head.extend(codecs.iter().map(|c| c.byte()));
    let mut out = vec![TAG_SCREEN];
    out.extend_from_slice(&u16::try_from(head.len()).unwrap_or(0).to_be_bytes());
    out.extend_from_slice(&head);
    write(&mut s, &out).await?;
    answer(&mut r, &mut waiting).await?;
    let mut id = SessionId::default();
    r.read_exact(&mut id).await.map_err(stream_err)?;
    let codec = Codec::from_byte(read_u8(&mut r).await?)
        .filter(|c| codecs.contains(c))
        .ok_or(AppError::Protocol("screen codec"))?;
    Ok((id, codec, s, r))
}

/// Ask to act on the screen this device is viewing in `session`. Then
/// [`InputEvent`]s go out; the member finishing its side ends control.
pub async fn open_input(
    conn: &Connection,
    session: SessionId,
    mut waiting: impl FnMut() + Send,
) -> Result<(SendStream, RecvStream), AppError> {
    let (mut s, mut r) = conn.inner.open_bi().await.map_err(stream_err)?;
    // Input goes ahead of a file sent on the same connection.
    let _ = s.set_priority(1);
    let mut out = vec![TAG_SCREEN_INPUT];
    out.extend_from_slice(&session);
    write(&mut s, &out).await?;
    answer(&mut r, &mut waiting).await?;
    Ok((s, r))
}

async fn answer(r: &mut RecvStream, waiting: &mut (impl FnMut() + Send)) -> Result<(), AppError> {
    loop {
        return match read_u8(r).await? {
            OK => Ok(()),
            WAITING => {
                waiting();
                continue;
            }
            NOT_PERMITTED => Err(AppError::NotPermitted),
            BUSY => Err(AppError::Busy),
            NO_CODEC => Err(AppError::NoCodec),
            _ => Err(AppError::Unavailable),
        };
    }
}

/// Why a Screen request is turned down (rules answer with
/// [`crate::apps::Incoming::not_permitted`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Unavailable,
    /// Another device is viewing.
    Busy,
    NoCodec,
}

/// A member asks to see this device's screen.
#[derive(Debug)]
pub struct IncomingScreen {
    pub limits: Limits,
    /// The codecs it decodes that this version knows, best first.
    pub codecs: Vec<Codec>,
    pub(crate) s: SendStream,
    r: RecvStream,
}

impl IncomingScreen {
    pub(crate) async fn read(s: SendStream, mut r: RecvStream) -> Result<Self, AppError> {
        let len = usize::from(read_u16(&mut r).await?);
        if !(6..=MAX_VIEWER_FRAME).contains(&len) {
            return Err(AppError::Protocol("screen header length"));
        }
        let mut b = vec![0u8; len];
        r.read_exact(&mut b).await.map_err(stream_err)?;
        let codecs = b
            .get(6..6 + usize::from(b[5]))
            .ok_or(AppError::Protocol("screen codecs"))?;
        Ok(Self {
            limits: Limits::decode(&b),
            codecs: codecs.iter().filter_map(|c| Codec::from_byte(*c)).collect(),
            s,
            r,
        })
    }

    /// Tell the viewer this device is asking its user.
    pub async fn waiting(&mut self) {
        let _ = write(&mut self.s, &[WAITING]).await;
    }

    /// The session starts: take the streams.
    pub async fn accept(
        mut self,
        session: SessionId,
        codec: Codec,
    ) -> Result<(SendStream, RecvStream), AppError> {
        let mut out = vec![OK];
        out.extend_from_slice(&session);
        out.push(codec.byte());
        write(&mut self.s, &out).await?;
        Ok((self.s, self.r))
    }

    pub async fn refuse(mut self, why: Refusal) {
        let status = match why {
            Refusal::Unavailable => FAIL,
            Refusal::Busy => BUSY,
            Refusal::NoCodec => NO_CODEC,
        };
        let _ = write(&mut self.s, &[status]).await;
        let _ = self.s.finish();
    }
}

/// A member asks to act on the screen it is viewing.
#[derive(Debug)]
pub struct IncomingInput {
    pub session: SessionId,
    pub(crate) s: SendStream,
    r: RecvStream,
}

impl IncomingInput {
    pub(crate) async fn read(s: SendStream, mut r: RecvStream) -> Result<Self, AppError> {
        let mut session = SessionId::default();
        r.read_exact(&mut session).await.map_err(stream_err)?;
        Ok(Self { session, s, r })
    }

    /// Tell the viewer this device is asking its user.
    pub async fn waiting(&mut self) {
        let _ = write(&mut self.s, &[WAITING]).await;
    }

    pub async fn accept(mut self) -> Result<(SendStream, RecvStream), AppError> {
        write(&mut self.s, &[OK]).await?;
        Ok((self.s, self.r))
    }

    /// No such session, or no input here.
    pub async fn refuse(mut self) {
        let _ = write(&mut self.s, &[FAIL]).await;
        let _ = self.s.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frames_round_trip_and_unknown_ones_are_skipped() {
        let sent = [
            ScreenFrame::Format {
                width: 1920,
                height: 1200,
            },
            ScreenFrame::Picture(Picture {
                number: 7,
                keyframe: true,
                time_us: 1 << 40,
                data: vec![1, 2, 3],
            }),
            ScreenFrame::End(EndReason::NotPermitted),
        ];
        let mut wire = frame(9, &[b"from a later version"]);
        for f in &sent {
            wire.extend(f.encode());
        }
        let mut r = &wire[..];
        for f in sent {
            assert_eq!(ScreenFrame::read(&mut r).await.unwrap(), Some(f));
        }
        assert_eq!(ScreenFrame::read(&mut r).await.unwrap(), None);

        let limits = Limits {
            max_width: 1080,
            max_height: 0,
            max_fps: 0,
        };
        for f in [
            ViewerFrame::Shown(9),
            ViewerFrame::KeyframeWanted,
            ViewerFrame::Limits(limits),
        ] {
            assert_eq!(
                ViewerFrame::read(&mut &f.encode()[..]).await.unwrap(),
                Some(f)
            );
        }
    }

    #[tokio::test]
    async fn malformed_frames_are_errors_not_panics() {
        for wire in [
            frame(0, &[&[1, 2, 3]]),
            frame(1, &[&[0; 12]]),
            frame(2, &[]),
            vec![1, 0xff, 0xff, 0xff, 0xff],
            vec![1, 0, 0],
        ] {
            assert!(ScreenFrame::read(&mut &wire[..]).await.is_err(), "{wire:?}");
        }
        let long = frame(9, &[&vec![0; MAX_VIEWER_FRAME + 1]]);
        assert!(ViewerFrame::read(&mut &long[..]).await.is_err());
        for wire in [vec![0u8, 3, 1, 2, 3], vec![4, 2, 0, 4], vec![5, 9, b'a']] {
            assert!(InputEvent::read(&mut &wire[..]).await.is_err(), "{wire:?}");
        }
    }

    #[tokio::test]
    async fn input_round_trips_and_long_text_is_split_between_characters() {
        let sent = [
            InputEvent::MoveTo { x: 0, y: u16::MAX },
            InputEvent::MoveBy { dx: -5, dy: 300 },
            InputEvent::Button {
                button: Button::Forward,
                down: true,
            },
            InputEvent::Scroll { dx: 0, dy: -120 },
            InputEvent::Key {
                usage: 0xe3,
                down: false,
            },
            InputEvent::Text("héllo".into()),
            InputEvent::StillHere,
        ];
        // An unknown type and an unknown button come first.
        let mut wire = vec![200, 1, 0, 2, 2, 77, 1];
        for e in &sent {
            wire.extend(e.encode());
        }
        let mut r = &wire[..];
        for e in sent {
            assert_eq!(InputEvent::read(&mut r).await.unwrap(), Some(e));
        }
        assert_eq!(InputEvent::read(&mut r).await.unwrap(), None);

        let long = "aé€".repeat(200);
        let wire = InputEvent::Text(long.clone()).encode();
        let (mut r, mut got) = (&wire[..], String::new());
        while let Some(InputEvent::Text(t)) = InputEvent::read(&mut r).await.unwrap() {
            got.push_str(&t);
        }
        assert_eq!(got, long);
    }

    #[test]
    fn what_is_held_is_let_go_once() {
        let mut h = Held::default();
        let key = |usage, down| InputEvent::Key { usage, down };
        let button = |down| InputEvent::Button {
            button: Button::Left,
            down,
        };
        for e in [key(4, true), key(5, true), key(4, false), button(true)] {
            assert!(h.note(&e));
        }
        assert_eq!(h.release(), [button(false), key(5, false)]);
        assert!(h.is_empty() && h.release().is_empty());
        for usage in 0..32 {
            assert!(h.note(&key(usage, true)));
        }
        assert!(!h.note(&key(99, true)), "too many keys at once");
        assert!(h.note(&key(3, true)), "a repeat of a held key is fine");
        assert_eq!(h.release().len(), 32);
    }

    #[test]
    fn the_advert_says_what_is_offered() {
        for o in [ScreenOffer::None, ScreenOffer::View, ScreenOffer::Control] {
            assert_eq!(ScreenOffer::from_tag(o.tag()), o);
        }
        assert_eq!(ScreenOffer::from_tag(Some("later")), ScreenOffer::View);
    }
}
