//! The frame codec.
//!
//! Request: `A5 cmd seq len16 payload crc32`. Response: `5A status seq len16 payload crc32`.
//! The CRC-32 covers every byte before it. `len16` and the CRC are little-endian. `seq` is chosen
//! by the host and echoed by the device.

use crate::crc::{Crc32, crc32};
use crate::{
    Cmd, HEADER_LEN, MAX_FRAME, MAX_PAYLOAD, REQUEST_MAGIC, RESPONSE_MAGIC, Status, TRAILER_LEN,
};

/// Why a frame could not be decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// The first byte is not the magic of this direction.
    BadMagic,
    /// More bytes are needed: the frame is at least `needed` bytes long in total.
    Truncated {
        /// Total bytes the frame needs (the header alone, until the length is known).
        needed: usize,
    },
    /// The length field is above [`MAX_PAYLOAD`].
    Oversize {
        /// The length the frame claims.
        len: usize,
    },
    /// The CRC-32 does not match.
    BadCrc,
    /// A whole, valid frame with a command code this version does not know.
    UnknownCmd {
        /// Its sequence number, so the device can answer it.
        seq: u8,
    },
    /// A whole, valid frame with a status code this version does not know.
    UnknownStatus {
        /// Its sequence number.
        seq: u8,
    },
}

impl core::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::BadMagic => f.write_str("bad frame magic"),
            Self::Truncated { needed } => write!(f, "truncated frame (needs {needed} bytes)"),
            Self::Oversize { len } => write!(f, "frame payload of {len} bytes is too large"),
            Self::BadCrc => f.write_str("frame CRC mismatch"),
            Self::UnknownCmd { seq } => write!(f, "unknown command in frame {seq}"),
            Self::UnknownStatus { seq } => write!(f, "unknown status in frame {seq}"),
        }
    }
}

impl core::error::Error for DecodeError {}

/// Why a frame could not be encoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodeError {
    /// The payload is above [`MAX_PAYLOAD`].
    PayloadTooLarge,
    /// The output buffer is smaller than the frame.
    BufferTooSmall,
}

impl core::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::PayloadTooLarge => "payload too large",
            Self::BufferTooSmall => "output buffer too small",
        })
    }
}

impl core::error::Error for EncodeError {}

/// A decoded request, borrowing its payload from the input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request<'a> {
    /// The command.
    pub cmd: Cmd,
    /// The host's sequence number.
    pub seq: u8,
    /// The payload (at most [`MAX_PAYLOAD`] bytes).
    pub payload: &'a [u8],
}

/// A decoded response, borrowing its payload from the input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Response<'a> {
    /// The outcome.
    pub status: Status,
    /// The sequence number of the request it answers.
    pub seq: u8,
    /// The payload (at most [`MAX_PAYLOAD`] bytes).
    pub payload: &'a [u8],
}

/// The checked header of a frame whose CRC matched.
#[derive(Clone, Copy)]
struct Parsed {
    code: u8,
    seq: u8,
    payload_len: usize,
}

impl Parsed {
    const fn frame_len(self) -> usize {
        HEADER_LEN + self.payload_len + TRAILER_LEN
    }
}

/// Checks the frame at the start of `input`: magic, then length, then completeness, then CRC.
/// Every length is bounded before it indexes anything.
fn parse(magic: u8, input: &[u8]) -> Result<Parsed, DecodeError> {
    let Some(&first) = input.first() else {
        return Err(DecodeError::Truncated { needed: HEADER_LEN });
    };
    if first != magic {
        return Err(DecodeError::BadMagic);
    }
    if input.len() < HEADER_LEN {
        return Err(DecodeError::Truncated { needed: HEADER_LEN });
    }
    let payload_len = usize::from(u16::from_le_bytes([input[3], input[4]]));
    if payload_len > MAX_PAYLOAD {
        return Err(DecodeError::Oversize { len: payload_len });
    }
    let parsed = Parsed {
        code: input[1],
        seq: input[2],
        payload_len,
    };
    let total = parsed.frame_len();
    if input.len() < total {
        return Err(DecodeError::Truncated { needed: total });
    }
    let body = total - TRAILER_LEN;
    let mut want = [0u8; TRAILER_LEN];
    want.copy_from_slice(&input[body..total]);
    if crc32(&input[..body]) != u32::from_le_bytes(want) {
        return Err(DecodeError::BadCrc);
    }
    Ok(parsed)
}

