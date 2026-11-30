//! The payload layouts of each command, and the INFO reply. All integers are little-endian.
//!
//! | Command | Request payload | Reply payload |
//! |---|---|---|
//! | INFO | empty | [`Info`] |
//! | READ | [`ReadArgs`] (region, offset u32, len u16) | `len` bytes |
//! | WRITE_SECTOR | [`WriteArgs`] (region, offset u32) then 4096 bytes | empty |
//! | SHA256 | [`ShaArgs`] (region, offset u32, len u32) | 32 bytes |
//! | TO_BOOTLOADER | empty | empty (the reset follows the reply) |

use crate::{MAX_DATA, PROTOCOL_VERSION, Region, SECTOR_LEN};

/// Why a payload could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgError {
    /// The payload is too short, too long, or inconsistent for its command.
    BadLength,
    /// The region code is not known.
    BadRegion,
}

impl core::fmt::Display for ArgError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::BadLength => "malformed payload",
            Self::BadRegion => "unknown region",
        })
    }
}

impl core::error::Error for ArgError {}

fn region(code: u8) -> Result<Region, ArgError> {
    Region::from_code(code).ok_or(ArgError::BadRegion)
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// Arguments of READ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadArgs {
    /// The region.
    pub region: Region,
    /// Offset in the region.
    pub offset: u32,
    /// Bytes wanted, at most [`MAX_DATA`] (the device enforces it).
    pub len: u16,
}

impl ReadArgs {
    /// Encoded size.
    pub const LEN: usize = 7;

    /// The wire form.
    pub fn encode(&self) -> [u8; Self::LEN] {
        let o = self.offset.to_le_bytes();
        let l = self.len.to_le_bytes();
        [self.region.code(), o[0], o[1], o[2], o[3], l[0], l[1]]
    }

    /// Reads the payload of a READ request.
    ///
    /// # Errors
    ///
    /// [`ArgError::BadLength`] unless it is exactly [`Self::LEN`] bytes; [`ArgError::BadRegion`].
    pub fn decode(p: &[u8]) -> Result<Self, ArgError> {
        if p.len() != Self::LEN {
            return Err(ArgError::BadLength);
        }
        Ok(Self {
            region: region(p[0])?,
            offset: u32_at(p, 1),
            len: u16::from_le_bytes([p[5], p[6]]),
        })
    }
}

/// Arguments of WRITE_SECTOR; the 4096 data bytes follow them in the payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriteArgs {
    /// The region.
    pub region: Region,
    /// Offset in the region, a multiple of [`SECTOR_LEN`] (the device enforces it).
    pub offset: u32,
}

impl WriteArgs {
    /// Encoded size of the arguments.
    pub const LEN: usize = 5;

    /// The wire form of the arguments.
    pub fn encode(&self) -> [u8; Self::LEN] {
        let o = self.offset.to_le_bytes();
        [self.region.code(), o[0], o[1], o[2], o[3]]
    }

    /// Splits the payload of a WRITE_SECTOR request into the arguments and the sector.
    ///
    /// # Errors
    ///
    /// [`ArgError::BadLength`] unless the data is exactly [`SECTOR_LEN`] bytes;
    /// [`ArgError::BadRegion`].
    pub fn decode(p: &[u8]) -> Result<(Self, &[u8]), ArgError> {
        if p.len() != Self::LEN + SECTOR_LEN {
            return Err(ArgError::BadLength);
        }
        let args = Self {
            region: region(p[0])?,
            offset: u32_at(p, 1),
        };
        Ok((args, &p[Self::LEN..]))
    }
}

/// Arguments of SHA256.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShaArgs {
    /// The region.
    pub region: Region,
    /// Offset in the region.
    pub offset: u32,
    /// Bytes to hash.
    pub len: u32,
}

impl ShaArgs {
    /// Encoded size.
    pub const LEN: usize = 9;

    /// The wire form.
    pub fn encode(&self) -> [u8; Self::LEN] {
        let o = self.offset.to_le_bytes();
        let l = self.len.to_le_bytes();
        [
            self.region.code(),
            o[0],
            o[1],
            o[2],
            o[3],
            l[0],
            l[1],
            l[2],
            l[3],
        ]
    }

