//! MQTT 3.1.1 client codec for the session loop: CONNECT with a will, CONNACK, QoS 0
//! PUBLISH, PINGREQ, PINGRESP and DISCONNECT, written into and read from caller-owned
//! buffers.
//!
//! The uplink only publishes, so the codec covers just what a publish-only client sends and
//! receives. Broker bytes are untrusted: the [`Decoder`] keeps at most two body bytes, caps
//! the remaining length at [`SKIP_MAX`], skips packets it has no use for, and reports
//! anything malformed as an error instead of panicking.

/// A PINGREQ packet.
pub const PINGREQ: [u8; 2] = [0xC0, 0x00];
/// A DISCONNECT packet.
pub const DISCONNECT: [u8; 2] = [0xE0, 0x00];
/// The largest remaining length the protocol can express (four length bytes).
pub const MAX_REMAINING: usize = 268_435_455;
/// The largest packet body the decoder accepts from a broker. The client never subscribes,
/// so a broker has no reason to send more; a larger length ends the session.
pub const SKIP_MAX: u32 = 4096;
/// CONNACK return code for an accepted connection.
pub const CONNACK_ACCEPTED: u8 = 0;

const TYPE_CONNECT: u8 = 1;
const TYPE_CONNACK: u8 = 2;
const TYPE_PUBLISH: u8 = 3;
const TYPE_PUBREL: u8 = 6;
const TYPE_SUBSCRIBE: u8 = 8;
const TYPE_UNSUBSCRIBE: u8 = 10;
const TYPE_PINGREQ: u8 = 12;
const TYPE_PINGRESP: u8 = 13;
const TYPE_DISCONNECT: u8 = 14;

const FLAG_CLEAN: u8 = 0x02;
const FLAG_WILL: u8 = 0x04;
const FLAG_WILL_RETAIN: u8 = 0x20;
const FLAG_PASSWORD: u8 = 0x40;
const FLAG_USER: u8 = 0x80;

/// Why a packet could not be encoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodeError {
    /// The output buffer is too small for the packet.
    BufferTooSmall,
    /// A string or binary field is longer than 65535 bytes, or the packet longer than
    /// [`MAX_REMAINING`].
    TooLong,
    /// A string holds U+0000, or a topic is empty or holds a wildcard.
    InvalidString,
    /// A password without a user name (MQTT 3.1.1 forbids it).
    PasswordWithoutUser,
}

/// The will the broker publishes if the connection drops without a DISCONNECT. QoS 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Will<'a> {
    /// The topic the will goes to.
    pub topic: &'a str,
    /// The will message.
    pub payload: &'a [u8],
    /// Whether the broker retains the will message.
    pub retain: bool,
}

/// The fields of a CONNECT packet.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Connect<'a> {
    /// The client identifier; may be empty with a clean session.
    pub client_id: &'a str,
    /// The keepalive, in seconds.
    pub keepalive_secs: u16,
    /// Whether the broker discards earlier session state.
    pub clean_session: bool,
    /// The will, if any.
    pub will: Option<Will<'a>>,
    /// The user name, if any.
    pub user: Option<&'a str>,
    /// The password, if any; needs a user name.
    pub password: Option<&'a [u8]>,
}

impl core::fmt::Debug for Connect<'_> {
    /// Leaves out the user name and the password.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Connect")
            .field("client_id", &self.client_id)
            .field("keepalive_secs", &self.keepalive_secs)
            .field("clean_session", &self.clean_session)
            .field("will", &self.will)
            .field("user", &self.user.map(|_| "***"))
            .field("password", &self.password.map(|_| "***"))
            .finish()
    }
}

/// Writes the variable-length remaining-length field for `len` into `out` and returns its
/// size (1 to 4 bytes), or `None` if `len` exceeds [`MAX_REMAINING`].
pub fn encode_remaining_len(len: usize, out: &mut [u8; 4]) -> Option<usize> {
    if len > MAX_REMAINING {
        return None;
    }
    let mut x = len;
    let mut n = 0;
    loop {
        // `x % 128` fits in a byte.
        let mut b = (x % 128) as u8;
        x /= 128;
        if x > 0 {
            b |= 0x80;
        }
        out[n] = b;
        n += 1;
        if x == 0 {
            return Some(n);
        }
    }
}

