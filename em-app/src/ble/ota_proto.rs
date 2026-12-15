//! The Bluetooth update service's bytes: UUIDs, lengths, the control operations and their ATT
//! errors, and the INFO, STATE and CHECK values. Little-endian throughout; text fields are 16
//! bytes of ASCII, NUL-padded.
//!
//! The service sits after NUS (and after DFU when that is built in), so handles 1 to 26 do not
//! move. It is not advertised: a client finds it by connecting to the NUS device.
//!
//! The flasher page decodes the same bytes; `tests/data/ble_ota_vectors.json` holds the shared
//! golden vectors.

/// The service UUID.
pub const SERVICE_UUID: &str = "e1f40001-6d2b-4c51-8f0e-3a9b7c5d2e10";
/// INFO (read): what the device is and whether it takes an update now.
pub const INFO_UUID: &str = "e1f40002-6d2b-4c51-8f0e-3a9b7c5d2e10";
/// CTRL (write with response): the header and the session's operations.
pub const CTRL_UUID: &str = "e1f40003-6d2b-4c51-8f0e-3a9b7c5d2e10";
/// DATA (write without response): the image.
pub const DATA_UUID: &str = "e1f40004-6d2b-4c51-8f0e-3a9b7c5d2e10";
/// STATUS (read, notify): STATE and CHECK messages.
pub const STATUS_UUID: &str = "e1f40005-6d2b-4c51-8f0e-3a9b7c5d2e10";

/// The protocol version INFO reports.
pub const PROTO: u8 = 1;
/// Bytes of INFO.
pub const INFO_LEN: usize = 100;
/// Bytes of a STATUS message.
pub const STATUS_LEN: usize = 20;
/// Bytes of a package header.
pub const HEADER_LEN: usize = 160;
/// Bytes of a text field.
pub const TEXT_LEN: usize = 16;
/// Bytes of the OTA public key.
pub const KEY_LEN: usize = 32;
/// The largest credit window: image bytes the device holds before it has written them. A link
/// gets less when its chunks are small (INFO's `window`).
pub const WINDOW: u32 = 8192;
/// Bytes of a DATA write before its payload (the offset).
pub const DATA_HEADER_LEN: usize = 4;
/// Largest CTRL write: HEADER_PUT with the whole header.
pub const CTRL_MAX: usize = 2 + HEADER_LEN;
/// Largest DATA write: offset and the largest chunk.
pub const DATA_MAX: usize = DATA_HEADER_LEN + max_chunk(u16::MAX) as usize;
/// STATE's `left_s` when there is no countdown.
pub const LEFT_NONE: u16 = 0xFFFF;

/// The largest image chunk for an ATT MTU: `min(att_mtu, 247) - 7` (ATT write command header 3,
/// offset 4). 0 below the minimum.
pub const fn max_chunk(att_mtu: u16) -> u16 {
    let m = if att_mtu < 247 { att_mtu } else { 247 };
    m.saturating_sub(7)
}

/// CTRL operations.
pub mod op {
    /// `[01][off u8][data]`: part of the header.
    pub const HEADER_PUT: u8 = 0x01;
    /// `[02][file_len u32]`: check the header (answered by a CHECK message).
    pub const CHECK: u8 = 0x02;
    /// `[03][file_len u32]`: start a session (answered by a STATE message).
    pub const BEGIN: u8 = 0x03;
    /// `[04][session u32]`: cancel this link's session.
    pub const CANCEL: u8 = 0x04;
}

/// INFO byte 1.
pub mod info_flags {
    /// The live or the saved passkey is the default 123456.
    pub const PIN_DEFAULT: u8 = 1 << 0;
    /// The store holds this peer's bond and it is trusted for updates.
    pub const BONDED: u8 = 1 << 1;
    /// A BEGIN would be taken now.
    pub const ACCEPTING: u8 = 1 << 2;
    /// The build has an OTA key.
    pub const HAS_KEY: u8 = 1 << 3;
    /// The running image is on trial.
    pub const UNCONFIRMED: u8 = 1 << 4;
    /// Bluetooth uploads are locked.
    pub const BLE_LOCKED: u8 = 1 << 5;
    /// An update runs, or an image is staged or installed.
    pub const BUSY: u8 = 1 << 6;
    /// A new passkey is saved but the stack still runs with the default.
    pub const PIN_RESTART: u8 = 1 << 7;
}

/// INFO byte 3.
pub mod info_flags2 {
    /// The store holds this peer's bond (trusted or not).
    pub const BOND_STORED: u8 = 1 << 0;
}

