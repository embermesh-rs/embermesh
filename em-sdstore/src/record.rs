//! Journal records: a fixed 472-byte plaintext, one per sealed slot.
//!
//! ```text
//! 0  kind u8 (1 Msg, 2 Delivery, 3 MarkRead)   1  flags u8 (bit0 outgoing, bit1 sent as flood, bit2 typed in the phone app)
//! 2  conv_kind u8 (0 Dm, 1 Channel)            3  conv_id[6] (Dm: key prefix; Channel: idx in [0])
//! 9  uid u64 LE                                17 time u32 LE
//! 21 route u8 (0xFE direct, 0xFF unknown, else hops)
//! 22 snr_x4 i8                                 23 delivery u8 (0 none .. 4 failed)
//! 24 sender_len u8   25 sender[32]   57 text_len u8   58 text[160]   218.. zero
//! ```
//!
//! The bytes of `sender` after `sender_len` are zero, with one exception: in an outgoing message
//! that an app on the card proposed, the last one (offset 56) is 1. This is not a flag bit because
//! a reader that does not know a flag refuses the whole record, while every reader skips these
//! bytes.

use core::fmt;

use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::crypto::PAYLOAD;

/// Bytes of a record's plaintext (one sealed slot).
pub const RECORD_LEN: usize = PAYLOAD;
/// Largest sender name, in bytes.
pub const SENDER_MAX: usize = 32;
/// Largest message text, in bytes.
pub const TEXT_MAX: usize = 160;

const OFF_UID: usize = 9;
const OFF_TIME: usize = 17;
const OFF_ROUTE: usize = 21;
const OFF_SNR: usize = 22;
const OFF_DELIVERY: usize = 23;
const OFF_SENDER_LEN: usize = 24;
const OFF_SENDER: usize = 25;
const OFF_TEXT_LEN: usize = 57;
const OFF_TEXT: usize = 58;
const END: usize = OFF_TEXT + TEXT_MAX;
/// The last byte of `sender` in an outgoing message that an app on the card proposed.
const BY_CARD_APP: u8 = 1;

/// What a record says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordKind {
    /// A message (received or sent).
    Msg,
    /// A delivery state change of the message `uid`.
    Delivery,
    /// The conversation was read up to the message `uid`.
    MarkRead,
}

/// The conversation a record belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conv {
    /// A direct conversation, by the first 6 bytes of the contact's public key.
    Dm([u8; 6]),
    /// A channel, by its index.
    Channel(u8),
}

/// The delivery state of a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Delivery {
    /// Not applicable (received messages).
    #[default]
    None,
    /// Being sent.
    Sending,
    /// Sent, not acknowledged.
    Sent,
    /// Acknowledged.
    Acked,
    /// Failed.
    Failed,
}

impl Delivery {
    fn to_u8(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Sending => 1,
            Self::Sent => 2,
            Self::Acked => 3,
            Self::Failed => 4,
        }
    }

    fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::None,
            1 => Self::Sending,
            2 => Self::Sent,
            3 => Self::Acked,
            4 => Self::Failed,
            _ => return None,
        })
    }

    /// The name used in backups.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Sending => "sending",
            Self::Sent => "sent",
            Self::Acked => "acked",
            Self::Failed => "failed",
        }
    }
}

/// The error of [`LogRecord::set_sender`] and [`LogRecord::set_text`]: the value is too long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TooLong;

impl fmt::Display for TooLong {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("value too long for a journal record")
    }
}

impl core::error::Error for TooLong {}

/// One journal record. Its `Debug` output leaves out the sender and the text, and it is wiped
/// when dropped.
#[derive(Clone, PartialEq, Eq)]
pub struct LogRecord {
    /// What the record says.
    pub kind: RecordKind,
    /// Sent by this node.
    pub outgoing: bool,
    /// Sent as a flood.
    pub sent_as_flood: bool,
    /// Outgoing: typed in the phone app, not on the device.
    pub via_app: bool,
    /// The conversation.
    pub conv: Conv,
    /// `boot_nonce << 32 | message id`; for `Delivery` and `MarkRead`, the target message.
    pub uid: u64,
    /// Unix time.
    pub time: u32,
    /// `0xFE` direct, `0xFF` unknown, else the hop count.
    pub route: u8,
    /// SNR in quarter dB.
    pub snr_x4: i8,
    /// The delivery state.
    pub delivery: Delivery,
    sender_len: u8,
    sender: [u8; SENDER_MAX],
    text_len: u8,
    text: [u8; TEXT_MAX],
}

