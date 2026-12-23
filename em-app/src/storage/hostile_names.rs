//! A listing of a volume whose directory entries hold names and types that this firmware never
//! writes and that the littlefs2 crate cannot represent.

use std::borrow::ToOwned;
use std::format;
use std::string::String;
use std::vec::Vec;

use embermesh::extension::{ExtStore, Section};
use embermesh::storage::ram::block_on;
use embermesh::storage::{SliceSource, Storage};
use littlefs2::path::PathBuf;

use super::{LfsStore, NoExt, RamBlockDevice};

type Dev = RamBlockDevice<{ 23 * 4096 }>;
type Lfs = LfsStore<Dev, NoExt>;

fn open(dev: Dev) -> Lfs {
    LfsStore::open(dev, None).0
}

/// The names of the files in `dir`, sorted.
fn names(s: &mut Lfs, dir: &str) -> Vec<String> {
    let mut v = Vec::new();
    block_on(s.list_files(dir, &mut |n| v.push(n.to_owned()))).unwrap();
    v.sort();
    v
}

/// CRC-32 as littlefs uses it: no final inversion.
fn lfs_crc(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    crc
}

/// Rewrites the directory entry `name` in the flash image: `edit` changes the bytes of the name
/// in place and returns the bits to flip in its tag. The checksums are made to match again, so
/// littlefs takes the entry for its own. For names no littlefs call would create.
fn forge(dev: &mut Dev, name: &str, edit: impl Fn(&mut [u8]) -> u32) {
    let mut found = 0;
    for block in dev.as_mut_slice().chunks_mut(4096) {
        if !block.windows(name.len()).any(|w| w == name.as_bytes()) {
            continue;
        }
        // The log of a metadata block: a revision count, then tags (big endian, each XORed with
        // the one before) with their data. A checksum tag closes each commit.
        let (mut off, mut before) = (4, u32::MAX);
        let mut crc = lfs_crc(u32::MAX, &block[..4]);
        let mut flip_next = 0;
        while off + 8 <= block.len() {
            let mut raw = u32::from_be_bytes(block[off..off + 4].try_into().unwrap());
            let tag = raw ^ before;
            if tag >> 31 != 0 {
                break;
            }
            before = tag;
            let size = match tag as usize & 0x3FF {
                0x3FF => 0,
                n => n,
            };
            let data = off + 4..off + 4 + size;
            if data.end > block.len() {
                break;
            }
            raw ^= std::mem::take(&mut flip_next);
            if (tag >> 20) & 0x700 == 0 && block[data.clone()] == *name.as_bytes() {
                flip_next = edit(&mut block[data.clone()]);
                raw ^= flip_next;
                found += 1;
            }
            block[off..off + 4].copy_from_slice(&raw.to_be_bytes());
            if (tag >> 20) & 0x780 == 0x500 {
                crc = lfs_crc(crc, &block[off..off + 4]);
                block[off + 4..off + 8].copy_from_slice(&crc.to_le_bytes());
                crc = u32::MAX;
                before ^= ((tag >> 20) & 1) << 31;
            } else {
                crc = lfs_crc(crc, &block[off..data.end]);
            }
            off = data.end;
        }
    }
    assert!(found > 0, "{name} is not in the image");
}

/// A volume with an extension's files, and next to them an entry for every reason to skip one.
/// The forged names keep their place in the sorted directory, or littlefs would not find others.
fn hostile_volume() -> Lfs {
    let mut s = open(Dev::new());
    let mut st = ExtStore::new(&mut s);
    block_on(async {
        st.commit(
            1,
            &[Section {
                id: 2,
                data: b"state",
            }],
        )
        .await
        .unwrap();
        st.write_file("keep", b"k").await.unwrap();
    });
    for p in [
        "/victim.tmp",
        "/x/f-left.tmp",
        "/x/BBBBslash.tmp",
        "/x/zzzascii.tmp",
        "/x/AAAempty",
        "/x/DDDtype.tmp",
        "/x/EEEcase.tmp",
    ] {
        block_on(s.write_atomic(p, &mut SliceSource::new(b"1"))).unwrap();
    }
    // The longest names a path can still create: without the leading `/`, 253 bytes in `x` and
    // 255 in the root. With the path of the listing in front they do not fit; the 254 bytes do.
    for (dir, c, n) in [("x/", "n", 253), ("", "r", 255), ("", "q", 254)] {
        let p = PathBuf::try_from(format!("{dir}{}", c.repeat(n)).as_str()).unwrap();
        s.internal.vol.with_fs(|fs| fs.write(&p, b"1")).unwrap();
    }
    let mut dev = s.into_devices().0;
    forge(&mut dev, "BBBBslash.tmp", |n| {
        n.copy_from_slice(b"../victim.tmp");
        0
    });
    forge(&mut dev, "zzzascii.tmp", |n| {
        n[..3].copy_from_slice(&[0xFF, 0xC3, 0x28]);
        0
    });
    forge(&mut dev, "AAAempty", |n| {
        n.fill(0);
        0
    });
    // Type 3: neither a file (1) nor a directory (2).
    forge(&mut dev, "DDDtype.tmp", |_| 2 << 20);
    open(dev)
}

#[test]
fn hostile_names_are_skipped_and_the_others_listed() {
    let mut s = hostile_volume();
    assert!(!s.unmountable());
    let want = ["EEEcase.tmp", "f-keep", "f-left.tmp", "i01", "s0102a"];
    assert_eq!(names(&mut s, "/x"), want);
    let want = ["q".repeat(254), "victim.tmp".to_owned()];
    assert_eq!(names(&mut s, "/"), want);
}

#[test]
fn hostile_names_lead_no_clean_up_out_of_the_directory() {
    let mut s = hostile_volume();
    let mut st = ExtStore::new(&mut s);
    block_on(st.clean_up()).unwrap();
    block_on(st.remove_files(|n| n == "keep")).unwrap();
    assert_eq!(block_on(s.len("/victim.tmp")), Ok(1));
    // Upper case: no name of the store's.
    let want = ["EEEcase.tmp", "f-keep", "i01", "s0102a"];
    assert_eq!(names(&mut s, "/x"), want);
    let mut b = [0; 8];
    let n = block_on(ExtStore::new(&mut s).read_section(1, 2, &mut b));
    assert_eq!((n, &b[..5]), (Ok(5), &b"state"[..]));
}
