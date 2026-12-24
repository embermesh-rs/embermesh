//! The backup payload: one UTF-8 JSON Lines stream, produced in pieces by
//! [`SdStore::export_fill`](crate::SdStore::export_fill).
//!
//! Lines, in this order (each a JSON object with a `"type"` field):
//!
//! - `meta`: `format` (1), `node`, `public_key` (hex), `firmware`, `created`
//! - `identity` (only when asked for): `private_key` (hex, 64 bytes)
//! - `contact`: every field of the 152-byte contact record (`public_key`, `name`, `kind`,
//!   `flags`, `sync_since`, `out_path_len`, `last_advert`, `out_path` (hex, 64 bytes),
//!   `lastmod`, `lat`, `lon` (millionths of a degree))
//! - `channel`: `idx`, `name`, `secret` (hex, 32 bytes)
//! - `message`: `uid` (a decimal string), `time`, `conv` (`dm:<12 hex>` or `channel:<idx>`), `direction`
//!   (`in`/`out`), `sender`, `text`, `delivery`, `route` (`"direct"`, `"unknown"` or a hop
//!   count), `snr` (dB), `flood`, `app` (outgoing: typed in the phone app)
//! - `delivery`: `uid`, `time`, `delivery` (a later state of message `uid`)
//! - `read`: `uid`, `time`, `conv` (the conversation was read up to `uid`)
//! - `damaged`: committed data that could not be read (it is missing or fails to authenticate);
//!   the export goes on after it. `what` is `"contacts"`, `"channels"` or `"messages"`; `from`
//!   and `to` (exclusive) count 472-byte chunks of that snapshot, or journal slots of `segment`
//!   (the journal segment number) for messages. Contacts or channels that lie partly in a
//!   damaged chunk are left out. A line `{"type":"damaged","what":"contacts","from":3,"to":4}`
//!   says that chunk 3 of the contacts snapshot was skipped.
//!
//! Byte strings that are not valid UTF-8 are written with U+FFFD in place of the bad bytes.
//!
//! The line buffer and the snapshot carry are reserved once, when the export begins
//! ([`line_capacity`], [`CARRY_CAP`]), and never grow: a growing buffer would leave copies of
//! message texts and channel secrets behind in freed memory. Both are wiped when the export is
//! dropped.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use zeroize::Zeroizing;

use crate::record::{Conv, LogRecord, RecordKind, SENDER_MAX, TEXT_MAX};

/// Bytes of one contact record in the contacts snapshot.
pub const CONTACT_RECORD_LEN: usize = 152;
/// Bytes of one entry in the channels snapshot: index u8 + the 68-byte channel record.
pub const CHANNEL_ENTRY_LEN: usize = 69;

/// Most bytes one escaped input byte takes in a JSON string (`\u00XX`).
const ESC: usize = 6;
/// Upper bound of one `message` line (the longest line kind): the escaped sender and text plus
/// the fixed fields (type, uid, time, conv, direction, delivery, route, snr, flood, app: under 256).
const MESSAGE_LINE_MAX: usize = ESC * (TEXT_MAX + SENDER_MAX) + 256;
/// Upper bound of one `damaged` line.
const DAMAGED_LINE_MAX: usize = 128;
/// Bytes the snapshot carry holds at most: a partial record plus one chunk.
pub(crate) const CARRY_CAP: usize = CONTACT_RECORD_LEN + crate::crypto::PAYLOAD;

/// The line buffer an export reserves: one batch of journal records (each a `message` line or
/// part of a `damaged` line), and room for the `meta` line of `meta`.
pub(crate) fn line_capacity(meta: &ExportMeta) -> usize {
    let batch = usize::from(crate::store::EXPORT_BATCH) * MESSAGE_LINE_MAX + DAMAGED_LINE_MAX;
    let meta_line = ESC * (meta.node_name.len() + meta.firmware.len()) + 256;
    batch.max(meta_line)
}

/// What the backup says about the node itself.
pub struct ExportMeta {
    /// The node name.
    pub node_name: String,
    /// The node public key.
    pub public_key: [u8; 32],
    /// The firmware version text.
    pub firmware: String,
    /// When the backup was made (Unix time).
    pub created: u32,
    /// The 64-byte private key, only when the user chose to include it.
    pub identity: Option<Zeroizing<[u8; 64]>>,
}