impl LogRecord {
    /// A record with an empty sender and text, route unknown, SNR 0 and no delivery state.
    pub fn new(kind: RecordKind, conv: Conv, uid: u64, time: u32) -> Self {
        Self {
            kind,
            outgoing: false,
            sent_as_flood: false,
            via_app: false,
            conv,
            uid,
            time,
            route: 0xFF,
            snr_x4: 0,
            delivery: Delivery::None,
            sender_len: 0,
            sender: [0; SENDER_MAX],
            text_len: 0,
            text: [0; TEXT_MAX],
        }
    }

    /// The sender name bytes.
    pub fn sender(&self) -> &[u8] {
        &self.sender[..usize::from(self.sender_len)]
    }

    /// The text bytes.
    pub fn text(&self) -> &[u8] {
        &self.text[..usize::from(self.text_len)]
    }

    /// Sets the sender name (at most [`SENDER_MAX`] bytes).
    pub fn set_sender(&mut self, s: &[u8]) -> Result<(), TooLong> {
        if s.len() > SENDER_MAX {
            return Err(TooLong);
        }
        self.sender = [0; SENDER_MAX];
        self.sender[..s.len()].copy_from_slice(s);
        self.sender_len = s.len() as u8;
        Ok(())
    }

    /// Whether an app on the card proposed this message ([`mark_by_card_app`](Self::mark_by_card_app)).
    pub fn by_card_app(&self) -> bool {
        self.kind == RecordKind::Msg
            && self.outgoing
            && usize::from(self.sender_len) < SENDER_MAX
            && self.sender[SENDER_MAX - 1] == BY_CARD_APP
    }

    /// Marks an outgoing message as proposed by an app on the card. Firmware that does not know
    /// the mark reads the record as if it were not there, and backups do not show it.
    /// [`set_sender`](Self::set_sender) removes the mark.
    ///
    /// # Errors
    ///
    /// [`TooLong`] when the sender name leaves no room for the mark (an own message has none).
    pub fn mark_by_card_app(&mut self) -> Result<(), TooLong> {
        if usize::from(self.sender_len) >= SENDER_MAX {
            return Err(TooLong);
        }
        self.sender[SENDER_MAX - 1] = BY_CARD_APP;
        Ok(())
    }

    /// Sets the text (at most [`TEXT_MAX`] bytes).
    pub fn set_text(&mut self, t: &[u8]) -> Result<(), TooLong> {
        if t.len() > TEXT_MAX {
            return Err(TooLong);
        }
        self.text = [0; TEXT_MAX];
        self.text[..t.len()].copy_from_slice(t);
        self.text_len = t.len() as u8;
        Ok(())
    }

    /// The fixed 472-byte plaintext (wiped on drop).
    pub fn to_bytes(&self) -> Zeroizing<[u8; RECORD_LEN]> {
        let mut b = Zeroizing::new([0u8; RECORD_LEN]);
        b[0] = match self.kind {
            RecordKind::Msg => 1,
            RecordKind::Delivery => 2,
            RecordKind::MarkRead => 3,
        };
        b[1] = u8::from(self.outgoing)
            | (u8::from(self.sent_as_flood) << 1)
            | (u8::from(self.via_app) << 2);
        match self.conv {
            Conv::Dm(p) => {
                b[2] = 0;
                b[3..9].copy_from_slice(&p);
            }
            Conv::Channel(i) => {
                b[2] = 1;
                b[3] = i;
            }
        }
        b[OFF_UID..OFF_TIME].copy_from_slice(&self.uid.to_le_bytes());
        b[OFF_TIME..OFF_TIME + 4].copy_from_slice(&self.time.to_le_bytes());
        b[OFF_ROUTE] = self.route;
        b[OFF_SNR] = self.snr_x4 as u8;
        b[OFF_DELIVERY] = self.delivery.to_u8();
        b[OFF_SENDER_LEN] = self.sender_len;
        b[OFF_SENDER..OFF_TEXT_LEN].copy_from_slice(&self.sender);
        b[OFF_TEXT_LEN] = self.text_len;
        b[OFF_TEXT..END].copy_from_slice(&self.text);
        b
    }

