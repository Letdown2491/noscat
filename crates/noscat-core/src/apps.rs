//! App protocols on QUIC streams between members: file transfer, text
//! (chat and clipboard) and TCP forwarding.
//!
//! Every stream is bidirectional and starts with a one-byte service tag
//! and a service header from the opener; the accepter answers with a
//! status. Peers are already authenticated: a stream only exists between
//! two current members (see `crate::streams`). The wire format is in
//! `docs/nip-noscat.md`.
//!
//! - File: `[1][u16 name_len][name][u64 size][32 sha256]`. The receiver
//!   answers with the `u64` offset to resume from (`u64::MAX` = refused);
//!   the sender streams the rest; the receiver verifies the whole file and
//!   answers `0` (verified) or `1` (mismatch). A partial receive leaves
//!   `<name>.noscat-part` plus a `.noscat-sha` sidecar, so a resend of the
//!   same file resumes.
//! - Text: `[2][u8 kind][u32 len][utf8]`, answered `0` once received.
//! - Forward: `[3][u16 port]`, answered `0` (bridged) or `1` (refused),
//!   then raw bytes both ways.
//! - Open: `[5][u8 len][service name]`, a forward to a service by name,
//!   answered and then carried as a forward. Only for members whose
//!   adverts say they understand it (`["open", "1"]`): an older member
//!   ends a stream with a tag it does not know instead of refusing it.
//! - Services: `[9]` and a list (`crate::services::encode_list`), answered
//!   `0`: what the opener offers this member besides what its advert
//!   names. Only for members whose adverts say `["lists", "1"]`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use quinn::{RecvStream, SendStream};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _, AsyncWriteExt as _};

use crate::screen::{IncomingInput, IncomingScreen, TAG_SCREEN, TAG_SCREEN_INPUT};
use crate::streams::Connection;

const TAG_FILE: u8 = 1;
const TAG_TEXT: u8 = 2;
const TAG_FORWARD: u8 = 3;
const TAG_TERMINAL: u8 = 4;
const TAG_OPEN: u8 = 5;
const TAG_RELAY: u8 = 6;
// 7 and 8: the screen (`crate::screen`).
const TAG_SERVICES: u8 = 9;
pub(crate) const OK: u8 = 0;
pub(crate) const FAIL: u8 = 1;
/// The receiver's access rules do not let this sender do this (text and
/// forward answers; older senders read it as a plain refusal).
pub(crate) const NOT_PERMITTED: u8 = 2;
/// Control protocols: the host is asking its user; the answer follows.
pub(crate) const WAITING: u8 = 3;
const REFUSED_OFFSET: u64 = u64::MAX;
/// The file answer for "not permitted".
const NOT_PERMITTED_OFFSET: u64 = u64::MAX ^ 1;
/// Longest text message.
pub const MAX_TEXT: usize = 64 * 1024;
const MAX_NAME: usize = 255;
const CHUNK: usize = 64 * 1024;
/// Suffix of a partial receive and of its sha256 sidecar.
pub const PART_SUFFIX: &str = ".noscat-part";
const SHA_SUFFIX: &str = ".noscat-sha";

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("stream: {0}")]
    Stream(String),
    #[error("protocol: {0}")]
    Protocol(&'static str),
    #[error("the receiver refused the transfer")]
    Refused,
    /// The receiver's access settings do not allow this from this device.
    /// It does not say which: a member could look for names that way.
    #[error("no such service, or this device is not allowed to use it")]
    NoService,
    #[error("not permitted: the member does not allow this from this device")]
    NotPermitted,
    /// The member does not offer this (a terminal on a phone).
    #[error("the member does not offer this")]
    Unavailable,
    /// Another device is viewing the member's screen.
    #[error("another device is viewing this screen")]
    Busy,
    /// The two devices have no video codec in common.
    #[error("the two devices have no video format in common")]
    NoCodec,
    #[error("the received file did not match its sha256")]
    Mismatch,
}

pub(crate) fn stream_err<E: std::fmt::Display>(e: E) -> AppError {
    AppError::Stream(e.to_string())
}

/// What a text message is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextKind {
    Chat,
    Clipboard,
}

impl TextKind {
    fn byte(self) -> u8 {
        match self {
            Self::Chat => 0,
            Self::Clipboard => 1,
        }
    }
    fn from_byte(b: u8) -> Option<Self> {
        match b {
            0 => Some(Self::Chat),
            1 => Some(Self::Clipboard),
            _ => None,
        }
    }
}

pub(crate) async fn read_u8(r: &mut RecvStream) -> Result<u8, AppError> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b).await.map_err(stream_err)?;
    Ok(b[0])
}

pub(crate) async fn read_u16(r: &mut RecvStream) -> Result<u16, AppError> {
    let mut b = [0u8; 2];
    r.read_exact(&mut b).await.map_err(stream_err)?;
    Ok(u16::from_be_bytes(b))
}

async fn read_u32(r: &mut RecvStream) -> Result<u32, AppError> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).await.map_err(stream_err)?;
    Ok(u32::from_be_bytes(b))
}

async fn read_u64(r: &mut RecvStream) -> Result<u64, AppError> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b).await.map_err(stream_err)?;
    Ok(u64::from_be_bytes(b))
}

pub(crate) async fn write(s: &mut SendStream, b: &[u8]) -> Result<(), AppError> {
    s.write_all(b).await.map_err(stream_err)
}

