//! The signed OTA package format for ESP32-S3 WiFi updates.
//!
//! A package is a 160-byte header followed by the plain ESP-IDF app image. The header comes first
//! so the device can check the board, the length and the signature before it erases anything.
//!
//! Layout (little-endian):
//!
//! | Offset | Size | Field          | Notes                                        |
//! |--------|------|----------------|----------------------------------------------|
//! | 0      | 8    | magic          | [`MAGIC`]                                    |
//! | 8      | 2    | format         | [`FORMAT`]                                   |
//! | 10     | 2    | flags          | [`FLAG_UNSIGNED`]; other bits must be zero   |
//! | 12     | 16   | board          | [`ESP_BOARDS`] name, ASCII, NUL-padded       |
//! | 28     | 16   | role           | ASCII, NUL-padded                            |
//! | 44     | 16   | version        | ASCII, NUL-padded                            |
//! | 60     | 4    | image_len      | length of the app image after the header     |
//! | 64     | 32   | image_sha256   | SHA-256 of the app image                     |
//! | 96     | 64   | signature      | Ed25519 over bytes `0..96`                   |
//!
//! The signature covers the whole header except itself, so it covers the image hash and with it
//! the image. The device checks a package in this order, and erases only after all four pass:
//! [`OtaHeader::parse`], [`check_header`], [`check_signature`], [`check_app_prefix`] (on the first
//! body bytes). The image hash is checked by the writer once the body is in flash.
//!
//! # Signature context
//!
//! The signed bytes start with `MAGIC || FORMAT` (`b"EMBEROTA"`, then `1u16` LE). That prefix is
//! the signature's context: it separates OTA signatures from every other message signed with
//! Ed25519, and a new [`FORMAT`] gets signatures that an older layout can never accept. The
//! public key is the dedicated OTA release key. It must never be a node identity key: a node
//! signs adverts and other mesh messages with its identity key, and those signatures must never
//! be able to stand in for a firmware signature (nor the reverse).
//!
//! # Key block
//!
//! A firmware build embeds a [`KEY_BLOCK_LEN`]-byte key block: [`KEY_MARKER`], the 32-byte OTA
//! public key (all zero for a dev build that accepts unsigned packages), and one flavour byte
//! ([`FLAVOUR_RELEASE`] or [`FLAVOUR_BENCH`]). Packaging tools read it with [`find_key_block`].

use core::fmt;

use meshcore::identity::Identity;

/// Package magic at offset 0.
pub const MAGIC: [u8; 8] = *b"EMBEROTA";
/// The header format this firmware reads.
pub const FORMAT: u16 = 1;
/// Header length: bytes `0..SIGNED_LEN` are signed, the rest is the Ed25519 signature.
pub const HEADER_LEN: usize = 160;
/// Length of the signed part of the header.
pub const SIGNED_LEN: usize = 96;
/// Flag: the package carries no signature. A release image refuses it.
pub const FLAG_UNSIGNED: u16 = 1 << 0;
/// Every flag this firmware understands; a package with any other bit set is refused.
const KNOWN_FLAGS: u16 = FLAG_UNSIGNED;
/// Length of each text field (board, role, version).
pub const TEXT_LEN: usize = 16;
/// Number of app image bytes [`check_app_prefix`] looks at.
pub const APP_PREFIX_LEN: usize = 16;
/// Marker the firmware build places in the image at the start of its key block: followed by the
/// 32-byte OTA public key (all zero for a dev build that accepts unsigned packages) and the
/// flavour byte. Packaging tools look for it with [`find_key_block`].
pub const KEY_MARKER: [u8; 8] = *b"EMOTAPK1";
/// Length of the embedded key block: marker, public key, flavour byte.
pub const KEY_BLOCK_LEN: usize = 41;
const _: () = assert!(KEY_BLOCK_LEN == KEY_MARKER.len() + 32 + 1);
/// Flavour byte: an image fit for release.
pub const FLAVOUR_RELEASE: u8 = 0;
/// Flavour byte: an image built with bench-only features (fault-test, dev-stats).
pub const FLAVOUR_BENCH: u8 = 1;