    /// Reads the payload of a SHA256 request.
    ///
    /// # Errors
    ///
    /// [`ArgError::BadLength`] unless it is exactly [`Self::LEN`] bytes; [`ArgError::BadRegion`].
    pub fn decode(p: &[u8]) -> Result<Self, ArgError> {
        if p.len() != Self::LEN {
            return Err(ArgError::BadLength);
        }
        Ok(Self {
            region: region(p[0])?,
            offset: u32_at(p, 1),
            len: u32_at(p, 5),
        })
    }
}

/// One region as INFO reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionInfo {
    /// Which region.
    pub region: Region,
    /// Where it starts: the absolute flash address for the internal regions, 0 for the QSPI
    /// flash. The host checks it against the layout it expects for the board.
    pub base: u32,
    /// Its length in bytes, a multiple of [`SECTOR_LEN`].
    pub len: u32,
}

/// INFO flag: a watchdog was already running when `maint` started (it cannot be stopped, so
/// `maint` feeds it).
pub const FLAG_WDT_RUNNING: u8 = 1;
/// INFO flag: WRITE_SECTOR is refused (`Status::Flash`) because the running watchdog's timeout is
/// too short to cover one erase between feeds. Reads still work.
pub const FLAG_WRITE_DISABLED: u8 = 2;
/// Longest board name in INFO.
pub const BOARD_MAX: usize = 32;

/// The INFO reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info {
    /// Protocol version of the device.
    pub protocol: u8,
    /// `FLAG_*` bits.
    pub flags: u8,
    /// The chip's FICR device id (the USB serial of the bootloader drive is these 8 bytes in hex).
    pub device_id: [u8; 8],
    /// The QSPI flash's JEDEC id, zeros if the board has none or it was not accepted.
    pub jedec: [u8; 3],
    /// The timeout of the running watchdog in milliseconds (0 if none is running).
    pub wdt_ms: u32,
    regions: [Option<RegionInfo>; 3],
    board: [u8; BOARD_MAX],
    board_len: u8,
}

impl Info {
    /// An INFO with no regions yet. `board` longer than [`BOARD_MAX`] bytes is cut.
    pub fn new(flags: u8, device_id: [u8; 8], jedec: [u8; 3], board: &str) -> Self {
        let mut n = board.len().min(BOARD_MAX);
        while !board.is_char_boundary(n) {
            n -= 1;
        }
        let mut b = [0u8; BOARD_MAX];
        b[..n].copy_from_slice(&board.as_bytes()[..n]);
        Self {
            protocol: PROTOCOL_VERSION,
            flags,
            device_id,
            jedec,
            wdt_ms: 0,
            regions: [None; 3],
            board: b,
            board_len: n as u8,
        }
    }

    /// Adds a region to offer (replaces one already listed for the same region).
    pub fn with_region(mut self, r: RegionInfo) -> Self {
        self.regions[r.region.index()] = Some(r);
        self
    }