/// STATUS message kinds (byte 0).
pub mod kind {
    /// STATE.
    pub const STATE: u8 = 0x01;
    /// CHECK.
    pub const CHECK: u8 = 0x02;
}

/// STATE's states.
pub mod state {
    /// Nothing runs.
    pub const IDLE: u8 = 0;
    /// A header is being checked.
    pub const CHECKING: u8 = 1;
    /// The image is coming in.
    pub const RECEIVING: u8 = 2;
    /// The image is being verified.
    pub const VERIFYING: u8 = 3;
    /// Staged, waiting for the user's choice on the device.
    pub const AWAIT_DECISION: u8 = 4;
    /// Installed; it runs after the restart.
    pub const ACTIVATED: u8 = 5;
    /// The last update failed.
    pub const FAILED: u8 = 6;
}

/// STATE byte 3.
pub mod state_flags {
    /// This peer owns the session or the staged image.
    pub const MINE: u8 = 1 << 0;
    /// This peer's BEGIN was refused (the reason is in byte 2).
    pub const REFUSED: u8 = 1 << 1;
    /// The staged image needs the typed confirmation on the device.
    pub const CUSTOM: u8 = 1 << 2;
    /// The device restarts now.
    pub const RESTARTING: u8 = 1 << 3;
    /// An update runs, or an image is staged or installed.
    pub const BUSY: u8 = 1 << 4;
}

/// STATE's sources.
pub mod source {
    /// None.
    pub const NONE: u8 = 0;
    /// The device's web page.
    pub const WEB: u8 = 1;
    /// A URL the device fetched.
    pub const URL: u8 = 2;
    /// Bluetooth.
    pub const BLE: u8 = 3;
}

/// The reason codes of STATE and CHECK.
pub mod reason {
    /// None.
    pub const NONE: u8 = 0;
    /// Not a package, or a bad header.
    pub const HEADER: u8 = 1;
    /// For another board.
    pub const BOARD: u8 = 2;
    /// For another role.
    pub const ROLE: u8 = 3;
    /// Larger than the slot.
    pub const TOO_LARGE: u8 = 4;
    /// The signature does not verify.
    pub const SIGNATURE: u8 = 5;
    /// The image does not match its hash.
    pub const HASH: u8 = 6;
    /// Flash failed.
    pub const FLASH: u8 = 7;
    /// Another update runs.
    pub const BUSY: u8 = 8;
    /// Cancelled.
    pub const CANCELLED: u8 = 9;
    /// No decision in time, a stall or the overall limit.
    pub const TIMEOUT: u8 = 10;
    /// Declined on the device.
    pub const DECLINED: u8 = 11;
    /// The running image is on trial.
    pub const UNCONFIRMED: u8 = 12;
    /// The passkey is the default.
    pub const PIN_DEFAULT: u8 = 13;
    /// Bluetooth uploads are locked.
    pub const LOCKED: u8 = 14;
    /// The store holds no bond for this peer.
    pub const NOT_BONDED: u8 = 15;
    /// The peer broke the protocol.
    pub const PROTOCOL: u8 = 16;
    /// The link went.
    pub const LINK_LOST: u8 = 17;
    /// Anything else.
    pub const OTHER: u8 = 18;
    /// Bonded, but not trusted for updates: pair again.
    pub const NOT_TRUSTED: u8 = 19;
    /// A new passkey is saved: restart the device.
    pub const PIN_RESTART: u8 = 20;
}

/// CHECK's trust codes.
pub mod trust {
    /// Signed with this build's key.
    pub const SIGNED: u8 = 0;
    /// Signed with another key.
    pub const FOREIGN: u8 = 1;
    /// Not signed.
    pub const UNSIGNED: u8 = 2;
}

/// CHECK's version comparisons.
pub mod newer {
    /// Older than the running image.
    pub const OLDER: u8 = 0xFF;
    /// The same version.
    pub const SAME: u8 = 0;
    /// Newer.
    pub const NEWER: u8 = 1;
    /// Not comparable.
    pub const UNKNOWN: u8 = 0x80;
}

/// Why a CTRL write is refused: the ATT application error the client gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CtrlError {
    /// 0x80: not an operation.
    UnknownOp,
    /// 0x81: a length or offset outside the rules.
    BadLength,
    /// 0x82: CHECK or BEGIN before the whole header arrived.
    HeaderIncomplete,
    /// 0x83: CANCEL of a session this link does not own.
    NotThisSession,
    /// 0x84: not in this state.
    NotNow,
}

