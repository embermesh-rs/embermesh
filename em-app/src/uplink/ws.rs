//! A WebSocket client (RFC 6455) for brokers that speak MQTT over WebSocket: the opening
//! handshake and a stream wrapper that carries bytes in masked binary frames.
//!
//! No heap, bounded buffers: the handshake works inside the caller's 1 KiB scratch, the
//! writer builds one frame at a time in [`TX_BUF`] bytes, and the reader needs no payload
//! buffer at all (it reads exactly the bytes of each frame header, then hands payload bytes
//! straight to the caller).
//!
//! What the client accepts from the server: binary and continuation frames (fragmentation is
//! transparent), ping (answered with a pong carrying the same payload), pong (ignored) and
//! close (end of stream). Anything else is a protocol violation and fails the read with
//! [`ErrorKind::InvalidData`]: text frames, reserved bits, unknown opcodes, masked frames,
//! fragmented or oversize (> 125 bytes) control frames, a continuation with nothing to
//! continue, a new data frame inside a fragmented message, and a 64-bit length with the top
//! bit set. A close frame is not answered; the caller drops the connection.
//!
//! The pong is stashed by the reader and sent by the writer on `flush`, which is why
//! [`WsWriter`] reports it through [`Service::pending`].

use core::cell::Cell;

use embedded_io_async::{Error as _, ErrorKind, ErrorType, Read, Write};
use rand_core::RngCore;
use sha1::{Digest, Sha1};
use zeroize::Zeroize;

use super::session::{NetError, Service, SplitStream};

/// The protocol GUID of RFC 6455 section 1.3.
const GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
/// The largest payload one `write` turns into one frame.
pub const MAX_WRITE: usize = 1400;
/// The writer's frame buffer: payload, 2 header bytes, 2 length bytes and the 4-byte mask.
const TX_BUF: usize = MAX_WRITE + 8;
/// The most bytes of response bytes after the header that [`WsStream::prime`] accepts.
pub const PRIME_MAX: usize = 256;
/// The largest control frame payload (RFC 6455 section 5.5).
const CTL_MAX: usize = 125;

const OP_CONT: u8 = 0x0;
const OP_TEXT: u8 = 0x1;
const OP_BIN: u8 = 0x2;
const OP_CLOSE: u8 = 0x8;
const OP_PING: u8 = 0x9;
const OP_PONG: u8 = 0xA;

// ---------------------------------------------------------------------------------------------
// Handshake
// ---------------------------------------------------------------------------------------------

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard padded base64 of `src` into `out`; `out` must hold `4 * ceil(src.len() / 3)`.
fn b64_encode(src: &[u8], out: &mut [u8]) {
    for (chunk, o) in src.chunks(3).zip(out.chunks_mut(4)) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for (i, c) in o.iter_mut().enumerate() {
            *c = B64[((n >> (18 - 6 * i)) & 63) as usize];
        }
        if chunk.len() < 3 {
            o[3] = b'=';
        }
        if chunk.len() < 2 {
            o[2] = b'=';
        }
    }
}

/// `Sec-WebSocket-Accept` for the base64 key `key_b64`.
fn accept_for(key_b64: &[u8; 24]) -> [u8; 28] {
    let mut h = Sha1::new();
    h.update(key_b64);
    h.update(GUID);
    let digest = h.finalize();
    let mut out = [0u8; 28];
    b64_encode(&digest, &mut out);
    out
}

/// Appends to a fixed buffer, failing when it is full.
struct Cursor<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl Cursor<'_> {
    fn put(&mut self, s: &[u8]) -> Result<(), NetError> {
        let end = self.len.checked_add(s.len()).ok_or(NetError::Io)?;
        self.buf
            .get_mut(self.len..end)
            .ok_or(NetError::Io)?
            .copy_from_slice(s);
        self.len = end;
        Ok(())
    }
}

/// Whether `s` is safe to put in a request line or header: printable ASCII, no space.
fn is_token_text(s: &str) -> bool {
    s.bytes().all(|b| b.is_ascii_graphic())
}

