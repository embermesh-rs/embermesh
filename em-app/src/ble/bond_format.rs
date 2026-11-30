//! On-flash bond store format (S1BD v1, from spike S1).
//!
//! The store uses two erase blocks as A/B slots. A save erases the slot that does not hold the
//! newest valid copy, writes the records, then writes the 16-byte header last. A save cut short
//! leaves that slot without a valid header, so the other slot still holds the previous list.
//!
//! Slot layout (all integers little-endian):
//!
//! | offset | len | field                                         |
//! |--------|-----|-----------------------------------------------|
//! | 0      | 4   | magic `S1BD`                                  |
//! | 4      | 1   | format version                                |
//! | 5      | 1   | record count                                  |
//! | 6      | 2   | reserved, 0                                   |
//! | 8      | 4   | sequence number (higher is newer)             |
//! | 12     | 4   | CRC-32 of bytes 0..12 and the used records    |
//! | 16     | 48n | records                                       |
//!
//! Record layout:
//!
//! | offset | len | field                                         |
//! |--------|-----|-----------------------------------------------|
//! | 0      | 1   | flags: bit 0 bonded, bit 1 IRK present        |
//! | 1      | 1   | security level (0 none, 1 enc, 2 enc+auth)    |
//! | 2      | 1   | peer identity address kind (HCI)              |
//! | 3      | 1   | GATT flags: bit 0 Service Changed subscribed  |
//! | 4      | 6   | peer identity address                         |
//! | 10     | 2   | reserved, 0                                   |
//! | 12     | 16  | LTK                                           |
//! | 28     | 16  | peer IRK (zero when absent)                   |
//! | 44     | 4   | GATT table tag the peer last saw (0: unknown) |
//!
//! Bytes 3 and 44..48 were reserved (written 0) before the GATT fields: an older image reads
//! them as "not subscribed, table unknown", and ignores them when it reads a newer store.

use core::fmt;

use super::bonds::{BondRecord, MAX_BONDS, PeerGatt};

/// Slot magic, `"S1BD"` in little-endian byte order.
pub const MAGIC: u32 = u32::from_le_bytes(*b"S1BD");
/// Current format version.
pub const VERSION: u8 = 1;
/// Bytes per bond record.
pub const RECORD_LEN: usize = 48;
/// Bytes in the slot header.
pub const HEADER_LEN: usize = 16;
/// Bytes in a full slot image.
pub const SLOT_LEN: usize = HEADER_LEN + MAX_BONDS * RECORD_LEN;
/// Number of A/B slots.
pub const SLOT_COUNT: usize = 2;

const FLAG_BONDED: u8 = 0x01;
const FLAG_HAS_IRK: u8 = 0x02;
/// GATT flags (byte 3): the peer subscribed to Service Changed. Other bits are ignored on read.
const GATT_SERVICE_CHANGED: u8 = 0x01;
const SECURITY_LEVEL_MAX: u8 = 2;

/// Encodes a record into exactly [`RECORD_LEN`] bytes.
pub fn encode_record(rec: &BondRecord, out: &mut [u8; RECORD_LEN]) {
    *out = [0; RECORD_LEN];
    let mut flags = 0;
    if rec.bonded {
        flags |= FLAG_BONDED;
    }
    if rec.irk.is_some() {
        flags |= FLAG_HAS_IRK;
    }
    out[0] = flags;
    out[1] = rec.security_level;
    out[2] = rec.addr_kind;
    if rec.gatt.service_changed {
        out[3] = GATT_SERVICE_CHANGED;
    }
    out[4..10].copy_from_slice(&rec.addr);
    out[12..28].copy_from_slice(&rec.ltk);
    if let Some(irk) = &rec.irk {
        out[28..44].copy_from_slice(irk);
    }
    out[44..48].copy_from_slice(&rec.gatt.table_tag.to_le_bytes());
}

/// Decodes a record.
///
/// # Errors
///
/// [`DecodeError::BadRecord`] for unknown flags or a security level above 2.
pub fn decode_record(bytes: &[u8; RECORD_LEN]) -> Result<BondRecord, DecodeError> {
    let flags = bytes[0];
    if flags & !(FLAG_BONDED | FLAG_HAS_IRK) != 0 || bytes[1] > SECURITY_LEVEL_MAX {
        return Err(DecodeError::BadRecord);
    }
    let mut rec = BondRecord {
        addr_kind: bytes[2],
        security_level: bytes[1],
        bonded: flags & FLAG_BONDED != 0,
        gatt: PeerGatt {
            service_changed: bytes[3] & GATT_SERVICE_CHANGED != 0,
            table_tag: read_u32(bytes, 44),
        },
        ..BondRecord::default()
    };
    rec.addr.copy_from_slice(&bytes[4..10]);
    rec.ltk.copy_from_slice(&bytes[12..28]);
    if flags & FLAG_HAS_IRK != 0 {
        let mut irk = [0; 16];
        irk.copy_from_slice(&bytes[28..44]);
        rec.irk = Some(irk);
    }
    Ok(rec)
}

