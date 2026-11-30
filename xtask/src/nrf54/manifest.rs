//! The backup manifest `.crc` (lines `<sha256> <size> <name>`) and the little-endian word images
//! `probe-rs read --format simple-hex b32` prints. Port of `words2bin.py`.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use super::hash::{crc32, sha256_hex};
use crate::{Error, Result};

/// Name of the manifest file.
pub const MANIFEST: &str = ".crc";
/// The file every manifest must list.
pub const REQUIRED: &str = "lfs.bin";
/// `/lfs` window: base and size in bytes.
pub const LFS_ADDR: u32 = 0x14E000;
/// Size of the `/lfs` window.
pub const LFS_SIZE: u32 = 0x17000;
/// Bond store base.
pub const BOND_ADDR: u32 = 0x14A000;
/// Size of the bond store.
pub const BOND_SIZE: u32 = 0x4000;
/// Start of the full dump.
pub const FULL_ADDR: u32 = 0x0;
/// Size of the full dump (the whole app + bond + lfs RRAM).
pub const FULL_SIZE: u32 = 0x165000;

/// The files a manifest may list, with their exact size (`None`: any). The sizes are the RRAM
/// windows, so a restore can never reach UICR.
pub const KNOWN: [(&str, Option<u32>); 4] = [
    ("lfs.bin", Some(LFS_SIZE)),
    ("bond.bin", Some(BOND_SIZE)),
    ("full.bin", Some(FULL_SIZE)),
    ("stock.hex", None),
];

fn known_size(name: &str) -> Option<Option<u32>> {
    KNOWN.iter().find(|(n, _)| *n == name).map(|(_, s)| *s)
}

/// One manifest line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Lowercase SHA-256 hex.
    pub sha: String,
    /// Size in bytes.
    pub size: u64,
    /// File name.
    pub name: String,
}

/// Parses manifest text; only known names, each once, with their window sizes.
pub fn parse_manifest(text: &str) -> Result<Vec<Entry>> {
    let mut entries: Vec<Entry> = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let n = i + 1;
        if line.trim().is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        let [sha, size_s, name] = parts.as_slice() else {
            return Err(Error::from(format!(
                "{MANIFEST} line {n}: expected '<sha256> <size> <name>'"
            )));
        };
        let sha_ok = sha.len() == 64 && sha.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'));
        let size = size_s
            .bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| size_s.parse::<u64>().ok())
            .flatten();
        let (true, Some(size)) = (sha_ok, size) else {
            return Err(Error::from(format!(
                "{MANIFEST} line {n}: bad digest or size"
            )));
        };
        let known = known_size(name);
        if known.is_none() || entries.iter().any(|e| e.name == *name) {
            return Err(Error::from(format!(
                "{MANIFEST} line {n}: bad or repeated file name"
            )));
        }
        if let Some(Some(want)) = known
            && size != u64::from(want)
        {
            return Err(Error::from(format!(
                "{MANIFEST} line {n}: {name} must be {want} bytes"
            )));
        }
        entries.push(Entry {
            sha: (*sha).to_owned(),
            size,
            name: (*name).to_owned(),
        });
    }
    Ok(entries)
}

/// Reads a regular file; a symlink at `path` is refused, and the opened file must be the one
/// that was checked.
pub fn read_regular(path: &Path) -> Result<Vec<u8>> {
    let cannot =
        |e: &dyn std::fmt::Display| Error::from(format!("cannot open {}: {e}", path.display()));
    let link = fs::symlink_metadata(path).map_err(|e| cannot(&e))?;
    if link.file_type().is_symlink() {
        return Err(cannot(&"is a symlink"));
    }
    let mut f = File::open(path).map_err(|e| cannot(&e))?;
    let meta = f.metadata().map_err(|e| cannot(&e))?;
    if !meta.is_file() {
        return Err(Error::from(format!(
            "{}: not a regular file",
            path.display()
        )));
    }
    if (meta.dev(), meta.ino()) != (link.dev(), link.ino()) {
        return Err(cannot(&"changed while opening"));
    }
    let mut data = Vec::new();
    f.read_to_end(&mut data).map_err(|e| cannot(&e))?;
    Ok(data)
}

/// Creates `path` exclusively with mode 600 and writes `data`.
pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| Error::from(format!("cannot create {}: {e}", path.display())))?;
    f.write_all(data)
        .and_then(|()| f.sync_all())
        .map_err(|e| Error::from(format!("cannot write {}: {e}", path.display())))
}