/// Builds the upgrade request into `buf`; returns its length.
fn build_request(
    buf: &mut [u8],
    host: &str,
    port: u16,
    path: &str,
    key_b64: &[u8; 24],
) -> Result<usize, NetError> {
    // Keep header injection out: the pieces come from stored configuration.
    if host.is_empty() || !is_token_text(host) || !path.starts_with('/') || !is_token_text(path) {
        return Err(NetError::Io);
    }
    let mut c = Cursor { buf, len: 0 };
    c.put(b"GET ")?;
    c.put(path.as_bytes())?;
    c.put(b" HTTP/1.1\r\nHost: ")?;
    // An IPv6 literal needs brackets before the port.
    let bracket = host.contains(':') && !host.starts_with('[');
    if bracket {
        c.put(b"[")?;
    }
    c.put(host.as_bytes())?;
    if bracket {
        c.put(b"]")?;
    }
    c.put(b":")?;
    let mut digits = [0u8; 5];
    let mut n = usize::from(port);
    let mut i = digits.len();
    loop {
        i -= 1;
        digits[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    c.put(&digits[i..])?;
    c.put(b"\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: ")?;
    c.put(key_b64)?;
    c.put(b"\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: mqtt\r\n\r\n")?;
    Ok(c.len)
}

/// Position of the first `\r\n\r\n` in `b`.
fn find_header_end(b: &[u8]) -> Option<usize> {
    b.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Trims spaces and tabs from both ends.
fn trim_ows(mut b: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = b {
        if *first == b' ' || *first == b'\t' {
            b = rest;
        } else {
            break;
        }
    }
    while let [rest @ .., last] = b {
        if *last == b' ' || *last == b'\t' {
            b = rest;
        } else {
            break;
        }
    }
    b
}

/// Checks the response header `head` (status line and header lines, without the final blank
/// line) against the expected accept value.
fn check_response(head: &[u8], accept: &[u8; 28]) -> Result<(), NetError> {
    // `head` ends with the CRLF of its last line. Lines are CRLF separated; a bare CR or LF
    // inside a line is malformed.
    let mut rest = head;
    let mut next_line = || -> Option<&[u8]> {
        let p = rest.windows(2).position(|w| w == b"\r\n")?;
        let line = &rest[..p];
        rest = &rest[p + 2..];
        Some(line)
    };
    let status = next_line().ok_or(NetError::Io)?;
    let tail = status.strip_prefix(b"HTTP/1.1 101").ok_or(NetError::Io)?;
    if tail.first().is_some_and(|&c| c != b' ') {
        return Err(NetError::Io);
    }
    if status.iter().any(|&b| b == b'\r' || b == b'\n') {
        return Err(NetError::Io);
    }
    let (mut upgrade, mut connection, mut accepted, mut proto) = (false, false, false, false);
    while let Some(line) = next_line() {
        if line.iter().any(|&b| b == b'\r' || b == b'\n') {
            return Err(NetError::Io);
        }
        let colon = line.iter().position(|&b| b == b':').ok_or(NetError::Io)?;
        let (name, value) = (&line[..colon], trim_ows(&line[colon + 1..]));
        if name.is_empty() || name.iter().any(|&b| b == b' ' || b == b'\t') {
            return Err(NetError::Io);
        }
        if name.eq_ignore_ascii_case(b"upgrade") {
            if !value.eq_ignore_ascii_case(b"websocket") {
                return Err(NetError::Io);
            }
            upgrade = true;
        } else if name.eq_ignore_ascii_case(b"connection") {
            connection |= value
                .split(|&b| b == b',')
                .any(|t| trim_ows(t).eq_ignore_ascii_case(b"upgrade"));
        } else if name.eq_ignore_ascii_case(b"sec-websocket-accept") {
            if value != accept {
                return Err(NetError::Io);
            }
            accepted = true;
        } else if name.eq_ignore_ascii_case(b"sec-websocket-protocol") {
            if value != b"mqtt" {
                return Err(NetError::Io);
            }
            proto = true;
        } else if name.eq_ignore_ascii_case(b"sec-websocket-extensions") && !value.is_empty() {
            // We offered none; a server may not pick one.
            return Err(NetError::Io);
        }
    }
    if upgrade && connection && accepted && proto {
        Ok(())
    } else {
        Err(NetError::Io)
    }
}

/// Sends the upgrade request for `path` on `host:port` with the 16-byte nonce `key` and checks
/// the answer: status 101, `Upgrade: websocket`, `Connection: Upgrade`,
/// `Sec-WebSocket-Accept` equal to the base64 of SHA-1 of the key and the protocol GUID, and
/// subprotocol `mqtt`. Returns how many bytes after the response header are already in
/// `scratch`: they are moved to `scratch[..n]` and are the start of the first frame (hand them
/// to [`WsStream::prime`]).
///
/// # Errors
///
/// A [`NetError`] (always [`NetError::Io`]) if the request cannot be sent or the answer is
/// not a valid upgrade: the header does not fit in `scratch`, the connection ends first, or
/// a check fails.
pub async fn ws_handshake<S: Read + Write>(
    s: &mut S,
    host: &str,
    port: u16,
    path: &str,
    key: [u8; 16],
    scratch: &mut [u8; 1024],
) -> Result<usize, NetError> {
    let mut key_b64 = [0u8; 24];
    b64_encode(&key, &mut key_b64);
    let accept = accept_for(&key_b64);

    let n = build_request(&mut scratch[..], host, port, path, &key_b64)?;
    s.write_all(&scratch[..n]).await.map_err(|_| NetError::Io)?;
    s.flush().await.map_err(|_| NetError::Io)?;

    let mut len = 0;
    let end = loop {
        if len == scratch.len() {
            return Err(NetError::Io);
        }
        let got = s
            .read(&mut scratch[len..])
            .await
            .map_err(|_| NetError::Io)?;
        if got == 0 {
            return Err(NetError::Io);
        }
        // The terminator may straddle two reads: rescan the last 3 old bytes.
        let from = len.saturating_sub(3);
        len += got;
        if let Some(p) = find_header_end(&scratch[from..len]) {
            break from + p;
        }
    };
    // `end` is the index of the final \r\n\r\n; the header lines end at its first \r\n.
    check_response(&scratch[..end + 2], &accept)?;
    let body = end + 4;
    scratch.copy_within(body..len, 0);
    Ok(len - body)
}

// ---------------------------------------------------------------------------------------------
// Framing
// ---------------------------------------------------------------------------------------------

/// A ping payload waiting to be answered.
#[derive(Clone, Copy, Debug)]
struct Pong {
    pending: bool,
    len: u8,
    data: [u8; CTL_MAX],
}

impl Pong {
    const NONE: Self = Self {
        pending: false,
        len: 0,
        data: [0; CTL_MAX],
    };
}

/// Where the reader is inside the frame stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Collecting a frame header.
    Header,
    /// Handing out payload of a binary or continuation frame.
    Data,
    /// Collecting a ping payload.
    Ping,
    /// Discarding a pong payload.
    Pong,
}

/// Reader state; lives in the stream so it survives a re-split.
#[derive(Debug)]
struct Rx {
    /// Bytes from the handshake that came after the response header.
    pre: [u8; PRIME_MAX],
    pre_pos: usize,
    pre_len: usize,
    hdr: [u8; 10],
    hdr_len: usize,
    phase: Phase,
    /// Payload bytes left in the current frame.
    remaining: u64,
    /// Inside a fragmented message (a non-final data frame was seen).
    in_msg: bool,
    closed: bool,
    /// Ping payload being collected, or the pong scratch.
    ctl: [u8; CTL_MAX],
    ctl_len: usize,
}

impl Rx {
    const fn new() -> Self {
        Self {
            pre: [0; PRIME_MAX],
            pre_pos: 0,
            pre_len: 0,
            hdr: [0; 10],
            hdr_len: 0,
            phase: Phase::Header,
            remaining: 0,
            in_msg: false,
            closed: false,
            ctl: [0; CTL_MAX],
            ctl_len: 0,
        }
    }

    /// Bytes the header needs in total, given what has arrived.
    fn header_target(&self) -> usize {
        if self.hdr_len < 2 {
            return 2;
        }
        2 + match self.hdr[1] & 0x7F {
            126 => 2,
            127 => 8,
            _ => 0,
        }
    }

    /// Checks a complete header and moves to the phase of its payload.
    fn start_frame(&mut self) -> Result<(), ErrorKind> {
        let (b0, b1) = (self.hdr[0], self.hdr[1]);
        let (fin, op) = (b0 & 0x80 != 0, b0 & 0x0F);
        if b0 & 0x70 != 0 || b1 & 0x80 != 0 {
            return Err(ErrorKind::InvalidData);
        }
        let len = match b1 & 0x7F {
            126 => u64::from(u16::from_be_bytes([self.hdr[2], self.hdr[3]])),
            127 => {
                let mut b = [0u8; 8];
                b.copy_from_slice(&self.hdr[2..10]);
                let v = u64::from_be_bytes(b);
                if v >> 63 != 0 {
                    return Err(ErrorKind::InvalidData);
                }
                v
            }
            n => u64::from(n),
        };
        if op >= 8 && (!fin || len > CTL_MAX as u64) {
            return Err(ErrorKind::InvalidData);
        }
        self.phase = match op {
            OP_CONT => {
                if !self.in_msg {
                    return Err(ErrorKind::InvalidData);
                }
                self.in_msg = !fin;
                Phase::Data
            }
            OP_BIN => {
                if self.in_msg {
                    return Err(ErrorKind::InvalidData);
                }
                self.in_msg = !fin;
                Phase::Data
            }
            OP_TEXT => return Err(ErrorKind::InvalidData),
            OP_CLOSE => {
                self.closed = true;
                Phase::Header
            }
            OP_PING => {
                self.ctl_len = 0;
                Phase::Ping
            }
            OP_PONG => Phase::Pong,
            _ => return Err(ErrorKind::InvalidData),
        };
        self.remaining = len;
        self.hdr_len = 0;
        Ok(())
    }
}

/// A connection after the upgrade. Its writer sends one masked binary frame per `write` of up
/// to [`MAX_WRITE`] bytes (masks drawn from `R`); its reader returns the payload of binary and
/// continuation frames, answers pings, and reports a close frame as end of stream.
#[derive(Debug)]
pub struct WsStream<S, R> {
    inner: S,
    rng: R,
    tx: [u8; TX_BUF],
    rx: Rx,
    pong: Cell<Pong>,
}

impl<S, R> WsStream<S, R> {
    /// Wraps `inner`, which has completed [`ws_handshake`].
    pub const fn new(inner: S, rng: R) -> Self {
        Self {
            inner,
            rng,
            tx: [0; TX_BUF],
            rx: Rx::new(),
            pong: Cell::new(Pong::NONE),
        }
    }

    /// Queues the bytes [`ws_handshake`] found after the response header, to be read as the
    /// start of the frame stream before anything from `inner`.
    ///
    /// # Errors
    ///
    /// [`NetError::Io`] if there are more than [`PRIME_MAX`] bytes, or earlier ones are
    /// still unread.
    pub fn prime(&mut self, leftover: &[u8]) -> Result<(), NetError> {
        if leftover.len() > PRIME_MAX || self.rx.pre_pos < self.rx.pre_len {
            return Err(NetError::Io);
        }
        self.rx.pre[..leftover.len()].copy_from_slice(leftover);
        self.rx.pre_pos = 0;
        self.rx.pre_len = leftover.len();
        Ok(())
    }
}

impl<S, R> Drop for WsStream<S, R> {
    fn drop(&mut self) {
        self.tx.zeroize();
        self.rx.pre.zeroize();
        self.rx.ctl.zeroize();
        self.rx.hdr.zeroize();
        self.pong.set(Pong::NONE);
    }
}

/// The read half of a [`WsStream`].
pub struct WsReader<'a, S: SplitStream + 'a> {
    inner: S::Reader<'a>,
    rx: &'a mut Rx,
    pong: &'a Cell<Pong>,
}

/// The write half of a [`WsStream`].
pub struct WsWriter<'a, S: SplitStream + 'a, R> {
    inner: S::Writer<'a>,
    rng: &'a mut R,
    tx: &'a mut [u8; TX_BUF],
    pong: &'a Cell<Pong>,
}

impl<S: SplitStream, R: RngCore> SplitStream for WsStream<S, R> {
    type Reader<'a>
        = WsReader<'a, S>
    where
        Self: 'a;
    type Writer<'a>
        = WsWriter<'a, S, R>
    where
        Self: 'a;

    fn split(&mut self) -> (Self::Reader<'_>, Self::Writer<'_>) {
        let (r, w) = self.inner.split();
        (
            WsReader {
                inner: r,
                rx: &mut self.rx,
                pong: &self.pong,
            },
            WsWriter {
                inner: w,
                rng: &mut self.rng,
                tx: &mut self.tx,
                pong: &self.pong,
            },
        )
    }
}

impl<S: SplitStream> WsReader<'_, S> {
    /// Reads from the primed bytes first, then from the connection.
    async fn pull(&mut self, want: &mut [u8]) -> Result<usize, ErrorKind> {
        let rx = &mut *self.rx;
        if rx.pre_pos < rx.pre_len {
            let n = want.len().min(rx.pre_len - rx.pre_pos);
            want[..n].copy_from_slice(&rx.pre[rx.pre_pos..rx.pre_pos + n]);
            rx.pre_pos += n;
            return Ok(n);
        }
        self.inner.read(want).await.map_err(|e| e.kind())
    }
}

impl<S: SplitStream> ErrorType for WsReader<'_, S> {
    type Error = ErrorKind;
}