impl CtrlError {
    /// The ATT error code.
    pub const fn att_code(self) -> u8 {
        match self {
            Self::UnknownOp => 0x80,
            Self::BadLength => 0x81,
            Self::HeaderIncomplete => 0x82,
            Self::NotThisSession => 0x83,
            Self::NotNow => 0x84,
        }
    }

    /// The error for an ATT code.
    pub const fn from_att_code(code: u8) -> Option<Self> {
        Some(match code {
            0x80 => Self::UnknownOp,
            0x81 => Self::BadLength,
            0x82 => Self::HeaderIncomplete,
            0x83 => Self::NotThisSession,
            0x84 => Self::NotNow,
            _ => return None,
        })
    }
}

/// One CTRL write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ctrl<'a> {
    /// Part of the header at `off`.
    HeaderPut {
        /// Where it goes in the header.
        off: u8,
        /// The bytes (at least one).
        data: &'a [u8],
    },
    /// Check the header for a package of `file_len` bytes.
    Check {
        /// The whole package's length.
        file_len: u32,
    },
    /// Start a session for a package of `file_len` bytes.
    Begin {
        /// The whole package's length.
        file_len: u32,
    },
    /// Cancel session `session`.
    Cancel {
        /// The session id from STATE.
        session: u32,
    },
}

fn le32(b: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(b.try_into().ok()?))
}

impl<'a> Ctrl<'a> {
    /// Reads a CTRL write. Only the shape is checked here; the header offset rules are the
    /// session's.
    ///
    /// # Errors
    ///
    /// [`CtrlError::UnknownOp`] for an empty write or another first byte,
    /// [`CtrlError::BadLength`] for a write of the wrong length (a HEADER_PUT without data,
    /// another operation not exactly five bytes).
    pub fn parse(d: &'a [u8]) -> Result<Self, CtrlError> {
        let (&opcode, rest) = d.split_first().ok_or(CtrlError::UnknownOp)?;
        match opcode {
            op::HEADER_PUT => match rest.split_first() {
                Some((&off, data)) if !data.is_empty() && data.len() <= HEADER_LEN => {
                    Ok(Self::HeaderPut { off, data })
                }
                _ => Err(CtrlError::BadLength),
            },
            op::CHECK | op::BEGIN | op::CANCEL => {
                let v = le32(rest).ok_or(CtrlError::BadLength)?;
                Ok(match opcode {
                    op::CHECK => Self::Check { file_len: v },
                    op::BEGIN => Self::Begin { file_len: v },
                    _ => Self::Cancel { session: v },
                })
            }
            _ => Err(CtrlError::UnknownOp),
        }
    }

    /// Writes the operation into `out`; its length, or `None` when it does not fit.
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        let (opcode, v) = match *self {
            Self::HeaderPut { off, data } => {
                let n = 2 + data.len();
                let o = out.get_mut(..n)?;
                o[0] = op::HEADER_PUT;
                o[1] = off;
                o[2..].copy_from_slice(data);
                return Some(n);
            }
            Self::Check { file_len } => (op::CHECK, file_len),
            Self::Begin { file_len } => (op::BEGIN, file_len),
            Self::Cancel { session } => (op::CANCEL, session),
        };
        let o = out.get_mut(..5)?;
        o[0] = opcode;
        o[1..].copy_from_slice(&v.to_le_bytes());
        Some(5)
    }
}

/// Reads a DATA write: the image offset and the payload. `None` when it is shorter than the
/// offset (an empty payload is the session's to refuse).
pub fn parse_data(d: &[u8]) -> Option<(u32, &[u8])> {
    let (off, payload) = d.split_at_checked(DATA_HEADER_LEN)?;
    Some((le32(off)?, payload))
}

/// A version as the protocol carries it: bare (`1.19.0.2`), as INFO's own. A package header
/// carries the display form (`v1.19.0.2`); its one leading `v` before a digit is dropped.
pub fn bare_version(s: &str) -> &str {
    match s.strip_prefix('v') {
        Some(rest) if rest.starts_with(|c: char| c.is_ascii_digit()) => rest,
        _ => s,
    }
}

/// A text field: ASCII, cut to 16 bytes, NUL-padded; any other byte becomes `?`.
pub fn text16(s: &str) -> [u8; TEXT_LEN] {
    let mut out = [0u8; TEXT_LEN];
    for (o, b) in out.iter_mut().zip(s.bytes()) {
        *o = if b.is_ascii() && b != 0 { b } else { b'?' };
    }
    out
}

/// A text field's text: up to the first NUL.
pub fn text_of(f: &[u8; TEXT_LEN]) -> &[u8] {
    let end = f.iter().position(|&b| b == 0).unwrap_or(TEXT_LEN);
    &f[..end]
}

