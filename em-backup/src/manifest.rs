//! The backup manifest `.crc` (lines `<sha256> <size> <name>`) and `board.txt`.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::layout::{ESP32S3, Layout};
use crate::sha256::sha256_hex;
use crate::{Error, ErrorKind, Result};

/// Name of the manifest file.
pub const MANIFEST: &str = ".crc";
/// The file every manifest must list.
pub const REQUIRED: &str = "lfs.bin";
/// The file that names the board a backup was made for.
pub const BOARD_FILE: &str = "board.txt";
/// The most bytes of `.crc` or `board.txt` that are parsed.
pub const MAX_TEXT: usize = 64 * 1024;

fn err(kind: ErrorKind, msg: impl Into<String>) -> Error {
    Error::new(kind, msg)
}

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

impl Entry {
    /// Checks that `data` is the file this line describes.
    ///
    /// # Errors
    ///
    /// The size or the SHA-256 differs.
    pub fn check(&self, data: &[u8]) -> Result<()> {
        if data.len() as u64 != self.size {
            return Err(err(
                ErrorKind::Manifest,
                format!(
                    "{}: size {}, manifest says {}",
                    self.name,
                    data.len(),
                    self.size
                ),
            ));
        }
        if sha256_hex(data) != self.sha {
            return Err(err(
                ErrorKind::Manifest,
                format!("{}: SHA-256 mismatch", self.name),
            ));
        }
        Ok(())
    }
}

/// Parses manifest text; only known names, each once, with their window sizes.
///
/// # Errors
///
/// A line that is not `<64 lowercase hex> <decimal size> <name>`, a name the layout does not
/// have, a repeated name, a size that is not the window's, or text over [`MAX_TEXT`].
pub fn parse_manifest(text: &str, layout: &Layout) -> Result<Vec<Entry>> {
    if text.len() > MAX_TEXT {
        return Err(err(ErrorKind::Manifest, format!("{MANIFEST} is too long")));
    }
    let mut entries: Vec<Entry> = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let n = i.saturating_add(1);
        if line.trim().is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        let [sha, size_s, name] = parts.as_slice() else {
            return Err(err(
                ErrorKind::Manifest,
                format!("{MANIFEST} line {n}: expected '<sha256> <size> <name>'"),
            ));
        };
        let sha_ok = sha.len() == 64 && sha.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'));
        let size = size_s
            .bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| size_s.parse::<u64>().ok())
            .flatten();
        let (true, Some(size)) = (sha_ok, size) else {
            return Err(err(
                ErrorKind::Manifest,
                format!("{MANIFEST} line {n}: bad digest or size"),
            ));
        };
        let known = known_size(layout, name);
        if known.is_none() || entries.iter().any(|e| e.name == *name) {
            return Err(err(
                ErrorKind::Manifest,
                format!("{MANIFEST} line {n}: bad or repeated file name"),
            ));
        }
        if let Some(Some(want)) = known
            && size != u64::from(want)
        {
            return Err(err(
                ErrorKind::Manifest,
                format!("{MANIFEST} line {n}: {name} must be {want} bytes"),
            ));
        }
        entries.push(Entry {
            sha: (*sha).to_string(),
            size,
            name: (*name).to_string(),
        });
    }
    Ok(entries)
}

/// The `.crc` text for the given files (name, contents), in the given order.
///
/// # Errors
///
/// `lfs.bin` is not among the files, a name is not one the layout allows, or a size is not the
/// window's.
pub fn make_manifest(layout: &Layout, files: &[(&str, &[u8])]) -> Result<String> {
    if !files.iter().any(|(n, _)| *n == REQUIRED) {
        return Err(err(
            ErrorKind::Manifest,
            format!("{REQUIRED} must be listed"),
        ));
    }
    let mut text = String::new();
    for (name, data) in files {
        let Some(want) = known_size(layout, name) else {
            return Err(err(
                ErrorKind::Manifest,
                format!("{name}: not a manifest file name"),
            ));
        };
        if let Some(want) = want
            && data.len() as u64 != u64::from(want)
        {
            return Err(err(
                ErrorKind::Manifest,
                format!("{name}: must be {want} bytes, is {}", data.len()),
            ));
        }
        text.push_str(&format!("{} {} {name}\n", sha256_hex(data), data.len()));
    }
    Ok(text)
}

/// Cuts `s` to one line of printable ASCII, at most 200 characters.
fn clean_source(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '?'
            }
        })
        .take(200)
        .collect()
}