// ---- sending -----------------------------------------------------------

/// Send a text message and wait for the receiver to confirm it.
pub async fn send_text(conn: &Connection, kind: TextKind, text: &str) -> Result<(), AppError> {
    if text.len() > MAX_TEXT {
        return Err(AppError::Protocol("text too long"));
    }
    let (mut s, mut r) = conn.inner.open_bi().await.map_err(stream_err)?;
    let mut head = vec![TAG_TEXT, kind.byte()];
    head.extend_from_slice(&u32::try_from(text.len()).unwrap_or(u32::MAX).to_be_bytes());
    head.extend_from_slice(text.as_bytes());
    write(&mut s, &head).await?;
    s.finish().map_err(stream_err)?;
    match read_u8(&mut r).await? {
        OK => Ok(()),
        NOT_PERMITTED => Err(AppError::NotPermitted),
        _ => Err(AppError::Refused),
    }
}

/// Hash a file (used before sending, so the receiver can verify and
/// resume).
pub async fn sha256_file(path: &Path) -> Result<[u8; 32], AppError> {
    let mut f = tokio::fs::File::open(path).await?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = f.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().into())
}

/// Send a file. `progress(sent, total)` is called as bytes go out
/// (`sent` counts the resumed prefix too). It goes slower while a screen
/// session in `sessions` needs the link.
pub async fn send_file(
    conn: &Connection,
    path: &Path,
    sessions: &crate::pace::GiveWay,
    mut progress: impl FnMut(u64, u64) + Send,
) -> Result<(), AppError> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or(AppError::Protocol("file name is not UTF-8"))?;
    if name.len() > MAX_NAME {
        return Err(AppError::Protocol("file name too long"));
    }
    let size = tokio::fs::metadata(path).await?.len();
    let sha = sha256_file(path).await?;
    let (mut s, mut r) = conn.inner.open_bi().await.map_err(stream_err)?;
    let mut head = vec![TAG_FILE];
    head.extend_from_slice(&u16::try_from(name.len()).unwrap_or(0).to_be_bytes());
    head.extend_from_slice(name.as_bytes());
    head.extend_from_slice(&size.to_be_bytes());
    head.extend_from_slice(&sha);
    write(&mut s, &head).await?;
    let offset = read_u64(&mut r).await?;
    if offset == REFUSED_OFFSET {
        return Err(AppError::Refused);
    }
    if offset == NOT_PERMITTED_OFFSET {
        return Err(AppError::NotPermitted);
    }
    if offset > size {
        return Err(AppError::Protocol("resume offset past the end"));
    }
    let mut f = tokio::fs::File::open(path).await?;
    f.seek(std::io::SeekFrom::Start(offset)).await?;
    let mut sent = offset;
    progress(sent, size);
    let _window = Window::new(conn);
    // Anything else on the connection goes first.
    let _ = s.set_priority(-1);
    let mut unmeasured = u64::MAX;
    let mut buf = vec![0u8; CHUNK];
    while sent < size {
        if unmeasured >= 1 << 20 {
            Window::fit(conn);
            unmeasured = 0;
        }
        let want = usize::try_from((size - sent).min(CHUNK as u64)).unwrap_or(CHUNK);
        let n = f.read(&mut buf[..want]).await?;
        if n == 0 {
            return Err(AppError::Protocol("file shrank while sending"));
        }
        let mut rest = &buf[..n];
        while !rest.is_empty() {
            let (now, later) = rest.split_at(sessions.turn(rest.len()).await);
            write(&mut s, now).await?;
            rest = later;
        }
        sent += n as u64;
        unmeasured += n as u64;
        progress(sent, size);
    }
    s.finish().map_err(stream_err)?;
    match read_u8(&mut r).await? {
        OK => Ok(()),
        _ => Err(AppError::Mismatch),
    }
}

/// While a file is sent, its connection buffers little more than is on the
/// way. A full buffer would still have to go out, at full speed, after a
/// screen session starts and asks the file to give way.
struct Window<'a>(&'a Connection);

impl<'a> Window<'a> {
    fn new(conn: &'a Connection) -> Self {
        Self(conn)
    }

    fn fit(conn: &Connection) {
        let on_the_way = conn.inner.stats().path.cwnd;
        let most = (1 << 20) + on_the_way.saturating_mul(2);
        conn.inner
            .set_send_window(most.min(crate::streams::SEND_WINDOW));
    }
}

impl Drop for Window<'_> {
    fn drop(&mut self) {
        self.0.inner.set_send_window(crate::streams::SEND_WINDOW);
    }
}

/// Open a forwarded TCP connection to `port` on the member (0 = its
/// default bridge). Returns the raw stream pair once the member accepted.
pub async fn open_forward(
    conn: &Connection,
    port: u16,
) -> Result<(SendStream, RecvStream), AppError> {
    let (mut s, mut r) = conn.inner.open_bi().await.map_err(stream_err)?;
    let mut head = vec![TAG_FORWARD];
    head.extend_from_slice(&port.to_be_bytes());
    write(&mut s, &head).await?;
    match read_u8(&mut r).await? {
        OK => Ok((s, r)),
        NOT_PERMITTED => Err(AppError::NotPermitted),
        _ => Err(AppError::NoService),
    }
}