/// The board field of a package for the XIAO ESP32-S3 (its `cargo xtask` board name).
pub const BOARD_XIAO_ESP32S3: &str = "xiao-esp32s3";
/// The board field of a package for the RAK3112.
pub const BOARD_RAK3112: &str = "rak3112";
/// The board field of a package for the Heltec WiFi LoRa 32 V3.
pub const BOARD_HELTEC_V3: &str = "heltec-v3";
/// The board field of a package for the Heltec WiFi LoRa 32 V4.
pub const BOARD_HELTEC_V4: &str = "heltec-v4";
/// The board field of a package for the Heltec WiFi LoRa 32 V4-R8.
pub const BOARD_HELTEC_V4R8: &str = "heltec-v4r8";
/// The board field of a package for the LilyGo T-Deck.
pub const BOARD_LILYGO_TDECK: &str = "lilygo-tdeck";
/// The board field of a package for the LilyGo T-Beam 1W.
pub const BOARD_LILYGO_TBEAM_1W: &str = "lilygo-tbeam-1w";
/// The board field of a package for the B&Q Station G2.
pub const BOARD_STATION_G2: &str = "station-g2";
/// The board field of a package for the LilyGo T-Beam Supreme. Shorter than its `cargo xtask`
/// name (`lilygo-tbeam-supreme`), which does not fit the field's [`TEXT_LEN`] bytes.
pub const BOARD_LILYGO_TBEAM_SUPREME: &str = "tbeam-supreme";
/// The name a package's board field carries for the board whose canonical (`cargo xtask`) name is
/// `canonical`; `None` for a board without OTA packages. The two differ only for the T-Beam
/// Supreme ([`BOARD_LILYGO_TBEAM_SUPREME`]), whose header name is not a canonical name.
pub fn header_board(canonical: &str) -> Option<&'static str> {
    match canonical {
        "lilygo-tbeam-supreme" => Some(BOARD_LILYGO_TBEAM_SUPREME),
        BOARD_LILYGO_TBEAM_SUPREME => None,
        name => ESP_BOARDS.into_iter().find(|&b| b == name),
    }
}
/// Every board an OTA package may name.
pub const ESP_BOARDS: [&str; 9] = [
    BOARD_XIAO_ESP32S3,
    BOARD_RAK3112,
    BOARD_LILYGO_TDECK,
    BOARD_HELTEC_V3,
    BOARD_HELTEC_V4,
    BOARD_HELTEC_V4R8,
    BOARD_LILYGO_TBEAM_1W,
    BOARD_STATION_G2,
    BOARD_LILYGO_TBEAM_SUPREME,
];

/// The role field of a package for an image of role `kind` (its `cargo xtask` role name). The
/// firmware compares a package against it, and `cargo xtask` writes it.
pub const fn role_name(kind: crate::role::RoleKind) -> &'static str {
    use crate::role::RoleKind;
    match kind {
        RoleKind::Companion => "companion",
        RoleKind::Repeater => "repeater",
        RoleKind::RoomServer => "room-server",
        RoleKind::Sensor => "sensor",
        RoleKind::KissModem => "kiss",
        RoleKind::Observer => "observer",
    }
}

/// ESP-IDF app image magic (first byte of the image).
const ESP_IMAGE_MAGIC: u8 = 0xE9;
/// ESP-IDF chip id of the ESP32-S3, at bytes 12..14 of the image (little-endian).
const ESP32S3_CHIP_ID: u16 = 0x0009;

const OFF_FORMAT: usize = 8;
const OFF_FLAGS: usize = 10;
const OFF_BOARD: usize = 12;
const OFF_ROLE: usize = 28;
const OFF_VERSION: usize = 44;
const OFF_IMAGE_LEN: usize = 60;
const OFF_SHA256: usize = 64;
const OFF_SIGNATURE: usize = SIGNED_LEN;

/// Why a package was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HeaderError {
    /// The header does not start with [`MAGIC`].
    Magic,
    /// Unknown header format, or flag bits this firmware does not understand.
    Format,
    /// The package is for another board (or its board field is malformed).
    Board,
    /// The package is for another role (or its role field is malformed).
    Role,
    /// The image does not fit the target slot.
    TooLarge,
    /// The header's image length differs from the body length received.
    LengthMismatch,
    /// The body is not an ESP32-S3 app image.
    NotAppImage,
    /// The package is unsigned and this firmware requires a signature.
    Unsigned,
    /// The signature does not verify under the built-in key.
    BadSignature,
}

impl fmt::Display for HeaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Magic => "not an OTA package",
            Self::Format => "unsupported package format",
            Self::Board => "wrong board",
            Self::Role => "wrong role",
            Self::TooLarge => "image too large",
            Self::LengthMismatch => "length mismatch",
            Self::NotAppImage => "not an app image",
            Self::Unsigned => "unsigned package",
            Self::BadSignature => "bad signature",
        })
    }
}

impl core::error::Error for HeaderError {}

/// Which packages the running firmware accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyPolicy {
    /// Release build: only packages signed by this Ed25519 public key.
    Release([u8; 32]),
    /// Dev build (no key built in): any package, signed or not.
    DevUnsigned,
}

/// A parsed OTA package header. Magic and format are implied (checked by [`OtaHeader::parse`],
/// written by [`OtaHeader::encode`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OtaHeader {
    /// Flag bits ([`FLAG_UNSIGNED`]).
    pub flags: u16,
    /// Board name, ASCII, NUL-padded (see [`text_field`]).
    pub board: [u8; TEXT_LEN],
    /// Role name, ASCII, NUL-padded.
    pub role: [u8; TEXT_LEN],
    /// Firmware version, ASCII, NUL-padded.
    pub version: [u8; TEXT_LEN],
    /// Length of the app image that follows the header.
    pub image_len: u32,
    /// SHA-256 of the app image.
    pub image_sha256: [u8; 32],
    /// Ed25519 signature over the first [`SIGNED_LEN`] header bytes (zero when unsigned).
    pub signature: [u8; 64],
}