fn put16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn get16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn get32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn field<const N: usize>(b: &[u8], at: usize) -> [u8; N] {
    let mut f = [0u8; N];
    f.copy_from_slice(&b[at..at + N]);
    f
}

/// INFO: never carries the passkey.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Info {
    /// [`info_flags`].
    pub flags: u8,
    /// The reason a BEGIN would get now (0: none).
    pub refuse: u8,
    /// [`info_flags2`].
    pub flags2: u8,
    /// The link's ATT MTU.
    pub att_mtu: u16,
    /// The largest image chunk ([`max_chunk`]).
    pub max_chunk: u16,
    /// The link's credit window: at most [`WINDOW`], less for a small ATT MTU.
    pub window: u32,
    /// The largest image the slot takes.
    pub slot_max: u32,
    /// Seconds the running image has left to be confirmed (0: confirmed).
    pub unconfirmed_s: u16,
    /// The board.
    pub board: [u8; TEXT_LEN],
    /// The role.
    pub role: [u8; TEXT_LEN],
    /// The running version.
    pub version: [u8; TEXT_LEN],
    /// The build's OTA public key (all zero without one).
    pub ota_pubkey: [u8; KEY_LEN],
}

impl Info {
    /// The bytes.
    pub fn encode(&self) -> [u8; INFO_LEN] {
        let mut b = [0u8; INFO_LEN];
        b[0] = PROTO;
        b[1] = self.flags;
        b[2] = self.refuse;
        b[3] = self.flags2;
        put16(&mut b, 4, self.att_mtu);
        put16(&mut b, 6, self.max_chunk);
        put32(&mut b, 8, self.window);
        put32(&mut b, 12, self.slot_max);
        put16(&mut b, 16, self.unconfirmed_s);
        b[20..36].copy_from_slice(&self.board);
        b[36..52].copy_from_slice(&self.role);
        b[52..68].copy_from_slice(&self.version);
        b[68..100].copy_from_slice(&self.ota_pubkey);
        b
    }

    /// Reads INFO; `None` for another length or protocol version.
    pub fn decode(b: &[u8]) -> Option<Self> {
        if b.len() != INFO_LEN || b[0] != PROTO {
            return None;
        }
        Some(Self {
            flags: b[1],
            refuse: b[2],
            flags2: b[3],
            att_mtu: get16(b, 4),
            max_chunk: get16(b, 6),
            window: get32(b, 8),
            slot_max: get32(b, 12),
            unconfirmed_s: get16(b, 16),
            board: field(b, 20),
            role: field(b, 36),
            version: field(b, 52),
            ota_pubkey: field(b, 68),
        })
    }
}

/// STATUS kind 1, STATE.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct State {
    /// [`state`].
    pub state: u8,
    /// [`reason`].
    pub reason: u8,
    /// [`state_flags`].
    pub flags: u8,
    /// The session id.
    pub session: u32,
    /// Image bytes the device has taken.
    pub acked: u32,
    /// Image bytes in all.
    pub total: u32,
    /// Seconds left to decide ([`LEFT_NONE`]: no countdown).
    pub left_s: u16,
    /// [`source`].
    pub source: u8,
}

impl Default for State {
    fn default() -> Self {
        Self {
            state: state::IDLE,
            reason: reason::NONE,
            flags: 0,
            session: 0,
            acked: 0,
            total: 0,
            left_s: LEFT_NONE,
            source: source::NONE,
        }
    }
}

impl State {
    /// The bytes.
    pub fn encode(&self) -> [u8; STATUS_LEN] {
        let mut b = [0u8; STATUS_LEN];
        b[0] = kind::STATE;
        b[1] = self.state;
        b[2] = self.reason;
        b[3] = self.flags;
        put32(&mut b, 4, self.session);
        put32(&mut b, 8, self.acked);
        put32(&mut b, 12, self.total);
        put16(&mut b, 16, self.left_s);
        b[18] = self.source;
        b
    }

    /// Reads STATE; `None` for another kind or length.
    pub fn decode(b: &[u8]) -> Option<Self> {
        if b.len() != STATUS_LEN || b[0] != kind::STATE {
            return None;
        }
        Some(Self {
            state: b[1],
            reason: b[2],
            flags: b[3],
            session: get32(b, 4),
            acked: get32(b, 8),
            total: get32(b, 12),
            left_s: get16(b, 16),
            source: b[18],
        })
    }
}

/// STATUS kind 2, CHECK: a header's verdict.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Check {
    /// [`reason`] (0: the package fits).
    pub reason: u8,
    /// [`trust`].
    pub trust: u8,
    /// [`newer`].
    pub newer: u8,
    /// The package's version.
    pub version: [u8; TEXT_LEN],
}