/// Open the member's own relay: the pair then carries a WebSocket.
pub async fn open_relay(conn: &Connection) -> Result<(SendStream, RecvStream), AppError> {
    let (mut s, mut r) = conn.inner.open_bi().await.map_err(stream_err)?;
    write(&mut s, &[TAG_RELAY]).await?;
    match read_u8(&mut r).await? {
        OK => Ok((s, r)),
        _ => Err(AppError::Refused),
    }
}

/// Open the member's service called `name` (a forward by name, Open, tag
/// 5): the member applies that service's rule. Only for members that
/// advertise it; others take [`open_forward`] by port.
pub async fn open_service(
    conn: &Connection,
    name: &str,
) -> Result<(SendStream, RecvStream), AppError> {
    if !crate::services::valid_label(name) {
        return Err(AppError::Protocol("service name"));
    }
    let (mut s, mut r) = conn.inner.open_bi().await.map_err(stream_err)?;
    let mut head = vec![TAG_OPEN, u8::try_from(name.len()).unwrap_or(u8::MAX)];
    head.extend_from_slice(name.as_bytes());
    write(&mut s, &head).await?;
    match read_u8(&mut r).await? {
        OK => Ok((s, r)),
        NOT_PERMITTED => Err(AppError::NotPermitted),
        _ => Err(AppError::NoService),
    }
}

/// Tell the member the services it may use that this device's advert does
/// not name (Services, tag 9), in place of what it was told before. Only
/// for members whose adverts say they take it (`["lists", "1"]`).
pub async fn tell_services(
    conn: &Connection,
    services: &[crate::services::Service],
) -> Result<(), AppError> {
    let (mut s, mut r) = conn.inner.open_bi().await.map_err(stream_err)?;
    let mut b = vec![TAG_SERVICES];
    b.extend_from_slice(&crate::services::encode_list(services));
    write(&mut s, &b).await?;
    s.finish().map_err(stream_err)?;
    match read_u8(&mut r).await? {
        OK => Ok(()),
        NOT_PERMITTED => Err(AppError::NotPermitted),
        _ => Err(AppError::Refused),
    }
}

/// Open a terminal on the member: `cols` x `rows`, the viewer's `TERM`.
/// `waiting` is called when the member asks its user first (Control
/// group); the call returns once the shell started. Then the pair carries
/// [`TermFrame`]s: [`TermFrame::Input`] and [`TermFrame::Resize`] out,
/// [`TermFrame::Output`] and a final [`TermFrame::Exit`] back.
pub async fn open_terminal(
    conn: &Connection,
    cols: u16,
    rows: u16,
    term: &str,
    mut waiting: impl FnMut() + Send,
) -> Result<(SendStream, RecvStream), AppError> {
    let term = safe_term(term);
    let (mut s, mut r) = conn.inner.open_bi().await.map_err(stream_err)?;
    let mut head = vec![TAG_TERMINAL];
    head.extend_from_slice(&cols.to_be_bytes());
    head.extend_from_slice(&rows.to_be_bytes());
    head.push(u8::try_from(term.len()).unwrap_or(0));
    head.extend_from_slice(term.as_bytes());
    write(&mut s, &head).await?;
    loop {
        match read_u8(&mut r).await? {
            OK => return Ok((s, r)),
            WAITING => waiting(),
            NOT_PERMITTED => return Err(AppError::NotPermitted),
            _ => return Err(AppError::Unavailable),
        }
    }
}

/// A `TERM` value safe to put in a shell's environment: short, printable
/// ASCII without spaces, else `xterm-256color`.
fn safe_term(term: &str) -> String {
    let t = term.trim();
    if !t.is_empty() && t.len() <= 64 && t.bytes().all(|b| b.is_ascii_graphic()) {
        t.to_string()
    } else {
        "xterm-256color".to_string()
    }
}

/// The largest terminal frame payload.
pub const MAX_FRAME: usize = 64 * 1024;

/// One message of a terminal session: `[u8 type][u32 len][payload]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TermFrame {
    /// Viewer to host: keystrokes and pastes, raw bytes.
    Input(Vec<u8>),
    /// Viewer to host: the window size changed.
    Resize { cols: u16, rows: u16 },
    /// Host to viewer: what the shell wrote, raw bytes.
    Output(Vec<u8>),
    /// Host to viewer, last: the shell's exit status (-1 if unknown, e.g.
    /// killed or ended by the host).
    Exit(i32),
}