/// A cursor that fails instead of writing past the end of its buffer.
struct Writer<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl Writer<'_> {
    fn bytes(&mut self, b: &[u8]) -> Result<(), EncodeError> {
        let end = self.pos.checked_add(b.len()).ok_or(EncodeError::TooLong)?;
        self.buf
            .get_mut(self.pos..end)
            .ok_or(EncodeError::BufferTooSmall)?
            .copy_from_slice(b);
        self.pos = end;
        Ok(())
    }

    fn byte(&mut self, b: u8) -> Result<(), EncodeError> {
        self.bytes(&[b])
    }

    /// A two-byte big-endian length, then the bytes.
    fn binary(&mut self, b: &[u8]) -> Result<(), EncodeError> {
        let len = u16::try_from(b.len()).map_err(|_| EncodeError::TooLong)?;
        self.bytes(&len.to_be_bytes())?;
        self.bytes(b)
    }

    fn header(&mut self, first: u8, remaining: usize) -> Result<(), EncodeError> {
        let mut len = [0u8; 4];
        let n = encode_remaining_len(remaining, &mut len).ok_or(EncodeError::TooLong)?;
        self.byte(first)?;
        self.bytes(&len[..n])
    }
}

/// A UTF-8 string field: valid by type, so only U+0000 (MQTT-1.5.3-2) and the length are
/// checked.
fn check_str(s: &str) -> Result<usize, EncodeError> {
    if s.bytes().any(|b| b == 0) {
        return Err(EncodeError::InvalidString);
    }
    field_len(s.len())
}

/// The size of a length-prefixed field holding `n` bytes.
fn field_len(n: usize) -> Result<usize, EncodeError> {
    if n > usize::from(u16::MAX) {
        return Err(EncodeError::TooLong);
    }
    Ok(2 + n)
}

/// A topic name for PUBLISH or a will: non-empty and without wildcards (MQTT-3.3.2-1, -2).
fn check_topic(t: &str) -> Result<usize, EncodeError> {
    if t.is_empty() || t.bytes().any(|b| b == b'+' || b == b'#') {
        return Err(EncodeError::InvalidString);
    }
    check_str(t)
}

/// Writes a CONNECT packet (protocol level 4) into `out` and returns its length.
///
/// # Errors
///
/// [`EncodeError::BufferTooSmall`] if `out` is too short, [`EncodeError::TooLong`] for an
/// oversized field, [`EncodeError::InvalidString`] for a string with U+0000 or a bad will
/// topic, [`EncodeError::PasswordWithoutUser`] for a password with no user name.
pub fn encode_connect(out: &mut [u8], c: &Connect<'_>) -> Result<usize, EncodeError> {
    if c.password.is_some() && c.user.is_none() {
        return Err(EncodeError::PasswordWithoutUser);
    }
    // Protocol name (6), level (1), flags (1), keepalive (2).
    let mut body = 10 + check_str(c.client_id)?;
    let mut flags = 0u8;
    if c.clean_session {
        flags |= FLAG_CLEAN;
    }
    if let Some(w) = &c.will {
        body += check_topic(w.topic)? + field_len(w.payload.len())?;
        flags |= FLAG_WILL;
        if w.retain {
            flags |= FLAG_WILL_RETAIN;
        }
    }
    if let Some(u) = c.user {
        body += check_str(u)?;
        flags |= FLAG_USER;
    }
    if let Some(p) = c.password {
        body += field_len(p.len())?;
        flags |= FLAG_PASSWORD;
    }

    let mut w = Writer { buf: out, pos: 0 };
    w.header(TYPE_CONNECT << 4, body)?;
    w.binary(b"MQTT")?;
    w.byte(4)?;
    w.byte(flags)?;
    w.bytes(&c.keepalive_secs.to_be_bytes())?;
    w.binary(c.client_id.as_bytes())?;
    if let Some(will) = &c.will {
        w.binary(will.topic.as_bytes())?;
        w.binary(will.payload)?;
    }
    if let Some(u) = c.user {
        w.binary(u.as_bytes())?;
    }
    if let Some(p) = c.password {
        w.binary(p)?;
    }
    Ok(w.pos)
}