impl OtaHeader {
    /// Parses a header. Checks only the magic, the format and the flag bits; the rest is checked
    /// by [`check_header`] and [`check_signature`].
    pub fn parse(raw: &[u8; HEADER_LEN]) -> Result<Self, HeaderError> {
        if raw[..OFF_FORMAT] != MAGIC {
            return Err(HeaderError::Magic);
        }
        if read_u16(raw, OFF_FORMAT) != FORMAT {
            return Err(HeaderError::Format);
        }
        let flags = read_u16(raw, OFF_FLAGS);
        if flags & !KNOWN_FLAGS != 0 {
            return Err(HeaderError::Format);
        }
        Ok(Self {
            flags,
            board: array(raw, OFF_BOARD),
            role: array(raw, OFF_ROLE),
            version: array(raw, OFF_VERSION),
            image_len: u32::from_le_bytes(array(raw, OFF_IMAGE_LEN)),
            image_sha256: array(raw, OFF_SHA256),
            signature: array(raw, OFF_SIGNATURE),
        })
    }

    /// Encodes the header, with [`MAGIC`] and [`FORMAT`].
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut raw = [0u8; HEADER_LEN];
        raw[..OFF_FORMAT].copy_from_slice(&MAGIC);
        raw[OFF_FORMAT..OFF_FLAGS].copy_from_slice(&FORMAT.to_le_bytes());
        raw[OFF_FLAGS..OFF_BOARD].copy_from_slice(&self.flags.to_le_bytes());
        raw[OFF_BOARD..OFF_ROLE].copy_from_slice(&self.board);
        raw[OFF_ROLE..OFF_VERSION].copy_from_slice(&self.role);
        raw[OFF_VERSION..OFF_IMAGE_LEN].copy_from_slice(&self.version);
        raw[OFF_IMAGE_LEN..OFF_SHA256].copy_from_slice(&self.image_len.to_le_bytes());
        raw[OFF_SHA256..OFF_SIGNATURE].copy_from_slice(&self.image_sha256);
        raw[OFF_SIGNATURE..].copy_from_slice(&self.signature);
        raw
    }

    /// The bytes the signature covers: `raw[..SIGNED_LEN]`.
    pub fn signed_bytes(raw: &[u8; HEADER_LEN]) -> &[u8] {
        &raw[..SIGNED_LEN]
    }

    /// The board name, or `None` if the field is not valid text (see [`text_field`]).
    pub fn board_str(&self) -> Option<&str> {
        text_str(&self.board)
    }

    /// The role name, or `None` if the field is not valid text.
    pub fn role_str(&self) -> Option<&str> {
        text_str(&self.role)
    }

    /// The version, or `None` if the field is not valid text.
    pub fn version_str(&self) -> Option<&str> {
        text_str(&self.version)
    }
}

/// Encodes `s` as a text field: 1 to 16 printable ASCII bytes (0x20..=0x7E), NUL-padded.
///
/// Returns `None` for an empty, too long or non-printable string.
pub fn text_field(s: &str) -> Option<[u8; TEXT_LEN]> {
    let b = s.as_bytes();
    if b.is_empty() || b.len() > TEXT_LEN || !b.iter().all(|&c| is_text_byte(c)) {
        return None;
    }
    let mut field = [0u8; TEXT_LEN];
    field[..b.len()].copy_from_slice(b);
    Some(field)
}

/// Decodes a text field: printable ASCII followed only by NUL padding, at least one byte.
///
/// Returns `None` for an empty field, a non-printable byte, or a non-NUL byte after a NUL.
pub fn text_str(field: &[u8; TEXT_LEN]) -> Option<&str> {
    let len = field.iter().position(|&c| c == 0).unwrap_or(TEXT_LEN);
    let (text, pad) = field.split_at(len);
    if text.is_empty() || !text.iter().all(|&c| is_text_byte(c)) || pad.iter().any(|&c| c != 0) {
        return None;
    }
    core::str::from_utf8(text).ok()
}

/// Checks a parsed header against this device.
///
/// - `board` must equal the header's board field exactly (byte for byte, NUL-padded), else
///   [`HeaderError::Board`];
/// - then `role` must equal the header's role field exactly, else [`HeaderError::Role`];
/// - `slot_len` is the size of the target slot, from the device's own partition table, never
///   from the package: an image longer than it is [`HeaderError::TooLarge`];
/// - `body_len` is the number of bytes after the header (for HTTP: Content-Length minus
///   [`HEADER_LEN`]) and must equal the header's image length;
/// - an image shorter than [`APP_PREFIX_LEN`] cannot be an app image.
pub fn check_header(
    h: &OtaHeader,
    board: &str,
    role: &str,
    body_len: u32,
    slot_len: u32,
) -> Result<(), HeaderError> {
    match text_field(board) {
        Some(expected) if expected == h.board => {}
        _ => return Err(HeaderError::Board),
    }
    match text_field(role) {
        Some(expected) if expected == h.role => {}
        _ => return Err(HeaderError::Role),
    }
    if h.image_len > slot_len {
        return Err(HeaderError::TooLarge);
    }
    if h.image_len != body_len {
        return Err(HeaderError::LengthMismatch);
    }
    // APP_PREFIX_LEN is 16, so the cast is lossless.
    if h.image_len < APP_PREFIX_LEN as u32 {
        return Err(HeaderError::NotAppImage);
    }
    Ok(())
}