    /// The regions on offer, in region order.
    pub fn regions(&self) -> impl Iterator<Item = RegionInfo> + '_ {
        self.regions.iter().flatten().copied()
    }

    /// The offered region `r`, if any.
    pub fn region(&self, r: Region) -> Option<RegionInfo> {
        self.regions[r.index()]
    }

    /// The board name.
    pub fn board(&self) -> &str {
        // Checked when built or decoded; the fallback is unreachable but harmless.
        core::str::from_utf8(&self.board[..usize::from(self.board_len)]).unwrap_or("")
    }

    /// Bytes before the region list: protocol, flags, device id, JEDEC id, watchdog ms, count.
    const FIXED: usize = 1 + 1 + 8 + 3 + 4 + 1;

    /// Sets the watchdog timeout reported.
    pub fn with_wdt_ms(mut self, ms: u32) -> Self {
        self.wdt_ms = ms;
        self
    }

    /// Largest encoded size.
    pub const MAX_LEN: usize = 1 + 1 + 8 + 3 + 4 + 1 + 3 * 9 + 1 + BOARD_MAX;

    /// Writes the wire form into `out`; returns its length, or `None` if `out` is too small.
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        let count = self.regions.iter().flatten().count();
        let need = Self::FIXED + count * 9 + 1 + usize::from(self.board_len);
        let out = out.get_mut(..need)?;
        out[0] = self.protocol;
        out[1] = self.flags;
        out[2..10].copy_from_slice(&self.device_id);
        out[10..13].copy_from_slice(&self.jedec);
        out[13..17].copy_from_slice(&self.wdt_ms.to_le_bytes());
        out[17] = count as u8;
        let mut at = Self::FIXED;
        for r in self.regions() {
            out[at] = r.region.code();
            out[at + 1..at + 5].copy_from_slice(&r.base.to_le_bytes());
            out[at + 5..at + 9].copy_from_slice(&r.len.to_le_bytes());
            at += 9;
        }
        out[at] = self.board_len;
        out[at + 1..].copy_from_slice(&self.board[..usize::from(self.board_len)]);
        Some(need)
    }

    /// Reads an INFO reply.
    ///
    /// # Errors
    ///
    /// [`ArgError::BadLength`] for a short, long or inconsistent payload (more than three
    /// regions, a repeated region, a name over [`BOARD_MAX`] or not UTF-8);
    /// [`ArgError::BadRegion`] for an unknown region code.
    pub fn decode(p: &[u8]) -> Result<Self, ArgError> {
        if p.len() < Self::FIXED + 1 {
            return Err(ArgError::BadLength);
        }
        let count = usize::from(p[17]);
        if count > 3 {
            return Err(ArgError::BadLength);
        }
        let name_at = Self::FIXED + count * 9;
        let name_len = usize::from(*p.get(name_at).ok_or(ArgError::BadLength)?);
        if name_len > BOARD_MAX || p.len() != name_at + 1 + name_len {
            return Err(ArgError::BadLength);
        }
        let name = core::str::from_utf8(&p[name_at + 1..]).map_err(|_| ArgError::BadLength)?;
        let mut device_id = [0u8; 8];
        device_id.copy_from_slice(&p[2..10]);
        let mut info = Info::new(p[1], device_id, [p[10], p[11], p[12]], name);
        info.protocol = p[0];
        info.wdt_ms = u32_at(p, 13);
        for i in 0..count {
            let at = Self::FIXED + i * 9;
            let r = RegionInfo {
                region: region(p[at])?,
                base: u32_at(p, at + 1),
                len: u32_at(p, at + 5),
            };
            if info.regions[r.region.index()].is_some() {
                return Err(ArgError::BadLength);
            }
            info.regions[r.region.index()] = Some(r);
        }
        Ok(info)
    }
}