/// Writes a QoS 0 PUBLISH packet into `out` and returns its length.
///
/// # Errors
///
/// [`EncodeError::BufferTooSmall`] if `out` is too short, [`EncodeError::TooLong`] for an
/// oversized topic or packet, [`EncodeError::InvalidString`] for an empty topic or one with
/// a wildcard or U+0000.
pub fn encode_publish(
    out: &mut [u8],
    topic: &str,
    payload: &[u8],
    retain: bool,
) -> Result<usize, EncodeError> {
    let body = check_topic(topic)?
        .checked_add(payload.len())
        .ok_or(EncodeError::TooLong)?;
    let mut w = Writer { buf: out, pos: 0 };
    w.header((TYPE_PUBLISH << 4) | u8::from(retain), body)?;
    w.binary(topic.as_bytes())?;
    w.bytes(payload)?;
    Ok(w.pos)
}

/// A packet from the broker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Packet {
    /// The answer to CONNECT.
    ConnAck {
        /// The broker kept an earlier session.
        session_present: bool,
        /// The return code; [`CONNACK_ACCEPTED`] means accepted.
        code: u8,
    },
    /// The answer to PINGREQ.
    PingResp,
    /// A well-formed packet the client has no use for (PUBLISH, acknowledgements); its body
    /// was skipped.
    Skipped {
        /// The packet type (upper four bits of the first byte).
        kind: u8,
    },
}

/// Why broker bytes were rejected. After an error the decoder stays failed: the session
/// must end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// The bytes break the protocol: a reserved or client-only packet type, bad flags, an
    /// over-long length field, or a CONNACK or PINGRESP of the wrong size.
    Malformed,
    /// The remaining length exceeds [`SKIP_MAX`].
    TooLarge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Header,
    Length { shift: u8 },
    Body,
    Failed(DecodeError),
}

/// An incremental decoder for broker packets. Holds no buffer: it keeps the two bytes of a
/// CONNACK body and counts the rest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decoder {
    state: State,
    kind: u8,
    remaining: u32,
    got: u32,
    body: [u8; 2],
}

impl Decoder {
    /// A decoder waiting for the first byte of a packet.
    pub const fn new() -> Self {
        Self {
            state: State::Header,
            kind: 0,
            remaining: 0,
            got: 0,
            body: [0; 2],
        }
    }

    /// Takes as many bytes of `bytes` as it needs to finish one packet. Returns how many it
    /// took and the packet, if one finished; call again with the rest.
    ///
    /// # Errors
    ///
    /// A [`DecodeError`] if the bytes are malformed; every later call fails the same way.
    pub fn feed(&mut self, bytes: &[u8]) -> (usize, Result<Option<Packet>, DecodeError>) {
        for (i, &b) in bytes.iter().enumerate() {
            match self.push(b) {
                Ok(None) => {}
                r => return (i + 1, r),
            }
        }
        (bytes.len(), Ok(None))
    }

    /// Takes one byte.
    ///
    /// # Errors
    ///
    /// A [`DecodeError`] if the bytes are malformed; every later call fails the same way.
    pub fn push(&mut self, b: u8) -> Result<Option<Packet>, DecodeError> {
        match self.state {
            State::Failed(e) => Err(e),
            State::Header => {
                let kind = b >> 4;
                let flags = b & 0x0F;
                let ok = match kind {
                    // PUBLISH: any DUP/RETAIN, but QoS 3 is invalid (MQTT-3.3.1-4).
                    TYPE_PUBLISH => flags & 0x06 != 0x06,
                    TYPE_PUBREL => flags == 0x02,
                    // Reserved types, and the ones only a client sends.
                    0 | 15 | TYPE_CONNECT | TYPE_SUBSCRIBE | TYPE_UNSUBSCRIBE | TYPE_PINGREQ
                    | TYPE_DISCONNECT => false,
                    _ => flags == 0,
                };
                if !ok {
                    return self.fail(DecodeError::Malformed);
                }
                self.kind = kind;
                self.remaining = 0;
                self.got = 0;
                self.state = State::Length { shift: 0 };
                Ok(None)
            }
            State::Length { shift } => {
                self.remaining |= u32::from(b & 0x7F) << shift;
                if b & 0x80 != 0 {
                    // A fourth byte must end the field.
                    if shift >= 21 {
                        return self.fail(DecodeError::Malformed);
                    }
                    self.state = State::Length { shift: shift + 7 };
                    return Ok(None);
                }
                if self.remaining > SKIP_MAX {
                    return self.fail(DecodeError::TooLarge);
                }
                let fits = match self.kind {
                    TYPE_CONNACK => self.remaining == 2,
                    TYPE_PINGRESP => self.remaining == 0,
                    _ => true,
                };
                if !fits {
                    return self.fail(DecodeError::Malformed);
                }
                if self.remaining == 0 {
                    return self.finish();
                }
                self.state = State::Body;
                Ok(None)
            }
            State::Body => {
                if let Some(slot) = self.body.get_mut(self.got as usize) {
                    *slot = b;
                }
                self.got += 1;
                if self.got < self.remaining {
                    return Ok(None);
                }
                self.finish()
            }
        }
    }