impl fmt::Debug for ExportMeta {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExportMeta")
            .field("node_name", &self.node_name)
            .field("firmware", &self.firmware)
            .field("created", &self.created)
            .field("identity", &self.identity.as_ref().map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

/// Where the export stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    Meta,
    Identity,
    Contacts { chunk: u32 },
    Channels { chunk: u32 },
    Messages { seg: usize, slot: u16 },
    Done,
}

/// A segment as captured when the export began: read slots `0..end`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SegPlan {
    pub seg_no: u32,
    pub file_id: u32,
    pub end: u16,
}

/// An export in progress. Made by [`SdStore::export_begin`](crate::SdStore::export_begin); it
/// covers the records and snapshots committed at that moment.
pub struct Export {
    pub(crate) meta: ExportMeta,
    pub(crate) phase: Phase,
    pub(crate) contacts: Option<crate::manifest::SnapEntry>,
    pub(crate) channels: Option<crate::manifest::SnapEntry>,
    pub(crate) segs: Vec<SegPlan>,
    /// Bytes of the line being handed out, and how far.
    pub(crate) line: Zeroizing<Vec<u8>>,
    pub(crate) line_at: usize,
    /// Snapshot bytes not yet formed into a whole record.
    pub(crate) carry: Zeroizing<Vec<u8>>,
    /// Snapshot bytes still expected (excluding the carry).
    pub(crate) snap_left: u32,
    /// Snapshot bytes to drop before the next whole record (after a damaged chunk).
    pub(crate) skip: u32,
    /// `damaged` lines written so far.
    pub(crate) damaged: u32,
}

impl fmt::Debug for Export {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Export")
            .field("phase", &self.phase)
            .field("segments", &self.segs.len())
            .finish_non_exhaustive()
    }
}

impl Export {
    /// `true` once every line was handed out.
    pub fn is_done(&self) -> bool {
        self.phase == Phase::Done && self.line_at >= self.line.len()
    }

    /// How many `damaged` lines the export has written so far (committed data it had to skip).
    pub fn damaged(&self) -> u32 {
        self.damaged
    }
}

/// A JSON object writer.
pub(crate) struct Obj<'a> {
    out: &'a mut Vec<u8>,
    first: bool,
}

const HEX: &[u8; 16] = b"0123456789abcdef";

impl<'a> Obj<'a> {
    pub(crate) fn new(out: &'a mut Vec<u8>, kind: &str) -> Self {
        out.push(b'{');
        let mut o = Self { out, first: true };
        o.str("type", kind.as_bytes());
        o
    }

    fn key(&mut self, k: &str) {
        if !self.first {
            self.out.push(b',');
        }
        self.first = false;
        self.out.push(b'"');
        self.out.extend_from_slice(k.as_bytes());
        self.out.extend_from_slice(b"\":");
    }

    /// A string field from bytes (invalid UTF-8 becomes U+FFFD).
    pub(crate) fn str(&mut self, k: &str, v: &[u8]) -> &mut Self {
        self.key(k);
        self.out.push(b'"');
        for chunk in v.utf8_chunks() {
            for ch in chunk.valid().chars() {
                match ch {
                    '"' => self.out.extend_from_slice(b"\\\""),
                    '\\' => self.out.extend_from_slice(b"\\\\"),
                    '\n' => self.out.extend_from_slice(b"\\n"),
                    '\r' => self.out.extend_from_slice(b"\\r"),
                    '\t' => self.out.extend_from_slice(b"\\t"),
                    c if (c as u32) < 0x20 => {
                        let c = c as u8;
                        self.out.extend_from_slice(b"\\u00");
                        self.out.push(HEX[usize::from(c >> 4)]);
                        self.out.push(HEX[usize::from(c & 15)]);
                    }
                    c => {
                        let mut b = [0u8; 4];
                        self.out.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
                    }
                }
            }
            if !chunk.invalid().is_empty() {
                self.out.extend_from_slice("\u{FFFD}".as_bytes());
            }
        }
        self.out.push(b'"');
        self
    }