impl TermFrame {
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let (ty, body): (u8, Vec<u8>) = match self {
            TermFrame::Input(b) => (0, b.clone()),
            TermFrame::Resize { cols, rows } => {
                (1, [cols.to_be_bytes(), rows.to_be_bytes()].concat())
            }
            TermFrame::Output(b) => (2, b.clone()),
            TermFrame::Exit(code) => (3, code.to_be_bytes().to_vec()),
        };
        let mut out = Vec::with_capacity(5 + body.len());
        out.push(ty);
        out.extend_from_slice(&u32::try_from(body.len()).unwrap_or(0).to_be_bytes());
        out.extend_from_slice(&body);
        out
    }

    /// Read one frame; `Ok(None)` at a clean end between frames. Unknown
    /// types are skipped, so a later version can add some.
    pub async fn read<R: tokio::io::AsyncRead + Unpin>(
        r: &mut R,
    ) -> Result<Option<TermFrame>, AppError> {
        loop {
            let mut head = [0u8; 5];
            match r.read_exact(&mut head[..1]).await {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
                Err(e) => return Err(e.into()),
            }
            r.read_exact(&mut head[1..]).await?;
            let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
            if len > MAX_FRAME {
                return Err(AppError::Protocol("terminal frame too long"));
            }
            let mut body = vec![0u8; len];
            r.read_exact(&mut body).await?;
            return Ok(Some(match head[0] {
                0 => TermFrame::Input(body),
                1 if len == 4 => TermFrame::Resize {
                    cols: u16::from_be_bytes([body[0], body[1]]),
                    rows: u16::from_be_bytes([body[2], body[3]]),
                },
                2 => TermFrame::Output(body),
                3 if len == 4 => {
                    TermFrame::Exit(i32::from_be_bytes([body[0], body[1], body[2], body[3]]))
                }
                0..=3 => return Err(AppError::Protocol("terminal frame length")),
                _ => continue,
            }));
        }
    }
}

/// Copy between a TCP connection and a forwarded stream until both sides
/// close.
pub async fn bridge(
    tcp: tokio::net::TcpStream,
    mut s: SendStream,
    mut r: RecvStream,
) -> Result<(), AppError> {
    let (mut tr, mut tw) = tcp.into_split();
    let up = async {
        let res = tokio::io::copy(&mut tr, &mut s).await;
        let _ = s.finish();
        res
    };
    let down = async {
        let res = tokio::io::copy(&mut r, &mut tw).await;
        let _ = tw.shutdown().await;
        res
    };
    let (a, b) = tokio::join!(up, down);
    a?;
    b?;
    Ok(())
}

// ---- receiving ---------------------------------------------------------

/// An incoming stream, after its header was read.
#[derive(Debug)]
pub enum Incoming {
    File(IncomingFile),
    Text(IncomingText),
    Forward(IncomingForward),
    Terminal(IncomingTerminal),
    Relay(IncomingRelay),
    Screen(IncomingScreen),
    ScreenInput(IncomingInput),
    Services(IncomingServices),
}

/// What a member offers this device besides what its advert names.
#[derive(Debug)]
pub struct IncomingServices {
    pub services: Vec<crate::services::Service>,
    s: SendStream,
}

impl IncomingServices {
    /// Confirm that it was taken in.
    pub async fn ack(mut self) {
        let _ = write(&mut self.s, &[OK]).await;
        let _ = self.s.finish();
    }
}

/// A device wants this device's relay.
#[derive(Debug)]
pub struct IncomingRelay {
    s: SendStream,
    r: RecvStream,
}

impl IncomingRelay {
    pub async fn accept(mut self) -> Result<(SendStream, RecvStream), AppError> {
        write(&mut self.s, &[OK]).await?;
        Ok((self.s, self.r))
    }
}

/// A terminal request. Call [`IncomingTerminal::waiting`] while asking the
/// user, then [`IncomingTerminal::accept`] or [`IncomingTerminal::refuse`].
#[derive(Debug)]
pub struct IncomingTerminal {
    pub cols: u16,
    pub rows: u16,
    /// The viewer's `TERM`, already made safe.
    pub term: String,
    s: SendStream,
    r: RecvStream,
}

impl IncomingTerminal {
    /// Tell the viewer the host is asking its user.
    pub async fn waiting(&mut self) {
        let _ = write(&mut self.s, &[WAITING]).await;
    }

    /// The shell started: take the stream pair for [`TermFrame`]s.
    pub async fn accept(mut self) -> Result<(SendStream, RecvStream), AppError> {
        write(&mut self.s, &[OK]).await?;
        Ok((self.s, self.r))
    }

    /// This device offers no terminal.
    pub async fn refuse(mut self) {
        let _ = write(&mut self.s, &[FAIL]).await;
        let _ = self.s.finish();
    }
}

impl Incoming {
    /// The access group this stream falls in.
    #[must_use]
    pub fn group(&self) -> crate::access::Group {
        match self {
            Incoming::File(_) | Incoming::Text(_) => crate::access::Group::Send,
            Incoming::Forward(_) | Incoming::Relay(_) | Incoming::Services(_) => {
                crate::access::Group::Services
            }
            Incoming::Terminal(_) => crate::access::Group::Control,
            Incoming::Screen(_) => crate::access::Group::Screen,
            Incoming::ScreenInput(_) => crate::access::Group::ScreenControl,
        }
    }

    /// Answer "not permitted" and drop the stream.
    pub async fn not_permitted(self) {
        let (mut s, answer) = match self {
            Incoming::File(f) => (f.s, NOT_PERMITTED_OFFSET.to_be_bytes().to_vec()),
            Incoming::Text(t) => (t.s, vec![NOT_PERMITTED]),
            Incoming::Forward(f) => (f.s, vec![NOT_PERMITTED]),
            Incoming::Terminal(t) => (t.s, vec![NOT_PERMITTED]),
            Incoming::Relay(t) => (t.s, vec![NOT_PERMITTED]),
            Incoming::Screen(t) => (t.s, vec![NOT_PERMITTED]),
            Incoming::ScreenInput(t) => (t.s, vec![NOT_PERMITTED]),
            Incoming::Services(t) => (t.s, vec![NOT_PERMITTED]),
        };
        let _ = write(&mut s, &answer).await;
        let _ = s.finish();
    }
}