    fn finish(&mut self) -> Result<Option<Packet>, DecodeError> {
        self.state = State::Header;
        let p = match self.kind {
            TYPE_CONNACK => {
                let [flags, code] = self.body;
                // Only bit 0 is defined (MQTT-3.2.2-1 reserves the rest); a refused
                // connection never reports a session (MQTT-3.2.2-4).
                if flags & !1 != 0 || (flags & 1 != 0 && code != CONNACK_ACCEPTED) {
                    return self.fail(DecodeError::Malformed);
                }
                Packet::ConnAck {
                    session_present: flags & 1 != 0,
                    code,
                }
            }
            TYPE_PINGRESP => Packet::PingResp,
            kind => Packet::Skipped { kind },
        };
        Ok(Some(p))
    }

    fn fail(&mut self, e: DecodeError) -> Result<Option<Packet>, DecodeError> {
        self.state = State::Failed(e);
        Err(e)
    }
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn rl(len: usize) -> Vec<u8> {
        let mut b = [0u8; 4];
        let n = encode_remaining_len(len, &mut b).expect("in range");
        b[..n].to_vec()
    }

    #[test]
    fn remaining_length_matches_the_spec_table() {
        // MQTT 3.1.1 section 2.2.3, Table 2.4: the boundaries of each length size.
        let table: &[(usize, &[u8])] = &[
            (0, &[0x00]),
            (127, &[0x7F]),
            (128, &[0x80, 0x01]),
            (16_383, &[0xFF, 0x7F]),
            (16_384, &[0x80, 0x80, 0x01]),
            (2_097_151, &[0xFF, 0xFF, 0x7F]),
            (2_097_152, &[0x80, 0x80, 0x80, 0x01]),
            (268_435_455, &[0xFF, 0xFF, 0xFF, 0x7F]),
        ];
        for &(len, want) in table {
            assert_eq!(rl(len), want, "length {len}");
        }
        let mut b = [0u8; 4];
        assert_eq!(encode_remaining_len(MAX_REMAINING + 1, &mut b), None);
        assert_eq!(encode_remaining_len(usize::MAX, &mut b), None);
    }

    #[test]
    fn connect_variable_header_matches_the_spec_example() {
        // MQTT 3.1.1 section 3.1.2.10, Figure 3.6: "MQTT", level 4, flags 0xCE (user,
        // password, will QoS 1, will, clean session), keepalive 10. This codec sends only QoS 0
        // wills, so the example's flags become 0xC6 and the rest is byte for byte.
        let c = Connect {
            client_id: "",
            keepalive_secs: 10,
            clean_session: true,
            will: Some(Will {
                topic: "t",
                payload: b"",
                retain: false,
            }),
            user: Some("u"),
            password: Some(b"p"),
        };
        let mut out = [0u8; 64];
        let n = encode_connect(&mut out, &c).expect("fits");
        let want_var = [0x00, 0x04, b'M', b'Q', b'T', b'T', 0x04, 0xC6, 0x00, 0x0A];
        assert_eq!(&out[2..12], &want_var);
        // Payload order: client id, will topic, will message, user, password (3.1.3).
        let want_payload = [0, 0, 0, 1, b't', 0, 0, 0, 1, b'u', 0, 1, b'p'];
        assert_eq!(&out[12..n], &want_payload);
        assert_eq!(out[0], 0x10);
        assert_eq!(usize::from(out[1]), n - 2);
    }