fn payload_of(input: &[u8], p: Parsed) -> &[u8] {
    &input[HEADER_LEN..HEADER_LEN + p.payload_len]
}

/// Decodes the request frame at the start of `input`; returns it and the bytes it occupied.
///
/// # Errors
///
/// See [`DecodeError`]. `input` may hold more than one frame; only the first is looked at.
pub fn decode_request(input: &[u8]) -> Result<(Request<'_>, usize), DecodeError> {
    let p = parse(REQUEST_MAGIC, input)?;
    let cmd = Cmd::from_code(p.code).ok_or(DecodeError::UnknownCmd { seq: p.seq })?;
    Ok((
        Request {
            cmd,
            seq: p.seq,
            payload: payload_of(input, p),
        },
        p.frame_len(),
    ))
}

/// Decodes the response frame at the start of `input`; returns it and the bytes it occupied.
///
/// # Errors
///
/// See [`DecodeError`].
pub fn decode_response(input: &[u8]) -> Result<(Response<'_>, usize), DecodeError> {
    let p = parse(RESPONSE_MAGIC, input)?;
    let status = Status::from_code(p.code).ok_or(DecodeError::UnknownStatus { seq: p.seq })?;
    Ok((
        Response {
            status,
            seq: p.seq,
            payload: payload_of(input, p),
        },
        p.frame_len(),
    ))
}

/// Writes the header and the CRC of a frame whose payload is already at
/// `out[HEADER_LEN..HEADER_LEN + payload_len]`; returns the frame length. Lets a caller build a
/// reply in place without copying it.
///
/// # Errors
///
/// [`EncodeError::PayloadTooLarge`] above [`MAX_PAYLOAD`], [`EncodeError::BufferTooSmall`] if
/// `out` cannot hold the frame.
pub fn seal(
    out: &mut [u8],
    magic: u8,
    code: u8,
    seq: u8,
    payload_len: usize,
) -> Result<usize, EncodeError> {
    if payload_len > MAX_PAYLOAD {
        return Err(EncodeError::PayloadTooLarge);
    }
    let total = HEADER_LEN + payload_len + TRAILER_LEN;
    if out.len() < total {
        return Err(EncodeError::BufferTooSmall);
    }
    let len = (payload_len as u16).to_le_bytes();
    out[..HEADER_LEN].copy_from_slice(&[magic, code, seq, len[0], len[1]]);
    let body = total - TRAILER_LEN;
    let mut crc = Crc32::new();
    crc.update(&out[..body]);
    out[body..total].copy_from_slice(&crc.finish().to_le_bytes());
    Ok(total)
}

fn encode(
    out: &mut [u8],
    magic: u8,
    code: u8,
    seq: u8,
    payload: &[u8],
) -> Result<usize, EncodeError> {
    if payload.len() > MAX_PAYLOAD {
        return Err(EncodeError::PayloadTooLarge);
    }
    let total = HEADER_LEN + payload.len() + TRAILER_LEN;
    if out.len() < total {
        return Err(EncodeError::BufferTooSmall);
    }
    out[HEADER_LEN..HEADER_LEN + payload.len()].copy_from_slice(payload);
    seal(out, magic, code, seq, payload.len())
}

/// Encodes a request into `out`; returns the frame length.
///
/// # Errors
///
/// See [`EncodeError`].
pub fn encode_request(
    out: &mut [u8],
    cmd: Cmd,
    seq: u8,
    payload: &[u8],
) -> Result<usize, EncodeError> {
    encode(out, REQUEST_MAGIC, cmd.code(), seq, payload)
}

/// Encodes a response into `out`; returns the frame length.
///
/// # Errors
///
/// See [`EncodeError`].
pub fn encode_response(
    out: &mut [u8],
    status: Status,
    seq: u8,
    payload: &[u8],
) -> Result<usize, EncodeError> {
    encode(out, RESPONSE_MAGIC, status.code(), seq, payload)
}