    /// A string field from a NUL-padded name.
    pub(crate) fn name(&mut self, k: &str, v: &[u8]) -> &mut Self {
        let end = v.iter().position(|&b| b == 0).unwrap_or(v.len());
        self.str(k, &v[..end])
    }

    /// A hex string field.
    pub(crate) fn hex(&mut self, k: &str, v: &[u8]) -> &mut Self {
        self.key(k);
        self.out.push(b'"');
        for &b in v {
            self.out.push(HEX[usize::from(b >> 4)]);
            self.out.push(HEX[usize::from(b & 15)]);
        }
        self.out.push(b'"');
        self
    }

    /// An integer field.
    pub(crate) fn int(&mut self, k: &str, v: i64) -> &mut Self {
        self.key(k);
        let mut b = [0u8; 24];
        self.out.extend_from_slice(fmt_int(v, &mut b));
        self
    }

    /// A u64 as a decimal string (JavaScript numbers lose precision above 2^53).
    pub(crate) fn uid(&mut self, k: &str, v: u64) -> &mut Self {
        self.key(k);
        self.out.push(b'"');
        let mut b = [0u8; 24];
        self.out.extend_from_slice(fmt_u64(v, &mut b));
        self.out.push(b'"');
        self
    }

    /// A boolean field.
    pub(crate) fn bool(&mut self, k: &str, v: bool) -> &mut Self {
        self.key(k);
        self.out
            .extend_from_slice(if v { b"true" } else { b"false" });
        self
    }

    /// A field written as is (already valid JSON).
    fn raw(&mut self, k: &str, v: &[u8]) -> &mut Self {
        self.key(k);
        self.out.extend_from_slice(v);
        self
    }

    pub(crate) fn end(&mut self) {
        self.out.extend_from_slice(b"}\n");
    }
}