/// A text message, read whole. The sender waits until
/// [`IncomingText::ack`] (or a refusal) answers it.
#[derive(Debug)]
pub struct IncomingText {
    pub kind: TextKind,
    pub text: String,
    s: SendStream,
}

impl IncomingText {
    /// Confirm receipt and take the text.
    pub async fn ack(mut self) -> (TextKind, String) {
        let _ = write(&mut self.s, &[OK]).await;
        let _ = self.s.finish();
        (self.kind, self.text)
    }
}

/// A file offer. Call [`IncomingFile::receive`] or [`IncomingFile::refuse`].
#[derive(Debug)]
pub struct IncomingFile {
    pub name: String,
    pub size: u64,
    pub sha256: [u8; 32],
    s: SendStream,
    r: RecvStream,
}

/// A forward request, by port (Forward) or by service name (Open). Call
/// [`IncomingForward::accept`] or [`IncomingForward::refuse`].
#[derive(Debug)]
pub struct IncomingForward {
    /// The port asked for; 0 for the default service, and for a request
    /// by name.
    pub port: u16,
    /// The service asked for by name (Open), a valid DNS label.
    pub name: Option<String>,
    s: SendStream,
    r: RecvStream,
}

/// How a receive ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Received {
    /// Verified and renamed into place.
    Done(PathBuf),
    /// The stream ended early; the partial file is kept for a resume.
    Partial(PathBuf),
}

/// Read the header of the next stream on `conn` (and a text message
/// whole). Nothing is answered yet: the caller checks access first.
/// `Ok(None)` when the connection closed.
pub async fn accept(conn: &Connection) -> Result<Option<Incoming>, AppError> {
    let Some(stream) = accept_stream(conn).await else {
        return Ok(None);
    };
    stream.header().await.map(Some)
}

/// The next stream a member opens on `conn`, its header not read yet
/// (`None` when the connection closed). Read it with
/// [`IncomingStream::header`] off the accepting loop, under a timeout: a
/// member that opens a stream and stalls must not hold up its others.
pub async fn accept_stream(conn: &Connection) -> Option<IncomingStream> {
    conn.inner
        .accept_bi()
        .await
        .ok()
        .map(|(s, r)| IncomingStream { s, r })
}

/// A stream whose header is still to read (see [`accept_stream`]).
#[derive(Debug)]
pub struct IncomingStream {
    s: SendStream,
    r: RecvStream,
}

impl IncomingStream {
    /// Read the header (and a text message whole).
    pub async fn header(self) -> Result<Incoming, AppError> {
        read_header(self.s, self.r).await
    }
}

async fn read_header(s: SendStream, mut r: RecvStream) -> Result<Incoming, AppError> {
    match read_u8(&mut r).await? {
        TAG_TEXT => {
            let kind = TextKind::from_byte(read_u8(&mut r).await?)
                .ok_or(AppError::Protocol("text kind"))?;
            let len = read_u32(&mut r).await? as usize;
            if len > MAX_TEXT {
                return Err(AppError::Protocol("text too long"));
            }
            let mut b = vec![0u8; len];
            r.read_exact(&mut b).await.map_err(stream_err)?;
            let text = String::from_utf8(b).map_err(|_| AppError::Protocol("text is not UTF-8"))?;
            Ok(Incoming::Text(IncomingText { kind, text, s }))
        }
        TAG_FILE => {
            let len = read_u16(&mut r).await? as usize;
            if len == 0 || len > MAX_NAME {
                return Err(AppError::Protocol("file name length"));
            }
            let mut b = vec![0u8; len];
            r.read_exact(&mut b).await.map_err(stream_err)?;
            let name =
                String::from_utf8(b).map_err(|_| AppError::Protocol("file name is not UTF-8"))?;
            let size = read_u64(&mut r).await?;
            let mut sha256 = [0u8; 32];
            r.read_exact(&mut sha256).await.map_err(stream_err)?;
            Ok(Incoming::File(IncomingFile {
                name,
                size,
                sha256,
                s,
                r,
            }))
        }
        TAG_FORWARD => {
            let port = read_u16(&mut r).await?;
            Ok(Incoming::Forward(IncomingForward {
                port,
                name: None,
                s,
                r,
            }))
        }
        TAG_RELAY => Ok(Incoming::Relay(IncomingRelay { s, r })),
        TAG_OPEN => {
            let mut b = vec![0u8; usize::from(read_u8(&mut r).await?)];
            r.read_exact(&mut b).await.map_err(stream_err)?;
            let name = String::from_utf8(b)
                .ok()
                .filter(|n| crate::services::valid_label(n));
            let name = name.ok_or(AppError::Protocol("service name"))?;
            Ok(Incoming::Forward(IncomingForward {
                port: 0,
                name: Some(name),
                s,
                r,
            }))
        }
        TAG_TERMINAL => {
            let cols = read_u16(&mut r).await?;
            let rows = read_u16(&mut r).await?;
            let mut term = vec![0u8; usize::from(read_u8(&mut r).await?)];
            r.read_exact(&mut term).await.map_err(stream_err)?;
            let term = safe_term(&String::from_utf8_lossy(&term));
            Ok(Incoming::Terminal(IncomingTerminal {
                cols,
                rows,
                term,
                s,
                r,
            }))
        }
        TAG_SCREEN => IncomingScreen::read(s, r).await.map(Incoming::Screen),
        TAG_SCREEN_INPUT => IncomingInput::read(s, r).await.map(Incoming::ScreenInput),
        TAG_SERVICES => {
            let mut b = Vec::new();
            while let Some(c) = r.read_chunk(CHUNK, true).await.map_err(stream_err)? {
                b.extend_from_slice(&c.bytes);
                if b.len() > crate::services::MAX_LIST {
                    return Err(AppError::Protocol("services too long"));
                }
            }
            let services =
                crate::services::decode_list(&b).ok_or(AppError::Protocol("services"))?;
            Ok(Incoming::Services(IncomingServices { services, s }))
        }
        _ => Err(AppError::Protocol("unknown service")),
    }
}