/// Collects bytes from a stream and yields the frames in them, in a fixed buffer.
///
/// Recovery after a bad frame (wrong magic, oversize length, CRC mismatch) is by silence, not by
/// scanning: a magic byte inside a corrupted payload would start a false frame. The receiver
/// throws away what it holds and everything that arrives until the owner calls
/// [`Receiver::gap`] (the line was idle for a short gap, for example 50 ms), then starts fresh.
/// The payload a `next_*` call returns stays valid until the next call on the receiver.
///
/// A stray header that claims a long payload holds the stream until that many bytes arrive. The
/// owner calls [`Receiver::clear`] when the stream goes quiet with bytes held, which bounds the
/// stall.
#[derive(Clone, Debug)]
pub struct Receiver {
    buf: [u8; MAX_FRAME],
    len: usize,
    /// Bytes of the frame last returned, dropped on the next call.
    consumed: usize,
    /// After a bad frame: input is dropped until [`Receiver::gap`].
    discarding: bool,
}

impl Default for Receiver {
    fn default() -> Self {
        Self::new()
    }
}

impl Receiver {
    /// An empty receiver.
    pub const fn new() -> Self {
        Self {
            buf: [0; MAX_FRAME],
            len: 0,
            consumed: 0,
            discarding: false,
        }
    }

    fn drop_consumed(&mut self) {
        if self.consumed > 0 {
            self.buf.copy_within(self.consumed..self.len, 0);
            self.len -= self.consumed;
            self.consumed = 0;
        }
    }

    /// Forgets everything held (a session ended, or the stream went quiet mid-frame).
    pub fn clear(&mut self) {
        self.len = 0;
        self.consumed = 0;
        self.discarding = false;
    }

    /// The line has been idle for the recovery gap: ends the discarding that a bad frame began.
    /// Bytes of a good partial frame already held are kept.
    pub fn gap(&mut self) {
        self.discarding = false;
    }

    /// Whether input is being dropped until [`Receiver::gap`].
    pub fn is_discarding(&self) -> bool {
        self.discarding
    }

    /// Overwrites the buffer with zeros (the bytes of sectors and READ data pass through it).
    /// The compiler is told the buffer is observed, so the stores are not removed.
    pub fn wipe(&mut self) {
        self.buf.fill(0);
        self.len = 0;
        self.consumed = 0;
        core::hint::black_box(&mut self.buf);
    }

    /// Whether no byte is waiting.
    pub fn is_empty(&self) -> bool {
        self.len == self.consumed
    }

    /// Adds as much of `data` as fits and returns how many bytes it took; call `next_*` until it
    /// returns `None`, then push the rest.
    pub fn push(&mut self, data: &[u8]) -> usize {
        self.drop_consumed();
        if self.discarding {
            return data.len();
        }
        let n = data.len().min(MAX_FRAME - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&data[..n]);
        self.len += n;
        n
    }

    fn next(&mut self, magic: u8) -> Option<Result<(Parsed, &[u8]), DecodeError>> {
        self.drop_consumed();
        if self.len == 0 {
            return None;
        }
        let held = &self.buf[..self.len];
        match parse(magic, held) {
            Ok(p) => {
                self.consumed = p.frame_len();
                Some(Ok((p, payload_of(&self.buf, p))))
            }
            Err(DecodeError::Truncated { .. }) => None,
            Err(e) => {
                self.len = 0;
                self.consumed = 0;
                self.discarding = true;
                Some(Err(e))
            }
        }
    }