fn fmt_u64(mut n: u64, buf: &mut [u8; 24]) -> &[u8] {
    let mut at = buf.len();
    loop {
        at -= 1;
        buf[at] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    &buf[at..]
}

fn fmt_int(v: i64, buf: &mut [u8; 24]) -> &[u8] {
    let mut at = buf.len() - fmt_u64(v.unsigned_abs(), buf).len();
    if v < 0 {
        at -= 1;
        buf[at] = b'-';
    }
    &buf[at..]
}

/// `snr_x4` as a decimal number of dB (quarter steps: `.0`, `.25`, `.5`, `.75`).
fn fmt_snr(x4: i8, out: &mut Vec<u8>) {
    let v = i16::from(x4);
    if v < 0 {
        out.push(b'-');
    }
    let a = v.unsigned_abs();
    let mut b = [0u8; 24];
    out.extend_from_slice(fmt_int(i64::from(a / 4), &mut b));
    out.extend_from_slice(match a % 4 {
        0 => b".0".as_slice(),
        1 => b".25",
        2 => b".5",
        _ => b".75",
    });
}

pub(crate) fn meta_line(m: &ExportMeta, out: &mut Vec<u8>) {
    Obj::new(out, "meta")
        .int("format", 1)
        .str("node", m.node_name.as_bytes())
        .hex("public_key", &m.public_key)
        .str("firmware", m.firmware.as_bytes())
        .int("created", i64::from(m.created))
        .end();
}

/// A `damaged` line: `what` items `from..to` (chunks, or slots of `segment`) were skipped.
pub(crate) fn damaged_line(
    what: &str,
    segment: Option<u32>,
    from: u32,
    to: u32,
    out: &mut Vec<u8>,
) {
    let mut o = Obj::new(out, "damaged");
    o.str("what", what.as_bytes());
    if let Some(s) = segment {
        o.int("segment", i64::from(s));
    }
    o.int("from", i64::from(from))
        .int("to", i64::from(to))
        .end();
}

pub(crate) fn identity_line(key: &[u8; 64], out: &mut Vec<u8>) {
    Obj::new(out, "identity").hex("private_key", key).end();
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// One contact record: pub key 32, name 32, type, flags, unused, sync_since u32,
/// out_path_len, last_advert u32, out_path 64, lastmod u32, lat i32, lon i32.
pub(crate) fn contact_line(c: &[u8; CONTACT_RECORD_LEN], out: &mut Vec<u8>) {
    Obj::new(out, "contact")
        .hex("public_key", &c[..32])
        .name("name", &c[32..64])
        .int("kind", i64::from(c[64]))
        .int("flags", i64::from(c[65]))
        .int("sync_since", i64::from(u32_at(c, 67)))
        .int("out_path_len", i64::from(c[71]))
        .int("last_advert", i64::from(u32_at(c, 72)))
        .hex("out_path", &c[76..140])
        .int("lastmod", i64::from(u32_at(c, 140)))
        .int("lat", i64::from(u32_at(c, 144) as i32))
        .int("lon", i64::from(u32_at(c, 148) as i32))
        .end();
}

/// One channel entry: idx, 4 unused bytes, name 32, secret 32.
pub(crate) fn channel_line(c: &[u8; CHANNEL_ENTRY_LEN], out: &mut Vec<u8>) {
    Obj::new(out, "channel")
        .int("idx", i64::from(c[0]))
        .name("name", &c[5..37])
        .hex("secret", &c[37..69])
        .end();
}

fn conv_value(c: Conv, out: &mut Vec<u8>) {
    out.push(b'"');
    match c {
        Conv::Dm(p) => {
            out.extend_from_slice(b"dm:");
            for b in p {
                out.push(HEX[usize::from(b >> 4)]);
                out.push(HEX[usize::from(b & 15)]);
            }
        }
        Conv::Channel(i) => {
            out.extend_from_slice(b"channel:");
            let mut b = [0u8; 24];
            out.extend_from_slice(fmt_int(i64::from(i), &mut b));
        }
    }
    out.push(b'"');
}

pub(crate) fn record_line(r: &LogRecord, out: &mut Vec<u8>) {
    let mut conv = Vec::with_capacity(24);
    conv_value(r.conv, &mut conv);
    match r.kind {
        RecordKind::Msg => {
            let mut snr = Vec::with_capacity(8);
            fmt_snr(r.snr_x4, &mut snr);
            let mut route = Vec::with_capacity(10);
            match r.route {
                0xFE => route.extend_from_slice(b"\"direct\""),
                0xFF => route.extend_from_slice(b"\"unknown\""),
                h => {
                    let mut b = [0u8; 24];
                    route.extend_from_slice(fmt_int(i64::from(h), &mut b));
                }
            }
            Obj::new(out, "message")
                .uid("uid", r.uid)
                .int("time", i64::from(r.time))
                .raw("conv", &conv)
                .str("direction", if r.outgoing { b"out" } else { b"in" })
                .str("sender", r.sender())
                .str("text", r.text())
                .str("delivery", r.delivery.as_str().as_bytes())
                .raw("route", &route)
                .raw("snr", &snr)
                .bool("flood", r.sent_as_flood)
                .bool("app", r.via_app)
                .end();
        }
        RecordKind::Delivery => {
            Obj::new(out, "delivery")
                .uid("uid", r.uid)
                .int("time", i64::from(r.time))
                .str("delivery", r.delivery.as_str().as_bytes())
                .end();
        }
        RecordKind::MarkRead => {
            Obj::new(out, "read")
                .uid("uid", r.uid)
                .int("time", i64::from(r.time))
                .raw("conv", &conv)
                .end();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::Delivery;

    #[test]
    fn numbers_and_snr() {
        let mut b = [0u8; 24];
        assert_eq!(fmt_int(0, &mut b), b"0");
        assert_eq!(fmt_int(-12, &mut b), b"-12");
        assert_eq!(fmt_int(i64::MIN, &mut b), b"-9223372036854775808");
        for (x, s) in [
            (0i8, "0.0"),
            (-1, "-0.25"),
            (-128, "-32.0"),
            (127, "31.75"),
            (2, "0.5"),
        ] {
            let mut v = Vec::new();
            fmt_snr(x, &mut v);
            assert_eq!(v, s.as_bytes());
        }
    }

    #[test]
    fn strings_are_escaped() {
        let mut out = Vec::new();
        Obj::new(&mut out, "x")
            .str("s", b"a\"b\\c\n\x01\xFFz\xE2\x82\xAC")
            .end();
        assert_eq!(
            core::str::from_utf8(&out).unwrap(),
            "{\"type\":\"x\",\"s\":\"a\\\"b\\\\c\\n\\u0001\u{FFFD}z\u{20AC}\"}\n"
        );
    }

    #[test]
    fn worst_case_lines_fit_the_reserved_buffer() {
        // Every text and sender byte a control character: the longest escape.
        let mut r = LogRecord::new(RecordKind::Msg, Conv::Channel(255), u64::MAX, u32::MAX);
        r.set_sender(&[1u8; SENDER_MAX]).unwrap();
        r.set_text(&[1u8; TEXT_MAX]).unwrap();
        r.snr_x4 = i8::MIN;
        let meta = ExportMeta {
            node_name: "n".into(),
            public_key: [0; 32],
            firmware: "f".into(),
            created: 0,
            identity: None,
        };
        let mut out = Vec::with_capacity(line_capacity(&meta));
        let cap = out.capacity();
        for _ in 0..crate::store::EXPORT_BATCH {
            record_line(&r, &mut out);
        }
        damaged_line("messages", Some(u32::MAX), u32::MAX, u32::MAX, &mut out);
        assert_eq!(out.capacity(), cap, "no reallocation");
        let one = out.len() / usize::from(crate::store::EXPORT_BATCH);
        assert!(one <= MESSAGE_LINE_MAX, "{one}");
        // A long node name still fits the meta line.
        let meta = ExportMeta {
            node_name: "\u{1}".repeat(300),
            ..meta
        };
        let mut out = Vec::with_capacity(line_capacity(&meta));
        let cap = out.capacity();
        meta_line(&meta, &mut out);
        assert_eq!(out.capacity(), cap);
    }

    #[test]
    fn damaged_line_format() {
        let mut out = Vec::new();
        damaged_line("contacts", None, 3, 4, &mut out);
        assert_eq!(
            out,
            b"{\"type\":\"damaged\",\"what\":\"contacts\",\"from\":3,\"to\":4}\n"
        );
        out.clear();
        damaged_line("messages", Some(7), 0, 8, &mut out);
        assert_eq!(
            core::str::from_utf8(&out).unwrap(),
            "{\"type\":\"damaged\",\"what\":\"messages\",\"segment\":7,\"from\":0,\"to\":8}\n"
        );
    }

    #[test]
    fn message_line() {
        let mut r = LogRecord::new(
            RecordKind::Msg,
            Conv::Dm([0xAB, 1, 2, 3, 4, 5]),
            u64::MAX,
            7,
        );
        r.route = 0xFE;
        r.delivery = Delivery::Sent;
        let mut out = Vec::new();
        record_line(&r, &mut out);
        let s = core::str::from_utf8(&out).unwrap();
        assert!(s.contains("\"conv\":\"dm:ab0102030405\""));
        assert!(s.contains("\"route\":\"direct\""));
        assert!(s.contains("\"uid\":\"18446744073709551615\""), "{s}");
    }

    #[test]
    fn a_message_sent_from_the_phone_app_shows_in_the_export() {
        let mut r = LogRecord::new(RecordKind::Msg, Conv::Dm([1; 6]), 5, 7);
        r.outgoing = true;
        r.set_text(b"hi").unwrap();
        let mut out = Vec::new();
        record_line(&r, &mut out);
        let s = core::str::from_utf8(&out).unwrap();
        assert!(
            s.contains("\"direction\":\"out\"") && s.contains("\"app\":false"),
            "{s}"
        );
        r.via_app = true;
        let mut out = Vec::new();
        record_line(&r, &mut out);
        let s = core::str::from_utf8(&out).unwrap();
        assert!(
            s.contains("\"direction\":\"out\"") && s.contains("\"app\":true"),
            "{s}"
        );
    }

    #[test]
    fn a_backup_does_not_show_the_card_app_mark() {
        let mut r = LogRecord::new(RecordKind::Msg, Conv::Channel(1), 5, 7);
        r.outgoing = true;
        r.set_text(b"hi").unwrap();
        let (mut plain, mut marked) = (Vec::new(), Vec::new());
        record_line(&r, &mut plain);
        r.mark_by_card_app().unwrap();
        record_line(&r, &mut marked);
        assert_eq!(plain, marked);
    }
}