/// Why a slot image was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// The buffer is shorter than a header, or than the records the header claims.
    TooShort,
    /// The slot is erased (no header written).
    Erased,
    /// The magic does not match (foreign data, e.g. ZephCore's NVS).
    BadMagic,
    /// Unknown format version.
    BadVersion(u8),
    /// The record count exceeds [`MAX_BONDS`].
    BadCount(u8),
    /// The CRC does not match.
    BadCrc,
    /// A record has invalid flags or security level.
    BadRecord,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooShort => f.write_str("slot image too short"),
            Self::Erased => f.write_str("erased"),
            Self::BadMagic => f.write_str("no bond store magic (foreign data)"),
            Self::BadVersion(v) => write!(f, "unknown version {v}"),
            Self::BadCount(n) => write!(f, "record count {n} out of range"),
            Self::BadCrc => f.write_str("CRC mismatch"),
            Self::BadRecord => f.write_str("invalid record"),
        }
    }
}

/// A decoded slot: the bond list and its sequence number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slot {
    /// Sequence number; the valid slot with the highest one is current.
    pub seq: u32,
    /// The stored bonds, oldest first.
    pub bonds: heapless::Vec<BondRecord, MAX_BONDS>,
}

impl Slot {
    /// Builds a slot from a bond list; `None` when it holds more than [`MAX_BONDS`].
    pub fn new(seq: u32, bonds: &[BondRecord]) -> Option<Self> {
        Some(Self {
            seq,
            bonds: heapless::Vec::from_slice(bonds).ok()?,
        })
    }

    /// Bytes of the slot image that carry data: the header and the used records.
    pub fn used_len(&self) -> usize {
        HEADER_LEN + self.bonds.len() * RECORD_LEN
    }

    /// Encodes the slot. Unused record space is left erased (0xFF).
    pub fn encode(&self, out: &mut [u8; SLOT_LEN]) {
        out.fill(0xFF);
        for (rec, chunk) in self
            .bonds
            .iter()
            .zip(out[HEADER_LEN..].as_chunks_mut::<RECORD_LEN>().0)
        {
            encode_record(rec, chunk);
        }
        let count = u8::try_from(self.bonds.len()).expect("count is at most MAX_BONDS");
        out[0..4].copy_from_slice(&MAGIC.to_le_bytes());
        out[4] = VERSION;
        out[5] = count;
        out[6..8].copy_from_slice(&[0, 0]);
        out[8..12].copy_from_slice(&self.seq.to_le_bytes());
        let crc = slot_crc(out, self.bonds.len());
        out[12..16].copy_from_slice(&crc.to_le_bytes());
    }

    /// Decodes and validates a slot image (at least the header and used records).
    ///
    /// # Errors
    ///
    /// A [`DecodeError`] saying why the image is not a valid slot.
    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        if bytes.len() < HEADER_LEN {
            return Err(DecodeError::TooShort);
        }
        if bytes[..HEADER_LEN].iter().all(|&b| b == 0xFF) {
            return Err(DecodeError::Erased);
        }
        if read_u32(bytes, 0) != MAGIC {
            return Err(DecodeError::BadMagic);
        }
        if bytes[4] != VERSION {
            return Err(DecodeError::BadVersion(bytes[4]));
        }
        let count = usize::from(bytes[5]);
        if count > MAX_BONDS {
            return Err(DecodeError::BadCount(bytes[5]));
        }
        if bytes.len() < HEADER_LEN + count * RECORD_LEN {
            return Err(DecodeError::TooShort);
        }
        if slot_crc(bytes, count) != read_u32(bytes, 12) {
            return Err(DecodeError::BadCrc);
        }
        let mut bonds = heapless::Vec::new();
        for chunk in bytes[HEADER_LEN..]
            .as_chunks::<RECORD_LEN>()
            .0
            .iter()
            .take(count)
        {
            // `count <= MAX_BONDS`, so the push cannot fail.
            let _ = bonds.push(decode_record(chunk)?);
        }
        Ok(Self {
            seq: read_u32(bytes, 8),
            bonds,
        })
    }
}

/// Picks the current slot: the valid one with the highest sequence number (slot 0 on a tie).
pub fn current_slot(slots: &[Result<Slot, DecodeError>; SLOT_COUNT]) -> Option<usize> {
    match (&slots[0], &slots[1]) {
        (Ok(a), Ok(b)) => Some(usize::from(b.seq > a.seq)),
        (Ok(_), Err(_)) => Some(0),
        (Err(_), Ok(_)) => Some(1),
        (Err(_), Err(_)) => None,
    }
}

