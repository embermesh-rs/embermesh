//! The ustar container of a backup: regular files at the root, mode 0600, uid and gid 0.
//!
//! The reader is strict. It takes only regular files with plain names (no `/`, no `..`), no
//! duplicates, no long-name or pax extensions, and bounded sizes. It borrows from the input.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use zeroize::Zeroizing;

use crate::{Error, ErrorKind, Result};

/// Bytes of one tar block.
pub const BLOCK: usize = 512;
/// The most entries an archive may have.
pub const MAX_ENTRIES: usize = 32;
/// The longest name (ustar's name field, without the prefix field).
pub const MAX_NAME: usize = 100;
/// The most bytes of data one entry may have, and the biggest the 11-digit size field holds is
/// far larger; this is what a backup needs (a 16 MB flash plus margin).
pub const MAX_ENTRY: usize = 32 * 1024 * 1024;
/// The most bytes of tar that are read.
pub const MAX_TAR: usize = 64 * 1024 * 1024;

fn err(msg: impl Into<String>) -> Error {
    Error::new(ErrorKind::Tar, msg)
}

/// One file of an archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry<'a> {
    /// The file name.
    pub name: &'a str,
    /// The contents.
    pub data: &'a [u8],
}

/// Whether `name` is a plain file name for an archive: 1 to 100 printable ASCII characters,
/// no `/`, not `.` or `..`.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|c| c.is_ascii_graphic() && c != b'/' && c != b'\\')
}

fn put_octal(field: &mut [u8], v: u64) {
    // `len - 1` octal digits, zero padded, then NUL.
    let n = field.len() - 1;
    let mut v = v;
    for slot in field[..n].iter_mut().rev() {
        *slot = b'0' + (v & 7) as u8;
        v >>= 3;
    }
    field[n] = 0;
}

/// A zeroed buffer of exactly `len` bytes, or [`ErrorKind::NoMemory`] if it cannot be had.
/// `Vec` growth would abort (the web build is `panic=abort`), so every large buffer of this
/// crate is made here, once, at its final size.
pub(crate) fn zeroed(len: usize) -> Result<Zeroizing<Vec<u8>>> {
    let mut buf = Zeroizing::new(Vec::new());
    buf.try_reserve_exact(len)
        .map_err(|_| Error::new(ErrorKind::NoMemory, "out of memory"))?;
    buf.resize(len, 0);
    Ok(buf)
}

/// Builds a tar of regular files (mode 0600, uid/gid 0, mtime 0), ended by two zero blocks.
///
/// The buffer is allocated once, at its final size, and zeroed if the call fails half way.
///
/// # Errors
///
/// A name that is not [`valid_name`] or is repeated, more than [`MAX_ENTRIES`] files, a file
/// over [`MAX_ENTRY`], a tar over [`MAX_TAR`] (one that [`unpack`] would refuse), or
/// [`ErrorKind::NoMemory`] when the buffer cannot be allocated.
pub fn pack(files: &[(&str, &[u8])]) -> Result<Vec<u8>> {
    if files.len() > MAX_ENTRIES {
        return Err(err("too many files"));
    }
    let mut total = 2 * BLOCK;
    for (i, (name, data)) in files.iter().enumerate() {
        if !valid_name(name) {
            return Err(err(format!("bad file name {name:?}")));
        }
        if files[..i].iter().any(|(n, _)| n == name) {
            return Err(err(format!("repeated file name {name}")));
        }
        if data.len() > MAX_ENTRY {
            return Err(err(format!("{name} is too big")));
        }
        // At most 32 entries of at most 32 MiB each: no overflow.
        total += BLOCK + data.len().next_multiple_of(BLOCK);
    }
    if total > MAX_TAR {
        return Err(err("the tar would be too big"));
    }
    // Zero blocks are the padding and the end marker, so only headers and data are written.
    let mut out = zeroed(total)?;
    let mut pos = 0;
    for (name, data) in files {
        let h = &mut out[pos..pos + BLOCK];
        h[..name.len()].copy_from_slice(name.as_bytes());
        put_octal(&mut h[100..108], 0o600);
        put_octal(&mut h[108..116], 0);
        put_octal(&mut h[116..124], 0);
        put_octal(&mut h[124..136], data.len() as u64);
        put_octal(&mut h[136..148], 0);
        h[156] = b'0';
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        put_octal(&mut h[329..337], 0);
        put_octal(&mut h[337..345], 0);
        h[148..156].fill(b' ');
        let sum: u32 = h.iter().map(|b| u32::from(*b)).sum();
        put_octal(&mut h[148..155], u64::from(sum));
        h[155] = b' ';
        pos += BLOCK;
        out[pos..pos + data.len()].copy_from_slice(data);
        pos += data.len().next_multiple_of(BLOCK);
    }
    Ok(core::mem::take(&mut *out))
}

