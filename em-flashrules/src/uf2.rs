//! UF2 files for the nRF52840 bootloader. The rules match xtask's own UF2 check: plain 256-byte
//! data blocks, numbered in order, all of the nRF52840 family, starting at the board's app base
//! and ending below the bond store.

use alloc::format;
use alloc::vec::Vec;

use crate::bytes::{le32, slice};
use crate::{BoardSpec, Code, Format, Plan, Region, Step, Verdict};

/// The family id of nRF52840 images.
pub(crate) const FAMILY: u32 = 0xADA5_2840;
const BLOCK_LEN: usize = 512;
const PAYLOAD: u32 = 256;
const DATA_AT: usize = 32;
const MAGIC0: u32 = 0x0A32_4655;
const MAGIC1: u32 = 0x9E5D_5157;
const MAGIC_END: u32 = 0x0AB1_6F30;
const FLAG_NOT_MAIN: u32 = 0x0000_0001;
const FLAG_FILE_CONTAINER: u32 = 0x0000_1000;
const FLAG_FAMILY: u32 = 0x0000_2000;

/// Whether the input starts with the UF2 block magic.
pub(crate) fn is_uf2(image: &[u8]) -> bool {
    le32(image, 0) == Some(MAGIC0) && le32(image, 4) == Some(MAGIC1)
}

/// One data block: its address, its index and its payload.
struct Block<'a> {
    addr: u32,
    n: usize,
    data: &'a [u8],
}

/// Applies the UF2 rules and returns the plan, or records the refusals.
pub(crate) fn check(board: &BoardSpec, image: &[u8], v: &mut Verdict) -> Option<Plan> {
    let blocks = match parse(image) {
        Ok(b) => b,
        Err(detail) => {
            v.refuse(Code::Uf2Malformed, detail);
            return None;
        }
    };
    let mut bad_family = None;
    let mut addrs: Vec<Block<'_>> = Vec::with_capacity(blocks.len());
    for (b, family) in blocks {
        if family != FAMILY && bad_family.is_none() {
            bad_family = Some((b.n, family));
        }
        addrs.push(b);
    }
    if let Some((n, family)) = bad_family {
        v.refuse(
            Code::Uf2Family,
            format!("block {n} has family {family:#010x}, want {FAMILY:#010x} (nRF52840)"),
        );
    }
    addrs.sort_unstable_by_key(|b| (b.addr, b.n));
    for pair in addrs.windows(2) {
        if let [a, b] = pair
            && a.addr == b.addr
            && a.data != b.data
        {
            v.refuse(
                Code::Uf2Malformed,
                format!(
                    "blocks {} and {} both write {:#x} with different data",
                    a.n, b.n, a.addr
                ),
            );
            return None;
        }
    }
    let (Some(first), Some(last)) = (addrs.first(), addrs.last()) else {
        v.refuse(Code::Uf2Malformed, "no blocks".into());
        return None;
    };
    let lo = first.addr;
    let hi = u64::from(last.addr) + u64::from(PAYLOAD);
    if lo != board.app.addr {
        v.refuse(
            Code::Uf2Base,
            format!(
                "the lowest address is {lo:#x}; {} apps start at {:#x} (an image for another \
                 board or SoftDevice?)",
                board.name, board.app.addr
            ),
        );
    }
    if hi > board.app.end() {
        v.refuse(
            Code::Uf2Range,
            format!(
                "data reaches {hi:#x}; the app area ends at {:#x}",
                board.app.end()
            ),
        );
    }
    // The plan writes one span from the lowest to the highest block; a hole in it would leave
    // part of the old app (or erased flash) inside the new one.
    let hole = addrs.windows(2).find_map(|pair| match pair {
        [a, b]
            if b.addr != a.addr && u64::from(b.addr) != u64::from(a.addr) + u64::from(PAYLOAD) =>
        {
            Some((u64::from(a.addr) + u64::from(PAYLOAD), b.addr))
        }
        _ => None,
    });
    if let Some((from, to)) = hole {
        v.refuse(
            Code::Uf2Malformed,
            format!("no blocks for {from:#x}..{to:#x}: the image has a hole"),
        );
    }
    v.board_not_in_image(format!(
        "a UF2 does not say which board it is for; only the base {lo:#x} ties it to {}",
        board.name
    ));
    // At most 2^32: only when the range was refused above. Refuse here too, so a missing plan
    // always has a reason.
    let Some(len) = hi
        .checked_sub(u64::from(lo))
        .and_then(|n| u32::try_from(n).ok())
    else {
        v.refuse(Code::Uf2Range, format!("data spans {lo:#x}..{hi:#x}"));
        return None;
    };
    let spans = alloc::vec![Region::new(lo, len)];
    Some(Plan {
        format: Format::Uf2,
        steps: alloc::vec![Step::Program {
            format: Format::Uf2,
            spans: spans.clone(),
        }],
        touches: spans,
    })
}

/// Splits the file into blocks with their family (0 without the family flag), or says why not.
fn parse(image: &[u8]) -> Result<Vec<(Block<'_>, u32)>, alloc::string::String> {
    if image.is_empty() || !image.len().is_multiple_of(BLOCK_LEN) {
        return Err(format!(
            "file size {} is not a whole number of {BLOCK_LEN}-byte blocks",
            image.len()
        ));
    }
    let total = image.len() / BLOCK_LEN;
    let mut out = Vec::with_capacity(total);
    for (n, blk) in image.as_chunks::<BLOCK_LEN>().0.iter().enumerate() {
        let w = |i: usize| le32(blk, i * 4).unwrap_or(0);
        if (w(0), w(1), w(127)) != (MAGIC0, MAGIC1, MAGIC_END) {
            return Err(format!("block {n}: bad magic"));
        }
        let (flags, addr, size, seq, count, family) = (w(2), w(3), w(4), w(5), w(6), w(7));
        if flags & (FLAG_NOT_MAIN | FLAG_FILE_CONTAINER) != 0 {
            return Err(format!(
                "block {n}: not a flash data block (flags {flags:#x})"
            ));
        }
        if size != PAYLOAD || addr % PAYLOAD != 0 {
            return Err(format!(
                "block {n}: {size} bytes at {addr:#x}, want {PAYLOAD} bytes aligned to {PAYLOAD}"
            ));
        }
        if usize::try_from(seq).ok() != Some(n) || usize::try_from(count).ok() != Some(total) {
            return Err(format!(
                "block {n}: numbered {seq} of {count}, the file has {total} blocks"
            ));
        }
        let data = slice(blk, DATA_AT, PAYLOAD as usize).unwrap_or(&[]);
        let family = if flags & FLAG_FAMILY != 0 { family } else { 0 };
        out.push((Block { addr, n, data }, family));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_whole_blocks_parse() {
        assert!(parse(&[]).is_err());
        assert!(parse(&[0u8; 511]).is_err());
        assert!(parse(&[0u8; 512]).is_err());
        assert!(!is_uf2(&MAGIC0.to_le_bytes()));
    }
}