/// The slot index a save should write, given the current slot.
pub const fn next_slot(current: Option<usize>) -> usize {
    match current {
        Some(0) => 1,
        _ => 0,
    }
}

/// The sequence number a save should use, given the current sequence (none: first save).
///
/// Saturates at `u32::MAX`; flash endurance (10k erase cycles) ends long before.
pub const fn next_seq(current: Option<u32>) -> u32 {
    match current {
        Some(s) => s.saturating_add(1),
        None => 1,
    }
}

fn read_u32(bytes: &[u8], at: usize) -> u32 {
    let mut word = [0; 4];
    word.copy_from_slice(&bytes[at..at + 4]);
    u32::from_le_bytes(word)
}

fn slot_crc(bytes: &[u8], count: usize) -> u32 {
    let mut crc = Crc32::new();
    crc.update(&bytes[..12]);
    crc.update(&bytes[HEADER_LEN..HEADER_LEN + count * RECORD_LEN]);
    crc.finish()
}

/// CRC-32 (IEEE 802.3, reflected, polynomial 0xEDB88320).
#[derive(Clone, Copy, Debug)]
pub struct Crc32(u32);

impl Crc32 {
    /// Starts a new CRC.
    pub const fn new() -> Self {
        Self(0xFFFF_FFFF)
    }