    #[test]
    fn connect_as_the_uplink_sends_it() {
        let c = Connect {
            client_id: "obs",
            keepalive_secs: 60,
            clean_session: true,
            will: Some(Will {
                topic: "a/status",
                payload: br#"{"status":"offline"}"#,
                retain: true,
            }),
            user: None,
            password: None,
        };
        let mut out = [0u8; 128];
        let n = encode_connect(&mut out, &c).expect("fits");
        let mut want = std::vec![0x10];
        let mut body = std::vec![0, 4, b'M', b'Q', b'T', b'T', 4, 0x26, 0, 60];
        body.extend_from_slice(&[0, 3, b'o', b'b', b's']);
        body.extend_from_slice(&[0, 8]);
        body.extend_from_slice(b"a/status");
        body.extend_from_slice(&[0, 20]);
        body.extend_from_slice(br#"{"status":"offline"}"#);
        want.extend(rl(body.len()));
        want.extend(body);
        assert_eq!(&out[..n], &want[..]);

        // No will, not clean: flags 0.
        let bare = Connect {
            client_id: "x",
            keepalive_secs: 0,
            clean_session: false,
            will: None,
            user: None,
            password: None,
        };
        let n = encode_connect(&mut out, &bare).expect("fits");
        assert_eq!(
            &out[..n],
            &[
                0x10, 13, 0, 4, b'M', b'Q', b'T', b'T', 4, 0, 0, 0, 0, 1, b'x'
            ]
        );
    }

    #[test]
    fn connect_errors() {
        let mut out = [0u8; 512];
        let base = Connect {
            client_id: "id",
            keepalive_secs: 60,
            clean_session: true,
            will: None,
            user: None,
            password: None,
        };
        let pw_only = Connect {
            password: Some(b"pw"),
            ..base
        };
        assert_eq!(
            encode_connect(&mut out, &pw_only),
            Err(EncodeError::PasswordWithoutUser)
        );
        let nul = Connect {
            client_id: "a\0b",
            ..base
        };
        assert_eq!(
            encode_connect(&mut out, &nul),
            Err(EncodeError::InvalidString)
        );
        for topic in ["", "a/+", "a/#"] {
            let bad_will = Connect {
                will: Some(Will {
                    topic,
                    payload: b"",
                    retain: false,
                }),
                ..base
            };
            assert_eq!(
                encode_connect(&mut out, &bad_will),
                Err(EncodeError::InvalidString)
            );
        }
        let big = std::vec![b'a'; 65_536];
        let long_user = Connect {
            user: Some(core::str::from_utf8(&big).expect("ascii")),
            ..base
        };
        assert_eq!(
            encode_connect(&mut out, &long_user),
            Err(EncodeError::TooLong)
        );
        // Every truncation of the buffer fails cleanly.
        let full = encode_connect(&mut out, &base).expect("fits");
        for cap in 0..full {
            assert_eq!(
                encode_connect(&mut out[..cap], &base),
                Err(EncodeError::BufferTooSmall),
                "cap {cap}"
            );
        }
    }

    #[test]
    fn connect_debug_hides_credentials() {
        let c = Connect {
            client_id: "id",
            keepalive_secs: 60,
            clean_session: true,
            will: None,
            user: Some("userVal"),
            password: Some(b"passVal"),
        };
        let s = std::format!("{c:?}");
        assert!(!s.contains("userVal") && !s.contains("passVal"));
    }

    #[test]
    fn publish_matches_the_spec_layout() {
        // Section 3.3: fixed header 0x30 | retain, topic as a UTF-8 string, no packet id at
        // QoS 0, the payload to the end. Topic "a/b" as in Figure 3.11.
        let mut out = [0u8; 32];
        let n = encode_publish(&mut out, "a/b", b"hi", false).expect("fits");
        assert_eq!(&out[..n], &[0x30, 7, 0, 3, b'a', b'/', b'b', b'h', b'i']);
        let n = encode_publish(&mut out, "a/b", b"", true).expect("fits");
        assert_eq!(&out[..n], &[0x31, 5, 0, 3, b'a', b'/', b'b']);
        // A UTF-8 topic as in Figure 1.1 ("A" U+2A6D4): length counts bytes.
        let n = encode_publish(&mut out, "A\u{2A6D4}", b"", false).expect("fits");
        assert_eq!(&out[..n], &[0x30, 7, 0, 5, 0x41, 0xF0, 0xAA, 0x9B, 0x94]);
    }

    #[test]
    fn publish_two_byte_length_and_errors() {
        let payload = [0x55u8; 1024];
        let mut out = [0u8; 1280];
        let topic = "meshcore/XXX/0123/packets";
        let n = encode_publish(&mut out, topic, &payload, false).expect("fits");
        let body = 2 + topic.len() + payload.len();
        assert_eq!(&out[1..3], &rl(body)[..]);
        assert_eq!(n, 3 + body);
        assert_eq!(&out[n - 1024..n], &payload[..]);
        for cap in 0..n {
            assert_eq!(
                encode_publish(&mut out[..cap], topic, &payload, false),
                Err(EncodeError::BufferTooSmall)
            );
        }
        for t in ["", "a/+/b", "#", "a\0"] {
            assert_eq!(
                encode_publish(&mut out, t, b"", false),
                Err(EncodeError::InvalidString)
            );
        }
    }

    #[test]
    fn fixed_control_packets() {
        // Sections 3.12, 3.14: two-byte packets with no body.
        assert_eq!(PINGREQ, [0xC0, 0x00]);
        assert_eq!(DISCONNECT, [0xE0, 0x00]);
    }

    fn decode_all(bytes: &[u8]) -> Result<Vec<Packet>, DecodeError> {
        let mut d = Decoder::new();
        let mut out = Vec::new();
        let mut rest = bytes;
        while !rest.is_empty() {
            let (n, r) = d.feed(rest);
            assert!(n >= 1 && n <= rest.len());
            rest = &rest[n..];
            if let Some(p) = r? {
                out.push(p);
            }
        }
        Ok(out)
    }

    #[test]
    fn decodes_connack_and_pingresp() {
        // Section 3.2: 0x20 0x02, flags, return code.
        assert_eq!(
            decode_all(&[0x20, 0x02, 0x00, 0x00]),
            Ok(std::vec![Packet::ConnAck {
                session_present: false,
                code: 0
            }])
        );
        assert_eq!(
            decode_all(&[0x20, 0x02, 0x01, 0x00]),
            Ok(std::vec![Packet::ConnAck {
                session_present: true,
                code: 0
            }])
        );
        for code in 1..=5 {
            assert_eq!(
                decode_all(&[0x20, 0x02, 0x00, code]),
                Ok(std::vec![Packet::ConnAck {
                    session_present: false,
                    code
                }])
            );
        }
        // Section 3.13.
        assert_eq!(decode_all(&[0xD0, 0x00]), Ok(std::vec![Packet::PingResp]));
        // Back to back, one byte at a time.
        let stream = [0x20, 2, 0, 0, 0xD0, 0, 0xD0, 0];
        let mut d = Decoder::new();
        let got: Vec<Packet> = stream.iter().filter_map(|&b| d.push(b).unwrap()).collect();
        assert_eq!(got.len(), 3);
    }

    #[test]
    fn skips_packets_the_client_has_no_use_for() {
        // A retained PUBLISH (QoS 1, so with a packet id), then a PINGRESP.
        let mut b = std::vec![0x33, 9, 0, 3, b'a', b'/', b'b', 0, 1, b'h', b'i'];
        b.extend_from_slice(&[0xD0, 0]);
        assert_eq!(
            decode_all(&b),
            Ok(std::vec![Packet::Skipped { kind: 3 }, Packet::PingResp])
        );
        // PUBACK, PUBREC, PUBREL (flags 2), PUBCOMP, SUBACK, UNSUBACK.
        for first in [0x40u8, 0x50, 0x62, 0x70, 0x90, 0xB0] {
            assert_eq!(
                decode_all(&[first, 2, 0, 1]),
                Ok(std::vec![Packet::Skipped { kind: first >> 4 }])
            );
        }
        // The largest skippable body.
        let mut big = std::vec![0x30];
        big.extend(rl(SKIP_MAX as usize));
        big.extend(std::vec![0u8; SKIP_MAX as usize]);
        assert_eq!(decode_all(&big), Ok(std::vec![Packet::Skipped { kind: 3 }]));
    }

    #[test]
    fn rejects_malformed_broker_bytes() {
        let bad: &[&[u8]] = &[
            // Reserved types 0 and 15.
            &[0x00, 0x00],
            &[0xF0, 0x00],
            // Client-only types.
            &[0x10, 0x00],
            &[0x82, 0x00],
            &[0xA2, 0x00],
            &[0xC0, 0x00],
            &[0xE0, 0x00],
            // Wrong flags.
            &[0x21, 0x02, 0, 0],
            &[0xD1, 0x00],
            &[0x60, 0x02, 0, 1],
            &[0x36, 0x00],
            // Wrong sizes.
            &[0x20, 0x03, 0, 0, 0],
            &[0x20, 0x01, 0],
            &[0xD0, 0x01, 0],
            // CONNACK reserved flag bits, and a session with a refusal.
            &[0x20, 0x02, 0x02, 0x00],
            &[0x20, 0x02, 0x01, 0x05],
            // Five length bytes.
            &[0x30, 0xFF, 0xFF, 0xFF, 0xFF, 0x7F],
        ];
        for b in bad {
            assert_eq!(decode_all(b), Err(DecodeError::Malformed), "{b:02X?}");
        }
        // Over the cap: refused at the length field, before any body byte.
        let mut d = Decoder::new();
        let mut hdr = std::vec![0x30];
        hdr.extend(rl(SKIP_MAX as usize + 1));
        let (n, r) = d.feed(&hdr);
        assert_eq!((n, r), (hdr.len(), Err(DecodeError::TooLarge)));
        assert_eq!(
            decode_all(&[0x30, 0xFF, 0xFF, 0xFF, 0x7F]),
            Err(DecodeError::TooLarge)
        );
        // A failed decoder stays failed.
        assert_eq!(d.push(0xD0), Err(DecodeError::TooLarge));
        assert_eq!(d.feed(&[0xD0, 0]).1, Err(DecodeError::TooLarge));
    }

    #[test]
    fn partial_input_waits() {
        let mut d = Decoder::default();
        assert_eq!(d.feed(&[0x20]), (1, Ok(None)));
        assert_eq!(d.feed(&[0x02, 0x00]), (2, Ok(None)));
        assert_eq!(
            d.feed(&[0x00, 0xD0]),
            (
                1,
                Ok(Some(Packet::ConnAck {
                    session_present: false,
                    code: 0
                }))
            )
        );
        assert_eq!(d.feed(&[]), (0, Ok(None)));
    }

    /// A small seeded generator so the hostile-input runs repeat exactly.
    struct XorShift(u64);

    impl XorShift {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    #[test]
    fn random_broker_bytes_never_panic_and_stay_bounded() {
        let mut rng = XorShift(0x9E37_79B9_7F4A_7C15);
        let mut buf = [0u8; 300];
        for _ in 0..20_000 {
            let len = (rng.next() % buf.len() as u64) as usize;
            for b in &mut buf[..len] {
                // Bias towards valid headers so the decoder gets past the first byte.
                let r = rng.next();
                *b = match r % 4 {
                    0 => [0x20, 0xD0, 0x30, 0x40, 0x62][(r >> 8) as usize % 5],
                    1 => (r >> 8) as u8 & 0x7F,
                    _ => (r >> 8) as u8,
                };
            }
            let mut d = Decoder::new();
            let mut rest = &buf[..len];
            let mut packets = 0;
            while !rest.is_empty() {
                let (n, r) = d.feed(rest);
                assert!(n >= 1 && n <= rest.len());
                rest = &rest[n..];
                match r {
                    Ok(Some(_)) => packets += 1,
                    Ok(None) => assert!(rest.is_empty()),
                    Err(_) => break,
                }
            }
            // Every packet takes at least two bytes.
            assert!(packets <= len / 2);
        }
    }

    #[test]
    fn every_two_byte_prefix_is_handled() {
        for a in 0..=255u8 {
            for b in 0..=255u8 {
                let mut d = Decoder::new();
                let _ = d.push(a);
                let _ = d.push(b);
                let _ = d.feed(&[0; 8]);
            }
        }
    }
}
