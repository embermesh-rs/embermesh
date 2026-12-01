//! The backup manifest `.crc` (lines `<sha256> <size> <name>`) and the little-endian word images
//! `probe-rs read --format simple-hex b32` prints. Port of `words2bin.py`.

use std::fs;
use std::path::Path;

use super::hash::{crc32, sha256_hex};
use super::layout::{ESP32S3, Layout};
use super::safety::{read_regular, write_private};
use crate::{Error, Result};

/// Name of the manifest file.
pub const MANIFEST: &str = ".crc";
/// The file every manifest must list.
pub const REQUIRED: &str = "lfs.bin";
/// The file that names the board a backup was made for.
pub const BOARD_FILE: &str = "board.txt";

/// The exact size of a file a manifest may list for this layout (`None`: any size), or `None` in
/// the outer option if the name is not allowed. `board.txt` is allowed everywhere.
fn known_size(layout: &Layout, name: &str) -> Option<Option<u32>> {
    if name == BOARD_FILE {
        return Some(None);
    }
    layout.file(name).map(|f| f.size)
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
pub fn parse_manifest(text: &str, layout: &Layout) -> Result<Vec<Entry>> {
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
        let known = known_size(layout, name);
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

/// Checks `dir/.crc` and every file it lists.
pub fn verify_manifest(dir: &Path, layout: &Layout) -> Result<()> {
    let path = dir.join(MANIFEST);
    let raw = read_regular(&path)?;
    let text = String::from_utf8(raw)
        .ok()
        .filter(|t| t.is_ascii())
        .ok_or_else(|| Error::from(format!("{}: not ASCII", path.display())))?;
    let entries = parse_manifest(&text, layout)?;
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
pub fn lists(dir: &Path, layout: &Layout, name: &str) -> Result<bool> {
    let text = String::from_utf8_lossy(&read_regular(&dir.join(MANIFEST))?).into_owned();
    Ok(parse_manifest(&text, layout)?
        .iter()
        .any(|e| e.name == name))
}

/// Writes `dir/.crc` (mode 600) for the named files.
pub fn make_manifest(dir: &Path, layout: &Layout, names: &[&str]) -> Result<()> {
    if !names.contains(&REQUIRED) {
        return Err(Error::from(format!("{REQUIRED} must be listed")));
    }
    let mut text = String::new();
    for name in names {
        let Some(want) = known_size(layout, name) else {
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

/// The text of `board.txt` for a backup made for `layout`.
pub fn board_text(layout: &Layout) -> String {
    board_text_from(layout, "xtask backup", None)
}

/// The text of `board.txt` with a given `source` line (what made the backup, and for the
/// nRF52840 what the bootloader said it was). The source is cut to one line of printable ASCII.
pub fn board_text_from(layout: &Layout, source: &str, device: Option<&str>) -> String {
    let source: String = source
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '?'
            }
        })
        .take(200)
        .collect();
    // The node a backup was read from (see `device_fits`). Callers that make a backup check the
    // id first, so a backup is never silently unbound from its node.
    let device = device
        .filter(|d| device_fits(layout, d))
        .map_or_else(String::new, |d| format!("device={d}\n"));
    format!(
        "format=1\nboard={}\nchip={}\nsource={source}\n{device}",
        layout.board, layout.chip
    )
}

/// Whether `d` is a device id as `board.txt` records it: uppercase hex digits, 16 for an nRF
/// chip's device id, 12 for an ESP32-S3 MAC address.
pub fn valid_device(d: &str) -> bool {
    matches!(d.len(), 12 | 16) && d.bytes().all(|c| matches!(c, b'0'..=b'9' | b'A'..=b'F'))
}

/// Whether `d` is a device id of the kind `layout`'s chip has: a 12-digit MAC on the ESP32-S3,
/// a 16-digit device id elsewhere.
pub fn device_fits(layout: &Layout, d: &str) -> bool {
    let want = if layout.chip == ESP32S3 { 12 } else { 16 };
    d.len() == want && valid_device(d)
}

/// Checks which board a verified backup in `dir` was made for. The manifest must already verify.
///
/// A backup that lists `board.txt` must be for `layout`'s board and chip. A backup without it is
/// a legacy backup, accepted for the XIAO nRF54L15 (`xiao54`) only; the LR2021 carrier requires
/// it. A `board.txt` the manifest does not
/// list is not trusted and is refused. Returns the `device` line (the id of the node the backup
/// was read from) if there is one.
pub fn check_board(dir: &Path, layout: &Layout) -> Result<Option<String>> {
    let listed = lists(dir, layout, BOARD_FILE)?;
    let present = fs::symlink_metadata(dir.join(BOARD_FILE)).is_ok();
    if !listed {
        if present {
            return Err(Error::from(format!(
                "{BOARD_FILE} is not in the manifest; refusing"
            )));
        }
        return if layout.board == crate::table::Board::Xiao54 {
            Ok(None)
        } else {
            Err(Error::from(format!(
                "backup has no {BOARD_FILE}; only legacy xiao-nrf54l15 backups may lack it, \
                 this is {}",
                layout.board
            )))
        };
    }
    let text = String::from_utf8(read_regular(&dir.join(BOARD_FILE))?)
        .ok()
        .filter(|t| t.is_ascii())
        .ok_or_else(|| Error::from(format!("{BOARD_FILE}: not ASCII")))?;
    let (mut format, mut board, mut chip, mut source, mut device) = (None, None, None, None, None);
    for line in text.lines().filter(|l| !l.is_empty()) {
        let bad = || Error::from(format!("{BOARD_FILE}: bad line"));
        let (k, v) = line.split_once('=').ok_or_else(bad)?;
        let slot = match k {
            "format" => &mut format,
            "board" => &mut board,
            "chip" => &mut chip,
            "source" => &mut source,
            "device" => &mut device,
            _ => return Err(bad()),
        };
        if slot.replace(v).is_some() {
            return Err(Error::from(format!("{BOARD_FILE}: repeated key {k}")));
        }
    }
    if format != Some("1") {
        return Err(Error::from(format!("{BOARD_FILE}: unsupported format")));
    }
    let (Some(board), Some(chip), Some(_)) = (board, chip, source) else {
        return Err(Error::from(format!("{BOARD_FILE}: missing key")));
    };
    if board != layout.board.name() || chip != layout.chip {
        return Err(Error::from(format!(
            "backup is for board {board:?} ({chip:?}), not {}; refusing",
            layout.board
        )));
    }
    if let Some(d) = device
        && !device_fits(layout, d)
    {
        return Err(Error::from(format!("{BOARD_FILE}: bad device id")));
    }
    Ok(device.map(str::to_owned))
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
    use crate::backup::layout::layout;
    use crate::table::Board;
    use std::os::unix::fs::MetadataExt;

    const LFS_SIZE: u32 = 0x17000;
    const BOND_SIZE: u32 = 0x4000;

    fn xl() -> &'static Layout {
        layout(Board::Xiao54)
    }

    const SHA_A: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("xtask-manifest-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn parse_accepts_a_good_manifest() {
        let text = format!("{SHA_A} 94208 lfs.bin\n\n{SHA_A} 123 stock.hex\n");
        let e = parse_manifest(&text, xl()).unwrap();
        assert_eq!(e.len(), 2);
        assert_eq!(e[1].name, "stock.hex");
    }

    #[test]
    fn parse_refuses_bad_lines() {
        let bad = |t: String| parse_manifest(&t, xl()).unwrap_err().to_string();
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
        make_manifest(&d, xl(), &["lfs.bin"]).unwrap();
        verify_manifest(&d, xl()).unwrap();
        assert!(lists(&d, xl(), "lfs.bin").unwrap());
        assert!(!lists(&d, xl(), "full.bin").unwrap());
        let mode = fs::metadata(d.join(MANIFEST)).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600);
        // One flipped byte: same size, different digest.
        let mut data = fs::read(d.join("lfs.bin")).unwrap();
        data[100] ^= 1;
        fs::write(d.join("lfs.bin"), &data).unwrap();
        let err = verify_manifest(&d, xl()).unwrap_err().to_string();
        assert!(err.contains("SHA-256 mismatch"), "{err}");
        data.pop();
        fs::write(d.join("lfs.bin"), &data).unwrap();
        assert!(
            verify_manifest(&d, xl())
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
            make_manifest(&d, xl(), &["lfs.bin"])
                .unwrap_err()
                .to_string()
                .contains("must be")
        );
        assert!(
            make_manifest(&d, xl(), &["bond.bin"])
                .unwrap_err()
                .to_string()
                .contains("must be listed")
        );
        fs::write(d.join("x.bin"), [0u8; 4]).unwrap();
        assert!(make_manifest(&d, xl(), &["lfs.bin", "x.bin"]).is_err());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn verify_refuses_missing_manifest_symlinks_and_no_lfs() {
        let d = tmpdir("verify");
        assert!(verify_manifest(&d, xl()).is_err());
        fs::write(d.join("bond.bin"), vec![0u8; BOND_SIZE as usize]).unwrap();
        make_manifest(&d, xl(), &["lfs.bin"]).unwrap_err();
        fs::write(
            d.join(MANIFEST),
            format!(
                "{} {BOND_SIZE} bond.bin\n",
                sha256_hex(&vec![0u8; BOND_SIZE as usize])
            ),
        )
        .unwrap();
        assert!(
            verify_manifest(&d, xl())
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
            verify_manifest(&d, xl())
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
    fn device_ids_are_16_hex_on_nrf_and_12_hex_on_esp32s3() {
        use crate::backup::layout::XIAO_S3;
        assert!(valid_device("0123456789ABCDEF"));
        assert!(valid_device("123456789ABC"));
        for bad in [
            "",
            "0123456789abcdef",
            "12:34:56:78:9A:BC",
            "123456789AB",
            "0123456789ABCDEF0",
        ] {
            assert!(!valid_device(bad), "{bad}");
        }
        assert!(device_fits(xl(), "0123456789ABCDEF"));
        assert!(!device_fits(xl(), "123456789ABC"));
        assert!(device_fits(&XIAO_S3, "123456789ABC"));
        assert!(!device_fits(&XIAO_S3, "0123456789ABCDEF"));
        let t = board_text_from(&XIAO_S3, "s", Some("123456789ABC"));
        assert!(t.contains("board=xiao-esp32s3\nchip=ESP32-S3\n"), "{t}");
        assert!(t.ends_with("device=123456789ABC\n"), "{t}");
    }

    #[test]
    fn check_board_refuses_a_device_id_of_the_wrong_kind() {
        use crate::backup::layout::XIAO_S3;
        let d = tmpdir("devkind");
        let size = XIAO_S3.file("lfs.bin").unwrap().size.unwrap() as usize;
        fs::write(d.join("lfs.bin"), vec![0u8; size]).unwrap();
        let text =
            "format=1\nboard=xiao-esp32s3\nchip=ESP32-S3\nsource=x\ndevice=0123456789ABCDEF\n";
        fs::write(d.join(BOARD_FILE), text).unwrap();
        make_manifest(&d, &XIAO_S3, &["lfs.bin", BOARD_FILE]).unwrap();
        let e = check_board(&d, &XIAO_S3).unwrap_err().to_string();
        assert!(e.contains("bad device id"), "{e}");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn crc_hex_is_eight_digits() {
        assert_eq!(crc_hex(b""), "00000000");
        assert_eq!(crc_hex(b"123456789"), "cbf43926");
    }
}