/// Checks `dir/.crc` and every file it lists.
pub fn verify_manifest(dir: &Path) -> Result<()> {
    let path = dir.join(MANIFEST);
    let raw = read_regular(&path)?;
    let text = String::from_utf8(raw)
        .ok()
        .filter(|t| t.is_ascii())
        .ok_or_else(|| Error::from(format!("{}: not ASCII", path.display())))?;
    let entries = parse_manifest(&text)?;
    if !entries.iter().any(|e| e.name == REQUIRED) {
        return Err(Error::from(format!("{MANIFEST} has no {REQUIRED} entry")));
    }
    for e in &entries {
        let data = read_regular(&dir.join(&e.name))?;
        if data.len() as u64 != e.size {
            return Err(Error::from(format!(
                "{}: size {}, manifest says {}",
                e.name,
                data.len(),
                e.size
            )));
        }
        if sha256_hex(&data) != e.sha {
            return Err(Error::from(format!("{}: SHA-256 mismatch", e.name)));
        }
    }
    Ok(())
}

/// Whether the manifest in `dir` lists `name` (the manifest must already verify).
pub fn lists(dir: &Path, name: &str) -> Result<bool> {
    let text = String::from_utf8_lossy(&read_regular(&dir.join(MANIFEST))?).into_owned();
    Ok(parse_manifest(&text)?.iter().any(|e| e.name == name))
}

/// Writes `dir/.crc` (mode 600) for the named files.
pub fn make_manifest(dir: &Path, names: &[&str]) -> Result<()> {
    if !names.contains(&REQUIRED) {
        return Err(Error::from(format!("{REQUIRED} must be listed")));
    }
    let mut text = String::new();
    for name in names {
        let Some(want) = known_size(name) else {
            return Err(Error::from(format!("{name}: not a manifest file name")));
        };
        let data = read_regular(&dir.join(name))?;
        if let Some(want) = want
            && data.len() != want as usize
        {
            return Err(Error::from(format!(
                "{name}: must be {want} bytes, is {}",
                data.len()
            )));
        }
        text.push_str(&format!("{} {} {name}\n", sha256_hex(&data), data.len()));
    }
    let tmp = dir.join(format!("{MANIFEST}.new"));
    match fs::remove_file(&tmp) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(Error::from(format!("cannot write manifest: {e}")));
        }
        _ => {}
    }
    write_private(&tmp, text.as_bytes())?;
    fs::rename(&tmp, dir.join(MANIFEST))
        .map_err(|e| Error::from(format!("cannot write manifest: {e}")))
}

/// Parses exactly `expected` 32-bit hex words (`DEADBEEF` or `0xDEADBEEF`) into little-endian
/// bytes, which is memory order for a `b32` read on a Cortex-M.
pub fn words_to_bytes(text: &str, expected: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(expected * 4);
    let mut count = 0usize;
    for tok in text.split_whitespace() {
        let digits = tok
            .strip_prefix("0x")
            .or_else(|| tok.strip_prefix("0X"))
            .unwrap_or(tok);
        if digits.len() != 8 || !digits.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(Error::from(format!("word {count}: not a 32-bit hex word")));
        }
        let word = u32::from_str_radix(digits, 16).expect("eight hex digits fit a u32");
        out.extend_from_slice(&word.to_le_bytes());
        count += 1;
    }
    if count != expected {
        return Err(Error::from(format!(
            "expected {expected} words, got {count}"
        )));
    }
    Ok(out)
}