const _: () = assert!(MAX_DATA == SECTOR_LEN);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_args_round_trip_and_refuse() {
        let a = ReadArgs {
            region: Region::Lfs,
            offset: 0x1234_5678,
            len: 4096,
        };
        assert_eq!(ReadArgs::decode(&a.encode()), Ok(a));
        let mut w = a.encode().to_vec();
        w.push(0);
        assert_eq!(ReadArgs::decode(&w), Err(ArgError::BadLength));
        assert_eq!(ReadArgs::decode(&w[..6]), Err(ArgError::BadLength));
        assert_eq!(ReadArgs::decode(&[]), Err(ArgError::BadLength));
        let mut bad = a.encode();
        bad[0] = 9;
        assert_eq!(ReadArgs::decode(&bad), Err(ArgError::BadRegion));
        bad[0] = 0;
        assert_eq!(ReadArgs::decode(&bad), Err(ArgError::BadRegion));
    }

    #[test]
    fn write_args_need_exactly_a_sector() {
        let a = WriteArgs {
            region: Region::Bond,
            offset: 0x1000,
        };
        let mut p = a.encode().to_vec();
        p.extend([0xEE; SECTOR_LEN]);
        let (got, data) = WriteArgs::decode(&p).unwrap();
        assert_eq!((got, data.len()), (a, SECTOR_LEN));
        p.push(0);
        assert_eq!(WriteArgs::decode(&p), Err(ArgError::BadLength));
        p.truncate(WriteArgs::LEN + SECTOR_LEN - 1);
        assert_eq!(WriteArgs::decode(&p), Err(ArgError::BadLength));
        assert_eq!(WriteArgs::decode(&[]), Err(ArgError::BadLength));
        let mut q = a.encode().to_vec();
        q.extend([0; SECTOR_LEN]);
        q[0] = 77;
        assert_eq!(WriteArgs::decode(&q), Err(ArgError::BadRegion));
    }

    #[test]
    fn sha_args_round_trip_and_refuse() {
        let a = ShaArgs {
            region: Region::Ext,
            offset: 0,
            len: 0x20_0000,
        };
        assert_eq!(ShaArgs::decode(&a.encode()), Ok(a));
        assert_eq!(ShaArgs::decode(&a.encode()[..8]), Err(ArgError::BadLength));
    }

    fn sample() -> Info {
        Info::new(
            FLAG_WDT_RUNNING,
            [1, 2, 3, 4, 5, 6, 7, 8],
            [0x85, 0x60, 0x15],
            "xiao_nrf52840",
        )
        .with_wdt_ms(30_000)
        .with_region(RegionInfo {
            region: Region::Bond,
            base: 0xD_0000,
            len: 0x4000,
        })
        .with_region(RegionInfo {
            region: Region::Lfs,
            base: 0xD_4000,
            len: 0x2_0000,
        })
        .with_region(RegionInfo {
            region: Region::Ext,
            base: 0,
            len: 0x20_0000,
        })
    }

    #[test]
    fn info_round_trips() {
        let i = sample();
        let mut out = [0u8; Info::MAX_LEN];
        let n = i.encode(&mut out).unwrap();
        let back = Info::decode(&out[..n]).unwrap();
        assert_eq!(back, i);
        assert_eq!(back.board(), "xiao_nrf52840");
        assert_eq!(back.wdt_ms, 30_000);
        assert_eq!(back.regions().count(), 3);
        assert_eq!(back.region(Region::Ext).unwrap().len, 0x20_0000);
        // Without the external flash.
        let none = Info::new(0, [0; 8], [0; 3], "t1");
        let n = none.encode(&mut out).unwrap();
        assert_eq!(Info::decode(&out[..n]).unwrap().regions().count(), 0);
        assert!(
            Info::decode(&out[..n])
                .unwrap()
                .region(Region::Ext)
                .is_none()
        );
    }

    #[test]
    fn info_encode_refuses_a_small_buffer() {
        let mut out = [0u8; 20];
        assert_eq!(sample().encode(&mut out), None);
    }

    #[test]
    fn info_decode_refuses_every_truncation_and_extension() {
        let mut out = [0u8; Info::MAX_LEN];
        let n = sample().encode(&mut out).unwrap();
        for cut in 0..n {
            assert!(Info::decode(&out[..cut]).is_err(), "cut {cut}");
        }
        let mut longer = out[..n].to_vec();
        longer.push(0);
        assert_eq!(Info::decode(&longer), Err(ArgError::BadLength));
    }

    #[test]
    fn info_decode_refuses_inconsistent_payloads() {
        let mut out = [0u8; Info::MAX_LEN];
        let n = sample().encode(&mut out).unwrap();
        let mut p = out[..n].to_vec();
        p[17] = 4; // four regions
        assert_eq!(Info::decode(&p), Err(ArgError::BadLength));
        let mut p = out[..n].to_vec();
        p[18] = 9; // unknown region code
        assert_eq!(Info::decode(&p), Err(ArgError::BadRegion));
        let mut p = out[..n].to_vec();
        p[18 + 9] = p[18]; // a region listed twice
        assert_eq!(Info::decode(&p), Err(ArgError::BadLength));
        let mut p = out[..n].to_vec();
        let name_at = 18 + 27;
        p[name_at] = 200; // name length beyond the payload and the cap
        assert_eq!(Info::decode(&p), Err(ArgError::BadLength));
        let mut p = out[..n].to_vec();
        p[name_at + 1] = 0xFF; // not UTF-8
        assert_eq!(Info::decode(&p), Err(ArgError::BadLength));
    }

    #[test]
    fn a_long_board_name_is_cut_on_a_char_boundary() {
        let name = "é".repeat(20); // 40 bytes
        let i = Info::new(0, [0; 8], [0; 3], &name);
        assert!(i.board().len() <= BOARD_MAX && name.starts_with(i.board()));
        let mut out = [0u8; Info::MAX_LEN];
        let n = i.encode(&mut out).unwrap();
        assert_eq!(Info::decode(&out[..n]).unwrap(), i);
    }
}