/// Checks the package signature under `policy`.
///
/// `h` must be the header parsed from `raw`; if it is not (`h.encode() != raw`), the package is
/// refused with [`HeaderError::BadSignature`], so a caller can never check one header and verify
/// another.
///
/// - [`KeyPolicy::Release`]: a package with [`FLAG_UNSIGNED`] is [`HeaderError::Unsigned`];
///   otherwise the signature must verify (Ed25519, strict) over [`OtaHeader::signed_bytes`].
/// - [`KeyPolicy::DevUnsigned`]: every package is accepted; the writer still checks the image hash.
pub fn check_signature(
    raw: &[u8; HEADER_LEN],
    h: &OtaHeader,
    policy: &KeyPolicy,
) -> Result<(), HeaderError> {
    if h.encode() != *raw {
        return Err(HeaderError::BadSignature);
    }
    match policy {
        KeyPolicy::DevUnsigned => Ok(()),
        KeyPolicy::Release(_) if h.flags & FLAG_UNSIGNED != 0 => Err(HeaderError::Unsigned),
        KeyPolicy::Release(key) => {
            if Identity::new(*key).verify(&h.signature, OtaHeader::signed_bytes(raw)) {
                Ok(())
            } else {
                Err(HeaderError::BadSignature)
            }
        }
    }
}

/// Checks that the body starts like an ESP32-S3 app image: magic `0xE9` at byte 0 and chip id
/// `0x0009` (little-endian) at bytes 12..14.
pub fn check_app_prefix(first16: &[u8; APP_PREFIX_LEN]) -> Result<(), HeaderError> {
    if first16[0] == ESP_IMAGE_MAGIC && read_u16(first16, 12) == ESP32S3_CHIP_ID {
        Ok(())
    } else {
        Err(HeaderError::NotAppImage)
    }
}

/// Why an image's key block could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeyBlockError {
    /// The image contains no [`KEY_MARKER`].
    Missing,
    /// The image contains [`KEY_MARKER`] more than once, so the block is ambiguous.
    Multiple,
    /// The marker is too close to the end of the image to hold the key and the flavour byte.
    Truncated,
    /// The flavour byte is neither [`FLAVOUR_RELEASE`] nor [`FLAVOUR_BENCH`].
    Flavour,
}

impl fmt::Display for KeyBlockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Missing => "no OTA key block in the image",
            Self::Multiple => "more than one OTA key block in the image",
            Self::Truncated => "OTA key block truncated",
            Self::Flavour => "unknown image flavour in the OTA key block",
        })
    }
}

impl core::error::Error for KeyBlockError {}

/// Finds the embedded key block in a firmware image and returns its public key and flavour.
///
/// The image must hold [`KEY_MARKER`] exactly once (overlapping occurrences count), followed by
/// the full block. An all-zero key means a dev build; the caller decides what to do with it.
pub fn find_key_block(image: &[u8]) -> Result<([u8; 32], u8), KeyBlockError> {
    let mut hits = image
        .windows(KEY_MARKER.len())
        .enumerate()
        .filter(|(_, w)| *w == KEY_MARKER)
        .map(|(i, _)| i);
    let start = hits.next().ok_or(KeyBlockError::Missing)?;
    if hits.next().is_some() {
        return Err(KeyBlockError::Multiple);
    }
    let block = image
        .get(start..)
        .and_then(|rest| rest.get(..KEY_BLOCK_LEN))
        .ok_or(KeyBlockError::Truncated)?;
    let flavour = block[KEY_BLOCK_LEN - 1];
    if flavour != FLAVOUR_RELEASE && flavour != FLAVOUR_BENCH {
        return Err(KeyBlockError::Flavour);
    }
    Ok((array(block, KEY_MARKER.len()), flavour))
}

const fn is_text_byte(c: u8) -> bool {
    matches!(c, 0x20..=0x7E)
}

fn read_u16(raw: &[u8], off: usize) -> u16 {
    u16::from_le_bytes(array(raw, off))
}

