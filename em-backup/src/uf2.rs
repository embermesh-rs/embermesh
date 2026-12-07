//! UF2 files for the nRF52840 bootloader: reading the bootloader's `CURRENT.UF2` into an app
//! image, writing an app image back as a UF2, and checking a UF2 before it is flashed.
//!
//! The checks match `fw-nrf/tools/check_uf2.py`: every block carries the nRF52840 family, the
//! lowest address is the board's app base, and nothing reaches the bond store at 0xD0000.
//! The writer refuses any block outside `[base, limit)`, so an app restore can never reach the
//! bond store, `/lfs`, the SoftDevice below the app, or the bootloader.

use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

use crate::{Error, ErrorKind, Result};

/// The family id of nRF52840 images.
pub const FAMILY: u32 = 0xADA5_2840;
/// Bytes of one UF2 block.
pub const BLOCK_LEN: usize = 512;
/// Data bytes the bootloader's blocks carry.
pub const PAYLOAD: usize = 256;
/// End of the app area (exclusive): the bond store starts here.
pub const APP_LIMIT: u32 = 0xD_0000;
/// The most bytes of UF2 file that are parsed.
pub const MAX_UF2: usize = 8 * 1024 * 1024;
/// The flash page size: the bootloader erases the pages it writes.
const PAGE: usize = 4096;

const MAGIC0: u32 = 0x0A32_4655;
const MAGIC1: u32 = 0x9E5D_5157;
const MAGIC_END: u32 = 0x0AB1_6F30;
const FLAG_FAMILY: u32 = 0x0000_2000;
/// Flags that make a block something other than plain data for a flash address.
const FLAG_NOT_MAIN: u32 = 0x0000_0001;
const FLAG_FILE_CONTAINER: u32 = 0x0000_1000;

fn err(msg: impl Into<alloc::string::String>) -> Error {
    Error::new(ErrorKind::Uf2, msg)
}

/// One data block of a UF2 file.
#[derive(Clone, PartialEq, Eq)]
pub struct Block {
    /// Target flash address.
    pub addr: u32,
    /// The family id of the block (0 without the family flag).
    pub family: u32,
    /// The data.
    pub data: [u8; PAYLOAD],
}

impl core::fmt::Debug for Block {
    // Blocks hold flash contents, which may be keys: never print them.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "Block {{ addr: {:#x}, family: {:#x} }}",
            self.addr, self.family
        )
    }
}

fn word(b: &[u8; BLOCK_LEN], i: usize) -> u32 {
    let at = i * 4;
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// Parses a UF2 file of 256-byte data blocks.
///
/// # Errors
///
/// A size that is zero, over [`MAX_UF2`] or not a multiple of 512, a bad magic, a block that is
/// not a plain 256-byte data block, an address not aligned to 256, or numbering that disagrees
/// with the block count.
pub fn parse(bytes: &[u8]) -> Result<Vec<Block>> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(BLOCK_LEN) {
        return Err(err(format!(
            "UF2 size {} is not a multiple of {BLOCK_LEN}",
            bytes.len()
        )));
    }
    if bytes.len() > MAX_UF2 {
        return Err(err(format!(
            "UF2 size {} is over {MAX_UF2} bytes",
            bytes.len()
        )));
    }
    let total = bytes.len() / BLOCK_LEN;
    let mut out = Vec::with_capacity(total);
    for (n, blk) in bytes.as_chunks::<BLOCK_LEN>().0.iter().enumerate() {
        if (word(blk, 0), word(blk, 1), word(blk, 127)) != (MAGIC0, MAGIC1, MAGIC_END) {
            return Err(err(format!("UF2 block {n}: bad magic")));
        }
        let (flags, addr, size, seq, count, family) = (
            word(blk, 2),
            word(blk, 3),
            word(blk, 4),
            word(blk, 5),
            word(blk, 6),
            word(blk, 7),
        );
        if flags & (FLAG_NOT_MAIN | FLAG_FILE_CONTAINER) != 0 {
            return Err(err(format!("UF2 block {n}: not a flash data block")));
        }
        if size as usize != PAYLOAD || !(addr as usize).is_multiple_of(PAYLOAD) {
            return Err(err(format!(
                "UF2 block {n}: size {size} at {addr:#x}, want {PAYLOAD} bytes aligned to {PAYLOAD}"
            )));
        }
        if count as usize != total || seq as usize != n {
            return Err(err(format!(
                "UF2 block {n}: numbered {seq} of {count}, the file has {total} blocks"
            )));
        }
        let mut data = [0u8; PAYLOAD];
        data.copy_from_slice(&blk[32..32 + PAYLOAD]);
        out.push(Block {
            addr,
            family: if flags & FLAG_FAMILY != 0 { family } else { 0 },
            data,
        });
    }
    Ok(out)
}