/// CRC-32 as eight lowercase hex digits, the form the backup tool compares.
pub fn crc_hex(data: &[u8]) -> String {
    format!("{:08x}", crc32(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA_A: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("xtask-manifest-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn windows_are_the_documented_ones() {
        assert_eq!(LFS_ADDR + LFS_SIZE, FULL_SIZE);
        assert_eq!(BOND_ADDR + BOND_SIZE, LFS_ADDR);
        assert_eq!(LFS_SIZE / 4, 23552);
        assert_eq!(BOND_SIZE / 4, 4096);
        assert_eq!(FULL_SIZE / 4, 365568);
        // Nothing reaches UICR at 0x00FFD000.
        const { assert!(FULL_ADDR + FULL_SIZE < 0x00FF_D000) };
    }

    #[test]
    fn parse_accepts_a_good_manifest() {
        let text = format!("{SHA_A} 94208 lfs.bin\n\n{SHA_A} 123 stock.hex\n");
        let e = parse_manifest(&text).unwrap();
        assert_eq!(e.len(), 2);
        assert_eq!(e[1].name, "stock.hex");
    }

    #[test]
    fn parse_refuses_bad_lines() {
        let bad = |t: String| parse_manifest(&t).unwrap_err().to_string();
        assert!(bad(format!("{SHA_A} 94208")).contains("expected"));
        assert!(bad(format!("{} 94208 lfs.bin", SHA_A.to_uppercase())).contains("bad digest"));
        assert!(bad(format!("{SHA_A} -1 lfs.bin")).contains("bad digest"));
        assert!(bad(format!("{SHA_A} 94208 other.bin")).contains("bad or repeated"));
        assert!(bad(format!("{SHA_A} 94208 lfs.bin\n{SHA_A} 94208 lfs.bin")).contains("repeated"));
        assert!(bad(format!("{SHA_A} 5 lfs.bin")).contains("must be 94208 bytes"));
        assert!(bad(format!("{SHA_A} 5 full.bin")).contains("must be 1462272 bytes"));
        assert!(bad(format!("{SHA_A} 5 ../lfs.bin")).contains("bad or repeated"));
    }

    #[test]
    fn make_then_verify_then_detect_tampering() {
        let d = tmpdir("roundtrip");
        fs::write(d.join("lfs.bin"), vec![7u8; LFS_SIZE as usize]).unwrap();
        make_manifest(&d, &["lfs.bin"]).unwrap();
        verify_manifest(&d).unwrap();
        assert!(lists(&d, "lfs.bin").unwrap());
        assert!(!lists(&d, "full.bin").unwrap());
        let mode = fs::metadata(d.join(MANIFEST)).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600);
        // One flipped byte: same size, different digest.
        let mut data = fs::read(d.join("lfs.bin")).unwrap();
        data[100] ^= 1;
        fs::write(d.join("lfs.bin"), &data).unwrap();
        let err = verify_manifest(&d).unwrap_err().to_string();
        assert!(err.contains("SHA-256 mismatch"), "{err}");
        data.pop();
        fs::write(d.join("lfs.bin"), &data).unwrap();
        assert!(
            verify_manifest(&d)
                .unwrap_err()
                .to_string()
                .contains("size")
        );
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn make_refuses_wrong_sizes_and_names() {
        let d = tmpdir("make");
        fs::write(d.join("lfs.bin"), [0u8; 4]).unwrap();
        assert!(
            make_manifest(&d, &["lfs.bin"])
                .unwrap_err()
                .to_string()
                .contains("must be")
        );
        assert!(
            make_manifest(&d, &["bond.bin"])
                .unwrap_err()
                .to_string()
                .contains("must be listed")
        );
        fs::write(d.join("x.bin"), [0u8; 4]).unwrap();
        assert!(make_manifest(&d, &["lfs.bin", "x.bin"]).is_err());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn verify_refuses_missing_manifest_symlinks_and_no_lfs() {
        let d = tmpdir("verify");
        assert!(verify_manifest(&d).is_err());
        fs::write(d.join("bond.bin"), vec![0u8; BOND_SIZE as usize]).unwrap();
        make_manifest(&d, &["lfs.bin"]).unwrap_err();
        fs::write(
            d.join(MANIFEST),
            format!(
                "{} {BOND_SIZE} bond.bin\n",
                sha256_hex(&vec![0u8; BOND_SIZE as usize])
            ),
        )
        .unwrap();
        assert!(
            verify_manifest(&d)
                .unwrap_err()
                .to_string()
                .contains("no lfs.bin")
        );
        // A symlinked backup file is refused even when its content is right.
        let real = d.join("real");
        fs::write(&real, vec![0u8; LFS_SIZE as usize]).unwrap();
        std::os::unix::fs::symlink(&real, d.join("lfs.bin")).unwrap();
        let line = format!(
            "{} {LFS_SIZE} lfs.bin\n",
            sha256_hex(&vec![0u8; LFS_SIZE as usize])
        );
        fs::write(d.join(MANIFEST), line).unwrap();
        assert!(
            verify_manifest(&d)
                .unwrap_err()
                .to_string()
                .contains("symlink")
        );
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn words_are_little_endian() {
        let b = words_to_bytes("DEADBEEF 0x00000001\n0Xcafef00d", 3).unwrap();
        assert_eq!(
            b,
            [0xEF, 0xBE, 0xAD, 0xDE, 1, 0, 0, 0, 0x0D, 0xF0, 0xFE, 0xCA]
        );
        assert_eq!(words_to_bytes("", 0).unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn words_refuse_bad_input() {
        let e = |t: &str, n| words_to_bytes(t, n).unwrap_err().to_string();
        assert!(e("DEADBEEF", 2).contains("expected 2 words, got 1"));
        assert!(
            e("DEADBEEF 1", 1).contains("expected 1 words, got 2")
                || e("DEADBEEF 1", 1).contains("not a 32-bit")
        );
        assert!(e("DEADBEE", 1).contains("not a 32-bit"));
        assert!(e("DEADBEEF0", 1).contains("not a 32-bit"));
        assert!(e("GEADBEEF", 1).contains("not a 32-bit"));
        assert!(e("0x", 1).contains("not a 32-bit"));
    }

    #[test]
    fn crc_hex_is_eight_digits() {
        assert_eq!(crc_hex(b""), "00000000");
        assert_eq!(crc_hex(b"123456789"), "cbf43926");
    }
}