    /// Parses the 472-byte plaintext. `None` for an unknown kind, conversation kind, delivery
    /// state, flag bit, an over-long length, or non-zero padding.
    pub fn from_bytes(b: &[u8; RECORD_LEN]) -> Option<Self> {
        let kind = match b[0] {
            1 => RecordKind::Msg,
            2 => RecordKind::Delivery,
            3 => RecordKind::MarkRead,
            _ => return None,
        };
        if b[1] & !0b111 != 0 {
            return None;
        }
        let conv = match b[2] {
            0 => {
                let mut p = [0u8; 6];
                p.copy_from_slice(&b[3..9]);
                Conv::Dm(p)
            }
            1 if b[4..9].iter().all(|&x| x == 0) => Conv::Channel(b[3]),
            _ => return None,
        };
        let sender_len = b[OFF_SENDER_LEN];
        let text_len = b[OFF_TEXT_LEN];
        if usize::from(sender_len) > SENDER_MAX
            || usize::from(text_len) > TEXT_MAX
            || b[END..].iter().any(|&x| x != 0)
        {
            return None;
        }
        let mut uid = [0u8; 8];
        uid.copy_from_slice(&b[OFF_UID..OFF_TIME]);
        let mut time = [0u8; 4];
        time.copy_from_slice(&b[OFF_TIME..OFF_TIME + 4]);
        let mut sender = [0u8; SENDER_MAX];
        sender.copy_from_slice(&b[OFF_SENDER..OFF_TEXT_LEN]);
        let mut text = [0u8; TEXT_MAX];
        text.copy_from_slice(&b[OFF_TEXT..END]);
        Some(Self {
            kind,
            outgoing: b[1] & 1 != 0,
            sent_as_flood: b[1] & 2 != 0,
            via_app: b[1] & 4 != 0,
            conv,
            uid: u64::from_le_bytes(uid),
            time: u32::from_le_bytes(time),
            route: b[OFF_ROUTE],
            snr_x4: b[OFF_SNR] as i8,
            delivery: Delivery::from_u8(b[OFF_DELIVERY])?,
            sender_len,
            sender,
            text_len,
            text,
        })
    }
}