/// What a UF2 file covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    /// Lowest address.
    pub lo: u32,
    /// End of the highest block (exclusive).
    pub hi: u32,
    /// Number of blocks.
    pub blocks: usize,
}

/// Checks a UF2 file the way `check_uf2.py` does and returns what it covers: nRF52840 family on
/// every block, lowest address `base`, nothing at or above `limit`.
///
/// # Errors
///
/// Any of those checks failing, or a malformed file.
pub fn check_app(bytes: &[u8], base: u32, limit: u32) -> Result<Span> {
    let blocks = parse(bytes)?;
    let mut lo = u32::MAX;
    let mut hi = 0u32;
    for (n, b) in blocks.iter().enumerate() {
        if b.family != FAMILY {
            return Err(err(format!(
                "UF2 block {n}: family {:#010x}, want {FAMILY:#010x}",
                b.family
            )));
        }
        lo = lo.min(b.addr);
        hi = hi.max(b.addr.saturating_add(PAYLOAD as u32));
    }
    if lo != base {
        return Err(err(format!(
            "UF2 lowest address {lo:#x}, want {base:#x} (an image for another board?)"
        )));
    }
    if hi > limit {
        return Err(err(format!(
            "UF2 data reaches {hi:#x}, must stay below {limit:#x}"
        )));
    }
    Ok(Span {
        lo,
        hi,
        blocks: blocks.len(),
    })
}

/// The app area of a board as the bootloader's `CURRENT.UF2` holds it.
#[derive(Clone, PartialEq, Eq)]
pub struct AppImage {
    /// First address.
    pub base: u32,
    /// `limit - base` bytes; flash that `CURRENT.UF2` does not cover reads as 0xFF.
    pub bytes: Vec<u8>,
}

impl core::fmt::Debug for AppImage {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "AppImage {{ base: {:#x}, len: {} }}",
            self.base,
            self.bytes.len()
        )
    }
}

impl AppImage {
    /// Whether nothing but erased flash is in it.
    pub fn is_empty(&self) -> bool {
        self.bytes.iter().all(|b| *b == 0xFF)
    }

    /// The address after the last 256-byte chunk with data (the base for an empty image).
    pub fn end_addr(&self) -> u32 {
        let end = u32::try_from(self.data_end()).unwrap_or(u32::MAX);
        self.base.saturating_add(end)
    }

    /// End (exclusive, as an offset into `bytes`) of the last 256-byte chunk with data.
    fn data_end(&self) -> usize {
        self.bytes
            .chunks(PAYLOAD)
            .rposition(|c| c.iter().any(|b| *b != 0xFF))
            .map_or(0, |i| (i + 1) * PAYLOAD)
    }
}

/// Cuts the app area `[base, limit)` out of a `CURRENT.UF2`. Blocks outside it (SoftDevice,
/// bonds, `/lfs`) are dropped here, so they never reach memory beyond this call's input.
///
/// # Errors
///
/// A malformed file, an area that is empty, not a multiple of 256 or over [`MAX_UF2`], blocks of
/// more than one family, or two blocks for one address that differ; with `require_all`, any
/// block of the area missing (a short `CURRENT.UF2` would otherwise read as erased flash).
pub fn app_from_current(
    bytes: &[u8],
    base: u32,
    limit: u32,
    require_all: bool,
) -> Result<AppImage> {
    let blocks = parse(bytes)?;
    let len = limit
        .checked_sub(base)
        .map(|n| n as usize)
        .filter(|n| *n > 0 && n.is_multiple_of(PAYLOAD) && *n <= MAX_UF2)
        .ok_or_else(|| err(format!("bad app area {base:#x}..{limit:#x}")))?;
    let family = blocks.first().map(|b| b.family);
    if blocks.iter().any(|b| Some(b.family) != family) {
        return Err(err("CURRENT.UF2 mixes block families"));
    }
    let mut image = vec![0xFFu8; len];
    let mut seen = vec![false; len / PAYLOAD];
    for b in blocks.iter().filter(|b| b.addr >= base && b.addr < limit) {
        let at = (b.addr - base) as usize;
        let Some(slot) = image.get_mut(at..at + PAYLOAD) else {
            return Err(err("CURRENT.UF2: a block straddles the app limit"));
        };
        if seen[at / PAYLOAD] && *slot != b.data {
            return Err(err(format!(
                "CURRENT.UF2: two different blocks for {:#x}",
                b.addr
            )));
        }
        seen[at / PAYLOAD] = true;
        slot.copy_from_slice(&b.data);
    }
    if require_all && let Some(i) = seen.iter().position(|s| !s) {
        return Err(err(format!(
            "CURRENT.UF2 is short: no block for {:#x}",
            base as usize + i * PAYLOAD
        )));
    }
    Ok(AppImage { base, bytes: image })
}