/// A file name safe to create in the receive directory on every
/// platform: the last path component, without separators or leading
/// dots; characters Windows gives a meaning (`:` makes `C:x` a path on
/// drive C, or `a:b` an alternate data stream; `<>"|?*`) and control
/// characters become `_`; trailing dots and spaces go (Windows drops
/// them); a reserved device name (`CON`, `nul.txt`, `COM1`) gets a `_`
/// before it.
#[must_use]
pub fn safe_name(name: &str) -> Option<String> {
    let base = name.rsplit(['/', '\\']).next()?.trim();
    let base = base.trim_start_matches('.');
    if base.contains('\0') || base.len() > MAX_NAME {
        return None;
    }
    let mut out: String = base
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, ':' | '<' | '>' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    out.truncate(out.trim_end_matches(['.', ' ']).len());
    if out.is_empty() {
        return None;
    }
    let stem = out
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || (stem.chars().count() == 4
        && (stem.starts_with("COM") || stem.starts_with("LPT"))
        && stem[3..]
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '¹' | '²' | '³')));
    if reserved {
        out.insert(0, '_');
    }
    Some(out)
}

/// A path in `dir` for `name` that does not exist yet ("a.txt", then
/// "a (1).txt", ...).
fn unused_path(dir: &Path, name: &str) -> PathBuf {
    let p = dir.join(name);
    if !p.exists() {
        return p;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.to_string(), String::new()),
    };
    (1..=u32::MAX)
        .map(|i| dir.join(format!("{stem} ({i}){ext}")))
        .find(|p| !p.exists())
        .expect("an unused name exists")
}

/// A partial nobody resumed in this long is deleted.
const PARTIAL_TTL: Duration = Duration::from_secs(7 * 24 * 3600);

/// Delete partials (and their sidecars) in `dir` untouched for
/// [`PARTIAL_TTL`]: an abandoned transfer would otherwise keep its bytes
/// on disk for good.
async fn sweep_stale_partials(dir: &Path) {
    // The inbox is often a big folder (Downloads): look at most hourly,
    // not on every receive.
    static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    {
        let mut last = LAST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(3600)) {
            return;
        }
        *last = Some(std::time::Instant::now());
    }
    let Ok(mut rd) = tokio::fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(e)) = rd.next_entry().await {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !(name.ends_with(PART_SUFFIX) || name.ends_with(SHA_SUFFIX)) {
            continue;
        }
        let old = e
            .metadata()
            .await
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > PARTIAL_TTL);
        if old {
            let _ = tokio::fs::remove_file(e.path()).await;
        }
    }
}

/// A transfer's partial and its sidecar in `dir`. Keyed by content as
/// well as name: a second sender of another file with the same name (or a
/// 128-bit prefix collision) never shares it.
fn partial_paths(dir: &Path, name: &str, sha256: &[u8; 32]) -> (PathBuf, PathBuf) {
    let tag = hex::encode(&sha256[..16]);
    // File names stop at 255 bytes: the tag and suffix take 25, so a long
    // name is cut (at a character) in the partial's name only.
    let room = MAX_NAME - (1 + tag.len() + PART_SUFFIX.len().max(SHA_SUFFIX.len()));
    let mut cut = name.len().min(room);
    while !name.is_char_boundary(cut) {
        cut -= 1;
    }
    let name = &name[..cut];
    (
        dir.join(format!("{name}.{tag}{PART_SUFFIX}")),
        dir.join(format!("{name}.{tag}{SHA_SUFFIX}")),
    )
}

impl IncomingFile {
    /// Where [`IncomingFile::receive`] into `dir` keeps the partial, for
    /// progress reports (`None` for a name it would refuse).
    #[must_use]
    pub fn partial_path(&self, dir: &Path) -> Option<PathBuf> {
        safe_name(&self.name).map(|n| partial_paths(dir, &n, &self.sha256).0)
    }

    /// Refuse the transfer.
    pub async fn refuse(mut self) {
        let _ = write(&mut self.s, &REFUSED_OFFSET.to_be_bytes()).await;
        let _ = self.s.finish();
    }