impl<S: SplitStream> Read for WsReader<'_, S> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.rx.closed {
                return Ok(0);
            }
            match self.rx.phase {
                Phase::Header => {
                    let target = self.rx.header_target();
                    if self.rx.hdr_len < target {
                        let at = self.rx.hdr_len;
                        // Copy out and back: `pull` borrows the whole reader.
                        let mut tmp = [0u8; 10];
                        let n = self.pull(&mut tmp[..target - at]).await?;
                        if n == 0 {
                            // The peer ended the stream: clean between frames only.
                            return if at == 0 {
                                Ok(0)
                            } else {
                                Err(ErrorKind::InvalidData)
                            };
                        }
                        self.rx.hdr[at..at + n].copy_from_slice(&tmp[..n]);
                        self.rx.hdr_len += n;
                        // Reject a masked frame as soon as its second byte is in.
                        if self.rx.hdr_len >= 2 && self.rx.hdr[1] & 0x80 != 0 {
                            return Err(ErrorKind::InvalidData);
                        }
                        // The target may have grown now that the length byte is known.
                        continue;
                    }
                    self.rx.start_frame()?;
                    // A zero-length frame has no payload phase to wait for.
                    if self.rx.remaining == 0 {
                        self.finish_empty();
                    }
                }
                Phase::Data => {
                    let n = usize::try_from(self.rx.remaining)
                        .unwrap_or(usize::MAX)
                        .min(buf.len());
                    let got = self.pull(&mut buf[..n]).await?;
                    if got == 0 {
                        return Err(ErrorKind::InvalidData);
                    }
                    self.rx.remaining -= got as u64;
                    if self.rx.remaining == 0 {
                        self.rx.phase = Phase::Header;
                    }
                    return Ok(got);
                }
                Phase::Ping | Phase::Pong => {
                    // `remaining` is at most CTL_MAX here (checked in `start_frame`).
                    let left = usize::try_from(self.rx.remaining).unwrap_or(CTL_MAX);
                    let at = if self.rx.phase == Phase::Ping {
                        self.rx.ctl_len
                    } else {
                        0
                    };
                    let mut tmp = [0u8; CTL_MAX];
                    let got = self.pull(&mut tmp[..left]).await?;
                    if got == 0 {
                        return Err(ErrorKind::InvalidData);
                    }
                    if self.rx.phase == Phase::Ping {
                        self.rx.ctl[at..at + got].copy_from_slice(&tmp[..got]);
                        self.rx.ctl_len += got;
                    }
                    self.rx.remaining -= got as u64;
                    if self.rx.remaining == 0 {
                        self.finish_empty();
                    }
                }
            }
        }
    }
}