/// Writes UF2 blocks, refusing any outside `[base, limit)`.
pub struct Writer {
    base: u32,
    limit: u32,
    blocks: Vec<(u32, [u8; PAYLOAD])>,
}

impl core::fmt::Debug for Writer {
    // The blocks hold flash contents: only their number is shown.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "Writer {{ {:#x}..{:#x}, {} blocks }}",
            self.base,
            self.limit,
            self.blocks.len()
        )
    }
}

impl Writer {
    /// A writer for the area `[base, limit)`.
    pub fn new(base: u32, limit: u32) -> Writer {
        Writer {
            base,
            limit,
            blocks: Vec::new(),
        }
    }

    /// Adds one block.
    ///
    /// # Errors
    ///
    /// The block is not inside `[base, limit)` or not aligned to 256.
    pub fn push(&mut self, addr: u32, data: &[u8; PAYLOAD]) -> Result<()> {
        let inside = addr >= self.base
            && addr
                .checked_add(PAYLOAD as u32)
                .is_some_and(|end| end <= self.limit);
        if !inside || !(addr as usize).is_multiple_of(PAYLOAD) {
            return Err(err(format!(
                "refusing a UF2 block at {addr:#x}: outside the app area {:#x}..{:#x}",
                self.base, self.limit
            )));
        }
        self.blocks.push((addr, *data));
        Ok(())
    }

    /// The finished file, with the nRF52840 family on every block.
    pub fn finish(self) -> Vec<u8> {
        encode(&self.blocks, FAMILY)
    }
}