impl fmt::Debug for LogRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LogRecord")
            .field("kind", &self.kind)
            .field("outgoing", &self.outgoing)
            .field("uid", &self.uid)
            .field("time", &self.time)
            .field("delivery", &self.delivery)
            .field("sender", &"<redacted>")
            .field("text", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl Zeroize for LogRecord {
    fn zeroize(&mut self) {
        self.conv = Conv::Channel(0);
        self.uid.zeroize();
        self.time.zeroize();
        self.route.zeroize();
        self.snr_x4.zeroize();
        self.delivery = Delivery::None;
        self.sender_len.zeroize();
        self.sender.zeroize();
        self.text_len.zeroize();
        self.text.zeroize();
    }
}

impl Drop for LogRecord {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl ZeroizeOnDrop for LogRecord {}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;

    fn sample() -> LogRecord {
        let mut r = LogRecord::new(
            RecordKind::Msg,
            Conv::Dm([1, 2, 3, 4, 5, 6]),
            0x1122_3344_5566_7788,
            0xAABBCCDD,
        );
        r.outgoing = true;
        r.sent_as_flood = true;
        r.route = 3;
        r.snr_x4 = -21;
        r.delivery = Delivery::Acked;
        r.set_sender(b"Alice").unwrap();
        r.set_text(b"secret words").unwrap();
        r
    }

    #[test]
    fn layout_is_fixed() {
        let b = sample().to_bytes();
        assert_eq!(b.len(), 472);
        assert_eq!(b[0], 1);
        assert_eq!(b[1], 3);
        assert_eq!(b[2], 0);
        assert_eq!(&b[3..9], &[1, 2, 3, 4, 5, 6]);
        assert_eq!(&b[9..17], &0x1122_3344_5566_7788u64.to_le_bytes());
        assert_eq!(&b[17..21], &0xAABBCCDDu32.to_le_bytes());
        assert_eq!(b[21], 3);
        assert_eq!(b[22] as i8, -21);
        assert_eq!(b[23], 3);
        assert_eq!(b[24], 5);
        assert_eq!(&b[25..30], b"Alice");
        assert_eq!(b[57], 12);
        assert_eq!(&b[58..70], b"secret words");
        assert!(b[218..].iter().all(|&x| x == 0));
    }

    #[test]
    fn roundtrip_and_channel() {
        let r = sample();
        assert_eq!(LogRecord::from_bytes(&r.to_bytes()).unwrap(), r);
        let c = LogRecord::new(RecordKind::MarkRead, Conv::Channel(7), 9, 10);
        let back = LogRecord::from_bytes(&c.to_bytes()).unwrap();
        assert_eq!(back.conv, Conv::Channel(7));
        assert_eq!(back.kind, RecordKind::MarkRead);
    }

    #[test]
    fn the_phone_app_flag_is_its_own_bit_and_survives_the_round_trip() {
        let mut r = sample();
        assert!(!r.via_app);
        r.via_app = true;
        let b = r.to_bytes();
        assert_eq!(b[1], 0b111, "outgoing, flood and app");
        let back = LogRecord::from_bytes(&b).unwrap();
        assert!(back.via_app && back.outgoing && back.sent_as_flood);
        assert_eq!(back, r);
        // The flag alone, on an incoming record.
        let mut r = LogRecord::new(RecordKind::Msg, Conv::Channel(1), 1, 1);
        r.via_app = true;
        assert_eq!(r.to_bytes()[1], 0b100);
    }

    #[test]
    fn the_card_app_mark_is_one_byte_that_no_other_field_shows() {
        let mut r = sample();
        let plain = r.to_bytes();
        assert!(!r.by_card_app());
        assert!(plain[30..57].iter().all(|&x| x == 0), "no mark, no byte");
        r.mark_by_card_app().unwrap();
        let b = r.to_bytes();
        let changed: alloc::vec::Vec<_> = (0..RECORD_LEN).filter(|&i| b[i] != plain[i]).collect();
        assert_eq!((changed.as_slice(), b[56]), (&[56][..], 1));
        let back = LogRecord::from_bytes(&b).unwrap();
        assert!(back.by_card_app());
        assert_eq!((back.sender(), back.text()), (r.sender(), r.text()));
        // Only an outgoing message can have it.
        r.outgoing = false;
        assert!(!r.by_card_app());
        r.outgoing = true;
        r.kind = RecordKind::Delivery;
        assert!(!r.by_card_app());
    }

    #[test]
    fn a_full_sender_name_is_never_taken_for_the_card_app_mark() {
        let mut r = sample();
        r.set_sender(&[1; SENDER_MAX]).unwrap();
        assert!(!r.by_card_app());
        assert_eq!(r.mark_by_card_app(), Err(TooLong));
        assert_eq!(r.sender(), [1; SENDER_MAX]);
        r.set_sender(&[b'a'; SENDER_MAX - 1]).unwrap();
        r.mark_by_card_app().unwrap();
        assert!(r.by_card_app());
        r.set_sender(b"Al").unwrap();
        assert!(!r.by_card_app(), "set_sender clears it");
    }

    #[test]
    fn invalid_fields_are_rejected() {
        let good = sample().to_bytes();
        for (i, v) in [
            (0, 0),
            (0, 4),
            (1, 8),
            (1, 0x80),
            (2, 2),
            (23, 5),
            (24, 33),
            (57, 161),
            (218, 1),
            (471, 1),
        ] {
            let mut b = *good;
            b[i] = v;
            assert!(LogRecord::from_bytes(&b).is_none(), "offset {i} value {v}");
        }
        let mut ch = *LogRecord::new(RecordKind::Msg, Conv::Channel(1), 0, 0).to_bytes();
        ch[5] = 1;
        assert!(LogRecord::from_bytes(&ch).is_none());
    }

    #[test]
    fn lengths_are_bounded() {
        let mut r = sample();
        assert_eq!(r.set_sender(&[b'a'; 33]), Err(TooLong));
        assert_eq!(r.set_text(&[b'a'; 161]), Err(TooLong));
        r.set_text(&[b'b'; 160]).unwrap();
        assert_eq!(r.text().len(), 160);
    }

    #[test]
    fn debug_is_redacted_and_zeroize_wipes() {
        let mut r = sample();
        let d = format!("{r:?}");
        assert!(!d.contains("Alice") && !d.contains("secret"));
        assert!(!d.contains("65, 108"), "no raw sender bytes");
        r.zeroize();
        assert!(r.text().is_empty() && r.sender().is_empty());
        assert_eq!(r.uid, 0);
        assert!(r.to_bytes()[25..218].iter().all(|&x| x == 0));
    }

    #[test]
    fn arbitrary_bytes_never_panic() {
        let mut rng = crate::crypto::test_rng::TestRng(3);
        let mut b = [0u8; RECORD_LEN];
        for _ in 0..2000 {
            use rand_core::Rng;
            rng.fill_bytes(&mut b[..64]);
            let _ = LogRecord::from_bytes(&b);
        }
    }
}