impl<S: SplitStream> WsReader<'_, S> {
    /// Completes a control frame (or a zero-length frame) whose payload is all in.
    fn finish_empty(&mut self) {
        if self.rx.phase == Phase::Ping {
            let mut p = Pong::NONE;
            p.pending = true;
            p.data[..self.rx.ctl_len].copy_from_slice(&self.rx.ctl[..self.rx.ctl_len]);
            // `ctl_len` is at most CTL_MAX = 125, which fits u8.
            p.len = self.rx.ctl_len as u8;
            self.pong.set(p);
        }
        self.rx.phase = Phase::Header;
    }
}

impl<S: SplitStream, R> ErrorType for WsWriter<'_, S, R> {
    type Error = ErrorKind;
}

impl<S: SplitStream, R: RngCore> WsWriter<'_, S, R> {
    /// Sends one masked, final frame with `opcode` and `payload` (at most [`MAX_WRITE`]).
    async fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), ErrorKind> {
        debug_assert!(payload.len() <= MAX_WRITE);
        let tx = &mut *self.tx;
        tx[0] = 0x80 | opcode;
        let mut at = 2;
        if payload.len() < 126 {
            tx[1] = 0x80 | payload.len() as u8;
        } else {
            tx[1] = 0x80 | 126;
            // The payload is at most MAX_WRITE, so it fits u16.
            tx[2..4].copy_from_slice(&(payload.len() as u16).to_be_bytes());
            at = 4;
        }
        let mask = self.rng.next_u32().to_le_bytes();
        tx[at..at + 4].copy_from_slice(&mask);
        at += 4;
        for ((d, s), m) in tx[at..].iter_mut().zip(payload).zip(mask.iter().cycle()) {
            *d = s ^ m;
        }
        let sent = self
            .inner
            .write_all(&tx[..at + payload.len()])
            .await
            .map_err(|e| e.kind());
        // The frame may hold a credential (the CONNECT) and its mask: do not keep it.
        tx.zeroize();
        sent
    }
}

impl<S: SplitStream, R: RngCore> Write for WsWriter<'_, S, R> {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        let n = buf.len().min(MAX_WRITE);
        if n == 0 {
            return Ok(0);
        }
        self.send_frame(OP_BIN, &buf[..n]).await?;
        Ok(n)
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        let p = self.pong.replace(Pong::NONE);
        if p.pending {
            self.send_frame(OP_PONG, &p.data[..usize::from(p.len)])
                .await?;
        }
        self.inner.flush().await.map_err(|e| e.kind())
    }
}