/// Encodes blocks as a UF2 file with `family` on each. Not limited to an area: whatever faces
/// the board goes through [`Writer`].
pub fn encode(blocks: &[(u32, [u8; PAYLOAD])], family: u32) -> Vec<u8> {
    let total = u32::try_from(blocks.len()).unwrap_or(u32::MAX);
    let mut out = Vec::with_capacity(blocks.len().saturating_mul(BLOCK_LEN));
    for (n, (addr, data)) in blocks.iter().enumerate() {
        let mut blk = [0u8; BLOCK_LEN];
        let head = [
            MAGIC0,
            MAGIC1,
            FLAG_FAMILY,
            *addr,
            PAYLOAD as u32,
            u32::try_from(n).unwrap_or(u32::MAX),
            total,
            family,
        ];
        for (i, w) in head.iter().enumerate() {
            blk[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        blk[32..32 + PAYLOAD].copy_from_slice(data);
        blk[508..512].copy_from_slice(&MAGIC_END.to_le_bytes());
        out.extend_from_slice(&blk);
    }
    out
}

/// The UF2 that puts `app` back: every block of `[base, end)`, where `end` is the end of the
/// app's data or `cover_to` (an address: the end of the image that was running before, so no
/// page of it is left behind), whichever is higher, rounded up to a flash page.
///
/// # Errors
///
/// The image is empty, or the writer refuses a block.
pub fn app_to_uf2(app: &AppImage, cover_to: u32) -> Result<Vec<u8>> {
    let want = app
        .data_end()
        .max(cover_to.saturating_sub(app.base) as usize);
    if app.is_empty() {
        return Err(err("the app image is empty; nothing to flash"));
    }
    let end = want.next_multiple_of(PAGE).min(app.bytes.len());
    let mut w = Writer::new(app.base, APP_LIMIT);
    for (i, data) in app.bytes[..end].as_chunks::<PAYLOAD>().0.iter().enumerate() {
        let addr = u32::try_from(i * PAYLOAD)
            .ok()
            .and_then(|o| app.base.checked_add(o))
            .ok_or_else(|| err("the app image reaches past the address space"))?;
        w.push(addr, data)?;
    }
    Ok(w.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    const BASE: u32 = 0x27000;

    fn image(fill: impl Fn(usize) -> u8) -> AppImage {
        AppImage {
            base: BASE,
            bytes: (0..(APP_LIMIT - BASE) as usize).map(fill).collect(),
        }
    }

    fn sparse(len: usize) -> AppImage {
        image(|i| if i < len { (i % 251) as u8 } else { 0xFF })
    }

    /// A `CURRENT.UF2` the way the bootloader writes it: the board family, SoftDevice below the
    /// app, bonds and `/lfs` above it.
    pub(crate) fn current(app: &AppImage, family: u32) -> Vec<u8> {
        let mut blocks: Vec<(u32, [u8; PAYLOAD])> = Vec::new();
        for a in (0x1000..0xEA000u32).step_by(PAYLOAD) {
            let mut d = [0xFFu8; PAYLOAD];
            if a >= app.base && a < APP_LIMIT {
                let at = (a - app.base) as usize;
                d.copy_from_slice(&app.bytes[at..at + PAYLOAD]);
            } else {
                d[0] = (a >> 8) as u8;
            }
            blocks.push((a, d));
        }
        encode(&blocks, family)
    }

    #[test]
    fn current_uf2_becomes_the_app_image_and_back() {
        let app = sparse(10_000);
        let cur = current(&app, 0x239A_0029);
        let got = app_from_current(&cur, BASE, APP_LIMIT, true).unwrap();
        assert_eq!(got, app);
        let uf2 = app_to_uf2(&got, BASE + 0x6000).unwrap();
        let span = check_app(&uf2, BASE, APP_LIMIT).unwrap();
        assert_eq!((span.lo, span.hi), (BASE, BASE + 0x6000));
        assert_eq!(span.blocks, 0x6000 / PAYLOAD);
        let again = app_from_current(&uf2, BASE, APP_LIMIT, false).unwrap();
        assert_eq!(again, app);
        let short = app_to_uf2(&got, 0).unwrap();
        assert_eq!(
            check_app(&short, BASE, APP_LIMIT).unwrap().hi,
            BASE + 0x3000
        );
    }

    #[test]
    fn a_full_app_area_is_written_in_full_and_not_past_the_limit() {
        let app = image(|i| (i % 7) as u8);
        let uf2 = app_to_uf2(&app, 0).unwrap();
        assert_eq!(check_app(&uf2, BASE, APP_LIMIT).unwrap().hi, APP_LIMIT);
    }

    #[test]
    fn an_empty_app_is_refused() {
        assert!(app_to_uf2(&image(|_| 0xFF), 0).is_err());
        assert!(image(|_| 0xFF).is_empty());
        assert!(!sparse(1).is_empty());
        assert_eq!(image(|_| 0xFF).end_addr(), BASE);
    }

    #[test]
    fn the_writer_refuses_blocks_outside_the_app_area() {
        let d = [0u8; PAYLOAD];
        let mut w = Writer::new(BASE, APP_LIMIT);
        for bad in [
            BASE - 256,
            0,
            APP_LIMIT,
            0xD4000,
            0xF4000,
            u32::MAX - 255,
            BASE + 1,
            0x1000,
        ] {
            let e = w.push(bad, &d).unwrap_err().to_string();
            assert!(e.contains("outside the app area"), "{bad:#x}: {e}");
        }
        assert!(w.push(BASE, &d).is_ok());
        assert!(w.push(APP_LIMIT - 256, &d).is_ok());
    }

    #[test]
    fn check_app_refuses_wrong_base_and_high_blocks() {
        let ok = app_to_uf2(&sparse(4096), 0).unwrap();
        assert!(check_app(&ok, BASE, APP_LIMIT).is_ok());
        assert!(check_app(&ok, 0x26000, APP_LIMIT).is_err());
        let mut w = Writer::new(BASE, 0xD_4000);
        w.push(BASE, &[1; PAYLOAD]).unwrap();
        w.push(0xD_0000, &[1; PAYLOAD]).unwrap();
        let high = w.finish();
        assert!(
            check_app(&high, BASE, APP_LIMIT)
                .unwrap_err()
                .to_string()
                .contains("must stay below")
        );
    }

    #[test]
    fn check_app_refuses_a_foreign_family_and_bad_files() {
        let app = sparse(4096);
        let mut uf2 = app_to_uf2(&app, 0).unwrap();
        uf2[28..32].copy_from_slice(&0x239A_0029u32.to_le_bytes());
        assert!(
            check_app(&uf2, BASE, APP_LIMIT)
                .unwrap_err()
                .to_string()
                .contains("family")
        );
        assert!(parse(&[]).is_err());
        assert!(parse(&[0; 511]).is_err());
        assert!(parse(&[0; 512]).is_err());
        let good = app_to_uf2(&app, 0).unwrap();
        let mut bad = good.clone();
        bad[508] ^= 1;
        assert!(parse(&bad).is_err());
        let mut bad = good.clone();
        bad[16..20].copy_from_slice(&128u32.to_le_bytes());
        assert!(parse(&bad).unwrap_err().to_string().contains("size 128"));
        let mut bad = good.clone();
        bad[12..16].copy_from_slice(&(BASE + 1).to_le_bytes());
        assert!(parse(&bad).is_err());
        let mut bad = good.clone();
        bad[20..24].copy_from_slice(&5u32.to_le_bytes());
        assert!(parse(&bad).unwrap_err().to_string().contains("numbered"));
        let mut bad = good;
        bad[8..12].copy_from_slice(&1u32.to_le_bytes());
        assert!(
            parse(&bad)
                .unwrap_err()
                .to_string()
                .contains("not a flash data")
        );
    }

    #[test]
    fn every_truncation_and_an_oversized_file_fail_cleanly() {
        let good = app_to_uf2(&sparse(1024), 0).unwrap();
        for n in [1, 31, 256, 511, 513, good.len() - 1] {
            assert!(parse(&good[..n]).is_err(), "{n}");
        }
        // Whole blocks missing: the numbering disagrees.
        assert!(parse(&good[..good.len() - BLOCK_LEN]).is_err());
        let big = alloc::vec![0u8; MAX_UF2 + BLOCK_LEN];
        assert!(parse(&big).unwrap_err().to_string().contains("over"));
    }

    #[test]
    fn a_bad_app_area_is_an_error_not_a_panic() {
        let cur = current(&sparse(256), 0x239A_0029);
        for (b, l) in [
            (APP_LIMIT, BASE),
            (BASE, BASE),
            (BASE, BASE + 1),
            (0, u32::MAX),
        ] {
            assert!(
                app_from_current(&cur, b, l, false).is_err(),
                "{b:#x} {l:#x}"
            );
        }
    }

    #[test]
    fn current_with_mixed_families_or_conflicting_blocks_is_refused() {
        let app = sparse(1024);
        let mut cur = current(&app, 0x239A_0029);
        let mut mixed = cur.clone();
        mixed[7 * 4..7 * 4 + 4].copy_from_slice(&FAMILY.to_le_bytes());
        assert!(app_from_current(&mixed, BASE, APP_LIMIT, false).is_err());
        let first = ((BASE as usize - 0x1000) / PAYLOAD) * BLOCK_LEN;
        let second = first + BLOCK_LEN;
        cur[second + 12..second + 16].copy_from_slice(&BASE.to_le_bytes());
        cur[second + 32] ^= 0x55;
        let e = app_from_current(&cur, BASE, APP_LIMIT, true)
            .unwrap_err()
            .to_string();
        assert!(e.contains("two different blocks"), "{e}");
    }

    #[test]
    fn a_short_current_is_refused_when_all_blocks_are_required() {
        let blocks = [(BASE, [1u8; PAYLOAD])];
        let cur = encode(&blocks, 1);
        assert!(app_from_current(&cur, BASE, APP_LIMIT, true).is_err());
        assert!(app_from_current(&cur, BASE, APP_LIMIT, false).is_ok());
    }

    #[test]
    fn block_debug_never_prints_data() {
        let b = Block {
            addr: 0x27000,
            family: FAMILY,
            data: [0xAB; PAYLOAD],
        };
        let s = alloc::format!("{b:?}");
        assert!(
            !s.contains("171") && !s.to_lowercase().contains("ab"),
            "{s}"
        );
        let a = alloc::format!("{:?}", sparse(100));
        assert!(a.len() < 80, "{a}");
    }
}