/// Reads an octal number field (digits, then NULs or spaces).
fn octal(field: &[u8]) -> Option<u64> {
    let end = field
        .iter()
        .position(|c| *c == 0 || *c == b' ')
        .unwrap_or(field.len());
    let (digits, rest) = field.split_at(end);
    if digits.is_empty() || !rest.iter().all(|c| *c == 0 || *c == b' ') {
        return None;
    }
    digits.iter().try_fold(0u64, |acc, c| {
        let d = c.checked_sub(b'0').filter(|d| *d < 8)?;
        acc.checked_mul(8)?.checked_add(u64::from(d))
    })
}

/// Reads a tar. Entries borrow from `tar`.
///
/// # Errors
///
/// Input over [`MAX_TAR`]; a truncated header or body; a bad checksum, magic or number; an
/// entry that is not a regular file; a name that is not [`valid_name`] or has a prefix; a
/// repeated name; more than [`MAX_ENTRIES`] entries; an entry over [`MAX_ENTRY`]; data after the
/// end blocks.
pub fn unpack(tar: &[u8]) -> Result<Vec<Entry<'_>>> {
    if tar.len() > MAX_TAR {
        return Err(err("the tar is too big"));
    }
    let mut out: Vec<Entry<'_>> = Vec::new();
    let mut pos = 0usize;
    while pos < tar.len() {
        let Some(h) = tar.get(pos..pos + BLOCK) else {
            return Err(err("truncated tar: partial header"));
        };
        if h.iter().all(|b| *b == 0) {
            if tar[pos..].iter().any(|b| *b != 0) {
                return Err(err("data after the end of the tar"));
            }
            return Ok(out);
        }
        if out.len() >= MAX_ENTRIES {
            return Err(err("too many entries"));
        }
        let want = octal(&h[148..156]).ok_or_else(|| err("bad header checksum field"))?;
        let sum: u64 = h
            .iter()
            .enumerate()
            .map(|(i, b)| {
                if (148..156).contains(&i) {
                    32
                } else {
                    u64::from(*b)
                }
            })
            .sum();
        if sum != want {
            return Err(err("bad header checksum"));
        }
        if &h[257..262] != b"ustar" {
            return Err(err("not a ustar header"));
        }
        if !matches!(h[156], b'0' | 0) {
            return Err(err("an entry is not a regular file"));
        }
        if h[345..500].iter().any(|b| *b != 0) {
            return Err(err("an entry has a name prefix"));
        }
        let name_end = h[..MAX_NAME]
            .iter()
            .position(|b| *b == 0)
            .unwrap_or(MAX_NAME);
        // Strict: after the name the field is all NULs (no hidden bytes behind the first NUL).
        if h[name_end..MAX_NAME].iter().any(|b| *b != 0) {
            return Err(err("the name field has bytes after its NUL"));
        }
        let name = core::str::from_utf8(&h[..name_end])
            .ok()
            .filter(|n| valid_name(n))
            .ok_or_else(|| err("bad file name in the tar"))?;
        if out.iter().any(|e| e.name == name) {
            return Err(err(format!("repeated file name {name}")));
        }
        let size = octal(&h[124..136])
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n <= MAX_ENTRY)
            .ok_or_else(|| err(format!("{name}: bad or oversized size")))?;
        let start = pos + BLOCK;
        let end = start
            .checked_add(size)
            .filter(|e| *e <= tar.len())
            .ok_or_else(|| err(format!("{name}: truncated tar")))?;
        let padded = start
            .checked_add(size.next_multiple_of(BLOCK))
            .ok_or_else(|| err("tar too big"))?;
        // A missing tail of padding is a truncation too, unless the file ends at the data.
        if padded > tar.len() && end != tar.len() {
            return Err(err(format!("{name}: truncated tar")));
        }
        out.push(Entry {
            name,
            data: &tar[start..end],
        });
        pos = padded.min(tar.len());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;
    use alloc::vec;

    fn one(name: &str, data: &[u8]) -> Vec<u8> {
        pack(&[(name, data)]).unwrap()
    }

    fn fix_sum(h: &mut [u8]) {
        h[148..156].fill(b' ');
        let sum: u32 = h[..BLOCK].iter().map(|b| u32::from(*b)).sum();
        put_octal(&mut h[148..155], u64::from(sum));
        h[155] = b' ';
    }

    fn msg(t: &[u8]) -> String {
        unpack(t).unwrap_err().to_string()
    }

    #[test]
    fn round_trip_and_layout() {
        let t = pack(&[("a.bin", b"hello"), ("b", b""), ("c", &[7u8; 512])]).unwrap();
        assert_eq!(t.len(), 512 + 512 + 512 + 512 + 512 + 1024);
        assert!(t.len().is_multiple_of(BLOCK));
        let e = unpack(&t).unwrap();
        assert_eq!(e.len(), 3);
        assert_eq!((e[0].name, e[0].data), ("a.bin", &b"hello"[..]));
        assert_eq!(e[1].data.len(), 0);
        assert_eq!(e[2].data, &[7u8; 512][..]);
        // mode 0600, uid/gid 0, regular file, ustar.
        assert_eq!(&t[100..108], b"0000600\0");
        assert_eq!(&t[108..116], b"0000000\0");
        assert_eq!(t[156], b'0');
        assert_eq!(&t[257..265], b"ustar\x0000");
        assert_eq!(unpack(&pack(&[]).unwrap()).unwrap().len(), 0);
        assert_eq!(unpack(&[]).unwrap().len(), 0);
    }

    #[test]
    fn matches_a_checksum_computed_independently() {
        // The checksum of this header is the sum of its bytes with the field as spaces.
        let t = one("x", b"1");
        let sum: u32 = t[..BLOCK]
            .iter()
            .enumerate()
            .map(|(i, b)| {
                if (148..156).contains(&i) {
                    32
                } else {
                    u32::from(*b)
                }
            })
            .sum();
        assert_eq!(octal(&t[148..156]), Some(u64::from(sum)));
    }

    #[test]
    fn names_with_paths_dots_and_junk_are_refused_both_ways() {
        for bad in [
            "",
            ".",
            "..",
            "../x",
            "a/b",
            "/etc/passwd",
            "a\\b",
            "a b\u{e9}",
            "a\nb",
        ] {
            assert!(pack(&[(bad, b"")]).is_err(), "{bad:?}");
        }
        assert!(pack(&[(&"n".repeat(101), b"")]).is_err());
        assert!(pack(&[(&"n".repeat(100), b"")]).is_ok());
        // Hand-made headers with the same names.
        for bad in ["..", "../x", "a/b", "/abs", ".", "./x"] {
            let mut t = one("ok", b"");
            t[..100].fill(0);
            t[..bad.len()].copy_from_slice(bad.as_bytes());
            fix_sum(&mut t);
            assert!(msg(&t).contains("bad file name"), "{bad}");
        }
        // A name with no NUL in its 100 bytes is fine at exactly 100, and a non-UTF-8 one is not.
        let mut t = one("ok", b"");
        t[0] = 0xFF;
        fix_sum(&mut t);
        assert!(unpack(&t).is_err());
    }

    #[test]
    fn the_name_field_is_all_nul_after_the_name() {
        let mut t = one("ok", b"");
        t[50] = b'x';
        fix_sum(&mut t);
        assert!(msg(&t).contains("after its NUL"));
        // The last byte of the field too; a clean field is fine.
        let mut t = one("ok", b"");
        t[99] = 1;
        fix_sum(&mut t);
        assert!(msg(&t).contains("after its NUL"));
        assert!(unpack(&one("ok", b"")).is_ok());
        // A name that fills the field has no padding to check.
        let full = "n".repeat(MAX_NAME);
        assert_eq!(unpack(&one(&full, b"x")).unwrap()[0].name, full);
    }

    #[test]
    fn allocation_failure_is_an_error_not_an_abort() {
        // More than a Vec can ever hold: try_reserve_exact says no instead of aborting.
        let e = zeroed(isize::MAX as usize).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::NoMemory);
        assert_eq!(e.kind().code(), "E_NO_MEMORY");
        assert_eq!(zeroed(0).unwrap().len(), 0);
        assert_eq!(zeroed(1000).unwrap().len(), 1000);
    }

    #[test]
    fn pack_at_the_caps() {
        // One entry at the cap packs and unpacks; one byte over does not.
        let big = vec![0xA5u8; MAX_ENTRY];
        let t = pack(&[("big", &big)]).unwrap();
        assert_eq!(t.len(), BLOCK + MAX_ENTRY + 2 * BLOCK);
        assert_eq!(unpack(&t).unwrap()[0].data.len(), MAX_ENTRY);
        let over = vec![0u8; MAX_ENTRY + 1];
        assert!(
            pack(&[("big", &over)])
                .unwrap_err()
                .to_string()
                .contains("too big")
        );
        // Two at the cap are a tar that unpack refuses, so pack refuses them first.
        let e = pack(&[("a", &big), ("b", &big)]).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Tar);
        assert!(e.to_string().contains("would be too big"));
        // The entry count cap.
        let names: Vec<String> = (0..=MAX_ENTRIES).map(|i| i.to_string()).collect();
        let many: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b""[..])).collect();
        assert!(pack(&many).is_err());
        assert!(pack(&many[..MAX_ENTRIES]).is_ok());
    }

    #[test]
    fn duplicates_and_too_many_entries() {
        assert!(pack(&[("a", b""), ("a", b"")]).is_err());
        let mut t = pack(&[("a", b"x")]).unwrap();
        t.truncate(1024);
        let again = t.clone();
        t.extend_from_slice(&again);
        t.resize(t.len() + 1024, 0);
        assert!(msg(&t).contains("repeated"));
        let names: Vec<String> = (0..=MAX_ENTRIES).map(|i| format!("f{i}")).collect();
        let files: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b""[..])).collect();
        assert!(pack(&files).is_err());
        let ok: Vec<(&str, &[u8])> = files[..MAX_ENTRIES].to_vec();
        let t = pack(&ok).unwrap();
        assert_eq!(unpack(&t).unwrap().len(), MAX_ENTRIES);
        // One past the cap in a tar built by hand.
        let mut big = Vec::new();
        for n in &names {
            big.extend_from_slice(&one(n, b"")[..BLOCK]);
        }
        big.resize(big.len() + 1024, 0);
        assert!(msg(&big).contains("too many"));
    }

    #[test]
    fn other_entry_types_prefixes_and_bad_headers_are_refused() {
        for ty in *b"123456xgLK" {
            let mut t = one("a", b"");
            t[156] = ty;
            fix_sum(&mut t);
            assert!(msg(&t).contains("not a regular"), "{}", ty as char);
        }
        let mut t = one("a", b"");
        t[345] = b'd';
        fix_sum(&mut t);
        assert!(msg(&t).contains("prefix"));
        let mut t = one("a", b"");
        t[257] = b'X';
        fix_sum(&mut t);
        assert!(msg(&t).contains("ustar"));
        let mut t = one("a", b"");
        t[0] ^= 1;
        assert!(msg(&t).contains("checksum"));
        let mut t = one("a", b"");
        t[148] = b'z';
        assert!(msg(&t).contains("checksum"));
        // Type flag NUL (old tar) is a regular file.
        let mut t = one("a", b"");
        t[156] = 0;
        fix_sum(&mut t);
        assert!(unpack(&t).is_ok());
    }

    #[test]
    fn wrong_and_oversized_sizes_and_truncations() {
        let t = one("a", &[1u8; 700]);
        // Every cut inside the entry fails; cuts at the end blocks are an unterminated tar,
        // which is accepted only at a block boundary after the last entry.
        for n in 1..(512 + 1024) {
            if n == 512 + 700 {
                continue;
            }
            assert!(unpack(&t[..n]).is_err(), "cut at {n}");
        }
        assert!(unpack(&t[..512 + 1024]).is_ok());
        assert!(unpack(&t[..512 + 700]).is_ok());
        // Size field larger than the data.
        let mut b = t.clone();
        put_octal(&mut b[124..136], 5000);
        fix_sum(&mut b);
        assert!(msg(&b).contains("truncated"));
        // Over the entry cap, base-256 encoding, junk digits, empty field.
        let mut b = t.clone();
        put_octal(&mut b[124..136], (MAX_ENTRY + 1) as u64);
        fix_sum(&mut b);
        assert!(msg(&b).contains("oversized"));
        for junk in [
            &b"\x80\0\0\0\0\0\0\0\0\0\x10\0"[..],
            b"99999999999\0",
            b"           \0",
            b"7777777777777",
        ] {
            let mut b = t.clone();
            b[124..124 + junk.len().min(12)].copy_from_slice(&junk[..junk.len().min(12)]);
            fix_sum(&mut b);
            assert!(unpack(&b).is_err());
        }
        let big = vec![0u8; MAX_TAR + 1];
        assert!(msg(&big).contains("too big"));
    }

    #[test]
    fn trailing_data_after_the_end_is_refused() {
        let mut t = one("a", b"x");
        t.extend_from_slice(&[0; 512]);
        assert!(unpack(&t).is_ok());
        t.push(1);
        assert!(msg(&t).contains("after the end"));
        // Ten-block padding as GNU tar writes it.
        let mut t = one("a", b"x");
        t.resize(10240, 0);
        assert_eq!(unpack(&t).unwrap().len(), 1);
    }

    #[test]
    fn garbage_never_panics() {
        let mut x = 0x1234_5678u32;
        for len in [1usize, 100, 511, 512, 513, 1024, 2000] {
            for _ in 0..50 {
                let junk: Vec<u8> = (0..len)
                    .map(|_| {
                        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        (x >> 24) as u8
                    })
                    .collect();
                let _ = unpack(&junk);
            }
        }
    }
}