impl<S: SplitStream, R> Service for WsWriter<'_, S, R> {
    fn pending(&self) -> bool {
        self.pong.get().pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use embassy_futures::block_on;
    use std::vec::Vec;

    /// Scripted input in `chunk`-byte reads; captures writes.
    #[derive(Debug, Default)]
    struct Mock {
        input: Vec<u8>,
        pos: usize,
        chunk: usize,
        out: Vec<u8>,
        /// Fail every read with an error.
        fail_read: bool,
    }

    impl Mock {
        fn new(input: &[u8], chunk: usize) -> Self {
            Self {
                input: input.to_vec(),
                chunk,
                ..Self::default()
            }
        }
    }

    impl ErrorType for Mock {
        type Error = ErrorKind;
    }

    impl Read for Mock {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, ErrorKind> {
            if self.fail_read {
                return Err(ErrorKind::ConnectionReset);
            }
            let n = buf.len().min(self.chunk).min(self.input.len() - self.pos);
            buf[..n].copy_from_slice(&self.input[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    impl Write for Mock {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, ErrorKind> {
            self.out.extend_from_slice(buf);
            Ok(buf.len())
        }

        async fn flush(&mut self) -> Result<(), ErrorKind> {
            Ok(())
        }
    }

    struct MockR<'a> {
        input: &'a [u8],
        pos: &'a mut usize,
        chunk: usize,
    }

    struct MockW<'a>(&'a mut Vec<u8>);

    impl ErrorType for MockR<'_> {
        type Error = ErrorKind;
    }
    impl ErrorType for MockW<'_> {
        type Error = ErrorKind;
    }
    impl Read for MockR<'_> {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, ErrorKind> {
            let n = buf.len().min(self.chunk).min(self.input.len() - *self.pos);
            buf[..n].copy_from_slice(&self.input[*self.pos..*self.pos + n]);
            *self.pos += n;
            Ok(n)
        }
    }
    impl Write for MockW<'_> {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, ErrorKind> {
            self.0.extend_from_slice(buf);
            Ok(buf.len())
        }

        async fn flush(&mut self) -> Result<(), ErrorKind> {
            Ok(())
        }
    }
    impl Service for MockW<'_> {}

    impl SplitStream for Mock {
        type Reader<'a> = MockR<'a>;
        type Writer<'a> = MockW<'a>;
        fn split(&mut self) -> (MockR<'_>, MockW<'_>) {
            (
                MockR {
                    input: &self.input,
                    pos: &mut self.pos,
                    chunk: self.chunk,
                },
                MockW(&mut self.out),
            )
        }
    }

    /// A counter RNG: masks 1, 2, 3, ... as little-endian u32.
    struct Count(u32);
    impl RngCore for Count {
        fn next_u32(&mut self) -> u32 {
            self.0 += 1;
            self.0
        }
        fn next_u64(&mut self) -> u64 {
            u64::from(self.next_u32())
        }
        fn fill_bytes(&mut self, dst: &mut [u8]) {
            for b in dst {
                *b = self.next_u32() as u8;
            }
        }
    }

    const KEY: [u8; 16] = *b"the sample nonce";
    const KEY_B64: &[u8; 24] = b"dGhlIHNhbXBsZSBub25jZQ==";
    const ACCEPT: &[u8; 28] = b"s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

    fn response(extra: &str) -> Vec<u8> {
        std::format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Accept: {}\r\nSec-WebSocket-Protocol: mqtt\r\n{extra}\r\n",
            core::str::from_utf8(ACCEPT).unwrap()
        )
        .into_bytes()
    }

    fn handshake(input: &[u8], chunk: usize) -> (Result<usize, NetError>, Mock, [u8; 1024]) {
        let mut m = Mock::new(input, chunk);
        let mut scratch = [0u8; 1024];
        let r = block_on(ws_handshake(
            &mut m,
            "broker.example",
            8883,
            "/mqtt",
            KEY,
            &mut scratch,
        ));
        (r, m, scratch)
    }

    #[test]
    fn base64_and_accept_match_rfc_6455() {
        assert_eq!(&accept_for(KEY_B64), ACCEPT);
        let mut b = [0u8; 24];
        b64_encode(&KEY, &mut b);
        assert_eq!(&b, KEY_B64);
        for (src, want) in [
            (&b""[..], ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
        ] {
            let mut o = std::vec![0u8; want.len()];
            b64_encode(src, &mut o);
            assert_eq!(o, want.as_bytes());
        }
    }

    #[test]
    fn request_bytes() {
        let (r, m, _) = handshake(&response(""), 1024);
        assert_eq!(r, Ok(0));
        assert_eq!(
            core::str::from_utf8(&m.out).unwrap(),
            "GET /mqtt HTTP/1.1\r\nHost: broker.example:8883\r\nUpgrade: websocket\r\n\
             Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: mqtt\r\n\r\n"
        );
    }

    #[test]
    fn request_brackets_ipv6_and_writes_small_ports() {
        let mut b = [0u8; 256];
        let n = build_request(&mut b, "fd00::1", 80, "/", KEY_B64).unwrap();
        let s = core::str::from_utf8(&b[..n]).unwrap();
        assert!(s.contains("Host: [fd00::1]:80\r\n"), "{s}");
        let n = build_request(&mut b, "h", 0, "/", KEY_B64).unwrap();
        assert!(
            core::str::from_utf8(&b[..n])
                .unwrap()
                .contains("Host: h:0\r\n")
        );
        let n = build_request(&mut b, "h", 65535, "/", KEY_B64).unwrap();
        assert!(
            core::str::from_utf8(&b[..n])
                .unwrap()
                .contains("Host: h:65535\r\n")
        );
    }

    #[test]
    fn request_rejects_injection_and_overflow() {
        let mut b = [0u8; 256];
        for (h, p) in [
            ("a\r\nX: y", "/"),
            ("a b", "/"),
            ("", "/"),
            ("h", "mqtt"),
            ("h", "/a b"),
            ("h", "/a\r\nX: y"),
            ("h", ""),
        ] {
            assert_eq!(
                build_request(&mut b, h, 1, p, KEY_B64),
                Err(NetError::Io),
                "{h:?} {p:?}"
            );
        }
        let long = "/".repeat(1000);
        assert_eq!(
            build_request(&mut b, "h", 1, &long, KEY_B64),
            Err(NetError::Io)
        );
    }

    #[test]
    fn handshake_accepts_odd_but_valid_responses_byte_at_a_time() {
        let resp = std::format!(
            "HTTP/1.1 101\r\nsec-websocket-protocol:mqtt\r\nUPGRADE:  WebSocket \r\n\
             connection: keep-alive, Upgrade\r\nSEC-WEBSOCKET-ACCEPT: {}\r\nServer: x\r\n\r\n",
            core::str::from_utf8(ACCEPT).unwrap()
        )
        .into_bytes();
        for chunk in [1, 2, 3, 7, 1024] {
            let (r, _, _) = handshake(&resp, chunk);
            assert_eq!(r, Ok(0), "chunk {chunk}");
        }
    }

    #[test]
    fn handshake_returns_leftover_at_scratch_start() {
        let mut resp = response("");
        resp.extend_from_slice(&[0x82, 0x03, 1, 2, 3]);
        for chunk in [1, 5, 1024] {
            let (r, _, scratch) = handshake(&resp, chunk);
            let n = r.unwrap();
            // Reads that stop at the terminator leave nothing over; a big read leaves it all.
            assert!(n <= 5 && (chunk < 1024 || n == 5), "chunk {chunk}");
            assert_eq!(&scratch[..n], &[0x82, 0x03, 1, 2, 3][..n]);
        }
    }

    #[test]
    fn handshake_rejects_bad_answers() {
        let good = core::str::from_utf8(ACCEPT).unwrap();
        let ok = |s: &str| s.as_bytes().to_vec();
        let cases: Vec<(&str, Vec<u8>)> = std::vec![
            (
                "status 200",
                ok(&std::format!(
                    "HTTP/1.1 200 OK\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {good}\r\nSec-WebSocket-Protocol: mqtt\r\n\r\n"
                ))
            ),
            (
                "status 1010",
                ok(&std::format!(
                    "HTTP/1.1 1010 X\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {good}\r\nSec-WebSocket-Protocol: mqtt\r\n\r\n"
                ))
            ),
            (
                "http/1.0",
                ok(&std::format!(
                    "HTTP/1.0 101 X\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {good}\r\nSec-WebSocket-Protocol: mqtt\r\n\r\n"
                ))
            ),
            (
                "no upgrade",
                ok(&std::format!(
                    "HTTP/1.1 101 X\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {good}\r\nSec-WebSocket-Protocol: mqtt\r\n\r\n"
                ))
            ),
            (
                "no connection",
                ok(&std::format!(
                    "HTTP/1.1 101 X\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {good}\r\nSec-WebSocket-Protocol: mqtt\r\n\r\n"
                ))
            ),
            (
                "no accept",
                ok(
                    "HTTP/1.1 101 X\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Protocol: mqtt\r\n\r\n"
                )
            ),
            (
                "wrong accept",
                ok(
                    "HTTP/1.1 101 X\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOp=\r\nSec-WebSocket-Protocol: mqtt\r\n\r\n"
                )
            ),
            (
                "no protocol",
                ok(&std::format!(
                    "HTTP/1.1 101 X\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {good}\r\n\r\n"
                ))
            ),
            (
                "wrong protocol",
                ok(&std::format!(
                    "HTTP/1.1 101 X\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {good}\r\nSec-WebSocket-Protocol: mqttv5\r\n\r\n"
                ))
            ),
            (
                "wrong upgrade",
                ok(&std::format!(
                    "HTTP/1.1 101 X\r\nUpgrade: h2c\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {good}\r\nSec-WebSocket-Protocol: mqtt\r\n\r\n"
                ))
            ),
            (
                "extension",
                response("Sec-WebSocket-Extensions: permessage-deflate\r\n")
            ),
            ("no colon", response("garbage\r\n")),
            (
                "bare lf",
                ok(&std::format!(
                    "HTTP/1.1 101 X\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {good}\r\nSec-WebSocket-Protocol: mqtt\r\n\r\n"
                ))
            ),
            ("space in name", response("Bad Name: x\r\n")),
            ("stray cr", response("X: a\rb\r\n")),
            ("empty", Vec::new()),
            ("truncated", response("")[..40].to_vec()),
            (
                "no terminator",
                ok("HTTP/1.1 101 X\r\nUpgrade: websocket\r\n")
            ),
        ];
        for (name, input) in cases {
            for chunk in [1, 1024] {
                let (r, _, _) = handshake(&input, chunk);
                assert_eq!(r, Err(NetError::Io), "{name} chunk {chunk}");
            }
        }
    }

    #[test]
    fn handshake_rejects_oversize_header_and_read_errors() {
        let mut big = response("");
        big.truncate(big.len() - 2);
        big.extend_from_slice(b"X: ");
        big.extend_from_slice(&[b'a'; 1100]);
        big.extend_from_slice(b"\r\n\r\n");
        assert_eq!(handshake(&big, 1024).0, Err(NetError::Io));

        let mut m = Mock::new(&response(""), 1024);
        m.fail_read = true;
        let mut scratch = [0u8; 1024];
        let r = block_on(ws_handshake(&mut m, "h", 1, "/", KEY, &mut scratch));
        assert_eq!(r, Err(NetError::Io));
    }

    // ---- stream ----

    /// An unmasked server frame.
    fn frame(first: u8, payload: &[u8]) -> Vec<u8> {
        let mut f = std::vec![first];
        if payload.len() < 126 {
            f.push(payload.len() as u8);
        } else if payload.len() <= 0xFFFF {
            f.push(126);
            f.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            f.push(127);
            f.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        f.extend_from_slice(payload);
        f
    }

    /// Reads until end of stream or error with a `bufsz`-byte buffer.
    fn drain(
        input: &[u8],
        chunk: usize,
        bufsz: usize,
    ) -> (Vec<u8>, Option<ErrorKind>, Vec<u8>, bool) {
        let mut ws = WsStream::new(Mock::new(input, chunk), Count(0));
        let mut got = Vec::new();
        let mut err = None;
        let (mut r, mut w) = ws.split();
        let mut buf = std::vec![0u8; bufsz];
        loop {
            match block_on(r.read(&mut buf)) {
                Ok(0) => break,
                Ok(n) => got.extend_from_slice(&buf[..n]),
                Err(e) => {
                    err = Some(e);
                    break;
                }
            }
        }
        let pending = w.pending();
        block_on(w.flush()).unwrap();
        (got, err, ws.inner.out.clone(), pending)
    }

    #[test]
    fn reader_returns_payload_of_7_and_16_bit_lengths() {
        let small: Vec<u8> = (0..125).collect();
        let mid: Vec<u8> = (0..300).map(|i| i as u8).collect();
        let big: Vec<u8> = (0..1400).map(|i| (i * 7) as u8).collect();
        let mut input = Vec::new();
        for p in [&small, &mid, &big] {
            input.extend(frame(0x82, p));
        }
        let want: Vec<u8> = [&small[..], &mid, &big].concat();
        for chunk in [1, 3, 64, 4096] {
            for bufsz in [1, 7, 4096] {
                let (got, err, ..) = drain(&input, chunk, bufsz);
                assert_eq!(err, None, "chunk {chunk} buf {bufsz}");
                assert_eq!(got, want, "chunk {chunk} buf {bufsz}");
            }
        }
    }

    #[test]
    fn reader_handles_64_bit_lengths() {
        let p: Vec<u8> = (0..70_000u32).map(|i| i as u8).collect();
        let (got, err, ..) = drain(&frame(0x82, &p), 4096, 4096);
        assert_eq!((err, got), (None, p));
    }

    #[test]
    fn reader_joins_fragments_and_skips_empty_frames() {
        let mut input = frame(0x02, b"he");
        input.extend(frame(0x00, b""));
        input.extend(frame(0x00, b"ll"));
        input.extend(frame(0x80, b"o"));
        input.extend(frame(0x82, b""));
        input.extend(frame(0x82, b"!"));
        let (got, err, ..) = drain(&input, 1, 16);
        assert_eq!((err, got), (None, b"hello!".to_vec()));
    }

    #[test]
    fn control_frames_may_interleave_with_fragments() {
        let mut input = frame(0x02, b"ab");
        input.extend(frame(0x89, b"png"));
        input.extend(frame(0x8A, b"unsolicited"));
        input.extend(frame(0x80, b"cd"));
        let (got, err, out, pending) = drain(&input, 2, 16);
        assert_eq!((err, got), (None, b"abcd".to_vec()));
        assert!(pending);
        // One pong, masked with the first RNG value (1 as LE bytes), payload "png".
        let mask = [1u8, 0, 0, 0];
        let mut want = std::vec![0x8A, 0x80 | 3];
        want.extend_from_slice(&mask);
        want.extend(b"png".iter().zip(mask.iter().cycle()).map(|(a, b)| a ^ b));
        assert_eq!(out, want);
    }

    #[test]
    fn ping_is_answered_on_flush_and_pending_clears() {
        let payload = [0x55u8; 125];
        for chunk in [1, 200] {
            let mut ws = WsStream::new(Mock::new(&frame(0x89, &payload), chunk), Count(8));
            let (mut r, mut w) = ws.split();
            assert!(!w.pending());
            let mut b = [0u8; 8];
            assert_eq!(block_on(r.read(&mut b)), Ok(0)); // ends after the ping
            assert!(w.pending());
            block_on(w.flush()).unwrap();
            assert!(!w.pending());
            block_on(w.flush()).unwrap(); // nothing more to send
            let out = &ws.inner.out;
            assert_eq!(out.len(), 2 + 4 + 125, "chunk {chunk}");
            assert_eq!(&out[..2], &[0x8A, 0x80 | 125]);
            let mask = &out[2..6];
            assert_eq!(mask, &[9, 0, 0, 0]);
            assert!(
                out[6..]
                    .iter()
                    .zip(mask.iter().cycle())
                    .all(|(c, m)| c ^ m == 0x55)
            );
        }
    }

    #[test]
    fn newer_ping_replaces_the_stashed_one() {
        let mut input = frame(0x89, b"one");
        input.extend(frame(0x89, b""));
        let (_, err, out, _) = drain(&input, 1, 8);
        assert_eq!(err, None);
        assert_eq!(out.len(), 6); // the empty pong: header and mask
        assert_eq!(&out[..2], &[0x8A, 0x80]);
    }

    #[test]
    fn close_ends_the_stream_and_stays_ended() {
        let mut input = frame(0x82, b"x");
        input.extend(frame(0x88, &[0x03, 0xE8]));
        input.extend(frame(0x82, b"never"));
        let mut ws = WsStream::new(Mock::new(&input, 1), Count(0));
        let (mut r, _w) = ws.split();
        let mut b = [0u8; 8];
        assert_eq!(block_on(r.read(&mut b)), Ok(1));
        assert_eq!(block_on(r.read(&mut b)), Ok(0));
        assert_eq!(block_on(r.read(&mut b)), Ok(0));
    }

    #[test]
    fn eof_between_frames_is_end_of_stream_but_mid_frame_is_an_error() {
        let (got, err, ..) = drain(&frame(0x82, b"ab"), 8, 8);
        assert_eq!((got, err), (b"ab".to_vec(), None));
        for cut in [1, 3] {
            let f = frame(0x82, b"abc");
            let (_, err, ..) = drain(&f[..cut], 8, 8);
            assert_eq!(err, Some(ErrorKind::InvalidData), "cut {cut}");
        }
        // Cut inside a ping payload and inside an extended length.
        let f = frame(0x89, b"abc");
        assert_eq!(drain(&f[..4], 8, 8).1, Some(ErrorKind::InvalidData));
        let f = frame(0x82, &[0u8; 300]);
        assert_eq!(drain(&f[..3], 8, 8).1, Some(ErrorKind::InvalidData));
    }

    #[test]
    fn protocol_violations_are_errors() {
        let ctl_long = frame(0x89, &[0u8; 126]);
        let bad: Vec<(&str, Vec<u8>)> = std::vec![
            ("text", frame(0x81, b"hi")),
            ("rsv1", frame(0xC2, b"hi")),
            ("rsv2", frame(0xA2, b"hi")),
            ("rsv3", frame(0x92, b"hi")),
            ("masked", {
                let mut f = frame(0x82, b"hi");
                f[1] |= 0x80;
                f
            }),
            ("unknown data opcode", frame(0x83, b"")),
            ("unknown control opcode", frame(0x8B, b"")),
            ("oversize ping", ctl_long),
            ("fragmented ping", frame(0x09, b"x")),
            ("fragmented close", frame(0x08, b"")),
            ("orphan continuation", frame(0x80, b"x")),
            ("new data inside message", {
                let mut f = frame(0x02, b"a");
                f.extend(frame(0x82, b"b"));
                f
            }),
            ("64-bit length top bit", {
                let mut f = std::vec![0x82, 127, 0x80, 0, 0, 0, 0, 0, 0, 0];
                f.push(0);
                f
            }),
            ("text continuation", {
                let mut f = frame(0x01, b"a");
                f.extend(frame(0x80, b"b"));
                f
            }),
        ];
        for (name, input) in bad {
            for chunk in [1, 100] {
                let (_, err, ..) = drain(&input, chunk, 16);
                assert_eq!(err, Some(ErrorKind::InvalidData), "{name} chunk {chunk}");
            }
        }
    }

    #[test]
    fn inner_read_errors_pass_through() {
        let mut ws = WsStream::new(Mock::new(b"", 1), Count(0));
        ws.inner.fail_read = false;
        let (mut r, _) = ws.split();
        let mut b = [0u8; 4];
        assert_eq!(block_on(r.read(&mut [])), Ok(0));
        assert_eq!(block_on(r.read(&mut b)), Ok(0));
    }

    #[test]
    fn primed_bytes_are_read_before_the_connection() {
        let mut first = frame(0x82, b"abc");
        let tail = first.split_off(3); // header + 1 payload byte arrive via prime
        let mut ws = WsStream::new(Mock::new(&tail, 1), Count(0));
        ws.prime(&first).unwrap();
        assert_eq!(ws.prime(&first), Err(NetError::Io)); // unread bytes pending
        let (mut r, _) = ws.split();
        let mut got = Vec::new();
        let mut b = [0u8; 8];
        loop {
            match block_on(r.read(&mut b)) {
                Ok(0) => break,
                Ok(n) => got.extend_from_slice(&b[..n]),
                Err(e) => panic!("{e:?}"),
            }
        }
        assert_eq!(got, b"abc");
        let mut ws = WsStream::new(Mock::new(b"", 1), Count(0));
        assert_eq!(ws.prime(&[0; PRIME_MAX + 1]), Err(NetError::Io));
        assert_eq!(ws.prime(&[]), Ok(()));
    }

    fn unmask(out: &[u8]) -> (u8, Vec<u8>, usize) {
        let (len, at) = match out[1] & 0x7F {
            126 => (usize::from(u16::from_be_bytes([out[2], out[3]])), 4),
            n => (usize::from(n), 2),
        };
        assert_eq!(out[1] & 0x80, 0x80, "client frames are masked");
        let mask = &out[at..at + 4];
        let p = out[at + 4..at + 4 + len]
            .iter()
            .zip(mask.iter().cycle())
            .map(|(c, m)| c ^ m)
            .collect();
        (out[0], p, at + 4 + len)
    }

    #[test]
    fn writer_emits_one_masked_binary_frame_per_write() {
        let mut ws = WsStream::new(Mock::new(b"", 1), Count(0));
        let (_, mut w) = ws.split();
        let a: Vec<u8> = (0..125).collect();
        let b: Vec<u8> = (0..126).map(|i| i as u8).collect();
        let c: Vec<u8> = (0..MAX_WRITE).map(|i| (i * 3) as u8).collect();
        for p in [&a, &b, &c] {
            assert_eq!(block_on(w.write(p)), Ok(p.len()));
        }
        assert_eq!(block_on(w.write(&[])), Ok(0));
        // Larger than one frame: the first MAX_WRITE bytes go, and the count says so.
        let big = std::vec![0xEEu8; MAX_WRITE + 100];
        assert_eq!(block_on(w.write(&big)), Ok(MAX_WRITE));
        block_on(w.flush()).unwrap();
        let out = ws.inner.out.clone();
        let mut at = 0;
        for want in [&a[..], &b, &c, &big[..MAX_WRITE]] {
            let (first, p, used) = unmask(&out[at..]);
            assert_eq!(first, 0x82);
            assert_eq!(p, want);
            at += used;
        }
        assert_eq!(at, out.len(), "no empty frame for the empty write");
        // Length encodings.
        assert_eq!(out[1], 0x80 | 125);
    }

    #[test]
    fn writer_wipes_its_frame_buffer_after_each_write() {
        let mut ws = WsStream::new(Mock::new(b"", 1), Count(0));
        {
            let (_, mut w) = ws.split();
            block_on(w.write(b"secret password")).unwrap();
        }
        assert!(ws.tx.iter().all(|&b| b == 0));
        assert!(!ws.inner.out.is_empty());
        assert_ne!(&ws.inner.out[..2], &[0, 0]);
    }

    #[test]
    fn writer_masks_differ_per_frame() {
        let mut ws = WsStream::new(Mock::new(b"", 1), Count(0));
        let (_, mut w) = ws.split();
        block_on(w.write(b"a")).unwrap();
        block_on(w.write(b"a")).unwrap();
        let o = &ws.inner.out;
        assert_eq!(&o[2..6], &[1, 0, 0, 0]);
        assert_eq!(&o[9..13], &[2, 0, 0, 0]);
    }

    #[test]
    fn state_survives_a_re_split() {
        let f = frame(0x82, b"abcd");
        let mut ws = WsStream::new(Mock::new(&f, 3), Count(0));
        let mut b = [0u8; 1];
        {
            let (mut r, _) = ws.split();
            assert_eq!(block_on(r.read(&mut b)), Ok(1));
            assert_eq!(b[0], b'a');
        }
        let (mut r, _) = ws.split();
        let mut rest = [0u8; 8];
        assert_eq!(block_on(r.read(&mut rest)), Ok(3));
        assert_eq!(&rest[..3], b"bcd");
    }

    // ---- fuzz-style ----

    /// xorshift64*, enough for test input.
    struct Xs(u64);
    impl Xs {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
    }

    #[test]
    fn fuzz_reader_never_panics() {
        let mut x = Xs(0x1234_5678_9ABC_DEF1);
        for round in 0..3000 {
            let len = (x.next() % 400) as usize;
            let mut input: Vec<u8> = (0..len).map(|_| x.next() as u8).collect();
            // Steer half of the inputs toward plausible frames so deeper states are reached.
            if round % 2 == 0 {
                let mut at = 0;
                while at + 1 < input.len() {
                    input[at] &= 0x8F;
                    input[at + 1] &= 0x7F;
                    if input[at + 1] > 125 {
                        input[at + 1] %= 126;
                    }
                    at += 2 + usize::from(input[at + 1]);
                }
            }
            let chunk = 1 + (x.next() % 9) as usize;
            let bufsz = 1 + (x.next() % 20) as usize;
            let (got, err, ..) = drain(&input, chunk, bufsz);
            assert!(err.is_none() || err == Some(ErrorKind::InvalidData));
            assert!(got.len() <= input.len());
        }
    }

    #[test]
    fn fuzz_handshake_never_panics() {
        let mut x = Xs(0xDEAD_BEEF_CAFE_F00D);
        let valid = response("");
        for round in 0..3000 {
            let mut input = if round % 3 == 0 {
                (0..(x.next() % 300) as usize)
                    .map(|_| x.next() as u8)
                    .collect()
            } else {
                valid.clone()
            };
            if round % 3 != 0 && !input.is_empty() {
                // Flip a few bytes of a valid response, or truncate it.
                for _ in 0..1 + x.next() % 3 {
                    let i = (x.next() as usize) % input.len();
                    input[i] = x.next() as u8;
                }
                if x.next().is_multiple_of(4) {
                    input.truncate((x.next() as usize) % input.len());
                }
            }
            let chunk = 1 + (x.next() % 50) as usize;
            let (r, _, _) = handshake(&input, chunk);
            if let Ok(n) = r {
                assert!(n <= 1024);
            }
        }
    }

    #[test]
    fn check_response_direct_edge_cases() {
        // Header region ends at the first CRLF of the terminator.
        assert_eq!(check_response(b"", ACCEPT), Err(NetError::Io));
        assert_eq!(check_response(b"\r\n", ACCEPT), Err(NetError::Io));
        assert_eq!(check_response(b"HTTP/1.1 101", ACCEPT), Err(NetError::Io));
        assert_eq!(
            check_response(&[0xFF, 0xFE, b'\r', b'\n'], ACCEPT),
            Err(NetError::Io)
        );
        let r = response("");
        assert_eq!(check_response(&r[..r.len() - 2], ACCEPT), Ok(()));
    }

    /// Against the local test brokers; needs the network: `cargo test -p em-app -- --ignored`.
    #[test]
    #[ignore = "needs the hil-brokers test broker on 10.0.20.191"]
    fn live_handshake_against_the_test_broker() {
        use std::io::{Read as _, Write as _};
        struct Tcp(std::net::TcpStream);
        impl ErrorType for Tcp {
            type Error = ErrorKind;
        }
        impl Read for Tcp {
            async fn read(&mut self, buf: &mut [u8]) -> Result<usize, ErrorKind> {
                self.0.read(buf).map_err(|_| ErrorKind::Other)
            }
        }
        impl Write for Tcp {
            async fn write(&mut self, buf: &[u8]) -> Result<usize, ErrorKind> {
                self.0.write(buf).map_err(|_| ErrorKind::Other)
            }

            async fn flush(&mut self) -> Result<(), ErrorKind> {
                Ok(())
            }
        }
        let tcp = std::net::TcpStream::connect("10.0.20.191:18845").expect("broker reachable");
        let mut s = Tcp(tcp);
        let mut scratch = [0u8; 1024];
        let r = block_on(ws_handshake(
            &mut s,
            "10.0.20.191",
            18845,
            "/",
            KEY,
            &mut scratch,
        ));
        assert_eq!(r, Ok(0));
    }
}