    /// Feeds bytes.
    pub fn update(&mut self, data: &[u8]) {
        for &byte in data {
            self.0 ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (self.0 & 1).wrapping_neg();
                self.0 = (self.0 >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
    }

    /// Returns the final CRC value.
    pub const fn finish(self) -> u32 {
        !self.0
    }
}

impl Default for Crc32 {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(n: u8) -> BondRecord {
        BondRecord {
            gatt: PeerGatt {
                service_changed: n.is_multiple_of(3),
                table_tag: u32::from(n) * 0x0101_0101,
            },
            addr_kind: 1,
            addr: [n, 2, 3, 4, 5, 0xC0 | n],
            irk: n.is_multiple_of(2).then_some([n ^ 0x5A; 16]),
            ltk: [n.wrapping_mul(7); 16],
            security_level: 2,
            bonded: true,
        }
    }

    fn encoded(seq: u32, bonds: &[BondRecord]) -> [u8; SLOT_LEN] {
        let mut buf = [0; SLOT_LEN];
        Slot::new(seq, bonds)
            .expect("bond count within limit")
            .encode(&mut buf);
        buf
    }

    #[test]
    fn crc32_check_value() {
        let mut crc = Crc32::new();
        crc.update(b"123456789");
        assert_eq!(crc.finish(), 0xCBF4_3926);
        assert_eq!(Crc32::default().finish(), 0);
    }

    // A slot fits one block; writes are 16-byte granular.
    const _: () = assert!(SLOT_LEN.is_multiple_of(16) && RECORD_LEN.is_multiple_of(16));
    const _: () = assert!(SLOT_LEN <= 4096);

    #[test]
    fn record_round_trip_with_and_without_irk() {
        for n in 0..4 {
            let rec = sample(n);
            let mut buf = [0; RECORD_LEN];
            encode_record(&rec, &mut buf);
            assert_eq!(decode_record(&buf), Ok(rec));
        }
    }

    #[test]
    fn gatt_fields_use_the_formerly_reserved_bytes() {
        let rec = BondRecord {
            gatt: PeerGatt {
                service_changed: true,
                table_tag: 0x1234_5678,
            },
            ..sample(1)
        };
        let mut buf = [0; RECORD_LEN];
        encode_record(&rec, &mut buf);
        assert_eq!(buf[3], 0x01);
        assert_eq!(buf[44..48], [0x78, 0x56, 0x34, 0x12]);
        // The layout before the GATT fields wrote these bytes as 0: such a record reads as not
        // subscribed, table unknown.
        let mut old = buf;
        old[3] = 0;
        old[44..48].fill(0);
        assert_eq!(decode_record(&old).map(|r| r.gatt), Ok(PeerGatt::default()));
        // Unknown GATT flag bits are ignored, so a later flag does not invalidate the bond.
        let mut later = buf;
        later[3] = 0xFF;
        assert_eq!(decode_record(&later), Ok(rec));
        // Everything else decodes as before.
        let plain = BondRecord {
            gatt: PeerGatt::default(),
            ..decode_record(&buf).expect("valid record")
        };
        assert_eq!(
            plain,
            BondRecord {
                gatt: PeerGatt::default(),
                ..sample(1)
            }
        );
    }

    #[test]
    fn record_rejects_unknown_flags_and_level() {
        let mut buf = [0; RECORD_LEN];
        encode_record(&sample(1), &mut buf);
        let mut bad = buf;
        bad[0] |= 0x80;
        assert_eq!(decode_record(&bad), Err(DecodeError::BadRecord));
        let mut bad = buf;
        bad[1] = 3;
        assert_eq!(decode_record(&bad), Err(DecodeError::BadRecord));
    }

    #[test]
    fn slot_round_trip_empty_one_and_full() {
        let full: [BondRecord; MAX_BONDS] = core::array::from_fn(|i| sample(i as u8));
        for bonds in [&full[..0], &full[..1], &full[..]] {
            let buf = encoded(42, bonds);
            let slot = Slot::decode(&buf).expect("valid slot");
            assert_eq!(slot.seq, 42);
            assert_eq!(slot.bonds.as_slice(), bonds);
        }
    }

    #[test]
    fn too_many_bonds_is_rejected() {
        let many: [BondRecord; MAX_BONDS + 1] = core::array::from_fn(|i| sample(i as u8));
        assert_eq!(Slot::new(1, &many), None);
    }

    #[test]
    fn erased_flash_is_reported_as_erased() {
        assert_eq!(Slot::decode(&[0xFF; SLOT_LEN]), Err(DecodeError::Erased));
    }

    #[test]
    fn foreign_data_is_bad_magic() {
        let mut buf = [0xFF; SLOT_LEN];
        buf[..8].copy_from_slice(&[0x12, 0x34, 0x56, 0x78, 0, 0, 0, 0]);
        assert_eq!(Slot::decode(&buf), Err(DecodeError::BadMagic));
    }

    #[test]
    fn short_buffers_are_rejected() {
        assert_eq!(Slot::decode(&[0; 4]), Err(DecodeError::TooShort));
        let buf = encoded(1, &[sample(1), sample(2)]);
        assert_eq!(
            Slot::decode(&buf[..HEADER_LEN + RECORD_LEN]),
            Err(DecodeError::TooShort)
        );
    }

    #[test]
    fn version_and_count_are_checked() {
        let mut buf = encoded(1, &[sample(1)]);
        buf[4] = 9;
        assert_eq!(Slot::decode(&buf), Err(DecodeError::BadVersion(9)));
        let mut buf = encoded(1, &[sample(1)]);
        buf[5] = MAX_BONDS as u8 + 1;
        assert_eq!(
            Slot::decode(&buf),
            Err(DecodeError::BadCount(MAX_BONDS as u8 + 1))
        );
    }

    #[test]
    fn any_flipped_bit_in_used_area_fails_crc_or_validation() {
        let good = encoded(7, &[sample(1), sample(2)]);
        let used = HEADER_LEN + 2 * RECORD_LEN;
        for byte in (0..used).filter(|b| !(12..16).contains(b)) {
            let mut bad = good;
            bad[byte] ^= 0x01;
            assert!(
                Slot::decode(&bad).is_err(),
                "flip at byte {byte} not detected"
            );
        }
    }

    #[test]
    fn interrupted_save_leaves_header_erased_and_invalid() {
        let mut buf = encoded(3, &[sample(1)]);
        buf[..HEADER_LEN].fill(0xFF);
        assert_eq!(Slot::decode(&buf), Err(DecodeError::Erased));
    }

    #[test]
    fn slot_selection_prefers_highest_valid_sequence() {
        let a = Slot::new(5, &[]).expect("empty slot");
        let b = Slot::new(6, &[]).expect("empty slot");
        assert_eq!(current_slot(&[Ok(a.clone()), Ok(b.clone())]), Some(1));
        assert_eq!(current_slot(&[Ok(b.clone()), Ok(a.clone())]), Some(0));
        assert_eq!(current_slot(&[Ok(a.clone()), Ok(a.clone())]), Some(0));
        assert_eq!(
            current_slot(&[Ok(a.clone()), Err(DecodeError::BadCrc)]),
            Some(0)
        );
        assert_eq!(current_slot(&[Err(DecodeError::Erased), Ok(b)]), Some(1));
        assert_eq!(
            current_slot(&[Err(DecodeError::Erased), Err(DecodeError::BadMagic)]),
            None
        );
    }

    #[test]
    fn next_slot_and_seq() {
        assert_eq!(next_slot(None), 0);
        assert_eq!(next_slot(Some(0)), 1);
        assert_eq!(next_slot(Some(1)), 0);
        assert_eq!(next_seq(None), 1);
        assert_eq!(next_seq(Some(41)), 42);
        assert_eq!(next_seq(Some(u32::MAX)), u32::MAX);
    }
}