impl Check {
    /// The bytes.
    pub fn encode(&self) -> [u8; STATUS_LEN] {
        let mut b = [0u8; STATUS_LEN];
        b[0] = kind::CHECK;
        b[1] = self.reason;
        b[2] = self.trust;
        b[3] = self.newer;
        b[4..20].copy_from_slice(&self.version);
        b
    }

    /// Reads CHECK; `None` for another kind or length.
    pub fn decode(b: &[u8]) -> Option<Self> {
        if b.len() != STATUS_LEN || b[0] != kind::CHECK {
            return None;
        }
        Some(Self {
            reason: b[1],
            trust: b[2],
            newer: b[3],
            version: field(b, 4),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_follow_the_mtu() {
        assert_eq!(max_chunk(23), 16);
        assert_eq!(max_chunk(247), 240);
        assert_eq!(max_chunk(512), 240);
        assert_eq!(max_chunk(7), 0);
        assert_eq!(max_chunk(0), 0);
        assert_eq!(DATA_MAX, 244);
        assert_eq!(CTRL_MAX, 162);
    }

    #[test]
    fn ctrl_shapes() {
        assert_eq!(Ctrl::parse(&[]), Err(CtrlError::UnknownOp));
        assert_eq!(Ctrl::parse(&[0]), Err(CtrlError::UnknownOp));
        assert_eq!(Ctrl::parse(&[5, 0, 0, 0, 0]), Err(CtrlError::UnknownOp));
        assert_eq!(Ctrl::parse(&[0xFF]), Err(CtrlError::UnknownOp));
        assert_eq!(Ctrl::parse(&[1]), Err(CtrlError::BadLength));
        assert_eq!(Ctrl::parse(&[1, 0]), Err(CtrlError::BadLength));
        assert_eq!(
            Ctrl::parse(&[1, 9, 7]),
            Ok(Ctrl::HeaderPut { off: 9, data: &[7] })
        );
        let mut long = [0u8; 2 + HEADER_LEN + 1];
        long[0] = 1;
        assert_eq!(Ctrl::parse(&long), Err(CtrlError::BadLength));
        assert!(Ctrl::parse(&long[..CTRL_MAX]).is_ok());
        for opcode in [2u8, 3, 4] {
            assert_eq!(Ctrl::parse(&[opcode]), Err(CtrlError::BadLength));
            assert_eq!(Ctrl::parse(&[opcode, 1, 2, 3]), Err(CtrlError::BadLength));
            assert_eq!(
                Ctrl::parse(&[opcode, 1, 2, 3, 4, 5]),
                Err(CtrlError::BadLength)
            );
        }
        assert_eq!(
            Ctrl::parse(&[2, 0x78, 0x56, 0x34, 0x12]),
            Ok(Ctrl::Check {
                file_len: 0x1234_5678
            })
        );
        assert_eq!(
            Ctrl::parse(&[3, 0xFF, 0xFF, 0xFF, 0xFF]),
            Ok(Ctrl::Begin { file_len: u32::MAX })
        );
        assert_eq!(
            Ctrl::parse(&[4, 1, 0, 0, 0]),
            Ok(Ctrl::Cancel { session: 1 })
        );
    }

    #[test]
    fn ctrl_round_trips_and_refuses_a_short_buffer() {
        let data = [1u8, 2, 3];
        for c in [
            Ctrl::HeaderPut {
                off: 0,
                data: &data,
            },
            Ctrl::Check { file_len: 7 },
            Ctrl::Begin { file_len: 1 << 20 },
            Ctrl::Cancel { session: 42 },
        ] {
            let mut b = [0u8; CTRL_MAX];
            let n = c.encode(&mut b).expect("fits");
            assert_eq!(Ctrl::parse(&b[..n]), Ok(c));
            assert_eq!(c.encode(&mut b[..n - 1]), None);
        }
    }

    #[test]
    fn att_codes_round_trip() {
        for e in [
            CtrlError::UnknownOp,
            CtrlError::BadLength,
            CtrlError::HeaderIncomplete,
            CtrlError::NotThisSession,
            CtrlError::NotNow,
        ] {
            assert_eq!(CtrlError::from_att_code(e.att_code()), Some(e));
        }
        assert_eq!(CtrlError::from_att_code(0x7F), None);
        assert_eq!(CtrlError::from_att_code(0x85), None);
    }

    #[test]
    fn data_needs_its_offset() {
        assert_eq!(parse_data(&[]), None);
        assert_eq!(parse_data(&[1, 2, 3]), None);
        assert_eq!(parse_data(&[1, 0, 0, 0]), Some((1, &[][..])));
        assert_eq!(parse_data(&[0, 1, 0, 0, 9, 8]), Some((256, &[9u8, 8][..])));
    }

    #[test]
    fn versions_go_bare() {
        assert_eq!(bare_version("v1.19.0.2"), "1.19.0.2");
        assert_eq!(bare_version("1.19.0.2"), "1.19.0.2");
        // Only a `v` before a digit, and only one.
        assert_eq!(bare_version("vv1.2"), "vv1.2");
        assert_eq!(bare_version("very"), "very");
        assert_eq!(bare_version("v"), "v");
        assert_eq!(bare_version(""), "");
        assert_eq!(bare_version("V1.2"), "V1.2");
    }

    #[test]
    fn text_is_ascii_cut_and_padded() {
        assert_eq!(&text16("tdeck"), b"tdeck\0\0\0\0\0\0\0\0\0\0\0");
        assert_eq!(&text16("0123456789abcdefXYZ"), b"0123456789abcdef");
        assert_eq!(&text16("é"), b"??\0\0\0\0\0\0\0\0\0\0\0\0\0\0");
        assert_eq!(&text16("a\0b"), b"a?b\0\0\0\0\0\0\0\0\0\0\0\0\0");
        assert_eq!(text_of(&text16("1.19.0.9")), b"1.19.0.9");
        assert_eq!(text_of(&text16("0123456789abcdef")), b"0123456789abcdef");
    }

    #[test]
    fn values_round_trip_and_refuse_other_shapes() {
        let i = Info {
            flags: 0xA5,
            refuse: 14,
            flags2: 1,
            att_mtu: 247,
            max_chunk: 240,
            window: WINDOW,
            slot_max: 0x30_0000,
            unconfirmed_s: 300,
            board: text16("lilygo-tdeck"),
            role: text16("companion"),
            version: text16("1.19.0.9"),
            ota_pubkey: [7; 32],
        };
        let b = i.encode();
        assert_eq!(Info::decode(&b), Some(i));
        assert_eq!(Info::decode(&b[..99]), None);
        let mut other = b;
        other[0] = 2;
        assert_eq!(Info::decode(&other), None);

        let s = State {
            state: state::RECEIVING,
            reason: 0,
            flags: state_flags::MINE | state_flags::BUSY,
            session: 9,
            acked: 4096,
            total: 1 << 20,
            left_s: LEFT_NONE,
            source: source::BLE,
        };
        let b = s.encode();
        assert_eq!(b[19], 0);
        assert_eq!(State::decode(&b), Some(s));
        assert_eq!(Check::decode(&b), None);
        assert_eq!(State::decode(&b[..19]), None);
        let c = Check {
            reason: reason::SIGNATURE,
            trust: trust::FOREIGN,
            newer: newer::UNKNOWN,
            version: text16("2.0"),
        };
        let b = c.encode();
        assert_eq!(Check::decode(&b), Some(c));
        assert_eq!(State::decode(&b), None);
        assert_eq!(State::default().encode()[16..18], [0xFF, 0xFF]);
    }

    mod vectors {
        use super::*;
        use serde_json::Value;
        use std::vec::Vec;

        const JSON: &str = include_str!("../../tests/data/ble_ota_vectors.json");

        fn all() -> Value {
            serde_json::from_str(JSON).expect("the vectors are JSON")
        }

        fn hex(s: &str) -> Vec<u8> {
            assert!(s.len().is_multiple_of(2), "hex {s}");
            (0..s.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex digit"))
                .collect()
        }

        fn u(v: &Value, k: &str) -> u64 {
            v[k].as_u64().unwrap_or_else(|| panic!("{k} in {v}"))
        }

        fn s<'a>(v: &'a Value, k: &str) -> &'a str {
            v[k].as_str().unwrap_or_else(|| panic!("{k} in {v}"))
        }

        fn rows<'a>(v: &'a Value, k: &str) -> &'a Vec<Value> {
            let r = v[k].as_array().unwrap_or_else(|| panic!("{k}"));
            assert!(!r.is_empty(), "{k} has vectors");
            r
        }

        fn n8(v: &Value, k: &str) -> u8 {
            u8::try_from(u(v, k)).expect("a byte")
        }

        fn n16(v: &Value, k: &str) -> u16 {
            u16::try_from(u(v, k)).expect("a u16")
        }

        fn n32(v: &Value, k: &str) -> u32 {
            u32::try_from(u(v, k)).expect("a u32")
        }

        #[test]
        fn the_names_and_numbers_match() {
            let v = all();
            let id = &v["uuids"];
            assert_eq!(s(id, "service"), SERVICE_UUID);
            assert_eq!(s(id, "info"), INFO_UUID);
            assert_eq!(s(id, "ctrl"), CTRL_UUID);
            assert_eq!(s(id, "data"), DATA_UUID);
            assert_eq!(s(id, "status"), STATUS_UUID);
            let c = &v["constants"];
            assert_eq!(n8(c, "proto"), PROTO);
            assert_eq!(u(c, "info_len"), INFO_LEN as u64);
            assert_eq!(u(c, "status_len"), STATUS_LEN as u64);
            assert_eq!(u(c, "header_len"), HEADER_LEN as u64);
            assert_eq!(n32(c, "window"), WINDOW);
            assert_eq!(n16(c, "left_none"), LEFT_NONE);
            let e = &v["att_errors"];
            for (k, err) in [
                ("unknown_op", CtrlError::UnknownOp),
                ("bad_length", CtrlError::BadLength),
                ("header_incomplete", CtrlError::HeaderIncomplete),
                ("not_this_session", CtrlError::NotThisSession),
                ("not_now", CtrlError::NotNow),
            ] {
                assert_eq!(n8(e, k), err.att_code(), "{k}");
            }
            let r = &v["reasons"];
            let ours = [
                ("header", reason::HEADER),
                ("board", reason::BOARD),
                ("role", reason::ROLE),
                ("too_large", reason::TOO_LARGE),
                ("signature", reason::SIGNATURE),
                ("hash", reason::HASH),
                ("flash", reason::FLASH),
                ("busy", reason::BUSY),
                ("cancelled", reason::CANCELLED),
                ("timeout", reason::TIMEOUT),
                ("declined", reason::DECLINED),
                ("unconfirmed", reason::UNCONFIRMED),
                ("pin_default", reason::PIN_DEFAULT),
                ("locked", reason::LOCKED),
                ("not_bonded", reason::NOT_BONDED),
                ("protocol", reason::PROTOCOL),
                ("link_lost", reason::LINK_LOST),
                ("other", reason::OTHER),
                ("not_trusted", reason::NOT_TRUSTED),
                ("pin_restart", reason::PIN_RESTART),
            ];
            assert_eq!(r.as_object().map(|o| o.len()), Some(ours.len()));
            for (k, code) in ours {
                assert_eq!(n8(r, k), code, "{k}");
            }
            let f = &v["info_flags"];
            for (k, bit) in [
                ("pin_default", info_flags::PIN_DEFAULT),
                ("bonded", info_flags::BONDED),
                ("accepting", info_flags::ACCEPTING),
                ("has_key", info_flags::HAS_KEY),
                ("unconfirmed", info_flags::UNCONFIRMED),
                ("ble_locked", info_flags::BLE_LOCKED),
                ("busy", info_flags::BUSY),
                ("pin_restart", info_flags::PIN_RESTART),
            ] {
                assert_eq!(n8(f, k), bit, "{k}");
            }
            assert_eq!(
                n8(&v["info_flags2"], "bond_stored"),
                info_flags2::BOND_STORED
            );
            let st = &v["states"];
            for (k, code) in [
                ("idle", state::IDLE),
                ("checking", state::CHECKING),
                ("receiving", state::RECEIVING),
                ("verifying", state::VERIFYING),
                ("await_decision", state::AWAIT_DECISION),
                ("activated", state::ACTIVATED),
                ("failed", state::FAILED),
            ] {
                assert_eq!(n8(st, k), code, "{k}");
            }
            let sf = &v["state_flags"];
            for (k, bit) in [
                ("mine", state_flags::MINE),
                ("refused", state_flags::REFUSED),
                ("custom", state_flags::CUSTOM),
                ("restarting", state_flags::RESTARTING),
                ("busy", state_flags::BUSY),
            ] {
                assert_eq!(n8(sf, k), bit, "{k}");
            }
            let so = &v["sources"];
            for (k, code) in [
                ("none", source::NONE),
                ("web", source::WEB),
                ("url", source::URL),
                ("ble", source::BLE),
            ] {
                assert_eq!(n8(so, k), code, "{k}");
            }
            let t = &v["trust"];
            assert_eq!(n8(t, "signed"), trust::SIGNED);
            assert_eq!(n8(t, "foreign"), trust::FOREIGN);
            assert_eq!(n8(t, "unsigned"), trust::UNSIGNED);
            let n = &v["newer"];
            assert_eq!(n8(n, "newer"), newer::NEWER);
            assert_eq!(n8(n, "same"), newer::SAME);
            assert_eq!(n8(n, "older"), newer::OLDER);
            assert_eq!(n8(n, "unknown"), newer::UNKNOWN);
            for r in rows(&v, "max_chunk") {
                assert_eq!(max_chunk(n16(r, "att_mtu")), n16(r, "max_chunk"), "{r}");
            }
        }

        #[test]
        fn info_vectors() {
            for r in rows(&all(), "info") {
                let f = &r["fields"];
                let key: [u8; 32] = hex(s(f, "ota_pubkey")).try_into().expect("32 bytes");
                let i = Info {
                    flags: n8(f, "flags"),
                    refuse: n8(f, "refuse"),
                    flags2: n8(f, "flags2"),
                    att_mtu: n16(f, "att_mtu"),
                    max_chunk: n16(f, "max_chunk"),
                    window: n32(f, "window"),
                    slot_max: n32(f, "slot_max"),
                    unconfirmed_s: n16(f, "unconfirmed_s"),
                    board: text16(s(f, "board")),
                    role: text16(s(f, "role")),
                    version: text16(s(f, "version")),
                    ota_pubkey: key,
                };
                let bytes = hex(s(r, "hex"));
                assert_eq!(i.encode().as_slice(), bytes.as_slice(), "{}", s(r, "name"));
                assert_eq!(Info::decode(&bytes), Some(i), "{}", s(r, "name"));
                assert_eq!(text_of(&i.version), s(f, "version").as_bytes());
            }
        }

        #[test]
        fn state_vectors() {
            for r in rows(&all(), "state") {
                let f = &r["fields"];
                let st = State {
                    state: n8(f, "state"),
                    reason: n8(f, "reason"),
                    flags: n8(f, "flags"),
                    session: n32(f, "session"),
                    acked: n32(f, "acked"),
                    total: n32(f, "total"),
                    left_s: n16(f, "left_s"),
                    source: n8(f, "source"),
                };
                let bytes = hex(s(r, "hex"));
                assert_eq!(st.encode().as_slice(), bytes.as_slice(), "{}", s(r, "name"));
                assert_eq!(State::decode(&bytes), Some(st), "{}", s(r, "name"));
            }
        }

        #[test]
        fn check_vectors() {
            for r in rows(&all(), "check") {
                let f = &r["fields"];
                let c = Check {
                    reason: n8(f, "reason"),
                    trust: n8(f, "trust"),
                    newer: n8(f, "newer"),
                    version: text16(s(f, "version")),
                };
                let bytes = hex(s(r, "hex"));
                assert_eq!(c.encode().as_slice(), bytes.as_slice(), "{}", s(r, "name"));
                assert_eq!(Check::decode(&bytes), Some(c), "{}", s(r, "name"));
            }
        }

        #[test]
        fn ctrl_vectors() {
            let v = all();
            for r in rows(&v, "ctrl") {
                let bytes = hex(s(r, "hex"));
                let data;
                let want = match s(r, "op") {
                    "header_put" => {
                        data = hex(s(r, "data"));
                        Ctrl::HeaderPut {
                            off: n8(r, "off"),
                            data: &data,
                        }
                    }
                    "check" => Ctrl::Check {
                        file_len: n32(r, "file_len"),
                    },
                    "begin" => Ctrl::Begin {
                        file_len: n32(r, "file_len"),
                    },
                    "cancel" => Ctrl::Cancel {
                        session: n32(r, "session"),
                    },
                    other => panic!("op {other}"),
                };
                assert_eq!(Ctrl::parse(&bytes), Ok(want), "{}", s(r, "name"));
                let mut out = [0u8; CTRL_MAX];
                let n = want.encode(&mut out).expect("fits");
                assert_eq!(&out[..n], bytes.as_slice());
            }
            for r in rows(&v, "ctrl_invalid") {
                let code = n8(&v["att_errors"], s(r, "error"));
                let bytes = hex(s(r, "hex"));
                let got = Ctrl::parse(&bytes);
                assert_eq!(
                    got.map_err(CtrlError::att_code),
                    Err(code),
                    "{}",
                    s(r, "name")
                );
            }
        }

        #[test]
        fn data_vectors() {
            for r in rows(&all(), "data") {
                let bytes = hex(s(r, "hex"));
                let payload = hex(s(r, "payload"));
                assert_eq!(
                    parse_data(&bytes),
                    Some((n32(r, "offset"), payload.as_slice())),
                    "{}",
                    s(r, "name")
                );
            }
        }
    }
}