/// The text of `board.txt` with a given `source` line (what made the backup, and for the
/// nRF52840 what the bootloader said it was). The source is cut to one line of printable ASCII.
/// A `device` that does not fit the layout's chip (see [`device_fits`]) is left out.
pub fn board_text(layout: &Layout, source: &str, device: Option<&str>) -> String {
    let source = clean_source(source);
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

/// What a checked `board.txt` says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardInfo {
    /// The `source` line.
    pub source: String,
    /// The `device` line: the node the backup was read from.
    pub device: Option<String>,
}

/// Checks `board.txt` text against the layout it must belong to: format 1, ASCII, no unknown or
/// repeated key, the layout's board and chip, and a device id of the right kind.
///
/// # Errors
///
/// Any of those checks failing.
pub fn check_board_text(text: &str, layout: &Layout) -> Result<BoardInfo> {
    let bad = |m: &str| err(ErrorKind::BoardTxt, format!("{BOARD_FILE}: {m}"));
    if text.len() > MAX_TEXT || !text.is_ascii() {
        return Err(bad("not ASCII"));
    }
    let (mut format, mut board, mut chip, mut source, mut device) = (None, None, None, None, None);
    for line in text.lines().filter(|l| !l.is_empty()) {
        let (k, v) = line.split_once('=').ok_or_else(|| bad("bad line"))?;
        let slot = match k {
            "format" => &mut format,
            "board" => &mut board,
            "chip" => &mut chip,
            "source" => &mut source,
            "device" => &mut device,
            _ => return Err(bad("bad line")),
        };
        if slot.replace(v).is_some() {
            return Err(bad(&format!("repeated key {k}")));
        }
    }
    if format != Some("1") {
        return Err(bad("unsupported format"));
    }
    let (Some(board), Some(chip), Some(source)) = (board, chip, source) else {
        return Err(bad("missing key"));
    };
    if board != layout.board || chip != layout.chip {
        return Err(err(
            ErrorKind::BoardTxt,
            format!(
                "backup is for board {board:?} ({chip:?}), not {}; refusing",
                layout.board
            ),
        ));
    }
    if let Some(d) = device
        && !device_fits(layout, d)
    {
        return Err(bad("bad device id"));
    }
    Ok(BoardInfo {
        source: source.to_string(),
        device: device.map(str::to_string),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::layout;

    const SHA_A: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn xl() -> &'static Layout {
        layout("xiao-nrf54l15").unwrap()
    }
    fn s3() -> &'static Layout {
        layout("xiao-esp32s3").unwrap()
    }

    #[test]
    fn parse_accepts_a_good_manifest() {
        let text = alloc::format!("{SHA_A} 94208 lfs.bin\n\n{SHA_A} 123 stock.hex\n");
        let e = parse_manifest(&text, xl()).unwrap();
        assert_eq!(e.len(), 2);
        assert_eq!(e[1].name, "stock.hex");
        assert!(parse_manifest("", xl()).unwrap().is_empty());
    }

    #[test]
    fn parse_refuses_bad_lines() {
        let bad = |t: String| parse_manifest(&t, xl()).unwrap_err().to_string();
        assert!(bad(format!("{SHA_A} 94208")).contains("expected"));
        assert!(bad(format!("{SHA_A} 94208 lfs.bin x")).contains("expected"));
        assert!(bad(format!("{} 94208 lfs.bin", SHA_A.to_uppercase())).contains("bad digest"));
        assert!(bad(format!("{SHA_A} -1 lfs.bin")).contains("bad digest"));
        assert!(bad(format!("{SHA_A} 99999999999999999999999 lfs.bin")).contains("bad digest"));
        assert!(bad(format!("{} 1 lfs.bin", &SHA_A[1..])).contains("bad digest"));
        assert!(bad(format!("{SHA_A} 94208 other.bin")).contains("bad or repeated"));
        assert!(bad(format!("{SHA_A} 94208 lfs.bin\n{SHA_A} 94208 lfs.bin")).contains("repeated"));
        assert!(bad(format!("{SHA_A} 5 lfs.bin")).contains("must be 94208 bytes"));
        assert!(bad(format!("{SHA_A} 5 full.bin")).contains("must be 1462272 bytes"));
        assert!(bad(format!("{SHA_A} 5 ../lfs.bin")).contains("bad or repeated"));
        assert!(bad(format!("{SHA_A} 5 .crc")).contains("bad or repeated"));
        let e = parse_manifest(&"\n".repeat(MAX_TEXT + 1), xl()).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Manifest);
    }

    #[test]
    fn make_checks_names_and_sizes_and_round_trips() {
        let lfs = alloc::vec![7u8; 0x17000];
        let text = make_manifest(xl(), &[("lfs.bin", &lfs), ("stock.hex", b"abc")]).unwrap();
        let e = parse_manifest(&text, xl()).unwrap();
        assert_eq!(e.len(), 2);
        e[0].check(&lfs).unwrap();
        e[1].check(b"abc").unwrap();
        assert!(
            e[1].check(b"abd")
                .unwrap_err()
                .to_string()
                .contains("SHA-256")
        );
        assert!(e[1].check(b"ab").unwrap_err().to_string().contains("size"));
        let m = |f: &[(&str, &[u8])]| make_manifest(xl(), f).unwrap_err().to_string();
        assert!(m(&[("lfs.bin", b"abcd")]).contains("must be"));
        assert!(m(&[("bond.bin", &[0; 0x4000])]).contains("must be listed"));
        assert!(m(&[("lfs.bin", &lfs), ("x.bin", b"")]).contains("not a manifest"));
        assert!(m(&[]).contains("must be listed"));
    }

    #[test]
    fn device_ids_are_16_hex_on_nrf_and_12_hex_on_esp32s3() {
        assert!(valid_device("0123456789ABCDEF"));
        assert!(valid_device("123456789ABC"));
        for bad in ["", "0123456789abcdef", "12:34:56:78:9A:BC", "123456789AB"] {
            assert!(!valid_device(bad), "{bad}");
        }
        assert!(device_fits(xl(), "0123456789ABCDEF"));
        assert!(!device_fits(xl(), "123456789ABC"));
        assert!(device_fits(s3(), "123456789ABC"));
        assert!(!device_fits(s3(), "0123456789ABCDEF"));
        let t = board_text(s3(), "s", Some("123456789ABC"));
        assert!(t.contains("board=xiao-esp32s3\nchip=ESP32-S3\n"), "{t}");
        assert!(t.ends_with("device=123456789ABC\n"), "{t}");
        // A device of the wrong kind is left out.
        assert!(!board_text(s3(), "s", Some("0123456789ABCDEF")).contains("device"));
    }

    #[test]
    fn board_text_bytes_are_fixed() {
        assert_eq!(
            board_text(xl(), "xtask backup", None),
            "format=1\nboard=xiao-nrf54l15\nchip=nRF54L15\nsource=xtask backup\n"
        );
        let t = board_text(xl(), "a\nb\u{e9}", None);
        assert_eq!(t.lines().nth(3), Some("source=a?b?"));
        let long = "x".repeat(500);
        let head = "format=1\nboard=xiao-nrf54l15\nchip=nRF54L15\nsource=";
        assert_eq!(board_text(xl(), &long, None).len(), head.len() + 200 + 1);
    }

    #[test]
    fn check_board_text_round_trips_and_refuses() {
        let t = board_text(s3(), "web flasher", Some("123456789ABC"));
        let i = check_board_text(&t, s3()).unwrap();
        assert_eq!(i.source, "web flasher");
        assert_eq!(i.device.as_deref(), Some("123456789ABC"));
        let e = |t: &str, l: &Layout| check_board_text(t, l).unwrap_err().to_string();
        assert!(e(&t, layout("rak3112").unwrap()).contains("refusing"));
        assert!(e("format=2\nboard=x\nchip=y\nsource=z\n", s3()).contains("unsupported"));
        assert!(e("format=1\nboard=xiao-esp32s3\n", s3()).contains("missing key"));
        assert!(e("format=1\nformat=1\n", s3()).contains("repeated key"));
        assert!(e("format=1\nnope\n", s3()).contains("bad line"));
        assert!(e("format=1\nzzz=1\n", s3()).contains("bad line"));
        assert!(e("format=1\u{e9}\n", s3()).contains("not ASCII"));
        let wrong =
            "format=1\nboard=xiao-esp32s3\nchip=ESP32-S3\nsource=x\ndevice=0123456789ABCDEF\n";
        assert!(e(wrong, s3()).contains("bad device id"));
        let s = check_board_text(
            "format=1\nboard=xiao-esp32s3\nchip=ESP32-S3\nsource=\n",
            s3(),
        );
        assert_eq!(s.unwrap().source, "");
    }
}