    /// Receive into `dir`, resuming a matching partial. `progress(got,
    /// total)` is called as bytes arrive.
    pub async fn receive(
        mut self,
        dir: &Path,
        mut progress: impl FnMut(u64, u64) + Send,
    ) -> Result<Received, AppError> {
        let name = safe_name(&self.name).ok_or(AppError::Protocol("unsafe file name"))?;
        tokio::fs::create_dir_all(dir).await?;
        sweep_stale_partials(dir).await;
        let want = hex::encode(self.sha256);
        let (part, sidecar) = partial_paths(dir, &name, &self.sha256);
        if part.parent() != Some(dir) {
            return Err(AppError::Protocol("unsafe file name"));
        }
        let regular_sidecar = tokio::fs::symlink_metadata(&sidecar)
            .await
            .is_ok_and(|m| m.file_type().is_file());
        let resumable = regular_sidecar
            && tokio::fs::read_to_string(&sidecar)
                .await
                .is_ok_and(|s| s.trim() == want);
        let mut offset = if resumable {
            tokio::fs::symlink_metadata(&part)
                .await
                .ok()
                .filter(|m| m.file_type().is_file())
                .map(|m| m.len())
                .unwrap_or(0)
        } else {
            0
        };
        if offset > self.size {
            offset = 0;
        }
        let mut opts = tokio::fs::OpenOptions::new();
        opts.create(true).write(true).truncate(false);
        // Do not follow a pre-planted `.noscat-part` symlink: a local attacker
        // could otherwise make the receiver truncate and overwrite another file.
        #[cfg(unix)]
        opts.custom_flags(libc::O_NOFOLLOW);
        let mut f = opts.open(&part).await?;
        f.set_len(offset).await?;
        f.seek(std::io::SeekFrom::Start(offset)).await?;
        let mut opts = tokio::fs::OpenOptions::new();
        opts.create(true).write(true).truncate(true);
        #[cfg(unix)]
        opts.custom_flags(libc::O_NOFOLLOW);
        let mut side = opts.open(&sidecar).await?;
        side.write_all(want.as_bytes()).await?;
        side.sync_all().await?;
        write(&mut self.s, &offset.to_be_bytes()).await?;

        let mut got = offset;
        progress(got, self.size);
        let mut buf = vec![0u8; CHUNK];
        while got < self.size {
            let want_n = usize::try_from((self.size - got).min(CHUNK as u64)).unwrap_or(CHUNK);
            match self.r.read(&mut buf[..want_n]).await {
                Ok(Some(n)) => {
                    f.write_all(&buf[..n]).await?;
                    got += n as u64;
                    progress(got, self.size);
                }
                Ok(None) | Err(_) => {
                    f.flush().await?;
                    return Ok(Received::Partial(part));
                }
            }
        }
        f.flush().await?;
        f.sync_all().await?;
        drop(f);
        if sha256_file(&part).await? != self.sha256 {
            let _ = tokio::fs::remove_file(&part).await;
            let _ = tokio::fs::remove_file(&sidecar).await;
            let _ = write(&mut self.s, &[FAIL]).await;
            let _ = self.s.finish();
            return Err(AppError::Mismatch);
        }
        let dest = unused_path(dir, &name);
        if dest.parent() != Some(dir) {
            return Err(AppError::Protocol("unsafe file name"));
        }
        tokio::fs::rename(&part, &dest).await?;
        let _ = tokio::fs::remove_file(&sidecar).await;
        write(&mut self.s, &[OK]).await?;
        let _ = self.s.finish();
        let _ = self.s.stopped().await;
        Ok(Received::Done(dest))
    }
}

/// How long `127.0.0.1` gets before `::1` is tried beside it. Windows
/// retries a refused loopback connection for about 2 s.
const LOOPBACK_V6_AFTER: Duration = Duration::from_millis(200);

/// Connect to a service on this device's loopback: `127.0.0.1`, or `::1`
/// when that fails or is slow. Some servers listen only on `::1`, as a
/// Node dev server (Vite) does where `localhost` resolves to it first.
/// When neither answers, the error is the one from `127.0.0.1`.
/// How long a device on the network is given to accept a connection: a
/// filtered address would otherwise hold the stream for about two
/// minutes (the system's SYN retries) before failing.
pub const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Connect to `to` (a LAN service's address), giving up after
/// [`CONNECT_TIMEOUT`].
///
/// # Errors
/// The connection's error, or `TimedOut`.
pub async fn connect_to(to: std::net::SocketAddr) -> std::io::Result<tokio::net::TcpStream> {
    tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::TcpStream::connect(to))
        .await
        .unwrap_or_else(|_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("{to} did not answer"),
            ))
        })
}

pub async fn connect_loopback(port: u16) -> std::io::Result<tokio::net::TcpStream> {
    use std::net::{Ipv4Addr, Ipv6Addr};
    use tokio::net::TcpStream;

    let v4 = TcpStream::connect((Ipv4Addr::LOCALHOST, port));
    let v6 = TcpStream::connect((Ipv6Addr::LOCALHOST, port));
    tokio::pin!(v4, v6);
    match tokio::time::timeout(LOOPBACK_V6_AFTER, &mut v4).await {
        Ok(Ok(tcp)) => return Ok(tcp),
        Ok(Err(e)) => return v6.await.map_err(|_| e),
        Err(_) => {}
    }
    tokio::select! {
        biased;
        r = &mut v4 => match r {
            Ok(tcp) => Ok(tcp),
            Err(e) => v6.await.map_err(|_| e),
        },
        r = &mut v6 => match r {
            Ok(tcp) => Ok(tcp),
            Err(_) => v4.await,
        },
    }
}

impl IncomingForward {
    /// Refuse the forward.
    pub async fn refuse(mut self) {
        let _ = write(&mut self.s, &[FAIL]).await;
        let _ = self.s.finish();
    }

