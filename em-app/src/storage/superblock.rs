//! The littlefs on-disk version, read from the root metadata pair (blocks 0 and 1).
//!
//! littlefs2 0.8.1 pins disk version 2.0; the vendored copy takes the version in its `Config`.
//! Mounting with the version found keeps a ZephCore (2.1) volume at 2.1 and a 2.0 volume at 2.0,
//! so a downgrade to ZephCore keeps working. Layout as in the s4-lfs spike's `superblock.rs`.

const TYPE_SUPERBLOCK: u32 = 0x0FF;
const TYPE_INLINESTRUCT: u32 = 0x201;

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn le32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// `(revision, version)` of one metadata block, if it starts with the superblock entry.
fn parse(block: &[u8]) -> Option<(u32, u32)> {
    let tag0 = be32(block, 4)? ^ 0xFFFF_FFFF;
    if (tag0 >> 20) & 0x7FF != TYPE_SUPERBLOCK
        || tag0 & 0x3FF != 8
        || block.get(8..16)? != b"littlefs"
    {
        return None;
    }
    let tag1 = be32(block, 16)? ^ tag0;
    if (tag1 >> 20) & 0x7FF != TYPE_INLINESTRUCT || tag1 & 0x3FF != 24 {
        return None;
    }
    Some((le32(block, 0)?, le32(block, 20)?))
}

/// The disk version (`major << 16 | minor`) of the newer valid superblock of the pair.
pub(super) fn disk_version(block0: &[u8], block1: &[u8]) -> Option<u32> {
    match (parse(block0), parse(block1)) {
        (Some(a), Some(b)) => Some(if (b.0.wrapping_sub(a.0) as i32) > 0 {
            b.1
        } else {
            a.1
        }),
        (Some(a), None) => Some(a.1),
        (None, Some(b)) => Some(b.1),
        (None, None) => None,
    }
}

/// Whether the vendored C library can mount this version (2.0 and 2.1).
pub(super) fn mountable(version: u32) -> bool {
    version >> 16 == 2 && (version & 0xFFFF) <= 1
}