    /// The next request in the stream: `None` when more bytes are needed.
    pub fn next_request(&mut self) -> Option<Result<Request<'_>, DecodeError>> {
        Some(match self.next(REQUEST_MAGIC)? {
            Ok((p, payload)) => match Cmd::from_code(p.code) {
                Some(cmd) => Ok(Request {
                    cmd,
                    seq: p.seq,
                    payload,
                }),
                None => Err(DecodeError::UnknownCmd { seq: p.seq }),
            },
            Err(e) => Err(e),
        })
    }

    /// The next response in the stream: `None` when more bytes are needed.
    pub fn next_response(&mut self) -> Option<Result<Response<'_>, DecodeError>> {
        Some(match self.next(RESPONSE_MAGIC)? {
            Ok((p, payload)) => match Status::from_code(p.code) {
                Some(status) => Ok(Response {
                    status,
                    seq: p.seq,
                    payload,
                }),
                None => Err(DecodeError::UnknownStatus { seq: p.seq }),
            },
            Err(e) => Err(e),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MAX_DATA;
    use std::vec::Vec;

    fn req(cmd: Cmd, seq: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = std::vec![0u8; MAX_FRAME];
        let n = encode_request(&mut out, cmd, seq, payload).unwrap();
        out.truncate(n);
        out
    }

    fn resp(status: Status, seq: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = std::vec![0u8; MAX_FRAME];
        let n = encode_response(&mut out, status, seq, payload).unwrap();
        out.truncate(n);
        out
    }

    #[test]
    fn request_layout_is_as_documented() {
        let f = req(Cmd::Read, 9, &[1, 2, 3]);
        assert_eq!(&f[..8], &[0xA5, 2, 9, 3, 0, 1, 2, 3]);
        assert_eq!(f.len(), 8 + 4);
        let crc = crc32(&f[..8]).to_le_bytes();
        assert_eq!(&f[8..], &crc);
    }

    #[test]
    fn requests_round_trip_for_every_command() {
        for &cmd in Cmd::ALL {
            for payload in [&[][..], &[7u8][..], &[0xA5; 40][..]] {
                let f = req(cmd, 200, payload);
                let (r, used) = decode_request(&f).unwrap();
                assert_eq!(
                    (r.cmd, r.seq, r.payload, used),
                    (cmd, 200, payload, f.len())
                );
            }
        }
    }

    #[test]
    fn responses_round_trip_for_every_status() {
        for &status in Status::ALL {
            let f = resp(status, 3, b"hello");
            let (r, used) = decode_response(&f).unwrap();
            assert_eq!(
                (r.status, r.seq, r.payload, used),
                (status, 3, &b"hello"[..], f.len())
            );
        }
    }

    #[test]
    fn a_largest_frame_round_trips() {
        let payload: Vec<u8> = (0..MAX_PAYLOAD).map(|i| i as u8).collect();
        let f = req(Cmd::WriteSector, 1, &payload);
        assert_eq!(f.len(), MAX_FRAME);
        let (r, used) = decode_request(&f).unwrap();
        assert_eq!((r.payload, used), (&payload[..], MAX_FRAME));
        // A sector plus its arguments fits.
        const { assert!(MAX_DATA + 5 <= MAX_PAYLOAD) };
    }

    #[test]
    fn decode_reads_only_the_first_frame() {
        let mut two = req(Cmd::Info, 1, &[]);
        let first = two.len();
        two.extend(req(Cmd::Info, 2, &[]));
        let (r, used) = decode_request(&two).unwrap();
        assert_eq!((r.seq, used), (1, first));
    }

    #[test]
    fn bad_magic_is_refused() {
        let mut f = req(Cmd::Info, 1, &[]);
        f[0] = 0x5A;
        assert_eq!(decode_request(&f), Err(DecodeError::BadMagic));
        // A response is not a request, and the other way round.
        let r = resp(Status::Ok, 1, &[]);
        assert_eq!(decode_request(&r), Err(DecodeError::BadMagic));
        assert_eq!(
            decode_response(&req(Cmd::Info, 1, &[])),
            Err(DecodeError::BadMagic)
        );
    }

    #[test]
    fn a_flipped_bit_anywhere_is_refused() {
        let f = req(Cmd::Read, 5, &[1, 2, 3, 4, 5, 6, 7]);
        for i in 0..f.len() {
            for bit in 0..8 {
                let mut g = f.clone();
                g[i] ^= 1 << bit;
                // Never accepted as the original. The length field may also turn it into a
                // truncated or oversize frame; any refusal is right.
                if let Ok((r, _)) = decode_request(&g) {
                    panic!("accepted a corrupted frame: byte {i} bit {bit}: {r:?}");
                }
            }
        }
    }

    #[test]
    fn bad_crc_is_refused() {
        let mut f = req(Cmd::Read, 5, &[1, 2, 3]);
        let last = f.len() - 1;
        f[last] ^= 0xFF;
        assert_eq!(decode_request(&f), Err(DecodeError::BadCrc));
        let mut f = req(Cmd::Read, 5, &[1, 2, 3]);
        f[6] ^= 1;
        assert_eq!(decode_request(&f), Err(DecodeError::BadCrc));
    }

    #[test]
    fn oversize_len_is_refused_before_it_is_used() {
        for len in [MAX_PAYLOAD as u16 + 1, 5000, u16::MAX] {
            let l = len.to_le_bytes();
            // Only the header: the decoder must not wait for `len` bytes.
            let f = [0xA5, 2, 1, l[0], l[1]];
            assert_eq!(
                decode_request(&f),
                Err(DecodeError::Oversize {
                    len: usize::from(len)
                })
            );
        }
        // The encoder refuses it too.
        let mut out = std::vec![0u8; MAX_FRAME + 100];
        assert_eq!(
            encode_request(&mut out, Cmd::Read, 0, &std::vec![0u8; MAX_PAYLOAD + 1]),
            Err(EncodeError::PayloadTooLarge)
        );
        assert_eq!(
            seal(&mut out, 0xA5, 2, 0, MAX_PAYLOAD + 1),
            Err(EncodeError::PayloadTooLarge)
        );
    }

    #[test]
    fn truncated_frames_say_how_much_is_needed() {
        assert_eq!(
            decode_request(&[]),
            Err(DecodeError::Truncated { needed: HEADER_LEN })
        );
        assert_eq!(
            decode_request(&[0xA5, 1, 1]),
            Err(DecodeError::Truncated { needed: HEADER_LEN })
        );
        let f = req(Cmd::Read, 1, &[1, 2, 3, 4]);
        for cut in HEADER_LEN..f.len() {
            assert_eq!(
                decode_request(&f[..cut]),
                Err(DecodeError::Truncated { needed: f.len() })
            );
        }
    }

    #[test]
    fn unknown_command_and_status_are_reported_with_their_seq() {
        for code in [0u8, 6, 0x7F, 0xFF] {
            let mut out = [0u8; 16];
            let n = seal(&mut out, REQUEST_MAGIC, code, 42, 0).unwrap();
            assert_eq!(
                decode_request(&out[..n]),
                Err(DecodeError::UnknownCmd { seq: 42 })
            );
        }
        let mut out = [0u8; 16];
        let n = seal(&mut out, RESPONSE_MAGIC, 99, 7, 0).unwrap();
        assert_eq!(
            decode_response(&out[..n]),
            Err(DecodeError::UnknownStatus { seq: 7 })
        );
    }

    #[test]
    fn encode_refuses_a_small_buffer() {
        let mut out = [0u8; 10];
        assert_eq!(
            encode_request(&mut out, Cmd::Read, 0, &[1, 2, 3]),
            Err(EncodeError::BufferTooSmall)
        );
        let mut out = [0u8; 9];
        assert_eq!(
            encode_request(&mut out, Cmd::Info, 0, &[]),
            Ok(HEADER_LEN + TRAILER_LEN)
        );
        let mut out = [0u8; 8];
        assert_eq!(
            encode_request(&mut out, Cmd::Info, 0, &[]),
            Err(EncodeError::BufferTooSmall)
        );
    }

    #[test]
    fn seal_builds_a_reply_in_place() {
        let mut out = [0u8; 32];
        out[HEADER_LEN..HEADER_LEN + 3].copy_from_slice(&[9, 8, 7]);
        let n = seal(&mut out, RESPONSE_MAGIC, Status::Ok.code(), 4, 3).unwrap();
        let (r, used) = decode_response(&out[..n]).unwrap();
        assert_eq!((r.payload, used), (&[9u8, 8, 7][..], n));
    }

    #[test]
    fn receiver_yields_frames_split_anywhere() {
        let mut stream = req(Cmd::Info, 1, &[]);
        stream.extend(req(Cmd::Read, 2, &[5; 7]));
        stream.extend(req(Cmd::Sha256, 3, &[]));
        for chunk in 1..=stream.len() {
            let mut rx = Receiver::new();
            let mut seqs = Vec::new();
            for piece in stream.chunks(chunk) {
                let mut left = piece;
                while !left.is_empty() {
                    let n = rx.push(left);
                    left = &left[n..];
                    while let Some(r) = rx.next_request() {
                        seqs.push(r.unwrap().seq);
                    }
                }
            }
            assert_eq!(seqs, [1, 2, 3], "chunk {chunk}");
            assert!(rx.is_empty());
        }
    }

    /// Feeds `data` and drains the receiver; returns the sequence numbers of good requests and
    /// the number of errors.
    fn feed(rx: &mut Receiver, data: &[u8]) -> (Vec<u8>, usize) {
        let (mut good, mut errs) = (Vec::new(), 0);
        let mut left = data;
        while !left.is_empty() {
            left = &left[rx.push(left)..];
            while let Some(r) = rx.next_request() {
                match r {
                    Ok(r) => good.push(r.seq),
                    Err(_) => errs += 1,
                }
            }
        }
        (good, errs)
    }

    #[test]
    fn a_bad_frame_discards_input_until_the_line_is_idle() {
        let mut rx = Receiver::new();
        // A frame with a bad CRC, then a good frame straight behind it: both are dropped.
        let mut bad = req(Cmd::Read, 2, &[1, 2, 3]);
        bad[6] ^= 0x40;
        let mut stream = bad;
        stream.extend(req(Cmd::Info, 3, &[]));
        assert_eq!(feed(&mut rx, &stream), (Vec::new(), 1));
        assert!(rx.is_discarding());
        assert_eq!(feed(&mut rx, &req(Cmd::Info, 4, &[])), (Vec::new(), 0));
        // After the gap the next frame is read.
        rx.gap();
        assert!(!rx.is_discarding());
        assert_eq!(feed(&mut rx, &req(Cmd::Info, 5, &[])), (std::vec![5], 0));
    }

    #[test]
    fn magic_bytes_inside_a_corrupted_payload_do_not_start_false_frames() {
        // A payload full of 0xA5: after the CRC failure a scan would find a "frame" at every
        // byte. Silence-based recovery reports exactly one error and then reads the next frame.
        let payload = std::vec![REQUEST_MAGIC; 200];
        let mut bad = req(Cmd::WriteSector, 9, &payload);
        let n = bad.len();
        bad[n - 1] ^= 0xFF;
        let mut rx = Receiver::new();
        let (good, errs) = feed(&mut rx, &bad);
        assert_eq!((good.len(), errs), (0, 1));
        // The same stream split into small pieces.
        let mut rx = Receiver::new();
        let mut total = (0, 0);
        for piece in bad.chunks(7) {
            let (g, e) = feed(&mut rx, piece);
            total = (total.0 + g.len(), total.1 + e);
        }
        assert_eq!(total, (0, 1));
        rx.gap();
        assert_eq!(feed(&mut rx, &req(Cmd::Info, 10, &[])), (std::vec![10], 0));
    }

    #[test]
    fn garbage_with_magic_lookalikes_costs_only_the_gap() {
        let mut rx = Receiver::new();
        let junk = [0x00, 0xA5, 0x02, 0x01, 0xFF, 0xFF, 0x11, 0xA5, 0xA5];
        assert_eq!(feed(&mut rx, &junk), (Vec::new(), 1));
        rx.gap();
        assert_eq!(feed(&mut rx, &req(Cmd::Info, 1, &[])), (std::vec![1], 0));
    }

    #[test]
    fn clear_ends_discarding_too() {
        let mut rx = Receiver::new();
        feed(&mut rx, &[0x00]);
        assert!(rx.is_discarding());
        rx.clear();
        assert_eq!(feed(&mut rx, &req(Cmd::Info, 1, &[])), (std::vec![1], 0));
    }

    #[test]
    fn wipe_zeroes_the_held_bytes() {
        let mut rx = Receiver::new();
        rx.push(&req(Cmd::WriteSector, 1, &[0xEE; 300]));
        rx.wipe();
        assert!(rx.is_empty());
        assert!(rx.next_request().is_none());
        assert!(rx.buf.iter().all(|&b| b == 0));
    }

    #[test]
    fn receiver_reports_unknown_cmd_and_carries_on() {
        let mut out = [0u8; 16];
        let n = seal(&mut out, REQUEST_MAGIC, 0x70, 11, 0).unwrap();
        let mut stream = out[..n].to_vec();
        stream.extend(req(Cmd::Info, 12, &[]));
        let mut rx = Receiver::new();
        rx.push(&stream);
        assert_eq!(
            rx.next_request().unwrap().unwrap_err(),
            DecodeError::UnknownCmd { seq: 11 }
        );
        assert_eq!(rx.next_request().unwrap().unwrap().seq, 12);
        assert!(rx.next_request().is_none());
    }

    #[test]
    fn receiver_never_wedges_on_a_full_buffer_of_garbage() {
        let mut rx = Receiver::new();
        let junk = std::vec![0xA5u8; MAX_FRAME * 3];
        let mut left = &junk[..];
        while !left.is_empty() {
            let n = rx.push(left);
            assert!(n > 0, "receiver stopped taking bytes");
            left = &left[n..];
            while rx.next_request().is_some() {}
        }
        // And a real frame afterwards still gets through.
        rx.clear();
        rx.push(&req(Cmd::Info, 77, &[]));
        assert_eq!(rx.next_request().unwrap().unwrap().seq, 77);
    }

    #[test]
    fn receiver_holds_a_largest_frame() {
        let payload = std::vec![0x5Au8; MAX_PAYLOAD];
        let f = req(Cmd::WriteSector, 1, &payload);
        let mut rx = Receiver::new();
        assert_eq!(rx.push(&f), f.len());
        let r = rx.next_request().unwrap().unwrap();
        assert_eq!(r.payload.len(), MAX_PAYLOAD);
    }

    #[test]
    fn responses_stream_too() {
        let mut stream = resp(Status::Range, 1, &[]);
        stream.extend(resp(Status::Ok, 2, b"xy"));
        let mut rx = Receiver::new();
        rx.push(&stream);
        assert_eq!(rx.next_response().unwrap().unwrap().status, Status::Range);
        let r = rx.next_response().unwrap().unwrap();
        assert_eq!((r.seq, r.payload), (2, &b"xy"[..]));
        assert!(rx.next_response().is_none());
    }

    /// xorshift64*, enough to make reproducible noise without a dependency.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn fill(&mut self, buf: &mut [u8]) {
            for b in buf {
                *b = (self.next() >> 24) as u8;
            }
        }
    }

    #[test]
    fn fuzz_random_bytes_never_panic() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let mut buf = std::vec![0u8; MAX_FRAME + 64];
        for round in 0..20_000 {
            let len = (rng.next() % (buf.len() as u64 + 1)) as usize;
            rng.fill(&mut buf[..len]);
            // Half the rounds start like a frame, so the length and CRC paths are reached.
            if round % 2 == 0 && len >= HEADER_LEN {
                buf[0] = if round % 4 == 0 { 0xA5 } else { 0x5A };
                if round % 8 < 4 {
                    let l = (rng.next() % (MAX_PAYLOAD as u64 + 40)) as u16;
                    buf[3..5].copy_from_slice(&l.to_le_bytes());
                }
            }
            let input = &buf[..len];
            if let Ok((r, used)) = decode_request(input) {
                assert!(used <= len && r.payload.len() <= MAX_PAYLOAD);
            }
            if let Ok((r, used)) = decode_response(input) {
                assert!(used <= len && r.payload.len() <= MAX_PAYLOAD);
            }
            // And through the receiver, in ragged pieces.
            let mut rx = Receiver::new();
            let mut left = input;
            while !left.is_empty() {
                let piece = (1 + rng.next() % 200) as usize;
                let n = rx.push(&left[..piece.min(left.len())]);
                assert!(n > 0 || rx.next_request().is_some());
                left = &left[n..];
                while rx.next_request().is_some() {}
                while rx.next_response().is_some() {}
            }
        }
    }

    #[test]
    fn fuzz_mutated_frames_never_panic_and_are_never_misread() {
        let mut rng = Rng(0xDEAD_BEEF_1234_5678);
        let mut payload = [0u8; 300];
        for _ in 0..5_000 {
            rng.fill(&mut payload);
            let plen = (rng.next() % 300) as usize;
            let good = req(Cmd::Read, (rng.next() & 0xFF) as u8, &payload[..plen]);
            let mut bad = good.clone();
            let flips = 1 + rng.next() % 3;
            for _ in 0..flips {
                let i = (rng.next() % bad.len() as u64) as usize;
                bad[i] ^= 1 << (rng.next() % 8);
            }
            // Also cut it short sometimes.
            if rng.next().is_multiple_of(3) {
                bad.truncate((rng.next() % bad.len() as u64) as usize);
            }
            if let Ok((r, used)) = decode_request(&bad) {
                // CRC-32 detects up to three flipped bits at these lengths, so only an
                // unchanged frame can be accepted.
                assert_eq!(&bad[..used], &good[..], "misread {r:?}");
            }
        }
    }
}