    /// Accept and take the raw stream pair (for stdio bridging).
    pub async fn accept_raw(mut self) -> Result<(SendStream, RecvStream), AppError> {
        write(&mut self.s, &[OK]).await?;
        Ok((self.s, self.r))
    }

    /// Accept and bridge to a TCP service at `to`.
    pub async fn accept(self, to: std::net::SocketAddr) -> Result<(), AppError> {
        let tcp = connect_to(to).await;
        self.accept_connected(tcp).await
    }

    /// Accept and bridge to the service on this device's loopback at
    /// `port` ([`connect_loopback`]): the forward's own port, or the port
    /// of the service it named.
    pub async fn accept_loopback(self, port: u16) -> Result<(), AppError> {
        let tcp = connect_loopback(port).await;
        self.accept_connected(tcp).await
    }

    async fn accept_connected(
        mut self,
        tcp: std::io::Result<tokio::net::TcpStream>,
    ) -> Result<(), AppError> {
        let tcp = match tcp {
            Ok(t) => t,
            Err(e) => {
                let _ = write(&mut self.s, &[FAIL]).await;
                let _ = self.s.finish();
                return Err(e.into());
            }
        };
        write(&mut self.s, &[OK]).await?;
        bridge(tcp, self.s, self.r).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn loopback_services_are_found_on_either_family() {
        use std::net::{Ipv4Addr, Ipv6Addr};
        use tokio::net::TcpListener;

        let v4 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = v4.local_addr().unwrap().port();
        assert!(
            connect_loopback(port)
                .await
                .unwrap()
                .peer_addr()
                .unwrap()
                .is_ipv4()
        );
        // On both, 127.0.0.1 wins. (Skipped where there is no IPv6
        // loopback, or something else has the port there.)
        if let Ok(_both) = TcpListener::bind((Ipv6Addr::LOCALHOST, port)).await {
            assert!(
                connect_loopback(port)
                    .await
                    .unwrap()
                    .peer_addr()
                    .unwrap()
                    .is_ipv4()
            );
        }

        let Ok(v6) = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).await else {
            return;
        };
        let port = v6.local_addr().unwrap().port();
        // Only a port free on 127.0.0.1 shows the fallback.
        if TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await.is_ok() {
            assert!(
                connect_loopback(port)
                    .await
                    .unwrap()
                    .peer_addr()
                    .unwrap()
                    .is_ipv6()
            );
        }
    }

    #[test]
    fn names_are_made_safe() {
        assert_eq!(safe_name("a.txt").as_deref(), Some("a.txt"));
        assert_eq!(safe_name("../../etc/passwd").as_deref(), Some("passwd"));
        assert_eq!(safe_name("C:\\x\\y.doc").as_deref(), Some("y.doc"));
        assert_eq!(safe_name(".bashrc").as_deref(), Some("bashrc"));
        assert_eq!(safe_name("..").as_deref(), None);
        assert_eq!(safe_name("dir/").as_deref(), None);
        // Windows: a drive prefix, a stream, reserved names, trailing dots.
        assert_eq!(safe_name("C:evil.dll").as_deref(), Some("C_evil.dll"));
        assert_eq!(safe_name("a.txt:hidden").as_deref(), Some("a.txt_hidden"));
        assert_eq!(safe_name("NUL.txt").as_deref(), Some("_NUL.txt"));
        assert_eq!(safe_name("com1").as_deref(), Some("_com1"));
        assert_eq!(safe_name("COM¹.txt").as_deref(), Some("_COM¹.txt"));
        assert_eq!(safe_name("lpt³").as_deref(), Some("_lpt³"));
        assert_eq!(safe_name("console.log").as_deref(), Some("console.log"));
        assert_eq!(safe_name("report. . ").as_deref(), Some("report"));
        assert_eq!(safe_name("a\u{1b}[2Jb").as_deref(), Some("a_[2Jb"));
        assert_eq!(safe_name("...").as_deref(), None);
    }

    #[test]
    fn partial_names_fit_in_a_file_name() {
        // 244 bytes: a name safe_name keeps, too long with the tag.
        let name = safe_name(&("é".repeat(120) + ".bin")).unwrap();
        let (part, sha) = partial_paths(Path::new("/in"), &name, &[7; 32]);
        for p in [part, sha] {
            let n = p.file_name().unwrap().to_str().unwrap();
            assert!(n.len() <= MAX_NAME, "{} bytes", n.len());
            assert!(n.ends_with(PART_SUFFIX) || n.ends_with(SHA_SUFFIX));
        }
        let (short, _) = partial_paths(Path::new("/in"), "a.txt", &[7; 32]);
        let tag = "07".repeat(16);
        assert_eq!(short, Path::new(&format!("/in/a.txt.{tag}.noscat-part")));
    }

    #[test]
    fn unused_paths_do_not_overwrite() {
        let dir = std::env::temp_dir().join(format!("noscat-apps-{}", rand::random::<u32>()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(unused_path(&dir, "a.txt"), dir.join("a.txt"));
        std::fs::write(dir.join("a.txt"), b"x").unwrap();
        assert_eq!(unused_path(&dir, "a.txt"), dir.join("a (1).txt"));
        std::fs::write(dir.join("noext"), b"x").unwrap();
        assert_eq!(unused_path(&dir, "noext"), dir.join("noext (1)"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