/// Copies `N` bytes at `off`. Every call site passes a constant offset inside a fixed-size array.
fn array<const N: usize>(raw: &[u8], off: usize) -> [u8; N] {
    let mut out = [0u8; N];
    out.copy_from_slice(&raw[off..off + N]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use meshcore::identity::LocalIdentity;
    use std::string::ToString;

    const BOARD: &str = "xiao-esp32s3";
    const ROLE: &str = "repeater";
    const SLOT: u32 = 0x1B_C000;
    const SEED: [u8; 32] = [7; 32];

    fn header(image_len: u32) -> OtaHeader {
        OtaHeader {
            flags: 0,
            board: text_field(BOARD).unwrap(),
            role: text_field(ROLE).unwrap(),
            version: text_field("v1.19.0.1").unwrap(),
            image_len,
            image_sha256: core::array::from_fn(|i| i as u8),
            signature: [0; 64],
        }
    }

    /// Signs `h` with meshcore's signer and returns the raw header and the public key.
    fn signed(mut h: OtaHeader) -> ([u8; HEADER_LEN], [u8; 32]) {
        let id = LocalIdentity::from_seed(&SEED);
        let raw = h.encode();
        h.signature = id.sign(OtaHeader::signed_bytes(&raw));
        (h.encode(), id.identity().pub_key)
    }

    fn sig_check(raw: &[u8; HEADER_LEN], key: [u8; 32]) -> Result<(), HeaderError> {
        let h = OtaHeader::parse(raw)?;
        check_signature(raw, &h, &KeyPolicy::Release(key))
    }

    #[test]
    fn layout_constants() {
        assert_eq!(OFF_SIGNATURE + 64, HEADER_LEN);
        assert_eq!(OFF_SHA256 + 32, SIGNED_LEN);
        assert_eq!(OFF_VERSION + TEXT_LEN, OFF_IMAGE_LEN);
    }

    #[test]
    fn round_trip_and_layout() {
        let mut h = header(0x1234_5678);
        h.flags = FLAG_UNSIGNED;
        h.signature = core::array::from_fn(|i| 0x80 | i as u8);
        let raw = h.encode();
        assert_eq!(&raw[..8], b"EMBEROTA");
        assert_eq!(&raw[8..10], &[1, 0]);
        assert_eq!(&raw[10..12], &[1, 0]);
        assert_eq!(&raw[12..24], BOARD.as_bytes());
        assert_eq!(&raw[24..28], &[0; 4]);
        assert_eq!(&raw[28..36], b"repeater");
        assert_eq!(&raw[44..53], b"v1.19.0.1");
        assert_eq!(&raw[60..64], &[0x78, 0x56, 0x34, 0x12]);
        assert_eq!(&raw[64..96], &h.image_sha256);
        assert_eq!(&raw[96..160], &h.signature);
        assert_eq!(OtaHeader::parse(&raw), Ok(h));
        assert_eq!(OtaHeader::signed_bytes(&raw), &raw[..96]);
        assert_eq!(h.board_str(), Some(BOARD));
        assert_eq!(h.role_str(), Some("repeater"));
        assert_eq!(h.version_str(), Some("v1.19.0.1"));
    }

    #[test]
    fn parse_rejects_magic() {
        let raw = header(100).encode();
        for i in 0..8 {
            let mut bad = raw;
            bad[i] ^= 1;
            assert_eq!(OtaHeader::parse(&bad), Err(HeaderError::Magic));
        }
        assert_eq!(OtaHeader::parse(&[0; HEADER_LEN]), Err(HeaderError::Magic));
    }

    #[test]
    fn parse_rejects_format_and_unknown_flags() {
        let raw = header(100).encode();
        for format in [0u16, 2, 0x0100, u16::MAX] {
            let mut bad = raw;
            bad[8..10].copy_from_slice(&format.to_le_bytes());
            assert_eq!(OtaHeader::parse(&bad), Err(HeaderError::Format));
        }
        for bit in 1..16 {
            let mut bad = raw;
            bad[10..12].copy_from_slice(&(1u16 << bit).to_le_bytes());
            assert_eq!(OtaHeader::parse(&bad), Err(HeaderError::Format));
        }
    }

    #[test]
    fn text_fields() {
        assert_eq!(text_field(""), None);
        assert_eq!(text_field("0123456789abcdefX"), None);
        assert_eq!(text_field("caf\u{e9}"), None);
        assert_eq!(text_field("tab\t"), None);
        assert_eq!(text_field("del\x7f"), None);
        let full = text_field("0123456789abcdef").unwrap();
        assert_eq!(text_str(&full), Some("0123456789abcdef"));
        assert_eq!(text_str(&[0; TEXT_LEN]), None);
        let mut gap = text_field("ab").unwrap();
        gap[3] = b'c';
        assert_eq!(text_str(&gap), None);
        let mut high = text_field("ab").unwrap();
        high[1] = 0xC3;
        assert_eq!(text_str(&high), None);
        assert_eq!(text_str(&text_field("a b").unwrap()), Some("a b"));
    }

    #[test]
    fn every_esp_board_name_fits_the_text_field() {
        for b in ESP_BOARDS {
            assert!(b.len() < TEXT_LEN, "{b}");
            assert!(text_field(b).is_some(), "{b}");
        }
        // The T-Beam Supreme's xtask name does not fit, so its package name is a shorter one.
        assert!(text_field("lilygo-tbeam-supreme").is_none());
        // No two names are alike, so no package fits two boards.
        for (i, a) in ESP_BOARDS.iter().enumerate() {
            assert!(!ESP_BOARDS[i + 1..].contains(a), "{a}");
        }
    }

    #[test]
    fn header_board_maps_every_canonical_name_to_its_header_name() {
        assert_eq!(
            header_board("lilygo-tbeam-supreme"),
            Some(BOARD_LILYGO_TBEAM_SUPREME)
        );
        for b in ESP_BOARDS {
            if b != BOARD_LILYGO_TBEAM_SUPREME {
                assert_eq!(header_board(b), Some(b));
            }
        }
        // The header name of the Supreme is not its canonical name.
        for none in [BOARD_LILYGO_TBEAM_SUPREME, "xiao-nrf52840", "tbeams3", ""] {
            assert_eq!(header_board(none), None, "{none}");
        }
    }

    #[test]
    fn check_header_board_is_exact() {
        let h = header(1000);
        assert_eq!(check_header(&h, BOARD, ROLE, 1000, SLOT), Ok(()));
        for other in [
            "xiao-esp32s",
            "xiao-esp32s3x",
            "XIAO-ESP32S3",
            "rak3112",
            "",
            " ",
        ] {
            assert_eq!(
                check_header(&h, other, ROLE, 1000, SLOT),
                Err(HeaderError::Board),
                "{other:?}"
            );
        }
        // Garbage after the NUL padding never matches, even with the right prefix.
        let mut tail = h;
        tail.board[15] = b'x';
        assert_eq!(
            check_header(&tail, BOARD, ROLE, 1000, SLOT),
            Err(HeaderError::Board)
        );
        // An all-zero board field never matches (the empty board name is refused).
        let mut empty = h;
        empty.board = [0; TEXT_LEN];
        assert_eq!(
            check_header(&empty, "", ROLE, 1000, SLOT),
            Err(HeaderError::Board)
        );
        // A 16-byte name with no NUL is valid.
        let mut full = h;
        full.board = text_field("abcdefghijklmnop").unwrap();
        assert_eq!(
            check_header(&full, "abcdefghijklmnop", ROLE, 1000, SLOT),
            Ok(())
        );
    }

    #[test]
    fn check_header_lengths() {
        let ok = |len, body, slot| check_header(&header(len), BOARD, ROLE, body, slot);
        // Exactly the slot size fits; one more does not.
        assert_eq!(ok(SLOT, SLOT, SLOT), Ok(()));
        assert_eq!(ok(SLOT + 1, SLOT + 1, SLOT), Err(HeaderError::TooLarge));
        // The slot bound wins even if the body length agrees with the header.
        assert_eq!(ok(u32::MAX, u32::MAX, SLOT), Err(HeaderError::TooLarge));
        assert_eq!(ok(u32::MAX, u32::MAX, u32::MAX), Ok(()));
        assert_eq!(ok(u32::MAX, 0, u32::MAX), Err(HeaderError::LengthMismatch));
        // Body shorter or longer than the header says.
        assert_eq!(ok(1000, 999, SLOT), Err(HeaderError::LengthMismatch));
        assert_eq!(ok(1000, 1001, SLOT), Err(HeaderError::LengthMismatch));
        assert_eq!(ok(1000, u32::MAX, SLOT), Err(HeaderError::LengthMismatch));
        // Too short to hold an app image header.
        assert_eq!(ok(0, 0, SLOT), Err(HeaderError::NotAppImage));
        assert_eq!(ok(15, 15, SLOT), Err(HeaderError::NotAppImage));
        assert_eq!(ok(16, 16, SLOT), Ok(()));
        // A zero-sized slot takes nothing.
        assert_eq!(ok(16, 16, 0), Err(HeaderError::TooLarge));
    }

    #[test]
    fn signature_verifies() {
        let (raw, key) = signed(header(4096));
        assert_eq!(sig_check(&raw, key), Ok(()));
    }

    #[test]
    fn flipping_any_signed_byte_breaks_signature() {
        let (raw, key) = signed(header(4096));
        // Bytes 0..12 hold magic, format and flags: a flip there fails parse before the
        // signature check, so check them with the original parsed header handed in instead.
        let h = OtaHeader::parse(&raw).unwrap();
        for i in 0..SIGNED_LEN {
            for bit in [0x01, 0x80] {
                let mut bad = raw;
                bad[i] ^= bit;
                let res = match OtaHeader::parse(&bad) {
                    Ok(bh) => check_signature(&bad, &bh, &KeyPolicy::Release(key)),
                    Err(_) => check_signature(&bad, &h, &KeyPolicy::Release(key)),
                };
                // Flipping bit 0 of byte 10 sets FLAG_UNSIGNED, which a release build refuses
                // before verifying.
                let want = if i == 10 && bit == 0x01 {
                    HeaderError::Unsigned
                } else {
                    HeaderError::BadSignature
                };
                assert_eq!(res, Err(want), "byte {i} bit {bit:#x}");
            }
        }
    }

    #[test]
    fn flipping_any_signature_byte_breaks_signature() {
        let (raw, key) = signed(header(4096));
        for i in SIGNED_LEN..HEADER_LEN {
            for bit in [0x01, 0x80] {
                let mut bad = raw;
                bad[i] ^= bit;
                assert_eq!(
                    sig_check(&bad, key),
                    Err(HeaderError::BadSignature),
                    "byte {i} bit {bit:#x}"
                );
            }
        }
    }

    #[test]
    fn changed_image_hash_breaks_signature() {
        let (raw, key) = signed(header(4096));
        let mut h = OtaHeader::parse(&raw).unwrap();
        h.image_sha256[31] ^= 0x40;
        let bad = h.encode();
        assert_eq!(sig_check(&bad, key), Err(HeaderError::BadSignature));
    }

    #[test]
    fn wrong_key_and_invalid_key() {
        let (raw, _) = signed(header(4096));
        let other = LocalIdentity::from_seed(&[8; 32]).identity().pub_key;
        assert_eq!(sig_check(&raw, other), Err(HeaderError::BadSignature));
        // All-zero key: small order, refused by strict verification.
        assert_eq!(sig_check(&raw, [0; 32]), Err(HeaderError::BadSignature));
    }

    #[test]
    fn header_must_match_raw() {
        let (raw, key) = signed(header(4096));
        // A header that differs from the raw bytes (here: a different image length) is refused
        // even though the raw bytes carry a valid signature.
        let mut h = OtaHeader::parse(&raw).unwrap();
        h.image_len = 8192;
        assert_eq!(
            check_signature(&raw, &h, &KeyPolicy::Release(key)),
            Err(HeaderError::BadSignature)
        );
        assert_eq!(
            check_signature(&raw, &h, &KeyPolicy::DevUnsigned),
            Err(HeaderError::BadSignature)
        );
    }

    #[test]
    fn unsigned_flag_under_each_policy() {
        let mut h = header(4096);
        h.flags = FLAG_UNSIGNED;
        let raw = h.encode();
        let key = LocalIdentity::from_seed(&SEED).identity().pub_key;
        assert_eq!(
            check_signature(&raw, &h, &KeyPolicy::Release(key)),
            Err(HeaderError::Unsigned)
        );
        assert_eq!(check_signature(&raw, &h, &KeyPolicy::DevUnsigned), Ok(()));

        // A signed package with FLAG_UNSIGNED set (signature computed with the flag in place)
        // is still refused by a release build.
        let (raw, key) = signed(h);
        assert_eq!(sig_check(&raw, key), Err(HeaderError::Unsigned));

        // Dev builds accept a signed package, and one with a garbage signature and no flag.
        let (raw, _) = signed(header(4096));
        assert_eq!(
            check_signature(
                &raw,
                &OtaHeader::parse(&raw).unwrap(),
                &KeyPolicy::DevUnsigned
            ),
            Ok(())
        );
        let mut garbage = header(4096);
        garbage.signature = [0xA5; 64];
        let raw = garbage.encode();
        assert_eq!(
            check_signature(&raw, &garbage, &KeyPolicy::DevUnsigned),
            Ok(())
        );
    }

    /// A package signed by a standard RFC 8032 signer (`ed25519-dalek`, as xtask uses) verifies
    /// with meshcore's `Identity::verify`, and the two signers agree.
    #[test]
    fn cross_check_ed25519_dalek_signer() {
        use ed25519_dalek::{Signer, SigningKey};
        let sk = SigningKey::from_bytes(&SEED);
        let mut h = header(4096);
        let sig = sk.sign(OtaHeader::signed_bytes(&h.encode()));
        h.signature = sig.to_bytes();
        let raw = h.encode();
        let key = sk.verifying_key().to_bytes();
        assert_eq!(key, LocalIdentity::from_seed(&SEED).identity().pub_key);
        assert_eq!(sig_check(&raw, key), Ok(()));
        assert_eq!(raw, signed(header(4096)).0);
    }

    #[test]
    fn app_prefix() {
        let mut p = [0u8; APP_PREFIX_LEN];
        p[0] = 0xE9;
        p[12] = 0x09;
        p[13] = 0x00;
        assert_eq!(check_app_prefix(&p), Ok(()));

        let mut bad_magic = p;
        bad_magic[0] = 0xE8;
        assert_eq!(check_app_prefix(&bad_magic), Err(HeaderError::NotAppImage));

        // Chip id stored big-endian, or another chip (ESP32 = 0, ESP32-C3 = 5).
        for (lo, hi) in [(0x00, 0x09), (0x00, 0x00), (0x05, 0x00), (0x09, 0x01)] {
            let mut bad = p;
            bad[12] = lo;
            bad[13] = hi;
            assert_eq!(check_app_prefix(&bad), Err(HeaderError::NotAppImage));
        }
        assert_eq!(
            check_app_prefix(&[0; APP_PREFIX_LEN]),
            Err(HeaderError::NotAppImage)
        );
    }

    #[test]
    fn error_display() {
        assert_eq!(HeaderError::BadSignature.to_string(), "bad signature");
        assert_eq!(HeaderError::Board.to_string(), "wrong board");
    }

    #[test]
    fn key_marker() {
        assert_eq!(&KEY_MARKER, b"EMOTAPK1");
        assert_eq!(KEY_BLOCK_LEN, KEY_MARKER.len() + 32 + 1);
    }

    #[test]
    fn check_header_role_is_exact_and_after_board() {
        let h = header(1000);
        assert_eq!(check_header(&h, BOARD, ROLE, 1000, SLOT), Ok(()));
        for other in ["repeate", "repeaterx", "Repeater", "companion", "", " "] {
            assert_eq!(
                check_header(&h, BOARD, other, 1000, SLOT),
                Err(HeaderError::Role),
                "{other:?}"
            );
        }
        let mut tail = h;
        tail.role[15] = b'x';
        assert_eq!(
            check_header(&tail, BOARD, ROLE, 1000, SLOT),
            Err(HeaderError::Role)
        );
        let mut empty = h;
        empty.role = [0; TEXT_LEN];
        assert_eq!(
            check_header(&empty, BOARD, "", 1000, SLOT),
            Err(HeaderError::Role)
        );
        // Board is checked first, then role, then the lengths.
        assert_eq!(
            check_header(&h, "rak3112", "companion", 1000, SLOT),
            Err(HeaderError::Board)
        );
        assert_eq!(
            check_header(&header(SLOT + 1), BOARD, "companion", 0, SLOT),
            Err(HeaderError::Role)
        );
        assert_eq!(HeaderError::Role.to_string(), "wrong role");
    }

    /// A key block: marker, key, flavour.
    fn block(key: [u8; 32], flavour: u8) -> std::vec::Vec<u8> {
        let mut b = KEY_MARKER.to_vec();
        b.extend_from_slice(&key);
        b.push(flavour);
        b
    }

    #[test]
    fn key_block_found() {
        let key: [u8; 32] = core::array::from_fn(|i| 0x40 + i as u8);
        let mut image = std::vec![0xAAu8; 100];
        image.extend(block(key, FLAVOUR_RELEASE));
        image.extend([0x55; 50]);
        assert_eq!(find_key_block(&image), Ok((key, FLAVOUR_RELEASE)));

        // Bench flavour, dev (all-zero) key, block at the very start and at the very end.
        assert_eq!(
            find_key_block(&block([0; 32], FLAVOUR_BENCH)),
            Ok(([0; 32], FLAVOUR_BENCH))
        );
        let mut at_end = std::vec![1u8; 7];
        at_end.extend(block(key, FLAVOUR_BENCH));
        assert_eq!(find_key_block(&at_end), Ok((key, FLAVOUR_BENCH)));
    }

    #[test]
    fn key_block_errors() {
        let key = [3u8; 32];
        assert_eq!(find_key_block(&[]), Err(KeyBlockError::Missing));
        assert_eq!(find_key_block(b"EMOTAPK"), Err(KeyBlockError::Missing));
        assert_eq!(find_key_block(&[0; 1000]), Err(KeyBlockError::Missing));

        let mut two = block(key, FLAVOUR_RELEASE);
        two.extend(block(key, FLAVOUR_RELEASE));
        assert_eq!(find_key_block(&two), Err(KeyBlockError::Multiple));
        // A second marker inside the key bytes also counts.
        let mut inner = block(key, FLAVOUR_RELEASE);
        inner[8..16].copy_from_slice(&KEY_MARKER);
        assert_eq!(find_key_block(&inner), Err(KeyBlockError::Multiple));

        let full = block(key, FLAVOUR_RELEASE);
        for cut in KEY_MARKER.len()..KEY_BLOCK_LEN {
            assert_eq!(
                find_key_block(&full[..cut]),
                Err(KeyBlockError::Truncated),
                "cut {cut}"
            );
        }

        for flavour in [2u8, 0x7F, 0xFF] {
            assert_eq!(
                find_key_block(&block(key, flavour)),
                Err(KeyBlockError::Flavour)
            );
        }
        assert_eq!(
            KeyBlockError::Multiple.to_string(),
            "more than one OTA key block in the image"
        );
    }

    /// The signed bytes start with the context `MAGIC || FORMAT`: the same body signed without it
    /// (as another protocol would sign it) does not verify.
    #[test]
    fn signature_context_is_magic_and_format() {
        let (raw, key) = signed(header(4096));
        assert_eq!(&raw[..10], b"EMBEROTA\x01\x00");
        let id = LocalIdentity::from_seed(&SEED);
        let mut h = OtaHeader::parse(&raw).unwrap();
        h.signature = id.sign(&raw[10..SIGNED_LEN]);
        assert_eq!(sig_check(&h.encode(), key), Err(HeaderError::BadSignature));
    }
}
